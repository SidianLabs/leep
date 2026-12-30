//! Read-only views of the stores, so verification can run the real derivation
//! code without writing anything.
//!
//! Derivation writes as it goes (tree nodes, history nodes, missing rows). A
//! shadow lets those writes land in memory instead, and lets the verifier
//! substitute a recomputed row for a damaged one so that later checks are made
//! against the truth, not against the damage they would otherwise inherit.

use std::collections::{BTreeMap, HashMap};
use std::sync::{Arc, Mutex};

use async_trait::async_trait;
use bytes::Bytes;
use leep_core::store::WriteGuard;
use leep_core::{
    BlobMeta, BlobStore, Changeset, ChangesetId, DeleteStep, DerivedRow, Error, Hash, MetaStore,
    RefLogEntry, RefUpdateContext, Result,
};

fn read_only() -> Error {
    Error::Other("read-only store".into())
}

/// Rows written to a sinking shadow that a flush keeps or drops at once: past
/// this many, or [`SINK_BYTES`], a write flushes.
const SINK_ROWS: usize = 4096;

/// Bytes of rows written to a sinking shadow past which a write flushes.
const SINK_BYTES: usize = 32 << 20;

/// Keys a flush asks the store for in one read.
const FLUSH_KEYS: usize = 1024;

/// A meta store whose derived rows can be overridden and whose derived writes
/// stay in memory. Changesets and refs cannot be written at all.
///
/// A sinking shadow ([`ShadowMeta::sinking`]) holds its writes apart until
/// [`ShadowMeta::flush`], which keeps a row only if the store does not hold
/// exactly those bytes under its key, missing or different, and drops it
/// otherwise: a read of a dropped row then finds the same bytes in the
/// store. So what it holds grows with the damage it substitutes and the rows
/// the store lacks, not with the history derived through it.
pub(crate) struct ShadowMeta {
    inner: Arc<dyn MetaStore>,
    /// Rows read instead of the store's: substitutes for damaged rows, and
    /// written rows a flush kept. No key is both here and in `sink`.
    over: Mutex<HashMap<(String, Hash), Bytes>>,
    /// Rows written since the last flush, when sinking.
    sink: Option<Mutex<Sink>>,
    /// A kind whose rows are read by key only from what was written here,
    /// never from `inner`.
    own: Option<&'static str>,
}

#[derive(Default)]
struct Sink {
    rows: HashMap<(String, Hash), Bytes>,
    bytes: usize,
    /// A flush is reading the store: a full sink waits for it.
    flushing: bool,
    #[cfg(test)]
    kept: BTreeMap<String, u64>,
}

/// What one [`ShadowMeta::flush`] did.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(crate) struct Flushed {
    /// Rows compared with the store.
    pub read: usize,
    /// Rows the store does not hold exactly, kept.
    pub kept: usize,
}

impl ShadowMeta {
    pub fn new(inner: Arc<dyn MetaStore>) -> Arc<Self> {
        Arc::new(ShadowMeta {
            inner,
            over: Mutex::default(),
            sink: None,
            own: None,
        })
    }

    /// A shadow that keeps of its writes only what the store does not hold
    /// (see [`ShadowMeta`]), flushed by [`ShadowMeta::flush`] and by a write
    /// past [`SINK_ROWS`] or [`SINK_BYTES`].
    pub fn sinking(inner: Arc<dyn MetaStore>) -> Arc<Self> {
        Arc::new(ShadowMeta {
            inner,
            over: Mutex::default(),
            sink: Some(Mutex::default()),
            own: None,
        })
    }

    /// A shadow whose rows of `kind` are only those written to it: a
    /// derivation through it starts from none of the store's, and can still
    /// go on from what it wrote itself.
    pub fn owning(inner: Arc<dyn MetaStore>, kind: &'static str) -> Arc<Self> {
        Arc::new(ShadowMeta {
            inner,
            over: Mutex::default(),
            sink: None,
            own: Some(kind),
        })
    }

    /// Forget every row written or set here.
    pub fn clear(&self) {
        self.over.lock().unwrap().clear();
        if let Some(sink) = &self.sink {
            let mut sink = sink.lock().unwrap();
            sink.rows.clear();
            sink.bytes = 0;
        }
    }

