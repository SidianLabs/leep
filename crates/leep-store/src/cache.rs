use std::collections::{BTreeMap, HashMap};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::Mutex;

use async_trait::async_trait;
use bytes::Bytes;
use leep_core::{BlobMeta, BlobStore, Hash, Result};

/// Cache counters since construction.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct CacheStats {
    pub hits: u64,
    pub misses: u64,
    pub entries: usize,
    pub bytes: usize,
}

/// Bytes that keep alive no more memory than they hold: the only thing an
/// [`Lru`] takes, so that its byte count, which `--cache-bytes` bounds, is
/// the memory it keeps. A `Bytes` from elsewhere may be a slice of a larger
/// buffer (a blob of a batch upload is a slice of the request body), and
/// cached as it is would keep the whole buffer alive while charged for the
/// slice. `Bytes` cannot tell, so bytes from elsewhere are copied.
#[derive(Clone)]
pub(crate) struct Owned {
    data: Bytes,
    /// The allocation `data` keeps alive, which an [`Lru`] charges with its
    /// bookkeeping ([`charge`]).
    kept: usize,
}

impl Owned {
    /// A copy of `data`, which may be part of a larger buffer.
    pub(crate) fn copy(data: &[u8]) -> Owned {
        Owned {
            data: Bytes::copy_from_slice(data),
            kept: data.len(),
        }
    }

    /// `data` without a copy: a vector owns only its allocation, trimmed
    /// here when it is much larger than the contents, and charged in full.
    pub(crate) fn from_vec(mut data: Vec<u8>) -> Owned {
        if data.capacity() - data.len() > data.len() / 8 + 64 {
            data.shrink_to_fit();
        }
        let kept = data.capacity();
        Owned {
            data: Bytes::from(data),
            kept,
        }
    }

    pub(crate) fn bytes(&self) -> Bytes {
        self.data.clone()
    }
}

/// What malloc takes for `n` bytes: an 8-byte header, rounded up to 16,
/// and never less than 32 (glibc, which the server runs on; as
/// `leep_derive`'s `cache_cost::heap`).
const fn heap(n: usize) -> usize {
    if n == 0 {
        0
    } else {
        let c = (n + 8 + 15) & !15;
        if c < 32 {
            32
        } else {
            c
        }
    }
}

/// An [`Lru`] entry's bookkeeping: its map slot (key, `Bytes`, tick and
/// charge: 80 bytes) at the map's load, its place in the order tree (40
/// bytes in nodes of 11) and the header a `Bytes` allocates when a hit
/// first clones it. Measured at 275 to 320 bytes, for blobs of 8 bytes to
/// 70 KB (`tests::small_blobs_hold_about_their_charge`).
const LRU_ENTRY_BYTES: usize = 296;

/// What an [`Lru`] charges for bytes that keep `kept` alive.
pub(crate) const fn charge(kept: usize) -> usize {
    heap(kept) + LRU_ENTRY_BYTES
}

/// Shared with the pack reader's cache of decoded objects.
#[derive(Default)]
pub(crate) struct Lru {
    /// The bytes, their last use and what they are charged.
    map: HashMap<Hash, (Bytes, u64, usize)>,
    order: BTreeMap<u64, Hash>,
    tick: u64,
    bytes: usize,
}

impl Lru {
    pub(crate) fn bytes(&self) -> usize {
        self.bytes
    }

    #[cfg(any(test, feature = "test-hooks"))]
    pub(crate) fn len(&self) -> usize {
        self.map.len()
    }

    /// What it holds, least recently used first.
    #[cfg(any(test, feature = "test-hooks"))]
    pub(crate) fn order(&self) -> Vec<Hash> {
        self.order.values().copied().collect()
    }

    pub(crate) fn get(&mut self, hash: &Hash) -> Option<Bytes> {
        let (data, old, _) = self.map.get_mut(hash)?;
        self.order.remove(old);
        self.tick += 1;
        *old = self.tick;
        self.order.insert(self.tick, *hash);
        Some(data.clone())
    }

    /// [`get`](Self::get) without counting as a use: a walk that passes
    /// through leaves the order as it was.
    pub(crate) fn peek(&self, hash: &Hash) -> Option<Bytes> {
        self.map.get(hash).map(|(data, _, _)| data.clone())
    }

