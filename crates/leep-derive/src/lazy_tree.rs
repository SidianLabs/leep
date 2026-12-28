//! Trees of created changesets that are not stored (ADR 0069).
//!
//! With `--lazy-create-trees on` a client's create builds its tree in
//! memory, as it always did, to check it and to compute the root hash its
//! `root_tree` row holds, but stores none of the nodes it rewrote: most
//! creates are landed as a rebased copy with a different tree, and their
//! own nodes were garbage written with an fsync each on the request path.
//!
//! The rule that replaces "every stored changeset's tree is stored": a
//! changeset's tree is either stored whole, or its root node is absent and
//! the tree is its first parent's tree with its `changes` applied, the
//! parent's tree being stored or itself derivable this way, at most
//! [`MAX_LAZY_CHAIN`] steps down. A root node present means every node
//! below it is present: eager writes store a tree's nodes before the
//! changeset, and [`Repo::materialize_tree`] stores the root only after the
//! rest is durable.
//!
//! Readers find a missing node here: [`Repo::read_tree`] and its siblings
//! ask [`Repo::lazy_node`] when the store lacks one. Nodes are derived on
//! demand from the changeset that holds them, found through the roots that
//! [`Repo::note_root`] recorded when a changeset's root was looked up, and
//! kept in memory, never stored by a read: an unlanded changeset is read
//! rarely and a few directory rebuilds are cheap, while a store write would
//! turn reads into fsyncs and write garbage again. A derivation is checked
//! against every `root_tree` row it passes, so a wrong tree is never served.

use std::collections::HashMap;
use std::hash::Hash as StdHash;
use std::sync::{Arc, Mutex};

use bytes::Bytes;
use leep_core::{Changeset, ChangesetId, Error, Hash, Result, TreeNode};

use crate::cache_cost;
use crate::repo::{CacheScale, CacheUsage, SizedCache};
use crate::tree_ops::{build_tree, Reads};
use crate::Repo;

/// The longest run of changesets with unstored trees a create starts: a
/// create whose parent's tree is this many derivations from a stored one
/// stores its own tree. Bounds what a read of any changeset derives.
pub const MAX_LAZY_DEPTH: u32 = 8;

/// The longest run a derivation follows before it gives up with
/// `Error::Storage`. Larger than [`MAX_LAZY_DEPTH`] so a history written
/// under another bound still reads; a run this long means damage.
pub const MAX_LAZY_CHAIN: usize = 64;

/// How many root tree derivations may nest, each for a row missing above
/// a present one ([`Repo::root_for_lazy`]).
pub(crate) const MAX_ROOT_NESTING: usize = 8;

/// Bytes of derived nodes kept, charged like the decoded node cache and
/// doubled with it.
pub(crate) const LAZY_NODE_CACHE_BYTES: usize = 32 << 20;

/// Entries per generation of the origin and depth maps: two generations of
/// three maps, about 20 MB when all are full
/// ([`cache_cost::ORIGIN_ENTRY_BYTES`], [`cache_cost::DEPTH_ENTRY_BYTES`]).
const LAZY_MAP_ENTRIES: usize = 1 << 15;

tokio::task_local! {
    /// The changesets whose trees the current walk reads.
    static UNDER: Arc<[ChangesetId]>;
}

/// What a server knows of unstored trees, shared by a [`Repo`]'s clones.
pub(crate) struct LazyTrees {
    /// Nodes derived (or built by a create) and not stored, by hash.
    pub(crate) nodes: SizedCache<TreeNode, LAZY_NODE_CACHE_BYTES>,
    /// Root hash -> changeset, for every root looked up: busy, so kept
    /// apart from `node_origins`, whose entries it would otherwise push out.
    root_origins: Mutex<TwoGen<Hash, ChangesetId>>,
    /// Tree node hash -> the changeset whose derivation (or lazy create)
    /// built it. A missing node in neither map is missing.
    node_origins: Mutex<TwoGen<Hash, ChangesetId>>,
    /// Changesets whose trees were derived or built unstored -> derivations
    /// from their tree down to a stored one (1 for a changeset on a stored
    /// parent's tree).
    depths: Mutex<TwoGen<ChangesetId, u32>>,
    /// Derivations made, for tests and the metric.
    pub(crate) derivations: std::sync::atomic::AtomicU64,
    /// Cache entries [`Repo::lost_origin`]'s climb has scanned, for tests:
    /// each level of each climb scans both node caches whole.
    pub(crate) climb_scanned: std::sync::atomic::AtomicU64,
    /// [`Repo::forget_before_tree_read`] for this handle and its clones
    /// alone, from the moment a test sets it (after its setup).
    #[cfg(any(test, feature = "test-hooks"))]
    pub(crate) forget_always: std::sync::atomic::AtomicBool,
    /// [`Repo::check_read_scope`] for this handle and its clones alone.
    #[cfg(any(test, feature = "test-hooks"))]
    pub(crate) require_scope: std::sync::atomic::AtomicBool,
}

impl Default for LazyTrees {
    fn default() -> Self {
        Self::scaled(CacheScale::default())
    }
}

impl LazyTrees {
    /// The origin and depth maps, bounded by entries: their bytes are an
    /// estimate per entry.
    pub(crate) fn origins_usage(&self) -> CacheUsage {
        let origins = [&self.root_origins, &self.node_origins].map(|m| {
            let m = m.lock().unwrap();
            (m.len(), m.limit)
        });
        let depths = {
            let m = self.depths.lock().unwrap();
            (m.len(), m.limit)
        };
        let (o, d) = (
            cache_cost::ORIGIN_ENTRY_BYTES,
            cache_cost::DEPTH_ENTRY_BYTES,
        );
        CacheUsage {
            cache: "unstored-tree-origins",
            bytes: (origins[0].0 + origins[1].0) * o + depths.0 * d,
            entries: origins[0].0 + origins[1].0 + depths.0,
            limit_bytes: 2 * ((origins[0].1 + origins[1].1) * o + depths.1 * d),
        }
    }

    pub(crate) fn scaled(s: CacheScale) -> Self {
        let entries = s.of(LAZY_MAP_ENTRIES).max(1024);
        LazyTrees {
            nodes: SizedCache::scaled(s),
            root_origins: Mutex::new(TwoGen::new(entries)),
            node_origins: Mutex::new(TwoGen::new(entries)),
            depths: Mutex::new(TwoGen::new(entries)),
            derivations: Default::default(),
            climb_scanned: Default::default(),
            #[cfg(any(test, feature = "test-hooks"))]
            forget_always: Default::default(),
            #[cfg(any(test, feature = "test-hooks"))]
            require_scope: Default::default(),
        }
    }

    fn origin(&self, tree: &Hash) -> Option<ChangesetId> {
        if let Some(id) = self.node_origins.lock().unwrap().get(tree) {
            return Some(id);
        }
        self.root_origins.lock().unwrap().get(tree)
    }

