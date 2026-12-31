//! Derived data framework. Each kind computes `value(changeset)` from the
//! changeset and its parents' values; [`derive`] walks missing ancestors with
//! an explicit stack (histories are too deep for recursion), derives them
//! parents first, several at a time ([`wavefront`], ADR 0050), and caches
//! each under `(kind, changeset id)` in the `MetaStore`.

mod chain_walk;
pub(crate) mod generation;
pub mod history_pack;
mod history_tree;
mod last_merge;
mod log_filter;
mod root_tree;
mod skiplist;
pub(crate) mod wavefront;

use std::collections::{HashMap, HashSet};
use std::ops::Range;
use std::sync::Arc;

use async_trait::async_trait;
use bytes::Bytes;
use futures_util::future::BoxFuture;
use leep_core::{Changeset, ChangesetId, DerivedRow, Error, Hash, MetaStore, Result};

use crate::Repo;

pub use generation::Generation;
pub use history_tree::{
    chunk_ranges, flat_row, split_row, worth_patching, ChunkRef, HistoryEntry, HistoryNode,
    HistoryTree, NodeRef, ResolvedRow, Row, SplitChange, StoredHistoryNode,
    NODE_KIND as HISTORY_NODE_KIND,
};
pub(crate) use history_tree::{ends_chunk, run_ranges, FLAT_MAX};
pub use last_merge::LastMerge;
pub use log_filter::{
    author_fingerprint, class_of, key_fingerprint, level_count, name_key, own_fingerprints,
    value_fingerprint, FilterRow, Level, LogFilterIndex, CLASS_AUTHOR, CLASS_KEY, CLASS_VALUE,
    INDEXED_VALUES, LEVEL_CAP, NAME_KIND as LOG_FILTER_NAME_KIND, SIDE_BUDGET,
};
pub(crate) use log_filter::{LogFilterCaches, LOG_FILTER_CACHE_BYTES};
pub use root_tree::RootTree;
pub use skiplist::{SkipEntry, Skiplist};
pub(crate) use skiplist::{SkipPlan, MAX_RUNNING_SKIP_PLANS};

/// A kind of derived data keyed by changeset id.
#[async_trait]
pub trait DerivedKind: Send + Sync + 'static {
    /// Key namespace in the `MetaStore`.
    const NAME: &'static str;

    /// Compute the value for `id`. `parents` holds the already-derived value
    /// of every parent, in order.
    async fn derive(
        repo: &Repo,
        id: ChangesetId,
        cs: &Changeset,
        parents: &[Bytes],
    ) -> Result<Bytes>;

    /// Whether [`derive`] may hold this kind's rows back and store a window
    /// of changesets' rows in one write, through [`DerivedKind::derive_staged`].
    /// Values held back are found by [`derive`] (a merge asks for its merge
    /// base's), and other rows through [`DerivedKind::derive_staged`]'s own
    /// staging, until they are stored.
    const STAGED: bool = false;

    /// [`DerivedKind::derive`], adding any other rows it stores to `rows`
    /// instead of writing them, for a kind that is [`DerivedKind::STAGED`].
    /// Reads of staged rows must still find them until
    /// [`DerivedKind::unstage`].
    async fn derive_staged(
        repo: &Repo,
        id: ChangesetId,
        cs: &Changeset,
        parents: &[Bytes],
        rows: &mut Vec<DerivedRow>,
    ) -> Result<Bytes> {
        let _ = rows;
        Self::derive(repo, id, cs, parents).await
    }

    /// Called with staged rows once they are stored, or dropped after an
    /// error.
    fn unstage(_repo: &Repo, _rows: &[DerivedRow]) {}

    /// Called with staged rows dropped after an error, which were never
    /// stored (or not known to be), after [`DerivedKind::unstage`].
    fn dropped(_repo: &Repo, _rows: &[DerivedRow]) {}

    /// Called before each window of changesets is derived, oldest first, to
    /// read what their derivations will need in a few round trips. Windows
    /// are prepared one after another, while earlier windows derive.
    async fn prepare(_repo: &Repo, _window: &[(ChangesetId, &Changeset)]) {}

    /// Whether a derivation of this kind keeps the skiplist rows its
    /// ancestry queries read until it ends (see `ancestry::SKIPLIST_READS`).
    const KEEP_SKIPLIST_READS: bool = false;

    /// Check the stored `value` of `parent`, a parent outside the range
    /// being derived, before a child is derived from it: a value that
    /// decodes but is wrong would go into every row derived after it. A
    /// kind whose rule can be checked against the parent's own parents
    /// cheaply does so; the rest trust the row, as before.
    async fn check_input(_repo: &Repo, _parent: ChangesetId, _value: &Bytes) -> Result<()> {
        Ok(())
    }
}

