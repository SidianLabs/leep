//! Local commits that `sync` and `rebase` need not replay: one whose copy
//! the target already holds (a land whose working copy could not follow it,
//! say), and one whose replay comes out empty. Replaying them would add a
//! second, empty copy that the next land sends (ADR 0135).

use leep_core::api::{LandedCopiesRequest, FEATURE_LANDED_COPIES, MAX_LANDED_COPIES};
use leep_core::ChangesetId;
use serde::Serialize;

use crate::commands::Ctx;
use crate::error::Result;
use crate::fmt::short;

/// A local commit left out of a replay.
#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
pub struct Skipped {
    pub commit: ChangesetId,
    /// The target's copy of it, when that is why.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub landed_as: Option<ChangesetId>,
    /// `landed` (the target has its copy) or `empty` (the target already
    /// had its change).
    pub why: &'static str,
}

impl Skipped {
    /// The line `sync` and `rebase` print for it.
    pub fn line(&self, target: &str) -> String {
        match self.landed_as {
            Some(copy) => format!(
                "Skipped {}: it is already on {target} as {}",
                short(self.commit),
                short(copy)
            ),
            None => format!(
                "Skipped {}: {target} already has its change",
                short(self.commit)
            ),
        }
    }
}

/// For each of `stack`, the copy of it `onto`'s history holds, as `land`
/// finds one. All `None` from a server that cannot say, so the replay goes
/// on as before.
pub fn copies(
    ctx: &Ctx,
    onto: ChangesetId,
    stack: &[ChangesetId],
) -> Result<Vec<Option<ChangesetId>>> {
    let none = vec![None; stack.len()];
    if stack.is_empty() || stack.len() > MAX_LANDED_COPIES {
        return Ok(none);
    }
    match ctx.client.server_features() {
        Ok(f) if f.iter().any(|f| f == FEATURE_LANDED_COPIES) => {}
        _ => return Ok(none),
    }
    let resp = ctx.client.landed_copies(&LandedCopiesRequest {
        onto,
        changesets: stack.to_vec(),
    })?;
    // An answer of the wrong length is no answer.
    Ok(if resp.copies.len() == stack.len() {
        resp.copies
    } else {
        none
    })
}

/// Whether the server's `copy` of `original` changes nothing while
/// `original` did: the target already had the change. A commit empty on
/// purpose is kept.
pub fn came_out_empty(ctx: &Ctx, original: ChangesetId, copy: ChangesetId) -> Result<bool> {
    if copy == original {
        return Ok(false);
    }
    let copy = ctx.cache.changeset(&ctx.client, &copy)?;
    if !copy.changeset.changes.is_empty() {
        return Ok(false);
    }
    let original = ctx.cache.changeset(&ctx.client, &original)?;
    Ok(!original.changeset.changes.is_empty())
}
