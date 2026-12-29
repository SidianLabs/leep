//! The answer to `POST /v1/blobs/batch` (ADR 0111), with its blobs as zstd
//! frames when the client asked for them (ADR 0148), and the cache of what
//! blobs pack to, so clones after the first take a tree's frames from it.
//! Clones that start at the same moment may each compress a miss: there is
//! no waiting for work in flight.

use std::collections::{BTreeMap, HashMap};
use std::mem::size_of;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex, OnceLock};
use std::time::{Duration, Instant};

use bytes::Bytes;
use leep_core::blob_batch::{Encoder, Packer, ZSTD_MIN_LEN};
use leep_core::heap_size::{btree_nodes_filled, hash_room_for_one_more, hash_table, heap};
use leep_core::{Error, Hash, Result};
use leep_derive::Repo;
use tokio::sync::Semaphore;

/// Batches being compressed at once, across all requests: half the cores,
/// so a crowd of clones cannot take the whole machine. A batch that finds
/// none free goes raw, which costs bytes, never a wait or a refusal.
pub(crate) fn packers() -> &'static Arc<Semaphore> {
    static P: OnceLock<Arc<Semaphore>> = OnceLock::new();
    P.get_or_init(|| {
        let cores = std::thread::available_parallelism().map_or(2, |n| n.get());
        Arc::new(Semaphore::new((cores / 2).max(1)))
    })
}

/// Default of `--batch-frame-cache-bytes`: the packed head of most source
/// trees fits (Leep's packs to about 7 MB, a 507 MB tree of crates to 84 MB).
pub const DEFAULT_FRAME_CACHE_BYTES: usize = 128 << 20;

static FRAME_CACHE_BYTES: AtomicUsize = AtomicUsize::new(DEFAULT_FRAME_CACHE_BYTES);

/// Set from `--batch-frame-cache-bytes` before the first answer; 0 turns
/// the cache off.
pub fn set_frame_cache_bytes(bytes: usize) {
    FRAME_CACHE_BYTES.store(bytes, Ordering::Relaxed);
}

/// The process's frame cache, `None` when it is off.
pub(crate) fn frames() -> Option<&'static FrameCache> {
    static C: OnceLock<Option<FrameCache>> = OnceLock::new();
    C.get_or_init(|| match FRAME_CACHE_BYTES.load(Ordering::Relaxed) {
        0 => None,
        n => Some(FrameCache::new(n, FRAME_KEEP)),
    })
    .as_ref()
}

/// How long a used entry is safe from being pushed out by a new one. A
/// tree that packs to more than the cache would otherwise push out, in
/// each clone, what the next clone reads first, and nothing would ever hit;
/// so the cache keeps what it holds while it is in use, and a new entry
/// that finds no room is not kept.
pub(crate) const FRAME_KEEP: Duration = Duration::from_secs(5 * 60);

/// How full the nodes of the order run, of 11. It only appends at its end,
/// which leaves 6 in each node it splits, and takes out its oldest and the
/// entries used again. At 5 the count was 2 to 4% over malloc's in
/// `the_count_follows_what_the_cache_holds`; at 6, under it while reads
/// reorder the cache.
const ORDER_FILL: usize = 5;

/// What a frame takes: its buffer, and the shared count `Bytes` allocates
/// at its first clone, which handing it out or remembering it makes.
fn frame_cost(frame: &Option<Bytes>) -> usize {
    match frame {
        Some(f) if !f.is_empty() => heap(f.len()) + heap(3 * size_of::<usize>()),
        _ => 0,
    }
}

/// What blobs pack to, by hash, bounded by bytes (ADR 0148). A hash names
/// its bytes forever, so an entry is never stale; it holds the frame, or
/// that the blob stays raw. It is asked only for blobs `read_contents` has
/// just answered, so every check of a read still runs, and a blob that is
/// gone or may not be read is never answered from it. Frames are handed
/// out as `Bytes`; the lock is never held while one is made or copied.
pub(crate) struct FrameCache {
    capacity: usize,
    keep: Duration,
    lru: Mutex<FrameLru>,
}