    pub(crate) fn insert(&mut self, hash: Hash, data: Owned, capacity: usize) {
        let Owned { data, kept } = data;
        let kept = charge(kept);
        if kept > capacity {
            return;
        }
        if self.map.contains_key(&hash) {
            self.get(&hash);
            return;
        }
        self.tick += 1;
        self.bytes += kept;
        self.order.insert(self.tick, hash);
        self.map.insert(hash, (data, self.tick, kept));
        self.evict_over(capacity);
    }

    pub(crate) fn remove(&mut self, hash: &Hash) {
        if let Some((_, tick, kept)) = self.map.remove(hash) {
            self.order.remove(&tick);
            self.bytes -= kept;
        }
    }

    fn evict_over(&mut self, capacity: usize) {
        while self.bytes > capacity {
            let Some((_, victim)) = self.order.pop_first() else {
                break;
            };
            if let Some((_, _, kept)) = self.map.remove(&victim) {
                self.bytes -= kept;
            }
        }
    }
}

/// Bounded LRU cache (by total bytes) in front of any `BlobStore`. Safe
/// without invalidation because blobs are immutable. Blobs larger than the
/// capacity are never cached.
pub struct CachedBlobStore<S> {
    inner: S,
    capacity: usize,
    lru: Mutex<Lru>,
    hits: AtomicU64,
    misses: AtomicU64,
}

impl<S: BlobStore> CachedBlobStore<S> {
    pub fn new(inner: S, capacity_bytes: usize) -> Self {
        Self {
            inner,
            capacity: capacity_bytes,
            lru: Mutex::default(),
            hits: AtomicU64::new(0),
            misses: AtomicU64::new(0),
        }
    }

    pub fn inner(&self) -> &S {
        &self.inner
    }

    /// A copy of `data` to cache, or `None` when it would not be cached
    /// (too large): made before taking the lock, which a copy of up to the
    /// capacity should not hold.
    fn copy_for(&self, data: &[u8]) -> Option<Owned> {
        (data.len() <= self.capacity).then(|| Owned::copy(data))
    }

    fn keep(&self, hash: Hash, data: &[u8]) {
        if let Some(owned) = self.copy_for(data) {
            let mut lru = self.lru.lock().unwrap();
            lru.insert(hash, owned, self.capacity);
            Self::publish(&lru);
        }
    }

    /// Mirror occupancy into the gauges. Called with the lock held so the
    /// two values are consistent. Hits and misses are counted at the source.
    fn publish(lru: &Lru) {
        metrics::gauge!("leep_blob_cache_entries").set(lru.map.len() as f64);
        metrics::gauge!("leep_blob_cache_bytes").set(lru.bytes as f64);
    }

    /// What the cache holds, least recently used first.
    #[cfg(feature = "test-hooks")]
    pub fn held(&self) -> Vec<Hash> {
        self.lru.lock().unwrap().order()
    }

    pub fn stats(&self) -> CacheStats {
        let lru = self.lru.lock().unwrap();
        CacheStats {
            hits: self.hits.load(Ordering::Relaxed),
            misses: self.misses.load(Ordering::Relaxed),
            entries: lru.map.len(),
            bytes: lru.bytes,
        }
    }
}

#[async_trait]
impl<S: BlobStore> BlobStore for CachedBlobStore<S> {
    async fn put_with_hash(&self, hash: Hash, data: Bytes) -> Result<()> {
        self.inner.put_with_hash(hash, data.clone()).await?;
        self.keep(hash, &data);
        Ok(())
    }

    /// One `put_many` of the inner store, so a backend that packs a batch
    /// sees it whole; every item is then cached as a lone put caches it.
    async fn put_many(&self, items: Vec<(Hash, Bytes)>) -> Result<Vec<Hash>> {
        let durable = self.inner.put_many(items.clone()).await?;
        // Copied: the items of a batch upload are slices of its body.
        let owned: Vec<(Hash, Owned)> = items
            .iter()
            .filter_map(|(h, d)| Some((*h, self.copy_for(d)?)))
            .collect();
        drop(items);
        let mut lru = self.lru.lock().unwrap();
        for (hash, data) in owned {
            lru.insert(hash, data, self.capacity);
        }
        Self::publish(&lru);
        Ok(durable)
    }

