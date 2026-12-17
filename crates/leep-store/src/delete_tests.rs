//! Deletes beside a repack and beside an upload of the same bytes, on the
//! filesystem and in a bucket. The hooks run inside a delete, after it
//! looked for copies and before it hides or removes any.

use std::future::Future;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use async_trait::async_trait;
use bytes::Bytes;
use futures::future::BoxFuture;
use futures::stream::BoxStream;
use futures::StreamExt;
use leep_core::memory::MemoryMetaStore;
use leep_core::{BlobStore, Hash};
use leep_derive::gc::{self, Clock, GcOptions};
use leep_derive::Repo;
use object_store::local::LocalFileSystem;
use object_store::memory::InMemory;
use object_store::path::Path;
use object_store::{
    CopyOptions, GetOptions, GetResult, ListResult, MultipartUpload, ObjectMeta, ObjectStore,
    ObjectStoreExt, PutMultipartOptions, PutOptions, PutPayload, PutResult,
};

use crate::{
    FsBlobStore, ObjectBlobStore, PackWrites, RepackOptions, RepackReport, MAX_DELETE_LOOKS,
};

/// Versions of a growing file: each a small edit of the one before.
fn versions(n: usize) -> Vec<Bytes> {
    let mut text = String::new();
    (0..n)
        .map(|i| {
            text.push_str(&format!("line {i}: the quick brown fox\n"));
            Bytes::from(text.clone())
        })
        .collect()
}

type Hints = Vec<(Hash, Option<Hash>)>;

fn chain_hints(hashes: &[Hash]) -> Hints {
    let base = |i: usize| i.checked_sub(1).map(|p| hashes[p]);
    hashes
        .iter()
        .enumerate()
        .map(|(i, h)| (*h, base(i)))
        .collect()
}

fn full() -> RepackOptions {
    RepackOptions::default()
}

async fn repack(store: &FsBlobStore, hints: Hints) -> RepackReport {
    let p = store.repack_publish(hints, full()).await.unwrap();
    p.finish().await.unwrap()
}

async fn repack_bucket(store: &ObjectBlobStore, hints: Hints) -> RepackReport {
    let p = store.repack_publish(hints, full()).await.unwrap();
    p.finish().await.unwrap()
}

/// Each bucket kind, with the temp dir that must outlive it.
fn buckets() -> Vec<(
    &'static str,
    Arc<dyn ObjectStore>,
    Option<tempfile::TempDir>,
)> {
    let dir = tempfile::tempdir().unwrap();
    let local = LocalFileSystem::new_with_prefix(dir.path()).unwrap();
    vec![
        ("memory", Arc::new(InMemory::new()), None),
        ("local", Arc::new(local), Some(dir)),
    ]
}

fn hooked<F: Future<Output = ()> + Send + 'static>(
    inner: &Arc<dyn ObjectStore>,
    hook: impl Fn() -> F + Send + Sync + 'static,
) -> ObjectBlobStore {
    ObjectBlobStore::new(Arc::new(BeforeDelete {
        inner: inner.clone(),
        hook: Box::new(move || Box::pin(hook())),
    }))
}

/// A bucket that runs `hook` before each tombstone PUT and each delete of
/// loose objects: where a delete has looked for copies and is about to hide
/// or remove some.
type BucketHook = Box<dyn Fn() -> BoxFuture<'static, ()> + Send + Sync>;

struct BeforeDelete {
    inner: Arc<dyn ObjectStore>,
    hook: BucketHook,
}

impl std::fmt::Debug for BeforeDelete {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "BeforeDelete({})", self.inner)
    }
}

impl std::fmt::Display for BeforeDelete {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "BeforeDelete({})", self.inner)
    }
}

