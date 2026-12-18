//! The index from a changeset to its reviewers (ADR 0128): the stored types
//! and keys that the writer, the readers, `verify` and `index-reviews` agree
//! on. The verdicts stay in [`REVIEW_KIND`](crate::review::REVIEW_KIND).

use serde::{Deserialize, Serialize};

use crate::agent::MAX_DEPTH;
use crate::review::Review;
use crate::{ChangesetId, Error, Hash, Result};

/// Derived-data kind holding one [`ReviewRef`] per (changeset, reviewer),
/// keyed by [`index_key`], so the rows of a changeset are neighbours.
pub const REVIEW_INDEX_KIND: &str = "review-by-changeset-v1";

/// Derived-data kind of the one row ([`complete_key`], [`Complete`]) that
/// says every stored review has its index row.
pub const REVIEW_INDEX_COMPLETE_KIND: &str = "review-by-changeset-complete-v1";

/// Most reviews without a stored changeset that [`Complete`] lists. Each
/// costs every decision a hash per changeset it reads.
pub const MAX_ORPHANS: usize = 64;

/// Half of a key: how much of the changeset id, and of the review's key, an
/// index key holds.
const HALF: usize = 16;

/// With which token a verdict was posted. Externally tagged, as postcard
/// needs; append new variants last.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum Posted {
    /// The row does not say: the fill wrote it from a stored review.
    Unknown,
    /// A tokens-file entry, for itself or on another reviewer's behalf.
    Listed,
    /// A signed token (ADR 0117): a login's, with no ancestors, or a
    /// delegated identity's (ADR 0119).
    Signed {
        jti: String,
        /// Unix seconds.
        expires: i64,
        /// The ids of the tokens above it, root first.
        ancestors: Vec<String>,
    },
}

/// One review that exists. Persisted with postcard (field order is part of
/// the format, see FORMATS.md).
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct ReviewRef {
    /// In full: two ids may share the half that the key holds.
    pub changeset: ChangesetId,
    pub reviewer: String,
    /// [`review_hash`] of the stored review `posted` is about. If the stored
    /// review has another one, `posted` says nothing about it.
    pub review: Hash,
    pub posted: Posted,
}

impl ReviewRef {
    /// The row to store with `review` of `changeset`.
    pub fn new(changeset: ChangesetId, review: &Review, posted: Posted) -> Self {
        ReviewRef {
            changeset,
            reviewer: review.reviewer.clone(),
            review: review_hash(&review.encode()),
            posted,
        }
    }

    /// The key it is stored under.
    pub fn key(&self) -> Hash {
        index_key(
            self.changeset,
            &crate::review::review_key(self.changeset, &self.reviewer),
        )
    }

    pub fn encode(&self) -> Vec<u8> {
        postcard::to_stdvec(self).expect("review index encoding cannot fail")
    }

    /// More ancestors than identities nest deep are no row a server wrote.
    pub fn decode(bytes: &[u8]) -> Result<Self> {
        let row: Self = postcard::from_bytes(bytes)?;
        match &row.posted {
            Posted::Signed { ancestors, .. } if ancestors.len() > MAX_DEPTH => {
                Err(Error::Invalid(format!(
                    "names {} ancestors; the most is {MAX_DEPTH}",
                    ancestors.len()
                )))
            }
            _ => Ok(row),
        }
    }
}

/// The hash that ties a [`ReviewRef`] to the [`Review`] stored as `value`.
pub fn review_hash(value: &[u8]) -> Hash {
    Hash::of_object("review-row", value)
}

/// The index key of the review stored under `review_key`: half of the
/// changeset's id, then half of that key, which hashes the whole id with the
/// reviewer's name.
pub fn index_key(changeset: ChangesetId, review_key: &Hash) -> Hash {
    let mut key = [0; 32];
    key[..HALF].copy_from_slice(&changeset.0.as_bytes()[..HALF]);
    key[HALF..].copy_from_slice(&review_key.as_bytes()[..HALF]);
    Hash(key)
}

/// Whether `key` is in the range of `changeset`'s rows.
pub fn in_range(changeset: ChangesetId, key: &Hash) -> bool {
    key.as_bytes()[..HALF] == changeset.0.as_bytes()[..HALF]
}

/// The last key before `changeset`'s range, to list from; `None` when the
/// range is the first.
pub fn before_range(changeset: ChangesetId) -> Option<Hash> {
    let mut half = [0; HALF];
    half.copy_from_slice(&changeset.0.as_bytes()[..HALF]);
    let before = u128::from_be_bytes(half).checked_sub(1)?;
    let mut key = [0xff; 32];
    key[..HALF].copy_from_slice(&before.to_be_bytes());
    Some(Hash(key))
}

/// A stored review whose changeset is not stored, so that the fill cannot
/// give it an index row.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Orphan {
    /// Its [`review_key`](crate::review::review_key).
    pub review_key: Hash,
    pub reviewer: String,
}

/// The marker's value. Persisted with postcard (field order is part of the
/// format, see FORMATS.md).
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Complete {
    /// The reviews without an index row, [`MAX_ORPHANS`] at most.
    pub orphans: Vec<Orphan>,
}

impl Complete {
    pub fn encode(&self) -> Vec<u8> {
        postcard::to_stdvec(self).expect("review index marker encoding cannot fail")
    }

