//! The [`Repo`] handle and changeset creation.

use std::collections::{HashMap, HashSet};
use std::sync::{Arc, Mutex};

use bytes::Bytes;
use leep_core::api::ChangesetInfo;
use leep_core::prefix::IdPrefix;
use leep_core::refname;
use leep_core::revision;
use leep_core::{
    BlobStore, Changeset, ChangesetId, DerivedRow, Error, FileChange, Hash, MetaStore, RepoPath,
    Result, TreeNode,
};

use crate::cache_cost::{self, HeapSize};
use crate::derived::{
    self,
    history_pack::{Part, RawNode},
    DerivedKind, Generation, LastMerge, NodeRef, RootTree, SkipEntry, Skiplist, StoredHistoryNode,
};
use crate::lazy_tree::MAX_LAZY_DEPTH;
use crate::signatures::{LandPolicy, PolicySet};
use crate::tree_ops::{apply_changes, build_tree, named_contents, Reads, TreeView};

/// Longest path, in bytes, a client changeset may name (Linux's `PATH_MAX`).
pub const MAX_PATH_BYTES: usize = 4096;
/// Most distinct directories a client changeset's paths may name, and their
/// total length. Building the new tree keeps every changed directory and its
/// full path in memory, so unbounded paths cost quadratic memory: one request
/// with a few megabytes of `a/a/a/...` could exhaust the server.
const MAX_CHANGED_DIRS: usize = 1_000_000;
const MAX_CHANGED_DIR_BYTES: usize = 256 << 20;

/// Refuse paths that would make tree building blow up (see the constants).
fn check_path_bounds<'a>(paths: impl Iterator<Item = &'a RepoPath>) -> Result<()> {
    let mut dirs = HashSet::new();
    let mut bytes = 0usize;
    for path in paths {
        let s = path.as_str();
        if s.len() > MAX_PATH_BYTES {
            return Err(Error::Invalid(format!(
                "path of {} bytes; the limit is {MAX_PATH_BYTES}",
                s.len()
            )));
        }
        for (i, _) in s.match_indices('/') {
            if dirs.insert(&s[..i]) {
                bytes += i;
                if dirs.len() > MAX_CHANGED_DIRS || bytes > MAX_CHANGED_DIR_BYTES {
                    return Err(Error::Invalid(format!(
                        "changeset touches too many directories (limit {MAX_CHANGED_DIRS} \
                         directories or {MAX_CHANGED_DIR_BYTES} bytes of directory names)"
                    )));
                }
            }
        }
    }
    Ok(())
}

/// What [`Repo::read_create_inputs`] found, one slot per parent or content.
/// `None` means not supplied: the caller reads or derives it singly.
struct CreateInputs {
    parents_stored: Option<Vec<bool>>,
    condemned: Option<Vec<Option<Bytes>>>,
    parent_generations: Vec<Option<u64>>,
    base_tree: Option<Hash>,
    parent_skiplist: Option<Arc<[SkipEntry]>>,
    /// The first parent's own parents, when it was read.
    first_parent: Option<Vec<ChangesetId>>,
    /// The `last_merge-v1` values of the first parent and of its first
    /// parent, when stored.
    last_merges: [Option<u64>; 2],
    /// A parent's generation row read here that its own parents' rows
    /// contradict ([`derived::generation::check_parent`]).
    generation_refused: Option<Error>,
}

/// A repository: content-addressed blobs plus changeset metadata.
#[derive(Clone)]
pub struct Repo {
    blobs: Arc<dyn BlobStore>,
    /// The metadata store as read: `rows` through the derived segment view
    /// (ADR 0104), or a land batch's staged store over it.
    meta: Arc<dyn MetaStore>,
    /// The metadata store itself, without the segment view: what the
    /// compactor seals from and deletes in.
    rows: Arc<dyn MetaStore>,
    /// The live derived segments this handle reads, shared by clones.
    pub(crate) segments: Arc<crate::derived_segments::Segments>,
    /// Per-ref queues that group concurrent lands into batches (see `land`).
    pub(crate) land_queues: Arc<crate::land::LandQueues>,
    /// How long a ref's queue may grow before lands are refused (ADR 0060,
    /// section 2; ADR 0068); `None` admits every land.
    pub(crate) land_queue_bound: Option<crate::land::LandQueueBound>,
    pub(crate) land_policy: Option<Arc<dyn LandPolicy>>,
    /// Batches this server's lands with every other server's on the same ref
    /// (ADR 0056); `None` batches only the lands this process receives.
    pub(crate) land_coordinator: Option<Arc<crate::land_coord::LandCoordinator>>,
    /// Copy disjoint lands onto the head without a merge (ADR 0066).
    pub(crate) land_fast_path: bool,
    /// How a land's slow path treats same-path overlaps, per ref.
    pub(crate) land_conflicts: Arc<crate::LandConflicts>,
    /// Parents and generations of changesets seen by history walks.
    pub(crate) ancestry: Arc<AncestryCache>,
    /// Whether [`Repo::root_tree`] answers from, and fills, the roots in
    /// `ancestry`. Off for verification and repair, which replace damaged
    /// rows as they go: a damaged root read before its replacement must not
    /// answer the reads after it.
    root_cache: bool,
    /// Decoded path-history nodes, keyed by `NodeRef::cache_key` (see
    /// `read_history_row`).
    pub(crate) history_rows: Arc<HistoryRowCache>,
    /// Decoded patches that still name their keyframe's entries by
    /// position: a node evicted from `history_rows` is named again from here
    /// without decoding its part.
    pub(crate) history_raw: Arc<HistoryRawCache>,
    /// Nodes of packs derived but not yet stored (see `stage_history_pack`).
    pub(crate) history_staged: Arc<Mutex<StagedNodes>>,
    /// Parts of packs read, by row key, whose nodes are decoded when asked
    /// for (see `read_history_row`).
    pub(crate) history_parts: Arc<HistoryPartCache>,
    /// The root history node of changesets whose pack was read, by id: a
    /// path lookup at a changeset would otherwise read its value each time.
    pub(crate) history_roots: Arc<HistoryRootCache>,
    /// Tree nodes viewed for lookups (see `read_tree_view`).
    pub(crate) trees: Arc<TreeCache>,
    pub(crate) nodes: Arc<NodeCache>,
    /// Trees of created changesets that were not stored, derived on demand
    /// (ADR 0069).
    pub(crate) lazy: Arc<crate::lazy_tree::LazyTrees>,
    /// Whether creates of client changesets leave their tree nodes out
    /// (ADR 0069).
    pub(crate) lazy_create: bool,
    /// What [`Repo::with_cache_budget`] set, for handles made from this one
    /// (verify's shadow) to take the same budget.
    pub(crate) cache_budget: usize,
    /// Encoded `tree-trigrams-v2` rows, and the keyframes their patches
    /// are on, read from the store by searches and search derivations (see
    /// `Repo::search_tree_rows`).
    pub(crate) search_trees: Arc<SearchTreeCache>,
    /// Skiplists computed, or read while creating changesets (see
    /// `SkiplistCache`).
    pub(crate) skiplists: Arc<SkiplistCache>,
    /// Skiplists read from the store by queries (see `SkipReadCache`).
    pub(crate) skip_reads: Arc<SkipReadCache>,
    /// Decoded `log-filter-v1` rows and author names (see `filter_row`).
    pub(crate) log_filter: Arc<crate::derived::LogFilterCaches>,
    /// One lock per derived kind, held while a missing range is derived (see
    /// `derived::derive`).
    pub(crate) derive_locks: Arc<Mutex<HashMap<&'static str, DeriveLock>>>,
    /// Values of staged kinds computed but not stored yet, by kind and
    /// changeset (see `derived::derive`).
    pub(crate) staged_values: Arc<Mutex<HashMap<(&'static str, Hash), Bytes>>>,
    /// The store's git commit style once read (ADR 0090). It is written
    /// once, so a handle keeps it.
    pub(crate) git_style: Arc<std::sync::OnceLock<leep_gitobj::CommitStyle>>,
    /// Changesets a derivation of a missing range works on at once (ADR
    /// 0050).
    derive_jobs: usize,
    /// Values computed by `derived::derive`, any kind: what `repair
    /// rederive --missing` reports, and tests check for duplicated work.
    pub(crate) derive_calls: Arc<std::sync::atomic::AtomicUsize>,
    /// What queries do about lagging indexes (ADR 0058); `None` is `local`
    /// mode.
    pub(crate) index_policy: Option<Arc<crate::indexing::IndexPolicy>>,
    /// Set on the handle of one bounded query: the changesets it examines
    /// directly, and that it may not derive an index range.
    pub(crate) bounded: Option<Arc<crate::indexing::bounded::Bounded>>,
    /// Asked before each write of a derivation: the warmer's lease (ADR
    /// 0058).
    pub(crate) write_guard: Option<Arc<dyn WriteGuard>>,
    /// The last read of `gc-fence-active-v1` (ADR 0059), shared by clones.
    pub(crate) fence_flag: Arc<crate::changeset_gc::FenceFlag>,
    /// Whether writes through this handle rescue the changesets they name
    /// (ADR 0059). Off for a land batch's staged handle, whose batch rescues
    /// before it moves the ref.
    pub(crate) rescues_on_write: bool,
    /// Decoded tree nodes a land batch attempt read or wrote (ADR 0066):
    /// its replays build each land's tree on the one before, so they find
    /// the nodes they rewrite in memory instead of reading and decoding
    /// them again. `None` outside a staged batch.
    pub(crate) node_memo: Option<Arc<crate::land_stage::NodeMemo>>,
    /// The land batch attempt's read-ahead of skiplist rows (ADR 0079),
    /// which a copy waits for before building its list. `None` outside a
    /// staged batch.
    pub(crate) skip_plan: Option<crate::derived::SkipPlan>,
    /// Permits for running skiplist plans, shared by clones: each holds one
    /// metadata connection of the land lane at a time beside its leader's,
    /// so their number is bounded (ADR 0079).
    pub(crate) skip_plans: Arc<tokio::sync::Semaphore>,
    /// Permits for the metadata reads of a search's directory opens, shared
    /// by every search through this handle and its clones; `None` leaves
    /// them unbounded. See [`Repo::with_search_pool_permits`].
    pub(crate) search_pool: Option<Arc<tokio::sync::Semaphore>>,
    /// Search derivations in flight, by tree root, shared by clones (see
    /// `Repo::tree_row_unstored`).
    pub(crate) search_flights: Arc<crate::search::index::Flights>,
    /// Whether `blob-trigrams-v1` rows may be stored, for the fallback
    /// read of blobs without a `blob-trigrams-v2` row (ADR 0102), shared by
    /// clones.
    pub(crate) retired_blob_rows: Arc<crate::search::index::RetiredBlobRows>,
    /// Directory filters this process removed at rest (ADR 0109), counted
    /// for search retention: a change makes its backfill check every
    /// current node again.
    pub(crate) filter_expiries: Arc<std::sync::atomic::AtomicU64>,
    /// Whether tree nodes this handle reads go into the shared node cache:
    /// off for walks over many revisions (search row retention, ADR 0102)
    /// that would evict what queries use.
    pub(crate) cache_nodes: bool,
    /// Stored tree nodes are read with
    /// [`BlobStore::get_many_passing`](leep_core::BlobStore::get_many_passing):
    /// the blob store's caches answer but keep nothing new
    /// ([`Repo::passing_caches`]).
    pass_caches: bool,
    /// Blames running detached, by changeset and path, shared by clones
    /// (ADR 0078).
    pub(crate) blame_flights: Arc<crate::blame_flight::BlameFlights>,
    /// Versions a blame replays between checkpoints (ADR 0078); tests make
    /// it small.
    pub(crate) blame_checkpoint_every: usize,
    /// What one blame replay reads and keeps at once; tests make it small.
    pub(crate) blame_replay: crate::blame_follow::ReplayLimits,
    /// The largest version of a file a blame compares (ADR 0065).
    pub(crate) blame_limits: crate::blame::BlameLimits,
    /// Path logs, blames and searches running now, shared by clones: a path
    /// log reads ahead only while they are few.
    pub(crate) read_load: Arc<crate::read_load::ReadLoad>,
    /// What blame replays may reserve at once; `None`: no budget.
    pub(crate) blame_memory: Option<Arc<crate::blame_flight::BlameMemory>>,
    /// How this handle's replay waits for memory: set on the handle a
    /// detached or inline blame runs on.
    pub(crate) blame_wait: Option<Arc<crate::blame_flight::Waiting>>,
    /// Files blamed lately, whose blames the blame warmer keeps current
    /// (ADR 0083); shared by clones.
    pub(crate) blame_tracker: Arc<crate::blame_warm::BlameTracker>,
    /// Sessions (ADR 0095); `None` keeps none. Advisory: no land reads it.
    pub(crate) coord: Option<Arc<dyn leep_core::coord::CoordStore>>,
    /// Heartbeats held until the next flush, shared by clones.
    pub(crate) beats: Arc<crate::sessions::BeatBuffer>,
    /// Events held until the next flush, and their readers (ADR 0099),
    /// shared by clones.
    pub(crate) events: Arc<crate::events::Events>,
    /// Review request expiry and the wake-up of inbox waiters, shared by
    /// clones.
    pub(crate) review_hub: Arc<crate::review_requests::RequestHub>,
    /// Notices already said and recent overlap answers (ADR 0096), shared
    /// by clones.
    pub(crate) notices: Arc<crate::notices::NoticeState>,
    /// Whether answers carry notices (`--notices`); overlaps are still
    /// answered when asked for.
    pub(crate) notices_on: bool,
    /// The ref work lands on when it names none (`--default-ref`): a
    /// session without a target ref hears of lands there (ADR 0096).
    pub(crate) default_ref: Arc<str>,
    /// Merges found clean outside these path scopes
    /// ([`Repo::merge_writes_outside`]), shared by clones.
    pub(crate) clean_merges: Arc<Mutex<crate::merge::CleanMerges>>,
    /// Seconds an idle session may stay quiet before it is stale (0: never).
    pub(crate) session_stale_after: i64,
    /// Review refs' changed paths for overlap notices (ADR 0140), shared by
    /// clones.
    pub(crate) review_overlaps: Arc<crate::review_overlaps::ReviewOverlaps>,
}

/// Whether a derivation may go on writing rows: the index lease it derives
/// under is still held.
#[async_trait::async_trait]
pub(crate) trait WriteGuard: Send + Sync {
    async fn allowed(&self) -> bool;
}

type DeriveLock = Arc<tokio::sync::Mutex<()>>;

/// Parents, generation and root tree of changesets, kept in memory because
/// history walks (`is_ancestor`, `merge_base`) visit thousands of changesets
/// and would otherwise make a metadata round trip, and decode a whole
/// changeset, per step, and every read of a tree starts from its root. All
/// are immutable, so entries never go stale. Bounded: entries live
/// in two generations of maps, and the older one is dropped when the newer
/// fills, so recently used entries survive.
pub(crate) struct AncestryCache {
    inner: Mutex<AncestryMaps>,
    /// Bytes per map, its table's room included.
    limit: usize,
}

impl Default for AncestryCache {
    fn default() -> Self {
        Self::scaled(CacheScale::default())
    }
}

#[derive(Default)]
struct AncestryMaps {
    new: AncestryMap,
    old: AncestryMap,
}

/// One generation of [`AncestryCache`], and what it holds: its table, as
/// large as it has ever grown (entries moved to the newer generation leave
/// their room behind), and the lists of parents its entries own.
#[derive(Default)]
struct AncestryMap {
    map: HashMap<ChangesetId, AncestryEntry, ByKey>,
    /// The largest `capacity()` the table has reported.
    room: usize,
    /// What the entries own on the heap.
    owned: usize,
}

impl AncestryMap {
    fn bytes(&self) -> usize {
        leep_core::heap_size::hash_table::<(ChangesetId, AncestryEntry)>(self.room) + self.owned
    }

