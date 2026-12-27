//! Whether a ref holds a branch through a squash (ADR 0129), and what a
//! head's recent history says about reverts of a change: the judgement
//! that `leep branch -d` and the server's ref status (ADR 0153) both make.
//! The reads are each side's own; only what is made of them is here.

use std::collections::HashSet;

use crate::api::MergeBaseResponse;
use crate::changeset::{Changeset, EXTRA_REBASED_FROM, EXTRA_REVERT_OF};
use crate::ChangesetId;

/// How far back from the head a revert of a landed copy is looked for.
pub const REVERT_SCAN: u32 = 200;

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

impl Entry {
    /// `cs`, known as `id`, as a revert lookup reads it.
    pub fn of(id: ChangesetId, cs: &Changeset) -> Entry {
        Entry {
            id,
            revert_of: cs
                .extra
                .get(EXTRA_REVERT_OF)
                .and_then(|id| id.trim().parse().ok()),
            copied_from: copied_from(&cs.extra),
        }
    }
}

impl RecentLog {
    /// A head's history read newest first, at most [`REVERT_SCAN`] long.
    pub fn new(entries: Vec<Entry>) -> RecentLog {
        RecentLog {
            whole: entries.len() < REVERT_SCAN as usize,
            entries,
        }
    }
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

/// Whether a ref holds a branch's tip through a squash, for `leep branch
/// -d` on a branch whose tip is not in the ref's history. Only
/// [`SquashedTip::Holds`] lets it delete: anything less than certain keeps
/// the branch.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum SquashedTip {
    /// `squash` is in the ref's history, holds the tip itself, and nothing
    /// in the ref's history since reverts it.
    Holds { squash: ChangesetId },
    /// The ref holds the branch only up to `base`, an earlier commit, by
    /// `squash`.
    Earlier {
        base: ChangesetId,
        squash: ChangesetId,
    },
    /// No squash in the ref holds the tip.
    NotHeld,
    /// The server's merges do not count squashes (ADR 0129), or it is too
    /// old to say: it cannot tell.
    NotCounted,
    /// `revert` in the ref's history reverts `squash`.
    Reverted {
        squash: ChangesetId,
        revert: ChangesetId,
    },
    /// The squash was reverted and put back, or reverted twice.
    Tangled { squash: ChangesetId },
    /// The squash is older than the changesets read for reverts.
    TooOld { squash: ChangesetId },
    /// A lookup failed or ran out of time.
    Failed,
}

/// What a `merge-base?squashes=1` answer of `tip` and a ref's head says,
/// before the revert scan: `Ok(squash)` when a squash in the ref holds the
/// tip itself, which [`judge_squash`] then judges against the head's recent
/// history; `Err` with the answer otherwise. The caller has seen that the
/// tip is not in the head's history.
pub fn held_by(found: &MergeBaseResponse, tip: ChangesetId) -> Result<ChangesetId, SquashedTip> {
    if found.squashes_counted != Some(true) {
        return Err(SquashedTip::NotCounted);
    }
    match (found.bases.as_slice(), found.squash) {
        ([b], Some(squash)) if *b == tip => Ok(squash),
        ([b], Some(squash)) => Err(SquashedTip::Earlier { base: *b, squash }),
        _ => Err(SquashedTip::NotHeld),
    }
}

