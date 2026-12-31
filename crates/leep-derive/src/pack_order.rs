//! The order to pack blobs in, and the base to compress each against
//! (ADR 0029). A file version's base is the previous content at the same
//! path; a tree node's base is the node of the same directory in the first
//! parent. Both come from one walk over every changeset, oldest generation
//! first, so a base is always listed before the objects based on it. An
//! incremental repack walks only the changesets whose objects are loose.

use std::collections::{HashMap, HashSet};
use std::sync::Arc;

use bytes::Bytes;
use leep_core::intern::{HashIds, PackHints, NO_ID};
use leep_core::{ChangesetId, Error, Hash, Result, TreeEntry, TreeNode};

use crate::derived::{decode_hash, DerivedKind, RootTree};
use crate::tree_ops::TreeView;
use crate::Repo;

const PAGE: usize = 1000;

/// A cap on the derived nodes one [`pack_order_where`] walk keeps, counted
/// as what it keeps, their encoding (decoded, the same nodes took over
/// three times that). A hard one, checked before a tree's nodes are added.
/// Without it they would scale only with the walked range (the nodes the
/// derivations of the lazy trees it passes through build, each distinct
/// node once, never all of history), but that range is unbounded for a
/// full repack and up to `walk_limit` changesets otherwise. Past the cap
/// the walk stops at every unstored tree it meets after, deriving none of
/// them, as it did before it went through them, and says so in
/// [`PackOrder::truncated`]; the repack still packs what it misses, whole.
pub const MAX_WALK_UNSTORED_BYTES: usize = 86 << 20;

#[derive(Debug, Default)]
pub struct PackOrder {
    /// Objects in write order, each with the object to delta it against.
    pub objects: PackHints,
    pub changesets: u64,
    /// The walk lists less than it should within what it walked: it
    /// stopped at a tree it could not go through (one it could not read or
    /// derive, or past [`MAX_WALK_UNSTORED_BYTES`]), or lost a parent's
    /// node it could not read as a base. Not a figure to remember.
    pub truncated: bool,
    /// The walk reached its changeset limit with more history to walk.
    /// What it found is exact for the `limit` changesets it took, and a
    /// walk again from the same refs takes the same ones, depth first, and
    /// finds no more, so unlike `truncated` its figures may be remembered.
    /// With `late` ([`pack_order_where_late`]) that holds only while the
    /// same trees are late: what is loose or newly packed decides too.
    pub limited: bool,
    /// Root trees of ref heads the walk stopped at without taking them:
    /// trees it neither went through nor could tell were stored after the
    /// caller looked. A caller that knows where its trees are tells a head
    /// in history it rightly left out from one it could not judge.
    pub stopped_heads: Vec<Hash>,
}

/// Every stored changeset (not only those on refs), parents before children,
/// numbered: ids in `ids`, and the order and each one's first parent (stored
/// or not) as numbers. Numbers instead of maps of `ChangesetId`: Linux has
/// 1.5 million changesets.
struct Changesets {
    ids: HashIds,
    order: Vec<u32>,
    first_parent: Vec<u32>,
}

async fn oldest_first(repo: &Repo) -> Result<Changesets> {
    let mut ids = HashIds::new();
    let mut stored: Vec<bool> = Vec::new();
    let mut first_parent: Vec<u32> = Vec::new();
    // Distinct stored-or-not parents of each listed changeset, as
    // (child, parent) edges.
    let mut edges: Vec<(u32, u32)> = Vec::new();
    let mut after = None;
    let number =
        |ids: &mut HashIds, stored: &mut Vec<bool>, fp: &mut Vec<u32>, id: &ChangesetId| {
            let (n, new) = ids.insert(&id.0);
            if new {
                stored.push(false);
                fp.push(NO_ID);
            }
            n
        };
    loop {
        let page = repo.meta().list_changesets(after, PAGE).await?;
        let Some(last) = page.last().copied() else {
            break;
        };
        after = Some(last);
        let parents = repo.meta().get_parents(&page).await?;
        for (id, ps) in page.iter().zip(parents) {
            let ps = match ps {
                Some(ps) => ps,
                None => repo.get_changeset(*id).await?.parents,
            };
            let n = number(&mut ids, &mut stored, &mut first_parent, id);
            stored[n as usize] = true;
            let mut ps: Vec<u32> = ps
                .iter()
                .map(|p| number(&mut ids, &mut stored, &mut first_parent, p))
                .collect();
            first_parent[n as usize] = ps.first().copied().unwrap_or(NO_ID);
            ps.sort_unstable();
            ps.dedup();
            edges.extend(ps.into_iter().map(|p| (n, p)));
        }
    }
    // Parents that are not stored are ignored.
    edges.retain(|&(_, p)| stored[p as usize]);
    let n = ids.len();
    let mut waiting = vec![0u32; n];
    // Children of each changeset, as a compressed adjacency list.
    let mut child_at = vec![0u32; n + 1];
    for &(c, p) in &edges {
        waiting[c as usize] += 1;
        child_at[p as usize + 1] += 1;
    }
    for i in 0..n {
        child_at[i + 1] += child_at[i];
    }
    let mut children = vec![0u32; edges.len()];
    let mut fill = child_at.clone();
    for &(c, p) in &edges {
        children[fill[p as usize] as usize] = c;
        fill[p as usize] += 1;
    }
    drop(fill);
    // Kahn's algorithm, iteratively. A child's generation is one more than
    // its highest parent's, which is final by the time the child is ready.
    let mut generation = vec![0u64; n];
    let mut ready: Vec<u32> = (0..n as u32)
        .filter(|&i| stored[i as usize] && waiting[i as usize] == 0)
        .collect();
    for &i in &ready {
        generation[i as usize] = 1;
    }
    let mut order: Vec<u32> = Vec::new();
    while let Some(i) = ready.pop() {
        order.push(i);
        let g = generation[i as usize];
        for &c in &children[child_at[i as usize] as usize..child_at[i as usize + 1] as usize] {
            let c = c as usize;
            generation[c] = generation[c].max(g + 1);
            waiting[c] -= 1;
            if waiting[c] == 0 {
                ready.push(c as u32);
            }
        }
    }
    order.sort_unstable_by_key(|&i| (generation[i as usize], *ids.hash(i)));
    Ok(Changesets {
        ids,
        order,
        first_parent,
    })
}

/// Root trees of `ids`, read in one round trip where stored.
async fn root_trees(repo: &Repo, ids: &[ChangesetId]) -> Result<Vec<Hash>> {
    let keys: Vec<Hash> = ids.iter().map(|id| id.0).collect();
    let values = repo.meta().get_derived_many(RootTree::NAME, &keys).await?;
    let mut out = Vec::with_capacity(ids.len());
    for (id, v) in ids.iter().zip(values) {
        out.push(match v.map(|v| decode_hash(&v)) {
            Some(Ok(h)) => h,
            _ => repo.root_tree(*id).await?,
        });
    }
    repo.note_roots(ids.iter().copied().zip(&out));
    Ok(out)
}

