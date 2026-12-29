//! What a cached value keeps alive on the heap, so the byte-bounded caches
//! charge what they hold rather than what their values encode to. Without
//! the map slot, the `Arc`, the allocator's rounding and the fixed part of
//! a decoded map, small entries took 1.2 to 7 times what they were charged
//! (`cache_cost_tests`), and the `--derive-cache-bytes` bound held well
//! more than it said.
//!
//! The figures model glibc's malloc, which the server runs on: other
//! allocators round a little differently. `cache_cost_tests` holds them
//! against the heap.

use std::collections::BTreeMap;
use std::mem::size_of;
use std::sync::Arc;

use bytes::Bytes;
use leep_core::{Changeset, FileChange, RepoPath, TreeEntry, TreeNode};

use crate::derived::{HistoryEntry, HistoryNode, NodeRef, SplitChange, StoredHistoryNode};

/// What malloc takes for `n` bytes: an 8-byte header, rounded up to 16,
/// and never less than 32.
pub(crate) const fn heap(n: usize) -> usize {
    if n == 0 {
        0
    } else {
        let c = (n + 8 + 15) & !15;
        if c < 32 {
            32
        } else {
            c
        }
    }
}

/// [`heap`] of a vector's buffer of `len` elements of `T`.
pub(crate) const fn heap_of<T>(len: usize) -> usize {
    heap(len * size_of::<T>())
}

/// The nodes of a `BTreeMap<K, V>` of `len` entries, without what keys and
/// values own. A node has room for 11 entries; maps decoded in key order
/// leave them about 8 full (measured on tree and history nodes), and the
/// internal nodes above add 12 child pointers each.
pub(crate) const fn btree_nodes<K, V>(len: usize) -> usize {
    const FILL: usize = 8;
    if len == 0 {
        return 0;
    }
    let leaf = heap(16 + 11 * (size_of::<K>() + size_of::<V>()));
    let internal = heap(16 + 11 * (size_of::<K>() + size_of::<V>()) + 12 * 8);
    let leaves = if len <= 11 { 1 } else { len.div_ceil(FILL) };
    let mut level = leaves;
    let mut internals = 0;
    while level > 1 {
        level = level.div_ceil(FILL + 1);
        internals += level;
    }
    leaves * leaf + internals * internal
}

/// A `SizedCache` entry's share of its map: the 48-byte slot (key, `Arc`,
/// charge) at the map's load, which runs from 7/16 to 7/8 as it grows, and
/// a control byte. Measured at 80 to 91 bytes over a full turn of both
/// generations (`cache_cost_tests::a_sized_cache_charges_its_slots`).
pub(crate) const SIZED_SLOT_BYTES: usize = 88;

/// An entry of a map of unstored trees' origins (tree hash to changeset id:
/// a 64-byte slot), measured with both generations full: a map of a power
/// of two entries is then half empty. Those maps are bounded by entries;
/// this only reports their size
/// (`cache_cost_tests::caches_bounded_by_entries_report_about_their_size`).
pub(crate) const ORIGIN_ENTRY_BYTES: usize = 130;

/// An entry of the map of unstored trees' depths (changeset id to depth: a
/// 40-byte slot), likewise.
pub(crate) const DEPTH_ENTRY_BYTES: usize = 74;

/// The heap a value owns beyond its own struct.
pub(crate) trait HeapSize {
    fn heap_bytes(&self) -> usize;
}

/// What a `SizedCache` charges for `value`: its `Arc` (two counts and the
/// value), what the value owns, and the map slot.
pub(crate) fn charge<V: HeapSize>(value: &V) -> usize {
    heap(16 + size_of::<V>()) + value.heap_bytes() + SIZED_SLOT_BYTES
}

fn string(s: &str) -> usize {
    heap(s.len())
}

impl HeapSize for TreeNode {
    fn heap_bytes(&self) -> usize {
        btree_nodes::<String, TreeEntry>(self.entries.len())
            + self.entries.keys().map(|k| string(k)).sum::<usize>()
    }
}

/// Not cached itself: a path log holds changesets it read ahead
/// (`path_ahead.rs`).
impl HeapSize for Changeset {
    fn heap_bytes(&self) -> usize {
        heap_of::<leep_core::ChangesetId>(self.parents.len())
            + string(&self.author)
            + string(&self.message)
            + btree_nodes::<RepoPath, FileChange>(self.changes.len())
            + self
                .changes
                .keys()
                .map(|p| string(p.as_str()))
                .sum::<usize>()
            + btree_nodes::<String, String>(self.extra.len())
            + self
                .extra
                .iter()
                .map(|(k, v)| string(k) + string(v))
                .sum::<usize>()
    }
}

