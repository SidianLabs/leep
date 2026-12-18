//! Durability order (ADR 0044): no changeset is stored, so none is
//! acknowledged, while a blob it names (a content or a node of its tree) has
//! not been flushed by the blob store. The stores below stand in for a
//! filesystem store that defers its directory syncs: a put is "unsynced"
//! until the next `flush`, and the metadata store checks every changeset
//! write against that.

use std::collections::{BTreeMap, HashMap, HashSet};
use std::sync::{Arc, Mutex};

use async_trait::async_trait;
use bytes::Bytes;
use leep_core::api::{Authorship, LandResponse, MergeRequest, MergeResponse};
use leep_core::memory::{MemoryBlobStore, MemoryMetaStore};
use leep_core::{
    BlobMeta, BlobStore, Changeset, ChangesetId, DerivedRow, FileChange, FileKind, Hash, MetaStore,
    RefLogEntry, RefStep, RefUpdateContext, RepoPath, Result, TreeEntry, TreeNode,
};

use crate::derived::RootTree;
use crate::Repo;

/// Blobs whose puts are unsynced until the next flush.
#[derive(Default)]
struct Deferred {
    inner: MemoryBlobStore,
    /// Bytes of every blob, readable without a runtime for the tree walk.
    copies: Mutex<HashMap<Hash, Bytes>>,
    /// Put through this store: any flush syncs them.
    unsynced: Mutex<HashSet<Hash>>,
    /// Put by "another process": only a flush that names them syncs them.
    elsewhere: Mutex<HashSet<Hash>>,
    flushes: Mutex<usize>,
    /// `put_many` of at least this many blobs writes them as a "pack":
    /// durable when it returns, and said so (ADR 0068). 0: never.
    pack_min: usize,
    /// Hashes `put_many` packed, and those of them flushes were asked to
    /// sync after they were packed.
    packed: Mutex<HashSet<Hash>>,
    flushed: Mutex<HashSet<Hash>>,
}

impl Deferred {
    /// A blob another process wrote and has not synced: present, and only
    /// durable once a flush names it.
    async fn put_elsewhere(&self, data: &[u8]) -> Hash {
        let data = Bytes::copy_from_slice(data);
        let h = self.inner.put(data.clone()).await.unwrap();
        self.copies.lock().unwrap().insert(h, data);
        self.elsewhere.lock().unwrap().insert(h);
        h
    }

    fn is_unsynced(&self, h: &Hash) -> bool {
        self.unsynced.lock().unwrap().contains(h) || self.elsewhere.lock().unwrap().contains(h)
    }

    fn flushes(&self) -> usize {
        *self.flushes.lock().unwrap()
    }
}

#[async_trait]
impl BlobStore for Deferred {
    async fn put_with_hash(&self, hash: Hash, data: Bytes) -> Result<()> {
        self.inner.put_with_hash(hash, data.clone()).await?;
        self.copies.lock().unwrap().insert(hash, data);
        self.unsynced.lock().unwrap().insert(hash);
        Ok(())
    }

    async fn put_many(&self, items: Vec<(Hash, Bytes)>) -> Result<Vec<Hash>> {
        if self.pack_min == 0 || items.len() < self.pack_min {
            for (h, d) in items {
                self.put_with_hash(h, d).await?;
            }
            return Ok(Vec::new());
        }
        let mut packed = Vec::new();
        for (h, d) in items {
            self.inner.put_with_hash(h, d.clone()).await?;
            self.copies.lock().unwrap().insert(h, d);
            self.packed.lock().unwrap().insert(h);
            packed.push(h);
        }
        Ok(packed)
    }

    async fn get(&self, hash: &Hash) -> Result<Option<Bytes>> {
        self.inner.get(hash).await
    }

    async fn list_page(&self, after: Option<Hash>, limit: usize) -> Result<Vec<BlobMeta>> {
        self.inner.list_page(after, limit).await
    }

    async fn delete(&self, hash: &Hash) -> Result<()> {
        self.inner.delete(hash).await
    }

    async fn flush(&self, named: &[Hash]) -> Result<()> {
        *self.flushes.lock().unwrap() += 1;
        self.unsynced.lock().unwrap().clear();
        self.elsewhere
            .lock()
            .unwrap()
            .retain(|h| !named.contains(h));
        Ok(())
    }