    /// [`AncestryMap::bytes`] once a new key owning `owned` is in.
    fn bytes_with(&self, owned: usize) -> usize {
        let room = leep_core::heap_size::hash_room_for_one_more(
            self.map.len(),
            self.map.capacity(),
            self.room,
        );
        leep_core::heap_size::hash_table::<(ChangesetId, AncestryEntry)>(room) + self.owned + owned
    }

    fn remove(&mut self, id: &ChangesetId) -> Option<AncestryEntry> {
        let e = self.map.remove(id)?;
        self.owned -= e.owned();
        Some(e)
    }

    fn insert(&mut self, id: ChangesetId, e: AncestryEntry) {
        self.owned += e.owned();
        self.map.insert(id, e);
        self.room = self.room.max(self.map.capacity());
    }
}

/// Hashing for maps keyed by content hashes (changeset ids, row and node
/// addresses): they are uniform already, and SipHash over 32 bytes was a
/// visible part of path-history derivation, which looks them up constantly.
pub(crate) type ByKey = std::hash::BuildHasherDefault<KeyHasher>;

/// See [`ByKey`]: an FxHash-style mix of the bytes written.
#[derive(Default)]
pub(crate) struct KeyHasher(u64);

impl std::hash::Hasher for KeyHasher {
    fn finish(&self) -> u64 {
        self.0
    }

    fn write(&mut self, bytes: &[u8]) {
        for chunk in bytes.chunks(8) {
            let mut word = [0u8; 8];
            word[..chunk.len()].copy_from_slice(chunk);
            self.0 = (self.0.rotate_left(5) ^ u64::from_le_bytes(word))
                .wrapping_mul(0x51_7c_c1_b7_27_22_0a_95);
        }
    }
}

/// What a batched read learned of one changeset, for
/// [`Repo::remember_read`].
pub(crate) struct RememberedRead {
    pub(crate) id: ChangesetId,
    pub(crate) parents: Option<Arc<[ChangesetId]>>,
    pub(crate) generation: Option<u64>,
    pub(crate) root: Option<Hash>,
}

#[derive(Clone, Default)]
struct AncestryEntry {
    parents: Option<Arc<[ChangesetId]>>,
    generation: Option<u64>,
    /// Root tree: read or computed by [`Repo::root_tree`] and creates, or
    /// read ahead for path-history derivation (see
    /// `Repo::root_tree_prefetched`).
    root: Option<Hash>,
    /// `last_merge-v1` plus one, which fits an `Option` in eight bytes.
    last_merge: Option<std::num::NonZeroU64>,
}

impl AncestryEntry {
    /// What the entry owns on the heap: its list of parents.
    fn owned(&self) -> usize {
        self.parents.as_ref().map_or(0, |p| p.heap_bytes())
    }
}

/// Entries per map; two maps at most, so about 2 * this many changesets.
const ANCESTRY_CACHE_ENTRIES: usize = 1 << 18;

/// The byte limit of a map is this many bytes for each of
/// [`ANCESTRY_CACHE_ENTRIES`] (scaled): what an entry took (key, entry,
/// spare slots and a list of one parent) when the maps were bounded by
/// entries and both were full. The maps now count their tables' room and
/// the lists they own, so that limit bounds what they hold even when
/// entries moved to the newer map leave their room in the older
/// (`cache_cost_tests::the_ancestry_cache_counts_the_room_its_maps_keep`).
const ANCESTRY_ENTRY_BYTES: usize = 290;

impl AncestryCache {
    /// A cache of `limit` entries per map, filled with `n` changesets of
    /// one parent each, and what it reports, for `cache_cost_tests`.
    #[cfg(test)]
    pub(crate) fn filled_for_test(limit: usize, n: usize) -> (Self, CacheUsage) {
        let c = AncestryCache {
            inner: Mutex::default(),
            limit: limit * ANCESTRY_ENTRY_BYTES,
        };
        for i in 0..n {
            let mut id = [0u8; 32];
            id[..8].copy_from_slice(&(i as u64).to_le_bytes());
            let parent: Arc<[ChangesetId]> = Arc::new([ChangesetId(Hash(id))]);
            c.update(ChangesetId(Hash(id)), |e| {
                e.parents = Some(parent);
                e.generation = Some(i as u64);
                e.root = Some(Hash(id));
            });
        }
        let u = c.usage();
        (c, u)
    }

    /// An empty cache whose maps may each hold what `entries` entries were
    /// allowed, for `cache_cost_tests`.
    #[cfg(test)]
    pub(crate) fn of_entries_for_test(entries: usize) -> Self {
        AncestryCache {
            inner: Mutex::default(),
            limit: entries * ANCESTRY_ENTRY_BYTES,
        }
    }

    /// Changeset `i` with one parent, as [`AncestryCache::filled_for_test`]
    /// puts them, and a read of it (which moves it to the newer map).
    #[cfg(test)]
    pub(crate) fn put_for_test(&self, i: usize) {
        let mut id = [0u8; 32];
        id[..8].copy_from_slice(&(i as u64).to_le_bytes());
        let parent: Arc<[ChangesetId]> = Arc::new([ChangesetId(Hash(id))]);
        self.update(ChangesetId(Hash(id)), |e| {
            e.parents = Some(parent);
            e.generation = Some(i as u64);
        });
    }

    #[cfg(test)]
    pub(crate) fn read_for_test(&self, i: usize) -> Option<u64> {
        let mut id = [0u8; 32];
        id[..8].copy_from_slice(&(i as u64).to_le_bytes());
        self.get(&ChangesetId(Hash(id)), |e| e.generation)
    }

    #[cfg(test)]
    pub(crate) fn usage_for_test(&self) -> CacheUsage {
        self.usage()
    }

    fn scaled(s: CacheScale) -> Self {
        AncestryCache {
            inner: Mutex::default(),
            limit: s.of(ANCESTRY_CACHE_ENTRIES) * ANCESTRY_ENTRY_BYTES,
        }
    }

    fn usage(&self) -> CacheUsage {
        let m = self.inner.lock().unwrap();
        CacheUsage {
            cache: "ancestry",
            bytes: m.new.bytes() + m.old.bytes(),
            entries: m.new.map.len() + m.old.map.len(),
            limit_bytes: 2 * self.limit,
        }
    }

    /// `f` of the entry of `id` (an empty one if absent). Walks ask for one
    /// field of each changeset they visit, so the entry is not cloned.
    fn get<T>(&self, id: &ChangesetId, f: impl FnOnce(&AncestryEntry) -> T) -> T {
        let mut m = self.inner.lock().unwrap();
        if let Some(e) = m.new.map.get(id) {
            return f(e);
        }
        match m.old.remove(id) {
            Some(e) => {
                let out = f(&e);
                m.insert(*id, e, self.limit);
                out
            }
            None => f(&AncestryEntry::default()),
        }
    }

    /// [`AncestryCache::update`] of many entries under one lock.
    fn update_many<F: FnOnce(&mut AncestryEntry)>(
        &self,
        items: impl IntoIterator<Item = (ChangesetId, F)>,
    ) {
        let mut m = self.inner.lock().unwrap();
        for (id, f) in items {
            let mut e = m
                .new
                .remove(&id)
                .or_else(|| m.old.remove(&id))
                .unwrap_or_default();
            f(&mut e);
            m.insert(id, e, self.limit);
        }
    }

    fn update(&self, id: ChangesetId, f: impl FnOnce(&mut AncestryEntry)) {
        let mut m = self.inner.lock().unwrap();
        let mut e = m
            .new
            .remove(&id)
            .or_else(|| m.old.remove(&id))
            .unwrap_or_default();
        f(&mut e);
        m.insert(id, e, self.limit);
    }
}

impl AncestryMaps {
    /// Put `e` in the newer map, which becomes the older first if it would
    /// then hold more than `limit` bytes; the older one is dropped.
    fn insert(&mut self, id: ChangesetId, e: AncestryEntry, limit: usize) {
        if !self.new.map.is_empty() && self.new.bytes_with(e.owned()) > limit {
            self.old = std::mem::take(&mut self.new);
        }
        self.new.insert(id, e);
    }
}

/// Skiplists by changeset. A new changeset's list is built from the lists of
/// its first-parent ancestors 1, 2, 4, ... steps up, one after another, so
/// without this every commit would make about log2(history) sequential reads.
/// The cache holds lists this process computed, and rows read while creating
/// a changeset. Verification and repair never create changesets, and they
/// substitute recomputed rows for damaged ones as they go, so their caches
/// hold only computed lists and never a damaged row read before its
/// substitution. Bounded like [`AncestryCache`]; a list is 40 bytes per
/// entry.
pub(crate) struct SkiplistCache {
    inner: Mutex<SkiplistMaps>,
    /// Lists per map.
    limit: usize,
}

impl Default for SkiplistCache {
    fn default() -> Self {
        Self::scaled(CacheScale::default())
    }
}

#[derive(Default)]
struct SkiplistMaps {
    new: HashMap<ChangesetId, Arc<[SkipEntry]>>,
    old: HashMap<ChangesetId, Arc<[SkipEntry]>>,
}

/// Lists per map, so at most 2 * this many changesets: about 25 MiB at a
/// depth of 100,000 (17 entries a list).
const SKIPLIST_CACHE_ENTRIES: usize = 1 << 14;

/// About what one list takes at 17 entries of 40 bytes, with its map slot.
const SKIPLIST_ENTRY_BYTES: usize = 800;

impl SkiplistCache {
    /// [`AncestryCache::filled_for_test`] with lists of `len` entries.
    #[cfg(test)]
    pub(crate) fn filled_for_test(limit: usize, n: usize, len: usize) -> (Self, CacheUsage) {
        let c = SkiplistCache {
            inner: Mutex::default(),
            limit,
        };
        for i in 0..n {
            let mut id = [0u8; 32];
            id[..8].copy_from_slice(&(i as u64).to_le_bytes());
            let list: Arc<[SkipEntry]> = (0..len)
                .map(|g| SkipEntry {
                    id: ChangesetId(Hash(id)),
                    generation: g as u64,
                })
                .collect();
            c.insert(ChangesetId(Hash(id)), list);
        }
        let u = c.usage();
        (c, u)
    }

    fn scaled(s: CacheScale) -> Self {
        SkiplistCache {
            inner: Mutex::default(),
            limit: s.of(SKIPLIST_CACHE_ENTRIES),
        }
    }

    fn usage(&self) -> CacheUsage {
        let m = self.inner.lock().unwrap();
        let entries = m.new.len() + m.old.len();
        CacheUsage {
            cache: "new-skiplists",
            bytes: entries * SKIPLIST_ENTRY_BYTES,
            entries,
            limit_bytes: 2 * self.limit * SKIPLIST_ENTRY_BYTES,
        }
    }

    pub(crate) fn get(&self, id: &ChangesetId) -> Option<Arc<[SkipEntry]>> {
        let mut m = self.inner.lock().unwrap();
        if let Some(l) = m.new.get(id) {
            return Some(l.clone());
        }
        let l = m.old.remove(id)?;
        m.insert(*id, l.clone(), self.limit);
        Some(l)
    }

