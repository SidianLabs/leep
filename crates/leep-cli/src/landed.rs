//! Local commits that `sync` and `rebase` need not replay: one whose copy
//! the target already holds (a land whose working copy could not follow it,
//! say), and one whose replay comes out empty. Replaying them would add a
//! second, empty copy that the next land sends (ADR 0135).

use leep_core::api::{LandedCopiesRequest, FEATURE_LANDED_COPIES, MAX_LANDED_COPIES};
use leep_core::changeset::EXTRA_REVERT_OF;
use leep_core::ChangesetId;
use serde::Serialize;

use crate::client::LogQuery;
use crate::commands::Ctx;
use crate::error::{CliError, Result};
use crate::fmt::short;

/// How far back from the head a revert of a landed copy is looked for.
pub(crate) const REVERT_SCAN: u32 = 200;

/// A local commit left out of a replay.
#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
pub struct Skipped {
    pub commit: ChangesetId,
    /// The target's copy of it, when that is why.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub landed_as: Option<ChangesetId>,
    /// A changeset in the target's recent history that reverts
    /// `landed_as`: the commit's change is then not there.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub reverted_by: Option<ChangesetId>,
    /// The lookup read the target's last [`REVERT_SCAN`] changesets and
    /// none reverts the copy.
    #[serde(skip)]
    pub no_revert_found: bool,
    /// `landed` (the target has its copy, whatever became of it since) or
    /// `empty` (replayed onto the target, it changes nothing).
    pub why: &'static str,
}

impl Skipped {
    /// The line `sync` and `rebase` print for it. It says only what is
    /// known: a copy that landed may have been reverted since.
    pub fn line(&self, target: &str) -> String {
        let commit = short(self.commit);
        match (self.landed_as, self.reverted_by) {
            (Some(copy), Some(r)) => format!(
                "Skipped {commit}: it landed on {target} as {}, which {} reverted since; \
                 `leep revert {r}` brings its change back",
                short(copy),
                short(r)
            ),
            (Some(copy), None) if self.no_revert_found => format!(
                "Skipped {commit}: it landed on {target} as {}; no revert of it is among \
                 {target}'s last {REVERT_SCAN} changesets (older ones are not looked for)",
                short(copy)
            ),
            (Some(copy), None) => {
                format!("Skipped {commit}: it landed on {target} as {}", short(copy))
            }
            (None, _) => format!(
                "Skipped {commit}: replayed onto {target} it changes nothing, as {target} \
                 already has its change"
            ),
        }
    }
}

/// For each of `stack`, the copy of it `onto`'s history holds, as `land`
/// finds one. All `None` from a server that answers and does not list the
/// feature, so the replay goes on as before; a failed request, or an
/// answer that does not fit, is an error before anything changes.
pub fn copies(
    ctx: &Ctx,
    onto: ChangesetId,
    stack: &[ChangesetId],
) -> Result<Vec<Option<ChangesetId>>> {
    Ok(copies_if_known(ctx, onto, stack)?.unwrap_or_else(|| vec![None; stack.len()]))
}

/// [`copies`], `None` when the server cannot say.
pub fn copies_if_known(
    ctx: &Ctx,
    onto: ChangesetId,
    stack: &[ChangesetId],
) -> Result<Option<Vec<Option<ChangesetId>>>> {
    if stack.is_empty() {
        return Ok(Some(Vec::new()));
    }
    let features = ctx.client.server_features().map_err(|e| {
        e.map_message(|m| format!("{m}; nothing changed (asking which commits already landed)"))
    })?;
    if !features.iter().any(|f| f == FEATURE_LANDED_COPIES) {
        return Ok(None);
    }
    ask_in_chunks(stack, |chunk| {
        Ok(ctx
            .client
            .landed_copies(&LandedCopiesRequest {
                onto,
                changesets: chunk.to_vec(),
            })?
            .copies)
    })
    .map(Some)
}

