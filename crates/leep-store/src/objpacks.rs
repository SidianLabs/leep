//! The packs an object store blob store reads from (ADR 0040): indexes
//! fetched from `packs/<id>.idx` and kept in memory, tombstones stored as one
//! empty object each at `packs/tombstones/<pack id>/<hash>`, and entries
//! read with ranged GETs.
//!
//! There is no directory to watch. Every publisher writes `packs/.gen` after
//! the index it publishes, so a miss reads that one small object (at most
//! once per [`GEN_WINDOW`] in a process) and lists `packs/` only when its
//! contents changed (ADR 0070). A bucket without it (written only by older servers)
//! is listed on every miss, as ADR 0068 did. The full listing, tombstones
//! included, still runs on a miss at most once per refresh interval (ADR
//! 0040).

use std::collections::{BTreeMap, HashMap, HashSet};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, RwLock};
use std::time::{Duration, Instant};

use bytes::Bytes;
use futures::{StreamExt, TryStreamExt};
use leep_core::store::GET_IN_FLIGHT;
use leep_core::{BlobMeta, Error, Hash, Result};
use object_store::path::Path;
use object_store::{ObjectStore, ObjectStoreExt, PutMode, PutPayload, UpdateVersion};

use crate::pack::{self, IdxEntry, PackIndex};
use crate::packset::{
    hidden, merge_listing, order_packs, publish_view, record_miss, DecodedCache, PackLike,
    PassCache, Reads, ScanReason, Tombstones,
};
use crate::retire::{encode_retired, parse_retired, Retired};
use crate::storage_err;

/// Bytes of pack frames past which one round of a passing read
/// ([`RemotePackSet::get_many_passing`]) takes no more objects: 64 chains
/// of up to 64 frames of wide nodes would be far more, so the rest go in
/// further rounds. A round can pass it by the frames of its last object's
/// chain (a round takes at least one object).
pub(crate) const PASS_FRAMES: usize = 8 << 20;

/// Widest gap between two frames of a passing round read in one ranged GET
/// rather than two. Measured on two stores, one where the frames a level
/// needs lie about 100 KiB apart: a smaller gap made up to 11 times main's
/// requests there, and this one stayed under main's requests and bytes on
/// both.
pub(crate) const PASS_GAP: u64 = 512 << 10;

/// Ranged GETs of a passing round in flight at once, as many as
/// `object_store`'s own `get_ranges` runs.
const PASS_FETCHES: usize = 10;

/// Times one passing read lists `packs/` again and plans what is left
/// after a pack answers 404 (repacked away since the view). Past them the
/// objects of a gone pack are read alone, as `get` reads them.
pub(crate) const PASS_REPLANS: usize = 2;

/// The ranged reads that fetch `frames` (offset to length, of one pack) and
/// the groups they are fetched in, in order. Frames at most `gap` apart
/// share a read; a read spans at most `limit` bytes, gaps included, or one
/// frame if that is wider; a group's reads span at most `limit` together,
/// or a group is one read.
pub(crate) fn pass_reads(
    frames: &BTreeMap<u64, u64>,
    gap: u64,
    limit: u64,
) -> Vec<Vec<std::ops::Range<u64>>> {
    let mut reads: Vec<std::ops::Range<u64>> = Vec::new();
    for (&o, &l) in frames {
        match reads.last_mut() {
            Some(r) if o <= r.end.saturating_add(gap) && o + l - r.start <= limit => {
                r.end = r.end.max(o + l)
            }
            _ => reads.push(o..o + l),
        }
    }
    let mut groups: Vec<Vec<std::ops::Range<u64>>> = Vec::new();
    let mut held = 0;
    for r in reads {
        let span = r.end - r.start;
        match groups.last_mut() {
            Some(g) if held + span <= limit => {
                held += span;
                g.push(r);
            }
            _ => {
                held = span;
                groups.push(vec![r]);
            }
        }
    }
    groups
}

#[cfg(test)]
pub(crate) type AfterFetch = Box<dyn FnMut(&DecodedCache)>;

#[cfg(test)]
thread_local! {
    /// Run between each round's fetch and its decoding in a passing read
    /// (tests on one thread).
    pub(crate) static AFTER_FETCH: std::cell::RefCell<Option<AfterFetch>> =
        std::cell::RefCell::new(None);
}

pub(crate) const PACKS_PREFIX: &str = "packs";
pub(crate) const TOMBSTONES_PREFIX: &str = "packs/tombstones";
/// Shortest time between two refreshes a miss may trigger. Must stay well
/// under the repack fence (minutes); see the module comment.
pub(crate) const DEFAULT_REFRESH_INTERVAL: Duration = Duration::from_secs(5);
/// Indexes fetched at once when a refresh finds several new packs.
const LOAD_CONCURRENCY: usize = 8;
/// The pack-set generation stamp (ADR 0070): rewritten, last writer wins,
/// by every writer after it publishes or deletes a pack.
pub(crate) const GEN_KEY: &str = "packs/.gen";
/// How old a read of [`GEN_KEY`] a miss may reuse: concurrent misses in one
/// process share one request.
pub(crate) const GEN_WINDOW: Duration = Duration::from_millis(50);

pub(crate) fn gen_key() -> Path {
    Path::from(GEN_KEY)
}

/// The retired packs record of a bucket (ADR 0080): the filesystem's
/// `packs/retired` lines, rewritten whole (buckets have no append) only by
/// a lease holder, and followed by a write of [`GEN_KEY`].
pub(crate) const RETIRED_KEY: &str = "packs/.retired";