#[async_trait]
impl ObjectStore for BeforeDelete {
    async fn put_opts(
        &self,
        location: &Path,
        payload: PutPayload,
        opts: PutOptions,
    ) -> object_store::Result<PutResult> {
        (self.hook)().await;
        self.inner.put_opts(location, payload, opts).await
    }
    async fn put_multipart_opts(
        &self,
        location: &Path,
        opts: PutMultipartOptions,
    ) -> object_store::Result<Box<dyn MultipartUpload>> {
        self.inner.put_multipart_opts(location, opts).await
    }
    async fn get_opts(
        &self,
        location: &Path,
        options: GetOptions,
    ) -> object_store::Result<GetResult> {
        self.inner.get_opts(location, options).await
    }
    fn delete_stream(
        &self,
        locations: BoxStream<'static, object_store::Result<Path>>,
    ) -> BoxStream<'static, object_store::Result<Path>> {
        let hook = (self.hook)();
        let inner = self.inner.clone();
        Box::pin(
            futures::stream::once(async move {
                hook.await;
                inner.delete_stream(locations)
            })
            .flatten(),
        )
    }
    fn list(&self, prefix: Option<&Path>) -> BoxStream<'static, object_store::Result<ObjectMeta>> {
        self.inner.list(prefix)
    }
    async fn list_with_delimiter(&self, prefix: Option<&Path>) -> object_store::Result<ListResult> {
        self.inner.list_with_delimiter(prefix).await
    }
    async fn copy_opts(
        &self,
        from: &Path,
        to: &Path,
        options: CopyOptions,
    ) -> object_store::Result<()> {
        self.inner.copy_opts(from, to, options).await
    }
}

/// A repack that publishes inside a delete, after the delete looked for
/// copies and before it hid or removed one: the repack's own check for late
/// deletes finds nothing yet, so the delete has to find the new pack.
#[tokio::test]
async fn a_delete_covers_a_pack_published_while_it_ran() {
    for packed in [true, false] {
        let dir = tempfile::tempdir().unwrap();
        let store = FsBlobStore::new(dir.path());
        let vs = versions(6);
        let mut hashes = Vec::new();
        for v in &vs {
            hashes.push(store.put(v.clone()).await.unwrap());
        }
        if packed {
            repack(&store, chain_hints(&hashes)).await;
            // Something new to pack, so the next one is another pack.
            store.put(Bytes::from_static(b"new\n")).await.unwrap();
        }
        let victim = hashes[2];
        let gc = FsBlobStore::new(dir.path());
        let beside = store.clone();
        let hints = chain_hints(&hashes);
        let published = Arc::new(Mutex::new(None));
        let out = published.clone();
        let hints = Mutex::new(Some(hints));
        *gc.packs.delete_hook.lock().unwrap() = Some(Arc::new(move || {
            let Some(hints) = hints.lock().unwrap().take() else {
                return;
            };
            let p = beside
                .repack_publish_blocking(hints, RepackOptions::default())
                .unwrap();
            *out.lock().unwrap() = Some(p);
        }));
        gc.delete(&victim).await.unwrap();
        let p = published.lock().unwrap().take().expect("the repack ran");
        assert_eq!(p.report().late_tombstones, 0, "packed: {packed}");
        let fresh = FsBlobStore::new(dir.path());
        for (h, v) in hashes.iter().zip(&vs) {
            let want = (*h != victim).then(|| v.clone());
            assert_eq!(fresh.get(h).await.unwrap(), want, "packed: {packed}");
            assert_eq!(fresh.contains(h).await.unwrap(), want.is_some());
        }
        p.finish().await.unwrap();
        // Finishing brings nothing back, and an upload still does.
        assert!(!FsBlobStore::new(dir.path())
            .contains(&victim)
            .await
            .unwrap());
        gc.put(vs[2].clone()).await.unwrap();
        let fresh = FsBlobStore::new(dir.path());
        assert_eq!(fresh.get(&victim).await.unwrap().unwrap(), vs[2]);
    }
}

