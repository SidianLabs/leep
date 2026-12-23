//! The parent's side of the land's skip rule (ADR 0135): whether a stack
//! member's own parent already holds the change the member copies. A copy
//! made onto a parent that had the change is the change applied again on
//! purpose (a cherry-pick after a revert), and lands or conflicts.
//!
//! The change is held when the parent's history has the member's origin,
//! anything that origin was itself copied from, or a server copy of any of
//! them. Every server copy has kept its original's author, timestamp and
//! message (`rebased_copy`, since the first server), so each of those has
//! the origin's three; the walk compares every changeset it reads with
//! them, and needs no row but the origin's own chain, which a sweep of a
//! middle copy or a copy older than the rows would cut. A changeset that
//! only looks alike counts too: that member replays, the safe side.
//!
//! None of them can be an ancestor of the first changeset of the origin's
//! chain: each copy's id hashes its origin's id. A changeset that only
//! looks alike may be, and is then not seen, which is right: it is no
//! copy. So while that changeset is stored, the walk stops wherever it
//! meets its history, found by first-parent jumps rather than an ancestry
//! search per changeset, which on a branch forked far below the origin
//! walked the head's history once per changeset met.
//!
//! A squash (ADR 0129) holds the changesets of the tip it squashed without
//! having them in its history, and has its own message: its
//! `squash-of-v1` row names them, and the walk reads them as if they were
//! in the parent's history. Otherwise a branch that took the change in
//! through a squash, reverted it and picked it again would have the pick
//! left out of its land, and the change would be lost.

use std::collections::{HashMap, HashSet};
use std::hash::{Hash as _, Hasher as _};

use leep_core::changeset::EXTRA_REBASED_FROM;
use leep_core::squash_of::{SquashOf, SQUASH_OF_KIND};
use leep_core::{Changeset, ChangesetId, Result};

use crate::land::LANDED_COPY_SCAN;
use crate::signatures::MAX_REBASE_CHAIN;
use crate::Repo;

/// What [`Repo::parent_holds`] found.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Holds {
    /// The parent's history has the change, or a changeset with its
    /// author, timestamp and message.
    Yes,
    /// Certain: every changeset that could hold it was read.
    No,
    /// The walk stopped at [`LANDED_COPY_SCAN`], a row of the origin's
    /// chain is damaged or the chain too long, a changeset of the parent's
    /// history is not stored, or a squash there has a damaged row, names a
    /// changeset not stored or holds more than [`HELD_SCAN`].
    Unknown,
}

/// Each changeset's author, timestamp and message, hashed: what one land's
/// parent walks compared, so each is read once however many members walk
/// it. Two that differ but hash alike count as alike: the safe side.
pub(crate) type Looks = HashMap<ChangesetId, u64>;

/// The key of [`Looks`] for `cs`.
pub(crate) fn look(cs: &Changeset) -> u64 {
    let mut h = std::collections::hash_map::DefaultHasher::new();
    (&cs.author, cs.timestamp, &cs.message).hash(&mut h);
    h.finish()
}

/// Steps of the first-parent search for the walk's floor: one per member
/// of a stack up to the land's cap, and jumps for the rest. Only here;
/// other callers keep their own bound.
const FLOOR_STEPS: usize = LANDED_COPY_SCAN + 64;

/// Most changesets the squashes of one walk may hold, nested ones
/// included, before the answer is [`Holds::Unknown`].
pub(crate) const HELD_SCAN: usize = 4 * LANDED_COPY_SCAN;