/// The bucket's retired record; empty if it has none.
pub(crate) async fn read_retired(store: &dyn ObjectStore) -> Result<Retired> {
    Ok(read_retired_versioned(store).await?.0)
}

/// The record with the version it was read at (`None`: absent), for a
/// conditional rewrite.
pub(crate) async fn read_retired_versioned(
    store: &dyn ObjectStore,
) -> Result<(Retired, Option<UpdateVersion>)> {
    match store.get(&Path::from(RETIRED_KEY)).await {
        Ok(r) => {
            let version = UpdateVersion {
                e_tag: r.meta.e_tag.clone(),
                version: r.meta.version.clone(),
            };
            match r.bytes().await {
                Ok(b) => Ok((parse_retired(&b), Some(version))),
                Err(e) if not_found(&e) => Ok((Retired::new(), None)),
                Err(e) => Err(storage_err(e)),
            }
        }
        Err(e) if not_found(&e) => Ok((Retired::new(), None)),
        Err(e) => Err(storage_err(e)),
    }
}

/// Replace the record with `r` only if it is still at `seen` (absent for
/// `None`): `Ok(false)` if another writer changed it since. A backend
/// without conditional updates (the local filesystem one) replaces it
/// unconditionally, as the lease falls back too. An empty record is
/// written empty rather than deleted, since a delete cannot be conditional.
/// Only under the repack lease; the caller announces it with [`bump_gen`].
pub(crate) async fn put_retired(
    store: &dyn ObjectStore,
    r: &Retired,
    seen: Option<UpdateVersion>,
) -> Result<bool> {
    let key = Path::from(RETIRED_KEY);
    let body = || PutPayload::from(encode_retired(r).into_bytes());
    let mode = match seen {
        Some(v) => PutMode::Update(v),
        None => PutMode::Create,
    };
    match store.put_opts(&key, body(), mode.into()).await {
        Ok(_) => Ok(true),
        Err(object_store::Error::Precondition { .. })
        | Err(object_store::Error::AlreadyExists { .. }) => Ok(false),
        Err(object_store::Error::NotFound { .. }) => Ok(false),
        Err(object_store::Error::NotImplemented { .. }) => {
            store.put(&key, body()).await.map_err(storage_err)?;
            Ok(true)
        }
        Err(e) => Err(storage_err(e)),
    }
}

/// What a read of [`GEN_KEY`] saw.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) enum Gen {
    /// No stamp: only older servers wrote this bucket.
    Absent,
    /// The stamp's contents, which every write makes unique. Compared
    /// instead of an etag: some backends derive the etag from metadata
    /// (the local filesystem's is inode, mtime and size), which two writes
    /// can share.
    Body(Bytes),
    /// An empty stamp, which no writer leaves, so changes cannot be seen.
    Unknown,
}

/// Announce a change of the published packs: write [`GEN_KEY`] with
/// contents no other write has (the pack id, this process, a counter and
/// the time). Called after the index PUT or the
/// deletes it announces, before the write returns: a reader that reads the
/// stamp after that sees new contents and lists `packs/`.
pub(crate) async fn bump_gen(store: &dyn ObjectStore, pack_id: &str) -> Result<()> {
    static WRITES: AtomicU64 = AtomicU64::new(0);
    let nanos = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap_or_default()
        .as_nanos();
    let body = format!(
        "{pack_id} {} {} {nanos}\n",
        crate::tmpfile::nonce(),
        WRITES.fetch_add(1, Ordering::Relaxed)
    );
    store
        .put(&gen_key(), PutPayload::from(body.into_bytes()))
        .await
        .map_err(storage_err)?;
    Ok(())
}

/// One GET of the stamp: about 60 bytes, so it costs what a HEAD does.
pub(crate) async fn read_gen(store: &dyn ObjectStore) -> Result<Gen> {
    match store.get(&gen_key()).await {
        Ok(r) => {
            let body = match r.bytes().await {
                Ok(b) => b,
                // Replaced or deleted between the response and its body.
                Err(e) if not_found(&e) => return Ok(Gen::Absent),
                Err(e) => return Err(storage_err(e)),
            };
            Ok(if body.is_empty() {
                Gen::Unknown
            } else {
                Gen::Body(body)
            })
        }
        Err(e) if not_found(&e) => Ok(Gen::Absent),
        Err(e) => Err(storage_err(e)),
    }
}

pub(crate) fn idx_key(id: &str) -> Path {
    Path::from(format!("{PACKS_PREFIX}/{id}.idx"))
}

pub(crate) fn pack_key(id: &str) -> Path {
    Path::from(format!("{PACKS_PREFIX}/{id}.pack"))
}

pub(crate) fn tombstone_key(id: &str, hash: &Hash) -> Path {
    Path::from(format!("{TOMBSTONES_PREFIX}/{id}/{hash}"))
}

pub(crate) fn is_pack_id(s: &str) -> bool {
    s.len() == 64 && s.bytes().all(|c| c.is_ascii_hexdigit())
}

/// One published pack: its index, in memory. The bytes stay in the bucket.
pub(crate) struct RemotePack {
    pub id: String,
    pub index: PackIndex,
}

impl PackLike for RemotePack {
    fn id(&self) -> &str {
        &self.id
    }
    fn index(&self) -> &PackIndex {
        &self.index
    }
}

/// The packs and tombstones as of one listing.
pub(crate) struct View {
    /// Searchable packs first, smallest first, then the ones a repack of
    /// this process superseded (see `packset::View`).
    pub packs: Vec<(Arc<RemotePack>, HashSet<Hash>)>,
    searchable: usize,
    /// The packs `packs/.retired` named when this view's listing read it
    /// (ADR 0080), ordered after the searchable ones.
    retired: Arc<HashSet<String>>,
    /// When the listing behind this view began.
    started: Instant,
    /// When the latest listing of `packs/` began, this one's or a later
    /// one that only looked for new packs.
    packs_started: Instant,
    /// The stamp a read that ended before that listing began saw: while a
    /// later read sees the same, no pack was published since.
    gen: Gen,
}