    /// How many rows were written or set here, and are held.
    pub fn rows(&self) -> usize {
        let sunk = self
            .sink
            .as_ref()
            .map_or(0, |s| s.lock().unwrap().rows.len());
        self.over.lock().unwrap().len() + sunk
    }

    /// Make reads of `(kind, key)` return `value` from now on.
    pub fn set(&self, kind: &str, key: &Hash, value: Bytes) {
        let k = (kind.to_string(), *key);
        let mut over = self.over.lock().unwrap();
        if let Some(sink) = &self.sink {
            let mut sink = sink.lock().unwrap();
            if let Some(v) = sink.rows.remove(&k) {
                sink.bytes -= v.len();
            }
        }
        over.insert(k, value);
    }

    /// A derived write: into the sink when sinking, flushed when it is full.
    async fn write(&self, kind: &str, key: &Hash, value: Bytes) -> Result<()> {
        let Some(sink) = &self.sink else {
            self.set(kind, key, value);
            return Ok(());
        };
        let full = {
            let k = (kind.to_string(), *key);
            let mut over = self.over.lock().unwrap();
            let mut sink = sink.lock().unwrap();
            over.remove(&k);
            sink.bytes += value.len();
            if let Some(v) = sink.rows.insert(k, value) {
                sink.bytes -= v.len();
            }
            !sink.flushing && (sink.rows.len() >= SINK_ROWS || sink.bytes >= SINK_BYTES)
        };
        if full {
            self.flush().await?;
        }
        Ok(())
    }

    /// Drop the written row of `(kind, key)`, which the caller has found to
    /// hold what the store's row holds, without reading the store again.
    pub fn settle(&self, kind: &str, key: &Hash) {
        if let Some(sink) = &self.sink {
            let mut sink = sink.lock().unwrap();
            if let Some(v) = sink.rows.remove(&(kind.to_string(), *key)) {
                sink.bytes -= v.len();
            }
        }
    }

    /// Keep each row written since the last flush that the store does not
    /// hold exactly, and drop the rest. The store is read in batches; rows
    /// stay readable in the sink until each is kept or dropped, as a
    /// derivation may read them meanwhile.
    pub async fn flush(&self) -> Result<Flushed> {
        let Some(sink) = &self.sink else {
            return Ok(Flushed::default());
        };
        let mut by_kind: BTreeMap<String, Vec<(Hash, Bytes)>> = BTreeMap::new();
        {
            let mut sink = sink.lock().unwrap();
            if sink.rows.is_empty() {
                return Ok(Flushed::default());
            }
            sink.flushing = true;
            for ((kind, key), value) in &sink.rows {
                (by_kind.entry(kind.clone()).or_default()).push((*key, value.clone()));
            }
        }
        let result = self.flush_rows(sink, by_kind).await;
        sink.lock().unwrap().flushing = false;
        let done = result?;
        if done.kept > 0 {
            tracing::debug!(read = done.read, kept = done.kept, "shadow flush");
        }
        Ok(done)
    }

    async fn flush_rows(
        &self,
        sink: &Mutex<Sink>,
        by_kind: BTreeMap<String, Vec<(Hash, Bytes)>>,
    ) -> Result<Flushed> {
        let mut done = Flushed::default();
        for (kind, rows) in by_kind {
            let kept_before = done.kept;
            for batch in rows.chunks(FLUSH_KEYS) {
                let keys: Vec<Hash> = batch.iter().map(|(k, _)| *k).collect();
                let stored = self.inner.get_derived_many(&kind, &keys).await?;
                if stored.len() != keys.len() {
                    return Err(Error::Storage(format!(
                        "a batched read answered {} of {} keys",
                        stored.len(),
                        keys.len()
                    )));
                }
                done.read += batch.len();
                let mut over = self.over.lock().unwrap();
                let mut sink = sink.lock().unwrap();
                for ((key, value), stored) in batch.iter().zip(stored) {
                    let k = (kind.clone(), *key);
                    // A row written or set since the flush began is newer,
                    // and is the next flush's, or `over`'s already.
                    if sink.rows.get(&k) != Some(value) {
                        continue;
                    }
                    sink.rows.remove(&k);
                    sink.bytes -= value.len();
                    if stored.as_ref() != Some(value) {
                        done.kept += 1;
                        over.insert(k, value.clone());
                    }
                }
            }
            #[cfg(test)]
            {
                let n = (done.kept - kept_before) as u64;
                *sink.lock().unwrap().kept.entry(kind).or_default() += n;
            }
            #[cfg(not(test))]
            let _ = kept_before;
        }
        Ok(done)
    }

