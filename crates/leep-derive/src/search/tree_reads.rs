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
    ask: usize,
    most: usize,
}

impl<'a> TreeReads<'a> {
    pub fn new(trees: &'a [Hash]) -> Self {
        TreeReads {
            rest: trees,
            ask: READ,
            most: READ,
        }
    }

    /// Reads that start at [`READ`] nodes and, over narrow ones, grow to
    /// [`READ_GROWN`], for reads that pass the caches: on the object store
    /// such a read is one plan of ranged fetches, and 64 nodes at a time
    /// fetched the frames a level's chains share again and again. A read
    /// that follows at least 960 narrow nodes of a level asks for 1,024
    /// nodes of unknown width, so it can hold up to 1,024 times the widest
    /// node's entries.
    pub fn growing(trees: &'a [Hash]) -> Self {
        TreeReads {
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
        if self.rest.is_empty() {
            return None;
        }
        let (now, rest) = self.rest.split_at(self.ask.min(self.rest.len()));
        self.rest = rest;
        Some(now)
    }

    /// The nodes of the last read; returns how many entries they hold.
    pub fn found<'n>(&mut self, nodes: impl IntoIterator<Item = &'n Arc<TreeNode>>) -> usize {
        let (mut widest, mut entries) = (1, 0);
        for n in nodes {
            widest = widest.max(n.entries.len());
            entries += n.entries.len();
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

    const WIDE: usize = 2_000;
    /// What a batch of nodes no wider holds at most: 40 MB of entries, and
    /// 64 nodes.
    const MOST: usize = 262_144 + 64 * WIDE;
    /// The same for growing reads: 1,024 nodes in the read past the limit.
    const MOST_GROWING: usize = 262_144 + 1024 * WIDE;

    /// A node of `entries` entries, unlike those of another `n`.
    fn node(n: usize, entries: usize) -> TreeNode {
        let e = |i: usize| TreeEntry::Dir {
            tree: Hash::of_blob(&i.to_be_bytes()),
        };
        let mut all: BTreeMap<_, _> = (1..entries).map(|i| (format!("d{i}"), e(i))).collect();
        all.insert(format!("n{n}"), e(n));
        TreeNode { entries: all }
    }

    /// Whatever the order of narrow and wide nodes, a batch never holds more
    /// than [`BATCH_ENTRIES`] entries and one read of [`READ`] nodes
    /// ([`READ_GROWN`] for growing reads), and
    /// the batches together are the whole level, in order. Narrow nodes
    /// still come [`BATCH`] at a time.
    #[tokio::test]
    async fn a_batch_is_bounded_when_wide_nodes_follow_narrow_ones() {
        let blobs = Arc::new(MemoryBlobStore::new());
        let (mut narrow, mut wide) = (Vec::new(), Vec::new());
        for n in 0..BATCH + 300 {
            let (list, entries) = if n < BATCH {
                (&mut narrow, 1)
            } else {
                (&mut wide, WIDE)
            };
            let bytes = node(n, entries).encode();
            let hash = Hash::of_object(TreeNode::KIND, &bytes);
            blobs.put_with_hash(hash, bytes.into()).await.unwrap();
            list.push(hash);
        }
        let r = Repo::new(blobs, Arc::new(MemoryMetaStore::new())).without_node_caching();
        // The old reads grew over the first 960 narrow nodes to 1,024.
        let orders = [
            [&narrow[..960], &wide[..], &narrow[960..]].concat(),
            [&wide[..], &narrow[..]].concat(),
        ];
        for (level, growing) in orders.iter().flat_map(|l| [(l, false), (l, true)]) {
            // Growing reads can take 1,024 wide nodes after 960 narrow ones.
            let (mut reads, most) = match growing {
                false => (TreeReads::new(level), MOST),
                true => (TreeReads::growing(level), MOST_GROWING),
            };
            let (mut got, mut most_nodes) = (Vec::new(), 0);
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
                assert!(
                    entries < most,
                    "{entries} entries in a batch of {}",
                    nodes.len()
                );
                most_nodes = most_nodes.max(nodes.len());
                got.extend_from_slice(trees);
            }
            assert!(got == *level);
            assert!(most_nodes >= 960, "{most_nodes}");
        }
    }

    /// Growing reads double from [`READ`] to [`READ_GROWN`] over narrow
    /// nodes, ask for fewer after wide ones, as plain reads do, and grow
    /// again.
    #[test]
    fn growing_reads_double_to_their_most_and_shrink_after_wide_nodes() {
        let level: Vec<Hash> = (0..20_000u32)
            .map(|i| Hash::of_blob(&i.to_be_bytes()))
            .collect();
        let mut reads = TreeReads::growing(&level);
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
