//! Staged writes for a land batch (ADR 0043). The replays of a batch write
//! into memory, read their own writes back, and are stored with one blob
//! write wave and one metadata write just before the ref moves, instead of a
//! round of fsyncs and a transaction per land.

use std::collections::{HashMap, HashSet};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex, MutexGuard};
use std::time::Duration;

use async_trait::async_trait;
use bytes::Bytes;
use leep_core::store::{BlobMeta, DerivedRow, RefLogEntry, RefUpdateContext};
use leep_core::{BlobStore, Changeset, ChangesetId, Error, Hash, MetaStore, Result, TreeNode};

use crate::changeset_gc::RescueBy;
use crate::derived::{DerivedKind, Generation, RootTree, SkipPlan};
use crate::gc::BLOB_CONDEMNED;
use crate::signatures::REBASED_ORIGIN_KIND;
use crate::Repo;
use leep_core::squash_of::SQUASH_OF_KIND;

/// What the replays of one batch attempt wrote, plus the immutable rows they
/// read, so a land does not read again what the land before it read.
///
/// A pipelined batch (ADR 0072) stages over the staging of the batch ahead
/// of it, whose commit is still in flight: reads fall through to that
/// layer before the stores, so its replays see the copies, nodes and rows
/// the batch ahead wrote. Its own flush stores only its own writes, which is
/// enough because it commits only after the batch ahead committed.
#[derive(Default)]
pub(crate) struct Staging {
    inner: Mutex<Staged>,
    memo: Arc<NodeMemo>,
    /// The staging of the batch ahead, until that batch committed.
    parent: Mutex<Option<Arc<Staging>>>,
    /// The attempt's skiplist read-ahead, handed to every handle on it.
    skip_plan: Mutex<Option<SkipPlan>>,
}

/// The decoded tree nodes of one batch attempt, by hash, and the time its
/// replays spent building trees. A node's hash names its content, so a
/// node kept here is the stored one; the memo lives as long as the
/// attempt's staging and holds what its replays touched, a few directories
/// per land.
#[derive(Default)]
pub(crate) struct NodeMemo {
    nodes: Mutex<HashMap<Hash, Arc<TreeNode>>>,
    /// Nodes of unstored trees the attempt derived (ADR 0069), kept apart
    /// from `nodes`, which the attempt may treat as stored: a slow-path
    /// replay derives the land's tree once and its merge reads it here,
    /// whatever the shared cache evicts meanwhile.
    derived: Mutex<HashMap<Hash, Arc<TreeNode>>>,
    tree_nanos: AtomicU64,
    /// The memo of the staging below, so a node the batch ahead staged is
    /// answered from memory and never reaches the cache of stored nodes.
    parent: Mutex<Option<Arc<NodeMemo>>>,
}

impl NodeMemo {
    fn parent(&self) -> Option<Arc<NodeMemo>> {
        self.parent
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .clone()
    }

    /// A copy of [`NodeMemo::get_shared`].
    #[cfg(test)]
    pub(crate) fn get(&self, hash: &Hash) -> Option<TreeNode> {
        self.get_shared(hash).map(Arc::unwrap_or_clone)
    }

    /// The node held for `hash`, shared: the land batch reads the same
    /// wide directories for every land it replays.
    pub(crate) fn get_shared(&self, hash: &Hash) -> Option<Arc<TreeNode>> {
        let own = self
            .nodes
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .get(hash)
            .cloned();
        own.or_else(|| self.parent()?.get_shared(hash))
    }

    pub(crate) fn insert(&self, hash: Hash, node: Arc<TreeNode>) {
        self.nodes
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .insert(hash, node);
    }

    pub(crate) fn get_derived(&self, hash: &Hash) -> Option<Arc<TreeNode>> {
        let own = self
            .derived
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .get(hash)
            .cloned();
        own.or_else(|| self.parent()?.get_derived(hash))
    }

    /// Every node this attempt and those it builds on derived.
    pub(crate) fn derived_nodes(&self) -> Vec<(Hash, Arc<TreeNode>)> {
        let mut out = self.parent().map_or_else(Vec::new, |p| p.derived_nodes());
        let own = self.derived.lock().unwrap_or_else(|e| e.into_inner());
        out.extend(own.iter().map(|(h, n)| (*h, n.clone())));
        out
    }

    pub(crate) fn insert_derived(&self, nodes: &HashMap<Hash, Arc<TreeNode>>) {
        crate::lazy_tree::sweep_shadow(nodes);
        let mut d = self.derived.lock().unwrap_or_else(|e| e.into_inner());
        for (h, n) in nodes {
            d.entry(*h).or_insert_with(|| n.clone());
        }
    }

