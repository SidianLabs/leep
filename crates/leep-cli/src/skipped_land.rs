//! What `leep land` says about stack members the server left out because
//! the target already had them (ADR 0135): a member whose original is in
//! the target's history, or an empty copy whose original landed there as a
//! copy. If the target has reverted that change since, landing again does
//! not bring it back; reverting the revert does, so name it.

use leep_core::changeset::EXTRA_REBASED_FROM;
use leep_core::ChangesetId;
use serde::Serialize;

use crate::commands::Ctx;
use crate::fmt::short;
use crate::landed::{copies_if_known, recent_reverts, standing_revert};
use crate::overlay::contained_in;

/// A member of a land's stack that did not land.
#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
pub struct Skipped {
    pub commit: ChangesetId,
    /// The changeset it was copied from, when the target's history has it.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub original: Option<ChangesetId>,
    /// The target's copy of that original, when the history has the copy
    /// and not the original.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub landed_as: Option<ChangesetId>,
    /// The revert in the target's recent history that keeps the change
    /// out, if one does.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub reverted_by: Option<ChangesetId>,
}

/// The members of `stack` (newest first) that a land to `landed` left
/// out, oldest first: those with no copy in `landed`'s history. Best
/// effort: empty on any error, and from a server that cannot say.
pub fn of_land(ctx: &Ctx, stack: &[ChangesetId], landed: ChangesetId) -> Vec<Skipped> {
    let Ok(Some(copies)) = copies_if_known(ctx, landed, stack) else {
        return Vec::new();
    };
    let mut out = Vec::new();
    for (&m, copy) in stack.iter().zip(copies).rev() {
        if copy.is_some() || contained_in(ctx, m, landed).unwrap_or(true) {
            continue;
        }
        let from = ctx.cache.changeset(&ctx.client, &m).ok().and_then(|info| {
            info.changeset
                .extra
                .get(EXTRA_REBASED_FROM)?
                .split(',')
                .next()?
                .parse::<ChangesetId>()
                .ok()
        });
        let (mut original, mut landed_as) = (None, None);
        if let Some(o) = from {
            if contained_in(ctx, o, landed).unwrap_or(false) {
                original = Some(o);
            } else if let Ok(Some(c)) = copies_if_known(ctx, landed, &[o]) {
                landed_as = c.into_iter().next().flatten();
            }
        }
        out.push(Skipped {
            commit: m,
            original,
            landed_as,
            reverted_by: None,
        });
    }
    if out
        .iter()
        .any(|s| s.original.is_some() || s.landed_as.is_some())
    {
        if let Some(log) = recent_reverts(ctx, landed) {
            for s in &mut out {
                if let Some(o) = s.landed_as.or(s.original) {
                    s.reverted_by = standing_revert(&log, o);
                }
            }
        }
    }
    out
}

impl Skipped {
    /// The line `leep land` prints for it. Never only "already there": a
    /// change that is there may have been reverted since.
    pub fn line(&self, target: &str) -> String {
        let commit = short(self.commit);
        let has = match (self.original, self.landed_as) {
            (Some(o), _) => format!("{target}'s history already has its original {}", short(o)),
            (None, Some(c)) => format!("it landed on {target} before as {}", short(c)),
            (None, None) => return format!("Skipped {commit}: {target} already has its change"),
        };
        match self.reverted_by {
            Some(r) => format!(
                "Skipped {commit}: {has}, which {} reverted since; `leep revert {r}` brings its \
                 change back",
                short(r)
            ),
            None => format!(
                "Skipped {commit}: {has} (if that is reverted later, `leep revert` of the revert \
                 brings it back)"
            ),
        }
    }
}

/// What a land prints when every member was left out: the ref did not move.
pub fn nothing_new_line(target: &str, head: ChangesetId) -> String {
    format!(
        "Nothing new landed: {target} already had every commit of this land (see above), and \
         stays at {}",
        short(head)
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use leep_core::Hash;

    fn id(n: usize) -> ChangesetId {
        ChangesetId(Hash::of_blob(n.to_string().as_bytes()))
    }

    #[test]
    fn a_line_names_the_revert_that_keeps_the_change_out() {
        let (x, o, r) = (id(1), id(2), id(3));
        let mut s = Skipped {
            commit: x,
            original: Some(o),
            landed_as: None,
            reverted_by: Some(r),
        };
        let line = s.line("main");
        assert!(line.contains(&format!("original {}", short(o))), "{line}");
        assert!(line.contains(&format!("`leep revert {r}`")), "{line}");
        s.reverted_by = None;
        let line = s.line("main");
        assert!(line.contains("`leep revert` of the revert"), "{line}");
        assert!(!line.contains("was already on"), "{line}");
        s.original = None;
        s.landed_as = Some(o);
        assert!(s
            .line("main")
            .contains(&format!("landed on main before as {}", short(o))));
    }
}