impl View {
    /// The first live packed copy of `hash`, in the packs reads search.
    pub fn locate(&self, hash: &Hash) -> Option<(&Arc<RemotePack>, IdxEntry)> {
        self.packs[..self.searchable].iter().find_map(|(p, dead)| {
            let e = p.index.find(hash)?;
            (!dead.contains(hash)).then_some((p, e))
        })
    }

    /// Where [`locate`](Self::locate) finds `hash`: the pack's place in
    /// this view and the object's offset in it.
    pub fn place(&self, hash: &Hash) -> Option<(usize, u64)> {
        self.packs[..self.searchable]
            .iter()
            .enumerate()
            .find_map(|(i, (p, dead))| {
                let e = p.index.find(hash)?;
                (!dead.contains(hash)).then_some((i, e.offset))
            })
    }

    /// The packs reads search: not superseded here, not retired.
    pub fn searchable(&self) -> &[(Arc<RemotePack>, HashSet<Hash>)] {
        &self.packs[..self.searchable]
    }

    pub fn pack(&self, id: &str) -> Option<&Arc<RemotePack>> {
        self.packs.iter().map(|(p, _)| p).find(|p| p.id == id)
    }

    pub fn is_empty(&self) -> bool {
        self.packs.is_empty()
    }
}

fn not_found(e: &object_store::Error) -> bool {
    matches!(e, object_store::Error::NotFound { .. })
}

pub(crate) async fn exists(store: &dyn ObjectStore, key: &Path) -> Result<bool> {
    match store.head(key).await {
        Ok(_) => Ok(true),
        Err(e) if not_found(&e) => Ok(false),
        Err(e) => Err(storage_err(e)),
    }
}

/// Every tombstone in the bucket, by pack id.
pub(crate) async fn list_tombstones(store: &dyn ObjectStore) -> Result<Tombstones> {
    let prefix = Path::from(TOMBSTONES_PREFIX);
    let mut out = Tombstones::new();
    let mut objects = store.list(Some(&prefix));
    while let Some(o) = objects.try_next().await.map_err(storage_err)? {
        let parts: Vec<_> = o.location.parts().collect();
        let [_, _, id, hash] = parts.as_slice() else {
            continue;
        };
        let Ok(hash) = hash.as_ref().parse::<Hash>() else {
            continue;
        };
        if is_pack_id(id.as_ref()) {
            out.entry(id.as_ref().to_string()).or_default().insert(hash);
        }
    }
    Ok(out)
}

/// The tombstones naming pack `id`.
pub(crate) async fn list_tombstones_of(store: &dyn ObjectStore, id: &str) -> Result<HashSet<Hash>> {
    let prefix = Path::from(format!("{TOMBSTONES_PREFIX}/{id}"));
    let listed: Vec<_> = store
        .list(Some(&prefix))
        .try_collect()
        .await
        .map_err(storage_err)?;
    Ok(listed
        .iter()
        .filter_map(|o| o.location.filename()?.parse().ok())
        .collect())
}

/// What sits directly under `packs/`: published ids (those with an index,
/// sorted), and every `.pack` with its last-modified time.
pub(crate) async fn list_packs_dir(
    store: &dyn ObjectStore,
) -> Result<(Vec<String>, Vec<(String, i64)>)> {
    let prefix = Path::from(PACKS_PREFIX);
    let listed = match store.list_with_delimiter(Some(&prefix)).await {
        Ok(l) => l,
        Err(e) if not_found(&e) => return Ok(Default::default()),
        Err(e) => return Err(storage_err(e)),
    };
    let mut ids = Vec::new();
    let mut packs = Vec::new();
    for o in listed.objects {
        let Some(name) = o.location.filename() else {
            continue;
        };
        if let Some(id) = name.strip_suffix(".idx").filter(|id| is_pack_id(id)) {
            ids.push(id.to_string());
        } else if let Some(id) = name.strip_suffix(".pack").filter(|id| is_pack_id(id)) {
            packs.push((id.to_string(), o.last_modified.timestamp()));
        }
    }
    ids.sort();
    Ok((ids, packs))
}

/// Fetch and check a published pack's index. `None` if the pack vanished (a
/// repack replaced it) while loading.
async fn load_pack(store: &dyn ObjectStore, id: &str) -> Result<Option<RemotePack>> {
    let idx_bytes = match store.get(&idx_key(id)).await {
        Ok(r) => r.bytes().await.map_err(storage_err)?,
        Err(e) if not_found(&e) => return Ok(None),
        Err(e) => return Err(storage_err(e)),
    };
    if pack::pack_id(&idx_bytes) != id {
        return Err(Error::Storage(format!(
            "corrupt pack index {id}.idx: its hash is not its name"
        )));
    }
    let index = PackIndex::decode(idx_bytes.to_vec())
        .map_err(|e| Error::Storage(format!("pack {id}: {e}")))?;
    let size = match store.head(&pack_key(id)).await {
        Ok(m) => m.size,
        Err(e) if not_found(&e) => return Ok(None),
        Err(e) => return Err(storage_err(e)),
    };
    if size != index.pack_len() {
        return Err(Error::Storage(format!(
            "corrupt pack {id}.pack: {size} bytes, index says {}",
            index.pack_len()
        )));
    }
    Ok(Some(RemotePack {
        id: id.to_string(),
        index,
    }))
}