    pub(crate) fn add_tree_time(&self, took: Duration) {
        self.tree_nanos
            .fetch_add(took.as_nanos() as u64, Ordering::Relaxed);
    }
}

#[derive(Default)]
struct Staged {
    blobs: HashMap<Hash, Bytes>,
    blob_order: Vec<Hash>,
    /// Root nodes of trees a fast-forward stores (ADR 0069), written after
    /// `blob_order` is durable: a root present means its tree is whole.
    late_roots: Vec<Hash>,
    changesets: HashMap<ChangesetId, Changeset>,
    changeset_order: Vec<ChangesetId>,
    rows: HashMap<(String, Hash), Bytes>,
    row_order: Vec<(String, Hash)>,
    /// Rows written only if the flush inserts the changeset they go with
    /// (ADR 0129). Not read back through the staging: nothing in a land
    /// reads them.
    if_new: Vec<(ChangesetId, DerivedRow)>,
    /// Stored changesets read through this staging.
    read_changesets: HashMap<ChangesetId, Changeset>,
    /// Stored rows of kinds whose value never changes once written.
    read_rows: HashMap<(String, Hash), Bytes>,
    /// `squash-of-v1` rows found absent for stored changesets. Such a row
    /// is written only with its changeset (ADR 0129), so absent stays
    /// absent, and the lands of a batch do not each ask again.
    no_squash: HashSet<Hash>,
    /// Blobs found in durable storage by this attempt: the contents of the
    /// batch's changesets, asked once by [`Staging::prefetch`], and any
    /// other blob a `contains` found. Each is named by a stored changeset
    /// (an original the batch lands, or the head's history), which blob
    /// GC's mark covers, and ADR 0012's fence covers a delete already under
    /// way, so it stays stored for the attempt. A blob only a copy names
    /// (a merged file) is staged and written under that fence too, so the
    /// copy rescue (ADR 0059) rescues no blobs.
    stored_blobs: HashSet<Hash>,
}

impl Staged {
    fn put_row(&mut self, kind: &str, key: Hash, value: Bytes) {
        let k = (kind.to_string(), key);
        if self.rows.insert(k.clone(), value).is_none() {
            self.row_order.push(k);
        }
    }

    fn row(&self, kind: &str, key: &Hash) -> Option<Bytes> {
        let k = (kind.to_string(), *key);
        self.rows
            .get(&k)
            .or_else(|| self.read_rows.get(&k))
            .cloned()
    }

    fn changeset(&self, id: &ChangesetId) -> Option<Changeset> {
        self.changesets
            .get(id)
            .or_else(|| self.read_changesets.get(id))
            .cloned()
    }
}

/// Rows a staging may keep after reading them: written once with their
/// changeset and never changed, so a copy read earlier in the batch is still
/// the stored value. Rows that move (GC marks, claims) are always read.
fn immutable_kind(kind: &str) -> bool {
    kind == RootTree::NAME_STR
        || kind == Generation::NAME
        || kind == REBASED_ORIGIN_KIND
        || kind == SQUASH_OF_KIND
        || kind == leep_core::squash_of::SQUASH_LOOKS_KIND
}

fn no_refs() -> Error {
    Error::Other(
        "a staged land batch cannot read or move refs other than through its leader".into(),
    )
}

