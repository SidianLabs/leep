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
use crate::landed::{recent_reverts, reverts_of, Reverts, REVERT_SCAN};

/// What the revert lookup said about one skip's evidence.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum RevertCheck {
    /// Not looked for: the reason names no change of the member's that the
    /// ref could have reverted.
    NotAsked,
    /// The ref's recent history could not be read.
    Failed,
    /// What the ref's last [`REVERT_SCAN`] changesets say; `whole` when that
    /// is its whole history.
    Read { reverts: Reverts, whole: bool },
}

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
/// lookup in `head`'s recent history: one log request, only when a reason
/// calls for it.
pub fn named(ctx: &Ctx, head: ChangesetId, skipped: &[LandSkip]) -> Vec<Named> {
    let log = skipped.iter().any(asks).then(|| recent_reverts(ctx, head));
    with_log(skipped, log.as_ref().map(Option::as_deref))
}

/// A head's recent history, newest first, as (id, `leep.revert_of`).
type Log<'a> = &'a [(ChangesetId, Option<String>)];

/// [`named`], given what reading the log gave: `None` when not read,
/// `Some(None)` when the read failed.
fn with_log(skipped: &[LandSkip], log: Option<Option<Log<'_>>>) -> Vec<Named> {
    skipped
        .iter()
        .map(|s| {
            let revert = match (asks(s), log, s.evidence) {
                (true, Some(Some(log)), Some(e)) => RevertCheck::Read {
                    reverts: reverts_of(log, e),
                    whole: log.len() < REVERT_SCAN as usize,
                },
                (true, Some(None), _) => RevertCheck::Failed,
                _ => RevertCheck::NotAsked,
            };
            Named {
                skip: s.clone(),
                revert,
            }
        })
        .collect()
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
        let after = match self.revert {
            RevertCheck::Read {
                reverts: Reverts::Standing(r),
                ..
            } => format!(
                ", which {} reverted since; `leep revert {r}` brings its change back",
                short(r)
            ),
            RevertCheck::Read {
                reverts: Reverts::Other,
                ..
            } => format!(
                "; its reverts on {target} were reverted or repeated, so no one revert is named"
            ),
            RevertCheck::Read {
                reverts: Reverts::NoneFound,
                whole: true,
            } => format!("; {target}'s history has no revert of it"),
            RevertCheck::Read {
                reverts: Reverts::NoneFound,
                whole: false,
            } => format!(
                "; no revert of it is among {target}'s last {REVERT_SCAN} changesets (older ones \
                 were not looked for)"
            ),
            RevertCheck::Failed => {
                format!("; whether {target} reverted it since could not be looked up")
            }
            RevertCheck::NotAsked => String::new(),
        };
        format!("Skipped {commit}: {why}{after}")
    }

    /// The revert that alone brings its change back, if the lookup found one.
    pub fn standing_revert(&self) -> Option<ChangesetId> {
        match self.revert {
            RevertCheck::Read { reverts, .. } => reverts.standing(),
            _ => None,
        }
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

    #[test]
    fn a_line_names_a_revert_only_when_reverting_it_is_enough() {
        let (x, o, r) = (id(1), id(2), id(3));
        let of = |c: ChangesetId| Some(c.to_string());
        let s = [skip(x, LandSkipReason::OriginalInHistory, o)];
        let reverted = [(r, of(o)), (o, None)];
        let n = &with_log(&s, Some(Some(&reverted)))[0];
        let line = n.line("main");
        assert!(line.contains(&format!("original {}", short(o))), "{line}");
        assert!(line.contains(&format!("`leep revert {r}`")), "{line}");
        assert_eq!(n.standing_revert(), Some(r));
        let twice = [(id(5), of(o)), (r, of(o)), (o, None)];
        let line = with_log(&s, Some(Some(&twice)))[0].line("main");
        assert!(line.contains("no one revert is named"), "{line}");
        assert!(!line.contains("leep revert"), "{line}");
    }

    #[test]
    fn a_line_says_what_the_lookup_did_not_cover() {
        let (x, o) = (id(1), id(2));
        let s = [skip(x, LandSkipReason::CopyInHistory, o)];
        let line = with_log(&s, Some(Some(&[(o, None)])))[0].line("main");
        assert!(
            line.ends_with("main's history has no revert of it"),
            "{line}"
        );
        let full: Vec<_> = (0..REVERT_SCAN as usize)
            .map(|i| (id(100 + i), None))
            .collect();
        let line = with_log(&s, Some(Some(&full)))[0].line("main");
        assert!(line.contains("older ones were not looked for"), "{line}");
        let line = with_log(&s, Some(None))[0].line("main");
        assert!(line.contains("could not be looked up"), "{line}");
        for line in [
            with_log(&s, Some(None))[0].line("main"),
            with_log(&s, Some(Some(&full)))[0].line("main"),
        ] {
            assert!(!line.contains("if that is reverted later"), "{line}");
        }
    }

    #[test]
    fn already_landed_and_unknown_reasons_claim_no_list() {
        let (x, c) = (id(1), id(2));
        let s = [
            skip(x, LandSkipReason::AlreadyLanded, c),
            skip(x, LandSkipReason::Other, c),
        ];
        let n = with_log(&s, None);
        assert_eq!(n[0].revert, RevertCheck::NotAsked);
        assert_eq!(
            n[0].line("main"),
            format!(
                "Skipped {}: this stack landed on main before, as {}",
                short(x),
                short(c)
            )
        );
        let line = n[1].line("main");
        assert!(line.contains("a reason this leep does not know"), "{line}");
        assert!(!line.contains("already has"), "{line}");
    }
}
