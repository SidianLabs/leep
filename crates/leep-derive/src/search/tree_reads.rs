//! Reads of many tree nodes at once that hold a bounded part of them, for
//! walks over every version of a directory in a window (retention's, the
//! live walk's, filter expiry's). How wide a node is is known only once it
//! is read and decoded, so nodes are asked for a few at a time.

use std::sync::Arc;

use leep_core::{Hash, TreeNode};

/// Most tree nodes one batch holds.
pub(crate) const BATCH: usize = 1024;
/// Entries (files and subdirectories) past which a batch takes no more
/// nodes: decoded, an entry takes up to some 150 bytes, so 1,024 versions
/// of a directory of thousands would be most of a gigabyte.
pub(crate) const BATCH_ENTRIES: usize = 1 << 18;
/// Bytes of nodes as read, decompressed from their packs, where the store
/// knows them before the read ([`TreeReads::growing`]), past which a batch
/// takes no more: an entry takes at least 35 of them (its name's length
/// and at least one byte of it, its kind, a 32-byte hash), so this is
/// fewer entries than [`BATCH_ENTRIES`].
pub(crate) const BATCH_BYTES: u64 = 8 << 20;
/// Most tree nodes one read asks for, all of them of unknown width.
pub(crate) const READ: usize = 64;
/// Most tree nodes one read of [`TreeReads::growing`] asks for.
pub(crate) const READ_GROWN: usize = BATCH;

/// The reads of a list of tree nodes, in order. Each asks for at most
/// [`READ`] nodes, and for fewer when the read before it found wide ones:
/// as many as hold [`BATCH_ENTRIES`] entries if all are as wide as the
/// widest of that read (at least one, at most twice as many as that read
/// asked for).
pub(crate) struct TreeReads<'a> {
    rest: &'a [Hash],
    /// The length as read of each of `rest` where the store knows it, or
    /// empty when it knows none.
    lens: &'a [Option<u64>],
    ask: usize,
    most: usize,
    /// Stored bytes known of the last read.
    last: u64,
}

impl<'a> TreeReads<'a> {
    pub fn new(trees: &'a [Hash]) -> Self {
        TreeReads {
            rest: trees,
            lens: &[],
            ask: READ,
            most: READ,
            last: 0,
        }
    }

    /// Reads that start at [`READ`] nodes and, over narrow ones, grow to
    /// [`READ_GROWN`], for reads that pass the caches: on the object store
    /// such a read is one plan of ranged fetches, and 64 nodes at a time
    /// fetched the frames a level's chains share again and again. How wide
    /// a node is shows only once it is read, and a level read in pack order
    /// holds the versions of one directory side by side, so a read grown
    /// over narrow nodes could be 1,024 versions of a wide one: `lens`, the
    /// length of each node as read where the store knows it before reading
    /// (`BlobStore::read_lens`), bounds a batch to [`BATCH_BYTES`], and a
    /// read that takes a node of unknown length takes at most [`READ`].
    pub fn growing(trees: &'a [Hash], lens: &'a [Option<u64>]) -> Self {
        assert_eq!(trees.len(), lens.len(), "a length for every node");
        TreeReads {
            lens,
            most: READ_GROWN,
            ..Self::new(trees)
        }
    }