tokio::task_local! {
    /// Kinds whose derive lock this task holds, so a derivation that asks for
    /// its own kind again (a merge asking for its merge base) does not wait on
    /// itself. A kind is listed once more for each derivation of it nested in
    /// another ([`nested`]). A task spawned without `wavefront::scoped` loses
    /// this, and would wait on the lock its own derivation holds.
    static HELD: std::cell::RefCell<Vec<Held>>;
}

/// A held derive lock, free once the derivation and every task of it that
/// derives are gone. Tasks of a dropped derivation end in the background,
/// and what they staged goes with them (author names marked as written,
/// history nodes): the next derivation of the kind must neither rely on that
/// nor lose what it staged to it. The task that writes staged rows holds no
/// copy: its rows are forgotten before the lock goes, and what it may still
/// store are the rows the next derivation writes too.
type LockGuard = Arc<tokio::sync::OwnedMutexGuard<()>>;

/// A kind this task derives.
#[derive(Clone)]
struct Held {
    kind: &'static str,
    /// Its lock, in the derivation that took it.
    lock: Option<LockGuard>,
}

/// Whether this task is inside a derivation of `kind`.
fn holds(kind: &str) -> bool {
    depth(kind) > 0
}

/// How many derivations of `kind` this task is inside: 0 when it does not
/// hold `kind`'s derive lock, 1 in the derivation that took it, one more
/// for each [`nested`] in that one. Spawned wave tasks carry the count.
pub(crate) fn depth(kind: &str) -> usize {
    HELD.try_with(|h| h.borrow().iter().filter(|k| k.kind == kind).count())
        .unwrap_or(0)
}

/// Run `work`, a derivation of `kind` started inside one that holds its
/// lock, counted one deeper ([`depth`]).
pub(crate) async fn nested<T>(kind: &'static str, work: impl std::future::Future<Output = T>) -> T {
    let mut kinds = HELD.try_with(|h| h.borrow().clone()).unwrap_or_default();
    kinds.push(Held { kind, lock: None });
    HELD.scope(std::cell::RefCell::new(kinds), work).await
}

/// `K`'s value for `id` if it is staged or stored, deriving nothing: what
/// [`derive`] answers before it derives.
pub(crate) async fn existing<K: DerivedKind>(
    repo: &Repo,
    id: ChangesetId,
) -> Result<Option<Bytes>> {
    if let Some(v) = staged_value(repo, K::NAME, id) {
        return Ok(Some(v));
    }
    crate::read_stats::round(1, repo.meta().get_derived(K::NAME, &id.0)).await
}

/// Get (deriving and caching if needed) kind `K` for `id`.
///
/// Deriving a kind takes that kind's lock, so concurrent requests (and the
/// background warmer) never derive the same range twice: the second waits,
/// then finds the rows the first stored. Kinds only depend on other kinds
/// without cycles, so the locks are always taken in one order.
pub async fn derive<K: DerivedKind>(repo: &Repo, id: ChangesetId) -> Result<Bytes> {
    if let Some(v) = staged_value(repo, K::NAME, id) {
        return Ok(v);
    }
    if let Some(v) = crate::read_stats::round(1, repo.meta().get_derived(K::NAME, &id.0)).await? {
        return Ok(v);
    }
    refuse_in_bounded_query(repo, K::NAME)?;
    if holds(K::NAME) {
        return derive_missing::<K>(repo, id).await;
    }
    let lock = Arc::new(repo.derive_lock(K::NAME).lock_owned().await);
    if let Some(v) = staged_value(repo, K::NAME, id) {
        return Ok(v);
    }
    if let Some(v) = repo.meta().get_derived(K::NAME, &id.0).await? {
        return Ok(v);
    }
    holding::<K, _>(lock, derive_missing::<K>(repo, id)).await
}

