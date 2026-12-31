//! Blame across merges and renames (ADR 0065).
//!
//! A first-parent walk ([`Repo::walk_chain`]) finds the changers of one path
//! down one chain. At a merge that changed the file, the lines its first
//! parent does not explain may come unchanged from another parent; at the
//! changeset that created the path, the file may have been renamed from a
//! file of its first parent. Each such parent starts another walk, which
//! stops where it meets a changer an earlier walk found, so the walks
//! together form one graph of file versions, every version linked to the
//! versions it was made from. The graph is replayed oldest first: a version
//! takes the credit of its first parent's (or rename source's) lines that a
//! diff keeps, then of each other parent's in order for the lines still
//! unexplained, and credits the rest to itself, as `git blame` passes blame
//! to parents.
//!
//! Walks start oldest first (by the generation of the changeset they start
//! from), and the blame at each walk's start is cached once it is complete,
//! so a blame that stops at [`FOLLOW_WALKS`] leaves the oldest part of the
//! graph cached and the next request starts its walks above it.
//!
//! A long replay also leaves checkpoints (ADR 0078): every so many versions
//! on the blamed changeset's first-parent line, the complete blame there is
//! cached as that changer's blame, so a blame cut short (a restart, or one
//! computed inline whose request was dropped) walks and replays only above
//! the newest checkpoint next time, instead of from the file's creation.

use std::cmp::{Ordering, Reverse};
use std::collections::{BinaryHeap, HashMap, HashSet};
use std::future::Future;
use std::ops::Range;
use std::pin::Pin;
use std::sync::Arc;
use std::task::Poll;

use bytes::Bytes;
use leep_core::api::{BlameCut, BlameLine, FileInfo};
use leep_core::rename::RenameOptions;
use leep_core::{ChangesetId, Error, FileChange, Hash, RepoPath, Result};
use similar::DiffTag;

use crate::blame::{
    apply_base, cache_key, diff_pairs, split_lines, strip_eol, BlameLimits, CachedBlame, Cuts, End,
    Found, Ops, CONTENT_BATCH, CONTENT_BYTES, KIND,
};
use crate::derived::{decode_u64, DerivedKind, HistoryTree, LastMerge};
use crate::indexing::bounded::{newest_indexed, Bounded};
use crate::Repo;

/// Walks one blame starts below merges and renames, at most. Past this the
/// newest merges not yet followed keep the lines they brought in, and the
/// answer is not cached; the complete blames at the starts of the walks
/// done are, so a later request starts at most this many walks above them.
pub(crate) const FOLLOW_WALKS: usize = 1024;

/// Walks run at once. Each is a first-parent walk with its own batched
/// reads; most stop after a few steps, at a changer another walk found.
const WALKS_IN_FLIGHT: usize = 16;

/// The versions of a file a blame is made of, and how they derive.
pub(crate) struct Graph {
    pub(crate) nodes: Vec<Node>,
    /// The version at the changeset blamed.
    pub(crate) top: usize,
    /// The newest changer of the file on the blamed changeset's first-parent
    /// chain, whose blame is the same.
    pub(crate) latest: Option<ChangesetId>,
    pub(crate) examined: usize,
    /// Walks started below merges and renames.
    pub(crate) walks: usize,
    /// Cache the complete blames at the walks' starts.
    cache: bool,
    /// Where walks started, by the version they reached: their blames are
    /// cached there once complete.
    starts: Vec<(ChangesetId, usize)>,
    /// Versions replayed between checkpoints (0: none); see
    /// [`Repo::replay_graph`].
    checkpoint_every: usize,
    /// Where the walks stopped following the file.
    unfollowed: Unfollowed,
    /// What the costliest window of the replay may hold, texts and diffs
    /// ([`Estimate::window`]); each window's diffs run in groups that fit
    /// what its texts leave of it, at least one pair at a time.
    pub(crate) diff_room: u64,
    /// The replay's windows, planned once for the estimate and the replay.
    plan: std::sync::OnceLock<(ReplayLimits, Vec<Window>)>,
}

/// [`Graph::estimate`]'s answer.
#[derive(Clone, Copy, Debug)]
pub(crate) struct Estimate {
    /// About the most the replay holds at once.
    pub(crate) total: u64,
    /// Of that, the costliest window's texts and diffs.
    pub(crate) window: u64,
}

/// Where a blame stopped following the file's history, by why: the parents
/// whose history a bound kept it from walking, and the changesets whose
/// version is past the [`BlameLimits`].
#[derive(Default)]
pub(crate) struct Unfollowed {
    walk: Vec<ChangesetId>,
    large: Vec<ChangesetId>,
}

impl Unfollowed {
    /// The cut an answer reports: `too_large` if any version was, as
    /// asking again does not change it, else `walk_limit`; its changesets
    /// sorted, the first [`BlameCut::MOST_AT`]. Both are sets, so the
    /// report does not depend on the order of the walks or the windows.
    fn report(self) -> BlameCut {
        let (reason, mut at) = if self.large.is_empty() {
            (BlameCut::WALK_LIMIT, self.walk)
        } else {
            (BlameCut::TOO_LARGE, self.large)
        };
        at.sort_unstable();
        at.dedup();
        at.truncate(BlameCut::MOST_AT);
        BlameCut {
            reason: reason.to_string(),
            at,
        }
    }
}

/// Why a version was not followed.
#[derive(Clone, Copy)]
enum Why {
    Walk,
    Large,
}

/// What [`Repo::replay_graph`] did besides the blame.
pub(crate) struct ReplayStats {
    /// No bound cut the blame or anything it is made from.
    pub(crate) complete: bool,
    /// Versions diffed, not counting cached blames.
    pub(crate) replayed: usize,
    /// Checkpoints written.
    pub(crate) checkpoints: usize,
    /// Where it stopped following the file; `None` when `complete`.
    pub(crate) cut: Option<BlameCut>,
    /// Versions whose text or credits were kept from one window to the
    /// next at once, at most: versions still to be made from, merges'
    /// versions and merges' accumulators.
    #[cfg_attr(not(test), allow(dead_code))]
    pub(crate) most_held: usize,
    /// Groups the diffs of one window ran in, at most (see
    /// [`Graph::diff_room`]).
    #[cfg_attr(not(test), allow(dead_code))]
    pub(crate) most_groups: usize,
}

/// A changer's version of the file, or a cached blame.
pub(crate) struct Node {
    pub(crate) cs: ChangesetId,
    pub(crate) info: FileInfo,
    /// Orders the replay: a version's sources are its ancestors' versions,
    /// with lower generations. 0 for a cached blame, which has no sources.
    pub(crate) generation: u64,
    cached: Option<CachedBlame>,
    /// The version at the first parent, or the rename source there.
    pub(crate) base: Option<usize>,
    /// `base` is a rename source.
    pub(crate) renamed: bool,
    /// The versions at other parents, by parent number.
    pub(crate) sides: Vec<(usize, usize)>,
    /// The bounded handle (ADR 0058) the walk that found it ran on.
    bounded: Option<Arc<Bounded>>,
    /// A merge or rename of this version, or the version it was made from,
    /// was not followed (a bound was hit, or it is past the limits): its
    /// blame, and every blame made from it, is incomplete.
    pub(crate) cut: bool,
}