type Slot = (Hash, (Option<Bytes>, u64, usize));

#[derive(Default)]
struct FrameLru {
    /// The frame (`None`: stays raw), the tick of its last use, its cost.
    map: HashMap<Hash, (Option<Bytes>, u64, usize)>,
    /// By tick of last use, oldest first, with the time of that use.
    order: BTreeMap<u64, (Hash, Instant)>,
    tick: u64,
    /// What the frames take.
    frames: usize,
    /// The largest `capacity()` the map has reported: its table's room,
    /// which removals do not give back.
    room: usize,
}

impl FrameLru {
    fn touch(&mut self, h: &Hash, now: Instant) -> Option<Option<Bytes>> {
        let (frame, tick, _) = self.map.get_mut(h)?;
        self.order.remove(tick);
        self.tick += 1;
        *tick = self.tick;
        self.order.insert(self.tick, (*h, now));
        Some(frame.clone())
    }

    /// What the cache holds: frames, the map's whole table and the order's
    /// nodes, so that the limit bounds memory, entries of blobs that stay
    /// raw included.
    fn bytes(&self) -> usize {
        self.bytes_with(self.room, self.order.len(), 0)
    }

    /// What it would hold with one more entry of frame cost `frame`.
    fn bytes_with_one_more(&self, frame: usize) -> usize {
        let room = hash_room_for_one_more(self.map.len(), self.map.capacity(), self.room);
        self.bytes_with(room, self.order.len() + 1, frame)
    }

    fn bytes_with(&self, room: usize, order: usize, frame: usize) -> usize {
        self.frames
            + frame
            + hash_table::<Slot>(room)
            + btree_nodes_filled::<u64, (Hash, Instant)>(order, ORDER_FILL)
    }

    fn publish(&self) {
        metrics::gauge!("leep_batch_frame_cache_bytes").set(self.bytes() as f64);
        metrics::gauge!("leep_batch_frame_cache_entries").set(self.map.len() as f64);
    }
}

impl FrameCache {
    pub(crate) fn new(capacity: usize, keep: Duration) -> Self {
        FrameCache {
            capacity,
            keep,
            lru: Mutex::default(),
        }
    }

    /// What each of `hashes` packs to: `Some(None)` stays raw, `None` is
    /// not known. A hit is a use.
    fn get<'a>(
        &self,
        hashes: impl Iterator<Item = &'a Hash>,
        now: Instant,
    ) -> Vec<Option<Option<Bytes>>> {
        let mut lru = self.lru.lock().unwrap();
        let got: Vec<_> = hashes.map(|h| lru.touch(h, now)).collect();
        drop(lru);
        let hits = got.iter().filter(|g| g.is_some()).count();
        metrics::counter!("leep_batch_frame_cache_hits_total").increment(hits as u64);
        metrics::counter!("leep_batch_frame_cache_misses_total")
            .increment((got.len() - hits) as u64);
        got
    }

    /// Keep what each blob packs to. A frame over an eighth of the cache is
    /// not kept, and a new entry pushes out only entries not used within
    /// `keep`; with no room left it is not kept.
    fn put(&self, entries: Vec<(Hash, Option<Bytes>)>, now: Instant) {
        let mut lru = self.lru.lock().unwrap();
        for (h, frame) in entries {
            let cost = frame_cost(&frame);
            if cost > self.capacity / 8 || lru.touch(&h, now).is_some() {
                continue;
            }
            while lru.bytes_with_one_more(cost) > self.capacity {
                let Some((&tick, &(old, used))) = lru.order.first_key_value() else {
                    break;
                };
                // The idle entries already pushed out stay out even when
                // this stops the loop and the new entry is not kept: they
                // were past the keep time, the next to go either way.
                if now.saturating_duration_since(used) < self.keep {
                    break;
                }
                lru.order.remove(&tick);
                if let Some((_, _, c)) = lru.map.remove(&old) {
                    lru.frames -= c;
                }
            }
            if lru.bytes_with_one_more(cost) > self.capacity {
                continue;
            }
            lru.tick += 1;
            let tick = lru.tick;
            lru.order.insert(tick, (h, now));
            lru.map.insert(h, (frame, tick, cost));
            lru.frames += cost;
            lru.room = lru.room.max(lru.map.capacity());
        }
        lru.publish();
    }

    #[cfg(test)]
    fn held(&self) -> (usize, usize) {
        let lru = self.lru.lock().unwrap();
        (lru.map.len(), lru.bytes())
    }
}

