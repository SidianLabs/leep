//! A new store gets the squash marker when a server starts on it (ADR 0129,
//! amendment of 2026-12-25, "A new store"); an old one never does by
//! itself, and a squash stored while the marker is set is indexed.

use std::collections::BTreeMap;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;

use bytes::Bytes;
use leep_core::memory::{MemoryBlobStore, MemoryMetaStore};
use leep_core::squash_of::{
    SquashHeld, SquashOf, SQUASH_HELD_COMPLETE_KIND, SQUASH_HELD_KIND, SQUASH_OF_KIND,
};
use leep_core::{Changeset, ChangesetId, Hash, MetaStore, RefUpdateContext};

use crate::{NewStoreMark, Repo};

fn cs(parents: &[ChangesetId], message: &str) -> Changeset {
    Changeset {
        parents: parents.to_vec(),
        author: "t".into(),
        timestamp: 1,
        message: message.into(),
        changes: BTreeMap::new(),
        extra: BTreeMap::new(),
    }
}

async fn held(meta: &dyn MetaStore, id: ChangesetId) -> Vec<ChangesetId> {
    meta.get_derived(SQUASH_HELD_KIND, &id.0)
        .await
        .unwrap()
        .map(|b| SquashHeld::decode(&b).unwrap().squashes)
        .unwrap_or_default()
}

/// A squash S of t1..t2 stored as a server older than the reverse row does:
/// the changesets and S's `squash-of-v1` row, no `squash-held-v1` entries.
/// Answers (S, t1, t2).
async fn old_servers_squash(meta: &dyn MetaStore) -> (ChangesetId, ChangesetId, ChangesetId) {
    let base = meta.put_changeset(&cs(&[], "base")).await.unwrap();
    let t1 = meta.put_changeset(&cs(&[base], "t1")).await.unwrap();
    let t2 = meta.put_changeset(&cs(&[t1], "t2")).await.unwrap();
    let s = meta.put_changeset(&cs(&[base], "squash")).await.unwrap();
    let row = SquashOf {
        tip: t2,
        holds: vec![t2, t1],
    };
    meta.put_derived(SQUASH_OF_KIND, &s.0, Bytes::from(row.encode()))
        .await
        .unwrap();
    (s, t1, t2)
}

fn repo_on(meta: Arc<dyn MetaStore>) -> Repo {
    Repo::new(Arc::new(MemoryBlobStore::new()), meta)
}

#[tokio::test]
async fn a_new_store_is_marked_once_and_an_old_one_never() {
    let r = repo_on(Arc::new(MemoryMetaStore::new()));
    assert!(!r.squash_held_complete().await.unwrap());
    assert_eq!(
        r.mark_new_store_squash_held().await.unwrap(),
        NewStoreMark::Set
    );
    assert!(r.squash_held_complete().await.unwrap());
    assert_eq!(
        r.mark_new_store_squash_held().await.unwrap(),
        NewStoreMark::AlreadySet
    );

    // An existing store: its squash's entries are missing, and only
    // `index-squash-holds` may say they are complete.
    let meta = Arc::new(MemoryMetaStore::new());
    let (_, t1, _) = old_servers_squash(&*meta).await;
    let r = repo_on(meta.clone());
    assert_eq!(
        r.mark_new_store_squash_held().await.unwrap(),
        NewStoreMark::NotNew
    );
    assert!(!r.squash_held_complete().await.unwrap());
    assert!(held(&*meta, t1).await.is_empty());

    // A store whose only trace is a ref log (its ref deleted, its
    // changesets swept) is not new either.
    let meta = Arc::new(MemoryMetaStore::new());
    let id = meta.put_changeset(&cs(&[], "gone")).await.unwrap();
    let ctx = RefUpdateContext::new("land");
    assert!(meta
        .cas_ref_logged("main", None, Some(id), &ctx)
        .await
        .unwrap());
    assert!(meta
        .cas_ref_logged("main", Some(id), None, &ctx)
        .await
        .unwrap());
    meta.delete_changesets(&[id], &[]).await.unwrap();
    assert_eq!(
        repo_on(meta).mark_new_store_squash_held().await.unwrap(),
        NewStoreMark::NotNew
    );
}

/// Runs `on_marker` once, just before the marker is written: what another
/// server stores between the check that the store is new and the marker.
struct BeforeMarker {
    inner: Arc<MemoryMetaStore>,
    fired: AtomicBool,
    on_marker: Box<
        dyn Fn(Arc<MemoryMetaStore>) -> futures_util::future::BoxFuture<'static, ()> + Send + Sync,
    >,
}

