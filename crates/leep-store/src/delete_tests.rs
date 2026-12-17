//! Deletes beside a repack and beside an upload of the same bytes, on the
//! filesystem and in a bucket. The hooks run inside a delete, after it
//! looked for copies and before it hides or removes any.

use std::future::Future;
use std::sync::{Arc, Mutex};

use async_trait::async_trait;
use bytes::Bytes;
use futures::future::BoxFuture;
use futures::stream::BoxStream;
use futures::StreamExt;
use leep_core::{BlobStore, Hash};
use object_store::local::LocalFileSystem;
use object_store::memory::InMemory;
use object_store::path::Path;
use object_store::{
    CopyOptions, GetOptions, GetResult, ListResult, MultipartUpload, ObjectMeta, ObjectStore,
    PutMultipartOptions, PutOptions, PutPayload, PutResult,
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

fn pack_writes() -> PackWrites {
    PackWrites {
        min_objects: 4,
        ..PackWrites::default()
    }
}

/// An upload of the same bytes beside a delete, with a repack that merges
/// its pack into another: the delete's later looks hide both packed copies,
/// the fresh one included, but never a loose one. So the blob is there once
/// the upload has written it again, which it does when the delete returned
/// (ADR 0012; `leep-server`'s `gc` tests run that half), and stays through
/// the repack's cleanup and another repack.
#[tokio::test]
async fn a_blob_uploaded_again_after_a_delete_beside_a_repack_is_kept() {
    for packed in [true, false] {
        let dir = tempfile::tempdir().unwrap();
        let open = || FsBlobStore::new(dir.path()).with_pack_writes(pack_writes());
        let (store, beside) = (open(), open());
        let data = versions(3).remove(2);
        let victim = store.put(data.clone()).await.unwrap();
        if packed {
            repack(&store, Vec::new()).await;
        }
        let published = Arc::new(Mutex::new(None));
        let (out, items) = (published.clone(), upload(0, &data));
        *store.packs.delete_hook.lock().unwrap() = Some(Arc::new(move || {
            if out.lock().unwrap().is_some() {
                return;
            }
            on_side(beside.put_many(items.clone()));
            let p = beside
                .repack_publish_blocking(Hints::new(), full())
                .unwrap();
            *out.lock().unwrap() = Some(p);
        }));
        store.delete(&victim).await.unwrap();
        let p = published.lock().unwrap().take().expect("the repack ran");
        assert!(!open().contains(&victim).await.unwrap(), "packed: {packed}");
        store.put_with_hash(victim, data.clone()).await.unwrap();
        assert_eq!(open().get(&victim).await.unwrap().unwrap(), data);
        p.finish().await.unwrap();
        assert_eq!(open().get(&victim).await.unwrap().unwrap(), data);
        repack(&store, Vec::new()).await;
        assert_eq!(open().get(&victim).await.unwrap().unwrap(), data);
    }
}

/// `data` among enough other blobs to be written as a pack of its own.
fn upload(n: usize, data: &Bytes) -> Vec<(Hash, Bytes)> {
    let filler = (0..4).map(|i| Bytes::from(format!("filler {n} {i}\n")));
    let all = filler.chain([data.clone()]);
    all.map(|b| (Hash::of_blob(&b), b)).collect()
}

/// Run `f` from a hook, which is not async.
fn on_side<T: Send>(f: impl Future<Output = leep_core::Result<T>> + Send) -> T {
    let run = || {
        let rt = tokio::runtime::Builder::new_current_thread().build();
        rt.unwrap().block_on(f).unwrap()
    };
    std::thread::scope(|s| s.spawn(run).join().unwrap())
}

/// A second repack runs between a delete's tombstone and its removal of the
/// loose copy, while the loose copies the first one packed are still there:
/// it writes the same pack under the same id and drops the tombstone, and
/// its own check finds the loose copy present.
#[tokio::test]
async fn a_delete_covers_a_pack_published_again_under_its_id() {
    let dir = tempfile::tempdir().unwrap();
    let store = FsBlobStore::new(dir.path());
    let hashes = put_all(&store).await;
    let hints = chain_hints(&hashes);
    let mut first = store.repack_publish(hints.clone(), full()).await.unwrap();
    first.unlock();
    let gc = FsBlobStore::new(dir.path());
    let (calls, second) = (Mutex::new(0), Arc::new(Mutex::new(None)));
    let (out, beside) = (second.clone(), store.clone());
    let again = hints.clone();
    *gc.packs.delete_hook.lock().unwrap() = Some(Arc::new(move || {
        *calls.lock().unwrap() += 1;
        // 1 is before the tombstone, 2 before the loose copy goes.
        if *calls.lock().unwrap() == 2 {
            let p = beside.repack_publish_blocking(again.clone(), full());
            *out.lock().unwrap() = p.unwrap().report().pack_id.clone();
        }
    }));
    gc.delete(&hashes[2]).await.unwrap();
    let second = second.lock().unwrap().take();
    assert_eq!(second, first.report().pack_id, "same id");
    let fresh = FsBlobStore::new(dir.path());
    assert!(!fresh.contains(&hashes[2]).await.unwrap());

    for (name, objects, _dir) in buckets() {
        let store = ObjectBlobStore::new(objects.clone());
        assert_eq!(put_all(&store).await, hashes);
        let mut first = store.repack_publish(hints.clone(), full()).await.unwrap();
        first.unlock().await;
        let (calls, second) = (Mutex::new(0), Arc::new(Mutex::new(None)));
        let (out, beside, hints) = (second.clone(), store.clone(), hints.clone());
        let gc = hooked(&objects, move || {
            *calls.lock().unwrap() += 1;
            let now = *calls.lock().unwrap() == 2;
            let (out, beside, hints) = (out.clone(), beside.clone(), hints.clone());
            async move {
                if now {
                    let mut p = beside.repack_publish(hints, full()).await.unwrap();
                    p.unlock().await;
                    *out.lock().unwrap() = p.report().pack_id.clone();
                }
            }
        });
        gc.delete(&hashes[2]).await.unwrap();
        let second = second.lock().unwrap().take();
        assert_eq!(second, first.report().pack_id, "{name}: same id");
        let fresh = ObjectBlobStore::new(objects.clone());
        assert!(!fresh.contains(&hashes[2]).await.unwrap(), "{name}");
    }
}

async fn put_all(store: &dyn BlobStore) -> Vec<Hash> {
    let mut hashes = Vec::new();
    for v in versions(6) {
        hashes.push(store.put(v).await.unwrap());
    }
    hashes
}

/// A delete beside an endless stream of packs holding its blob stops with
/// an error after [`MAX_DELETE_LOOKS`] looks, and works when run again.
#[tokio::test]
async fn a_delete_that_keeps_finding_new_packs_gives_up_with_an_error() {
    let data = Bytes::from_static(b"stored again and again\n");
    let victim = Hash::of_blob(&data);
    let batch = move |n: usize| upload(n, &data);
    let looks = Arc::new(Mutex::new(0));

    let dir = tempfile::tempdir().unwrap();
    let open = || FsBlobStore::new(dir.path()).with_pack_writes(pack_writes());
    let (store, other) = (open(), open());
    other.put_many(batch(0)).await.unwrap();
    let (n, more) = (looks.clone(), batch.clone());
    *store.packs.delete_hook.lock().unwrap() = Some(Arc::new(move || {
        let mut n = n.lock().unwrap();
        *n += 1;
        on_side(other.put_many(more(*n)));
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
