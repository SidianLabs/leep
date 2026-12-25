//! The changesets a review covers: everything a land of the reviewed
//! changeset would add to its target ref, not only the tip. A land policy
//! (ADR 0011) judges every changeset the land adds, each stack entry and
//! merged side branch included, so a review of the tip alone left the rest
//! unreviewed: the land was refused, or on an unprotected ref nobody had
//! looked at them. `review request`, `review show` and `review approve`
//! work on this range.

use std::collections::{HashSet, VecDeque};

use leep_core::api::ReviewStatusResponse;
use leep_core::ChangesetId;
use serde::Serialize;

use super::Remote;
use crate::error::Result;
use crate::fmt::{plural, short};

/// At most this many changesets in a range. A longer one is cut off
/// (`truncated`): `review approve` then approves only the tip and says so,
/// rather than vouching for history nobody was shown.
pub const RANGE_CAP: usize = 64;

/// One changeset of a range.
#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
pub struct RangeEntry {
    pub id: ChangesetId,
    /// The message's first line.
    pub subject: String,
    pub merge: bool,
    #[serde(skip)]
    pub generation: u64,
}

/// What a land of `tip` onto `target_ref` would add, newest first.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize)]
pub struct Range {
    pub target_ref: String,
    pub entries: Vec<RangeEntry>,
    /// The newest changeset the tip shares with the ref's head: where the
    /// range's combined diff starts. None when the ref has no head or the
    /// histories never meet.
    pub base: Option<ChangesetId>,
    /// More than [`RANGE_CAP`] changesets: `entries` holds only the first.
    #[serde(skip_serializing_if = "std::ops::Not::not")]
    pub truncated: bool,
}

impl Range {
    pub fn len(&self) -> usize {
        self.entries.len()
    }

    pub fn is_empty(&self) -> bool {
        self.entries.is_empty()
    }

    /// More than the tip: worth saying and acting on.
    pub fn is_stack(&self) -> bool {
        self.entries.len() > 1 || self.truncated
    }

    pub fn merges(&self) -> usize {
        self.entries.iter().filter(|e| e.merge).count()
    }

    /// The entries below the tip.
    pub fn below(&self, tip: ChangesetId) -> impl Iterator<Item = &RangeEntry> {
        self.entries.iter().filter(move |e| e.id != tip)
    }
}

/// The range of `tip` on `target_ref`: `tip` and every ancestor (through
/// all parents) that the ref's head does not hold. A ref with no head
/// yet gives the tip alone: its whole history is not what anyone asked
/// about. A tip the head already holds gives an empty range.
pub fn landing_range(r: &Remote, tip: ChangesetId, target_ref: &str) -> Result<Range> {
    let head = match r.client.get_ref(target_ref) {
        Ok(resp) => resp.target,
        Err(e) if e.kind() == crate::error::ErrorKind::NotFound => None,
        Err(e) => return Err(e),
    };
    let mut range = Range {
        target_ref: target_ref.to_string(),
        ..Range::default()
    };
    let Some(head) = head else {
        let info = r.cache.changeset(r.client, &tip)?;
        range.entries.push(entry(tip, &info));
        return Ok(range);
    };
    let base = r.client.merge_base(&tip, &head)?.base;
    range.base = base;
    if base == Some(tip) {
        return Ok(range);
    }
    let mut seen: HashSet<ChangesetId> = HashSet::from([tip]);
    let mut queue = VecDeque::from([tip]);
    while let Some(c) = queue.pop_front() {
        // The merge base and its history are on the ref; any other
        // changeset is on it when it is its own merge base with the head
        // (a side parent that merged the ref in).
        if Some(c) == base || (c != tip && r.client.merge_base(&c, &head)?.base == Some(c)) {
            continue;
        }
        if range.entries.len() == RANGE_CAP {
            range.truncated = true;
            break;
        }
        let info = r.cache.changeset(r.client, &c)?;
        for p in &info.changeset.parents {
            if seen.insert(*p) {
                queue.push_back(*p);
            }
        }
        range.entries.push(entry(c, &info));
    }
    range
        .entries
        .sort_by(|a, b| b.generation.cmp(&a.generation).then(a.id.cmp(&b.id)));
    Ok(range)
}

