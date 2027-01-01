//! Reads made at once by many tasks, sent to the stores as batched reads.
//!
//! Blame walks dozens of stretches of history at once (see `blame.rs`), and
//! each step of each walk reads a few rows through code that reads one row
//! at a time (the path-history index, skiplists, generations), and each
//! stretch reads files in batches of its own. One query a row, or a small
//! batch per stretch, caps the walk at what the store answers a query at a
//! time, a few thousand a second on a busy Postgres, however many walks run;
//! and each small blob batch spreads over blocking tasks of its own. Here
//! the reads that arrive while a batch is out are gathered into the next
//! one, so the walks advance a step per round trip together.

use std::collections::{BTreeMap, VecDeque};
use std::sync::{Arc, Mutex};

use async_trait::async_trait;
use bytes::Bytes;
use leep_core::prefix::IdPrefix;
use leep_core::{
    BlobMeta, BlobStore, Changeset, ChangesetId, DeleteStep, DerivedRow, Error, Hash, MetaStore,
    RefLogEntry, RefStep, RefUpdateContext, Result,
};
use tokio::sync::oneshot;

use crate::read_stats::Scope;

/// Batches out at once, for the walks of a blame. While they are, reads
/// queue for the next.
const IN_FLIGHT: usize = 2;

/// Keys one batch asks for, at most (but one read asking for more is sent
/// whole).
const MAX_BATCH: usize = 1024;

/// Answers to one batch of keys of one group.
type Answer<T> = Result<Vec<Option<T>>>;

/// Where gathered reads go: one batched read of the keys of each group (a
/// derived kind, or blobs), one answer per group, in order. A round's reads
/// of several kinds go out as one store call, so a database runs one
/// statement per round instead of one per kind.
#[async_trait]
trait Source<T>: Send + Sync {
    async fn fetch(&self, reads: &[(&str, &[Hash])]) -> Result<Vec<Vec<Option<T>>>>;
}

/// Reads queued for the next batch, and who sends batches.
struct Gather<T> {
    state: Arc<Mutex<State<T>>>,
    /// Batches out at once, at most.
    in_flight: usize,
}

struct State<T> {
    queue: VecDeque<Waiting<T>>,
    /// Reads that hold a [`Lead`].
    leading: usize,
}

struct Waiting<T> {
    group: String,
    keys: Vec<Hash>,
    tx: oneshot::Sender<Turn<T>>,
}

/// What a queued read is woken with.
enum Turn<T> {
    Answer(Answer<T>),
    /// The one sending batches went away: this read sends them now, its own
    /// first.
    Lead(Lead<T>),
}

/// The duty to send batches until the queue is empty. A read can be dropped
/// wherever it waits, so whoever holds this passes it on by dropping it: the
/// batch it had out goes back to the front of the queue and the next waiting
/// read takes over. A read queued behind a lead is thus never left without
/// one, whatever becomes of the reads before it.
struct Lead<T> {
    state: Arc<Mutex<State<T>>>,
    /// The batch being read.
    batch: Vec<Waiting<T>>,
    /// The queue was found empty and the place given back.
    done: bool,
}

impl<T> Lead<T> {
    fn new(state: Arc<Mutex<State<T>>>) -> Self {
        Lead {
            state,
            batch: Vec::new(),
            done: false,
        }
    }

    /// Take the next batch off the queue. If there is none the place is given
    /// back under the same lock, so a read queued just after leads itself.
    fn take_batch(&mut self) -> bool {
        let mut s = self.state.lock().unwrap();
        // Nobody waits for these any more.
        s.queue.retain(|w| !w.tx.is_closed());
        if s.queue.is_empty() {
            s.leading -= 1;
            self.done = true;
            return false;
        }
        let (mut n, mut keys) = (0, 0);
        while n < s.queue.len() && (n == 0 || keys + s.queue[n].keys.len() <= MAX_BATCH) {
            keys += s.queue[n].keys.len();
            n += 1;
        }
        self.batch = s.queue.drain(..n).collect();
        true
    }