    pub(crate) fn depth(&self, id: &ChangesetId) -> Option<u32> {
        self.depths.lock().unwrap().get(id)
    }

    /// Whether `tree` is a node of a tree this process built or derived
    /// unstored and has not stored since: not worth asking the store for,
    /// least of all exactly, which on a miss rescans its packs (ADR 0070).
    /// A tree another process stored since derives to the same nodes.
    pub(crate) fn known_unstored(&self, tree: &Hash) -> bool {
        self.origin(tree)
            .is_some_and(|id| self.depth(&id).is_some())
    }

    /// `id`'s tree is being stored: readers should ask the store for it.
    pub(crate) fn forget_depth(&self, id: &ChangesetId) {
        let mut d = self.depths.lock().unwrap();
        d.new.remove(id);
        d.old.remove(id);
    }

    /// `stored` were made durable by this process, each with the whole tree
    /// below it, and a changeset names them: forget which unstored tree
    /// built them and drop them from the unstored-node cache, so readers
    /// and later creates ask the store for them instead of deriving them or
    /// writing them again. The depths stay: the trees that built them are
    /// still not stored whole.
    pub(crate) fn forget_stored(&self, stored: &[Hash]) {
        {
            let mut o = self.node_origins.lock().unwrap();
            for h in stored {
                o.new.remove(h);
                o.old.remove(h);
            }
        }
        for h in stored {
            self.nodes.remove(h);
        }
    }

    pub(crate) fn remember_depth(&self, id: ChangesetId, depth: u32) {
        self.depths.lock().unwrap().insert(id, depth);
    }

    /// Keep the nodes of `id`'s unstored tree, `depth` derivations from a
    /// stored one.
    pub(crate) fn remember(
        &self,
        id: ChangesetId,
        depth: u32,
        nodes: &[(Hash, Bytes, Arc<TreeNode>)],
    ) {
        self.remember_origins(id, depth, nodes);
        for (h, _, node) in nodes {
            self.nodes.insert_if_fits(*h, node.clone());
        }
    }

    /// [`LazyTrees::remember`] without keeping the nodes: a reader that
    /// asks for one derives it again, and none is asked of the store.
    pub(crate) fn remember_origins(
        &self,
        id: ChangesetId,
        depth: u32,
        nodes: &[(Hash, Bytes, Arc<TreeNode>)],
    ) {
        {
            let mut o = self.node_origins.lock().unwrap();
            for (h, _, _) in nodes {
                o.insert(*h, id);
            }
        }
        sweep_shadow(nodes.iter().map(|(h, _, n)| (h, n)));
        self.depths.lock().unwrap().insert(id, depth);
    }
}

/// A map bounded like the ancestry cache: two generations, the older
/// dropped when the newer fills, so recently used entries survive.
pub(crate) struct TwoGen<K, V> {
    new: HashMap<K, V>,
    old: HashMap<K, V>,
    limit: usize,
}

impl<K: StdHash + Eq + Copy, V: Copy> TwoGen<K, V> {
    pub(crate) fn new(limit: usize) -> Self {
        TwoGen {
            new: HashMap::new(),
            old: HashMap::new(),
            limit,
        }
    }

    fn get(&mut self, k: &K) -> Option<V> {
        if let Some(v) = self.new.get(k) {
            return Some(*v);
        }
        let v = self.old.remove(k)?;
        self.insert(*k, v);
        Some(v)
    }

    pub(crate) fn len(&self) -> usize {
        self.new.len() + self.old.len()
    }

    pub(crate) fn insert(&mut self, k: K, v: V) {
        if self.new.len() >= self.limit && !self.new.contains_key(&k) {
            self.old = std::mem::take(&mut self.new);
        }
        self.new.insert(k, v);
    }
}

/// A changeset's tree as a derivation rebuilt it: how many derivations it
/// is from a stored tree, and every node the derivation built, down the
/// chain.
pub(crate) struct DerivedTree {
    pub(crate) depth: u32,
    pub(crate) chain: HashMap<Hash, Arc<TreeNode>>,
}

impl Repo {
    /// Record that `root` is `id`'s root tree, so a read that finds it
    /// missing knows which changeset to derive it from. Every path that
    /// reads a `root_tree` row and then reads the tree calls this (or
    /// [`Repo::root_tree`], which does).
    pub(crate) fn note_root(&self, id: ChangesetId, root: Hash) {
        if root != TreeNode::empty_hash() {
            self.lazy.root_origins.lock().unwrap().insert(root, id);
        }
    }

