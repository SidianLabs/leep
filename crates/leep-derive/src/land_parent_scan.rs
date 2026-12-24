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

use leep_core::changeset::EXTRA_REBASED_FROM;
use leep_core::squash_of::{
    changeset_look, SquashLooks, SquashOf, SQUASH_LOOKS_KIND, SQUASH_OF_KIND,
};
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
    /// changeset neither stored nor in a looks row, or holds more than
    /// [`HELD_SCAN`].
    Unknown,
}

/// What one land's parent walks read, kept for the whole land so each
/// changeset and each squash row is read once however many members walk
/// it.
#[derive(Default)]
pub(crate) struct Looks {
    /// Each changeset's [`look`]. Two that differ but hash alike count as
    /// alike: the safe side.
    pub(crate) of: HashMap<ChangesetId, u64>,
    /// Each changeset's squash rows, once read.
    rows: HashMap<ChangesetId, Squash>,
}

impl Looks {
    /// With the looks of `members` known.
    pub(crate) fn of_members<'a>(
        members: impl IntoIterator<Item = (&'a ChangesetId, &'a Changeset)>,
    ) -> Self {
        Looks {
            of: members.into_iter().map(|(id, c)| (*id, look(c))).collect(),
            rows: HashMap::new(),
        }
    }
}

/// A changeset's `squash-of-v1` and `squash-looks-v1` rows, as read.
enum Squash {
    /// No squash row: not a squash, or one stored without a row.
    None,
    /// A `squash-of-v1` row that does not decode.
    Damaged,
    /// What it holds, with their looks when its `squash-looks-v1` row
    /// decodes and has one look for each.
    Holds(Vec<ChangesetId>, Option<Vec<u64>>),
}

/// The look of `cs` ([`changeset_look`]), the same one a squash's
/// `squash-looks-v1` row stores.
pub(crate) fn look(cs: &Changeset) -> u64 {
    changeset_look(&cs.author, cs.timestamp, &cs.message)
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
        looks.of.insert(o, me);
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
            // A look may come from a squash's looks row, without its
            // changeset: that one is read too, for its parents, and one not
            // stored answers unknown as before.
            let want: Vec<ChangesetId> = level
                .iter()
                .filter(|id| !looks.of.contains_key(id) || self.cached_parents(**id).is_none())
                .copied()
                .collect();
            if !want.is_empty() {
                let found = self.meta().get_changesets(&want).await?;
                for (id, c) in want.into_iter().zip(found) {
                    let Some(c) = c else {
                        return Ok(Holds::Unknown);
                    };
                    looks.of.insert(id, look(&c));
                    self.remember_parents(id, c.parents.into());
                }
            }
            let mut next = Vec::new();
            for id in level {
                if chain.contains(&id) || looks.of[&id] == me {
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
    /// row names a changeset of `chain` or one whose look is `me`, the look
    /// taken from its `squash-looks-v1` row (ADR 0138), so a changeset
    /// swept since is still compared, or else read. A squash's row lists
    /// what squashes inside it hold, but the rows of the changesets it
    /// names are read too, to any depth, so a row written otherwise is
    /// still followed. Read only once the walk found nothing, both kinds in
    /// one batched read per [`MAX_BATCH`] changesets not read before in
    /// this land, nearly always all absent. A `squash-of-v1` row that does
    /// not decode, or a changeset named but neither stored nor in a looks
    /// row (a squash made before ADR 0138 whose review ref was swept),
    /// leaves it [`Holds::Unknown`] unless another answers yes.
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
        let mut read: HashSet<ChangesetId> = walked.iter().copied().collect();
        let mut rows_of = walked.to_vec();
        let mut unsure = false;
        let mut total = 0;
        while !rows_of.is_empty() {
            self.read_squash_rows(&rows_of, looks).await?;
            let mut held = Vec::new();
            for id in &rows_of {
                match &looks.rows[id] {
                    Squash::None => {}
                    Squash::Damaged => unsure = true,
                    Squash::Holds(holds, row_looks) => {
                        for (i, &h) in holds.iter().enumerate() {
                            if chain.contains(&h) {
                                return Ok(Holds::Yes);
                            }
                            if let Some(l) = row_looks.as_ref().map(|l| l[i]) {
                                if l == me {
                                    return Ok(Holds::Yes);
                                }
                                looks.of.entry(h).or_insert(l);
                            }
                            if read.insert(h) {
                                held.push(h);
                            }
                        }
                    }
                }
            }
            total += held.len();
            if total > HELD_SCAN {
                return Ok(Holds::Unknown);
            }
            let want: Vec<ChangesetId> = held
                .iter()
                .filter(|h| !looks.of.contains_key(h))
                .copied()
                .collect();
            for ids in want.chunks(crate::prefetch::MAX_BATCH) {
                let found = self.meta().get_changesets(ids).await?;
                for (&id, c) in ids.iter().zip(found) {
                    match c {
                        Some(c) => {
                            looks.of.insert(id, look(&c));
                        }
                        None => unsure = true,
                    }
                }
            }
            if held.iter().any(|h| looks.of.get(h) == Some(&me)) {
                return Ok(Holds::Yes);
            }
            rows_of = held;
        }
        Ok(if unsure { Holds::Unknown } else { Holds::No })
    }

    /// Read into `looks` the squash rows of those of `ids` not read
    /// before: both kinds in one call per [`MAX_BATCH`](crate::prefetch::MAX_BATCH).
    async fn read_squash_rows(&self, ids: &[ChangesetId], looks: &mut Looks) -> Result<()> {
        let want: Vec<ChangesetId> = ids
            .iter()
            .filter(|id| !looks.rows.contains_key(id))
            .copied()
            .collect();
        for ids in want.chunks(crate::prefetch::MAX_BATCH) {
            let keys: Vec<_> = ids.iter().map(|c| c.0).collect();
            let reads = [(SQUASH_OF_KIND, &keys[..]), (SQUASH_LOOKS_KIND, &keys[..])];
            let mut got = self.meta().get_derived_kinds(&reads).await?;
            let (Some(row_looks), Some(rows)) = (got.pop(), got.pop()) else {
                return Err(leep_core::Error::Storage(
                    "get_derived_kinds answered fewer kinds than asked".into(),
                ));
            };
            for ((&id, row), l) in ids.iter().zip(rows).zip(row_looks) {
                let squash = match row.map(|b| SquashOf::decode(&b)) {
                    None => Squash::None,
                    Some(Err(_)) => Squash::Damaged,
                    Some(Ok(row)) => {
                        let l = l
                            .and_then(|b| SquashLooks::decode(&b).ok())
                            .and_then(|l| Some(l.of(&row)?.map(|(_, l)| l).collect()));
                        Squash::Holds(row.holds, l)
                    }
                };
                looks.rows.insert(id, squash);
            }
        }
        Ok(())
    }
}
