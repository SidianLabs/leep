//! Review requests and the principal that created a changeset (ADR 0086).
//!
//! A review request is server state, not an attestation: it is opened by
//! one principal, read by many and closed when its changeset lands, so it
//! lives in its own SQL table (JSON on the wire, columns at rest, like the
//! ref log) where concurrent requests are separate rows and listing by
//! reviewer is an index lookup. Who created a changeset is a derived row
//! written with the changeset, because it never changes once written.

use serde::{Deserialize, Serialize};

use crate::{ChangesetId, Error, Result};

/// Derived-data kind holding one [`CreatedBy`] per changeset id, written in
/// the same store write as the changeset when an authenticated client
/// creates it.
pub const CREATED_BY_KIND: &str = "created-by-v1";

/// The token that first stored a changeset. Persisted with postcard (field
/// order is part of the format, see FORMATS.md); on the wire as JSON in
/// `ChangesetInfo::created_by`.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct CreatedBy {
    /// Token name of the authenticated client, never taken from the body.
    pub principal: String,
    /// Unix seconds by the server that stored it.
    pub timestamp: i64,
}

impl CreatedBy {
    pub fn encode(&self) -> Vec<u8> {
        postcard::to_stdvec(self).expect("created-by encoding cannot fail")
    }

    pub fn decode(bytes: &[u8]) -> Result<Self> {
        Ok(postcard::from_bytes(bytes)?)
    }
}

/// Longest accepted review request message, in bytes.
pub const MAX_REQUEST_MESSAGE_BYTES: usize = 4 * 1024;

/// Most open review requests one requester may have at once; one more is
/// refused with [`TOO_MANY_REQUESTS_MARKER`] (code
/// `too_many_review_requests`). Keeps a runaway agent from filling the
/// table and every inbox.
pub const MAX_OPEN_REQUESTS: usize = 100;

/// Stable text in the 400 for a requester at [`MAX_OPEN_REQUESTS`].
pub const TOO_MANY_REQUESTS_MARKER: &str = "open review requests, the most one requester may have";

/// Most reviewers one request may name.
pub const MAX_REQUEST_REVIEWERS: usize = 32;

/// Where a review request is in its life. Stored as its [`as_str`] text.
///
/// [`as_str`]: ReviewRequestState::as_str
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ReviewRequestState {
    /// Waiting for its reviewers.
    Open,
    /// Its changeset, or the copy a land made of it, reached the target ref.
    Landed,
    /// The requester took it back.
    Withdrawn,
}

impl ReviewRequestState {
    pub const ALL: [ReviewRequestState; 3] = [
        ReviewRequestState::Open,
        ReviewRequestState::Landed,
        ReviewRequestState::Withdrawn,
    ];

    pub fn as_str(self) -> &'static str {
        match self {
            ReviewRequestState::Open => "open",
            ReviewRequestState::Landed => "landed",
            ReviewRequestState::Withdrawn => "withdrawn",
        }
    }

    pub fn parse(s: &str) -> Result<Self> {
        Self::ALL
            .into_iter()
            .find(|v| v.as_str() == s)
            .ok_or_else(|| {
                Error::Invalid(format!(
                    "unknown review request state {s:?} (expected open, landed or withdrawn)"
                ))
            })
    }
}

/// What a request's reviewers have said about its changeset so far. Derived
/// when the request is listed, never stored: verdicts can change or be
/// withdrawn, and the request's [`ReviewRequestState`] stays `open` until
/// it lands or is withdrawn (ADR 0121).
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ReviewOutcome {
    /// Waiting for a verdict from (some of) its reviewers.
    Pending,
    /// Every named reviewer approves, or, open to any reviewer, someone
    /// does; and nobody rejects.
    Approved,
    /// Some reviewer rejects: the requester has to answer it.
    Rejected,
    /// A value a newer server sent that this build does not know.
    #[serde(other)]
    Unknown,
}

impl ReviewOutcome {
    /// The outcome of a request asking `reviewers` (empty: anyone), given
    /// who currently approves and rejects its changeset. A reject wins: it
    /// blocks the land until it is answered or withdrawn.
    pub fn of(reviewers: &[String], approved_by: &[String], rejected_by: &[String]) -> Self {
        if !rejected_by.is_empty() {
            ReviewOutcome::Rejected
        } else if approved_by.is_empty() {
            ReviewOutcome::Pending
        } else if reviewers.iter().all(|r| approved_by.contains(r)) {
            ReviewOutcome::Approved
        } else {
            ReviewOutcome::Pending
        }
    }

    pub fn as_str(self) -> &'static str {
        match self {
            ReviewOutcome::Pending => "pending",
            ReviewOutcome::Approved => "approved",
            ReviewOutcome::Rejected => "rejected",
            ReviewOutcome::Unknown => "unknown",
        }
    }
}