    pub(crate) fn insert(&self, id: ChangesetId, list: Arc<[SkipEntry]>) {
        self.inner.lock().unwrap().insert(id, list, self.limit);
    }
}

impl SkiplistMaps {
    fn insert(&mut self, id: ChangesetId, list: Arc<[SkipEntry]>, limit: usize) {
        if self.new.len() >= limit {
            self.old = std::mem::take(&mut self.new);
        }
        self.new.insert(id, list);
    }
}

/// Decoded path-history nodes (ADR 0045), patches with their entries named.
/// A split node is read one chunk at a time, a patch with its keyframe, and
/// derivation reads the same root and directory nodes for every changeset,
/// so without this each changeset would re-read and re-decode dozens of
/// parts. A pack is a function of its changeset and parts are checked
/// against their checksum before they are cached, so entries never go stale.
pub(crate) type HistoryRowCache = SizedCache<StoredHistoryNode, HISTORY_CACHE_BYTES>;

/// Decoded patches waiting for their keyframe (see `Repo::history_raw`).
pub(crate) type HistoryRawCache = SizedCache<RawNode, HISTORY_RAW_CACHE_BYTES>;

/// Bytes [`HistoryRawCache`] may hold.
const HISTORY_RAW_CACHE_BYTES: usize = 16 << 20;

/// Parts of packs as read (see `Repo::history_parts`).
pub(crate) type HistoryPartCache = SizedCache<Part, HISTORY_PART_CACHE_BYTES>;

/// Root nodes by changeset (see `Repo::history_roots`).
pub(crate) type HistoryRootCache = SizedCache<NodeRef, HISTORY_ROOT_CACHE_BYTES>;

/// Bytes [`HistoryPartCache`] may hold: parts uncompressed, each at most
/// 16 KB, so a few thousand.
const HISTORY_PART_CACHE_BYTES: usize = 32 << 20;

/// Bytes [`HistoryRootCache`] may hold, at 152 per root: about 27,000 roots.
const HISTORY_ROOT_CACHE_BYTES: usize = 4 << 20;

/// Nodes of staged packs by cache key, and the keys of each part's nodes by
/// the part's row key, to forget them once the part is stored.
#[derive(Default)]
pub(crate) struct StagedNodes {
    pub(crate) nodes: HashMap<Hash, Arc<StoredHistoryNode>>,
    pub(crate) by_row: HashMap<Hash, Vec<Hash>>,
}

/// Tree nodes by hash, viewed for lookups, for path-history derivation: each
/// changeset reads the directories its parent's derivation just read (the
/// parent's new tree is its old one), and a node read from a pack decodes a
/// delta chain first. Checked against their hash before they are cached.
pub(crate) type TreeCache = SizedCache<TreeView, TREE_CACHE_BYTES>;

/// Decoded tree nodes by hash, for [`Repo::read_tree`] and
/// [`Repo::read_trees`]: a land's merge, its tree build and diffs read the
/// same upper directories of the head over and over (ADR 0066). Only nodes
/// read from the store and checked against their hash are kept; a node's
/// hash names its content, so an entry is never stale.
pub(crate) type NodeCache = SizedCache<TreeNode, NODE_CACHE_BYTES>;

/// Directory filters (`tree-trigrams-v2` rows) as stored, by tree hash, and
/// the keyframes their patches are on (`tree-trigrams-keyframe-v2` rows, by
/// `keyframe_cache_key` of their tree). A search reads the filter of every
/// directory it opens, and the upper levels are the same for every query and
/// for every revision that did not change them, so without this each search
/// moves most of its index bytes from the store again. A keyframe never
/// changes, and a filter row another derivation rewrites stands for the same
/// filter (ADR 0094), so an entry is never stale for a correct row; one
/// damaged in the store and then repaired by another process stays cached
/// until this process restarts (OPERATIONS.md, "Repair").
pub(crate) type SearchTreeCache = SizedCache<Bytes, SEARCH_TREE_CACHE_BYTES>;

/// Bytes [`SearchTreeCache`] may hold: about 1,000 dense 64 KiB filters, or
/// many more sparse ones, which covers the directories one search over a
/// Linux-sized tree opens.
const SEARCH_TREE_CACHE_BYTES: usize = 64 << 20;

/// Skiplists read by queries, by changeset: filtered logs ride first-parent
/// chains down by them, and blame steps down them between a file's changes,
/// so every blame of a busy repository reads the same main-chain lists.
/// Kept apart from [`SkiplistCache`], whose lists creation trusts:
/// a row is cached here as read, so one damaged in the store and repaired by
/// another process stays cached until this process restarts, like
/// [`SearchTreeCache`]. A list is a function of its changeset, so a correct
/// row is never stale.
pub(crate) type SkipReadCache = SizedCache<Arc<[SkipEntry]>, SKIP_READ_CACHE_BYTES>;

/// Bytes [`SkipReadCache`] may hold: about 46,000 lists of 14 entries (728
/// bytes each), the main chain of a history that deep, or the hot stretch
/// of a deeper one.
const SKIP_READ_CACHE_BYTES: usize = 32 << 20;

/// Content-addressed values by hash, bounded like [`AncestryCache`] but by
/// bytes: each map holds up to half of the budget, `BUDGET` unless the
/// `Repo`'s cache budget scales it.
pub(crate) struct SizedCache<V, const BUDGET: usize> {
    inner: Mutex<SizedMaps<V>>,
    budget: usize,
}

impl<V: HeapSize, const BUDGET: usize> Default for SizedCache<V, BUDGET> {
    fn default() -> Self {
        Self::scaled(CacheScale::default())
    }
}

struct SizedMaps<V> {
    new: HashMap<Hash, (Arc<V>, usize), ByKey>,
    new_bytes: usize,
    old: HashMap<Hash, (Arc<V>, usize), ByKey>,
    old_bytes: usize,
}

/// Bytes the history row cache may hold. Like every [`SizedCache`], it
/// charges each entry what it holds on the heap ([`cache_cost::charge`]).
const HISTORY_CACHE_BYTES: usize = 96 << 20;

/// Bytes the tree cache may hold. Twice the 16 MiB of when entries were
/// charged about half what they hold: small nodes are most of a wide tree,
/// and at 16 MiB a full repack's walk took about 20% longer than before,
/// at 32 MiB about 35% less (with [`NODE_CACHE_BYTES`] and the lazy node
/// cache doubled too; docs/OPERATIONS.md, "Memory per process").
const TREE_CACHE_BYTES: usize = 32 << 20;

/// Bytes the decoded node cache may hold, doubled with [`TREE_CACHE_BYTES`].
const NODE_CACHE_BYTES: usize = 32 << 20;

impl<V: HeapSize, const BUDGET: usize> SizedCache<V, BUDGET> {
    pub(crate) fn scaled(s: CacheScale) -> Self {
        SizedCache {
            inner: Mutex::new(SizedMaps {
                new: HashMap::default(),
                new_bytes: 0,
                old: HashMap::default(),
                old_bytes: 0,
            }),
            budget: s.of(BUDGET),
        }
    }

    pub(crate) fn get(&self, hash: &Hash) -> Option<Arc<V>> {
        let mut m = self.inner.lock().unwrap();
        if let Some((n, _)) = m.new.get(hash) {
            return Some(n.clone());
        }
        let (n, size) = m.old.remove(hash)?;
        m.old_bytes = m.old_bytes.saturating_sub(size);
        m.insert(*hash, n.clone(), size, self.budget);
        Some(n)
    }

    /// Keep `value`, charged what it holds ([`cache_cost::charge`]).
    pub(crate) fn insert(&self, hash: Hash, value: Arc<V>) {
        let size = cache_cost::charge(&*value);
        self.inner
            .lock()
            .unwrap()
            .insert(hash, value, size, self.budget);
    }

    /// [`SizedCache::insert`], except that a value over half the budget is
    /// not kept, so the cache never holds more than its budget.
    pub(crate) fn insert_if_fits(&self, hash: Hash, value: Arc<V>) {
        let size = cache_cost::charge(&*value);
        if size > self.budget / 2 {
            return;
        }
        self.inner
            .lock()
            .unwrap()
            .insert(hash, value, size, self.budget);
    }

    /// Forget `hash`'s entry, if any.
    pub(crate) fn remove(&self, hash: &Hash) {
        let mut m = self.inner.lock().unwrap();
        if let Some((_, size)) = m.new.remove(hash) {
            m.new_bytes = m.new_bytes.saturating_sub(size);
        }
        if let Some((_, size)) = m.old.remove(hash) {
            m.old_bytes = m.old_bytes.saturating_sub(size);
        }
    }

    /// What the cache holds now, for the metrics.
    pub(crate) fn usage(&self, cache: &'static str) -> CacheUsage {
        let m = self.inner.lock().unwrap();
        CacheUsage {
            cache,
            bytes: m.new_bytes + m.old_bytes,
            entries: m.new.len() + m.old.len(),
            limit_bytes: self.budget,
        }
    }

    #[cfg(any(test, feature = "test-hooks"))]
    pub(crate) fn clear(&self) {
        let mut m = self.inner.lock().unwrap();
        m.new.clear();
        m.new_bytes = 0;
        m.old.clear();
        m.old_bytes = 0;
    }

    /// Bytes the entries hold, as counted when they were inserted.
    #[cfg(test)]
    pub(crate) fn held_bytes(&self) -> usize {
        let m = self.inner.lock().unwrap();
        m.new.values().chain(m.old.values()).map(|(_, s)| s).sum()
    }

    #[cfg(test)]
    pub(crate) fn budget(&self) -> usize {
        self.budget
    }

    /// Every entry, with the size it was counted at, marking none as used.
    pub(crate) fn entries(&self) -> Vec<(Hash, Arc<V>, usize)> {
        let m = self.inner.lock().unwrap();
        (m.new.iter().chain(m.old.iter()))
            .map(|(h, (v, s))| (*h, v.clone(), *s))
            .collect()
    }
}

impl<V> SizedMaps<V> {
    fn insert(&mut self, hash: Hash, value: Arc<V>, size: usize, budget: usize) {
        if self.new_bytes + size > budget / 2 {
            self.old = std::mem::take(&mut self.new);
            self.old_bytes = std::mem::take(&mut self.new_bytes);
        }
        // A key inserted again (two readers that missed it) may bring
        // another charge: a vector is charged by its capacity.
        let was = self.new.insert(hash, (value, size)).map_or(0, |(_, s)| s);
        self.new_bytes = self.new_bytes.saturating_sub(was) + size;
    }
}

/// One derive cache as it stands: see [`Repo::cache_usage`].
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct CacheUsage {
    /// The name in the `cache` label of the metrics.
    pub cache: &'static str,
    /// Bytes as the cache counts them: what its entries hold on the heap
    /// with their bookkeeping (`cache_cost`), or for a cache bounded by
    /// entries an estimate per entry.
    pub bytes: usize,
    pub entries: usize,
    pub limit_bytes: usize,
}

/// Bytes the byte-bounded derive caches of one [`Repo`] hold by default:
/// path-history nodes, parts, roots and patches, tree nodes, search's
/// directory filters, skiplists read by queries, the filtered-log caches,
/// and the blocks and data blobs of derived segments (ADR 0104). See
/// [`Repo::with_cache_budget`].
pub const DEFAULT_CACHE_BYTES: usize = HISTORY_CACHE_BYTES
    + HISTORY_RAW_CACHE_BYTES
    + HISTORY_PART_CACHE_BYTES
    + HISTORY_ROOT_CACHE_BYTES
    + TREE_CACHE_BYTES
    + NODE_CACHE_BYTES
    + crate::lazy_tree::LAZY_NODE_CACHE_BYTES
    + SEARCH_TREE_CACHE_BYTES
    + SKIP_READ_CACHE_BYTES
    + crate::derived::LOG_FILTER_CACHE_BYTES
    + crate::derived_segments::view::BLOCK_CACHE_BYTES
    + crate::derived_segments::view::DATA_CACHE_BYTES;

/// Every cache's default bound times `total / DEFAULT_CACHE_BYTES`, so the
/// default budget gives exactly the default bounds.
#[derive(Clone, Copy, Debug)]
pub(crate) struct CacheScale {
    total: usize,
}

impl Default for CacheScale {
    fn default() -> Self {
        CacheScale {
            total: DEFAULT_CACHE_BYTES,
        }
    }
}

impl CacheScale {
    pub(crate) fn new(total: usize) -> Self {
        CacheScale { total }
    }

    pub(crate) fn of(self, default: usize) -> usize {
        (default as u128 * self.total as u128 / DEFAULT_CACHE_BYTES as u128) as usize
    }
}

/// Jobs a derivation uses unless told otherwise: the cores the process may
/// use, up to [`MAX_DEFAULT_DERIVE_JOBS`].
pub fn default_derive_jobs() -> usize {
    std::thread::available_parallelism()
        .map_or(1, |n| n.get())
        .min(MAX_DEFAULT_DERIVE_JOBS)
}

/// Past this many, more jobs mostly wait on the metadata store's connection
/// pool (16 on Postgres) and lock each other out of the shared caches.
pub const MAX_DEFAULT_DERIVE_JOBS: usize = 8;

impl Repo {
    /// Whether this is a land batch's staged handle (`Staging::repo`),
    /// whose writes reach the store only at the batch's flush. Only such a
    /// handle has a node memo; `Staging::flush` makes the `squash-held-v1`
    /// appends that a direct store makes in `store_changeset`.
    pub(crate) fn is_staged(&self) -> bool {
        self.node_memo.is_some()
    }

