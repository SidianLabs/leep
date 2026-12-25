//! A branch's own commits, as `leep status` counts them: the commits on
//! the base's first-parent chain, from the base down to the first commit
//! the target or `main` already holds. A merge counts as one; what it
//! brings in does not. Worked out from pages of the base's log, which list
//! every ancestor newest first by generation, so the client needs no
//! request per commit.

use std::collections::{HashMap, HashSet};

use leep_core::api::LogSummaryEntry;
use leep_core::ChangesetId;

/// What some pages of a log, from its start, tell of the ancestry of their
/// commits. Exact for every commit above [`History::floor`]: all of a
/// commit's ancestors above it are in the pages, since they are ancestors
/// of the log's start too.
#[derive(Debug, Default)]
pub struct History {
    entries: HashMap<ChangesetId, LogSummaryEntry>,
    /// The lowest generation read; commits at it or below may be missing.
    floor: u64,
    /// The log ended: every ancestor is here.
    complete: bool,
}

impl History {
    /// The pages read so far, in order, and whether the log ended (the last
    /// page held fewer entries than asked).
    pub fn new(entries: Vec<LogSummaryEntry>, complete: bool) -> History {
        let mut h = History::default();
        h.add(entries, complete);
        h
    }

    /// The next page of the same log.
    pub fn add(&mut self, entries: Vec<LogSummaryEntry>, complete: bool) {
        if let Some(last) = entries.last() {
            self.floor = last.generation;
        }
        self.complete = complete;
        self.entries.extend(entries.into_iter().map(|e| (e.id, e)));
    }

    /// The lowest generation read.
    pub fn floor(&self) -> u64 {
        self.floor
    }

    pub fn generation(&self, id: ChangesetId) -> Option<u64> {
        self.entries.get(&id).map(|e| e.generation)
    }

    /// Whether `id`'s ancestry is known.
    fn known(&self, e: &LogSummaryEntry) -> bool {
        self.complete || e.generation > self.floor
    }
}

