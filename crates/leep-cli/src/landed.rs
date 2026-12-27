//! Local commits that `sync` and `rebase` need not replay: one whose copy
//! the target already holds (a land whose working copy could not follow it,
//! say), and one whose replay comes out empty. Replaying them would add a
//! second, empty copy that the next land sends (ADR 0135).

use leep_core::api::{LandedCopiesRequest, FEATURE_LANDED_COPIES, MAX_LANDED_COPIES};
use leep_core::ChangesetId;
use serde::Serialize;

use crate::client::LogQuery;
use crate::commands::Ctx;
use crate::error::{CliError, Result};
use crate::fmt::short;

pub use leep_core::squash_hold::{
    copied_from, look, Entry, Looked, RecentLog, Reverts, REVERT_SCAN,
};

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
    /// What the revert lookup found and covered.
    #[serde(skip)]
    pub revert: RevertCheck,
    /// `landed` (the target has its copy, whatever became of it since) or
    /// `empty` (replayed onto the target, it changes nothing).
    pub why: &'static str,
}

impl Skipped {
    /// The line `sync` and `rebase` print for it. It says only what is
    /// known: a copy that landed may have been reverted since.
    pub fn line(&self, target: &str) -> String {
        let commit = short(self.commit);
        match self.landed_as {
            Some(copy) => format!(
                "Skipped {commit}: it landed on {target} as {}{}",
                short(copy),
                self.revert.suffix(target)
            ),
            None => format!(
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

/// Fill in [`Skipped::reverted_by`] and [`Skipped::revert`]: the revert in
/// `head`'s recent history that keeps a landed copy's change out, if one
/// does. The change is looked for by the copy's ids and the commit's, as
/// one change: when both have a revert standing, reverting either alone is
/// not enough, and none is named. One log request, only when something was
/// left out as landed, and a read of each such commit's record.
pub fn note_reverts(ctx: &Ctx, head: ChangesetId, skipped: &mut [Skipped]) {
    if !skipped.iter().any(|s| s.landed_as.is_some()) {
        return;
    }
    let log = recent_reverts(ctx, head);
    for s in skipped.iter_mut() {
        let Some(copy) = s.landed_as else {
            continue;
        };
        s.revert = match &log {
            None => RevertCheck::Failed,
            Some(log) => {
                let mut ids = vec![copy, s.commit];
                let read = ctx.cache.changeset(&ctx.client, &s.commit);
                if let Ok(info) = &read {
                    ids.extend(copied_from(&info.changeset.extra));
                }
                RevertCheck::Read(look(log, &ids, &[copy], read.is_ok()))
            }
        };
        s.reverted_by = s.revert.standing();
    }
}

/// `head`'s recent history for [`look`]. `None` when the server cannot say.
pub fn recent_reverts(ctx: &Ctx, head: ChangesetId) -> Option<RecentLog> {
    let q = LogQuery {
        limit: Some(REVERT_SCAN),
        ..LogQuery::default()
    };
    let log = ctx.client.log(&head, &q).ok()?;
    let entries = log
        .entries
        .iter()
        .map(|e| Entry::of(e.id, &e.changeset))
        .collect();
    Some(RecentLog::new(entries))
}

/// The revert lookup for one change, as a command reports it.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub enum RevertCheck {
    /// Not looked for.
    #[default]
    NotAsked,
    /// The head's recent history could not be read.
    Failed,
    Read(Looked),
}

impl RevertCheck {
    /// The revert that alone brings the change back, if one was found.
    pub fn standing(&self) -> Option<ChangesetId> {
        match self {
            RevertCheck::Read(l) => l.reverts.standing(),
            _ => None,
        }
    }

    /// What a line about the change adds: the revert and the way back, or
    /// what was looked for and not found. Never that there is no revert
    /// when the look did not cover every id or the whole history.
    pub fn suffix(&self, target: &str) -> String {
        let l = match self {
            RevertCheck::NotAsked => return String::new(),
            RevertCheck::Failed => {
                return format!("; whether {target} reverted it since could not be looked up")
            }
            RevertCheck::Read(l) => l,
        };
        match l.reverts {
            Reverts::Standing(r) => format!(
                ", which {} reverted since; `leep revert {r}` brings its change back",
                short(r)
            ),
            Reverts::Other => format!(
                "; its reverts on {target} were reverted or repeated, so no one revert is named"
            ),
            Reverts::NoneFound if l.whole && l.complete => {
                format!("; {target}'s history has no revert of it")
            }
            Reverts::NoneFound => {
                let ids = l
                    .ids
                    .iter()
                    .map(|id| short(*id))
                    .collect::<Vec<_>>()
                    .join(" or ");
                let besides = if l.complete {
                    ""
                } else {
                    ", and other ids it may have had were not known"
                };
                if l.whole {
                    format!("; {target}'s history has no revert of it as {ids}{besides}")
                } else {
                    format!(
                        "; no revert of it as {ids} is among {target}'s last {REVERT_SCAN} \
                         changesets (older ones were not looked for){besides}"
                    )
                }
            }
        }
    }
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

    /// A history, newest first: (id, revert of, copied from).
    fn log(entries: &[(ChangesetId, Option<ChangesetId>, &[ChangesetId])]) -> RecentLog {
        RecentLog {
            entries: entries
                .iter()
                .map(|(id, of, from)| Entry {
                    id: *id,
                    revert_of: *of,
                    copied_from: from.to_vec(),
                })
                .collect(),
            whole: true,
        }
    }

    /// When the ids are not all known, or the history read is not all of
    /// it, the words never say there is no revert.
    #[test]
    fn a_look_that_did_not_cover_every_id_says_what_it_looked_for() {
        let (a, c, x) = (id(1), id(2), id(3));
        let mut l = log(&[(x, None, &[])]);
        let unread = look(&l, &[c, a], &[c], true);
        assert!(!unread.complete);
        let line = RevertCheck::Read(unread).suffix("main");
        assert!(
            line.contains(&format!("as {} or {}", short(c), short(a))),
            "{line}"
        );
        assert!(
            line.contains("other ids it may have had were not known"),
            "{line}"
        );
        l.whole = false;
        let line = RevertCheck::Read(look(&l, &[a], &[], true)).suffix("main");
        assert!(line.contains("older ones were not looked for"), "{line}");
        let line = RevertCheck::Read(look(&l, &[a], &[], false)).suffix("main");
        assert!(line.contains("were not known"), "{line}");
        l.whole = true;
        let line = RevertCheck::Read(look(&l, &[a], &[], true)).suffix("main");
        assert_eq!(line, "; main's history has no revert of it");
        assert_eq!(
            RevertCheck::Failed.suffix("main"),
            "; whether main reverted it since could not be looked up"
        );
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
        let s = |landed_as, revert| Skipped {
            commit: id(1),
            landed_as,
            reverted_by: None,
            revert,
            why: "landed",
        };
        let line = s(Some(id(2)), RevertCheck::NotAsked).line("main");
        assert!(
            line.ends_with(&format!("it landed on main as {}", short(id(2)))),
            "{line}"
        );
        assert!(!line.contains("already on main"), "{line}");
        assert!(!line.contains("reverted later"), "{line}");
        let found = |reverts| {
            RevertCheck::Read(Looked {
                reverts,
                ids: vec![id(2)],
                complete: true,
                whole: false,
            })
        };
        let line = s(Some(id(2)), found(Reverts::NoneFound)).line("main");
        assert!(
            line.contains("is among main's last 200 changesets"),
            "{line}"
        );
        let line = s(Some(id(2)), found(Reverts::Standing(id(3)))).line("main");
        assert!(line.contains(&format!("`leep revert {}`", id(3))), "{line}");
        let line = s(None, RevertCheck::NotAsked).line("main");
        assert!(line.contains("changes nothing"), "{line}");
    }
}
