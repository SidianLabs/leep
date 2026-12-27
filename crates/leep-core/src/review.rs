//! Review verdicts (ADR 0011).
//!
//! Like signatures, a review is an attestation stored beside the changeset it
//! is about, keyed by its id, so `Changeset` is untouched. This module holds
//! what server and client must agree on: the stored type, the derived-data
//! kind and the texts they match on.

use serde::{Deserialize, Serialize};

use crate::{ChangesetId, Error, Hash, Result};

/// Derived-data kind holding one stored [`Review`] per (changeset, reviewer).
pub const REVIEW_KIND: &str = "review-v1";

/// The key of `reviewer`'s review of `id` in [`REVIEW_KIND`].
pub fn review_key(id: ChangesetId, reviewer: &str) -> Hash {
    let mut bytes = Vec::with_capacity(32 + reviewer.len());
    bytes.extend_from_slice(id.0.as_bytes());
    bytes.extend_from_slice(reviewer.as_bytes());
    Hash::of_object("review", &bytes)
}

/// Name of the owners file in any directory of the tree.
pub const OWNERS_FILE: &str = "OWNERS";

/// Error text shared by the server's policy and the CLI's hint.
pub const NEEDS_REVIEW_MARKER: &str = "needs review";

/// In a [`NEEDS_REVIEW_MARKER`] refusal, the words for a path that waits
/// for an approval rather than one rejected: only such a refusal may wait
/// behind a land check's conflicts (ADR 0060, amendment of 2026-12-27).
pub const AWAITS_APPROVAL_TEXT: &str = "needs approval from";

/// Longest accepted review comment, in bytes.
pub const MAX_COMMENT_BYTES: usize = 64 * 1024;

/// A reviewer's decision. Externally tagged (unit variants), never
/// `#[serde(tag)]`, because postcard stores it.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Verdict {
    Approve,
    Reject,
    /// Takes back the reviewer's earlier verdict (derived rows have no
    /// delete). The policy counts it as no review. Appended last so stored
    /// rows keep decoding (ADR 0063).
    Withdrawn,
}

impl Verdict {
    pub fn as_str(self) -> &'static str {
        match self {
            Verdict::Approve => "approve",
            Verdict::Reject => "reject",
            Verdict::Withdrawn => "withdrawn",
        }
    }
}

/// Derived-data kind holding one [`ReviewSource`] per (changeset, reviewer),
/// keyed as [`REVIEW_KIND`] is, written when a review is posted on behalf of
/// someone else (ADR 0063).
pub const REVIEW_SOURCE_KIND: &str = "review-source-v1";

/// Longest accepted `source` string, in bytes.
pub const MAX_SOURCE_BYTES: usize = 1024;

/// Where a review posted for a named reviewer came from. Persisted with
/// postcard (field order is part of the format, see FORMATS.md).
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct ReviewSource {
    /// Token name that posted the review.
    pub via: String,
    /// Free-form origin such as `github:o/r#12/reviews/34`.
    pub source: String,
    /// Unix seconds when the server stored it.
    pub timestamp: i64,
}

impl ReviewSource {
    pub fn encode(&self) -> Vec<u8> {
        postcard::to_stdvec(self).expect("review source encoding cannot fail")
    }

    pub fn decode(bytes: &[u8]) -> Result<Self> {
        Ok(postcard::from_bytes(bytes)?)
    }
}

/// Derived-data kind naming each delegated identity (ADR 0119) that has
/// posted a review on this repository, one row per name keyed by
/// [`delegated_reviewer_key`]. Signed identities are stored by no server,
/// so this is how the review service finds whose verdicts to read.
pub const DELEGATED_REVIEWER_KIND: &str = "delegated-reviewer-v1";

/// A delegated identity that posted a review with a token holding the
/// `review` grant: the newest such token's expiry and id. Persisted with
/// postcard (field order is part of the format, see FORMATS.md).
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct DelegatedReviewer {
    /// The full name, `root/.../self`.
    pub name: String,
    /// When the token it reviewed with expires, unix seconds.
    pub expires: i64,
    /// That token's `jti`, so revoking it by id ends its verdicts too.
    pub jti: String,
}

impl DelegatedReviewer {
    pub fn encode(&self) -> Vec<u8> {
        postcard::to_stdvec(self).expect("delegated reviewer encoding cannot fail")
    }

    pub fn decode(bytes: &[u8]) -> Result<Self> {
        Ok(postcard::from_bytes(bytes)?)
    }
}

/// Derived-data kind holding the tokens a delegated reviewer's token
/// descends from, so that revoking one of them by id reaches the verdicts held under it.
/// Keyed by the reviewing token's id ([`delegated_ancestors_key`]) and never
/// changed: a row is true of its token whatever becomes of the
/// [`DelegatedReviewer`] row naming it.
pub const DELEGATED_ANCESTORS_KIND: &str = "delegated-reviewer-ancestors-v1";

/// The signed tokens above a reviewing token. Persisted with postcard
/// (field order is part of the format, see FORMATS.md).
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct DelegatedAncestors {
    /// The reviewing token's `jti`.
    pub jti: String,
    /// When that token expires, unix seconds. Its verdicts stop counting
    /// then, so the row can go.
    pub expires: i64,
    /// The `jti`s above it, root first; never empty.
    pub ancestors: Vec<String>,
}

impl DelegatedAncestors {
    pub fn encode(&self) -> Vec<u8> {
        postcard::to_stdvec(self).expect("delegated ancestors encoding cannot fail")
    }

