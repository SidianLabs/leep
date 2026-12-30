//! Pipelined land batches (ADR 0072): a batch replays onto the head the
//! batch ahead's commit will leave while that commit runs. The answers, ref
//! log and head are those of landing the batches' lands one after another;
//! a commit ahead that fails, loses its swap or runs out of lease drops the
//! replays staged behind it, which are done again from the ref, so nothing
//! is lost and nothing lands twice.

use std::collections::BTreeMap;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use async_trait::async_trait;
use bytes::Bytes;
use leep_core::api::LandResponse;
use leep_core::memory::{MemoryBlobStore, MemoryMetaStore};
use leep_core::{
    BlobStore, Changeset, ChangesetId, Error, Hash, LandId, LandRecord, MetaStore, RefLogEntry,
    RefStep, RefUpdateContext, Result,
};
use tokio::sync::watch;

use crate::land_batch_tests::{
    build, log_steps, make, outcome, plain_repo, spec, wait_for, Parent, Rng, Spec,
};
use crate::Repo;

/// A memory store whose ref reads and swaps can be held shut, whose
/// commits can take a while, and in front of whose next swap "another
/// server" can move the ref.
struct Hold {
    inner: MemoryMetaStore,
    reads: watch::Sender<bool>,
    swaps: watch::Sender<bool>,
    waiting_reads: AtomicUsize,
    waiting_swaps: AtomicUsize,
    /// Swaps counted out one at a time: each takes a permit, so a test
    /// lets exactly one batch commit.
    metered: std::sync::atomic::AtomicBool,
    permits: tokio::sync::Semaphore,
    /// How long each commit (changeset write, swap) takes.
    delay: Duration,
    intruder: Mutex<Option<(Option<ChangesetId>, ChangesetId)>>,
}

impl Hold {
    fn new(delay: Duration) -> Arc<Hold> {
        Arc::new(Hold {
            inner: MemoryMetaStore::new(),
            reads: watch::channel(true).0,
            swaps: watch::channel(true).0,
            waiting_reads: AtomicUsize::new(0),
            waiting_swaps: AtomicUsize::new(0),
            metered: std::sync::atomic::AtomicBool::new(false),
            permits: tokio::sync::Semaphore::new(0),
            delay,
            intruder: Mutex::new(None),
        })
    }

    async fn pass(open: &watch::Sender<bool>, waiting: &AtomicUsize) {
        let mut rx = open.subscribe();
        if *rx.borrow() {
            return;
        }
        waiting.fetch_add(1, Ordering::SeqCst);
        while !*rx.borrow_and_update() {
            rx.changed().await.unwrap();
        }
        waiting.fetch_sub(1, Ordering::SeqCst);
    }

    async fn slow(&self) {
        if !self.delay.is_zero() {
            tokio::time::sleep(self.delay).await;
        }
    }

    async fn before_swap(&self, name: &str) {
        Self::pass(&self.swaps, &self.waiting_swaps).await;
        if self.metered.load(Ordering::SeqCst) {
            self.waiting_swaps.fetch_add(1, Ordering::SeqCst);
            self.permits.acquire().await.unwrap().forget();
            self.waiting_swaps.fetch_sub(1, Ordering::SeqCst);
        }
        self.slow().await;
        let intruder = self.intruder.lock().unwrap().take();
        if let Some((from, to)) = intruder {
            let ctx = RefUpdateContext::new("cas").message("another server");
            assert!(self
                .inner
                .cas_ref_logged(name, from, Some(to), &ctx)
                .await
                .unwrap());
        }
    }
}