impl Staging {
    fn lock(&self) -> MutexGuard<'_, Staged> {
        self.inner.lock().unwrap_or_else(|e| e.into_inner())
    }

    /// An empty staging over `below`, the staging of the batch ahead whose
    /// commit is in flight (ADR 0072).
    pub(crate) fn over(below: &Arc<Staging>) -> Staging {
        let s = Staging::default();
        *s.parent.lock().unwrap_or_else(|e| e.into_inner()) = Some(Arc::clone(below));
        *s.memo.parent.lock().unwrap_or_else(|e| e.into_inner()) = Some(Arc::clone(&below.memo));
        s
    }

    /// Stop reading through the staging below: its batch committed, so
    /// what it staged is stored. Keeps the chain of stagings one deep.
    pub(crate) fn detach(&self) {
        self.parent.lock().unwrap_or_else(|e| e.into_inner()).take();
        self.memo
            .parent
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .take();
    }

    fn parent(&self) -> Option<Arc<Staging>> {
        self.parent
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .clone()
    }

    /// A blob staged here or below.
    fn staged_blob(&self, hash: &Hash) -> Option<Bytes> {
        let own = self.lock().blobs.get(hash).cloned();
        own.or_else(|| self.parent()?.staged_blob(hash))
    }

    /// Whether a blob is staged here or below.
    fn blob_staged(&self, hash: &Hash) -> bool {
        self.lock().blobs.contains_key(hash) || self.parent().is_some_and(|p| p.blob_staged(hash))
    }

    /// Whether a blob is staged, or was found stored, here or below.
    fn blob_known(&self, hash: &Hash) -> bool {
        {
            let s = self.lock();
            if s.blobs.contains_key(hash) || s.stored_blobs.contains(hash) {
                return true;
            }
        }
        self.parent().is_some_and(|p| p.blob_known(hash))
    }

    /// A changeset staged or read here or below.
    fn changeset(&self, id: &ChangesetId) -> Option<Changeset> {
        let own = self.lock().changeset(id);
        own.or_else(|| self.parent()?.changeset(id))
    }

    /// A row staged or read here or below.
    fn row(&self, kind: &str, key: &Hash) -> Option<Bytes> {
        let own = self.lock().row(kind, key);
        own.or_else(|| self.parent()?.row(kind, key))
    }

    /// Whether `key`'s `squash-of-v1` row was found absent here or below.
    fn no_squash(&self, kind: &str, key: &Hash) -> bool {
        kind == SQUASH_OF_KIND
            && (self.lock().no_squash.contains(key)
                || self.parent().is_some_and(|p| p.no_squash(kind, key)))
    }

    /// Whether `id`'s changeset or its rebase link was staged (not read)
    /// here or below.
    fn staged_origin(&self, id: &ChangesetId) -> bool {
        {
            let s = self.lock();
            if s.changesets.contains_key(id)
                || s.rows
                    .contains_key(&(REBASED_ORIGIN_KIND.to_string(), id.0))
            {
                return true;
            }
        }
        self.parent().is_some_and(|p| p.staged_origin(id))
    }

    /// A handle on `repo` (same caches and policy) whose writes stage here.
    pub(crate) fn repo(self: &Arc<Self>, repo: &Repo) -> Repo {
        let mut staged = repo.with_stores(
            Arc::new(StagedBlobs {
                inner: Arc::clone(repo.blobs()),
                staging: Arc::clone(self),
            }),
            Arc::new(StagedMeta {
                inner: Arc::clone(repo.meta()),
                staging: Arc::clone(self),
            }),
        );
        // A rescue must be durable before its doom read; the batch makes
        // its own, uncached, before it moves the ref (ADR 0059).
        staged.rescues_on_write = false;
        staged.node_memo = Some(Arc::clone(&self.memo));
        staged.skip_plan = self
            .skip_plan
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .clone();
        staged
    }

    /// Hand `plan` to the handles made from now on (see [`Staging::repo`]).
    pub(crate) fn set_skip_plan(&self, plan: SkipPlan) {
        *self.skip_plan.lock().unwrap_or_else(|e| e.into_inner()) = Some(plan);
    }

    /// Time the attempt's replays spent building trees so far.
    pub(crate) fn tree_time(&self) -> Duration {
        Duration::from_nanos(self.memo.tree_nanos.load(Ordering::Relaxed))
    }

    /// Read the changesets a batch lands and the root trees of them and of
    /// their first parents (where this process knows the parents) in one
    /// round of batched reads, for the replays to find in memory. A failed
    /// read is left to the replays, which read singly.
    pub(crate) async fn prefetch(&self, repo: &Repo, ids: &[ChangesetId]) {
        let mut seen = HashSet::new();
        let keys: Vec<Hash> = ids
            .iter()
            .copied()
            .chain(
                ids.iter()
                    .filter_map(|id| repo.cached_parents(*id)?.first().copied()),
            )
            .map(|id| id.0)
            .filter(|k| seen.insert(*k))
            .collect();
        let meta = repo.meta();
        // The squash rows too, which each copy reads (ADR 0129), in the
        // same round trip as the trees.
        let id_keys: Vec<Hash> = ids.iter().map(|id| id.0).collect();
        let reads = [
            (RootTree::NAME_STR, &keys[..]),
            (SQUASH_OF_KIND, &id_keys[..]),
        ];
        let (found, rows) = tokio::join!(meta.get_changesets(ids), meta.get_derived_kinds(&reads));
        let (trees, squashes) = match rows {
            Ok(mut rows) if rows.len() == 2 => {
                let squashes = rows.pop();
                (Ok(rows.pop().unwrap_or_default()), squashes)
            }
            Ok(_) => (Err(()), None),
            Err(_) => (Err(()), None),
        };
        // The contents the copies of these changesets will name, asked of
        // the store in one batch instead of once per copy (ADR 0068).
        let mut seen_contents = HashSet::new();
        let contents: Vec<Hash> = found
            .iter()
            .flatten()
            .flatten()
            .flat_map(|cs| cs.changes.values())
            .filter_map(|c| match c {
                leep_core::FileChange::Modify { content, .. } => Some(*content),
                leep_core::FileChange::Delete => None,
            })
            .filter(|h| seen_contents.insert(*h))
            .collect();
        let present = if contents.is_empty() {
            Ok(Vec::new())
        } else {
            repo.blobs().contains_many(&contents).await
        };
        let mut s = self.lock();
        if let Ok(present) = present {
            s.stored_blobs.extend(
                contents
                    .iter()
                    .zip(present)
                    .filter(|(_, p)| *p)
                    .map(|(h, _)| *h),
            );
        }
        let stored: Vec<bool> = match &found {
            Ok(found) => found.iter().map(Option::is_some).collect(),
            Err(_) => Vec::new(),
        };
        if let Ok(found) = found {
            for (id, cs) in ids.iter().zip(found) {
                if let Some(cs) = cs {
                    s.read_changesets.insert(*id, cs);
                }
            }
        }
        if let Ok(trees) = trees {
            for (k, v) in keys.into_iter().zip(trees) {
                if let Some(v) = v {
                    s.read_rows.insert((RootTree::NAME_STR.to_string(), k), v);
                }
            }
        }
        // Only for the changesets found stored: a row may still come with
        // one that is not.
        if let Some(squashes) = squashes {
            for ((k, v), stored) in id_keys.into_iter().zip(squashes).zip(stored) {
                match v {
                    Some(v) => {
                        s.read_rows.insert((SQUASH_OF_KIND.to_string(), k), v);
                    }
                    None if stored => {
                        s.no_squash.insert(k);
                    }
                    None => {}
                }
            }
        }
    }

    /// Drop from `origins` every entry this attempt staged: a changeset it
    /// wrote, or a `rebased-origin-v1` row it wrote. What is left was read
    /// from the stores, so a later attempt of the batch may keep it; a
    /// staged entry may never have been stored (its swap lost, or its write
    /// failed) and must not outlive the attempt.
    /// The staging below counts as staged too: its batch may not land.
    pub(crate) fn retain_stored(&self, origins: &mut crate::land_damaged_origin::Origins) {
        origins.retain(|id, _| !self.staged_origin(id));
        origins.window = Default::default();
    }

    /// Copies of the blobs among `hashes` that this attempt staged; blobs a
    /// replay only read are not staged. They stay staged, since a replayed
    /// tree of the batch may name the same content.
    pub(crate) fn staged_blobs(&self, hashes: &[Hash]) -> Vec<(Hash, Bytes)> {
        let s = self.lock();
        let mut seen = HashSet::new();
        hashes
            .iter()
            .filter(|h| seen.insert(**h))
            .filter_map(|h| s.blobs.get(h).map(|b| (*h, b.clone())))
            .collect()
    }

    /// Stage `id`'s tree if it is not stored (ADR 0069): a changeset the
    /// ref moves to as it is (a fast-forward, or the first land on a ref)
    /// may have been created without its tree, and a ref's line keeps its
    /// trees stored so its lands and readers need not derive them. `repo`
    /// is this staging's handle.
    pub(crate) async fn stage_tree(&self, repo: &Repo, id: ChangesetId) -> Result<()> {
        let mut nodes = repo.unstored_tree(id).await?;
        let Some((root, root_bytes, root_node)) = nodes.pop() else {
            return Ok(());
        };
        // In the memo, as every node the attempt stages: a staged node read
        // back through the store must not reach the cache of stored nodes.
        self.memo.insert(root, root_node);
        let mut s = self.lock();
        for (h, b, n) in nodes {
            self.memo.insert(h, n);
            if s.blobs.insert(h, b).is_none() {
                s.blob_order.push(h);
            }
        }
        if s.blobs.insert(root, root_bytes).is_none() {
            s.late_roots.push(root);
        }
        repo.lazy.forget_depth(&id);
        if !crate::land_check::checking() {
            metrics::counter!("leep_lazy_tree_materialized_total").increment(1);
        }
        Ok(())
    }

    /// [`flush`](Self::flush) for a batch about to move a ref to what it
    /// staged. A copy is not always new: `/v1/rebase`, or an attempt that
    /// stored it and moved nothing, may have left the same one, which a
    /// sweep may have condemned since (ADR 0059). So while one is under way
    /// (`fenced`) the copies are rescued first, as the lands themselves are;
    /// one that is deleted all the same is stored again here.
    pub(crate) async fn flush_rescued(&self, repo: &Repo, fenced: bool) -> Result<()> {
        if fenced {
            let copies = self.lock().changeset_order.clone();
            repo.rescue_condemned(&copies, RescueBy::Land).await?;
        }
        self.flush(repo).await
    }

    /// Store what the batch wrote, in the order a lone write keeps: blobs
    /// (through the GC rescue check) before the changesets and rows that
    /// reference them, all of it before the caller moves the ref. Stopping
    /// part way leaves only unreferenced objects, as an interrupted lone land
    /// does.
    pub(crate) async fn flush(&self, repo: &Repo) -> Result<()> {
        let (blobs, late, changesets, rows, if_new) = {
            let s = self.lock();
            let blobs: Vec<(Hash, Bytes)> = s
                .blob_order
                .iter()
                .map(|h| (*h, s.blobs[h].clone()))
                .collect();
            let late: Vec<(Hash, Bytes)> = s
                .late_roots
                .iter()
                .map(|h| (*h, s.blobs[h].clone()))
                .collect();
            let changesets: Vec<Changeset> = s
                .changeset_order
                .iter()
                .map(|id| s.changesets[id].clone())
                .collect();
            let rows: Vec<DerivedRow> = s
                .row_order
                .iter()
                .map(|k| DerivedRow::new(k.0.clone(), k.1, s.rows[k].clone()))
                .collect();
            // The same copy staged twice in a batch stages its rows twice;
            // the first one stands, as it would against the store.
            let mut seen = HashSet::new();
            let if_new: Vec<(ChangesetId, DerivedRow)> = s
                .if_new
                .iter()
                .filter(|(id, r)| seen.insert((*id, r.kind.clone(), r.key)))
                .cloned()
                .collect();
            (blobs, late, changesets, rows, if_new)
        };
        if !blobs.is_empty() {
            // Flushed there, before any changeset names them (ADR 0044). The
            // copies name no other new contents: theirs were made durable
            // when the landed changesets were created.
            repo.put_rescuing_many(blobs, &[]).await?;
        }
        if !late.is_empty() {
            repo.put_rescuing_many(late, &[]).await?;
        }
        if !if_new.is_empty() {
            // Before the write, as a lone squash does: a copy is never
            // stored without its `squash-held-v1` entries (ADR 0129).
            repo.append_squash_held(if_new.clone()).await?;
            repo.meta()
                .put_changesets_with_derived_if_new(&changesets, &rows, &if_new)
                .await?;
        } else if !changesets.is_empty() || !rows.is_empty() {
            repo.meta()
                .put_changesets_with_derived(&changesets, &rows)
                .await?;
        }
        Ok(())
    }
}

