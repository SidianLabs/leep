use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;

use async_trait::async_trait;
use bytes::Bytes;
use leep_core::{BlobMeta, BlobStore, Error, Hash, Result};
use std::io::Write;

use crate::dirsync::DirSyncer;
use crate::groupsync::{GroupSync, Job, Submitted};
use crate::packput::{self, PackWriteStep, PackWrites};
use crate::packset::{
    merge_listing, pack_order, read_lens_by, read_order_by, sync_dir, Pack, PackSet, PassCache,
    Reads, DEFAULT_DECODED_CACHE, PASS_CACHE,
};
use crate::storage_err;
use crate::tmpfile::create_exclusive;

/// Held shared by a `put_many` while it writes a pack, from its first temp
/// file to its index's rename, and exclusively by a repack while it deletes
/// temp files and packs without an index, so a repack never deletes a pack
/// whose index is about to be published. A lock, not a marker: the kernel
/// releases it when the process dies.
pub(crate) const WRITE_LOCK: &str = "write.lock";

/// Open and lock `packs/write.lock`, shared or exclusive.
pub(crate) fn lock_pack_writes(dir: &Path, exclusive: bool) -> Result<std::fs::File> {
    std::fs::create_dir_all(dir).map_err(storage_err)?;
    let f = std::fs::OpenOptions::new()
        .create(true)
        .truncate(false)
        .write(true)
        .open(dir.join(WRITE_LOCK))
        .map_err(storage_err)?;
    if exclusive {
        f.lock().map_err(storage_err)?;
    } else {
        f.lock_shared().map_err(storage_err)?;
    }
    Ok(f)
}

/// Most blocking tasks one `get_many` uses: enough to keep a disk's queue
/// and the cores busy, few enough to leave the blocking pool to others.
const READ_TASKS: usize = 16;
/// Fewest blobs given to one of those tasks, so a small batch is not spread
/// over more task hops than it saves.
const MIN_PER_READ_TASK: usize = 8;

/// Blobs on the local filesystem: loose at `<root>/<2 hex>/<62 hex>`, and
/// packed in `<root>/packs/` (ADR 0029). A put writes a loose file; a
/// `put_many` of at least [`PackWrites::min_objects`] new objects writes
/// them as one pack (ADR 0068). Reads try the loose file first, then the
/// packs.
///
/// A put syncs its file but not its directory; [`BlobStore::flush`] syncs
/// the directories of every put since the last flush (ADR 0044). Clones share
/// that record, so a flush on one covers puts through another. Concurrent
/// puts can share their file syncs (ADR 0076, [`with_fsync_window`]). A pack
/// is durable when `put_many` returns.
///
/// [`with_fsync_window`]: Self::with_fsync_window
#[derive(Clone)]
pub struct FsBlobStore {
    root: PathBuf,
    pub(crate) packs: Arc<PackSet>,
    dirs: Arc<DirSyncer>,
    group: Arc<GroupSync>,
    writes: PackWrites,
    /// Whether this process has synced the root since it saw `packs/`, so
    /// the directory's own entry survives a power loss.
    packs_dir_synced: Arc<std::sync::atomic::AtomicBool>,
    /// Whether a sweep of this handle has put back loose copies a killed
    /// repack cleanup left moved aside: done once per process.
    pub(crate) asides_restored: Arc<std::sync::atomic::AtomicBool>,
}

impl std::fmt::Debug for FsBlobStore {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("FsBlobStore")
            .field("root", &self.root)
            .finish_non_exhaustive()
    }
}

impl FsBlobStore {
    /// Packs are found on first use, not here, so opening never fails.
    pub fn new(root: impl Into<PathBuf>) -> Self {
        Self::with_decoded_cache(root, DEFAULT_DECODED_CACHE)
    }

    /// Objects and bytes the pack reader's decoded cache holds, and the
    /// objects least recently used first.
    #[cfg(feature = "test-hooks")]
    pub fn decoded_held(&self) -> (usize, usize, Vec<Hash>) {
        self.packs.decoded_held()
    }

    /// Like [`new`](Self::new), with the byte budget for decoded packed
    /// objects kept to speed up delta chains (0 disables it).
    pub fn with_decoded_cache(root: impl Into<PathBuf>, bytes: usize) -> Self {
        let root = root.into();
        let packs = Arc::new(PackSet::new(&root, bytes));
        let dirs = Arc::new(DirSyncer::new(&root));
        let group = Arc::new(GroupSync::new(root.clone(), dirs.clone(), Duration::ZERO));
        Self {
            root,
            packs,
            dirs,
            group,
            writes: PackWrites::default(),
            packs_dir_synced: Arc::default(),
            asides_restored: Arc::default(),
        }
    }

    /// How `put_many` writes packs (ADR 0068); [`PackWrites::off`] keeps
    /// every write loose.
    pub fn with_pack_writes(mut self, writes: PackWrites) -> Self {
        self.writes = writes;
        self
    }

    /// How long a put that has company waits for more puts to share its
    /// file sync with (ADR 0076). Zero, the default, syncs each put's file
    /// on its own, as before.
    pub fn with_fsync_window(mut self, window: Duration) -> Self {
        self.group = Arc::new(GroupSync::new(self.root.clone(), self.dirs.clone(), window));
        self
    }

    /// Packs reads search now: published, and not merged by a repack of
    /// this process. Scans `packs/` first.
    pub fn pack_count(&self) -> Result<usize> {
        Ok(self.packs.refresh()?.searchable().len())
    }

    /// Directory fsyncs issued by flushes so far, for tests.
    pub fn dir_syncs(&self) -> u64 {
        self.dirs.syncs()
    }

    /// Syscalls that made loose blob bytes durable so far (an fsync or a
    /// `syncfs` each), for tests and measurements.
    pub fn file_syncs(&self) -> u64 {
        self.group.syncs()
    }

    /// Directories with renames a flush has not synced yet, for tests.
    pub fn unsynced_dirs(&self) -> usize {
        self.dirs.pending()
    }

    pub fn root(&self) -> &Path {
        &self.root
    }

    /// Whether `hash` has a loose copy: what an incremental repack packs.
    /// One `stat`, for the history walk that picks delta bases.
    pub fn is_loose(&self, hash: &Hash) -> bool {
        self.path_for(hash).is_file()
    }

