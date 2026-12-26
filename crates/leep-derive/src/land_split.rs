//! A land's whole-stack answer without the members the land leaves out
//! (ADR 0135). The answer describes the stack squashed into one change
//! relative to the head, for the client to resolve and land as one commit;
//! merging the stack's own tree would carry a left-out member's change,
//! one the head may have reverted, into its clean side.
//!
//! The stack's side is rebuilt from the fork with only the members that
//! land, each merged as a rebase merges it. A path where a member that
//! lands builds on lines a left-out member wrote cannot be split: it is
//! left out of the rebuilt side for every later member, and answered as a
//! conflict between the head's file and the stack's, with every differing
//! region between markers, so a person decides.

use std::collections::BTreeSet;

use leep_core::api::{Conflict, FileInfo};
use leep_core::{Changeset, ChangesetId, FileKind, RepoPath, Result};

use crate::land::ReplayDeadline;
use crate::merge::{same, TreeMerge};
use crate::text_merge::{mark_differences_async, MergeWork, DEFAULT_MARKER_LEN};
use crate::{ConflictPolicy, Repo};

/// Whether setting one of `a` and `b` decides what the other can be: the
/// same path, or one a directory above the other.
fn related(a: &RepoPath, b: &RepoPath) -> bool {
    let (a, b) = (a.as_str(), b.as_str());
    a == b
        || b.strip_prefix(a).is_some_and(|r| r.starts_with('/'))
        || a.strip_prefix(b).is_some_and(|r| r.starts_with('/'))
}

fn touches(unsplit: &BTreeSet<RepoPath>, p: &RepoPath) -> bool {
    unsplit.iter().any(|u| related(u, p))
}

/// Adds to `unsplit` those of `paths` related to it, again until none is
/// new: one added can relate others to it, as a file deleted above a path
/// that cannot be split relates every path under that file.
fn take_related<'a>(
    unsplit: &mut BTreeSet<RepoPath>,
    paths: impl Iterator<Item = &'a RepoPath> + Clone,
) {
    loop {
        let late: Vec<RepoPath> = paths
            .clone()
            .filter(|p| !unsplit.contains(*p) && touches(unsplit, p))
            .cloned()
            .collect();
        if late.is_empty() {
            return;
        }
        unsplit.extend(late);
    }
}

impl Repo {
    /// The whole-stack merge of `stack` (newest first, its changesets
    /// `members`) onto `head` under `policy`, leaving out the members
    /// `skipped` marks (by stack index).
    #[allow(clippy::too_many_arguments)]
    pub(crate) async fn whole_without(
        &self,
        fork: Option<ChangesetId>,
        head: ChangesetId,
        cs: ChangesetId,
        stack: &[ChangesetId],
        members: &[Changeset],
        skipped: &[bool],
        policy: ConflictPolicy,
        work: &MergeWork,
        deadline: ReplayDeadline<'_>,
    ) -> Result<TreeMerge> {
        let fork_tree = self.tree_or_empty(fork).await?;
        let mut side = fork_tree;
        let mut unsplit: BTreeSet<RepoPath> = BTreeSet::new();
        for ((&id, member), &skip) in stack.iter().zip(members).zip(skipped).rev() {
            deadline.check()?;
            if skip {
                continue;
            }
            let parent = self.tree_or_empty(member.parents.first().copied()).await?;
            let own = self.root_tree(id).await?;
            let m = self.merge_trees(parent, side, own, work).await?;
            unsplit.extend(m.conflicts.into_iter().map(|c| c.path));
            let mut changes = m.changes;
            take_related(&mut unsplit, changes.keys());
            changes.retain(|p, _| !unsplit.contains(p));
            side = crate::tree_ops::apply_changes(self, side, &changes).await?;
        }
        let head_tree = self.root_tree(head).await?;
        let mut m = self
            .merge_trees_as(fork_tree, head_tree, side, policy, work)
            .await?;
        // What the last merge says at a path that cannot be split, or that
        // collides with one, is not the stack's own change.
        take_related(
            &mut unsplit,
            m.changes.keys().chain(m.conflicts.iter().map(|c| &c.path)),
        );
        m.changes.retain(|p, _| !unsplit.contains(p));
        m.conflicts.retain(|c| !unsplit.contains(&c.path));
        if unsplit.is_empty() {
            return Ok(m);
        }
        let paths: Vec<&RepoPath> = unsplit.iter().collect();
        let stack_tree = self.root_tree(cs).await?;
        let (at_fork, at_head, at_stack) = (
            self.files_at(fork_tree, &paths).await?,
            self.files_at(head_tree, &paths).await?,
            self.files_at(stack_tree, &paths).await?,
        );
        for p in unsplit {
            let ours = at_head.get(&p).cloned().flatten();
            let theirs = at_stack.get(&p).cloned().flatten();
            // The head already has what the stack ends with there.
            if same(&ours, &theirs) {
                continue;
            }
            let merged_with_markers = self.marked(&ours, &theirs, work).await?;
            m.conflicts.push(Conflict {
                path: p.clone(),
                base: at_fork.get(&p).cloned().flatten(),
                ours,
                theirs,
                merged_with_markers,
                renamed: None,
                rename_unsearched: false,
            });
        }
        m.conflicts.sort_by(|a, b| a.path.cmp(&b.path));
        Ok(m)
    }

    /// The head's and the stack's texts with every difference marked, or
    /// `None` where text cannot show it: a side missing, a link, a kind
    /// change alone, not UTF-8, or past the merge's limits.
    async fn marked(
        &self,
        ours: &Option<FileInfo>,
        theirs: &Option<FileInfo>,
        work: &MergeWork,
    ) -> Result<Option<String>> {
        let (Some(o), Some(t)) = (ours, theirs) else {
            return Ok(None);
        };
        if o.kind == FileKind::Symlink || t.kind == FileKind::Symlink || o.content == t.content {
            return Ok(None);
        }
        let (Some(ot), Some(tt)) = (self.text(Some(o)).await?, self.text(Some(t)).await?) else {
            return Ok(None);
        };
        Ok(
            match mark_differences_async(ot, tt, DEFAULT_MARKER_LEN, work).await? {
                Ok(text) if !leep_core::hash::is_object_preimage(text.as_bytes()) => Some(text),
                _ => None,
            },
        )
    }
}