/// How long a review request stays open by default before a listing
/// closes it as expired: three days, by the server's clock. Agents work in
/// hours; a request nobody answered in days is stale, and an open one keeps
/// sitting in every inbox it names and counts toward its requester's
/// [`MAX_OPEN_REQUESTS`]. A server sets its own with
/// `--review-request-expiry` (`off` keeps requests open until they land).
pub const DEFAULT_REQUEST_EXPIRY_SECS: i64 = 3 * 24 * 3600;

/// Why a request is no longer open, as `ReviewRequestEntry::closed_reason`
/// says. Derived from the stored state and `landed_as`, so it needs no
/// column of its own (see [`close_reason`]).
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum CloseReason {
    /// Its change reached the target ref.
    Landed,
    /// The requester took it back.
    Withdrawn,
    /// A newer request of the same requester for the same ref, whose
    /// changeset has this one's on its first-parent chain, replaced it.
    Superseded,
    /// It was open longer than the server's expiry.
    Expired,
    /// A reason from a newer server.
    #[serde(other)]
    Unknown,
}

impl CloseReason {
    pub fn as_str(self) -> &'static str {
        match self {
            CloseReason::Landed => "landed",
            CloseReason::Withdrawn => "withdrawn",
            CloseReason::Superseded => "superseded",
            CloseReason::Expired => "expired",
            CloseReason::Unknown => "unknown",
        }
    }
}

/// Why `r` is closed, and the changeset that superseded it. A superseded or
/// expired request is stored as `withdrawn`, so servers and clients from
/// before these reasons read it as a plain withdrawal; its `landed_as`
/// column, which a requester's withdrawal never sets, tells them apart: the
/// superseding changeset, or the request's own changeset for an expiry.
pub fn close_reason(r: &ReviewRequest) -> (Option<CloseReason>, Option<ChangesetId>) {
    match (r.state, r.landed_as) {
        (ReviewRequestState::Open, _) => (None, None),
        (ReviewRequestState::Landed, _) => (Some(CloseReason::Landed), None),
        (ReviewRequestState::Withdrawn, None) => (Some(CloseReason::Withdrawn), None),
        (ReviewRequestState::Withdrawn, Some(c)) if c == r.changeset => {
            (Some(CloseReason::Expired), None)
        }
        (ReviewRequestState::Withdrawn, Some(c)) => (Some(CloseReason::Superseded), Some(c)),
    }
}

/// What a store's close of an expired request writes as `landed_as` (see
/// [`close_reason`]).
pub fn expired_marker(r: &ReviewRequest) -> Option<ChangesetId> {
    Some(r.changeset)
}

/// Whether open request `r`, created at `r.created`, has expired at `now`
/// under `expiry` seconds (`None`: never).
pub fn is_expired(r: &ReviewRequest, expiry: Option<i64>, now: i64) -> bool {
    r.state == ReviewRequestState::Open && expiry.is_some_and(|e| now - r.created >= e)
}

/// One review request. JSON on the wire (`/v1/review-requests`) and SQL
/// columns at rest; never hashed or encoded with postcard, so it may grow
/// optional fields.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct ReviewRequest {
    /// Assigned by the store, increasing.
    pub id: u64,
    pub changeset: ChangesetId,
    /// The ref the requester means to land on; its owners decide.
    pub target_ref: String,
    /// Token name of the principal that opened it.
    pub requester: String,
    /// Token names asked to review, sorted. Empty means any reviewer.
    #[serde(default)]
    pub reviewers: Vec<String>,
    #[serde(default)]
    pub message: String,
    /// Unix seconds by the server that stored it.
    pub created: i64,
    pub state: ReviewRequestState,
    /// When it stopped being open.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub closed: Option<i64>,
    /// For a landed request, the changeset the ref got for it: the changeset
    /// itself, or the copy a land replayed it as. Absent when not known.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub landed_as: Option<ChangesetId>,
}

/// What [`crate::MetaStore::put_review_request`] stores; the store assigns
/// the id and the request starts open.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct NewReviewRequest {
    pub changeset: ChangesetId,
    pub target_ref: String,
    pub requester: String,
    /// Sorted and deduplicated by the caller.
    pub reviewers: Vec<String>,
    pub message: String,
    pub created: i64,
}

/// Which requests [`crate::MetaStore::list_review_requests`] returns, newest
/// (highest id) first. Every set field must match.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct ReviewRequestFilter {
    /// Requests that name this reviewer, and requests open to any reviewer
    /// that someone else made.
    pub reviewer: Option<String>,
    pub requester: Option<String>,
    pub changeset: Option<ChangesetId>,
    pub target_ref: Option<String>,
    /// Any of these states; empty means every state.
    pub states: Vec<ReviewRequestState>,
    /// Only ids below this, for paging.
    pub before: Option<u64>,
    /// At most this many; 0 means none.
    pub limit: usize,
}