/// Run `work` as the holder of `lock`, `K`'s derive lock.
async fn holding<K: DerivedKind, T>(
    lock: LockGuard,
    work: impl std::future::Future<Output = T>,
) -> T {
    let mut kinds = HELD.try_with(|h| h.borrow().clone()).unwrap_or_default();
    kinds.push(Held {
        kind: K::NAME,
        lock: Some(lock),
    });
    let reads = crate::ancestry::skiplist_reads_for(K::KEEP_SKIPLIST_READS);
    HELD.scope(
        std::cell::RefCell::new(kinds),
        crate::ancestry::SKIPLIST_READS.scope(reads, work),
    )
    .await
}

/// Derive kind `K` for every head in `heads` as one range: what any of them
/// lacks, each changeset once, on one wavefront (ADR 0058). History the
/// heads share is derived once, and the chains of different heads run side
/// by side. Returns how many heads lacked a value.
pub async fn derive_heads<K: DerivedKind>(repo: &Repo, heads: &[ChangesetId]) -> Result<usize> {
    Ok(derive_heads_with::<K>(repo, heads).await?.0)
}

/// [`derive_heads`], returning how many changesets were derived.
pub async fn derive_heads_counted<K: DerivedKind>(
    repo: &Repo,
    heads: &[ChangesetId],
) -> Result<usize> {
    Ok(derive_heads_with::<K>(repo, heads).await?.1)
}

/// Heads that lacked a value, and changesets derived.
async fn derive_heads_with<K: DerivedKind>(
    repo: &Repo,
    heads: &[ChangesetId],
) -> Result<(usize, usize)> {
    let missing = missing_heads::<K>(repo, heads).await?;
    if missing.is_empty() {
        return Ok((0, 0));
    }
    refuse_in_bounded_query(repo, K::NAME)?;
    if holds(K::NAME) {
        let (_, n) = derive_range::<K>(repo, &missing).await?;
        return Ok((missing.len(), n));
    }
    let lock = Arc::new(repo.derive_lock(K::NAME).lock_owned().await);
    // Another derivation may have stored some while this one waited.
    let missing = missing_heads::<K>(repo, &missing).await?;
    let mut n = 0;
    if !missing.is_empty() {
        n = holding::<K, _>(lock, derive_range::<K>(repo, &missing))
            .await?
            .1;
    }
    Ok((missing.len(), n))
}

/// A bounded query (ADR 0058) never derives an index range: rows it
/// expected are gone (a `repair drop` raced it), so it answers that the
/// index is behind and the client retries.
fn refuse_in_bounded_query(repo: &Repo, kind: &'static str) -> Result<()> {
    if repo.bounded.is_none() {
        return Ok(());
    }
    match crate::indexing::IndexGroup::of_kind(kind) {
        Some(g) => Err(crate::indexing::bounded::rows_vanished(g)),
        None => Ok(()),
    }
}

/// `heads` without a stored or staged value of `K`, once each, in order.
async fn missing_heads<K: DerivedKind>(
    repo: &Repo,
    heads: &[ChangesetId],
) -> Result<Vec<ChangesetId>> {
    let mut seen = HashSet::new();
    let heads: Vec<ChangesetId> = heads
        .iter()
        .copied()
        .filter(|h| seen.insert(*h) && staged_value(repo, K::NAME, *h).is_none())
        .collect();
    let mut out = Vec::new();
    for chunk in heads.chunks(BATCH) {
        let have = get_derived_many(repo.meta().as_ref(), K::NAME, chunk).await?;
        out.extend(
            chunk
                .iter()
                .zip(have)
                .filter(|(_, v)| v.is_none())
                .map(|(id, _)| *id),
        );
    }
    Ok(out)
}

/// Changesets read or checked per round trip while finding and deriving a
/// missing range.
pub(crate) const BATCH: usize = 256;

async fn derive_missing<K: DerivedKind>(repo: &Repo, id: ChangesetId) -> Result<Bytes> {
    derive_range::<K>(repo, &[id])
        .await?
        .0
        .ok_or_else(|| Error::Storage("derivation produced no value".into()))
}

