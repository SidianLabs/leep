//! Machine-wide content-addressed blob cache. Keys are content hashes, so it
//! needs no invalidation and can be shared by every working copy.
//!
//! Changesets are kept beside the blobs, under `changesets/`, keyed by id
//! (ADR 0082): what `GET /v1/changesets/{id}` answers is a function of the
//! id, so `leep show` of a changeset seen before makes no request for it.
//! Only display paths read them; nothing takes a cached changeset as proof
//! that a server has it.
//!
//! `leep cache prune` ([`crate::cache_gc`]) empties it. Two things beside
//! the objects make that safe: `.lock`, which every `leep` command holds
//! shared from its first use of the cache to its exit ([`Cache::holding`])
//! and prune takes exclusive, so nothing is removed between a command
//! fetching an object and reading it; and `worktrees/`, one file per
//! working copy naming its root ([`Cache::register`]), so prune can keep
//! what working copies have checked out. An entry's mtime is its last use:
//! reads refresh it at most once per [`TOUCH_EVERY`].

use std::collections::{HashMap, HashSet};
use std::fs::{self, File, OpenOptions};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering};
use std::sync::{Arc, OnceLock};
use std::time::{Duration, Instant, SystemTime};

use leep_core::api::{
    ChangesetInfo, FEATURE_BLOB_BATCH, FEATURE_BLOB_BATCH_ZSTD, MAX_BLOB_BATCH,
    MAX_BLOB_BATCH_BYTES,
};
use leep_core::{blob_batch, ChangesetId, Hash};

use crate::client::Client;
use crate::error::{CliError, ErrorKind, Result, WriteTo};

static TMP_COUNTER: AtomicU64 = AtomicU64::new(0);

/// Whether this process said that the cache cannot be written
/// ([`Cache::keep`]).
static UNWRITABLE_SAID: AtomicBool = AtomicBool::new(false);

/// Batch requests [`Cache::prefetch`] keeps in flight. A few, so the
/// transfer of one answer overlaps the server's reads for the next.
const BATCH_JOBS: usize = 4;

/// Below both, [`Cache::prefetch`] asks in one request: the round trip,
/// not the transfer, is then the cost, and splitting only adds trips.
const ONE_REQUEST_BYTES: u64 = 1 << 20;
const ONE_REQUEST_BLOBS: usize = 64;

/// `LEEP_BLOB_BATCH=0` turns batched downloads off, to compare or to work
/// around a proxy that mangles them.
fn batch_enabled() -> bool {
    std::env::var("LEEP_BLOB_BATCH").map_or(true, |v| v.trim() != "0")
}

/// The lock file in the cache directory (see the module docs).
pub const LOCK_FILE: &str = ".lock";
/// The directory of working copy entries (see [`Cache::register`]).
pub const WORKTREES: &str = "worktrees";
/// How stale an entry's mtime may get before a use refreshes it: the
/// precision of "last used" that `leep cache prune --older-than` goes by.
pub const TOUCH_EVERY: Duration = Duration::from_secs(3600);

/// How [`Cache::prefetch`] asks for its batches.
struct Ask<'a> {
    /// Ask for zstd records (ADR 0148): the server names the feature.
    zstd: bool,
    /// The size each blob was listed with, which bounds what its zstd
    /// record may unpack to.
    sizes: &'a HashMap<Hash, u64>,
}

impl Ask<'_> {
    /// The blob in a zstd record, or `None` to fetch it raw: a record that
    /// says it unpacks past the size the blob was listed with (or past a
    /// batch, for a size not known) is not unpacked at all.
    fn unpack(&self, h: &Hash, n: u64, frame: &[u8]) -> Option<Vec<u8>> {
        let most = self
            .sizes
            .get(h)
            .copied()
            .unwrap_or(0)
            .max(MAX_BLOB_BATCH_BYTES);
        (n <= most)
            .then(|| blob_batch::unpack(frame, n).ok())
            .flatten()
    }
}

#[derive(Clone, Debug)]
pub struct Cache {
    dir: PathBuf,
    /// With [`Cache::holding`]: the shared lock, taken at first use and
    /// released when the last clone drops. `None` inside means it could
    /// not be taken (no lock support, read-only directory); the cache then
    /// works unlocked, as before locks existed.
    hold: Option<Arc<OnceLock<Option<File>>>>,
}