/// Walk every changeset's root tree against its first parent's, skipping
/// equal subtrees, and list each new tree node and file version once.
pub async fn pack_order(repo: &Repo) -> Result<PackOrder> {
    let cs = oldest_first(repo).await?;
    let mut walk = Walk::default();
    // Root tree of each changeset walked, as a walk id.
    let mut roots = vec![NO_ID; cs.ids.len()];
    for chunk in cs.order.chunks(PAGE) {
        let ids: Vec<ChangesetId> = chunk
            .iter()
            .map(|&i| ChangesetId(*cs.ids.hash(i)))
            .collect();
        for (&i, root) in chunk.iter().zip(root_trees(repo, &ids).await?) {
            let parent_root = match cs.first_parent[i as usize] {
                NO_ID => None,
                p => match roots[p as usize] {
                    NO_ID => Some(repo.root_tree(ChangesetId(*cs.ids.hash(p))).await?),
                    r => Some(*walk.ids.hash(r)),
                },
            };
            let id = ChangesetId(*cs.ids.hash(i));
            let mut under = vec![id];
            if let Some(p) = cs.first_parent.get(i as usize).filter(|p| **p != NO_ID) {
                under.push(ChangesetId(*cs.ids.hash(*p)));
            }
            let read = walk.changeset(repo, root, parent_root, &|_| true, &|_| true);
            roots[i as usize] = Repo::under(&under, Box::pin(read)).await?;
        }
    }
    walk.warn_stops();
    let truncated = walk.truncated;
    Ok(PackOrder {
        objects: walk.into_hints(),
        changesets: cs.order.len() as u64,
        truncated,
        limited: false,
        stopped_heads: Vec::new(),
    })
}

/// Like [`pack_order`], for an incremental repack: only the changesets whose
/// objects are still loose, and only their loose objects. Walks back from
/// every ref tip and stops at a changeset whose root tree is not loose: a
/// repack packed everything stored before it, and a tree node is stored
/// after the nodes and blobs it names. So the cost is the new history, not
/// all of it. An object the walk misses (an upload no ref reaches, a node a
/// concurrent repack listed out of order) is still packed, whole.
pub async fn pack_order_loose(
    repo: &Repo,
    is_loose: &(dyn Fn(&Hash) -> bool + Sync),
) -> Result<PackOrder> {
    pack_order_where(repo, is_loose, is_loose, usize::MAX).await
}

/// Like [`pack_order_loose`], for a merge of packs (ADR 0068) or a batch
/// of the automatic delta repack (ADR 0100): lists the objects `wanted`
/// accepts, walking back from every ref tip through each changeset whose
/// root tree `wanted` or `walk_through` accepts (a land's copy has its tree
/// in a land pack, a fast-forwarded create its tree loose), and down
/// through every tree node either accepts, and at most `limit` changesets,
/// so a store whose loose objects are never packed does not walk all of its
/// history every time. An object the walk does not reach is still packed by
/// the repack, whole.
///
/// Where it would stop, it first checks whether the root tree is stored at
/// all: a lazy create's (ADR 0069) is not, so a fast-forwarded stack's
/// members below its tip and heads set by a plain ref update (mirror
/// imports, a working copy's unlanded commit) would stop the walk, and the
/// history below them would never be judged. Through such a tree it walks
/// the nodes a derivation from the nearest stored tree builds, kept by the
/// walk itself (the bounded caches evict them on a busy server, up to
/// [`MAX_WALK_UNSTORED_BYTES`]). Those nodes are listed only if `wanted`
/// accepts them (stored since), and a node based on one that is not takes
/// that node's own base, so a stack tip is compressed against the stored
/// tree below the stack.
///
/// [`PackOrder::truncated`] says the walk lists less than it should. Two
/// kinds of read error set it instead of failing the walk, with one
/// warning per walk, so a corrupt node there does not fail every repack:
/// a root it cannot check or derive where it would stop (the walk stops at
/// that changeset), and a first parent's node it cannot read (lost as a
/// base). Any other read error still fails the walk. The cap sets it too;
/// `limit` sets [`PackOrder::limited`] instead, when it stops the walk
/// short of a changeset it would have taken.
///
/// Cost, per walk: one read per root where the walk would stop, and one
/// derivation per lazy head (a stack's members below it come with its
/// chain), which reads the stored directories on the paths the chain
/// changed, at most [`crate::lazy_tree::MAX_LAZY_CHAIN`] changesets down.
pub async fn pack_order_where(
    repo: &Repo,
    wanted: &(dyn Fn(&Hash) -> bool + Sync),
    walk_through: &(dyn Fn(&Hash) -> bool + Sync),
    limit: usize,
) -> Result<PackOrder> {
    pack_order_where_late(repo, wanted, walk_through, &|_| false, limit).await
}

/// [`pack_order_where`] for a caller whose `walk_through` is a listing
/// taken before the walk: where the walk would stop at a changeset's root
/// tree, it goes through it if `late` says the tree was stored since (a
/// land that arrived after the listing), so the history below it is still
/// walked. The late tree is not listed, but it is entered where `late`
/// says its nodes were stored since too, so the land's objects the listing
/// caught (stored before its root, a land in flight) get their bases.
/// `late` runs only for those changesets: once at the root, and once per
/// node of theirs the walk would not enter otherwise.
pub async fn pack_order_where_late(
    repo: &Repo,
    wanted: &(dyn Fn(&Hash) -> bool + Sync),
    walk_through: &(dyn Fn(&Hash) -> bool + Sync),
    late: &(dyn Fn(&Hash) -> bool + Sync),
    limit: usize,
) -> Result<PackOrder> {
    walk_where(
        repo,
        wanted,
        walk_through,
        late,
        limit,
        MAX_WALK_UNSTORED_BYTES,
    )
    .await
}

/// [`pack_order_where_late`], keeping at most `cap` bytes of derived nodes.
async fn walk_where(
    repo: &Repo,
    wanted: &(dyn Fn(&Hash) -> bool + Sync),
    walk_through: &(dyn Fn(&Hash) -> bool + Sync),
    late: &(dyn Fn(&Hash) -> bool + Sync),
    limit: usize,
    cap: usize,
) -> Result<PackOrder> {
    let empty = TreeNode::empty_hash();
    let mut seen: HashSet<ChangesetId> = HashSet::new();
    let mut stack: Vec<ChangesetId> = repo.meta().list_refs().await?.into_values().collect();
    let heads: HashSet<ChangesetId> = stack.iter().copied().collect();
    let mut stopped_heads = Vec::new();
    // Changesets taken only because `late` accepted their root.
    let mut late_ids: HashSet<ChangesetId> = HashSet::new();
    let mut found: Vec<(u64, ChangesetId, Option<ChangesetId>)> = Vec::new();
    let mut roots: HashMap<ChangesetId, Hash> = HashMap::new();
    let mut walk = Walk {
        cap,
        ..Walk::default()
    };
    while let Some(id) = stack.pop() {
        if !seen.insert(id) {
            continue;
        }
        let root = repo.root_tree(id).await?;
        let accepted = root == empty || wanted(&root) || walk_through(&root);
        if found.len() >= limit {
            // Limited only by a changeset the walk would have taken.
            let lazy = walk.unstored.contains_key(&root);
            if accepted || lazy || late(&root) || walk.unstored_at_limit(repo, root).await {
                walk.limited = true;
                break;
            }
            continue;
        }
        // A stack member below a lazy head came with the head's chain: taken
        // from the walk's own map, before `late` costs it a stat, and its
        // nodes are entered from that map.
        if !accepted && !walk.unstored.contains_key(&root) {
            if late(&root) {
                late_ids.insert(id);
            } else if !walk.keep_unstored(repo, id, root).await {
                if heads.contains(&id) {
                    stopped_heads.push(root);
                }
                continue;
            }
        }
        roots.insert(id, root);
        let parents = repo.get_changeset(id).await?.parents;
        found.push((repo.generation(id).await?, id, parents.first().copied()));
        stack.extend(parents);
    }
    found.sort();
    let through_or_late = |h: &Hash| walk_through(h) || late(h);
    for &(_, id, first_parent) in &found {
        let parent_root = match first_parent {
            Some(p) => match roots.get(&p) {
                Some(r) => Some(*r),
                None => Some(repo.root_tree(p).await?),
            },
            None => None,
        };
        let under: Vec<ChangesetId> = std::iter::once(id).chain(first_parent).collect();
        let descend: &(dyn Fn(&Hash) -> bool + Sync) = if late_ids.contains(&id) {
            &through_or_late
        } else {
            walk_through
        };
        let read = walk.changeset(repo, roots[&id], parent_root, wanted, descend);
        Repo::under(&under, Box::pin(read)).await?;
    }
    walk.warn_stops();
    let (truncated, limited) = (walk.truncated, walk.limited);
    Ok(PackOrder {
        objects: walk.into_hints(),
        changesets: found.len() as u64,
        truncated,
        limited,
        stopped_heads,
    })
}