/// Frontiers at most this wide are walked a first-parent chain at a time
/// ([`chain_walk::follow_chain`]): a wider one already fills its batches.
const CHAIN_SEEDS: usize = 8;

/// Derive `K` for `roots`, which the caller found missing, and every
/// ancestor of theirs that lacks a value. Returns the value of the root
/// placed last, which for one root is that root's, and how many changesets
/// the range held.
async fn derive_range<K: DerivedKind>(
    repo: &Repo,
    roots: &[ChangesetId],
) -> Result<(Option<Bytes>, usize)> {
    let meta = repo.meta();
    // Find the changesets lacking a value, a batch of them per round trip,
    // keeping only their parents: a whole range of changesets (Linux has 1.5
    // million) does not fit in memory, and each is read again when derived.
    let mut parents: HashMap<ChangesetId, Range<usize>> = HashMap::new();
    let mut arena: Vec<ChangesetId> = Vec::new();
    let mut seen: HashSet<ChangesetId> = roots.iter().copied().collect();
    let mut frontier: Vec<ChangesetId> = seen.iter().copied().collect();
    let mut first = true;
    // A narrow frontier is followed a first-parent chain at a time down the
    // skiplists (ADR 0077); the skiplist kind itself has no rows to follow.
    let chains = K::NAME != <Skiplist as DerivedKind>::NAME;
    while !frontier.is_empty() {
        if !first && chains && frontier.len() <= CHAIN_SEEDS {
            for s in std::mem::take(&mut frontier) {
                chain_walk::follow_chain(
                    repo,
                    K::NAME,
                    s,
                    &mut seen,
                    &mut parents,
                    &mut arena,
                    &mut frontier,
                )
                .await?;
            }
            continue;
        }
        let mut missing = Vec::with_capacity(frontier.len());
        for chunk in frontier.chunks(BATCH) {
            // The roots were checked by the caller.
            let have = if first {
                vec![None; chunk.len()]
            } else {
                get_derived_many(meta.as_ref(), K::NAME, chunk).await?
            };
            missing.extend(
                chunk
                    .iter()
                    .zip(have)
                    .filter(|(_, v)| v.is_none())
                    .map(|(id, _)| *id),
            );
        }
        first = false;
        frontier.clear();
        for chunk in missing.chunks(BATCH) {
            for (cid, ps) in chunk.iter().zip(get_parents(repo, chunk).await?) {
                let start = arena.len();
                arena.extend_from_slice(&ps);
                parents.insert(*cid, start..arena.len());
                frontier.extend(ps.iter().filter(|p| seen.insert(**p)));
            }
        }
    }
    drop(seen);

    // Parents before children: iterative post-order over the parents found.
    let mut order: Vec<ChangesetId> = Vec::with_capacity(parents.len());
    let mut done: HashSet<ChangesetId> = HashSet::with_capacity(parents.len());
    for &root in roots {
        if !done.insert(root) {
            continue;
        }
        let mut stack = vec![(root, 0usize)];
        while let Some((top, next)) = stack.last_mut() {
            let ps = &arena[parents[top].clone()];
            if let Some(&p) = ps.get(*next) {
                *next += 1;
                if parents.contains_key(&p) && done.insert(p) {
                    stack.push((p, 0));
                }
            } else {
                order.push(*top);
                stack.pop();
            }
        }
    }
    drop(done);

    let dag = wavefront::Dag::new(order, |id| &arena[parents[id].clone()]);
    drop(parents);
    drop(arena);
    let mut wave = DeriveWave::<K>::new(repo, &dag);
    let result = wavefront::run(repo, &dag, repo.derive_jobs(), &mut wave).await;
    let result = match result {
        Ok(()) => wave.flush(true).await,
        Err(e) => Err(e),
    };
    wave.abandon().await;
    result.map(|()| (wave.last.take(), dag.len()))
}

/// A value of `kind` computed by a running derivation and not stored yet.
fn staged_value(repo: &Repo, kind: &'static str, id: ChangesetId) -> Option<Bytes> {
    repo.staged_values
        .lock()
        .unwrap()
        .get(&(kind, id.0))
        .cloned()
}