    pub fn new(blobs: Arc<dyn BlobStore>, meta: Arc<dyn MetaStore>) -> Self {
        let coord = meta.coord_store();
        // A view of its own on the store under any view, so handles never
        // stack two and a new one starts cold.
        let rows = meta.view_base().unwrap_or(meta);
        let segments = Arc::new(crate::derived_segments::Segments::new(blobs.clone()));
        let meta: Arc<dyn MetaStore> = Arc::new(crate::derived_segments::view::SegmentedMeta::new(
            rows.clone(),
            segments.clone(),
        ));
        Repo {
            blobs,
            meta,
            rows,
            segments,
            land_queues: Arc::default(),
            land_queue_bound: None,
            land_policy: None,
            land_coordinator: None,
            land_fast_path: true,
            land_conflicts: Arc::default(),
            ancestry: Arc::default(),
            root_cache: true,
            history_rows: Arc::default(),
            history_raw: Arc::default(),
            history_staged: Arc::default(),
            history_parts: Arc::default(),
            history_roots: Arc::default(),
            trees: Arc::default(),
            nodes: Arc::default(),
            lazy: Arc::default(),
            lazy_create: crate::lazy_tree::sweep_forces_lazy_create(),
            cache_budget: DEFAULT_CACHE_BYTES,
            search_trees: Arc::default(),
            skiplists: Arc::default(),
            skip_reads: Arc::default(),
            log_filter: Arc::default(),
            derive_locks: Arc::default(),
            staged_values: Arc::default(),
            git_style: Arc::default(),
            derive_jobs: default_derive_jobs(),
            derive_calls: Arc::default(),
            index_policy: None,
            bounded: None,
            write_guard: None,
            fence_flag: Arc::default(),
            rescues_on_write: true,
            node_memo: None,
            skip_plan: None,
            skip_plans: Arc::new(tokio::sync::Semaphore::new(
                crate::derived::MAX_RUNNING_SKIP_PLANS,
            )),
            search_pool: None,
            search_flights: Arc::default(),
            retired_blob_rows: Arc::default(),
            filter_expiries: Arc::default(),
            cache_nodes: true,
            pass_caches: false,
            blame_flights: Arc::default(),
            blame_checkpoint_every: crate::blame::CHECKPOINT_EVERY,
            blame_replay: Default::default(),
            blame_limits: Default::default(),
            read_load: Arc::default(),
            blame_memory: None,
            blame_wait: None,
            blame_tracker: Arc::default(),
            coord,
            beats: Arc::default(),
            events: Arc::default(),
            review_hub: Arc::default(),
            notices: Arc::default(),
            notices_on: true,
            default_ref: Arc::from(crate::notices::DEFAULT_TARGET_REF),
            clean_merges: Arc::default(),
            session_stale_after: leep_core::coord::STALE_AFTER_SECS,
            review_overlaps: Arc::default(),
        }
    }

    /// Track at most `paths` blamed files for the blame warmer
    /// ([`crate::blame_warm::BlameWarmer`], ADR 0083); 0 tracks none.
    pub fn with_blame_tracking(mut self, paths: usize) -> Self {
        self.blame_tracker = Arc::new(crate::blame_warm::BlameTracker::new(
            paths,
            crate::blame_warm::TRACK_FOR,
        ));
        self
    }

    /// Compare versions of at most `bytes` and `lines` in a blame (ADR
    /// 0065): a blame of a larger file is refused, and a blame meeting one
    /// further down stops there.
    pub fn with_blame_limits(mut self, bytes: u64, lines: usize) -> Self {
        self.blame_limits = crate::blame::BlameLimits { bytes, lines };
        self
    }

    /// Let blame replays reserve at most `bytes` at once (ADR 0065); 0: no
    /// budget.
    pub fn with_blame_memory(mut self, bytes: u64) -> Self {
        self.blame_memory =
            (bytes > 0).then(|| Arc::new(crate::blame_flight::BlameMemory::new(bytes)));
        self
    }

    /// Run at most `slots` blames detached at once (ADR 0078); past them a
    /// blame runs in its request. The default is twice the cores, at
    /// least 4.
    pub fn with_detached_blames(mut self, slots: usize) -> Self {
        self.blame_flights = Arc::new(crate::blame_flight::BlameFlights::new(slots));
        self
    }

    /// Bound queries by `policy` (ADR 0058, modes `lease` and `off`).
    pub fn with_index_policy(mut self, policy: Arc<crate::indexing::IndexPolicy>) -> Self {
        self.index_policy = Some(policy);
        self
    }

    /// See [`Repo::with_index_policy`].
    pub fn index_policy(&self) -> Option<&Arc<crate::indexing::IndexPolicy>> {
        self.index_policy.as_ref()
    }

    /// A handle whose derivations stop writing once `guard` says so.
    pub(crate) fn with_write_guard(&self, guard: Arc<dyn WriteGuard>) -> Self {
        Repo {
            write_guard: Some(guard),
            ..self.clone()
        }
    }

    /// Whether a derivation through this handle may write.
    pub(crate) async fn write_allowed(&self) -> bool {
        match &self.write_guard {
            Some(g) => g.allowed().await,
            None => true,
        }
    }

    /// Consult `policy` before every `land`. Called again, it adds to the
    /// policies already set; all must pass.
    pub fn with_land_policy(mut self, policy: Arc<dyn LandPolicy>) -> Self {
        self.land_policy = Some(match self.land_policy.take() {
            None => policy,
            Some(prev) => Arc::new(PolicySet::new(vec![prev, policy])),
        });
        self
    }

    /// Coordinate lands with other servers through `coordinator`'s leases
    /// (ADR 0056), for callers of [`Repo::land_coordinated`].
    pub fn with_land_coordinator(
        mut self,
        coordinator: Arc<crate::land_coord::LandCoordinator>,
    ) -> Self {
        self.land_coordinator = Some(coordinator);
        self
    }

    /// Refuse a land with [`leep_core::Error::Refused`] when it would wait
    /// behind more than `batches` batches of its ref's queue, its own
    /// included (`None`: never), counting the lands waiting in batches of 64
    /// plus the one being replayed (ADR 0060, section 2). It bounds a land's
    /// wait in the queue, where a bound in lands would allow 64 times more
    /// wait at full batches than at single ones. Only new arrivals are
    /// refused; queued lands never are.
    pub fn with_land_queue_batches(mut self, batches: Option<usize>) -> Self {
        self.land_queue_bound = batches.map(|n| crate::land::LandQueueBound::Batches(n.max(1)));
        Self::register_admission_metrics();
        self
    }

    /// Refuse a land when it would wait longer than `limit` in its ref's
    /// queue (`None`: never): [`Repo::with_land_queue_batches`] with the
    /// count of batches that fit in `limit` at the ref's moving batch time,
    /// and at least [`crate::land::MIN_QUEUE_BATCHES`] (ADR 0068). Unlike a
    /// count, it admits more lands when batches are fast, and as many
    /// seconds of them whatever the batch size.
    pub fn with_land_queue_seconds(mut self, limit: Option<std::time::Duration>) -> Self {
        self.land_queue_bound = limit
            .filter(|l| !l.is_zero())
            .map(crate::land::LandQueueBound::Seconds);
        Self::register_admission_metrics();
        self
    }

    fn register_admission_metrics() {
        for route in ["direct", "forwarded"] {
            metrics::counter!("leep_land_admission_refused_total", "route" => route).increment(0);
        }
        metrics::gauge!("leep_land_queue_batches").increment(0.0);
    }

    /// Take at most `n` lands into one batch (at least 1; default
    /// [`crate::land::MAX_BATCH`]). Call it before the first land: queues
    /// keep the size they were made with.
    pub fn with_land_max_batch(self, n: usize) -> Self {
        self.land_queues
            .max_batch
            .store(n.max(1), std::sync::atomic::Ordering::Relaxed);
        self
    }

    /// Pipeline land batches (ADR 0072, on by default): the next batch
    /// replays onto the head a committing batch will leave while its commit
    /// runs, and commits after it, or is redone from the ref if that commit
    /// fails. Off runs one batch at a time, as before; the answers are the
    /// same either way.
    pub fn with_land_pipeline(self, on: bool) -> Self {
        self.land_queues
            .no_pipeline
            .store(!on, std::sync::atomic::Ordering::Relaxed);
        for outcome in ["kept", "discarded", "fenced"] {
            metrics::counter!("leep_land_pipeline_total", "outcome" => outcome).increment(0);
        }
        self
    }

    /// See [`Repo::with_land_pipeline`].
    pub fn land_pipeline(&self) -> bool {
        self.land_queues.pipeline()
    }

    /// Stop taking lands into a batch once its first attempt has replayed
    /// for `limit` ([`crate::land::MAX_BATCH_REPLAY`] by default; `None`:
    /// only the batch size bounds it). The lands left go back to the front
    /// of the queue for the next batch (ADR 0072).
    pub fn with_land_batch_replay_limit(self, limit: Option<std::time::Duration>) -> Self {
        let us = match limit {
            None => u64::MAX,
            Some(d) => (d.as_micros() as u64).clamp(1, u64::MAX - 1),
        };
        self.land_queues
            .replay_limit_us
            .store(us, std::sync::atomic::Ordering::Relaxed);
        metrics::counter!("leep_land_batch_closed_early_total").increment(0);
        metrics::counter!("leep_text_merges_refused_total").increment(0);
        self
    }

    /// See [`Repo::with_land_batch_replay_limit`].
    pub fn land_batch_replay_limit(&self) -> Option<std::time::Duration> {
        self.land_queues.replay_limit()
    }

    /// See [`Repo::with_land_max_batch`].
    pub fn land_max_batch(&self) -> usize {
        match self
            .land_queues
            .max_batch
            .load(std::sync::atomic::Ordering::Relaxed)
        {
            0 => crate::land::MAX_BATCH,
            n => n,
        }
    }

    /// See [`Repo::with_land_queue_seconds`].
    pub fn land_queue_bound(&self) -> Option<crate::land::LandQueueBound> {
        self.land_queue_bound
    }

    /// Leave the tree nodes of client changesets out at create, deriving
    /// them when read (ADR 0069). Off stores them, as before; either way a
    /// tree created without its nodes reads the same.
    pub fn with_lazy_create_trees(mut self, on: bool) -> Self {
        self.lazy_create = on || crate::lazy_tree::sweep_forces_lazy_create();
        self
    }

    /// Whether a land none of whose paths the ref touched since its base is
    /// copied onto the head without a three-way merge (ADR 0066), on by
    /// default. Off replays every land in full; the answers are the same,
    /// which is what turning it off is for (comparing, benchmarking).
    pub fn with_land_fast_path(mut self, on: bool) -> Self {
        self.land_fast_path = on;
        for path in ["fast", "slow"] {
            metrics::counter!("leep_land_replays_total", "path" => path).increment(0);
        }
        self
    }

    /// How a land replayed the slow way treats a path the ref also changed
    /// since its base, per ref (ADR 0066): a three-way merge by default, or
    /// a conflict on refs that are strict.
    pub fn with_land_conflicts(mut self, conflicts: crate::LandConflicts) -> Self {
        self.land_conflicts = Arc::new(conflicts);
        self
    }

    /// See [`Repo::with_land_conflicts`].
    pub fn land_conflicts(&self) -> &crate::LandConflicts {
        &self.land_conflicts
    }

    /// See [`Repo::with_land_fast_path`].
    pub fn land_fast_path(&self) -> bool {
        self.land_fast_path
    }

    /// See [`Repo::with_land_queue_batches`]: the count, when the bound is
    /// one.
    pub fn land_queue_batches(&self) -> Option<usize> {
        match self.land_queue_bound {
            Some(crate::land::LandQueueBound::Batches(n)) => Some(n),
            _ => None,
        }
    }

    /// See [`Repo::with_land_coordinator`].
    pub fn land_coordinator(&self) -> Option<&Arc<crate::land_coord::LandCoordinator>> {
        self.land_coordinator.as_ref()
    }

    /// Derive missing ranges `jobs` changesets at a time (at least one).
    /// Rows are the same for any number; more jobs use more cores and more
    /// concurrent store requests.
    pub fn with_derive_jobs(mut self, jobs: usize) -> Self {
        self.derive_jobs = jobs.max(1);
        self
    }

    /// Let at most `permits` directory opens of all searches read the
    /// metadata store at once (`None`: no bound). Each holds up to two
    /// connections, so searches together hold at most `2 * permits` of the
    /// pool and lands and ref reads keep the rest. Call it before cloning:
    /// clones share the permits.
    pub fn with_search_pool_permits(mut self, permits: Option<usize>) -> Self {
        self.search_pool = permits.map(|n| Arc::new(tokio::sync::Semaphore::new(n.max(1))));
        self
    }

    /// Bound this handle's derive caches by about `bytes` in total instead
    /// of [`DEFAULT_CACHE_BYTES`]: each byte-bounded cache gets its default
    /// share, and the ancestry and skiplist caches, bounded by entries
    /// (about 180 MB together at their defaults), scale by the
    /// same factor.
    /// Call it before cloning: it replaces the caches, which clones share.
    pub fn with_cache_budget(mut self, bytes: usize) -> Self {
        let s = CacheScale { total: bytes };
        self.cache_budget = bytes;
        self.ancestry = Arc::new(AncestryCache::scaled(s));
        self.history_rows = Arc::new(SizedCache::scaled(s));
        self.history_raw = Arc::new(SizedCache::scaled(s));
        self.history_parts = Arc::new(SizedCache::scaled(s));
        self.history_roots = Arc::new(SizedCache::scaled(s));
        self.trees = Arc::new(SizedCache::scaled(s));
        self.nodes = Arc::new(SizedCache::scaled(s));
        self.lazy = Arc::new(crate::lazy_tree::LazyTrees::scaled(s));
        self.search_trees = Arc::new(SizedCache::scaled(s));
        self.skiplists = Arc::new(SkiplistCache::scaled(s));
        self.skip_reads = Arc::new(SizedCache::scaled(s));
        self.log_filter = Arc::new(crate::derived::LogFilterCaches::scaled(s));
        self.segments.scale(s);
        self
    }

    /// The budget its derive caches have: see [`Repo::with_cache_budget`].
    pub fn cache_budget(&self) -> usize {
        self.cache_budget
    }

