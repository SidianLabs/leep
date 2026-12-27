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
//! conflicts, under [`RENAME_BUDGET`], which covers every read and the
//! pairing: a detection that outlasts it is dropped, and its work on the
//! blocking pool stops at its next file, or, dropped during the setup of a
//! diff of many entries, once that setup is done. A search that fails or
//! runs out
//! names nothing and marks the conflicts `rename_unsearched`; it never turns
//! the answer into an error.

use std::collections::{BTreeMap, HashMap, HashSet};
use std::time::Duration;

use leep_core::api::{Conflict, ConflictRename, DiffEntry};
use leep_core::rename::RenameOptions;
use leep_core::{ChangesetId, FileKind, Hash, RepoPath, Result};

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
/// tree (the empty tree for none), and `base_at` the changeset it is the
/// tree of. The search reads the base's tree under `base_at`: the holders
/// a caller names are the two sides, and a node only the base holds (the
/// directory of a file a side moved away) is in neither of their trees.
#[derive(Clone, Copy, Debug)]
pub(crate) struct Merged {
    pub base: Hash,
    pub base_at: Option<ChangesetId>,
    pub ours: Side,
    pub theirs: Side,
}

/// What one side's search found for a deleted path.
struct Found {
    to: RepoPath,
    similarity: u8,
    exact: bool,
    /// For an exact match, the content and kind whose added files `also`
    /// counts (see [`Searched::same`]).
    same: Option<(Hash, FileKind)>,
}

/// One side's search.
struct Searched {
    found: BTreeMap<RepoPath, Found>,
    /// The files that side added, by content and kind, for the keys an
    /// exact match needs: grouped once, so many conflicts over many equal
    /// files cost one pass.
    same: HashMap<(Hash, FileKind), Vec<RepoPath>>,
    /// Similarity was skipped over the rename limits.
    truncated: bool,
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
                let read_at: Vec<ChangesetId> =
                    merged.base_at.into_iter().chain([side.at]).collect();
                let found =
                    Repo::under(&read_at, self.renames_on(merged.base, side.tree, &wanted)).await?;
                out.push((theirs_deleted, side.at, found));
            }
            Ok::<_, leep_core::Error>(out)
        };
        let search = Repo::reading_under(holders, search);
        let started = std::time::Instant::now();
        let searched = tokio::time::timeout(budget, search).await;
        metrics::histogram!("leep_conflict_rename_search_seconds")
            .record(started.elapsed().as_secs_f64());
        let sides = match searched {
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
        for (theirs_deleted, at, searched) in sides {
            // Readable files per group, counted once a group.
            let mut readable: HashMap<(Hash, FileKind), u32> = HashMap::new();
            for c in conflicts
                .iter_mut()
                .filter(|c| c.deletes_against_change() && c.theirs.is_none() == theirs_deleted)
            {
                match searched.found.get(&c.path) {
                    Some(f) if may_read(principal, ReadAt::Changeset(at), f.to.as_str()) => {
                        let also = f.same.map_or(0, |key| {
                            let n = *readable.entry(key).or_insert_with(|| {
                                searched.same.get(&key).map_or(0, |paths| {
                                    paths
                                        .iter()
                                        .filter(|p| {
                                            may_read(principal, ReadAt::Changeset(at), p.as_str())
                                        })
                                        .count() as u32
                                })
                            });
                            // `to` is one of them.
                            n.saturating_sub(1)
                        });
                        c.renamed = Some(ConflictRename {
                            to: f.to.clone(),
                            similarity: f.similarity,
                            exact: f.exact,
                            also,
                        });
                    }
                    // A target the caller may not read is not named, and
                    // nothing says there was one.
                    Some(_) => {}
                    None => c.rename_unsearched = searched.truncated,
                }
            }
        }
        metrics::counter!("leep_conflict_rename_search_total", "outcome" => "done").increment(1);
    }

    /// The renames of the diff from `base` to `side` whose `from` is the
    /// path of one of `wanted`, with the added files grouped for `also`.
    async fn renames_on(&self, base: Hash, side: Hash, wanted: &[&Conflict]) -> Result<Searched> {
        let entries = self.diff_trees(base, side, "").await?;
        let detected = self
            .detect_renames(&entries, &RenameOptions::default())
            .await?;
        let by_from: HashMap<&RepoPath, &leep_core::api::RenameEntry> =
            detected.renames.iter().map(|r| (&r.from, r)).collect();
        let mut found = BTreeMap::new();
        for c in wanted {
            let Some(r) = by_from.get(&c.path) else {
                continue;
            };
            let same = match (&c.base, r.exact) {
                (Some(b), true) => Some((b.content, b.kind)),
                _ => None,
            };
            found.insert(
                c.path.clone(),
                Found {
                    to: r.to.clone(),
                    similarity: r.similarity,
                    exact: r.exact,
                    same,
                },
            );
        }
        let keys: HashSet<(Hash, FileKind)> = found.values().filter_map(|f| f.same).collect();
        let mut same: HashMap<(Hash, FileKind), Vec<RepoPath>> = HashMap::new();
        if !keys.is_empty() {
            let added = entries
                .iter()
                .filter(|e| e.old.is_none())
                .filter_map(|e: &DiffEntry| e.new.as_ref());
            for a in added {
                let key = (a.content, a.kind);
                if keys.contains(&key) {
                    same.entry(key).or_default().push(a.path.clone());
                }
            }
        }
        Ok(Searched {
            found,
            same,
            truncated: detected.truncated,
        })
    }
}

fn mark_unsearched(conflicts: &mut [Conflict]) {
    for c in conflicts.iter_mut().filter(|c| c.deletes_against_change()) {
        c.renamed = None;
        c.rename_unsearched = true;
    }
}
