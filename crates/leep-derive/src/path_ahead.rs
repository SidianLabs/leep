//! Reading a path's history ahead of the walk that logs it.
//!
//! A path log is a chain: the index entry at a change's parents names the
//! next change, so each step waits for the reads of the one before, four or
//! five of them, and a file changed a thousand times costs thousands of
//! round trips one after another. The entry at any changeset can be looked
//! up without the steps above it, though, so here the first-parent chain
//! below the walk is cut into stretches and the changes of each are followed
//! at once, their reads gathered into batches (`batched_reads.rs`). All of
//! them run in the request's own task, so one batch answers every follower
//! and their next reads leave together; on tasks of their own they asked at
//! different moments, in batches of about four, and waking threads cost as
//! much as the reads.
//!
//! This only prepares steps. The walk (`PathWalk`) still takes one changeset
//! after another in its own order, uses a prepared step if there is one and
//! reads the step itself if not, so what it yields does not depend on what
//! was read ahead, or on whether reading ahead failed.

use std::collections::{HashMap, HashSet};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};

use futures_util::StreamExt;
use leep_core::{Changeset, ChangesetId, Result};

use crate::batched_reads::BatchedMeta;
use crate::cache_cost::HeapSize;
use crate::history::LogFilter;
use crate::repo::ByKey;
use crate::Repo;

/// Steps a walk takes between two looks ahead, at least: how often the path
/// changes is judged by them, and a short log pays for no planning.
pub(crate) const SINGLE_STEPS: usize = 8;

/// Round trips the walk must have waited for in those steps for reading ahead
/// to be worth it. With nothing cached it waits for four to six a step, or for
/// one if only the index rows are missing; with them cached for none, and
/// reading ahead would only add its own work. A read ahead that waited for
/// fewer than this met cached rows too, and is not followed by another
/// before the walk has looked again.
pub(crate) const MIN_WAITS: u64 = SINGLE_STEPS as u64 / 2;

/// Fewest changes worth reading ahead for: fewer are read one by one in the
/// time it takes to find and look up the cuts.
const MIN_WANT: usize = 24;

/// Most changes one read ahead aims for. It prepares about twice as many at
/// most, where the path changes more often than it did.
const MAX_WANT: usize = 1024;

/// Most changes aimed for, for each one walked since the last look: how far
/// down they reach is guessed from those, and a few say little about
/// thousands. On git/git, 16 read two to three times what a log of 100
/// needed.
const PER_WALKED: usize = 4;

/// Stretches followed at once, at most; and the changes one is made for, at
/// least.
const STRETCHES: usize = 64;
const PER_STRETCH: usize = 4;

/// Most steps a walk holds prepared, and most bytes of changesets in them
/// (`cache_cost.rs`). Past the bytes a step is kept without its changeset,
/// which the log then reads with the others it yields.
pub(crate) const MAX_HELD: usize = 4096;
pub(crate) const MAX_HELD_BYTES: usize = 4 << 20;

/// Batches out at once for each of the two kinds of reads, index rows and
/// changesets, each on a database connection of its own. The followers go on
/// together when a batch is answered, so a second one out carries the few
/// that came late: on git/git a log alone took 8 to 17% less with two, and
/// with 16 clients asking at once nothing was gained.
const IN_FLIGHT: usize = 1;

/// What a walk needs to go on below one changeset that changed the path.
pub(crate) struct Step {
    /// Whether the log's filter lets the changeset through.
    pub(crate) matches: bool,
    /// The changeset, if it had to be read, matches and there was room.
    pub(crate) cs: Option<Changeset>,
    /// What `cs` takes.
    bytes: usize,
    /// The newest changes to the path at each of its parents, with their
    /// generations.
    pub(crate) below: Vec<(u64, ChangesetId)>,
}

pub(crate) type Steps = HashMap<ChangesetId, Step, ByKey>;

/// Where a walk that wants to read ahead stands.
pub(crate) struct Ahead<'a> {
    pub(crate) path: &'a str,
    /// The changeset the log starts at.
    pub(crate) tip: ChangesetId,
    /// The walk's queue.
    pub(crate) queue: Vec<(u64, ChangesetId)>,
    /// Generations between two changes, and how many changes that is judged
    /// by.
    pub(crate) per_change: f64,
    pub(crate) window: usize,
    /// Changes the walk still wants, and how many of them the steps it holds
    /// are taken for.
    pub(crate) want: usize,
    pub(crate) ready: usize,
    /// Changesets are read to be tested by this, or, if it is empty, only
    /// where their parents are not cached.
    pub(crate) filter: &'a LogFilter,
    /// Steps the walk holds already.
    pub(crate) held: &'a Steps,
}