    /// The nodes not asked for yet.
    pub fn rest(&self) -> &'a [Hash] {
        self.rest
    }

    /// The nodes to read now, `None` when none are left. [`Self::found`]
    /// is told what they were before the next call.
    pub fn ask(&mut self) -> Option<&'a [Hash]> {
        self.take(self.ask, u64::MAX)
    }

    /// [`Self::ask`] for a batch that holds `nodes` nodes, `entries`
    /// entries and `bytes` bytes as read known so far: `None` also when it
    /// is full, and never more than fill it to [`BATCH`] nodes or past
    /// [`BATCH_BYTES`] (but one node).
    pub fn ask_in(&mut self, nodes: usize, entries: usize, bytes: u64) -> Option<&'a [Hash]> {
        if nodes >= BATCH || entries >= BATCH_ENTRIES || bytes >= BATCH_BYTES {
            return None;
        }
        self.take(self.ask.min(BATCH - nodes), BATCH_BYTES - bytes)
    }

    /// Up to `want` nodes holding at most `room` known bytes (but one), and
    /// at most [`READ`] if one's length is unknown.
    fn take(&mut self, want: usize, room: u64) -> Option<&'a [Hash]> {
        if self.rest.is_empty() {
            return None;
        }
        let want = want.min(self.rest.len());
        let (mut n, mut held, mut unknown) = (0, 0u64, false);
        while n < want {
            let len = self.lens.get(n).copied().flatten();
            if (unknown || len.is_none()) && n >= READ {
                break;
            }
            match len {
                Some(l) if n > 0 && held.saturating_add(l) > room => break,
                Some(l) => held = held.saturating_add(l),
                None => unknown = true,
            }
            n += 1;
        }
        let (now, rest) = self.rest.split_at(n);
        self.rest = rest;
        if !self.lens.is_empty() {
            self.lens = &self.lens[n..];
        }
        self.last = held;
        Some(now)
    }

    /// Bytes as read known of the nodes the last ask gave.
    pub fn last_bytes(&self) -> u64 {
        self.last
    }

    /// The nodes of the last read; returns how many entries they hold.
    pub fn found<'n>(&mut self, nodes: impl IntoIterator<Item = &'n Arc<TreeNode>>) -> usize {
        self.found_widths(nodes.into_iter().map(|n| n.entries.len()))
    }

    /// [`Self::found`] of nodes as wide as `widths`.
    pub fn found_widths(&mut self, widths: impl IntoIterator<Item = usize>) -> usize {
        let (mut widest, mut entries) = (1, 0);
        for w in widths {
            widest = widest.max(w);
            entries += w;
        }
        self.ask = (BATCH_ENTRIES / widest)
            .min(self.ask * 2)
            .clamp(1, self.most);
        entries
    }
}

#[cfg(test)]
mod tests {
    use std::collections::{BTreeMap, HashMap};

    use leep_core::memory::{MemoryBlobStore, MemoryMetaStore};
    use leep_core::{BlobStore, TreeEntry};

    use super::*;
    use crate::Repo;

    const WIDE: usize = 2_500;
    /// What a batch of nodes no wider holds at most: 40 MB of entries, and
    /// 64 nodes.
    const MOST: usize = 262_144 + 64 * WIDE;

    /// A node of `entries` entries, unlike those of another `n`.
    fn node(n: usize, entries: usize) -> TreeNode {
        let e = |i: usize| TreeEntry::Dir {
            tree: Hash::of_blob(&i.to_be_bytes()),
        };
        let mut all: BTreeMap<_, _> = (1..entries).map(|i| (format!("d{i}"), e(i))).collect();
        all.insert(format!("n{n}"), e(n));
        TreeNode { entries: all }
    }

    /// The most entries and the most nodes a batch of `reads` holds, over
    /// nodes as wide as `widths`, batched as `read_batch` batches them, or
    /// with `as_main` as main's walks did: plain asks until 1,024 nodes or
    /// [`BATCH_ENTRIES`] entries.
    fn most_held(mut reads: TreeReads<'_>, widths: &[usize], as_main: bool) -> (usize, usize) {
        let (mut at, mut most) = (0, (0, 0));
        loop {
            let (mut nodes, mut entries, mut bytes) = (0, 0, 0);
            loop {
                let trees = match as_main {
                    true if nodes >= BATCH || entries >= BATCH_ENTRIES => None,
                    true => reads.ask(),
                    false => reads.ask_in(nodes, entries, bytes),
                };
                let Some(trees) = trees else { break };
                bytes = u64::saturating_add(bytes, reads.last_bytes());
                entries += reads.found_widths(widths[at..at + trees.len()].iter().copied());
                at += trees.len();
                nodes += trees.len();
            }
            if nodes == 0 {
                assert_eq!(at, widths.len(), "every node read");
                return most;
            }
            most = (most.0.max(entries), most.1.max(nodes));
        }
    }