    /// [`Repo::note_root`] for many.
    pub(crate) fn note_roots<'a>(&self, roots: impl IntoIterator<Item = (ChangesetId, &'a Hash)>) {
        let empty = TreeNode::empty_hash();
        let mut o = self.lazy.root_origins.lock().unwrap();
        for (id, root) in roots {
            if *root != empty {
                o.insert(*root, id);
            }
        }
    }

    /// Whether creates leave their tree nodes out (ADR 0069).
    pub fn lazy_create_trees(&self) -> bool {
        self.lazy_create
    }

    /// Derivations of unstored trees this handle's process made.
    pub fn lazy_tree_derivations(&self) -> u64 {
        self.lazy
            .derivations
            .load(std::sync::atomic::Ordering::Relaxed)
    }

    /// The node `tree` of an unstored tree: derived earlier, or derived now
    /// from the changeset that holds it. `None` when no changeset known to
    /// hold it was looked up: the node is missing.
    pub(crate) async fn lazy_node(&self, tree: Hash) -> Result<Option<Arc<TreeNode>>> {
        Ok(self.lazy_nodes(&[tree]).await?.remove(&tree))
    }

    /// [`Repo::lazy_node`] of each of `trees`, deriving each changeset's
    /// tree at most once for all of them (a directory level of a diff names
    /// many nodes of one tree). Nodes no known changeset holds are left out.
    pub(crate) async fn lazy_nodes(&self, trees: &[Hash]) -> Result<HashMap<Hash, Arc<TreeNode>>> {
        let mut out = HashMap::with_capacity(trees.len());
        let mut chains: HashMap<ChangesetId, HashMap<Hash, Arc<TreeNode>>> = HashMap::new();
        // Changesets of the walk's scope already tried for a lost node.
        let mut tried = std::collections::HashSet::new();
        for &tree in trees {
            if out.contains_key(&tree) {
                continue;
            }
            self.check_read_scope(tree)?;
            if let Some(n) = self.derived_node(&tree) {
                out.insert(tree, n);
                continue;
            }
            if let Some(n) = chains.values().find_map(|c| c.get(&tree)) {
                out.insert(tree, n.clone());
                continue;
            }
            let Some(id) = self.lazy.origin(&tree) else {
                // A walk's scope names the changesets that hold the node, so
                // it is tried first; the climb scans both node caches whole
                // at every level, which a verify of a long lazy history pays
                // per node otherwise. So a real error deriving a listed
                // changeset's chain fails the read even where the climb
                // could have answered it from a cache: the caller named that
                // changeset, and damage in its chain is reported, not worked
                // around (ADR 0069 section 5).
                if Self::walk_scope().is_some_and(|s| !s.is_empty()) {
                    if let Some(n) = self.walked_holder(tree, &mut chains, &mut tried).await? {
                        out.insert(tree, n);
                        continue;
                    }
                }
                if let Some(id) = self.lost_origin(tree).await? {
                    // From stored trees: a chain started from a cached root
                    // leaves out what it inherits, such as this node.
                    let derived = Box::pin(self.derive_tree_with(id, false, true, false)).await?;
                    if let Some(n) = derived.chain.get(&tree) {
                        out.insert(tree, n.clone());
                    }
                    chains.insert(id, derived.chain);
                }
                continue;
            };
            if let std::collections::hash_map::Entry::Vacant(e) = chains.entry(id) {
                // Boxed: a derivation reads through `Reads::Derive`, which
                // never comes back here, but the types do not show that.
                e.insert(Box::pin(self.derive_tree(id)).await?.chain);
            }
            // The node may be an ancestor's the derivation passed (a
            // changeset that changed nothing has its parent's tree).
            if let Some(n) = chains[&id].get(&tree) {
                out.insert(tree, n.clone());
                continue;
            }
            // An ancestor's that the chain started from, cached when the
            // derivation began and evicted since: derive from stored trees,
            // which builds it.
            let derived = Box::pin(self.derive_tree_with(id, false, true, false)).await?;
            if let Some(n) = derived.chain.get(&tree) {
                out.insert(tree, n.clone());
            }
            chains.insert(id, derived.chain);
        }
        Ok(out)
    }

    /// A changeset with an unstored tree that holds `tree`, for a node the
    /// store lacks and the origin maps no longer know. A changeset's root
    /// can stay cached long after the entry of a directory it inherits from
    /// an unstored ancestor was pushed out. Whoever asks for the node has
    /// just read the directories above it, so this climbs from it through
    /// the cached nodes to one whose origin is known, at the latest the root
    /// the read began with ([`Repo::note_root`]). Scans the node caches,
    /// which only this rare miss and a damaged store pay for.
    async fn lost_origin(&self, tree: Hash) -> Result<Option<ChangesetId>> {
        let mut seen = std::collections::HashSet::from([tree]);
        let mut level = seen.clone();
        let mut tried = std::collections::HashSet::new();
        while !level.is_empty() {
            let mut above = self.cached_holders(&level);
            above.retain(|h| seen.insert(*h));
            for h in &above {
                let Some(id) = self.lazy.origin(h).filter(|id| tried.insert(*id)) else {
                    continue;
                };
                // Below a stored root every node is stored: one that is not
                // is damage, which must stay visible.
                let root = match self.root_for_lazy(id).await {
                    Ok(root) => root,
                    Err(Error::NotFound(_)) => continue,
                    Err(e) => return Err(e),
                };
                if self.read_tree_stored_opt(root).await?.is_none() {
                    return Ok(Some(id));
                }
            }
            level = above;
        }
        Ok(None)
    }

    /// The cached directories that name one of `trees` as a subdirectory.
    fn cached_holders(
        &self,
        trees: &std::collections::HashSet<Hash>,
    ) -> std::collections::HashSet<Hash> {
        let names_one = |n: &TreeNode| {
            n.entries
                .values()
                .any(|e| matches!(e, leep_core::TreeEntry::Dir { tree } if trees.contains(tree)))
        };
        let mut out = std::collections::HashSet::new();
        let nodes = self.lazy.nodes.entries();
        out.extend(
            nodes
                .iter()
                .filter(|(_, n, _)| names_one(n))
                .map(|(h, ..)| *h),
        );
        let views = self.trees.entries();
        out.extend(
            (views
                .iter()
                .filter(|(_, v, _)| v.dirs().any(|t| trees.contains(&t))))
            .map(|(h, ..)| *h),
        );
        let mut scanned = nodes.len() + views.len();
        if let Some(m) = &self.node_memo {
            let nodes = m.derived_nodes();
            scanned += nodes.len();
            out.extend(nodes.iter().filter(|(_, n)| names_one(n)).map(|(h, _)| *h));
        }
        self.lazy
            .climb_scanned
            .fetch_add(scanned as u64, std::sync::atomic::Ordering::Relaxed);
        out
    }

    /// Run `walk`, a read of the trees of `ids`, so that a node it misses is
    /// looked for there last. A walk holds the directories it has yet to open
    /// for as long as it runs. The caches do not, and once they have dropped
    /// both a directory above a node and who built it,
    /// [`Repo::lost_origin`] has nothing to climb. The walk still knows its
    /// changesets.
    /// A walk inside another one reads under both lists.
    pub(crate) async fn reading_under<F: std::future::Future>(
        ids: &[ChangesetId],
        walk: F,
    ) -> F::Output {
        let ids: Arc<[ChangesetId]> = match UNDER.try_with(|outer| outer.clone()) {
            Ok(outer) => outer.iter().chain(ids).copied().collect(),
            Err(_) => ids.into(),
        };
        UNDER.scope(ids, walk).await
    }

    /// [`Repo::root_tree`] for deriving an unstored tree. Inside a
    /// derivation of root tree rows a lost node can need the row of an
    /// ancestor that is missing above one that is present (a partial repair,
    /// an interrupted rederive, a segment not loaded), which the derivation's
    /// own range never reaches: its walk down stops at the present row. Such
    /// a row is derived here, one derivation deeper, and the next missing row
    /// below a present one deeper again: at most [`MAX_ROOT_NESTING`] deep,
    /// past which the read fails naming the row and the repair, rather than
    /// nesting without bound or answering that the changeset has no tree
    /// (ADR 0069 section 5).
    pub(crate) async fn root_for_lazy(&self, id: ChangesetId) -> Result<Hash> {
        use crate::derived::{DerivedKind, RootTree};
        let depth = crate::derived::depth(RootTree::NAME);
        if depth == 0 {
            return self.root_tree(id).await;
        }
        if let Some(r) = self.cached_root(id) {
            self.note_root(id, r);
            return Ok(r);
        }
        if let Some(v) = crate::derived::existing::<RootTree>(self, id).await? {
            let r = match crate::derived::decode_hash(&v) {
                Ok(r) => r,
                Err(_) => self.root_tree_past_damage(id).await?,
            };
            self.note_root(id, r);
            self.remember_root(id, r);
            return Ok(r);
        }
        if depth >= MAX_ROOT_NESTING {
            return Err(Error::Other(format!(
                "the root tree row of {id} is missing at depth {depth} of root tree \
                 derivations (each one below the first for a row missing above a present \
                 one); run `leep-server repair rederive --kind root_tree --missing` (ADR 0069)"
            )));
        }
        crate::derived::nested(RootTree::NAME, Box::pin(self.root_tree(id))).await
    }

    /// Run `read`, a read of tree nodes for which no changeset is known (a
    /// row keyed by a tree hash, say), as such: under an empty list, which
    /// replaces any outer one. A node whose origin the caches still know
    /// derives as anywhere else; one whose origin is lost is derived only
    /// if the climb through the caches finds a holder
    /// ([`Repo::lost_origin`]), else it answers NotFound, which the caller
    /// counts as skipped (ADR 0069 section 5). Also the first attempt of a read that retries such
    /// a miss under its changesets.
    ///
    /// The scope check ([`Repo::check_read_scope`]) lets an empty list
    /// through: it refuses only a read with no list at all. So every call
    /// is a decision that the read has no changeset to name, and the call
    /// sites are pinned by `under_no_changeset_call_sites_are_pinned`
    /// (scope_maint_tests): adding one fails that test until it is listed
    /// there, so it shows in review.
    pub(crate) async fn under_no_changeset<F: std::future::Future>(read: F) -> F::Output {
        Self::reading_under_scope(Arc::from([]), read).await
    }

    /// Run `read`, a read of the trees of `ids`, under them: the rule of
    /// ADR 0069 that every read of an unstored tree names its changeset. Set
    /// where a changeset id is first turned into its root, and per step of
    /// a walk over history. The origin maps and node caches are caches, not
    /// a record of who holds a node: once they drop it, the scope is what
    /// lets the read derive it. [`Repo::reading_under`] by its rule's name.
    pub(crate) async fn under<F: std::future::Future>(ids: &[ChangesetId], read: F) -> F::Output {
        Self::reading_under(ids, read).await
    }

    /// [`Repo::reading_under`] with `scope` as the whole list, not added to
    /// an outer one: what [`Repo::walk_scope`] gave, or a list a walk that
    /// reads in many steps keeps rather than build it again for each.
    pub(crate) async fn reading_under_scope<F: std::future::Future>(
        scope: Arc<[ChangesetId]>,
        walk: F,
    ) -> F::Output {
        UNDER.scope(scope, walk).await
    }

    /// The changesets the current task reads under, for a task it spawns
    /// ([`crate::derived::wavefront::scoped`]) or for a walk that keeps them
    /// ([`Repo::reading_under_scope`]).
    pub(crate) fn walk_scope() -> Option<Arc<[ChangesetId]>> {
        UNDER.try_with(|ids| ids.clone()).ok()
    }

    /// A changeset the current walk reads under ([`Repo::reading_under`])
    /// whose tree is not stored, derived here, if one holds `tree`. Each
    /// changeset is tried at most once per call (`tried`), and only a chain
    /// actually derived goes into `chains`, which the origin path reads as
    /// "derived". The list is tried in order: first holder, first error. A
    /// changeset that cannot hold the node is skipped, but a real error (a
    /// corrupt node, a failing store) from one ends the walk before a later
    /// changeset that holds the node is tried. `chains` and `tried` last
    /// one `lazy_nodes` call, so each read that misses derives the list's
    /// unstored trees again.
    async fn walked_holder(
        &self,
        tree: Hash,
        chains: &mut HashMap<ChangesetId, HashMap<Hash, Arc<TreeNode>>>,
        tried: &mut std::collections::HashSet<ChangesetId>,
    ) -> Result<Option<Arc<TreeNode>>> {
        let Some(ids) = Self::walk_scope() else {
            return Ok(None);
        };
        for &id in ids.iter() {
            if chains.contains_key(&id) || !tried.insert(id) {
                continue;
            }
            let chain = match self.unstored_chain(id).await {
                Ok(chain) => chain,
                // Not one that can hold it: the reader gets the NotFound for
                // `tree` it got before there was this fallback. Logged, to
                // show which changesets in scope were tried for the node and
                // why each could not hold it. A failing store, or a tree that
                // derives wrong, is reported.
                Err(Error::NotFound(m)) => {
                    tracing::debug!(%id, %tree, error = %m, "walk scope: changeset cannot hold the node");
                    continue;
                }
                Err(e) if e.is_no_stored_tree() => {
                    tracing::debug!(%id, %tree, error = %e, "walk scope: changeset cannot hold the node");
                    continue;
                }
                Err(e) => return Err(e),
            };
            if chain.is_empty() {
                continue;
            }
            let found = chain.get(&tree).cloned();
            chains.insert(id, chain);
            if found.is_some() {
                return Ok(found);
            }
        }
        Ok(None)
    }

    /// Every node of `id`'s tree that is not stored, or none if its root is
    /// stored: below a stored root every node is stored, and one that is
    /// not is damage, which must stay visible.
    async fn unstored_chain(&self, id: ChangesetId) -> Result<HashMap<Hash, Arc<TreeNode>>> {
        let root = self.root_for_lazy(id).await?;
        if self.read_tree_stored_opt(root).await?.is_some() {
            return Ok(HashMap::new());
        }
        // From stored trees, not from nodes derived earlier (`cached`): a
        // chain started from a cached ancestor's root leaves out what it
        // inherits from it, and the node a walk lost is such a one. The cost
        // is a store read for each ancestor root down to a stored one, paid
        // once per changeset and call.
        Ok(Box::pin(self.derive_tree_with(id, false, true, false))
            .await?
            .chain)
    }

    /// Empty the tree node caches and what is known of unstored trees, as
    /// other work on a busy server does in time.
    #[cfg(any(test, feature = "test-hooks"))]
    pub(crate) fn forget_lazy_trees(&self) {
        self.lazy.nodes.clear();
        self.nodes.clear();
        self.trees.clear();
        for m in [&self.lazy.root_origins, &self.lazy.node_origins] {
            let mut m = m.lock().unwrap();
            m.new.clear();
            m.old.clear();
        }
    }

    /// With `LEEP_TEST_FORGET_LAZY_TREES` set, [`Repo::forget_lazy_trees`]
    /// before every tree read from the store: a read of a tree its walk
    /// cannot derive (one outside [`Repo::reading_under`]'s changesets)
    /// then misses in any test that reaches it, not once the caches of a
    /// busy server happen to drop the right entry ([`Repo::missing_tree`]).
    #[cfg(any(test, feature = "test-hooks"))]
    pub(crate) fn forget_before_tree_read(&self) {
        if sweep_mode() != Sweep::Off
            || self
                .lazy
                .forget_always
                .load(std::sync::atomic::Ordering::Relaxed)
        {
            self.forget_lazy_trees();
        }
    }

    #[cfg(not(any(test, feature = "test-hooks")))]
    #[inline(always)]
    pub(crate) fn forget_before_tree_read(&self) {}

    /// In a test build, with `LEEP_TEST_REQUIRE_SCOPE=1` or
    /// [`LazyTrees::require_scope`] set, an error for a node not read from
    /// the store while the task reads under no changeset
    /// ([`Repo::under`]). Such a read works only while the caches still
    /// know the node or who built it, so a test that reaches it fails here
    /// at once, not when a busy server's caches have dropped the entry.
    ///
    /// Under the sweep's `LEEP_TEST_FORGET_LAZY_TREES=log` such a read is
    /// logged as a site even when the caches answer it: emptying them does
    /// not forget who built a tree in this process, so the read would never
    /// miss here, and would on a server that did not build it.
    #[cfg(any(test, feature = "test-hooks"))]
    pub(crate) fn check_read_scope(&self, tree: Hash) -> Result<()> {
        if Self::walk_scope().is_some() {
            return Ok(());
        }
        if matches!(sweep_mode(), Sweep::Log) && !self.scope_required() {
            log_sweep_site(tree, true);
        }
        if self.scope_required() {
            let trace = std::backtrace::Backtrace::force_capture().to_string();
            let frames: Vec<&str> = trace
                .lines()
                .filter(|l| l.contains("leep_") && !l.trim_start().starts_with("at "))
                .collect();
            let e = format!(
                "unstored tree node {tree} read under no changeset: wrap the read in \
                 Repo::under (ADR 0069)\n{}",
                frames.join("\n")
            );
            // Also to stderr: through a server the error is a bare 500.
            eprintln!("LEEP-SCOPE {e}");
            return Err(Error::Other(e));
        }
        Ok(())
    }

    #[cfg(not(any(test, feature = "test-hooks")))]
    #[inline(always)]
    pub(crate) fn check_read_scope(&self, _tree: Hash) -> Result<()> {
        Ok(())
    }

    /// Whether [`Repo::check_read_scope`] is on: a test build with
    /// `LEEP_TEST_REQUIRE_SCOPE=1` or [`LazyTrees::require_scope`] set.
    /// Then a read that a server would let pass on a fallback fails, so
    /// the fallback does not hide a read under the wrong changesets.
    #[cfg(any(test, feature = "test-hooks"))]
    pub(crate) fn scope_required(&self) -> bool {
        static ON: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
        let on = *ON
            .get_or_init(|| std::env::var_os("LEEP_TEST_REQUIRE_SCOPE").is_some_and(|v| v != "0"));
        on || self
            .lazy
            .require_scope
            .load(std::sync::atomic::Ordering::Relaxed)
    }

    #[cfg(not(any(test, feature = "test-hooks")))]
    #[inline(always)]
    pub(crate) fn scope_required(&self) -> bool {
        false
    }

    /// [`Error::missing_tree`] for a node nothing could read or derive.
    /// Under `LEEP_TEST_FORGET_LAZY_TREES` it names the read site; with
    /// `log` the read goes on with the node as remembered. An unscoped read
    /// under `LEEP_TEST_REQUIRE_SCOPE` fails before it gets here.
    pub(crate) fn missing_tree(&self, tree: Hash) -> Result<Arc<TreeNode>> {
        #[cfg(any(test, feature = "test-hooks"))]
        match sweep_mode() {
            Sweep::Off => {}
            Sweep::Fail => eprintln!(
                "LAZY-SWEEP missing tree {tree} under {:?}\n{}",
                Self::walk_scope(),
                std::backtrace::Backtrace::force_capture()
            ),
            Sweep::Log => {
                let shadowed = shadow().lock().unwrap().get(&tree).cloned();
                log_sweep_site(tree, shadowed.is_some());
                if let Some(n) = shadowed {
                    return Ok(n);
                }
            }
        }
        Err(Error::missing_tree(tree))
    }

    /// The nodes among `trees` known not to be stored, so not worth asking
    /// the store for: derived earlier, or roots of trees this process
    /// created without their nodes, derived now. On the filesystem store a
    /// miss rescans the packs, and a slow-path merge that asked the store
    /// for every node of a land's tree before deriving it spent most of its
    /// time there (ADR 0069). A tree stored since is derived anyway, which
    /// gives the same nodes.
    pub(crate) async fn lazy_first(&self, trees: &[Hash]) -> Result<HashMap<Hash, Arc<TreeNode>>> {
        let mut out = HashMap::new();
        let mut derive = Vec::new();
        for t in trees {
            if out.contains_key(t) {
                continue;
            }
            if let Some(n) = self.derived_node(t) {
                self.check_read_scope(*t)?;
                out.insert(*t, n);
            } else if self
                .lazy
                .origin(t)
                .is_some_and(|id| self.lazy.depth(&id).is_some())
            {
                derive.push(*t);
            }
        }
        if !derive.is_empty() {
            out.extend(self.lazy_nodes(&derive).await?);
        }
        Ok(out)
    }

    /// A node derived earlier: by this land batch attempt, which keeps
    /// every node it derived for its whole life, or in the shared cache.
    pub(crate) fn derived_node(&self, tree: &Hash) -> Option<Arc<TreeNode>> {
        if let Some(n) = self.node_memo.as_ref().and_then(|m| m.get_derived(tree)) {
            return Some(n);
        }
        self.lazy.nodes.get(tree)
    }

    /// Rebuild `id`'s tree from the nearest stored tree on its first-parent
    /// chain, checking each tree built against its `root_tree` row. Walks
    /// the chain iteratively, at most [`MAX_LAZY_CHAIN`] changesets.
    pub(crate) async fn derive_tree(&self, id: ChangesetId) -> Result<DerivedTree> {
        match self.derive_tree_with(id, true, true, true).await {
            // A node derived earlier, which the chain started from, left the
            // cache: derive the whole chain from stored trees instead.
            Err(Error::NotFound(_)) => self.derive_tree_with(id, false, true, false).await,
            r => r,
        }
    }

    /// [`Repo::derive_tree`]: starting from nodes derived earlier if
    /// `cached`, keeping the nodes it builds in the shared caches if
    /// `share`, and taking a changeset this process knows a depth for as
    /// unstored, without asking the store, if `depths`.
    async fn derive_tree_with(
        &self,
        id: ChangesetId,
        cached: bool,
        share: bool,
        depths: bool,
    ) -> Result<DerivedTree> {
        let empty = TreeNode::empty_hash();
        // Newest first: the changesets whose trees must be built.
        let mut chain: Vec<(ChangesetId, Changeset, Hash)> = Vec::new();
        let mut cur = id;
        let mut root = self.root_for_lazy(id).await?;
        let (mut base, mut depth) = loop {
            if chain.len() >= MAX_LAZY_CHAIN {
                return Err(Error::no_stored_tree(id, MAX_LAZY_CHAIN));
            }
            let cs = self.get_changeset(cur).await?;
            let parent = cs.parents.first().copied();
            chain.push((cur, cs, root));
            let Some(p) = parent else {
                break (empty, 0);
            };
            let parent_root = self.root_for_lazy(p).await?;
            root = parent_root;
            if parent_root == empty {
                break (empty, 0);
            }
            if cached && self.derived_node(&parent_root).is_some() {
                if let Some(d) = self.lazy.depth(&p) {
                    break (parent_root, d);
                }
            }
            // Known unstored: derive it too rather than ask the store.
            if depths && self.lazy.depth(&p).is_some() {
                cur = p;
                continue;
            }
            if self.read_tree_stored_opt(parent_root).await?.is_some() {
                break (parent_root, 0);
            }
            cur = p;
        };
        let started = std::time::Instant::now();
        let mut local: HashMap<Hash, Arc<TreeNode>> = HashMap::new();
        let mut last = None;
        for (cid, cs, want) in chain.into_iter().rev() {
            self.warm_dirs(base, &cs.changes, &local, cached).await?;
            let reads = Reads::Derive {
                local: &local,
                cached,
            };
            let built = build_tree(self, reads, base, &cs.changes).await?;
            if built.root != want {
                return Err(Error::Storage(format!(
                    "corrupt tree of changeset {cid}: it derives to {}, but its root_tree row \
                     is {want}",
                    built.root
                )));
            }
            depth += 1;
            if share {
                self.lazy.remember(cid, depth, &built.nodes);
            } else {
                self.lazy.remember_origins(cid, depth, &built.nodes);
            }
            self.lazy
                .derivations
                .fetch_add(1, std::sync::atomic::Ordering::Relaxed);
            metrics::counter!("leep_lazy_tree_derivations_total").increment(1);
            for (h, _, n) in &built.nodes {
                local.insert(*h, n.clone());
            }
            base = built.root;
            last = Some(depth);
        }
        metrics::histogram!("leep_lazy_tree_derive_seconds")
            .record(started.elapsed().as_secs_f64());
        if let Some(m) = self.node_memo.as_ref().filter(|_| share) {
            m.insert_derived(&local);
        }
        Ok(DerivedTree {
            depth: last.expect("the chain holds `id`"),
            chain: local,
        })
    }

    /// The root tree of `id`, whose `root_tree` row does not decode: its
    /// changes applied to its first parent's tree, in memory. A parent
    /// whose row does not decode either (or is missing), or whose tree is
    /// not stored, is computed the same way first, on an explicit stack: a
    /// run of damaged rows may be long. It reads only the changesets,
    /// stored nodes and the nodes it built, and writes nothing, neither a
    /// node nor a row: `leep-server repair rederive --kind root_tree`
    /// rewrites the row and `verify` reports it. A parent's tree it had to
    /// build is checked against that parent's row, as a derivation is.
    pub(crate) async fn root_tree_past_damage(&self, id: ChangesetId) -> Result<Hash> {
        use crate::derived::{DerivedKind, RootTree};
        let empty = TreeNode::empty_hash();
        let mut done: HashMap<ChangesetId, Hash> = HashMap::new();
        // Nodes built here that are not stored, which a later build may read.
        let mut local: HashMap<Hash, Arc<TreeNode>> = HashMap::new();
        let mut stack = vec![id];
        while let Some(&x) = stack.last() {
            if done.contains_key(&x) {
                stack.pop();
                continue;
            }
            let cs = self.get_changeset(x).await?;
            let base = match cs.parents.first() {
                None => empty,
                Some(&p) => match done.get(&p) {
                    Some(r) => *r,
                    None => match self.root_row(p).await? {
                        RootRow::Good(r) if self.tree_at_hand(r, &local).await? => r,
                        _ => {
                            stack.push(p);
                            continue;
                        }
                    },
                },
            };
            self.warm_dirs(base, &cs.changes, &local, false).await?;
            let reads = Reads::Derive {
                local: &local,
                cached: false,
            };
            let built = Box::pin(build_tree(self, reads, base, &cs.changes)).await?;
            match self.root_row(x).await? {
                RootRow::Good(want) if built.root != want => {
                    return Err(Error::Storage(format!(
                        "corrupt tree of changeset {x}: it derives to {}, but its root_tree row \
                         is {want}",
                        built.root
                    )));
                }
                RootRow::Damaged => crate::derived::note_damaged_row(RootTree::NAME, x),
                _ => {}
            }
            // A stored root is a whole stored tree (ADR 0069): what was built
            // below it is no longer needed.
            if built.root == empty || self.read_tree_stored_opt(built.root).await?.is_some() {
                local.clear();
            } else {
                for (h, _, n) in built.nodes {
                    local.insert(h, n);
                }
            }
            done.insert(x, built.root);
            stack.pop();
        }
        Ok(done[&id])
    }

    /// `id`'s `root_tree` row, read and decoded.
    async fn root_row(&self, id: ChangesetId) -> Result<RootRow> {
        use crate::derived::RootTree;
        Ok(
            match crate::derived::existing::<RootTree>(self, id).await? {
                None => RootRow::Missing,
                Some(v) => match crate::derived::decode_hash(&v) {
                    Ok(r) => RootRow::Good(r),
                    Err(_) => RootRow::Damaged,
                },
            },
        )
    }

    /// Whether a build may read the tree `root` from the store or `local`.
    async fn tree_at_hand(&self, root: Hash, local: &HashMap<Hash, Arc<TreeNode>>) -> Result<bool> {
        Ok(root == TreeNode::empty_hash()
            || local.contains_key(&root)
            || self.read_tree_stored_opt(root).await?.is_some())
    }

    /// Read the stored directories of `base` on the paths `changes` names
    /// into the node caches, a level at a time with one batched read each,
    /// so the build after it reads them from memory: one by one, a build on
    /// an old tree waited on the store once per directory (ADR 0069).
    async fn warm_dirs(
        &self,
        base: Hash,
        changes: &std::collections::BTreeMap<leep_core::RepoPath, leep_core::FileChange>,
        local: &HashMap<Hash, Arc<TreeNode>>,
        cached: bool,
    ) -> Result<()> {
        // The directories each level needs, by path; level 0 is the root.
        let mut levels: Vec<std::collections::BTreeSet<&str>> =
            vec![std::collections::BTreeSet::from([""])];
        for p in changes.keys() {
            let s = p.as_str();
            for (i, _) in s.match_indices('/') {
                let d = &s[..i];
                let level = d.matches('/').count() + 1;
                if levels.len() <= level {
                    levels.resize_with(level + 1, Default::default);
                }
                levels[level].insert(d);
            }
        }
        let mut nodes: HashMap<&str, Arc<TreeNode>> = HashMap::new();
        for level in &levels {
            let mut want: Vec<(&str, Hash)> = Vec::new();
            for &d in level {
                let h = if d.is_empty() {
                    base
                } else {
                    let (parent, name) = d.rsplit_once('/').unwrap_or(("", d));
                    match nodes.get(parent).and_then(|n| n.entries.get(name)) {
                        Some(leep_core::TreeEntry::Dir { tree }) => *tree,
                        _ => continue,
                    }
                };
                let held = local
                    .get(&h)
                    .cloned()
                    .or_else(|| cached.then(|| self.derived_node(&h)).flatten());
                match held {
                    Some(n) => {
                        nodes.insert(d, n);
                    }
                    None => want.push((d, h)),
                }
            }
            if want.is_empty() {
                continue;
            }
            let hashes: Vec<Hash> = want.iter().map(|(_, h)| *h).collect();
            let found = self.read_trees_stored(&hashes).await?;
            for (d, h) in want {
                // Absent: the build reports it as it would.
                if let Some(n) = found.get(&h) {
                    nodes.insert(d, n.clone());
                }
            }
        }
        Ok(())
    }

    /// How many derivations `parent`'s tree (root `base`) is from a stored
    /// tree: 0 when stored. Reads the root node, which the create that asks
    /// reads next anyway.
    pub(crate) async fn lazy_depth(&self, parent: ChangesetId, base: Hash) -> Result<u32> {
        if base == TreeNode::empty_hash() {
            return Ok(0);
        }
        // A parent whose tree this process built unstored, and has not
        // stored since, is not asked of the store: nearly every create on
        // an unlanded one would miss there exactly (ADR 0070). A tree
        // another process stored since only makes the depth an overcount.
        if let Some(d) = self.lazy.depth(&parent) {
            return Ok(d);
        }
        if self.read_tree_stored_opt(base).await?.is_some() {
            return Ok(0);
        }
        Ok(self.derive_tree(parent).await?.depth)
    }

    /// `id`'s tree nodes the store lacks, children before parents (the root
    /// last). Empty when its tree is stored (its root node present). Read
    /// under `id`, which can derive any of them again. An unstored tree is
    /// derived once, from the nearest stored tree, whatever the caches hold.
    pub(crate) async fn unstored_tree(
        &self,
        id: ChangesetId,
    ) -> Result<Vec<(Hash, Bytes, Arc<TreeNode>)>> {
        Repo::under(
            &[id],
            Box::pin(async {
                let root = self.root_tree(id).await?;
                if self.tree_stored(root).await? {
                    return Ok(Vec::new());
                }
                let chain = self.derive_to_store(id).await?;
                self.unstored_closure(vec![root], &chain, true).await
            }),
        )
        .await
    }

    /// Whether the tree with root `root` is stored: one read, none for the
    /// empty tree or a tree this process knows it left unstored.
    pub(crate) async fn tree_stored(&self, root: Hash) -> Result<bool> {
        Ok(root == TreeNode::empty_hash()
            || (!self.lazy.known_unstored(&root)
                && self.read_tree_stored_opt(root).await?.is_some()))
    }

    /// Every node a derivation of `id`'s tree from the nearest stored tree
    /// on its first-parent chain builds: every node of `id`'s tree the
    /// store lacks, and those of the chain's other trees. The caches are
    /// neither read nor filled: a chain started from a cached node would
    /// leave that node's tree out, and a repack walk through many lazy
    /// heads, which keeps the nodes itself, would push out the nodes
    /// readers use.
    pub(crate) async fn derive_from_stored(
        &self,
        id: ChangesetId,
    ) -> Result<HashMap<Hash, Arc<TreeNode>>> {
        Ok(self.derive_tree_with(id, false, false, false).await?.chain)
    }

    /// [`Repo::derive_from_stored`] for a tree about to be stored: a
    /// changeset this process created or derived unstored is derived too
    /// rather than asked of the store, where on the filesystem store each
    /// miss rescans the packs. One stored since is derived needlessly, and
    /// its nodes written again, which is harmless.
    async fn derive_to_store(&self, id: ChangesetId) -> Result<HashMap<Hash, Arc<TreeNode>>> {
        Ok(self.derive_tree_with(id, false, false, true).await?.chain)
    }

    /// The nodes of the unstored tree `base` that `built` (built on it)
    /// keeps: what storing `built`'s own nodes would leave out. Empty, after
    /// one read of `base`'s root, when `base` is stored, which is the usual
    /// case: a stored root has a whole tree below it. With `parent`, the
    /// changeset whose tree `base` is, that tree is derived once from the
    /// nearest stored tree, whatever the caches hold: a node at a time,
    /// with a full cache, derived the chain again for each node.
    pub(crate) async fn unstored_below(
        &self,
        base: Hash,
        built: &crate::tree_ops::Built,
        parent: Option<ChangesetId>,
    ) -> Result<Vec<(Hash, Bytes, Arc<TreeNode>)>> {
        if base == TreeNode::empty_hash()
            || (!self.lazy.known_unstored(&base)
                && self.read_tree_stored_opt(base).await?.is_some())
        {
            return Ok(Vec::new());
        }
        let own: std::collections::HashSet<Hash> = built.nodes.iter().map(|(h, _, _)| *h).collect();
        let kept: Vec<Hash> = built
            .nodes
            .iter()
            .flat_map(|(_, _, n)| n.entries.values())
            .filter_map(|e| match e {
                leep_core::TreeEntry::Dir { tree } if !own.contains(tree) => Some(*tree),
                _ => None,
            })
            .collect();
        match parent {
            Some(p) => {
                let chain = self.derive_to_store(p).await?;
                self.unstored_closure(kept, &chain, true).await
            }
            None => self.unstored_closure(kept, &HashMap::new(), false).await,
        }
    }

    /// Every node under `roots` the store lacks (derived as reads do, or
    /// from `local`), children before parents. Stops at stored nodes: a
    /// stored node has a whole tree below it. Iterative.
    ///
    /// With `complete`, `local` is a derivation from the nearest stored tree
    /// ([`Repo::derive_from_stored`]): it holds every node of these trees
    /// that tree lacks, so a node in it is written whatever the store holds,
    /// and any other is one of that stored tree's and is asked of the store
    /// alone, not of the caches.
    pub(crate) async fn unstored_closure(
        &self,
        roots: Vec<Hash>,
        local: &HashMap<Hash, Arc<TreeNode>>,
        complete: bool,
    ) -> Result<Vec<(Hash, Bytes, Arc<TreeNode>)>> {
        let empty = TreeNode::empty_hash();
        let mut out = Vec::new();
        let mut seen = std::collections::HashSet::new();
        // A node's encoding and the node, once its children are pushed.
        type Done = Option<(Bytes, Arc<TreeNode>)>;
        let mut stack: Vec<(Hash, Done)> = roots.into_iter().map(|h| (h, None)).collect();
        while let Some((h, done)) = stack.pop() {
            if let Some((bytes, node)) = done {
                out.push((h, bytes, node));
                continue;
            }
            if h == empty || !seen.insert(h) {
                continue;
            }
            // A node known unstored is not asked of the store (a miss can
            // rescan its packs); writing one that is stored after all is
            // harmless.
            let known = match local.get(&h) {
                Some(n) => Some(n.clone()),
                None if complete => None,
                None => self.lazy_first(&[h]).await?.remove(&h),
            };
            let node = match known {
                Some(n) => n,
                None => match self.read_tree_stored_opt(h).await? {
                    Some(_) => continue,
                    None => self.read_tree_shared(h).await?,
                },
            };
            let bytes = Bytes::from(node.encode());
            let dirs: Vec<Hash> = node
                .entries
                .values()
                .filter_map(|e| match e {
                    leep_core::TreeEntry::Dir { tree } => Some(*tree),
                    _ => None,
                })
                .collect();
            stack.push((h, Some((bytes, node))));
            stack.extend(dirs.into_iter().map(|t| (t, None)));
        }
        Ok(out)
    }

    /// Store `id`'s tree if it is not stored: every node but the root, made
    /// durable, then the root, so a root present always means a whole tree.
    /// Returns whether it wrote anything.
    pub async fn materialize_tree(&self, id: ChangesetId) -> Result<bool> {
        let mut nodes: Vec<(Hash, Bytes)> = self
            .unstored_tree(id)
            .await?
            .into_iter()
            .map(|(h, b, _)| (h, b))
            .collect();
        let Some(root) = nodes.pop() else {
            return Ok(false);
        };
        let mut written: Vec<Hash> = nodes.iter().map(|(h, _)| *h).collect();
        written.push(root.0);
        if !nodes.is_empty() {
            self.put_rescuing_many(nodes, &[]).await?;
        }
        self.put_rescuing_many(vec![root], &[]).await?;
        self.lazy.forget_depth(&id);
        if !self.is_staged() {
            self.lazy.forget_stored(&written);
        }
        metrics::counter!("leep_lazy_tree_materialized_total").increment(1);
        Ok(true)
    }
}