/// How many commits of `base`'s first-parent chain come before the first
/// one that is a tip in `held` or an ancestor of one. `held` are the merge
/// bases of `base` with the refs that count as having a commit (the target,
/// `main`): every best common ancestor the server names, so a criss-cross
/// and a squash that holds branch commits count. `None` when the pages end
/// before the walk does: read more and ask again.
///
/// Only the given merge bases are known: given one of two (an older server
/// names only one), a commit the ref holds only through the other is
/// counted as the branch's own.
pub fn own_commits(base: ChangesetId, held: &[ChangesetId], h: &History) -> Option<u64> {
    let mut below: HashSet<ChangesetId> = HashSet::new();
    let mut todo: Vec<ChangesetId> = held.to_vec();
    while let Some(c) = todo.pop() {
        if !below.insert(c) {
            continue;
        }
        if let Some(e) = h.entries.get(&c) {
            todo.extend(e.parents.iter().copied());
        }
    }
    let mut c = base;
    let mut n = 0;
    loop {
        if below.contains(&c) {
            return Some(n);
        }
        let e = h.entries.get(&c)?;
        if !h.known(e) {
            return None;
        }
        n += 1;
        match e.parents.first() {
            Some(p) => c = *p,
            None => return Some(n),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use leep_core::Hash;
    use std::collections::BTreeMap;

    fn id(n: u32) -> ChangesetId {
        ChangesetId(Hash::of_blob(&n.to_be_bytes()))
    }

    /// A history from `(commit, parents)`, newest last; generations are
    /// worked out from the parents.
    fn graph(edges: &[(u32, Vec<u32>)]) -> Vec<LogSummaryEntry> {
        let mut gen: HashMap<u32, u64> = HashMap::new();
        let mut out = Vec::new();
        for (c, ps) in edges {
            let g = ps.iter().map(|p| gen[p]).max().unwrap_or(0) + 1;
            gen.insert(*c, g);
            out.push(LogSummaryEntry {
                id: id(*c),
                parents: ps.iter().map(|p| id(*p)).collect(),
                author: String::new(),
                timestamp: 0,
                message_first_line: String::new(),
                agent: BTreeMap::new(),
                files_changed: 0,
                generation: g,
                root_tree: Hash::of_blob(b""),
                path_at: None,
                renamed: None,
            });
        }
        // As a log answers: newest first by generation, then id.
        out.sort_by_key(|e| std::cmp::Reverse((e.generation, e.id)));
        out
    }

    fn all(edges: &[(u32, Vec<u32>)]) -> History {
        History::new(graph(edges), true)
    }

    /// Main 1..=41; the branch forked at 1 with 100, 101, 102 (its tip on
    /// the target), then two local commits and a merge of main's 41.
    fn merged_main() -> Vec<(u32, Vec<u32>)> {
        let mut e = vec![(1, vec![])];
        e.extend((2..=41).map(|i| (i, vec![i - 1])));
        e.extend([
            (100, vec![1]),
            (101, vec![100]),
            (102, vec![101]),
            (103, vec![102]),
            (104, vec![103]),
            (105, vec![104, 41]),
        ]);
        e
    }

    #[test]
    fn a_merge_of_main_counts_once_and_brings_nothing() {
        let h = all(&merged_main());
        // Target at 102, main at 41: the two local commits and the merge.
        assert_eq!(own_commits(id(105), &[id(102), id(41)], &h), Some(3));
        // Against main alone (no target yet): the whole branch.
        assert_eq!(own_commits(id(105), &[id(41)], &h), Some(6));
    }

    #[test]
    fn a_merge_of_another_branch_counts_once() {
        // main 1-2; review/z forked at 1 with 10, 11; review/x forked at 2
        // with 20, then merged z at 21.
        let h = all(&[
            (1, vec![]),
            (2, vec![1]),
            (10, vec![1]),
            (11, vec![10]),
            (20, vec![2]),
            (21, vec![20, 11]),
        ]);
        assert_eq!(own_commits(id(21), &[id(2)], &h), Some(2));
    }

    #[test]
    fn a_rebased_commit_is_the_only_own_one() {
        // Main 1-4; the branch's commit replayed onto 4 as 9.
        let h = all(&[
            (1, vec![]),
            (2, vec![1]),
            (3, vec![2]),
            (4, vec![3]),
            (9, vec![4]),
        ]);
        // Merge base with the old target copy is 1, with main 4.
        assert_eq!(own_commits(id(9), &[id(1), id(4)], &h), Some(1));
        // The base is main's head: nothing of its own.
        assert_eq!(own_commits(id(4), &[id(1), id(4)], &h), Some(0));
    }

    #[test]
    fn a_short_page_says_it_cannot_tell() {
        let edges = merged_main();
        let entries = graph(&edges);
        // The first 5 entries: 105 (gen 42) down to main's 38..41; the
        // chain's 104 is not among them.
        let h = History::new(entries[..5].to_vec(), false);
        assert_eq!(own_commits(id(105), &[id(102), id(41)], &h), None);
        let mut h = h;
        h.add(entries[5..].to_vec(), true);
        assert_eq!(own_commits(id(105), &[id(102), id(41)], &h), Some(3));
    }

    /// A criss-cross: with both merge bases given, nothing either holds
    /// counts; with only one, as from an older server, the other's commits
    /// do.
    #[test]
    fn a_second_merge_base_is_seen_when_given() {
        // 1; a=2 and b=3 both on 1; target T=4 merges (2, 3); base B=5
        // merges (3, 2) and then 6 on it. Merge bases of 6 and 4: 2 and 3.
        let h = all(&[
            (1, vec![]),
            (2, vec![1]),
            (3, vec![1]),
            (4, vec![2, 3]),
            (5, vec![3, 2]),
            (6, vec![5]),
        ]);
        // Both, in either order: the chain 6, 5 stops at 3.
        assert_eq!(own_commits(id(6), &[id(2), id(3)], &h), Some(2));
        assert_eq!(own_commits(id(6), &[id(3), id(2)], &h), Some(2));
        // Given 2 only, 3 (held by the target through the other base) is
        // counted too, and the walk goes on to 1.
        assert_eq!(own_commits(id(6), &[id(2)], &h), Some(3));
    }

    /// A squash on main holds the branch's first two commits (ADR 0129):
    /// the server names the second as a merge base, and only the commit
    /// made after the squash is the branch's own.
    #[test]
    fn commits_a_squash_holds_are_not_own() {
        // main 1, 2; the branch 10, 11 on 1, squashed onto 2 as 3; then 12
        // on 11. Plain merge base with main: 1; counting squashes: 11.
        let h = all(&[
            (1, vec![]),
            (2, vec![1]),
            (10, vec![1]),
            (11, vec![10]),
            (3, vec![2]),
            (12, vec![11]),
        ]);
        assert_eq!(own_commits(id(12), &[id(1)], &h), Some(3));
        assert_eq!(own_commits(id(12), &[id(1), id(11)], &h), Some(1));
    }
}