    /// More ids than identities nest deep are no row a server wrote.
    pub fn decode(bytes: &[u8]) -> Result<Self> {
        let row: Self = postcard::from_bytes(bytes)?;
        if row.ancestors.len() > crate::agent::MAX_DEPTH {
            return Err(Error::Invalid(format!(
                "names {} ancestors; the most is {}",
                row.ancestors.len(),
                crate::agent::MAX_DEPTH
            )));
        }
        Ok(row)
    }
}

/// The [`DELEGATED_ANCESTORS_KIND`] key of the token `jti`.
pub fn delegated_ancestors_key(jti: &str) -> crate::Hash {
    crate::Hash::of_object("delegated-reviewer-ancestors", jti.as_bytes())
}

/// The [`DELEGATED_REVIEWER_KIND`] key of `name`.
pub fn delegated_reviewer_key(name: &str) -> crate::Hash {
    crate::Hash::of_object("delegated-reviewer", name.as_bytes())
}

/// Reject a `source` too long to be a short origin string.
pub fn check_source(source: &str) -> Result<()> {
    if source.len() > MAX_SOURCE_BYTES {
        return Err(Error::Invalid(format!(
            "review source is {} bytes; the limit is {MAX_SOURCE_BYTES}",
            source.len()
        )));
    }
    Ok(())
}

/// One stored review. Persisted with postcard (field order is part of the
/// format, see FORMATS.md).
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Review {
    /// Token name of the authenticated reviewer, never taken from a request body.
    pub reviewer: String,
    pub verdict: Verdict,
    pub comment: String,
    /// Unix seconds when the server stored it.
    pub timestamp: i64,
}

impl Review {
    pub fn encode(&self) -> Vec<u8> {
        postcard::to_stdvec(self).expect("review encoding cannot fail")
    }

    pub fn decode(bytes: &[u8]) -> Result<Self> {
        Ok(postcard::from_bytes(bytes)?)
    }
}

/// Reject comments too large to be a comment.
pub fn check_comment(comment: &str) -> Result<()> {
    if comment.len() > MAX_COMMENT_BYTES {
        return Err(Error::Invalid(format!(
            "review comment is {} bytes; the limit is {MAX_COMMENT_BYTES}",
            comment.len()
        )));
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn stored_encoding_round_trips_and_is_stable() {
        let r = Review {
            reviewer: "alice".into(),
            verdict: Verdict::Reject,
            comment: "no".into(),
            timestamp: 7,
        };
        let bytes = r.encode();
        // len-prefixed name (1 + 5), variant index 1, len-prefixed comment
        // (1 + 2), zigzag varint timestamp (1).
        assert_eq!(
            bytes,
            [5, b'a', b'l', b'i', b'c', b'e', 1, 2, b'n', b'o', 14]
        );
        assert_eq!(Review::decode(&bytes).unwrap(), r);
        assert!(Review::decode(&bytes[..bytes.len() - 1]).is_err());
    }

    #[test]
    fn rows_written_before_withdrawn_existed_still_decode() {
        // Bytes the encoder produced when Verdict had two variants.
        let approve = [5, b'a', b'l', b'i', b'c', b'e', 0, 0, 14];
        let reject = [5, b'a', b'l', b'i', b'c', b'e', 1, 0, 14];
        assert_eq!(Review::decode(&approve).unwrap().verdict, Verdict::Approve);
        assert_eq!(Review::decode(&reject).unwrap().verdict, Verdict::Reject);
        let w = Review {
            reviewer: "alice".into(),
            verdict: Verdict::Withdrawn,
            comment: String::new(),
            timestamp: 7,
        };
        assert_eq!(w.encode()[6], 2);
        assert_eq!(Review::decode(&w.encode()).unwrap(), w);
    }

    #[test]
    fn delegated_row_encodings_are_stable() {
        let r = DelegatedReviewer {
            name: "a/b".into(),
            expires: 7,
            jti: "xy".into(),
        };
        // Length-prefixed strings; the expiry is a zigzag varint.
        assert_eq!(r.encode(), b"\x03a/b\x0e\x02xy");
        assert_eq!(DelegatedReviewer::decode(&r.encode()).unwrap(), r);
        let a = DelegatedAncestors {
            jti: "xy".into(),
            expires: 7,
            ancestors: vec!["p".into(), "q".into()],
        };
        assert_eq!(a.encode(), b"\x02xy\x0e\x02\x01p\x01q");
        assert_eq!(DelegatedAncestors::decode(&a.encode()).unwrap(), a);
        assert_eq!(
            delegated_ancestors_key("xy"),
            crate::Hash::of_object("delegated-reviewer-ancestors", b"xy")
        );
    }

    #[test]
    fn review_source_encoding_is_stable() {
        let s = ReviewSource {
            via: "m".into(),
            source: "gh".into(),
            timestamp: 7,
        };
        let bytes = s.encode();
        assert_eq!(bytes, [1, b'm', 2, b'g', b'h', 14]);
        assert_eq!(ReviewSource::decode(&bytes).unwrap(), s);
        assert!(check_source(&"x".repeat(MAX_SOURCE_BYTES + 1)).is_err());
    }

    #[test]
    fn verdict_json_is_snake_case() {
        assert_eq!(
            serde_json::from_str::<Verdict>("\"withdrawn\"").unwrap(),
            Verdict::Withdrawn
        );
        assert_eq!(
            serde_json::to_string(&Verdict::Approve).unwrap(),
            "\"approve\""
        );
        assert_eq!(
            serde_json::from_str::<Verdict>("\"reject\"").unwrap(),
            Verdict::Reject
        );
        assert!(serde_json::from_str::<Verdict>("\"maybe\"").is_err());
    }

    #[test]
    fn oversized_comments_are_refused() {
        assert!(check_comment(&"x".repeat(MAX_COMMENT_BYTES)).is_ok());
        assert!(check_comment(&"x".repeat(MAX_COMMENT_BYTES + 1)).is_err());
    }
}
