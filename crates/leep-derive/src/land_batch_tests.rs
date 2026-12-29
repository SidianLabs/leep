//! Group commit of lands (ADR 0032): every land in a batch gets the answer it
//! would get if the lands ran one after another, and the ref log reads as if
//! they did.

use std::collections::BTreeMap;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use async_trait::async_trait;
use bytes::Bytes;
use leep_core::api::LandResponse;
use leep_core::memory::{MemoryBlobStore, MemoryMetaStore};
use leep_core::review_request::{
    NewReviewRequest, ReviewRequest, ReviewRequestFilter, ReviewRequestState,
};
use leep_core::{
    Changeset, ChangesetId, FileChange, FileKind, Hash, LandId, MetaStore, RefLogEntry, RefStep,
    RefUpdateContext, RepoPath, Result,
};
use tokio::sync::watch;

use crate::derived::{DerivedKind, Skiplist};
use crate::Repo;

const SKIPLIST: &str = <Skiplist as DerivedKind>::NAME;

/// A ref move: from, to and its context.
type Move = (Option<ChangesetId>, Option<ChangesetId>, RefUpdateContext);

/// A memory store whose ref reads and swaps can be held shut, which lets a
/// test queue lands in a known order, and which can let another writer move
/// the ref just before the next swap.
pub(crate) struct Gate {
    inner: MemoryMetaStore,
    reads: watch::Sender<bool>,
    swaps: watch::Sender<bool>,
    waiting_reads: AtomicUsize,
    waiting_swaps: AtomicUsize,
    swap_calls: AtomicUsize,
    chain_calls: AtomicUsize,
    /// `put_changesets_with_derived` calls: one per batch that stored replays.
    batch_writes: AtomicUsize,
    /// `put_changeset_with_derived` calls.
    single_writes: AtomicUsize,
    /// Moved in by "another server" right before the next swap.
    intruder: Mutex<Option<(Option<ChangesetId>, ChangesetId)>>,
    /// Moves "another server" makes right before the next swap, with their
    /// contexts (land ids included).
    intruder_moves: Mutex<Vec<Move>>,
    /// `find_lands` calls left to fail.
    find_fails: AtomicUsize,
    /// Keys of every `rebased-origin-v1` row read from the store.
    pub(crate) origin_reads: Mutex<Vec<Hash>>,
    /// Calls that read `skiplist` rows: one round trip each.
    skiplist_reads: AtomicUsize,
    /// A `rebased-origin-v1` row whose reads fail in the store.
    pub(crate) origin_fail: Mutex<Option<Hash>>,
    /// Written to a `rebased-origin-v1` row just before the next swap of
    /// it, as another writer would.
    pub(crate) origin_swap_race: Mutex<Option<Bytes>>,
}