impl Repo {
    /// Whether `parent`'s history holds the change of `o` (a changeset the
    /// head has, which a member of the stack on `parent` is a server copy
    /// of): `o`, what `o` was copied from (its `rebased-origin-v1` rows,
    /// followed to the first), or a server copy of any of them, a copy of
    /// a copy included.
    ///
    /// The walk goes by hops from `parent`. While the chain's first
    /// changeset is stored and no copy, it does not go below the first
    /// changeset common to the first-parent chains of `parent` and that one
    /// (searched from `fork`, the stack's base, which is on `parent`'s
    /// first-parent chain), nor into a merge's other parent that lies on
    /// that changeset's first-parent chain (a branch that merged an older
    /// main): both are that changeset's proper ancestors. A changeset of
    /// the chain is looked for before either stop. A last link naming a
    /// changeset not stored (a middle copy swept with its row), or one
    /// claiming an origin without a row, may have the chain go on past it,
    /// to changesets whose history is unknown: the walk then has no stop.
    /// Everything else it meets is read, whatever its generation. That may
    /// read more than needed, never less; [`LANDED_COPY_SCAN`] bounds it,
    /// and past it the answer is [`Holds::Unknown`]. What a squash it read
    /// holds counts as read ([`Repo::squashes_hold`]). The rows read are
    /// kept in `origins`, the changesets' looks in `looks`.
    pub(crate) async fn parent_holds(
        &self,
        o: ChangesetId,
        parent: ChangesetId,
        fork: Option<ChangesetId>,
        origins: &mut HashMap<ChangesetId, Option<ChangesetId>>,
        looks: &mut Looks,
    ) -> Result<Holds> {
        let mut chain: HashSet<ChangesetId> = HashSet::from([o]);
        let mut first = o;
        loop {
            if !origins.contains_key(&first)
                && !self.read_origins(vec![first], origins).await?.is_empty()
            {
                return Ok(Holds::Unknown);
            }
            match origins.get(&first).copied().flatten() {
                None => break,
                Some(next) => {
                    if chain.len() >= MAX_REBASE_CHAIN || !chain.insert(next) {
                        return Ok(Holds::Unknown);
                    }
                    first = next;
                }
            }
        }
        let oc = self.get_changeset(o).await?;
        let me = look(&oc);
        looks.insert(o, me);
        // A first changeset not stored, or one that claims an origin all the
        // same (a copy from a server older than the rows), leaves its
        // history unknown: its original can even be its ancestor, a change
        // picked again onto a revert of it.
        let known = if first == o {
            !oc.extra.contains_key(EXTRA_REBASED_FROM)
        } else {
            match self.get_changeset(first).await {
                Ok(c) => !c.extra.contains_key(EXTRA_REBASED_FROM),
                Err(leep_core::Error::NotFound(_)) => false,
                Err(e) => return Err(e),
            }
        };
        // From the stack's base rather than `parent`: the members between
        // them are walked anyway, and stepping down them again for every
        // member made a stack's scans cost its length squared. The floor is
        // then the same or lower, which only widens the walk.
        let (floor, first_gen) = if known {
            let floor = self
                .first_parent_lca(fork.unwrap_or(parent), first, FLOOR_STEPS)
                .await?;
            if floor == Some(first) {
                return Ok(Holds::Yes);
            }
            // `parent` is an ancestor of `first`: its whole history is.
            if floor == Some(parent) {
                return Ok(Holds::No);
            }
            (floor, Some(self.generation(first).await?))
        } else {
            (None, None)
        };

        let mut seen = HashSet::from([parent]);
        let mut level = vec![parent];
        let mut walked = Vec::new();
        let mut scanned = 0;
        while !level.is_empty() {
            let room = LANDED_COPY_SCAN - scanned;
            let cut = level.len() > room;
            level.truncate(room);
            scanned += level.len();
            walked.extend_from_slice(&level);
            let want: Vec<ChangesetId> = level
                .iter()
                .filter(|id| !looks.contains_key(id))
                .copied()
                .collect();
            if !want.is_empty() {
                let found = self.meta().get_changesets(&want).await?;
                for (id, c) in want.into_iter().zip(found) {
                    let Some(c) = c else {
                        return Ok(Holds::Unknown);
                    };
                    looks.insert(id, look(&c));
                    self.remember_parents(id, c.parents.into());
                }
            }
            let mut next = Vec::new();
            for id in level {
                if chain.contains(&id) || looks[&id] == me {
                    return Ok(Holds::Yes);
                }
                for (i, &p) in self.parents(id).await?.iter().enumerate() {
                    // The chain itself, before any stop: the stops pass over
                    // `first`'s ancestors, and `first` is one of its own.
                    if chain.contains(&p) {
                        return Ok(Holds::Yes);
                    }
                    if Some(p) == floor || !seen.insert(p) {
                        continue;
                    }
                    if let Some(first_gen) = first_gen.filter(|_| i > 0) {
                        let g = self.generation(p).await?;
                        if g <= first_gen && self.on_first_parent_chain(p, g, first).await? {
                            continue;
                        }
                    }
                    next.push(p);
                }
            }
            if cut {
                return Ok(Holds::Unknown);
            }
            level = next;
        }
        self.squashes_hold(&walked, &chain, me, looks).await
    }

    /// Whether a squash among `walked` holds the change: its `squash-of-v1`
    /// row names a changeset of `chain` or one whose look is `me`. A
    /// squash's row lists what squashes inside it hold, but the rows of
    /// the changesets it names are read too, to any depth, so a row
    /// written otherwise is still followed. Read only once the walk found
    /// nothing: one batched row read per [`MAX_BATCH`] changesets walked,
    /// nearly always all absent. A row that does not decode, or a
    /// changeset named but not stored (swept once its review ref was
    /// deleted), leaves it [`Holds::Unknown`] unless another answers yes.
    ///
    /// A squash made without a row (by a server older than ADR 0129, or
    /// one whose claim was refused, which `leep land --squash` warns of)
    /// is an ordinary changeset here.
    ///
    /// [`MAX_BATCH`]: crate::prefetch::MAX_BATCH
    pub(crate) async fn squashes_hold(
        &self,
        walked: &[ChangesetId],
        chain: &HashSet<ChangesetId>,
        me: u64,
        looks: &mut Looks,
    ) -> Result<Holds> {
        let batch = crate::prefetch::MAX_BATCH;
        let mut read: HashSet<ChangesetId> = walked.iter().copied().collect();
        let mut rows_of = walked.to_vec();
        let mut unsure = false;
        let mut total = 0;
        while !rows_of.is_empty() {
            let mut held = Vec::new();
            for ids in rows_of.chunks(batch) {
                let keys: Vec<_> = ids.iter().map(|c| c.0).collect();
                let rows = self.meta().get_derived_many(SQUASH_OF_KIND, &keys).await?;
                for row in rows.into_iter().flatten() {
                    match SquashOf::decode(&row) {
                        Ok(row) => held.extend(row.holds),
                        Err(_) => unsure = true,
                    }
                }
            }
            held.retain(|h| read.insert(*h));
            if held.iter().any(|h| chain.contains(h)) {
                return Ok(Holds::Yes);
            }
            total += held.len();
            if total > HELD_SCAN {
                return Ok(Holds::Unknown);
            }
            let want: Vec<ChangesetId> = held
                .iter()
                .filter(|h| !looks.contains_key(h))
                .copied()
                .collect();
            for ids in want.chunks(batch) {
                let found = self.meta().get_changesets(ids).await?;
                for (&id, c) in ids.iter().zip(found) {
                    match c {
                        Some(c) => {
                            looks.insert(id, look(&c));
                        }
                        None => unsure = true,
                    }
                }
            }
            if held.iter().any(|h| looks.get(h) == Some(&me)) {
                return Ok(Holds::Yes);
            }
            rows_of = held;
        }
        Ok(if unsure { Holds::Unknown } else { Holds::No })
    }
}