/// What packing one blob gave.
enum Packed {
    Frame(Bytes),
    /// The size or saving rule leaves it as it is, for good.
    Raw,
    /// Compression failed (no zstd context, a failed call): sent raw this
    /// time, but not remembered, since another try may get past it.
    Failed,
}

impl Packed {
    fn frame(self) -> Option<Bytes> {
        match self {
            Packed::Frame(f) => Some(f),
            Packed::Raw | Packed::Failed => None,
        }
    }
}

/// Keep what packing gave in `cache`: frames, and stays-raw marks only for
/// blobs the size and saving rules left raw, never for a failure, which
/// clones that keep coming would otherwise keep alive.
fn remember<'a>(cache: &FrameCache, made: impl Iterator<Item = (Hash, &'a Packed)>, now: Instant) {
    let entries = made
        .filter_map(|(h, p)| match p {
            Packed::Frame(f) => Some((h, Some(f.clone()))),
            Packed::Raw => Some((h, None)),
            Packed::Failed => None,
        })
        .collect();
    cache.put(entries, now);
}

/// The framed answer for `hashes` (distinct), stopping before the blob that
/// would take the blob bytes past `budget`, unless it is the first blob.
/// The budget counts raw bytes, compressed or not, so what the server holds
/// per request is bounded as before. With `packers`, the answer is version
/// 2: each read of [`leep_core::store::GET_IN_FLIGHT`] blobs takes what
/// `frames` knows of them, and packs the rest off the async workers under
/// one permit, if one is free.
pub(crate) async fn answer(
    repo: &Repo,
    hashes: &[Hash],
    budget: u64,
    packers: Option<&Arc<Semaphore>>,
    frames: Option<&FrameCache>,
) -> Result<Vec<u8>> {
    let mut out = match packers {
        Some(_) => Encoder::with_zstd(),
        None => Encoder::new(),
    };
    let mut spent = 0u64;
    let mut any_blob = false;
    for chunk in hashes.chunks(leep_core::store::GET_IN_FLIGHT) {
        let found = repo.read_contents(chunk).await?;
        let mut records: Vec<(&Hash, Option<Bytes>)> = Vec::with_capacity(chunk.len());
        let mut full = false;
        for (h, data) in chunk.iter().zip(found) {
            if let Some(d) = &data {
                let size = d.len() as u64;
                if any_blob && spent.saturating_add(size) > budget {
                    full = true;
                    break;
                }
                spent += size;
                any_blob = true;
            }
            records.push((h, data));
        }
        let mut packed: Vec<Option<Bytes>> = vec![None; records.len()];
        if let Some(packers) = packers {
            let now = Instant::now();
            let want: Vec<usize> = (0..records.len())
                .filter(|&i| {
                    records[i]
                        .1
                        .as_ref()
                        .is_some_and(|d| d.len() >= ZSTD_MIN_LEN)
                })
                .collect();
            let known = match frames {
                Some(c) => c.get(want.iter().map(|&i| records[i].0), now),
                None => vec![None; want.len()],
            };
            let mut todo = Vec::new();
            for (&i, k) in want.iter().zip(known) {
                match k {
                    Some(f) => packed[i] = f,
                    None => todo.push(i),
                }
            }
            let permit = match todo.is_empty() {
                true => None,
                false => packers.clone().try_acquire_owned().ok(),
            };
            if let Some(permit) = permit {
                let blobs: Vec<Bytes> = todo
                    .iter()
                    .map(|&i| records[i].1.clone().unwrap_or_default())
                    .collect();
                let made = tokio::task::spawn_blocking(move || {
                    let _permit = permit;
                    let mut packer = Packer::new();
                    blobs
                        .iter()
                        .map(|b| match packer.as_mut().map(|p| p.pack(b)) {
                            Ok(Ok(Some(f))) => Packed::Frame(Bytes::copy_from_slice(f)),
                            Ok(Ok(None)) => Packed::Raw,
                            Ok(Err(_)) | Err(_) => Packed::Failed,
                        })
                        .collect::<Vec<_>>()
                })
                .await
                .map_err(|e| Error::Other(format!("packing a blob batch: {e}")))?;
                if let Some(c) = frames {
                    remember(c, todo.iter().map(|&i| *records[i].0).zip(&made), now);
                }
                for (&i, p) in todo.iter().zip(made) {
                    packed[i] = p.frame();
                }
            }
        }
        for ((h, data), frame) in records.iter().zip(packed) {
            match (data, frame) {
                (None, _) => out.missing(h),
                (Some(d), Some(f)) => out.zstd(h, d.len() as u64, &f),
                (Some(d), None) => out.blob(h, d),
            }
        }
        if full || spent >= budget {
            break;
        }
    }
    Ok(out.finish())
}

