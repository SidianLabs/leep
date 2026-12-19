//! Squash claims (ADR 0129): `POST /v1/changesets?squash_of=T` stores a
//! squash S with a `squash-of-v1` row naming what it holds, after the server
//! checked the claim.

use std::collections::{BinaryHeap, HashMap, HashSet};

use bytes::Bytes;
use leep_core::squash_of::{SquashOf, MAX_SQUASH_HOLDS, SQUASH_OF_KIND};
use leep_core::{Changeset, ChangesetId, DerivedRow, Error, Result};

use crate::changeset_gc::RescueBy;
use crate::repo::Repo;
use crate::review_requests::created_by_row;
use crate::tree_ops::{build_tree, Reads};

impl Repo {
    /// Store `cs` as a squash of `tip`, with its `squash-of-v1` row written
    /// only by the store write that inserts it (and `principal`'s
    /// `created-by-v1` row, as [`Repo::create_changeset_by`]). A claim that
    /// does not hold is refused before anything is stored. Answers the row
    /// stored for the id, which is not this claim's when the changeset was
    /// stored before.
    pub async fn create_squash(
        &self,
        cs: Changeset,
        tip: ChangesetId,
        principal: Option<&str>,
    ) -> Result<(ChangesetId, Option<SquashOf>)> {
        let id = cs.id();
        // As a merge rescues its parents: a sweep must not remove T between
        // the check and the write.
        self.rescue_changesets(&[tip], RescueBy::Create).await?;
        let row = self.check_squash_claim(&cs, tip).await?;
        let mut if_new = vec![squash_row(id, &row)];
        if let Some(p) = principal {
            if_new.push(created_by_row(id, p));
        }
        self.store_changeset(cs, true, Vec::new(), if_new).await?;
        Ok((id, self.squash_of(id).await?))
    }

    /// The `squash-of-v1` row of `id`, if one was stored. A row that does
    /// not decode counts as absent.
    pub async fn squash_of(&self, id: ChangesetId) -> Result<Option<SquashOf>> {
        let row = self.meta().get_derived(SQUASH_OF_KIND, &id.0).await?;
        Ok(row.and_then(|b| SquashOf::decode(&b).ok()))
    }

    /// The row `cs` gets as a squash of `tip`, or why the claim is refused
    /// (`Invalid`, a 400): `cs` has one parent P, the tree of `tip`, and P
    /// is an ancestor of `tip`.
    pub(crate) async fn check_squash_claim(
        &self,
        cs: &Changeset,
        tip: ChangesetId,
    ) -> Result<SquashOf> {
        let refuse = |why: String| Err(Error::Invalid(format!("squash_of={tip}: {why}")));
        let [parent] = cs.parents[..] else {
            return refuse(format!(
                "a squash has one parent, this changeset has {}",
                cs.parents.len()
            ));
        };
        if self.meta().get_changeset(&tip).await?.is_none() {
            return refuse("no such changeset".into());
        }
        if self.meta().get_changeset(&parent).await?.is_none() {
            return Err(Error::Invalid(format!("unknown parent {parent}")));
        }
        let base = self.root_tree(parent).await?;
        // Under the parent, whose tree this one is built on, which may be
        // unstored (ADR 0069), as `store_changeset` builds it.
        let tree = Repo::under(
            &[parent],
            Box::pin(build_tree(self, Reads::Repo, base, &cs.changes)),
        )
        .await?
        .root;
        if tree != self.root_tree(tip).await? {
            return refuse("the changeset's tree is not the tree of the tip".into());
        }
        if parent == tip {
            return refuse("the tip is the squash's parent; there is nothing to squash".into());
        }
        if !self.is_ancestor(parent, tip).await? {
            return refuse(format!("the parent {parent} is not in the tip's history"));
        }
        let holds = self.squash_holds(parent, tip).await?;
        Ok(SquashOf { tip, holds })
    }