    pub(crate) fn path_for(&self, hash: &Hash) -> PathBuf {
        let hex = hash.to_hex();
        self.root.join(&hex[..2]).join(&hex[2..])
    }

    async fn blocking<T: Send + 'static>(
        &self,
        f: impl FnOnce(&PackSet) -> Result<T> + Send + 'static,
    ) -> Result<T> {
        let packs = self.packs.clone();
        tokio::task::spawn_blocking(move || f(&packs))
            .await
            .map_err(|e| Error::Storage(format!("pack task failed: {e}")))?
    }

    /// Loose blobs with hash strictly above `after`, at most `limit`.
    async fn list_loose(&self, after: Option<Hash>, limit: usize) -> Result<Vec<BlobMeta>> {
        let mut out = Vec::new();
        let first_shard = after.map_or(0, |h| h.0[0]);
        for shard in first_shard..=255u8 {
            if out.len() >= limit {
                break;
            }
            let prefix = format!("{shard:02x}");
            let mut dir = match tokio::fs::read_dir(self.root.join(&prefix)).await {
                Ok(d) => d,
                Err(e) if e.kind() == std::io::ErrorKind::NotFound => continue,
                Err(e) => return Err(storage_err(e)),
            };
            let mut found = Vec::new();
            while let Some(entry) = dir.next_entry().await.map_err(storage_err)? {
                // Skips in-flight `.tmp-*` files and anything foreign.
                let name = entry.file_name();
                let Ok(hash) = format!("{prefix}{}", name.to_string_lossy()).parse::<Hash>() else {
                    continue;
                };
                if after.is_some_and(|a| hash <= a) {
                    continue;
                }
                let meta = match entry.metadata().await {
                    Ok(m) => m,
                    // Deleted between readdir and stat.
                    Err(e) if e.kind() == std::io::ErrorKind::NotFound => continue,
                    Err(e) => return Err(storage_err(e)),
                };
                found.push(BlobMeta {
                    hash,
                    size: meta.len(),
                    modified: meta.modified().ok().and_then(unix_secs),
                });
            }
            found.sort_by_key(|m| m.hash);
            out.extend(found);
        }
        out.truncate(limit);
        Ok(out)
    }
}

/// Objects with their bytes.
type Objects = Vec<(Hash, Bytes)>;

impl FsBlobStore {
    /// `put_with_hash` for each item, [`leep_core::store::PUT_IN_FLIGHT`]
    /// at a time.
    async fn put_loose_many(&self, items: Vec<(Hash, Bytes)>) -> Result<Vec<Hash>> {
        for chunk in items.chunks(leep_core::store::PUT_IN_FLIGHT) {
            let puts: Vec<_> = chunk
                .iter()
                .map(|(h, d)| self.put_with_hash(*h, d.clone()))
                .collect();
            futures::future::try_join_all(puts).await?;
        }
        Ok(Vec::new())
    }

    /// The blocking part of `put_many` over sorted, distinct `items`:
    /// touch the loose copies there are, pack the rest if enough remain.
    /// Returns the hashes packed and the items left to write loose.
    fn put_packed_blocking(&self, items: Vec<(Hash, Bytes)>) -> Result<(Vec<Hash>, Objects)> {
        let started = std::time::Instant::now();
        let mut new = Vec::with_capacity(items.len());
        let mut loose = Vec::new();
        let mut tree_first = false;
        for (hash, data) in items {
            if touch(&self.path_for(&hash)).map_err(storage_err)? {
                // Maybe another writer's rename nobody synced: as put does.
                self.dirs.mark(hash.0[0]);
            } else if packput::packable(&hash, &data, &mut tree_first) {
                new.push((hash, data));
            } else {
                loose.push((hash, data));
            }
        }
        if !self.writes.packs(new.len()) {
            loose.extend(new);
            return Ok((Vec::new(), loose));
        }
        let now = unix_secs(std::time::SystemTime::now()).unwrap_or(0);
        let mut encoded = packput::encode(&new, self.writes.level, now)?;
        let dir = self.packs.dir();
        while dir.join(format!("{}.idx", encoded.id)).exists() {
            encoded.next_id()?;
        }
        let bytes = encoded.pack.len() as u64;
        self.write_pack_files(encoded)?;
        packput::record(new.len(), bytes, started.elapsed());
        Ok((new.into_iter().map(|(h, _)| h).collect(), loose))
    }

    /// Make `packs/`'s entry in the root durable, once a process, before a
    /// pack written into it is published: the directory may be new, made
    /// by this process or another one.
    pub(crate) fn sync_packs_entry(&self) -> Result<()> {
        use std::sync::atomic::Ordering;
        if !self.packs_dir_synced.load(Ordering::Acquire) {
            sync_dir(&self.root)?;
            self.packs_dir_synced.store(true, Ordering::Release);
        }
        Ok(())
    }

    /// Publish an encoded pack as a repack does: the pack, then its index,
    /// each through a synced temp file and a synced rename, then add it to
    /// this process's view.
    fn write_pack_files(&self, p: packput::EncodedPack) -> Result<()> {
        let dir = self.packs.dir().to_path_buf();
        let _writing = lock_pack_writes(&dir, false)?;
        self.sync_packs_entry()?;
        let pack_path = dir.join(format!("{}.pack", p.id));
        let idx_path = dir.join(format!("{}.idx", p.id));
        let write_temp = |ext: &str, bytes: &[u8]| -> Result<PathBuf> {
            let (tmp, mut f) = create_exclusive(&dir, ext).map_err(storage_err)?;
            if let Err(e) = f.write_all(bytes).and_then(|()| f.sync_all()) {
                let _ = std::fs::remove_file(&tmp);
                return Err(storage_err(e));
            }
            Ok(tmp)
        };
        let tmp = write_temp(".pack", &p.pack)?;
        self.writes.step(PackWriteStep::PackSynced)?;
        std::fs::rename(&tmp, &pack_path).map_err(storage_err)?;
        sync_dir(&dir)?;
        self.writes.step(PackWriteStep::PackRenamed)?;
        let tmp = write_temp(".idx", &p.idx)?;
        self.writes.step(PackWriteStep::IndexSynced)?;
        std::fs::rename(&tmp, &idx_path).map_err(storage_err)?;
        sync_dir(&dir)?;
        self.writes.step(PackWriteStep::Published)?;
        let file = std::fs::File::open(&pack_path).map_err(storage_err)?;
        self.packs
            .insert_published(Pack::from_parts(p.id, p.index, file))
    }