/// The same, for a bucket.
#[tokio::test]
async fn a_bucket_delete_covers_a_pack_published_while_it_ran() {
    for packed in [true, false] {
        for (name, objects, _dir) in buckets() {
            let store = ObjectBlobStore::new(objects.clone());
            let vs = versions(6);
            let mut hashes = Vec::new();
            for v in &vs {
                hashes.push(store.put(v.clone()).await.unwrap());
            }
            if packed {
                repack_bucket(&store, chain_hints(&hashes)).await;
                store.put(Bytes::from_static(b"new\n")).await.unwrap();
            }
            let victim = hashes[2];
            let published = Arc::new(Mutex::new(None));
            let (out, hints) = (published.clone(), chain_hints(&hashes));
            let beside = store.clone();
            let hints = Mutex::new(Some(hints));
            let gc = hooked(&objects, move || {
                let (hints, beside, out) =
                    (hints.lock().unwrap().take(), beside.clone(), out.clone());
                async move {
                    let Some(hints) = hints else { return };
                    let p = beside
                        .repack_publish(hints, RepackOptions::default())
                        .await
                        .unwrap();
                    *out.lock().unwrap() = Some(p);
                }
            });
            gc.delete(&victim).await.unwrap();
            let p = published.lock().unwrap().take().expect("the repack ran");
            let what = format!("{name}, packed: {packed}");
            assert_eq!(p.report().late_tombstones, 0, "{what}");
            let reader = ObjectBlobStore::new(objects.clone());
            for (h, v) in hashes.iter().zip(&vs) {
                let want = (*h != victim).then(|| v.clone());
                assert_eq!(reader.get(h).await.unwrap(), want, "{what}");
                assert_eq!(reader.contains(h).await.unwrap(), want.is_some(), "{what}");
            }
            p.finish().await.unwrap();
            assert!(
                !ObjectBlobStore::new(objects.clone())
                    .contains(&victim)
                    .await
                    .unwrap(),
                "{what}"
            );
            gc.put(vs[2].clone()).await.unwrap();
            let reader = ObjectBlobStore::new(objects.clone());
            assert_eq!(reader.get(&victim).await.unwrap().unwrap(), vs[2], "{what}");
        }
    }
}

/// A clock a minute ahead, so blobs written just now are old enough.
struct Ahead;

#[async_trait]
impl Clock for Ahead {
    fn now(&self) -> i64 {
        gc::SystemClock.now() + 60
    }
    async fn sleep(&self, _: Duration) {}
}

fn gc_opts() -> GcOptions {
    GcOptions {
        grace: Duration::ZERO,
        fence: Duration::ZERO,
        unsafe_no_fence: true,
        ..GcOptions::default()
    }
}

fn pack_writes() -> PackWrites {
    PackWrites {
        min_objects: 4,
        ..PackWrites::default()
    }
}

/// An upload through `repo` of `data` among enough others to be written as
/// a pack. Returns once it stored them and now waits for the delete in
/// flight, with the task to join.
async fn upload_until_it_waits(repo: &Repo, data: Bytes) -> tokio::task::JoinHandle<()> {
    let hash = Hash::of_blob(&data);
    let mut items: Vec<Bytes> = (0..6)
        .map(|i| Bytes::from(format!("beside {i}\n")))
        .collect();
    items.push(data);
    let r = repo.clone();
    let task = tokio::spawn(async move {
        r.put_blobs(items).await.unwrap();
    });
    // Its rescue row comes after its bytes and before its wait.
    let rescued = || repo.meta().get_derived(gc::BLOB_RESCUE, &hash);
    while rescued().await.unwrap().is_none() {
        tokio::time::sleep(Duration::from_millis(1)).await;
    }
    task
}

