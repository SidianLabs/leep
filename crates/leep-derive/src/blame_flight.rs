//! Blames that outlive their request (ADR 0078).
//!
//! A blame of a file changed thousands of times can take longer than the
//! server's request timeout, which drops the handler; if the blame ran in
//! the handler, every retry started again from nothing and timed out again.
//! So a blame runs on its own task, joined by every request for the same
//! blame while it runs, and finishes (caching its answer) whether or not
//! anyone still waits for it.

use std::any::Any;
use std::collections::HashMap;
use std::future::Future;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::task::Poll;

use leep_core::{ChangesetId, Error, RepoPath, Result};
use tokio::sync::{watch, Notify, OwnedSemaphorePermit, Semaphore};

use crate::blame::Blamed;
use crate::Repo;

/// Something a detached blame keeps until it ends, such as the request's
/// read-class permit (ADR 0074): a blame that outlives its request still
/// counts against the class, so it cannot bypass load shedding.
pub type BlameHold = Box<dyn Any + Send + Sync>;

/// A [`BlameHold`] that can give what it holds back before it is dropped,
/// for a holder that has other handles on it (a request's own permit
/// stays held until its response ends): a blame calls it when it starts to
/// wait for memory, and a request when it joins a blame already running
/// (ADR 0065). Dropping it gives nothing back by itself.
pub struct GiveBack(Box<dyn Fn() + Send + Sync>);

impl GiveBack {
    pub fn new(f: impl Fn() + Send + Sync + 'static) -> Self {
        GiveBack(Box::new(f))
    }
}

/// Give `hold` back now, as far as it can be, and drop it.
fn give_back(hold: BlameHold) {
    if let Some(g) = hold.downcast_ref::<GiveBack>() {
        (g.0)();
    }
}

/// A blame's answer, shared by everyone waiting for it.
type Outcome = std::result::Result<Arc<Blamed>, Arc<Error>>;

/// One blame: its changeset, its path, and whether it is bounded (ADR
/// 0058), whose answer may be incomplete where an unbounded one is not.
type Key = (ChangesetId, RepoPath, bool);

/// A running blame: its answer when it comes, and who waits for it.
type Flight = (watch::Receiver<Option<Outcome>>, Arc<Waiters>);

/// The blames running detached in this process, shared by clones of a
/// [`Repo`].
pub(crate) struct BlameFlights {
    running: Mutex<HashMap<Key, Flight>>,
    /// Detached blames at once, at most. On a server each also holds a
    /// read-class permit, which bounds them more tightly; this bounds them
    /// where the class is off, and for embedders without classes.
    slots: Arc<Semaphore>,
    /// Requests that joined a running blame.
    joins: AtomicUsize,
}

impl BlameFlights {
    pub(crate) fn new(slots: usize) -> Self {
        BlameFlights {
            running: Mutex::default(),
            slots: Arc::new(Semaphore::new(slots)),
            joins: AtomicUsize::new(0),
        }
    }

    fn lock(&self) -> std::sync::MutexGuard<'_, HashMap<Key, Flight>> {
        self.running.lock().unwrap_or_else(|e| e.into_inner())
    }

    /// Blames running detached now.
    #[cfg_attr(not(test), allow(dead_code))]
    pub(crate) fn running(&self) -> usize {
        self.lock().len()
    }

    /// Requests that joined a running blame so far.
    #[cfg_attr(not(test), allow(dead_code))]
    pub(crate) fn joins(&self) -> usize {
        self.joins.load(Ordering::Relaxed)
    }
}

impl Default for BlameFlights {
    fn default() -> Self {
        let cores = std::thread::available_parallelism().map_or(2, |n| n.get());
        BlameFlights::new(2 * cores.max(2))
    }
}

/// Removes a flight from the map when its task ends, even by a panic.
struct Leave {
    flights: Arc<BlameFlights>,
    key: Key,
}

impl Drop for Leave {
    fn drop(&mut self) {
        self.flights.lock().remove(&self.key);
        metrics::gauge!("leep_blame_detached").decrement(1.0);
    }
}