    /// Send batches until the queue is empty.
    async fn flush(mut self, source: &dyn Source<T>) {
        while self.take_batch() {
            // Groups in order, and the reads of one in the order they came.
            self.batch.sort_by(|a, b| a.group.cmp(&b.group));
            let groups: Vec<(String, Vec<Hash>)> = self
                .batch
                .chunk_by(|a, b| a.group == b.group)
                .map(|reads| {
                    let keys = reads.iter().flat_map(|w| w.keys.iter().copied()).collect();
                    (reads[0].group.clone(), keys)
                })
                .collect();
            let reads: Vec<(&str, &[Hash])> = groups
                .iter()
                .map(|(g, keys)| (g.as_str(), &keys[..]))
                .collect();
            let answers: Vec<Answer<T>> = match source.fetch(&reads).await {
                Ok(found) if found.len() == groups.len() => found.into_iter().map(Ok).collect(),
                Ok(found) => {
                    let why = format!(
                        "a batched read answered {} of {} kinds",
                        found.len(),
                        groups.len()
                    );
                    groups
                        .iter()
                        .map(|_| Err(Error::Storage(why.clone())))
                        .collect()
                }
                Err(e) => groups.iter().map(|_| Err(copy(&e))).collect(),
            };
            let mut batch = std::mem::take(&mut self.batch).into_iter().peekable();
            for ((group, keys), answer) in groups.iter().zip(answers) {
                let answer = answer.and_then(|found| match found.len() == keys.len() {
                    true => Ok(found),
                    false => Err(Error::Storage(format!(
                        "a batched read answered {} of {} keys",
                        found.len(),
                        keys.len()
                    ))),
                });
                let mut found = answer.map(Vec::into_iter);
                while let Some(w) = batch.next_if(|w| w.group == *group) {
                    let mine = match &mut found {
                        Ok(found) => Ok(found.by_ref().take(w.keys.len()).collect()),
                        Err(e) => Err(copy(e)),
                    };
                    let _ = w.tx.send(Turn::Answer(mine));
                }
            }
        }
    }
}

impl<T> Drop for Lead<T> {
    fn drop(&mut self) {
        if self.done {
            return;
        }
        {
            let mut s = self.state.lock().unwrap();
            for w in self.batch.drain(..).rev() {
                s.queue.push_front(w);
            }
        }
        let mut lead = Lead::new(self.state.clone());
        loop {
            let next = {
                let mut s = lead.state.lock().unwrap();
                let next = s.queue.pop_front();
                if next.is_none() {
                    s.leading -= 1;
                }
                next
            };
            let Some(next) = next else {
                lead.done = true;
                return;
            };
            // One that has gone away gives the lead back; one that goes away
            // before it looks drops it, which passes it on again.
            match next.tx.send(Turn::Lead(lead)) {
                Err(Turn::Lead(back)) => lead = back,
                _ => return,
            }
        }
    }
}

impl<T: Send> Gather<T> {
    fn new(in_flight: usize) -> Self {
        Gather {
            state: Arc::new(Mutex::new(State {
                queue: VecDeque::new(),
                leading: 0,
            })),
            in_flight,
        }
    }

    /// The values of `keys` of `group`, read in a batch with whatever else
    /// is asked for meanwhile.
    async fn read(&self, source: &dyn Source<T>, group: &str, keys: &[Hash]) -> Answer<T> {
        if keys.is_empty() {
            return Ok(Vec::new());
        }
        let mut handed: Option<Lead<T>> = None;
        loop {
            let (tx, rx) = oneshot::channel();
            let own = Waiting {
                group: group.to_string(),
                keys: keys.to_vec(),
                tx,
            };
            if let Some(lead) = handed.take() {
                self.state.lock().unwrap().queue.push_front(own);
                lead.flush(source).await;
            } else {
                let lead = {
                    let mut s = self.state.lock().unwrap();
                    s.queue.push_back(own);
                    let lead = s.leading < self.in_flight;
                    if lead {
                        s.leading += 1;
                    }
                    lead.then(|| Lead::new(self.state.clone()))
                };
                if let Some(lead) = lead {
                    // Let the tasks ready to run queue their reads first.
                    tokio::task::yield_now().await;
                    lead.flush(source).await;
                }
            }
            match rx.await {
                Ok(Turn::Answer(answer)) => return answer,
                Ok(Turn::Lead(lead)) => handed = Some(lead),
                Err(_) => return Err(Error::Other("a batched read was dropped".into())),
            }
        }
    }
}