/// GC deletes a blob while an upload stores the same bytes in a new pack
/// and a repack then merges that pack into another one. The delete's later
/// looks hide both packed copies, the fresh one included; the blob is there
/// all the same once the upload is answered, because an upload that meets a
/// delete writes it again, loose, after the delete returned. It stays
/// through the repack's cleanup, another repack and another collect.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn an_upload_during_a_delete_beside_a_repack_is_kept() {
    for packed in [true, false] {
        let dir = tempfile::tempdir().unwrap();
        let open = || FsBlobStore::new(dir.path()).with_pack_writes(pack_writes());
        let (store, beside) = (open(), open());
        let meta = Arc::new(MemoryMetaStore::new());
        let repo = Repo::new(Arc::new(store.clone()), meta.clone());
        let data = versions(3).remove(2);
        let victim = repo.put_blob(data.clone()).await.unwrap();
        if packed {
            repack(&store, Vec::new()).await;
        }
        gc::condemn(&repo, &gc_opts(), &Ahead).await.unwrap();

        let (rt, client) = (tokio::runtime::Handle::current(), repo.clone());
        let state = Arc::new(Mutex::new(None));
        let (out, bytes) = (state.clone(), data.clone());
        *store.packs.delete_hook.lock().unwrap() = Some(Arc::new(move || {
            if out.lock().unwrap().is_some() {
                return;
            }
            let upload = std::thread::scope(|s| {
                let run = || rt.block_on(upload_until_it_waits(&client, bytes.clone()));
                s.spawn(run).join().unwrap()
            });
            let p = beside
                .repack_publish_blocking(Hints::new(), full())
                .unwrap();
            *out.lock().unwrap() = Some((upload, p));
        }));
        let r = gc::collect(&repo, &gc_opts(), &Ahead).await.unwrap();
        assert_eq!(r.deleted, 1, "packed: {packed}: {r:?}");
        *store.packs.delete_hook.lock().unwrap() = None;
        let (upload, p) = state.lock().unwrap().take().expect("the hook ran");
        let hidden = std::fs::read_to_string(dir.path().join("packs/tombstones")).unwrap();
        let new = p.report().pack_id.clone().unwrap();
        assert!(hidden.contains(&format!("{new} {victim}")), "{hidden}");
        upload.await.unwrap();

        assert_eq!(open().get(&victim).await.unwrap().unwrap(), data);
        p.finish().await.unwrap();
        assert_eq!(open().get(&victim).await.unwrap().unwrap(), data);
        repack(&store, Vec::new()).await;
        gc::collect(&repo, &gc_opts(), &Ahead).await.unwrap();
        assert_eq!(open().get(&victim).await.unwrap().unwrap(), data);
    }
}

/// The same, for a bucket.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn an_upload_during_a_bucket_delete_beside_a_repack_is_kept() {
    for packed in [true, false] {
        for (name, objects, _dir) in buckets() {
            let what = format!("{name}, packed: {packed}");
            let open = || ObjectBlobStore::new(objects.clone()).with_pack_writes(pack_writes());
            let meta = Arc::new(MemoryMetaStore::new());
            let repo = Repo::new(Arc::new(open()), meta.clone());
            let data = versions(3).remove(2);
            let victim = repo.put_blob(data.clone()).await.unwrap();
            if packed {
                repack_bucket(&open(), Vec::new()).await;
            }
            gc::condemn(&repo, &gc_opts(), &Ahead).await.unwrap();

            let state = Arc::new(Mutex::new(None));
            let once = Arc::new(Mutex::new(true));
            let (out, beside, client, bytes) = (state.clone(), open(), repo.clone(), data.clone());
            let gc_store = hooked(&objects, move || {
                let first = std::mem::take(&mut *once.lock().unwrap());
                let (out, beside) = (out.clone(), beside.clone());
                let (client, bytes) = (client.clone(), bytes.clone());
                async move {
                    if first {
                        let upload = upload_until_it_waits(&client, bytes).await;
                        let p = beside.repack_publish(Hints::new(), full()).await.unwrap();
                        *out.lock().unwrap() = Some((upload, p));
                    }
                }
            });
            let collector = Repo::new(Arc::new(gc_store), meta.clone());
            let r = gc::collect(&collector, &gc_opts(), &Ahead).await.unwrap();
            assert_eq!(r.deleted, 1, "{what}: {r:?}");
            let (upload, p) = state.lock().unwrap().take().expect("the hook ran");
            let new = p.report().pack_id.clone().unwrap();
            let hidden = objects
                .head(&crate::objpacks::tombstone_key(&new, &victim))
                .await;
            assert!(hidden.is_ok(), "{what}: {hidden:?}");
            upload.await.unwrap();

            assert_eq!(open().get(&victim).await.unwrap().unwrap(), data, "{what}");
            p.finish().await.unwrap();
            assert_eq!(open().get(&victim).await.unwrap().unwrap(), data, "{what}");
            repack_bucket(&open(), Vec::new()).await;
            gc::collect(&repo, &gc_opts(), &Ahead).await.unwrap();
            assert_eq!(open().get(&victim).await.unwrap().unwrap(), data, "{what}");
        }
    }
}