/// `LEEP_TEST_FORGET_LAZY_TREES`: unset or `0` off, `log` to record each
/// read site and go on, anything else (the empty string too) to fail there.
#[cfg(any(test, feature = "test-hooks"))]
#[derive(Clone, Copy, PartialEq, Eq)]
enum Sweep {
    Off,
    Fail,
    Log,
}

/// Every unstored node built or derived under
/// `LEEP_TEST_FORGET_LAZY_TREES=log`, by any handle in the process (tests
/// read through cold ones), never forgotten: what [`Repo::missing_tree`]
/// goes on with. A node's hash names it, so one map serves every store.
#[cfg(any(test, feature = "test-hooks"))]
fn shadow() -> &'static Mutex<HashMap<Hash, Arc<TreeNode>>> {
    static SHADOW: std::sync::OnceLock<Mutex<HashMap<Hash, Arc<TreeNode>>>> =
        std::sync::OnceLock::new();
    SHADOW.get_or_init(Default::default)
}

/// Under `LEEP_TEST_FORGET_LAZY_TREES=log`, keep `nodes` for
/// [`Repo::missing_tree`] to go on with.
#[cfg(any(test, feature = "test-hooks"))]
pub(crate) fn sweep_shadow<'a>(nodes: impl IntoIterator<Item = (&'a Hash, &'a Arc<TreeNode>)>) {
    if sweep_mode() == Sweep::Log {
        let mut shadow = shadow().lock().unwrap();
        for (h, n) in nodes {
            shadow.insert(*h, n.clone());
        }
    }
}

