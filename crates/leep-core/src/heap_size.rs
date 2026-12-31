//! What collections take on the heap under glibc's malloc, which the server
//! runs on, so that caches bounded by bytes count what they hold: the
//! spare room of a hash map and the nodes of a B-tree as well as their
//! entries. Other allocators round a little differently. The figures are
//! held against malloc's own count by `leep-derive`'s `cache_cost_tests`
//! and `leep-server`'s frame cache tests.

use std::mem::size_of;

/// What malloc takes for `n` bytes: an 8-byte header, rounded up to 16,
/// and never less than 32.
pub const fn heap(n: usize) -> usize {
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
pub const fn heap_of<T>(len: usize) -> usize {
    heap(len * size_of::<T>())
}

/// The nodes of a `BTreeMap<K, V>` of `len` entries, without what keys and
/// values own. A node has room for 11 entries; maps decoded in key order
/// leave them about 8 full (measured on tree and history nodes), and the
/// internal nodes above add 12 child pointers each.
pub const fn btree_nodes<K, V>(len: usize) -> usize {
    btree_nodes_filled::<K, V>(len, 8)
}

/// [`btree_nodes`] with leaves `fill` full on average. A map that only
/// ever appends at its end splits each full leaf into one of 5 or 6 entries
/// that is never filled again; removals merge a leaf with a neighbour only
/// below 5, so such a map runs at 5 to 6.
pub const fn btree_nodes_filled<K, V>(len: usize, fill: usize) -> usize {
    if len == 0 {
        return 0;
    }
    let leaf = heap(16 + 11 * (size_of::<K>() + size_of::<V>()));
    let internal = heap(16 + 11 * (size_of::<K>() + size_of::<V>()) + 12 * 8);
    let leaves = if len <= 11 { 1 } else { len.div_ceil(fill) };
    let mut level = leaves;
    let mut internals = 0;
    while level > 1 {
        level = level.div_ceil(fill + 1);
        internals += level;
    }
    leaves * leaf + internals * internal
}

/// The buckets of a `HashMap` or `HashSet` whose `capacity()` is
/// `capacity`: a power of two, of which at most 7/8 are used once there
/// are 8 or more (`hashbrown`'s `bucket_mask_to_capacity`).
pub const fn hash_buckets(capacity: usize) -> usize {
    if capacity == 0 {
        0
    } else if capacity < 8 {
        (capacity + 1).next_power_of_two()
    } else {
        (capacity / 7 * 8).next_power_of_two()
    }
}

/// The capacity a hash table with room for `capacity` entries has after it
/// grows to take one more: twice the buckets, or 4 when it had none.
pub const fn hash_grown_capacity(capacity: usize) -> usize {
    let b = hash_buckets(capacity);
    let b = if b == 0 { 4 } else { 2 * b };
    if b < 8 {
        b - 1
    } else {
        b / 8 * 7
    }
}

/// The room a hash table needs to take one more entry: `room` (the largest
/// `capacity()` it has reported) unless it is full and too full to make
/// room by clearing deleted slots in place, which `hashbrown` does while
/// the entries fill at most half of it.
pub const fn hash_room_for_one_more(len: usize, capacity: usize, room: usize) -> usize {
    if len < capacity || len < room / 2 {
        room
    } else {
        hash_grown_capacity(room)
    }
}

/// What a hash table of `T` slots (`(K, V)` for a map, `K` for a set) with
/// room for `capacity` entries allocates: a slot and a control byte per
/// bucket, and a group of 16 control bytes more. A table never shrinks on
/// removal, but removals can lower what `capacity()` reports (a removed
/// slot may stay marked deleted), so pass the largest `capacity()` the
/// table has reported: right after it grows, that is all of its room.
pub const fn hash_table<T>(capacity: usize) -> usize {
    let buckets = hash_buckets(capacity);
    if buckets == 0 {
        0
    } else {
        heap(buckets * size_of::<T>() + buckets + 16)
    }
}

/// What a decoded changeset owns on the heap beyond its own struct.
pub fn changeset_owned(cs: &crate::Changeset) -> usize {
    let string = |s: &str| heap(s.len());
    heap_of::<crate::ChangesetId>(cs.parents.len())
        + string(&cs.author)
        + string(&cs.message)
        + btree_nodes::<crate::RepoPath, crate::FileChange>(cs.changes.len())
        + cs.changes.keys().map(|p| string(p.as_str())).sum::<usize>()
        + btree_nodes::<String, String>(cs.extra.len())
        + cs.extra
            .iter()
            .map(|(k, v)| string(k) + string(v))
            .sum::<usize>()
}

/// What a changeset keeps alive while a walk holds it behind an `Arc`: the
/// size [`MetaStore::get_changesets_within`](crate::store::MetaStore::get_changesets_within)
/// counts against its budget.
pub fn changeset_held(cs: &crate::Changeset) -> usize {
    heap(16 + size_of::<crate::Changeset>()) + changeset_owned(cs)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::{HashMap, HashSet};

    /// The bucket counts follow the standard library's maps as they grow.
    #[test]
    fn buckets_and_growth_follow_the_maps() {
        let mut m: HashMap<u64, u64> = HashMap::new();
        assert_eq!(hash_buckets(m.capacity()), 0);
        let mut last = m.capacity();
        for i in 0..100_000u64 {
            if m.len() == m.capacity() {
                let grown = hash_grown_capacity(m.capacity());
                m.insert(i, i);
                assert_eq!(m.capacity(), grown, "after {i}");
            } else {
                m.insert(i, i);
            }
            if m.capacity() != last {
                let b = hash_buckets(m.capacity());
                assert!(b.is_power_of_two(), "{b}");
                assert!(m.capacity() <= b && m.capacity() >= b / 2, "{b}");
                last = m.capacity();
            }
        }
        // Removing keeps the table, but what `capacity()` reports can drop:
        // hence the largest one seen.
        let cap = m.capacity();
        m.retain(|k, _| *k < 10);
        assert!(m.capacity() < cap, "{} of {cap}", m.capacity());
        // A window of 1,790 keys sliding over many: a full table grows
        // while they fill more than half of it (up to room for 3,584), and
        // after that clears its deleted slots in place.
        let mut m: HashMap<u64, u64> = HashMap::new();
        let (mut room, mut grown, mut in_place) = (0, 0, 0);
        for i in 0..200_000u64 {
            if i >= 1790 {
                m.remove(&(i - 1790));
            }
            let full = m.len() == m.capacity();
            let want = hash_room_for_one_more(m.len(), m.capacity(), room);
            m.insert(i, i);
            if full {
                assert_eq!(m.capacity(), want, "at {i}");
                match want > room {
                    true => grown += 1,
                    false => in_place += 1,
                }
            }
            room = room.max(m.capacity());
        }
        assert!(grown > 0 && in_place > 0, "{grown} {in_place}");
        assert_eq!(room, 3584);
        let s: HashSet<u32> = (0..1000).collect();
        assert_eq!(hash_buckets(s.capacity()), 2048);
        assert_eq!(hash_table::<u32>(s.capacity()), heap(2048 * 4 + 2048 + 16));
    }
}