    /// What each derive cache holds and may hold, so a process that grows
    /// while these fill can be told from one that leaks. The limits of the
    /// byte-bounded ones add up to the cache budget; `ancestry` and
    /// `new-skiplists` are bounded by entries and come on top.
    pub fn cache_usage(&self) -> Vec<CacheUsage> {
        let mut all = vec![
            self.history_rows.usage("history-nodes"),
            self.history_raw.usage("history-patches"),
            self.history_parts.usage("history-parts"),
            self.history_roots.usage("history-roots"),
            self.trees.usage("tree-views"),
            self.nodes.usage("tree-nodes"),
            self.lazy.nodes.usage("unstored-tree-nodes"),
            self.search_trees.usage("search-filters"),
            self.skip_reads.usage("skiplists"),
            self.ancestry.usage(),
            self.skiplists.usage(),
            self.lazy.origins_usage(),
        ];
        all.extend(self.log_filter.usage());
        all.extend(self.segments.cache_usage());
        all
    }

    /// A handle on the same stores whose `log-filter-v1` merge walks never
    /// give up (ADR 0051), with caches of its own; for `verify`.
    pub(crate) fn with_unbounded_side_walks(&self) -> Self {
        let caches = crate::derived::LogFilterCaches::default();
        caches.set_side_budget(usize::MAX);
        Repo {
            log_filter: Arc::new(caches),
            ..self.clone()
        }
    }

    /// Values `derived::derive` computed through this handle and its clones.
    pub(crate) fn derived_count(&self) -> u64 {
        self.derive_calls.load(std::sync::atomic::Ordering::Relaxed) as u64
    }

    /// See [`Repo::with_derive_jobs`].
    pub fn derive_jobs(&self) -> usize {
        self.derive_jobs
    }

    /// The land policy in force, if any.
    pub fn land_policy(&self) -> Option<&Arc<dyn LandPolicy>> {
        self.land_policy.as_ref()
    }

    /// A handle on the same stores with `policy` instead of whatever was set.
    /// A server that reloads its policy gives each request a handle with the
    /// snapshot the request started under, so one `land` or ref move never
    /// sees two policies. Land locks stay shared with `self`.
    pub fn with_land_policy_replaced(&self, policy: Option<Arc<dyn LandPolicy>>) -> Self {
        Repo {
            land_policy: policy,
            ..self.clone()
        }
    }

    /// A handle on other stores sharing this one's caches, queues and policy:
    /// the staged stores of a land batch (ADR 0043). The caches hold only
    /// facts fixed by content, true whether or not the staged writes are
    /// ever stored.
    pub(crate) fn with_stores(&self, blobs: Arc<dyn BlobStore>, meta: Arc<dyn MetaStore>) -> Self {
        Repo {
            blobs,
            meta,
            ..self.clone()
        }
    }

    /// A handle on the same stores and caches whose writes are held in
    /// memory and read back (`dry_run`): what an operator's report runs
    /// on, so a row or node it derives on the way stores nothing. The row
    /// store under the view ([`Repo::row_meta`]) holds its writes with the
    /// view's, so neither path reaches a store.
    pub(crate) fn dry_run(&self) -> Self {
        use crate::dry_run::{DryRunBlobs, DryRunMeta};
        let meta = Arc::new(DryRunMeta::new(Arc::clone(&self.meta)));
        let rows = Arc::new(DryRunMeta::sharing(Arc::clone(&self.rows), &meta));
        Repo {
            blobs: Arc::new(DryRunBlobs::new(Arc::clone(&self.blobs))),
            meta,
            rows,
            ..self.clone()
        }
    }

    pub fn blobs(&self) -> &Arc<dyn BlobStore> {
        &self.blobs
    }

    pub fn meta(&self) -> &Arc<dyn MetaStore> {
        &self.meta
    }

    /// The metadata store without the derived segment view (ADR 0104):
    /// rows only. For the compactor, blob GC and checks of the rows
    /// themselves; everything else reads [`Repo::meta`].
    pub fn row_meta(&self) -> &Arc<dyn MetaStore> {
        &self.rows
    }

    /// This handle using the segment indexes `other` holds in memory, not a
    /// second copy of them: for a handle of the same process on the same
    /// stores with caches of its own, as the background repack's is. It
    /// still reads segments through its own blob store.
    pub fn with_segment_indexes_of(mut self, other: &Repo) -> Self {
        self.segments = Arc::new(other.segments.sharing_indexes(self.blobs.clone()));
        self.segments.scale(CacheScale::new(self.cache_budget));
        self.meta = Arc::new(crate::derived_segments::view::SegmentedMeta::new(
            self.rows.clone(),
            self.segments.clone(),
        ));
        self
    }

    /// This handle with empty caches of its own, of the same budget; the
    /// segment indexes stay shared. For work that comes and goes, as a
    /// background repack does: what it cached goes with the handle.
    pub fn with_fresh_caches(&self) -> Self {
        let segments = Arc::new(self.segments.sharing_indexes(self.blobs.clone()));
        let mut fresh = self.clone();
        fresh.meta = Arc::new(crate::derived_segments::view::SegmentedMeta::new(
            self.rows.clone(),
            segments.clone(),
        ));
        fresh.segments = segments;
        fresh.with_cache_budget(self.cache_budget)
    }

    /// The derived segments this handle reads.
    pub fn segments(&self) -> &Arc<crate::derived_segments::Segments> {
        &self.segments
    }

    /// Validate and store a changeset, deriving its tree and generation.
    /// Idempotent. A blob that garbage collection has condemned counts as
    /// missing, so the client uploads it again (ADR 0012).
    pub async fn create_changeset(&self, cs: Changeset) -> Result<ChangesetId> {
        self.store_changeset(cs, true, Vec::new(), Vec::new()).await
    }

    /// [`Repo::create_changeset`], also writing `rows` together with the
    /// changeset (in the same atomic write on stores that have one, after it
    /// otherwise), only if the changeset is valid. For rows that must never
    /// exist without it, such as the git bridge's commit mapping.
    pub async fn create_changeset_with_rows(
        &self,
        cs: Changeset,
        rows: Vec<DerivedRow>,
    ) -> Result<ChangesetId> {
        self.store_changeset(cs, true, rows, Vec::new()).await
    }

    /// Like [`Repo::create_changeset`] for changesets the server builds from
    /// stored changesets (merge, rebase): their blobs are referenced by a
    /// stored changeset, so GC keeps them, or were just written through
    /// [`Repo::put_blob`], so a condemnation is already answered.
    pub(crate) async fn store_server_changeset(&self, cs: Changeset) -> Result<ChangesetId> {
        self.store_changeset(cs, false, Vec::new(), Vec::new())
            .await
    }

    /// Validate `cs`, build its tree, and store it with its root tree,
    /// generation and skiplist rows and `extra` in one write (ADR 0031). What
    /// it reads first (parents, their rows, blob condemnations) is read in two
    /// batched round trips, one connection at a time; anything those miss is
    /// derived as before.
    /// Condemned parents are rescued before they are read (ADR 0059).
    /// `if_new` rows are written only by the call that inserts the changeset
    /// (ADR 0086), atomically with it on stores that can tell.
    pub(crate) async fn store_changeset(
        &self,
        cs: Changeset,
        client_blobs: bool,
        extra: Vec<DerivedRow>,
        if_new: Vec<DerivedRow>,
    ) -> Result<ChangesetId> {
        let (cs, id) = changeset_id(cs).await?;
        self.store_changeset_as(cs, id, client_blobs, extra, if_new)
            .await
    }

    /// [`Repo::store_changeset`] of `cs` whose id the caller has from
    /// [`changeset_id`], so a large changeset is hashed once.
    pub(crate) async fn store_changeset_as(
        &self,
        cs: Changeset,
        id: ChangesetId,
        client_blobs: bool,
        extra: Vec<DerivedRow>,
        if_new: Vec<DerivedRow>,
    ) -> Result<ChangesetId> {
        // Checked in debug builds where it is cheap.
        debug_assert!(
            cs.changes.len() >= ID_BLOCKING_FROM || cs.id() == id,
            "store_changeset_as with another changeset's id"
        );
        if client_blobs {
            check_path_bounds(cs.changes.keys())?;
        }
        // The changeset itself too: a client may post it again (the same
        // body, so the same id) while a sweep has it condemned. Answering
        // 200 promises it is stored, so it must outlive the collect.
        let mut named = cs.parents.clone();
        named.push(id);
        self.rescue_changesets(&named, crate::changeset_gc::RescueBy::Create)
            .await?;
        let mut seen = HashSet::new();
        let contents: Vec<(&RepoPath, Hash, u64)> = cs
            .changes
            .iter()
            .filter_map(|(path, change)| match change {
                FileChange::Modify { content, size, .. } if seen.insert(*content) => {
                    Some((path, *content, *size))
                }
                _ => None,
            })
            .collect();
        let mut pre = self.read_create_inputs(&cs, &contents, client_blobs).await;
        for (i, p) in cs.parents.iter().enumerate() {
            let stored = match &pre.parents_stored {
                Some(s) => s[i],
                None => self.meta.get_changeset(p).await?.is_some(),
            };
            if !stored {
                return Err(Error::Invalid(format!("unknown parent {p}")));
            }
        }
        // Before the contents are checked and the tree is built: a create
        // on a parent whose generation row breaks its rule cannot succeed.
        if let Some(e) = pre.generation_refused.take() {
            return Err(e);
        }
        if !client_blobs {
            // A server-built changeset (a merge, a rebased copy) names
            // contents of stored changesets, whose sizes their creates
            // checked against the blobs, and merge results the server
            // wrote with their sizes. Only their existence is checked, in
            // durable storage and in one batch: a land batch answers it from
            // what its prefetch found (ADR 0068) instead of reading every
            // content of every copy.
            let hashes: Vec<Hash> = contents.iter().map(|(_, h, _)| *h).collect();
            let present = self.blobs.contains_many(&hashes).await?;
            if present.len() != hashes.len() {
                return Err(Error::Storage(format!(
                    "contains_many answered {} of {} hashes",
                    present.len(),
                    hashes.len()
                )));
            }
            // The batch answer may come from a pack view a stamp vouched for
            // (ADR 0070); a content reported missing is looked up exactly
            // before the changeset is refused.
            for ((path, content, _), _) in contents.iter().zip(&present).filter(|(_, p)| !**p) {
                if self.blobs.get_exact(content).await?.is_none() {
                    return Err(Error::Invalid(format!("missing blob {content} for {path}")));
                }
            }
        }
        let client_contents = if client_blobs { &contents[..] } else { &[] };
        for (i, (path, content, size)) in client_contents.iter().enumerate() {
            let maybe_condemned = match &pre.condemned {
                Some(c) => c[i].is_some(),
                None => true,
            };
            if maybe_condemned {
                self.check_reusable(content, path.as_str()).await?;
            }
            // `get` may be served from a cache tier; existence must come from
            // durable storage, which GC can change from another process.
            // `get_exact` checks that without a second read where the
            // backend's read already was of the durable copy, and does not
            // refuse a content on a stale view of the packs (ADR 0070).
            match self.blobs.get_exact(content).await? {
                None => return Err(Error::Invalid(format!("missing blob {content} for {path}"))),
                Some(b) if b.len() as u64 != *size => {
                    return Err(Error::Invalid(format!(
                        "size mismatch for {path}: declared {size}, blob is {}",
                        b.len()
                    )))
                }
                Some(_) => {}
            }
        }
        let base = match (cs.parents.first(), pre.base_tree) {
            (Some(p), Some(t)) => {
                self.note_root(*p, t);
                t
            }
            (Some(p), None) => self.root_tree(*p).await?,
            (None, _) => TreeNode::empty_hash(),
        };
        // A client's changeset leaves its tree out unless that would make
        // too long a run of unstored trees (ADR 0069).
        let mut lazy_depth = match (client_blobs && self.lazy_create, cs.parents.first()) {
            (false, _) => None,
            (true, None) => Some(1),
            (true, Some(p)) => {
                Some(self.lazy_depth(*p, base).await? + 1).filter(|d| *d <= MAX_LAZY_DEPTH)
            }
        };
        // The changeset makes its blobs reachable, so they must survive a
        // power loss before it is stored (ADR 0044): `apply_changes` flushes
        // the tree nodes it writes and every content the changeset names,
        // which may have been uploaded to another process or before a
        // restart, after the checks above found them. A lazy create
        // flushes the contents alone.
        let mut lazily = false;
        // Under the parent, whose tree this one is built on, which may be
        // unstored (ADR 0069).
        let scope: Vec<ChangesetId> = cs.parents.first().copied().into_iter().collect();
        let tree = Repo::under(
            &scope,
            Box::pin(async {
                Ok::<_, Error>(match lazy_depth {
                    None if client_blobs => {
                        crate::tree_ops::apply_changes_noting(self, base, &cs.changes).await?
                    }
                    None => apply_changes(self, base, &cs.changes).await?,
                    Some(_) => {
                        let built = build_tree(self, Reads::Repo, base, &cs.changes).await?;
                        // Not exact (ADR 0070): nearly every lazy create
                        // misses here. A loose root is read directly; one in
                        // a pack another process published a moment ago has
                        // its whole tree below it (packs are written whole,
                        // roots after their nodes), and taking it for
                        // unstored only makes this tree lazy over stored
                        // nodes, which readers derive alike.
                        if self
                            .read_tree_stored_with(built.root, false)
                            .await?
                            .is_some()
                        {
                            // A root that is stored must have its whole
                            // tree below it, and this one may be left from
                            // an interrupted write: store the tree after all.
                            lazy_depth = None;
                            if client_blobs {
                                crate::tree_ops::note_noop_modifies(base, &built);
                            }
                            apply_changes(self, base, &cs.changes).await?
                        } else {
                            if client_blobs {
                                crate::tree_ops::note_noop_modifies(base, &built);
                            }
                            let named = named_contents(&cs.changes);
                            if !named.is_empty() {
                                self.blobs.flush_blobs(&named).await?;
                            }
                            lazily = true;
                            crate::lazy_tree::sweep_shadow(
                                built.nodes.iter().map(|(h, _, n)| (h, n)),
                            );
                            built.root
                        }
                    }
                })
            }),
        )
        .await?;

        let started = std::time::Instant::now();
        let mut parent_generations = Vec::with_capacity(cs.parents.len());
        for (p, g) in cs.parents.iter().zip(&pre.parent_generations) {
            parent_generations.push(match g {
                Some(g) => *g,
                None => self.generation(*p).await?,
            });
        }
        let generation = parent_generations.iter().max().map_or(1, |g| g + 1);
        derived::record_derivation(Generation::NAME, started);
        let last_merge = Self::write_path_last_merge(&cs, generation, &parent_generations, &pre);
        let started = std::time::Instant::now();
        let skiplist: Arc<[SkipEntry]> = match cs.parents.first() {
            Some(&p) => {
                let parent = SkipEntry {
                    id: p,
                    generation: parent_generations[0],
                };
                if let Some(l) = &pre.parent_skiplist {
                    self.skiplists.insert(p, l.clone());
                }
                // A land batch's copy finds the rows its list is built from
                // in what the batch read ahead (ADR 0079). Waiting holds no
                // connection.
                if let Some(plan) = &self.skip_plan {
                    let waited = std::time::Instant::now();
                    plan.clone().await;
                    metrics::histogram!("leep_land_skip_plan_wait_seconds")
                        .record(waited.elapsed().as_secs_f64());
                }
                Skiplist::compute(self, parent, pre.parent_skiplist, true).await?
            }
            None => Arc::from([]),
        };
        derived::record_derivation(Skiplist::NAME, started);
        let mut rows = vec![
            DerivedRow::new(
                RootTree::NAME_STR,
                id.0,
                Bytes::copy_from_slice(tree.as_bytes()),
            ),
            DerivedRow::new(
                Generation::NAME,
                id.0,
                Bytes::copy_from_slice(&generation.to_be_bytes()),
            ),
            DerivedRow::new(Skiplist::NAME, id.0, Skiplist::encode(&skiplist)),
        ];
        match last_merge {
            Some(v) => rows.push(DerivedRow::new(
                LastMerge::NAME,
                id.0,
                Bytes::copy_from_slice(&v.to_be_bytes()),
            )),
            None if !crate::land_check::checking() => {
                metrics::counter!("leep_create_last_merge_skipped_total").increment(1)
            }
            None => {}
        }
        rows.extend(extra);
        if if_new.is_empty() {
            self.meta.put_changeset_with_derived(&cs, &rows).await?;
        } else {
            // A land batch's staged handle appends at its flush, against
            // the store; staged, the swap could not be atomic.
            if !self.is_staged() {
                let squashes = if_new.iter().map(|r| (id, r.clone())).collect();
                self.append_squash_held(squashes).await?;
            }
            self.meta
                .put_changeset_with_derived_if_new(&cs, &rows, &if_new)
                .await?;
        }
        if let (Some(depth), true) = (lazy_depth, lazily) {
            // Only the depth: keeping the nodes too churned the derived-node
            // cache with every create's, evicting the trees readers derive.
            self.lazy.remember_depth(id, depth);
            self.note_root(id, tree);
            if !crate::land_check::checking() {
                metrics::counter!("leep_create_lazy_trees_total").increment(1);
            }
        }
        self.skiplists.insert(id, skiplist);
        let parents: Arc<[ChangesetId]> = cs.parents.into();
        self.ancestry.update(id, |e| {
            e.parents = Some(parents);
            e.generation = Some(generation);
        });
        if let Some(v) = last_merge {
            self.remember_last_merge(id, v);
        }
        self.remember_root(id, tree);
        Ok(id)
    }

