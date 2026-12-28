//! The land fast path (ADR 0066): the leader of a ref's lands remembers
//! which paths the ref's recent changesets wrote, so a land none of whose
//! paths the ref touched since its base is copied onto the head as is,
//! without a three-way merge.
//!
//! The map is a cache of what the ref's history says, keyed by the head it
//! describes; nothing depends on it being there. It is checked against the
//! head every batch attempt reads, and anything it cannot answer (a cold map
//! after a restart or a lost lease, a base older than its window, a base off
//! the ref's first-parent line) goes the slow way, which is the full replay.

use std::collections::{BTreeMap, BTreeSet, HashMap, VecDeque};

use leep_core::{ChangesetId, FileChange, RepoPath, Result};

use crate::Repo;

/// First-parent changesets of the ref the map remembers writes for. A land
/// based further back than this replays the slow way. Both bounds are small
/// under test, so the tests reach them.
pub(crate) const MAP_TIPS: usize = if cfg!(test) { 48 } else { 32_768 };
/// Paths and directories the map holds at most. Past it the map forgets its
/// oldest tips, and what only lands based before them could need.
pub(crate) const MAP_ENTRIES: usize = if cfg!(test) { 600 } else { 1 << 20 };
/// Longest first-parent chain a move is followed down to the head it left;
/// a longer one (a large fast-forward) starts the map again from the new
/// head.
const MAX_TRAIL: usize = 1024;

/// What the slow path makes of a path that both the ref and a land changed
/// since the land's base (ADR 0066). Server configuration only: nothing
/// persisted depends on it.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum ConflictPolicy {
    /// A three-way merge: clean when the sides changed different lines or
    /// made the same change. The default, as before this policy existed.
    #[default]
    Merge,
    /// Any such path is a conflict returned to the client, however it would
    /// merge: the land must be redone on the new head. Lands that touch
    /// nothing in common still land without a merge.
    Strict,
}

impl ConflictPolicy {
    pub fn parse(s: &str) -> Option<ConflictPolicy> {
        match s {
            "merge" => Some(ConflictPolicy::Merge),
            "strict" => Some(ConflictPolicy::Strict),
            _ => None,
        }
    }

    pub fn name(self) -> &'static str {
        match self {
            ConflictPolicy::Merge => "merge",
            ConflictPolicy::Strict => "strict",
        }
    }
}

/// The [`ConflictPolicy`] of each ref: one for every ref, and the refs that
/// are strict whatever it is.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct LandConflicts {
    default: ConflictPolicy,
    strict_refs: BTreeSet<String>,
}

impl LandConflicts {
    pub fn new(default: ConflictPolicy, strict_refs: impl IntoIterator<Item = String>) -> Self {
        LandConflicts {
            default,
            strict_refs: strict_refs.into_iter().collect(),
        }
    }

    /// Strict on every ref.
    pub fn strict() -> Self {
        Self::new(ConflictPolicy::Strict, [])
    }

    pub fn for_ref(&self, target_ref: &str) -> ConflictPolicy {
        if self.strict_refs.contains(target_ref) {
            ConflictPolicy::Strict
        } else {
            self.default
        }
    }
}

/// Why a land took the path it took, for `leep_land_fast_map_total`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Lookup {
    /// The base is a tip the map knows, and the land is disjoint.
    Hit,
    /// The base is known, and the land writes where the ref wrote since.
    Overlap,
    /// The map does not reach the base: it started at a later head.
    Cold,
    /// The base is older than the map's window.
    Window,
    /// Not a land the fast path takes: no base on the ref's first-parent
    /// line (a root changeset, or a stack on a landed copy of its own).
    Ineligible,
}

impl Lookup {
    pub(crate) fn label(self) -> &'static str {
        match self {
            Lookup::Hit => "hit",
            Lookup::Overlap => "overlap",
            Lookup::Cold => "cold",
            Lookup::Window => "window",
            Lookup::Ineligible => "ineligible",
        }
    }

    pub(crate) fn record(self) {
        metrics::counter!("leep_land_fast_map_total", "result" => self.label()).increment(1);
    }
}

/// For the first-parent line of one ref ending at `head`: the sequence
/// number of each tip, the newest tip that wrote each path, and the newest
/// tip that wrote below each directory.
#[derive(Default)]
pub(crate) struct WriteMap {
    /// The head this map describes; `None` before it is seeded.
    head: Option<ChangesetId>,
    tips: HashMap<ChangesetId, u64>,
    /// Tips oldest first, for eviction.
    order: VecDeque<ChangesetId>,
    next: u64,
    /// Tips were evicted since the map was last seeded.
    evicted: bool,
    paths: HashMap<Box<str>, u64>,
    /// Directories (never the root) by the newest write strictly below them.
    dirs: HashMap<Box<str>, u64>,
}