#[async_trait]
impl MetaStore for Hold {
    async fn put_changeset(&self, cs: &Changeset) -> Result<ChangesetId> {
        self.inner.put_changeset(cs).await
    }
    async fn put_changeset_with_derived(
        &self,
        cs: &Changeset,
        rows: &[leep_core::DerivedRow],
    ) -> Result<ChangesetId> {
        self.inner.put_changeset_with_derived(cs, rows).await
    }
    async fn put_changesets_with_derived(
        &self,
        changesets: &[Changeset],
        rows: &[leep_core::DerivedRow],
    ) -> Result<()> {
        self.slow().await;
        self.inner
            .put_changesets_with_derived(changesets, rows)
            .await
    }
    async fn get_changeset(&self, id: &ChangesetId) -> Result<Option<Changeset>> {
        self.inner.get_changeset(id).await
    }
    async fn get_changesets(&self, ids: &[ChangesetId]) -> Result<Vec<Option<Changeset>>> {
        self.inner.get_changesets(ids).await
    }
    async fn list_changesets(
        &self,
        after: Option<ChangesetId>,
        limit: usize,
    ) -> Result<Vec<ChangesetId>> {
        self.inner.list_changesets(after, limit).await
    }
    async fn get_ref(&self, name: &str) -> Result<Option<ChangesetId>> {
        Self::pass(&self.reads, &self.waiting_reads).await;
        self.inner.get_ref(name).await
    }
    async fn cas_ref_logged(
        &self,
        name: &str,
        expected: Option<ChangesetId>,
        new: Option<ChangesetId>,
        ctx: &RefUpdateContext,
    ) -> Result<bool> {
        self.before_swap(name).await;
        self.inner.cas_ref_logged(name, expected, new, ctx).await
    }
    async fn cas_ref_logged_chain(
        &self,
        name: &str,
        expected: Option<ChangesetId>,
        steps: &[RefStep],
    ) -> Result<usize> {
        self.before_swap(name).await;
        self.inner.cas_ref_logged_chain(name, expected, steps).await
    }
    async fn find_lands(&self, name: &str, ids: &[LandId]) -> Result<Vec<Option<LandRecord>>> {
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
    async fn get_derived_many(&self, kind: &str, keys: &[Hash]) -> Result<Vec<Option<Bytes>>> {
        self.inner.get_derived_many(kind, keys).await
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

/// Blob writes that can be held shut, and then fail.
struct HoldBlobs {
    inner: MemoryBlobStore,
    puts: watch::Sender<bool>,
    waiting_puts: AtomicUsize,
    failures: AtomicUsize,
}

impl HoldBlobs {
    fn new() -> Arc<HoldBlobs> {
        Arc::new(HoldBlobs {
            inner: MemoryBlobStore::new(),
            puts: watch::channel(true).0,
            waiting_puts: AtomicUsize::new(0),
            failures: AtomicUsize::new(0),
        })
    }

    async fn before_put(&self) -> Result<()> {
        Hold::pass(&self.puts, &self.waiting_puts).await;
        let failed = self
            .failures
            .fetch_update(Ordering::SeqCst, Ordering::SeqCst, |n| n.checked_sub(1))
            .is_ok();
        if failed {
            return Err(Error::Storage("injected".into()));
        }
        Ok(())
    }
}

#[async_trait]
impl BlobStore for HoldBlobs {
    async fn put_with_hash(&self, hash: Hash, data: Bytes) -> Result<()> {
        self.before_put().await?;
        self.inner.put_with_hash(hash, data).await
    }
    async fn put_many(&self, items: Vec<(Hash, Bytes)>) -> Result<Vec<Hash>> {
        self.before_put().await?;
        self.inner.put_many(items).await
    }
    async fn get(&self, hash: &Hash) -> Result<Option<Bytes>> {
        self.inner.get(hash).await
    }
    async fn list_page(
        &self,
        after: Option<Hash>,
        limit: usize,
    ) -> Result<Vec<leep_core::BlobMeta>> {
        self.inner.list_page(after, limit).await
    }
    async fn delete(&self, hash: &Hash) -> Result<()> {
        self.inner.delete(hash).await
    }
}

fn held_repo() -> (Repo, Arc<Hold>, Arc<HoldBlobs>) {
    let meta = Hold::new(Duration::ZERO);
    let blobs = HoldBlobs::new();
    let r = Repo::new(blobs.clone(), meta.clone());
    (r, meta, blobs)
}

type Pending = tokio::task::JoinHandle<Result<LandResponse>>;

fn land(r: &Repo, cs: ChangesetId) -> Pending {
    let r = r.clone();
    tokio::spawn(async move { r.land(cs, "main").await })
}

fn speculated(r: &Repo) -> Vec<(Vec<ChangesetId>, bool)> {
    r.land_queues.speculated.lock().unwrap().clone()
}

fn batches(r: &Repo) -> usize {
    r.land_queues.batches.lock().unwrap().len()
}

fn landed(resp: &LandResponse) -> ChangesetId {
    match resp {
        LandResponse::Landed { landed, .. } => *landed,
        other => panic!("{other:?}"),
    }
}

fn attempts(resp: &LandResponse) -> u32 {
    match resp {
        LandResponse::Landed { attempts, .. } => *attempts,
        other => panic!("{other:?}"),
    }
}

/// Three disjoint changesets on the base, and one more that "another
/// server" lands.
fn disjoint() -> Vec<Spec> {
    use Parent::*;
    vec![
        spec(&[Base], &[("a", Some("a\n"))], "a"),
        spec(&[Base], &[("b", Some("b\n"))], "b"),
        spec(&[Base], &[("c", Some("c\n"))], "c"),
        spec(&[Base], &[("x", Some("x\n"))], "x"),
    ]
}

/// Land `a` and hold its swap, then land `b`, which replays onto `a`'s
/// staged head while `a` waits. Returns once `b`'s replay is done.
async fn stage_behind(r: &Repo, meta: &Hold, a: ChangesetId, b: ChangesetId) -> (Pending, Pending) {
    wait_for(|| r.land_queues.idle("main")).await;
    meta.swaps.send_replace(false);
    let ta = land(r, a);
    wait_for(|| meta.waiting_swaps.load(Ordering::SeqCst) == 1).await;
    let tb = land(r, b);
    wait_for(|| batches(r) == 2).await;
    (ta, tb)
}

/// The batch behind is kept when the commit ahead applies: it commits on
/// the head that commit left, after it, without reading the ref.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_batch_staged_behind_a_commit_that_applies_is_kept() {
    let (r, meta, _) = held_repo();
    let (base, ids) = build(&r, &disjoint()).await;
    let (ta, tb) = stage_behind(&r, &meta, ids[0], ids[1]).await;
    assert!(speculated(&r).is_empty(), "b waits for a's commit");
    meta.swaps.send_replace(true);
    let a = ta.await.unwrap().unwrap();
    let b = tb.await.unwrap().unwrap();
    assert_eq!(speculated(&r), vec![(vec![ids[1]], true)]);
    assert_eq!(
        a,
        LandResponse::Landed {
            landed: ids[0],
            rebased: false,
            attempts: 1
        }
    );
    let b_copy = r.get_changeset(landed(&b)).await.unwrap();
    assert_eq!(
        b_copy.parents,
        vec![ids[0]],
        "b replayed onto a's staged head"
    );
    assert_eq!(attempts(&b), 1);
    let (want, want_log, want_head) = sequential(&disjoint(), &[(0, None), (1, None)], false).await;
    assert_eq!(vec![outcome(&Ok(a)), outcome(&Ok(b))], want);
    let log = r.meta().ref_log(Some("main"), None, 100).await.unwrap();
    assert_eq!(log_steps(&log), want_log);
    assert_eq!(r.meta().get_ref("main").await.unwrap(), want_head);
    crate::land_batch_tests::assert_stored_pub(&r, want_head.unwrap()).await;
    let _ = base;
}

/// The commit ahead loses its swap to another server: the batch behind is
/// dropped, waits for the batch ahead to land on the new head, and is done
/// again from there. Each lands once.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_lost_swap_ahead_drops_the_batch_staged_behind() {
    let (r, meta, _) = held_repo();
    let (base, ids) = build(&r, &disjoint()).await;
    let (ta, tb) = stage_behind(&r, &meta, ids[0], ids[1]).await;
    *meta.intruder.lock().unwrap() = Some((Some(base), ids[3]));
    meta.swaps.send_replace(true);
    let a = ta.await.unwrap().unwrap();
    let b = tb.await.unwrap().unwrap();
    assert_eq!(speculated(&r), vec![(vec![ids[1]], false)]);
    assert_eq!(attempts(&a), 2, "a redone on x");
    assert_eq!(attempts(&b), 1, "the dropped attempt does not count");
    let b_copy = r.get_changeset(landed(&b)).await.unwrap();
    assert_eq!(
        b_copy.parents,
        vec![landed(&a)],
        "b redone on a's real head"
    );
    // As if x landed first, then a, then b.
    let oracle = plain_repo();
    let (obase, oids) = build(&oracle, &disjoint()).await;
    oracle
        .meta()
        .cas_ref_logged(
            "main",
            Some(obase),
            Some(oids[3]),
            &RefUpdateContext::new("cas").message("another server"),
        )
        .await
        .unwrap();
    let oa = oracle.land(oids[0], "main").await.unwrap();
    let ob = oracle.land(oids[1], "main").await.unwrap();
    assert_eq!(landed(&a), landed(&oa));
    assert_eq!(landed(&b), landed(&ob));
    let log = r.meta().ref_log(Some("main"), None, 100).await.unwrap();
    let want = oracle
        .meta()
        .ref_log(Some("main"), None, 100)
        .await
        .unwrap();
    assert_eq!(log_steps(&log), log_steps(&want));
    crate::land_batch_tests::assert_stored_pub(&r, landed(&b)).await;
}

/// The commit ahead cannot store its objects: the batch behind is dropped
/// before it stores or answers anything, and both land once storing works.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_failed_flush_ahead_drops_the_batch_staged_behind() {
    use Parent::*;
    // Replays (not fast-forwards), so the commit ahead has objects to store.
    let script = vec![
        spec(&[Base], &[("o", Some("o\n"))], "o"),
        spec(&[Base], &[("a", Some("a\n"))], "a"),
        spec(&[Base], &[("b", Some("b\n"))], "b"),
    ];
    let (r, meta, blobs) = held_repo();
    let (_, ids) = build(&r, &script).await;
    r.land(ids[0], "main").await.unwrap();
    // o's answer comes before its batch task ends: a land arriving in that
    // window would replay behind o's finished commit and be recorded as
    // speculated, which this test does not expect.
    wait_for(|| r.land_queues.idle("main")).await;
    blobs.puts.send_replace(false);
    let ta = land(&r, ids[1]);
    wait_for(|| blobs.waiting_puts.load(Ordering::SeqCst) == 1).await;
    let tb = land(&r, ids[2]);
    wait_for(|| batches(&r) == 3).await;
    blobs.failures.store(1, Ordering::SeqCst);
    blobs.puts.send_replace(true);
    let a = ta.await.unwrap().unwrap();
    let b = tb.await.unwrap().unwrap();
    assert_eq!(speculated(&r), vec![(vec![ids[2]], false)]);
    assert_eq!(attempts(&a), 2);
    assert_eq!(attempts(&b), 1);
    let (want, want_log, want_head) =
        sequential(&script, &[(0, None), (1, None), (2, None)], false).await;
    assert_eq!(landed(&b), want_head.unwrap());
    assert_eq!(outcome(&Ok(b.clone())), want[2]);
    let log = r.meta().ref_log(Some("main"), None, 100).await.unwrap();
    assert_eq!(log_steps(&log), want_log);
    crate::land_batch_tests::assert_stored_pub(&r, landed(&b)).await;
    let _ = meta;
}