impl Cache {
    pub fn new(dir: impl Into<PathBuf>) -> Self {
        Cache {
            dir: dir.into(),
            hold: None,
        }
    }

    /// This cache, taking a shared lock on it at its first use and keeping
    /// it until the last clone is dropped, so `leep cache prune` (which
    /// takes it exclusive) waits for the command, and the command for a
    /// prune that is running. For commands, which end; a long-lived process
    /// such as the MCP server goes without, and reads and writes each
    /// object in one call, which a prune cannot cut in two.
    pub fn holding(mut self) -> Self {
        self.hold = Some(Arc::default());
        self
    }

    fn in_use(&self) {
        if let Some(hold) = &self.hold {
            hold.get_or_init(|| {
                let f = open_lock(&self.dir).ok()?;
                f.lock_shared().ok()?;
                Some(f)
            });
        }
    }

    /// The exclusive lock `leep cache prune` holds while it works, waiting
    /// up to `wait` for commands holding the shared one to finish.
    pub fn lock_exclusive(&self, wait: Duration) -> Result<File> {
        let f = open_lock(&self.dir)?;
        let deadline = Instant::now() + wait;
        loop {
            match f.try_lock() {
                Ok(()) => return Ok(f),
                Err(fs::TryLockError::WouldBlock) if Instant::now() < deadline => {
                    std::thread::sleep(Duration::from_millis(100));
                }
                Err(fs::TryLockError::WouldBlock) => {
                    return Err(CliError::conflict(format!(
                        "the cache {} is in use by another leep command",
                        self.dir.display()
                    ))
                    .with_hint(
                        "run it again when other leep commands have finished, or give a longer --wait",
                    )
                    .retryable(true));
                }
                Err(fs::TryLockError::Error(e)) => {
                    return Err(CliError::user(format!(
                        "cannot lock the cache {}: {e}",
                        self.dir.display()
                    )))
                }
            }
        }
    }

    /// Record `root` as a working copy using this cache, so `leep cache
    /// prune` keeps the objects it has checked out; a known one only has
    /// its entry's mtime refreshed. Best effort: a root that is not UTF-8,
    /// or a cache that cannot be written, only loses that protection.
    pub fn register(&self, root: &Path) {
        let Some(text) = root.to_str() else {
            return;
        };
        let path = self
            .dir
            .join(WORKTREES)
            .join(Hash::of_blob(text.as_bytes()).to_hex());
        if path.exists() {
            touch(&path);
        } else {
            let _ = self.write_atomic(&path, text.as_bytes());
        }
    }

    /// `$LEEP_CACHE_DIR`, else `$XDG_CACHE_HOME/leep/objects`, else
    /// `~/.cache/leep/objects`; on Windows, where `HOME` is usually unset,
    /// `%LOCALAPPDATA%\leep\objects` before `HOME`.
    pub fn from_env() -> Result<Self> {
        let var = |k: &str| std::env::var_os(k).filter(|v| !v.is_empty());
        let local_app_data = if cfg!(windows) {
            var("LOCALAPPDATA")
        } else {
            None
        };
        let dir = if let Some(d) = var("LEEP_CACHE_DIR") {
            PathBuf::from(d)
        } else if let Some(x) = var("XDG_CACHE_HOME") {
            PathBuf::from(x).join("leep").join("objects")
        } else if let Some(l) = local_app_data {
            PathBuf::from(l).join("leep").join("objects")
        } else if let Some(h) = var("HOME") {
            PathBuf::from(h).join(".cache").join("leep").join("objects")
        } else {
            return Err(CliError::user(
                "cannot locate cache directory; set LEEP_CACHE_DIR",
            ));
        };
        Ok(Cache::new(dir))
    }

    pub fn dir(&self) -> &Path {
        &self.dir
    }

    /// Whether `h` has a cache entry, without reading or verifying it.
    pub fn has(&self, h: &Hash) -> bool {
        self.in_use();
        self.path(h).exists()
    }