/// Where a walk's first version goes.
#[derive(Clone, Copy)]
enum Slot {
    Top,
    Renamed(usize),
    Side(usize, usize),
}

/// A walk to start: down `at`'s first parents, where the file is `info`.
struct Want {
    at: ChangesetId,
    path: RepoPath,
    info: FileInfo,
    bounded: Option<Arc<Bounded>>,
    /// Down a merged branch: a bounded blame (ADR 0058) gives the walk its
    /// own bounds when it starts ([`Repo::side_bounds`]).
    side: bool,
    slot: Slot,
}

/// A queued [`Want`], popped oldest first: by the generation of `at`, then
/// in the order queued.
struct Queued {
    generation: u64,
    seq: usize,
    want: Want,
}

impl Queued {
    fn key(&self) -> (Reverse<u64>, Reverse<usize>) {
        (Reverse(self.generation), Reverse(self.seq))
    }
}

impl PartialEq for Queued {
    fn eq(&self, other: &Self) -> bool {
        self.key() == other.key()
    }
}

impl Eq for Queued {}

impl PartialOrd for Queued {
    fn partial_cmp(&self, other: &Self) -> Option<Ordering> {
        Some(self.cmp(other))
    }
}

impl Ord for Queued {
    fn cmp(&self, other: &Self) -> Ordering {
        self.key().cmp(&other.key())
    }
}

/// The walks still to start.
#[derive(Default)]
struct Queue {
    heap: BinaryHeap<Queued>,
    seq: usize,
}

impl Queue {
    fn push(&mut self, generation: u64, want: Want) {
        self.seq += 1;
        self.heap.push(Queued {
            generation,
            seq: self.seq,
            want,
        });
    }
}

#[derive(Default)]
struct Builder {
    nodes: Vec<Node>,
    /// Changer versions by (changeset, path).
    changers: HashMap<(ChangesetId, RepoPath), usize>,
    /// The same, as the sets walks stop at, by path.
    stop_at: HashMap<RepoPath, Arc<HashSet<ChangesetId>>>,
    /// Walks done, by where they started.
    starts: HashMap<(ChangesetId, RepoPath), usize>,
    top: Option<usize>,
    latest: Option<ChangesetId>,
    examined: usize,
    walks: usize,
    /// Where walks below merges and renames started, and their versions.
    walked: Vec<(ChangesetId, usize)>,
    limits: BlameLimits,
    unfollowed: Unfollowed,
}

impl Builder {
    /// `slot` is not followed, for `why`, at `at`.
    fn cut(&mut self, slot: Slot, why: Why, at: ChangesetId) {
        match slot {
            Slot::Top => {}
            Slot::Renamed(to) | Slot::Side(to, _) => self.nodes[to].cut = true,
        }
        self.note(why, at);
    }

    fn note(&mut self, why: Why, at: ChangesetId) {
        match why {
            Why::Walk => self.unfollowed.walk.push(at),
            Why::Large => self.unfollowed.large.push(at),
        }
    }

    /// A walk for `slot` met `x`, whose version is past the byte limit,
    /// below `prev` (the version made from it) or first: the walk stops
    /// there.
    fn stop_large(&mut self, slot: Slot, prev: Option<usize>, x: ChangesetId) {
        match prev {
            Some(p) => {
                self.nodes[p].cut = true;
                self.note(Why::Large, x);
            }
            None => self.cut(slot, Why::Large, x),
        }
    }

    fn attach(&mut self, slot: Slot, n: usize) {
        match slot {
            Slot::Top => self.top = Some(n),
            Slot::Renamed(to) => {
                self.nodes[to].base = Some(n);
                self.nodes[to].renamed = true;
            }
            Slot::Side(to, k) => self.nodes[to].sides.push((k, n)),
        }
    }

    fn add(&mut self, path: &RepoPath, node: Node) -> usize {
        let n = self.nodes.len();
        self.changers.insert((node.cs, path.clone()), n);
        Arc::make_mut(self.stop_at.entry(path.clone()).or_default()).insert(node.cs);
        self.nodes.push(node);
        n
    }

    /// Add what one walk found; returns the new changer versions.
    fn add_walk(&mut self, w: Want, found: Found) -> Result<Vec<usize>> {
        let Found {
            chain,
            end,
            examined,
        } = found;
        self.examined += examined;
        if matches!(w.slot, Slot::Top) {
            self.latest = chain.first().map(|(c, _)| *c);
        }
        let mut fresh = Vec::new();
        let mut first: Option<usize> = None;
        let mut prev: Option<usize> = None;
        let mut link = |b: &mut Builder, n: usize, prev: Option<usize>| match prev {
            Some(p) => b.nodes[p].base = Some(n),
            None => first = Some(n),
        };
        let mut met = false;
        // Stopped at a version past the limits.
        let mut stopped = false;
        for (x, info) in chain {
            // A walk of the same batch found the rest.
            if let Some(&n) = self.changers.get(&(x, w.path.clone())) {
                link(self, n, prev);
                met = true;
                break;
            }
            if self.limits.too_many_bytes(info.size) {
                self.stop_large(w.slot, prev, x);
                (met, stopped) = (true, true);
                break;
            }
            let n = self.add(
                &w.path,
                Node {
                    cs: x,
                    info,
                    generation: 0,
                    cached: None,
                    base: None,
                    renamed: false,
                    sides: Vec::new(),
                    bounded: w.bounded.clone(),
                    cut: false,
                },
            );
            fresh.push(n);
            link(self, n, prev);
            prev = Some(n);
        }
        if !met {
            let below = match end {
                End::Start => None,
                End::Known(x) => {
                    Some(*self.changers.get(&(x, w.path.clone())).ok_or_else(|| {
                        Error::Other(format!("blame walk stopped at unknown changer {x}"))
                    })?)
                }
                End::Cached(x, blame, info) => match self.changers.get(&(x, w.path.clone())) {
                    Some(&n) => Some(n),
                    None if self.limits.too_many_bytes(info.size) => {
                        self.stop_large(w.slot, prev, x);
                        stopped = true;
                        None
                    }
                    None => Some(self.add(
                        &w.path,
                        Node {
                            cs: x,
                            info,
                            generation: 0,
                            cached: Some(blame),
                            base: None,
                            renamed: false,
                            sides: Vec::new(),
                            bounded: None,
                            cut: false,
                        },
                    )),
                },
            };
            if let Some(n) = below {
                link(self, n, prev);
            }
        }
        if first.is_none() && stopped && !matches!(w.slot, Slot::Top) {
            // Its first version is past the limits: nothing to attach.
            return Ok(fresh);
        }
        let first = first.ok_or_else(|| {
            Error::Other(format!(
                "blame walk of {} from {} found no version",
                w.path, w.at
            ))
        })?;
        if !matches!(w.slot, Slot::Top) {
            self.walked.push((w.at, first));
        }
        self.starts.insert((w.at, w.path), first);
        self.attach(w.slot, first);
        Ok(fresh)
    }
}

/// What [`Repo::replay_graph`] gives: a cached blame as it was stored, or
/// a new one.
pub(crate) enum Replayed {
    Cached(CachedBlame),
    Fresh(CachedBlame),
}

/// A replayed version's credits, kept for the versions made from it. Its
/// text is kept apart, within a budget ([`ReplayLimits::texts`]).
struct Held {
    /// The credit of each line, or its path if it is not UTF-8.
    state: std::result::Result<Vec<Credit>, RepoPath>,
    /// Versions still to be made from it.
    left: usize,
}