    async fn get(&self, hash: &Hash) -> Result<Option<Bytes>> {
        if let Some(d) = self.lru.lock().unwrap().get(hash) {
            self.hits.fetch_add(1, Ordering::Relaxed);
            metrics::counter!("leep_blob_cache_hits_total").increment(1);
            return Ok(Some(d));
        }
        self.misses.fetch_add(1, Ordering::Relaxed);
        metrics::counter!("leep_blob_cache_misses_total").increment(1);
        let found = self.inner.get(hash).await?;
        if let Some(d) = &found {
            self.keep(*hash, d);
        }
        Ok(found)
    }

    /// Hits from the cache; the misses in one `get_many` of the inner store.
    async fn get_many(&self, hashes: &[Hash]) -> Result<Vec<Option<Bytes>>> {
        let mut out = Vec::with_capacity(hashes.len());
        let mut misses = Vec::new();
        {
            let mut lru = self.lru.lock().unwrap();
            for (i, h) in hashes.iter().enumerate() {
                let hit = lru.get(h);
                if hit.is_none() {
                    misses.push(i);
                }
                out.push(hit);
            }
        }
        let hits = (hashes.len() - misses.len()) as u64;
        self.hits.fetch_add(hits, Ordering::Relaxed);
        self.misses
            .fetch_add(misses.len() as u64, Ordering::Relaxed);
        metrics::counter!("leep_blob_cache_hits_total").increment(hits);
        metrics::counter!("leep_blob_cache_misses_total").increment(misses.len() as u64);
        if misses.is_empty() {
            return Ok(out);
        }
        let asked: Vec<Hash> = misses.iter().map(|&i| hashes[i]).collect();
        let found = self.inner.get_many(&asked).await?;
        if found.len() != asked.len() {
            return Err(leep_core::Error::Storage(format!(
                "get_many answered {} of {} blobs",
                found.len(),
                asked.len()
            )));
        }
        let owned: Vec<(Hash, Owned)> = misses
            .iter()
            .zip(&found)
            .filter_map(|(&i, d)| Some((hashes[i], self.copy_for(d.as_ref()?)?)))
            .collect();
        for (i, d) in misses.into_iter().zip(found) {
            out[i] = d;
        }
        let mut lru = self.lru.lock().unwrap();
        for (hash, data) in owned {
            lru.insert(hash, data, self.capacity);
        }
        Self::publish(&lru);
        Ok(out)
    }

    async fn read_order(&self, hashes: &[Hash]) -> Result<Vec<usize>> {
        self.inner.read_order(hashes).await
    }

    async fn read_lens(&self, hashes: &[Hash]) -> Result<Vec<Option<u64>>> {
        self.inner.read_lens(hashes).await
    }

    /// Hits from the cache, left where they were in its order; the misses
    /// from the inner store's own passing read, and not kept.
    async fn get_many_passing(&self, hashes: &[Hash]) -> Result<Vec<Option<Bytes>>> {
        let mut out = Vec::with_capacity(hashes.len());
        let mut misses = Vec::new();
        {
            let lru = self.lru.lock().unwrap();
            for (i, h) in hashes.iter().enumerate() {
                let hit = lru.peek(h);
                if hit.is_none() {
                    misses.push(i);
                }
                out.push(hit);
            }
        }
        let hits = (hashes.len() - misses.len()) as u64;
        self.hits.fetch_add(hits, Ordering::Relaxed);
        self.misses
            .fetch_add(misses.len() as u64, Ordering::Relaxed);
        metrics::counter!("leep_blob_cache_hits_total").increment(hits);
        metrics::counter!("leep_blob_cache_misses_total").increment(misses.len() as u64);
        if misses.is_empty() {
            return Ok(out);
        }
        let asked: Vec<Hash> = misses.iter().map(|&i| hashes[i]).collect();
        let found = self.inner.get_many_passing(&asked).await?;
        if found.len() != asked.len() {
            return Err(leep_core::Error::Storage(format!(
                "get_many_passing answered {} of {} blobs",
                found.len(),
                asked.len()
            )));
        }
        for (i, d) in misses.into_iter().zip(found) {
            out[i] = d;
        }
        Ok(out)
    }