    pub(crate) fn path(&self, h: &Hash) -> PathBuf {
        let hex = h.to_hex();
        self.dir.join(&hex[..2]).join(&hex[2..])
    }

    /// Cached bytes, re-verified; a corrupt entry is dropped and reads as a miss.
    pub fn get(&self, h: &Hash) -> Option<Vec<u8>> {
        self.in_use();
        let p = self.path(h);
        let data = fs::read(&p).ok()?;
        if Hash::of_blob(&data) == *h {
            touch(&p);
            Some(data)
        } else {
            let _ = fs::remove_file(&p);
            None
        }
    }

    /// Store `data` under `h` after checking it hashes to `h`. Atomic.
    pub fn put(&self, h: &Hash, data: &[u8]) -> Result<()> {
        verify(h, data)?;
        self.store(h, data)
    }

    /// [`Cache::put`] for a read, which has its answer in `data` already: a
    /// cache that cannot be written (read-only, a full disk) only costs a
    /// download next time, so it is said once and the read goes on. Content
    /// that does not hash to `h` still fails.
    pub fn keep(&self, h: &Hash, data: &[u8]) -> Result<()> {
        verify(h, data)?;
        if let Err(e) = self.store(h, data) {
            if !UNWRITABLE_SAID.swap(true, Ordering::Relaxed) {
                eprintln!(
                    "warning: the cache in {} cannot be written ({}); what it lacks is read \
                     from the server each time",
                    self.dir.display(),
                    e.message()
                );
            }
        }
        Ok(())
    }

    /// Write `data`, checked to hash to `h`, unless it is there.
    fn store(&self, h: &Hash, data: &[u8]) -> Result<()> {
        self.in_use();
        let path = self.path(h);
        if path.exists() {
            touch(&path);
            return Ok(());
        }
        // For the tests, in debug builds only: a cache on a full disk.
        if cfg!(debug_assertions) && std::env::var_os("LEEP_DEBUG_CACHE_FULL").is_some() {
            let full = std::io::Error::from(std::io::ErrorKind::StorageFull);
            return Err(CliError::from(full).writing(&path, WriteTo::Cache));
        }
        self.write_atomic(&path, data)
    }

    pub(crate) fn changeset_path(&self, id: &ChangesetId) -> PathBuf {
        let hex = id.to_string();
        self.dir.join("changesets").join(&hex[..2]).join(&hex[2..])
    }

    /// A changeset `GET /v1/changesets/{id}` answered before. The entry
    /// must decode and its changeset hash to `id`; anything else is dropped
    /// and reads as a miss.
    pub fn get_changeset(&self, id: &ChangesetId) -> Option<ChangesetInfo> {
        self.in_use();
        let p = self.changeset_path(id);
        let data = fs::read(&p).ok()?;
        match serde_json::from_slice::<ChangesetInfo>(&data) {
            Ok(info) if info.id == *id && info.changeset.id() == *id => {
                touch(&p);
                Some(info)
            }
            _ => {
                let _ = fs::remove_file(&p);
                None
            }
        }
    }

    /// Keep `info` for [`Cache::get_changeset`] if its changeset hashes to
    /// its id and it is a plain answer (no `follow` fields). Best effort: a
    /// cache that cannot be written only costs a request later.
    pub fn put_changeset(&self, info: &ChangesetInfo) {
        if info.changeset.id() != info.id || info.path_at.is_some() || info.renamed.is_some() {
            return;
        }
        self.in_use();
        let path = self.changeset_path(&info.id);
        if path.exists() {
            return;
        }
        let Ok(data) = serde_json::to_vec(info) else {
            return;
        };
        let _ = self.write_atomic(&path, &data);
    }

    /// [`Cache::get_changeset`], asking the server on a miss.
    pub fn changeset(&self, client: &Client, id: &ChangesetId) -> Result<ChangesetInfo> {
        if let Some(info) = self.get_changeset(id) {
            return Ok(info);
        }
        let info = client.get_changeset(id)?;
        self.put_changeset(&info);
        Ok(info)
    }

