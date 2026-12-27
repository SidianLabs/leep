//! What waits for a store keeps no changeset it does not need: one names
//! every file it changes, and many wait at once. Its own test binary, and
//! the only test in it: the allocator counts the bytes of the whole process.

use std::alloc::{GlobalAlloc, Layout, System};
use std::collections::BTreeMap;
use std::sync::atomic::{AtomicIsize, AtomicUsize, Ordering};
use std::sync::Arc;
use std::time::Duration;

use bytes::Bytes;
use futures_util::future::{join_all, FutureExt};
use leep_core::memory::{MemoryBlobStore, MemoryMetaStore};
use leep_core::store::{BlobMeta, BlobStore};
use leep_core::{Changeset, ChangesetId, Error, FileChange, FileKind, Hash, RepoPath, Result};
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

/// Run `work` until all of it waits for the shut `gate`: the bytes it holds
/// then. `check` runs while it waits, and it is finished after.
async fn held_waiting<T>(
    gate: &Semaphore,
    waiting: &AtomicUsize,
    least: usize,
    work: impl std::future::Future<Output = Vec<Result<T>>>,
    check: impl std::future::Future<Output = ()>,
) -> isize {
    let shut = gate.acquire_many(GATE as u32).await.unwrap();
    let before = live();
    let mut work = Box::pin(work);
    // The leader of the lands is a task of its own, so others take turns.
    for _ in 0..200 {
        assert!(work.as_mut().now_or_never().is_none());
        tokio::task::yield_now().await;
    }
    let now = waiting.load(Ordering::Relaxed);
    assert!(now >= least, "{now} reads wait, not {least}");
    let held = live() - before;
    check.await;
    drop(shut);
    for done in work.await {
        done.unwrap();
    }
    held
}

const GATE: usize = 1000;

#[tokio::test(flavor = "current_thread")]
async fn rebases_and_queued_lands_keep_no_changesets() {
    const MANY: usize = 20;
    let gate = Arc::new(Semaphore::new(GATE));
    let waiting = Arc::new(AtomicUsize::new(0));
    let repo = Repo::new(
        Arc::new(Gated {
            inner: MemoryBlobStore::new(),
            gate: Arc::clone(&gate),
            waiting: Arc::clone(&waiting),
        }),
        Arc::new(MemoryMetaStore::new()),
    )
    .with_land_max_batch(1)
    .with_land_queue_batches(Some(MANY));
    repo.blobs()
        .put(Bytes::from_static(b"state\n"))
        .await
        .unwrap();
    let files = |dir: &str, n: usize| (0..n).map(|i| format!("{dir}/file{i}")).collect();
    let base = repo
        .create_changeset(changeset(Vec::new(), "base".into(), files("base", 5000)))
        .await
        .unwrap();
    repo.land(base, "main").await.unwrap();
    let head = repo
        .create_changeset(changeset(vec![base], "head".into(), files("head", 1)))
        .await
        .unwrap();
    repo.land(head, "main").await.unwrap();
    let mut wide = Vec::new();
    for i in 0..MANY {
        let cs = changeset(vec![base], format!("w{i}"), files(&format!("w{i}"), 5000));
        wide.push(repo.create_changeset(cs).await.unwrap());
    }
    let before = live();
    let read = repo.get_changeset(wide[0]).await.unwrap();
    let one = live() - before;
    drop(read);
    assert!(
        one > 300_000,
        "a wide changeset takes {one} bytes in memory"
    );

    let rebases = join_all(wide.iter().map(|id| repo.rebase(*id, head)));
    let held = held_waiting(&gate, &waiting, MANY, rebases, async {}).await;
    assert!(
        held < 5 * one,
        "{MANY} waiting rebases hold {held} bytes, a changeset takes {one}"
    );

    // One lands at a time, so the rest are in the queue: it is full, and
    // takes no other.
    let full = async {
        let other = tokio::time::timeout(Duration::from_secs(20), repo.land(head, "main"));
        let other = other.await.expect("the land waits, so the queue has room");
        assert!(matches!(other, Err(Error::Refused { .. })), "{other:?}");
    };
    let lands = join_all(wide.iter().map(|id| repo.land(*id, "main")));
    let held = held_waiting(&gate, &waiting, 1, lands, full).await;
    assert!(
        held < 5 * one,
        "{MANY} queued lands hold {held} bytes, a changeset takes {one}"
    );
}
