//! What `leep land` says about the stack members the server left out
//! (ADR 0135). It names exactly the members the land answer lists, with the
//! server's reason and the changeset it gave, and none when the answer has
//! no list. For a change the ref may have reverted since, it looks the
//! revert up: landing again does not bring that change back, reverting the
//! revert does.

use leep_core::api::{LandSkip, LandSkipReason};
use leep_core::ChangesetId;

use crate::commands::Ctx;
use crate::fmt::short;
use crate::landed::{copied_from, look, recent_reverts, Looked, RecentLog, RevertCheck};

/// A member the land left out, as the server named it.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Named {
    pub skip: LandSkip,
    pub revert: RevertCheck,
}

/// Whether the reverts of `s`'s evidence are worth looking for: the
/// member's change is in the ref's history through it.
fn asks(s: &LandSkip) -> bool {
    s.evidence.is_some()
        && matches!(
            s.reason,
            LandSkipReason::OriginalInHistory | LandSkipReason::CopyInHistory
        )
}

/// `skipped` (the land answer's list, oldest first), each with the revert
/// lookup in `head`'s recent history: one log request, and a read of each
/// such member's record, only when a reason calls for it.
pub fn named(ctx: &Ctx, head: ChangesetId, skipped: &[LandSkip]) -> Vec<Named> {
    let log = skipped.iter().any(asks).then(|| recent_reverts(ctx, head));
    let client = ctx.client.for_an_extra();
    skipped
        .iter()
        .map(|s| {
            let revert = match (&log, asks(s), s.evidence) {
                (Some(None), true, _) => RevertCheck::Failed,
                (Some(Some(log)), true, Some(e)) => {
                    let member = ctx.cache.changeset(&client, &s.changeset);
                    let from = member
                        .as_ref()
                        .map(|m| copied_from(&m.changeset.extra))
                        .unwrap_or_default();
                    RevertCheck::Read(of_evidence(log, e, &from, member.is_ok()))
                }
                _ => RevertCheck::NotAsked,
            };
            Named {
                skip: s.clone(),
                revert,
            }
        })
        .collect()
}

/// The look for reverts of one skip's change: by its evidence `e` and what
/// that was copied from (known when `e` is in the log), and by what the
/// member was copied from (`member_from`, when its record was read).
fn of_evidence(
    log: &RecentLog,
    e: ChangesetId,
    member_from: &[ChangesetId],
    member_read: bool,
) -> Looked {
    let mut ids = vec![e];
    ids.extend(member_from.iter().filter(|id| **id != e));
    look(log, &ids, &[e], member_read)
}

impl Named {
    /// The line `leep land` prints for it. It says what the server said and
    /// what the lookup found, and nothing more: a change that is there may
    /// have been reverted since.
    pub fn line(&self, target: &str) -> String {
        let commit = short(self.skip.changeset);
        let why = match (self.skip.reason, self.skip.evidence) {
            (LandSkipReason::OriginalInHistory, Some(e)) => {
                format!("{target}'s history already has its original {}", short(e))
            }
            (LandSkipReason::CopyInHistory, Some(e)) => format!(
                "it changes nothing, and its original landed on {target} as {}",
                short(e)
            ),
            (LandSkipReason::AlreadyLanded, e) => {
                return format!(
                    "Skipped {commit}: this stack landed on {target} before{}",
                    e.map(|e| format!(", as {}", short(e))).unwrap_or_default()
                );
            }
            (_, e) => {
                return format!(
                    "Skipped {commit}: the server left it out, for a reason this leep does not \
                     know{}",
                    e.map(|e| format!(" (it names {})", short(e)))
                        .unwrap_or_default()
                );
            }
        };
        let after = self.revert.suffix(target);
        format!("Skipped {commit}: {why}{after}")
    }

    /// The revert that alone brings its change back, if the lookup found one.
    pub fn standing_revert(&self) -> Option<ChangesetId> {
        self.revert.standing()
    }
}