    /// Rows kept by flushes so far, by kind.
    #[cfg(test)]
    pub fn kept_by_kind(&self) -> BTreeMap<String, u64> {
        self.sink
            .as_ref()
            .map(|s| s.lock().unwrap().kept.clone())
            .unwrap_or_default()
    }

    /// The row of `(kind, key)` written or set here, not the store's.
    pub fn written(&self, kind: &str, key: &Hash) -> Option<Bytes> {
        self.held(&(kind.to_string(), *key))
    }

    /// The row of `k` held here, set, kept or written.
    fn held(&self, k: &(String, Hash)) -> Option<Bytes> {
        let over = self.over.lock().unwrap();
        if let Some(v) = over.get(k) {
            return Some(v.clone());
        }
        let sink = self.sink.as_ref()?.lock().unwrap();
        sink.rows.get(k).cloned()
    }

    /// The overriding row of each key, and the keys without one.
    fn overrides(&self, kind: &str, keys: &[Hash]) -> (Vec<Option<Bytes>>, Vec<Hash>) {
        let over = self.over.lock().unwrap();
        let sink = self.sink.as_ref().map(|s| s.lock().unwrap());
        let mut probe = (kind.to_string(), Hash([0; 32]));
        let mut get = |key: &Hash| {
            probe.1 = *key;
            over.get(&probe)
                .or_else(|| sink.as_ref().and_then(|s| s.rows.get(&probe)))
                .cloned()
        };
        if self.own == Some(kind) {
            return (keys.iter().map(&mut get).collect(), Vec::new());
        }
        if over.is_empty() && sink.as_ref().is_none_or(|s| s.rows.is_empty()) {
            return (vec![None; keys.len()], keys.to_vec());
        }
        let mut rest = Vec::new();
        let rows = keys
            .iter()
            .map(|key| {
                let row = get(key);
                if row.is_none() {
                    rest.push(*key);
                }
                row
            })
            .collect();
        (rows, rest)
    }
}

/// Put `got`, the answers for the slots of `rows` still empty, in their
/// places, in order.
fn fill<T>(rows: &mut [Option<T>], got: Vec<Option<T>>, asked: usize) -> Result<()> {
    if got.len() != asked {
        return Err(Error::Storage(format!(
            "a batched read answered {} of {asked} keys",
            got.len()
        )));
    }
    let empty = rows.iter_mut().filter(|r| r.is_none());
    for (slot, row) in empty.zip(got) {
        *slot = row;
    }
    Ok(())
}

#[async_trait]
impl MetaStore for ShadowMeta {
    async fn put_changeset(&self, _: &Changeset) -> Result<ChangesetId> {
        Err(read_only())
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
        self.inner.get_ref(name).await
    }