#[cfg(not(any(test, feature = "test-hooks")))]
#[inline(always)]
pub(crate) fn sweep_shadow<'a>(_nodes: impl IntoIterator<Item = (&'a Hash, &'a Arc<TreeNode>)>) {}

/// `LEEP_TEST_LAZY_CREATE=1`: every repository creates trees without their
/// nodes, so a sweep reaches the reads of suites that create them stored.
#[cfg(any(test, feature = "test-hooks"))]
pub(crate) fn sweep_forces_lazy_create() -> bool {
    static ON: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *ON.get_or_init(|| std::env::var_os("LEEP_TEST_LAZY_CREATE").is_some_and(|v| v == "1"))
}

#[cfg(not(any(test, feature = "test-hooks")))]
#[inline(always)]
pub(crate) fn sweep_forces_lazy_create() -> bool {
    false
}

#[cfg(any(test, feature = "test-hooks"))]
fn sweep_mode() -> Sweep {
    static MODE: std::sync::OnceLock<Sweep> = std::sync::OnceLock::new();
    *MODE.get_or_init(|| match std::env::var_os("LEEP_TEST_FORGET_LAZY_TREES") {
        None => Sweep::Off,
        Some(v) if v == "0" => Sweep::Off,
        Some(v) if v == "log" => Sweep::Log,
        Some(_) => Sweep::Fail,
    })
}