/// A change to the path, with its generation, and the changeset if it was
/// read.
type Change = (u64, ChangesetId, Option<Changeset>);

/// Where one follower starts: at a change, or below a cut of the chain.
enum Start {
    Change(Change),
    Cut(ChangesetId),
}

/// What the followers of one read ahead share.
struct Shared<'a> {
    path: &'a str,
    filter: &'a LogFilter,
    held: &'a Steps,
    /// Changesets some follower took, so none is followed twice.
    taken: Mutex<HashSet<ChangesetId, ByKey>>,
    /// Changesets some follower read, or is reading.
    read: Mutex<HashSet<ChangesetId, ByKey>>,
    /// Steps still allowed.
    left: AtomicUsize,
    /// Bytes of changesets still allowed.
    room: AtomicUsize,
}

/// Take `n` from `left`, if there is that much.
fn take(left: &AtomicUsize, n: usize) -> bool {
    left.fetch_update(Ordering::Relaxed, Ordering::Relaxed, |l| l.checked_sub(n))
        .is_ok()
}

impl Shared<'_> {
    /// Whether every changeset is needed, not only its parents.
    fn body(&self) -> bool {
        !self.filter.is_empty()
    }

    /// The step at a change whose changeset is `cs`, if it was read.
    fn step(&self, cs: Option<Changeset>, below: Vec<(u64, ChangesetId)>) -> Step {
        let matches = cs.as_ref().is_none_or(|cs| self.filter.matches(cs));
        let bytes = cs.as_ref().map_or(0, HeapSize::heap_bytes);
        let cs = cs.filter(|_| matches && take(&self.room, bytes));
        Step {
            matches,
            bytes: if cs.is_some() { bytes } else { 0 },
            cs,
            below,
        }
    }
}

impl Repo {
    /// Steps of the walk `at` describes below where it stands, as many as it
    /// is likely to want, without those it holds. Empty if there is nothing to
    /// gain; errors are left for the walk to meet.
    pub(crate) async fn path_steps_ahead(&self, at: Ahead<'_>) -> Steps {
        let repo = self.with_stores(
            self.blobs().clone(),
            Arc::new(BatchedMeta::with_changesets(self.meta().clone(), IN_FLIGHT)),
        );
        crate::read_stats::uncounted(repo.path_steps(at)).await
    }

    /// [`Repo::path_steps_ahead`] on a handle whose reads are gathered.
    async fn path_steps(&self, at: Ahead<'_>) -> Steps {
        let Some(top) = at.queue.iter().map(|q| q.0).max() else {
            return Steps::default();
        };
        // Go down as far as `want` changes reach at the rate seen last, which
        // may leave fewer than that.
        let left = (top as f64 / at.per_change.max(1e-3)) as usize;
        let most = MAX_WANT.min(PER_WALKED * at.window);
        let want = at.want.min(left).saturating_sub(at.ready).min(most);
        if want < MIN_WANT || self.bounded.is_some() {
            return Steps::default();
        }
        let depth = (at.per_change * want as f64).ceil().max(want as f64) as u64;
        let low = top.saturating_sub(depth);
        let stretches = (want / PER_STRETCH).clamp(1, STRETCHES);
        let span = (depth.min(top) / stretches as u64).max(1);

        let Ok(tip_gen) = self.generation(at.tip).await else {
            return Steps::default();
        };
        let Ok((chain, _)) = self.first_parents_in(at.tip, tip_gen, low, top, span).await else {
            return Steps::default();
        };
        let mut cuts: Vec<(u64, ChangesetId)> = Vec::new();
        for (&g, &c) in chain.range(low..top).rev() {
            if cuts.last().map_or(top, |l| l.0) - g >= span {
                cuts.push((g, c));
            }
        }

        let held_bytes: usize = at.held.values().map(|s| s.bytes).sum();
        let shared = Shared {
            path: at.path,
            filter: at.filter,
            held: at.held,
            taken: Mutex::default(),
            read: Mutex::default(),
            left: AtomicUsize::new(
                (2 * want + STRETCHES).min(MAX_HELD.saturating_sub(at.held.len())),
            ),
            room: AtomicUsize::new(MAX_HELD_BYTES.saturating_sub(held_bytes)),
        };
        // Each follower stops at the next cut's generation, where that cut's
        // begins. What it leaves there unless another took it (a change on a
        // branch merged above the cut is not below the cut) starts the next
        // round's followers.
        let first = cuts.first().map_or(low, |c| c.0);
        let mut starts: Vec<(Start, u64)> = at
            .queue
            .into_iter()
            .map(|(g, c)| (Start::Change((g, c, None)), first))
            .collect();
        for (i, &(_, c)) in cuts.iter().enumerate() {
            starts.push((Start::Cut(c), cuts.get(i + 1).map_or(low, |n| n.0)));
        }
        let mut steps = Steps::default();
        while !starts.is_empty() {
            let mut followers = futures_util::stream::iter(starts)
                .map(|(start, bottom)| self.follow_path_down(&shared, start, bottom))
                .buffer_unordered(STRETCHES);
            let mut left = Vec::new();
            while let Some((found, rest)) = followers.next().await {
                steps.extend(found);
                left.extend(rest);
            }
            if shared.left.load(Ordering::Relaxed) == 0 {
                break;
            }
            let taken = shared.taken.lock().unwrap();
            starts = left
                .into_iter()
                .filter(|(g, c, _)| *g >= low && !taken.contains(c))
                .map(|change| (Start::Change(change), low))
                .collect();
        }
        steps
    }