/// Answers that need no move (already landed, a conflict, a refusal) rest
/// on the head the batch ahead leaves, so a batch staged behind it holds
/// them until that commit applies.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn answers_staged_behind_wait_for_the_commit_ahead() {
    use Parent::*;
    let script = vec![
        spec(&[Base], &[("a", Some("a\n"))], "a"),
        spec(&[Base], &[("a", Some("other\n"))], "conflicts with a"),
        spec(&[Base], &[("x", Some("x\n"))], "x"),
    ];
    for lose in [false, true] {
        let (r, meta, _) = held_repo();
        let (base, ids) = build(&r, &script).await;
        let (ta, tb) = stage_behind(&r, &meta, ids[0], ids[1]).await;
        tokio::time::sleep(Duration::from_millis(20)).await;
        assert!(
            !tb.is_finished(),
            "the conflict is not answered before a's commit"
        );
        if lose {
            *meta.intruder.lock().unwrap() = Some((Some(base), ids[2]));
        }
        meta.swaps.send_replace(true);
        let a = ta.await.unwrap().unwrap();
        let b = tb.await.unwrap().unwrap();
        assert_eq!(speculated(&r), vec![(vec![ids[1]], !lose)]);
        let LandResponse::Conflicts { onto, .. } = b else {
            panic!("{b:?}");
        };
        assert_eq!(onto, landed(&a), "the conflict is against a's real head");
    }
}

/// The landed-copy scan and land ids see the batch ahead's moves before
/// they are stored: a resend of a land from the batch ahead, keyed or not,
/// is answered with its copy instead of landing twice.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_resend_staged_behind_its_original_lands_once() {
    use Parent::*;
    let script = vec![
        spec(&[Base], &[("o", Some("o\n"))], "o"),
        spec(&[Base], &[("a", Some("a\n"))], "a"),
    ];
    for keyed in [false, true] {
        let (r, meta, _) = held_repo();
        let (_, ids) = build(&r, &script).await;
        r.land(ids[0], "main").await.unwrap();
        let id = keyed.then(|| LandId::from_bytes(&[7; 16]).unwrap());
        let send = || {
            let (r, id) = (r.clone(), id.clone());
            let cs = ids[1];
            tokio::spawn(async move { r.land_keyed(cs, "main", None, true, id).await })
        };
        wait_for(|| r.land_queues.idle("main")).await;
        meta.swaps.send_replace(false);
        let first = send();
        wait_for(|| meta.waiting_swaps.load(Ordering::SeqCst) == 1).await;
        let again = send();
        wait_for(|| batches(&r) == 3).await;
        meta.swaps.send_replace(true);
        let first = first.await.unwrap().unwrap();
        let again = again.await.unwrap().unwrap();
        assert_eq!(speculated(&r), vec![(vec![ids[1]], true)], "keyed {keyed}");
        assert_eq!(landed(&first), landed(&again), "keyed {keyed}");
        let log = r.meta().ref_log(Some("main"), None, 100).await.unwrap();
        assert_eq!(log.len(), 3, "keyed {keyed}: base, o and a once");
    }
}

/// With `--land-pipeline off` a batch never replays behind a commit.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn pipelining_off_waits_for_each_commit() {
    let (r, meta, _) = held_repo();
    let r = r.with_land_pipeline(false);
    let (_, ids) = build(&r, &disjoint()).await;
    wait_for(|| r.land_queues.idle("main")).await;
    meta.swaps.send_replace(false);
    let ta = land(&r, ids[0]);
    wait_for(|| meta.waiting_swaps.load(Ordering::SeqCst) == 1).await;
    let tb = land(&r, ids[1]);
    wait_for(|| r.land_queues.pending("main") == 1).await;
    tokio::time::sleep(Duration::from_millis(20)).await;
    assert_eq!(batches(&r), 1, "b is not taken while a commits");
    meta.swaps.send_replace(true);
    ta.await.unwrap().unwrap();
    tb.await.unwrap().unwrap();
    assert!(speculated(&r).is_empty());
}