impl Held {
    /// A good version of this window, before it is replayed.
    fn placeholder(left: usize) -> Held {
        Held {
            state: Ok(Vec::new()),
            left,
        }
    }
}

/// Whether version `d`, replayed before the one being judged, is UTF-8.
fn good(bad: &HashMap<usize, RepoPath>, held: &HashMap<usize, Held>, d: usize) -> bool {
    !bad.contains_key(&d) && held[&d].state.is_ok()
}

impl Repo {
    fn with_bounded_opt(&self, b: Option<Arc<Bounded>>) -> Repo {
        let mut r = self.clone();
        r.bounded = b;
        r
    }

    /// The versions blame of `path` at `id` (where the file is `tip`) is
    /// made of: the first-parent walk from `id`, and the walks below the
    /// merges and renames it and they find, breadth first.
    pub(crate) async fn blame_graph(
        &self,
        id: ChangesetId,
        tip: FileInfo,
        path: &RepoPath,
        cuts: Option<Cuts>,
        cache: bool,
        most_walks: usize,
    ) -> Result<Graph> {
        let mut b = Builder {
            limits: self.blame_limits,
            ..Default::default()
        };
        let mut queue = Queue::default();
        queue.push(
            u64::MAX,
            Want {
                at: id,
                path: path.clone(),
                info: tip,
                bounded: self.bounded.clone(),
                side: false,
                slot: Slot::Top,
            },
        );
        while !queue.heap.is_empty() {
            let mut batch: Vec<Want> = Vec::new();
            while batch.len() < WALKS_IN_FLIGHT {
                let Some(Queued { want: w, .. }) = queue.heap.pop() else {
                    break;
                };
                let key = (w.at, w.path.clone());
                if let Some(&n) = b.starts.get(&key).or_else(|| b.changers.get(&key)) {
                    b.attach(w.slot, n);
                    continue;
                }
                // Checked before a cached blame there is used, which would
                // still be compared with the version made from it.
                if !matches!(w.slot, Slot::Top) && b.limits.too_many_bytes(w.info.size) {
                    b.cut(w.slot, Why::Large, w.at);
                    continue;
                }
                batch.push(w);
            }
            // A complete blame cached at a walk's start (by an earlier
            // request that stopped at its bounds) needs no walk.
            let below: Vec<usize> = (0..batch.len())
                .filter(|&i| !matches!(batch[i].slot, Slot::Top))
                .collect();
            let mut hits: Vec<Option<CachedBlame>> = vec![None; batch.len()];
            if cache && !below.is_empty() {
                let keys: Vec<Hash> = below
                    .iter()
                    .map(|&i| cache_key(batch[i].at, &batch[i].path))
                    .collect();
                let found = self.meta().get_derived_many(KIND, &keys).await?;
                for (&i, v) in below.iter().zip(found) {
                    if let Some(v) = v {
                        hits[i] = Some(postcard::from_bytes(&v)?);
                    }
                }
            }
            let mut walk: Vec<Want> = Vec::new();
            for (w, hit) in batch.into_iter().zip(hits) {
                if let Some(blame) = hit {
                    let n = b.nodes.len();
                    b.nodes.push(Node {
                        cs: w.at,
                        info: w.info,
                        generation: 0,
                        cached: Some(blame),
                        base: None,
                        renamed: false,
                        sides: Vec::new(),
                        bounded: None,
                        cut: false,
                    });
                    b.starts.insert((w.at, w.path), n);
                    b.attach(w.slot, n);
                    continue;
                }
                if !matches!(w.slot, Slot::Top) {
                    if b.walks >= most_walks {
                        b.cut(w.slot, Why::Walk, w.at);
                        continue;
                    }
                    b.walks += 1;
                }
                let mut w = w;
                if w.side && self.bounded.is_some() {
                    match self.side_bounds(w.at).await? {
                        Some(bounds) => w.bounded = Some(bounds),
                        None => {
                            b.cut(w.slot, Why::Walk, w.at);
                            continue;
                        }
                    }
                }
                walk.push(w);
            }
            let walks = walk.iter().map(|w| {
                let repo = self.with_bounded_opt(w.bounded.clone());
                let stop = b.stop_at.get(&w.path).cloned().unwrap_or_default();
                let (at, info, path) = (w.at, w.info.clone(), w.path.clone());
                async move { repo.walk_chain(at, info, &path, cuts, cache, stop).await }
            });
            let found = futures_util::future::try_join_all(walks).await?;
            let mut fresh = Vec::new();
            for (w, f) in walk.into_iter().zip(found) {
                fresh.extend(b.add_walk(w, f)?);
            }
            self.follow(&mut b, &fresh, &mut queue).await?;
        }
        let top = b.top.expect("the top walk attaches");
        Ok(Graph {
            nodes: b.nodes,
            top,
            latest: b.latest,
            examined: b.examined,
            walks: b.walks,
            cache,
            starts: b.walked,
            checkpoint_every: self.blame_checkpoint_every,
            unfollowed: b.unfollowed,
            diff_room: u64::MAX,
            plan: std::sync::OnceLock::new(),
        })
    }

    /// Queue the walks below the new versions `fresh`: at each merge, from
    /// every other parent whose version of the file differs from the first
    /// parent's; at a version that created the path, from the rename
    /// source in its first parent, if any.
    async fn follow(&self, b: &mut Builder, fresh: &[usize], queue: &mut Queue) -> Result<()> {
        if fresh.is_empty() {
            return Ok(());
        }
        let ids: Vec<ChangesetId> = fresh.iter().map(|&n| b.nodes[n].cs).collect();
        let gens =
            futures_util::future::try_join_all(ids.iter().map(|&c| self.generation(c))).await?;
        // Merges are rare: `last_merge-v1` tells them apart without reading
        // every changer, and a missing row only costs a changeset read.
        let keys: Vec<Hash> = ids.iter().map(|c| c.0).collect();
        let merges = self.meta().get_derived_many(LastMerge::NAME, &keys).await?;
        let mut read: Vec<usize> = Vec::new();
        for (i, &n) in fresh.iter().enumerate() {
            b.nodes[n].generation = gens[i];
            let merge = match merges.get(i).cloned().flatten() {
                Some(v) => decode_u64(&v)? == gens[i],
                None => true,
            };
            if merge || b.nodes[n].base.is_none() {
                read.push(n);
            }
        }
        if read.is_empty() {
            return Ok(());
        }
        let ids: Vec<ChangesetId> = read.iter().map(|&n| b.nodes[n].cs).collect();
        let changesets = self.meta().get_changesets(&ids).await?;
        if changesets.len() != ids.len() {
            return Err(Error::Storage(format!(
                "get_changesets answered {} of {} changesets",
                changesets.len(),
                ids.len()
            )));
        }
        let mut sides: Vec<(usize, usize, ChangesetId)> = Vec::new();
        // Creations that may be renames: (version, changeset, first parent).
        let mut created: Vec<(usize, ChangesetId, ChangesetId)> = Vec::new();
        for (&n, cs) in read.iter().zip(changesets) {
            let x = b.nodes[n].cs;
            let cs = cs.ok_or_else(|| Error::NotFound(format!("changeset {x}")))?;
            for (k, &p) in cs.parents.iter().enumerate().skip(1) {
                sides.push((n, k, p));
            }
            // A creation can only be a rename if something was deleted.
            if let Some(&p1) = cs.parents.first() {
                if b.nodes[n].base.is_none()
                    && cs.changes.values().any(|c| matches!(c, FileChange::Delete))
                {
                    created.push((n, x, p1));
                }
            }
        }
        let merged_in = self.follow_sides(b, sides, queue).await?;
        for (n, x, p1) in created {
            // A merge that took the file from another parent is not searched
            // for renames: its diff against the first parent holds the whole
            // branch, and the other parent already explains the file.
            if merged_in.contains(&n) {
                continue;
            }
            let path = b.nodes[n].info.path.clone();
            let entries = self.diff(Some(p1), x, "").await?;
            let found = self
                .detect_renames(&entries, &RenameOptions::default())
                .await?;
            let Some(from) = found.renames.into_iter().find(|r| r.to == path) else {
                continue;
            };
            if let Some(info) = self.lookup_file(p1, &from.from).await? {
                let generation = self.generation(p1).await?;
                queue.push(
                    generation,
                    Want {
                        at: p1,
                        path: from.from,
                        info,
                        bounded: b.nodes[n].bounded.clone(),
                        side: false,
                        slot: Slot::Renamed(n),
                    },
                );
            }
        }
        Ok(())
    }