#[cfg(test)]
mod tests {
    use super::*;
    use leep_core::blob_batch::{decode, Entry, VERSION, VERSION_ZSTD};
    use leep_core::memory::{MemoryBlobStore, MemoryMetaStore};

    fn text(n: usize) -> Vec<u8> {
        b"let x = compress(me);\n"
            .iter()
            .copied()
            .cycle()
            .take(n)
            .collect()
    }

    async fn repo_with(blobs: &[Vec<u8>]) -> (Repo, Vec<Hash>) {
        let repo = Repo::new(
            Arc::new(MemoryBlobStore::new()),
            Arc::new(MemoryMetaStore::new()),
        );
        let mut hashes = Vec::new();
        for b in blobs {
            hashes.push(Hash::of_blob(b));
            repo.put_blob(Bytes::from(b.clone())).await.unwrap();
        }
        (repo, hashes)
    }

    #[tokio::test]
    async fn packs_what_shrinks_and_sends_the_rest_raw() {
        let big = text(20_000);
        let (repo, mut hashes) = repo_with(&[big.clone(), b"tiny".to_vec(), Vec::new()]).await;
        hashes.push(Hash::of_blob(b"absent"));
        let free = Arc::new(Semaphore::new(1));
        let bytes = answer(&repo, &hashes, 1 << 20, Some(&free), None)
            .await
            .unwrap();
        assert_eq!(bytes[0], VERSION_ZSTD);
        assert!(bytes.len() < 2_000, "{}", bytes.len());
        let got = decode(&bytes).unwrap();
        assert!(matches!(got[0], Entry::Zstd(h, 20_000, _) if h == hashes[0]));
        assert_eq!(got[1], Entry::Blob(hashes[1], b"tiny"));
        assert_eq!(got[2], Entry::Blob(hashes[2], b""));
        assert_eq!(got[3], Entry::Missing(hashes[3]));
        assert_eq!(free.available_permits(), 1, "the permit is given back");
        // Not asked: version 1, every blob raw, as before.
        let plain = answer(&repo, &hashes, 1 << 20, None, None).await.unwrap();
        assert_eq!(plain[0], VERSION);
        assert!(matches!(decode(&plain).unwrap()[0], Entry::Blob(_, d) if d == big));
    }