/// Walk state, with every hash it meets numbered once in `ids`.
#[derive(Default)]
struct Walk {
    ids: HashIds,
    /// Objects in write order, with their bases, as ids.
    objects: Vec<(u32, u32)>,
    /// One bit per id: listed (or refused) already.
    seen: Vec<u64>,
    /// Last object listed at each path: the base when the first parent has
    /// nothing there (a file deleted and re-added, or added on a side branch).
    last_at: HashMap<String, u32>,
    /// Derived nodes of the unstored trees walked through, encoded (what
    /// [`Walk::view`] reads), kept here and not only in the bounded caches,
    /// which evict them under many lazy heads.
    unstored: HashMap<Hash, Bytes>,
    /// Bytes `unstored` holds, counted as [`MAX_WALK_UNSTORED_BYTES`] is,
    /// and the most it may.
    unstored_bytes: Held,
    cap: usize,
    /// `unstored` reached `cap`: no tree is derived any more.
    capped: bool,
    /// The walk stopped at a tree it could not go through.
    truncated: bool,
    /// The walk stopped at its changeset limit with more to walk.
    limited: bool,
    /// Trees that could not be read or derived, and the first (where, and
    /// its error): one warning a walk, not one per tree.
    stops: u64,
    first_stop: Option<(String, String)>,
    /// Per unstored node walked, its own base: a node based on it takes
    /// that instead, as no pack holds it.
    unstored_base: HashMap<u32, u32>,
}

/// Bytes of derived nodes a walk holds, in the gauge
/// `leep_repack_walk_node_bytes` until the walk ends, however it ends.
#[derive(Default)]
struct Held(usize);

impl Held {
    fn add(&mut self, bytes: usize) {
        self.0 += bytes;
        metrics::gauge!("leep_repack_walk_node_bytes").increment(bytes as f64);
    }
}

impl Drop for Held {
    fn drop(&mut self) {
        metrics::gauge!("leep_repack_walk_node_bytes").decrement(self.0 as f64);
    }
}

impl Walk {
    fn id(&mut self, hash: &Hash) -> u32 {
        let (id, new) = self.ids.insert(hash);
        if new && self.seen.len() * 64 <= id as usize {
            self.seen.push(0);
        }
        id
    }

    fn is_seen(&self, id: u32) -> bool {
        self.seen[id as usize / 64] & (1 << (id % 64)) != 0
    }

    /// Mark `id` seen; `false` if it was already.
    fn see(&mut self, id: u32) -> bool {
        let was = self.is_seen(id);
        self.seen[id as usize / 64] |= 1 << (id % 64);
        !was
    }

    /// Whether the walk should go through `id`, whose root tree `root`
    /// neither callback accepts: only if that tree is not stored, keeping
    /// the nodes its derivation builds. One store read when it is stored.
    /// Never an error: a tree it cannot read or derive ends the walk there.
    async fn keep_unstored(&mut self, repo: &Repo, id: ChangesetId, root: Hash) -> bool {
        // A stack member below a lazy head came with the head's chain.
        if self.unstored.contains_key(&root) {
            return true;
        }
        // Past the cap nothing more is kept, so nothing more is derived.
        if self.capped {
            return false;
        }
        match repo.tree_stored(root).await {
            Ok(true) => return false,
            Ok(false) => {}
            Err(e) => return self.stop(|| format!("changeset {id}"), e),
        }
        let chain = match repo.derive_from_stored(id).await {
            Ok(c) => c,
            Err(e) => return self.stop(|| format!("changeset {id}"), e),
        };
        // Encoded without spare room: a walk may keep them for minutes.
        let new: Vec<(Hash, Bytes)> = chain
            .into_iter()
            .filter(|(h, _)| !self.unstored.contains_key(h))
            .map(|(h, n)| (h, Bytes::from(n.encode().into_boxed_slice())))
            .collect();
        let added: usize = new.iter().map(|(_, b)| b.len()).sum();
        if self.unstored_bytes.0 + added > self.cap {
            tracing::warn!(
                bytes = self.unstored_bytes.0,
                cap = self.cap,
                "the repack walk holds as many derived tree nodes as it may; it stops at \
                 unstored trees from here"
            );
            self.capped = true;
            self.truncated = true;
            return false;
        }
        self.unstored_bytes.add(added);
        self.unstored.extend(new);
        true
    }

    /// Past the walk's limit, whether the walk would have taken the
    /// changeset with root tree `root`, which neither callback accepts: it
    /// is unstored (walked through, or a stop if it does not derive) or
    /// unreadable (a stop). Without deriving it.
    async fn unstored_at_limit(&self, repo: &Repo, root: Hash) -> bool {
        self.unstored.contains_key(&root)
            || (!self.capped && !matches!(repo.tree_stored(root).await, Ok(true)))
    }

    /// The walk could not read or derive a tree (`at` says where): it
    /// lists less than it should.
    fn stop(&mut self, at: impl FnOnce() -> String, e: Error) -> bool {
        self.truncated = true;
        self.stops += 1;
        self.first_stop.get_or_insert_with(|| (at(), e.to_string()));
        false
    }

    /// One warning for every tree the walk could not read or derive.
    fn warn_stops(&self) {
        if let Some((at, e)) = &self.first_stop {
            tracing::warn!(
                trees = self.stops,
                first = %at,
                error = %e,
                "the repack walk could not read or derive some trees: it stopped at their \
                 changesets, or lost them as bases; the repack packs what the walk missed whole"
            );
        }
    }

    /// The node `tree` as a view: from the walk's derived nodes, else read.
    async fn view(&self, repo: &Repo, tree: Hash) -> Result<Arc<TreeView>> {
        match self.unstored.get(&tree) {
            Some(b) => Ok(Arc::new(TreeView::parse(b.clone())?)),
            None => repo.read_tree_view(tree).await,
        }
    }

    /// `base`, or the base of the unstored node it names.
    fn stored_base(&self, base: u32) -> u32 {
        self.unstored_base.get(&base).copied().unwrap_or(base)
    }

    fn into_hints(self) -> PackHints {
        PackHints {
            hashes: self.ids.into_hashes(),
            objects: self.objects,
        }
    }

