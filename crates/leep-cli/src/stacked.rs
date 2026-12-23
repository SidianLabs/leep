//! A branch stacked on a branch that has since landed as one squash.
//!
//! On a server that does not count what a squash holds, a merge of the
//! target into such a branch, or a squash of it, takes the target from
//! before the squash as the base. A commit of the branch that undoes part
//! of the squashed branch then loses to the squash without a conflict.
//!
//! Without any row, the client can still see one sign: a changeset M on the
//! target since the plain base P whose root tree equals that of a commit C
//! in the branch's own history since P. The target then holds the branch
//! up to C, and C is a true base. If the branch, after C, undid a line or a
//! file that P to C changed, a merge against P loses that, and the command
//! stops before it changes anything.

use std::collections::{HashMap, HashSet};

use leep_core::api::LogSummaryEntry;
use leep_core::{ChangesetId, Hash};

use crate::client::{Client, LogQuery};
use crate::error::{CliError, ErrorKind, Result};
use crate::fmt::{one_line, plural, short};

/// What the branch side walk reads: its commits since the plain base are
/// usually a handful, and a longer branch is only warned about.
const BRANCH_PAGE: u32 = 256;
/// The first page of the target's walk; the second asks for the rest.
const TARGET_FIRST_PAGE: u32 = 64;
/// The most the target's walk reads in one request.
const TARGET_MAX: u64 = 10_000;
/// Paths named when the command stops.
const NAMED_PATHS: usize = 5;
/// Paths whose contents are compared; more count as at risk.
const COMPARED_PATHS: usize = 64;

/// Where a branch stands against a target that may hold part of it.
#[derive(Debug, PartialEq, Eq)]
pub enum Outcome {
    /// Nothing found that a merge against the plain base could lose.
    Clear,
    /// The check could not run to the end: say this line and go on.
    Unchecked(String),
    /// The target holds the branch up to `held` as `squash`, and the branch
    /// undid part of it since in `paths`. `after` are the branch's own
    /// commits after `held`, oldest first.
    Risk {
        squash: ChangesetId,
        held: ChangesetId,
        paths: Vec<String>,
        after: Vec<ChangesetId>,
    },
    /// Equal trees on both sides with no pair newest on both: which commit
    /// the target holds cannot be told.
    Ambiguous,
}

/// The pair of equal trees, if any (see [`Outcome`]).
#[derive(Debug, PartialEq, Eq)]
pub enum Pair {
    None,
    One {
        squash: ChangesetId,
        held: ChangesetId,
    },
    Ambiguous,
}

/// Find the pair newest on both sides. `target` and `branch` are each
/// side's changesets above the plain base, newest first; changesets on both
/// sides and trees equal to the base's (`base_tree`) do not count, so a
/// target that landed the branch and then reverted it is not taken for one
/// that holds it.
pub fn find_pair(base_tree: Hash, target: &[LogSummaryEntry], branch: &[LogSummaryEntry]) -> Pair {
    let on_target: HashSet<ChangesetId> = target.iter().map(|e| e.id).collect();
    let mut newest_with: HashMap<Hash, (usize, ChangesetId)> = HashMap::new();
    for (i, e) in branch.iter().enumerate() {
        if e.root_tree != base_tree && !on_target.contains(&e.id) {
            newest_with.entry(e.root_tree).or_insert((i, e.id));
        }
    }
    let on_branch: HashSet<ChangesetId> = branch.iter().map(|e| e.id).collect();
    let matches: Vec<(ChangesetId, usize, ChangesetId)> = target
        .iter()
        .filter(|e| !on_branch.contains(&e.id))
        .filter_map(|e| newest_with.get(&e.root_tree).map(|(i, c)| (e.id, *i, *c)))
        .collect();
    let Some(&(squash, first_c, held)) = matches.first() else {
        return Pair::None;
    };
    // The newest match on the target must also be the newest on the branch.
    if matches.iter().any(|(_, i, _)| *i < first_c) {
        return Pair::Ambiguous;
    }
    Pair::One { squash, held }
}