/// The same error again, for each read of a failed batch.
fn copy(e: &Error) -> Error {
    match e {
        Error::InvalidPath(p, why) => Error::InvalidPath(p.clone(), why),
        Error::InvalidHash(m) => Error::InvalidHash(m.clone()),
        Error::Invalid(m) => Error::Invalid(m.clone()),
        Error::Policy(m) => Error::Policy(m.clone()),
        Error::Conflict(m) => Error::Conflict(m.clone()),
        Error::Stale(m) => Error::Stale(m.clone()),
        Error::LandIdReused { refusal, requested } => Error::LandIdReused {
            refusal: refusal.clone(),
            requested: *requested,
        },
        Error::NotFound(m) => Error::NotFound(m.clone()),
        Error::Encoding(m) => Error::Encoding(m.clone()),
        Error::Storage(m) => Error::Storage(m.clone()),
        Error::DatabaseUnavailable(m) => Error::DatabaseUnavailable(m.clone()),
        Error::Other(m) => Error::Other(m.clone()),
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
        Error::Unanswered { retry_after_ms } => Error::Unanswered {
            retry_after_ms: *retry_after_ms,
        },
    }
}

/// A [`MetaStore`] that gathers concurrent `get_derived` and
/// `get_derived_many` calls into `get_derived_many` calls on `inner`;
/// everything else goes straight through.
pub(crate) struct BatchedMeta {
    inner: Arc<dyn MetaStore>,
    gather: Gather<Bytes>,
    /// Gathers `get_changeset` calls too, when set.
    changesets: Option<Gather<Changeset>>,
    /// Counts the batches for the request they are read for.
    counted: Scope,
}

impl BatchedMeta {
    pub(crate) fn new(inner: Arc<dyn MetaStore>) -> Self {
        BatchedMeta {
            inner,
            gather: Gather::new(IN_FLIGHT),
            changesets: None,
            counted: Scope::default(),
        }
    }

    /// [`BatchedMeta::new`] that also gathers `get_changeset` calls into
    /// `get_changesets` calls, and counts every batch as one round trip of
    /// the caller's request, whichever task sends it. At most `in_flight`
    /// batches of rows and as many of changesets are out at once, each on a
    /// database connection of its own.
    pub(crate) fn with_changesets(inner: Arc<dyn MetaStore>, in_flight: usize) -> Self {
        BatchedMeta {
            gather: Gather::new(in_flight),
            changesets: Some(Gather::new(in_flight)),
            counted: Scope::current(),
            ..BatchedMeta::new(inner)
        }
    }
}

#[async_trait]
impl Source<Changeset> for BatchedMeta {
    async fn fetch(&self, reads: &[(&str, &[Hash])]) -> Result<Vec<Vec<Option<Changeset>>>> {
        let mut out = Vec::with_capacity(reads.len());
        for (_, keys) in reads {
            let ids: Vec<ChangesetId> = keys.iter().map(|k| ChangesetId(*k)).collect();
            out.push(
                self.counted
                    .round(1, self.inner.get_changesets(&ids))
                    .await?,
            );
        }
        Ok(out)
    }
}

#[async_trait]
impl Source<Bytes> for BatchedMeta {
    async fn fetch(&self, reads: &[(&str, &[Hash])]) -> Result<Vec<Vec<Option<Bytes>>>> {
        let read = async {
            match reads {
                [(kind, keys)] => Ok(vec![self.inner.get_derived_many(kind, keys).await?]),
                _ => self.inner.get_derived_kinds(reads).await,
            }
        };
        self.counted.round(1, read).await
    }
}

#[async_trait]
impl MetaStore for BatchedMeta {
    async fn get_derived(&self, kind: &str, key: &Hash) -> Result<Option<Bytes>> {
        let mut found = self.gather.read(self, kind, &[*key]).await?;
        Ok(found.pop().flatten())
    }

    async fn get_derived_many(&self, kind: &str, keys: &[Hash]) -> Result<Vec<Option<Bytes>>> {
        self.gather.read(self, kind, keys).await
    }

    async fn put_changeset(&self, cs: &Changeset) -> Result<ChangesetId> {
        self.inner.put_changeset(cs).await
    }

    async fn get_changeset(&self, id: &ChangesetId) -> Result<Option<Changeset>> {
        if let Some(gather) = &self.changesets {
            return Ok(gather.read(self, "", &[id.0]).await?.pop().flatten());
        }
        self.inner.get_changeset(id).await
    }

    async fn get_changesets(&self, ids: &[ChangesetId]) -> Result<Vec<Option<Changeset>>> {
        self.inner.get_changesets(ids).await
    }