    /// List the objects of the changeset with root tree `root` that its
    /// first parent (root tree `parent_root`) lacks, oldest generation first
    /// across calls. Objects `wanted` refuses are not listed, and the
    /// subtree of a node both `wanted` and `descend` refuse is not entered;
    /// they still serve as bases. Returns the id of `root`.
    async fn changeset(
        &mut self,
        repo: &Repo,
        root: Hash,
        parent_root: Option<Hash>,
        wanted: &(dyn Fn(&Hash) -> bool + Sync),
        descend: &(dyn Fn(&Hash) -> bool + Sync),
    ) -> Result<u32> {
        let empty = TreeNode::empty_hash();
        let root_id = self.id(&root);
        let parent_id = parent_root.map_or(NO_ID, |r| self.id(&r));
        let mut stack: Vec<(u32, u32, String)> = vec![(root_id, parent_id, String::new())];
        while let Some((tree_id, old_id, path)) = stack.pop() {
            if !self.see(tree_id) {
                continue;
            }
            let previous = self.last_at.get(&path).copied().unwrap_or(NO_ID);
            let tree = *self.ids.hash(tree_id);
            self.last_at.insert(path.clone(), tree_id);
            if tree == empty {
                // The empty node is never stored; read_tree answers it.
                continue;
            }
            let want = wanted(&tree);
            let unstored = self.unstored.contains_key(&tree);
            if !want && !unstored && !descend(&tree) {
                continue;
            }
            // Shared: the parent's node read here is usually the node the
            // parent's own walk just read.
            let node = self.view(repo, tree).await?;
            let old_node = match old_id {
                NO_ID => None,
                o if *self.ids.hash(o) == empty => None,
                // A parent's node that is missing (an unstored tree that no
                // longer derives) or cannot be read (a corrupt node at the
                // boundary, say) is only lost as a base: that fails no
                // repack, but makes the walk an under-count.
                o => {
                    let old = *self.ids.hash(o);
                    match self.view(repo, old).await {
                        Ok(v) => Some(v),
                        Err(e) => {
                            self.stop(|| format!("tree {old}, a parent's"), e);
                            None
                        }
                    }
                }
            };
            // A parent's node that could not be read is no base: the
            // repack, and a consolidation measuring its gain, would fail to
            // read it too.
            let base = match old_id {
                o if o != NO_ID && o != tree_id && old_node.is_some() => o,
                o if o == previous => NO_ID,
                _ => previous,
            };
            let base = match self.stored_base(base) {
                b if b == tree_id => NO_ID,
                b => b,
            };
            // A derived node `wanted` accepts was stored since (by a
            // materialized tip that shares it, say): listed as any other.
            if want {
                self.objects.push((tree_id, base));
            } else if unstored {
                self.unstored_base.insert(tree_id, base);
            }
            for item in node.entries() {
                let (name, entry) = item?;
                let child_path = if path.is_empty() {
                    name.to_string()
                } else {
                    format!("{path}/{name}")
                };
                let before = match &old_node {
                    Some(n) => n.get(name)?,
                    None => None,
                };
                let before = before.as_ref();
                match &entry {
                    TreeEntry::File { content, .. } => {
                        let content_id = self.id(content);
                        if !self.see(content_id) {
                            continue;
                        }
                        let base = match before {
                            Some(TreeEntry::File { content: c, .. }) if c != content => self.id(c),
                            _ => self.last_at.get(&child_path).copied().unwrap_or(NO_ID),
                        };
                        self.last_at.insert(child_path, content_id);
                        if wanted(content) {
                            let base = if base == content_id { NO_ID } else { base };
                            self.objects.push((content_id, base));
                        }
                    }
                    TreeEntry::Dir { tree: child } => {
                        let child_id = self.id(child);
                        let old_child = match before {
                            Some(TreeEntry::Dir { tree: t }) => self.id(t),
                            _ => NO_ID,
                        };
                        if !self.is_seen(child_id) {
                            stack.push((child_id, old_child, child_path));
                        }
                    }
                }
            }
        }
        Ok(root_id)
    }
}

#[cfg(test)]
mod tests {
    use std::collections::BTreeMap;
    use std::sync::Arc;

    use bytes::Bytes;
    use leep_core::memory::{MemoryBlobStore, MemoryMetaStore};
    use leep_core::{BlobMeta, BlobStore, Changeset, FileChange, FileKind, RepoPath};

    use super::*;

    async fn commit(r: &Repo, parents: &[ChangesetId], files: &[(&str, &str)]) -> ChangesetId {
        let mut changes = BTreeMap::new();
        for (p, t) in files {
            let content = r.blobs().put(Bytes::from(t.to_string())).await.unwrap();
            changes.insert(
                RepoPath::new(*p).unwrap(),
                FileChange::Modify {
                    content,
                    kind: FileKind::Regular,
                    size: t.len() as u64,
                },
            );
        }
        let cs = Changeset {
            parents: parents.to_vec(),
            author: "t".into(),
            timestamp: 1,
            message: format!("{files:?}"),
            changes,
            extra: BTreeMap::new(),
        };
        let id = r.meta().put_changeset(&cs).await.unwrap();
        r.root_tree(id).await.unwrap();
        id
    }

    #[tokio::test]
    async fn bases_are_previous_versions_and_come_first() {
        let r = Repo::new(
            Arc::new(MemoryBlobStore::new()),
            Arc::new(MemoryMetaStore::new()),
        );
        let a = commit(&r, &[], &[("src/a.rs", "v1"), ("README", "r1")]).await;
        let b = commit(&r, &[a], &[("src/a.rs", "v2")]).await;
        let c = commit(&r, &[b], &[("src/a.rs", "v3"), ("src/new.rs", "n")]).await;
        let order = pack_order(&r).await.unwrap();
        assert_eq!(order.changesets, 3);
        let pos: HashMap<Hash, usize> = order
            .objects
            .iter()
            .enumerate()
            .map(|(i, (h, _))| (h, i))
            .collect();
        assert_eq!(pos.len(), order.objects.len(), "each object once");
        let base_of: HashMap<Hash, Option<Hash>> = order.objects.iter().collect();
        let h = |t: &str| Hash::of_blob(t.as_bytes());
        assert_eq!(base_of[&h("v2")], Some(h("v1")));
        assert_eq!(base_of[&h("v3")], Some(h("v2")));
        assert_eq!(base_of[&h("v1")], None);
        assert_eq!(base_of[&h("n")], None);
        assert_eq!(base_of[&h("r1")], None);
        // Root trees and the src/ nodes are each based on the parent's.
        let (ra, rb, rc) = (
            r.root_tree(a).await.unwrap(),
            r.root_tree(b).await.unwrap(),
            r.root_tree(c).await.unwrap(),
        );
        assert_eq!(base_of[&rb], Some(ra));
        assert_eq!(base_of[&rc], Some(rb));
        let src = |root: Hash| {
            let r = r.clone();
            async move {
                match r.read_tree(root).await.unwrap().entries["src"] {
                    TreeEntry::Dir { tree } => tree,
                    _ => unreachable!(),
                }
            }
        };
        assert_eq!(base_of[&src(rc).await], Some(src(rb).await));
        for (h, b) in order.objects.iter() {
            if let Some(b) = b {
                assert!(pos[&b] < pos[&h], "a base comes before its delta");
            }
            assert!(r.blobs().contains(&h).await.unwrap());
        }
    }