/// The value of kind `K` for `id` if one is stored or staged: a hint for a
/// caller with another way to its answer, so nothing is derived and a read
/// that fails says nothing.
pub(crate) async fn peek<K: DerivedKind>(repo: &Repo, id: ChangesetId) -> Option<Bytes> {
    if let Some(v) = staged_value(repo, K::NAME, id) {
        return Some(v);
    }
    let read = crate::read_stats::round(1, repo.meta().get_derived(K::NAME, &id.0));
    read.await.ok().flatten()
}

/// Forget the staged values among `rows`, once stored or dropped.
fn forget_staged_values(repo: &Repo, kind: &'static str, rows: &[DerivedRow]) {
    let mut values = repo.staged_values.lock().unwrap();
    for row in rows.iter().filter(|r| r.kind == kind) {
        values.remove(&(kind, row.key));
    }
}

/// Most staged rows held back before a write.
const STAGED_ROWS: usize = 4096;

/// A spawned write of staged rows.
type StagedWrite = tokio::task::JoinHandle<Result<()>>;

/// Deriving a missing range of kind `K`, a changeset per task. A
/// [`DerivedKind::STAGED`] kind's rows are held back in the order changesets
/// finish (parents first) and written a window at a time, one write in
/// flight while derivation goes on; other kinds store each value in its
/// task, after its parents' values.
struct DeriveWave<K: DerivedKind> {
    repo: Repo,
    /// `K`'s derive lock, for the tasks.
    lock: Option<LockGuard>,
    /// Values of finished changesets with children still to start, and how
    /// many: memory follows the width of history, not its length.
    computed: HashMap<u32, (Bytes, u32)>,
    /// Staged rows of finished changesets, not yet handed to a write.
    pending: Vec<DerivedRow>,
    /// Changesets finished since the last write.
    since_write: usize,
    /// The write in flight and the rows it carries.
    writing: Option<(StagedWrite, Arc<[DerivedRow]>)>,
    head: usize,
    last: Option<Bytes>,
    _kind: std::marker::PhantomData<fn() -> K>,
}

impl<K: DerivedKind> DeriveWave<K> {
    fn new(repo: &Repo, dag: &wavefront::Dag) -> Self {
        let lock = |h: &std::cell::RefCell<Vec<Held>>| {
            let held = h.borrow();
            let mut locks = held.iter().filter(|h| h.kind == K::NAME);
            locks.find_map(|h| h.lock.clone())
        };
        DeriveWave {
            repo: repo.clone(),
            lock: HELD.try_with(lock).ok().flatten(),
            computed: HashMap::new(),
            pending: Vec::new(),
            since_write: 0,
            writing: None,
            head: dag.len().saturating_sub(1),
            last: None,
            _kind: std::marker::PhantomData,
        }
    }

    /// Wait for the write in flight, then forget what it staged.
    async fn settle(&mut self) -> Result<()> {
        let Some((handle, _)) = &mut self.writing else {
            return Ok(());
        };
        // Taken only once it ended: dropped while it waits, `drop` needs it.
        let ended = handle.await;
        let (_, rows) = self.writing.take().expect("just awaited");
        K::unstage(&self.repo, &rows);
        forget_staged_values(&self.repo, K::NAME, &rows);
        if !matches!(ended, Ok(Ok(()))) {
            K::dropped(&self.repo, &rows);
        }
        match ended {
            Ok(r) => r,
            Err(e) if e.is_panic() => std::panic::resume_unwind(e.into_panic()),
            Err(e) => Err(Error::Other(format!("staged write failed: {e}"))),
        }
    }

    /// Hand the pending rows to a write, after the one in flight; with
    /// `wait`, also wait for it.
    async fn flush(&mut self, wait: bool) -> Result<()> {
        self.settle().await?;
        self.since_write = 0;
        if !self.pending.is_empty() {
            // The warmer's lease (ADR 0058): a holder that lost it stops
            // here, and the rows not written are dropped.
            if !self.repo.write_allowed().await {
                return Err(Error::Other(
                    "stopped deriving: the index lease was lost".into(),
                ));
            }
            let rows: Arc<[DerivedRow]> = std::mem::take(&mut self.pending).into();
            let meta = self.repo.meta().clone();
            let carried = rows.clone();
            let handle = tokio::spawn(leep_core::lane::inherit_index(async move {
                for batch in carried.chunks(STAGED_WRITE) {
                    meta.put_derived_many(batch).await?;
                }
                Ok(())
            }));
            self.writing = Some((handle, rows));
        }
        if wait {
            self.settle().await?;
        }
        Ok(())
    }