    async fn cas_ref_logged(
        &self,
        _: &str,
        _: Option<ChangesetId>,
        _: Option<ChangesetId>,
        _: &RefUpdateContext,
    ) -> Result<bool> {
        Err(read_only())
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

    async fn get_derived(&self, kind: &str, key: &Hash) -> Result<Option<Bytes>> {
        if let Some(v) = self.held(&(kind.to_string(), *key)) {
            return Ok(Some(v));
        }
        if self.own == Some(kind) {
            return Ok(None);
        }
        self.inner.get_derived(kind, key).await
    }

    async fn get_derived_many(&self, kind: &str, keys: &[Hash]) -> Result<Vec<Option<Bytes>>> {
        let (mut rows, rest) = self.overrides(kind, keys);
        if !rest.is_empty() {
            let got = self.inner.get_derived_many(kind, &rest).await?;
            fill(&mut rows, got, rest.len())?;
        }
        Ok(rows)
    }

    async fn get_derived_kinds(
        &self,
        reads: &[(&str, &[Hash])],
    ) -> Result<Vec<Vec<Option<Bytes>>>> {
        let (mut out, rest): (Vec<_>, Vec<_>) = reads
            .iter()
            .map(|(kind, keys)| self.overrides(kind, keys))
            .unzip();
        let asked: Vec<(&str, &[Hash])> = reads
            .iter()
            .zip(&rest)
            .map(|((kind, _), keys)| (*kind, keys.as_slice()))
            .collect();
        let got = self.inner.get_derived_kinds(&asked).await?;
        if got.len() != reads.len() {
            return Err(Error::Storage("get_derived_kinds answered short".into()));
        }
        for ((rows, got), asked) in out.iter_mut().zip(got).zip(&rest) {
            fill(rows, got, asked.len())?;
        }
        Ok(out)
    }

    async fn put_derived(&self, kind: &str, key: &Hash, value: Bytes) -> Result<()> {
        self.write(kind, key, value).await
    }

    /// A swap coordinates writers of the real store; verification is not one.
    async fn cas_derived(&self, _: &str, _: &Hash, _: Option<&[u8]>, _: Bytes) -> Result<bool> {
        Err(read_only())
    }

    async fn delete_derived_step(&self, _: &[&str], _: Option<&[u8]>) -> Result<DeleteStep> {
        Err(read_only())
    }

    /// The real store's answer: the trait's default would claim no guard.
    async fn write_guard(&self, kind: &str) -> Result<WriteGuard> {
        self.inner.write_guard(kind).await
    }

    /// Setting a guard is a write to the real store, which verification never
    /// makes.
    async fn set_write_guard(&self, _: &str, _: bool) -> Result<WriteGuard> {
        Err(read_only())
    }

    /// In memory like any derived write; the declaration is for the real
    /// store's guard, which these rows never reach.
    async fn put_derived_declared(&self, _: &str, rows: &[DerivedRow]) -> Result<()> {
        for r in rows {
            self.write(&r.kind, &r.key, r.value.clone()).await?;
        }
        Ok(())
    }
}

/// A blob store whose writes stay in memory until [`ShadowBlobs::clear`].
pub(crate) struct ShadowBlobs {
    inner: Arc<dyn BlobStore>,
    writes: Mutex<HashMap<Hash, Bytes>>,
}

impl ShadowBlobs {
    pub fn new(inner: Arc<dyn BlobStore>) -> Arc<Self> {
        Arc::new(ShadowBlobs {
            inner,
            writes: Mutex::default(),
        })
    }

    /// Forget what was "written", which only recomputation produced.
    pub fn clear(&self) {
        self.writes.lock().unwrap().clear();
    }
}

#[async_trait]
impl BlobStore for ShadowBlobs {
    async fn put_with_hash(&self, hash: Hash, data: Bytes) -> Result<()> {
        self.writes.lock().unwrap().insert(hash, data);
        Ok(())
    }

    async fn get(&self, hash: &Hash) -> Result<Option<Bytes>> {
        if let Some(b) = self.writes.lock().unwrap().get(hash) {
            return Ok(Some(b.clone()));
        }
        self.inner.get(hash).await
    }

    async fn get_many(&self, hashes: &[Hash]) -> Result<Vec<Option<Bytes>>> {
        let (mut blobs, rest) = {
            let writes = self.writes.lock().unwrap();
            let blobs: Vec<Option<Bytes>> = hashes.iter().map(|h| writes.get(h).cloned()).collect();
            let rest: Vec<Hash> = (hashes.iter().zip(&blobs))
                .filter(|(_, b)| b.is_none())
                .map(|(h, _)| *h)
                .collect();
            (blobs, rest)
        };
        if !rest.is_empty() {
            let got = self.inner.get_many(&rest).await?;
            fill(&mut blobs, got, rest.len())?;
        }
        Ok(blobs)
    }

    async fn contains(&self, hash: &Hash) -> Result<bool> {
        if self.writes.lock().unwrap().contains_key(hash) {
            return Ok(true);
        }
        self.inner.contains(hash).await
    }

    async fn get_exact(&self, hash: &Hash) -> Result<Option<Bytes>> {
        if let Some(b) = self.writes.lock().unwrap().get(hash) {
            return Ok(Some(b.clone()));
        }
        self.inner.get_exact(hash).await
    }

    async fn list_page(&self, after: Option<Hash>, limit: usize) -> Result<Vec<BlobMeta>> {
        self.inner.list_page(after, limit).await
    }

