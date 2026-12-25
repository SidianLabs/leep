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
use crate::commands::Ctx;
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
    fn left(&self) -> Option<Duration> {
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
    ctx: &Ctx,
    found: &MergeBaseResponse,
    ours: ChangesetId,
    other: ChangesetId,
    budget: Budget,
) -> Option<RevertedSquash> {
    reverted_squash_of(ctx, found.squash?, ours, other, budget)
}

/// [`reverted_squash`] for a squash found another way (an equal tree).
pub fn reverted_squash_of(
    ctx: &Ctx,
    squash: ChangesetId,
    ours: ChangesetId,
    other: ChangesetId,
    budget: Budget,
) -> Option<RevertedSquash> {
    let failed = Some(RevertedSquash::Failed { squash });
    let Some(log) = budget
        .left()
        .and_then(|t| ctx.client.log_once(&other, REVERT_SCAN, t).ok())
    else {
        return failed;
    };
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
                .and_then(|t| ctx.client.merge_base_once(&revert, &ours, false, t).ok());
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

/// The line a conflicted merge adds when the server says merges there do
/// not count what squashes hold: work that landed as a squash conflicts
/// with itself until they do.
pub fn not_counted_line(found: &MergeBaseResponse) -> Option<String> {
    (found.squashes_counted == Some(false)).then(|| {
        "note: this server's merges do not count what squashes hold yet (ADR 0129), so \
         changes that landed as a squash can conflict with themselves"
            .to_string()
    })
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
    ctx: &Ctx,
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
    let refs = match budget.left().map(|t| ctx.client.refs_once(t)) {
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
            .map(|t| ctx.client.merge_base_once(&at, &head, true, t));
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
        let Some(held) = within(ctx, &ids, &[at]) else {
            out.failed = true;
            continue;
        };
        let Some(gone) = within(ctx, &ids, &landed) else {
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
    ctx: &Ctx,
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
        let info = ctx.cache.changeset(&ctx.client, &c).ok()?;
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