    async fn list_page(&self, after: Option<Hash>, limit: usize) -> Result<Vec<BlobMeta>> {
        self.inner.list_page(after, limit).await
    }

    /// Evicts after the inner delete. A `get` racing with a delete can
    /// re-cache the blob; only garbage collection deletes, and it never reads
    /// the blobs it deletes.
    async fn delete(&self, hash: &Hash) -> Result<()> {
        self.inner.delete(hash).await?;
        self.lru.lock().unwrap().remove(hash);
        Ok(())
    }

    async fn warm(&self) -> Result<()> {
        self.inner.warm().await
    }

    /// Always asks the inner store. GC may delete a blob from another process
    /// while it is still cached here; answering from the cache would let a
    /// client skip re-uploading a blob that is gone from durable storage.
    async fn contains(&self, hash: &Hash) -> Result<bool> {
        self.inner.contains(hash).await
    }

    /// A hit is checked against the inner store, as `contains` does; a miss
    /// is the inner store's answer, cached.
    async fn get_stored(&self, hash: &Hash) -> Result<Option<Bytes>> {
        let hit = self.lru.lock().unwrap().get(hash);
        if let Some(d) = hit {
            self.hits.fetch_add(1, Ordering::Relaxed);
            metrics::counter!("leep_blob_cache_hits_total").increment(1);
            return Ok(self.inner.contains(hash).await?.then_some(d));
        }
        self.misses.fetch_add(1, Ordering::Relaxed);
        metrics::counter!("leep_blob_cache_misses_total").increment(1);
        let found = self.inner.get_stored(hash).await?;
        if let Some(d) = &found {
            self.keep(*hash, d);
        }
        Ok(found)
    }

    /// A hit the inner store confirms, as for `get_stored`; anything else is
    /// the inner store's exact answer, cached.
    async fn get_exact(&self, hash: &Hash) -> Result<Option<Bytes>> {
        let hit = self.lru.lock().unwrap().get(hash);
        match hit {
            Some(d) => {
                self.hits.fetch_add(1, Ordering::Relaxed);
                metrics::counter!("leep_blob_cache_hits_total").increment(1);
                if self.inner.contains(hash).await? {
                    return Ok(Some(d));
                }
            }
            None => {
                self.misses.fetch_add(1, Ordering::Relaxed);
                metrics::counter!("leep_blob_cache_misses_total").increment(1);
            }
        }
        let found = self.inner.get_exact(hash).await?;
        if let Some(d) = &found {
            self.keep(*hash, d);
        }
        Ok(found)
    }

    /// Always asks the inner store, as `contains` does.
    async fn contains_many(&self, hashes: &[Hash]) -> Result<Vec<bool>> {
        self.inner.contains_many(hashes).await
    }

    async fn flush(&self, named: &[Hash]) -> Result<()> {
        self.inner.flush(named).await
    }