/// A batch whose replays take longer than the limit closes early: the
/// lands it did not reach go back to the front of the queue, in order,
/// for the next batch, and every answer is as before.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn slow_replays_close_a_batch_early() {
    for limit in [Some(Duration::from_micros(1)), None] {
        let (r, meta, _) = held_repo();
        let r = r.with_land_batch_replay_limit(limit);
        let (base, ids) = build(&r, &disjoint()).await;
        wait_for(|| r.land_queues.idle("main")).await;
        let (left_before, _) = r.land_queues.lands_left("main");
        meta.reads.send_replace(false);
        let blocker = land(&r, base);
        wait_for(|| meta.waiting_reads.load(Ordering::SeqCst) == 1).await;
        let mut tasks = Vec::new();
        for (i, &cs) in ids[..3].iter().enumerate() {
            tasks.push(land(&r, cs));
            wait_for(|| r.land_queues.pending("main") == i + 1).await;
        }
        meta.reads.send_replace(true);
        blocker.await.unwrap().unwrap();
        let mut got = Vec::new();
        for t in tasks {
            got.push(outcome(&t.await.unwrap()));
        }
        let taken = r.land_queues.batches.lock().unwrap().clone();
        let want_batches: Vec<Vec<ChangesetId>> = match limit {
            Some(_) => vec![vec![base], vec![ids[0]], vec![ids[1]], vec![ids[2]]],
            None => vec![vec![base], ids[..3].to_vec()],
        };
        assert_eq!(taken, want_batches, "limit {limit:?}");
        // A land handed back and taken again counts once in the ref's rate,
        // which refused lands' turns are spread by (ADR 0156).
        wait_for(|| r.land_queues.idle("main")).await;
        let (left, per_batch) = r.land_queues.lands_left("main");
        assert_eq!(left - left_before, 4, "limit {limit:?}");
        assert!(per_batch.is_some_and(|n| n >= 1.0), "{per_batch:?}");
        let (want, want_log, want_head) =
            sequential(&disjoint(), &[(0, None), (1, None), (2, None)], false).await;
        assert_eq!(got, want, "limit {limit:?}");
        let log = r.meta().ref_log(Some("main"), None, 100).await.unwrap();
        assert_eq!(log_steps(&log), want_log, "limit {limit:?}");
        assert_eq!(r.meta().get_ref("main").await.unwrap(), want_head);
    }
}

/// A herd at a fresh server is admitted whole: before any batch ended the
/// seconds bound has no batch time to count in and refuses nothing. Once a
/// batch time is known the bound holds.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_herd_at_a_fresh_queue_is_not_refused_for_lack_of_a_batch_time() {
    let (r, meta, _) = held_repo();
    let r = r
        .with_land_queue_seconds(Some(Duration::from_secs(5)))
        .with_land_max_batch(2);
    let mut script = Vec::new();
    for i in 0..40 {
        script.push(spec(
            &[Parent::Base],
            &[(format!("f/{i}").as_str(), Some("x\n"))],
            &format!("{i}"),
        ));
    }
    let (base, ids) = build(&r, &script).await;
    wait_for(|| r.land_queues.idle("main")).await;
    meta.reads.send_replace(false);
    let blocker = land(&r, base);
    wait_for(|| meta.waiting_reads.load(Ordering::SeqCst) == 1).await;
    // 20 batches of 2 behind a batch with no time yet: far more than 5 s
    // at the 1 s a batch counted as before.
    let mut tasks = Vec::new();
    for (i, &cs) in ids[..30].iter().enumerate() {
        tasks.push(land(&r, cs));
        wait_for(|| r.land_queues.pending("main") == i + 1).await;
    }
    meta.reads.send_replace(true);
    blocker.await.unwrap().unwrap();
    for t in tasks {
        assert!(matches!(t.await.unwrap(), Ok(LandResponse::Landed { .. })));
    }
    // A slow batch time now: 5 s holds two batches of 2, the one in flight
    // included.
    r.land_queues.set_batch_secs("main", 2.5);
    wait_for(|| r.land_queues.idle("main")).await;
    meta.reads.send_replace(false);
    let blocker = land(&r, base);
    wait_for(|| meta.waiting_reads.load(Ordering::SeqCst) == 1).await;
    let first = land(&r, ids[30]);
    let second = land(&r, ids[31]);
    wait_for(|| r.land_queues.pending("main") == 2).await;
    let refused = r.land(ids[32], "main").await;
    assert!(matches!(refused, Err(Error::Refused { .. })), "{refused:?}");
    meta.reads.send_replace(true);
    blocker.await.unwrap().unwrap();
    first.await.unwrap().unwrap();
    second.await.unwrap().unwrap();
}

/// The answers, ref log and head of landing `order` (script index, land
/// id) one at a time on a fresh repository built from the same script.
async fn sequential(
    script: &[Spec],
    order: &[(usize, Option<LandId>)],
    lazy: bool,
) -> (Vec<String>, Vec<String>, Option<ChangesetId>) {
    let r = plain_repo().with_lazy_create_trees(lazy);
    let (_, ids) = build(&r, script).await;
    let mut answers = Vec::new();
    for (i, id) in order {
        answers.push(outcome(
            &r.land_keyed(ids[*i], "main", None, true, id.clone()).await,
        ));
    }
    let log = log_steps(&r.meta().ref_log(Some("main"), None, 10_000).await.unwrap());
    (answers, log, r.meta().get_ref("main").await.unwrap())
}