/// A delete beside an endless stream of packs holding its blob stops with
/// an error after [`MAX_DELETE_LOOKS`] looks, and works when run again.
#[tokio::test]
async fn a_delete_that_keeps_finding_new_packs_gives_up_with_an_error() {
    let data = Bytes::from_static(b"stored again and again\n");
    let victim = Hash::of_blob(&data);
    let batch = move |n: usize| -> Vec<(Hash, Bytes)> {
        let filler = (0..4).map(|i| Bytes::from(format!("filler {n} {i}\n")));
        let all = filler.chain([data.clone()]);
        all.map(|b| (Hash::of_blob(&b), b)).collect()
    };
    let looks = Arc::new(Mutex::new(0));

    let dir = tempfile::tempdir().unwrap();
    let open = || FsBlobStore::new(dir.path()).with_pack_writes(pack_writes());
    let (store, other) = (open(), open());
    other.put_many(batch(0)).await.unwrap();
    let (n, more) = (looks.clone(), batch.clone());
    *store.packs.delete_hook.lock().unwrap() = Some(Arc::new(move || {
        let mut n = n.lock().unwrap();
        *n += 1;
        let put = other.put_many(more(*n));
        std::thread::scope(|s| {
            let rt = tokio::runtime::Builder::new_current_thread()
                .build()
                .unwrap();
            s.spawn(move || rt.block_on(put).unwrap()).join().unwrap();
        });
    }));
    let e = store.delete(&victim).await.unwrap_err().to_string();
    assert!(e.contains("run the delete again"), "{e}");
    // Once more than it looked: before it removed the loose copy too.
    assert_eq!(*looks.lock().unwrap(), MAX_DELETE_LOOKS + 1);
    *store.packs.delete_hook.lock().unwrap() = None;
    store.delete(&victim).await.unwrap();
    assert!(!open().contains(&victim).await.unwrap());

    for (name, objects, _dir) in buckets() {
        *looks.lock().unwrap() = 0;
        let open = || ObjectBlobStore::new(objects.clone()).with_pack_writes(pack_writes());
        let other = open();
        other.put_many(batch(0)).await.unwrap();
        let (n, more) = (looks.clone(), batch.clone());
        let store = hooked(&objects, move || {
            let items = {
                let mut n = n.lock().unwrap();
                *n += 1;
                more(*n)
            };
            let other = other.clone();
            async move {
                other.put_many(items).await.unwrap();
            }
        });
        let e = store.delete(&victim).await.unwrap_err().to_string();
        assert!(e.contains("run the delete again"), "{name}: {e}");
        open().delete(&victim).await.unwrap();
        assert!(!open().contains(&victim).await.unwrap(), "{name}");
    }
}