impl Gate {
    pub(crate) fn new() -> Arc<Gate> {
        Arc::new(Gate {
            inner: MemoryMetaStore::new(),
            reads: watch::channel(true).0,
            swaps: watch::channel(true).0,
            waiting_reads: AtomicUsize::new(0),
            waiting_swaps: AtomicUsize::new(0),
            swap_calls: AtomicUsize::new(0),
            chain_calls: AtomicUsize::new(0),
            batch_writes: AtomicUsize::new(0),
            single_writes: AtomicUsize::new(0),
            intruder: Mutex::new(None),
            intruder_moves: Mutex::new(Vec::new()),
            find_fails: AtomicUsize::new(0),
            origin_reads: Mutex::new(Vec::new()),
            skiplist_reads: AtomicUsize::new(0),
            origin_fail: Mutex::new(None),
            origin_swap_race: Mutex::new(None),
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

    async fn before_swap(&self, name: &str) {
        Self::pass(&self.swaps, &self.waiting_swaps).await;
        let intruder = self.intruder.lock().unwrap().take();
        if let Some((from, to)) = intruder {
            let ctx = RefUpdateContext::new("cas").message("another server");
            assert!(self
                .inner
                .cas_ref_logged(name, from, Some(to), &ctx)
                .await
                .unwrap());
        }
        let moves = std::mem::take(&mut *self.intruder_moves.lock().unwrap());
        for (from, to, ctx) in moves {
            assert!(self
                .inner
                .cas_ref_logged(name, from, to, &ctx)
                .await
                .unwrap());
        }
    }
}

#[async_trait]
impl MetaStore for Gate {
    async fn put_changeset(&self, cs: &Changeset) -> Result<ChangesetId> {
        self.inner.put_changeset(cs).await
    }
    async fn put_changeset_with_derived(
        &self,
        cs: &Changeset,
        rows: &[leep_core::DerivedRow],
    ) -> Result<ChangesetId> {
        self.single_writes.fetch_add(1, Ordering::SeqCst);
        self.inner.put_changeset_with_derived(cs, rows).await
    }
    async fn put_changesets_with_derived(
        &self,
        changesets: &[Changeset],
        rows: &[leep_core::DerivedRow],
    ) -> Result<()> {
        self.batch_writes.fetch_add(1, Ordering::SeqCst);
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
        self.swap_calls.fetch_add(1, Ordering::SeqCst);
        self.inner.cas_ref_logged(name, expected, new, ctx).await
    }
    async fn cas_ref_logged_chain(
        &self,
        name: &str,
        expected: Option<ChangesetId>,
        steps: &[RefStep],
    ) -> Result<usize> {
        self.before_swap(name).await;
        self.chain_calls.fetch_add(1, Ordering::SeqCst);
        self.inner.cas_ref_logged_chain(name, expected, steps).await
    }
    async fn find_lands(
        &self,
        name: &str,
        ids: &[leep_core::LandId],
    ) -> Result<Vec<Option<leep_core::LandRecord>>> {
        let fail = self
            .find_fails
            .fetch_update(Ordering::SeqCst, Ordering::SeqCst, |n| n.checked_sub(1))
            .is_ok();
        if fail {
            return Err(leep_core::Error::Storage("find_lands failed".into()));
        }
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
        if kind == crate::REBASED_ORIGIN_KIND {
            self.origin_reads.lock().unwrap().push(*key);
            if *self.origin_fail.lock().unwrap() == Some(*key) {
                return Err(leep_core::Error::Storage(
                    "rebased-origin read failed".into(),
                ));
            }
        }
        if kind == SKIPLIST {
            self.skiplist_reads.fetch_add(1, Ordering::SeqCst);
        }
        self.inner.get_derived(kind, key).await
    }
    async fn get_derived_many(&self, kind: &str, keys: &[Hash]) -> Result<Vec<Option<Bytes>>> {
        if kind == crate::REBASED_ORIGIN_KIND {
            self.origin_reads.lock().unwrap().extend_from_slice(keys);
            let fail = *self.origin_fail.lock().unwrap();
            if fail.is_some_and(|f| keys.contains(&f)) {
                return Err(leep_core::Error::Storage(
                    "rebased-origin read failed".into(),
                ));
            }
        }
        if kind == SKIPLIST && !keys.is_empty() {
            self.skiplist_reads.fetch_add(1, Ordering::SeqCst);
        }
        self.inner.get_derived_many(kind, keys).await
    }
    async fn put_derived(&self, kind: &str, key: &Hash, value: Bytes) -> Result<()> {
        self.inner.put_derived(kind, key, value).await
    }
    async fn list_derived(
        &self,
        kind: &str,
        after: Option<Hash>,
        limit: usize,
    ) -> Result<Vec<(Hash, Bytes)>> {
        self.inner.list_derived(kind, after, limit).await
    }

    async fn cas_derived(
        &self,
        kind: &str,
        key: &Hash,
        expected: Option<&[u8]>,
        new: Bytes,
    ) -> Result<bool> {
        if kind == crate::REBASED_ORIGIN_KIND {
            let race = self.origin_swap_race.lock().unwrap().take();
            if let Some(v) = race {
                self.inner.put_derived(kind, key, v).await?;
            }
        }
        self.inner.cas_derived(kind, key, expected, new).await
    }
    fn supports_review_requests(&self) -> bool {
        self.inner.supports_review_requests()
    }
    async fn put_review_request(&self, req: &NewReviewRequest) -> Result<ReviewRequest> {
        self.inner.put_review_request(req).await
    }
    async fn get_review_request(&self, id: u64) -> Result<Option<ReviewRequest>> {
        self.inner.get_review_request(id).await
    }
    async fn list_review_requests(
        &self,
        filter: &ReviewRequestFilter,
    ) -> Result<Vec<ReviewRequest>> {
        self.inner.list_review_requests(filter).await
    }
    async fn close_review_request(
        &self,
        id: u64,
        state: ReviewRequestState,
        landed_as: Option<ChangesetId>,
        closed: i64,
    ) -> Result<bool> {
        self.inner
            .close_review_request(id, state, landed_as, closed)
            .await
    }
}

pub(crate) fn plain_repo() -> Repo {
    Repo::new(
        Arc::new(MemoryBlobStore::new()),
        Arc::new(MemoryMetaStore::new()),
    )
}

pub(crate) fn gated_repo() -> (Repo, Arc<Gate>) {
    let gate = Gate::new();
    let r = Repo::new(Arc::new(MemoryBlobStore::new()), gate.clone());
    (r, gate)
}

/// One changeset to create: parents by index into the script (or the base),
/// and the files it writes (`None` deletes).
#[derive(Clone)]
pub(crate) struct Spec {
    parents: Vec<Parent>,
    files: Vec<(String, Option<String>)>,
    msg: String,
}

#[derive(Clone, Copy)]
pub(crate) enum Parent {
    Base,
    Script(usize),
}

/// Create the base (landed on `main`) and every spec, in order. The same
/// script gives the same ids in any repository.
pub(crate) async fn build(r: &Repo, script: &[Spec]) -> (ChangesetId, Vec<ChangesetId>) {
    let base = make(
        r,
        &[],
        &[("base.txt".into(), Some("base\n".into()))],
        "base",
    )
    .await;
    r.meta().cas_ref("main", None, Some(base)).await.unwrap();
    let mut ids: Vec<ChangesetId> = Vec::new();
    for s in script {
        let parents: Vec<_> = s
            .parents
            .iter()
            .map(|p| match p {
                Parent::Base => base,
                Parent::Script(i) => ids[*i],
            })
            .collect();
        ids.push(make(r, &parents, &s.files, &s.msg).await);
    }
    (base, ids)
}

pub(crate) async fn make(
    r: &Repo,
    parents: &[ChangesetId],
    files: &[(String, Option<String>)],
    msg: &str,
) -> ChangesetId {
    let mut changes = BTreeMap::new();
    for (path, body) in files {
        let change = match body {
            Some(b) => {
                let h = r
                    .put_blob(Bytes::from(b.clone().into_bytes()))
                    .await
                    .unwrap();
                FileChange::Modify {
                    content: h,
                    kind: FileKind::Regular,
                    size: b.len() as u64,
                }
            }
            None => FileChange::Delete,
        };
        changes.insert(RepoPath::new(path).unwrap(), change);
    }
    r.create_changeset(Changeset {
        parents: parents.to_vec(),
        author: "t".into(),
        timestamp: 1_700_000_000,
        message: msg.into(),
        changes,
        extra: BTreeMap::new(),
    })
    .await
    .unwrap()
}

pub(crate) fn spec(parents: &[Parent], files: &[(&str, Option<&str>)], msg: &str) -> Spec {
    Spec {
        parents: parents.to_vec(),
        files: files
            .iter()
            .map(|(p, b)| (p.to_string(), b.map(str::to_string)))
            .collect(),
        msg: msg.into(),
    }
}

/// A land's answer in comparable form.
pub(crate) fn outcome(r: &Result<LandResponse>) -> String {
    match r {
        Ok(resp) => format!("{resp:?}"),
        Err(e) => format!("error: {e}"),
    }
}

pub(crate) fn log_steps(entries: &[RefLogEntry]) -> Vec<String> {
    entries
        .iter()
        .rev()
        .map(|e| {
            format!(
                "{:?} -> {:?} by {:?}: {} {:?}",
                e.old, e.new, e.actor, e.operation, e.message
            )
        })
        .collect()
}

/// Poll `done` until it holds. The deadline only bounds a hang: on a
/// loaded machine a step can take seconds, so it is a minute of wall clock,
/// not a count of polls.
pub(crate) async fn wait_for(mut done: impl FnMut() -> bool) {
    let deadline = std::time::Instant::now() + Duration::from_secs(60);
    while !done() {
        assert!(std::time::Instant::now() < deadline, "condition never held");
        tokio::time::sleep(Duration::from_millis(1)).await;
    }
}

pub(crate) type Pending = tokio::task::JoinHandle<Result<LandResponse>>;

/// Lift `r`'s replay time limit (shared by its clones), so a batch closes
/// only at its size bound. Under the default, [`crate::land::MAX_BATCH_REPLAY`]
/// of wall-clock time, a loaded machine slows the replays of a deep
/// history past it and splits a batch these tests count on being one.
pub(crate) fn whole_batches(r: &Repo) {
    let _ = r.clone().with_land_batch_replay_limit(None);
}

/// Queue `lands` on `main` in this order behind a held head read, so they
/// form one batch once `release` opens it. A no-op land of `base` goes first
/// and holds the leader in its own batch.
pub(crate) async fn queue_in_order(
    r: &Repo,
    gate: &Gate,
    base: ChangesetId,
    lands: &[(ChangesetId, Option<&'static str>)],
) -> (Pending, Vec<Pending>) {
    whole_batches(r);
    // A leader still finishing an earlier land could take the blocker
    // onto that land's head without reading the ref (ADR 0072).
    wait_for(|| r.land_queues.idle("main")).await;
    gate.reads.send_replace(false);
    let blocker = {
        let r = r.clone();
        tokio::spawn(async move { r.land(base, "main").await })
    };
    wait_for(|| gate.waiting_reads.load(Ordering::SeqCst) == 1).await;
    let mut tasks = Vec::new();
    for (i, &(cs, actor)) in lands.iter().enumerate() {
        let r2 = r.clone();
        tasks.push(tokio::spawn(
            async move { r2.land_as(cs, "main", actor).await },
        ));
        wait_for(|| r.land_queues.pending("main") == i + 1).await;
    }
    (blocker, tasks)
}

pub(crate) fn release(gate: &Gate) {
    gate.reads.send_replace(true);
}

/// Land `tips` on `main` all at once: the first `held` queued in this order
/// behind a held head read ([`queue_in_order`]), so they make one batch
/// however loaded the machine is, the rest free to arrive as they will
/// (after `yields[i]` yields each). Left to the scheduler alone, a loaded
/// machine ran such lands one after another and no batch of several formed.
/// Returns every land's answer, the blocker's (a no-op land of `base`) too.
async fn land_partly_held(
    r: &Repo,
    gate: &Gate,
    base: ChangesetId,
    tips: &[ChangesetId],
    held: usize,
    yields: &[usize],
) -> BTreeMap<ChangesetId, String> {
    let lands: Vec<_> = tips[..held].iter().map(|&cs| (cs, None)).collect();
    let (blocker, queued) = queue_in_order(r, gate, base, &lands).await;
    release(gate);
    let free: Vec<_> = tips[held..]
        .iter()
        .zip(&yields[held..])
        .map(|(&cs, &n)| {
            let r = r.clone();
            tokio::spawn(async move {
                for _ in 0..n {
                    tokio::task::yield_now().await;
                }
                (cs, outcome(&r.land(cs, "main").await))
            })
        })
        .collect();
    let mut got = BTreeMap::new();
    got.insert(base, outcome(&blocker.await.unwrap()));
    for (&(cs, _), t) in lands.iter().zip(queued) {
        got.insert(cs, outcome(&t.await.unwrap()));
    }
    for t in free {
        let (cs, answer) = t.await.unwrap();
        got.insert(cs, answer);
    }
    got
}

/// Shuffle `tips` with `rng` and pick how many of them to hold: two at
/// least, so every seed makes a batch of several.
fn shuffle_and_hold(rng: &mut Rng, tips: &mut [usize]) -> usize {
    for i in (1..tips.len()).rev() {
        tips.swap(i, rng.below(i + 1));
    }
    2 + rng.below(tips.len() - 1)
}

/// The answers and ref log of landing `order` one at a time on a fresh
/// repository built from the same script.
async fn sequential(
    script: &[Spec],
    order: &[(usize, Option<&'static str>)],
) -> (Vec<String>, Vec<String>, Option<ChangesetId>) {
    let r = plain_repo();
    let (_, ids) = build(&r, script).await;
    let mut answers = Vec::new();
    for &(i, actor) in order {
        answers.push(outcome(&r.land_as(ids[i], "main", actor).await));
    }
    let log = log_steps(&r.meta().ref_log(Some("main"), None, 10_000).await.unwrap());
    (answers, log, r.meta().get_ref("main").await.unwrap())
}

/// The arrival indices of `lands` in the order a batch replayed them (ADR
/// 0157). A land repeating an earlier one's changeset never passes it, so
/// each replayed changeset is the earliest arrival of it not yet matched.
pub(crate) fn replayed_order(lands: &[ChangesetId], replayed: &[ChangesetId]) -> Vec<usize> {
    let mut used = vec![false; lands.len()];
    let order: Vec<usize> = replayed
        .iter()
        .map(|cs| {
            let i = (0..lands.len())
                .find(|&i| !used[i] && lands[i] == *cs)
                .expect("a replayed land that was queued");
            used[i] = true;
            i
        })
        .collect();
    assert!(used.iter().all(|u| *u), "every land replayed once");
    order
}

/// A batch mixing every kind of answer: stacked fast-forwards, replays, a
/// stack replayed whole, the same changeset twice and one already landed.
fn mixed_script() -> Vec<Spec> {
    use Parent::*;
    vec![
        spec(&[Base], &[("a/1", Some("1\n"))], "a1"), // 0: fast-forward
        spec(&[Script(0)], &[("a/2", Some("2\n"))], "a2"), // 1: stacks on 0
        spec(&[Base], &[("b/1", Some("b\n"))], "b1"), // 2: replay
        spec(&[Script(2)], &[("b/2", Some("b2\n"))], "b2"), // 3: stack of two
        spec(&[Base], &[("c", Some("c\n"))], "c"),    // 4: replay
        spec(&[Script(1)], &[("a/3", Some("3\n"))], "a3"), // 5: stacks on 1
        spec(&[Base], &[("base.txt", Some("changed\n"))], "bt"), // 6: replay
    ]
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_batch_answers_each_land_as_landing_them_in_turn_would() {
    let script = mixed_script();
    let order: Vec<(usize, Option<&'static str>)> = vec![
        (0, Some("w0")),
        (1, Some("w1")),
        (2, None),
        (3, Some("w3")),
        (1, Some("again")), // already in the ref: no move
        (4, Some("w4")),
        (3, Some("dup")), // landed earlier in this batch as a copy
        (5, Some("w5")),
        (6, Some("w6")),
    ];
    let (r, gate) = gated_repo();
    let (base, ids) = build(&r, &script).await;
    r.land_queues.contend("main");
    let lands: Vec<_> = order.iter().map(|&(i, a)| (ids[i], a)).collect();
    let (blocker, tasks) = queue_in_order(&r, &gate, base, &lands).await;
    release(&gate);
    assert!(matches!(
        blocker.await.unwrap().unwrap(),
        LandResponse::Landed { rebased: false, .. }
    ));
    let mut answers = Vec::new();
    for t in tasks {
        answers.push(outcome(&t.await.unwrap()));
    }
    let batches = r.land_queues.batches.lock().unwrap().clone();
    assert_eq!(batches.len(), 2, "the blocker's batch, then one");
    assert_eq!(batches[0], vec![base]);
    let ids_in: Vec<ChangesetId> = lands.iter().map(|l| l.0).collect();
    let replayed = replayed_order(&ids_in, &batches[1]);
    // ADR 0157: the lands needing no merge first (4 and 6); 0 and 2 keep
    // their places in front of the stacks on them.
    assert_eq!(replayed, vec![5, 8, 0, 1, 2, 3, 4, 6, 7]);
    let in_turn: Vec<_> = replayed.iter().map(|&k| order[k]).collect();
    let answers: Vec<String> = replayed.iter().map(|&k| answers[k].clone()).collect();
    let (want, want_log, want_head) = sequential(&script, &in_turn).await;
    assert_eq!(answers, want);
    let log = r.meta().ref_log(Some("main"), None, 10_000).await.unwrap();
    assert_eq!(
        log_steps(&log),
        want_log,
        "one entry per land that moved the ref"
    );
    assert_eq!(r.meta().get_ref("main").await.unwrap(), want_head);
    // The batch moved the ref with one atomic chained swap.
    assert_eq!(gate.chain_calls.load(Ordering::SeqCst), 1);
    assert_eq!(
        gate.swap_calls.load(Ordering::SeqCst),
        1,
        "only the setup's"
    );
    // The first land replayed fast-forwards.
    assert!(answers[0].contains("rebased: false"), "{}", answers[0]);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_conflicting_or_refused_land_mid_batch_is_answered_alone() {
    use Parent::*;
    let script = vec![
        spec(&[Base], &[("x", Some("1\n"))], "x1"),  // 0
        spec(&[Base], &[("x", Some("2\n"))], "x2"),  // 1: conflicts with 0
        spec(&[Base], &[("y", Some("y\n"))], "y"),   // 2
        spec(&[Base], &[("z", Some("z\n"))], "z"),   // 3: side of a merge
        spec(&[Script(2), Script(3)], &[], "merge"), // 4: refused: a merge
        spec(&[Base], &[("w", Some("w\n"))], "w"),   // 5
    ];
    let order: Vec<(usize, Option<&'static str>)> =
        vec![(0, None), (1, None), (2, None), (4, None), (5, None)];
    let (r, gate) = gated_repo();
    let (base, ids) = build(&r, &script).await;
    r.land_queues.contend("main");
    let lands: Vec<_> = order.iter().map(|&(i, a)| (ids[i], a)).collect();
    let (blocker, tasks) = queue_in_order(&r, &gate, base, &lands).await;
    release(&gate);
    blocker.await.unwrap().unwrap();
    let mut results = Vec::new();
    for t in tasks {
        results.push(t.await.unwrap());
    }
    let first = match &results[0] {
        Ok(LandResponse::Landed { landed, .. }) => *landed,
        other => panic!("{other:?}"),
    };
    match &results[1] {
        Ok(LandResponse::Conflicts { onto, .. }) => assert_eq!(*onto, first),
        other => panic!("expected conflicts on the first land's result: {other:?}"),
    }
    assert!(matches!(results[2], Ok(LandResponse::Landed { .. })));
    assert!(matches!(results[3], Err(leep_core::Error::Invalid(_))));
    assert!(matches!(results[4], Ok(LandResponse::Landed { .. })));

    let batches = r.land_queues.batches.lock().unwrap().clone();
    let ids_in: Vec<ChangesetId> = lands.iter().map(|l| l.0).collect();
    let replayed = replayed_order(&ids_in, batches.last().unwrap());
    assert_eq!(replayed, vec![0, 1, 2, 4, 3], "the merge needs a merge");
    let in_turn: Vec<_> = replayed.iter().map(|&k| order[k]).collect();
    let answers: Vec<_> = replayed.iter().map(|&k| outcome(&results[k])).collect();
    let (want, want_log, want_head) = sequential(&script, &in_turn).await;
    assert_eq!(answers, want);
    let log = r.meta().ref_log(Some("main"), None, 10_000).await.unwrap();
    assert_eq!(log_steps(&log), want_log);
    assert_eq!(r.meta().get_ref("main").await.unwrap(), want_head);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_swap_lost_to_another_server_redoes_the_batch_on_its_head() {
    use Parent::*;
    let script = vec![
        spec(&[Base], &[("a", Some("a\n"))], "a"),
        spec(&[Base], &[("b", Some("b\n"))], "b"),
        spec(&[Script(1)], &[("b2", Some("b2\n"))], "b2"),
        spec(&[Base], &[("c", Some("c\n"))], "c"),
        // Written by the other server.
        spec(&[Base], &[("other", Some("o\n"))], "other"),
    ];
    let order: Vec<(usize, Option<&'static str>)> =
        vec![(0, Some("w0")), (2, Some("w2")), (3, Some("w3"))];
    let (r, gate) = gated_repo();
    let (base, ids) = build(&r, &script).await;
    r.land_queues.contend("main");
    let lands: Vec<_> = order.iter().map(|&(i, a)| (ids[i], a)).collect();
    let (blocker, tasks) = queue_in_order(&r, &gate, base, &lands).await;
    *gate.intruder.lock().unwrap() = Some((Some(base), ids[4]));
    release(&gate);
    blocker.await.unwrap().unwrap();
    let mut answers = Vec::new();
    for t in tasks {
        let resp = t.await.unwrap().unwrap();
        let LandResponse::Landed { attempts, .. } = resp else {
            panic!("{resp:?}");
        };
        assert_eq!(attempts, 2, "the batch was redone once");
        answers.push(outcome(&Ok(resp)).replace("attempts: 2", "attempts: 1"));
    }
    assert_eq!(gate.chain_calls.load(Ordering::SeqCst), 2);

    // The same as landing each in turn after the other server's move.
    let oracle = plain_repo();
    let (_, oids) = build(&oracle, &script).await;
    oracle
        .meta()
        .cas_ref_logged(
            "main",
            Some(base),
            Some(oids[4]),
            &RefUpdateContext::new("cas").message("another server"),
        )
        .await
        .unwrap();
    let batches = r.land_queues.batches.lock().unwrap().clone();
    let ids_in: Vec<ChangesetId> = lands.iter().map(|l| l.0).collect();
    let replayed = replayed_order(&ids_in, batches.last().unwrap());
    assert_eq!(
        replayed,
        vec![0, 2, 1],
        "b2 stacks on b, which is not landed"
    );
    let mut want = Vec::new();
    for &k in &replayed {
        let (i, actor) = order[k];
        want.push(outcome(&oracle.land_as(oids[i], "main", actor).await));
    }
    let answers: Vec<String> = replayed.iter().map(|&k| answers[k].clone()).collect();
    assert_eq!(answers, want);
    let head = r.meta().get_ref("main").await.unwrap();
    assert_eq!(head, oracle.meta().get_ref("main").await.unwrap());
    assert!(r.is_ancestor(ids[4], head.unwrap()).await.unwrap());
    let log = r.meta().ref_log(Some("main"), None, 100).await.unwrap();
    let want_log = oracle
        .meta()
        .ref_log(Some("main"), None, 100)
        .await
        .unwrap();
    assert_eq!(log_steps(&log), log_steps(&want_log));
}

/// A batch whose swap another server wins redoes its lands on the new head
/// without trusting the leader's write map, which described the head the
/// lost attempt built: the other server wrote a file a land of the batch
/// writes too, and that land must meet it in a merge (here a conflict), as
/// landing in turn after the other server's move does. Lands of the redone
/// attempt find the map started again from the new head (ADR 0066).
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_lost_swap_never_reuses_the_write_map_of_the_lost_attempt() {
    use crate::land_fast::Lookup;
    use Parent::*;
    let script = vec![
        spec(&[Base], &[("a", Some("a\n"))], "a"),
        spec(&[Base], &[("b", Some("b\n"))], "b"),
        spec(&[Base], &[("c", Some("mine\n"))], "c"),
        // Written by the other server: the same file as `c`.
        spec(&[Base], &[("c", Some("theirs\n"))], "other"),
    ];
    let order: Vec<(usize, Option<&'static str>)> =
        vec![(0, Some("w0")), (1, Some("w1")), (2, Some("w2"))];
    let (r, gate) = gated_repo();
    let (base, ids) = build(&r, &script).await;
    let lands: Vec<_> = order.iter().map(|&(i, a)| (ids[i], a)).collect();
    let (blocker, tasks) = queue_in_order(&r, &gate, base, &lands).await;
    *gate.intruder.lock().unwrap() = Some((Some(base), ids[3]));
    release(&gate);
    blocker.await.unwrap().unwrap();
    let mut answers = Vec::new();
    for t in tasks {
        answers.push(outcome(&t.await.unwrap()).replace("attempts: 2", "attempts: 1"));
    }
    assert!(answers[2].starts_with("Conflicts"), "{}", answers[2]);
    let looked: Vec<Lookup> = r
        .land_queues
        .lookups
        .lock()
        .unwrap()
        .iter()
        .map(|(_, l)| *l)
        .collect();
    // The lost attempt: `a` fast-forwards, `b` and `c` are disjoint from
    // it. The redone one: the map knows only the other server's head.
    assert_eq!(
        looked,
        vec![
            Lookup::Hit,
            Lookup::Hit,
            Lookup::Cold,
            Lookup::Cold,
            Lookup::Cold
        ]
    );

    let oracle = plain_repo().with_land_fast_path(false);
    let (_, oids) = build(&oracle, &script).await;
    oracle
        .meta()
        .cas_ref_logged(
            "main",
            Some(base),
            Some(oids[3]),
            &RefUpdateContext::new("cas").message("another server"),
        )
        .await
        .unwrap();
    let mut want = Vec::new();
    for &(i, actor) in &order {
        want.push(outcome(&oracle.land_as(oids[i], "main", actor).await));
    }
    assert_eq!(answers, want);
    assert_eq!(
        r.meta().get_ref("main").await.unwrap(),
        oracle.meta().get_ref("main").await.unwrap()
    );
    let log = r.meta().ref_log(Some("main"), None, 100).await.unwrap();
    let want_log = oracle
        .meta()
        .ref_log(Some("main"), None, 100)
        .await
        .unwrap();
    assert_eq!(log_steps(&log), log_steps(&want_log));
}

/// Within one batch, disjointness is decided against the head the lands
/// before left, staged and not yet stored: a land that makes `d` a file
/// after an earlier land of the batch wrote `d/x` replays the slow way and
/// conflicts; a land writing into `e/` after an earlier one deleted `e/`'s
/// last file is disjoint and lands. The answers, heads and log are those of
/// landing in turn without the fast path.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn disjointness_is_judged_on_the_batchs_staged_heads() {
    use crate::land_fast::Lookup;
    use Parent::*;
    let script = vec![
        spec(&[Base], &[("e/one", Some("1\n"))], "seed e"),
        spec(&[Script(0)], &[("d/x", Some("x\n"))], "d/x"),
        spec(&[Script(0)], &[("d", Some("file\n"))], "d file"),
        spec(&[Script(0)], &[("e/one", None)], "drop e"),
        spec(&[Script(0)], &[("e/two", Some("2\n"))], "e/two"),
    ];
    let order: Vec<(usize, Option<&'static str>)> =
        vec![(1, None), (2, None), (3, None), (4, None)];
    let (r, gate) = gated_repo();
    let (base, ids) = build(&r, &script).await;
    r.land(ids[0], "main").await.unwrap();
    let lands: Vec<_> = order.iter().map(|&(i, a)| (ids[i], a)).collect();
    let (blocker, tasks) = queue_in_order(&r, &gate, base, &lands).await;
    release(&gate);
    blocker.await.unwrap().unwrap();
    let mut answers = Vec::new();
    for t in tasks {
        answers.push(outcome(&t.await.unwrap()));
    }
    assert!(answers[1].starts_with("Conflicts"), "{}", answers[1]);
    assert!(answers[3].contains("rebased: true"), "{}", answers[3]);
    let looked: Vec<Lookup> = r
        .land_queues
        .lookups
        .lock()
        .unwrap()
        .iter()
        .map(|(_, l)| *l)
        .collect();
    // `d/x` fast-forwards; `d` overlaps it; `drop e` and `e/two` are
    // disjoint from what landed before them.
    assert_eq!(looked, vec![Lookup::Overlap, Lookup::Hit, Lookup::Hit]);

    let oracle = plain_repo().with_land_fast_path(false);
    let (_, oids) = build(&oracle, &script).await;
    oracle.land(oids[0], "main").await.unwrap();
    let mut want = Vec::new();
    for &(i, actor) in &order {
        want.push(outcome(&oracle.land_as(oids[i], "main", actor).await));
    }
    assert_eq!(answers, want);
    let head = r.meta().get_ref("main").await.unwrap();
    assert_eq!(head, oracle.meta().get_ref("main").await.unwrap());
    let files = r.list_files(head.unwrap(), "").await.unwrap();
    let paths: Vec<&str> = files.iter().map(|f| f.path.as_str()).collect();
    assert_eq!(paths, ["base.txt", "d/x", "e/two"]);
}

/// A redone batch keeps the `rebased-origin-v1` rows its lost attempt read
/// from the store, so its landed-copy scans read only what the head gained
/// (ADR 0056, "Scan carry").
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_redone_batch_reads_each_stored_origin_row_once() {
    use Parent::*;
    let mut script: Vec<Spec> = (0..12)
        .map(|i| {
            let path = format!("landed/{i}");
            spec(&[Base], &[(path.as_str(), Some("x\n"))], &format!("l{i}"))
        })
        .collect();
    for i in 0..4 {
        let path = format!("queued/{i}");
        script.push(spec(
            &[Base],
            &[(path.as_str(), Some("q\n"))],
            &format!("q{i}"),
        ));
    }
    // Written by the other server.
    script.push(spec(&[Base], &[("other", Some("o\n"))], "other"));
    let (r, gate) = gated_repo();
    let (base, ids) = build(&r, &script).await;
    // Twelve replays on main: rebased copies with origin rows, all above the
    // generation of the queued lands, so every scan walks them.
    for &id in &ids[..12] {
        r.land(id, "main").await.unwrap();
    }
    let head = r.meta().get_ref("main").await.unwrap().unwrap();
    let other = make(
        &r,
        &[head],
        &[("other".into(), Some("o\n".into()))],
        "other",
    )
    .await;
    let lands: Vec<_> = ids[12..16].iter().map(|&id| (id, None)).collect();
    let (blocker, tasks) = queue_in_order(&r, &gate, base, &lands).await;
    *gate.intruder.lock().unwrap() = Some((Some(head), other));
    gate.origin_reads.lock().unwrap().clear();
    release(&gate);
    blocker.await.unwrap().unwrap();
    for t in tasks {
        match t.await.unwrap().unwrap() {
            LandResponse::Landed { attempts, .. } => assert_eq!(attempts, 2),
            other => panic!("{other:?}"),
        }
    }
    // The blocker's batch and the first attempt each read the copies' rows;
    // the redone attempt reads only the new head's.
    let reads = gate.origin_reads.lock().unwrap().clone();
    let mut counts: std::collections::HashMap<Hash, usize> = Default::default();
    for k in &reads {
        *counts.entry(*k).or_default() += 1;
    }
    assert_eq!(counts.get(&other.0), Some(&1), "{reads:?}");
    assert!(counts.len() >= 12, "the scans walked the landed copies");
    let again: Vec<_> = counts.iter().filter(|(_, n)| **n > 2).collect();
    assert!(again.is_empty(), "read by the redone attempt: {again:?}");
}

/// What an attempt staged is never carried: a changeset or origin row it
/// wrote may not have been stored when its swap lost.
#[tokio::test]
async fn staged_origins_are_not_carried_to_the_next_attempt() {
    use crate::land_stage::Staging;
    let r = plain_repo();
    let (base, ids) = build(
        &r,
        &[
            spec(&[Parent::Base], &[("a", Some("a\n"))], "a"),
            spec(&[Parent::Base], &[("b", Some("b\n"))], "b"),
        ],
    )
    .await;
    let staging = Arc::new(Staging::default());
    let staged = staging.repo(&r);
    let copy = match staged.rebase(ids[0], ids[1]).await.unwrap() {
        leep_core::api::RebaseResponse::Rebased { id } => id,
        other => panic!("{other:?}"),
    };
    assert!(r.meta().get_changeset(&copy).await.unwrap().is_none());
    let mut origins = crate::land_damaged_origin::Origins::default();
    origins.extend([(copy, Some(ids[0])), (base, None), (ids[0], None)]);
    staging.retain_stored(&mut origins);
    assert!(!origins.contains_key(&copy), "the staged copy is dropped");
    assert_eq!(origins.len(), 2, "rows read from the store are kept");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_land_cancelled_while_queued_is_dropped_from_its_batch() {
    use Parent::*;
    let script = vec![
        spec(&[Base], &[("a", Some("a\n"))], "a"),
        spec(&[Base], &[("b", Some("b\n"))], "b"),
        spec(&[Base], &[("c", Some("c\n"))], "c"),
    ];
    let (r, gate) = gated_repo();
    let (base, ids) = build(&r, &script).await;
    let lands: Vec<_> = ids.iter().map(|&id| (id, None)).collect();
    let (blocker, mut tasks) = queue_in_order(&r, &gate, base, &lands).await;
    let cancelled = tasks.remove(1);
    cancelled.abort();
    assert!(cancelled.await.unwrap_err().is_cancelled());
    release(&gate);
    blocker.await.unwrap().unwrap();
    for t in tasks {
        assert!(matches!(
            t.await.unwrap().unwrap(),
            LandResponse::Landed { .. }
        ));
    }
    let head = r.meta().get_ref("main").await.unwrap().unwrap();
    let files = r.list_files(head, "").await.unwrap();
    let names: Vec<_> = files.iter().map(|f| f.path.to_string()).collect();
    assert_eq!(names, ["a", "base.txt", "c"], "b was never landed");
    let batches = r.land_queues.batches.lock().unwrap().clone();
    assert_eq!(batches[1], vec![ids[0], ids[2]]);
    assert_eq!(
        r.meta()
            .ref_log(Some("main"), None, 100)
            .await
            .unwrap()
            .len(),
        3,
        "base and one entry per landed request"
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_land_cancelled_after_its_batch_replayed_it_still_lands() {
    use Parent::*;
    let script = vec![
        spec(&[Base], &[("a", Some("a\n"))], "a"),
        spec(&[Base], &[("b", Some("b\n"))], "b"),
    ];
    let (r, gate) = gated_repo();
    let (base, ids) = build(&r, &script).await;
    gate.swaps.send_replace(false);
    let lands: Vec<_> = ids.iter().map(|&id| (id, None)).collect();
    let (blocker, tasks) = queue_in_order(&r, &gate, base, &lands).await;
    release(&gate);
    blocker.await.unwrap().unwrap();
    // Both are replayed and the batch waits on its swap; both callers leave.
    wait_for(|| gate.waiting_swaps.load(Ordering::SeqCst) == 1).await;
    for t in tasks {
        t.abort();
        assert!(t.await.unwrap_err().is_cancelled());
    }
    gate.swaps.send_replace(true);
    wait_for(|| gate.chain_calls.load(Ordering::SeqCst) == 1).await;
    wait_for(|| r.land_queues.pending("main") == 0).await;
    // A retry of either finds its land done and moves nothing.
    for id in ids {
        let resp = r.land(id, "main").await.unwrap();
        assert!(matches!(resp, LandResponse::Landed { .. }), "{resp:?}");
    }
    let head = r.meta().get_ref("main").await.unwrap().unwrap();
    assert_eq!(r.list_files(head, "").await.unwrap().len(), 3);
    assert_eq!(
        r.meta()
            .ref_log(Some("main"), None, 100)
            .await
            .unwrap()
            .len(),
        3
    );
}

#[tokio::test]
async fn a_lone_land_swaps_with_a_single_logged_cas() {
    let script = vec![spec(&[Parent::Base], &[("a", Some("a\n"))], "a")];
    let (r, gate) = gated_repo();
    let (_, ids) = build(&r, &script).await;
    r.land_as(ids[0], "main", Some("solo")).await.unwrap();
    assert_eq!(
        gate.swap_calls.load(Ordering::SeqCst),
        2,
        "the setup's and the land's"
    );
    assert_eq!(gate.chain_calls.load(Ordering::SeqCst), 0);
    let log = r.meta().ref_log(Some("main"), None, 1).await.unwrap();
    assert_eq!(log[0].actor.as_deref(), Some("solo"));
}

/// Small deterministic generator, so a failing seed can be rerun.
pub(crate) struct Rng(pub(crate) u64);

impl Rng {
    pub(crate) fn next(&mut self) -> u64 {
        self.0 ^= self.0 << 13;
        self.0 ^= self.0 >> 7;
        self.0 ^= self.0 << 17;
        self.0
    }
    pub(crate) fn below(&mut self, n: usize) -> usize {
        (self.next() % n as u64) as usize
    }
}

/// Agents land random stacks at once, with overlapping files so some
/// conflict. Replaying the batches' order one land at a time must give the
/// same answers, ref log and head.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn random_concurrent_lands_match_landing_in_turn() {
    let mut conflicts = 0;
    for seed in 1..=30u64 {
        let mut rng = Rng(seed.wrapping_mul(0x9E37_79B9_7F4A_7C15) | 1);
        let agents = 2 + rng.below(14);
        let mut script = Vec::new();
        let mut tips = Vec::new();
        for a in 0..agents {
            let depth = 1 + rng.below(3);
            let mut parent = Parent::Base;
            for d in 0..depth {
                let path = if rng.below(4) == 0 {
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
        let held = shuffle_and_hold(&mut rng, &mut tips);
        let yields: Vec<_> = tips.iter().map(|_| rng.below(4)).collect();
        let (r, gate) = gated_repo();
        let (base, ids) = build(&r, &script).await;
        let tip_ids: Vec<_> = tips.iter().map(|&i| ids[i]).collect();
        let got = land_partly_held(&r, &gate, base, &tip_ids, held, &yields).await;
        let batches = r.land_queues.batches.lock().unwrap().clone();
        assert!(
            batches.iter().any(|b| b.len() >= held),
            "seed {seed}: the {held} held lands made one batch: {batches:?}"
        );
        conflicts += got.values().filter(|a| a.starts_with("Conflicts")).count();
        // The blocker's no-op land moves nothing and logs nothing.
        let order: Vec<ChangesetId> = batches
            .into_iter()
            .flatten()
            .filter(|&cs| cs != base)
            .collect();
        assert_eq!(order.len(), agents, "seed {seed}: every land in one batch");
        let index = |cs: ChangesetId| ids.iter().position(|&i| i == cs).unwrap();
        let seq_order: Vec<_> = order.iter().map(|&cs| (index(cs), None)).collect();
        let (want, want_log, want_head) = sequential(&script, &seq_order).await;
        let answers: Vec<_> = order.iter().map(|cs| got[cs].clone()).collect();
        assert_eq!(answers, want, "seed {seed}");
        let log = r.meta().ref_log(Some("main"), None, 10_000).await.unwrap();
        assert_eq!(log_steps(&log), want_log, "seed {seed}");
        assert_eq!(
            r.meta().get_ref("main").await.unwrap(),
            want_head,
            "seed {seed}"
        );
    }
    assert!(conflicts > 5, "some lands conflicted ({conflicts})");
}

/// The batch replays into memory and stores everything with one metadata
/// write after its blobs (ADR 0043), not one write per replay.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_batch_stores_its_replays_in_one_metadata_write() {
    use Parent::*;
    let script = vec![
        spec(&[Base], &[("a", Some("a\n"))], "a"),
        spec(&[Base], &[("b", Some("b\n"))], "b"),
        spec(&[Script(1)], &[("b2", Some("b2\n"))], "b2"),
        spec(&[Base], &[("c", Some("c\n"))], "c"),
    ];
    let (r, gate) = gated_repo();
    let (base, ids) = build(&r, &script).await;
    let lands: Vec<_> = [0, 2, 3].iter().map(|&i| (ids[i], None)).collect();
    let (blocker, tasks) = queue_in_order(&r, &gate, base, &lands).await;
    let singles = gate.single_writes.load(Ordering::SeqCst);
    release(&gate);
    blocker.await.unwrap().unwrap();
    for t in tasks {
        assert!(matches!(
            t.await.unwrap().unwrap(),
            LandResponse::Landed { .. }
        ));
    }
    assert_eq!(gate.batch_writes.load(Ordering::SeqCst), 1);
    assert_eq!(gate.single_writes.load(Ordering::SeqCst), singles);
    let head = r.meta().get_ref("main").await.unwrap().unwrap();
    assert_stored(&r, head).await;
}

/// Every changeset in `head`'s history is stored with its root tree,
/// generation and skiplist rows, and every tree node under its root tree is
/// in the blob store itself (not only in a cache).
/// [`assert_stored`] for other test modules.
pub(crate) async fn assert_stored_pub(r: &Repo, head: ChangesetId) {
    assert_stored(r, head).await
}

async fn assert_stored(r: &Repo, head: ChangesetId) {
    use crate::derived::{DerivedKind, Generation, RootTree, Skiplist};
    let mut stack = vec![head];
    let mut seen = std::collections::HashSet::new();
    while let Some(id) = stack.pop() {
        if !seen.insert(id) {
            continue;
        }
        let cs = r.meta().get_changeset(&id).await.unwrap().expect("stored");
        for kind in [RootTree::NAME_STR, Generation::NAME, Skiplist::NAME] {
            assert!(
                r.meta().get_derived(kind, &id.0).await.unwrap().is_some(),
                "{kind} row of {id}"
            );
        }
        let mut trees = vec![r.root_tree(id).await.unwrap()];
        while let Some(t) = trees.pop() {
            let bytes = r.blobs().get(&t).await.unwrap().expect("tree stored");
            let node = leep_core::TreeNode::decode(&bytes).unwrap();
            for e in node.entries.values() {
                if let leep_core::TreeEntry::Dir { tree } = e {
                    trees.push(*tree);
                }
            }
        }
        stack.extend(cs.parents);
    }
}

/// What a store holds for `head`'s history: each changeset and its rows.
async fn stored_history(r: &Repo, head: ChangesetId) -> Vec<String> {
    use crate::derived::{DerivedKind, Generation, RootTree, Skiplist};
    let mut out = Vec::new();
    let mut stack = vec![head];
    let mut seen = std::collections::HashSet::new();
    while let Some(id) = stack.pop() {
        if !seen.insert(id) {
            continue;
        }
        let cs = r.meta().get_changeset(&id).await.unwrap().unwrap();
        let mut line = format!("{id} {:?}", cs.encode());
        for kind in [
            RootTree::NAME_STR,
            Generation::NAME,
            Skiplist::NAME,
            crate::REBASED_ORIGIN_KIND,
        ] {
            let v = r.meta().get_derived(kind, &id.0).await.unwrap();
            line.push_str(&format!(" {kind}={v:?}"));
        }
        out.push(line);
        stack.extend(cs.parents);
    }
    out.sort();
    out
}

/// Staged batches store byte for byte what lands replayed straight into the
/// stores, one at a time in the batches' order, store: the same changesets,
/// rows, trees, answers, ref log and head.
///
/// A shuffled prefix of the lands is queued behind a held head read, so
/// every seed makes at least one batch of several whatever the machine's
/// load (left to the scheduler, a loaded machine ran the lands one after
/// another and no batch formed). The rest arrive at once, free to join a
/// batch or not; the oracle replays whatever order the batches took.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn staged_batches_store_what_unstaged_lands_store() {
    for seed in 1..=20u64 {
        let mut rng = Rng(seed.wrapping_mul(0xA24B_AED4_963E_E407) | 1);
        let agents = 2 + rng.below(12);
        let mut script = Vec::new();
        let mut tips = Vec::new();
        for a in 0..agents {
            let mut parent = Parent::Base;
            for d in 0..1 + rng.below(3) {
                let path = match rng.below(5) {
                    0 => format!("shared/{}", rng.below(3)),
                    1 => format!("deep/{}/x/y/{a}", rng.below(2)),
                    _ => format!("own/{a}/{d}"),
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
        let held = shuffle_and_hold(&mut rng, &mut tips);
        let (r, gate) = gated_repo();
        let (base, ids) = build(&r, &script).await;
        let tip_ids: Vec<_> = tips.iter().map(|&i| ids[i]).collect();
        let got = land_partly_held(&r, &gate, base, &tip_ids, held, &vec![0; tips.len()]).await;
        let batches = r.land_queues.batches.lock().unwrap().clone();
        assert!(
            batches.iter().any(|b| b.len() >= held),
            "seed {seed}: the {held} held lands made one batch: {batches:?}"
        );
        let order: Vec<ChangesetId> = batches.into_iter().flatten().collect();

        let oracle = plain_repo();
        let (_, oids) = build(&oracle, &script).await;
        assert_eq!(oids, ids);
        let mut want = Vec::new();
        for cs in &order {
            want.push(outcome(&oracle.land_unstaged(*cs, "main", None).await));
        }
        let answers: Vec<_> = order.iter().map(|cs| got[cs].clone()).collect();
        assert_eq!(answers, want, "seed {seed}");
        let head = r.meta().get_ref("main").await.unwrap().unwrap();
        assert_eq!(
            Some(head),
            oracle.meta().get_ref("main").await.unwrap(),
            "seed {seed}"
        );
        assert_eq!(
            log_steps(&r.meta().ref_log(Some("main"), None, 10_000).await.unwrap()),
            log_steps(
                &oracle
                    .meta()
                    .ref_log(Some("main"), None, 10_000)
                    .await
                    .unwrap()
            ),
            "seed {seed}"
        );
        assert_eq!(
            stored_history(&r, head).await,
            stored_history(&oracle, head).await,
            "seed {seed}"
        );
        assert_stored(&r, head).await;
    }
}

/// Blob writes that fail while armed.
struct FailingBlobs {
    inner: MemoryBlobStore,
    failures: AtomicUsize,
}

#[async_trait]
impl leep_core::BlobStore for FailingBlobs {
    async fn put_with_hash(&self, hash: Hash, data: Bytes) -> Result<()> {
        let left = self.failures.load(Ordering::SeqCst);
        if left > 0 {
            self.failures.store(left - 1, Ordering::SeqCst);
            return Err(leep_core::Error::Storage("injected".into()));
        }
        self.inner.put_with_hash(hash, data).await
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

/// A batch whose objects cannot be stored never moves the ref: the failure
/// counts as a failed commit, so the batch is redone from a fresh read and
/// lands once storing works, or answers the error after three failures with
/// the ref and the changesets untouched. A batch that only conflicts stores
/// no changeset.
#[tokio::test]
async fn a_batch_that_cannot_store_its_replays_moves_nothing() {
    use Parent::*;
    let script = vec![
        spec(&[Base], &[("a", Some("a\n"))], "a"),
        spec(&[Base], &[("b", Some("b\n"))], "b"),
        spec(&[Base], &[("a", Some("other\n"))], "conflicts with a"),
    ];
    let blobs = Arc::new(FailingBlobs {
        inner: MemoryBlobStore::new(),
        failures: AtomicUsize::new(0),
    });
    let meta = Arc::new(MemoryMetaStore::new());
    let r = Repo::new(blobs.clone(), meta.clone());
    let (base, ids) = build(&r, &script).await;
    r.land(ids[0], "main").await.unwrap();
    let after_a = r.meta().get_ref("main").await.unwrap();
    let stored = meta.list_changesets(None, 1000).await.unwrap().len();

    // Every attempt fails: the error is answered and nothing moved or stored.
    blobs.failures.store(usize::MAX, Ordering::SeqCst);
    let err = r.land(ids[1], "main").await.unwrap_err();
    assert!(matches!(err, leep_core::Error::Storage(_)), "{err}");
    assert_eq!(r.meta().get_ref("main").await.unwrap(), after_a);
    assert_eq!(
        meta.list_changesets(None, 1000).await.unwrap().len(),
        stored
    );

    // One failure: the batch is redone and lands.
    blobs.failures.store(1, Ordering::SeqCst);
    let resp = r.land(ids[1], "main").await.unwrap();
    let LandResponse::Landed {
        landed,
        rebased: true,
        attempts: 2,
    } = resp
    else {
        panic!("{resp:?}");
    };
    assert_eq!(r.meta().get_ref("main").await.unwrap(), Some(landed));
    assert_stored(&r, landed).await;
    let log = r.meta().ref_log(Some("main"), None, 10).await.unwrap();
    assert_eq!(log.len(), 3, "base, a and b, each once");

    // A conflict stores no changeset.
    let stored = meta.list_changesets(None, 1000).await.unwrap().len();
    let resp = r.land(ids[2], "main").await.unwrap();
    assert!(matches!(resp, LandResponse::Conflicts { .. }), "{resp:?}");
    assert_eq!(
        meta.list_changesets(None, 1000).await.unwrap().len(),
        stored
    );
    assert!(r.is_ancestor(base, landed).await.unwrap());
}

/// [`queue_in_order`] for lands that carry land ids.
async fn queue_keyed(
    r: &Repo,
    gate: &Gate,
    base: ChangesetId,
    lands: &[(ChangesetId, Option<leep_core::LandId>)],
) -> (Pending, Vec<Pending>) {
    whole_batches(r);
    // A leader still finishing an earlier land could take the blocker
    // onto that land's head without reading the ref (ADR 0072).
    wait_for(|| r.land_queues.idle("main")).await;
    gate.reads.send_replace(false);
    let blocker = {
        let r = r.clone();
        tokio::spawn(async move { r.land(base, "main").await })
    };
    wait_for(|| gate.waiting_reads.load(Ordering::SeqCst) == 1).await;
    let mut tasks = Vec::new();
    for (i, (cs, id)) in lands.iter().cloned().enumerate() {
        let r2 = r.clone();
        tasks.push(tokio::spawn(async move {
            r2.land_keyed(cs, "main", None, true, id).await
        }));
        wait_for(|| r.land_queues.pending("main") == i + 1).await;
    }
    (blocker, tasks)
}

/// Land ids in one batch (ADR 0057): a duplicate of a land earlier in the
/// batch is answered with that land's result once the batch commits, an id
/// reused for another changeset is refused, an id recorded by an earlier
/// batch answers with its result, and none of it touches the other lands.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn land_ids_in_a_batch_are_settled_per_land() {
    use leep_core::LandId;
    use Parent::*;
    let script = vec![
        spec(&[Base], &[("u/1", Some("1\n"))], "u1"), // 0
        spec(&[Base], &[("x", Some("x\n"))], "x"),    // 1: keyed
        spec(&[Base], &[("u/2", Some("2\n"))], "u2"), // 2
        spec(&[Base], &[("y", Some("y\n"))], "y"),    // 3: reuses x's id
        spec(&[Base], &[("u/3", Some("3\n"))], "u3"), // 4
        spec(&[Base], &[("k", Some("k\n"))], "k"),    // 5: landed before
        spec(&[Base], &[("u/4", Some("4\n"))], "u4"), // 6
    ];
    let (r, gate) = gated_repo();
    let (_, ids) = build(&r, &script).await;
    let key = |n: u8| Some(LandId::from_bytes(&[n; 16]).unwrap());
    let earlier = r
        .land_keyed(ids[5], "main", None, true, key(5))
        .await
        .unwrap();
    let base = r.meta().get_ref("main").await.unwrap().unwrap();
    let lands = vec![
        (ids[0], None),
        (ids[1], key(1)),
        (ids[2], None),
        (ids[1], key(1)), // duplicate in the batch
        (ids[3], key(1)), // id reused for another changeset
        (ids[4], key(9)),
        (ids[5], key(5)), // recorded by an earlier batch
        (ids[6], None),
    ];
    let (blocker, tasks) = queue_keyed(&r, &gate, base, &lands).await;
    release(&gate);
    blocker.await.unwrap().unwrap();
    let mut results = Vec::new();
    for t in tasks {
        results.push(t.await.unwrap());
    }
    let landed = |i: usize| match &results[i] {
        Ok(LandResponse::Landed { landed, .. }) => *landed,
        other => panic!("land {i}: {other:?}"),
    };
    for i in [0, 2, 5, 7] {
        landed(i);
    }
    assert_eq!(
        landed(1),
        landed(3),
        "the duplicate gets the original's copy"
    );
    assert!(
        matches!(
            &results[4],
            Err(e @ leep_core::Error::LandIdReused { refusal, .. })
                if refusal.changeset == ids[1] && e.to_string().contains("land id")
        ),
        "{:?}",
        results[4]
    );
    match (&earlier, &results[6]) {
        (LandResponse::Landed { landed: a, .. }, Ok(LandResponse::Landed { landed: b, .. })) => {
            assert_eq!(a, b)
        }
        other => panic!("{other:?}"),
    }
    let batches = r.land_queues.batches.lock().unwrap().clone();
    assert_eq!(batches.last().unwrap().len(), lands.len(), "one batch");
    let log = r.meta().ref_log(Some("main"), None, 100).await.unwrap();
    let moves = log.iter().filter(|e| e.seq > 2).count();
    assert_eq!(moves, 5, "u1, x, u2, u3 (keyed 9), u4: one move each");
    let found = r
        .meta()
        .find_lands("main", &[key(1).unwrap(), key(9).unwrap()])
        .await
        .unwrap();
    assert_eq!(found[0].unwrap().landed, landed(1));
    assert_eq!(found[1].unwrap().landed, landed(5));
}

/// A batch whose swap hits a land id another server recorded after the
/// batch's lookup (that server landed it and the ref was then moved back):
/// the swap applies nothing, the batch is redone like a lost race, and the
/// keyed land gets the recorded result while the others land.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_land_id_recorded_after_the_lookup_redoes_the_batch() {
    use leep_core::{LandId, LandKey};
    use Parent::*;
    let script = vec![
        spec(&[Base], &[("u/1", Some("1\n"))], "u1"),
        spec(&[Base], &[("x", Some("x\n"))], "x"),
        spec(&[Base], &[("u/2", Some("2\n"))], "u2"),
    ];
    let (r, gate) = gated_repo();
    let (base, ids) = build(&r, &script).await;
    let id = LandId::from_bytes(&[3; 16]).unwrap();
    // Another server lands x under the same id, then the ref is undone.
    gate.intruder_moves.lock().unwrap().extend([
        (
            Some(base),
            Some(ids[1]),
            RefUpdateContext::new("land").land(Some(LandKey {
                id: id.clone(),
                changeset: ids[1],
            })),
        ),
        (Some(ids[1]), Some(base), RefUpdateContext::new("undo")),
    ]);
    let lands = vec![(ids[0], None), (ids[1], Some(id)), (ids[2], None)];
    let (blocker, tasks) = queue_keyed(&r, &gate, base, &lands).await;
    release(&gate);
    blocker.await.unwrap().unwrap();
    let mut results = Vec::new();
    for t in tasks {
        results.push(t.await.unwrap().unwrap());
    }
    assert_eq!(
        results[1],
        LandResponse::Landed {
            landed: ids[1],
            rebased: false,
            attempts: 2
        },
        "the other server's result"
    );
    for i in [0, 2] {
        assert!(matches!(results[i], LandResponse::Landed { .. }), "{i}");
    }
    assert_eq!(gate.chain_calls.load(Ordering::SeqCst), 2, "redone once");
    let log = r.meta().ref_log(Some("main"), None, 100).await.unwrap();
    let lands_of_x = log
        .iter()
        .filter(|e| e.message.as_deref() == Some(&format!("landed {}", ids[1])))
        .count();
    assert_eq!(lands_of_x, 0, "the batch never moved the ref for x");
}

/// A land id lookup that fails holds back only the keyed lands, which go in
/// the next attempt; one that keeps failing fails only them.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_failed_land_id_lookup_holds_back_only_keyed_lands() {
    use leep_core::LandId;
    use Parent::*;
    for (fails, keyed_ok) in [(1, true), (100, false)] {
        let script = vec![
            spec(&[Base], &[("u/1", Some("1\n"))], "u1"),
            spec(&[Base], &[("x", Some("x\n"))], "x"),
            spec(&[Base], &[("u/2", Some("2\n"))], "u2"),
        ];
        let (r, gate) = gated_repo();
        let (base, ids) = build(&r, &script).await;
        gate.find_fails.store(fails, Ordering::SeqCst);
        let id = Some(LandId::from_bytes(&[4; 16]).unwrap());
        let lands = vec![(ids[0], None), (ids[1], id), (ids[2], None)];
        let (blocker, tasks) = queue_keyed(&r, &gate, base, &lands).await;
        release(&gate);
        blocker.await.unwrap().unwrap();
        let mut results = Vec::new();
        for t in tasks {
            results.push(t.await.unwrap());
        }
        for i in [0, 2] {
            assert!(
                matches!(results[i], Ok(LandResponse::Landed { .. })),
                "{fails}: {i}: {:?}",
                results[i]
            );
        }
        if keyed_ok {
            assert!(
                matches!(results[1], Ok(LandResponse::Landed { .. })),
                "{:?}",
                results[1]
            );
        } else {
            assert!(
                matches!(&results[1], Err(leep_core::Error::Storage(m)) if m.contains("find_lands")),
                "{:?}",
                results[1]
            );
        }
    }
}

/// Changesets whose lands conflict on `x` while `y` merges into new text:
/// 0 is the fork, 1 lands on it, 2 conflicts with 1, and 3 lands cleanly.
fn clean_merge_script() -> Vec<Spec> {
    use Parent::*;
    vec![
        spec(
            &[Base],
            &[("x", Some("x\n")), ("y", Some("a\nb\nc\nd\ne\n"))],
            "fork",
        ),
        spec(
            &[Script(0)],
            &[("x", Some("1\n")), ("y", Some("A\nb\nc\nd\ne\n"))],
            "ours",
        ),
        spec(
            &[Script(0)],
            &[("x", Some("2\n")), ("y", Some("a\nb\nc\nd\nE\n"))],
            "theirs",
        ),
        spec(&[Script(0)], &[("z", Some("z\n"))], "unrelated"),
    ]
}

/// Every blob a conflict answer names in `clean` is in the blob store, and
/// `y` is the server's merged text, which no client uploaded.
async fn assert_clean_stored(r: &Repo, resp: &Result<LandResponse>) {
    let Ok(LandResponse::Conflicts {
        conflicts, clean, ..
    }) = resp
    else {
        panic!("expected conflicts: {resp:?}");
    };
    assert_eq!(conflicts.len(), 1, "{conflicts:?}");
    let y = RepoPath::new("y").unwrap();
    let Some(FileChange::Modify { content, .. }) = clean.get(&y) else {
        panic!("y merged cleanly: {clean:?}");
    };
    assert_eq!(
        r.blobs().get(content).await.unwrap().as_deref(),
        Some(&b"A\nb\nc\nd\nE\n"[..])
    );
    for change in clean.values() {
        if let FileChange::Modify { content, .. } = change {
            assert!(r.blobs().contains(content).await.unwrap(), "{content}");
        }
    }
}

/// A land answered with conflicts moves nothing, so its batch never stores
/// its staging; the merged text its `clean` changes name is stored anyway.
#[tokio::test]
async fn a_lone_conflicting_land_stores_its_clean_blobs() {
    let r = plain_repo();
    let (_, ids) = build(&r, &clean_merge_script()).await;
    r.land(ids[0], "main").await.unwrap();
    r.land(ids[1], "main").await.unwrap();
    let head = r.meta().get_ref("main").await.unwrap();
    let resp = r.land(ids[2], "main").await;
    assert_clean_stored(&r, &resp).await;
    assert_eq!(r.meta().get_ref("main").await.unwrap(), head);
}

/// In a batch, a conflict answered before any move and one answered after
/// the batch's move both name only stored blobs.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_conflict_in_a_batch_names_only_stored_blobs() {
    for conflict_first in [true, false] {
        let (r, gate) = gated_repo();
        let (_, ids) = build(&r, &clean_merge_script()).await;
        r.land(ids[0], "main").await.unwrap();
        r.land(ids[1], "main").await.unwrap();
        let head = r.meta().get_ref("main").await.unwrap().unwrap();
        let lands = if conflict_first {
            vec![(ids[2], None), (ids[3], None)]
        } else {
            vec![(ids[3], None), (ids[2], None)]
        };
        let (blocker, tasks) = queue_in_order(&r, &gate, head, &lands).await;
        release(&gate);
        blocker.await.unwrap().unwrap();
        let mut results = Vec::new();
        for t in tasks {
            results.push(t.await.unwrap());
        }
        let (conflict, landed) = if conflict_first {
            (&results[0], &results[1])
        } else {
            (&results[1], &results[0])
        };
        assert_clean_stored(&r, conflict).await;
        let Ok(LandResponse::Landed { landed, .. }) = landed else {
            panic!("{conflict_first}: {landed:?}");
        };
        assert_eq!(r.meta().get_ref("main").await.unwrap(), Some(*landed));
        let batches = r.land_queues.batches.lock().unwrap().clone();
        assert_eq!(batches.last().unwrap().len(), 2, "one batch");
    }
}

/// A conflict whose merged text cannot be stored is answered with the
/// error and moves nothing; the retry stores it and answers the conflict.
#[tokio::test]
async fn a_conflict_whose_clean_blobs_cannot_be_stored_answers_the_error() {
    let blobs = Arc::new(FailingBlobs {
        inner: MemoryBlobStore::new(),
        failures: AtomicUsize::new(0),
    });
    let r = Repo::new(blobs.clone(), Arc::new(MemoryMetaStore::new()));
    let (_, ids) = build(&r, &clean_merge_script()).await;
    r.land(ids[0], "main").await.unwrap();
    r.land(ids[1], "main").await.unwrap();
    let head = r.meta().get_ref("main").await.unwrap();
    let log = r
        .meta()
        .ref_log(Some("main"), None, 100)
        .await
        .unwrap()
        .len();

    blobs.failures.store(1, Ordering::SeqCst);
    let err = r.land(ids[2], "main").await.unwrap_err();
    assert!(matches!(err, leep_core::Error::Storage(_)), "{err}");
    assert_eq!(
        blobs.failures.load(Ordering::SeqCst),
        0,
        "the write was tried"
    );
    assert_eq!(r.meta().get_ref("main").await.unwrap(), head);
    assert_eq!(
        r.meta()
            .ref_log(Some("main"), None, 100)
            .await
            .unwrap()
            .len(),
        log
    );

    let resp = r.land(ids[2], "main").await;
    assert_clean_stored(&r, &resp).await;
    assert_eq!(r.meta().get_ref("main").await.unwrap(), head);
}

/// Blob reads counted by kind, for the batch's warm-up (ADR 0068).
#[derive(Default)]
struct CountingBlobs {
    inner: MemoryBlobStore,
    gets: AtomicUsize,
    get_stored: AtomicUsize,
    contains: AtomicUsize,
    contains_many: AtomicUsize,
}

#[async_trait]
impl leep_core::BlobStore for CountingBlobs {
    async fn put_with_hash(&self, hash: Hash, data: Bytes) -> Result<()> {
        self.inner.put_with_hash(hash, data).await
    }
    async fn get(&self, hash: &Hash) -> Result<Option<Bytes>> {
        self.gets.fetch_add(1, Ordering::SeqCst);
        self.inner.get(hash).await
    }
    async fn get_stored(&self, hash: &Hash) -> Result<Option<Bytes>> {
        self.get_stored.fetch_add(1, Ordering::SeqCst);
        self.inner.get_stored(hash).await
    }
    async fn contains(&self, hash: &Hash) -> Result<bool> {
        self.contains.fetch_add(1, Ordering::SeqCst);
        self.inner.contains(hash).await
    }
    async fn contains_many(&self, hashes: &[Hash]) -> Result<Vec<bool>> {
        self.contains_many.fetch_add(1, Ordering::SeqCst);
        self.inner.contains_many(hashes).await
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

/// A batch of fast copies asks the store whether their contents exist once,
/// in the prefetch, instead of reading every content of every copy (ADR
/// 0068); a content that is gone is still found missing, and only that
/// land fails.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_batch_asks_for_its_copies_contents_once_and_still_finds_one_missing() {
    let gate = Gate::new();
    let blobs = Arc::new(CountingBlobs::default());
    let r = Repo::new(blobs.clone(), gate.clone());
    let script: Vec<Spec> = (0..8)
        .map(|i| {
            spec(
                &[Parent::Base],
                &[
                    (&format!("d{i}/a.txt"), Some(&format!("a {i}\n"))),
                    (&format!("d{i}/b.txt"), Some(&format!("b {i}\n"))),
                ],
                &format!("c{i}"),
            )
        })
        .collect();
    let (base, ids) = build(&r, &script).await;
    // One content of the last changeset vanishes before the land.
    let gone = Hash::of_blob(b"b 7\n");
    leep_core::BlobStore::delete(&blobs.inner, &gone)
        .await
        .unwrap();
    let lands: Vec<(ChangesetId, Option<&'static str>)> =
        ids.iter().map(|id| (*id, None)).collect();
    let (blocker, tasks) = queue_in_order(&r, &gate, base, &lands).await;
    for c in [
        &blobs.gets,
        &blobs.get_stored,
        &blobs.contains,
        &blobs.contains_many,
    ] {
        c.store(0, Ordering::SeqCst);
    }
    release(&gate);
    blocker.await.unwrap().unwrap();
    let mut answers = Vec::new();
    for t in tasks {
        answers.push(t.await.unwrap());
    }
    for a in &answers[..7] {
        assert!(
            matches!(a, Ok(LandResponse::Landed { .. })),
            "{}",
            outcome(a)
        );
    }
    let last = outcome(&answers[7]);
    assert!(last.contains("missing blob"), "{last}");
    // No content read back, but the one the prefetch did not find, which
    // is looked up exactly (ADR 0070) before its land is refused.
    assert_eq!(
        blobs.get_stored.load(Ordering::SeqCst),
        1,
        "only the missing content read back"
    );
    // The prefetch's batch, and the one content it did not find, asked
    // again by its copy.
    let many = blobs.contains_many.load(Ordering::SeqCst);
    assert!(many <= 2, "{many} contains_many calls");
    let head = r.meta().get_ref("main").await.unwrap().unwrap();
    let root = r.read_tree(r.root_tree(head).await.unwrap()).await.unwrap();
    for i in 0..7 {
        assert!(root.entries.contains_key(&format!("d{i}")), "d{i} landed");
    }
    assert!(!root.entries.contains_key("d7"));
}

/// A history of `len` changesets on `main` from `base`, with a merge of a
/// one-changeset side branch every `merge_every` (0: linear).
pub(crate) async fn long_history(r: &Repo, len: usize, merge_every: usize) -> ChangesetId {
    let mut head = r.meta().get_ref("main").await.unwrap().unwrap();
    for n in 0..len {
        let file = format!("h/{}", n % 13);
        let body = format!("{n}\n");
        head = if merge_every > 0 && n % merge_every == merge_every - 1 {
            let side = make(
                r,
                &[head],
                &[(format!("s/{n}"), Some("s\n".into()))],
                "side",
            )
            .await;
            let main = make(r, &[head], &[(file, Some(body))], "main").await;
            make(r, &[main, side], &[], "merge").await
        } else {
            make(r, &[head], &[(file, Some(body))], "c").await
        };
    }
    let old = r.meta().get_ref("main").await.unwrap();
    assert!(r.meta().cas_ref("main", old, Some(head)).await.unwrap());
    head
}

/// The skiplist of `id` by definition: its first-parent ancestors 1, 2, 4,
/// ... steps up, with their generations, walked one parent at a time.
async fn naive_skiplist(r: &Repo, id: ChangesetId) -> Vec<crate::derived::SkipEntry> {
    let mut chain = Vec::new();
    let mut cur = id;
    while let Some(&p) = r.get_changeset(cur).await.unwrap().parents.first() {
        chain.push(p);
        cur = p;
    }
    let mut list = Vec::new();
    let mut d = 1;
    while d <= chain.len() {
        let id = chain[d - 1];
        list.push(crate::derived::SkipEntry {
            id,
            generation: r.generation(id).await.unwrap(),
        });
        d *= 2;
    }
    list
}

/// Land, in one batch on a new process over `gate`'s store, `count`
/// changesets made on the head (and a stack of two), and return the
/// skiplist reads the batch made and the changesets now on `main`'s
/// first-parent chain above `head`, newest first.
async fn land_on_history(
    r: &Repo,
    gate: &Arc<Gate>,
    head: ChangesetId,
    count: usize,
) -> (usize, Vec<ChangesetId>) {
    let mut lands = Vec::new();
    for i in 0..count {
        let file = format!("n/{i}");
        lands.push((
            make(r, &[head], &[(file, Some(format!("{i}\n")))], "n").await,
            None,
        ));
    }
    let lower = make(r, &[head], &[("stack/1".into(), Some("1\n".into()))], "s1").await;
    let upper = make(r, &[lower], &[("stack/2".into(), Some("2\n".into()))], "s2").await;
    lands.push((upper, None));
    // A new process: nothing cached.
    let fresh = Repo::new(r.blobs().clone(), gate.clone());
    let (blocker, tasks) = queue_in_order(&fresh, gate, head, &lands).await;
    gate.skiplist_reads.store(0, Ordering::SeqCst);
    release(gate);
    blocker.await.unwrap().unwrap();
    for t in tasks {
        assert!(matches!(
            t.await.unwrap().unwrap(),
            LandResponse::Landed { .. }
        ));
    }
    let reads = gate.skiplist_reads.load(Ordering::SeqCst);
    let batches = fresh.land_queues.batches.lock().unwrap().clone();
    assert_eq!(batches.len(), 2, "the lands made one batch: {batches:?}");
    let mut above = Vec::new();
    let mut cur = r.meta().get_ref("main").await.unwrap().unwrap();
    while cur != head {
        above.push(cur);
        cur = r.get_changeset(cur).await.unwrap().parents[0];
    }
    assert_eq!(above.len(), count + 2);
    (reads, above)
}

/// The skiplists of a batch's copies, built from rows the batch read a
/// level at a time (ADR 0079), are those of the definition, byte for byte,
/// over linear histories and histories with merges; and so are the rows of
/// the history itself.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn copies_skiplists_match_the_definition() {
    for merge_every in [0, 5] {
        let (r, gate) = gated_repo();
        build(&r, &[]).await;
        let head = long_history(&r, 300, merge_every).await;
        let (_, above) = land_on_history(&r, &gate, head, 12).await;
        let mut cur = Some(above[0]);
        let mut checked = 0;
        while let Some(id) = cur {
            let row = r.meta().get_derived(SKIPLIST, &id.0).await.unwrap();
            let want = Skiplist::encode(&naive_skiplist(&r, id).await);
            assert_eq!(
                row,
                Some(want),
                "skiplist of {id} (merges every {merge_every})"
            );
            checked += 1;
            cur = r.get_changeset(id).await.unwrap().parents.first().copied();
        }
        assert!(checked > 300);
    }
}

/// A batch on a deep history reads the rows its copies' skiplists are
/// built from a level at a time, so its skiplist reads grow with the
/// levels, not with the copies times the levels as when every copy read
/// its own chain one row after another.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_batch_on_a_deep_history_reads_skiplists_a_level_at_a_time() {
    let (r, gate) = gated_repo();
    build(&r, &[]).await;
    let head = long_history(&r, 4096, 0).await;
    let copies = 32;
    let (reads, above) = land_on_history(&r, &gate, head, copies).await;
    for id in above {
        let row = r.meta().get_derived(SKIPLIST, &id.0).await.unwrap();
        assert_eq!(row, Some(Skiplist::encode(&naive_skiplist(&r, id).await)));
    }
    // 13 levels at a depth of 4,097, read once for the blocking land's
    // batch and once for the copies' (264 reads when each copy read its own
    // chain), and a few for ancestry checks.
    assert!(
        reads <= 2 * 13 + 4,
        "{reads} skiplist reads for {copies} copies"
    );
}

/// A land to queue: its changeset, who runs it, and its land id.
pub(crate) type FactsLand = (ChangesetId, Option<&'static str>, Option<LandId>);

/// Lands of `ids` by nobody, with no land id.
fn unkeyed(ids: &[ChangesetId]) -> Vec<FactsLand> {
    ids.iter().map(|&id| (id, None, None)).collect()
}

/// Queue `lands` behind a held head read, as [`queue_in_order`] does, each
/// asking for the facts its hooks reuse.
pub(crate) async fn queue_with_facts(
    r: &Repo,
    gate: &Gate,
    base: ChangesetId,
    lands: &[FactsLand],
) -> (
    Pending,
    Vec<tokio::task::JoinHandle<(Result<LandResponse>, crate::LandFacts)>>,
) {
    whole_batches(r);
    wait_for(|| r.land_queues.idle("main")).await;
    gate.reads.send_replace(false);
    let blocker = {
        let r = r.clone();
        tokio::spawn(async move { r.land(base, "main").await })
    };
    wait_for(|| gate.waiting_reads.load(Ordering::SeqCst) == 1).await;
    let mut tasks = Vec::new();
    for (i, (cs, actor, id)) in lands.iter().cloned().enumerate() {
        let r2 = r.clone();
        tasks.push(tokio::spawn(async move {
            r2.land_keyed_facts(cs, "main", actor, true, id).await
        }));
        wait_for(|| r.land_queues.pending("main") == i + 1).await;
    }
    (blocker, tasks)
}

/// In one batch, each land's facts name the head its own move started
/// from: the base for the first, the land before it for each later one. A
/// land already on the ref moved nothing and names none.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn each_land_of_a_batch_names_the_head_its_own_move_started_from() {
    use Parent::*;
    let script = vec![
        spec(&[Base], &[("a", Some("a\n"))], "a"),
        spec(&[Base], &[("b", Some("b\n"))], "b"),
        spec(&[Base], &[("c", Some("c\n"))], "c"),
    ];
    let (r, gate) = gated_repo();
    let (base, ids) = build(&r, &script).await;
    let order = [ids[0], ids[1], ids[2], ids[0]];
    let (blocker, tasks) = queue_with_facts(&r, &gate, base, &unkeyed(&order)).await;
    release(&gate);
    blocker.await.unwrap().unwrap();
    let mut got = Vec::new();
    for t in tasks {
        let (resp, facts) = t.await.unwrap();
        let LandResponse::Landed { landed, .. } = resp.unwrap() else {
            panic!("conflicts")
        };
        got.push((landed, facts));
    }
    let batches = r.land_queues.batches.lock().unwrap().clone();
    assert_eq!(batches, vec![vec![base], order.to_vec()], "one batch");
    assert_eq!(got[0].1.before, Some(Some(base)));
    assert_eq!(got[1].1.before, Some(Some(got[0].0)));
    assert_eq!(got[2].1.before, Some(Some(got[1].0)));
    assert_eq!(got[3].1.before, None, "already landed: no move");
    for (_, facts) in &got {
        assert_eq!(facts.session, Some(None), "read, and names no session");
    }
    // Each head named is where the ref log says that move started.
    let log = r.meta().ref_log(Some("main"), None, 100).await.unwrap();
    for (landed, facts) in &got[..3] {
        let e = log.iter().find(|e| e.new == Some(*landed)).unwrap();
        assert_eq!(Some(e.old), facts.before);
    }
}

/// A batch that loses its swap to another server and is redone names the
/// heads of the attempt that moved the ref, not of the one that lost.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_redone_batch_names_the_heads_of_the_attempt_that_moved() {
    use Parent::*;
    let script = vec![
        spec(&[Base], &[("a", Some("a\n"))], "a"),
        spec(&[Base], &[("c", Some("c\n"))], "c"),
        // Written by the other server.
        spec(&[Base], &[("other", Some("o\n"))], "other"),
    ];
    let (r, gate) = gated_repo();
    let (base, ids) = build(&r, &script).await;
    let (blocker, tasks) = queue_with_facts(&r, &gate, base, &unkeyed(&ids[..2])).await;
    *gate.intruder.lock().unwrap() = Some((Some(base), ids[2]));
    release(&gate);
    blocker.await.unwrap().unwrap();
    let mut got = Vec::new();
    for t in tasks {
        let (resp, facts) = t.await.unwrap();
        let LandResponse::Landed {
            landed, attempts, ..
        } = resp.unwrap()
        else {
            panic!("conflicts")
        };
        assert_eq!(attempts, 2, "the batch was redone once");
        got.push((landed, facts.before));
    }
    assert_eq!(got[0].1, Some(Some(ids[2])), "the other server's head");
    assert_eq!(got[1].1, Some(Some(got[0].0)));
}

/// A land redone after losing its swap reports what the attempt that
/// answered left out, not the earlier one's: here the first attempt
/// replays a pick of `a`, the other server lands `a` before the swap, and
/// the second attempt leaves the pick out (ADR 0135).
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_redone_land_reports_what_its_last_attempt_left_out() {
    use leep_core::api::{LandSkip, LandSkipReason, RebaseResponse};
    use Parent::*;
    let script = vec![
        spec(&[Base], &[("y", Some("y\n"))], "y"),
        spec(&[Script(0)], &[("base.txt", Some("A\n"))], "a"),
    ];
    let (r, gate) = gated_repo();
    let (base, ids) = build(&r, &script).await;
    let (y, a) = (ids[0], ids[1]);
    r.land(y, "main").await.unwrap();
    let RebaseResponse::Rebased { id: c } = r.rebase(a, base).await.unwrap() else {
        panic!("conflicts")
    };
    let (blocker, tasks) = queue_with_facts(&r, &gate, base, &unkeyed(&[c])).await;
    // The other server lands `a` just before the first attempt's swap.
    *gate.intruder.lock().unwrap() = Some((Some(y), a));
    release(&gate);
    blocker.await.unwrap().unwrap();
    let (resp, facts) = tasks.into_iter().next().unwrap().await.unwrap();
    let LandResponse::Landed {
        landed, attempts, ..
    } = resp.unwrap()
    else {
        panic!("conflicts")
    };
    assert_eq!(attempts, 2, "redone once");
    assert_eq!(landed, a, "nothing new: the ref stays on `a`");
    assert_eq!(facts.moved, Some(false));
    assert_eq!(
        facts.skipped,
        Some(vec![LandSkip {
            changeset: c,
            reason: LandSkipReason::OriginalInHistory,
            evidence: Some(a),
        }])
    );
}

/// A keyed land held back by a failed land id lookup stays in its batch and
/// replays in the next attempt, so it goes before the lands this attempt
/// hands back: one that arrived before it was passed over (ADR 0157, item
/// 4). k lost before, so under contention it goes first; a needs no merge;
/// e builds on an unlanded changeset, so it needs one, and is handed back
/// when the batch closes early after a.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_held_keyed_land_passes_over_a_land_handed_back() {
    use leep_core::LandId;
    use Parent::*;
    let script = vec![
        spec(&[Base], &[("a", Some("a\n"))], "a"),
        spec(&[Base], &[("p", Some("p\n"))], "p"),
        spec(&[Script(1)], &[("e", Some("e\n"))], "e"),
        spec(&[Base], &[("k", Some("k\n"))], "k"),
    ];
    let (r, gate) = gated_repo();
    let (base, ids) = build(&r, &script).await;
    let (a, e, k) = (ids[0], ids[2], ids[3]);
    r.land_queues
        .no_pipeline
        .store(true, std::sync::atomic::Ordering::Relaxed);
    r.land_queues.contend("main");
    let k_cs = r.meta().get_changeset(&k).await.unwrap().unwrap();
    r.land_queues
        .lose("main", &crate::land_order::Hint::of(&k_cs).unwrap());
    gate.find_fails.store(1, Ordering::SeqCst);
    let id = Some(LandId::from_bytes(&[5; 16]).unwrap());
    let lands = vec![(a, None), (e, None), (k, id)];
    let (blocker, tasks) = queue_keyed(&r, &gate, base, &lands).await;
    r.land_queues
        .replay_limit_us
        .store(1, std::sync::atomic::Ordering::Relaxed);
    gate.swaps.send_replace(false);
    release(&gate);
    blocker.await.unwrap().unwrap();
    wait_for(|| gate.waiting_swaps.load(Ordering::SeqCst) == 1).await;
    assert_eq!(
        r.land_queues.passes("main"),
        vec![(e, 1)],
        "e was passed over by k"
    );
    gate.swaps.send_replace(true);
    for t in tasks {
        let got = t.await.unwrap();
        assert!(matches!(got, Ok(LandResponse::Landed { .. })), "{got:?}");
    }
}