impl HeapSize for HistoryNode {
    fn heap_bytes(&self) -> usize {
        btree_nodes::<String, HistoryEntry>(self.entries.len())
            + self
                .entries
                .iter()
                .map(|(k, e)| string(k) + e.heap_bytes())
                .sum::<usize>()
    }
}

impl HeapSize for HistoryEntry {
    fn heap_bytes(&self) -> usize {
        heap_of::<leep_core::ChangesetId>(self.changed().len())
    }
}

impl HeapSize for StoredHistoryNode {
    fn heap_bytes(&self) -> usize {
        match self {
            StoredHistoryNode::Flat(n) => n.heap_bytes(),
            StoredHistoryNode::Patch { over, .. } => over.heap_bytes(),
            StoredHistoryNode::Split(refs) => {
                heap_of::<crate::derived::ChunkRef>(refs.len())
                    + refs.iter().map(|r| string(&r.first)).sum::<usize>()
            }
            StoredHistoryNode::SplitPatch { refs, .. } => split_changes(refs),
        }
    }
}

fn split_changes(refs: &BTreeMap<String, Option<SplitChange>>) -> usize {
    btree_nodes::<String, Option<SplitChange>>(refs.len())
        + refs
            .iter()
            .map(|(k, c)| string(k) + c.as_ref().and_then(|c| c.next.as_deref()).map_or(0, string))
            .sum::<usize>()
}

impl HeapSize for NodeRef {
    fn heap_bytes(&self) -> usize {
        0
    }
}

/// Charged for their length: tree views and segment data keep a whole blob
/// as a store answered it, never a slice of a larger buffer (the file store
/// reads each object into its own, packs decode each into its own, the
/// blob and pack caches copy). Plus the shared header a `Bytes` made from a
/// vector allocates when it is first cloned.
impl HeapSize for Bytes {
    fn heap_bytes(&self) -> usize {
        heap(self.len()) + heap(24)
    }
}

impl<T> HeapSize for Arc<[T]> {
    fn heap_bytes(&self) -> usize {
        heap(16 + self.len() * size_of::<T>())
    }
}

impl HeapSize for Option<String> {
    fn heap_bytes(&self) -> usize {
        self.as_deref().map_or(0, string)
    }
}

impl<T> HeapSize for Vec<T> {
    fn heap_bytes(&self) -> usize {
        heap_of::<T>(self.capacity())
    }
}

impl HeapSize for u8 {
    fn heap_bytes(&self) -> usize {
        0
    }
}

impl HeapSize for crate::derived::history_pack::RawNode {
    fn heap_bytes(&self) -> usize {
        use crate::derived::history_pack::RawNode;
        match self {
            RawNode::Ready(n) => n.heap_bytes(),
            RawNode::Patch { over, .. } => {
                over.heap_bytes()
                    + over
                        .iter()
                        .map(|(s, e)| s.heap_bytes() + e.heap_bytes())
                        .sum::<usize>()
            }
            RawNode::SplitPatch { refs, .. } => {
                refs.heap_bytes() + refs.iter().map(|(s, _)| s.heap_bytes()).sum::<usize>()
            }
        }
    }
}

impl HeapSize for crate::derived::history_pack::Slot {
    fn heap_bytes(&self) -> usize {
        use crate::derived::history_pack::Slot;
        match self {
            Slot::Pos(_) => 0,
            Slot::Name(name) => heap(name.capacity()),
        }
    }
}

impl HeapSize for crate::derived::FilterRow {
    fn heap_bytes(&self) -> usize {
        heap_of::<crate::derived::Level>(self.levels.len())
            + self
                .levels
                .iter()
                .map(|l| l.fps.heap_bytes())
                .sum::<usize>()
            + heap_of::<Option<(u64, leep_core::ChangesetId)>>(self.stops.len())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::derived::history_pack::{RawNode, Slot};
    use crate::derived::NodeRef;

    #[test]
    fn a_split_patch_counts_the_names_it_owns_and_its_spare_room() {
        let base = NodeRef {
            cs: leep_core::ChangesetId(leep_core::Hash([1; 32])),
            part: 0,
            idx: 0,
        };
        let by_pos = RawNode::SplitPatch {
            base,
            refs: vec![(Slot::Pos(3), None)],
        };
        let by_name = RawNode::SplitPatch {
            base,
            refs: vec![(Slot::Name("n".repeat(100)), None)],
        };
        assert_eq!(by_name.heap_bytes(), by_pos.heap_bytes() + heap(100));
        let mut refs = Vec::with_capacity(8);
        refs.push((Slot::Pos(3), None));
        let roomy = RawNode::SplitPatch { base, refs };
        assert_eq!(roomy.heap_bytes(), heap_of::<(Slot, Option<NodeRef>)>(8));
    }
}