    /// Syncs only what it is told, so a caller that relied on another
    /// request's flush, or on a blanket one, is caught.
    async fn flush_blobs(&self, hashes: &[Hash]) -> Result<()> {
        *self.flushes.lock().unwrap() += 1;
        {
            // Only flushes of blobs already packed: a create may flush the
            // same tree node before a land batch packs it.
            let packed = self.packed.lock().unwrap();
            self.flushed
                .lock()
                .unwrap()
                .extend(hashes.iter().filter(|h| packed.contains(*h)).copied());
        }
        let named: HashSet<Hash> = hashes.iter().copied().collect();
        self.unsynced.lock().unwrap().retain(|h| !named.contains(h));
        self.elsewhere
            .lock()
            .unwrap()
            .retain(|h| !named.contains(h));
        Ok(())
    }
}

/// Refuses (records) any changeset write naming an unsynced blob.
struct Checked {
    inner: MemoryMetaStore,
    blobs: Arc<Deferred>,
    violations: Mutex<Vec<String>>,
    writes: Mutex<usize>,
    /// Let other lands queue behind each one, so that they form batches big
    /// enough to pack. A memory store swaps in microseconds, so without
    /// this the batch sizes depend on how the threads happen to interleave:
    /// on the Windows runner they stayed under `pack_min`. Not a clock
    /// matter; it holds the same on every platform, so it runs on all.
    slow_swaps: bool,
}

impl Checked {
    async fn before_swap(&self) {
        if self.slow_swaps {
            tokio::time::sleep(std::time::Duration::from_millis(20)).await;
        }
    }

    fn check(&self, cs: &Changeset, rows: &[DerivedRow]) {
        *self.writes.lock().unwrap() += 1;
        let id = cs.id();
        let mut bad = Vec::new();
        for (path, change) in &cs.changes {
            if let FileChange::Modify { content, .. } = change {
                if self.blobs.is_unsynced(content) {
                    bad.push(format!("content of {path}"));
                }
            }
        }
        let root = rows
            .iter()
            .find(|r| r.kind == RootTree::NAME_STR && r.key == id.0)
            .map(|r| Hash(r.value.as_ref().try_into().unwrap()));
        // Walk the tree iteratively; every node must be synced. A tree
        // whose root is absent was left out by a lazy create (ADR 0069);
        // below a present root every node must be there.
        let mut stack: Vec<Hash> = root.into_iter().collect();
        while let Some(h) = stack.pop() {
            if self.blobs.is_unsynced(&h) {
                bad.push(format!("tree node {h}"));
            }
            let Some(bytes) = self.blobs.copies.lock().unwrap().get(&h).cloned() else {
                if Some(h) != root || h == TreeNode::empty_hash() {
                    bad.push(format!("tree node {h} absent"));
                }
                continue;
            };
            let node = TreeNode::decode(&bytes).unwrap();
            for e in node.entries.values() {
                if let TreeEntry::Dir { tree } = e {
                    stack.push(*tree);
                }
            }
        }
        if !bad.is_empty() {
            self.violations
                .lock()
                .unwrap()
                .push(format!("changeset {id} stored naming unsynced {bad:?}"));
        }
    }

    fn violations(&self) -> Vec<String> {
        self.violations.lock().unwrap().clone()
    }
}

#[async_trait]
impl MetaStore for Checked {
    async fn put_changeset(&self, cs: &Changeset) -> Result<ChangesetId> {
        self.check(cs, &[]);
        self.inner.put_changeset(cs).await
    }

    async fn put_changeset_with_derived(
        &self,
        cs: &Changeset,
        rows: &[DerivedRow],
    ) -> Result<ChangesetId> {
        self.check(cs, rows);
        self.inner.put_changeset_with_derived(cs, rows).await
    }

    async fn put_changesets_with_derived(
        &self,
        changesets: &[Changeset],
        rows: &[DerivedRow],
    ) -> Result<()> {
        for cs in changesets {
            self.check(cs, rows);
        }
        self.inner
            .put_changesets_with_derived(changesets, rows)
            .await
    }

    async fn get_changeset(&self, id: &ChangesetId) -> Result<Option<Changeset>> {
        self.inner.get_changeset(id).await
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
        name: &str,
        expected: Option<ChangesetId>,
        new: Option<ChangesetId>,
        ctx: &RefUpdateContext,
    ) -> Result<bool> {
        self.before_swap().await;
        self.inner.cas_ref_logged(name, expected, new, ctx).await
    }