/// Ask `ask` about `stack` at most [`MAX_LANDED_COPIES`] at a time, in
/// order. An answer whose length is not its question's is an error.
fn ask_in_chunks(
    stack: &[ChangesetId],
    mut ask: impl FnMut(&[ChangesetId]) -> Result<Vec<Option<ChangesetId>>>,
) -> Result<Vec<Option<ChangesetId>>> {
    let mut out = Vec::with_capacity(stack.len());
    for chunk in stack.chunks(MAX_LANDED_COPIES) {
        let got = ask(chunk)?;
        if got.len() != chunk.len() {
            return Err(CliError::server(format!(
                "the server answered for {} of {} commits when asked which already landed; \
                 nothing changed",
                got.len(),
                chunk.len()
            )));
        }
        out.extend(got);
    }
    Ok(out)
}

/// Fill in [`Skipped::reverted_by`]: the revert in `head`'s recent
/// history that keeps a landed copy's change (or the commit's) out, if one
/// does. One log request, only when something was left out as landed.
/// Best effort: a failure leaves them unset.
pub fn note_reverts(ctx: &Ctx, head: ChangesetId, skipped: &mut [Skipped]) {
    if !skipped.iter().any(|s| s.landed_as.is_some()) {
        return;
    }
    let Some(log) = recent_reverts(ctx, head) else {
        return;
    };
    for s in skipped.iter_mut() {
        let Some(copy) = s.landed_as else {
            continue;
        };
        let (by_copy, by_commit) = (reverts_of(&log, copy), reverts_of(&log, s.commit));
        s.reverted_by = by_copy.standing().or(by_commit.standing());
        s.no_revert_found = by_copy == Reverts::NoneFound && by_commit == Reverts::NoneFound;
    }
}

/// `head`'s recent history, newest first, as (id, `leep.revert_of`), for
/// [`standing_revert`]. `None` when the server cannot say.
pub fn recent_reverts(ctx: &Ctx, head: ChangesetId) -> Option<Vec<(ChangesetId, Option<String>)>> {
    let q = LogQuery {
        limit: Some(REVERT_SCAN),
        ..LogQuery::default()
    };
    let log = ctx.client.log(&head, &q).ok()?;
    Some(
        log.entries
            .into_iter()
            .map(|e| (e.id, e.changeset.extra.get(EXTRA_REVERT_OF).cloned()))
            .collect(),
    )
}

/// What `newest_first` (a head's recent history) says about reverts of
/// one changeset.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Reverts {
    /// No changeset there reverts it.
    NoneFound,
    /// Reverting this one alone brings its change back.
    Standing(ChangesetId),
    /// Reverted and brought back again, or reverted twice over, so no
    /// single revert is the way back.
    Other,
}

impl Reverts {
    pub fn standing(self) -> Option<ChangesetId> {
        match self {
            Reverts::Standing(r) => Some(r),
            _ => None,
        }
    }
}

/// Reverts form a chain, each undoing the one before: an odd chain keeps
/// the change out and its last link is the one to revert, an even one has
/// put it back. Two reverts of the same link make it ambiguous: reverting
/// either alone may not be enough, so none is named.
pub fn reverts_of(
    newest_first: &[(ChangesetId, Option<String>)],
    original: ChangesetId,
) -> Reverts {
    let mut undone = original;
    // Only changesets newer than `undone` can revert it.
    let mut end = newest_first
        .iter()
        .position(|(id, _)| *id == original)
        .unwrap_or(newest_first.len());
    let mut chain = 0usize;
    loop {
        let want = undone.to_string();
        let mut reverts = newest_first[..end]
            .iter()
            .enumerate()
            .filter(|(_, (_, of))| of.as_deref() == Some(want.as_str()));
        let Some((i, _)) = reverts.next() else {
            break;
        };
        if reverts.next().is_some() {
            return Reverts::Other;
        }
        undone = newest_first[i].0;
        end = i;
        chain += 1;
    }
    match chain {
        0 => Reverts::NoneFound,
        n if n % 2 == 1 => Reverts::Standing(undone),
        _ => Reverts::Other,
    }
}