impl ReviewRequestFilter {
    /// Whether `r` passes, for stores that filter in memory.
    pub fn matches(&self, r: &ReviewRequest) -> bool {
        let reviewer_ok = match &self.reviewer {
            None => true,
            Some(x) => {
                r.reviewers.iter().any(|n| n == x) || (r.reviewers.is_empty() && &r.requester != x)
            }
        };
        reviewer_ok
            && self.requester.as_ref().is_none_or(|x| &r.requester == x)
            && self.changeset.is_none_or(|c| r.changeset == c)
            && self.target_ref.as_ref().is_none_or(|t| &r.target_ref == t)
            && (self.states.is_empty() || self.states.contains(&r.state))
            && self.before.is_none_or(|b| r.id < b)
    }
}

/// Check a request's free-form parts before it is stored.
pub fn check_request(req: &NewReviewRequest) -> Result<()> {
    if req.requester.trim().is_empty() {
        return Err(Error::Invalid("review request has no requester".into()));
    }
    if req.message.len() > MAX_REQUEST_MESSAGE_BYTES {
        return Err(Error::Invalid(format!(
            "review request message is {} bytes; the limit is {MAX_REQUEST_MESSAGE_BYTES}",
            req.message.len()
        )));
    }
    if req
        .message
        .chars()
        .any(|c| c.is_control() && c != '\n' && c != '\t')
    {
        return Err(Error::Invalid(
            "review request message may not contain control characters".into(),
        ));
    }
    if req.reviewers.len() > MAX_REQUEST_REVIEWERS {
        return Err(Error::Invalid(format!(
            "a review request names at most {MAX_REQUEST_REVIEWERS} reviewers, got {}",
            req.reviewers.len()
        )));
    }
    if req.reviewers.iter().any(|r| r.trim().is_empty()) {
        return Err(Error::Invalid("empty reviewer name".into()));
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::Hash;

    fn req(id: u64, requester: &str, reviewers: &[&str]) -> ReviewRequest {
        ReviewRequest {
            id,
            changeset: ChangesetId(Hash::of_blob(b"c")),
            target_ref: "main".into(),
            requester: requester.into(),
            reviewers: reviewers.iter().map(|s| s.to_string()).collect(),
            message: String::new(),
            created: 1,
            state: ReviewRequestState::Open,
            closed: None,
            landed_as: None,
        }
    }

    /// The stored text of each state is fixed: it is in every database.
    #[test]
    fn state_names_are_stable() {
        let names: Vec<_> = ReviewRequestState::ALL.iter().map(|s| s.as_str()).collect();
        assert_eq!(names, ["open", "landed", "withdrawn"]);
        for s in ReviewRequestState::ALL {
            assert_eq!(ReviewRequestState::parse(s.as_str()).unwrap(), s);
            assert_eq!(
                serde_json::to_value(s).unwrap(),
                serde_json::json!(s.as_str())
            );
        }
        assert!(ReviewRequestState::parse("closed").is_err());
    }

    #[test]
    fn outcome_needs_every_named_reviewer_and_a_reject_wins() {
        let v = |xs: &[&str]| xs.iter().map(|s| s.to_string()).collect::<Vec<_>>();
        let of = |rv: &[&str], a: &[&str], r: &[&str]| ReviewOutcome::of(&v(rv), &v(a), &v(r));
        assert_eq!(of(&["rhea"], &[], &[]), ReviewOutcome::Pending);
        assert_eq!(of(&["rhea"], &["rhea"], &[]), ReviewOutcome::Approved);
        assert_eq!(of(&["rhea", "bo"], &["rhea"], &[]), ReviewOutcome::Pending);
        assert_eq!(
            of(&["rhea", "bo"], &["rhea", "bo"], &[]),
            ReviewOutcome::Approved
        );
        assert_eq!(of(&["rhea"], &["rhea"], &["bo"]), ReviewOutcome::Rejected);
        assert_eq!(of(&[], &[], &[]), ReviewOutcome::Pending);
        assert_eq!(of(&[], &["zed"], &[]), ReviewOutcome::Approved);
        // Wire names are fixed; an unknown one from a newer server decodes.
        for o in [
            ReviewOutcome::Pending,
            ReviewOutcome::Approved,
            ReviewOutcome::Rejected,
        ] {
            assert_eq!(
                serde_json::to_value(o).unwrap(),
                serde_json::json!(o.as_str())
            );
        }
        let later: ReviewOutcome = serde_json::from_value(serde_json::json!("stale")).unwrap();
        assert_eq!(later, ReviewOutcome::Unknown);
    }

    /// Golden bytes: a change to `CreatedBy` changes stored rows.
    #[test]
    fn created_by_encoding_is_stable() {
        let c = CreatedBy {
            principal: "ada".into(),
            timestamp: 1_700_000_000,
        };
        let bytes = c.encode();
        assert_eq!(hex::encode(&bytes), "0361646180c49fd50c");
        assert_eq!(CreatedBy::decode(&bytes).unwrap(), c);
        assert!(CreatedBy::decode(&[0xff]).is_err());
    }

    /// A superseded or expired request is a withdrawal to older readers;
    /// `landed_as` tells the reasons apart.
    #[test]
    fn close_reasons_come_from_state_and_landed_as() {
        let mut r = req(1, "ada", &[]);
        assert_eq!(close_reason(&r), (None, None));
        r.state = ReviewRequestState::Withdrawn;
        assert_eq!(close_reason(&r), (Some(CloseReason::Withdrawn), None));
        r.landed_as = expired_marker(&r);
        assert_eq!(close_reason(&r), (Some(CloseReason::Expired), None));
        let newer = ChangesetId(Hash::of_blob(b"newer"));
        r.landed_as = Some(newer);
        assert_eq!(
            close_reason(&r),
            (Some(CloseReason::Superseded), Some(newer))
        );
        r.state = ReviewRequestState::Landed;
        assert_eq!(close_reason(&r), (Some(CloseReason::Landed), None));
        let names: Vec<_> = [
            CloseReason::Landed,
            CloseReason::Withdrawn,
            CloseReason::Superseded,
            CloseReason::Expired,
        ]
        .iter()
        .map(|c| serde_json::to_value(c).unwrap())
        .collect();
        assert_eq!(
            names,
            ["landed", "withdrawn", "superseded", "expired"].map(serde_json::Value::from)
        );
        let later: CloseReason = serde_json::from_value(serde_json::json!("archived")).unwrap();
        assert_eq!(later, CloseReason::Unknown);
    }

    #[test]
    fn requests_expire_after_the_expiry_only_while_open() {
        let mut r = req(1, "ada", &[]);
        r.created = 100;
        assert!(!is_expired(&r, None, i64::MAX));
        assert!(!is_expired(&r, Some(50), 149));
        assert!(is_expired(&r, Some(50), 150));
        r.state = ReviewRequestState::Landed;
        assert!(!is_expired(&r, Some(50), 150));
    }

    #[test]
    fn reviewer_filter_takes_any_reviewer_requests_of_others() {
        let f = ReviewRequestFilter {
            reviewer: Some("rhea".into()),
            ..Default::default()
        };
        assert!(f.matches(&req(1, "ada", &["rhea"])));
        assert!(f.matches(&req(2, "ada", &[])));
        assert!(!f.matches(&req(3, "ada", &["bo"])));
        assert!(!f.matches(&req(4, "rhea", &[])), "not your own");
    }

    #[test]
    fn old_and_new_shapes_decode() {
        let v = serde_json::json!({
            "id": 3,
            "changeset": ChangesetId(Hash::of_blob(b"c")).to_string(),
            "target_ref": "main",
            "requester": "ada",
            "created": 5,
            "state": "open",
        });
        let r: ReviewRequest = serde_json::from_value(v).unwrap();
        assert!(r.reviewers.is_empty() && r.message.is_empty() && r.closed.is_none());
        let back = serde_json::to_value(&r).unwrap();
        assert!(back.get("closed").is_none() && back.get("landed_as").is_none());
    }

    #[test]
    fn requests_are_checked() {
        let ok = NewReviewRequest {
            changeset: ChangesetId(Hash::of_blob(b"c")),
            target_ref: "main".into(),
            requester: "ada".into(),
            reviewers: vec!["rhea".into()],
            message: "please look\n\tthanks".into(),
            created: 1,
        };
        check_request(&ok).unwrap();
        for bad in [
            NewReviewRequest {
                requester: " ".into(),
                ..ok.clone()
            },
            NewReviewRequest {
                message: "x".repeat(MAX_REQUEST_MESSAGE_BYTES + 1),
                ..ok.clone()
            },
            NewReviewRequest {
                message: "bell\u{7}".into(),
                ..ok.clone()
            },
            NewReviewRequest {
                reviewers: vec![String::new()],
                ..ok.clone()
            },
            NewReviewRequest {
                reviewers: (0..=MAX_REQUEST_REVIEWERS).map(|i| i.to_string()).collect(),
                ..ok.clone()
            },
        ] {
            assert!(check_request(&bad).is_err(), "{bad:?}");
        }
    }
}
