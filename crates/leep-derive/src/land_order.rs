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
//! for any order of arrival. A land that needs a merge is passed over at
//! most [`PASS_BOUND`] times, and then goes in before any land that needs
//! none.

use std::collections::HashSet;

use leep_core::{Changeset, ChangesetId, LandId};

use crate::land_fast::WriteMap;

/// Batches that may take lands needing no merge ahead of a land that needs
/// one. In the next batch it goes in before them, whatever arrives.
pub(crate) const PASS_BOUND: u32 = 2;

/// Waiting lands a batch looks at; those behind them wait in arrival order.
/// Bounds the work done under the queue's lock.
pub(crate) const ORDER_SCAN: usize = 1024;

/// Paths a land's [`Hint`] holds at most. A land that changes more is taken
/// in arrival order.
pub(crate) const HINT_PATHS: usize = 256;

/// What the order needs of a queued land, read once when it is queued.
#[derive(Debug)]
pub(crate) struct Hint {
    /// Its only parent.
    parent: ChangesetId,
    /// The paths it changes.
    paths: Box<[Box<str>]>,
}

impl Hint {
    /// `None` for a land the order cannot judge: a root, a merge, or one
    /// that changes more than [`HINT_PATHS`] paths.
    pub(crate) fn of(cs: &Changeset) -> Option<Hint> {
        match cs.parents.as_slice() {
            [parent] if cs.changes.len() <= HINT_PATHS => Some(Hint {
                parent: *parent,
                paths: cs.changes.keys().map(|p| p.as_str().into()).collect(),
            }),
            _ => None,
        }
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

/// What [`choose`] knows of one waiting land.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(crate) struct Facts {
    /// It needs no merge, as far as the write map knows.
    pub clear: bool,
    /// Batches that took a land needing no merge that arrived after it.
    pub passed: u32,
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

/// The batch to take from `lands`, the waiting lands in arrival order: up to
/// `cap` indices, in the order they replay, and the indices of the lands
/// passed over by it.
///
/// First the lands already passed over [`PASS_BOUND`] times, then the lands
/// that need no merge, then the others; each group in arrival order. A land
/// left out is passed over when the batch takes a land needing no merge
/// that arrived after it, and only a land that needs a merge can be.
pub(crate) fn choose(lands: &[Facts], cap: usize) -> (Vec<usize>, Vec<usize>) {
    let due = |f: &Facts| !f.clear && f.passed >= PASS_BOUND;
    let mut taken: Vec<usize> = Vec::with_capacity(cap.min(lands.len()));
    let groups: [&dyn Fn(&Facts) -> bool; 3] =
        [&|f| due(f), &|f| f.clear, &|f| !f.clear && !due(f)];
    for group in groups {
        for (i, f) in lands.iter().enumerate() {
            if taken.len() == cap {
                break;
            }
            if group(f) {
                taken.push(i);
            }
        }
    }
    let mut chosen = vec![false; lands.len()];
    for &i in &taken {
        chosen[i] = true;
    }
    // The latest-arriving land needing no merge the batch took.
    let last_clear = taken.iter().copied().filter(|&i| lands[i].clear).max();
    let passed = match last_clear {
        Some(last) => (0..last)
            .filter(|&i| !chosen[i] && !lands[i].clear)
            .collect(),
        None => Vec::new(),
    };
    (taken, passed)
}