    /// Queue the walks from merges' other parents `sides`, as (version,
    /// parent number, parent). Returns the versions with the file at some
    /// other parent.
    async fn follow_sides(
        &self,
        b: &mut Builder,
        sides: Vec<(usize, usize, ChangesetId)>,
        queue: &mut Queue,
    ) -> Result<HashSet<usize>> {
        let mut merged_in = HashSet::new();
        let mut by_path: HashMap<RepoPath, Vec<(usize, usize, ChangesetId)>> = HashMap::new();
        for s in sides {
            by_path
                .entry(b.nodes[s.0].info.path.clone())
                .or_default()
                .push(s);
        }
        let mut by_path: Vec<_> = by_path.into_iter().collect();
        by_path.sort_by(|a, b| a.0.cmp(&b.0));
        for (path, sides) in by_path {
            let parents: Vec<ChangesetId> = sides.iter().map(|s| s.2).collect();
            let infos = self.lookup_files(&parents, &path).await?;
            for ((n, k, p), info) in sides.into_iter().zip(infos) {
                let Some(info) = info else {
                    continue;
                };
                merged_in.insert(n);
                // The same version as the first parent's explains nothing
                // the first parent does not.
                let base = b.nodes[n].base.map(|m| b.nodes[m].info.content);
                if base == Some(info.content) {
                    continue;
                }
                let generation = self.generation(p).await?;
                queue.push(
                    generation,
                    Want {
                        at: p,
                        path: path.clone(),
                        info,
                        bounded: None,
                        side: true,
                        slot: Slot::Side(n, k),
                    },
                );
            }
        }
        Ok(merged_in)
    }

    /// For a bounded blame (ADR 0058), the bounds of a walk down a merged
    /// branch from `p`: its newest indexed first-parent ancestor (rows are
    /// parent-closed, so everything below it is indexed), its un-indexed
    /// steps counted into the blame's own handle. `None` when those steps
    /// would take the branches walked past what the blame's scan budget
    /// (`--blame-scan-budget`) leaves after its own first-parent chain.
    async fn side_bounds(&self, p: ChangesetId) -> Result<Option<Arc<Bounded>>> {
        let top = self.bounded.clone().expect("a bounded blame");
        let (found, steps) = newest_indexed(self, HistoryTree::NAME, p).await?;
        if !top.charge_side(steps) {
            return Ok(None);
        }
        Ok(Some(Arc::new(Bounded {
            floor: Some(found.map_or(0, |e| e.generation)),
            count_into: Some(top),
            ..Default::default()
        })))
    }

    /// The text of each of `infos`, in order, with one `get_many`: `None`
    /// for one that is not UTF-8.
    pub(crate) async fn texts_of(&self, infos: &[&FileInfo]) -> Result<Vec<Option<Arc<String>>>> {
        let hashes: Vec<Hash> = infos.iter().map(|i| i.content).collect();
        let found = self.read_contents(&hashes).await?;
        if found.len() != infos.len() {
            return Err(Error::Storage(format!(
                "get_many answered {} of {} blobs",
                found.len(),
                infos.len()
            )));
        }
        infos
            .iter()
            .zip(found)
            .map(|(info, data)| {
                let data =
                    data.ok_or_else(|| Error::Storage(format!("blob {} missing", info.content)))?;
                Ok(String::from_utf8(data.to_vec()).ok().map(Arc::new))
            })
            .collect()
    }