struct StagedBlobs {
    inner: Arc<dyn BlobStore>,
    staging: Arc<Staging>,
}

#[async_trait]
impl BlobStore for StagedBlobs {
    async fn put_with_hash(&self, hash: Hash, data: Bytes) -> Result<()> {
        let mut s = self.staging.lock();
        if s.blobs.insert(hash, data).is_none() {
            s.blob_order.push(hash);
        }
        Ok(())
    }

    /// Staged, like a put: nothing is durable until [`Staging::flush`].
    async fn put_many(&self, items: Vec<(Hash, Bytes)>) -> Result<Vec<Hash>> {
        let mut s = self.staging.lock();
        for (hash, data) in items {
            if s.blobs.insert(hash, data).is_none() {
                s.blob_order.push(hash);
            }
        }
        Ok(Vec::new())
    }

    /// A staged blob from memory; any other is the store's durable copy.
    async fn get_stored(&self, hash: &Hash) -> Result<Option<Bytes>> {
        if let Some(b) = self.staging.staged_blob(hash) {
            return Ok(Some(b));
        }
        self.inner.get_stored(hash).await
    }

    /// As [`get_stored`](Self::get_stored), exact for the rest.
    async fn get_exact(&self, hash: &Hash) -> Result<Option<Bytes>> {
        if let Some(b) = self.staging.staged_blob(hash) {
            return Ok(Some(b));
        }
        self.inner.get_exact(hash).await
    }