    /// `tip` and its ancestors that `parent` lacks, newest first, then the
    /// ids in the rows of squashes among them. More than
    /// [`MAX_SQUASH_HOLDS`] is refused, never shortened.
    async fn squash_holds(
        &self,
        parent: ChangesetId,
        tip: ChangesetId,
    ) -> Result<Vec<ChangesetId>> {
        let too_many = || {
            Error::Invalid(format!(
                "squash_of={tip}: the squash would hold more than {MAX_SQUASH_HOLDS} \
                 changesets; land it without the claim, or in parts"
            ))
        };
        let mut holds = Vec::new();
        let mut seen = HashSet::from([tip]);
        // Newest first: by generation, ties by id. Iterative; histories are
        // deep, but the walk stops at the parent's history.
        let mut heap = BinaryHeap::from([(self.generation(tip).await?, tip)]);
        while let Some((_, id)) = heap.pop() {
            if self.is_ancestor(id, parent).await? {
                continue;
            }
            if holds.len() == MAX_SQUASH_HOLDS {
                return Err(too_many());
            }
            holds.push(id);
            for &p in self.parents(id).await?.iter() {
                if seen.insert(p) {
                    heap.push((self.generation(p).await?, p));
                }
            }
        }
        let keys: Vec<_> = holds.iter().map(|id| id.0).collect();
        let rows = self.meta().get_derived_many(SQUASH_OF_KIND, &keys).await?;
        let mut inner = Vec::new();
        for row in rows.into_iter().flatten() {
            if let Ok(row) = SquashOf::decode(&row) {
                inner.extend(row.holds);
            }
        }
        let mut listed: HashSet<ChangesetId> = holds.iter().copied().collect();
        for id in inner {
            if listed.insert(id) {
                if holds.len() == MAX_SQUASH_HOLDS {
                    return Err(too_many());
                }
                holds.push(id);
            }
        }
        Ok(holds)
    }
}

/// The `squash-of-v1` rows of the changesets a land copies, read in one
/// batch when the first copy is made, so a land of k changesets does not
/// make k reads (the copy of a squash gets its row, ADR 0129).
pub(crate) struct StackSquashes<'a> {
    ids: &'a [ChangesetId],
    /// Read at the first ask; `Some(None)` when the store refused a batch.
    rows: Option<Option<HashMap<ChangesetId, SquashOf>>>,
}

impl<'a> StackSquashes<'a> {
    pub(crate) fn new(ids: &'a [ChangesetId]) -> Self {
        StackSquashes { ids, rows: None }
    }

    /// The row of `id`: one of the stack's from the batch, any other read
    /// singly, as all are when the store refuses the batch. A row that does
    /// not decode counts as absent.
    pub(crate) async fn get(&mut self, repo: &Repo, id: ChangesetId) -> Result<Option<SquashOf>> {
        if self.ids.len() < 2 || !self.ids.contains(&id) {
            return repo.squash_of(id).await;
        }
        if self.rows.is_none() {
            self.rows = Some(Self::read(repo, self.ids).await);
        }
        match &self.rows {
            Some(Some(rows)) => Ok(rows.get(&id).cloned()),
            _ => repo.squash_of(id).await,
        }
    }

    /// The rows of `ids`, in batches; `None` if the store refuses one.
    async fn read(repo: &Repo, ids: &[ChangesetId]) -> Option<HashMap<ChangesetId, SquashOf>> {
        let mut rows = HashMap::new();
        for ids in ids.chunks(crate::prefetch::MAX_BATCH) {
            let keys: Vec<_> = ids.iter().map(|c| c.0).collect();
            let got = repo
                .meta()
                .get_derived_many(SQUASH_OF_KIND, &keys)
                .await
                .ok()?;
            for (&c, row) in ids.iter().zip(got) {
                if let Some(row) = row.and_then(|b| SquashOf::decode(&b).ok()) {
                    rows.insert(c, row);
                }
            }
        }
        Some(rows)
    }
}

/// The `squash-of-v1` row of squash `id`.
pub(crate) fn squash_row(id: ChangesetId, row: &SquashOf) -> DerivedRow {
    DerivedRow::new(SQUASH_OF_KIND, id.0, Bytes::from(row.encode()))
}
