//! Creates that wait on their contents keep the ids of their parent's
//! parents, not the parent: it names every file it changed, and a burst of
//! creates on it held as many copies. Its own test binary, and the only test
//! in it: the allocator counts the bytes of the whole process.

use std::alloc::{GlobalAlloc, Layout, System};
use std::collections::BTreeMap;
use std::sync::atomic::{AtomicIsize, AtomicUsize, Ordering};
use std::sync::Arc;

use bytes::Bytes;
use futures_util::future::{join_all, FutureExt};
use leep_core::memory::{MemoryBlobStore, MemoryMetaStore};
use leep_core::store::{BlobMeta, BlobStore};
use leep_core::{Changeset, ChangesetId, FileChange, FileKind, Hash, RepoPath, Result};
use leep_derive::Repo;
use tokio::sync::Semaphore;

struct Counting;

static LIVE: AtomicIsize = AtomicIsize::new(0);

unsafe impl GlobalAlloc for Counting {
    unsafe fn alloc(&self, layout: Layout) -> *mut u8 {
        LIVE.fetch_add(layout.size() as isize, Ordering::Relaxed);
        unsafe { System.alloc(layout) }
    }

    unsafe fn dealloc(&self, ptr: *mut u8, layout: Layout) {
        LIVE.fetch_sub(layout.size() as isize, Ordering::Relaxed);
        unsafe { System.dealloc(ptr, layout) }
    }
}

#[global_allocator]
static ALLOC: Counting = Counting;

/// Bytes allocated and not freed.
fn live() -> isize {
    LIVE.load(Ordering::Relaxed)
}

/// Its reads wait for a permit of `gate`, and `waiting` counts those that do.
struct Gated {
    inner: MemoryBlobStore,
    gate: Arc<Semaphore>,
    waiting: Arc<AtomicUsize>,
}

#[async_trait::async_trait]
impl BlobStore for Gated {
    async fn put_with_hash(&self, hash: Hash, data: Bytes) -> Result<()> {
        self.inner.put_with_hash(hash, data).await
    }

    async fn get(&self, hash: &Hash) -> Result<Option<Bytes>> {
        self.waiting.fetch_add(1, Ordering::Relaxed);
        let _permit = self.gate.acquire().await.expect("never closed");
        self.waiting.fetch_sub(1, Ordering::Relaxed);
        self.inner.get(hash).await
    }

    async fn list_page(&self, after: Option<Hash>, limit: usize) -> Result<Vec<BlobMeta>> {
        self.inner.list_page(after, limit).await
    }

    async fn delete(&self, hash: &Hash) -> Result<()> {
        self.inner.delete(hash).await
    }
}

fn changeset(parents: Vec<ChangesetId>, message: String, paths: Vec<String>) -> Changeset {
    let change = FileChange::Modify {
        content: Hash::of_blob(b"state\n"),
        kind: FileKind::Regular,
        size: 6,
    };
    Changeset {
        parents,
        author: "t".into(),
        timestamp: 1,
        message,
        changes: paths
            .into_iter()
            .map(|p| (RepoPath::new(p).unwrap(), change.clone()))
            .collect(),
        extra: BTreeMap::new(),
    }
}

#[tokio::test(flavor = "current_thread")]
async fn waiting_creates_do_not_hold_their_parent() {
    const CREATES: usize = 20;
    let gate = Arc::new(Semaphore::new(CREATES));
    let waiting = Arc::new(AtomicUsize::new(0));
    let repo = Repo::new(
        Arc::new(Gated {
            inner: MemoryBlobStore::new(),
            gate: Arc::clone(&gate),
            waiting: Arc::clone(&waiting),
        }),
        Arc::new(MemoryMetaStore::new()),
    );
    repo.blobs()
        .put(Bytes::from_static(b"state\n"))
        .await
        .unwrap();
    let wide = (0..5000).map(|i| format!("dir/file{i}")).collect();
    let parent = repo
        .create_changeset(changeset(Vec::new(), "wide".into(), wide))
        .await
        .unwrap();
    let before = live();
    let read = repo.get_changeset(parent).await.unwrap();
    let one = live() - before;
    drop(read);
    assert!(one > 300_000, "the parent takes {one} bytes in memory");

    let shut = gate.acquire_many(CREATES as u32).await.unwrap();
    let before = live();
    let mut creates = Box::pin(join_all((0..CREATES).map(|i| {
        repo.create_changeset(changeset(
            vec![parent],
            format!("agent {i}"),
            vec![format!("agents/a{i}")],
        ))
    })));
    // Every create has read its parent and waits for its content.
    assert!(creates.as_mut().now_or_never().is_none());
    assert_eq!(waiting.load(Ordering::Relaxed), CREATES);
    let held = live() - before;
    // The creates themselves take some of it, far less than a copy each.
    assert!(
        held < 5 * one,
        "{CREATES} waiting creates hold {held} bytes, their parent takes {one}"
    );
    drop(shut);
    for id in creates.await {
        id.unwrap();
    }
}