/// Agents land random stacks at random times, onto a store whose commits
/// take a few milliseconds, so batches pipeline: with overlapping files
/// (conflicts and slow-path merges), disjoint ones (the fast path), land
/// ids, resends and creates with and without their trees. Landing the
/// batches' lands one at a time, in the order they were replayed, must give
/// the same answers, ref log and head.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn pipelined_lands_match_landing_in_turn() {
    let (mut kept, mut conflicts, mut fast) = (0, 0, 0);
    for seed in 1..=24u64 {
        let mut rng = Rng(seed.wrapping_mul(0x9E37_79B9_7F4A_7C15) | 1);
        let lazy = seed % 2 == 0;
        let fast_path = seed % 3 != 0;
        let agents = 8 + rng.below(24);
        let mut script = Vec::new();
        let mut tips = Vec::new();
        for a in 0..agents {
            let depth = 1 + rng.below(3);
            let mut parent = Parent::Base;
            for d in 0..depth {
                let path = if rng.below(5) == 0 {
                    format!("shared/{}", rng.below(3))
                } else {
                    format!("own/{a}/{d}")
                };
                script.push(spec(
                    &[parent],
                    &[(path.as_str(), Some(&format!("{seed} {a} {d}\n")))],
                    &format!("agent {a} step {d}"),
                ));
                parent = Parent::Script(script.len() - 1);
            }
            tips.push(script.len() - 1);
        }
        // Each agent lands its tip; some name the land, some send it twice.
        let mut lands: Vec<(usize, Option<LandId>)> = Vec::new();
        for (a, &tip) in tips.iter().enumerate() {
            let id = (rng.below(2) == 0).then(|| LandId::from_bytes(&[a as u8 + 1; 16]).unwrap());
            lands.push((tip, id.clone()));
            if rng.below(6) == 0 {
                lands.push((tip, id));
            }
        }
        let meta = Hold::new(Duration::from_millis(2));
        let r = Repo::new(Arc::new(MemoryBlobStore::new()), meta)
            .with_lazy_create_trees(lazy)
            .with_land_fast_path(fast_path);
        let (_, ids) = build(&r, &script).await;
        let tasks: Vec<_> = lands
            .iter()
            .map(|(i, id)| {
                let (r, cs, id) = (r.clone(), ids[*i], id.clone());
                let wait = rng.below(40) as u64;
                tokio::spawn(async move {
                    tokio::time::sleep(Duration::from_millis(wait)).await;
                    let answer = r.land_keyed(cs, "main", None, true, id.clone()).await;
                    ((cs, id), outcome(&answer))
                })
            })
            .collect();
        let mut got: BTreeMap<(ChangesetId, Option<LandId>), Vec<String>> = BTreeMap::new();
        for t in tasks {
            let (k, answer) = t.await.unwrap();
            got.entry(k).or_default().push(answer);
        }
        let s = speculated(&r);
        assert!(
            s.iter().all(|(_, k)| *k),
            "seed {seed}: no other writer, nothing dropped"
        );
        kept += s.len();
        if fast_path {
            fast += r
                .land_queues
                .lookups
                .lock()
                .unwrap()
                .iter()
                .filter(|(_, l)| *l == crate::land_fast::Lookup::Hit)
                .count();
        }
        // The batches name changesets; a changeset sent twice (with the
        // same id or none) gets the same answer either time, so the order
        // of the sends of one changeset does not matter.
        let order: Vec<ChangesetId> = r
            .land_queues
            .batches
            .lock()
            .unwrap()
            .iter()
            .flatten()
            .copied()
            .collect();
        assert_eq!(
            order.len(),
            lands.len(),
            "seed {seed}: every land replayed once"
        );
        let index = |cs: ChangesetId| ids.iter().position(|&i| i == cs).unwrap();
        let mut sends: BTreeMap<ChangesetId, Vec<Option<LandId>>> = BTreeMap::new();
        for (i, id) in &lands {
            sends.entry(ids[*i]).or_default().push(id.clone());
        }
        let seq_order: Vec<(usize, Option<LandId>)> = order
            .iter()
            .map(|&cs| (index(cs), sends.get_mut(&cs).unwrap().remove(0)))
            .collect();
        let (want, want_log, want_head) = sequential(&script, &seq_order, lazy).await;
        let mut want_by: BTreeMap<(ChangesetId, Option<LandId>), Vec<String>> = BTreeMap::new();
        for ((i, id), answer) in seq_order.iter().zip(&want) {
            want_by
                .entry((ids[*i], id.clone()))
                .or_default()
                .push(answer.clone());
        }
        for v in got.values_mut().chain(want_by.values_mut()) {
            v.sort();
        }
        assert_eq!(got, want_by, "seed {seed}");
        conflicts += want.iter().filter(|a| a.starts_with("Conflicts")).count();
        let log = r.meta().ref_log(Some("main"), None, 10_000).await.unwrap();
        assert_eq!(log_steps(&log), want_log, "seed {seed}");
        let head = r.meta().get_ref("main").await.unwrap();
        assert_eq!(head, want_head, "seed {seed}");
        // A lazy create's stack below its tip keeps its trees unstored.
        if !lazy {
            crate::land_batch_tests::assert_stored_pub(&r, head.unwrap()).await;
        }
    }
    assert!(kept > 20, "batches were pipelined ({kept} kept)");
    assert!(conflicts > 5, "some lands conflicted ({conflicts})");
    assert!(fast > 20, "the fast path was taken ({fast})");
}

/// A land of `make` on a repo, for tests that need a changeset made after
/// the build.
#[allow(dead_code)]
async fn extra(r: &Repo, parent: ChangesetId, path: &str) -> ChangesetId {
    make(r, &[parent], &[(path.into(), Some("x\n".into()))], path).await
}

/// The batch order of ADR 0157: o lands; then, while a's batch waits for
/// its ref read, s (based before o, on o's path: it needs a merge) and f
/// (based on o, elsewhere: it needs none) queue in that order. The next
/// batch replays f first, and every answer, the ref log and the head are
/// those of landing a, f and s one after another.
fn ordered() -> Vec<Spec> {
    use Parent::*;
    vec![
        spec(&[Base], &[("o", Some("o\n"))], "o"),
        spec(&[Script(0)], &[("a", Some("a\n"))], "a"),
        spec(&[Base], &[("o", Some("stale\n"))], "s"),
        spec(&[Script(0)], &[("f", Some("f\n"))], "f"),
        spec(&[Script(0)], &[("x", Some("x\n"))], "x"),
    ]
}

/// Land o, then hold the ref's reads and queue a, s and f behind them: a's
/// batch waits for its read, and the leader for that batch, so s and f are
/// both waiting when the next batch is taken.
async fn queue_behind_a(r: &Repo, meta: &Hold, ids: &[ChangesetId]) -> [Pending; 3] {
    r.land(ids[0], "main").await.unwrap();
    wait_for(|| r.land_queues.idle("main")).await;
    meta.reads.send_replace(false);
    let ta = land(r, ids[1]);
    wait_for(|| meta.waiting_reads.load(Ordering::SeqCst) == 1).await;
    let ts = land(r, ids[2]);
    wait_for(|| r.land_queues.pending("main") == 1).await;
    let tf = land(r, ids[3]);
    wait_for(|| r.land_queues.pending("main") == 2).await;
    [ta, ts, tf]
}