    /// Narrow nodes and then 1,024 versions of one wide directory, as a
    /// level read in pack order holds them: growing reads with the stored
    /// lengths hold no more entries in a batch than main's reads of 64 did,
    /// at 2,500 and at 100,000 entries, and never more than [`BATCH`]
    /// nodes. Grown reads without them (as first written) held 1,024 wide
    /// nodes at once.
    #[test]
    fn grown_reads_hold_no_more_than_reads_of_64_before_wide_versions() {
        let narrow_len = node(0, 1).encode().len() as u64;
        for wide in [2_500, 100_000] {
            let wide_len = node(0, wide).encode().len() as u64;
            for narrow in [960, 1024, 2000] {
                let widths: Vec<usize> = (0..narrow + 1024)
                    .map(|i| if i < narrow { 1 } else { wide })
                    .collect();
                let lens: Vec<Option<u64>> = widths
                    .iter()
                    .map(|&w| Some(if w == 1 { narrow_len } else { wide_len }))
                    .collect();
                let level: Vec<Hash> = (0..widths.len() as u32)
                    .map(|i| Hash::of_blob(&i.to_be_bytes()))
                    .collect();
                let what = format!("{narrow} narrow, then 1,024 of {wide} entries");
                let main = most_held(TreeReads::new(&level), &widths, true);
                let grown = most_held(TreeReads::growing(&level, &lens), &widths, false);
                let unbounded = most_held(TreeReads::growing(&level, &lens), &widths, true);
                assert!(
                    grown.0 <= main.0,
                    "{what}: {grown:?} against main's {main:?}"
                );
                assert!(grown.1 <= BATCH, "{what}: {grown:?}");
                assert!(
                    unbounded.0 > main.0,
                    "{what}: {unbounded:?} against {main:?}"
                );
            }
        }
    }

    /// Whatever the order of narrow and wide nodes, a batch never holds more
    /// than [`BATCH_ENTRIES`] entries and one read of [`READ`] nodes, nor
    /// more than [`BATCH`] nodes, and the batches together are the whole
    /// level, in order; narrow nodes still come [`BATCH`] at a time. Growing
    /// reads with the lengths as read hold no more entries in a batch than
    /// plain ones, on a store, with 300 versions of a directory of 2,500.
    #[tokio::test]
    async fn a_batch_is_bounded_when_wide_nodes_follow_narrow_ones() {
        let blobs = Arc::new(MemoryBlobStore::new());
        let (mut narrow, mut wide) = (Vec::new(), Vec::new());
        let mut len = HashMap::new();
        for n in 0..BATCH + 300 {
            let (list, entries) = if n < BATCH {
                (&mut narrow, 1)
            } else {
                (&mut wide, WIDE)
            };
            let bytes = node(n, entries).encode();
            let hash = Hash::of_object(TreeNode::KIND, &bytes);
            len.insert(hash, bytes.len() as u64);
            blobs.put_with_hash(hash, bytes.into()).await.unwrap();
            list.push(hash);
        }
        let r = Repo::new(blobs, Arc::new(MemoryMetaStore::new())).without_node_caching();
        let orders = [
            [&narrow[..960], &wide[..], &narrow[960..]].concat(),
            [&narrow[..], &wide[..]].concat(),
            [&wide[..], &narrow[..]].concat(),
        ];
        for level in &orders {
            let lens: Vec<Option<u64>> = level.iter().map(|h| Some(len[h])).collect();
            let mut held = [0; 2];
            for (i, mut reads) in [TreeReads::new(level), TreeReads::growing(level, &lens)]
                .into_iter()
                .enumerate()
            {
                let mut got = Vec::new();
                let mut most_nodes = 0;
                while let Some((trees, nodes)) = r
                    .read_batch(&mut reads, &HashMap::new(), &[])
                    .await
                    .unwrap()
                {
                    assert_eq!(trees.len(), nodes.len());
                    for (t, n) in trees.iter().zip(&nodes) {
                        assert_eq!(Hash::of_object(TreeNode::KIND, &n.encode()), *t);
                    }
                    let entries: usize = nodes.iter().map(|n| n.entries.len()).sum();
                    assert!(entries < MOST, "{entries} entries in {} nodes", nodes.len());
                    assert!(nodes.len() <= BATCH, "{} nodes", nodes.len());
                    held[i] = held[i].max(entries);
                    most_nodes = most_nodes.max(nodes.len());
                    got.extend_from_slice(trees);
                }
                assert!(got == *level);
                assert_eq!(most_nodes, BATCH);
            }
            assert!(
                held[1] <= held[0],
                "growing {} against plain {}",
                held[1],
                held[0]
            );
        }
    }