    #[tokio::test]
    async fn with_no_packer_free_the_answer_goes_raw() {
        let big = text(20_000);
        let (repo, hashes) = repo_with(std::slice::from_ref(&big)).await;
        let none = Arc::new(Semaphore::new(0));
        let bytes = answer(&repo, &hashes, 1 << 20, Some(&none), None)
            .await
            .unwrap();
        assert_eq!(bytes[0], VERSION_ZSTD);
        assert_eq!(decode(&bytes).unwrap(), [Entry::Blob(hashes[0], &big[..])]);
    }

    #[tokio::test]
    async fn the_budget_counts_raw_bytes() {
        let blobs: Vec<Vec<u8>> = (0..3)
            .map(|i| {
                let mut t = text(10_000);
                t[0] = b'0' + i;
                t
            })
            .collect();
        let (repo, hashes) = repo_with(&blobs).await;
        let free = Arc::new(Semaphore::new(1));
        // Two 10,000-byte blobs fit 25,000 raw bytes, though all three
        // would fit packed.
        let bytes = answer(&repo, &hashes, 25_000, Some(&free), None)
            .await
            .unwrap();
        let got = decode(&bytes).unwrap();
        assert_eq!(got.len(), 2);
        assert!(got.iter().all(|e| matches!(e, Entry::Zstd(..))));
    }

    fn noise(n: usize) -> Vec<u8> {
        let mut out = Vec::new();
        let mut h = Hash::of_blob(b"seed");
        while out.len() < n {
            out.extend_from_slice(h.as_bytes());
            h = Hash::of_blob(h.as_bytes());
        }
        out.truncate(n);
        out
    }

    /// A known frame, and a blob known to stay raw, need no permit; a blob
    /// under the minimum gets no entry.
    #[tokio::test]
    async fn what_the_cache_knows_needs_no_permit() {
        let (big, odd) = (text(20_000), noise(20_000));
        let (repo, hashes) = repo_with(&[big.clone(), odd.clone(), b"tiny".to_vec()]).await;
        let cache = FrameCache::new(1 << 20, FRAME_KEEP);
        let free = Arc::new(Semaphore::new(1));
        answer(&repo, &hashes, 1 << 20, Some(&free), Some(&cache))
            .await
            .unwrap();
        assert_eq!(
            cache.held().0,
            2,
            "the frame and the raw one, not the tiny one"
        );
        let none = Arc::new(Semaphore::new(0));
        let bytes = answer(&repo, &hashes, 1 << 20, Some(&none), Some(&cache))
            .await
            .unwrap();
        let got = decode(&bytes).unwrap();
        assert!(matches!(got[0], Entry::Zstd(h, 20_000, _) if h == hashes[0]));
        assert_eq!(got[1], Entry::Blob(hashes[1], &odd[..]));
        assert_eq!(got[2], Entry::Blob(hashes[2], b"tiny"));
    }

    /// The store is read before the cache is asked: a blob it no longer has
    /// is missing, though the cache still holds its frame.
    #[tokio::test]
    async fn a_blob_gone_from_the_store_is_not_answered_from_the_cache() {
        let store = Arc::new(MemoryBlobStore::new());
        let repo = Repo::new(store.clone(), Arc::new(MemoryMetaStore::new()));
        let big = text(20_000);
        let h = repo.put_blob(Bytes::from(big)).await.unwrap();
        let cache = FrameCache::new(1 << 20, FRAME_KEEP);
        let free = Arc::new(Semaphore::new(1));
        answer(&repo, &[h], 1 << 20, Some(&free), Some(&cache))
            .await
            .unwrap();
        assert_eq!(cache.held().0, 1);
        leep_core::BlobStore::delete(&*store, &h).await.unwrap();
        let bytes = answer(&repo, &[h], 1 << 20, Some(&free), Some(&cache))
            .await
            .unwrap();
        assert_eq!(decode(&bytes).unwrap(), [Entry::Missing(h)]);
    }