/// What `recent` (a head's last changesets) says of `squash`, which the
/// head holds. `-d` deletes only on [`SquashedTip::Holds`], and
/// `leep.rebased_from` is a claim any client can write, so a claim may
/// only ever turn Holds into a refusal: only the squash's own id shows
/// that the read reached it, and a revert newer than the squash keeps the
/// branch even when [`look`] counted it out through a claim.
pub fn judge_squash(recent: &RecentLog, squash: ChangesetId) -> SquashedTip {
    let at = recent.entries.iter().position(|e| e.id == squash);
    if at.is_none() && !recent.whole {
        return SquashedTip::TooOld { squash };
    }
    let looked = look(recent, &[squash], &[], true);
    match looked.reverts {
        Reverts::NoneFound => {
            // Newer changesets that say they are copies of it count as it
            // too, oldest first so a copy of a copy is found.
            let newer = &recent.entries[..at.unwrap_or(recent.entries.len())];
            let mut known: HashSet<ChangesetId> = looked.ids.iter().copied().collect();
            known.insert(squash);
            for e in newer.iter().rev() {
                if e.copied_from.iter().any(|f| known.contains(f)) {
                    known.insert(e.id);
                }
            }
            let reverted = newer
                .iter()
                .any(|e| e.revert_of.is_some_and(|of| known.contains(&of)));
            if reverted {
                SquashedTip::Tangled { squash }
            } else {
                SquashedTip::Holds { squash }
            }
        }
        Reverts::Standing(revert) => SquashedTip::Reverted { squash, revert },
        Reverts::Other => SquashedTip::Tangled { squash },
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::Hash;

    fn id(n: usize) -> ChangesetId {
        ChangesetId(Hash::of_blob(n.to_string().as_bytes()))
    }

    fn named(n: &str) -> ChangesetId {
        ChangesetId(Hash::of_blob(n.as_bytes()))
    }

    /// A history, newest first: (id, revert of, copied from).
    fn history(
        entries: &[(ChangesetId, Option<ChangesetId>, &[ChangesetId])],
        whole: bool,
    ) -> RecentLog {
        RecentLog {
            entries: entries
                .iter()
                .map(|(id, of, from)| Entry {
                    id: *id,
                    revert_of: *of,
                    copied_from: from.to_vec(),
                })
                .collect(),
            whole,
        }
    }

    fn log(entries: &[(ChangesetId, Option<ChangesetId>, &[ChangesetId])]) -> RecentLog {
        history(entries, true)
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

    /// `leep.rebased_from` is a claim: one naming the squash, on the squash
    /// or on a revert, can make `branch -d` keep a branch, never delete
    /// one.
    #[test]
    fn a_false_rebased_from_never_lets_branch_delete_through() {
        let (s, x, r, c, y) = (
            named("squash"),
            named("x"),
            named("revert"),
            named("claims"),
            named("y"),
        );
        // Plain cases.
        assert_eq!(
            judge_squash(&history(&[(x, None, &[]), (s, None, &[])], false), s),
            SquashedTip::Holds { squash: s }
        );
        assert_eq!(
            judge_squash(&history(&[(r, Some(s), &[]), (s, None, &[])], false), s),
            SquashedTip::Reverted {
                squash: s,
                revert: r
            }
        );
        // The squash is older than the read: a changeset that names it as
        // its origin does not make the read reach it.
        assert_eq!(
            judge_squash(&history(&[(x, None, &[]), (c, None, &[s])], false), s),
            SquashedTip::TooOld { squash: s }
        );
        // A claim on the squash naming a newer changeset would hide the
        // revert between them from `look`; the branch is still kept.
        let hidden = history(&[(y, None, &[]), (r, Some(s), &[]), (s, None, &[y])], false);
        assert_eq!(
            look(&hidden, &[s], &[], true).reverts,
            Reverts::NoneFound,
            "the case this guards"
        );
        assert_eq!(judge_squash(&hidden, s), SquashedTip::Tangled { squash: s });
        // A newer changeset that says it is a copy of the squash: alone it
        // changes nothing, and a revert of it keeps the branch.
        assert_eq!(
            judge_squash(&history(&[(c, None, &[s]), (s, None, &[])], true), s),
            SquashedTip::Holds { squash: s }
        );
        assert_eq!(
            judge_squash(
                &history(&[(r, Some(c), &[]), (c, None, &[s]), (s, None, &[])], true),
                s
            ),
            SquashedTip::Tangled { squash: s }
        );
    }

    #[test]
    fn a_merge_base_answer_says_what_holds_the_tip() {
        let (tip, base, s) = (id(1), id(2), id(3));
        let found = |bases: Vec<ChangesetId>, squash, counted| MergeBaseResponse {
            base: None,
            bases,
            squash,
            squashes_counted: counted,
        };
        assert_eq!(held_by(&found(vec![tip], Some(s), Some(true)), tip), Ok(s));
        assert_eq!(
            held_by(&found(vec![base], Some(s), Some(true)), tip),
            Err(SquashedTip::Earlier { base, squash: s })
        );
        assert_eq!(
            held_by(&found(vec![base], None, Some(true)), tip),
            Err(SquashedTip::NotHeld)
        );
        assert_eq!(
            held_by(&found(vec![tip], Some(s), None), tip),
            Err(SquashedTip::NotCounted)
        );
        let e = Entry::of(
            tip,
            &Changeset {
                parents: vec![],
                author: "a".into(),
                timestamp: 0,
                message: String::new(),
                changes: Default::default(),
                extra: [
                    (EXTRA_REVERT_OF.to_string(), s.to_string()),
                    (EXTRA_REBASED_FROM.to_string(), format!("{base}, {s}")),
                ]
                .into(),
            },
        );
        assert_eq!(e.revert_of, Some(s));
        assert_eq!(e.copied_from, [base, s]);
    }
}
