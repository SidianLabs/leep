//! An upload of the bytes GC is deleting, beside a repack of the same bucket
//! (ADR 0012, ADR 0029 "Deletes during a repack"). The store's half of it, on
//! the filesystem too, is in `leep-store`'s `delete_tests`.

use std::future::Future;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use async_trait::async_trait;
use bytes::Bytes;
use futures_util::future::BoxFuture;
use futures_util::stream::{self, BoxStream};
use futures_util::StreamExt;
use leep_core::memory::MemoryMetaStore;
use leep_core::{BlobStore, Hash};
use leep_derive::gc::{self, Clock, GcOptions};
use leep_derive::Repo;
use leep_store::{ObjectBlobStore, PackWrites, RepackOptions, RepackReport};
use object_store::local::LocalFileSystem;
use object_store::memory::InMemory;
use object_store::path::Path;
use object_store::{
    CopyOptions, GetOptions, GetResult, ListResult, MultipartUpload, ObjectMeta, ObjectStore,
    ObjectStoreExt, PutMultipartOptions, PutOptions, PutPayload, PutResult,
};

type Hints = Vec<(Hash, Option<Hash>)>;

fn full() -> RepackOptions {
    RepackOptions::default()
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
            stream::once(async move {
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

/// GC deletes a blob of a bucket while an upload stores the same bytes in a
/// new pack and a repack then merges that pack into another one. The delete's
/// later looks hide both packed copies, the fresh one included; the blob is
/// there all the same once the upload is answered, because an upload that
/// meets a delete writes it again, loose, after the delete returned. It stays
/// through the repack's cleanup, another repack and another collect.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn an_upload_during_a_bucket_delete_beside_a_repack_is_kept() {
    for packed in [true, false] {
        for (name, objects, _dir) in buckets() {
            let what = format!("{name}, packed: {packed}");
            let open = || ObjectBlobStore::new(objects.clone()).with_pack_writes(pack_writes());
            let meta = Arc::new(MemoryMetaStore::new());
            let repo = Repo::new(Arc::new(open()), meta.clone());
            let data = Bytes::from_static(b"uploaded twice\n");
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
            let tombstone = Path::from(format!("packs/tombstones/{new}/{victim}"));
            let hidden = objects.head(&tombstone).await;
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
