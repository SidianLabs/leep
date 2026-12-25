//! Notes about changesets that landed elsewhere as a squash (ADR 0129):
//! `leep merge` names a squash it counted that the other side has reverted
//! since, and `leep land --squash` names changesets of other review refs
//! that it lands and the target does not hold. Both only inform: a lookup
//! that fails or finds nothing never stops the command.

use std::collections::{BTreeMap, HashSet, VecDeque};

use leep_core::api::MergeBaseResponse;
use leep_core::ChangesetId;
use serde::Serialize;

use crate::commands::review_range::Range;
use crate::commands::Ctx;
use crate::fmt::{one_line, prose_line, short};
use crate::landed::{look, recent_reverts, Reverts};

/// The prefix of review refs, as the server's review-overlap notices use it
/// (ADR 0140).
pub const REVIEW_PREFIX: &str = "review/";

/// Most other review refs one `land --squash` looks at: each costs one
/// merge-base request.
pub const MAX_OTHER_REFS: usize = 8;

/// What a merge's revert lookup found for the squash it counted.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum RevertedSquash {
    /// The other side reverted `squash` with `revert`, and this side does
    /// not hold that revert: the merge took the squash's changes out.
    Standing {
        squash: ChangesetId,
        revert: ChangesetId,
    },
    /// Reverted and put back, or reverted twice: no one revert is named.
    Tangled { squash: ChangesetId },
    /// The other side's history could not be read.
    Failed { squash: ChangesetId },
}

/// The squash `found` counted, and whether `other`'s recent history reverts
/// it while `ours` does not hold that revert. None when the merge counted
/// no squash or nothing reverts it. One log request and one merge-base.
pub fn reverted_squash(
    ctx: &Ctx,
    found: &MergeBaseResponse,
    ours: ChangesetId,
    other: ChangesetId,
) -> Option<RevertedSquash> {
    let squash = found.squash?;
    let Some(log) = recent_reverts(ctx, other) else {
        return Some(RevertedSquash::Failed { squash });
    };
    match look(&log, &[squash], &[], true).reverts {
        Reverts::NoneFound => None,
        Reverts::Other => Some(RevertedSquash::Tangled { squash }),
        Reverts::Standing(revert) => {
            // Ours already had the revert: the merge brought nothing new.
            match ctx.client.merge_base(&revert, &ours) {
                Ok(r) if r.base == Some(revert) => None,
                Ok(_) => Some(RevertedSquash::Standing { squash, revert }),
                Err(_) => Some(RevertedSquash::Failed { squash }),
            }
        }
    }
}

impl RevertedSquash {
    fn subject(ctx: &Ctx, id: ChangesetId) -> String {
        match ctx.cache.changeset(&ctx.client, &id) {
            Ok(info) => {
                let s = crate::commands::history::subject(&info.changeset.message);
                format!(" ({})", prose_line(s))
            }
            Err(_) => String::new(),
        }
    }

    /// The lines `leep merge` prints, each a note. A merge can count more
    /// than one squash and only one is named, so the words never say it is
    /// the only one.
    pub fn lines(&self, ctx: &Ctx, other: &str) -> Vec<String> {
        let other = one_line(other);
        match *self {
            RevertedSquash::Standing { squash, revert } => vec![
                format!(
                    "note: {other} reverted a squash this merge counted, {}{}, with {}{}: the \
                     merge took the changes that squash landed out of this branch",
                    short(squash),
                    Self::subject(ctx, squash),
                    short(revert),
                    Self::subject(ctx, revert),
                ),
                format!("`leep revert {revert}` here brings them back"),
            ],
            RevertedSquash::Tangled { squash } => vec![format!(
                "note: {other} reverted a squash this merge counted, {}{}, and reverted or \
                 repeated that revert, so the merge may have taken its changes out of this \
                 branch; no one revert is named",
                short(squash),
                Self::subject(ctx, squash),
            )],
            RevertedSquash::Failed { squash } => vec![format!(
                "note: whether {other} reverted a squash this merge counted, {}, could not be \
                 looked up",
                short(squash)
            )],
        }
    }

    /// `reverted_squash` in `--json`.
    pub fn json(&self) -> serde_json::Value {
        match *self {
            RevertedSquash::Standing { squash, revert } => {
                serde_json::json!({ "squash": squash, "revert": revert })
            }
            RevertedSquash::Tangled { squash } => {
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
    /// A request failed: refs may hold changesets that are not named.
    pub failed: bool,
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
) -> Others {
    let mut out = Others::default();
    if counted != Some(true) || range.entries.len() <= 1 || range.truncated {
        return out;
    }
    let ids: HashSet<ChangesetId> = range.entries.iter().map(|e| e.id).collect();
    let refs = match ctx.client.refs() {
        Ok(r) => r.refs,
        Err(_) => {
            out.failed = true;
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
        let landed = match ctx.client.merge_base_counting(&at, &head) {
            Ok(r) if r.squashes_counted == Some(true) => {
                if r.bases.is_empty() {
                    r.base.into_iter().collect()
                } else {
                    r.bases
                }
            }
            Ok(_) | Err(_) => {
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
        if self.failed {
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
    fn nothing_found_prints_and_adds_nothing() {
        let none = Others::default();
        assert!(none.lines("main").is_empty());
        let mut v = serde_json::json!({});
        none.add_json(&mut v);
        assert_eq!(v, serde_json::json!({}));
    }
}