#[async_trait::async_trait]
impl MetaStore for BeforeMarker {
    async fn put_changeset(&self, c: &Changeset) -> leep_core::Result<ChangesetId> {
        self.inner.put_changeset(c).await
    }
    async fn get_changeset(&self, id: &ChangesetId) -> leep_core::Result<Option<Changeset>> {
        self.inner.get_changeset(id).await
    }
    async fn list_changesets(
        &self,
        after: Option<ChangesetId>,
        limit: usize,
    ) -> leep_core::Result<Vec<ChangesetId>> {
        self.inner.list_changesets(after, limit).await
    }
    async fn get_ref(&self, name: &str) -> leep_core::Result<Option<ChangesetId>> {
        self.inner.get_ref(name).await
    }
    async fn cas_ref_logged(
        &self,
        name: &str,
        expected: Option<ChangesetId>,
        new: Option<ChangesetId>,
        ctx: &RefUpdateContext,
    ) -> leep_core::Result<bool> {
        self.inner.cas_ref_logged(name, expected, new, ctx).await
    }
    async fn ref_log(
        &self,
        name: Option<&str>,
        before_seq: Option<u64>,
        limit: usize,
    ) -> leep_core::Result<Vec<leep_core::RefLogEntry>> {
        self.inner.ref_log(name, before_seq, limit).await
    }
    async fn list_refs(&self) -> leep_core::Result<BTreeMap<String, ChangesetId>> {
        self.inner.list_refs().await
    }
    async fn get_derived(&self, kind: &str, key: &Hash) -> leep_core::Result<Option<Bytes>> {
        self.inner.get_derived(kind, key).await
    }
    async fn put_derived(&self, kind: &str, key: &Hash, value: Bytes) -> leep_core::Result<()> {
        if kind == SQUASH_HELD_COMPLETE_KIND && !self.fired.swap(true, Ordering::SeqCst) {
            (self.on_marker)(self.inner.clone()).await;
        }
        self.inner.put_derived(kind, key, value).await
    }
    async fn cas_derived(
        &self,
        kind: &str,
        key: &Hash,
        expected: Option<&[u8]>,
        new: Bytes,
    ) -> leep_core::Result<bool> {
        self.inner.cas_derived(kind, key, expected, new).await
    }
    async fn list_derived(
        &self,
        kind: &str,
        after: Option<Hash>,
        limit: usize,
    ) -> leep_core::Result<Vec<(Hash, Bytes)>> {
        self.inner.list_derived(kind, after, limit).await
    }
    async fn delete_derived_keys(&self, kinds: &[&str], keys: &[Hash]) -> leep_core::Result<u64> {
        self.inner.delete_derived_keys(kinds, keys).await
    }
}

/// A squash stored by a server that does not write the entries, after the
/// rows were listed and before the marker, is indexed by the pass after
/// the marker; the manual backfill alone, in the same race, would leave it
/// unindexed. A squash a current server stores in that window has its
/// entries already.
#[tokio::test]
async fn a_squash_stored_while_the_marker_is_set_is_indexed() {
    let found: Arc<std::sync::Mutex<Option<(ChangesetId, ChangesetId, ChangesetId)>>> =
        Arc::default();
    let at_marker = |found: Arc<std::sync::Mutex<Option<_>>>| {
        Box::new(move |inner: Arc<MemoryMetaStore>| {
            let found = found.clone();
            Box::pin(async move {
                let got = old_servers_squash(&*inner).await;
                *found.lock().unwrap() = Some(got);
            }) as futures_util::future::BoxFuture<'static, ()>
        })
    };
    let store = |found| {
        let inner = Arc::new(MemoryMetaStore::new());
        (
            inner.clone(),
            Arc::new(BeforeMarker {
                inner,
                fired: AtomicBool::new(false),
                on_marker: at_marker(found),
            }),
        )
    };

    let (inner, meta) = store(found.clone());
    let r = repo_on(meta);
    assert_eq!(
        r.mark_new_store_squash_held().await.unwrap(),
        NewStoreMark::Set
    );
    let (s, t1, t2) = found.lock().unwrap().unwrap();
    assert_eq!(held(&*inner, t1).await, vec![s]);
    assert_eq!(held(&*inner, t2).await, vec![s]);

    // The control: the backfill's one pass leaves it out.
    let found = Arc::default();
    let (inner, meta) = store(Arc::clone(&found));
    repo_on(meta).index_squash_holds().await.unwrap();
    let (_, t1, _) = found.lock().unwrap().unwrap();
    assert!(held(&*inner, t1).await.is_empty());

    // A current server's squash, in the same window.
    let inner = Arc::new(MemoryMetaStore::new());
    let squash: Arc<std::sync::Mutex<Option<(ChangesetId, ChangesetId)>>> = Arc::default();
    let put = squash.clone();
    let meta = Arc::new(BeforeMarker {
        inner: inner.clone(),
        fired: AtomicBool::new(false),
        on_marker: Box::new(move |inner: Arc<MemoryMetaStore>| {
            let put = put.clone();
            Box::pin(async move {
                let w = repo_on(inner);
                let base = w.create_changeset(cs(&[], "base")).await.unwrap();
                let t = w.create_changeset(cs(&[base], "t")).await.unwrap();
                let (s, _) = w
                    .create_squash(cs(&[base], "squash"), t, None)
                    .await
                    .unwrap();
                *put.lock().unwrap() = Some((s, t));
            })
        }),
    });
    assert_eq!(
        repo_on(meta).mark_new_store_squash_held().await.unwrap(),
        NewStoreMark::Set
    );
    let (s, t) = squash.lock().unwrap().unwrap();
    assert_eq!(held(&*inner, t).await, vec![s]);
}

/// Two servers starting at once on one new store both end with the marker,
/// whichever checks first.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn two_servers_starting_at_once_both_see_the_marker() {
    for _ in 0..20 {
        let meta: Arc<dyn MetaStore> = Arc::new(MemoryMetaStore::new());
        let (a, b) = (repo_on(meta.clone()), repo_on(meta.clone()));
        let (x, y) = tokio::join!(
            tokio::spawn(async move { a.mark_new_store_squash_held().await.unwrap() }),
            tokio::spawn(async move { b.mark_new_store_squash_held().await.unwrap() }),
        );
        let got = [x.unwrap(), y.unwrap()];
        assert!(got.contains(&NewStoreMark::Set), "{got:?}");
        assert!(!got.contains(&NewStoreMark::NotNew), "{got:?}");
        assert!(repo_on(meta).squash_held_complete().await.unwrap());
    }
}