    /// Growing reads double from [`READ`] to [`READ_GROWN`] over narrow
    /// nodes of known length, ask for fewer after wide ones, as plain reads
    /// do, and grow again. Nodes of unknown length are read [`READ`] at a
    /// time at most.
    #[test]
    fn growing_reads_double_to_their_most_and_shrink_after_wide_nodes() {
        let level: Vec<Hash> = (0..20_000u32)
            .map(|i| Hash::of_blob(&i.to_be_bytes()))
            .collect();
        let known = vec![Some(100); level.len()];
        let mut reads = TreeReads::growing(&level, &known);
        let mut sizes = Vec::new();
        for _ in 0..7 {
            sizes.push(reads.ask().unwrap().len());
            reads.found(&[Arc::new(node(0, 1))]);
        }
        assert_eq!(sizes, [64, 128, 256, 512, 1024, 1024, 1024]);
        reads.found(&[Arc::new(node(0, BATCH_ENTRIES / 10))]);
        assert_eq!(reads.ask().unwrap().len(), 10);
        reads.found(&[Arc::new(node(0, 1))]);
        assert_eq!(reads.ask().unwrap().len(), 20);
        let mut lens = known.clone();
        lens[1200] = None;
        let mut reads = TreeReads::growing(&level, &lens);
        let mut sizes = Vec::new();
        while let Some(trees) = reads.ask() {
            sizes.push(trees.len());
            reads.found(&[Arc::new(node(0, 1))]);
        }
        // 64 + 128 + 256 + 512 = 960; the next read stops at node 1,200,
        // whose length is unknown, the one after it holds that node and 63
        // more, then reads grow again.
        assert_eq!(sizes[..7], [64, 128, 256, 512, 240, 64, 1024]);
        let unknown = vec![None; level.len()];
        let mut reads = TreeReads::growing(&level, &unknown);
        while let Some(trees) = reads.ask() {
            assert!(trees.len() <= READ);
            reads.found(&[Arc::new(node(0, 1))]);
        }
    }

    /// The read after one of very wide nodes asks for fewer, never none, and
    /// reads grow again over narrow ones.
    #[test]
    fn a_read_after_wide_nodes_asks_for_fewer() {
        let level: Vec<Hash> = (0..500u32)
            .map(|i| Hash::of_blob(&i.to_be_bytes()))
            .collect();
        let mut reads = TreeReads::new(&level);
        assert_eq!(reads.ask().unwrap().len(), READ);
        reads.found(&[Arc::new(node(0, BATCH_ENTRIES / 10))]);
        assert_eq!(reads.ask().unwrap().len(), 10);
        reads.found(&[Arc::new(node(0, BATCH_ENTRIES + 1))]);
        let mut sizes = Vec::new();
        while let Some(trees) = reads.ask() {
            sizes.push(trees.len());
            reads.found(&[Arc::new(node(0, 1))]);
        }
        assert_eq!(sizes[..7], [1, 2, 4, 8, 16, 32, 64]);
        assert_eq!(sizes.iter().sum::<usize>(), 500 - 64 - 10);
    }
}
