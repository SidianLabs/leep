//! Local commits that `sync` and `rebase` need not replay: one whose copy
//! the target already holds (a land whose working copy could not follow it,
//! say), and one whose replay comes out empty. Replaying them would add a
//! second, empty copy that the next land sends (ADR 0135).

use leep_core::api::{LandedCopiesRequest, FEATURE_LANDED_COPIES, MAX_LANDED_COPIES};
use leep_core::changeset::{EXTRA_REBASED_FROM, EXTRA_REVERT_OF};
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
    let features = ctx.client.needed_features().map_err(|e| {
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
    let client = ctx.client.for_an_extra();
    for s in skipped.iter_mut() {
        let Some(copy) = s.landed_as else {
            continue;
        };
        s.revert = match &log {
            None => RevertCheck::Failed,
            Some(log) => {
                let mut ids = vec![copy, s.commit];
                let read = ctx.cache.changeset(&client, &s.commit);
                if let Ok(info) = &read {
                    ids.extend(copied_from(&info.changeset.extra));
                }
                RevertCheck::Read(look(log, &ids, &[copy], read.is_ok()))
            }
        };
        s.reverted_by = s.revert.standing();
    }
}

/// One changeset of a head's recent history, as reverts are read from it.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Entry {
    pub id: ChangesetId,
    /// `leep.revert_of`: the id the reverted changeset had when the revert
    /// was made. A rebase keeps it, so a revert landed as a copy names the
    /// reverted changeset's local id, not its copy's.
    pub revert_of: Option<ChangesetId>,
    /// `leep.rebased_from`: the ids it was copied from.
    pub copied_from: Vec<ChangesetId>,
}

/// A head's last [`REVERT_SCAN`] changesets, newest first.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct RecentLog {
    pub entries: Vec<Entry>,
    /// Shorter than the scan: the head's whole history.
    pub whole: bool,
}

/// The ids `extra`'s `leep.rebased_from` names. That field is a claim any
/// client can write. It chooses which revert a command names in its words,
/// and `branch -d` keeps or deletes a branch by what [`look`] finds, so a
/// decision made from it may only ever refuse more, never allow more
/// (`held_squash::judge_squash`).
pub fn copied_from(extra: &std::collections::BTreeMap<String, String>) -> Vec<ChangesetId> {
    extra
        .get(EXTRA_REBASED_FROM)
        .map(|ids| {
            ids.split(',')
                .filter_map(|id| id.trim().parse().ok())
                .collect()
        })
        .unwrap_or_default()
}

/// `head`'s recent history for [`look`]. `None` when the server cannot say.
pub fn recent_reverts(ctx: &Ctx, head: ChangesetId) -> Option<RecentLog> {
    let q = LogQuery {
        limit: Some(REVERT_SCAN),
        ..LogQuery::default()
    };
    let log = ctx.client.for_an_extra().log(&head, &q).ok()?;
    let entries: Vec<Entry> = log
        .entries
        .into_iter()
        .map(|e| Entry {
            id: e.id,
            revert_of: e
                .changeset
                .extra
                .get(EXTRA_REVERT_OF)
                .and_then(|id| id.trim().parse().ok()),
            copied_from: copied_from(&e.changeset.extra),
        })
        .collect();
    Some(RecentLog {
        whole: entries.len() < REVERT_SCAN as usize,
        entries,
    })
}

/// What a head's recent history says about reverts of one change.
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

/// What a look for reverts of one change found, and what it covered.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Looked {
    pub reverts: Reverts,
    /// The ids the change was looked for by.
    pub ids: Vec<ChangesetId>,
    /// Every id the change can have in the history was known.
    pub complete: bool,
    /// The history read was the head's whole history.
    pub whole: bool,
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

/// `ids` and, again until none is new, what the changesets of `log` known
/// by one of them were copied from: a changeset is known by its own id and
/// by those.
fn known_by(log: &[Entry], ids: &[ChangesetId]) -> Vec<ChangesetId> {
    let mut out: Vec<ChangesetId> = Vec::new();
    // In order: the ids given first, as they came.
    let mut todo: std::collections::VecDeque<ChangesetId> = ids.iter().copied().collect();
    while let Some(id) = todo.pop_front() {
        if out.contains(&id) {
            continue;
        }
        out.push(id);
        if let Some(e) = log.iter().find(|e| e.id == id) {
            todo.extend(e.copied_from.iter().copied());
        }
    }
    out
}

