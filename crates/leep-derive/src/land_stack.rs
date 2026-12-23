//! Which changesets a land replays: the first-parent chain from the
//! landing changeset down to where it joins the head's history, or to an
//! entry whose server copy the head has.
//!
//! Whether a parent on that chain is in the head's history was one
//! ancestry search per member. For a stack forked far below the head, each
//! walked the head's history down to the member's generation: a stack of
//! 200 forked 20,000 changesets below took seconds in the ref's land queue.
//! A changeset on the landing changeset's chain is in the head's history
//! exactly when it is a common ancestor of the two, so at or behind one of
//! their maximal common ancestors; those are found once per land, by one
//! walk, and every member is answered from them.

use std::collections::HashMap;

use leep_core::{Changeset, ChangesetId, Error, Result};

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

/// Whether changesets on `cs`'s first-parent chain are in `head`'s
/// history, asked newest first.
struct Joins {
    cs: ChangesetId,
    head: ChangesetId,
    /// The maximal common ancestors of `cs` and `head` with their
    /// generations, once a parent needed them.
    bases: Option<Vec<(u64, ChangesetId)>>,
}

impl Joins {
    async fn in_head(
        &mut self,
        repo: &Repo,
        p: ChangesetId,
        deadline: ReplayDeadline<'_>,
    ) -> Result<bool> {
        if self.bases.is_none() {
            // The cheap answers first: one changeset on the head, or a
            // stack on its first-parent chain, needs no walk.
            if p == self.head {
                return Ok(true);
            }
            let g = repo.generation(p).await?;
            if repo.generation(self.head).await? <= g {
                return Ok(false);
            }
            if repo.on_first_parent_chain(p, g, self.head).await? {
                return Ok(true);
            }
            // One walk for the whole stack, about what the first member's
            // own search walked; the land's deadline bounds it.
            let heads =
                match tokio::time::timeout_at(deadline.at, repo.common_heads(self.cs, self.head))
                    .await
                {
                    Ok(heads) => heads?,
                    Err(_) => return Err(past_deadline(deadline.target_ref)),
                };
            let mut bases = Vec::with_capacity(heads.len());
            for b in heads {
                bases.push((repo.generation(b).await?, b));
            }
            self.bases = Some(bases);
        }
        let g = repo.generation(p).await?;
        for &(bg, b) in self.bases.as_deref().unwrap_or_default() {
            if g <= bg && (p == b || repo.is_ancestor(p, b).await?) {
                return Ok(true);
            }
        }
        Ok(false)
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
        let mut joins = Joins {
            cs,
            head,
            bases: None,
        };
        let mut cur = cs;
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
            match parent {
                Some(p) if joins.in_head(self, p, deadline).await? => {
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