/// `e` again, for the second and later waiters of a failed blame.
fn again(e: &Error) -> Error {
    match e {
        Error::InvalidPath(p, why) => Error::InvalidPath(p.clone(), why),
        Error::InvalidHash(h) => Error::InvalidHash(h.clone()),
        Error::Invalid(m) => Error::Invalid(m.clone()),
        Error::Policy(m) => Error::Policy(m.clone()),
        Error::Conflict(m) => Error::Conflict(m.clone()),
        Error::Stale(m) => Error::Stale(m.clone()),
        Error::NotFound(m) => Error::NotFound(m.clone()),
        Error::Indexing {
            kind,
            behind,
            retry_after_ms,
        } => Error::Indexing {
            kind: kind.clone(),
            behind: *behind,
            retry_after_ms: *retry_after_ms,
        },
        Error::Refused {
            refused,
            retry_after_ms,
            message,
        } => Error::Refused {
            refused,
            retry_after_ms: *retry_after_ms,
            message: message.clone(),
        },
        Error::Encoding(m) => Error::Encoding(m.clone()),
        Error::Storage(m) => Error::Storage(m.clone()),
        other => Error::Other(other.to_string()),
    }
}

impl Repo {
    /// [`Repo::blame_lines`] on a task of its own, shared with every
    /// concurrent request for the same blame: a request that times out and
    /// is sent again joins the blame still running instead of starting
    /// over, and the blame caches its answer even if nobody waits for it
    /// any more. `hold` is kept until the blame ends. With every detached
    /// slot taken the blame runs here, as before, and ends with the
    /// request.
    pub(crate) async fn blame_shared(
        &self,
        id: ChangesetId,
        path: &RepoPath,
        hold: Option<BlameHold>,
    ) -> Result<Blamed> {
        let key: Key = (id, path.clone(), self.bounded.is_some());
        let mut hold = hold;
        let joined = {
            let mut running = self.blame_flights.lock();
            match running.get(&key) {
                Some((rx, waiters)) => {
                    // A blame waiting for memory has given its own permit
                    // back; a request joining it does no work either.
                    if waiters.waiting.load(Ordering::SeqCst) {
                        if let Some(h) = hold.take() {
                            give_back(h);
                        }
                    }
                    self.blame_flights.joins.fetch_add(1, Ordering::Relaxed);
                    metrics::counter!("leep_blame_joined_total").increment(1);
                    Some((rx.clone(), waiters.enter()))
                }
                None => match self.blame_flights.slots.clone().try_acquire_owned() {
                    Ok(slot) => {
                        let (tx, rx) = watch::channel(None);
                        let waiters = Arc::new(Waiters::default());
                        // Entered before the task starts, so it cannot see
                        // nobody waiting.
                        let waiting = waiters.enter();
                        running.insert(key.clone(), (rx.clone(), waiters.clone()));
                        metrics::gauge!("leep_blame_detached").increment(1.0);
                        let leave = Leave {
                            flights: self.blame_flights.clone(),
                            key,
                        };
                        self.spawn_blame(id, path.clone(), tx, leave, slot, hold.take(), waiters);
                        Some((rx, waiting))
                    }
                    Err(_) => None,
                },
            }
        };
        let Some((mut rx, _waiting)) = joined else {
            // Every slot is taken: this blame runs here, and is refused
            // rather than wait for memory (see [`Waiting::Inline`]).
            let mut inline = self.clone();
            inline.blame_wait = Some(Arc::new(Waiting::Inline));
            return inline.blame_lines(id, path).await;
        };
        let done = rx
            .wait_for(Option::is_some)
            .await
            .map_err(|_| Error::Other(format!("blame of {path} at {id} failed")))?;
        match done.as_ref().expect("waited for an outcome") {
            Ok(blame) => Ok(Blamed::clone(blame)),
            Err(e) => Err(again(e)),
        }
    }