    /// Replay `g` oldest first into the blame of its top version.
    ///
    /// Lines are tracked as (changeset, line in it) and given their text
    /// from the top version at the end. The versions are read
    /// [`CONTENT_BATCH`] (and at most [`CONTENT_BYTES`]) at a time, each
    /// window while the one before is diffed on several threads. A version
    /// that is not UTF-8 is not followed into, by first parent, rename or
    /// merge: the version made from it is credited as if it had no such
    /// parent (its own lines, or a good side's where a merge's side keeps
    /// them), and counts as complete whatever lies below it. Only the top's
    /// own text failing fails the blame.
    ///
    /// Each other parent of a merge is folded into the merge when it is
    /// replayed (ADR 0065):
    ///
    /// - It is diffed against the merge's version in its own window, and
    ///   the lines the diff keeps go into one accumulator per merge, which
    ///   keeps for each line the credit of the lowest-numbered parent that
    ///   keeps it. That is the credit the merge gives the line when its first
    ///   parent does not explain it, as if the parents were applied in
    ///   order, whatever order they are replayed in.
    /// - A version's credits are kept until every version made from it by
    ///   first parent or rename is replayed. Its text, and a merge's for the
    ///   folds, is kept from one window to the next up to
    ///   [`ReplayLimits::texts`], those needed soonest first; the others are
    ///   read again with the window that needs them (by content hash, so the
    ///   same bytes). A long chain reads no text twice.
    ///
    /// The replay goes by generation, so once a version is replayed its
    /// lines are its complete blame, if no bound cut it. After every
    /// `checkpoint_every` versions replayed, the next complete version on
    /// the top's first-parent line (through renames) is cached as a
    /// checkpoint (ADR 0078): the walk of a later blame of the top stops at
    /// it, and so does its replay. The top itself is cached by the caller.
    pub(crate) async fn replay_graph(
        &self,
        mut g: Graph,
        path: &RepoPath,
    ) -> Result<(Replayed, ReplayStats)> {
        let mut stats = ReplayStats {
            complete: true,
            replayed: 0,
            checkpoints: 0,
            cut: None,
            most_held: 0,
            most_groups: 0,
        };
        if let Some(c) = g.nodes[g.top].cached.take() {
            return Ok((Replayed::Cached(c), stats));
        }
        // Planned by the estimate from the same graph, if it was made.
        let planned = g.plan.take();
        let n = g.nodes.len();
        let mut ids = Ids::default();
        // Versions still to be made from each by first parent or rename
        // (the top counts one more), and the merges each is folded into,
        // with its parent number there.
        let mut left = vec![0usize; n];
        let mut folds: Vec<Vec<(usize, usize)>> = vec![Vec::new(); n];
        let mut leaves: HashMap<usize, Vec<Credit>> = HashMap::new();
        for (i, node) in g.nodes.iter_mut().enumerate() {
            if let Some(c) = node.cached.take() {
                leaves.insert(
                    i,
                    c.1.iter()
                        .map(|l| (ids.of(l.changeset), l.origin_line))
                        .collect(),
                );
            }
        }
        for (m, node) in g.nodes.iter().enumerate() {
            if let Some(d) = node.base {
                left[d] += 1;
            }
            for &(k, d) in &node.sides {
                folds[d].push((m, k));
            }
        }
        left[g.top] += 1;
        let mut unfollowed = std::mem::take(&mut g.unfollowed);
        let limits = self.blame_limits;
        let nodes = &g.nodes;
        let mut order: Vec<usize> = (0..n).collect();
        order.sort_by_key(|&i| (nodes[i].generation, i));
        // A blame is complete when no bound cut it or anything it is made
        // from, and none of them is past the limits; only complete blames
        // are cached. Known as each version is replayed, as lines are
        // counted once read.
        let mut complete = vec![false; n];
        // Versions past the line limit: not compared with anything, and
        // their lines not followed.
        let mut large: HashSet<usize> = HashSet::new();
        let mut counted: HashSet<usize> = HashSet::new();
        // The top's first-parent line, which a later blame of the top walks
        // first: a checkpoint is found there.
        let mut on_line = vec![false; n];
        let mut x = Some(g.top);
        while let Some(i) = x.filter(|&i| !on_line[i]) {
            on_line[i] = true;
            x = nodes[i].base;
        }
        let every = if g.cache { g.checkpoint_every } else { 0 };
        let mut since = 0usize;
        let mut cache_at: HashMap<usize, Vec<ChangesetId>> = HashMap::new();
        if g.cache {
            for &(at, i) in &g.starts {
                if !leaves.contains_key(&i) {
                    let keys = cache_at.entry(i).or_insert_with(|| vec![nodes[i].cs]);
                    if !keys.contains(&at) {
                        keys.push(at);
                    }
                }
            }
        }
        let cached: Vec<bool> = (0..n).map(|i| leaves.contains_key(&i)).collect();
        let windows = match planned {
            Some((limits, windows)) if limits == self.blame_replay => windows,
            _ => plan_windows(nodes, &order, &cached, &folds, self.blame_replay),
        };
        let windows = &windows;
        let read = |k: usize| async move {
            match windows.get(k) {
                Some(w) => {
                    let infos: Vec<&FileInfo> = w
                        .nodes
                        .iter()
                        .chain(&w.reads)
                        .map(|&i| &nodes[i].info)
                        .collect();
                    let mut texts = self.texts_of(&infos).await?;
                    let reads = texts.split_off(w.nodes.len());
                    Ok::<_, Error>(Some((texts, reads)))
                }
                None => Ok(None),
            }
        };
        let mut held: HashMap<usize, Held> = HashMap::new();
        // Texts kept from one window to the next, and read again; `None`
        // for one that is not UTF-8.
        let mut kept_texts: HashMap<usize, Option<Arc<String>>> = HashMap::new();
        // Per merge, the lowest-numbered other parent keeping each line
        // and its credit there ([`UNKEPT`] for none yet).
        let mut kept: HashMap<usize, Vec<(u32, Credit)>> = HashMap::new();
        let mut top_text: Option<Arc<String>> = None;
        let mut next = read(0).await?;
        for (k, w) in windows.iter().enumerate() {
            let (texts, reads) = next.take().expect("a window read for each window");
            // Lines are counted as soon as a text is read, before it is
            // compared with anything.
            for (&s, t) in w.nodes.iter().zip(&texts).chain(w.reads.iter().zip(&reads)) {
                if limits.needs_count(nodes[s].info.size) && counted.insert(s) {
                    if let Some(t) = t {
                        if limits.too_many_lines(t).is_some() {
                            large.insert(s);
                            unfollowed.large.push(nodes[s].cs);
                        }
                    }
                }
            }
            kept_texts.extend(w.reads.iter().copied().zip(reads));
            let window = &w.nodes[..];
            let here: HashMap<usize, usize> =
                window.iter().enumerate().map(|(j, &i)| (i, j)).collect();
            // The text of version `s`, read with this window or kept.
            let text = |s: usize| -> Option<&Arc<String>> {
                match here.get(&s) {
                    Some(&j) => texts[j].as_ref(),
                    None => kept_texts
                        .get(&s)
                        .expect("a window reads or keeps what it needs")
                        .as_ref(),
                }
            };
            let mut arena: Vec<Arc<String>> = Vec::new();
            let mut at: HashMap<usize, usize> = HashMap::new();
            let mut text_of = |i: usize, t: &Arc<String>, arena: &mut Vec<Arc<String>>| {
                *at.entry(i).or_insert_with(|| {
                    arena.push(t.clone());
                    arena.len() - 1
                })
            };
            // Which versions fail, and the diffs the others need: against
            // the version each is made from, and against each merge it is
            // folded into.
            let mut bad: HashMap<usize, RepoPath> = HashMap::new();
            let mut pairs: Vec<(usize, usize)> = Vec::new();
            let mut base_pair: Vec<Option<usize>> = vec![None; window.len()];
            let mut fold_pairs: Vec<Vec<(usize, usize, usize)>> = vec![Vec::new(); window.len()];
            for (j, &i) in window.iter().enumerate() {
                let node = &nodes[i];
                complete[i] = !node.cut
                    && !large.contains(&i)
                    && node
                        .base
                        .iter()
                        .chain(node.sides.iter().map(|(_, s)| s))
                        .all(|&d| complete[d]);
                if large.contains(&i) {
                    continue;
                }
                let Some(own) = &texts[j] else {
                    // Nothing it is made from is followed, so a cut or a
                    // version past the limits below it costs no line.
                    complete[i] = true;
                    bad.insert(i, node.info.path.clone());
                    continue;
                };
                let own_at = text_of(i, own, &mut arena);
                if !cached[i] {
                    // A version past the limits is not followed: this one's
                    // lines are its own.
                    // Nor is one that is not UTF-8, by first parent as by
                    // rename: this one's lines are credited as if it had no
                    // base (to a side that keeps them, else its own), the
                    // same wherever a blame of it starts.
                    if let Some(d) = node.base.filter(|d| !large.contains(d)) {
                        if good(&bad, &held, d) {
                            let t = text(d).expect("a good version has its text");
                            base_pair[j] = Some(pairs.len());
                            pairs.push((text_of(d, t, &mut arena), own_at));
                        }
                    }
                }
                for &(m, side) in &folds[i] {
                    // A merge that is not UTF-8 fails, and one past the
                    // limits is not replayed; nothing is folded into it.
                    if large.contains(&m) {
                        continue;
                    }
                    if let Some(t) = text(m) {
                        fold_pairs[j].push((m, side, pairs.len()));
                        pairs.push((own_at, text_of(m, t, &mut arena)));
                    }
                }
                // Versions of this window are held before the next is
                // judged, so `good` finds them.
                held.insert(i, Held::placeholder(left[i]));
            }
            // The diffs run in groups that fit what this window's texts
            // leave of the replay's room, while the next window is read. A
            // version is applied as soon as the group with its last pair
            // is diffed, and its pairs' ops dropped.
            let room = g.diff_room.saturating_sub(window_texts(nodes, windows, k));
            let groups = diff_groups(&arena, &pairs, room);
            stats.most_groups = stats.most_groups.max(groups.len());
            let mut last: Vec<Option<usize>> = base_pair.clone();
            for (j, f) in fold_pairs.iter().enumerate() {
                for &(_, _, p) in f {
                    last[j] = Some(last[j].map_or(p, |q| q.max(p)));
                }
            }
            let arena = Arc::new(arena);
            let mut ahead = std::pin::pin!(read(k + 1));
            let mut ahead_done = None;
            let mut ops: Vec<Ops> = Vec::with_capacity(pairs.len());
            let mut applied = 0;
            for group in groups {
                let part = beside(
                    diff_pairs(arena.clone(), pairs[group].to_vec()),
                    ahead.as_mut(),
                    &mut ahead_done,
                )
                .await?;
                ops.extend(part);
                let done = applied;
                while applied < window.len() && last[applied].is_none_or(|p| p < ops.len()) {
                    let (j, i) = (applied, window[applied]);
                    applied += 1;
                    let node = &nodes[i];
                    let base = node.base.filter(|d| !cached[i] && !large.contains(d));
                    if large.contains(&i) {
                        kept.remove(&i);
                        release(&mut held, base);
                        continue;
                    }
                    let mut fresh = false;
                    let into = kept.remove(&i);
                    let state = if let Some(p) = bad.get(&i) {
                        Err(p.clone())
                    } else if let Some(lines) = leaves.remove(&i) {
                        Ok(lines)
                    } else {
                        fresh = true;
                        let own = texts[j].as_ref().expect("a good version has its text");
                        let cs = ids.of(node.cs);
                        let (mut lines, mine) = match (base_pair[j], node.base) {
                            (Some(p), Some(d)) => {
                                let from = held[&d].state.as_ref().expect("a good base");
                                apply_base(&ops[p], from, cs)
                            }
                            _ => {
                                let n = split_lines(own).count();
                                (
                                    (0..n).map(|l| (cs, l as u32 + 1)).collect(),
                                    (0..n).collect(),
                                )
                            }
                        };
                        if let Some(into) = &into {
                            for l in mine {
                                let (side, credit) = into[l];
                                if side != UNKEPT {
                                    lines[l] = credit;
                                }
                            }
                        }
                        Ok(lines)
                    };
                    drop(into);
                    if let Ok(lines) = &state {
                        for &(m, side, p) in &fold_pairs[j] {
                            let t = text(m).expect("a folded merge has its text");
                            let into = kept
                                .entry(m)
                                .or_insert_with(|| vec![(UNKEPT, (0, 0)); split_lines(t).count()]);
                            let side = side as u32;
                            for (tag, old, new) in &ops[p] {
                                if *tag == DiffTag::Equal {
                                    for (o, l) in old.clone().zip(new.clone()) {
                                        if into[l].0 > side {
                                            into[l] = (side, lines[o]);
                                        }
                                    }
                                }
                            }
                        }
                    }
                    release(&mut held, base);
                    if fresh {
                        stats.replayed += 1;
                        since += 1;
                    }
                    let checkpoint = every > 0
                        && since >= every
                        && fresh
                        && on_line[i]
                        && complete[i]
                        && i != g.top
                        && state.is_ok();
                    let keys = match (cache_at.get(&i).filter(|_| complete[i]), checkpoint) {
                        (Some(keys), _) => Some(keys.clone()),
                        (None, true) => Some(vec![node.cs]),
                        (None, false) => None,
                    };
                    if let (Some(keys), Ok(lines), Some(text)) = (keys, &state, &texts[j]) {
                        let blame = ids.credited(&node.info.path, text, lines)?;
                        let value = Bytes::from(postcard::to_stdvec(&blame)?);
                        for at in keys {
                            self.meta()
                                .put_derived(KIND, &cache_key(at, &node.info.path), value.clone())
                                .await?;
                        }
                        if checkpoint {
                            stats.checkpoints += 1;
                            since = 0;
                        }
                    }
                    if i == g.top {
                        top_text = texts[j].clone();
                    }
                    if left[i] == 0 {
                        // Only folded into merges, which is done.
                        held.remove(&i);
                    } else {
                        held.insert(
                            i,
                            Held {
                                state,
                                left: left[i],
                            },
                        );
                    }
                }
                for j in done..applied {
                    for p in base_pair[j]
                        .into_iter()
                        .chain(fold_pairs[j].iter().map(|f| f.2))
                    {
                        ops[p] = Ops::new();
                    }
                }
            }
            next = match ahead_done.take() {
                Some(r) => r?,
                None => ahead.await?,
            };
            kept_texts = w.keep.iter().map(|&s| (s, text(s).cloned())).collect();
            stats.most_held = stats
                .most_held
                .max(held.len() + kept_texts.len() + kept.len());
        }
        if large.contains(&g.top) {
            return Err(Error::Invalid(format!(
                "{path} has more lines than the blame limit of {}",
                limits.lines
            )));
        }
        let top = held.remove(&g.top).expect("the top version is held");
        let lines = top
            .state
            .map_err(|p| Error::Invalid(format!("{p} is not valid UTF-8")))?;
        let text = top_text.expect("a good version has its text");
        let resp = ids.credited(path, &text, &lines)?;
        stats.complete = complete[g.top];
        if !stats.complete {
            stats.cut = Some(unfollowed.report());
        }
        Ok((Replayed::Fresh(resp), stats))
    }
}