    async fn flush_blobs(&self, hashes: &[Hash]) -> Result<()> {
        self.inner.flush_blobs(hashes).await
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use leep_core::memory::{check_blob_store_contract, MemoryBlobStore};

    #[tokio::test]
    async fn passes_contract() {
        check_blob_store_contract(&CachedBlobStore::new(MemoryBlobStore::new(), 1024)).await;
        check_blob_store_contract(&CachedBlobStore::new(MemoryBlobStore::new(), 0)).await;
    }

    /// A vector's spare capacity, kept when too small to trim, is charged.
    #[test]
    fn a_vector_is_charged_its_allocation() {
        let mut v = Vec::with_capacity(1000);
        v.resize(900, 7u8);
        let cap = v.capacity();
        assert!(cap >= 1000);
        let mut lru = Lru::default();
        lru.insert(Hash::of_blob(&v), Owned::from_vec(v), 1 << 20);
        assert_eq!(lru.bytes(), charge(cap));
        // One much larger than its contents is trimmed first.
        let mut v = Vec::with_capacity(4096);
        v.resize(100, 7u8);
        let mut lru = Lru::default();
        lru.insert(Hash::of_blob(&v), Owned::from_vec(v), 1 << 20);
        assert!(lru.bytes() < charge(4096), "{}", lru.bytes());
        lru.remove(&Hash::of_blob(&[7u8; 100]));
        assert_eq!(lru.bytes(), 0);
    }

    #[tokio::test]
    async fn hits_misses_and_eviction() {
        let inner = MemoryBlobStore::new();
        let a = inner.put(Bytes::from(vec![1u8; 40])).await.unwrap();
        let b = inner.put(Bytes::from(vec![2u8; 40])).await.unwrap();
        let c = inner.put(Bytes::from(vec![3u8; 40])).await.unwrap();
        let big = inner.put(Bytes::from(vec![4u8; 5000])).await.unwrap();
        // Room for two of the small ones.
        let cache = CachedBlobStore::new(inner, 2 * charge(40) + 10);

        cache.get(&a).await.unwrap();
        cache.get(&a).await.unwrap();
        assert_eq!((cache.stats().hits, cache.stats().misses), (1, 1));
        cache.get(&b).await.unwrap();
        cache.get(&a).await.unwrap(); // a is now most recent
        cache.get(&c).await.unwrap(); // evicts b
        assert_eq!(cache.stats().bytes, 2 * charge(40));
        let before = cache.stats();
        cache.get(&a).await.unwrap();
        assert_eq!(cache.stats().hits, before.hits + 1);
        cache.get(&b).await.unwrap();
        assert_eq!(cache.stats().misses, before.misses + 1);

        cache.get(&big).await.unwrap();
        assert!(cache.stats().bytes <= 2 * charge(40) + 10);
        assert!(cache.get(&Hash::of_blob(b"nope")).await.unwrap().is_none());
    }

    /// A walk's reads (`get_many_passing`) are answered from what the cache
    /// holds and from the store, but leave the cache's contents, size and
    /// order as they were.
    #[tokio::test]
    async fn passing_reads_use_the_cache_and_leave_it_as_it_was() {
        let inner = MemoryBlobStore::new();
        let a = inner.put(Bytes::from_static(b"a")).await.unwrap();
        let b = inner.put(Bytes::from_static(b"b")).await.unwrap();
        let c = inner.put(Bytes::from_static(b"c")).await.unwrap();
        let absent = Hash::of_blob(b"nope");
        // Room for two of them.
        let cap = 2 * charge(Owned::copy(b"a").kept);
        let cache = CachedBlobStore::new(inner, cap);
        cache.get(&a).await.unwrap();
        cache.get(&b).await.unwrap();
        let held = (cache.stats().entries, cache.stats().bytes);
        assert_eq!(held.0, 2);
        // `a` is answered from the cache: the store no longer has it.
        cache.inner().delete(&a).await.unwrap();
        let got = cache.get_many_passing(&[a, c, absent, a]).await.unwrap();
        assert_eq!(
            got,
            vec![
                Some(Bytes::from_static(b"a")),
                Some(Bytes::from_static(b"c")),
                None,
                Some(Bytes::from_static(b"a"))
            ]
        );
        assert_eq!((cache.stats().hits, cache.stats().misses), (2, 4));
        assert_eq!(
            (cache.stats().entries, cache.stats().bytes),
            held,
            "nothing new is kept"
        );
        assert_eq!(cache.get_many_passing(&[]).await.unwrap(), vec![]);
        // `c` was not kept, and `a` is still the oldest: keeping `c` now
        // evicts `a`, not `b`.
        cache.get(&c).await.unwrap();
        assert_eq!(cache.stats().misses, 5, "c was not kept");
        assert_eq!(cache.get(&b).await.unwrap(), Some(Bytes::from_static(b"b")));
        assert_eq!(cache.stats().hits, 3, "b stayed");
        assert_eq!(cache.get(&a).await.unwrap(), None, "a went first");
    }

    #[tokio::test]
    async fn get_many_serves_hits_and_caches_misses() {
        let inner = MemoryBlobStore::new();
        let a = inner.put(Bytes::from_static(b"a")).await.unwrap();
        let b = inner.put(Bytes::from_static(b"b")).await.unwrap();
        let absent = Hash::of_blob(b"nope");
        let cache = CachedBlobStore::new(inner, 1024);
        cache.get(&a).await.unwrap();
        let got = cache.get_many(&[b, absent, a, b]).await.unwrap();
        assert_eq!(
            got,
            vec![
                Some(Bytes::from_static(b"b")),
                None,
                Some(Bytes::from_static(b"a")),
                Some(Bytes::from_static(b"b"))
            ]
        );
        // `a` was a hit; `b` (asked twice) and `absent` went to the store.
        assert_eq!((cache.stats().hits, cache.stats().misses), (1, 4));
        cache.get(&b).await.unwrap();
        assert_eq!(cache.stats().hits, 2, "a miss is cached");
    }

    #[tokio::test]
    async fn delete_evicts_from_cache() {
        let cache = CachedBlobStore::new(MemoryBlobStore::new(), 1024);
        let h = cache.put(Bytes::from_static(b"gone")).await.unwrap();
        let keep = cache.put(Bytes::from_static(b"kept")).await.unwrap();
        cache.delete(&h).await.unwrap();
        assert!(cache.get(&h).await.unwrap().is_none());
        assert!(!cache.contains(&h).await.unwrap());
        assert_eq!(cache.stats().entries, 1);
        assert_eq!(cache.stats().bytes, charge(4));
        assert!(cache.contains(&keep).await.unwrap());
    }

    /// Another process (GC) deleting from the durable store must be visible
    /// to `contains` even while the blob is still cached.
    #[tokio::test]
    async fn contains_reflects_external_deletes() {
        let cache = CachedBlobStore::new(MemoryBlobStore::new(), 1024);
        let h = cache.put(Bytes::from_static(b"cached")).await.unwrap();
        cache.inner().delete(&h).await.unwrap();
        assert!(!cache.contains(&h).await.unwrap());
        assert!(cache.get(&h).await.unwrap().is_some(), "still cached");
        assert_eq!(cache.get_stored(&h).await.unwrap(), None);
    }

    #[tokio::test]
    async fn put_writes_through_and_populates() {
        let cache = CachedBlobStore::new(MemoryBlobStore::new(), 1024);
        let h = cache.put(Bytes::from_static(b"data")).await.unwrap();
        assert!(cache.inner().contains(&h).await.unwrap());
        cache.get(&h).await.unwrap();
        assert_eq!((cache.stats().hits, cache.stats().misses), (1, 0));
    }

    /// A failed read or write through the cache leaves nothing behind that
    /// could be served as if it had succeeded.
    #[tokio::test]
    async fn failed_calls_leave_no_cache_entry() {
        use leep_testkit::{is_injected, Fault, FaultPlan, FaultyBlobStore, Op};
        let plan = FaultPlan::new(1);
        plan.script(Op::Put, 1, Fault::Fail)
            .script(Op::Put, 2, Fault::FailAfter)
            .script(Op::Get, 1, Fault::Fail);
        let mem = std::sync::Arc::new(MemoryBlobStore::new());
        let cache = CachedBlobStore::new(FaultyBlobStore::new(mem.clone(), plan.clone()), 1024);
        let (a, b) = (Bytes::from_static(b"a"), Bytes::from_static(b"b"));
        assert!(is_injected(&cache.put(a.clone()).await.unwrap_err()));
        assert!(is_injected(&cache.put(b.clone()).await.unwrap_err()));
        assert_eq!(cache.stats().entries, 0, "nothing cached for a failed put");
        // The second put did apply underneath; the first never did.
        assert!(!mem.contains(&Hash::of_blob(&a)).await.unwrap());
        assert!(mem.contains(&Hash::of_blob(&b)).await.unwrap());
        assert!(is_injected(
            &cache.get(&Hash::of_blob(&b)).await.unwrap_err()
        ));
        assert_eq!(cache.stats().entries, 0);
        assert_eq!(cache.get(&Hash::of_blob(&b)).await.unwrap().unwrap(), b);
        assert_eq!(cache.put(a.clone()).await.unwrap(), Hash::of_blob(&a));
        assert_eq!(cache.stats().entries, 2);
    }

    /// Buffers alive now, counted by [`Tracked`].
    #[derive(Clone, Default)]
    struct Live(std::sync::Arc<AtomicU64>);

    impl Live {
        fn now(&self) -> u64 {
            self.0.load(Ordering::SeqCst)
        }

        /// A buffer of `size` bytes starting with `head`, counted while alive.
        fn buffer(&self, head: &[u8], size: usize) -> Bytes {
            // A pattern, so slices at different offsets differ.
            let mut v: Vec<u8> = (0..size.max(head.len())).map(|k| (k % 251) as u8).collect();
            v[..head.len()].copy_from_slice(head);
            self.0.fetch_add(1, Ordering::SeqCst);
            Bytes::from_owner(Tracked(v, self.clone()))
        }
    }

    struct Tracked(Vec<u8>, Live);

    impl AsRef<[u8]> for Tracked {
        fn as_ref(&self) -> &[u8] {
            &self.0
        }
    }

    impl Drop for Tracked {
        fn drop(&mut self) {
            self.1 .0.fetch_sub(1, Ordering::SeqCst);
        }
    }

    /// Keeps copies of what it is given, as a disk does, and answers each
    /// read with a slice of a fresh 1 MiB buffer, as a read out of a larger
    /// frame might: so only the cache can keep a buffer alive.
    struct Disk {
        inner: MemoryBlobStore,
        live: Live,
    }

    #[async_trait]
    impl BlobStore for Disk {
        async fn put_with_hash(&self, hash: Hash, data: Bytes) -> Result<()> {
            self.inner
                .put_with_hash(hash, Bytes::copy_from_slice(&data))
                .await
        }

        async fn get(&self, hash: &Hash) -> Result<Option<Bytes>> {
            Ok(self.inner.get(hash).await?.map(|d| {
                let buf = self.live.buffer(&d, 1 << 20);
                buf.slice(..d.len())
            }))
        }

        async fn list_page(&self, after: Option<Hash>, limit: usize) -> Result<Vec<BlobMeta>> {
            self.inner.list_page(after, limit).await
        }

        async fn delete(&self, hash: &Hash) -> Result<()> {
            self.inner.delete(hash).await
        }
    }

    fn disk(live: &Live) -> CachedBlobStore<Disk> {
        CachedBlobStore::new(
            Disk {
                inner: MemoryBlobStore::new(),
                live: live.clone(),
            },
            256 << 20,
        )
    }

    /// Blobs that are slices of one large buffer (as a batch upload's are
    /// of its body) are cached without keeping the buffer alive.
    #[tokio::test]
    async fn cached_slices_do_not_keep_their_buffer() {
        let live = Live::default();
        let cache = disk(&live);
        let body = live.buffer(b"", 8 << 20);
        let items: Vec<(Hash, Bytes)> = (0..10)
            .map(|i| {
                let d = body.slice(i * 100..i * 100 + 50);
                (Hash::of_blob(&d), d)
            })
            .collect();
        let alone = body.slice(4096..4100);
        cache
            .put_with_hash(Hash::of_blob(&alone), alone.clone())
            .await
            .unwrap();
        cache.put_many(items.clone()).await.unwrap();
        let expect: Vec<(Hash, Vec<u8>)> = items.iter().map(|(h, d)| (*h, d.to_vec())).collect();
        drop((body, items, alone));
        assert_eq!(live.now(), 0, "a cached slice kept its 8 MiB buffer alive");
        let stats = cache.stats();
        assert_eq!(
            stats.bytes,
            10 * charge(50) + charge(4),
            "charged for what it keeps"
        );
        for (h, d) in expect {
            assert_eq!(cache.get(&h).await.unwrap().unwrap(), d);
        }
        assert_eq!(cache.stats().hits, 10);
        assert_eq!(live.now(), 0, "hits do not read the store");
    }

    /// What every read path caches is a copy, not the buffer the store
    /// answered with.
    #[tokio::test]
    async fn reads_cache_copies_not_the_store_buffers() {
        let live = Live::default();
        let cache = disk(&live);
        let mut hashes = Vec::new();
        for i in 0..6 {
            let d = Bytes::from(format!("blob {i}"));
            hashes.push(Hash::of_blob(&d));
            cache.inner().put_with_hash(hashes[i], d).await.unwrap();
        }
        let got = (
            cache.get(&hashes[0]).await.unwrap(),
            cache.get_stored(&hashes[1]).await.unwrap(),
            cache.get_exact(&hashes[2]).await.unwrap(),
            cache.get_many(&hashes[3..]).await.unwrap(),
        );
        assert!(live.now() > 0, "the answers are slices of store buffers");
        drop(got);
        assert_eq!(
            live.now(),
            0,
            "a read kept its store buffer alive in the cache"
        );
        assert_eq!(cache.stats().entries, 6);
        for (i, h) in hashes.iter().enumerate() {
            assert_eq!(cache.get(h).await.unwrap().unwrap(), format!("blob {i}"));
        }
        assert_eq!(live.now(), 0, "all six are hits");
    }

    /// The worst case for a cache charged by slice length: many batches,
    /// each leaving one tiny blob cached. Each would keep its whole body
    /// alive, 64 MiB for 1 KiB of cache, and far past the capacity with
    /// real 8 MiB bodies; copied, only the blobs stay.
    #[tokio::test]
    async fn one_cached_blob_per_batch_keeps_no_body() {
        let live = Live::default();
        let cache = disk(&live);
        for i in 0..64u32 {
            let body = live.buffer(&i.to_le_bytes(), 1 << 20);
            let tiny = body.slice(..16);
            cache
                .put_many(vec![(Hash::of_blob(&tiny), tiny)])
                .await
                .unwrap();
        }
        assert_eq!(live.now(), 0, "cached blobs kept their batch bodies alive");
        let stats = cache.stats();
        assert_eq!((stats.entries, stats.bytes), (64, 64 * charge(16)));
    }

    /// Small, middle and large blobs, each read once as a hit reads it: the
    /// cache holds about what it is charged, by malloc's own count. Alone in
    /// a process (this binary again), since that count is every thread's.
    #[cfg(all(target_os = "linux", target_env = "gnu"))]
    #[test]
    fn small_blobs_hold_about_their_charge() {
        const NAME: &str = "cache::tests::small_blobs_hold_about_their_charge";
        if std::env::var_os("LEEP_CACHE_COST_CHILD").is_none() {
            let out = std::process::Command::new(std::env::current_exe().unwrap())
                .args([NAME, "--exact", "--nocapture", "--test-threads=1"])
                .env("LEEP_CACHE_COST_CHILD", "1")
                // mallinfo2 counts the freed chunks glibc's per-thread
                // cache keeps as in use; without it, it counts what is held.
                .env("GLIBC_TUNABLES", "glibc.malloc.tcache_count=0")
                .output()
                .unwrap();
            let text = String::from_utf8_lossy(&out.stdout).into_owned()
                + &String::from_utf8_lossy(&out.stderr);
            println!("{text}");
            assert!(out.status.success() && text.contains("1 passed"), "{text}");
            return;
        }
        let in_use = || {
            // SAFETY: mallinfo2 only reads malloc's counters.
            let m = unsafe { libc::mallinfo2() };
            (m.uordblks + m.hblkhd) as isize
        };
        let mut off = Vec::new();
        for (len, capacity) in [
            (8, 1 << 20),
            (60, 1 << 20),
            (300, 1 << 20),
            (4000, 4 << 20),
            (70_000, 64 << 20),
        ] {
            let mut lru = Lru::default();
            let mut kept = Vec::new();
            for i in 0..(4 * capacity / charge(len)) as u32 {
                let mut d = vec![0u8; len];
                d[..len.min(4)].copy_from_slice(&i.to_le_bytes()[..len.min(4)]);
                let h = Hash::of_blob(&d);
                lru.insert(h, Owned::copy(&d), capacity);
                // A hit's clone, dropped as the caller drops it.
                kept.push(lru.get(&h));
                kept.clear();
            }
            let (entries, charged) = (lru.map.len(), lru.bytes());
            let before = in_use();
            drop(lru);
            let real = before - in_use();
            let r = real as f64 / charged as f64;
            println!(
                "{len} bytes: {entries} entries, real {:.0} charged {:.0} each: {r:.2}",
                real as f64 / entries as f64,
                charged as f64 / entries as f64
            );
            assert!(charged <= capacity);
            if !(0.8..=1.2).contains(&r) {
                off.push(format!("{len} bytes: {r:.2} of the charge"));
            }
        }
        assert!(off.is_empty(), "{off:?}");
    }
}