/// Whether the branch, between `held` (C) and its tip, undid part of what
/// the plain base (P) to C changed in one file, so that a merge against P
/// would bring it back: the file is back as it was at P, or a line that P
/// to C added is gone, or a line it removed is back where it was. Contents
/// are `None` for an absent file; anything that is not text counts as
/// undone, since its lines cannot be told apart.
pub fn undoes(p: Option<&[u8]>, c: Option<&[u8]>, tip: Option<&[u8]>) -> bool {
    if p == tip {
        return true;
    }
    fn text(b: Option<&[u8]>) -> Option<&str> {
        match b {
            None => Some(""),
            Some(b) => std::str::from_utf8(b).ok(),
        }
    }
    let (Some(p), Some(c), Some(t)) = (text(p), text(c), text(tip)) else {
        return true;
    };
    let p_lines: Vec<&str> = p.split_inclusive('\n').collect();
    let t_lines: Vec<&str> = t.split_inclusive('\n').collect();
    let mut added: HashSet<usize> = HashSet::new();
    let mut removed_at: HashMap<usize, HashSet<&str>> = HashMap::new();
    for op in similar::TextDiff::from_lines(p, c).ops() {
        let (tag, old, new) = op.as_tag_tuple();
        if matches!(tag, similar::DiffTag::Insert | similar::DiffTag::Replace) {
            added.extend(new.clone());
        }
        if matches!(tag, similar::DiffTag::Delete | similar::DiffTag::Replace) {
            removed_at
                .entry(new.start)
                .or_default()
                .extend(p_lines[old].iter().copied());
        }
    }
    for op in similar::TextDiff::from_lines(c, t).ops() {
        let (tag, old, new) = op.as_tag_tuple();
        if matches!(tag, similar::DiffTag::Delete | similar::DiffTag::Replace)
            && old.clone().any(|i| added.contains(&i))
        {
            return true;
        }
        if matches!(tag, similar::DiffTag::Insert | similar::DiffTag::Replace) {
            if let Some(gone) = removed_at.get(&old.start) {
                if t_lines[new].iter().any(|l| gone.contains(l)) {
                    return true;
                }
            }
        }
    }
    false
}

/// One side's changesets above generation `floor`, newest first, in at
/// most two requests: `None` when the walk did not get there.
fn above(
    client: &Client,
    from: &ChangesetId,
    floor: u64,
    first: u32,
    most: u64,
) -> Result<Option<Vec<LogSummaryEntry>>> {
    let mut out = Vec::new();
    let mut q = LogQuery {
        limit: Some(first),
        ..Default::default()
    };
    for page in 0..2 {
        let resp = client.log_summary(from, &q)?;
        for e in resp.entries {
            if e.generation <= floor {
                return Ok(Some(out));
            }
            out.push(e);
        }
        let Some(next) = resp.next else {
            return Ok(Some(out));
        };
        if page == 1 {
            break;
        }
        let newest = out.first().map_or(floor, |e| e.generation);
        // One entry more than `most`, to see the floor below that many.
        let left = (newest.saturating_sub(floor) + 64).min(most) + 1;
        let Ok(left) = u32::try_from(left.saturating_sub(out.len() as u64).max(1)) else {
            break;
        };
        q = LogQuery {
            limit: Some(left),
            after: Some(next),
            ..Default::default()
        };
    }
    Ok(None)
}

/// Check `tip`'s branch against `head`'s target, whose plain merge base is
/// `base`. Reads two logs; only when the target holds an equal tree does it
/// read diffs and file contents.
pub fn check(client: &Client, tip: ChangesetId, head: ChangesetId, base: ChangesetId) -> Outcome {
    match check_inner(client, tip, head, base) {
        Ok(o) => o,
        Err(e) => Outcome::Unchecked(format!(
            "could not check for a squash of this branch on the target ({}); going on",
            one_line(e.message())
        )),
    }
}