    /// Follow the path's changes from `start` down to generation `bottom`,
    /// through the steps the walk holds without reading them again. Returns
    /// the other steps, and the changes met that are older. Stops quietly at
    /// an error.
    async fn follow_path_down(
        &self,
        shared: &Shared<'_>,
        start: Start,
        bottom: u64,
    ) -> (Vec<(ChangesetId, Step)>, Vec<Change>) {
        let mut found = Vec::new();
        let mut older = Vec::new();
        let mut queue = match start {
            Start::Change(change) => vec![change],
            Start::Cut(_) if !self.read_load.spare() => return (found, older),
            Start::Cut(c) => match self.newest_changes(&[c], shared).await {
                Ok(below) => below,
                Err(_) => return (found, older),
            },
        };
        while let Some((generation, cid, mut cs)) = queue.pop() {
            if generation < bottom {
                older.push((generation, cid, cs));
                continue;
            }
            // The server filled up since: leave the processors to the others.
            // The walk goes on alone from the steps there are.
            if !self.read_load.spare() {
                break;
            }
            if !shared.taken.lock().unwrap().insert(cid) {
                continue;
            }
            if let Some(step) = shared.held.get(&cid) {
                queue.extend(step.below.iter().map(|&(g, c)| (g, c, None)));
                continue;
            }
            if !take(&shared.left, 1) {
                break;
            }
            // Read already, or known by its parents, unless those left the
            // cache since.
            let parents: Arc<[ChangesetId]> = match (&cs, self.cached_parents(cid)) {
                (Some(cs), _) => cs.parents.as_slice().into(),
                (None, Some(p)) if !shared.body() => p,
                (None, _) => match self.get_changeset(cid).await {
                    Ok(read) => cs.insert(read).parents.as_slice().into(),
                    Err(_) => break,
                },
            };
            let Ok(next) = self.newest_changes(&parents, shared).await else {
                break;
            };
            let below = next.iter().map(|&(g, c, _)| (g, c)).collect();
            queue.extend(next);
            found.push((cid, shared.step(cs, below)));
        }
        (found, older)
    }

    /// The changeset `cid`, unless its parents are cached and they are all
    /// that is needed, the walk holds its step, or another follower reads it:
    /// two meet where a stretch ends and the next begins.
    async fn read_change(
        &self,
        cid: ChangesetId,
        shared: &Shared<'_>,
    ) -> Result<Option<Changeset>> {
        if !shared.body() && self.cached_parents(cid).is_some()
            || shared.held.contains_key(&cid)
            || !shared.read.lock().unwrap().insert(cid)
        {
            return Ok(None);
        }
        let cs = self.get_changeset(cid).await?;
        self.remember_parents(cid, cs.parents.as_slice().into());
        Ok(Some(cs))
    }

    /// The newest changes to the path at each of `at`, each read together
    /// with its generation.
    async fn newest_changes(&self, at: &[ChangesetId], shared: &Shared<'_>) -> Result<Vec<Change>> {
        let mut out = Vec::new();
        for &p in at {
            if let Some(entry) = self.history_entry(p, shared.path).await? {
                for &c in entry.changed() {
                    // Both to the end, also if one fails: each may be sending
                    // the batch other followers wait for.
                    let (generation, cs) =
                        futures_util::join!(self.generation(c), self.read_change(c, shared));
                    out.push((generation?, c, cs?));
                }
            }
        }
        Ok(out)
    }
}