fn last_batch(r: &Repo) -> Vec<ChangesetId> {
    r.land_queues
        .batches
        .lock()
        .unwrap()
        .last()
        .unwrap()
        .clone()
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_batch_takes_lands_needing_no_merge_first() {
    let (r, meta, _) = held_repo();
    crate::land_batch_tests::whole_batches(&r);
    let (_, ids) = build(&r, &ordered()).await;
    r.land_queues.contend("main");
    let [ta, ts, tf] = queue_behind_a(&r, &meta, &ids).await;
    meta.reads.send_replace(true);
    let a = ta.await.unwrap();
    let s = ts.await.unwrap();
    let f = tf.await.unwrap();
    assert_eq!(last_batch(&r), vec![ids[3], ids[2]], "f replays before s");
    let (want, want_log, want_head) = sequential(
        &ordered(),
        &[(0, None), (1, None), (3, None), (2, None)],
        false,
    )
    .await;
    assert_eq!(vec![outcome(&a), outcome(&f), outcome(&s)], want[1..]);
    assert!(matches!(s, Ok(LandResponse::Conflicts { .. })), "{s:?}");
    let log = r.meta().ref_log(Some("main"), None, 100).await.unwrap();
    assert_eq!(log_steps(&log), want_log);
    assert_eq!(r.meta().get_ref("main").await.unwrap(), want_head);
    crate::land_batch_tests::assert_stored_pub(&r, want_head.unwrap()).await;
}

/// The reordered batch replays behind a's commit, which loses its swap to
/// another server's x: its speculation is dropped and done again from the
/// ref, in the same order, and each land lands once.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_reordered_batch_whose_speculation_fails_is_redone() {
    let (r, meta, _) = held_repo();
    crate::land_batch_tests::whole_batches(&r);
    let (_, ids) = build(&r, &ordered()).await;
    r.land_queues.contend("main");
    let [ta, ts, tf] = queue_behind_a(&r, &meta, &ids).await;
    meta.swaps.send_replace(false);
    meta.reads.send_replace(true);
    wait_for(|| meta.waiting_swaps.load(Ordering::SeqCst) == 1).await;
    // A batch is recorded land by land as it replays.
    wait_for(|| {
        let b = r.land_queues.batches.lock().unwrap();
        b.len() == 3 && b[2].len() == 2
    })
    .await;
    assert_eq!(last_batch(&r), vec![ids[3], ids[2]], "f replays before s");
    *meta.intruder.lock().unwrap() = Some((Some(ids[0]), ids[4]));
    meta.swaps.send_replace(true);
    let a = ta.await.unwrap();
    let s = ts.await.unwrap();
    let f = tf.await.unwrap();
    assert_eq!(speculated(&r), vec![(vec![ids[3], ids[2]], false)]);
    // As if x landed after o, then a, f and s in turn.
    let oracle = plain_repo();
    let (_, oids) = build(&oracle, &ordered()).await;
    oracle.land(oids[0], "main").await.unwrap();
    oracle
        .meta()
        .cas_ref_logged(
            "main",
            Some(oids[0]),
            Some(oids[4]),
            &RefUpdateContext::new("cas").message("another server"),
        )
        .await
        .unwrap();
    let oa = oracle.land(oids[1], "main").await.unwrap();
    let (a, f, s) = (a.unwrap(), f, s);
    assert_eq!(landed(&a), landed(&oa));
    assert_eq!(attempts(&a), 2, "a redone on x");
    let mut want = Vec::new();
    for i in [3, 2] {
        want.push(outcome(&oracle.land(oids[i], "main").await));
    }
    assert_eq!(vec![outcome(&f), outcome(&s)], want, "f and s as in turn");
    let log = r.meta().ref_log(Some("main"), None, 100).await.unwrap();
    let want_log = oracle
        .meta()
        .ref_log(Some("main"), None, 100)
        .await
        .unwrap();
    assert_eq!(log_steps(&log), log_steps(&want_log));
    let head = r.meta().get_ref("main").await.unwrap().unwrap();
    crate::land_batch_tests::assert_stored_pub(&r, head).await;
}

/// A restart forgets the write map: a new server on the same stores takes
/// lands in arrival order until its own batches have shown it the ref's
/// writes, and its answers are those of landing in the order it replayed.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn after_a_restart_the_order_starts_from_what_the_new_server_saw() {
    let (r, meta, blobs) = held_repo();
    let (_, ids) = build(&r, &ordered()).await;
    r.land(ids[0], "main").await.unwrap();
    wait_for(|| r.land_queues.idle("main")).await;
    drop(r);
    let r = Repo::new(blobs.clone(), meta.clone());
    r.land_queues.contend("main");
    let hint = crate::land_order::Hint::of(&r.get_changeset(ids[3]).await.unwrap()).unwrap();
    assert!(
        !r.land_queues.judged_clear("main", &hint),
        "a cold map judges nothing"
    );
    let [ta, ts, tf] = queue_behind_a(&r, &meta, &ids).await;
    meta.reads.send_replace(true);
    let a = ta.await.unwrap();
    let s = ts.await.unwrap();
    let f = tf.await.unwrap();
    // a's replay showed the new server o and a: f goes first.
    assert_eq!(last_batch(&r), vec![ids[3], ids[2]]);
    let (want, want_log, _) = sequential(
        &ordered(),
        &[(0, None), (1, None), (3, None), (2, None)],
        false,
    )
    .await;
    assert_eq!(vec![outcome(&a), outcome(&f), outcome(&s)], want[1..]);
    let log = r.meta().ref_log(Some("main"), None, 100).await.unwrap();
    assert_eq!(log_steps(&log), want_log);
}

/// Losses (ADR 0157): l loses to o; then, behind a's batch, a newcomer n
/// and l's redo r queue, both needing no merge, n first. The batch replays
/// r first, since its change lost before, and n then conflicts. After a
/// restart the new server knows no loss, and takes them in arrival order.
fn losses() -> Vec<Spec> {
    use Parent::*;
    vec![
        spec(&[Base], &[("hot", Some("o\n"))], "o"),
        spec(&[Script(0)], &[("a", Some("a\n"))], "a"),
        spec(
            &[Base],
            &[("hot", Some("l\n")), ("own/1", Some("1\n"))],
            "l",
        ),
        spec(
            &[Script(0)],
            &[("hot", Some("n\n")), ("own/2", Some("2\n"))],
            "n",
        ),
        spec(
            &[Script(0)],
            &[("hot", Some("l\n")), ("own/1", Some("1\n"))],
            "r",
        ),
    ]
}