fn check_inner(
    client: &Client,
    tip: ChangesetId,
    head: ChangesetId,
    base: ChangesetId,
) -> Result<Outcome> {
    let unchecked = || {
        Outcome::Unchecked(
            "could not check for a squash of this branch on the target (too much history \
             since their merge base); going on"
                .into(),
        )
    };
    // The base is in the branch's own log, with its generation and tree,
    // so it costs no request of its own.
    let q = LogQuery {
        limit: Some(BRANCH_PAGE),
        ..Default::default()
    };
    let mut branch = client.log_summary(&tip, &q)?.entries;
    let Some(at) = branch.iter().position(|e| e.id == base) else {
        return Ok(unchecked());
    };
    let (floor, base_tree) = (branch[at].generation, branch[at].root_tree);
    branch.retain(|e| e.generation > floor);
    let Some(target) = above(client, &head, floor, TARGET_FIRST_PAGE, TARGET_MAX)? else {
        return Ok(unchecked());
    };
    let (squash, held) = match find_pair(base_tree, &target, &branch) {
        Pair::None => return Ok(Outcome::Clear),
        Pair::Ambiguous => return Ok(Outcome::Ambiguous),
        Pair::One { squash, held } => (squash, held),
    };
    let before = client.diff(Some(&base), &held, None)?.entries;
    let since: HashMap<String, Option<Hash>> = client
        .diff(Some(&held), &tip, None)?
        .entries
        .into_iter()
        .map(|e| (e.path.to_string(), e.new.map(|f| f.content)))
        .collect();
    // A path the target holds as P has it (the target reverted it since)
    // takes the branch's side in the merge, so nothing of it is lost.
    let on_target: HashSet<String> = client
        .diff(Some(&base), &head, None)?
        .entries
        .into_iter()
        .map(|e| e.path.to_string())
        .collect();
    let mut paths = Vec::new();
    for (n, e) in before
        .iter()
        .filter(|e| since.contains_key(e.path.as_str()) && on_target.contains(e.path.as_str()))
        .enumerate()
    {
        let at_tip = since[e.path.as_str()];
        let risky = n >= COMPARED_PATHS || {
            let read = |h: Option<Hash>| h.map(|h| client.get_blob(&h)).transpose();
            let (p, c, t) = (
                read(e.old.as_ref().map(|f| f.content))?,
                read(e.new.as_ref().map(|f| f.content))?,
                read(at_tip)?,
            );
            undoes(p.as_deref(), c.as_deref(), t.as_deref())
        };
        if risky {
            paths.push(e.path.to_string());
        }
    }
    if paths.is_empty() {
        return Ok(Outcome::Clear);
    }
    let held_generation = branch
        .iter()
        .find(|e| e.id == held)
        .map_or(floor, |e| e.generation);
    let landed: HashSet<ChangesetId> = target.iter().map(|e| e.id).collect();
    let after = branch
        .iter()
        .rev()
        .filter(|e| e.generation > held_generation && e.parents.len() == 1)
        .filter(|e| !landed.contains(&e.id))
        .map(|e| e.id)
        .collect();
    Ok(Outcome::Risk {
        squash,
        held,
        paths,
        after,
    })
}