    fn write_atomic(&self, path: &Path, data: &[u8]) -> Result<()> {
        let shard = path.parent().expect("cache path has a parent");
        fs::create_dir_all(shard)?;
        let tmp = shard.join(format!(
            ".tmp-{}-{}",
            std::process::id(),
            TMP_COUNTER.fetch_add(1, Ordering::Relaxed)
        ));
        // Whatever fails, no temporary is left behind to fill the disk.
        fs::write(&tmp, data)
            .and_then(|()| fs::rename(&tmp, path))
            .map_err(|e| {
                let _ = fs::remove_file(&tmp);
                CliError::from(e).writing(path, WriteTo::Cache)
            })
    }

    /// Bring the blobs of `blobs` (hash and size) that are not cached into
    /// the cache with `POST /v1/blobs/batch` (ADR 0111), many to a request
    /// and [`BATCH_JOBS`] requests at a time, or in one request when they
    /// are few and small ([`ONE_REQUEST_BYTES`], [`ONE_REQUEST_BLOBS`]);
    /// returns how many it stored. The server's features come from an
    /// answer already had where one named them. Best
    /// effort: on a server without the feature, a failed request, an answer
    /// that does not decode, or a blob left out or not hashing to its hash,
    /// those blobs stay uncached for [`Cache::fetch`] to get one by one,
    /// which reports any error. So nothing is trusted here that `fetch`
    /// would not verify, and an old server costs at most one
    /// `GET /v1/ready`, when no answer before named its features.
    /// `stored` is called once per blob it keeps, from any thread.
    pub fn prefetch(
        &self,
        client: &Client,
        blobs: impl IntoIterator<Item = (Hash, u64)>,
        stored: &(dyn Fn() + Sync),
    ) -> usize {
        self.in_use();
        let mut sizes = HashMap::new();
        let mut bytes = 0u64;
        let mut todo: Vec<Hash> = Vec::new();
        for (h, size) in blobs {
            if !sizes.contains_key(&h) && !self.path(&h).exists() {
                sizes.insert(h, size);
                bytes = bytes.saturating_add(size);
                todo.push(h);
            }
        }
        if todo.len() < 2 || !batch_enabled() {
            return 0;
        }
        let zstd = match client.known_features() {
            Ok(f) if f.iter().any(|f| f == FEATURE_BLOB_BATCH) => {
                f.iter().any(|f| f == FEATURE_BLOB_BATCH_ZSTD)
            }
            _ => return 0,
        };
        let ask = Ask {
            zstd,
            sizes: &sizes,
        };
        let jobs = if bytes < ONE_REQUEST_BYTES && todo.len() <= ONE_REQUEST_BLOBS {
            1
        } else {
            BATCH_JOBS
        };
        let per = todo.len().div_ceil(jobs).clamp(1, MAX_BLOB_BATCH);
        let lists: Vec<&[Hash]> = todo.chunks(per).collect();
        let kept = AtomicUsize::new(0);
        let next = AtomicUsize::new(0);
        // Set by a batch the server did not answer: no more are started.
        let halt = AtomicBool::new(false);
        std::thread::scope(|s| {
            for _ in 0..BATCH_JOBS.min(lists.len()) {
                s.spawn(|| {
                    while !halt.load(Ordering::Relaxed) {
                        let Some(list) = lists.get(next.fetch_add(1, Ordering::Relaxed)) else {
                            break;
                        };
                        let n = self.fetch_batches(client, list, &ask, stored, &halt);
                        kept.fetch_add(n, Ordering::Relaxed);
                    }
                });
            }
        });
        kept.into_inner()
    }