    /// Forget the rows not stored, after an error: the write in flight
    /// finishes first, so the windows it carries are not lost.
    async fn abandon(&mut self) {
        let _ = self.settle().await;
        self.forget_pending();
    }

    fn forget_pending(&mut self) {
        let rows = std::mem::take(&mut self.pending);
        K::unstage(&self.repo, &rows);
        forget_staged_values(&self.repo, K::NAME, &rows);
        K::dropped(&self.repo, &rows);
    }
}

/// A derivation dropped midway (a request that timed out) leaves nothing
/// staged behind: the write in flight is stopped (whatever part of it was
/// stored is whole changesets after their parents) and the rest forgotten,
/// so a later derivation finds them missing and derives them again.
impl<K: DerivedKind> Drop for DeriveWave<K> {
    fn drop(&mut self) {
        if let Some((handle, rows)) = self.writing.take() {
            handle.abort();
            K::unstage(&self.repo, &rows);
            forget_staged_values(&self.repo, K::NAME, &rows);
            K::dropped(&self.repo, &rows);
        }
        self.forget_pending();
    }
}

/// What one task of a [`DeriveWave`] derives. Dropped before
/// [`DeriveWave::finish`] takes it, in the task or after it, it forgets what
/// the task staged.
struct Derived<K: DerivedKind> {
    repo: Repo,
    id: ChangesetId,
    value: Option<Bytes>,
    rows: Vec<DerivedRow>,
    /// Given back after `drop`: a task's own copy goes when the task ends,
    /// which is before a result nobody waits for is dropped.
    _lock: Option<LockGuard>,
    _kind: std::marker::PhantomData<fn() -> K>,
}

impl<K: DerivedKind> Drop for Derived<K> {
    fn drop(&mut self) {
        if !K::STAGED {
            return;
        }
        let mut rows = std::mem::take(&mut self.rows);
        // The value's own row, which stages nodes as the others do.
        if let Some(value) = self.value.take() {
            rows.push(DerivedRow::new(K::NAME, self.id.0, value));
        }
        if !rows.is_empty() {
            K::unstage(&self.repo, &rows);
            K::dropped(&self.repo, &rows);
        }
    }
}

/// The error for a parent the range walk left outside as derived whose
/// row is not there when its child is derived. It may not be damage: the
/// row may sit in a segment this process's view has not loaded, and the
/// finding may clear on a later try. It keeps the word "missing", which
/// verify reads as a missing row; verify's recompute reaches this too.
fn outside_parent_missing(kind: &str, parent: ChangesetId, child: ChangesetId) -> Error {
    Error::row_not_loaded(
        kind,
        parent,
        child,
        format!(
            "the store nor the derived segments this process has loaded. Another process may \
             have moved it into a segment this one has not loaded yet (the view re-reads its \
             segments on a miss, at most once every {secs}s), or a read of its segment may have \
             failed and left that segment out of the view for {secs}s; a later try may then find \
             it. If it stays missing, `leep-server verify` names the row and `leep-server repair \
             rederive --kind {kind}` derives it again",
            secs = crate::derived_segments::view::REFRESH.as_secs()
        ),
    )
}

#[async_trait]
impl<K: DerivedKind> wavefront::Wave for DeriveWave<K> {
    type Out = Box<Derived<K>>;

    fn preparer(&self) -> wavefront::Preparer {
        Arc::new(|repo: Repo, window: wavefront::Window| {
            Box::pin(async move {
                let pairs: Vec<(ChangesetId, &Changeset)> =
                    window.iter().map(|(id, cs)| (*id, &**cs)).collect();
                K::prepare(&repo, &pairs).await;
            })
        })
    }