    /// The `last_merge-v1` value of a new changeset (ADR 0058 section 1),
    /// written with it so ancestry queries never derive it: the generation
    /// of the nearest merge on its first-parent chain. From what the batched
    /// read found, and never by deriving: the first parent's row, or the
    /// first parent itself being a merge or a root, or the first parent's
    /// first parent's row. `None` stores the changeset without the row,
    /// which stays derived lazily until `upgrade-index` or the history
    /// index holder fills it.
    fn write_path_last_merge(
        cs: &Changeset,
        generation: u64,
        parent_generations: &[u64],
        pre: &CreateInputs,
    ) -> Option<u64> {
        match cs.parents.len() {
            0 => return Some(0),
            1 => {}
            _ => return Some(generation),
        }
        if let Some(v) = pre.last_merges[0] {
            return Some(v);
        }
        match pre.first_parent.as_ref()?.len() {
            0 => Some(0),
            1 => pre.last_merges[1],
            _ => Some(parent_generations[0]),
        }
    }

    /// The stored state `store_changeset` starts from, read in two round
    /// trips (the changesets, then every derived kind in one
    /// [`MetaStore::get_derived_kinds`]): whether each parent exists, the
    /// parents' generations (from the ancestry cache where known), the first
    /// parent's root tree and skiplist, and the condemnation rows of the
    /// contents (client changesets only; read before the blobs are checked,
    /// as `check_reusable` requires).
    ///
    /// Like the log's read-ahead (ADR 0030), whatever this does not supply (a
    /// failed batch, an absent or undecodable row) the caller reads or derives
    /// singly, at the point it did before, so errors stay where they were.
    async fn read_create_inputs(
        &self,
        cs: &Changeset,
        contents: &[(&RepoPath, Hash, u64)],
        client_blobs: bool,
    ) -> CreateInputs {
        let meta = &self.meta;
        let first = cs.parents.first().copied();
        let cached: Vec<Option<u64>> = cs
            .parents
            .iter()
            .map(|p| self.cached_generation(*p))
            .collect();
        let uncached: Vec<Hash> = cs
            .parents
            .iter()
            .zip(&cached)
            .filter(|(_, g)| g.is_none())
            .map(|(p, _)| p.0)
            .collect();
        let cached_list = first.and_then(|p| self.skiplists.get(&p));
        // The first parent's and, from its cached list, its own first
        // parent's last merges; the list read below can name the latter
        // too late, so without a cached list only the parent's is read.
        let grandparent = cached_list.as_ref().and_then(|l| l.first()).map(|e| e.id);
        let merge_keys: Vec<Hash> = first.into_iter().chain(grandparent).map(|p| p.0).collect();
        let content_keys: Vec<Hash> = contents.iter().map(|(_, h, _)| *h).collect();
        // Two round trips, one after the other, so a create holds at most one
        // pooled connection at a time: with one connection per read, a burst
        // of creates took the whole pool and queued the land leader behind
        // it (ADR 0067).
        let stored = if cs.parents.is_empty() {
            Ok(Vec::new())
        } else {
            meta.get_changesets(&cs.parents).await
        };
        // Only what is used below is kept: a parent names every file it
        // changed, and each create of a burst on it held them all until its
        // own write was done.
        let stored: Result<Vec<Option<Vec<ChangesetId>>>> = stored.map(|found| {
            let parents_of = |c: Option<Changeset>| c.map(|c| c.parents);
            found.into_iter().map(parents_of).collect()
        });
        let none: &[Hash] = &[];
        let first_key: Vec<Hash> = first.map(|p| p.0).into_iter().collect();
        // The parents of each parent whose generation row is read, in the
        // same round trip, to check that row against them: a wrong one
        // would go into this changeset's generation and every one after.
        let grand: Vec<ChangesetId> = match &stored {
            Ok(s) => {
                let mut seen = HashSet::new();
                cached
                    .iter()
                    .zip(s)
                    .filter(|(g, _)| g.is_none())
                    .filter_map(|(_, c)| c.as_ref())
                    .flat_map(|parents| parents.iter().copied())
                    .filter(|g| self.cached_generation(*g).is_none() && seen.insert(*g))
                    .collect()
            }
            Err(_) => Vec::new(),
        };
        let gen_keys: Vec<Hash> = uncached
            .iter()
            .copied()
            .chain(grand.iter().map(|g| g.0))
            .collect();
        let reads: [(&str, &[Hash]); 5] = [
            (
                crate::gc::BLOB_CONDEMNED,
                if client_blobs { &content_keys } else { none },
            ),
            (Generation::NAME, &gen_keys),
            (RootTree::NAME_STR, &first_key),
            (
                Skiplist::NAME,
                if cached_list.is_none() {
                    &first_key
                } else {
                    none
                },
            ),
            (
                LastMerge::NAME,
                if cs.parents.len() == 1 {
                    &merge_keys
                } else {
                    none
                },
            ),
        ];
        // A failed read leaves every kind to the caller, as a failed batch
        // did before.
        let [condemned, gens, tree, list, merges] = match meta
            .get_derived_kinds(&reads)
            .await
            .ok()
            .and_then(|r| <[_; 5]>::try_from(r).ok())
        {
            Some([c, g, t, l, m]) => [Some(c), Some(g), Some(t), Some(l), Some(m)],
            None => [None, None, None, None, None],
        };
        let condemned = match client_blobs {
            true => condemned,
            false => Some(vec![None; content_keys.len()]),
        };
        let tree = tree.and_then(|t| t.into_iter().next().flatten());
        let list = list.and_then(|l| l.into_iter().next().flatten());
        let mut merges = merges
            .filter(|m| m.len() == merge_keys.len())
            .unwrap_or_default()
            .into_iter()
            .map(|v| v.and_then(|v| derived::decode_u64(&v).ok()));
        let last_merges = [merges.next().flatten(), merges.next().flatten()];
        let mut gens = gens
            .filter(|g| g.len() == gen_keys.len())
            .unwrap_or_default()
            .into_iter()
            .map(|v| v.and_then(|v| derived::decode_u64(&v).ok()));
        let read: Vec<bool> = cached.iter().map(Option::is_none).collect();
        let parent_generations: Vec<Option<u64>> = cached
            .into_iter()
            .map(|g| g.or_else(|| gens.next().flatten()))
            .collect();
        let grand_gens: HashMap<ChangesetId, u64> = grand
            .iter()
            .zip(gens)
            .filter_map(|(g, v)| Some((*g, v?)))
            .collect();
        let stored = stored.ok();
        let mut generation_refused = None;
        if let Some(s) = &stored {
            for (((p, g), was_read), c) in
                cs.parents.iter().zip(&parent_generations).zip(&read).zip(s)
            {
                let (Some(g), true, Some(parents)) = (g, was_read, c) else {
                    continue;
                };
                let gps: Vec<Option<u64>> = parents
                    .iter()
                    .map(|q| {
                        self.cached_generation(*q)
                            .or_else(|| grand_gens.get(q).copied())
                    })
                    .collect();
                if let Err(e) = derived::generation::check_parent(*p, *g, &gps) {
                    generation_refused = Some(e);
                    break;
                }
            }
        }
        let first_parent = stored.as_ref().and_then(|s| s.first().cloned().flatten());
        CreateInputs {
            first_parent,
            last_merges,
            parents_stored: stored.map(|s| s.iter().map(Option::is_some).collect()),
            condemned,
            parent_generations,
            base_tree: tree.and_then(|v| derived::decode_hash(&v).ok()),
            parent_skiplist: cached_list.or_else(|| {
                let p = first?;
                list.and_then(|v| Skiplist::decode_of(p, &v).ok())
                    .map(Arc::from)
            }),
            generation_refused,
        }
    }

    /// Fetch a changeset; `NotFound` if absent.
    pub async fn get_changeset(&self, id: ChangesetId) -> Result<Changeset> {
        crate::read_stats::round(1, self.meta.get_changeset(&id))
            .await?
            .ok_or_else(|| Error::NotFound(format!("changeset {id}")))
    }

    /// What `GET /v1/changesets/{id}` answers, with who created it
    /// (ADR 0086).
    pub async fn info(&self, id: ChangesetId) -> Result<ChangesetInfo> {
        Ok(ChangesetInfo {
            id,
            changeset: self.get_changeset(id).await?,
            generation: self.generation(id).await?,
            root_tree: self.root_tree(id).await?,
            path_at: None,
            renamed: None,
            created_by: self.created_by(id).await?,
        })
    }

    /// Hash of the changeset's root tree node. A root is a function of its
    /// changeset, so once read it is kept in the ancestry cache: every
    /// listing and diff asks for it, and a metadata read per call was about
    /// a tenth of a busy server's statements. Only a value read or derived
    /// is kept, never a miss or an error. A row damaged in the store and
    /// repaired by another process stays cached until this process
    /// restarts, like [`SkipReadCache`]. A row that does not decode is
    /// computed for the read, writing nothing
    /// ([`Repo::root_tree_past_damage`]); a failed store read is an error.
    pub async fn root_tree(&self, id: ChangesetId) -> Result<Hash> {
        if self.root_cache {
            if let Some(r) = self.ancestry.get(&id, |e| e.root) {
                self.note_root(id, r);
                return Ok(r);
            }
        }
        let v = derived::derive::<RootTree>(self, id).await?;
        let root = match derived::decode_hash(&v) {
            Ok(r) => r,
            Err(_) => self.root_tree_past_damage(id).await?,
        };
        self.note_root(id, root);
        self.remember_root(id, root);
        Ok(root)
    }

    /// Root tree of `id` if this process holds it, without a read; never
    /// on a handle without the root cache.
    pub(crate) fn cached_root(&self, id: ChangesetId) -> Option<Hash> {
        if self.root_cache {
            self.ancestry.get(&id, |e| e.root)
        } else {
            None
        }
    }

    /// Make `root` the root tree of `id` that [`Repo::root_tree_prefetched`]
    /// answers, on any handle: a repair's recomputed row, in place of a
    /// stored one read ahead.
    pub(crate) fn replace_root(&self, id: ChangesetId, root: Hash) {
        self.ancestry.update(id, |e| e.root = Some(root));
    }

    /// Keep `id`'s root tree for [`Repo::root_tree`], read or computed.
    pub(crate) fn remember_root(&self, id: ChangesetId, root: Hash) {
        if self.root_cache {
            self.ancestry.update(id, |e| e.root = Some(root));
        }
    }