    async fn cas_ref_logged_chain(
        &self,
        name: &str,
        expected: Option<ChangesetId>,
        steps: &[RefStep],
    ) -> Result<usize> {
        self.before_swap().await;
        self.inner.cas_ref_logged_chain(name, expected, steps).await
    }

    async fn find_lands(
        &self,

        name: &str,

        ids: &[leep_core::LandId],
    ) -> Result<Vec<Option<leep_core::LandRecord>>> {
        self.inner.find_lands(name, ids).await
    }

    async fn ref_log(
        &self,
        name: Option<&str>,
        before_seq: Option<u64>,
        limit: usize,
    ) -> Result<Vec<RefLogEntry>> {
        self.inner.ref_log(name, before_seq, limit).await
    }

    async fn list_refs(&self) -> Result<BTreeMap<String, ChangesetId>> {
        self.inner.list_refs().await
    }

    async fn get_derived(&self, kind: &str, key: &Hash) -> Result<Option<Bytes>> {
        self.inner.get_derived(kind, key).await
    }

    async fn put_derived(&self, kind: &str, key: &Hash, value: Bytes) -> Result<()> {
        self.inner.put_derived(kind, key, value).await
    }

    async fn cas_derived(
        &self,
        kind: &str,
        key: &Hash,
        expected: Option<&[u8]>,
        new: Bytes,
    ) -> Result<bool> {
        self.inner.cas_derived(kind, key, expected, new).await
    }
}

fn repo() -> (Repo, Arc<Deferred>, Arc<Checked>) {
    repo_packing(0)
}

/// [`repo`] over blobs whose `put_many` of `pack_min` or more packs them.
fn repo_packing(pack_min: usize) -> (Repo, Arc<Deferred>, Arc<Checked>) {
    let blobs = Arc::new(Deferred {
        pack_min,
        ..Deferred::default()
    });
    let meta = Arc::new(Checked {
        inner: MemoryMetaStore::new(),
        blobs: blobs.clone(),
        violations: Mutex::default(),
        writes: Mutex::default(),
        slow_swaps: pack_min > 0,
    });
    (Repo::new(blobs.clone(), meta.clone()), blobs, meta)
}

fn changeset(parents: Vec<ChangesetId>, files: &[(&str, &[u8])], msg: &str) -> Changeset {
    let changes = files
        .iter()
        .map(|(p, data)| {
            (
                RepoPath::new(*p).unwrap(),
                FileChange::Modify {
                    content: Hash::of_blob(data),
                    kind: FileKind::Regular,
                    size: data.len() as u64,
                },
            )
        })
        .collect();
    Changeset {
        parents,
        author: "t".into(),
        timestamp: 1_700_000_000,
        message: msg.into(),
        changes,
        extra: BTreeMap::new(),
    }
}

async fn commit(r: &Repo, parents: Vec<ChangesetId>, files: &[(&str, &[u8])]) -> ChangesetId {
    for (_, data) in files {
        r.put_blob(Bytes::copy_from_slice(data)).await.unwrap();
    }
    let msg = format!("{files:?}");
    r.create_changeset(changeset(parents, files, &msg))
        .await
        .unwrap()
}

#[tokio::test]
async fn a_create_flushes_its_contents_and_tree_before_storing() {
    let (r, blobs, meta) = repo();
    let h = r.put_blob(Bytes::from_static(b"one\n")).await.unwrap();
    assert!(blobs.is_unsynced(&h), "an upload alone is not synced");
    let first = commit(&r, vec![], &[("a/b/one.txt", b"one\n")]).await;
    assert!(!blobs.is_unsynced(&h));
    // Uploaded to another process (or before a restart) and not synced
    // there: only a flush that names it covers it.
    let far = blobs.put_elsewhere(b"far\n").await;
    let flushes = blobs.flushes();
    r.create_changeset(changeset(vec![first], &[("a/c/far.txt", b"far\n")], "far"))
        .await
        .unwrap();
    assert!(!blobs.is_unsynced(&far));
    assert_eq!(
        blobs.flushes(),
        flushes + 2,
        "the nodes, then the root with the contents"
    );
    assert_eq!(meta.violations(), Vec::<String>::new());
    assert_eq!(*meta.writes.lock().unwrap(), 2);
}