impl WriteMap {
    pub(crate) fn head(&self) -> Option<ChangesetId> {
        self.head
    }

    /// Make the map describe `start`, the head a batch attempt read: kept
    /// when it already does (a head names its whole history), otherwise
    /// started again with `start` as its only tip.
    pub(crate) fn sync(&mut self, start: Option<ChangesetId>) {
        if self.head == start && start.is_some() {
            return;
        }
        if self.head.is_some() {
            metrics::counter!("leep_land_fast_map_resets_total").increment(1);
        }
        self.reset(start);
    }

    fn reset(&mut self, head: Option<ChangesetId>) {
        *self = WriteMap::default();
        if let Some(h) = head {
            self.head = Some(h);
            self.tips.insert(h, 0);
            self.order.push_back(h);
            self.next = 1;
        }
    }

    /// The sequence number of `base` when the map knows it as a tip.
    pub(crate) fn base(&self, base: ChangesetId) -> std::result::Result<u64, Lookup> {
        match self.tips.get(&base) {
            Some(&s) => Ok(s),
            None if self.evicted => Err(Lookup::Window),
            None => Err(Lookup::Cold),
        }
    }

    /// Whether a change at `path` may meet something the ref wrote after
    /// tip `since`: the same path, a file where one of its directories is,
    /// or anything below it.
    pub(crate) fn touched_since(&self, since: u64, path: &str) -> bool {
        let after = |m: &HashMap<Box<str>, u64>, k: &str| m.get(k).is_some_and(|&s| s > since);
        if after(&self.paths, path) || after(&self.dirs, path) {
            return true;
        }
        path.match_indices('/')
            .any(|(i, _)| after(&self.paths, &path[..i]))
    }

    /// Append `tip`, a child of the head on its first-parent line, which
    /// wrote `paths` relative to it.
    fn push<'a>(&mut self, tip: ChangesetId, paths: impl Iterator<Item = &'a RepoPath>) {
        let seq = self.next;
        self.next += 1;
        for p in paths {
            let s = p.as_str();
            self.paths.insert(s.into(), seq);
            for (i, _) in s.match_indices('/') {
                self.dirs.insert(s[..i].into(), seq);
            }
        }
        self.tips.insert(tip, seq);
        self.order.push_back(tip);
        self.head = Some(tip);
    }

    /// Keep the map within [`MAP_TIPS`] and [`MAP_ENTRIES`]. Past the second,
    /// the oldest tips go until half of it is left, so that the lands based
    /// on the newer ones still find them.
    fn trim(&mut self) {
        while self.order.len() > MAP_TIPS {
            self.drop_oldest_tip();
        }
        let held = self.paths.len() + self.dirs.len();
        if held <= MAP_ENTRIES {
            return;
        }
        // At most half of the entries are newer than `floor`.
        let mut seqs: Vec<u64> = self
            .paths
            .values()
            .chain(self.dirs.values())
            .copied()
            .collect();
        let (_, floor, _) = seqs.select_nth_unstable(held - MAP_ENTRIES / 2 - 1);
        let floor = *floor;
        // The newest tip is the head, which stays.
        while self.order.len() > 1 && self.oldest_tip() < floor {
            self.drop_oldest_tip();
        }
        // A land the map can answer is based on a tip it still holds, so a
        // write at or before the oldest tip never blocks one.
        let floor = self.oldest_tip();
        self.paths.retain(|_, s| *s > floor);
        self.dirs.retain(|_, s| *s > floor);
    }

    /// The oldest tip's sequence number.
    fn oldest_tip(&self) -> u64 {
        let oldest = self.order.front().and_then(|t| self.tips.get(t));
        oldest.copied().unwrap_or(0)
    }

    fn drop_oldest_tip(&mut self) {
        if let Some(old) = self.order.pop_front() {
            self.tips.remove(&old);
            self.evicted = true;
        }
    }

    /// Entries held, for tests of the bounds.
    #[cfg(test)]
    pub(crate) fn entries(&self) -> usize {
        self.paths.len() + self.dirs.len()
    }

    #[cfg(test)]
    pub(crate) fn tips(&self) -> usize {
        self.order.len()
    }
}

impl Repo {
    /// Bring `map` from `from` to `to`, a move of the ref a batch just made:
    /// the first-parent chain from `to` down to `from` is appended, each
    /// with the paths its changes name. A chain that does not reach `from`
    /// in [`MAX_TRAIL`] steps starts the map again at `to`.
    ///
    /// A failed read starts the map again at `to` too: the map is only ever
    /// less warm for it, never wrong.
    pub(crate) async fn follow_move(
        &self,
        map: &mut WriteMap,
        from: Option<ChangesetId>,
        to: ChangesetId,
    ) {
        if self.chain_to(map, from, to).await.is_err() {
            map.reset(Some(to));
        }
    }