    /// Only the changesets after the packed ones are walked, and only their
    /// loose objects listed; a base in a pack is still named.
    #[tokio::test]
    async fn the_loose_walk_stops_at_packed_history() {
        let r = Repo::new(
            Arc::new(MemoryBlobStore::new()),
            Arc::new(MemoryMetaStore::new()),
        );
        let mut tip = commit(&r, &[], &[("src/a.rs", "v0"), ("README", "r1")]).await;
        for i in 1..50 {
            tip = commit(&r, &[tip], &[("src/a.rs", &format!("v{i}"))]).await;
        }
        let rf = |r: &Repo, to| {
            let r = r.clone();
            async move {
                assert!(r
                    .meta()
                    .cas_ref("main", r.meta().get_ref("main").await.unwrap(), Some(to))
                    .await
                    .unwrap());
            }
        };
        rf(&r, tip).await;
        // Everything so far is "packed".
        let full = pack_order(&r).await.unwrap();
        let packed: HashSet<Hash> = full.objects.iter().map(|(h, _)| h).collect();
        let b = commit(&r, &[tip], &[("src/a.rs", "v50"), ("src/new.rs", "n")]).await;
        let side = commit(&r, &[tip], &[("side.txt", "s")]).await;
        let m = commit(&r, &[b, side], &[("src/a.rs", "v51")]).await;
        rf(&r, m).await;
        let is_loose = |h: &Hash| !packed.contains(h);
        let order = pack_order_loose(&r, &is_loose).await.unwrap();
        assert_eq!(order.changesets, 3, "only the new changesets");
        let base_of: HashMap<Hash, Option<Hash>> = order.objects.iter().collect();
        let h = |t: &str| Hash::of_blob(t.as_bytes());
        assert_eq!(base_of[&h("v50")], Some(h("v49")), "a packed base is named");
        assert_eq!(base_of[&h("v51")], Some(h("v50")));
        assert!(base_of.contains_key(&h("s")) && base_of.contains_key(&h("n")));
        assert!(order.objects.iter().all(|(h, _)| is_loose(&h)));
        // Every loose object a ref reaches is listed: the new versions, and
        // the root and src/ nodes of the three new changesets (one shared).
        let full = pack_order(&r).await.unwrap();
        let loose: HashSet<Hash> = full
            .objects
            .iter()
            .map(|(h, _)| h)
            .filter(|h| is_loose(h))
            .collect();
        let listed: HashSet<Hash> = order.objects.iter().map(|(h, _)| h).collect();
        assert_eq!(listed, loose);
    }

    fn lazy_repo() -> Repo {
        Repo::new(
            Arc::new(MemoryBlobStore::new()),
            Arc::new(MemoryMetaStore::new()),
        )
        .with_lazy_create_trees(true)
    }

    /// A client's create on `parent`: on a lazy repository its tree is not
    /// stored (ADR 0069).
    async fn create(r: &Repo, parent: ChangesetId, files: &[(&str, &str)]) -> ChangesetId {
        let mut changes = BTreeMap::new();
        for (p, t) in files {
            let content = r.put_blob(Bytes::from(t.to_string())).await.unwrap();
            changes.insert(
                RepoPath::new(*p).unwrap(),
                FileChange::Modify {
                    content,
                    kind: FileKind::Regular,
                    size: t.len() as u64,
                },
            );
        }
        r.create_changeset(Changeset {
            parents: vec![parent],
            author: "t".into(),
            timestamp: 1,
            message: format!("{files:?}"),
            changes,
            extra: BTreeMap::new(),
        })
        .await
        .unwrap()
    }

    async fn stored(r: &Repo) -> HashSet<Hash> {
        let mut out = HashSet::new();
        let mut after = None;
        loop {
            let page = r.blobs().list_page(after, 1000).await.unwrap();
            let Some(last) = page.last() else {
                return out;
            };
            after = Some(last.hash);
            out.extend(page.iter().map(|b| b.hash));
        }
    }

    async fn set_ref(r: &Repo, name: &str, to: ChangesetId) {
        let old = r.meta().get_ref(name).await.unwrap();
        assert!(r.meta().cas_ref(name, old, Some(to)).await.unwrap());
    }

    /// A fast-forwarded stack has its tip's tree stored and its members'
    /// not: the walk goes on through the members down to the stored tree
    /// below, and the tip's nodes are based on that tree's, as no pack
    /// holds the members' nodes.
    #[tokio::test]
    async fn the_walk_goes_through_unstored_trees() {
        let r = lazy_repo();
        let base = commit(
            &r,
            &[],
            &[("src/a.rs", "v0"), ("src/deep/b.rs", "b0"), ("README", "r")],
        )
        .await;
        let packed = stored(&r).await;
        let mut tip = base;
        let mut members = Vec::new();
        for i in 1..=5 {
            let v = format!("v{i}");
            let b = format!("b{i}");
            let mut files = vec![("src/a.rs", v.as_str())];
            if i % 2 == 0 {
                files.push(("src/deep/b.rs", b.as_str()));
            }
            tip = create(&r, tip, &files).await;
            members.push(tip);
        }
        for m in &members {
            let root = r.root_tree(*m).await.unwrap();
            assert!(!r.blobs().contains(&root).await.unwrap(), "lazy");
        }
        assert!(r.materialize_tree(tip).await.unwrap());
        set_ref(&r, "main", tip).await;
        let loose: HashSet<Hash> = stored(&r).await.difference(&packed).copied().collect();
        let is_loose = |h: &Hash| loose.contains(h);
        let order = pack_order_where(&r, &is_loose, &is_loose, usize::MAX)
            .await
            .unwrap();
        assert_eq!(order.changesets, 5, "the stack, not only its tip");
        assert!(!order.truncated);
        let base_of: HashMap<Hash, Option<Hash>> = order.objects.iter().collect();
        let h = |t: &str| Hash::of_blob(t.as_bytes());
        for i in 1..=5 {
            assert_eq!(
                base_of[&h(&format!("v{i}"))],
                Some(h(&format!("v{}", i - 1)))
            );
        }
        assert_eq!(base_of[&h("b4")], Some(h("b2")));
        // The tip's nodes: based on the stored tree below the stack.
        let dir = |root: Hash, name: &'static str| {
            let r = r.clone();
            async move {
                match r.read_tree(root).await.unwrap().entries[name] {
                    TreeEntry::Dir { tree } => tree,
                    _ => unreachable!(),
                }
            }
        };
        let (rb, rt) = (
            r.root_tree(base).await.unwrap(),
            r.root_tree(tip).await.unwrap(),
        );
        assert_eq!(base_of[&rt], Some(rb));
        assert_eq!(base_of[&dir(rt, "src").await], Some(dir(rb, "src").await));
        // The tip shares its src/deep node with the member below, which this
        // process derived before the tip stored it: listed all the same.
        let deep = dir(dir(rt, "src").await, "deep").await;
        assert!(loose.contains(&deep));
        assert!(base_of.contains_key(&deep), "a node stored since is listed");
        // Only stored objects are listed, each before what is based on it.
        let pos: HashMap<Hash, usize> = order
            .objects
            .iter()
            .enumerate()
            .map(|(i, (h, _))| (h, i))
            .collect();
        for (o, b) in order.objects.iter() {
            assert!(loose.contains(&o), "{o}");
            if let Some(b) = b {
                assert!(packed.contains(&b) || pos[&b] < pos[&o]);
            }
        }

