//! The order in which a batch takes a ref's waiting lands (ADR 0157).
//!
//! When many lands change the same lines, all but one of each batch's lands
//! on them conflict, and their redos queue behind the others' stale lands:
//! by the time a redo replays, another one has won, and it loses again. A
//! batch therefore first takes the lands that need no merge onto the head
//! the batch ahead leaves: a redo made on that head, and changes elsewhere.
//! The write map of the fast path (ADR 0066) says which those are.
//!
//! The order is only a hint. Which lands are looked at first is all it
//! decides; whether a land is clean, and every answer, is the replay's, as
//! for any order of arrival. A land is passed over at most [`PASS_BOUND`]
//! times, and then goes in before every land that arrived after it.
//!
//! Among the lands needing no merge, those whose change already lost more
//! often go first ([`Losses`]): a client that lost several times gets in
//! before newcomers.

use std::collections::{BTreeSet, HashMap, HashSet};
use std::time::{Duration, Instant};

use leep_core::changeset::EXTRA_AGENT_SESSION;
use leep_core::{Changeset, ChangesetId, Hash, LandId};

use crate::land_fast::WriteMap;

/// Batches that may take lands that arrived later ahead of a waiting land.
/// In the next batch it goes in before them, whatever arrives, so no land
/// waits without end.
pub(crate) const PASS_BOUND: u32 = 2;

/// How long after a conflict answer a ref keeps reordering. Without
/// conflicts, holding back a land that needs a merge gains nothing: its
/// merge is clean and it only waits a batch longer.
pub(crate) const CONFLICT_WINDOW: Duration = Duration::from_secs(2);

/// Waiting lands a batch looks at; those behind them wait in arrival order.
/// Bounds the work done under the queue's lock.
pub(crate) const ORDER_SCAN: usize = 1024;

/// What a batch's order may spend checking lands against the write map,
/// in [`Hint::cost`]: bytes hashed. A land past it counts as needing a
/// merge. Bounds the time under the queue's lock, whatever waits; a full
/// scan of 1,024 lands that change three ordinary paths each fits.
pub(crate) const ORDER_COST: usize = 2 * 1024 * 1024;

/// Paths a land's [`Hint`] holds at most. A land that changes more has no
/// hint and keeps arrival order. Bounds the work under the queue's lock:
/// the order checks each waiting land's paths against the write map.
pub(crate) const HINT_PATHS: usize = 32;

/// Bytes the paths of a land's [`Hint`] come to at most, together. Every
/// waiting land keeps its hint, and a path has no length limit.
pub(crate) const HINT_BYTES: usize = 4096;

/// What checking one land against the write map may cost at most, in
/// [`Hint::cost`]. A land past it has no hint and keeps arrival order, so
/// one land cannot use up [`ORDER_COST`] and end the scan for the others.
/// 32 paths of 100 bytes and 10 levels stay below it.
pub(crate) const HINT_COST: usize = 32 * 1024;

/// The bytes [`WriteMap::touched_since`] hashes for `path`: the path
/// twice, looked up among written files and directories, and each of its
/// '/'-prefixes once. A deep path costs its length times its depth.
pub(crate) fn path_cost(path: &str) -> usize {
    path.match_indices('/')
        .fold(path.len().saturating_mul(2), |cost, (i, _)| {
            cost.saturating_add(i)
        })
}

/// Changes whose losses a ref remembers at most; the oldest go first.
pub(crate) const LOSS_ENTRIES: usize = if cfg!(test) { 8 } else { 4096 };

/// How long a ref remembers a change's losses after its last one. A redo
/// made by a person comes seconds to minutes after the conflict.
pub(crate) const LOSS_KEEP: Duration = Duration::from_secs(5 * 60);

/// What the order needs of a queued land, read once when it is queued.
#[derive(Debug)]
pub(crate) struct Hint {
    /// Its only parent.
    parent: ChangesetId,
    /// The paths it changes.
    paths: Box<[Box<str>]>,
    /// What names its change across redos, for [`Losses`].
    change: Hash,
    /// What checking it against the write map costs: the sum of
    /// [`path_cost`] over its paths.
    cost: usize,
}

impl Hint {
    /// `None` for a land the order cannot judge: a root, a merge, or one
    /// that changes more than [`HINT_PATHS`] paths, more than [`HINT_BYTES`]
    /// of them, or costs more than [`HINT_COST`] to check.
    pub(crate) fn of(cs: &Changeset) -> Option<Hint> {
        let [parent] = cs.parents.as_slice() else {
            return None;
        };
        if cs.changes.len() > HINT_PATHS {
            return None;
        }
        let (mut bytes, mut cost) = (0usize, 0usize);
        for p in cs.changes.keys() {
            bytes += p.as_str().len();
            cost = cost.saturating_add(path_cost(p.as_str()));
            if bytes > HINT_BYTES || cost > HINT_COST {
                return None;
            }
        }
        Some(Hint {
            parent: *parent,
            paths: cs.changes.keys().map(|p| p.as_str().into()).collect(),
            change: change_key(cs),
            cost,
        })
    }