/// The refusal for a [`Outcome::Risk`] or [`Outcome::Ambiguous`]: exit 5,
/// with the way out as commands to copy. `what` is the command's verb
/// ("merging main", "squashing review/x onto main"), `branch` and `target`
/// the names shown.
pub fn refusal(outcome: &Outcome, what: &str, branch: &str, target: &str) -> CliError {
    let (branch, target) = (one_line(branch), one_line(target));
    match outcome {
        Outcome::Risk {
            squash,
            held,
            paths,
            after,
        } => {
            let named: Vec<String> = paths
                .iter()
                .take(NAMED_PATHS)
                .map(|p| one_line(p))
                .collect();
            let more = paths.len().saturating_sub(named.len());
            let list = if more > 0 {
                format!("{} and {more} more", named.join(", "))
            } else {
                named.join(", ")
            };
            let mut steps = vec![format!("leep switch {target} && leep switch -c {branch}-2")];
            steps.extend(after.iter().map(|c| format!("leep cherry-pick {c}")));
            CliError::new(
                ErrorKind::Conflict,
                format!(
                    "{target} already holds {branch} up to {} as {} (one squash); {what} would \
                     bring back what {branch} changed since in {}: {list}. Nothing changed",
                    short(*held),
                    short(*squash),
                    plural(paths.len(), "path"),
                ),
            )
            .with_hint(format!(
                "start a new ref from {target} and copy {branch}'s {} after {}, oldest \
                 first:\n  {}\n\
                 or go on all the same with --against-old-base",
                plural(after.len(), "commit"),
                short(*held),
                steps.join("\n  ")
            ))
        }
        Outcome::Ambiguous => CliError::new(
            ErrorKind::Conflict,
            format!(
                "{target} and {branch} have equal trees in more than one place, with no \
                 pair newest on both: which of {branch}'s commits {target} holds as a squash \
                 cannot be told, and {what} might lose changes. Nothing changed"
            ),
        )
        .with_hint(format!(
            "start a new ref from {target} and cherry-pick {branch}'s own commits that \
             {target} lacks, or go on all the same with --against-old-base"
        )),
        Outcome::Clear | Outcome::Unchecked(_) => {
            CliError::new(ErrorKind::Conflict, format!("{what}: nothing to refuse"))
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn entry(n: u8, generation: u64, tree: u8) -> LogSummaryEntry {
        LogSummaryEntry {
            id: ChangesetId(Hash::of_blob(&[n])),
            parents: vec![],
            author: String::new(),
            timestamp: 0,
            message_first_line: String::new(),
            agent: Default::default(),
            files_changed: 0,
            generation,
            root_tree: Hash::of_blob(&[100 + tree]),
            path_at: None,
            renamed: None,
        }
    }

    fn id(n: u8) -> ChangesetId {
        ChangesetId(Hash::of_blob(&[n]))
    }

    #[test]
    fn the_newest_pair_is_found_and_a_crossing_is_ambiguous() {
        let base = Hash::of_blob(&[100]);
        // Target: squash S (tree 2). Branch: B2 (tree 3), T (tree 2), A1 (tree 1).
        let target = [entry(10, 5, 2)];
        let branch = [entry(3, 4, 3), entry(2, 3, 2), entry(1, 2, 1)];
        assert_eq!(
            find_pair(base, &target, &branch),
            Pair::One {
                squash: id(10),
                held: id(2)
            }
        );
        // A target that reverted back to the base's tree holds nothing.
        assert_eq!(find_pair(base, &[entry(11, 6, 0)], &branch), Pair::None);
        // Two squashes below one branch: the newer pair counts.
        let target = [entry(12, 7, 3), entry(10, 5, 2)];
        assert_eq!(
            find_pair(base, &target, &branch),
            Pair::One {
                squash: id(12),
                held: id(3)
            }
        );
        // Newest on the target pairs with an older branch commit than another
        // match: no pair is newest on both.
        let target = [entry(12, 7, 1), entry(10, 5, 3)];
        assert_eq!(find_pair(base, &target, &branch), Pair::Ambiguous);
        // An empty commit on the branch has its parent's tree: the newer of
        // the two is the one held.
        let branch = [entry(4, 5, 2), entry(2, 3, 2), entry(1, 2, 1)];
        assert_eq!(
            find_pair(base, &[entry(10, 5, 2)], &branch),
            Pair::One {
                squash: id(10),
                held: id(4)
            }
        );
    }

    #[test]
    fn undoing_a_line_or_a_file_is_seen_and_other_edits_are_not() {
        let p = b"l1\nl2\nl3\nl4\nl5\n".as_slice();
        let c = b"l1\na1\nl3\nl4\nl5\n".as_slice();
        // c1: the branch edits other lines of the same file.
        assert!(!undoes(Some(p), Some(c), Some(b"l1\na1\nl3\nl4\nb5\n")));
        // c4: line 2 back as it was.
        assert!(undoes(Some(p), Some(c), Some(b"l1\nl2\nl3\nl4\nb5\n")));
        // The added line deleted, without putting the old one back.
        assert!(undoes(Some(p), Some(c), Some(b"l1\nl3\nl4\nl5\n")));
        // A file added by the squashed branch and deleted after it.
        assert!(undoes(None, Some(b"a\n"), None));
        // Edited further, not undone.
        assert!(!undoes(None, Some(b"a\n"), Some(b"a\nmore\n")));
        // A removed line put back.
        let c = b"l1\nl3\nl4\nl5\n".as_slice();
        assert!(undoes(Some(p), Some(c), Some(b"l1\nl2\nl3\nl4\nl5x\n")));
        // Binary contents cannot be told apart by lines.
        assert!(undoes(Some(b"\xff1"), Some(b"\xff2"), Some(b"\xff3")));
    }
}
