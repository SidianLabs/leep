//! Batched changeset creation for bulk writers such as `leep-git import`
//! (ADR 0122). Creating a changeset alone costs a transaction and a durable
//! write of every tree node it changes; an import of a long history pays
//! that once per commit. A [`WriteBatch`] stages the creates of many
//! changesets in memory, with the land batch's staging (ADR 0043), and
//! stores them with one blob write wave (a pack once there are enough
//! nodes) and one metadata write.
//!
//! The order a lone create keeps still holds at every flush: the contents
//! the changesets name and the tree nodes they build are durable before the
//! changesets and rows that reference them, and stopping part way leaves
//! only unreferenced objects. Nothing staged is visible to other handles
//! until [`WriteBatch::flush`] returns, so a caller moves refs only after
//! it.

use std::collections::HashSet;
use std::sync::Arc;

use leep_core::store::DerivedRow;
use leep_core::{Changeset, ChangesetId, Error, FileChange, Hash, Result};

use crate::changeset_gc::RescueBy;
use crate::gc::BLOB_CONDEMNED;
use crate::land_stage::Staging;
use crate::Repo;

/// Changesets created through one staging, stored together by
/// [`WriteBatch::flush`]. Created by [`Repo::write_batch`].
pub struct WriteBatch {
    base: Repo,
    staging: Arc<Staging>,
    staged: Repo,
    /// Changesets staged since the last flush, in creation order.
    ids: Vec<ChangesetId>,
    /// Parents of staged changesets that were stored before the batch: the
    /// flush rescues them from a changeset GC sweep before it stores
    /// anything that names them (ADR 0059).
    outside_parents: Vec<ChangesetId>,
    /// Contents the staged changesets name, distinct.
    contents: Vec<Hash>,
    seen_contents: HashSet<Hash>,
}

impl Repo {
    /// A batch whose creates stage in memory until
    /// [`WriteBatch::flush`]. For a single writer of client changesets whose
    /// blobs are already uploaded through this repo's stores, such as an
    /// import; lands keep their own batching.
    pub fn write_batch(&self) -> WriteBatch {
        let staging = Arc::new(Staging::default());
        let staged = staging.repo(self);
        WriteBatch {
            base: self.clone(),
            staging,
            staged,
            ids: Vec::new(),
            outside_parents: Vec::new(),
            contents: Vec::new(),
            seen_contents: HashSet::new(),
        }
    }
}

impl WriteBatch {
    /// Changesets staged since the last flush.
    pub fn len(&self) -> usize {
        self.ids.len()
    }

    pub fn is_empty(&self) -> bool {
        self.ids.is_empty()
    }

    /// Stage `cs` with `rows`, as [`Repo::create_changeset_with_rows`]
    /// would store it: the same checks against the stores, the same tree,
    /// generation, skiplist and rows. Its parents may be staged in this
    /// batch or stored. Nothing is durable until [`WriteBatch::flush`].
    pub async fn create_changeset_with_rows(
        &mut self,
        cs: Changeset,
        rows: Vec<DerivedRow>,
    ) -> Result<ChangesetId> {
        let staged_here: HashSet<&ChangesetId> = self.ids.iter().collect();
        let outside: Vec<ChangesetId> = cs
            .parents
            .iter()
            .filter(|p| !staged_here.contains(p))
            .copied()
            .collect();
        drop(staged_here);
        let named: Vec<Hash> = cs
            .changes
            .values()
            .filter_map(|c| match c {
                FileChange::Modify { content, .. } => Some(*content),
                _ => None,
            })
            .collect();
        let id = self.staged.create_changeset_with_rows(cs, rows).await?;
        self.outside_parents.extend(outside);
        for h in named {
            if self.seen_contents.insert(h) {
                self.contents.push(h);
            }
        }
        self.ids.push(id);
        Ok(id)
    }

    /// Store everything staged since the last flush, then start a new
    /// staging. In the order a lone create keeps: the named contents made
    /// durable and checked against blob GC again (the staged checks may be
    /// a batch old), the batch's changesets and their parents rescued from
    /// changeset GC, the staged tree nodes written (one pack once there are
    /// enough), and the changesets with all their rows in one metadata
    /// write. An error leaves only unreferenced objects and an empty batch;
    /// the caller may create the same changesets again, to the same ids.
    pub async fn flush(&mut self) -> Result<()> {
        if self.ids.is_empty() {
            return Ok(());
        }
        // Taken whole before anything can fail: after an error nothing
        // staged may be read back as if stored, or stored by a later flush
        // without the checks below.
        let ids = std::mem::take(&mut self.ids);
        let contents = std::mem::take(&mut self.contents);
        self.seen_contents.clear();
        let mut outside = std::mem::take(&mut self.outside_parents);
        outside.sort_unstable_by_key(|id| id.0);
        outside.dedup();
        let staging = std::mem::take(&mut self.staging);
        self.staged = self.staging.repo(&self.base);

        if !contents.is_empty() {
            // The contents were uploaded through the base stores, durable
            // file by file; their directories are synced here (ADR 0044),
            // since a staged create's own flush does nothing.
            self.base.blobs().flush_blobs(&contents).await?;
            self.recheck_contents(&contents).await?;
        }
        self.rescue(&ids, &outside).await?;
        staging.flush(&self.base).await?;
        metrics::counter!("leep_write_batch_changesets_total").increment(ids.len() as u64);
        metrics::counter!("leep_write_batch_flushes_total").increment(1);
        Ok(())
    }

    /// What a lone create does before it checks its parents, for the batch:
    /// rescue the changesets (one stored before may be condemned now) and
    /// the parents from outside it, then check those parents are stored. A
    /// sweep may have deleted one since its child was staged.
    async fn rescue(&self, ids: &[ChangesetId], outside: &[ChangesetId]) -> Result<()> {
        let named: Vec<ChangesetId> = outside.iter().chain(ids).copied().collect();
        self.base
            .rescue_changesets(&named, RescueBy::Create)
            .await?;
        let stored = self.base.meta().get_changesets(outside).await?;
        if stored.len() != outside.len() {
            return Err(Error::Storage(format!(
                "get_changesets answered {} of {} ids",
                stored.len(),
                outside.len()
            )));
        }
        match outside.iter().zip(stored).find(|(_, cs)| cs.is_none()) {
            Some((p, _)) => Err(Error::Invalid(format!("unknown parent {p}"))),
            None => Ok(()),
        }
    }

    /// Refuse the flush if blob GC condemned a named content since its
    /// staged check: one batched read of the condemnation rows, then the
    /// exact check for the few that have one.
    async fn recheck_contents(&self, contents: &[Hash]) -> Result<()> {
        let rows = self
            .base
            .meta()
            .get_derived_many(BLOB_CONDEMNED, contents)
            .await?;
        if rows.len() != contents.len() {
            return Err(Error::Storage(format!(
                "get_derived_many answered {} of {} keys",
                rows.len(),
                contents.len()
            )));
        }
        for (h, row) in contents.iter().zip(rows) {
            if row.is_some() {
                self.base.check_reusable(h, "a batched changeset").await?;
            }
        }
        Ok(())
    }
}
