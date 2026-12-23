//! The parent's side of the land's skip rule (ADR 0135): whether a stack
//! member's own parent already holds the change the member copies. A copy
//! made onto a parent that had the change is the change applied again on
//! purpose (a cherry-pick after a revert), and lands or conflicts.
//!
//! The change is held when the parent's history has the member's origin,
//! anything that origin was itself copied from, or a server copy of any of
//! them. None of those can be an ancestor of the first changeset of that
//! chain: each copy's id hashes its origin's id. So one walk from the
//! parent answers for the whole chain, and stops wherever it meets that
//! first changeset's history, found by first-parent jumps rather than an
//! ancestry search per changeset, which on a branch forked far below the
//! origin walked the head's history once per changeset met.

use std::collections::{HashMap, HashSet};

use leep_core::changeset::EXTRA_REBASED_FROM;
use leep_core::{ChangesetId, Result};

use crate::land::LANDED_COPY_SCAN;
use crate::signatures::MAX_REBASE_CHAIN;
use crate::Repo;

/// What [`Repo::parent_holds`] found.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Holds {
    Yes,
    /// Certain: every changeset that could hold it was read.
    No,
    /// The walk stopped at [`LANDED_COPY_SCAN`], or a row on the way is
    /// damaged or its chain too long.
    Unknown,
}

/// Steps of the first-parent search for the walk's floor: one per member
/// of a stack up to the land's cap, and jumps for the rest. Only here;
/// other callers keep their own bound.
const FLOOR_STEPS: usize = LANDED_COPY_SCAN + 64;

impl Repo {
    /// Whether `parent`'s history holds the change of `o` (a changeset the
    /// head has, which a member of the stack on `parent` is a server copy
    /// of): `o`, what `o` was copied from (its `rebased-origin-v1` rows,
    /// followed to the first), or a server copy of any of them, a copy of
    /// a copy included.
    ///
    /// The walk goes by hops from `parent`. It does not go below the first
    /// changeset common to the first-parent chains of `parent` and the
    /// chain's first changeset (searched from `fork`, the stack's base,
    /// which is on `parent`'s first-parent chain), nor into a merge's other
    /// parent that lies on
    /// that changeset's first-parent chain (a branch that merged an older
    /// main): both are that changeset's proper ancestors. A changeset of
    /// the chain is looked for before either stop. A last link naming a
    /// changeset not stored, or one claiming an origin without a row, is
    /// [`Holds::Unknown`]: the chain may go on past it. Everything else it meets
    /// is read, whatever its generation. That may read more than needed,
    /// never less; [`LANDED_COPY_SCAN`] bounds it, and past it the answer
    /// is [`Holds::Unknown`]. The rows read are kept in `origins`.
    pub(crate) async fn parent_holds(
        &self,
        o: ChangesetId,
        parent: ChangesetId,
        fork: Option<ChangesetId>,
        origins: &mut HashMap<ChangesetId, Option<ChangesetId>>,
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
        // A link names `first`: it must be stored and be no copy, or the
        // chain may go on past it (a middle copy swept with its row, or a
        // changeset claiming an origin without the server's row).
        if first != o {
            match self.get_changeset(first).await {
                Ok(c) if !c.extra.contains_key(EXTRA_REBASED_FROM) => {}
                Ok(_) | Err(leep_core::Error::NotFound(_)) => return Ok(Holds::Unknown),
                Err(e) => return Err(e),
            }
        }
        // From the stack's base rather than `parent`: the members between
        // them are walked anyway, and stepping down them again for every
        // member made a stack's scans cost its length squared. The floor is
        // then the same or lower, which only widens the walk.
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
        let first_gen = self.generation(first).await?;

        let mut seen = HashSet::from([parent]);
        let mut level = vec![parent];
        let mut scanned = 0;
        let mut cut = false;
        // Each scanned copy's origin, and the copy it leads back to.
        let mut lead: HashMap<ChangesetId, ChangesetId> = HashMap::new();
        'walk: while !level.is_empty() {
            let want: Vec<ChangesetId> = level
                .iter()
                .filter(|id| !origins.contains_key(id))
                .copied()
                .collect();
            if !self.read_origins(want, origins).await?.is_empty() {
                return Ok(Holds::Unknown);
            }
            let mut next = Vec::new();
            for id in level {
                if chain.contains(&id) {
                    return Ok(Holds::Yes);
                }
                match origins.get(&id).copied().flatten() {
                    Some(x) if chain.contains(&x) => return Ok(Holds::Yes),
                    Some(x) => {
                        lead.entry(x).or_insert(id);
                    }
                    None => {}
                }
                scanned += 1;
                if scanned >= LANDED_COPY_SCAN {
                    cut = true;
                    break 'walk;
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
                    if i > 0 {
                        let g = self.generation(p).await?;
                        if g <= first_gen && self.on_first_parent_chain(p, g, first).await? {
                            continue;
                        }
                    }
                    next.push(p);
                }
            }
            level = next;
        }
        if self
            .copy_of_a_copy(&chain, o, lead, origins)
            .await?
            .is_some()
        {
            return Ok(Holds::Yes);
        }
        Ok(if cut { Holds::Unknown } else { Holds::No })
    }
}