    /// Every entry is charged its slots in the map and the order too, so
    /// entries of blobs that stay raw cannot pass the limit; a frame over
    /// an eighth of the cache is not kept.
    #[test]
    fn entries_are_charged_what_they_hold() {
        let now = Instant::now();
        let cache = FrameCache::new(4096, Duration::ZERO);
        let raw: Vec<(Hash, Option<Bytes>)> = (0..100u32)
            .map(|i| (Hash::of_blob(&i.to_be_bytes()), None))
            .collect();
        cache.put(raw, now);
        let (n, bytes) = cache.held();
        assert!(n > 0 && n < 100 && bytes <= 4096, "{n} entries, {bytes}");
        let cache = FrameCache::new(8 * 1000, Duration::ZERO);
        let frame = |n: usize| Some(Bytes::from(vec![0u8; n]));
        cache.put(vec![(Hash([1; 32]), frame(1000))], now);
        assert_eq!(cache.held().0, 0, "over an eighth");
        cache.put(vec![(Hash([2; 32]), frame(900))], now);
        let one = hash_table::<Slot>(3) + btree_nodes_filled::<u64, (Hash, Instant)>(1, ORDER_FILL);
        assert_eq!(cache.held(), (1, heap(900) + heap(24) + one));
    }

    /// Bytes malloc has handed out and not had back, mapped chunks included.
    #[cfg(all(target_os = "linux", target_env = "gnu"))]
    fn in_use() -> isize {
        // SAFETY: mallinfo2 only reads malloc's counters.
        let m = unsafe { libc::mallinfo2() };
        (m.uordblks + m.hblkhd) as isize
    }

    /// What the cache says it holds follows malloc's own count while it
    /// fills (its map doubling), while it pushes entries out and while
    /// reads reorder it, and its limit bounds that. Counted as the frame
    /// plus 160 bytes, it held 15% more than its limit. Alone in a process,
    /// since
    /// `mallinfo2` counts every thread's allocations.
    #[cfg(all(target_os = "linux", target_env = "gnu"))]
    #[test]
    #[allow(clippy::print_stdout)]
    fn the_count_follows_what_the_cache_holds() {
        const NAME: &str = "blob_batch::tests::the_count_follows_what_the_cache_holds";
        const CHILD: &str = "LEEP_FRAME_CACHE_COUNT_CHILD";
        if std::env::var_os(CHILD).is_none() {
            let out = std::process::Command::new(std::env::current_exe().unwrap())
                .args([NAME, "--exact", "--nocapture", "--test-threads=1"])
                .env(CHILD, "1")
                .output()
                .unwrap();
            let text = String::from_utf8_lossy(&out.stdout).into_owned()
                + &String::from_utf8_lossy(&out.stderr);
            println!("{text}");
            assert!(out.status.success(), "failed in its own process");
            assert!(text.contains("1 passed"), "did not run: {text}");
            return;
        }
        let limit = 8 << 20;
        let now = Instant::now();
        let body = vec![7u8; 4096];
        let mut seed = 1u64;
        let mut next = move || {
            seed = seed
                .wrapping_mul(6364136223846793005)
                .wrapping_add(1442695040888963407);
            seed >> 33
        };
        let before = in_use();
        let cache = FrameCache::new(limit, Duration::ZERO);
        let mut off = Vec::new();
        let mut check = |at: &str, cache: &FrameCache| {
            let real = in_use() - before;
            let (n, bytes) = cache.held();
            let r = real as f64 / bytes as f64;
            println!("{at}: {n} entries, real {real} reported {bytes}: {r:.2}");
            if !(0.9..=1.1).contains(&r) {
                off.push(format!("{at}: real over reported {r:.2}"));
            }
            if real as f64 > 1.02 * limit as f64 {
                off.push(format!("{at}: real {real} over the limit {limit}"));
            }
        };
        // As the server keeps them: half stay raw, half are frames of a
        // few hundred bytes to a few KiB, copied out of the packer and
        // cloned into the cache.
        let mut put = |i: u64, cache: &FrameCache| {
            let h = Hash::of_blob(&i.to_be_bytes());
            let made = match next() % 2 {
                0 => Packed::Raw,
                _ => Packed::Frame(Bytes::copy_from_slice(
                    &body[..200 + next() as usize % 3000],
                )),
            };
            remember(cache, [(h, &made)].into_iter(), now);
        };
        let mut i = 0u64;
        while cache.held().1 + 8192 < limit {
            put(i, &cache);
            i += 1;
            if i.is_multiple_of(500) {
                check(&format!("filling, {i}"), &cache);
            }
        }
        let filled = i;
        for _ in 0..3 * filled {
            put(i, &cache);
            i += 1;
            if i.is_multiple_of(2000) {
                check(&format!("pushing out, {i}"), &cache);
            }
        }
        for k in 0..2 * filled {
            let h = Hash::of_blob(&(i - 1 - k % filled).to_be_bytes());
            drop(cache.get([&h].into_iter(), now));
            if k % 2000 == 1999 {
                check(&format!("reading, {k}"), &cache);
            }
        }
        drop(cache);
        assert!(off.is_empty(), "{off:?}");
    }