    /// Staged blobs and blobs this attempt found stored answer from memory;
    /// the rest in one batch of the store, whose finds are kept.
    async fn contains_many(&self, hashes: &[Hash]) -> Result<Vec<bool>> {
        let mut out: Vec<bool> = hashes.iter().map(|h| self.staging.blob_known(h)).collect();
        let ask: Vec<Hash> = hashes
            .iter()
            .zip(&out)
            .filter(|(_, known)| !**known)
            .map(|(h, _)| *h)
            .collect();
        if ask.is_empty() {
            return Ok(out);
        }
        let found = self.inner.contains_many(&ask).await?;
        if found.len() != ask.len() {
            return Err(Error::Storage(format!(
                "contains_many answered {} of {} hashes",
                found.len(),
                ask.len()
            )));
        }
        let mut found = found.into_iter();
        let mut s = self.staging.lock();
        for (h, slot) in hashes.iter().zip(out.iter_mut()) {
            if !*slot {
                *slot = found.next().unwrap_or(false);
                if *slot {
                    s.stored_blobs.insert(*h);
                }
            }
        }
        Ok(out)
    }

    async fn get(&self, hash: &Hash) -> Result<Option<Bytes>> {
        if let Some(b) = self.staging.staged_blob(hash) {
            return Ok(Some(b));
        }
        self.inner.get(hash).await
    }