/// A read of the stamp, kept for misses within [`GEN_WINDOW`] of it.
struct GenSeen {
    started: Instant,
    gen: Gen,
}

pub(crate) struct RemotePackSet {
    store: Arc<dyn ObjectStore>,
    view: RwLock<Option<Arc<View>>>,
    refreshing: tokio::sync::Mutex<()>,
    /// Held while reading the stamp; taken after `refreshing`, never before.
    gen_check: tokio::sync::Mutex<()>,
    last_gen: std::sync::Mutex<Option<GenSeen>>,
    /// Listings of `packs/` so far, for tests.
    lists: AtomicU64,
    decoded: DecodedCache,
    interval: Duration,
    /// Packs a repack of this process merged into a published pack, until
    /// they are deleted (see `packset::PackSet`).
    superseded: std::sync::Mutex<HashSet<String>>,
}

impl RemotePackSet {
    pub fn new(store: Arc<dyn ObjectStore>, decoded_capacity: usize, interval: Duration) -> Self {
        RemotePackSet {
            store,
            view: RwLock::new(None),
            refreshing: tokio::sync::Mutex::new(()),
            gen_check: tokio::sync::Mutex::new(()),
            last_gen: std::sync::Mutex::new(None),
            lists: AtomicU64::new(0),
            decoded: DecodedCache::new(decoded_capacity),
            interval,
            superseded: std::sync::Mutex::default(),
        }
    }

    /// Listings of `packs/` so far, for tests.
    #[cfg(test)]
    pub fn lists(&self) -> u64 {
        self.lists.load(Ordering::Relaxed)
    }

    /// One LIST of `packs/`, counted.
    async fn list_packs(&self, reason: ScanReason) -> Result<Vec<String>> {
        self.lists.fetch_add(1, Ordering::Relaxed);
        reason.record();
        Ok(list_packs_dir(&*self.store).await?.0)
    }

    /// The stamp as seen by a read that began at or after `since`: a recent
    /// one if there is one, else a new one, shared by concurrent callers.
    async fn gen_since(&self, since: Instant) -> Result<Gen> {
        let recent = |seen: &Option<GenSeen>| {
            seen.as_ref()
                .filter(|g| g.started >= since)
                .map(|g| g.gen.clone())
        };
        if let Some(g) = recent(&self.last_gen.lock().unwrap()) {
            return Ok(g);
        }
        let _one = self.gen_check.lock().await;
        if let Some(g) = recent(&self.last_gen.lock().unwrap()) {
            return Ok(g);
        }
        let started = Instant::now();
        let gen = read_gen(&*self.store).await?;
        *self.last_gen.lock().unwrap() = Some(GenSeen {
            started,
            gen: gen.clone(),
        });
        Ok(gen)
    }

    /// A new view of `packs`, ordered for reads, and stored as current.
    fn install(
        &self,
        mut packs: Vec<(Arc<RemotePack>, HashSet<Hash>)>,
        started: Instant,
        packs_started: Instant,
        gen: Gen,
        retired: Arc<HashSet<String>>,
    ) -> Arc<View> {
        let superseded = {
            let mut s = self.superseded.lock().unwrap();
            s.retain(|id| packs.iter().any(|(p, _)| p.id == *id));
            s.clone()
        };
        let searchable = order_packs(&mut packs, &hidden(&superseded, &retired));
        let view = Arc::new(View {
            packs,
            searchable,
            retired,
            started,
            packs_started,
            gen,
        });
        // Under the guard, so that a tombstone write after it publishes after
        // it too.
        let mut slot = self.view.write().unwrap();
        *slot = Some(view.clone());
        publish_view(&view.packs, searchable);
        drop(slot);
        view
    }

    /// Add a pack this process just published, without listing.
    pub async fn insert_published(&self, pack: RemotePack) {
        let _one = self.refreshing.lock().await;
        let Some(current) = self.current() else {
            return;
        };
        if current.pack(&pack.id).is_some() {
            return;
        }
        let mut packs = current.packs.clone();
        packs.push((Arc::new(pack), HashSet::new()));
        self.install(
            packs,
            current.started,
            current.packs_started,
            current.gen.clone(),
            current.retired.clone(),
        );
    }

    /// Stop searching `ids` (see `packset::PackSet::supersede`).
    pub async fn supersede(&self, ids: &[String]) {
        let _one = self.refreshing.lock().await;
        self.superseded.lock().unwrap().extend(ids.iter().cloned());
        if let Some(current) = self.current() {
            self.install(
                current.packs.clone(),
                current.started,
                current.packs_started,
                current.gen.clone(),
                current.retired.clone(),
            );
        }
    }

    /// Search `id` again (see `packset::PackSet::unsupersede`); takes
    /// effect at the next listing.
    pub fn unsupersede(&self, id: &str) {
        self.superseded.lock().unwrap().remove(id);
    }