    #[allow(clippy::too_many_arguments)]
    fn spawn_blame(
        &self,
        id: ChangesetId,
        path: RepoPath,
        tx: watch::Sender<Option<Outcome>>,
        leave: Leave,
        slot: OwnedSemaphorePermit,
        hold: Option<BlameHold>,
        waiters: Arc<Waiters>,
    ) {
        let mut repo = self.clone();
        repo.blame_wait = Some(Arc::new(Waiting::Detached {
            hold: Mutex::new(hold),
            waiters,
        }));
        tokio::spawn(async move {
            let out = repo.blame_lines(id, &path).await;
            // The permit and the slot go back before anyone hears the
            // answer, so a request sent after it is not refused for them;
            // the flight leaves the map first, so such a request reads the
            // cached answer rather than this flight's.
            drop((repo, slot, leave));
            let _ = tx.send(Some(out.map(Arc::new).map_err(Arc::new)));
        });
    }
}

/// The requests waiting for one detached blame. When the last goes, a
/// blame still waiting for memory gives up: nobody would read its answer
/// before it is cached, and it would keep a flight slot meanwhile.
#[derive(Default)]
pub(crate) struct Waiters {
    count: AtomicUsize,
    gone: Notify,
    /// The blame waits for memory now.
    waiting: AtomicBool,
}

impl Waiters {
    fn enter(self: &Arc<Self>) -> WaitingOn {
        self.count.fetch_add(1, Ordering::SeqCst);
        WaitingOn(self.clone())
    }

    /// Ends once nobody waits.
    async fn all_gone(&self) {
        loop {
            let n = self.gone.notified();
            tokio::pin!(n);
            n.as_mut().enable();
            if self.count.load(Ordering::SeqCst) == 0 {
                return;
            }
            n.await;
        }
    }
}

/// One request waiting for a detached blame, until dropped.
pub(crate) struct WaitingOn(Arc<Waiters>);

impl Drop for WaitingOn {
    fn drop(&mut self) {
        if self.0.count.fetch_sub(1, Ordering::SeqCst) == 1 {
            self.0.gone.notify_waiters();
        }
    }
}

/// How a replay that needs memory the budget has not free waits for it.
/// A replay with none queues, and ends only at shutdown.
pub(crate) enum Waiting {
    /// A detached blame (ADR 0078): once queued for memory it gives its
    /// read-class permit back, so blames waiting for memory do not fill
    /// the class (the flight slots bound them instead), and it gives up
    /// when nobody waits for its answer.
    Detached {
        hold: Mutex<Option<BlameHold>>,
        waiters: Arc<Waiters>,
    },
    /// A blame run in its request because every flight slot is taken: it
    /// is refused with the class's 503 rather than wait, as waiting would
    /// hold its permit and fill the class again.
    Inline,
    /// verify's recomputations, which share a server's budget when run in
    /// its process: they wait outside the semaphore's queue and take room
    /// only when it is free and no blame is queued, as a queued waiter
    /// gathers the memory given back before anyone else may take it. The
    /// wait ends when the server stops.
    Background,
}

/// Memory blame replays may reserve at once (`--blame-memory`, ADR 0065),
/// shared by clones of a [`Repo`]. Counted in KiB, so the semaphore's
/// permits fit any budget a host has.
pub(crate) struct BlameMemory {
    sem: Arc<Semaphore>,
    units: u32,
    stopping: AtomicBool,
    stop: Notify,
    /// Replays waiting for room now, queued or in the background.
    queued: AtomicUsize,
    /// Told whenever a [`Weight`] is given back, for background waits.
    freed: Arc<Notify>,
}

/// Memory reserved for one replay, given back when dropped.
pub(crate) struct Weight {
    permit: Option<OwnedSemaphorePermit>,
    bytes: u64,
    freed: Arc<Notify>,
}

impl Drop for Weight {
    fn drop(&mut self) {
        metrics::gauge!("leep_blame_memory_reserved_bytes").decrement(self.bytes as f64);
        drop(self.permit.take());
        self.freed.notify_waiters();
    }
}

/// How long a refused blame is told to wait before asking again.
const RETRY_AFTER_MS: u64 = 2000;

/// Why a wait for memory ended without it, as the reader of the answer
/// sees it: whether the others waiting left or the server is stopping,
/// asking again is the remedy.
const NO_MEMORY_IN_TIME: &str = "this blame could not get memory in time";