/// The revert whose own revert would bring `original`'s change back, if
/// there is exactly one ([`reverts_of`]).
pub fn standing_revert(
    newest_first: &[(ChangesetId, Option<String>)],
    original: ChangesetId,
) -> Option<ChangesetId> {
    reverts_of(newest_first, original).standing()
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

#[cfg(test)]
mod tests {
    use super::*;
    use leep_core::Hash;

    fn id(n: usize) -> ChangesetId {
        ChangesetId(Hash::of_blob(n.to_string().as_bytes()))
    }

    #[test]
    fn a_revert_that_was_reverted_later_is_not_named() {
        let (a, r, rr, rrr) = (id(1), id(2), id(3), id(4));
        let of = |x: ChangesetId| Some(x.to_string());
        // Newest first.
        let once = vec![(r, of(a)), (a, None)];
        assert_eq!(standing_revert(&once, a), Some(r));
        let twice = vec![(rr, of(r)), (id(9), None), (r, of(a)), (a, None)];
        assert_eq!(standing_revert(&twice, a), None);
        let thrice = vec![(rrr, of(rr)), (rr, of(r)), (r, of(a))];
        assert_eq!(standing_revert(&thrice, a), Some(rrr));
        assert_eq!(standing_revert(&thrice, id(8)), None);
    }

    /// Two reverts of the same changeset: reverting either alone leaves
    /// the other standing, so neither is named.
    #[test]
    fn two_reverts_of_one_changeset_name_none() {
        let (a, r1, r2, rr) = (id(1), id(2), id(3), id(4));
        let of = |x: ChangesetId| Some(x.to_string());
        let two = vec![(r2, of(a)), (r1, of(a)), (a, None)];
        assert_eq!(standing_revert(&two, a), None);
        let deeper = vec![(rr, of(r1)), (r2, of(a)), (r1, of(a)), (a, None)];
        assert_eq!(standing_revert(&deeper, a), None);
        let twice_r = vec![(id(6), of(r1)), (id(5), of(r1)), (r1, of(a)), (a, None)];
        assert_eq!(standing_revert(&twice_r, a), None);
        assert_eq!(reverts_of(&two, a), Reverts::Other);
        assert_eq!(reverts_of(&[(r1, None), (a, None)], a), Reverts::NoneFound);
    }

    #[test]
    fn a_long_stack_is_asked_in_order_in_chunks() {
        let stack: Vec<ChangesetId> = (0..MAX_LANDED_COPIES * 2 + 3).map(id).collect();
        let mut sizes = Vec::new();
        let got = ask_in_chunks(&stack, |chunk| {
            sizes.push(chunk.len());
            Ok(chunk.iter().map(|c| Some(*c)).collect())
        })
        .unwrap();
        assert_eq!(sizes, [MAX_LANDED_COPIES, MAX_LANDED_COPIES, 3]);
        assert_eq!(got, stack.iter().map(|c| Some(*c)).collect::<Vec<_>>());
    }

    #[test]
    fn an_answer_of_the_wrong_length_is_an_error() {
        let stack: Vec<ChangesetId> = (0..3).map(id).collect();
        let e = ask_in_chunks(&stack, |_| Ok(vec![None])).unwrap_err();
        assert!(e.to_string().contains("nothing changed"), "{e}");
    }

    #[test]
    fn the_lines_say_only_what_is_known() {
        let s = |landed_as, reverted_by, why| Skipped {
            commit: id(1),
            landed_as,
            reverted_by,
            no_revert_found: false,
            why,
        };
        let line = s(Some(id(2)), None, "landed").line("main");
        assert!(
            line.ends_with(&format!("it landed on main as {}", short(id(2)))),
            "{line}"
        );
        assert!(!line.contains("already on main"), "{line}");
        assert!(!line.contains("reverted later"), "{line}");
        let mut none = s(Some(id(2)), None, "landed");
        none.no_revert_found = true;
        let line = none.line("main");
        assert!(
            line.contains("no revert of it is among main's last 200 changesets"),
            "{line}"
        );
        let line = s(Some(id(2)), Some(id(3)), "landed").line("main");
        assert!(line.contains(&format!("`leep revert {}`", id(3))), "{line}");
        let line = s(None, None, "empty").line("main");
        assert!(line.contains("changes nothing"), "{line}");
    }
}