    /// A view that holds every pack published before `since`: one LIST
    /// of `packs/` (shared by concurrent callers), loading only the packs
    /// not loaded yet, with their tombstones. What a miss needs now that
    /// any server's `put_many` publishes packs: a changeset naming their
    /// objects can be stored right after, and read through another
    /// server at once (ADR 0068).
    async fn refresh_new_packs(&self, since: Instant, reason: ScanReason) -> Result<Arc<View>> {
        let _one = self.refreshing.lock().await;
        let current = self.current();
        if let Some(v) = current.as_ref().filter(|v| v.packs_started >= since) {
            return Ok(v.clone());
        }
        let Some(current) = current else {
            drop(_one);
            return self.refresh_after(Instant::now(), ScanReason::First).await;
        };
        let gen = self.gen_since(Instant::now()).await?;
        // After the stamp: a retirement is written before the stamp that
        // announces it, so a stamp this view records was not followed by a
        // retirement this read missed.
        let retired = self.retired_now().await?;
        let packs_started = Instant::now();
        let ids = self.list_packs(reason).await?;
        let new: Vec<String> = ids
            .iter()
            .filter(|id| current.pack(id).is_none())
            .cloned()
            .collect();
        let mut packs: Vec<(Arc<RemotePack>, HashSet<Hash>)> = current
            .packs
            .iter()
            .filter(|(p, _)| ids.binary_search(&p.id).is_ok())
            .cloned()
            .collect();
        let loaded = self.open_packs(None, &new).await?;
        for p in loaded {
            let dead = list_tombstones_of(&*self.store, &p.id).await?;
            packs.push((p, dead));
        }
        Ok(self.install(packs, current.started, packs_started, gen, retired))
    }

    /// The view a miss of the current one should search: the periodic full
    /// listing if one is due, then, unless that holds `hash`, a listing of
    /// new packs only if the stamp changed since the view's listing (or
    /// the bucket has no usable stamp).
    async fn view_after_miss(&self, hash: &Hash) -> Result<Arc<View>> {
        let view = self.refresh_for_miss().await?;
        if view.locate(hash).is_some() {
            return Ok(view);
        }
        let asked = Instant::now();
        let gen = self
            .gen_since(asked.checked_sub(GEN_WINDOW).unwrap_or(asked))
            .await?;
        match (&gen, &view.gen) {
            (Gen::Body(now), Gen::Body(then)) if now == then => Ok(view),
            (Gen::Body(_), _) => self.refresh_new_packs(asked, ScanReason::MissChanged).await,
            _ => {
                self.refresh_new_packs(asked, ScanReason::MissUnstamped)
                    .await
            }
        }
    }

    /// The current view, `None` before the first listing: for hints
    /// that must make no request.
    pub(crate) fn current(&self) -> Option<Arc<View>> {
        self.view.read().unwrap().clone()
    }

    /// The current view, listing on first use.
    pub async fn view(&self) -> Result<Arc<View>> {
        match self.current() {
            Some(v) => Ok(v),
            None => {
                let since = Instant::now();
                let _one = self.refreshing.lock().await;
                if let Some(v) = self.current() {
                    return Ok(v);
                }
                drop(_one);
                self.refresh_after(since, ScanReason::First).await
            }
        }
    }

    /// A view listed now: one that began listing after this call.
    pub async fn refresh(&self) -> Result<Arc<View>> {
        self.rescan(ScanReason::Explicit).await
    }

    /// [`refresh`](Self::refresh), counted under `reason`.
    pub async fn rescan(&self, reason: ScanReason) -> Result<Arc<View>> {
        self.refresh_after(Instant::now(), reason).await
    }

    /// A view no older than the refresh interval, for a miss.
    async fn refresh_for_miss(&self) -> Result<Arc<View>> {
        let now = Instant::now();
        self.refresh_after(
            now.checked_sub(self.interval).unwrap_or(now),
            ScanReason::Interval,
        )
        .await
    }

    /// A view whose listing began at or after `since`: the current one if it
    /// qualifies (a concurrent caller may just have listed), else a new one.
    /// Packs already loaded are reused.
    async fn refresh_after(&self, since: Instant, reason: ScanReason) -> Result<Arc<View>> {
        let current = self.current();
        if let Some(v) = current.as_ref().filter(|v| v.started >= since) {
            return Ok(v.clone());
        }
        let _one = self.refreshing.lock().await;
        let current = self.current();
        if let Some(v) = current.as_ref().filter(|v| v.started >= since) {
            return Ok(v.clone());
        }
        let started = Instant::now();
        // Tombstones before the indexes: a repack deletes a replaced index
        // before its tombstones, so this order never pairs a listed pack with
        // a tombstone listing that has forgotten it. The stamp before the
        // listing of `packs/`, which then holds every pack it announces.
        let mut tombstones = list_tombstones(&*self.store).await?;
        let gen = self.gen_since(Instant::now()).await?;
        let retired = self.retired_now().await?;
        let ids = self.list_packs(reason).await?;
        let packs = self.open_packs(current.as_deref(), &ids).await?;
        let packs = packs
            .into_iter()
            .map(|p| {
                let dead = tombstones.remove(&p.id).unwrap_or_default();
                (p, dead)
            })
            .collect();
        Ok(self.install(packs, started, started, gen, retired))
    }

    /// The retired record as one GET reads it now.
    async fn retired_now(&self) -> Result<Arc<HashSet<String>>> {
        Ok(Arc::new(
            read_retired(&*self.store).await?.into_keys().collect(),
        ))
    }

    /// The packs published now, without listing tombstones: what a delete
    /// needs, at one LIST instead of a listing that grows with every
    /// tombstone GC has written.
    async fn packs_now(&self) -> Result<Vec<Arc<RemotePack>>> {
        let (ids, _) = list_packs_dir(&*self.store).await?;
        let current = self.current();
        self.open_packs(current.as_deref(), &ids).await
    }