impl BlameMemory {
    pub(crate) fn new(bytes: u64) -> Self {
        let units =
            (bytes / 1024).clamp(1, (Semaphore::MAX_PERMITS as u64).min(u32::MAX as u64)) as u32;
        metrics::gauge!("leep_blame_memory_budget_bytes").set((units as u64 * 1024) as f64);
        BlameMemory {
            sem: Arc::new(Semaphore::new(units as usize)),
            units,
            stopping: AtomicBool::new(false),
            stop: Notify::new(),
            queued: AtomicUsize::new(0),
            freed: Arc::new(Notify::new()),
        }
    }

    /// `bytes` in units; more than the whole budget asks for all of it, so
    /// one replay alone always runs.
    fn units_of(&self, bytes: u64) -> u32 {
        bytes.div_ceil(1024).clamp(1, self.units as u64) as u32
    }

    fn weight(&self, permit: OwnedSemaphorePermit) -> Weight {
        let bytes = permit.num_permits() as u64 * 1024;
        metrics::gauge!("leep_blame_memory_reserved_bytes").increment(bytes as f64);
        Weight {
            permit: Some(permit),
            bytes,
            freed: self.freed.clone(),
        }
    }

    /// Make what `held` covers at least `need`, taking only what is free
    /// now; false if it is not. Nothing held covers a small replay, and a
    /// weight of the whole budget covers anything (it runs alone).
    pub(crate) fn top_up(&self, need: u64, held: &mut Vec<Weight>) -> bool {
        let have: u64 = held.iter().map(|w| w.bytes).sum();
        let covers = match have {
            0 => crate::blame_follow::SMALL_REPLAY,
            h if h >= self.units as u64 * 1024 => u64::MAX,
            h => h,
        };
        if need <= covers {
            return true;
        }
        match self.try_reserve(need - have) {
            Some(w) => {
                held.push(w);
                true
            }
            None => false,
        }
    }

    /// `bytes` now, or `None`.
    pub(crate) fn try_reserve(&self, bytes: u64) -> Option<Weight> {
        let p = self
            .sem
            .clone()
            .try_acquire_many_owned(self.units_of(bytes));
        p.ok().map(|p| self.weight(p))
    }

    /// Whether `bytes` are free now.
    pub(crate) fn has_room(&self, bytes: u64) -> bool {
        self.sem.available_permits() >= self.units_of(bytes) as usize
    }

    /// Bytes reserved now.
    #[cfg_attr(not(test), allow(dead_code))]
    pub(crate) fn reserved(&self) -> u64 {
        (self.units as u64 - self.sem.available_permits() as u64) * 1024
    }

    /// End every wait for memory, now and later: the server is stopping.
    pub(crate) fn stop(&self) {
        self.stopping.store(true, Ordering::SeqCst);
        self.stop.notify_waiters();
    }

    async fn stopped(&self) {
        loop {
            let n = self.stop.notified();
            tokio::pin!(n);
            n.as_mut().enable();
            if self.stopping.load(Ordering::SeqCst) {
                return;
            }
            n.await;
        }
    }

    /// The class's 503 (ADR 0060), counted with its other refusals.
    pub(crate) fn refusal(&self, why: &str) -> Error {
        metrics::counter!("leep_read_class_shed_total", "class" => "blame").increment(1);
        Error::Refused {
            refused: leep_core::api::REFUSED_READ_CLASS,
            retry_after_ms: RETRY_AFTER_MS,
            message: format!(
                "server busy: {why} (--blame-memory); retry after {}s",
                RETRY_AFTER_MS / 1000
            ),
        }
    }
}

/// A [`Waiting::Background`] wait: try again each time memory is given
/// back, holding no place in the queue meanwhile.
async fn background(mem: &BlameMemory, bytes: u64) -> Result<Weight> {
    metrics::counter!("leep_blame_memory_waits_total").increment(1);
    mem.queued.fetch_add(1, Ordering::SeqCst);
    let got = loop {
        let freed = mem.freed.notified();
        tokio::pin!(freed);
        // Told of every give-back from here on, so none is missed between
        // the try and the wait.
        freed.as_mut().enable();
        if mem.stopping.load(Ordering::SeqCst) {
            break Err(mem.refusal(NO_MEMORY_IN_TIME));
        }
        if let Some(w) = mem.try_reserve(bytes) {
            break Ok(w);
        }
        tokio::select! {
            _ = &mut freed => {}
            _ = mem.stopped() => break Err(mem.refusal(NO_MEMORY_IN_TIME)),
        }
    };
    mem.queued.fetch_sub(1, Ordering::SeqCst);
    got
}

