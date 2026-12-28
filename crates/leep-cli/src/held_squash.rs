//! Notes about changesets that landed elsewhere as a squash (ADR 0129):
//! `leep merge` names a squash it counted that the other side has reverted
//! since, and `leep land --squash` names changesets of other review refs
//! that it lands and the target does not hold. Both only inform: a lookup
//! that fails or finds nothing never stops the command.

use std::collections::{BTreeMap, HashSet, VecDeque};
use std::time::{Duration, Instant};

use leep_core::api::MergeBaseResponse;
use leep_core::changeset::EXTRA_REVERT_OF;
use leep_core::ChangesetId;
use serde::Serialize;

use crate::commands::review_range::Range;
use crate::commands::Remote;
use crate::fmt::{one_line, prose_line, short};
use crate::landed::{copied_from, look, Entry, RecentLog, Reverts, REVERT_SCAN};

/// The prefix of review refs, as the server's review-overlap notices use it
/// (ADR 0140).
pub const REVIEW_PREFIX: &str = "review/";

/// Most other review refs one `land --squash` looks at: each costs one
/// merge-base request.
pub const MAX_OTHER_REFS: usize = 8;

/// How long all the lookups of one command may take together. They only
/// add a note, so a slow or hung server must not hold a merge or a land
/// for long; a lookup past it counts as failed.
pub const LOOKUPS_WITHIN: Duration = Duration::from_secs(5);

/// The time left for one command's lookups.
#[derive(Clone, Copy, Debug)]
pub struct Budget(Instant);

impl Budget {
    pub fn start() -> Budget {
        Budget(Instant::now() + LOOKUPS_WITHIN)
    }

    /// None once it is spent: the next lookup is not sent.
    pub fn left(&self) -> Option<Duration> {
        let left = self.0.saturating_duration_since(Instant::now());
        (!left.is_zero()).then_some(left)
    }
}

/// What a merge's revert lookup found for the squash it counted.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum RevertedSquash {
    /// The other side reverted `squash` with `revert`, and this side does
    /// not hold that revert. Subjects come from the log read, when there.
    Standing {
        squash: ChangesetId,
        revert: ChangesetId,
        squash_subject: Option<String>,
        revert_subject: Option<String>,
    },
    /// Reverted and put back, or reverted twice: no one revert is named.
    Tangled {
        squash: ChangesetId,
        squash_subject: Option<String>,
    },
    /// The other side's history could not be read in time.
    Failed { squash: ChangesetId },
}

/// The squash `found` counted, and whether `other`'s last
/// [`REVERT_SCAN`] changesets revert it while `ours` does not hold that
/// revert (a plain merge-base). None when the merge counted no squash or
/// nothing reverts it. Ours may have undone the squash's changes itself,
/// which no lookup could tell for certain, so the note says only what the
/// merged files lack.
pub fn reverted_squash(
    r: &Remote,
    found: &MergeBaseResponse,
    ours: ChangesetId,
    other: ChangesetId,
    budget: Budget,
) -> Option<RevertedSquash> {
    reverted_squash_of(r, found.squash?, ours, other, budget)
}

/// [`reverted_squash`] for a squash found another way (an equal tree).
pub fn reverted_squash_of(
    r: &Remote,
    squash: ChangesetId,
    ours: ChangesetId,
    other: ChangesetId,
    budget: Budget,
) -> Option<RevertedSquash> {
    let failed = Some(RevertedSquash::Failed { squash });
    let Some((recent, subjects)) = recent_log(r, other, budget) else {
        return failed;
    };
    let squash_subject = subjects.get(&squash).cloned();
    match look(&recent, &[squash], &[], true).reverts {
        Reverts::NoneFound => None,
        Reverts::Other => Some(RevertedSquash::Tangled {
            squash,
            squash_subject,
        }),
        Reverts::Standing(revert) => {
            let held = budget
                .left()
                .and_then(|t| r.client.merge_base_once(&revert, &ours, false, t).ok());
            match held {
                // Ours already had the revert: the merge brought nothing new.
                Some(r) if r.base == Some(revert) => None,
                Some(_) => Some(RevertedSquash::Standing {
                    squash,
                    revert,
                    squash_subject,
                    revert_subject: subjects.get(&revert).cloned(),
                }),
                None => failed,
            }
        }
    }
}