    /// The packs `ids` names, in that order, reusing indexes already loaded.
    /// Packs that vanished while loading are left out.
    async fn open_packs(
        &self,
        current: Option<&View>,
        ids: &[String],
    ) -> Result<Vec<Arc<RemotePack>>> {
        let mut open: HashMap<String, Arc<RemotePack>> = HashMap::new();
        if let Some(v) = current {
            for (p, _) in &v.packs {
                open.insert(p.id.clone(), p.clone());
            }
        }
        let missing: Vec<String> = ids
            .iter()
            .filter(|id| !open.contains_key(*id))
            .cloned()
            .collect();
        // Owned inputs: borrowing ones trip the `Send` check of the
        // `async_trait` futures this runs in.
        let loaded: Vec<Option<RemotePack>> = futures::stream::iter(missing)
            .map(|id| {
                let store = self.store.clone();
                async move { load_pack(&*store, &id).await }
            })
            .buffered(LOAD_CONCURRENCY)
            .try_collect()
            .await?;
        for p in loaded.into_iter().flatten() {
            open.insert(p.id.clone(), Arc::new(p));
        }
        Ok(ids.iter().filter_map(|id| open.get(id)).cloned().collect())
    }

    /// Bytes of a packed object, `None` if no live packed copy exists in
    /// the view a miss gets ([`view_after_miss`](Self::view_after_miss)).
    pub async fn get(&self, hash: &Hash) -> Result<Option<Bytes>> {
        self.get_with(hash, Reads::Keep).await
    }

    /// [`get`](Self::get); a passing read leaves the decoded cache as it
    /// was (see [`Reads`]).
    pub(crate) async fn get_with(&self, hash: &Hash, reads: Reads<'_>) -> Result<Option<Bytes>> {
        let mut view = self.view().await?;
        if view.locate(hash).is_none() {
            let started = Instant::now();
            view = self.view_after_miss(hash).await?;
            let found = view.locate(hash).is_some() as usize;
            record_miss(started, found, 1 - found, view.packs_started);
        }
        self.read_located(view, hash, reads).await
    }

    /// [`get_with`](Self::get_with) of each of `hashes`, passing, read
    /// together: the frames of every chain a round of them needs are
    /// fetched at once, one batched ranged read per pack, and the objects
    /// then decoded one after another, so a base an earlier object decoded
    /// (in `own`) is neither fetched nor decoded again. A round takes
    /// objects until it holds [`PASS_FRAMES`] bytes of frames, so it can
    /// pass that by its last object's chain. Its frames are fetched in
    /// groups of ranged reads ([`pass_reads`]), each group's spans, gaps
    /// included, dropped once its frames are copied out: a round holds its
    /// frames and at most one group in flight, about twice [`PASS_FRAMES`].
    /// A pack that answers 404 was repacked away since the view: `packs/`
    /// is listed again and what is left planned on that view, up to
    /// [`PASS_REPLANS`] times. What the batch cannot answer is read alone,
    /// as `get_with` reads it, [`GET_IN_FLIGHT`] at once: an object the
    /// view does not hold, a frame a plan needs that was not fetched, or a
    /// gone pack's objects once the replans are spent.
    pub(crate) async fn get_many_passing(
        &self,
        hashes: &[Hash],
        own: &PassCache,
    ) -> Result<Vec<Option<Bytes>>> {
        self.get_many_passing_within(hashes, own, PASS_FRAMES, PASS_GAP)
            .await
    }

