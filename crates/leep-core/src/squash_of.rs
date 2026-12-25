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

/// Whether `meta` is a new store: no changesets, no refs and no ref log
/// entries. A server starting on one sets [`SQUASH_HELD_COMPLETE_KIND`]
/// itself (ADR 0129, amendment of 2026-12-25, "A new store"), since every squash it will
/// hold is stored by a server that writes the entries. Derived rows do not
/// count: the marker itself, or a server's start, leaves some.
pub async fn is_new_store(meta: &dyn crate::MetaStore) -> Result<bool> {
    Ok(meta.list_changesets(None, 1).await?.is_empty()
        && meta.list_refs().await?.is_empty()
        && meta.ref_log(None, None, 1).await?.is_empty())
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

/// Derived-data kind holding one [`SquashLooks`] per squash id, written
/// in the same store write as its `squash-of-v1` row (ADR 0138). Only
/// `leep-server index-squash-holds` writes it later: for a squash without
/// one, in place of one that does not decode, and it deletes one whose
/// squash is gone. It lets a land compare what a squash holds after those
/// changesets were swept.
pub const SQUASH_LOOKS_KIND: &str = "squash-looks-v1";

/// The [`changeset_look`] of each changeset a squash's [`SquashOf`] row
/// holds, in the row's order. Persisted with postcard (field order is part
/// of the format, see FORMATS.md); each look is 8 bytes as written.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct SquashLooks {
    pub looks: Vec<[u8; 8]>,
}

impl SquashLooks {
    pub fn encode(&self) -> Vec<u8> {
        postcard::to_stdvec(self).expect("squash-looks encoding cannot fail")
    }

    pub fn decode(bytes: &[u8]) -> Result<Self> {
        Ok(postcard::from_bytes(bytes)?)
    }

    /// The looks paired with `row`'s holds, or `None` when the counts
    /// differ: such a row is damaged.
    pub fn of<'a>(
        &'a self,
        row: &'a SquashOf,
    ) -> Option<impl Iterator<Item = (ChangesetId, u64)> + 'a> {
        (self.looks.len() == row.holds.len()).then(|| {
            row.holds
                .iter()
                .copied()
                .zip(self.looks.iter().map(|l| u64::from_le_bytes(*l)))
        })
    }
}

/// A changeset's author, timestamp and message, hashed: every server copy
/// keeps its original's three, so equal looks mark a possible copy. A
/// blake3 hash of their postcard encoding, cut to 8 bytes, so it is the
/// same on every build and may be stored. Two that differ but collide
/// count as alike, which a land treats as the safe side.
pub fn changeset_look(author: &str, timestamp: i64, message: &str) -> u64 {
    let bytes =
        postcard::to_stdvec(&(author, timestamp, message)).expect("look encoding cannot fail");
    let h = crate::Hash::of_object("changeset-look", &bytes);
    let mut first = [0u8; 8];
    first.copy_from_slice(&h.0[..8]);
    u64::from_le_bytes(first)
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

    /// The bytes and the hash are the format: a change here orphans every
    /// stored row.
    #[test]
    fn looks_are_fixed() {
        let row = SquashLooks {
            looks: vec![[1; 8], [2; 8]],
        };
        let bytes = row.encode();
        let mut want = vec![2u8];
        want.extend([1u8; 8]);
        want.extend([2u8; 8]);
        assert_eq!(bytes, want);
        assert_eq!(SquashLooks::decode(&bytes).unwrap(), row);
        assert!(SquashLooks::decode(&bytes[..12]).is_err());
        assert_eq!(changeset_look("a", 1, "m"), 18_193_449_295_993_426_263);
        let of = SquashOf {
            tip: ChangesetId(Hash([1; 32])),
            holds: vec![ChangesetId(Hash([1; 32]))],
        };
        assert!(row.of(&of).is_none());
    }
}