    /// What checking it against the write map costs, in bytes hashed.
    pub(crate) fn cost(&self) -> usize {
        self.cost
    }

    /// What names this land's change across redos.
    pub(crate) fn change(&self) -> Hash {
        self.change
    }

    /// The parent this land builds on.
    pub(crate) fn parent(&self) -> ChangesetId {
        self.parent
    }

    /// Whether, as far as `map` knows, the land needs no merge onto the head
    /// it describes: its parent is a tip of the ref's first-parent line, and
    /// nothing it changes was written there since (the fast path's test). A
    /// stack's parent is not a tip, so a land never passes one it builds on.
    pub(crate) fn clear(&self, map: &WriteMap) -> bool {
        match map.base(self.parent) {
            Ok(since) => !self.paths.iter().any(|p| map.touched_since(since, p)),
            Err(_) => false,
        }
    }
}

/// What names a change across its redos: its author, its agent session if
/// it has one, and the paths it changes. Not its parent, message or
/// contents, which a redo changes. Two clients of one fleet that share an
/// author and change the same paths share a count; that only orders them.
/// Not the token: one token is often a whole fleet.
fn change_key(cs: &Changeset) -> Hash {
    let mut key = Vec::new();
    key.extend_from_slice(cs.author.as_bytes());
    key.push(0);
    if let Some(session) = cs.extra.get(EXTRA_AGENT_SESSION) {
        key.extend_from_slice(session.as_bytes());
    }
    for p in cs.changes.keys() {
        key.push(0);
        key.extend_from_slice(p.as_str().as_bytes());
    }
    Hash::of_blob(&key)
}

/// How often each recent change lost to a conflict on a ref, by
/// [`Hint::change`], so its redo can go before newcomers. In memory only: a
/// restart forgets it, which costs only the order. At most
/// [`LOSS_ENTRIES`] changes, each for [`LOSS_KEEP`] after its last loss,
/// and none once a ref's lands have been quiet that long.
#[derive(Debug, Default)]
pub(crate) struct Losses {
    by_change: HashMap<Hash, (u32, Instant)>,
    /// The same entries by the time of their last loss, oldest first.
    by_time: BTreeSet<(Instant, Hash)>,
}

impl Losses {
    /// `change` lost once more.
    pub(crate) fn lost(&mut self, change: Hash, now: Instant) {
        self.forget_old(now);
        let n = match self.by_change.remove(&change) {
            Some((n, at)) => {
                self.by_time.remove(&(at, change));
                n
            }
            None => 0,
        };
        self.by_change.insert(change, (n.saturating_add(1), now));
        self.by_time.insert((now, change));
        while self.by_change.len() > LOSS_ENTRIES {
            let Some((_, oldest)) = self.by_time.pop_first() else {
                break;
            };
            self.by_change.remove(&oldest);
        }
    }

    /// `change` landed: it needs no place any more.
    pub(crate) fn landed(&mut self, change: Hash) {
        if let Some((_, at)) = self.by_change.remove(&change) {
            self.by_time.remove(&(at, change));
        }
    }

    /// How often `change` lost, 0 if not within [`LOSS_KEEP`].
    pub(crate) fn count(&self, change: &Hash, now: Instant) -> u32 {
        match self.by_change.get(change) {
            Some((n, at)) if now.saturating_duration_since(*at) < LOSS_KEEP => *n,
            _ => 0,
        }
    }

    /// Drop the changes whose last loss is older than [`LOSS_KEEP`].
    pub(crate) fn forget_old(&mut self, now: Instant) {
        while let Some(&(at, change)) = self.by_time.first() {
            if now.saturating_duration_since(at) < LOSS_KEEP {
                break;
            }
            self.by_time.pop_first();
            self.by_change.remove(&change);
        }
    }

    /// Changes remembered.
    #[cfg(test)]
    pub(crate) fn len(&self) -> usize {
        self.by_change.len()
    }
}

/// What [`choose`] knows of one waiting land.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(crate) struct Facts {
    /// Its place in the ref's order of arrival.
    pub arrival: u64,
    /// It needs no merge, as far as the write map knows.
    pub clear: bool,
    /// Batches that went before it with a land that arrived after it.
    pub passed: u32,
    /// Times its change lost to a conflict recently ([`Losses`]).
    pub losses: u32,
}