    /// Ask for `list` in batches until every blob is answered, or an
    /// answer brings nothing new; returns how many blobs it stored. Each
    /// answer is read as it comes and each blob kept once it is whole, so
    /// an answer cut short keeps what came before the cut, and memory holds
    /// one blob, not the answer. A full disk ends the batch:
    /// [`Cache::download`] then says so for the blob it was writing. A
    /// request the server did not answer (no connection, a stall, a 502 to
    /// 504) that brought nothing sets `halt`: the per-blob downloads that
    /// follow wait out an outage on one clock and say so, where each batch
    /// would wait its own minute without a word.
    fn fetch_batches(
        &self,
        client: &Client,
        list: &[Hash],
        ask: &Ask<'_>,
        on_stored: &(dyn Fn() + Sync),
        halt: &AtomicBool,
    ) -> usize {
        let mut stored = 0;
        let mut left: Vec<Hash> = list.to_vec();
        while !left.is_empty() && !halt.load(Ordering::Relaxed) {
            let asked: HashSet<Hash> = left.iter().copied().collect();
            let mut answered = HashSet::new();
            let mut full = false;
            let mut decoder = blob_batch::Decoder::new();
            let done = client.get_blobs(&left, None, ask.zstd, &mut |piece| {
                decoder
                    .feed(piece, &mut |e| {
                        if !asked.contains(e.hash()) {
                            return Ok(()); // never asked for: not kept
                        }
                        answered.insert(*e.hash());
                        // A bad blob is not kept; `fetch` asks again and says why.
                        let unpacked;
                        let (h, data) = match e {
                            blob_batch::Entry::Blob(h, data) => (h, Some(data)),
                            blob_batch::Entry::Zstd(h, n, frame) => {
                                unpacked = ask.unpack(&h, n, frame);
                                (h, unpacked.as_deref())
                            }
                            blob_batch::Entry::Missing(h) => (h, None),
                        };
                        if let Some(data) = data {
                            match self.put(&h, data) {
                                Ok(()) => {
                                    stored += 1;
                                    on_stored();
                                }
                                Err(e) if e.is_disk_full() => {
                                    full = true;
                                    return Err(leep_core::Error::Storage("disk full".into()));
                                }
                                Err(_) => {}
                            }
                        }
                        Ok(())
                    })
                    .map_err(|e| CliError::server(e.to_string()))
            });
            // An answer cut short kept what came before the cut; the rest
            // is asked again while each answer brings something.
            let done = done.and_then(|()| decoder.finish().map_err(CliError::from));
            if answered.is_empty() && done.as_ref().is_err_and(CliError::is_outage) {
                halt.store(true, Ordering::Relaxed);
            }
            if full || answered.is_empty() {
                break;
            }
            left.retain(|h| !answered.contains(h));
        }
        stored
    }

    /// Bring `h` into the cache unless it is there: streamed to its file
    /// as it comes and verified on the way, so memory holds a piece of
    /// the blob, not the blob. Whatever fails, no temporary is left.
    /// `heard` is called as bytes come.
    pub fn download(&self, client: &Client, h: &Hash, heard: &dyn Fn()) -> Result<()> {
        self.in_use();
        let path = self.path(h);
        if path.exists() {
            touch(&path);
            return Ok(());
        }
        let shard = path.parent().expect("cache path has a parent");
        fs::create_dir_all(shard).map_err(|e| CliError::from(e).writing(&path, WriteTo::Cache))?;
        let tmp = shard.join(format!(
            ".tmp-{}-{}",
            std::process::id(),
            TMP_COUNTER.fetch_add(1, Ordering::Relaxed)
        ));
        let written = |e: std::io::Error| CliError::from(e).writing(&path, WriteTo::Cache);
        let r = (|| {
            let mut f = File::create(&tmp).map_err(written)?;
            let mut hasher = Hash::blob_hasher();
            client
                .get_blob_with(h, &mut |piece| {
                    heard();
                    hasher.update(piece);
                    std::io::Write::write_all(&mut f, piece).map_err(written)
                })
                // leep-server has no such blob: this blob's own failure, so
                // the caller may name the file it is the content of. A 404
                // from something in front (a wrong path prefix) is not.
                .map_err(|e| match (e.http_status(), e.kind()) {
                    (Some(404), ErrorKind::NotFound) if e.from_leep() => e.with_failed_blob(h),
                    _ => e,
                })?;
            if hasher.finish() != *h {
                return Err(CliError::server(format!(
                    "blob content does not match hash {h}; refusing to cache"
                ))
                .retryable(false)
                .with_failed_blob(h));
            }
            drop(f);
            fs::rename(&tmp, &path).map_err(written)
        })();
        if r.is_err() {
            let _ = fs::remove_file(&tmp);
        }
        r
    }