/// `head`'s last [`REVERT_SCAN`] changesets for a revert lookup, with
/// each one's subject; None when the read failed or the budget is spent.
fn recent_log(
    r: &Remote,
    head: ChangesetId,
    budget: Budget,
) -> Option<(RecentLog, BTreeMap<ChangesetId, String>)> {
    let log = budget
        .left()
        .and_then(|t| r.client.log_once(&head, REVERT_SCAN, t).ok())?;
    let mut subjects: BTreeMap<ChangesetId, String> = BTreeMap::new();
    let entries: Vec<Entry> = log
        .entries
        .into_iter()
        .map(|e| {
            let subject = crate::commands::history::subject(&e.changeset.message);
            subjects.insert(e.id, subject.to_string());
            Entry {
                id: e.id,
                revert_of: e
                    .changeset
                    .extra
                    .get(EXTRA_REVERT_OF)
                    .and_then(|id| id.trim().parse().ok()),
                copied_from: copied_from(&e.changeset.extra),
            }
        })
        .collect();
    let recent = RecentLog {
        whole: entries.len() < REVERT_SCAN as usize,
        entries,
    };
    Some((recent, subjects))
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

/// What [`SquashedTip`] `head` (a ref's head) holds of `tip`: one
/// `merge-base?squashes=1`, then, when a squash holds the tip, `head`'s
/// last [`REVERT_SCAN`] changesets for a revert of it.
pub fn squashed_tip(r: &Remote, tip: ChangesetId, head: ChangesetId) -> SquashedTip {
    let budget = Budget::start();
    let Some(found) = budget
        .left()
        .and_then(|t| r.client.merge_base_once(&tip, &head, true, t).ok())
    else {
        return SquashedTip::Failed;
    };
    if found.squashes_counted != Some(true) {
        return SquashedTip::NotCounted;
    }
    let squash = match (found.bases.as_slice(), found.squash) {
        ([b], Some(squash)) if *b == tip => squash,
        ([b], Some(squash)) => return SquashedTip::Earlier { base: *b, squash },
        _ => return SquashedTip::NotHeld,
    };
    let Some((recent, _)) = recent_log(r, head, budget) else {
        return SquashedTip::Failed;
    };
    judge_squash(&recent, squash)
}

/// What `recent` (a head's last changesets) says of `squash`, which the
/// head holds. `-d` deletes only on [`SquashedTip::Holds`], and
/// `leep.rebased_from` is a claim any client can write, so a claim may
/// only ever turn Holds into a refusal: only the squash's own id shows
/// that the read reached it, and a revert newer than the squash keeps the
/// branch even when [`look`] counted it out through a claim.
fn judge_squash(recent: &RecentLog, squash: ChangesetId) -> SquashedTip {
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

impl SquashedTip {
    /// Why `branch -d` keeps `name` when `target` does not hold its tip
    /// plainly, and what to run; None for [`SquashedTip::Holds`].
    pub fn refusal(&self, name: &str, target: &str) -> Option<String> {
        let (name_l, target_l) = (one_line(name), one_line(target));
        let anyway = format!("use `leep branch -D {name}` to delete it anyway");
        let why = match self {
            SquashedTip::Holds { .. } => return None,
            SquashedTip::NotHeld => String::new(),
            SquashedTip::Earlier { base, squash } => format!(
                ": {target_l} holds it only up to {} (as squash {}); the commits after that \
                 are not in {target_l}",
                short(*base),
                short(*squash)
            ),
            SquashedTip::NotCounted => format!(
                ", and this server cannot say whether {target_l} holds it as a squash (its \
                 merges do not count squashes yet, ADR 0129)"
            ),
            SquashedTip::Reverted { squash, revert } => format!(
                ": it landed on {target_l} as squash {}, but {} reverted that since",
                short(*squash),
                short(*revert)
            ),
            SquashedTip::Tangled { squash } => format!(
                ": it landed on {target_l} as squash {}, which was reverted and put back \
                 since, so what {target_l} holds of it is not certain",
                short(*squash)
            ),
            SquashedTip::TooOld { squash } => format!(
                ": it landed on {target_l} as squash {}, too far back to check for a revert \
                 (more than {REVERT_SCAN} changesets ago)",
                short(*squash)
            ),
            SquashedTip::Failed => {
                format!(", and checking whether {target_l} holds it as a squash failed")
            }
        };
        Some(format!(
            "branch {name_l} is not fully merged into {target_l}{why}; {anyway}"
        ))
    }
}

fn named(id: ChangesetId, subject: &Option<String>) -> String {
    match subject {
        Some(s) if !s.is_empty() => format!("{} ({})", short(id), prose_line(s)),
        _ => short(id),
    }
}

impl RevertedSquash {
    /// The lines `leep restack` prints, each a note: the copies leave out
    /// the commits the squash holds, and `other` reverted it since.
    /// `name` is the new ref.
    pub fn restack_lines(&self, other: &str, name: &str) -> Vec<String> {
        let (other, name) = (one_line(other), one_line(name));
        match self {
            RevertedSquash::Standing {
                squash,
                revert,
                squash_subject,
                revert_subject,
            } => vec![
                format!(
                    "note: {other} reverted a squash this restack takes as holding the lower \
                     ref's commits, {}, with {}, so the copies hold the changes that squash \
                     landed only if {other} got them again since",
                    named(*squash, squash_subject),
                    named(*revert, revert_subject),
                ),
                format!(
                    "`leep revert {revert}` on {name} brings them back if they are wanted there"
                ),
            ],
            RevertedSquash::Tangled {
                squash,
                squash_subject,
            } => vec![format!(
                "note: {other} reverted a squash this restack takes as holding the lower ref's \
                 commits, {}, and reverted or repeated that revert, so no one revert is named",
                named(*squash, squash_subject),
            )],
            RevertedSquash::Failed { squash } => vec![format!(
                "note: whether {other} reverted a squash this restack takes as holding the lower \
                 ref's commits, {}, could not be looked up",
                short(*squash)
            )],
        }
    }

    /// The lines `leep merge` prints, each a note. A merge can count more
    /// than one squash and only one is named, so the words never say it is
    /// the only one. `conflicted`: nothing is merged yet, and `leep revert`
    /// works only once the merge is committed.
    pub fn lines(&self, other: &str, conflicted: bool) -> Vec<String> {
        let other = one_line(other);
        match self {
            RevertedSquash::Standing {
                squash,
                revert,
                squash_subject,
                revert_subject,
            } => {
                let what = format!(
                    "note: {other} reverted a squash this merge counted, {}, with {}",
                    named(*squash, squash_subject),
                    named(*revert, revert_subject),
                );
                if conflicted {
                    vec![
                        format!(
                            "{what}, so the merge's result will not hold the changes that squash \
                             landed"
                        ),
                        format!(
                            "once `leep commit` has finished the merge, `leep revert {revert}` \
                             brings them back if they are wanted here"
                        ),
                    ]
                } else {
                    vec![
                        format!(
                            "{what}, so the merged files do not hold the changes that squash \
                             landed"
                        ),
                        format!("`leep revert {revert}` brings them back if they are wanted here"),
                    ]
                }
            }
            RevertedSquash::Tangled {
                squash,
                squash_subject,
            } => vec![format!(
                "note: {other} reverted a squash this merge counted, {}, and reverted or \
                 repeated that revert, so no one revert is named",
                named(*squash, squash_subject),
            )],
            RevertedSquash::Failed { squash } => vec![format!(
                "note: whether {other} reverted a squash this merge counted, {}, could not be \
                 looked up",
                short(*squash)
            )],
        }
    }

    /// `reverted_squash` in `--json`.
    pub fn json(&self) -> serde_json::Value {
        match self {
            RevertedSquash::Standing { squash, revert, .. } => {
                serde_json::json!({ "squash": squash, "revert": revert })
            }
            RevertedSquash::Tangled { squash, .. } => {
                serde_json::json!({ "squash": squash, "revert": null })
            }
            RevertedSquash::Failed { squash } => {
                serde_json::json!({ "squash": squash, "checked": false })
            }
        }
    }
}

/// The line a conflicted merge adds when the server did not say that its
/// merges count what squashes hold: work that landed as a squash then
/// conflicts with itself, and the CLI.md section says the way on.
pub fn not_counted_line(found: &MergeBaseResponse) -> Option<String> {
    let said = match found.squashes_counted {
        Some(true) => return None,
        Some(false) => "this server's merges do not count what squashes hold yet",
        None => "the server did not say that its merges count what squashes hold",
    };
    Some(format!(
        "note: {said} (ADR 0129), so changes that landed as a squash can conflict with \
         themselves; see \"A branch stacked on a squashed branch\" in docs/CLI.md"
    ))
}

/// Changesets of one other review ref that a squash lands.
#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
pub struct OtherRef {
    #[serde(rename = "ref")]
    pub name: String,
    pub changesets: Vec<ChangesetId>,
    /// Each changeset's subject, as written.
    #[serde(skip)]
    pub subjects: Vec<String>,
}

/// What [`other_refs`] found.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Others {
    pub refs: Vec<OtherRef>,
    /// A lookup for a ref that was found failed or ran out of time: that
    /// ref may hold changesets that are not named. Said in a line.
    pub failed: bool,
    /// `GET /v1/refs` itself failed or ran out of time. Said only in
    /// `--json`: a line under every land would say nothing to act on.
    pub list_failed: bool,
    /// Review refs past [`MAX_OTHER_REFS`] that were not looked at.
    pub skipped: usize,
}

/// The review refs other than `branch` whose head is in `range` (what a
/// squash of `branch` lands on `target`), each with the changesets of the
/// range in its history that did not land on `target` as a squash. Only
/// those refs are found: a ref that moved past the range, or was deleted,
/// is not, so this never says that nothing else belongs to another ref.
/// Nothing is asked when the server does not count squashes (`counted`),
/// when the range is one changeset, or when it was cut short.
pub fn other_refs(
    r: &Remote,
    branch: &str,
    target: &str,
    head: ChangesetId,
    range: &Range,
    counted: Option<bool>,
    budget: Budget,
) -> Others {
    let mut out = Others::default();
    if counted != Some(true) || range.entries.len() <= 1 || range.truncated {
        return out;
    }
    let ids: HashSet<ChangesetId> = range.entries.iter().map(|e| e.id).collect();
    let refs = match budget.left().map(|t| r.client.refs_once(t)) {
        Some(Ok(r)) => r.refs,
        _ => {
            out.list_failed = true;
            return out;
        }
    };
    let found: BTreeMap<String, ChangesetId> = refs
        .into_iter()
        .filter(|(name, at)| {
            name.starts_with(REVIEW_PREFIX) && name != branch && name != target && ids.contains(at)
        })
        .collect();
    out.skipped = found.len().saturating_sub(MAX_OTHER_REFS);
    for (name, at) in found.into_iter().take(MAX_OTHER_REFS) {
        // What of the ref landed as a squash: the base a merge with the
        // target counts. Its history in the range is on the target already.
        let asked = budget
            .left()
            .map(|t| r.client.merge_base_once(&at, &head, true, t));
        let landed = match asked {
            Some(Ok(r)) if r.squashes_counted == Some(true) => {
                if r.bases.is_empty() {
                    r.base.into_iter().collect()
                } else {
                    r.bases
                }
            }
            _ => {
                out.failed = true;
                continue;
            }
        };
        let Some(held) = within(r, &ids, &[at]) else {
            out.failed = true;
            continue;
        };
        let Some(gone) = within(r, &ids, &landed) else {
            out.failed = true;
            continue;
        };
        let (changesets, subjects): (Vec<ChangesetId>, Vec<String>) = range
            .entries
            .iter()
            .filter(|e| held.contains(&e.id) && !gone.contains(&e.id))
            .map(|e| (e.id, e.subject.clone()))
            .unzip();
        if !changesets.is_empty() {
            out.refs.push(OtherRef {
                name,
                changesets,
                subjects,
            });
        }
    }
    out
}

/// `from` and their ancestors, as far as they stay in `ids`. None if a
/// changeset could not be read.
fn within(
    r: &Remote,
    ids: &HashSet<ChangesetId>,
    from: &[ChangesetId],
) -> Option<HashSet<ChangesetId>> {
    let mut seen = HashSet::new();
    let mut todo: VecDeque<ChangesetId> =
        from.iter().copied().filter(|c| ids.contains(c)).collect();
    while let Some(c) = todo.pop_front() {
        if !seen.insert(c) {
            continue;
        }
        let info = r.cache.changeset(r.client, &c).ok()?;
        todo.extend(info.changeset.parents.iter().filter(|p| ids.contains(p)));
    }
    Some(seen)
}

impl Others {
    /// The lines `land --squash` prints, each ref with its changesets. It
    /// names what it found and nothing more.
    pub fn lines(&self, target: &str) -> Vec<String> {
        let mut out = Vec::new();
        for r in &self.refs {
            out.push(format!(
                "note: this squash lands {} of {} that {} does not hold:",
                crate::fmt::plural(r.changesets.len(), "changeset"),
                one_line(&r.name),
                one_line(target)
            ));
            for (id, subject) in r.changesets.iter().zip(&r.subjects) {
                let line = format!("  {}  {}", short(*id), prose_line(subject));
                out.push(line.trim_end().to_string());
            }
        }
        if self.skipped > 0 {
            out.push(format!(
                "note: {} more review refs have their head in this squash and were not looked at",
                self.skipped
            ));
        }
        if self.failed {
            out.push(
                "note: whether this squash lands changesets of other review refs could not be \
                 looked up for all of them"
                    .to_string(),
            );
        }
        out
    }

    /// `other_refs`, and `other_refs_checked: false` after a failed
    /// request, in a land's `--json`.
    pub fn add_json(&self, v: &mut serde_json::Value) {
        if !self.refs.is_empty() {
            v["other_refs"] = serde_json::json!(self.refs);
        }
        if self.failed || self.list_failed {
            v["other_refs_checked"] = false.into();
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use leep_core::Hash;

    fn id(n: &str) -> ChangesetId {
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

    /// `leep.rebased_from` is a claim: one naming the squash, on the squash
    /// or on a revert, can make `branch -d` keep a branch, never delete
    /// one.
    #[test]
    fn a_false_rebased_from_never_lets_branch_delete_through() {
        let (s, x, r, c, y) = (id("squash"), id("x"), id("revert"), id("claims"), id("y"));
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
    fn branch_delete_says_why_it_keeps_a_squashed_branch() {
        let (s, r) = (id("squash"), id("revert"));
        let anyway = "; use `leep branch -D review/x` to delete it anyway";
        let says = |t: SquashedTip| t.refusal("review/x", "main");
        assert_eq!(says(SquashedTip::Holds { squash: s }), None);
        assert_eq!(
            says(SquashedTip::NotHeld).unwrap(),
            format!("branch review/x is not fully merged into main{anyway}")
        );
        assert_eq!(
            says(SquashedTip::Reverted {
                squash: s,
                revert: r
            })
            .unwrap(),
            format!(
                "branch review/x is not fully merged into main: it landed on main as squash \
                 {}, but {} reverted that since{anyway}",
                short(s),
                short(r)
            )
        );
        assert!(says(SquashedTip::Tangled { squash: s }).unwrap().contains(
            "which was reverted and put back since, so what main holds of it is not certain"
        ));
        assert!(says(SquashedTip::TooOld { squash: s })
            .unwrap()
            .contains("too far back to check for a revert (more than 200 changesets ago)"));
        assert!(says(SquashedTip::Failed)
            .unwrap()
            .contains("and checking whether main holds it as a squash failed"));
        assert!(says(SquashedTip::NotCounted)
            .unwrap()
            .contains("this server cannot say whether main holds it as a squash"));
    }

    #[test]
    fn names_and_subjects_of_others_print_escaped_and_failures_in_one_line() {
        let others = Others {
            refs: vec![OtherRef {
                name: "review/x\u{1b}[31m\nnote: fake".into(),
                changesets: vec![id("a")],
                subjects: vec!["A2\rsubject\u{202e}".into()],
            }],
            failed: true,
            list_failed: false,
            skipped: 0,
        };
        let lines = others.lines("main");
        assert_eq!(lines.len(), 3, "{lines:?}");
        assert!(lines
            .iter()
            .all(|l| !l.contains('\u{1b}') && !l.contains('\n')));
        assert!(lines[0].starts_with("note: this squash lands 1 changeset of review/x\\u{1b}"));
        assert!(lines[1].contains("A2\\rsubject\\u{202e}"), "{}", lines[1]);
        assert!(lines[2].contains("could not be looked up"), "{}", lines[2]);
        let mut v = serde_json::json!({});
        others.add_json(&mut v);
        assert_eq!(
            v["other_refs"][0]["changesets"][0],
            serde_json::json!(id("a"))
        );
        assert!(v["other_refs"][0].get("subjects").is_none(), "{v}");
        assert_eq!(v["other_refs_checked"], false);
    }

    #[test]
    fn a_failed_refs_list_is_said_only_in_json() {
        let others = Others {
            list_failed: true,
            ..Others::default()
        };
        assert!(others.lines("main").is_empty());
        let mut v = serde_json::json!({});
        others.add_json(&mut v);
        assert_eq!(v, serde_json::json!({ "other_refs_checked": false }));
    }

    #[test]
    fn a_reverted_squash_says_what_the_result_lacks_and_when_to_revert() {
        let r = RevertedSquash::Standing {
            squash: id("s"),
            revert: id("v"),
            squash_subject: Some("A squash".into()),
            revert_subject: Some("Revert \u{1b}[31m".into()),
        };
        let merged = r.lines("main\n", false);
        assert!(merged[0].starts_with("note: main\\n reverted a squash this merge counted"));
        assert!(merged[0].contains("(A squash)"), "{}", merged[0]);
        assert!(merged[0].contains("Revert \\u{1b}[31m"), "{}", merged[0]);
        assert!(
            merged[0].ends_with("so the merged files do not hold the changes that squash landed")
        );
        assert!(merged[1].starts_with(&format!("`leep revert {}`", id("v"))));
        let conflicted = r.lines("main", true);
        assert!(conflicted[0]
            .ends_with("so the merge's result will not hold the changes that squash landed"));
        assert!(conflicted[1].starts_with("once `leep commit` has finished the merge"));
        assert!(!merged.iter().chain(&conflicted).any(|l| l.contains("took")));
    }

    #[test]
    fn nothing_found_prints_and_adds_nothing() {
        let none = Others::default();
        assert!(none.lines("main").is_empty());
        let mut v = serde_json::json!({});
        none.add_json(&mut v);
        assert_eq!(v, serde_json::json!({}));
    }
}
