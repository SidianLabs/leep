//! Rename detection over a diff (ADR 0016). The pairing is the pure
//! algorithm in `leep_core::rename`; this reads the blobs it asks for.
//!
//! All but small detections fingerprint and pair on the blocking pool, so
//! they hold no async worker. Each blocking step holds a CPU permit
//! ([`rename_permits`]) only while it runs; reads hold none. The memory of
//! the detections in progress is bounded by a wider count of their own
//! ([`rename_slots`]): each holds at most `max_lines` fingerprinted lines
//! (16 bytes each, 64 MB at the default), a chunk of [`CHUNK_BYTES`] and
//! [`CONCURRENCY`] blobs of at most 1 MiB being read, and while it pairs
//! about 150 MB more at the limits. A detection stops reading once its
//! lines pass the limit, the answer being known, and stops its blocking
//! work at the next file or sort once its caller stops waiting.

use std::collections::HashMap;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, OnceLock};

use bytes::Bytes;
use futures_util::{stream, StreamExt};
use leep_core::api::DiffEntry;
use leep_core::rename::{split_entries, Detected, Fingerprint, RenameDetector, RenameOptions};
use leep_core::{Error, Hash, Result};
use tokio::sync::{OwnedSemaphorePermit, Semaphore};

use crate::Repo;

/// Blobs read at once. Only fingerprints are kept, so memory stays small.
const CONCURRENCY: usize = 16;

/// Diff entries up to which a detection sorts and pairs exact renames where
/// it is called, a few milliseconds; past it that is done on the blocking
/// pool too, and the entries are split in pieces between yields.
const INLINE_ENTRIES: usize = 20_000;
/// Candidates up to which a detection runs where it is called: its pairing
/// then takes a few milliseconds at most.
const INLINE_PAIRS: u64 = 10_000;
const INLINE_BYTES: u64 = 64 << 10;
/// Blobs read between yields, so reads that a cache answers at once share
/// the worker.
const READS_PER_YIELD: usize = 256;

/// Blob bytes fingerprinted by one blocking task.
const CHUNK_BYTES: usize = 8 << 20;

impl Repo {
    /// Pair the deleted and added files of `entries`. Exact renames cost no
    /// blob reads; similarity reads each candidate blob once.
    pub async fn detect_renames(
        &self,
        entries: &[DiffEntry],
        opts: &RenameOptions,
    ) -> Result<Detected> {
        if entries.len() > INLINE_ENTRIES {
            let _slot = acquire(rename_slots()).await?;
            let (mut deleted, mut added) = (Vec::new(), Vec::new());
            for part in entries.chunks(4096) {
                let (d, a) = split_entries(part);
                deleted.extend(d);
                added.extend(a);
                tokio::task::yield_now().await;
            }
            let opts = *opts;
            let det = blocking(move || RenameDetector::new(deleted, added, opts)).await?;
            return self.detect_off(det).await;
        }
        let (deleted, added) = split_entries(entries);
        let det = RenameDetector::new(deleted, added, *opts);
        let (pairs, bytes) = det.candidates();
        if pairs == 0 {
            return Ok(det.finish(&HashMap::new()));
        }
        if pairs <= INLINE_PAIRS && bytes <= INLINE_BYTES {
            let mut fingerprints = HashMap::new();
            let mut rows = self.candidate_blobs(det.wanted());
            while let Some(row) = rows.next().await {
                let (h, data) = row?;
                if let Some(fp) = Fingerprint::of(&data) {
                    fingerprints.insert(h, fp);
                }
            }
            drop(rows);
            return Ok(det.finish(&fingerprints));
        }
        let _slot = acquire(rename_slots()).await?;
        self.detect_off(det).await
    }