    /// Staged blobs from memory, and every other one in one batched read
    /// of the store (the default asks for them one at a time).
    async fn get_many(&self, hashes: &[Hash]) -> Result<Vec<Option<Bytes>>> {
        let mut out: Vec<Option<Bytes>> =
            hashes.iter().map(|h| self.staging.staged_blob(h)).collect();
        let missing: Vec<Hash> = hashes
            .iter()
            .zip(&out)
            .filter(|(_, b)| b.is_none())
            .map(|(h, _)| *h)
            .collect();
        if missing.is_empty() {
            return Ok(out);
        }
        let mut read = self.inner.get_many(&missing).await?.into_iter();
        for slot in out.iter_mut().filter(|b| b.is_none()) {
            *slot = read.next().flatten();
        }
        Ok(out)
    }

    /// A staged blob counts: it is stored before anything that references
    /// it. So does one this attempt found stored.
    async fn contains(&self, hash: &Hash) -> Result<bool> {
        if self.staging.blob_known(hash) {
            return Ok(true);
        }
        let found = self.inner.contains(hash).await?;
        if found {
            self.staging.lock().stored_blobs.insert(*hash);
        }
        Ok(found)
    }

    /// Nothing staged is durable or acknowledged until [`Staging::flush`]
    /// stores it and flushes the real store; a replay's own flush is a no-op.
    async fn flush(&self, _: &[Hash]) -> Result<()> {
        Ok(())
    }

    async fn flush_blobs(&self, _: &[Hash]) -> Result<()> {
        Ok(())
    }

    async fn list_page(&self, after: Option<Hash>, limit: usize) -> Result<Vec<BlobMeta>> {
        self.inner.list_page(after, limit).await
    }

    async fn delete(&self, _: &Hash) -> Result<()> {
        Err(Error::Other(
            "a staged land batch cannot delete blobs".into(),
        ))
    }
}

struct StagedMeta {
    inner: Arc<dyn MetaStore>,
    staging: Arc<Staging>,
}

#[async_trait]
impl MetaStore for StagedMeta {
    async fn put_changeset(&self, cs: &Changeset) -> Result<ChangesetId> {
        let id = cs.id();
        let mut s = self.staging.lock();
        if let std::collections::hash_map::Entry::Vacant(e) = s.changesets.entry(id) {
            e.insert(cs.clone());
            s.changeset_order.push(id);
        }
        Ok(id)
    }

    async fn get_changeset(&self, id: &ChangesetId) -> Result<Option<Changeset>> {
        if let Some(cs) = self.staging.changeset(id) {
            return Ok(Some(cs));
        }
        let cs = self.inner.get_changeset(id).await?;
        if let Some(cs) = &cs {
            self.staging.lock().read_changesets.insert(*id, cs.clone());
        }
        Ok(cs)
    }

    async fn get_changesets(&self, ids: &[ChangesetId]) -> Result<Vec<Option<Changeset>>> {
        let mut out: Vec<Option<Changeset>> =
            ids.iter().map(|id| self.staging.changeset(id)).collect();
        let missing: Vec<ChangesetId> = ids
            .iter()
            .zip(&out)
            .filter(|(_, c)| c.is_none())
            .map(|(id, _)| *id)
            .collect();
        if missing.is_empty() {
            return Ok(out);
        }
        let mut read = self.inner.get_changesets(&missing).await?.into_iter();
        let mut s = self.staging.lock();
        for (id, slot) in ids.iter().zip(out.iter_mut()) {
            if slot.is_none() {
                *slot = read.next().flatten();
                if let Some(cs) = slot {
                    s.read_changesets.insert(*id, cs.clone());
                }
            }
        }
        Ok(out)
    }

    async fn list_changesets(
        &self,
        after: Option<ChangesetId>,
        limit: usize,
    ) -> Result<Vec<ChangesetId>> {
        self.inner.list_changesets(after, limit).await
    }

    async fn get_ref(&self, name: &str) -> Result<Option<ChangesetId>> {
        self.inner.get_ref(name).await
    }