/// Land o and l (which loses), then queue a, n and r: a's batch waits for
/// its ref read, so n and r both wait for the next batch. Returns the
/// server that queued them: a new one on the same stores after a restart.
async fn queue_after_a_loss(
    r: &Repo,
    meta: &Hold,
    ids: &[ChangesetId],
    restart: bool,
) -> (Repo, [Pending; 3]) {
    r.land(ids[0], "main").await.unwrap();
    let l = r.land(ids[2], "main").await.unwrap();
    assert!(matches!(l, LandResponse::Conflicts { .. }), "{l:?}");
    wait_for(|| r.land_queues.idle("main")).await;
    let r = if restart {
        let r = Repo::new(r.blobs().clone(), r.meta().clone());
        // Reordering, as after a conflict, but knowing no loss.
        r.land_queues.contend("main");
        r
    } else {
        r.clone()
    };
    meta.reads.send_replace(false);
    let ta = land(&r, ids[1]);
    wait_for(|| meta.waiting_reads.load(Ordering::SeqCst) == 1).await;
    let tn = land(&r, ids[3]);
    wait_for(|| r.land_queues.pending("main") == 1).await;
    let tr = land(&r, ids[4]);
    wait_for(|| r.land_queues.pending("main") == 2).await;
    meta.reads.send_replace(true);
    (r, [ta, tn, tr])
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_change_that_lost_goes_before_a_newcomer() {
    for restart in [false, true] {
        let (r, meta, _) = held_repo();
        let (_, ids) = build(&r, &losses()).await;
        let (ran, [ta, tn, tr]) = queue_after_a_loss(&r, &meta, &ids, restart).await;
        ta.await.unwrap().unwrap();
        let n = tn.await.unwrap();
        let redo = tr.await.unwrap();
        let (first, second) = if restart { (3, 4) } else { (4, 3) };
        assert_eq!(
            last_batch(&ran),
            vec![ids[first], ids[second]],
            "restart {restart}"
        );
        let (want, want_log, _) = sequential(
            &losses(),
            &[
                (0, None),
                (2, None),
                (1, None),
                (first, None),
                (second, None),
            ],
            false,
        )
        .await;
        let got = if restart {
            vec![outcome(&n), outcome(&redo)]
        } else {
            vec![outcome(&redo), outcome(&n)]
        };
        assert_eq!(got, want[3..], "restart {restart}");
        let log = r.meta().ref_log(Some("main"), None, 100).await.unwrap();
        assert_eq!(log_steps(&log), want_log, "restart {restart}");
    }
}

/// Batches that close early (ADR 0157, item 4): with a replay limit that
/// one land fills, every batch replays one land and hands the rest back
/// (or, made with one land a batch, takes one and leaves the rest).
/// `waiting` queues behind a's batch; before each batch a new land needing
/// no merge arrives, and the swaps are counted out one batch at a time.
/// Returns the batch (1 for the first after a's) that replayed `waiting`,
/// or `None` if six batches went by without it.
async fn closing_early(
    r: &Repo,
    meta: &Hold,
    o: ChangesetId,
    a: ChangesetId,
    waiting: ChangesetId,
    lost: bool,
) -> Option<usize> {
    use std::sync::atomic::Ordering::Relaxed;
    r.land(o, "main").await.unwrap();
    wait_for(|| r.land_queues.idle("main")).await;
    r.land_queues.no_pipeline.store(true, Relaxed);
    // A repository made with one land a batch leaves its batches whole.
    if r.land_queues.batch_cap("main") > 1 {
        r.land_queues.replay_limit_us.store(1, Relaxed);
    }
    r.land_queues.contend("main");
    meta.metered.store(true, Ordering::SeqCst);
    let mut tasks = vec![land(r, a)];
    wait_for(|| meta.waiting_swaps.load(Ordering::SeqCst) == 1).await;
    tasks.push(land(r, waiting));
    wait_for(|| r.land_queues.pending("main") == 1).await;
    let mut found = None;
    for k in 1..=6 {
        let path = format!("c/{k}");
        let c = make(r, &[o], &[(path.clone(), Some("c\n".into()))], &path).await;
        if lost {
            let hint = crate::land_order::Hint::of(&r.get_changeset(c).await.unwrap()).unwrap();
            r.land_queues.lose("main", &hint);
        }
        tasks.push(land(r, c));
        wait_for(|| r.land_queues.pending("main") == 2).await;
        let before = batches(r);
        meta.permits.add_permits(1);
        // A batch that replays only a conflicting land swaps nothing, and
        // the next one starts at once.
        wait_for(|| batches(r) > before && meta.waiting_swaps.load(Ordering::SeqCst) == 1).await;
        let replayed = r.land_queues.batches.lock().unwrap()[before].clone();
        if replayed.contains(&waiting) {
            found = Some(k);
            break;
        }
    }
    meta.metered.store(false, Ordering::SeqCst);
    meta.permits.add_permits(1_000);
    for t in tasks {
        t.await.unwrap().unwrap();
    }
    found
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_land_needing_a_merge_handed_back_again_and_again_waits_at_most_the_bound() {
    let (r, meta, _) = held_repo();
    let (_, ids) = build(&r, &ordered()).await;
    // s needs a merge; every new land needs none.
    let k = closing_early(&r, &meta, ids[0], ids[1], ids[2], false).await;
    assert_eq!(k, Some(crate::land_order::PASS_BOUND as usize + 1));
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_land_that_never_lost_handed_back_again_and_again_waits_at_most_the_bound() {
    let (r, meta, _) = held_repo();
    let (_, ids) = build(&r, &ordered()).await;
    // f needs no merge and never lost; every new land is a change that did.
    let k = closing_early(&r, &meta, ids[0], ids[1], ids[3], true).await;
    assert_eq!(k, Some(crate::land_order::PASS_BOUND as usize + 1));
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn with_one_land_a_batch_a_land_needing_a_merge_waits_at_most_the_bound() {
    let (r, meta, _) = held_repo();
    let r = r.with_land_max_batch(1);
    let (_, ids) = build(&r, &ordered()).await;
    let k = closing_early(&r, &meta, ids[0], ids[1], ids[2], false).await;
    assert_eq!(k, Some(crate::land_order::PASS_BOUND as usize + 1));
}

/// A stack, b2 on b1, and c elsewhere, all on o, queued behind a.
fn stacked() -> Vec<Spec> {
    use Parent::*;
    vec![
        spec(&[Base], &[("o", Some("o\n"))], "o"),
        spec(&[Script(0)], &[("a", Some("a\n"))], "a"),
        spec(&[Script(0)], &[("b", Some("1\n"))], "b1"),
        spec(&[Script(2)], &[("b", Some("2\n"))], "b2"),
        spec(&[Script(0)], &[("c", Some("c\n"))], "c"),
    ]
}

/// A stack in one batch under contention: its base keeps its place in
/// front of the land on it, which needs a merge until the base lands;
/// when the upper land is due it goes first and lands the stack under it;
/// when it arrived before its base it goes before it. Every way, the
/// answers, ref log and head are those of landing in the replayed order.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_stack_in_one_batch_lands_as_in_turn() {
    // (script indices in the order they queue, the one made due, the
    // replay order expected)
    let cases: [(&[usize], Option<usize>, &[usize]); 3] = [
        (&[2, 3, 4], None, &[4, 2, 3]),
        (&[2, 3, 4], Some(3), &[3, 4, 2]),
        (&[3, 2, 4], None, &[4, 3, 2]),
    ];
    for (queued, due, want) in cases {
        let (r, meta, _) = held_repo();
        let (_, ids) = build(&r, &stacked()).await;
        r.land(ids[0], "main").await.unwrap();
        wait_for(|| r.land_queues.idle("main")).await;
        r.land_queues.contend("main");
        meta.reads.send_replace(false);
        let ta = land(&r, ids[1]);
        wait_for(|| meta.waiting_reads.load(Ordering::SeqCst) == 1).await;
        let mut tasks = Vec::new();
        for (n, &i) in queued.iter().enumerate() {
            tasks.push((i, land(&r, ids[i])));
            wait_for(|| r.land_queues.pending("main") == n + 1).await;
        }
        if let Some(i) = due {
            r.land_queues
                .set_passed("main", ids[i], crate::land_order::PASS_BOUND);
        }
        meta.reads.send_replace(true);
        ta.await.unwrap().unwrap();
        let mut got = BTreeMap::new();
        for (i, t) in tasks {
            got.insert(i, outcome(&t.await.unwrap()));
        }
        let want_ids: Vec<ChangesetId> = want.iter().map(|&i| ids[i]).collect();
        assert_eq!(last_batch(&r), want_ids, "{queued:?} due {due:?}");
        let order: Vec<(usize, Option<LandId>)> = [0, 1]
            .iter()
            .chain(want.iter())
            .map(|&i| (i, None))
            .collect();
        let (answers, want_log, want_head) = sequential(&stacked(), &order, false).await;
        let replayed: Vec<String> = want.iter().map(|i| got[i].clone()).collect();
        assert_eq!(replayed, answers[2..], "{queued:?} due {due:?}");
        let log = r.meta().ref_log(Some("main"), None, 100).await.unwrap();
        assert_eq!(log_steps(&log), want_log, "{queued:?} due {due:?}");
        assert_eq!(r.meta().get_ref("main").await.unwrap(), want_head);
    }
}

/// More due lands than a batch takes, with batches that close early: the
/// due lands go by arrival, one a batch, and none is passed again, since
/// nothing that arrived after one goes before it.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn more_due_lands_than_a_batch_takes_are_not_passed_again() {
    use std::sync::atomic::Ordering::Relaxed;
    let (r, meta, _) = held_repo();
    let r = r.with_land_max_batch(2);
    let (_, ids) = build(&r, &stacked()).await;
    r.land(ids[0], "main").await.unwrap();
    wait_for(|| r.land_queues.idle("main")).await;
    r.land_queues.no_pipeline.store(true, Relaxed);
    r.land_queues.replay_limit_us.store(1, Relaxed);
    r.land_queues.contend("main");
    meta.metered.store(true, Ordering::SeqCst);
    let mut tasks = vec![land(&r, ids[1])];
    wait_for(|| meta.waiting_swaps.load(Ordering::SeqCst) == 1).await;
    // d1, d2, d3 due, then c; each its own file on o.
    let mut ds = Vec::new();
    for k in 1..=3 {
        let path = format!("d/{k}");
        ds.push(make(&r, &[ids[0]], &[(path.clone(), Some("d\n".into()))], &path).await);
    }
    for (n, &cs) in ds.iter().chain([&ids[4]]).enumerate() {
        tasks.push(land(&r, cs));
        wait_for(|| r.land_queues.pending("main") == n + 1).await;
    }
    for &d in &ds {
        r.land_queues
            .set_passed("main", d, crate::land_order::PASS_BOUND);
    }
    let start = batches(&r);
    for _ in 0..4 {
        let before = batches(&r);
        meta.permits.add_permits(1);
        wait_for(|| batches(&r) > before && meta.waiting_swaps.load(Ordering::SeqCst) == 1).await;
        for (cs, passed) in r.land_queues.passes("main") {
            assert!(
                passed <= crate::land_order::PASS_BOUND,
                "{cs} passed {passed} times"
            );
        }
    }
    meta.metered.store(false, Ordering::SeqCst);
    meta.permits.add_permits(1_000);
    for t in tasks {
        t.await.unwrap().unwrap();
    }
    let replayed: Vec<ChangesetId> = r.land_queues.batches.lock().unwrap()[start..]
        .iter()
        .flatten()
        .copied()
        .collect();
    assert_eq!(replayed, vec![ds[0], ds[1], ds[2], ids[4]]);
}

/// More waiting lands than the order looks at: a land needing a merge
/// first, then lands needing none. The ones behind the first 1,024 keep
/// arrival order; the first still replays within the bound, and every land
/// is answered once, as landing them in the replayed order answers.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn more_lands_than_the_order_looks_at() {
    use crate::land_order::{ORDER_SCAN, PASS_BOUND};
    let (r, meta, _) = held_repo();
    let mut script = stacked();
    // s: on the base, on o's path; then the lands needing no merge.
    script.push(spec(&[Parent::Base], &[("o", Some("s\n"))], "s"));
    let n = ORDER_SCAN + 80;
    for k in 0..n {
        let path = format!("m/{k}");
        script.push(spec(&[Parent::Script(0)], &[(&path, Some("m\n"))], &path));
    }
    let (_, ids) = build(&r, &script).await;
    r.land(ids[0], "main").await.unwrap();
    wait_for(|| r.land_queues.idle("main")).await;
    r.land_queues.contend("main");
    meta.reads.send_replace(false);
    let ta = land(&r, ids[1]);
    wait_for(|| meta.waiting_reads.load(Ordering::SeqCst) == 1).await;
    let mut tasks = Vec::new();
    for (k, i) in (5..5 + 1 + n).enumerate() {
        tasks.push((i, land(&r, ids[i])));
        wait_for(|| r.land_queues.pending("main") == k + 1).await;
    }
    let start = batches(&r);
    meta.reads.send_replace(true);
    ta.await.unwrap().unwrap();
    let mut got = BTreeMap::new();
    for (i, t) in tasks {
        got.insert(i, outcome(&t.await.unwrap()));
    }
    // a's batch replays after its read: it is recorded after `start`.
    let taken: Vec<Vec<ChangesetId>> = r.land_queues.batches.lock().unwrap()[start..]
        .iter()
        .filter(|b| !b.contains(&ids[1]))
        .cloned()
        .collect();
    let s_batch = taken.iter().position(|b| b.contains(&ids[5])).unwrap();
    assert!(s_batch <= PASS_BOUND as usize, "s in batch {s_batch}");
    let order: Vec<usize> = taken
        .iter()
        .flatten()
        .map(|cs| ids.iter().position(|id| id == cs).unwrap())
        .collect();
    assert_eq!(order.len(), 1 + n, "every land replayed once");
    // Lands needing no merge keep arrival order among themselves.
    let clear: Vec<usize> = order.iter().copied().filter(|&i| i != 5).collect();
    assert!(clear.windows(2).all(|w| w[0] < w[1]), "{clear:?}");
    let in_turn: Vec<(usize, Option<LandId>)> = [0, 1]
        .into_iter()
        .chain(order.iter().copied())
        .map(|i| (i, None))
        .collect();
    let (answers, want_log, want_head) = sequential(&script, &in_turn, false).await;
    let replayed: Vec<String> = order.iter().map(|i| got[i].clone()).collect();
    assert_eq!(replayed, answers[2..]);
    let log = r.meta().ref_log(Some("main"), None, 10_000).await.unwrap();
    assert_eq!(log_steps(&log), want_log);
    assert_eq!(r.meta().get_ref("main").await.unwrap(), want_head);
}
