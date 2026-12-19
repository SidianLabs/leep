//! What a squash holds (ADR 0129).
//!
//! `leep land --squash` makes S, one changeset with the tree of a review
//! ref's tip T on the trunk's P. History then says nothing of T, so a
//! branch stacked on T merges against P and its edits seem to collide with
//! their own squash. The server records, beside S, which changesets S
//! holds, so merge bases can count them as shared.

use serde::{Deserialize, Serialize};

use crate::{ChangesetId, Result};

/// Derived-data kind holding one [`SquashOf`] per squash id. Written only
/// in the store write that first stores the squash, never later and never
/// replaced.
pub const SQUASH_OF_KIND: &str = "squash-of-v1";

/// Most ids one row may list. A claim that would list more is refused
/// rather than shortened: a short list brings P back as the base without
/// a word.
pub const MAX_SQUASH_HOLDS: usize = 1000;

/// The changesets a squash holds. Persisted with postcard (field order is
/// part of the format, see FORMATS.md).
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct SquashOf {
    /// The tip T whose tree the squash has.
    pub tip: ChangesetId,
    /// T and its ancestors that the squash's parent lacks, newest first,
    /// then the ids in the rows of any squashes among them.
    pub holds: Vec<ChangesetId>,
}

impl SquashOf {
    pub fn encode(&self) -> Vec<u8> {
        postcard::to_stdvec(self).expect("squash-of encoding cannot fail")
    }

    pub fn decode(bytes: &[u8]) -> Result<Self> {
        Ok(postcard::from_bytes(bytes)?)
    }
}

/// Derived-data kind keyed by a changeset that squashes hold, holding a
/// [`SquashHeld`]: the squashes whose `squash-of-v1` row names it, so a
/// merge finds them from the short side (ADR 0129, "The reverse row").
/// Written before the squash is stored, so a stored squash always has its
/// entries; an entry naming a squash that is not stored, or whose row does
/// not name the key, is stale and read as absent.
pub const SQUASH_HELD_KIND: &str = "squash-held-v1";

/// Derived-data kind of the one row ([`squash_held_complete_key`]) saying
/// that every `squash-of-v1` row stored before this kind has its entries.
/// Until it is there merges read no `squash-held-v1` row, so a store half
/// way through the backfill answers as before it.
pub const SQUASH_HELD_COMPLETE_KIND: &str = "squash-held-complete-v1";

/// Key of the [`SQUASH_HELD_COMPLETE_KIND`] row.
pub fn squash_held_complete_key() -> crate::Hash {
    crate::Hash::of_object("squash-held", b"complete")
}

/// The squashes that hold one changeset, sorted by id without repeats.
/// Persisted with postcard (field order is part of the format, see
/// FORMATS.md).
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct SquashHeld {
    pub squashes: Vec<ChangesetId>,
}

impl SquashHeld {
    pub fn encode(&self) -> Vec<u8> {
        postcard::to_stdvec(self).expect("squash-held encoding cannot fail")
    }

    pub fn decode(bytes: &[u8]) -> Result<Self> {
        Ok(postcard::from_bytes(bytes)?)
    }

    /// This list with `squash` added in order, or `None` if it is there.
    pub fn with(&self, squash: ChangesetId) -> Option<SquashHeld> {
        match self.squashes.binary_search(&squash) {
            Ok(_) => None,
            Err(at) => {
                let mut squashes = self.squashes.clone();
                squashes.insert(at, squash);
                Some(SquashHeld { squashes })
            }
        }
    }

    /// Whether the list is sorted by id without repeats, as written.
    pub fn is_ordered(&self) -> bool {
        self.squashes.windows(2).all(|w| w[0] < w[1])
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::Hash;

    /// The bytes are the format: a change here orphans every stored row.
    #[test]
    fn squash_held_encoding_is_fixed() {
        let a = ChangesetId(Hash([1; 32]));
        let b = ChangesetId(Hash([2; 32]));
        let row = SquashHeld::default().with(b).unwrap().with(a).unwrap();
        assert_eq!(row.squashes, vec![a, b]);
        assert!(row.with(a).is_none());
        assert!(row.is_ordered());
        let bytes = row.encode();
        let mut want = vec![2u8];
        want.extend([1u8; 32]);
        want.extend([2u8; 32]);
        assert_eq!(bytes, want);
        assert_eq!(SquashHeld::decode(&bytes).unwrap(), row);
        assert!(SquashHeld::decode(&bytes[..40]).is_err());
        assert_eq!(
            squash_held_complete_key(),
            Hash::of_object("squash-held", b"complete")
        );
    }

    /// The bytes are the format: a change here orphans every stored row.
    #[test]
    fn encoding_is_fixed() {
        let a = ChangesetId(Hash([1; 32]));
        let b = ChangesetId(Hash([2; 32]));
        let row = SquashOf {
            tip: a,
            holds: vec![a, b],
        };
        let bytes = row.encode();
        let mut want = vec![1u8; 32];
        want.push(2);
        want.extend([1u8; 32]);
        want.extend([2u8; 32]);
        assert_eq!(bytes, want);
        assert_eq!(SquashOf::decode(&bytes).unwrap(), row);
        assert!(SquashOf::decode(&bytes[..40]).is_err());
    }
}
