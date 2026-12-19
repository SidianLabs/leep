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

#[cfg(test)]
mod tests {
    use super::*;
    use crate::Hash;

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