fn entry(id: ChangesetId, info: &leep_core::api::ChangesetInfo) -> RangeEntry {
    RangeEntry {
        id,
        subject: super::history::subject(&info.changeset.message).to_string(),
        merge: info.changeset.parents.len() > 1,
        generation: info.generation,
    }
}

/// `3 changesets (1 merge)`: the size of a range, as said to the user.
pub fn size_text(range: &Range) -> String {
    let mut s = plural(range.len(), "changeset");
    if range.truncated {
        s = format!("more than {s}");
    }
    match range.merges() {
        0 => s,
        n => format!("{s} ({})", plural(n, "merge")),
    }
}

/// One line per entry, `  <short>  <subject>`, at most `max` of them and
/// a count of the rest; each entry's review state when `status` has it.
pub fn entry_lines(
    range: &Range,
    status: &[(ChangesetId, ReviewStatusResponse)],
    max: usize,
) -> Vec<String> {
    let mut out = Vec::new();
    for e in range.entries.iter().take(max) {
        let mut line = format!("  {}", short(e.id));
        if let Some((_, st)) = status.iter().find(|(id, _)| *id == e.id) {
            line.push_str(&format!("  {:<12}", state_word(st)));
        }
        if e.merge {
            line.push_str("  (merge)");
        }
        if !e.subject.is_empty() {
            line.push_str(&format!("  {}", crate::fmt::prose_line(&e.subject)));
        }
        out.push(line);
    }
    // The policy is said once, beside the states: an entry a land would
    // not wait for is still "needs review" until its reviewers answer.
    out.extend(
        status
            .iter()
            .find_map(|(_, st)| super::review::no_review_required(st))
            .map(|l| format!("  {l}")),
    );
    let rest = range.len().saturating_sub(max);
    if rest > 0 || range.truncated {
        out.push(format!(
            "  ... {rest} more{}",
            if range.truncated {
                format!(" and older ones (only {RANGE_CAP} are read)")
            } else {
                String::new()
            }
        ));
    }
    out
}

/// `approved`, `rejected` or `needs review`, for one entry.
pub fn state_word(st: &ReviewStatusResponse) -> &'static str {
    if st.approved {
        "approved"
    } else if st.paths.iter().any(|p| !p.rejected_by.is_empty()) {
        "rejected"
    } else {
        "needs review"
    }
}

/// The owners asked for the paths still waiting in any entry's status,
/// sorted and without `me`: who a request for the whole range should ask.
pub fn pending_owners(status: &[(ChangesetId, ReviewStatusResponse)], me: &str) -> Vec<String> {
    let mut owners: Vec<String> = status
        .iter()
        .flat_map(|(_, st)| &st.paths)
        .filter(|p| matches!(p.rule.as_str(), "pending" | "rejected"))
        .flat_map(|p| p.owners.iter().cloned())
        .filter(|o| o != me)
        .collect();
    owners.sort();
    owners.dedup();
    owners
}