    /// The similarity stage of `det` with its work on the blocking pool;
    /// the caller holds a [`rename_slots`] slot.
    async fn detect_off(&self, det: RenameDetector) -> Result<Detected> {
        let stop = Stop::default();
        let max_lines = det.max_lines();
        let (det, wanted) = blocking(move || {
            let wanted = det.wanted();
            (det, wanted)
        })
        .await?;
        let mut fingerprints = Vec::new();
        let mut lines = 0u64;
        let (mut chunk, mut chunk_bytes) = (Vec::new(), 0);
        let mut rows = self.candidate_blobs(wanted);
        let mut read = 0usize;
        loop {
            let row = rows.next().await.transpose()?;
            read += 1;
            if read.is_multiple_of(READS_PER_YIELD) {
                tokio::task::yield_now().await;
            }
            let last = row.is_none();
            if let Some((h, data)) = row {
                chunk_bytes += data.len();
                chunk.push((h, data));
            }
            if chunk_bytes >= CHUNK_BYTES || (last && !chunk.is_empty()) {
                let left = max_lines.saturating_sub(lines);
                let (fps, n) = fingerprint(std::mem::take(&mut chunk), left, stop.flag()).await?;
                chunk_bytes = 0;
                lines += n;
                fingerprints.push(fps);
                if lines > max_lines {
                    // The answer is known: nothing more is read or kept.
                    drop(rows);
                    return blocking(move || {
                        drop(fingerprints);
                        det.without_similarity()
                    })
                    .await;
                }
            }
            if last {
                break;
            }
        }
        drop(rows);
        let flag = stop.flag();
        blocking(move || {
            let fingerprints: HashMap<Hash, Fingerprint> =
                fingerprints.into_iter().flatten().collect();
            det.finish_unless(&fingerprints, &|| flag.load(Ordering::Relaxed))
        })
        .await?
        .ok_or_else(|| Error::Other("rename detection stopped".into()))
    }

    fn candidate_blobs(
        &self,
        wanted: Vec<Hash>,
    ) -> impl futures_util::Stream<Item = Result<(Hash, Bytes)>> + '_ {
        stream::iter(wanted)
            .map(move |h| async move {
                let data = self
                    .read_content(&h)
                    .await?
                    .ok_or_else(|| Error::Storage(format!("blob {h} missing")))?;
                Ok::<_, Error>((h, data))
            })
            .buffered(CONCURRENCY)
    }
}

/// Fingerprints of `chunk` on the blocking pool, under a CPU permit, and
/// their distinct lines. Stops once the lines pass `left` (the caller then
/// has its answer) or once `stop` is set (nobody reads them).
async fn fingerprint(
    chunk: Vec<(Hash, Bytes)>,
    left: u64,
    stop: Arc<AtomicBool>,
) -> Result<(Vec<(Hash, Fingerprint)>, u64)> {
    let permit = acquire(rename_permits()).await?;
    tokio::task::spawn_blocking(move || {
        let _permit = permit;
        let (mut out, mut lines) = (Vec::new(), 0u64);
        for (h, data) in chunk {
            if lines > left || stop.load(Ordering::Relaxed) {
                break;
            }
            if let Some(fp) = Fingerprint::of(&data) {
                lines += fp.distinct_lines();
                out.push((h, fp));
            }
        }
        (out, lines)
    })
    .await
    .map_err(|e| Error::Other(format!("rename fingerprints: {e}")))
}

/// `work` on the blocking pool under a CPU permit.
async fn blocking<T: Send + 'static>(work: impl FnOnce() -> T + Send + 'static) -> Result<T> {
    let permit = acquire(rename_permits()).await?;
    tokio::task::spawn_blocking(move || {
        let _permit = permit;
        work()
    })
    .await
    .map_err(|e| Error::Other(format!("rename detection: {e}")))
}

async fn acquire(sem: Arc<Semaphore>) -> Result<OwnedSemaphorePermit> {
    sem.acquire_owned()
        .await
        .map_err(|e| Error::Other(format!("rename permits: {e}")))
}

/// Set when the detection that owns it is dropped (its request went away,
/// or a budget ran out), so its blocking work stops at the next file.
#[derive(Default)]
struct Stop(Arc<AtomicBool>);

impl Stop {
    fn flag(&self) -> Arc<AtomicBool> {
        self.0.clone()
    }
}

impl Drop for Stop {
    fn drop(&mut self) {
        self.0.store(true, Ordering::Relaxed);
    }
}

fn cores() -> usize {
    std::thread::available_parallelism().map_or(1, |n| n.get())
}

/// Blocking steps of detections (a chunk's fingerprints, a pairing) running
/// at once: each can take most of a second of one core, so a quarter of the
/// cores, at least one.
pub fn rename_permits() -> Arc<Semaphore> {
    static PERMITS: OnceLock<Arc<Semaphore>> = OnceLock::new();
    PERMITS
        .get_or_init(|| Arc::new(Semaphore::new((cores() / 4).max(1))))
        .clone()
}

/// Detections past the small ones in progress at once, reading or waiting
/// included: 8, so their memory stays below about 8 x 90 MB while they read,
/// plus about 150 MB for each of the [`rename_permits`] pairing.
pub fn rename_slots() -> Arc<Semaphore> {
    static SLOTS: OnceLock<Arc<Semaphore>> = OnceLock::new();
    SLOTS.get_or_init(|| Arc::new(Semaphore::new(8))).clone()
}