/// Review: a second repack between the delete's tombstone and its loose
/// delete rewrites the same pack under the same id (the loose copies of the
/// first are still there), drops the tombstone, and finds the loose copy
/// present, so it adds none back.
#[tokio::test]
async fn review_a_pack_republished_under_its_id_during_a_delete() {
    for (name, objects, _dir) in buckets() {
        let store = ObjectBlobStore::new(objects.clone());
        let vs = versions(6);
        let mut hashes = Vec::new();
        for v in &vs {
            hashes.push(store.put(v.clone()).await.unwrap());
        }
        let mut first = store
            .repack_publish(chain_hints(&hashes), full())
            .await
            .unwrap();
        first.unlock().await;
        let victim = hashes[2];
        let second = Arc::new(Mutex::new(None));
        let calls = Arc::new(Mutex::new(0));
        let (out, beside, hints) = (second.clone(), store.clone(), chain_hints(&hashes));
        let gc = hooked(&objects, move || {
            let n = {
                let mut c = calls.lock().unwrap();
                *c += 1;
                *c
            };
            let (out, beside, hints) = (out.clone(), beside.clone(), hints.clone());
            async move {
                // 1 is the tombstone PUT, 2 the delete of the loose copy.
                if n == 2 {
                    let mut p = beside.repack_publish(hints, full()).await.unwrap();
                    p.unlock().await;
                    *out.lock().unwrap() = Some(p.report().clone());
                }
            }
        });
        gc.delete(&victim).await.unwrap();
        let second = second.lock().unwrap().take().expect("the repack ran");
        assert_eq!(second.pack_id, first.report().pack_id, "{name}: same id");
        let reader = ObjectBlobStore::new(objects.clone());
        assert!(
            !reader.contains(&victim).await.unwrap(),
            "{name}: deleted, still stored; late {}",
            second.late_tombstones
        );
    }
}

/// The same on the filesystem, which skips nothing.
#[tokio::test]
async fn review_a_pack_republished_under_its_id_during_a_delete_fs() {
    let dir = tempfile::tempdir().unwrap();
    let store = FsBlobStore::new(dir.path());
    let mut hashes = Vec::new();
    for v in versions(6) {
        hashes.push(store.put(v).await.unwrap());
    }
    let mut first = store
        .repack_publish(chain_hints(&hashes), full())
        .await
        .unwrap();
    first.unlock();
    let gc = FsBlobStore::new(dir.path());
    let calls = Mutex::new(0);
    let second = Arc::new(Mutex::new(None));
    let (out, beside, hints) = (second.clone(), store.clone(), chain_hints(&hashes));
    *gc.packs.delete_hook.lock().unwrap() = Some(Arc::new(move || {
        let mut c = calls.lock().unwrap();
        *c += 1;
        if *c == 2 {
            let p = beside
                .repack_publish_blocking(hints.clone(), full())
                .unwrap();
            *out.lock().unwrap() = Some(p.report().clone());
        }
    }));
    gc.delete(&hashes[2]).await.unwrap();
    let second = second.lock().unwrap().take().expect("the repack ran");
    assert_eq!(second.pack_id, first.report().pack_id, "same id");
    assert!(!FsBlobStore::new(dir.path())
        .contains(&hashes[2])
        .await
        .unwrap());
}

/// Review: a delete while the repack's cleanup has the loose copy aside.
#[tokio::test]
async fn review_a_delete_while_cleanup_holds_the_loose_copy_aside() {
    let dir = tempfile::tempdir().unwrap();
    let store = FsBlobStore::new(dir.path());
    let mut hashes = Vec::new();
    for v in versions(6) {
        hashes.push(store.put(v).await.unwrap());
    }
    let (root, all) = (dir.path().to_path_buf(), hashes.clone());
    let opts = RepackOptions {
        hook: Some(Arc::new(move |s| {
            if s == crate::RepackStep::LooseMovedAside(1) {
                let (root, all) = (root.clone(), all.clone());
                std::thread::spawn(move || {
                    tokio::runtime::Builder::new_current_thread()
                        .build()
                        .unwrap()
                        .block_on(FsBlobStore::new(root).delete_many(&all))
                })
                .join()
                .unwrap()?;
            }
            Ok(())
        })),
        ..full()
    };
    let p = store
        .repack_publish(chain_hints(&hashes), opts)
        .await
        .unwrap();
    p.finish().await.unwrap();
    let mut back = Vec::new();
    for h in &hashes {
        if FsBlobStore::new(dir.path()).contains(h).await.unwrap() {
            back.push(*h);
        }
    }
    assert!(back.is_empty(), "deleted, then put back: {back:?}");
}