/// The review status of each entry on the range's ref; an entry whose
/// status cannot be read is left out.
pub fn statuses(r: &Remote, range: &Range) -> Vec<(ChangesetId, ReviewStatusResponse)> {
    range
        .entries
        .iter()
        .filter_map(|e| {
            r.client
                .review_status(&e.id, &range.target_ref)
                .ok()
                .map(|st| (e.id, st))
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use leep_core::api::PathReview;
    use leep_core::{Hash, RepoPath};

    use super::*;

    fn id(s: &str) -> ChangesetId {
        ChangesetId(Hash::of_blob(s.as_bytes()))
    }

    fn e(s: &str, merge: bool) -> RangeEntry {
        RangeEntry {
            id: id(s),
            subject: format!("{s} subject"),
            merge,
            generation: 0,
        }
    }

    fn status(c: ChangesetId, approved: bool, rule: &str, owners: &[&str]) -> ReviewStatusResponse {
        ReviewStatusResponse {
            changeset: c,
            target_ref: "main".into(),
            approved,
            paths: vec![PathReview {
                approvable: None,
                unreadable_by: Vec::new(),
                path: RepoPath::new("src/a.rs").unwrap(),
                rule: rule.into(),
                owners: owners.iter().map(|s| s.to_string()).collect(),
                approved_by: vec![],
                rejected_by: if rule == "rejected" {
                    vec!["rhea".into()]
                } else {
                    vec![]
                },
                carried_from: None,
                carried_rule: None,
                carry: None,
                owners_files: vec![],
                carry_source: None,
            }],
            on_refs: vec![],
            origins: vec![],
            refused: None,
            review_required: None,
        }
    }

    #[test]
    fn a_range_says_its_size_and_merges() {
        let r = Range {
            target_ref: "main".into(),
            entries: vec![e("c", true), e("b", false), e("a", false)],
            base: None,
            truncated: false,
        };
        assert!(r.is_stack());
        assert_eq!(size_text(&r), "3 changesets (1 merge)");
        assert_eq!(r.below(id("c")).count(), 2);
        let one = Range {
            entries: vec![e("a", false)],
            ..r.clone()
        };
        assert!(!one.is_stack());
        assert_eq!(size_text(&one), "1 changeset");
        let long = Range {
            truncated: true,
            ..one
        };
        assert!(long.is_stack());
        assert_eq!(size_text(&long), "more than 1 changeset");
    }

    #[test]
    fn entry_lines_show_state_merges_and_the_rest() {
        let r = Range {
            target_ref: "main".into(),
            entries: vec![e("c", true), e("b", false), e("a", false)],
            base: None,
            truncated: false,
        };
        let st = vec![
            (id("c"), status(id("c"), true, "owner", &[])),
            (id("b"), status(id("b"), false, "pending", &["rhea"])),
        ];
        let lines = entry_lines(&r, &st, 2);
        assert_eq!(lines.len(), 3, "{lines:?}");
        assert!(lines[0].contains("approved") && lines[0].contains("(merge)"));
        assert!(lines[0].contains("c subject"), "{}", lines[0]);
        assert!(lines[1].contains("needs review"), "{}", lines[1]);
        assert_eq!(lines[2], "  ... 1 more");
    }

    #[test]
    fn a_ref_that_requires_no_review_is_a_note_not_a_state() {
        let r = Range {
            target_ref: "main".into(),
            entries: vec![e("b", false), e("a", false)],
            base: None,
            truncated: false,
        };
        let mut st = vec![
            (id("b"), status(id("b"), false, "pending", &["rhea"])),
            (id("a"), status(id("a"), true, "owner", &[])),
        ];
        for (_, s) in &mut st {
            s.review_required = Some(false);
        }
        let lines = entry_lines(&r, &st, 10);
        assert!(lines[0].contains("needs review"), "{lines:?}");
        assert!(lines[1].contains("approved"), "{lines:?}");
        assert_eq!(
            lines[2..],
            ["  main requires no review: a land there does not wait for one"]
        );
        // Who to ask is still who has not answered.
        assert_eq!(pending_owners(&st, "ada"), ["rhea"]);
        for (_, s) in &mut st {
            s.review_required = None;
        }
        assert_eq!(entry_lines(&r, &st, 10).len(), 2);
    }

    #[test]
    fn pending_owners_union_the_entries_without_me() {
        let st = vec![
            (id("c"), status(id("c"), false, "pending", &["rhea", "ada"])),
            (id("b"), status(id("b"), false, "rejected", &["cy"])),
            (id("a"), status(id("a"), true, "owner", &["zed"])),
        ];
        assert_eq!(pending_owners(&st, "ada"), ["cy", "rhea"]);
        assert_eq!(state_word(&st[1].1), "rejected");
    }
}