    async fn delete(&self, _: &Hash) -> Result<()> {
        Err(read_only())
    }
}

#[cfg(test)]
mod tests {
    use leep_core::memory::{MemoryBlobStore, MemoryMetaStore};
    use leep_core::review::REVIEW_KIND;

    use super::*;

    /// The guard reads as the real store's; setting it and declared writes
    /// leave the real store alone.
    #[tokio::test]
    async fn guard_reads_pass_through_and_writes_stay_in_memory() {
        let inner = Arc::new(MemoryMetaStore::new());
        let shadow = ShadowMeta::new(inner.clone());
        let real = inner.write_guard(REVIEW_KIND).await.unwrap();
        assert_ne!(real, WriteGuard::Unsupported);
        assert_eq!(shadow.write_guard(REVIEW_KIND).await.unwrap(), real);
        assert!(shadow.set_write_guard(REVIEW_KIND, false).await.is_err());
        assert_eq!(inner.write_guard(REVIEW_KIND).await.unwrap(), real);

        let key = Hash([9; 32]);
        let row = DerivedRow {
            kind: REVIEW_KIND.into(),
            key,
            value: Bytes::from_static(b"r"),
        };
        shadow
            .put_derived_declared(REVIEW_KIND, &[row])
            .await
            .unwrap();
        assert_eq!(
            shadow
                .get_derived(REVIEW_KIND, &key)
                .await
                .unwrap()
                .as_deref(),
            Some(&b"r"[..])
        );
        assert_eq!(inner.get_derived(REVIEW_KIND, &key).await.unwrap(), None);
    }

    /// A batch answers as its single reads do, in order, with overriding
    /// and stored values, absent keys and repeats mixed.
    #[tokio::test]
    async fn batched_reads_answer_as_single_reads_do() {
        let key = |n: u8| Hash([n; 32]);
        let text = |s: &'static str| Bytes::from_static(s.as_bytes());
        let inner = Arc::new(MemoryMetaStore::new());
        for (n, v) in [(1, "stored 1"), (2, "stored 2"), (4, "stored 4")] {
            inner.put_derived("k", &key(n), text(v)).await.unwrap();
        }
        inner.put_derived("j", &key(1), text("j 1")).await.unwrap();
        let shadow = ShadowMeta::new(inner);
        let keys = [4, 2, 3, 1, 5, 2].map(key);
        for overridden in [false, true] {
            if overridden {
                shadow.set("k", &key(2), text("other 2"));
                shadow.set("k", &key(3), text("other 3"));
            }
            let mut single = Vec::new();
            for k in &keys {
                single.push(shadow.get_derived("k", k).await.unwrap());
            }
            assert_eq!(shadow.get_derived_many("k", &keys).await.unwrap(), single);
            let one = [key(1)];
            let reads: [(&str, &[Hash]); 3] = [("k", &keys), ("k", &[]), ("j", &one)];
            assert_eq!(
                shadow.get_derived_kinds(&reads).await.unwrap(),
                [single, vec![], vec![Some(text("j 1"))]]
            );
        }

        let blobs = Arc::new(MemoryBlobStore::new());
        let stored = blobs.put(text("stored")).await.unwrap();
        let shadow = ShadowBlobs::new(blobs);
        let written = shadow.put(text("written")).await.unwrap();
        assert_eq!(
            shadow
                .get_many(&[written, key(9), stored, written])
                .await
                .unwrap(),
            [
                Some(text("written")),
                None,
                Some(text("stored")),
                Some(text("written"))
            ]
        );
    }