struct DiesPartway {
    inner: leep_core::memory::MemoryBlobStore,
    die: Mutex<bool>,
}

#[async_trait]
impl BlobStore for DiesPartway {
    async fn put_with_hash(&self, h: Hash, d: Bytes) -> leep_core::Result<()> {
        self.inner.put_with_hash(h, d).await
    }
    async fn get(&self, h: &Hash) -> leep_core::Result<Option<Bytes>> {
        self.inner.get(h).await
    }
    async fn contains(&self, h: &Hash) -> leep_core::Result<bool> {
        self.inner.contains(h).await
    }
    async fn list_page(
        &self,
        after: Option<Hash>,
        limit: usize,
    ) -> leep_core::Result<Vec<leep_core::BlobMeta>> {
        self.inner.list_page(after, limit).await
    }
    async fn delete(&self, h: &Hash) -> leep_core::Result<()> {
        self.inner.delete(h).await
    }
    async fn delete_many(&self, hashes: &[Hash]) -> leep_core::Result<()> {
        if *self.die.lock().unwrap() {
            for h in &hashes[..hashes.len() / 2] {
                self.inner.delete(h).await?;
            }
            return Err(leep_core::Error::Storage("died".into()));
        }
        self.inner.delete_many(hashes).await
    }
}

/// Review: what a collect that stops inside a batch leaves.
#[tokio::test]
async fn review_a_collect_that_dies_inside_a_batch() {
    let blobs = Arc::new(DiesPartway {
        inner: leep_core::memory::MemoryBlobStore::new(),
        die: Mutex::new(true),
    });
    let meta = Arc::new(MemoryMetaStore::new());
    let repo = Repo::new(blobs.clone(), meta.clone());
    let mut all = Vec::new();
    for i in 0..64 {
        let d = Bytes::from(format!("orphan {i}\n"));
        all.push((blobs.put(d.clone()).await.unwrap(), d));
    }
    gc::condemn(&repo, &gc_opts(), &Ahead).await.unwrap();
    gc::collect(&repo, &gc_opts(), &Ahead).await.unwrap_err();
    async fn tally(all: &[(Hash, Bytes)], repo: &Repo) -> (usize, usize) {
        let (mut stored, mut deleting) = (0, 0);
        for (h, _) in all {
            stored += usize::from(repo.blobs().contains(h).await.unwrap());
            let doom = repo.meta().get_derived(gc::BLOB_DOOM, h).await.unwrap();
            deleting += usize::from(doom.unwrap()[8] == 0);
        }
        (stored, deleting)
    }
    println!(
        "after the death: stored, deleting {:?}",
        tally(&all, &repo).await
    );
    *blobs.die.lock().unwrap() = false;
    let r = gc::collect(&repo, &gc_opts(), &Ahead).await.unwrap();
    println!(
        "next collect deleted {}: {:?}",
        r.deleted,
        tally(&all, &repo).await
    );
    let (mut conflict, mut ok) = (0, 0);
    let puts = all.iter().map(|(_, d)| repo.put_blob(d.clone()));
    for r in futures::future::join_all(puts).await {
        match r {
            Ok(_) => ok += 1,
            Err(e) => {
                assert!(e.to_string().contains("being garbage collected"), "{e}");
                conflict += 1
            }
        }
    }
    println!("uploads after it: {ok} ok, {conflict} conflict");
    gc::collect(&repo, &gc_opts(), &Ahead).await.unwrap();
    println!("a third collect: {:?}", tally(&all, &repo).await);
    for (_, d) in &all {
        repo.put_blob(d.clone()).await.unwrap();
    }
    assert_eq!(tally(&all, &repo).await.0, 64);
}