/// Version `d` was made from once more; it is dropped when nothing is left
/// to be made from it.
fn release(held: &mut HashMap<usize, Held>, d: Option<usize>) {
    if let Some(d) = d {
        let h = held.get_mut(&d).expect("a source is held until used");
        h.left -= 1;
        if h.left == 0 {
            held.remove(&d);
        }
    }
}

/// Replays estimated at or below this take nothing from the memory budget
/// (`--blame-memory`, ADR 0065), so a small blame never queues behind a
/// large one. Each runs under a read-class permit (detached or inline), so
/// at most the class's permits of them run at once: at the default of
/// `max(2, cores)`, 16 MiB each is 128 MiB on 8 cores beside the default
/// budget of 1 GiB. Their diffs run in groups that fit it, or one pair at a
/// time ([`Graph::diff_room`]), so lines shorter than estimated cost them
/// at most one pair more (ADR 0065).
pub(crate) const SMALL_REPLAY: u64 = 16 << 20;

/// Per line of each version in a diff pair, while a window is diffed:
/// Myers' two arrays (16), the line numbered (4), its entry in the diff
/// task's map of distinct lines, which every task builds for the texts it
/// diffs (up to 82 while the map grows), and the ops, up to one per line
/// (48). Fitted to measured peaks of chains, octopus merges and branchy
/// histories, which it is at or above (ADR 0065).
const PAIR_PER_LINE: u64 = 160;

/// Texts in memory per byte of the texts two windows hold: a text read is
/// copied out of the blob, so for a while it is there twice.
const TEXT_COPIES: (u64, u64) = (3, 2);

/// Per line of the asked version, for the blame built at the end: each
/// line's changeset, number and text as a `BlameLine`, and the encoded
/// row cached.
const FINAL_PER_LINE: u64 = 160;