        // With `late`: asked at the first member below the tip and at the
        // packed base, not at the members the first one's chain derived, and
        // the same order.
        let objects: Vec<(Hash, Option<Hash>)> = order.objects.iter().collect();
        let asked = std::sync::atomic::AtomicUsize::new(0);
        let late = |_: &Hash| {
            asked.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
            false
        };
        let o = pack_order_where_late(&r, &is_loose, &is_loose, &late, usize::MAX)
            .await
            .unwrap();
        assert_eq!(o.objects.iter().collect::<Vec<_>>(), objects);
        assert_eq!(asked.load(std::sync::atomic::Ordering::Relaxed), 2);
        // A member stored since the listing: its stored tree ends the chain
        // derived from the member above, so it is not in the map but late,
        // and the walk goes through it by `late` and derives the members
        // below anew. Still the whole stack, and the same objects with the
        // files' bases as before; some nodes above it now take its nodes as
        // bases. (A root both late and in the map would need the tree stored
        // during the walk; the map branch takes it as keep_unstored did.)
        assert!(r.materialize_tree(members[2]).await.unwrap());
        let since: HashSet<Hash> = stored(&r)
            .await
            .into_iter()
            .filter(|h| !packed.contains(h) && !loose.contains(h))
            .collect();
        assert!(since.contains(&r.root_tree(members[2]).await.unwrap()));
        let late = |h: &Hash| since.contains(h);
        let o = pack_order_where_late(&r, &is_loose, &is_loose, &late, usize::MAX)
            .await
            .unwrap();
        assert_eq!((o.changesets, o.truncated), (5, false));
        let after: HashMap<Hash, Option<Hash>> = o.objects.iter().collect();
        assert_eq!(
            after.keys().collect::<HashSet<_>>(),
            base_of.keys().collect::<HashSet<_>>()
        );
        for i in 1..=5 {
            let v = h(&format!("v{i}"));
            assert_eq!(after[&v], base_of[&v]);
        }
        assert_eq!(after[&h("b4")], Some(h("b2")));
    }

    /// Thousands of lazy heads on a handle whose caches hold nothing: the
    /// walk keeps the nodes it derived itself, so it reads every head.
    #[tokio::test]
    async fn derived_nodes_outlive_small_caches() {
        let r = lazy_repo().with_cache_budget(1);
        let base = commit(&r, &[], &[("d/x", "x"), ("README", "r")]).await;
        let mut contents = HashSet::new();
        for i in 0..3000 {
            let body = format!("c{i}");
            let path = format!("d/f{i}");
            let head = create(&r, base, &[(path.as_str(), body.as_str())]).await;
            set_ref(&r, &format!("h{i}"), head).await;
            contents.insert(Hash::of_blob(body.as_bytes()));
        }
        let wanted = |h: &Hash| contents.contains(h);
        let order = pack_order_where(&r, &wanted, &wanted, usize::MAX)
            .await
            .unwrap();
        assert_eq!(order.changesets, 3000);
        let listed: HashSet<Hash> = order.objects.iter().map(|(h, _)| h).collect();
        assert_eq!(listed, contents);
    }

    /// A tree that is not stored and does not derive (a damaged history)
    /// ends the walk at its changeset instead of failing the repack, and
    /// says the walk was cut short; a lazy head beside it is still walked
    /// through.
    #[tokio::test]
    async fn a_tree_that_does_not_derive_ends_the_walk_there() {
        let r = lazy_repo();
        let base = commit(&r, &[], &[("a", "1"), ("d/b", "1")]).await;
        let packed = stored(&r).await;
        let m1 = create(&r, base, &[("a", "2")]).await;
        let m2 = create(&r, m1, &[("d/b", "2")]).await;
        let bad = r
            .meta()
            .put_changeset(&Changeset {
                parents: vec![base],
                author: "t".into(),
                timestamp: 1,
                message: "bad".into(),
                changes: BTreeMap::new(),
                extra: BTreeMap::new(),
            })
            .await
            .unwrap();
        let bogus = Hash::of_blob(b"no such tree");
        r.meta()
            .put_derived(RootTree::NAME, &bad.0, Bytes::copy_from_slice(&bogus.0))
            .await
            .unwrap();
        set_ref(&r, "main", m2).await;
        set_ref(&r, "bad", bad).await;
        let loose: HashSet<Hash> = stored(&r).await.difference(&packed).copied().collect();
        let is_loose = |h: &Hash| loose.contains(h);
        let order = pack_order_where(&r, &is_loose, &is_loose, usize::MAX)
            .await
            .unwrap();
        assert_eq!(order.changesets, 2, "the lazy stack, not the bad head");
        assert!(order.truncated);
        let base_of: HashMap<Hash, Option<Hash>> = order.objects.iter().collect();
        let h = |t: &str| Hash::of_blob(t.as_bytes());
        assert_eq!(base_of[&h("2")], Some(h("1")));
    }

    /// A store that fails reads of one object, as a transient error would.
    struct FailOn {
        inner: MemoryBlobStore,
        fail: Hash,
    }

    #[async_trait::async_trait]
    impl BlobStore for FailOn {
        async fn put_with_hash(&self, hash: Hash, data: Bytes) -> Result<()> {
            self.inner.put_with_hash(hash, data).await
        }
        async fn get(&self, hash: &Hash) -> Result<Option<Bytes>> {
            if *hash == self.fail {
                return Err(Error::Storage("transient".into()));
            }
            self.inner.get(hash).await
        }
        async fn get_exact(&self, hash: &Hash) -> Result<Option<Bytes>> {
            self.get(hash).await
        }
        async fn list_page(&self, after: Option<Hash>, limit: usize) -> Result<Vec<BlobMeta>> {
            self.inner.list_page(after, limit).await
        }
        async fn delete(&self, hash: &Hash) -> Result<()> {
            self.inner.delete(hash).await
        }
    }

    /// A handle on a copy of `r`'s objects whose reads of `fail` fail, and
    /// that knows nothing of unstored trees, so it asks the store.
    async fn failing_copy(r: &Repo, fail: Hash) -> Repo {
        let blobs = FailOn {
            inner: MemoryBlobStore::new(),
            fail,
        };
        let mut after = None;
        loop {
            let page = r.blobs().list_page(after, 1000).await.unwrap();
            let Some(last) = page.last() else { break };
            after = Some(last.hash);
            for b in page {
                let data = r.blobs().get(&b.hash).await.unwrap().unwrap();
                blobs.put_with_hash(b.hash, data).await.unwrap();
            }
        }
        Repo::new(Arc::new(blobs), r.meta().clone())
    }

    /// An error reading whether a root is stored (a corrupt node, or a
    /// transient failure) ends the walk at that changeset instead of
    /// failing it: a corrupt root would otherwise fail every repack. The
    /// walk says it was cut short, so no caller remembers its figures.
    #[tokio::test]
    async fn a_failed_read_of_a_root_ends_the_walk_there() {
        let r = lazy_repo();
        let base = commit(&r, &[], &[("a", "1")]).await;
        let tip = create(&r, base, &[("a", "2")]).await;
        set_ref(&r, "main", tip).await;
        let cold = failing_copy(&r, r.root_tree(tip).await.unwrap()).await;
        let none = |_: &Hash| false;
        let order = pack_order_where(&cold, &none, &none, usize::MAX)
            .await
            .unwrap();
        assert_eq!((order.changesets, order.truncated), (0, true));
        assert!(order.objects.is_empty());
    }

    /// The same for the root of a changeset at the boundary, whose child is
    /// walked: it is only lost as a base, for the child's files and for its
    /// own node too (a repack, or a consolidation measuring its gain, could
    /// not read it either), and the walk says it was cut short (the gain it
    /// finds is an under-count).
    #[tokio::test]
    async fn a_failed_read_of_a_parent_root_loses_it_as_a_base() {
        let r = Repo::new(
            Arc::new(MemoryBlobStore::new()),
            Arc::new(MemoryMetaStore::new()),
        );
        let base = commit(&r, &[], &[("a", "1"), ("d/b", "1")]).await;
        let packed = stored(&r).await;
        let tip = commit(&r, &[base], &[("a", "2")]).await;
        set_ref(&r, "main", tip).await;
        let loose: HashSet<Hash> = stored(&r).await.difference(&packed).copied().collect();
        let is_loose = |h: &Hash| loose.contains(h);
        let unreadable = r.root_tree(base).await.unwrap();
        let cold = failing_copy(&r, unreadable).await;
        let order = pack_order_where(&cold, &is_loose, &is_loose, usize::MAX)
            .await
            .unwrap();
        assert_eq!((order.changesets, order.truncated), (1, true));
        let base_of: HashMap<Hash, Option<Hash>> = order.objects.iter().collect();
        assert_eq!(base_of[&Hash::of_blob(b"2")], None, "its base is lost");
        let root = r.root_tree(tip).await.unwrap();
        assert_eq!(base_of[&root], None, "the unreadable node is no base");
        assert!(order.objects.iter().all(|(_, b)| b != Some(unreadable)));
        assert_eq!(base_of.len(), loose.len());
    }

    /// A walk stopped by its changeset limit says so (`limited`, not
    /// `truncated`: what it walked is exact), but only when a changeset it
    /// would have taken is left: one through a stored tree, or an unstored
    /// one, which it would have walked through. Reaching the limit at the
    /// last such changeset is no cut.
    #[tokio::test]
    async fn the_limit_cuts_the_walk_short_only_with_more_to_walk() {
        let r = lazy_repo();
        let base = commit(&r, &[], &[("a", "0"), ("d/b", "0")]).await;
        let packed = stored(&r).await;
        let m1 = create(&r, base, &[("a", "1")]).await;
        let m2 = create(&r, m1, &[("d/b", "2")]).await;
        let tip = create(&r, m2, &[("a", "3")]).await;
        assert!(r.materialize_tree(tip).await.unwrap());
        set_ref(&r, "main", tip).await;
        let loose: HashSet<Hash> = stored(&r).await.difference(&packed).copied().collect();
        let is_loose = |h: &Hash| loose.contains(h);
        let walk = |limit| {
            let r = r.clone();
            async move {
                let o = pack_order_where(&r, &is_loose, &is_loose, limit)
                    .await
                    .unwrap();
                assert!(!o.truncated);
                (o.changesets, o.limited)
            }
        };
        assert_eq!(walk(usize::MAX).await, (3, false));
        // The packed base below the stack is not walked: no cut.
        assert_eq!(walk(3).await, (3, false));
        // `m1`, unstored, is left.
        assert_eq!(walk(2).await, (2, true));
        // `m2` and `m1` are left; the tip's tree is stored.
        assert_eq!(walk(1).await, (1, true));
        assert_eq!(walk(0).await, (0, true));
        // A store all loose: the next changeset is a stored tree's.
        let all = Repo::new(
            Arc::new(MemoryBlobStore::new()),
            Arc::new(MemoryMetaStore::new()),
        );
        let a = commit(&all, &[], &[("a", "0")]).await;
        let b = commit(&all, &[a], &[("a", "1")]).await;
        set_ref(&all, "main", b).await;
        let yes = |_: &Hash| true;
        let at = |limit| {
            let all = all.clone();
            async move {
                let o = pack_order_where(&all, &yes, &yes, limit).await.unwrap();
                assert!(!o.truncated);
                (o.changesets, o.limited)
            }
        };
        assert_eq!(at(2).await, (2, false));
        assert_eq!(at(1).await, (1, true));
    }

    /// A head whose root tree a listing taken before the walk missed (a
    /// land since) ends a walk over that listing at once, and is reported
    /// among the heads it stopped at. Where `late` says the tree was stored
    /// since, the walk goes through it to the history below, lists nothing
    /// of the late changeset itself, and asks `late` only where it would
    /// stop: at that head and at the packed history below.
    #[tokio::test]
    async fn a_late_head_is_gone_through_and_a_stopped_one_reported() {
        let r = Repo::new(
            Arc::new(MemoryBlobStore::new()),
            Arc::new(MemoryMetaStore::new()),
        );
        let base = commit(&r, &[], &[("a", "0"), ("d/b", "0")]).await;
        let packed = stored(&r).await;
        let m1 = commit(&r, &[base], &[("a", "1")]).await;
        set_ref(&r, "main", m1).await;
        let listed: HashSet<Hash> = stored(&r).await.difference(&packed).copied().collect();
        let land = commit(&r, &[m1], &[("d/b", "2")]).await;
        set_ref(&r, "main", land).await;
        let since: HashSet<Hash> = stored(&r)
            .await
            .into_iter()
            .filter(|h| !packed.contains(h) && !listed.contains(h))
            .collect();
        let in_listing = |h: &Hash| listed.contains(h);

        let o = pack_order_where(&r, &in_listing, &in_listing, usize::MAX)
            .await
            .unwrap();
        assert_eq!(o.changesets, 0);
        assert!(o.objects.is_empty());
        assert_eq!(o.stopped_heads, vec![r.root_tree(land).await.unwrap()]);

        let asked = std::sync::atomic::AtomicUsize::new(0);
        let late = |h: &Hash| {
            asked.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
            since.contains(h)
        };
        let o = pack_order_where_late(&r, &in_listing, &in_listing, &late, usize::MAX)
            .await
            .unwrap();
        assert_eq!(o.changesets, 2, "the land and m1, not the packed base");
        assert!(o.stopped_heads.is_empty() && !o.truncated);
        let got: HashSet<Hash> = o.objects.iter().map(|(h, _)| h).collect();
        assert_eq!(got, listed, "m1's objects, none of the land's");
        let base_of: HashMap<Hash, Option<Hash>> = o.objects.iter().collect();
        let h = |t: &str| Hash::of_blob(t.as_bytes());
        assert_eq!(base_of[&h("1")], Some(h("0")));
        // At the check: base's root (refused) and the land's; then the
        // land's root and `d`, entered as late nodes.
        assert_eq!(asked.load(std::sync::atomic::Ordering::Relaxed), 4);
    }

    /// A land in flight at the listing: its file is listed, its root and
    /// directory nodes (stored after) are not. The walk enters its tree
    /// where `late` says, so the file gets its previous version as a base.
    #[tokio::test]
    async fn a_late_heads_listed_objects_get_their_bases() {
        let r = Repo::new(
            Arc::new(MemoryBlobStore::new()),
            Arc::new(MemoryMetaStore::new()),
        );
        let base = commit(&r, &[], &[("a", "0"), ("d/b", "0")]).await;
        let packed = stored(&r).await;
        let m1 = commit(&r, &[base], &[("a", "1"), ("d/b", "1")]).await;
        set_ref(&r, "main", m1).await;
        let before_land = stored(&r).await;
        let land = commit(&r, &[m1], &[("d/b", "2")]).await;
        set_ref(&r, "main", land).await;
        let h = |t: &str| Hash::of_blob(t.as_bytes());
        let mut listed: HashSet<Hash> = before_land.difference(&packed).copied().collect();
        listed.insert(h("2"));
        let since: HashSet<Hash> = stored(&r)
            .await
            .into_iter()
            .filter(|x| !packed.contains(x) && !listed.contains(x))
            .collect();
        assert_eq!(since.len(), 2, "the land's root and d");
        let in_listing = |x: &Hash| listed.contains(x);
        let late = |x: &Hash| since.contains(x);

        let o = pack_order_where_late(&r, &in_listing, &in_listing, &late, usize::MAX)
            .await
            .unwrap();
        assert_eq!(o.changesets, 2);
        let base_of: HashMap<Hash, Option<Hash>> = o.objects.iter().collect();
        assert_eq!(base_of.len(), listed.len(), "the listing, nothing of since");
        assert_eq!(base_of[&h("2")], Some(h("1")), "a base, not whole");
        assert_eq!(base_of[&h("1")], Some(h("0")));
    }

    /// A node whose parent's node cannot be read takes the last node the
    /// walk met at its path instead, unless that is the unreadable node
    /// itself (met, not read, as a node the walk does not enter).
    #[tokio::test]
    async fn an_unreadable_parent_node_falls_back_to_the_last_at_its_path() {
        let r = Repo::new(
            Arc::new(MemoryBlobStore::new()),
            Arc::new(MemoryMetaStore::new()),
        );
        let base = commit(&r, &[], &[("a", "1"), ("d/b", "1")]).await;
        let parent = commit(&r, &[base], &[("a", "2")]).await;
        let packed = stored(&r).await;
        // Walked before `tip` (one generation lower), on another branch.
        let side = commit(&r, &[base], &[("a", "3")]).await;
        let tip = commit(&r, &[parent], &[("a", "4"), ("d/b", "4")]).await;
        set_ref(&r, "main", tip).await;
        set_ref(&r, "side", side).await;
        let loose: HashSet<Hash> = stored(&r).await.difference(&packed).copied().collect();
        let is_loose = |h: &Hash| loose.contains(h);
        let dir = |root: Hash| {
            let r = r.clone();
            async move {
                match r.read_tree(root).await.unwrap().entries["d"] {
                    TreeEntry::Dir { tree } => tree,
                    _ => unreachable!(),
                }
            }
        };
        let (rp, rs, rt) = (
            r.root_tree(parent).await.unwrap(),
            r.root_tree(side).await.unwrap(),
            r.root_tree(tip).await.unwrap(),
        );
        let (dp, dt) = (dir(rp).await, dir(rt).await);
        assert_eq!(dp, dir(rs).await, "`side` shares the parent's d/");

        // The parent's root unreadable: the tip's root takes `side`'s.
        let cold = failing_copy(&r, rp).await;
        let order = pack_order_where(&cold, &is_loose, &is_loose, usize::MAX)
            .await
            .unwrap();
        assert_eq!((order.changesets, order.truncated), (2, true));
        let base_of: HashMap<Hash, Option<Hash>> = order.objects.iter().collect();
        assert_eq!(base_of[&rt], Some(rs));

        // The parent's d/ unreadable: `side` met it at d/ without reading
        // it (packed, not entered), so it is the last there, and no base.
        let cold = failing_copy(&r, dp).await;
        let order = pack_order_where(&cold, &is_loose, &is_loose, usize::MAX)
            .await
            .unwrap();
        assert_eq!((order.changesets, order.truncated), (2, true));
        let base_of: HashMap<Hash, Option<Hash>> = order.objects.iter().collect();
        assert_eq!(base_of[&dt], None);
        assert_eq!(base_of[&rt], Some(rp), "a readable parent stays the base");
        assert!(order.objects.iter().all(|(_, b)| b != Some(dp)));

        // Missing rather than failing: the same, and an under-count too.
        let cold = failing_copy(&r, Hash::of_blob(b"none")).await;
        cold.blobs().delete(&dp).await.unwrap();
        let order = pack_order_where(&cold, &is_loose, &is_loose, usize::MAX)
            .await
            .unwrap();
        assert_eq!((order.changesets, order.truncated), (2, true));
        let base_of: HashMap<Hash, Option<Hash>> = order.objects.iter().collect();
        assert_eq!(base_of[&dt], None);
    }

    /// The cap on derived nodes is hard: a tree whose nodes would pass it is
    /// not walked through, and the walk says it was cut short.
    #[tokio::test]
    async fn the_derived_nodes_stay_under_the_cap() {
        let r = lazy_repo();
        let base = commit(&r, &[], &[("a", "1"), ("d/b", "1")]).await;
        let packed = stored(&r).await;
        let m1 = create(&r, base, &[("a", "2")]).await;
        let m2 = create(&r, m1, &[("d/b", "2")]).await;
        set_ref(&r, "main", m2).await;
        let other = create(&r, base, &[("d/c", "3")]).await;
        set_ref(&r, "other", other).await;
        let loose: HashSet<Hash> = stored(&r).await.difference(&packed).copied().collect();
        let is_loose = |h: &Hash| loose.contains(h);
        let all = walk_where(&r, &is_loose, &is_loose, &|_| false, usize::MAX, usize::MAX)
            .await
            .unwrap();
        assert_eq!((all.changesets, all.truncated), (3, false));
        // Past the cap no head is derived: only the first head's chain
        // (`other`, walked first, one changeset) was, to learn its size.
        let derived = r.lazy_tree_derivations();
        let none = walk_where(&r, &is_loose, &is_loose, &|_| false, usize::MAX, 0)
            .await
            .unwrap();
        assert_eq!((none.changesets, none.truncated), (0, true));
        assert_eq!(r.lazy_tree_derivations() - derived, 1);
        // Room for the first head's chain only (`other`, walked first, needs
        // its root and d/ nodes): the stack is left out.
        let root = r
            .read_tree(r.root_tree(other).await.unwrap())
            .await
            .unwrap();
        let TreeEntry::Dir { tree: d } = &root.entries["d"] else {
            unreachable!()
        };
        let first = root.encode().len() + r.read_tree(*d).await.unwrap().encode().len();
        let capped = walk_where(&r, &is_loose, &is_loose, &|_| false, usize::MAX, first)
            .await
            .unwrap();
        assert_eq!((capped.changesets, capped.truncated), (1, true));
        // A byte less, and not even that chain fits: the cap is checked
        // before a chain is added, not after.
        let under = walk_where(&r, &is_loose, &is_loose, &|_| false, usize::MAX, first - 1)
            .await
            .unwrap();
        assert_eq!((under.changesets, under.truncated), (0, true));
    }

    /// What the walk keeps of a derived tree is each node's encoding, the
    /// bytes its hash names, with no spare room behind it.
    #[tokio::test]
    async fn the_derived_nodes_are_kept_encoded() {
        let r = lazy_repo();
        let base = commit(&r, &[], &[("a", "1"), ("d/b", "1")]).await;
        let m1 = create(&r, base, &[("d/b", "2")]).await;
        let m2 = create(&r, m1, &[("a", "2")]).await;
        let mut walk = Walk {
            cap: usize::MAX,
            ..Walk::default()
        };
        let root = r.root_tree(m2).await.unwrap();
        assert!(walk.keep_unstored(&r, m2, root).await);
        // Both roots, and the one new d/.
        assert_eq!(walk.unstored.len(), 3);
        let mut bytes = 0;
        for (h, b) in std::mem::take(&mut walk.unstored) {
            assert_eq!(TreeNode::decode(&b).unwrap().hash(), h);
            bytes += b.len();
            let kept = Vec::from(b);
            assert_eq!(kept.capacity(), kept.len());
        }
        assert_eq!(walk.unstored_bytes.0, bytes);
    }

    /// The walk keeps the nodes it derives itself and leaves the shared
    /// lazy-node cache alone: a walk through many heads would otherwise push
    /// out the nodes readers use. A reader still derives them on demand.
    #[tokio::test]
    async fn the_walk_leaves_the_shared_caches_alone() {
        let r = lazy_repo();
        let base = commit(&r, &[], &[("a", "1"), ("d/b", "1")]).await;
        let packed = stored(&r).await;
        let m1 = create(&r, base, &[("a", "2")]).await;
        let m2 = create(&r, m1, &[("d/b", "2")]).await;
        set_ref(&r, "main", m2).await;
        let loose: HashSet<Hash> = stored(&r).await.difference(&packed).copied().collect();
        let is_loose = |h: &Hash| loose.contains(h);
        // A cold handle: it knows nothing of the stack.
        let cold = Repo::new(r.blobs().clone(), r.meta().clone()).with_lazy_create_trees(true);
        let order = pack_order_where(&cold, &is_loose, &is_loose, usize::MAX)
            .await
            .unwrap();
        assert_eq!((order.changesets, order.truncated), (2, false));
        assert_eq!(cold.lazy_tree_derivations(), 2);
        for m in [m1, m2] {
            let root = cold.root_tree(m).await.unwrap();
            assert!(cold.derived_node(&root).is_none(), "{m} cached");
            cold.read_tree(root).await.unwrap();
        }
    }
}