/// What a land prints when the server says it did not move the ref. The
/// answer names no head (its `landed` can be an earlier copy the ref has
/// long passed), so neither does this.
pub fn nothing_new_line(target: &str) -> String {
    format!("Nothing new landed: {target} did not move")
}

/// After such a land, when the working copy followed the answer to
/// `landed`, a changeset the ref already had: it may be behind the head.
pub fn followed_line(target: &str, landed: ChangesetId) -> String {
    format!(
        "This working copy is now on {}, which {target} already had; `leep sync` brings it to \
         {target}'s head",
        short(landed)
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::landed::{Entry, Reverts};
    use leep_core::Hash;

    fn id(n: usize) -> ChangesetId {
        ChangesetId(Hash::of_blob(n.to_string().as_bytes()))
    }

    fn skip(changeset: ChangesetId, reason: LandSkipReason, e: ChangesetId) -> LandSkip {
        LandSkip {
            changeset,
            reason,
            evidence: Some(e),
        }
    }

    fn entry(id: ChangesetId, of: Option<ChangesetId>, from: &[ChangesetId]) -> Entry {
        Entry {
            id,
            revert_of: of,
            copied_from: from.to_vec(),
        }
    }

    fn named_with(s: LandSkip, revert: RevertCheck) -> Named {
        Named { skip: s, revert }
    }

    /// An empty copy left out, whose original `a` landed as `a2` with its
    /// revert `r2`, which names `a`: found through the copy's other id.
    #[test]
    fn a_revert_is_found_by_every_id_of_the_evidence() {
        let (x, a, a2, r, r2) = (id(1), id(2), id(3), id(4), id(5));
        let log = RecentLog {
            entries: vec![entry(r2, Some(a), &[r]), entry(a2, None, &[a])],
            whole: true,
        };
        let s = skip(x, LandSkipReason::CopyInHistory, a2);
        let looked = of_evidence(&log, a2, &[a], true);
        assert_eq!(looked.reverts, Reverts::Standing(r2));
        let n = named_with(s, RevertCheck::Read(looked));
        let line = n.line("main");
        assert!(line.contains(&format!("`leep revert {r2}`")), "{line}");
        assert_eq!(n.standing_revert(), Some(r2));
    }

    #[test]
    fn a_line_says_what_the_lookup_did_not_cover() {
        let (x, o) = (id(1), id(2));
        let s = skip(x, LandSkipReason::OriginalInHistory, o);
        let whole = RecentLog {
            entries: vec![entry(o, None, &[])],
            whole: true,
        };
        let line = named_with(
            s.clone(),
            RevertCheck::Read(of_evidence(&whole, o, &[], true)),
        )
        .line("main");
        assert!(
            line.ends_with("main's history has no revert of it"),
            "{line}"
        );
        // The evidence is older than the log: what it was copied from is
        // not known.
        let older = RecentLog {
            entries: vec![entry(id(9), None, &[])],
            whole: false,
        };
        let line = named_with(
            s.clone(),
            RevertCheck::Read(of_evidence(&older, o, &[], true)),
        )
        .line("main");
        assert!(line.contains("older ones were not looked for"), "{line}");
        assert!(line.contains("were not known"), "{line}");
        let line = named_with(s, RevertCheck::Failed).line("main");
        assert!(line.contains("could not be looked up"), "{line}");
        assert!(!line.contains("if that is reverted later"), "{line}");
    }

    #[test]
    fn already_landed_and_unknown_reasons_claim_no_list() {
        let (x, c) = (id(1), id(2));
        let n = named_with(
            skip(x, LandSkipReason::AlreadyLanded, c),
            RevertCheck::NotAsked,
        );
        assert_eq!(
            n.line("main"),
            format!(
                "Skipped {}: this stack landed on main before, as {}",
                short(x),
                short(c)
            )
        );
        let line =
            named_with(skip(x, LandSkipReason::Other, c), RevertCheck::NotAsked).line("main");
        assert!(line.contains("a reason this leep does not know"), "{line}");
        assert!(!line.contains("already has"), "{line}");
    }
}