    async fn chain_to(
        &self,
        map: &mut WriteMap,
        from: Option<ChangesetId>,
        to: ChangesetId,
    ) -> Result<()> {
        let mut chain = Vec::new();
        let mut cur = to;
        let reached = loop {
            if Some(cur) == from {
                break true;
            }
            if chain.len() >= MAX_TRAIL || from.is_none() {
                break false;
            }
            let cs = self.get_changeset(cur).await?;
            let parent = cs.parents.first().copied();
            chain.push((cur, cs.changes));
            match parent {
                Some(p) => cur = p,
                None => break false,
            }
        };
        if !reached || map.head != from {
            map.reset(Some(to));
            return Ok(());
        }
        for (id, changes) in chain.iter().rev() {
            map.push(*id, changes.keys());
        }
        map.trim();
        Ok(())
    }

    /// `changes` (relative to `parent`) less the modifies that leave the
    /// file as `parent` has it: what a three-way merge of a land nothing
    /// else touched gives, since the tree diff it starts from omits them.
    pub(crate) async fn effective_changes(
        &self,
        parent: ChangesetId,
        changes: &BTreeMap<RepoPath, FileChange>,
    ) -> Result<BTreeMap<RepoPath, FileChange>> {
        let modified: Vec<&RepoPath> = changes
            .iter()
            .filter(|(_, c)| matches!(c, FileChange::Modify { .. }))
            .map(|(p, _)| p)
            .collect();
        if modified.is_empty() {
            return Ok(changes.clone());
        }
        let had = self
            .files_at(self.root_tree(parent).await?, &modified)
            .await?;
        Ok(changes
            .iter()
            .filter(|(p, c)| match c {
                FileChange::Modify { content, kind, .. } => !matches!(
                    had.get(*p),
                    Some(Some(i)) if i.content == *content && i.kind == *kind
                ),
                FileChange::Delete => true,
            })
            .map(|(p, c)| (p.clone(), c.clone()))
            .collect())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Whether `write` meets a change at `path`, as `touched_since` has it.
    fn meets(write: &str, path: &str) -> bool {
        let below = |a: &str, b: &str| a.strip_prefix(b).is_some_and(|r| r.starts_with('/'));
        write == path || below(write, path) || below(path, write)
    }

    /// Whatever the map forgets, it is bounded, keeps the head, and answers
    /// for each tip it still knows as the whole history would, whether one
    /// tip or several went in before it was trimmed.
    #[test]
    fn a_trimmed_map_answers_as_the_whole_history_would() {
        for seed in 0..20u64 {
            let mut x = seed + 1;
            let mut rnd = |n: u64| {
                x ^= x << 13;
                x ^= x >> 7;
                x ^= x << 17;
                x % n
            };
            let id = |i: usize| ChangesetId(leep_core::Hash::of_blob(&i.to_le_bytes()));
            let mut map = WriteMap::default();
            map.sync(Some(id(0)));
            let mut history: Vec<Vec<RepoPath>> = vec![Vec::new()];
            for i in 1..150 {
                // Now and then one that is over the bound by itself.
                let files = if rnd(60) == 0 { 700 } else { 1 + rnd(20) };
                let paths: Vec<RepoPath> = (0..files)
                    .map(|_| match rnd(4) {
                        0 => format!("a{}", rnd(9)),
                        1 => format!("a{}/b{}", rnd(9), rnd(30)),
                        _ => format!("d{}/e{}/f{}", rnd(40), rnd(9), rnd(90)),
                    })
                    .map(|p| RepoPath::new(&p).unwrap())
                    .collect();
                map.push(id(i), paths.iter());
                history.push(paths);
                // A move is followed whole before one trim, so now and then
                // several tips go in first, as a fast-forward pushes them.
                if i < 149 && rnd(3) != 0 {
                    continue;
                }
                map.trim();
                assert!(map.entries() <= MAP_ENTRIES && map.tips() <= MAP_TIPS);
                assert_eq!(map.head(), Some(id(i)));
                let held = map.tips();
                for t in 0..=i {
                    let base = map.base(id(t));
                    assert_eq!(base.is_ok(), t + held > i, "tip {t} of {i}, {held} held");
                    let Ok(since) = base else { continue };
                    for _ in 0..4 {
                        let path = match rnd(3) {
                            0 => format!("a{}", rnd(9)),
                            1 => format!("d{}", rnd(40)),
                            _ => format!("d{}/e{}/f{}", rnd(40), rnd(9), rnd(90)),
                        };
                        let written = history[t + 1..].iter().flatten();
                        let want = written.clone().any(|w| meets(w.as_str(), &path));
                        assert_eq!(map.touched_since(since, &path), want, "{path} since {t}");
                    }
                }
            }
        }
    }
}