    /// `get_many`'s read: split over up to [`READ_TASKS`] blocking tasks,
    /// each of which first asks the kernel for every pack frame its blobs
    /// need (see [`PackSet::prefetch`]). With `keep` false the decoded cache
    /// is read but not changed (`get_many_passing`): the call reads in pack
    /// order, its tasks sharing one [`PassCache`] for the bases its chains
    /// share, and answers in the order asked.
    async fn read_many(&self, hashes: &[Hash], keep: bool) -> Result<Vec<Option<Bytes>>> {
        let (order, own) = if keep {
            (None, None)
        } else {
            let order = match self.packs.current() {
                Some(v) => pack_order(hashes, |h| v.place(h)),
                None => (0..hashes.len()).collect(),
            };
            (Some(order), Some(Arc::new(PassCache::new(PASS_CACHE))))
        };
        let asked: Vec<Hash> = match &order {
            Some(o) => o.iter().map(|&i| hashes[i]).collect(),
            None => hashes.to_vec(),
        };
        let per_task = asked.len().div_ceil(READ_TASKS).max(MIN_PER_READ_TASK);
        let mut tasks = Vec::new();
        for chunk in asked.chunks(per_task) {
            let jobs: Vec<(Hash, PathBuf)> = chunk.iter().map(|h| (*h, self.path_for(h))).collect();
            let packs = self.packs.clone();
            let own = own.clone();
            tasks.push(tokio::task::spawn_blocking(move || {
                let reads = match &own {
                    Some(c) => Reads::Pass(c),
                    None => Reads::Keep,
                };
                let mut out: Vec<Option<Bytes>> = Vec::with_capacity(jobs.len());
                let mut packed = Vec::new();
                for (i, (hash, path)) in jobs.iter().enumerate() {
                    match std::fs::read(path) {
                        Ok(v) => out.push(Some(v.into())),
                        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
                            out.push(None);
                            packed.push((i, *hash));
                        }
                        Err(e) => return Err(storage_err(e)),
                    }
                }
                let wanted: Vec<Hash> = packed.iter().map(|(_, h)| *h).collect();
                packs.prefetch(&wanted, reads)?;
                for (i, hash) in packed {
                    out[i] = packs.get_with(&hash, reads)?;
                }
                Ok(out)
            }));
        }
        let mut got = Vec::with_capacity(hashes.len());
        for t in tasks {
            got.extend(
                t.await
                    .map_err(|e| Error::Storage(format!("pack task failed: {e}")))??,
            );
        }
        let Some(order) = order else {
            return Ok(got);
        };
        let mut out = vec![None; hashes.len()];
        for (b, i) in got.into_iter().zip(order) {
            out[i] = b;
        }
        Ok(out)
    }
}

/// Refresh the mtime of an existing blob so garbage collection's grace window
/// counts from the latest upload. Returns false if the blob is absent.
fn touch(path: &Path) -> std::io::Result<bool> {
    touch_then(path, || {})
}

/// [`touch`], running `between` after the open and before the refresh.
fn touch_then(path: &Path, between: impl FnOnce()) -> std::io::Result<bool> {
    match std::fs::OpenOptions::new().write(true).open(path) {
        Ok(f) => {
            between();
            f.set_modified(std::time::SystemTime::now())?;
            // A repack moves a loose copy aside, then reads its mtime to
            // decide whether to delete it. One moved after the open may get
            // the refresh too late and be deleted: then it is not stored
            // loose, and the caller writes it again.
            path.try_exists()
        }
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(false),
        Err(e) => Err(e),
    }
}

pub(crate) fn unix_secs(t: std::time::SystemTime) -> Option<i64> {
    match t.duration_since(std::time::UNIX_EPOCH) {
        Ok(d) => Some(d.as_secs() as i64),
        Err(_) => None,
    }
}

#[async_trait]
impl BlobStore for FsBlobStore {
    /// A packed copy does not count: the loose write refreshes `modified`,
    /// which GC's grace window needs (ADR 0012), and a loose copy also
    /// outlives a tombstone on the packed one. One blocking task does the
    /// whole write, except that with a sync window a batch the file joins
    /// may sync and rename it (ADR 0076). The directory is synced by the
    /// next [`flush`](Self::flush), which is also told about a blob found
    /// already stored, since it may be another writer's rename that is not
    /// synced yet.
    async fn put_with_hash(&self, hash: Hash, data: Bytes) -> Result<()> {
        let path = self.path_for(&hash);
        let dirs = self.dirs.clone();
        let group = self.group.clone();
        let shard = hash.0[0];
        if group.window().is_zero() {
            return self
                .blocking(move |_| {
                    if touch(&path).map_err(storage_err)? {
                        dirs.mark(shard);
                        return Ok(());
                    }
                    let dir = path.parent().expect("blob path has a parent");
                    std::fs::create_dir_all(dir).map_err(storage_err)?;
                    let (tmp, mut f) = create_exclusive(dir, "").map_err(storage_err)?;
                    let res = (|| {
                        f.write_all(&data)?;
                        group.count_sync();
                        f.sync_all()?;
                        drop(f);
                        std::fs::rename(&tmp, &path)
                    })();
                    if let Err(e) = res {
                        let _ = std::fs::remove_file(&tmp);
                        return Err(storage_err(e));
                    }
                    dirs.mark(shard);
                    Ok(())
                })
                .await;
        }
        // Counted before the blocking task starts, so puts still writing
        // their files keep a window open for each other.
        let in_flight = group.enter();
        let rt = tokio::runtime::Handle::current();
        let submitted = self
            .blocking(move |_| {
                if touch(&path).map_err(storage_err)? {
                    dirs.mark(shard);
                    return Ok(None);
                }
                let dir = path.parent().expect("blob path has a parent");
                std::fs::create_dir_all(dir).map_err(storage_err)?;
                let failures = group.prepare();
                let (tmp, mut file) = create_exclusive(dir, "").map_err(storage_err)?;
                if let Err(e) = file.write_all(&data) {
                    let _ = std::fs::remove_file(&tmp);
                    return Err(storage_err(e));
                }
                let job = Job {
                    tmp,
                    path,
                    file: Some(file),
                    shard,
                    failures,
                };
                Ok(Some(group.submit(job, in_flight, &rt)))
            })
            .await?;
        match submitted {
            None => Ok(()),
            Some(Submitted::Done(res)) => res,
            Some(Submitted::Queued(rx)) => rx
                .await
                .map_err(|_| Error::Storage("blob sync batch failed".into()))?,
        }
    }