/// A line's credit while held (see [`Credit`]).
const CREDIT: u64 = 8;

/// A line's entry in a merge's accumulator: the parent number and credit.
const KEPT: u64 = 12;

/// The part of [`Graph::estimate`] the asked version alone makes: its text
/// and its blame as built, with `lines` lines. A lower bound of the whole.
pub(crate) fn version_estimate(size: u64, lines: u64) -> u64 {
    size + lines * FINAL_PER_LINE
}

/// [`Graph::estimate`] for one diff of two versions of `bytes` together
/// and `lines` together, whose newer one has `top_lines`: the blame
/// warmer's.
pub(crate) fn pair_estimate(bytes: u64, lines: u64, top_lines: u64) -> u64 {
    texts_in_memory(bytes) + lines * (PAIR_PER_LINE + CREDIT) + top_lines * FINAL_PER_LINE
}

fn texts_in_memory(bytes: u64) -> u64 {
    bytes * TEXT_COPIES.0 / TEXT_COPIES.1
}

impl Graph {
    /// About the most a replay of this graph holds at once, in bytes,
    /// with the asked version's `bpl` bytes per line standing for every
    /// version's (each capped at its bytes and at the line limit). The
    /// replay's windows are planned here as the replay plans them, from
    /// the versions' sizes, and the window costing most counts:
    ///
    /// - its texts (those it replays, reads and was left by the window
    ///   before) and the next window's, being read meanwhile
    ///   ([`TEXT_COPIES`]);
    /// - the lines of every pair it diffs, a version counted once per pair
    ///   it is in ([`PAIR_PER_LINE`]): a merge's text is diffed with each
    ///   other parent folded into it;
    ///
    /// and to that:
    ///
    /// - the credits held for versions still to be made from, and the
    ///   merges' accumulators, at the point of the replay where most are
    ///   held at once (known from the graph: the replay goes in its order);
    /// - the asked version's text and blame as built and cached
    ///   ([`FINAL_PER_LINE`]).
    ///
    /// An older version with shorter lines than the asked one has more
    /// lines than this counts; ADR 0065 says by how much at most.
    pub(crate) fn estimate(&self, bpl: u64, line_limit: usize, limits: ReplayLimits) -> Estimate {
        let bpl = bpl.max(1);
        let lines = |size: u64| size.div_ceil(bpl).min(line_limit as u64).min(size);
        let nodes = &self.nodes;
        let n = nodes.len();
        let mut order: Vec<usize> = (0..n).collect();
        order.sort_by_key(|&i| (nodes[i].generation, i));
        let mut folds: Vec<Vec<(usize, usize)>> = vec![Vec::new(); n];
        for (m, node) in nodes.iter().enumerate() {
            for &(k, d) in &node.sides {
                folds[d].push((m, k));
            }
        }
        let cached: Vec<bool> = nodes.iter().map(|x| x.cached.is_some()).collect();
        // The costliest window: its texts and the next's, and its pairs.
        let planned = self
            .plan
            .get_or_init(|| (limits, plan_windows(nodes, &order, &cached, &folds, limits)));
        let fresh;
        let windows = if planned.0 == limits {
            &planned.1
        } else {
            fresh = plan_windows(nodes, &order, &cached, &folds, limits);
            &fresh
        };
        let mut window = 0u64;
        for (k, w) in windows.iter().enumerate() {
            let mut pair_lines = 0u64;
            for &x in &w.nodes {
                let own = lines(nodes[x].info.size);
                if let Some(d) = nodes[x].base.filter(|_| !cached[x]) {
                    pair_lines += own + lines(nodes[d].info.size);
                }
                for &(m, _) in &folds[x] {
                    pair_lines += own + lines(nodes[m].info.size);
                }
            }
            window = window.max(window_texts(nodes, windows, k) + pair_lines * PAIR_PER_LINE);
        }
        // Credits held and accumulators open, by position in the replay.
        let mut pos = vec![0usize; n];
        for (p, &i) in order.iter().enumerate() {
            pos[i] = p;
        }
        let mut last_use = vec![None::<usize>; n];
        let mut first_fold = vec![None::<usize>; n];
        for (i, node) in nodes.iter().enumerate() {
            if let Some(d) = node.base {
                last_use[d] = Some(last_use[d].map_or(pos[i], |u: usize| u.max(pos[i])));
            }
            for &(_, s) in &node.sides {
                first_fold[i] = Some(first_fold[i].map_or(pos[s], |f: usize| f.min(pos[s])));
            }
        }
        last_use[self.top] = Some(n);
        let mut delta = vec![0i128; n + 2];
        let mut open = |from: usize, to: usize, bytes: u64| {
            delta[from] += bytes as i128;
            delta[to + 1] -= bytes as i128;
        };
        for i in 0..n {
            let l = lines(nodes[i].info.size);
            if let Some(u) = last_use[i] {
                open(pos[i], u.max(pos[i]), l * CREDIT);
            }
            if let Some(f) = first_fold[i] {
                open(f, pos[i], l * KEPT);
            }
        }
        let (mut cur, mut held) = (0i128, 0i128);
        for d in delta {
            cur += d;
            held = held.max(cur);
        }
        let top = &nodes[self.top].info;
        Estimate {
            total: window + held as u64 + lines(top.size) * FINAL_PER_LINE + top.size,
            window,
        }
    }
}

/// The texts in memory while window `k` of `windows` is diffed: those it
/// replays and reads, those the window before kept, and the next window's,
/// read meanwhile ([`TEXT_COPIES`]).
fn window_texts(nodes: &[Node], windows: &[Window], k: usize) -> u64 {
    let bytes = |v: &[usize]| -> u64 { v.iter().map(|&i| nodes[i].info.size).sum() };
    let w = &windows[k];
    let before = k.checked_sub(1).map_or(0, |b| bytes(&windows[b].keep));
    let ahead = windows
        .get(k + 1)
        .map_or(0, |v| bytes(&v.nodes) + bytes(&v.reads));
    texts_in_memory(bytes(&w.nodes) + bytes(&w.reads) + before + ahead)
}

/// `work`, polling `beside` meanwhile until `work` is done; what `beside`
/// gives, if it finished, is kept in `done`.
async fn beside<W: Future, B: Future>(
    work: W,
    mut beside: Pin<&mut B>,
    done: &mut Option<B::Output>,
) -> W::Output {
    let mut work = std::pin::pin!(work);
    std::future::poll_fn(|cx| {
        if done.is_none() {
            if let Poll::Ready(v) = beside.as_mut().poll(cx) {
                *done = Some(v);
            }
        }
        work.as_mut().poll(cx)
    })
    .await
}