    async fn cas_ref_logged(
        &self,
        _: &str,
        _: Option<ChangesetId>,
        _: Option<ChangesetId>,
        _: &RefUpdateContext,
    ) -> Result<bool> {
        Err(no_refs())
    }

    async fn cas_ref_logged_chain(
        &self,
        _: &str,
        _: Option<ChangesetId>,
        _: &[leep_core::RefStep],
    ) -> Result<usize> {
        Err(no_refs())
    }

    async fn find_lands(
        &self,

        name: &str,

        ids: &[leep_core::LandId],
    ) -> Result<Vec<Option<leep_core::LandRecord>>> {
        self.inner.find_lands(name, ids).await
    }

    fn supports_stored_at(&self) -> bool {
        self.inner.supports_stored_at()
    }

    async fn changesets_stored_at(&self, ids: &[ChangesetId]) -> Result<Vec<Option<u64>>> {
        self.inner.changesets_stored_at(ids).await
    }

    async fn ref_log(
        &self,
        name: Option<&str>,
        before_seq: Option<u64>,
        limit: usize,
    ) -> Result<Vec<RefLogEntry>> {
        self.inner.ref_log(name, before_seq, limit).await
    }

    async fn list_refs(&self) -> Result<std::collections::BTreeMap<String, ChangesetId>> {
        self.inner.list_refs().await
    }

    async fn list_derived(
        &self,
        kind: &str,
        after: Option<Hash>,
        limit: usize,
    ) -> Result<Vec<(Hash, Bytes)>> {
        self.inner.list_derived(kind, after, limit).await
    }

    async fn list_derived_keys(
        &self,
        kind: &str,
        after: Option<Hash>,
        limit: usize,
    ) -> Result<Vec<Hash>> {
        self.inner.list_derived_keys(kind, after, limit).await
    }

    async fn get_derived(&self, kind: &str, key: &Hash) -> Result<Option<Bytes>> {
        Ok(self.get_derived_many(kind, &[*key]).await?.pop().flatten())
    }

    /// A staged blob reads as not condemned: its condemnation is checked
    /// when the batch stores it, after the write, as `put_rescuing_many` requires.
    async fn get_derived_many(&self, kind: &str, keys: &[Hash]) -> Result<Vec<Option<Bytes>>> {
        let (mut out, skip): (Vec<Option<Bytes>>, Vec<bool>) = keys
            .iter()
            .map(|k| {
                let known = (kind == BLOB_CONDEMNED && self.staging.blob_staged(k))
                    || self.staging.no_squash(kind, k);
                (self.staging.row(kind, k), known)
            })
            .unzip();
        let missing: Vec<Hash> = keys
            .iter()
            .zip(out.iter().zip(&skip))
            .filter(|(_, (v, skip))| v.is_none() && !**skip)
            .map(|(k, _)| *k)
            .collect();
        if missing.is_empty() {
            return Ok(out);
        }
        let mut read = self
            .inner
            .get_derived_many(kind, &missing)
            .await?
            .into_iter();
        let keep = immutable_kind(kind);
        let mut s = self.staging.lock();
        for ((k, slot), skip) in keys.iter().zip(out.iter_mut()).zip(skip) {
            if slot.is_none() && !skip {
                *slot = read.next().flatten();
                if let (true, Some(v)) = (keep, slot.as_ref()) {
                    s.read_rows.insert((kind.to_string(), *k), v.clone());
                }
            }
        }
        Ok(out)
    }