    /// Whichever of a write and a `set` of one key came last is read, as a
    /// real run would have stored it last, before a flush and after, and
    /// whether the store holds it or not.
    #[tokio::test]
    async fn the_last_of_a_write_and_a_set_is_read() {
        let text = |s: &'static str| Bytes::from_static(s.as_bytes());
        let (held, missing) = (Hash([1; 32]), Hash([2; 32]));
        for set_first in [true, false] {
            for (key, first, last) in [
                (held, "other", "stored"),
                (held, "stored", "other"),
                (missing, "one", "two"),
            ] {
                let inner = Arc::new(MemoryMetaStore::new());
                inner.put_derived("k", &held, text("stored")).await.unwrap();
                let shadow = ShadowMeta::sinking(inner.clone());
                if set_first {
                    shadow.set("k", &key, text(first));
                    shadow.put_derived("k", &key, text(last)).await.unwrap();
                } else {
                    shadow.put_derived("k", &key, text(first)).await.unwrap();
                    shadow.set("k", &key, text(last));
                }
                let read = || async { shadow.get_derived("k", &key).await.unwrap() };
                assert_eq!(read().await, Some(text(last)));
                shadow.flush().await.unwrap();
                assert_eq!(read().await, Some(text(last)), "{set_first} {first} {last}");
                // A set row is held even if the store has it; a written one
                // only if it does not.
                let held = !set_first || last != "stored";
                assert_eq!(shadow.rows(), usize::from(held));
            }
        }
    }

    /// A store whose batched reads of derived rows wait to be let through.
    struct Gate {
        inner: Arc<MemoryMetaStore>,
        open: tokio::sync::Semaphore,
        waiting: tokio::sync::Notify,
    }

    #[async_trait]
    impl MetaStore for Gate {
        async fn put_changeset(&self, cs: &Changeset) -> Result<ChangesetId> {
            self.inner.put_changeset(cs).await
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
            self.inner.get_ref(name).await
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
        async fn ref_log(
            &self,
            name: Option<&str>,
            before_seq: Option<u64>,
            limit: usize,
        ) -> Result<Vec<RefLogEntry>> {
            self.inner.ref_log(name, before_seq, limit).await
        }
        async fn list_refs(&self) -> Result<std::collections::BTreeMap<String, ChangesetId>> {
            self.inner.list_refs().await
        }
        async fn get_derived(&self, kind: &str, key: &Hash) -> Result<Option<Bytes>> {
            self.inner.get_derived(kind, key).await
        }
        async fn get_derived_many(&self, kind: &str, keys: &[Hash]) -> Result<Vec<Option<Bytes>>> {
            self.waiting.notify_one();
            self.open.acquire().await.unwrap().forget();
            self.inner.get_derived_many(kind, keys).await
        }
        async fn put_derived(&self, kind: &str, key: &Hash, value: Bytes) -> Result<()> {
            self.inner.put_derived(kind, key, value).await
        }
        async fn delete_derived_kind(&self, kind: &str) -> Result<u64> {
            self.inner.delete_derived_kind(kind).await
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

    /// While a flush reads the store, the rows it is deciding on are still
    /// read as written, and a row written meanwhile is not lost to it.
    #[tokio::test]
    async fn rows_are_read_as_written_while_a_flush_reads_the_store() {
        let text = |s: &'static str| Bytes::from_static(s.as_bytes());
        let (held, missing) = (Hash([1; 32]), Hash([2; 32]));
        let inner = Arc::new(MemoryMetaStore::new());
        inner.put_derived("k", &held, text("stored")).await.unwrap();
        let gate = Arc::new(Gate {
            inner,
            open: tokio::sync::Semaphore::new(0),
            waiting: tokio::sync::Notify::new(),
        });
        let shadow = ShadowMeta::sinking(gate.clone());
        shadow.put_derived("k", &held, text("other")).await.unwrap();
        shadow
            .put_derived("k", &missing, text("one"))
            .await
            .unwrap();
        let flush = tokio::spawn({
            let shadow = shadow.clone();
            async move { shadow.flush().await.unwrap() }
        });
        gate.waiting.notified().await;
        let read = |key| {
            let shadow = shadow.clone();
            async move { shadow.get_derived("k", &key).await.unwrap() }
        };
        assert_eq!(read(held).await, Some(text("other")));
        assert_eq!(read(missing).await, Some(text("one")));
        shadow
            .put_derived("k", &missing, text("two"))
            .await
            .unwrap();
        gate.open.add_permits(1);
        let done = flush.await.unwrap();
        assert_eq!(done, Flushed { read: 2, kept: 1 });
        assert_eq!(read(held).await, Some(text("other")));
        assert_eq!(read(missing).await, Some(text("two")));
        gate.open.add_permits(1);
        assert_eq!(shadow.flush().await.unwrap(), Flushed { read: 1, kept: 1 });
        assert_eq!(read(missing).await, Some(text("two")));
        assert_eq!(shadow.rows(), 2);
    }
}