    async fn get_parents(&self, ids: &[ChangesetId]) -> Result<Vec<Option<Vec<ChangesetId>>>> {
        self.inner.get_parents(ids).await
    }

    async fn get_changesets_within(
        &self,
        ids: &[ChangesetId],
        budget: usize,
    ) -> Result<Vec<Option<Changeset>>> {
        self.inner.get_changesets_within(ids, budget).await
    }

    async fn list_changesets(
        &self,
        after: Option<ChangesetId>,
        limit: usize,
    ) -> Result<Vec<ChangesetId>> {
        self.inner.list_changesets(after, limit).await
    }

    async fn changesets_with_prefix(
        &self,
        prefix: &IdPrefix,
        limit: usize,
    ) -> Result<Vec<ChangesetId>> {
        self.inner.changesets_with_prefix(prefix, limit).await
    }

    async fn get_ref(&self, name: &str) -> Result<Option<ChangesetId>> {
        self.inner.get_ref(name).await
    }

    async fn cas_ref(
        &self,
        name: &str,
        expected: Option<ChangesetId>,
        new: Option<ChangesetId>,
    ) -> Result<bool> {
        self.inner.cas_ref(name, expected, new).await
    }

    async fn cas_ref_logged(
        &self,
        name: &str,
        expected: Option<ChangesetId>,
        new: Option<ChangesetId>,
        ctx: &RefUpdateContext,
    ) -> Result<bool> {
        self.inner.cas_ref_logged(name, expected, new, ctx).await
    }

    async fn cas_ref_logged_chain(
        &self,
        name: &str,
        expected: Option<ChangesetId>,
        steps: &[RefStep],
    ) -> Result<usize> {
        self.inner.cas_ref_logged_chain(name, expected, steps).await
    }

    async fn find_lands(
        &self,

        name: &str,

        ids: &[leep_core::LandId],
    ) -> Result<Vec<Option<leep_core::LandRecord>>> {
        self.inner.find_lands(name, ids).await
    }

    fn supports_stored_at(&self) -> bool {
        self.inner.supports_stored_at()
    }

