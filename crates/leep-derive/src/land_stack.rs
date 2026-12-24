//! Which changesets a land replays: the first-parent chain from the
//! landing changeset down to where it joins the head's history, or to an
//! entry whose server copy the head has.
//!
//! Whether a parent on that chain is in the head's history was one
//! ancestry search per member. For a stack forked far below the head, each
//! walked the head's history down to the member's generation: a stack of
//! 200 forked 20,000 changesets below took seconds in the ref's land queue.
//! Now one walk of the head's history is kept for the whole stack
//! ([`Ancestors`]): members are asked newest first, at falling generations,
//! so each continues the walk down to its parent's generation and no
//! further. The stack costs what its lowest member's own search cost, and
//! only the head's side is walked: a land on a long branch whose earlier
//! pieces landed as copies does not walk the branch.

use std::collections::HashMap;

use leep_core::{Changeset, ChangesetId, Error, Result};

use crate::ancestry::Ancestors;
use crate::land::{past_deadline, ReplayDeadline, MAX_LAND_STACK};
use crate::Repo;

/// What [`Repo::collect_stack`] found.
pub(crate) struct Collected {
    /// Newest first.
    pub(crate) stack: Vec<ChangesetId>,
    pub(crate) members: Vec<Changeset>,
    /// Where the stack stops: the head's history, or an entry whose copy
    /// the head has.
    pub(crate) fork: Option<ChangesetId>,
    /// Whether `fork` is in `head`'s history (not a member whose copy is).
    pub(crate) trunk: bool,
}

/// Whether changesets on the landing changeset's first-parent chain are
/// in `head`'s history, asked newest first.
struct Joins {
    head: ChangesetId,
    /// The head's history, walked as far as a parent needed.
    walk: Option<Ancestors>,
}

impl Joins {
    async fn in_head(
        &mut self,
        repo: &Repo,
        p: ChangesetId,
        g: u64,
        deadline: ReplayDeadline<'_>,
    ) -> Result<bool> {
        if p == self.head {
            return Ok(true);
        }
        let walk = match &mut self.walk {
            Some(walk) => walk,
            None => {
                // The cheap answers first: a parent at or above the head's
                // generation, or a stack on its first-parent chain, needs
                // no walk. Once the walk has started, the parent that ends
                // the stack is found by continuing it, which costs what
                // that member's own search cost.
                let hg = repo.generation(self.head).await?;
                if hg <= g {
                    return Ok(false);
                }
                if repo.on_first_parent_chain(p, g, self.head).await? {
                    return Ok(true);
                }
                self.walk.insert(Ancestors::new(self.head, hg))
            }
        };
        // The deadline is checked inside the walk: an in-memory store never
        // makes a read wait, so a timeout around it would never fire.
        match walk.contains_by(repo, p, g, Some(deadline.at)).await? {
            Some(found) => Ok(found),
            None => Err(past_deadline(deadline.target_ref)),
        }
    }
}

impl Repo {
    /// The stack a land of `cs` onto `head` replays. Errors as a land
    /// answers them: a member that is a merge, or a stack longer than
    /// [`MAX_LAND_STACK`] (400), and past the deadline (409).
    pub(crate) async fn collect_stack(
        &self,
        cs: ChangesetId,
        head: ChangesetId,
        origins: &mut HashMap<ChangesetId, Option<ChangesetId>>,
        deadline: ReplayDeadline<'_>,
    ) -> Result<Collected> {
        let mut stack = Vec::new();
        let mut members = Vec::new();
        let mut fork = None;
        let mut trunk = false;
        let mut joins = Joins { head, walk: None };
        let mut cur = cs;
        // A member has one parent, one generation below it: known without
        // a read, and kept for the landed-copy scan, which asks too.
        let mut cur_gen = self.generation(cs).await?;
        loop {
            deadline.check()?;
            let c = self.get_changeset(cur).await?;
            if c.parents.len() > 1 {
                return Err(Error::Invalid(format!(
                    "cannot land {cs}: unlanded changeset {cur} is a merge; merge {head} into it instead"
                )));
            }
            stack.push(cur);
            let parent = c.parents.first().copied();
            members.push(c);
            let parent_gen = cur_gen.saturating_sub(1);
            if let Some(p) = parent {
                self.remember_generation(p, parent_gen);
            }
            match parent {
                Some(p) if joins.in_head(self, p, parent_gen, deadline).await? => {
                    fork = Some(p);
                    trunk = true;
                    break;
                }
                Some(p) => {
                    if self.landed_copy(p, head, origins).await?.is_some() {
                        fork = Some(p);
                        break;
                    }
                    // `p` would be one member more: a stack of exactly the
                    // cap still lands.
                    if stack.len() >= MAX_LAND_STACK {
                        return Err(Error::Invalid(format!(
                            "cannot land {cs}: its stack of unlanded changesets is longer \
                             than {MAX_LAND_STACK}; land it in pieces, an ancestor first"
                        )));
                    }
                    cur = p;
                    cur_gen = parent_gen;
                }
                None => break,
            }
        }
        Ok(Collected {
            stack,
            members,
            fork,
            trunk,
        })
    }

    /// [`Repo::collect_stack`] as it was, one ancestry search per member:
    /// the reference the tests hold it to.
    #[cfg(test)]
    pub(crate) async fn collect_stack_reference(
        &self,
        cs: ChangesetId,
        head: ChangesetId,
        origins: &mut HashMap<ChangesetId, Option<ChangesetId>>,
    ) -> Result<Collected> {
        let mut stack = Vec::new();
        let mut members = Vec::new();
        let mut fork = None;
        let mut trunk = false;
        let mut cur = cs;
        loop {
            let c = self.get_changeset(cur).await?;
            if c.parents.len() > 1 {
                return Err(Error::Invalid(format!(
                    "cannot land {cs}: unlanded changeset {cur} is a merge; merge {head} into it instead"
                )));
            }
            stack.push(cur);
            let parent = c.parents.first().copied();
            members.push(c);
            match parent {
                Some(p) if self.is_ancestor(p, head).await? => {
                    fork = Some(p);
                    trunk = true;
                    break;
                }
                Some(p) => {
                    if self.landed_copy(p, head, origins).await?.is_some() {
                        fork = Some(p);
                        break;
                    }
                    if stack.len() >= MAX_LAND_STACK {
                        return Err(Error::Invalid(format!(
                            "cannot land {cs}: its stack of unlanded changesets is longer \
                             than {MAX_LAND_STACK}; land it in pieces, an ancestor first"
                        )));
                    }
                    cur = p;
                }
                None => break,
            }
        }
        Ok(Collected {
            stack,
            members,
            fork,
            trunk,
        })
    }
}