    /// A handle sharing this one's caches whose [`Repo::root_tree`] reads the
    /// row every time, for verification and repair (see `root_cache`).
    pub(crate) fn without_root_cache(&self) -> Self {
        Repo {
            root_cache: false,
            ..self.clone()
        }
    }

    /// [`Repo::root_tree`], answered from what [`Repo::prefetch_root_trees`]
    /// read when it can. Only path-history derivation uses it: verification
    /// substitutes recomputed root trees as it goes, and a value read before
    /// that must not answer later reads.
    pub(crate) async fn root_tree_prefetched(&self, id: ChangesetId) -> Result<Hash> {
        match self.ancestry.get(&id, |e| e.root) {
            Some(r) => {
                self.note_root(id, r);
                Ok(r)
            }
            None => self.root_tree(id).await,
        }
    }

    /// Read the stored generations of `ids` this process has not seen, in
    /// one round trip. Misses and failures are left to [`Repo::generation`].
    pub(crate) async fn prefetch_generations(&self, ids: &[ChangesetId]) {
        let keys: Vec<Hash> = ids
            .iter()
            .filter(|id| self.cached_generation(**id).is_none())
            .map(|id| id.0)
            .collect();
        if keys.is_empty() {
            return;
        }
        let Ok(values) = self.meta.get_derived_many(Generation::NAME, &keys).await else {
            return;
        };
        if values.len() != keys.len() {
            return;
        }
        for (key, v) in keys.iter().zip(values) {
            // One cached meanwhile is kept: a repair may have put the
            // recomputed value there, in place of a damaged row read ahead.
            if let Some(g) = v.and_then(|v| derived::decode_u64(&v).ok()) {
                (self.ancestry).update(ChangesetId(*key), |e| {
                    e.generation.get_or_insert(g);
                });
            }
        }
    }

    /// Read the stored root trees of `ids` in one round trip, for
    /// [`Repo::root_tree_prefetched`]. Misses and failures are left to it.
    pub(crate) async fn prefetch_root_trees(&self, ids: &[ChangesetId]) {
        let keys: Vec<Hash> = ids
            .iter()
            .filter(|id| self.ancestry.get(id, |e| e.root.is_none()))
            .map(|id| id.0)
            .collect();
        if keys.is_empty() {
            return;
        }
        let Ok(values) = self.meta.get_derived_many(RootTree::NAME, &keys).await else {
            return;
        };
        if values.len() != keys.len() {
            return;
        }
        for (key, v) in keys.iter().zip(values) {
            if let Some(r) = v.and_then(|v| derived::decode_hash(&v).ok()) {
                self.note_root(ChangesetId(*key), r);
                // As for generations: one cached meanwhile is kept.
                self.ancestry.update(ChangesetId(*key), |e| {
                    e.root.get_or_insert(r);
                });
            }
        }
    }

    /// Length of the longest parent chain to a root; roots are 1. A stored
    /// row that does not decode is computed from the parents for the read
    /// ([`Repo::generation_past_damage`]); a failed store read is an error.
    pub async fn generation(&self, id: ChangesetId) -> Result<u64> {
        if let Some(g) = self.ancestry.get(&id, |e| e.generation) {
            return Ok(g);
        }
        let v = derived::derive::<Generation>(self, id).await?;
        let g = match derived::decode_u64(&v) {
            Ok(g) => g,
            Err(_) => self.generation_past_damage(id).await?,
        };
        self.ancestry.update(id, |e| e.generation = Some(g));
        Ok(g)
    }

    /// The generation of `id`, whose stored row does not decode: one more
    /// than its parents' largest. Their rows may not decode either, a long
    /// run of them: an explicit stack, not recursion, takes the ones still
    /// needed, nearest the root first, each kept in the ancestry cache.
    /// Nothing is written: `leep-server repair rederive --kind generation`
    /// rewrites the rows, and `verify` reports them, as it compares the
    /// stored row itself.
    async fn generation_past_damage(&self, id: ChangesetId) -> Result<u64> {
        let mut done: HashMap<ChangesetId, u64> = HashMap::new();
        let mut stack = vec![id];
        while let Some(&x) = stack.last() {
            if done.contains_key(&x) {
                stack.pop();
                continue;
            }
            let mut max = 0;
            let mut needs = None;
            for &p in self.parents(x).await?.iter() {
                let g = match done.get(&p).copied().or_else(|| self.cached_generation(p)) {
                    Some(g) => g,
                    None => {
                        let v = derived::derive::<Generation>(self, p).await?;
                        match derived::decode_u64(&v) {
                            Ok(g) => g,
                            Err(_) => {
                                needs = Some(p);
                                break;
                            }
                        }
                    }
                };
                max = max.max(g);
            }
            match needs {
                Some(p) => stack.push(p),
                None => {
                    derived::note_damaged_row(Generation::NAME, x);
                    self.ancestry.update(x, |e| e.generation = Some(max + 1));
                    done.insert(x, max + 1);
                }
            }
        }
        Ok(done[&id])
    }

    /// Generation of `id` if this process has seen it, without a read.
    pub(crate) fn cached_generation(&self, id: ChangesetId) -> Option<u64> {
        self.ancestry.get(&id, |e| e.generation)
    }

    /// Parents of `id` if this process has seen them, without a read.
    pub(crate) fn cached_parents(&self, id: ChangesetId) -> Option<Arc<[ChangesetId]>> {
        self.ancestry.get(&id, |e| e.parents.clone())
    }

    /// Keep parents a batched read returned, for later walks.
    pub(crate) fn remember_parents(&self, id: ChangesetId, parents: Arc<[ChangesetId]>) {
        self.ancestry.update(id, |e| e.parents = Some(parents));
    }

    /// Keep what a batched read gave, under one lock: per changeset its
    /// parents, generation and root tree where known.
    pub(crate) fn remember_read(&self, rows: Vec<RememberedRead>) {
        let root_cache = self.root_cache;
        self.ancestry.update_many(rows.into_iter().map(|r| {
            (r.id, move |e: &mut AncestryEntry| {
                if let Some(p) = r.parents {
                    e.parents = Some(p);
                }
                if let Some(g) = r.generation {
                    e.generation = Some(g);
                }
                if let (Some(t), true) = (r.root, root_cache) {
                    e.root = Some(t);
                }
            })
        }));
    }

    /// Keep a generation a batched read or a skiplist entry gave.
    pub(crate) fn remember_generation(&self, id: ChangesetId, generation: u64) {
        self.ancestry
            .update(id, |e| e.generation = Some(generation));
    }

    /// `last_merge-v1` of `id` if this process has seen it, without a read.
    pub(crate) fn cached_last_merge(&self, id: ChangesetId) -> Option<u64> {
        self.ancestry
            .get(&id, |e| e.last_merge.map(|v| v.get() - 1))
    }

    pub(crate) fn remember_last_merge(&self, id: ChangesetId, generation: u64) {
        let v = std::num::NonZeroU64::new(generation.saturating_add(1));
        self.ancestry.update(id, |e| e.last_merge = v);
    }

    pub(crate) fn derive_lock(&self, kind: &'static str) -> DeriveLock {
        self.derive_locks
            .lock()
            .unwrap()
            .entry(kind)
            .or_default()
            .clone()
    }

    /// Parents of a stored changeset, without decoding it again once seen.
    pub(crate) async fn parents(&self, id: ChangesetId) -> Result<Arc<[ChangesetId]>> {
        if let Some(p) = self.ancestry.get(&id, |e| e.parents.clone()) {
            return Ok(p);
        }
        let p: Arc<[ChangesetId]> = self.get_changeset(id).await?.parents.into();
        self.ancestry.update(id, |e| e.parents = Some(p.clone()));
        Ok(p)
    }

    /// Read one tree node. The empty tree always exists. A node of a tree
    /// created without its nodes is derived (ADR 0069). A copy of
    /// [`Repo::read_tree_shared`], for callers that keep or change it.
    pub async fn read_tree(&self, tree: Hash) -> Result<TreeNode> {
        Ok(Arc::unwrap_or_clone(self.read_tree_shared(tree).await?))
    }

    /// [`Repo::read_tree`] as the node the caches hold: copying a wide
    /// directory on every read was the largest part of a busy server's
    /// lookups, listings and diffs.
    pub async fn read_tree_shared(&self, tree: Hash) -> Result<Arc<TreeNode>> {
        if let Some(n) = self.lazy_first(&[tree]).await?.remove(&tree) {
            return Ok(n);
        }
        if let Some(n) = self.read_tree_stored_opt(tree).await? {
            return Ok(n);
        }
        match self.lazy_node(tree).await? {
            Some(n) => Ok(n),
            None => self.missing_tree(tree),
        }
    }

    /// [`Repo::read_tree`] of a stored node (or one a land batch attempt
    /// staged), `None` when the store lacks it: never derived. The store's
    /// `None` is exact (ADR 0070).
    pub(crate) async fn read_tree_stored_opt(&self, tree: Hash) -> Result<Option<Arc<TreeNode>>> {
        self.read_tree_stored_with(tree, true).await
    }

    /// [`Repo::read_tree_stored_opt`], asking the store again exactly after
    /// a miss only if `exact`.
    pub(crate) async fn read_tree_stored_with(
        &self,
        tree: Hash,
        exact: bool,
    ) -> Result<Option<Arc<TreeNode>>> {
        if let Some(n) = self.node_memo.as_ref().and_then(|m| m.get_shared(&tree)) {
            return Ok(Some(n));
        }
        if let Some(n) = self.nodes.get(&tree) {
            return Ok(Some(n));
        }
        self.forget_before_tree_read();
        let stored = match self.blobs.get(&tree).await? {
            None if exact && tree != TreeNode::empty_hash() => self.blobs.get_exact(&tree).await?,
            b => b,
        };
        let node = match stored {
            // A node's address is the hash of its bytes, so damage is
            // detectable. GC marks from these nodes: reading a damaged one as
            // valid would leave live blobs unmarked.
            Some(b) if Hash::of_object(TreeNode::KIND, &b) != tree => {
                return Err(Error::Storage(format!("corrupt tree node {tree}")))
            }
            Some(b) => {
                let node = Arc::new(TreeNode::decode(&b)?);
                self.cache_node(tree, &node);
                node
            }
            None if tree == TreeNode::empty_hash() => Arc::new(TreeNode::default()),
            None => return Ok(None),
        };
        if let Some(m) = &self.node_memo {
            m.insert(tree, node.clone());
        }
        Ok(Some(node))
    }

    /// Keep a node read from the store and checked against its hash. In a
    /// staged land batch the nodes the batch wrote are answered by its memo
    /// before the store is asked, so only stored nodes get here.
    pub(crate) fn cache_node(&self, tree: Hash, node: &Arc<TreeNode>) {
        if self.cache_nodes {
            self.nodes.insert_if_fits(tree, node.clone());
        }
    }

    /// This handle reading tree nodes from the shared node cache without
    /// adding to it, for a walk over many revisions whose nodes no query
    /// is about to read.
    pub fn without_node_caching(&self) -> Repo {
        let mut r = self.clone();
        r.cache_nodes = false;
        r
    }

    /// [`Repo::without_node_caching`], whose stored node reads also leave
    /// the blob store's caches (the blob cache, the pack reader's decoded
    /// objects) as they were: for a walk over every tree of a window of
    /// history, which would otherwise fill them with nodes nothing reads
    /// again and push out what lands and reads use. A node `get_many_passing`
    /// misses is asked for again with `get_exact` (ADR 0070), which keeps
    /// what it finds: rare (a pack another process published a moment
    /// ago), so not worth a passing variant.
    pub fn passing_caches(&self) -> Repo {
        let mut r = self.without_node_caching();
        r.pass_caches = true;
        r
    }

    /// [`Repo::read_tree`] of each of `trees`, in order, with one
    /// [`BlobStore::get_many`](leep_core::BlobStore::get_many) for the
    /// distinct ones: a walk that knows a whole level of a tree reads it with
    /// many reads in flight instead of one. Copies of
    /// [`Repo::read_trees_shared`].
    pub async fn read_trees(&self, trees: &[Hash]) -> Result<Vec<TreeNode>> {
        Ok(self
            .read_trees_shared(trees)
            .await?
            .into_iter()
            .map(Arc::unwrap_or_clone)
            .collect())
    }

    /// [`Repo::read_trees`] as the nodes the caches hold, a repeated hash
    /// answered by the same node.
    pub async fn read_trees_shared(&self, trees: &[Hash]) -> Result<Vec<Arc<TreeNode>>> {
        let mut nodes = self.lazy_first(trees).await?;
        let rest: Vec<Hash> = trees
            .iter()
            .filter(|t| !nodes.contains_key(*t))
            .copied()
            .collect();
        nodes.extend(self.read_trees_stored(&rest).await?);
        let missing: Vec<Hash> = trees
            .iter()
            .filter(|t| !nodes.contains_key(*t))
            .copied()
            .collect();
        if !missing.is_empty() {
            // Derived, not stored (ADR 0069); one derivation answers every
            // node of its tree.
            let mut derived = self.lazy_nodes(&missing).await?;
            for t in missing {
                if nodes.contains_key(&t) {
                    continue;
                }
                match derived.remove(&t) {
                    Some(n) => {
                        nodes.insert(t, n);
                    }
                    None => {
                        nodes.insert(t, self.missing_tree(t)?);
                    }
                }
            }
        }
        Ok(trees.iter().map(|t| nodes[t].clone()).collect())
    }