    fn start(
        &mut self,
        dag: &wavefront::Dag,
        i: usize,
        cs: Arc<Changeset>,
    ) -> Result<BoxFuture<'static, Result<Box<Derived<K>>>>> {
        let mut known: Vec<Option<Bytes>> = Vec::with_capacity(cs.parents.len());
        for &p in dag.parents(i) {
            if p == wavefront::OUTSIDE {
                known.push(None);
                continue;
            }
            let slot = self.computed.get_mut(&p).expect("parents finish first");
            known.push(Some(slot.0.clone()));
            slot.1 -= 1;
            if slot.1 == 0 {
                self.computed.remove(&p);
            }
        }
        let id = dag.id(i);
        let mut out = Box::new(Derived {
            repo: self.repo.clone(),
            id,
            value: None,
            rows: Vec::new(),
            _lock: self.lock.clone(),
            _kind: std::marker::PhantomData,
        });
        Ok(Box::pin(async move {
            let Derived { repo, rows, .. } = &mut *out;
            let meta = repo.meta();
            let mut pv = Vec::with_capacity(known.len());
            for (p, v) in cs.parents.iter().zip(known) {
                pv.push(match v {
                    Some(v) => v,
                    None => {
                        let v = meta
                            .get_derived(K::NAME, &p.0)
                            .await?
                            .ok_or_else(|| outside_parent_missing(K::NAME, *p, id))?;
                        K::check_input(repo, *p, &v).await?;
                        v
                    }
                });
            }
            let started = std::time::Instant::now();
            repo.derive_calls
                .fetch_add(1, std::sync::atomic::Ordering::Relaxed);
            let value = if K::STAGED {
                K::derive_staged(repo, id, &cs, &pv, rows).await?
            } else {
                let v = K::derive(repo, id, &cs, &pv).await?;
                meta.put_derived(K::NAME, &id.0, v.clone()).await?;
                v
            };
            out.value = Some(value);
            record_derivation(K::NAME, started);
            Ok(out)
        }))
    }

    async fn finish(
        &mut self,
        dag: &wavefront::Dag,
        i: usize,
        mut out: Box<Derived<K>>,
    ) -> Result<()> {
        let id = dag.id(i);
        let value = out.value.take().expect("set when the task ends");
        let mut rows = std::mem::take(&mut out.rows);
        if K::STAGED {
            self.repo
                .staged_values
                .lock()
                .unwrap()
                .insert((K::NAME, id.0), value.clone());
            self.pending.append(&mut rows);
            self.pending
                .push(DerivedRow::new(K::NAME, id.0, value.clone()));
            self.since_write += 1;
            if self.pending.len() >= STAGED_ROWS || self.since_write >= BATCH {
                self.flush(false).await?;
            }
        }
        let children = dag.children(i).len() as u32;
        if children > 0 {
            self.computed.insert(i as u32, (value.clone(), children));
        }
        if i == self.head {
            self.last = Some(value);
        }
        Ok(())
    }
}

/// Most rows one staged write carries.
const STAGED_WRITE: usize = 1024;

/// `ids`' values of `kind`, in one read if the store can, else one by one.
pub(crate) async fn get_derived_many(
    meta: &dyn MetaStore,
    kind: &str,
    ids: &[ChangesetId],
) -> Result<Vec<Option<Bytes>>> {
    let keys: Vec<Hash> = ids.iter().map(|id| id.0).collect();
    if let Ok(v) = meta.get_derived_many(kind, &keys).await {
        if v.len() == keys.len() {
            return Ok(v);
        }
    }
    let mut out = Vec::with_capacity(keys.len());
    for k in &keys {
        out.push(meta.get_derived(kind, k).await?);
    }
    Ok(out)
}

/// The changesets `ids`, in one read if the store can, else one by one;
/// `NotFound` if any is absent.
pub(crate) async fn get_changesets(repo: &Repo, ids: &[ChangesetId]) -> Result<Vec<Changeset>> {
    if let Ok(v) = repo.meta().get_changesets(ids).await {
        if v.len() == ids.len() {
            if let Some(found) = v.into_iter().collect::<Option<Vec<_>>>() {
                return Ok(found);
            }
        }
    }
    let mut out = Vec::with_capacity(ids.len());
    for &id in ids {
        out.push(repo.get_changeset(id).await?);
    }
    Ok(out)
}