/// Whether each of `lands` (in arrival order: changeset, land id, parent)
/// must keep its place among the lands that need a merge: it repeats an
/// earlier land's changeset or land id, whose answers depend on which goes
/// first, or another waiting land builds on it, which would otherwise find
/// lands between them. Neither then moves ahead of the other.
pub(crate) fn pinned<'a>(
    lands: impl Iterator<Item = (ChangesetId, Option<&'a LandId>, Option<ChangesetId>)> + Clone,
) -> Vec<bool> {
    let parents: HashSet<ChangesetId> = lands.clone().filter_map(|(_, _, p)| p).collect();
    let mut seen_cs = HashSet::new();
    let mut seen_ids = HashSet::new();
    lands
        .map(|(cs, id, _)| {
            let again = !seen_cs.insert(cs);
            let again_id = id.is_some_and(|id| !seen_ids.insert(id.as_bytes().to_vec()));
            again || again_id || parents.contains(&cs)
        })
        .collect()
}

/// The batch to take from `lands`, the waiting lands: up to `cap` indices,
/// in the order they replay, and the indices of the lands passed over by
/// it. Arrival is [`Facts::arrival`], not the place in `lands`.
///
/// First the lands already passed over [`PASS_BOUND`] times, then the lands
/// that need no merge, then the others; each group in arrival order, except
/// that among the lands needing no merge those that lost more often go
/// first. A land left out is passed over when the batch takes a land that
/// arrived after it: one needing a merge, behind lands that need none, or
/// one needing none, behind lands that lost more often.
pub(crate) fn choose(lands: &[Facts], cap: usize) -> (Vec<usize>, Vec<usize>) {
    let due = |f: &Facts| f.passed >= PASS_BOUND;
    let group = |keep: &dyn Fn(&Facts) -> bool| {
        let mut g: Vec<usize> = (0..lands.len()).filter(|&i| keep(&lands[i])).collect();
        g.sort_by_key(|&i| lands[i].arrival);
        g
    };
    let mut taken: Vec<usize> = Vec::with_capacity(cap.min(lands.len()));
    let due_ones = group(&|f| due(f));
    let mut clear = group(&|f| f.clear && !due(f));
    // Stable: equal counts keep arrival order.
    clear.sort_by_key(|&i| std::cmp::Reverse(lands[i].losses));
    let rest = group(&|f| !f.clear && !due(f));
    for i in due_ones.into_iter().chain(clear).chain(rest) {
        if taken.len() == cap {
            break;
        }
        taken.push(i);
    }
    let mut chosen = vec![false; lands.len()];
    for &i in &taken {
        chosen[i] = true;
    }
    // Left out, with a later arrival taken.
    let latest = taken.iter().map(|&i| lands[i].arrival).max();
    let passed = (0..lands.len())
        .filter(|&i| !chosen[i] && passed_by(lands[i].arrival, latest))
        .collect();
    (taken, passed)
}

/// Mark in `lands` the ones that need no merge, as far as [`choose`] can
/// take them: in the order it takes them (most losses, then arrival),
/// until `cap` less the due lands are found or the next land would take
/// the checks past [`ORDER_COST`]. A land not looked at is left out either
/// way, so the batch and its passes are those of looking at every land,
/// within the budget. `cost(i)` is the land's [`Hint::cost`], `None`
/// without a hint, and `clear(i)` whether it needs no merge; `pinned` lands
/// are never clear.
pub(crate) fn judge_clear(
    lands: &mut [Facts],
    pinned: &[bool],
    cap: usize,
    cost: impl Fn(usize) -> Option<usize>,
    mut clear: impl FnMut(usize) -> bool,
) {
    let due = lands.iter().filter(|f| f.passed >= PASS_BOUND).count();
    let mut want = cap.saturating_sub(due);
    let mut order: Vec<usize> = (0..lands.len())
        .filter(|&i| lands[i].passed < PASS_BOUND && !pinned[i])
        .collect();
    order.sort_by_key(|&i| (std::cmp::Reverse(lands[i].losses), lands[i].arrival));
    let mut budget = ORDER_COST;
    for i in order {
        if want == 0 {
            break;
        }
        let Some(n) = cost(i) else {
            continue;
        };
        if n > budget {
            break;
        }
        budget -= n;
        if clear(i) {
            lands[i].clear = true;
            want -= 1;
        }
    }
}

/// Whether a land that arrived `arrival`-th was passed over by a batch
/// whose latest-arriving land replayed is `latest`.
pub(crate) fn passed_by(arrival: u64, latest: Option<u64>) -> bool {
    latest.is_some_and(|latest| latest > arrival)
}