    async fn changesets_stored_at(&self, ids: &[ChangesetId]) -> Result<Vec<Option<u64>>> {
        self.inner.changesets_stored_at(ids).await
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

    async fn list_derived(
        &self,
        kind: &str,
        after: Option<Hash>,
        limit: usize,
    ) -> Result<Vec<(Hash, Bytes)>> {
        self.inner.list_derived(kind, after, limit).await
    }

    async fn list_derived_keys(
        &self,
        kind: &str,
        after: Option<Hash>,
        limit: usize,
    ) -> Result<Vec<Hash>> {
        self.inner.list_derived_keys(kind, after, limit).await
    }

    async fn derived_present(&self, kind: &str, keys: &[Hash]) -> Result<Vec<bool>> {
        self.inner.derived_present(kind, keys).await
    }

    async fn count_derived(&self, kind: &str) -> Result<u64> {
        self.inner.count_derived(kind).await
    }

    async fn estimate_derived(&self, kind: &str) -> Result<leep_core::RowCount> {
        self.inner.estimate_derived(kind).await
    }

    async fn delete_derived_step(
        &self,
        kinds: &[&str],
        cursor: Option<&[u8]>,
    ) -> Result<DeleteStep> {
        self.inner.delete_derived_step(kinds, cursor).await
    }

    async fn delete_derived_kind(&self, kind: &str) -> Result<u64> {
        self.inner.delete_derived_kind(kind).await
    }

    async fn put_derived(&self, kind: &str, key: &Hash, value: Bytes) -> Result<()> {
        self.inner.put_derived(kind, key, value).await
    }

    async fn put_derived_if_absent(&self, kind: &str, key: &Hash, value: Bytes) -> Result<Bytes> {
        self.inner.put_derived_if_absent(kind, key, value).await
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

    async fn set_write_guard(&self, kind: &str, on: bool) -> Result<leep_core::WriteGuard> {
        self.inner.set_write_guard(kind, on).await
    }

    async fn write_guard(&self, kind: &str) -> Result<leep_core::WriteGuard> {
        self.inner.write_guard(kind).await
    }

    async fn put_derived_declared(&self, kind: &str, rows: &[DerivedRow]) -> Result<()> {
        self.inner.put_derived_declared(kind, rows).await
    }

    async fn put_derived_many(&self, rows: &[DerivedRow]) -> Result<()> {
        self.inner.put_derived_many(rows).await
    }

    async fn put_changeset_with_derived(
        &self,
        cs: &Changeset,
        rows: &[DerivedRow],
    ) -> Result<ChangesetId> {
        self.inner.put_changeset_with_derived(cs, rows).await
    }

    async fn put_changeset_with_derived_if_new(
        &self,
        cs: &Changeset,
        rows: &[DerivedRow],
        if_new: &[DerivedRow],
    ) -> Result<bool> {
        self.inner
            .put_changeset_with_derived_if_new(cs, rows, if_new)
            .await
    }

    async fn put_changesets_with_derived(
        &self,
        changesets: &[Changeset],
        rows: &[DerivedRow],
    ) -> Result<()> {
        self.inner
            .put_changesets_with_derived(changesets, rows)
            .await
    }

    async fn put_changesets_with_derived_if_new(
        &self,
        changesets: &[Changeset],
        rows: &[DerivedRow],
        if_new: &[(ChangesetId, DerivedRow)],
    ) -> Result<Vec<ChangesetId>> {
        self.inner
            .put_changesets_with_derived_if_new(changesets, rows, if_new)
            .await
    }

    async fn schema_version(&self) -> Result<Option<u64>> {
        self.inner.schema_version().await
    }
}

/// A [`BlobStore`] that gathers concurrent `get_many` calls into larger
/// `get_many` calls on `inner`; everything else goes straight through.
pub(crate) struct BatchedBlobs {
    inner: Arc<dyn BlobStore>,
    gather: Gather<Bytes>,
}

impl BatchedBlobs {
    pub(crate) fn new(inner: Arc<dyn BlobStore>) -> Self {
        BatchedBlobs {
            inner,
            gather: Gather::new(IN_FLIGHT),
        }
    }
}

#[async_trait]
impl Source<Bytes> for BatchedBlobs {
    async fn fetch(&self, reads: &[(&str, &[Hash])]) -> Result<Vec<Vec<Option<Bytes>>>> {
        let mut out = Vec::with_capacity(reads.len());
        for (_, keys) in reads {
            out.push(self.inner.get_many(keys).await?);
        }
        Ok(out)
    }
}

#[async_trait]
impl BlobStore for BatchedBlobs {
    async fn get_many(&self, hashes: &[Hash]) -> Result<Vec<Option<Bytes>>> {
        self.gather.read(self, "", hashes).await
    }

    async fn put(&self, data: Bytes) -> Result<Hash> {
        self.inner.put(data).await
    }

    async fn put_with_hash(&self, hash: Hash, data: Bytes) -> Result<()> {
        self.inner.put_with_hash(hash, data).await
    }

    async fn get(&self, hash: &Hash) -> Result<Option<Bytes>> {
        self.inner.get(hash).await
    }

    async fn contains(&self, hash: &Hash) -> Result<bool> {
        self.inner.contains(hash).await
    }

    async fn get_stored(&self, hash: &Hash) -> Result<Option<Bytes>> {
        self.inner.get_stored(hash).await
    }

    async fn get_exact(&self, hash: &Hash) -> Result<Option<Bytes>> {
        self.inner.get_exact(hash).await
    }

    async fn contains_many(&self, hashes: &[Hash]) -> Result<Vec<bool>> {
        self.inner.contains_many(hashes).await
    }

    async fn flush(&self, named: &[Hash]) -> Result<()> {
        self.inner.flush(named).await
    }

    async fn flush_blobs(&self, hashes: &[Hash]) -> Result<()> {
        self.inner.flush_blobs(hashes).await
    }

    async fn list_page(&self, after: Option<Hash>, limit: usize) -> Result<Vec<BlobMeta>> {
        self.inner.list_page(after, limit).await
    }

    async fn delete(&self, hash: &Hash) -> Result<()> {
        self.inner.delete(hash).await
    }
}

#[cfg(test)]
mod tests {
    use std::future::Future;
    use std::time::Duration;

    use futures_util::poll;

    use super::*;

    /// Answers every key with itself, after `wait`.
    struct Echo {
        wait: Duration,
    }

    #[async_trait]
    impl Source<Hash> for Echo {
        async fn fetch(&self, reads: &[(&str, &[Hash])]) -> Result<Vec<Vec<Option<Hash>>>> {
            tokio::time::sleep(self.wait).await;
            Ok(reads
                .iter()
                .map(|(_, keys)| keys.iter().map(|k| Some(*k)).collect())
                .collect())
        }
    }

    const ECHO: Echo = Echo {
        wait: Duration::from_millis(5),
    };

    fn key(n: usize) -> Hash {
        Hash::of_blob(&n.to_le_bytes())
    }

    async fn read(g: &Gather<Hash>, n: usize) -> bool {
        let group = ["a", "b", "c"][n % 3];
        g.read(&ECHO, group, &[key(n)]).await.unwrap() == [Some(key(n))]
    }

    /// `f`'s answer. The clock is paused, so a read nobody sends a batch for
    /// runs into the limit at once.
    async fn soon<F: Future>(f: F) -> F::Output {
        tokio::time::timeout(Duration::from_secs(3600), f)
            .await
            .expect("a read nobody answers")
    }

    fn idle(g: &Gather<Hash>) -> bool {
        let s = g.state.lock().unwrap();
        s.leading == 0 && s.queue.is_empty()
    }

    /// Whoever sends batches may be dropped before its first, as when a read
    /// joined with it fails at once: those that came after are answered.
    #[tokio::test(start_paused = true)]
    async fn a_read_dropped_before_its_batch_hands_the_queue_on() {
        for in_flight in 1..=3 {
            let g = Gather::new(in_flight);
            let mut leads: Vec<_> = (0..in_flight).map(|n| Box::pin(read(&g, n))).collect();
            for lead in &mut leads {
                assert!(poll!(lead).is_pending());
            }
            let mut late = Box::pin(read(&g, 10));
            assert!(poll!(&mut late).is_pending());
            drop(leads);
            assert!(soon(late).await);
            assert!(soon(read(&g, 11)).await);
            assert!(idle(&g));
        }
    }

    /// Dropped with a batch out, it hands on that batch too.
    #[tokio::test(start_paused = true)]
    async fn a_read_dropped_with_a_batch_out_hands_it_on() {
        let g = Gather::new(1);
        let mut lead = Box::pin(read(&g, 0));
        assert!(poll!(&mut lead).is_pending());
        let mut same_batch = Box::pin(read(&g, 1));
        assert!(poll!(&mut same_batch).is_pending());
        assert!(poll!(&mut lead).is_pending());
        assert!(g.state.lock().unwrap().queue.is_empty(), "the batch is out");
        let mut next_batch = Box::pin(read(&g, 2));
        assert!(poll!(&mut next_batch).is_pending());
        drop(lead);
        assert_eq!(
            soon(async { tokio::join!(same_batch, next_batch) }).await,
            (true, true)
        );
        assert!(idle(&g));
    }

    /// A read may be dropped after the queue was handed to it and before it
    /// runs again.
    #[tokio::test(start_paused = true)]
    async fn a_read_dropped_when_handed_the_queue_hands_it_on() {
        let g = Gather::new(1);
        let mut reads: Vec<_> = (0..5).map(|n| Box::pin(read(&g, n))).collect();
        for r in &mut reads {
            assert!(poll!(r).is_pending());
        }
        let last = reads.pop().unwrap();
        for r in reads {
            drop(r);
        }
        assert!(soon(last).await);
        assert!(idle(&g));
    }

    /// Reads dropped at any time leave the others their answers.
    #[tokio::test(start_paused = true)]
    async fn reads_dropped_at_any_time_leave_the_others_answered() {
        for seed in 0..300u64 {
            let g = Gather::new(1 + seed as usize % 2);
            let mut x = seed;
            let mut below = |n: u64| {
                x = x
                    .wrapping_mul(6364136223846793005)
                    .wrapping_add(1442695040888963407);
                (x >> 33) % n
            };
            let reads = (0..40).map(|n| {
                let (start, stays) = (below(20), below(3) == 0);
                let gives_up = Duration::from_millis(below(12));
                let g = &g;
                async move {
                    tokio::time::sleep(Duration::from_millis(start)).await;
                    match stays {
                        true => read(g, n).await,
                        false => tokio::time::timeout(gives_up, read(g, n))
                            .await
                            .unwrap_or(true),
                    }
                }
            });
            let answers = soon(futures_util::future::join_all(reads)).await;
            assert!(answers.into_iter().all(|right| right), "seed {seed}");
            assert!(idle(&g), "seed {seed}");
        }
    }
}