    /// Each read answered from the staging where it can, and everything
    /// else in one `get_derived_kinds` of the store, as `store_changeset`
    /// asks for a copy's inputs (the default would make a round trip per
    /// kind).
    async fn get_derived_kinds(
        &self,
        reads: &[(&str, &[Hash])],
    ) -> Result<Vec<Vec<Option<Bytes>>>> {
        // Per read: the answers so far, and which slots the store fills.
        let mut out: Vec<Vec<Option<Bytes>>> = Vec::with_capacity(reads.len());
        let mut fill: Vec<Vec<bool>> = Vec::with_capacity(reads.len());
        let mut asks: Vec<Vec<Hash>> = Vec::with_capacity(reads.len());
        {
            let s = &self.staging;
            for (kind, keys) in reads {
                let mut answers = Vec::with_capacity(keys.len());
                let mut from_store = Vec::with_capacity(keys.len());
                let mut ask = Vec::new();
                for k in keys.iter() {
                    let staged_blob = *kind == BLOB_CONDEMNED && s.blob_staged(k);
                    let v = s.row(kind, k);
                    let ask_it = v.is_none() && !staged_blob;
                    if ask_it {
                        ask.push(*k);
                    }
                    from_store.push(ask_it);
                    answers.push(v);
                }
                out.push(answers);
                fill.push(from_store);
                asks.push(ask);
            }
        }
        if asks.iter().all(|a| a.is_empty()) {
            return Ok(out);
        }
        let inner_reads: Vec<(&str, &[Hash])> = reads
            .iter()
            .zip(&asks)
            .map(|((kind, _), ask)| (*kind, ask.as_slice()))
            .collect();
        let read = self.inner.get_derived_kinds(&inner_reads).await?;
        if read.len() != reads.len() {
            return Err(Error::Storage(format!(
                "get_derived_kinds answered {} of {} reads",
                read.len(),
                reads.len()
            )));
        }
        let mut s = self.staging.lock();
        for ((((kind, keys), answers), from_store), (ask, got)) in reads
            .iter()
            .zip(out.iter_mut())
            .zip(&fill)
            .zip(asks.iter().zip(read))
        {
            if got.len() != ask.len() {
                return Err(Error::Storage(format!(
                    "get_derived_kinds answered {} of {} {kind} keys",
                    got.len(),
                    ask.len()
                )));
            }
            let keep = immutable_kind(kind);
            let mut got = got.into_iter();
            for ((k, slot), from_store) in keys.iter().zip(answers.iter_mut()).zip(from_store) {
                if *from_store {
                    *slot = got.next().flatten();
                    if let (true, Some(v)) = (keep, slot.as_ref()) {
                        s.read_rows.insert((kind.to_string(), *k), v.clone());
                    }
                }
            }
        }
        Ok(out)
    }

    async fn put_derived(&self, kind: &str, key: &Hash, value: Bytes) -> Result<()> {
        self.staging.lock().put_row(kind, *key, value);
        Ok(())
    }

    /// Staged rows are written later, in one batch, so a swap staged here
    /// could not be atomic against the store; a land never swaps a row.
    async fn cas_derived(&self, _: &str, _: &Hash, _: Option<&[u8]>, _: Bytes) -> Result<bool> {
        Err(Error::Other(
            "a staged land batch cannot compare-and-swap a derived row".into(),
        ))
    }

    async fn set_write_guard(&self, kind: &str, on: bool) -> Result<leep_core::WriteGuard> {
        self.inner.set_write_guard(kind, on).await
    }

    async fn write_guard(&self, kind: &str) -> Result<leep_core::WriteGuard> {
        self.inner.write_guard(kind).await
    }

    /// Staged rows are written with the batch's others, which declares
    /// nothing; a land never writes a guarded kind.
    async fn put_derived_declared(&self, _: &str, _: &[DerivedRow]) -> Result<()> {
        Err(Error::Other(
            "a staged land batch cannot write rows of a guarded kind".into(),
        ))
    }

    async fn put_derived_many(&self, rows: &[DerivedRow]) -> Result<()> {
        let mut s = self.staging.lock();
        for r in rows {
            s.put_row(&r.kind, r.key, r.value.clone());
        }
        Ok(())
    }

    async fn put_changeset_with_derived(
        &self,
        cs: &Changeset,
        rows: &[DerivedRow],
    ) -> Result<ChangesetId> {
        let id = self.put_changeset(cs).await?;
        self.put_derived_many(rows).await?;
        Ok(id)
    }

    async fn put_changesets_with_derived(
        &self,
        changesets: &[Changeset],
        rows: &[DerivedRow],
    ) -> Result<()> {
        for cs in changesets {
            self.put_changeset(cs).await?;
        }
        self.put_derived_many(rows).await
    }

    /// Staged: the flush writes `if_new` only for a changeset it inserts, in
    /// its one store write. Whether that happens is not known yet, so this
    /// answers false.
    async fn put_changeset_with_derived_if_new(
        &self,
        cs: &Changeset,
        rows: &[DerivedRow],
        if_new: &[DerivedRow],
    ) -> Result<bool> {
        let id = self.put_changeset(cs).await?;
        self.put_derived_many(rows).await?;
        self.staging
            .lock()
            .if_new
            .extend(if_new.iter().map(|r| (id, r.clone())));
        Ok(false)
    }

    /// Staged, as the single write.
    async fn put_changesets_with_derived_if_new(
        &self,
        changesets: &[Changeset],
        rows: &[DerivedRow],
        if_new: &[(ChangesetId, DerivedRow)],
    ) -> Result<Vec<ChangesetId>> {
        self.put_changesets_with_derived(changesets, rows).await?;
        self.staging.lock().if_new.extend(if_new.iter().cloned());
        Ok(Vec::new())
    }

    async fn schema_version(&self) -> Result<Option<u64>> {
        self.inner.schema_version().await
    }
}
