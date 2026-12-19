//! Tree filter rows in history order, for `verify` and `repair`.
//!
//! Recomputing a directory's filter row recomputes the rows below it that
//! the memo lacks. Rows scanned in key order belong to unrelated trees, so
//! each cost most of a tree: a soak's final verify took rows x tree size.
//! Going through changesets' roots in history order, where the next root
//! shares most of its nodes with the last, recomputes each node about once.
//! What this pass does not compare (trees no changeset reaches, trees whose
//! recompute failed) is left to the key-order scan after it.

use std::collections::{HashMap, HashSet};

use bytes::Bytes;
use leep_core::{ChangesetId, Hash, Result};

use crate::search::index::TreeRowMemo;
use crate::Repo;

/// Which passes check tree filter rows: in history order, in key order.
/// A test turns one off to see what the other finds.
pub(crate) fn passes() -> (bool, bool) {
    #[cfg(test)]
    return PASSES.with(|p| p.get());
    #[cfg(not(test))]
    (true, true)
}

#[cfg(test)]
thread_local! {
    pub(crate) static PASSES: std::cell::Cell<(bool, bool)> =
        const { std::cell::Cell::new((true, true)) };
}

pub(crate) struct OrderedTreeRows {
    pub(crate) memo: TreeRowMemo,
    /// Per kind, the keys whose stored row was compared: the key-order
    /// scan of that kind skips exactly these.
    compared: HashMap<&'static str, HashSet<Hash>>,
    fresh: Vec<(Hash, Bytes)>,
    /// Roots whose recompute failed, their rows left to the key-order
    /// scan: what explains a drop in the rows compared in history order.
    pub(crate) roots_left: u64,
}

impl OrderedTreeRows {
    pub(crate) fn new(repo: &Repo) -> Self {
        OrderedTreeRows {
            memo: TreeRowMemo::for_repo(repo),
            compared: HashMap::new(),
            fresh: Vec::new(),
            roots_left: 0,
        }
    }

    /// The recomputed rows of the nodes of `root`, the tree of `id`, that
    /// this pass computed now and has compared for no kind, read under
    /// `id`, each once: the memo can drop a node partway through one root,
    /// and a sibling sharing it then computes it again. An error leaves
    /// them to the key-order scan, and is counted in `roots_left`.
    pub(crate) async fn below(
        &mut self,
        compute: &Repo,
        id: ChangesetId,
        root: Hash,
    ) -> Result<Vec<(Hash, Bytes)>> {
        self.fresh.clear();
        let recompute = compute.recompute_tree_rows(root, &mut self.memo, &mut self.fresh);
        if let Err(e) = Repo::under(&[id], Box::pin(recompute)).await {
            self.roots_left += 1;
            return Err(e);
        }
        let compared = &self.compared;
        let mut once = HashSet::new();
        Ok(self
            .fresh
            .drain(..)
            .filter(|(key, _)| !compared.values().any(|keys| keys.contains(key)))
            .filter(|(key, _)| once.insert(*key))
            .collect())
    }

    /// `key`'s stored row of `kind` was compared with its recomputation.
    pub(crate) fn compared(&mut self, kind: &'static str, key: Hash) {
        self.compared.entry(kind).or_default().insert(key);
    }

    pub(crate) fn was_compared(&self, kind: &'static str, key: &Hash) -> bool {
        self.compared
            .get(kind)
            .is_some_and(|keys| keys.contains(key))
    }

    pub(crate) fn compared_len(&self, kind: &'static str) -> usize {
        self.compared.get(kind).map_or(0, HashSet::len)
    }
}