/// The check above is not vacuous: storing a changeset without the flush
/// is caught.
#[tokio::test]
async fn storing_without_a_flush_is_caught() {
    let (r, blobs, meta) = repo();
    let far = blobs.put_elsewhere(b"far\n").await;
    let cs = changeset(vec![], &[("far.txt", b"far\n")], "unflushed");
    r.meta().put_changeset(&cs).await.unwrap();
    assert!(blobs.is_unsynced(&far));
    assert_eq!(meta.violations().len(), 1);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn batched_lands_store_no_copy_before_its_tree_is_flushed() {
    let (r, _blobs, meta) = repo();
    let base = commit(&r, vec![], &[("base.txt", b"base\n")]).await;
    r.meta().cas_ref("main", None, Some(base)).await.unwrap();
    let agents: Vec<_> = (0..16)
        .map(|i| {
            let r = r.clone();
            tokio::spawn(async move {
                for j in 0..3 {
                    let path = format!("agents/a{i}/f");
                    let data = format!("agent {i} edit {j}\n");
                    let head = r.meta().get_ref("main").await.unwrap();
                    let cs =
                        commit(&r, head.into_iter().collect(), &[(&path, data.as_bytes())]).await;
                    let LandResponse::Landed { .. } = r.land(cs, "main").await.unwrap() else {
                        panic!("agents edit disjoint files");
                    };
                }
            })
        })
        .collect();
    for a in agents {
        a.await.unwrap();
    }
    assert_eq!(meta.violations(), Vec::<String>::new());
}

#[tokio::test]
async fn a_merge_flushes_the_merged_content() {
    let (r, blobs, meta) = repo();
    let base = commit(&r, vec![], &[("f.txt", b"a\nb\nc\n")]).await;
    let ours = commit(&r, vec![base], &[("f.txt", b"A\nb\nc\n")]).await;
    let theirs = commit(&r, vec![base], &[("f.txt", b"a\nb\nC\n")]).await;
    let MergeResponse::Merged { id } = r
        .merge(MergeRequest {
            parents: [ours, theirs],
            message: "merge".into(),
            authorship: Authorship {
                author: "t".into(),
                timestamp: Some(1_700_000_000),
            },
            extra: BTreeMap::new(),
        })
        .await
        .unwrap()
    else {
        panic!("the edits do not overlap");
    };
    let merged = r.get_changeset(id).await.unwrap();
    let Some(FileChange::Modify { content, .. }) = merged.changes.values().next() else {
        panic!("the merge changes f.txt");
    };
    assert!(!blobs.is_unsynced(content));
    assert_eq!(meta.violations(), Vec::<String>::new());
}

/// With a store that writes land batches as packs (ADR 0068), no copy is
/// stored before every node of its tree is durable either way, and the
/// blobs a pack made durable are not flushed again: the batch's flush names
/// only what is still unsynced.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn batched_lands_through_packs_store_nothing_unsynced_and_skip_packed_flushes() {
    let (r, blobs, meta) = repo_packing(4);
    let base = commit(&r, vec![], &[("base.txt", b"base\n")]).await;
    r.meta().cas_ref("main", None, Some(base)).await.unwrap();
    let agents: Vec<_> = (0..16)
        .map(|i| {
            let r = r.clone();
            tokio::spawn(async move {
                for j in 0..3 {
                    let path = format!("agents/a{i}/d{j}/f");
                    let data = format!("agent {i} edit {j}\n");
                    let head = r.meta().get_ref("main").await.unwrap();
                    let cs =
                        commit(&r, head.into_iter().collect(), &[(&path, data.as_bytes())]).await;
                    let LandResponse::Landed { .. } = r.land(cs, "main").await.unwrap() else {
                        panic!("agents edit disjoint files");
                    };
                }
            })
        })
        .collect();
    for a in agents {
        a.await.unwrap();
    }
    assert_eq!(meta.violations(), Vec::<String>::new());
    let packed = blobs.packed.lock().unwrap().clone();
    assert!(!packed.is_empty(), "batches went into packs");
    let flushed = blobs.flushed.lock().unwrap();
    // A node packed by one batch may be written again by a later batch too
    // small to pack, and flushed then; most never are.
    assert!(
        flushed.len() * 4 < packed.len(),
        "{} of {} packed blobs flushed after being packed",
        flushed.len(),
        packed.len()
    );
}

