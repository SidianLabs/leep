//! Where a deleted file went, for a conflict where one side deleted a path
//! and the other changed it (ADR 0147).
//!
//! The tree merge matches files by path, so an edit on one side and a move
//! on the other meet at the old path as a delete against a change. The
//! conflict stays: the server never moves a change to another path on its
//! own (ADR 0147, "Decision"). This names the path the deleting side moved
//! the file to, as `GET /v1/diff?renames` would show that side's diff from
//! the merge base, so the person resolving it knows where the change
//! belongs.
//!
//! It runs once per answer, after the merge has decided to answer
//! conflicts: one diff and one detection per deleting side for all such
//! conflicts, under [`RENAME_BUDGET`], which covers every read. A search
//! that fails or runs out names nothing and marks the conflicts
//! `rename_unsearched`; it never turns the answer into an error.

use std::collections::{BTreeMap, HashMap};
use std::time::Duration;

use leep_core::api::{Conflict, ConflictRename, DiffEntry, FileInfo};
use leep_core::rename::RenameOptions;
use leep_core::{ChangesetId, Hash, RepoPath, Result};

use crate::reads::{may_read, ReadAt};
use crate::Repo;

/// Time one answer's search may take, reads included.
pub(crate) const RENAME_BUDGET: Duration = Duration::from_millis(500);

/// One side of a merge: its root tree, and the changeset the names on it
/// are read at (for [`may_read`]).
#[derive(Clone, Copy, Debug)]
pub(crate) struct Side {
    pub tree: Hash,
    pub at: ChangesetId,
}

/// The trees a conflict answer was merged from: `base` is the merge base's
/// tree (the empty tree for none).
#[derive(Clone, Copy, Debug)]
pub(crate) struct Merged {
    pub base: Hash,
    pub ours: Side,
    pub theirs: Side,
}

/// What one side's search found for a deleted path.
struct Found {
    to: RepoPath,
    similarity: u8,
    exact: bool,
    /// Other files that side added with the same content and kind.
    also: Vec<RepoPath>,
}

impl Repo {
    /// Fill `renamed`, or `rename_unsearched`, on every conflict of
    /// `conflicts` that deletes against a change. `principal` reads the
    /// target's name as it reads any path of the answer.
    pub(crate) async fn name_conflict_renames(
        &self,
        conflicts: &mut [Conflict],
        merged: impl std::future::Future<Output = Result<Merged>> + Send,
        holders: &[ChangesetId],
        principal: Option<&str>,
        budget: Duration,
    ) {
        if !conflicts.iter().any(Conflict::deletes_against_change) {
            return;
        }
        let search = async {
            let merged = merged.await?;
            let mut out = Vec::new();
            for (theirs_deleted, side) in [(false, merged.ours), (true, merged.theirs)] {
                let wanted: Vec<&Conflict> = conflicts
                    .iter()
                    .filter(|c| c.deletes_against_change() && c.theirs.is_none() == theirs_deleted)
                    .collect();
                if wanted.is_empty() {
                    continue;
                }
                let found = self.renames_on(merged.base, side.tree, &wanted).await?;
                out.push((theirs_deleted, side.at, found));
            }
            Ok::<_, leep_core::Error>(out)
        };
        let search = Repo::reading_under(holders, search);
        let sides = match tokio::time::timeout(budget, search).await {
            Ok(Ok(sides)) => sides,
            Ok(Err(e)) => {
                tracing::debug!(error = %e, "conflict rename search failed");
                mark_unsearched(conflicts);
                return;
            }
            Err(_) => {
                metrics::counter!("leep_conflict_rename_search_total", "outcome" => "budget")
                    .increment(1);
                mark_unsearched(conflicts);
                return;
            }
        };
        for (theirs_deleted, at, (found, truncated)) in sides {
            for c in conflicts
                .iter_mut()
                .filter(|c| c.deletes_against_change() && c.theirs.is_none() == theirs_deleted)
            {
                match found.get(&c.path) {
                    Some(f) if may_read(principal, ReadAt::Changeset(at), f.to.as_str()) => {
                        c.renamed = Some(ConflictRename {
                            to: f.to.clone(),
                            similarity: f.similarity,
                            exact: f.exact,
                            also: f
                                .also
                                .iter()
                                .filter(|p| may_read(principal, ReadAt::Changeset(at), p.as_str()))
                                .count() as u32,
                        });
                    }
                    // A target the caller may not read is not named, and
                    // nothing says there was one.
                    Some(_) => {}
                    None => c.rename_unsearched = truncated,
                }
            }
        }
        metrics::counter!("leep_conflict_rename_search_total", "outcome" => "done").increment(1);
    }

    /// The renames of the diff from `base` to `side` whose `from` is the
    /// path of one of `wanted`, and whether similarity was skipped.
    async fn renames_on(
        &self,
        base: Hash,
        side: Hash,
        wanted: &[&Conflict],
    ) -> Result<(BTreeMap<RepoPath, Found>, bool)> {
        let entries = self.diff_trees(base, side, "").await?;
        let detected = self
            .detect_renames(&entries, &RenameOptions::default())
            .await?;
        let added: Vec<&FileInfo> = entries
            .iter()
            .filter(|e| e.old.is_none())
            .filter_map(|e: &DiffEntry| e.new.as_ref())
            .collect();
        let by_from: HashMap<&RepoPath, &leep_core::api::RenameEntry> =
            detected.renames.iter().map(|r| (&r.from, r)).collect();
        let mut found = BTreeMap::new();
        for c in wanted {
            let Some(r) = by_from.get(&c.path) else {
                continue;
            };
            let also = match (&c.base, r.exact) {
                (Some(b), true) => added
                    .iter()
                    .filter(|a| a.path != r.to && a.content == b.content && a.kind == b.kind)
                    .map(|a| a.path.clone())
                    .collect(),
                _ => Vec::new(),
            };
            found.insert(
                c.path.clone(),
                Found {
                    to: r.to.clone(),
                    similarity: r.similarity,
                    exact: r.exact,
                    also,
                },
            );
        }
        Ok((found, detected.truncated))
    }
}

fn mark_unsearched(conflicts: &mut [Conflict]) {
    for c in conflicts.iter_mut().filter(|c| c.deletes_against_change()) {
        c.renamed = None;
        c.rename_unsearched = true;
    }
}