    /// The stored (or staged) nodes among `trees`, by hash, with one
    /// [`BlobStore::get_many`](leep_core::BlobStore::get_many) for those not
    /// held in memory; nodes the store lacks are left out, never derived.
    pub(crate) async fn read_trees_stored(
        &self,
        trees: &[Hash],
    ) -> Result<HashMap<Hash, Arc<TreeNode>>> {
        let mut distinct = trees.to_vec();
        distinct.sort_unstable();
        distinct.dedup();
        let mut nodes = HashMap::with_capacity(distinct.len());
        distinct.retain(|t| {
            let held = match self.node_memo.as_ref().and_then(|m| m.get_shared(t)) {
                Some(n) => Some(n),
                None => self.nodes.get(t),
            };
            match held {
                Some(n) => {
                    nodes.insert(*t, n);
                    false
                }
                None => true,
            }
        });
        let mut found = if distinct.is_empty() {
            Vec::new()
        } else {
            self.forget_before_tree_read();
            if self.pass_caches {
                self.blobs.get_many_passing(&distinct).await?
            } else {
                self.blobs.get_many(&distinct).await?
            }
        };
        if found.len() != distinct.len() {
            return Err(Error::Storage(format!(
                "get_many answered {} of {} tree nodes",
                found.len(),
                distinct.len()
            )));
        }
        self.retry_exact(&distinct, &mut found).await?;
        for (tree, bytes) in distinct.into_iter().zip(found) {
            let node = match bytes {
                Some(b) if Hash::of_object(TreeNode::KIND, &b) != tree => {
                    return Err(Error::Storage(format!("corrupt tree node {tree}")))
                }
                Some(b) => {
                    let node = Arc::new(TreeNode::decode(&b)?);
                    self.cache_node(tree, &node);
                    node
                }
                None if tree == TreeNode::empty_hash() => Arc::new(TreeNode::default()),
                None => continue,
            };
            if let Some(m) = &self.node_memo {
                m.insert(tree, node.clone());
            }
            nodes.insert(tree, node);
        }
        Ok(nodes)
    }

    /// Ask the store again, exactly (ADR 0070), for each node of `trees`
    /// that `found` misses, all at once so that concurrent lookups share
    /// the store's rescan. A node missing after that is not stored.
    async fn retry_exact(&self, trees: &[Hash], found: &mut [Option<Bytes>]) -> Result<()> {
        let empty = TreeNode::empty_hash();
        let missed: Vec<usize> = (0..trees.len())
            .filter(|&i| found[i].is_none() && trees[i] != empty)
            .collect();
        for chunk in missed.chunks(leep_core::store::GET_IN_FLIGHT) {
            let asks = chunk.iter().map(|&i| self.blobs.get_exact(&trees[i]));
            let again = futures_util::future::try_join_all(asks).await?;
            for (&i, b) in chunk.iter().zip(again) {
                found[i] = b;
            }
        }
        Ok(())
    }

    /// The bytes of a file content named by a stored changeset or tree:
    /// `get`, and after a miss `get_exact`, so a content in a pack another
    /// process published a moment ago (a land elsewhere) is not reported
    /// missing within the stamp's window (ADR 0070). Costs nothing more on
    /// a hit.
    pub async fn read_content(&self, hash: &Hash) -> Result<Option<Bytes>> {
        match self.blobs.get(hash).await? {
            Some(b) => Ok(Some(b)),
            None => self.blobs.get_exact(hash).await,
        }
    }

    /// [`Repo::read_content`] of each of `hashes`, in order, with one
    /// `get_many` and the misses asked again together.
    pub async fn read_contents(&self, hashes: &[Hash]) -> Result<Vec<Option<Bytes>>> {
        let mut found = self.blobs.get_many(hashes).await?;
        if found.len() != hashes.len() {
            return Err(Error::Storage(format!(
                "get_many answered {} of {} blobs",
                found.len(),
                hashes.len()
            )));
        }
        let missed: Vec<usize> = (0..hashes.len()).filter(|&i| found[i].is_none()).collect();
        for chunk in missed.chunks(leep_core::store::GET_IN_FLIGHT) {
            let asks = chunk.iter().map(|&i| self.blobs.get_exact(&hashes[i]));
            let again = futures_util::future::try_join_all(asks).await?;
            for (&i, b) in chunk.iter().zip(again) {
                found[i] = b;
            }
        }
        Ok(found)
    }

    /// [`Repo::read_tree`] as a [`TreeView`], kept in a bounded cache, for
    /// walks that look up names in the same directories again and again.
    pub(crate) async fn read_tree_view(&self, tree: Hash) -> Result<Arc<TreeView>> {
        if let Some(t) = self.trees.get(&tree) {
            return Ok(t);
        }
        let derived = self.lazy_first(&[tree]).await?.remove(&tree);
        let stored = match derived {
            Some(n) => Some(Bytes::from(n.encode())),
            None => {
                self.forget_before_tree_read();
                match self.blobs.get(&tree).await? {
                    None if tree != TreeNode::empty_hash() => self.blobs.get_exact(&tree).await?,
                    b => b,
                }
            }
        };
        let view = match stored {
            Some(b) if Hash::of_object(TreeNode::KIND, &b) != tree => {
                return Err(Error::Storage(format!("corrupt tree node {tree}")))
            }
            Some(b) => TreeView::parse(b)?,
            None if tree == TreeNode::empty_hash() => TreeView::empty(),
            None => match self.lazy_node(tree).await? {
                Some(n) => TreeView::parse(Bytes::from(n.encode()))?,
                None => TreeView::parse(Bytes::from(self.missing_tree(tree)?.encode()))?,
            },
        };
        let view = Arc::new(view);
        self.trees.insert(tree, view.clone());
        Ok(view)
    }

    /// Resolve a ref name or full 64-hex changeset id, optionally followed
    /// by git-style `~N` / `^N` suffixes (ADR 0064). As a last resort a
    /// short name is looked up as a tag (`v1` for `tags/v1`), so a branch or
    /// id of the same name always wins.
    ///
    /// The whole string is tried as a name before any suffix is parsed, so
    /// even a ref stored before `~` and `^` were forbidden in names still
    /// resolves to itself. A malformed suffix or reflog syntax is `Invalid`.
    pub async fn resolve(&self, rev: &str) -> Result<ChangesetId> {
        if let Some(id) = self.resolve_name(rev).await? {
            return Ok(id);
        }
        let Some((base, steps)) = revision::parse(rev)? else {
            return Err(Error::NotFound(format!("revision {rev:?}")));
        };
        let Some(id) = self.resolve_name(base).await? else {
            return Err(Error::NotFound(format!(
                "revision {rev:?}: no ref, tag or changeset {base:?}"
            )));
        };
        self.walk_steps(rev, id, &steps).await
    }

    /// A ref, full id or short tag name, without suffixes.
    async fn resolve_name(&self, rev: &str) -> Result<Option<ChangesetId>> {
        if let Some(id) = crate::read_stats::round(1, self.meta.get_ref(rev)).await? {
            return Ok(Some(id));
        }
        if let Ok(id) = rev.parse::<ChangesetId>() {
            if rev.len() == 64
                && crate::read_stats::round(1, self.meta.get_changeset(&id))
                    .await?
                    .is_some()
            {
                return Ok(Some(id));
            }
        }
        if !refname::is_tag(rev) && refname::validate(rev).is_ok() {
            if let Some(id) =
                crate::read_stats::round(1, self.meta.get_ref(&refname::tag_ref(rev))).await?
            {
                return Ok(Some(id));
            }
        }
        Ok(None)
    }

    /// The changesets whose id starts with `prefix` (4 to 64 hex digits):
    /// one, or up to [`MAX_PREFIX_CANDIDATES`] when it is ambiguous. No match
    /// is `NotFound`; a malformed prefix is `Invalid` (ADR 0035).
    pub async fn resolve_prefix(&self, prefix: &str) -> Result<PrefixMatch> {
        let p = IdPrefix::parse(prefix)?;
        let mut found = self
            .meta
            .changesets_with_prefix(&p, MAX_PREFIX_CANDIDATES + 1)
            .await?;
        match found.len() {
            0 => Err(Error::NotFound(format!("no changeset id starts with {p}"))),
            1 => Ok(PrefixMatch::One(found[0])),
            n => {
                found.truncate(MAX_PREFIX_CANDIDATES);
                Ok(PrefixMatch::Many {
                    candidates: found,
                    truncated: n > MAX_PREFIX_CANDIDATES,
                })
            }
        }
    }
}

/// Most candidates an ambiguous short id reports.
pub const MAX_PREFIX_CANDIDATES: usize = 10;

/// What a short id resolves to.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum PrefixMatch {
    One(ChangesetId),
    /// Several matches, ascending; `truncated` when there were more than
    /// [`MAX_PREFIX_CANDIDATES`].
    Many {
        candidates: Vec<ChangesetId>,
        truncated: bool,
    },
}

/// Changes from which [`changeset_id`] hashes off the async worker: the id
/// encodes and hashes the whole changeset, about 1 MiB and a millisecond at
/// 16,384 changes, as the stores' own threshold for hashing elsewhere. It
/// counts changes only, so a changeset of few changes and a long message or
/// `extra` is still hashed on the worker.
const ID_BLOCKING_FROM: usize = 16_384;

/// `cs` and its id, hashed on a blocking thread for a large changeset, so
/// it holds no async worker. A land or merge may wait on it while it holds
/// a ref, so it waits only briefly for a CPU step permit
/// ([`leep_core::cpu_step::run_soon`]). The changeset moves there and back;
/// it is not copied.
pub async fn changeset_id(cs: Changeset) -> Result<(Changeset, ChangesetId)> {
    if cs.changes.len() < ID_BLOCKING_FROM {
        let id = cs.id();
        return Ok((cs, id));
    }
    leep_core::cpu_step::run_soon("hashing a changeset", move || {
        let id = cs.id();
        (cs, id)
    })
    .await
}

#[cfg(test)]
mod tests {
    use super::*;

    fn id(n: usize) -> ChangesetId {
        let mut b = [0u8; 32];
        b[..8].copy_from_slice(&(n as u64).to_le_bytes());
        ChangesetId(Hash(b))
    }

    #[test]
    fn a_key_inserted_again_counts_its_new_charge() {
        let c = SizedCache::<Vec<u8>, { 1 << 20 }>::default();
        let h = id(1).0;
        let small = Arc::new(Vec::with_capacity(10));
        let large = Arc::new(Vec::with_capacity(1000));
        c.insert(h, small.clone());
        assert_eq!(c.usage("t").bytes, cache_cost::charge(&*small));
        c.insert(h, large.clone());
        assert_eq!(c.usage("t").bytes, cache_cost::charge(&*large));
        c.insert(h, small.clone());
        assert_eq!(c.usage("t").bytes, cache_cost::charge(&*small));
        c.remove(&h);
        assert_eq!(
            c.usage("t"),
            CacheUsage {
                cache: "t",
                bytes: 0,
                entries: 0,
                limit_bytes: 1 << 20
            }
        );
    }

    #[test]
    fn ancestry_cache_is_bounded_and_keeps_recent_entries() {
        let c = AncestryCache::default();
        // Entries without parents take less than the limit allows for one,
        // so the maps swap later than every `ANCESTRY_CACHE_ENTRIES`.
        let total = 4 * ANCESTRY_CACHE_ENTRIES;
        for n in 0..total {
            c.update(id(n), |e| e.generation = Some(n as u64));
            if n % 1000 == 0 {
                // Touching an old entry keeps it alive across rotations.
                assert_eq!(c.get(&id(0), |e| e.generation), Some(0));
            }
        }
        let m = c.inner.lock().unwrap();
        assert!(m.new.bytes() + m.old.bytes() <= 2 * c.limit);
        drop(m);
        assert_eq!(
            c.get(&id(total - 1), |e| e.generation),
            Some(total as u64 - 1)
        );
        assert_eq!(c.get(&id(0), |e| e.generation), Some(0));
        assert_eq!(c.get(&id(1), |e| e.generation), None, "evicted");
        c.update(id(5), |e| e.parents = Some(Arc::from([id(4)])));
        let e = c.get(&id(5), AncestryEntry::clone);
        assert_eq!(
            (e.parents.as_deref(), e.generation),
            (Some(&[id(4)][..]), None)
        );
    }

    #[test]
    fn cache_budget_scales_every_cache_from_the_defaults() {
        let d = CacheScale::default();
        for n in [
            ANCESTRY_CACHE_ENTRIES,
            SKIPLIST_CACHE_ENTRIES,
            HISTORY_CACHE_BYTES,
        ] {
            assert_eq!(d.of(n), n);
        }
        assert_eq!(DEFAULT_CACHE_BYTES, 516 << 20);
        let half = CacheScale {
            total: DEFAULT_CACHE_BYTES / 2,
        };
        assert_eq!(half.of(TREE_CACHE_BYTES), TREE_CACHE_BYTES / 2);
        assert_eq!(half.of(SEARCH_TREE_CACHE_BYTES), 32 << 20);
        assert_eq!(half.of(ANCESTRY_CACHE_ENTRIES), ANCESTRY_CACHE_ENTRIES / 2);
        let huge = CacheScale { total: usize::MAX };
        assert!(huge.of(HISTORY_CACHE_BYTES) > HISTORY_CACHE_BYTES);

        // A small budget bounds the entry caches too.
        let c = AncestryCache::scaled(CacheScale {
            total: DEFAULT_CACHE_BYTES >> 10,
        });
        let entries = ANCESTRY_CACHE_ENTRIES >> 10;
        assert_eq!(c.limit, entries * ANCESTRY_ENTRY_BYTES);
        for n in 0..10 * entries {
            c.update(id(n), |e| e.generation = Some(n as u64));
        }
        let m = c.inner.lock().unwrap();
        assert!(m.new.bytes() + m.old.bytes() <= 2 * c.limit);
        let t: SizedCache<u8, TREE_CACHE_BYTES> = SizedCache::scaled(half);
        assert_eq!(t.budget, TREE_CACHE_BYTES / 2);
    }
}