/// The diffs of a window, `pairs` of `texts`, cut into consecutive groups
/// whose lines, both sides of each pair at [`PAIR_PER_LINE`], fit `room`;
/// a pair larger than `room` is a group of its own. A window whose texts
/// could not pass `room` even at one byte a line is one group, and its
/// lines are not counted.
fn diff_groups(texts: &[Arc<String>], pairs: &[(usize, usize)], room: u64) -> Vec<Range<usize>> {
    let all = 0..pairs.len();
    let most: u64 = pairs
        .iter()
        .map(|&(a, b)| (texts[a].len() + texts[b].len()) as u64)
        .sum();
    if most.saturating_mul(PAIR_PER_LINE) <= room {
        return vec![all];
    }
    let lines: Vec<u64> = texts
        .iter()
        .map(|t| split_lines(t).count() as u64)
        .collect();
    let mut groups = Vec::new();
    let (mut start, mut cost) = (0, 0u64);
    for (p, &(a, b)) in pairs.iter().enumerate() {
        let c = (lines[a] + lines[b]) * PAIR_PER_LINE;
        if p > start && cost + c > room {
            groups.push(start..p);
            (start, cost) = (p, 0);
        }
        cost += c;
    }
    if start < pairs.len() {
        groups.push(start..pairs.len());
    }
    groups
}

/// Bytes of versions' texts kept from one window to the next (see
/// [`Repo::replay_graph`]): past it a text is dropped and read again with
/// the window that needs it.
pub(crate) const HELD_TEXTS: u64 = 64 << 20;

/// What one replay reads and keeps at once.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct ReplayLimits {
    /// Versions a window replays, at most ([`CONTENT_BATCH`]).
    pub(crate) versions: usize,
    /// Bytes a window reads, at most, but one version at a time may be
    /// larger ([`CONTENT_BYTES`]).
    pub(crate) bytes: u64,
    /// [`HELD_TEXTS`].
    pub(crate) texts: u64,
}

impl Default for ReplayLimits {
    fn default() -> Self {
        ReplayLimits {
            versions: CONTENT_BATCH,
            bytes: CONTENT_BYTES,
            texts: HELD_TEXTS,
        }
    }
}

/// A line's credit while replaying: its changeset's index in the replay's
/// [`Ids`], and its line there.
type Credit = (u32, u32);

/// No other parent keeps the line (yet), in a merge's accumulator.
const UNKEPT: u32 = u32::MAX;

/// The changesets one replay credits, each numbered once.
#[derive(Default)]
struct Ids {
    list: Vec<ChangesetId>,
    index: HashMap<ChangesetId, u32>,
}

impl Ids {
    fn of(&mut self, cs: ChangesetId) -> u32 {
        *self.index.entry(cs).or_insert_with(|| {
            self.list.push(cs);
            (self.list.len() - 1) as u32
        })
    }

    /// [`credited`], from lines credited by index.
    fn credited(&self, path: &RepoPath, text: &str, lines: &[Credit]) -> Result<CachedBlame> {
        let lines: Vec<(ChangesetId, u32)> = lines
            .iter()
            .map(|&(c, l)| (self.list[c as usize], l))
            .collect();
        credited(path, text, &lines)
    }
}

/// One window of a replay: the versions it replays, in replay order; the
/// texts of earlier versions it reads again (not kept, but needed: a base,
/// or a merge it folds into); and the texts it keeps for later windows.
#[derive(Clone, Default)]
struct Window {
    nodes: Vec<usize>,
    reads: Vec<usize>,
    keep: Vec<usize>,
}

/// Cut the replay `order` into windows of at most `limits.versions`
/// versions and `limits.bytes` read (texts read again included; one
/// version at a time may be larger), deciding up front which texts each
/// window reads and keeps, so the next window can be read while this one
/// is diffed. A version's text is needed again by the versions made from
/// it by first parent or rename (unless they are cached blames, which are
/// not diffed), and a merge's by the other parents folded into it. After
/// each window the texts still needed are kept, soonest needed first, up
/// to `limits.texts`.
fn plan_windows(
    nodes: &[Node],
    order: &[usize],
    cached: &[bool],
    folds: &[Vec<(usize, usize)>],
    limits: ReplayLimits,
) -> Vec<Window> {
    let sources = |x: usize| {
        nodes[x]
            .base
            .filter(|_| !cached[x])
            .into_iter()
            .chain(folds[x].iter().map(|&(m, _)| m))
    };
    // Where in `order` each text is needed again, ascending, and how many
    // of those are behind.
    let mut need: Vec<Vec<usize>> = vec![Vec::new(); nodes.len()];
    for (p, &x) in order.iter().enumerate() {
        for s in sources(x) {
            need[s].push(p);
        }
    }
    let mut met = vec![0usize; nodes.len()];
    let mut windows: Vec<Window> = Vec::new();
    let mut cur = Window::default();
    // Texts this window replays or reads, and those kept from before.
    let mut have: HashSet<usize> = HashSet::new();
    let mut kept: HashSet<usize> = HashSet::new();
    let mut bytes = 0u64;
    let close = |cur: &mut Window,
                 have: &mut HashSet<usize>,
                 kept: &mut HashSet<usize>,
                 bytes: &mut u64,
                 met: &[usize],
                 windows: &mut Vec<Window>| {
        let mut keep: Vec<usize> = kept
            .iter()
            .chain(have.iter())
            .copied()
            .filter(|&s| met[s] < need[s].len())
            .collect();
        keep.sort_unstable_by_key(|&s| (need[s][met[s]], s));
        keep.dedup();
        let mut held = 0u64;
        keep.retain(|&s| {
            let size = nodes[s].info.size;
            let fits = held + size <= limits.texts;
            if fits {
                held += size;
            }
            fits
        });
        *kept = keep.iter().copied().collect();
        cur.keep = keep;
        have.clear();
        *bytes = 0;
        windows.push(std::mem::take(cur));
    };
    for &x in order {
        let wanted = |kept: &HashSet<usize>, have: &HashSet<usize>| -> (Vec<usize>, u64) {
            let mut ss: Vec<usize> = sources(x)
                .filter(|s| !kept.contains(s) && !have.contains(s))
                .collect();
            ss.sort_unstable();
            ss.dedup();
            let size = ss.iter().map(|&s| nodes[s].info.size).sum();
            (ss, size)
        };
        let (mut ss, mut size) = wanted(&kept, &have);
        let own = nodes[x].info.size;
        if !cur.nodes.is_empty()
            && (cur.nodes.len() == limits.versions || bytes + own + size > limits.bytes)
        {
            close(
                &mut cur,
                &mut have,
                &mut kept,
                &mut bytes,
                &met,
                &mut windows,
            );
            (ss, size) = wanted(&kept, &have);
        }
        cur.nodes.push(x);
        have.insert(x);
        have.extend(ss.iter().copied());
        cur.reads.extend(ss);
        bytes += own + size;
        for s in sources(x) {
            met[s] += 1;
        }
    }
    if !cur.nodes.is_empty() {
        close(
            &mut cur,
            &mut have,
            &mut kept,
            &mut bytes,
            &met,
            &mut windows,
        );
    }
    windows
}

/// The blame of `path` whose version is `text`, its lines credited as
/// `lines`.
pub(crate) fn credited(
    path: &RepoPath,
    text: &str,
    lines: &[(ChangesetId, u32)],
) -> Result<CachedBlame> {
    let texts: Vec<&str> = split_lines(text).collect();
    if texts.len() != lines.len() {
        return Err(Error::Other(format!(
            "blame of {path} has {} lines for {} lines of text",
            lines.len(),
            texts.len()
        )));
    }
    let lines = lines
        .iter()
        .zip(texts)
        .map(|(&(changeset, origin_line), text)| BlameLine {
            changeset,
            origin_line,
            text: strip_eol(text).to_string(),
        })
        .collect();
    Ok((path.clone(), lines))
}