    /// Cached bytes, downloading (and verifying) on a miss. A cache that
    /// cannot be written does not fail the read ([`Cache::keep`]).
    pub fn fetch(&self, client: &Client, h: &Hash) -> Result<Vec<u8>> {
        if let Some(d) = self.get(h) {
            return Ok(d);
        }
        let data = client.get_blob(h)?;
        self.keep(h, &data)?;
        Ok(data)
    }
}

fn verify(h: &Hash, data: &[u8]) -> Result<()> {
    if Hash::of_blob(data) == *h {
        return Ok(());
    }
    Err(CliError::server(format!(
        "blob content does not match hash {h}; refusing to cache"
    ))
    .retryable(false))
}

fn open_lock(dir: &Path) -> std::io::Result<File> {
    fs::create_dir_all(dir)?;
    OpenOptions::new()
        .read(true)
        .write(true)
        .create(true)
        .truncate(false)
        .open(dir.join(LOCK_FILE))
}

/// Set `path`'s mtime to now if it is older than [`TOUCH_EVERY`]: the entry
/// was just used. Best effort (a read-only cache keeps its old times).
fn touch(path: &Path) {
    let stale = fs::metadata(path)
        .and_then(|m| m.modified())
        .ok()
        .and_then(|t| SystemTime::now().duration_since(t).ok())
        .is_some_and(|age| age >= TOUCH_EVERY);
    if stale {
        if let Ok(f) = OpenOptions::new().write(true).open(path) {
            let _ = f.set_modified(SystemTime::now());
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn put_get_and_layout() {
        let dir = tempfile::tempdir().unwrap();
        let c = Cache::new(dir.path());
        let h = Hash::of_blob(b"hello");
        assert!(c.get(&h).is_none());
        c.put(&h, b"hello").unwrap();
        assert_eq!(c.get(&h).unwrap(), b"hello");
        let hex = h.to_hex();
        assert!(dir.path().join(&hex[..2]).join(&hex[2..]).is_file());
    }

    #[test]
    fn put_rejects_mismatched_content() {
        let dir = tempfile::tempdir().unwrap();
        let c = Cache::new(dir.path());
        let h = Hash::of_blob(b"hello");
        assert!(c.put(&h, b"evil").is_err());
        assert!(c.get(&h).is_none());
    }

    fn info(message: &str) -> ChangesetInfo {
        let cs = leep_core::Changeset {
            parents: Vec::new(),
            author: "a".into(),
            timestamp: 0,
            message: message.into(),
            changes: Default::default(),
            extra: Default::default(),
        };
        ChangesetInfo {
            id: cs.id(),
            changeset: cs,
            generation: 1,
            root_tree: Hash::of_blob(b"root"),
            path_at: None,
            renamed: None,
            created_by: None,
        }
    }

    #[test]
    fn changesets_are_kept_by_id_and_checked_on_read() {
        let dir = tempfile::tempdir().unwrap();
        let c = Cache::new(dir.path());
        let a = info("a");
        assert!(c.get_changeset(&a.id).is_none());
        c.put_changeset(&a);
        assert_eq!(c.get_changeset(&a.id), Some(a.clone()));
        // An entry whose changeset does not hash to its key is dropped.
        let b = info("b");
        fs::create_dir_all(c.changeset_path(&b.id).parent().unwrap()).unwrap();
        fs::write(c.changeset_path(&b.id), serde_json::to_vec(&a).unwrap()).unwrap();
        assert!(c.get_changeset(&b.id).is_none());
        assert!(!c.changeset_path(&b.id).exists());
        // An answer whose id is not its changeset's is not kept.
        let mut forged = info("c");
        forged.id = b.id;
        c.put_changeset(&forged);
        assert!(!c.changeset_path(&b.id).exists());
    }

    #[test]
    fn corrupt_entry_is_dropped() {
        let dir = tempfile::tempdir().unwrap();
        let c = Cache::new(dir.path());
        let h = Hash::of_blob(b"hello");
        c.put(&h, b"hello").unwrap();
        fs::write(c.path(&h), b"garbage").unwrap();
        assert!(c.get(&h).is_none());
        assert!(!c.path(&h).exists());
    }
}