/// Every node of `root`'s tree is stored and synced.
fn assert_whole_and_synced(blobs: &Deferred, root: Hash, what: &str) {
    let mut stack = vec![root];
    while let Some(h) = stack.pop() {
        if h == TreeNode::empty_hash() {
            continue;
        }
        assert!(!blobs.is_unsynced(&h), "{what}: tree node {h} unsynced");
        let bytes = blobs.copies.lock().unwrap().get(&h).cloned();
        let bytes = bytes.unwrap_or_else(|| panic!("{what}: tree node {h} absent"));
        for e in TreeNode::decode(&bytes).unwrap().entries.values() {
            if let TreeEntry::Dir { tree } = e {
                stack.push(*tree);
            }
        }
    }
}

/// A lazy create (ADR 0069) writes no tree node, and still flushes every
/// content it names before it is stored.
#[tokio::test]
async fn a_lazy_create_flushes_its_contents_and_writes_no_tree() {
    let (r, blobs, meta) = repo();
    let r = r.with_lazy_create_trees(true);
    let first = commit(&r, vec![], &[("a/b/one.txt", b"one\n")]).await;
    let far = blobs.put_elsewhere(b"far\n").await;
    let before = blobs.copies.lock().unwrap().len();
    let flushes = blobs.flushes();
    let id = r
        .create_changeset(changeset(vec![first], &[("a/c/far.txt", b"far\n")], "far"))
        .await
        .unwrap();
    assert!(!blobs.is_unsynced(&far));
    assert_eq!(blobs.flushes(), flushes + 1, "the contents in one flush");
    assert_eq!(
        blobs.copies.lock().unwrap().len(),
        before,
        "no tree node written"
    );
    let root = r.root_tree(id).await.unwrap();
    assert!(!blobs.copies.lock().unwrap().contains_key(&root));
    assert_eq!(meta.violations(), Vec::<String>::new());
}

/// Lands of lazy creates, fast-forwards and copies alike, leave the ref on
/// a tree that is stored whole and synced before the ref names it.
#[tokio::test]
async fn lazy_lands_leave_every_head_on_a_whole_synced_tree() {
    for pack_min in [0, 4] {
        let (r, blobs, meta) = repo_packing(pack_min);
        let r = r.with_lazy_create_trees(true);
        let base = commit(&r, vec![], &[("base.txt", b"base\n")]).await;
        r.meta().cas_ref("main", None, Some(base)).await.unwrap();
        // One agent: every land is a fast-forward of a lazy create, some of
        // stacks of two.
        for j in 0..6 {
            let head = r.meta().get_ref("main").await.unwrap().unwrap();
            let path = format!("solo/d{}/f{j}", j % 2);
            let mut cs = commit(&r, vec![head], &[(&path, b"solo\n")]).await;
            if j % 3 == 0 {
                cs = commit(&r, vec![cs], &[("solo/top", format!("{j}").as_bytes())]).await;
            }
            assert!(matches!(
                r.land(cs, "main").await.unwrap(),
                LandResponse::Landed { rebased: false, .. }
            ));
            let root = r.root_tree(cs).await.unwrap();
            assert_whole_and_synced(&blobs, root, &format!("fast-forward {j}"));
        }
        // Many agents: copies onto heads that may be fast-forwards.
        let agents: Vec<_> = (0..8)
            .map(|i| {
                let r = r.clone();
                tokio::spawn(async move {
                    let mut last = None;
                    for j in 0..3 {
                        let path = format!("agents/a{i}/f");
                        let data = format!("agent {i} edit {j}\n");
                        let head = r.meta().get_ref("main").await.unwrap();
                        let cs =
                            commit(&r, head.into_iter().collect(), &[(&path, data.as_bytes())])
                                .await;
                        let LandResponse::Landed { landed, .. } = r.land(cs, "main").await.unwrap()
                        else {
                            panic!("agents edit disjoint files");
                        };
                        last = Some(landed);
                    }
                    last.unwrap()
                })
            })
            .collect();
        for a in agents {
            let landed = a.await.unwrap();
            let root = r.root_tree(landed).await.unwrap();
            assert_whole_and_synced(&blobs, root, "a landed changeset");
        }
        let head = r.meta().get_ref("main").await.unwrap().unwrap();
        assert_whole_and_synced(&blobs, r.root_tree(head).await.unwrap(), "the head");
        assert_eq!(meta.violations(), Vec::<String>::new());
    }
}