    /// Only the size and saving rules leave a stays-raw mark; a blob whose
    /// compression failed is sent raw but not remembered, so the next clone
    /// tries it again.
    #[test]
    fn a_failed_pack_leaves_no_stays_raw_mark() {
        let now = Instant::now();
        let cache = FrameCache::new(1 << 20, FRAME_KEEP);
        let (f, r, x) = (Hash([1; 32]), Hash([2; 32]), Hash([3; 32]));
        let frame = Bytes::from_static(b"frame");
        let made = [Packed::Frame(frame.clone()), Packed::Raw, Packed::Failed];
        remember(&cache, [f, r, x].into_iter().zip(&made), now);
        assert_eq!(
            cache.get([f, r, x].iter(), now),
            vec![Some(Some(frame)), Some(None), None]
        );
        assert_eq!(cache.held().0, 2);
    }

    /// Two passes over a tree twice the size of the cache: a plain LRU
    /// pushes out, in each pass, what the next one reads first, and never
    /// hits; keeping what was used lately keeps half of it useful.
    #[test]
    fn a_tree_larger_than_the_cache_still_hits_on_the_part_held() {
        let pass = |cache: &FrameCache, at: Instant| -> usize {
            let mut hits = 0;
            for i in 0..100u8 {
                let h = Hash([i; 32]);
                match cache.get([&h].into_iter(), at).remove(0) {
                    Some(_) => hits += 1,
                    None => cache.put(vec![(h, Some(Bytes::from(vec![0u8; 1000])))], at),
                }
            }
            hits
        };
        let t0 = Instant::now();
        let fifty = FrameCache::new(usize::MAX, FRAME_KEEP);
        for i in 0..50u8 {
            fifty.put(
                vec![(Hash([i; 32]), Some(Bytes::from(vec![0u8; 1000])))],
                t0,
            );
        }
        let cap = fifty.held().1;
        let plain = FrameCache::new(cap, Duration::ZERO);
        assert_eq!(pass(&plain, t0), 0);
        assert_eq!(pass(&plain, t0 + Duration::from_secs(1)), 0);
        let keeping = FrameCache::new(cap, FRAME_KEEP);
        assert_eq!(pass(&keeping, t0), 0);
        assert_eq!(pass(&keeping, t0 + Duration::from_secs(1)), 50);
        // Entries not used for longer than the keep make room again.
        let later = t0 + FRAME_KEEP + Duration::from_secs(2);
        let fresh = Hash([200; 32]);
        keeping.put(vec![(fresh, Some(Bytes::from(vec![0u8; 1000])))], later);
        assert!(keeping.get([&fresh].into_iter(), later)[0].is_some());
    }
}