impl Repo {
    /// Reserve `bytes` of [`Repo::blame_memory`] for a replay, as its
    /// [`Waiting`] says: at once if they are free; else a detached blame
    /// queues, gives its permit back and waits, an inline one is refused,
    /// and any other waits. A wait ends with a refusal when the server
    /// stops or nobody waits for the blame any more. A background one waits
    /// outside the queue ([`Waiting::Background`]). `None` without a
    /// budget.
    pub(crate) async fn reserve_replay(&self, bytes: u64) -> Result<Option<Weight>> {
        let Some(mem) = &self.blame_memory else {
            return Ok(None);
        };
        if let Some(w) = mem.try_reserve(bytes) {
            return Ok(Some(w));
        }
        match self.blame_wait.as_deref() {
            Some(Waiting::Inline) => {
                return Err(mem.refusal("the blame memory budget has no room for this blame now"))
            }
            Some(Waiting::Background) => return background(mem, bytes).await.map(Some),
            _ => {}
        }
        let fut = mem.sem.clone().acquire_many_owned(mem.units_of(bytes));
        tokio::pin!(fut);
        // Polled once to join the queue, and only then is the permit given
        // back: never both held, nor neither while not yet queued.
        let first = std::future::poll_fn(|cx| Poll::Ready(fut.as_mut().poll(cx))).await;
        if let Poll::Ready(p) = first {
            let p = p.map_err(|_| Error::Other("the blame memory budget closed".into()))?;
            return Ok(Some(mem.weight(p)));
        }
        metrics::counter!("leep_blame_memory_waits_total").increment(1);
        let detached = match self.blame_wait.as_deref() {
            Some(Waiting::Detached { hold, waiters }) => {
                waiters.waiting.store(true, Ordering::SeqCst);
                if let Some(h) = hold.lock().unwrap_or_else(|e| e.into_inner()).take() {
                    give_back(h);
                }
                Some(waiters)
            }
            _ => None,
        };
        mem.queued.fetch_add(1, Ordering::SeqCst);
        let gone = async {
            match detached {
                Some(waiters) => waiters.all_gone().await,
                None => std::future::pending().await,
            }
        };
        // Both ends are told to the reader, who may have joined just as
        // the others left: the blame did not get memory in time.
        let got = tokio::select! {
            p = &mut fut => {
                let p = p.map_err(|_| Error::Other("the blame memory budget closed".into()))?;
                Ok(Some(mem.weight(p)))
            }
            _ = gone => Err(mem.refusal(NO_MEMORY_IN_TIME)),
            _ = mem.stopped() => Err(mem.refusal(NO_MEMORY_IN_TIME)),
        };
        mem.queued.fetch_sub(1, Ordering::SeqCst);
        if let Some(waiters) = detached {
            waiters.waiting.store(false, Ordering::SeqCst);
        }
        got
    }

    /// End every blame's wait for memory: the server is stopping.
    pub fn stop_blame_waits(&self) {
        if let Some(m) = &self.blame_memory {
            m.stop();
        }
    }

    /// Blame replays waiting for room in the memory budget now, queued or
    /// in the background (for tests that must wait for a blame to be
    /// waiting).
    #[doc(hidden)]
    pub fn blame_memory_queued(&self) -> usize {
        self.blame_memory
            .as_ref()
            .map_or(0, |m| m.queued.load(Ordering::SeqCst))
    }

    /// Requests that joined a running detached blame so far; a joiner has
    /// given its permit back, if it does, before it is counted.
    #[doc(hidden)]
    pub fn blame_joins(&self) -> usize {
        self.blame_flights.joins()
    }
}