    /// At least [`PackWrites::min_objects`] objects without a loose copy
    /// become one pack, durable and in this process's view before it
    /// returns; their hashes are returned. Objects with a loose copy have
    /// it touched as `put_with_hash` does (and need a flush); a packed copy
    /// does not count, as for `put_with_hash`, and a new pack holds the
    /// object again with a fresh `modified` that no older tombstone hides.
    async fn put_many(&self, mut items: Vec<(Hash, Bytes)>) -> Result<Vec<Hash>> {
        if !self.writes.packs(items.len()) {
            return self.put_loose_many(items).await;
        }
        packput::sort_distinct(&mut items);
        let store = self.clone();
        let (packed, loose) = self
            .blocking(move |_| store.put_packed_blocking(items))
            .await?;
        self.put_loose_many(loose).await?;
        Ok(packed)
    }

    /// Syncs the shard directories (and the root for shards it has not
    /// synced it for) of every put since the last flush and of `named`, all
    /// at once. Concurrent flushes share waves.
    async fn flush(&self, named: &[Hash]) -> Result<()> {
        self.dirs.flush_all(named.iter().map(|h| h.0[0])).await
    }

    /// Syncs the shard directories of `hashes` (and the root for shards it
    /// has not synced it for) and nothing else, sharing syncs already running
    /// that started after this call.
    async fn flush_blobs(&self, hashes: &[Hash]) -> Result<()> {
        self.dirs.flush_shards(hashes.iter().map(|h| h.0[0])).await
    }

    /// Stats the loose files in a few blocking tasks, then looks up the
    /// misses in the packs a miss gets after those stats (one stamp check
    /// for the batch, ADR 0070), instead of a task and a check per hash.
    async fn contains_many(&self, hashes: &[Hash]) -> Result<Vec<bool>> {
        const CHUNK: usize = 4096;
        if hashes.len() <= 1 {
            let mut out = Vec::with_capacity(hashes.len());
            for h in hashes {
                out.push(self.contains(h).await?);
            }
            return Ok(out);
        }
        let mut tasks = Vec::new();
        for chunk in hashes.chunks(CHUNK) {
            let paths: Vec<PathBuf> = chunk.iter().map(|h| self.path_for(h)).collect();
            tasks.push(tokio::task::spawn_blocking(move || {
                paths
                    .iter()
                    .map(|p| p.try_exists().map_err(storage_err))
                    .collect::<Result<Vec<bool>>>()
            }));
        }
        let mut found = Vec::with_capacity(hashes.len());
        for t in tasks {
            found.extend(
                t.await
                    .map_err(|e| Error::Storage(format!("stat task failed: {e}")))??,
            );
        }
        let misses: Vec<(usize, Hash)> = found
            .iter()
            .enumerate()
            .filter(|(_, f)| !**f)
            .map(|(i, _)| (i, hashes[i]))
            .collect();
        if misses.is_empty() {
            return Ok(found);
        }
        let packed = self
            .blocking(move |p| {
                let v = p.fresh_tombstones()?;
                let (found, misses): (Vec<_>, Vec<_>) =
                    misses.into_iter().partition(|(_, h)| v.locate(h).is_some());
                let mut found: Vec<usize> = found.into_iter().map(|(i, _)| i).collect();
                if !misses.is_empty() {
                    let started = std::time::Instant::now();
                    let v = p.view_after_miss()?;
                    let before = found.len();
                    found.extend(
                        misses
                            .iter()
                            .filter(|(_, h)| v.locate(h).is_some())
                            .map(|(i, _)| *i),
                    );
                    let after = found.len() - before;
                    crate::packset::record_miss(started, after, misses.len() - after, v.scanned());
                }
                Ok(found)
            })
            .await?;
        for i in packed {
            found[i] = true;
        }
        Ok(found)
    }

    /// The loose file and the packs are read in one blocking task, so a
    /// packed read costs one hop to the blocking pool like a loose one.
    async fn get(&self, hash: &Hash) -> Result<Option<Bytes>> {
        let path = self.path_for(hash);
        let hash = *hash;
        self.blocking(move |p| match std::fs::read(&path) {
            Ok(v) => Ok(Some(v.into())),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => p.get(&hash),
            Err(e) => Err(storage_err(e)),
        })
        .await
    }

    /// A loose file read is the durable copy. A packed one may come from a
    /// pack view older than a tombstone, so it is checked as `contains`
    /// checks.
    async fn get_stored(&self, hash: &Hash) -> Result<Option<Bytes>> {
        let path = self.path_for(hash);
        let hash = *hash;
        self.blocking(move |p| match std::fs::read(&path) {
            Ok(v) => Ok(Some(v.into())),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => match p.get(&hash)? {
                Some(b) if p.contains(&hash)? || path.try_exists().map_err(storage_err)? => {
                    Ok(Some(b))
                }
                _ => Ok(None),
            },
            Err(e) => Err(storage_err(e)),
        })
        .await
    }