/// A prefix of `ids` (at least one; `ids` must not be empty) holding
/// about `budget` bytes, as the store's
/// [`get_changesets_within`](leep_core::MetaStore::get_changesets_within)
/// answers it. If that read fails or misses one, the changesets are read
/// one by one within the same budget, so an error comes from the single
/// read as with [`get_changesets`].
pub(crate) async fn get_changesets_within(
    repo: &Repo,
    ids: &[ChangesetId],
    budget: usize,
) -> Result<Vec<Changeset>> {
    if let Ok(v) = repo.meta().get_changesets_within(ids, budget).await {
        if !v.is_empty() && v.len() <= ids.len() {
            if let Some(found) = v.into_iter().collect::<Option<Vec<_>>>() {
                return Ok(found);
            }
        }
    }
    let mut out = Vec::new();
    let mut held = 0usize;
    for &id in ids {
        let cs = repo.get_changeset(id).await?;
        held = held.saturating_add(leep_core::heap_size::changeset_held(&cs));
        out.push(cs);
        if held >= budget {
            break;
        }
    }
    Ok(out)
}

/// The parents of `ids`, as [`get_changesets`] reads them but without
/// holding each changeset's changes; `NotFound` if any is absent.
pub(crate) async fn get_parents(repo: &Repo, ids: &[ChangesetId]) -> Result<Vec<Vec<ChangesetId>>> {
    if let Ok(v) = repo.meta().get_parents(ids).await {
        if v.len() == ids.len() {
            if let Some(found) = v.into_iter().collect::<Option<Vec<_>>>() {
                return Ok(found);
            }
        }
    }
    let mut out = Vec::with_capacity(ids.len());
    for &id in ids {
        out.push(repo.get_changeset(id).await?.parents);
    }
    Ok(out)
}

/// Count one computed value of `kind` and its time. Also used where a value
/// is computed outside [`derive`], as changeset creation does for the rows it
/// writes with the changeset, so the metrics keep counting every derivation.
pub(crate) fn record_derivation(kind: &'static str, started: std::time::Instant) {
    metrics::counter!("leep_derive_total", "kind" => kind).increment(1);
    metrics::histogram!("leep_derive_duration_seconds", "kind" => kind)
        .record(started.elapsed().as_secs_f64());
}

pub(crate) fn decode_hash(b: &[u8]) -> Result<Hash> {
    let arr: [u8; 32] = b
        .try_into()
        .map_err(|_| Error::Encoding("bad hash value".into()))?;
    Ok(Hash(arr))
}

/// Changesets whose row of an ancestry kind did not decode and that a read
/// computed past, each warned about and counted once per process.
static DAMAGED: std::sync::LazyLock<std::sync::Mutex<HashSet<(&'static str, ChangesetId)>>> =
    std::sync::LazyLock::new(Default::default);

/// Note that the stored `kind` row of `id` did not decode and was computed
/// for the read instead (ADR 0003, amendment of 2026-12-25).
pub(crate) fn note_damaged_row(kind: &'static str, id: ChangesetId) {
    let mut seen = DAMAGED.lock().unwrap_or_else(|e| e.into_inner());
    if seen.len() < 100_000 && seen.insert((kind, id)) {
        metrics::counter!("leep_derived_damaged_rows_total", "kind" => kind).increment(1);
        tracing::warn!(
            changeset = %id,
            kind,
            "derived row does not decode; computed from the parents for this read; \
             `leep-server repair rederive --kind {kind}` rewrites it"
        );
    }
}

/// Whether a read went past the damaged `kind` row of `id`.
#[cfg(test)]
pub(crate) fn noted_damaged(kind: &str, id: ChangesetId) -> bool {
    DAMAGED
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .iter()
        .any(|(k, c)| *k == kind && *c == id)
}

pub(crate) fn decode_u64(b: &[u8]) -> Result<u64> {
    let arr: [u8; 8] = b
        .try_into()
        .map_err(|_| Error::Encoding("bad u64 value".into()))?;
    Ok(u64::from_be_bytes(arr))
}