/// Reverts in `log` of the change known by `ids` ([`known_by`]). `unread`
/// are ids among them whose own record was not read: unless they are in
/// the log, what they were copied from is not known, and neither is
/// whether a revert names that. `read_all` is false when a record that
/// was asked for could not be read.
///
/// Reverts form a chain, each undoing the one before: an odd chain keeps
/// the change out and its last link is the one to revert, an even one has
/// put it back. Each link is known by all its ids, as a revert names the
/// id the changeset it undoes had when it was made. Two reverts of one link
/// (not copies of each other) make it ambiguous: reverting either alone may
/// not be enough, so none is named.
pub fn look(
    log: &RecentLog,
    ids: &[ChangesetId],
    unread: &[ChangesetId],
    read_all: bool,
) -> Looked {
    let entries = &log.entries;
    let start = known_by(entries, ids);
    let complete = read_all && unread.iter().all(|u| entries.iter().any(|e| e.id == *u));
    let looked = |reverts| Looked {
        reverts,
        ids: start.clone(),
        complete,
        whole: log.whole,
    };
    let mut link = start.clone();
    let mut chain = 0usize;
    loop {
        // Only changesets newer than the link's newest instance revert it.
        let end = entries
            .iter()
            .position(|e| link.contains(&e.id))
            .unwrap_or(entries.len());
        let reverts: Vec<&Entry> = entries[..end]
            .iter()
            .filter(|e| e.revert_of.is_some_and(|of| link.contains(&of)))
            .collect();
        let Some(newest) = reverts.first() else {
            break;
        };
        let next = known_by(entries, &[newest.id]);
        if reverts.iter().any(|r| !next.contains(&r.id)) {
            return looked(Reverts::Other);
        }
        link = next;
        chain += 1;
    }
    looked(match chain {
        0 => Reverts::NoneFound,
        n if n % 2 == 1 => Reverts::Standing(link[0]),
        _ => Reverts::Other,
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

    fn reverts(l: &RecentLog, ids: &[ChangesetId]) -> Reverts {
        look(l, ids, &[], true).reverts
    }

    #[test]
    fn a_revert_that_was_reverted_later_is_not_named() {
        let (a, r, rr, rrr) = (id(1), id(2), id(3), id(4));
        let once = log(&[(r, Some(a), &[]), (a, None, &[])]);
        assert_eq!(reverts(&once, &[a]), Reverts::Standing(r));
        let twice = log(&[
            (rr, Some(r), &[]),
            (id(9), None, &[]),
            (r, Some(a), &[]),
            (a, None, &[]),
        ]);
        assert_eq!(reverts(&twice, &[a]), Reverts::Other);
        let thrice = log(&[(rrr, Some(rr), &[]), (rr, Some(r), &[]), (r, Some(a), &[])]);
        assert_eq!(reverts(&thrice, &[a]), Reverts::Standing(rrr));
        assert_eq!(reverts(&thrice, &[id(8)]), Reverts::NoneFound);
    }

    /// Two reverts of the same changeset: reverting either alone leaves
    /// the other standing, so neither is named.
    #[test]
    fn two_reverts_of_one_changeset_name_none() {
        let (a, r1, r2, rr) = (id(1), id(2), id(3), id(4));
        let two = log(&[(r2, Some(a), &[]), (r1, Some(a), &[]), (a, None, &[])]);
        assert_eq!(reverts(&two, &[a]), Reverts::Other);
        let deeper = log(&[
            (rr, Some(r1), &[]),
            (r2, Some(a), &[]),
            (r1, Some(a), &[]),
            (a, None, &[]),
        ]);
        assert_eq!(reverts(&deeper, &[a]), Reverts::Other);
        let none = log(&[(r1, None, &[]), (a, None, &[])]);
        assert_eq!(reverts(&none, &[a]), Reverts::NoneFound);
    }

    /// A stack of `a` and its revert `r`, landed as copies `a2` and `r2`:
    /// `r2` names `a`, not `a2`. The copy is known by both ids.
    #[test]
    fn a_revert_landed_as_a_copy_is_found_by_the_reverted_ones_old_id() {
        let (a, r, a2, r2) = (id(1), id(2), id(3), id(4));
        let l = log(&[(r2, Some(a), &[r]), (a2, None, &[a])]);
        assert_eq!(reverts(&l, &[a2]), Reverts::Standing(r2));
        // `a`, `r` and `rr` (of `r`) landed together: `rr2` brought the
        // change back, so `r2` is not the way back.
        let (rr, rr2) = (id(5), id(6));
        let l = log(&[(rr2, Some(r), &[rr]), (r2, Some(a), &[r]), (a2, None, &[a])]);
        assert_eq!(reverts(&l, &[a2]), Reverts::Other);
    }

    /// A revert of the copy and one of the original: two ways the change
    /// is kept out, so reverting either alone is not enough.
    #[test]
    fn a_revert_of_the_copy_and_one_of_the_original_name_none() {
        let (a, a2, r_copy, r_orig) = (id(1), id(2), id(3), id(4));
        let l = log(&[
            (r_orig, Some(a), &[]),
            (r_copy, Some(a2), &[]),
            (a2, None, &[a]),
        ]);
        assert_eq!(reverts(&l, &[a2]), Reverts::Other);
        // A copy of a revert counts once.
        let r_copy2 = id(5);
        let l = log(&[
            (r_copy2, Some(a2), &[r_copy]),
            (r_copy, Some(a2), &[]),
            (a2, None, &[a]),
        ]);
        assert_eq!(reverts(&l, &[a2]), Reverts::Standing(r_copy2));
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