/// Print a read site that lost a tree, once per site: the walk's changesets
/// (how many) and the leep frames of the stack, outermost last.
#[cfg(any(test, feature = "test-hooks"))]
fn log_sweep_site(tree: Hash, recovered: bool) {
    static SEEN: std::sync::OnceLock<Mutex<std::collections::HashSet<String>>> =
        std::sync::OnceLock::new();
    let trace = std::backtrace::Backtrace::force_capture().to_string();
    let frames: Vec<String> = trace
        .lines()
        .filter_map(|l| l.trim().split_once(": ").map(|(_, f)| f))
        .filter(|f| {
            !f.ends_with("Repo>::missing_tree")
                && !f.ends_with("Repo>::check_read_scope")
                && !f.ends_with("lazy_tree::log_sweep_site")
        })
        .map(|f| f.replace("::{{closure}}", "").replace("::{closure#0}", ""))
        // The frames of leep and of the test itself (an integration test's
        // helpers are not in a `leep_` crate); not the runtime's.
        .filter(|f| {
            const RUNTIME: [&str; 13] = [
                "core::", "<core::", "std::", "<std::", "alloc::", "<alloc::", "tokio::",
                "<tokio::", "futures", "<futures", "test::", "<F as", "__",
            ];
            !RUNTIME.iter().any(|r| f.starts_with(r))
                && !f.contains("futures_util")
                && !matches!(f.as_str(), "start_thread" | "clone3" | "main")
        })
        // Deep enough to reach the test's own frame under the walk-scope
        // wrappers.
        .take(24)
        .collect();
    let scope = Repo::walk_scope().map_or(0, |s| s.len());
    let site = format!("scope={scope} {}", frames.join(" < "));
    if SEEN
        .get_or_init(Default::default)
        .lock()
        .unwrap()
        .insert(site.clone())
    {
        let test = std::thread::current().name().unwrap_or("?").to_string();
        let line =
            format!("LAZY-SWEEP-SITE recovered={recovered} tree={tree} test={test} {site}\n");
        // To a file when named: the test harness keeps a passing test's
        // stderr.
        match std::env::var_os("LEEP_TEST_SWEEP_LOG") {
            Some(path) => {
                use std::io::Write;
                let file = std::fs::OpenOptions::new()
                    .create(true)
                    .append(true)
                    .open(path);
                if let Ok(mut f) = file {
                    let _ = f.write_all(line.as_bytes());
                }
            }
            None => eprint!("{line}"),
        }
    }
}

/// What a `root_tree` row holds ([`Repo::root_tree_past_damage`]).
enum RootRow {
    Good(Hash),
    Damaged,
    Missing,
}