    /// [`get_many_passing`](Self::get_many_passing), holding at most
    /// `limit` bytes of frames a round, reading frames at most `gap` apart
    /// together.
    pub(crate) async fn get_many_passing_within(
        &self,
        hashes: &[Hash],
        own: &PassCache,
        limit: usize,
        gap: u64,
    ) -> Result<Vec<Option<Bytes>>> {
        let mut out = vec![None; hashes.len()];
        let mut ask: Vec<usize> = (0..hashes.len()).collect();
        let mut view = self.view().await?;
        let mut replans = 0;
        loop {
            // Read alone, side by side: not in this view (rare: absent, or
            // in a pack published since), in a pack gone once the replans
            // are spent, or a frame a plan needs that was not fetched.
            let mut alone: Vec<usize> = Vec::new();
            // Planned again on a view listed after a pack answered 404.
            let mut again: Vec<usize> = Vec::new();
            let mut todo: Vec<(usize, usize, &Arc<RemotePack>, IdxEntry)> = Vec::new();
            for &i in &ask {
                match (view.place(&hashes[i]), view.locate(&hashes[i])) {
                    (Some((at, _)), Some((p, e))) => todo.push((at, i, p, e)),
                    _ => alone.push(i),
                }
            }
            todo.sort_by_key(|(at, _, _, e)| (*at, e.offset));
            let mut rest = &todo[..];
            // Packs that answered 404: deleted since the view (repacked
            // away). Their frames are not asked for again.
            let mut gone: HashSet<&str> = HashSet::new();
            while !rest.is_empty() {
                // Plan a round: the frames its chains need, each once.
                let mut wanted: BTreeMap<&str, BTreeMap<u64, u64>> = BTreeMap::new();
                let (mut bytes, mut n) = (0usize, 0);
                for (_, _, p, e) in rest {
                    if n > 0 && bytes >= limit {
                        break;
                    }
                    n += 1;
                    if gone.contains(p.id.as_str()) {
                        continue;
                    }
                    let chain = self.decoded.plan(&p.id, &p.index, e, Reads::Pass(own))?;
                    let frames = wanted.entry(p.id.as_str()).or_default();
                    for c in &chain.entries {
                        if frames.insert(c.offset, c.stored_len).is_none() {
                            bytes += c.stored_len as usize;
                        }
                    }
                }
                let (round, later) = rest.split_at(n);
                rest = later;
                let mut fetched: HashMap<(&str, u64), Bytes> = HashMap::new();
                for (id, frames) in &wanted {
                    let key = pack_key(id);
                    'groups: for group in pass_reads(frames, gap, limit as u64) {
                        let got: Vec<_> = futures::stream::iter(group.clone())
                            .map(|r| {
                                let (store, key) = (self.store.clone(), key.clone());
                                async move { store.get_range(&key, r).await }
                            })
                            .buffered(PASS_FETCHES)
                            .collect()
                            .await;
                        for (r, b) in group.iter().zip(got) {
                            let b = match b {
                                Ok(b) => b,
                                Err(err) if not_found(&err) => {
                                    gone.insert(*id);
                                    break 'groups;
                                }
                                Err(err) => return Err(storage_err(err)),
                            };
                            for (&o, &l) in frames.range(r.start..r.end) {
                                let (from, to) =
                                    ((o - r.start) as usize, (o + l - r.start) as usize);
                                // A frame cut short is left out: its object
                                // is read alone, which reports it.
                                if to > b.len() {
                                    continue;
                                }
                                // Copied out unless the read is the frame: a
                                // slice would hold the whole span.
                                let f = match (from, to) == (0, b.len()) {
                                    true => b.clone(),
                                    false => Bytes::copy_from_slice(&b[from..to]),
                                };
                                fetched.insert((*id, o), f);
                            }
                        }
                    }
                }
                #[cfg(test)]
                AFTER_FETCH.with(|h| h.borrow_mut().as_mut().map(|f| f(&self.decoded)));
                let replan = !gone.is_empty() && replans < PASS_REPLANS;
                for (_, i, p, e) in round {
                    if gone.contains(&p.id.as_str()) {
                        if replan {
                            again.push(*i)
                        } else {
                            alone.push(*i)
                        }
                        continue;
                    }
                    let chain = self.decoded.plan(&p.id, &p.index, e, Reads::Pass(own))?;
                    let have = |c: &IdxEntry| fetched.contains_key(&(p.id.as_str(), c.offset));
                    if !chain.entries.iter().all(have) {
                        alone.push(*i);
                        continue;
                    }
                    let frame = |c: &IdxEntry| match fetched.get(&(p.id.as_str(), c.offset)) {
                        Some(f) if f.len() as u64 == c.stored_len => Ok(f.clone()),
                        _ => Err(Error::Storage(format!(
                            "short read of pack {} at {}",
                            p.id, c.offset
                        ))),
                    };
                    out[*i] =
                        Some(
                            self.decoded
                                .finish(&p.id, e, chain, frame, Reads::Pass(own))?,
                        );
                }
                if replan {
                    again.extend(rest.iter().map(|(_, i, _, _)| *i));
                    break;
                }
            }
            let lone: Vec<(usize, Option<Bytes>)> = futures::stream::iter(alone)
                .map(|i| async move {
                    self.get_with(&hashes[i], Reads::Pass(own))
                        .await
                        .map(|b| (i, b))
                })
                .buffer_unordered(GET_IN_FLIGHT)
                .try_collect()
                .await?;
            for (i, b) in lone {
                out[i] = b;
            }
            if again.is_empty() {
                return Ok(out);
            }
            // The rest is planned again on a view listed after the 404,
            // which holds what replaced the pack.
            view = self.refresh().await?;
            replans += 1;
            ask = again;
        }
    }

    /// [`get`](Self::get), with a `None` that is exact: after a miss of the
    /// view a miss gets, one listing of `packs/` that began after `called`,
    /// which holds every pack published before then.
    pub async fn get_exact(&self, hash: &Hash, called: Instant) -> Result<Option<Bytes>> {
        let mut view = self.view().await?;
        if view.locate(hash).is_none() {
            let started = Instant::now();
            view = self.view_after_miss(hash).await?;
            if view.locate(hash).is_none() {
                view = self
                    .refresh_new_packs(called, ScanReason::MissForced)
                    .await?;
            }
            let found = view.locate(hash).is_some() as usize;
            record_miss(started, found, 1 - found, view.packs_started);
        }
        self.read_located(view, hash, Reads::Keep).await
    }

    /// Read `hash` from the pack `view` locates it in, listing again if
    /// that pack was deleted.
    async fn read_located(
        &self,
        mut view: Arc<View>,
        hash: &Hash,
        reads: Reads<'_>,
    ) -> Result<Option<Bytes>> {
        // A pack deleted after its fence (this view predates the repack that
        // replaced it) answers 404; the refresh finds the replacement.
        for _ in 0..3 {
            let Some((p, e)) = view.locate(hash) else {
                return Ok(None);
            };
            if let Some(b) = self.decode_with(p, &e, reads).await? {
                return Ok(Some(b));
            }
            view = self.refresh().await?;
        }
        Err(Error::Storage(format!(
            "pack holding {hash} is listed but its .pack is missing"
        )))
    }

    /// Exact even across processes: a tombstone or a replaced pack written
    /// since this view was listed is seen, because GC's existence checks
    /// rely on it (ADR 0012).
    pub async fn contains(&self, hash: &Hash) -> Result<bool> {
        let mut view = self.view().await?;
        if view.locate(hash).is_none() {
            let started = Instant::now();
            view = self.view_after_miss(hash).await?;
            let found = view.locate(hash).is_some() as usize;
            record_miss(started, found, 1 - found, view.packs_started);
        }
        for _ in 0..3 {
            let Some((p, _)) = view.locate(hash) else {
                return Ok(false);
            };
            // The tombstone first, then the index. A delete tombstones every
            // pack it lists, so if the pack still exists after its tombstone
            // was found absent, no delete had finished before that look.
            // The other order could miss a delete that tombstoned only the
            // replacement after this pack was removed.
            let dead = exists(&*self.store, &tombstone_key(&p.id, hash)).await?;
            if !dead && exists(&*self.store, &idx_key(&p.id)).await? {
                return Ok(true);
            }
            view = self.refresh().await?;
        }
        Err(Error::Storage(format!(
            "packs holding {hash} keep changing; try again"
        )))
    }

    /// Decode an entry with one batched ranged read of its chain's frames.
    /// `None` if the pack is gone.
    pub async fn decode(&self, p: &RemotePack, e: &IdxEntry) -> Result<Option<Bytes>> {
        self.decode_with(p, e, Reads::Keep).await
    }

    /// [`decode`](Self::decode); a passing read goes through the decoded
    /// cache without changing it.
    pub(crate) async fn decode_with(
        &self,
        p: &RemotePack,
        e: &IdxEntry,
        reads: Reads<'_>,
    ) -> Result<Option<Bytes>> {
        let chain = self.decoded.plan(&p.id, &p.index, e, reads)?;
        let ranges: Vec<_> = chain
            .entries
            .iter()
            .map(|e| e.offset..e.offset + e.stored_len)
            .collect();
        let frames = if ranges.is_empty() {
            Vec::new()
        } else {
            // Coalesces nearby ranges into one request and fetches the rest
            // in parallel.
            match self.store.get_ranges(&pack_key(&p.id), &ranges).await {
                Ok(f) => f,
                Err(err) if not_found(&err) => return Ok(None),
                Err(err) => return Err(storage_err(err)),
            }
        };
        let mut by_offset: HashMap<u64, Bytes> =
            chain.entries.iter().map(|e| e.offset).zip(frames).collect();
        self.decoded
            .finish(
                &p.id,
                e,
                chain,
                |entry| match by_offset.remove(&entry.offset) {
                    Some(f) if f.len() as u64 == entry.stored_len => Ok(f),
                    _ => Err(Error::Storage(format!(
                        "short read of pack {} at {}",
                        p.id, entry.offset
                    ))),
                },
                reads,
            )
            .map(Some)
    }

    /// The bytes of `hash` in pack `id`, tombstoned or not. Repack uses it to
    /// restore a loose copy it should not have deleted.
    pub async fn read_from(&self, id: &str, hash: &Hash) -> Result<Option<Bytes>> {
        let view = self.view().await?;
        let view = match view.pack(id) {
            Some(_) => view,
            None => self.refresh().await?,
        };
        let Some(p) = view.pack(id) else {
            return Ok(None);
        };
        match p.index.find(hash) {
            Some(e) => self.decode(p, &e).await,
            None => Ok(None),
        }
    }

    /// Hide every packed copy of `hash`, add the packs it hid one in to
    /// `hidden`, and return whether there was one. A copy in a pack `hidden`
    /// already names counts only if its tombstone is gone: a repack that
    /// publishes a pack again under its id drops the tombstones written for
    /// it before. Lists the packs first, so one another process published
    /// is not missed; a copy already tombstoned is tombstoned again, which
    /// is idempotent.
    pub async fn tombstone(&self, hash: &Hash, hidden: &mut HashSet<String>) -> Result<bool> {
        let mut ids = Vec::new();
        for p in self.packs_now().await? {
            if p.index.find(hash).is_some()
                && !(hidden.contains(&p.id)
                    && exists(&*self.store, &tombstone_key(&p.id, hash)).await?)
            {
                ids.push(p.id.clone());
            }
        }
        if ids.is_empty() {
            return Ok(false);
        }
        self.write_tombstones(ids.iter().map(|id| (id.as_str(), *hash)))
            .await?;
        hidden.extend(ids);
        Ok(true)
    }

    /// Write tombstones, then hide them in the cached view too.
    pub async fn write_tombstones<'a>(
        &self,
        items: impl IntoIterator<Item = (&'a str, Hash)>,
    ) -> Result<()> {
        let items: Vec<(String, Hash)> = items
            .into_iter()
            .map(|(id, h)| (id.to_string(), h))
            .collect();
        let keys: Vec<Path> = items.iter().map(|(id, h)| tombstone_key(id, h)).collect();
        futures::stream::iter(keys)
            .map(|key| {
                let store = self.store.clone();
                async move {
                    store
                        .put(&key, PutPayload::default())
                        .await
                        .map_err(storage_err)
                }
            })
            .buffer_unordered(16)
            .try_collect::<Vec<_>>()
            .await?;
        let mut slot = self.view.write().unwrap();
        if let Some(v) = slot.as_ref() {
            let mut packs = v.packs.clone();
            for (p, dead) in &mut packs {
                dead.extend(items.iter().filter(|(id, _)| *id == p.id).map(|(_, h)| *h));
            }
            publish_view(&packs, v.searchable);
            *slot = Some(Arc::new(View {
                packs,
                searchable: v.searchable,
                retired: v.retired.clone(),
                started: v.started,
                packs_started: v.packs_started,
                gen: v.gen.clone(),
            }));
        }
        Ok(())
    }

    /// Merge a page of loose objects with the packed ones. The view may be
    /// up to a refresh interval old: a repack deletes loose copies only a
    /// fence after it publishes, so any pack replacing a copy missing from
    /// the loose page is in it. GC lists page by page, and listing every
    /// tombstone per page would make a full listing quadratic.
    pub async fn merge_page(
        &self,
        loose: Vec<BlobMeta>,
        after: Option<Hash>,
        limit: usize,
    ) -> Result<Vec<BlobMeta>> {
        let view = self.refresh_for_miss().await?;
        if view.is_empty() {
            return Ok(loose);
        }
        let packs = view.packs.iter().map(|(p, dead)| (&p.index, dead));
        Ok(merge_listing(packs, loose, after, limit))
    }
}