    /// [`get_stored`](Self::get_stored), whose packed lookup looks once
    /// more after a miss that the stamps confirmed (ADR 0070).
    async fn get_exact(&self, hash: &Hash) -> Result<Option<Bytes>> {
        let called = std::time::Instant::now();
        let path = self.path_for(hash);
        let hash = *hash;
        self.blocking(move |p| match std::fs::read(&path) {
            Ok(v) => Ok(Some(v.into())),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
                match p.get_exact(&hash, called)? {
                    Some(b) if p.contains(&hash)? || path.try_exists().map_err(storage_err)? => {
                        Ok(Some(b))
                    }
                    _ => Ok(None),
                }
            }
            Err(e) => Err(storage_err(e)),
        })
        .await
    }

    /// Split over up to [`READ_TASKS`] blocking tasks, each of which first
    /// asks the kernel for every pack frame its blobs need (see
    /// [`PackSet::prefetch`]), so a cold read of many packed objects waits on
    /// the disk for all of them at once instead of one frame at a time, and
    /// decodes on several cores.
    async fn get_many(&self, hashes: &[Hash]) -> Result<Vec<Option<Bytes>>> {
        if hashes.len() <= 1 {
            let mut out = Vec::with_capacity(hashes.len());
            for h in hashes {
                out.push(self.get(h).await?);
            }
            return Ok(out);
        }
        self.read_many(hashes, true).await
    }

    /// As `get_many`, through the decoded cache without changing it.
    async fn get_many_passing(&self, hashes: &[Hash]) -> Result<Vec<Option<Bytes>>> {
        self.read_many(hashes, false).await
    }

    /// By pack and offset in the packs already scanned; never scans.
    async fn read_order(&self, hashes: &[Hash]) -> Result<Vec<usize>> {
        match self.packs.current() {
            Some(v) => read_order_by(hashes, move |h| v.place(h)).await,
            None => Ok((0..hashes.len()).collect()),
        }
    }

    /// From the indexes of the packs already scanned; never scans. Loose
    /// copies are not looked at.
    async fn read_lens(&self, hashes: &[Hash]) -> Result<Vec<Option<u64>>> {
        match self.packs.current() {
            Some(v) => read_lens_by(hashes, move |h| v.locate(h).map(|(_, e)| e.len)).await,
            None => Ok(vec![None; hashes.len()]),
        }
    }

    async fn warm(&self) -> Result<()> {
        self.blocking(|p| p.view().map(|_| ())).await
    }

    /// Rereads the tombstones if they changed, so a blob GC deleted from a
    /// pack in another process is not reported present.
    async fn contains(&self, hash: &Hash) -> Result<bool> {
        let path = self.path_for(hash);
        let hash = *hash;
        self.blocking(move |p| match path.try_exists() {
            Ok(true) => Ok(true),
            Ok(false) => p.contains(&hash),
            Err(e) => Err(storage_err(e)),
        })
        .await
    }

    /// Loose and packed blobs merged in hash order. Sizes are logical, so a
    /// packed store lists like an unpacked one (the backup copy compares
    /// sizes, ADR 0026); `modified` of a packed blob is the time it was last
    /// written before it was packed.
    async fn list_page(&self, after: Option<Hash>, limit: usize) -> Result<Vec<BlobMeta>> {
        let view = self.blocking(|p| p.refresh()).await?;
        let loose = self.list_loose(after, limit).await?;
        if view.is_empty() {
            return Ok(loose);
        }
        let packs = view.packs.iter().map(|(p, dead)| (&p.index, dead));
        Ok(merge_listing(packs, loose, after, limit))
    }

    /// Tombstones packed copies first, then removes the loose file, so a
    /// repack that finds the tombstone keeps the loose copy (see `repack`).
    ///
    /// Then looks at the packs again. A repack that read a copy before this
    /// hid it may have published it in a new pack since, and checked for
    /// deletes before this one showed; one that publishes after the last
    /// look finds this delete itself (`late_deletes`). A later look hides
    /// packed copies only. That is never the last copy of an upload GC must
    /// keep: an upload that meets a delete writes the blob again, loose,
    /// once the delete has returned (ADR 0012).
    ///
    /// Repacks run one at a time, and one that starts once the loose file is
    /// gone finds nothing to copy, so those beside a delete end; uploads of
    /// the same bytes might not. After [`MAX_DELETE_LOOKS`] looks it is an
    /// error: GC leaves the delete announced, and its next run finishes it.
    ///
    /// [`MAX_DELETE_LOOKS`]: crate::MAX_DELETE_LOOKS
    async fn delete(&self, hash: &Hash) -> Result<()> {
        let h = *hash;
        self.blocking(move |p| p.tombstone(&h)).await?;
        #[cfg(test)]
        self.packs.run_delete_hook();
        match tokio::fs::remove_file(self.path_for(hash)).await {
            Ok(()) => {}
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
            Err(e) => return Err(storage_err(e)),
        }
        for _ in 1..crate::MAX_DELETE_LOOKS {
            if !self.blocking(move |p| p.tombstone(&h)).await? {
                return Ok(());
            }
        }
        Err(crate::packed_while_deleted(hash))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use leep_core::memory::check_blob_store_contract;

    /// A repack that moves a loose copy aside between `touch`'s open and
    /// its refresh, and deletes it, leaves it not stored loose: `touch`
    /// says so, and the put writes the blob again. One put back is there.
    /// Unix only: elsewhere a file open here may keep its name until closed.
    #[cfg(unix)]
    #[test]
    fn a_copy_moved_aside_during_a_touch_is_not_taken_as_refreshed() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("blob");
        let aside = dir.path().join("aside");
        std::fs::write(&path, b"x").unwrap();
        let deleted = touch_then(&path, || {
            std::fs::rename(&path, &aside).unwrap();
            std::fs::remove_file(&aside).unwrap();
        });
        assert!(!deleted.unwrap());
        std::fs::write(&path, b"x").unwrap();
        let put_back = touch_then(&path, || {
            std::fs::rename(&path, &aside).unwrap();
            std::fs::rename(&aside, &path).unwrap();
        });
        assert!(put_back.unwrap());
        assert!(touch(&path).unwrap());
        assert!(!touch(&aside).unwrap());
    }

    #[tokio::test]
    async fn passes_contract_and_layout() {
        let dir = tempfile::tempdir().unwrap();
        let store = FsBlobStore::new(dir.path());
        check_blob_store_contract(&store).await;
        let h = store.put(Bytes::from_static(b"layout")).await.unwrap();
        let hex = h.to_hex();
        assert!(dir.path().join(&hex[..2]).join(&hex[2..]).is_file());
        let dir = tempfile::tempdir().unwrap();
        let store = FsBlobStore::new(dir.path()).with_fsync_window(Duration::from_millis(2));
        check_blob_store_contract(&store).await;
    }

    #[tokio::test]
    async fn reput_refreshes_mtime_and_listing_skips_foreign_files() {
        let dir = tempfile::tempdir().unwrap();
        let store = FsBlobStore::new(dir.path());
        let h = store.put(Bytes::from_static(b"old")).await.unwrap();
        let hex = h.to_hex();
        let path = dir.path().join(&hex[..2]).join(&hex[2..]);
        let old = std::time::SystemTime::now() - std::time::Duration::from_secs(48 * 3600);
        std::fs::File::options()
            .write(true)
            .open(&path)
            .unwrap()
            .set_modified(old)
            .unwrap();
        let listed = store.list_page(None, 10).await.unwrap();
        let t = listed[0].modified.unwrap();
        assert!(t < unix_secs(std::time::SystemTime::now()).unwrap() - 47 * 3600);
        store.put(Bytes::from_static(b"old")).await.unwrap();
        let t2 = store.list_page(None, 10).await.unwrap()[0]
            .modified
            .unwrap();
        assert!(t2 > t + 47 * 3600, "re-put refreshes the mtime");
        std::fs::write(dir.path().join(&hex[..2]).join(".tmp-1-1"), b"x").unwrap();
        std::fs::write(dir.path().join(&hex[..2]).join("junk"), b"x").unwrap();
        assert_eq!(store.list_page(None, 10).await.unwrap().len(), 1);
    }

    /// A put syncs its file but leaves its directory (and a new shard's
    /// entry in the root) to the next flush, which syncs each once (ADR
    /// 0044). Finding a blob already stored also counts, since that may be
    /// another writer's unsynced rename, and so does naming it in a flush.
    #[tokio::test]
    async fn puts_leave_their_directories_to_the_next_flush() {
        let dir = tempfile::tempdir().unwrap();
        let store = FsBlobStore::new(dir.path());
        let mut shards = std::collections::HashSet::new();
        for i in 0..20u32 {
            let h = store.put(Bytes::from(format!("blob {i}"))).await.unwrap();
            shards.insert(h.0[0]);
        }
        assert_eq!(store.dir_syncs(), 0, "no put synced a directory");
        assert_eq!(store.unsynced_dirs(), shards.len() + 1, "shards and root");
        store.flush(&[]).await.unwrap();
        assert_eq!(store.dir_syncs(), shards.len() as u64 + 1);
        assert_eq!(store.unsynced_dirs(), 0);
        store.flush(&[]).await.unwrap();
        assert_eq!(store.dir_syncs(), shards.len() as u64 + 1, "nothing new");

        // Another handle on the same directory: a process that did not write
        // the blob, or one restarted since.
        let other = FsBlobStore::new(dir.path());
        let h = store.put(Bytes::from_static(b"blob 0")).await.unwrap();
        assert_eq!(store.unsynced_dirs(), 1, "found present: its shard");
        other.flush(&[h]).await.unwrap();
        assert_eq!(other.dir_syncs(), 2, "the named shard and, once, the root");
        let packed_only = Hash::of_blob(b"in no shard directory");
        other.flush(&[packed_only]).await.unwrap();
    }

    /// `flush_blobs` syncs the shards of the blobs it names and nothing else,
    /// so a create does not wait for other requests' uploads (ADR 0048).
    #[tokio::test]
    async fn flush_blobs_syncs_only_their_shards() {
        let dir = tempfile::tempdir().unwrap();
        let store = FsBlobStore::new(dir.path());
        let mut by_shard = std::collections::BTreeMap::new();
        let mut i = 0u32;
        while by_shard.len() < 3 {
            let h = store.put(Bytes::from(format!("blob {i}"))).await.unwrap();
            by_shard.entry(h.0[0]).or_insert(h);
            i += 1;
        }
        let pending = store.unsynced_dirs();
        let mine = *by_shard.values().next().unwrap();
        store.flush_blobs(&[mine]).await.unwrap();
        assert_eq!(store.dir_syncs(), 2, "its shard and the root");
        assert_eq!(store.unsynced_dirs(), pending - 2, "the other shards");
        store.flush(&[]).await.unwrap();
        assert_eq!(store.unsynced_dirs(), 0);
    }

    #[tokio::test]
    async fn contains_many_matches_contains() {
        let dir = tempfile::tempdir().unwrap();
        let store = FsBlobStore::new(dir.path());
        let mut asked = Vec::new();
        for i in 0..5000u32 {
            let data = Bytes::from(format!("blob {i}"));
            if i % 3 == 0 {
                asked.push(store.put(data).await.unwrap());
            } else {
                asked.push(Hash::of_blob(&data));
            }
        }
        let many = store.contains_many(&asked).await.unwrap();
        for (h, found) in asked.iter().zip(&many) {
            assert_eq!(*found, store.contains(h).await.unwrap());
        }
        assert_eq!(many.iter().filter(|f| **f).count(), 1667);
    }

    #[tokio::test]
    async fn concurrent_puts() {
        let dir = tempfile::tempdir().unwrap();
        let store = std::sync::Arc::new(FsBlobStore::new(dir.path()));
        let mut tasks = Vec::new();
        for i in 0..64u32 {
            let s = store.clone();
            tasks.push(tokio::spawn(async move {
                let same = s.put(Bytes::from(vec![7u8; 100_000])).await.unwrap();
                let own = s.put(Bytes::from(format!("blob {}", i % 8))).await.unwrap();
                (same, own, i)
            }));
        }
        for t in tasks {
            let (same, own, i) = t.await.unwrap();
            assert_eq!(store.get(&same).await.unwrap().unwrap().len(), 100_000);
            assert_eq!(
                store.get(&own).await.unwrap().unwrap(),
                format!("blob {}", i % 8).as_bytes()
            );
        }
        for shard in std::fs::read_dir(dir.path()).unwrap() {
            for f in std::fs::read_dir(shard.unwrap().path()).unwrap() {
                let name = f.unwrap().file_name();
                assert!(
                    !name.to_string_lossy().starts_with(".tmp"),
                    "leaked temp file"
                );
            }
        }
    }

    /// Every file under a shard directory, as (name, bytes).
    fn files(root: &Path) -> Vec<(String, Vec<u8>)> {
        let mut out = Vec::new();
        for shard in std::fs::read_dir(root).into_iter().flatten().flatten() {
            for f in std::fs::read_dir(shard.path())
                .into_iter()
                .flatten()
                .flatten()
            {
                out.push((
                    format!(
                        "{}{}",
                        shard.file_name().to_string_lossy(),
                        f.file_name().to_string_lossy()
                    ),
                    std::fs::read(f.path()).unwrap(),
                ));
            }
        }
        out
    }

    /// A blob is published whole or not at all: a put abandoned at any
    /// suspension point (a timeout, a killed request) leaves either no file at
    /// the blob's address or the complete bytes, and never a blob that does
    /// not hash to its name. Leftover temp files are not blobs.
    #[tokio::test]
    async fn abandoned_puts_never_publish_a_partial_blob() {
        abandoned_puts_with(Duration::ZERO).await;
        abandoned_puts_with(Duration::from_millis(2)).await;
    }

    async fn abandoned_puts_with(window: Duration) {
        use leep_testkit::cancel_after_polls;
        let dir = tempfile::tempdir().unwrap();
        let store = FsBlobStore::new(dir.path()).with_fsync_window(window);
        let data = Bytes::from(vec![0x5a; 3 << 20]);
        let hash = Hash::of_blob(&data);
        let mut finished = 0;
        for polls in 0..40 {
            if cancel_after_polls(store.put(data.clone()), polls)
                .await
                .is_some()
            {
                finished += 1;
            }
            // Let in-flight blocking file operations land before looking.
            tokio::time::sleep(std::time::Duration::from_millis(20)).await;
            match store.get(&hash).await.unwrap() {
                None => assert!(!store.contains(&hash).await.unwrap()),
                Some(b) => assert_eq!(b, data, "published bytes are whole"),
            }
            for (name, bytes) in files(dir.path()) {
                if !name.contains(".tmp-") {
                    assert_eq!(Hash::of_blob(&bytes).to_hex(), name, "a file at an address");
                }
            }
            for m in store.list_page(None, 100).await.unwrap() {
                assert_eq!(m.hash, hash, "only real blobs are listed");
            }
        }
        assert!(finished > 0, "the later attempts ran to the end");
        // Whatever was left behind, a full put works and reads back.
        store.put(data.clone()).await.unwrap();
        assert_eq!(store.get(&hash).await.unwrap().unwrap(), data);
    }

    /// What a crash between writing the temp file and renaming it leaves.
    #[tokio::test]
    async fn crash_leftovers_are_not_blobs() {
        let dir = tempfile::tempdir().unwrap();
        let store = FsBlobStore::new(dir.path());
        let data = Bytes::from("whole blob");
        let hash = Hash::of_blob(&data);
        let hex = hash.to_hex();
        let shard = dir.path().join(&hex[..2]);
        std::fs::create_dir_all(&shard).unwrap();
        // Full and torn temp files, one of them named like another process's.
        std::fs::write(shard.join(".tmp-4242-0"), &data).unwrap();
        std::fs::write(shard.join(".tmp-4242-1"), &data[..4]).unwrap();
        assert!(store.get(&hash).await.unwrap().is_none());
        assert!(!store.contains(&hash).await.unwrap());
        assert!(store.list_page(None, 10).await.unwrap().is_empty());
        // A put does not mistake them for the blob, and a delete leaves them.
        store.put(data.clone()).await.unwrap();
        assert_eq!(store.get(&hash).await.unwrap().unwrap(), data);
        assert_eq!(store.list_page(None, 10).await.unwrap().len(), 1);
        store.delete(&hash).await.unwrap();
        assert!(store.get(&hash).await.unwrap().is_none());
        assert!(shard.join(".tmp-4242-1").exists());
    }

    /// Two servers on one volume can be the same pid with the same counter,
    /// so a temp file another writer already created must never be reused.
    #[tokio::test]
    async fn put_does_not_reuse_an_existing_temp_file() {
        let dir = tempfile::tempdir().unwrap();
        let store = FsBlobStore::new(dir.path());
        let data = Bytes::from("the blob being put");
        let hash = Hash::of_blob(&data);
        let shard = dir.path().join(&hash.to_hex()[..2]);
        std::fs::create_dir_all(&shard).unwrap();
        // Other tests bump the counter too, so claim the next several names.
        let next = crate::tmpfile::TMP_COUNTER.load(std::sync::atomic::Ordering::Relaxed);
        let others: Vec<_> = (next..next + 16)
            .map(|n| {
                let name = format!(
                    ".tmp-{}-{}-{n}",
                    std::process::id(),
                    crate::tmpfile::nonce()
                );
                shard.join(name)
            })
            .collect();
        for p in &others {
            std::fs::write(p, b"another writer's bytes").unwrap();
        }
        store.put(data.clone()).await.unwrap();
        assert_eq!(store.get(&hash).await.unwrap().unwrap(), data);
        for p in &others {
            assert_eq!(std::fs::read(p).unwrap(), b"another writer's bytes");
        }
    }

    /// Errors injected around a real filesystem store: a put that fails after
    /// applying leaves a complete blob, and retrying is harmless.
    #[tokio::test]
    async fn put_failing_after_it_applied_leaves_a_whole_blob() {
        use leep_testkit::{is_injected, Fault, FaultPlan, FaultyBlobStore, Op};
        let dir = tempfile::tempdir().unwrap();
        let plan = FaultPlan::new(3);
        plan.script(Op::Put, 1, Fault::FailAfter)
            .script(Op::Put, 2, Fault::Fail);
        let inner = std::sync::Arc::new(FsBlobStore::new(dir.path()));
        let store = FaultyBlobStore::new(inner.clone(), plan);
        let data = Bytes::from("ambiguous");
        let hash = Hash::of_blob(&data);
        assert!(is_injected(&store.put(data.clone()).await.unwrap_err()));
        assert_eq!(
            inner.get(&hash).await.unwrap().unwrap(),
            data,
            "it was applied"
        );
        assert!(is_injected(&store.put(data.clone()).await.unwrap_err()));
        assert_eq!(store.put(data.clone()).await.unwrap(), hash);
        assert_eq!(files(dir.path()).len(), 1, "no duplicate and no temp file");
    }

    /// Distinct puts from many tasks at once, as uploads arrive.
    async fn put_concurrently(store: &FsBlobStore, n: usize, size: usize) -> Vec<Hash> {
        let mut tasks = Vec::new();
        for i in 0..n {
            let s = store.clone();
            let mut data = vec![0u8; size];
            data[..8].copy_from_slice(&(i as u64).to_be_bytes());
            tasks.push(tokio::spawn(async move { s.put(Bytes::from(data)).await }));
        }
        let mut out = Vec::new();
        for t in tasks {
            out.push(t.await.unwrap().unwrap());
        }
        out
    }

    fn temp_files(root: &Path) -> usize {
        files(root)
            .iter()
            .filter(|(n, _)| n.contains(".tmp-"))
            .count()
    }

    /// Puts that arrive together share their file syncs (one `syncfs` per
    /// batch on Linux 5.8+), still mark their shards for the next flush,
    /// and read back; with no window each put syncs its own file.
    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn concurrent_puts_share_file_syncs() {
        let dir = tempfile::tempdir().unwrap();
        let store = FsBlobStore::new(dir.path()).with_pack_writes(PackWrites::off());
        put_concurrently(&store, 64, 512).await;
        assert_eq!(store.file_syncs(), 64, "no window: a sync per put");

        let dir = tempfile::tempdir().unwrap();
        let store = FsBlobStore::new(dir.path()).with_fsync_window(Duration::from_millis(20));
        let hashes = put_concurrently(&store, 64, 512).await;
        let syncs = store.file_syncs();
        assert!(syncs >= 1);
        if store.group.shares_syncs() {
            assert!(syncs <= 16, "{syncs} syncs for 64 puts");
        }
        for h in &hashes {
            assert_eq!(store.get(h).await.unwrap().unwrap().len(), 512);
            assert!(store.is_loose(h));
        }
        assert_eq!(temp_files(dir.path()), 0);
        assert_eq!(store.dir_syncs(), 0, "directories still wait for a flush");
        assert!(store.unsynced_dirs() > 0);
        store.flush(&[]).await.unwrap();
        assert_eq!(store.unsynced_dirs(), 0);
    }

    /// A put alone does not wait for the window: nobody could share it.
    #[tokio::test]
    async fn a_lone_put_does_not_wait_for_the_window() {
        let dir = tempfile::tempdir().unwrap();
        let store = FsBlobStore::new(dir.path()).with_fsync_window(Duration::from_secs(30));
        let started = std::time::Instant::now();
        for i in 0..5u32 {
            store.put(Bytes::from(format!("lone {i}"))).await.unwrap();
        }
        assert!(started.elapsed() < Duration::from_secs(10));
        assert_eq!(store.file_syncs(), 5);
    }

    /// No blob of a batch is under its final name before the batch's sync
    /// has returned, and no put returns before then.
    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn batched_puts_return_and_appear_only_after_their_sync() {
        use std::sync::atomic::{AtomicU64, Ordering};
        let dir = tempfile::tempdir().unwrap();
        let store = FsBlobStore::new(dir.path()).with_fsync_window(Duration::from_millis(20));
        let synced = Arc::new(AtomicU64::new(0));
        let seen = synced.clone();
        *store.group.hook.lock().unwrap() = Some(Box::new(move |paths| {
            for p in paths {
                assert!(!p.exists(), "renamed before its sync");
            }
            std::thread::sleep(Duration::from_millis(50));
            seen.fetch_add(paths.len() as u64, Ordering::SeqCst);
            Ok(())
        }));
        let mut tasks = Vec::new();
        for i in 0..32u32 {
            let s = store.clone();
            let synced = synced.clone();
            tasks.push(tokio::spawn(async move {
                let data = Bytes::from(format!("ordered {i}"));
                let started = std::time::Instant::now();
                let h = s.put(data).await.unwrap();
                assert!(started.elapsed() >= Duration::from_millis(50));
                assert!(synced.load(Ordering::SeqCst) > 0, "returned before a sync");
                assert!(s.is_loose(&h), "returned before its rename");
            }));
        }
        for t in tasks {
            t.await.unwrap();
        }
        assert_eq!(synced.load(Ordering::SeqCst), 32, "each blob synced once");
    }

    /// A failed shared sync fails every put of its batch, leaves no blob
    /// under its final name and no temp file, and puts work again after.
    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn a_failed_batch_sync_fails_its_puts_and_publishes_nothing() {
        let dir = tempfile::tempdir().unwrap();
        let store = FsBlobStore::new(dir.path()).with_fsync_window(Duration::from_millis(20));
        *store.group.hook.lock().unwrap() = Some(Box::new(|_| {
            Err(std::io::Error::other("injected sync failure"))
        }));
        let mut tasks = Vec::new();
        for i in 0..16u32 {
            let s = store.clone();
            tasks.push(tokio::spawn(async move {
                s.put(Bytes::from(format!("doomed {i}"))).await
            }));
        }
        for t in tasks {
            let err = t.await.unwrap().unwrap_err();
            assert!(err.to_string().contains("injected sync failure"), "{err}");
        }
        assert!(files(dir.path()).is_empty(), "nothing published or left");
        assert_eq!(store.unsynced_dirs(), 0, "no shard marked");
        *store.group.hook.lock().unwrap() = None;
        let hashes = put_concurrently(&store, 16, 64).await;
        for h in hashes {
            assert!(store.contains(&h).await.unwrap());
        }
    }

    /// Throughput of 1,000 concurrent 512-byte puts (`LEEP_MEASURE_PUTS`)
    /// with no window and with the server's default, and the process's CPU
    /// time per put (Linux). `cargo test -p leep-store --release --lib --
    /// --ignored --nocapture measure_fsync_window`; set `LEEP_MEASURE_DIR`
    /// to a directory on the disk to measure, not a tmpfs.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    #[ignore]
    async fn measure_fsync_window() {
        /// User and system CPU ticks of this process.
        fn cpu() -> (u64, u64) {
            let Ok(stat) = std::fs::read_to_string("/proc/self/stat") else {
                return (0, 0);
            };
            let rest = &stat[stat.rfind(')').unwrap() + 2..];
            let f: Vec<&str> = rest.split(' ').collect();
            (f[11].parse().unwrap(), f[12].parse().unwrap())
        }
        let base = std::env::var_os("LEEP_MEASURE_DIR").map(PathBuf::from);
        let n: usize = std::env::var("LEEP_MEASURE_PUTS")
            .ok()
            .and_then(|v| v.parse().ok())
            .unwrap_or(1000);
        for round in 0..3 {
            for window in [Duration::ZERO, Duration::from_millis(2)] {
                let dir = match &base {
                    Some(b) => tempfile::tempdir_in(b).unwrap(),
                    None => tempfile::tempdir().unwrap(),
                };
                let store = FsBlobStore::new(dir.path()).with_fsync_window(window);
                let (u0, s0) = cpu();
                let started = std::time::Instant::now();
                put_concurrently(&store, n, 512).await;
                let secs = started.elapsed().as_secs_f64();
                let (u1, s1) = cpu();
                println!(
                    "round {round} window {window:?}: {:.0} puts/s, {:.3} file syncs per put, \
                     CPU per put {:.0} us user {:.0} us system",
                    n as f64 / secs,
                    store.file_syncs() as f64 / n as f64,
                    (u1 - u0) as f64 * 10_000.0 / n as f64,
                    (s1 - s0) as f64 * 10_000.0 / n as f64,
                );
            }
        }
    }
}