    pub fn decode(bytes: &[u8]) -> Result<Self> {
        let row: Self = postcard::from_bytes(bytes)?;
        if row.orphans.len() > MAX_ORPHANS {
            return Err(Error::Invalid(format!(
                "lists {} reviews; the most is {MAX_ORPHANS}",
                row.orphans.len()
            )));
        }
        Ok(row)
    }

    /// The listed reviewers with a stored review of `changeset`.
    pub fn reviewers_of(&self, changeset: ChangesetId) -> impl Iterator<Item = &str> {
        self.orphans
            .iter()
            .filter(move |o| crate::review::review_key(changeset, &o.reviewer) == o.review_key)
            .map(|o| o.reviewer.as_str())
    }
}

/// The key of the marker row.
pub fn complete_key() -> Hash {
    Hash::of_object("review-index", b"complete")
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::review::{review_key, Verdict};

    fn id(byte: u8) -> ChangesetId {
        ChangesetId(Hash([byte; 32]))
    }

    fn signed(ancestors: usize) -> Posted {
        Posted::Signed {
            jti: "xy".into(),
            expires: 7,
            ancestors: vec!["p".into(); ancestors],
        }
    }

    #[test]
    fn stored_encodings_are_stable() {
        let mut row = ReviewRef {
            changeset: id(1),
            reviewer: "a/b".into(),
            review: Hash([2; 32]),
            posted: Posted::Unknown,
        };
        let head = [&[1; 32][..], b"\x03a/b", &[2; 32]].concat();
        for (posted, tail) in [
            (Posted::Unknown, &b"\x00"[..]),
            (Posted::Listed, b"\x01"),
            (signed(1), b"\x02\x02xy\x0e\x01\x01p"),
        ] {
            row.posted = posted;
            assert_eq!(row.encode(), [&head, tail].concat());
            assert_eq!(ReviewRef::decode(&row.encode()).unwrap(), row);
        }
        row.posted = signed(MAX_DEPTH + 1);
        assert!(ReviewRef::decode(&row.encode()).is_err());

        let orphan = Orphan {
            review_key: Hash([3; 32]),
            reviewer: "c".into(),
        };
        let marker = |n| Complete {
            orphans: vec![orphan.clone(); n],
        };
        assert_eq!(marker(0).encode(), [0]);
        assert_eq!(marker(1).encode(), [&[1][..], &[3; 32], b"\x01c"].concat());
        for (n, ok) in [(0, true), (MAX_ORPHANS, true), (MAX_ORPHANS + 1, false)] {
            let read = Complete::decode(&marker(n).encode());
            assert_eq!(read.ok(), ok.then(|| marker(n)), "{n}");
        }
    }

    /// Every key of a changeset is in its range and sorts after the key to
    /// list from, at both ends of the key space too.
    #[test]
    fn a_changesets_keys_are_one_range() {
        for byte in [0, 1, 0x7f, 0x80, 0xff] {
            let cs = id(byte);
            let before = before_range(cs);
            assert_eq!(before.is_none(), byte == 0);
            for second in [0, 0xff] {
                let key = index_key(cs, &Hash([second; 32]));
                assert!(in_range(cs, &key));
                assert!(before.is_none_or(|b| b < key && !in_range(cs, &b)));
            }
        }
        assert_eq!(
            before_range(id(1)).unwrap().as_bytes()[15..17],
            [0, 0xff],
            "the half before, then the last of it"
        );
    }

    /// Two ids with the same first half have different keys for one
    /// reviewer, so neither row replaces the other.
    #[test]
    fn ids_that_share_a_range_keep_their_rows_apart() {
        let mut other = [1; 32];
        other[31] = 2;
        let other = ChangesetId(Hash(other));
        let key = |cs| index_key(cs, &review_key(cs, "a"));
        assert!(in_range(id(1), &key(other)));
        assert_ne!(key(id(1)), key(other));
    }

    #[test]
    fn the_marker_names_reviewers_of_the_changesets_it_covers() {
        let marker = Complete {
            orphans: ["a", "b"]
                .map(|r| Orphan {
                    review_key: review_key(id(1), r),
                    reviewer: r.into(),
                })
                .to_vec(),
        };
        assert_eq!(marker.reviewers_of(id(1)).collect::<Vec<_>>(), ["a", "b"]);
        assert_eq!(marker.reviewers_of(id(2)).count(), 0);
    }

    #[test]
    fn a_row_is_tied_to_the_review_it_was_written_with() {
        let mut review = Review {
            reviewer: "a".into(),
            verdict: Verdict::Approve,
            comment: String::new(),
            timestamp: 7,
        };
        let row = ReviewRef::new(id(1), &review, Posted::Listed);
        assert_eq!(row.key(), index_key(id(1), &review_key(id(1), "a")));
        assert_eq!(row.review, review_hash(&review.encode()));
        review.verdict = Verdict::Reject;
        assert_ne!(row.review, review_hash(&review.encode()));
    }

    /// postcard reads a value from the front and leaves what follows, so a
    /// row with bytes after it reads as the row. Nothing turns on that: the
    /// key and `review` tie it to its review all the same.
    #[test]
    fn bytes_after_a_row_are_left_unread() {
        let review = Review {
            reviewer: "a".into(),
            verdict: Verdict::Approve,
            comment: String::new(),
            timestamp: 7,
        };
        let row = ReviewRef::new(id(1), &review, Posted::Listed);
        let mut bytes = row.encode();
        bytes.extend_from_slice(b"\x00\x01");
        assert_eq!(ReviewRef::decode(&bytes).unwrap(), row);
    }
}
