//! Storage contracts. Implementations live in `leep-store` (blobs) and
//! `leep-meta` (changesets, refs, derived data); in-memory versions for tests
//! live in [`crate::memory`].

use std::collections::BTreeMap;

use async_trait::async_trait;
use bytes::Bytes;
use serde::{Deserialize, Serialize};

use crate::prefix::IdPrefix;
use crate::review_request::{
    NewReviewRequest, ReviewRequest, ReviewRequestFilter, ReviewRequestState,
};
use crate::{Changeset, ChangesetId, Error, Hash, Result};

/// Unix seconds now, the server clock every ref log entry is stamped with.
pub fn unix_now() -> i64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |d| d.as_secs() as i64)
}

/// A client's name for one logical land (ADR 0057). The server records it
/// with the ref move, so a retry of the land is recognised at any age
/// instead of only while its rebased copy is near the head. 16 to 32 bytes,
/// lowercase hex on the wire; clients pick it at random.
#[derive(Clone, Debug, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub struct LandId(Vec<u8>);

impl LandId {
    pub const MIN_LEN: usize = 16;
    pub const MAX_LEN: usize = 32;

    pub fn from_bytes(bytes: &[u8]) -> Result<Self> {
        if !(Self::MIN_LEN..=Self::MAX_LEN).contains(&bytes.len()) {
            return Err(Error::Invalid(format!(
                "a land id is {} to {} bytes, not {}",
                Self::MIN_LEN,
                Self::MAX_LEN,
                bytes.len()
            )));
        }
        Ok(Self(bytes.to_vec()))
    }

    pub fn as_bytes(&self) -> &[u8] {
        &self.0
    }
}

impl std::fmt::Display for LandId {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&hex::encode(&self.0))
    }
}

impl std::str::FromStr for LandId {
    type Err = Error;

    fn from_str(s: &str) -> Result<Self> {
        // Lowercase only, so one id has one spelling.
        if s.bytes().any(|b| b.is_ascii_uppercase()) {
            return Err(Error::Invalid(format!(
                "land id {s:?} is not lowercase hex"
            )));
        }
        let bytes =
            hex::decode(s).map_err(|_| Error::Invalid(format!("land id {s:?} is not hex")))?;
        Self::from_bytes(&bytes)
    }
}

impl Serialize for LandId {
    fn serialize<S: serde::Serializer>(&self, s: S) -> std::result::Result<S::Ok, S::Error> {
        s.collect_str(self)
    }
}

impl<'de> Deserialize<'de> for LandId {
    fn deserialize<D: serde::Deserializer<'de>>(d: D) -> std::result::Result<Self, D::Error> {
        let s = String::deserialize(d)?;
        s.parse().map_err(serde::de::Error::custom)
    }
}

/// The land a ref move completes: the client's id for it and the changeset
/// it asked to land. Stored with the move's log entry.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct LandKey {
    pub id: LandId,
    pub changeset: ChangesetId,
}

/// What [`MetaStore::find_lands`] found for one land id.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct LandRecord {
    /// The changeset the land asked for.
    pub changeset: ChangesetId,
    /// Where the move took the ref: `changeset` or its rebased copy.
    pub landed: ChangesetId,
    /// The `seq` of the move's log entry.
    pub seq: u64,
}

/// Timing of lease calls, measured by the store's clock. Each scope picks
/// its own (land coordination: 2 s TTL renewed every 500 ms, ADR 0056).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct LeaseTiming {
    /// How long a lease stays live after it is taken or renewed.
    pub ttl: std::time::Duration,
    /// Another holder may take a lease whose last renewal is older than
    /// this, even before `ttl` runs out. Land coordination passes `ttl`.
    pub stale_after: std::time::Duration,
}

/// The scope of land coordination leases (ADR 0056): one per ref, shard 0.
pub const LAND_LEASE_SCOPE: &str = "land";

/// The scope of index leases (ADR 0058): one per index group, named by its
/// primary kind, in repository 0 because index rows are shared by every
/// repository of a store (ADR 0054).
pub const INDEX_LEASE_SCOPE: &str = "index";

/// The scope of the garbage collection lease (ADR 0059 section 6): one,
/// named [`GC_LEASE_NAME`], store-wide, so blob GC and the changeset sweep
/// never run at once.
pub const GC_LEASE_SCOPE: &str = "gc";

/// The name of the one [`GC_LEASE_SCOPE`] lease.
pub const GC_LEASE_NAME: &str = "store";

/// Names one lease: what kind of work it coordinates (`scope`), in which
/// repository (1 until ADR 0054), over what (`name`, for example a ref) and
/// which part of it (`shard`).
#[derive(Clone, Debug, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub struct LeaseKey {
    pub scope: String,
    pub repo_id: i64,
    pub name: String,
    pub shard: i32,
}

impl LeaseKey {
    /// Shard 0 of `name` in `scope`, in the default repository.
    pub fn new(scope: impl Into<String>, name: impl Into<String>) -> Self {
        LeaseKey {
            scope: scope.into(),
            repo_id: 1,
            name: name.into(),
            shard: 0,
        }
    }

    /// The land coordination lease of `ref_name`.
    pub fn land(ref_name: impl Into<String>) -> Self {
        Self::new(LAND_LEASE_SCOPE, ref_name)
    }

    /// The index lease of the group whose primary kind is `kind` (ADR 0058):
    /// store-wide, so repository 0, and shard 0 until shards are needed.
    pub fn index(kind: impl Into<String>) -> Self {
        LeaseKey {
            scope: INDEX_LEASE_SCOPE.into(),
            repo_id: 0,
            name: kind.into(),
            shard: 0,
        }
    }

    /// The garbage collection lease: store-wide, so repository 0.
    pub fn gc() -> Self {
        LeaseKey {
            scope: GC_LEASE_SCOPE.into(),
            repo_id: 0,
            name: GC_LEASE_NAME.into(),
            shard: 0,
        }
    }

    pub fn with_shard(mut self, shard: i32) -> Self {
        self.shard = shard;
        self
    }
}

/// Which server holds one lease (ADR 0056). A lease only decides where work
/// is done; whatever it protects must stay correct when two servers both
/// believe they hold it (refs, for one, move only by compare-and-swap).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Lease {
    pub key: LeaseKey,
    /// Random per server process start.
    pub holder: String,
    /// Where the holder takes requests for the work (its `--advertise-url`).
    pub address: String,
    /// Protocol the holder speaks for this scope.
    pub protocol: u32,
    /// Scope-specific detail the holder publishes; empty for lands.
    pub meta: String,
    /// Counts holders: changes whenever another holder takes the lease.
    pub epoch: u64,
    /// Time until another server may take it, by the store's clock at the
    /// call. Zero means it may be taken now.
    pub remaining: std::time::Duration,
}

impl Lease {
    /// Whether another server must leave it alone.
    pub fn is_live(&self) -> bool {
        !self.remaining.is_zero()
    }
}

/// A server asking for a lease.
#[derive(Clone, Copy, Debug)]
pub struct LeaseClaim<'a> {
    pub key: &'a LeaseKey,
    pub holder: &'a str,
    pub address: &'a str,
    pub protocol: u32,
    pub meta: &'a str,
}

fn no_leases() -> Error {
    Error::Other("this metadata store does not support leases".into())
}

/// When a lease row may be taken by another holder, and how long is left
/// until then, from its two timestamps (store clock, milliseconds).
pub fn lease_remaining_ms(now: i64, renewed_at: i64, expires_at: i64, timing: LeaseTiming) -> i64 {
    let stale = i64::try_from(timing.stale_after.as_millis()).unwrap_or(i64::MAX);
    expires_at
        .min(renewed_at.saturating_add(stale))
        .saturating_sub(now)
        .max(0)
}

/// Who moved a ref and why, recorded in the ref log with the move itself.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct RefUpdateContext {
    /// Token name of the caller, or `None` when authentication is off.
    pub actor: Option<String>,
    /// Short free-form label: `land`, `cas`, `undo`, `import`, ...
    pub operation: String,
    pub message: Option<String>,
    /// The client land this move completes, if the client named it.
    pub land: Option<LandKey>,
    /// A person's land (a `kind: human` token, ADR 0098): admitted to a
    /// full land queue within a reserved headroom, so people are not
    /// starved behind agents' batches. Not recorded in the ref log.
    pub priority: bool,
}

impl RefUpdateContext {
    pub fn new(operation: impl Into<String>) -> Self {
        Self {
            actor: None,
            operation: operation.into(),
            message: None,
            land: None,
            priority: false,
        }
    }

    pub fn priority(mut self, priority: bool) -> Self {
        self.priority = priority;
        self
    }

    pub fn land(mut self, land: Option<LandKey>) -> Self {
        self.land = land;
        self
    }

    pub fn actor(mut self, actor: Option<impl Into<String>>) -> Self {
        self.actor = actor.map(Into::into);
        self
    }

    pub fn message(mut self, message: impl Into<String>) -> Self {
        self.message = Some(message.into());
        self
    }
}

/// One move of [`MetaStore::cas_ref_logged_chain`]: where the ref goes next
/// and the context its log entry records.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct RefStep {
    pub new: Option<ChangesetId>,
    pub ctx: RefUpdateContext,
}

/// One recorded ref move. `old = None` is a create, `new = None` a delete.
/// JSON on the wire (`GET /v1/reflog`) and SQL columns at rest; never hashed
/// or encoded with postcard, so it may grow optional fields.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct RefLogEntry {
    /// Increases with every entry in the store, so it orders moves across refs.
    pub seq: u64,
    pub name: String,
    pub old: Option<ChangesetId>,
    pub new: Option<ChangesetId>,
    /// Unix seconds by the server that applied the move.
    pub time: i64,
    pub actor: Option<String>,
    pub operation: String,
    #[serde(default)]
    pub message: Option<String>,
    /// The client's id for the land this move completed (ADR 0057), when it
    /// named one. Absent otherwise and from older servers.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub land_id: Option<LandId>,
    /// The changeset that land asked for; `new` is it or its rebased copy.
    /// Set exactly when `land_id` is.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub land_changeset: Option<ChangesetId>,
}

/// One derived row to write: `(kind, key) -> value`, as in
/// [`MetaStore::put_derived`].
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct DerivedRow {
    pub kind: String,
    pub key: Hash,
    pub value: Bytes,
}

impl DerivedRow {
    pub fn new(kind: impl Into<String>, key: Hash, value: Bytes) -> Self {
        Self {
            kind: kind.into(),
            key,
            value,
        }
    }
}

/// One compare-and-swap of [`MetaStore::cas_derived_many`]: set `key` to
/// `new` iff its row is now exactly `expected` (`None` = no row).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct DerivedSwap {
    pub key: Hash,
    pub expected: Option<Bytes>,
    pub new: Bytes,
}

/// The most swaps one [`MetaStore::cas_derived_many`] call takes, so one
/// statement's parameters stay bounded; callers send more in parts.
pub const CAS_DERIVED_BATCH: usize = 256;

/// Why [`MetaStore::cas_derived_many`] refuses `swaps`, if it does: more
/// than [`CAS_DERIVED_BATCH`], or a key given twice, which one atomic
/// statement could not order. Backends call it first.
pub fn check_derived_swaps(swaps: &[DerivedSwap]) -> Result<()> {
    if swaps.len() > CAS_DERIVED_BATCH {
        return Err(Error::Invalid(format!(
            "{} derived swaps in one call; at most {CAS_DERIVED_BATCH}",
            swaps.len()
        )));
    }
    let mut seen = std::collections::HashSet::with_capacity(swaps.len());
    for s in swaps {
        if !seen.insert(s.key) {
            return Err(Error::Invalid(format!(
                "derived swap key {} given twice in one call",
                s.key
            )));
        }
    }
    Ok(())
}

/// The kinds a store can guard against writers that do not declare that they
/// know the kind's rules ([`MetaStore::set_write_guard`]), each with the name
/// the database backends use for its guard. Append only: a name is part of
/// the databases that have the guard.
pub const GUARDED_KINDS: &[(&str, &str)] = &[(crate::review::REVIEW_KIND, "review_index")];

/// The guard name of `kind`, for a backend.
pub fn guard_name(kind: &str) -> Result<&'static str> {
    GUARDED_KINDS
        .iter()
        .find(|(k, _)| *k == kind)
        .map(|(_, name)| *name)
        .ok_or_else(|| Error::Invalid(format!("derived kind `{kind}` has no write guard")))
}

/// What a store answers about the write guard of a kind.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum WriteGuard {
    /// The store has no guards: only the operator can keep older servers
    /// from writing.
    Unsupported,
    Unset,
    Set,
}

/// What [`MetaStore::estimate_derived`] found.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct RowCount {
    /// Rows; 0 only when there are none, even when estimated.
    pub rows: u64,
    /// Counted, not estimated.
    pub exact: bool,
}

/// One bounded step of [`MetaStore::delete_derived_step`].
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct DeleteStep {
    /// Rows this step deleted, one count per kind asked for, in that order.
    pub deleted: Vec<u64>,
    /// The cursor for the next step; `None` once the kinds are gone.
    pub next: Option<Vec<u8>>,
    /// How far the whole delete has got, `done` of `total` in `unit`s
    /// ("rows", "pages": whatever the backend walks), for progress and ETA.
    pub done: u64,
    pub total: u64,
    pub unit: &'static str,
}

/// What a blob listing reports about one stored blob.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct BlobMeta {
    pub hash: Hash,
    pub size: u64,
    /// Last write time (unix seconds), refreshed when the same blob is put
    /// again. `None` if the backend cannot tell; garbage collection treats
    /// those blobs as too young to delete.
    pub modified: Option<i64>,
}

/// How many `contains` calls the default [`BlobStore::contains_many`] keeps
/// in flight.
pub const CONTAINS_IN_FLIGHT: usize = 64;

/// How many `put_with_hash` calls the default [`BlobStore::put_many`] keeps
/// in flight: a land batch's few hundred objects in one or two waves.
pub const PUT_IN_FLIGHT: usize = 256;

/// How many `get` calls the default [`BlobStore::get_many`] keeps in flight.
/// Bounded so a batch of large blobs does not hold all of them at once
/// before the first is used.
pub const GET_IN_FLIGHT: usize = 32;

/// How many of `answers` [`MetaStore::get_changesets_within`] answers
/// within `budget`: through the one whose held size takes the sum to
/// `budget`, at least one unless there are none.
pub fn within_prefix<'a>(
    answers: impl Iterator<Item = Option<&'a Changeset>>,
    budget: usize,
) -> usize {
    let mut held = 0usize;
    let mut k = 0;
    for cs in answers {
        k += 1;
        held = held.saturating_add(cs.map_or(0, crate::heap_size::changeset_held));
        if held >= budget {
            break;
        }
    }
    k
}

/// Immutable content-addressed bytes: file contents and tree nodes.
#[async_trait]
pub trait BlobStore: Send + Sync + 'static {
    /// Store file contents; returns `Hash::of_blob(data)`. Idempotent.
    async fn put(&self, data: Bytes) -> Result<Hash> {
        let h = Hash::of_blob(&data);
        self.put_with_hash(h, data).await?;
        Ok(h)
    }

    /// Store bytes under a caller-computed address (used for tree nodes and
    /// other derived objects). Callers guarantee `hash` is correct for `data`.
    async fn put_with_hash(&self, hash: Hash, data: Bytes) -> Result<()>;

    /// [`put_with_hash`](Self::put_with_hash) for many objects at once (ADR
    /// 0068). Returns the hashes among `items` that are durable already, so
    /// the caller leaves them out of its [`flush_blobs`](Self::flush_blobs);
    /// every other item is stored as `put_with_hash` stores it. A backend
    /// that writes a batch as one pack returns the hashes it packed, made
    /// durable and readable through this store before it returns.
    ///
    /// The default makes [`PUT_IN_FLIGHT`] `put_with_hash` calls at a time
    /// and returns no hash, which is always correct.
    async fn put_many(&self, items: Vec<(Hash, Bytes)>) -> Result<Vec<Hash>> {
        for chunk in items.chunks(PUT_IN_FLIGHT) {
            let mut puts = Vec::with_capacity(chunk.len());
            for (h, d) in chunk {
                puts.push(self.put_with_hash(*h, d.clone()));
            }
            futures_util::future::try_join_all(puts).await?;
        }
        Ok(Vec::new())
    }

    async fn get(&self, hash: &Hash) -> Result<Option<Bytes>>;

    /// [`get`](Self::get) for many hashes, answered in order and each as
    /// exactly. Walks that know a whole level of a tree before reading any of
    /// it call this, so a store whose reads wait on a disk or a network can
    /// have many in flight instead of one. The default asks
    /// [`GET_IN_FLIGHT`] at a time; backends that can do better override
    /// it.
    async fn get_many(&self, hashes: &[Hash]) -> Result<Vec<Option<Bytes>>> {
        let mut out = Vec::with_capacity(hashes.len());
        for chunk in hashes.chunks(GET_IN_FLIGHT) {
            let mut asks = Vec::with_capacity(chunk.len());
            for h in chunk {
                asks.push(self.get(h));
            }
            out.extend(futures_util::future::try_join_all(asks).await?);
        }
        Ok(out)
    }

    /// [`get_many`](Self::get_many) for a walk over much of the store, such
    /// as the content liveness walk of the derived segments pass (ADR 0106):
    /// the same answers, but the store's caches answer from what they hold
    /// and keep nothing new, so one walk does not push out what lands and
    /// reads use. The default is `get_many`; a store or wrapper with a cache
    /// of its own, or in front of one, overrides it.
    async fn get_many_passing(&self, hashes: &[Hash]) -> Result<Vec<Option<Bytes>>> {
        self.get_many(hashes).await
    }

    /// The positions of `hashes` in the order this store reads them best,
    /// for a caller that reads many a few at a time and may choose which
    /// come first: a packed store gives pack, then offset, so a delta
    /// chain's objects are read together. Only a hint, from what the store
    /// already knows, never a request of its own: answers never depend on
    /// it. Every position once, duplicates and absent hashes included. The
    /// default is the order asked; a wrapper passes it on.
    async fn read_order(&self, hashes: &[Hash]) -> Result<Vec<usize>> {
        Ok((0..hashes.len()).collect())
    }

    /// The length of each of `hashes` once read, where this store knows it
    /// without reading: a packed store from the indexes of the packs it has
    /// listed. `None` where it does not, and for absent hashes. Only a hint
    /// for a caller that bounds what it holds before it reads, never a
    /// request of its own; one answer per hash. The default knows none; a
    /// wrapper passes it on.
    async fn read_lens(&self, hashes: &[Hash]) -> Result<Vec<Option<u64>>> {
        Ok(vec![None; hashes.len()])
    }

    async fn contains(&self, hash: &Hash) -> Result<bool> {
        Ok(self.get(hash).await?.is_some())
    }

    /// Loads whatever the first read would otherwise load lazily (a packed
    /// store's index listing), so the server can do it before it reports
    /// ready instead of inside a readiness probe. Idempotent; the default
    /// has nothing to load.
    async fn warm(&self) -> Result<()> {
        Ok(())
    }

    /// [`get`](Self::get), answering `None` unless the blob is in durable
    /// storage now: what a caller about to make the blob reachable needs,
    /// since `get` may be answered from a cache tier while garbage collection
    /// in another process deletes the stored copy. The default is `get` then
    /// [`contains`](Self::contains); a backend whose `get` already read the
    /// durable copy answers with that one read.
    async fn get_stored(&self, hash: &Hash) -> Result<Option<Bytes>> {
        match self.get(hash).await? {
            Some(b) if self.contains(hash).await? => Ok(Some(b)),
            _ => Ok(None),
        }
    }

    /// [`get_stored`](Self::get_stored), with a `None` that is exact: the
    /// blob was in durable storage in no process when the call began (ADR
    /// 0070). A backend that answers a miss from a cached view of what other
    /// processes wrote, checked only against a cheap change stamp, rescans
    /// once before it answers `None`. For reads of objects something already
    /// references (tree nodes, a changeset's contents), where a false miss
    /// is an error; existence checks before an upload use
    /// [`contains`](Self::contains), where it only costs a re-upload. The
    /// default is `get_stored`, exact for every backend without such a view.
    /// Wrappers forward it.
    async fn get_exact(&self, hash: &Hash) -> Result<Option<Bytes>> {
        self.get_stored(hash).await
    }

    /// [`contains`](Self::contains) for many hashes, answered in order and
    /// each as exactly. The default asks [`CONTAINS_IN_FLIGHT`] at a time;
    /// backends that can answer a batch more cheaply override it.
    async fn contains_many(&self, hashes: &[Hash]) -> Result<Vec<bool>> {
        let mut out = Vec::with_capacity(hashes.len());
        for chunk in hashes.chunks(CONTAINS_IN_FLIGHT) {
            let mut asks = Vec::with_capacity(chunk.len());
            for h in chunk {
                asks.push(self.contains(h));
            }
            out.extend(futures_util::future::try_join_all(asks).await?);
        }
        Ok(out)
    }

    /// Make durable, before returning, every blob this store has written, or
    /// found already stored, since the last flush, and the stored copies of
    /// `named`. A backend may acknowledge a put before the blob would survive
    /// a power loss (the filesystem store defers its directory syncs, ADR
    /// 0044); callers flush before acknowledging anything that depends on
    /// those blobs, such as storing a changeset that names them or sealing a
    /// backup. `named` covers blobs another process, or this one before a
    /// restart, wrote. The default does nothing, for backends whose puts are
    /// durable when they return.
    async fn flush(&self, named: &[Hash]) -> Result<()> {
        let _ = named;
        Ok(())
    }

    /// Make the stored copies of `hashes` durable before returning, without
    /// waiting for anything else written since the last flush. Callers that
    /// know every blob a write depends on (the nodes they wrote and the
    /// contents they name) use this instead of [`flush`](Self::flush), so a
    /// create does not wait for other requests' uploads (ADR 0048). The
    /// default is `flush(hashes)`, which covers at least as much.
    async fn flush_blobs(&self, hashes: &[Hash]) -> Result<()> {
        self.flush(hashes).await
    }

    /// Up to `limit` blobs with hash strictly greater than `after`, in
    /// ascending hash order. Paged so garbage collection can scan stores too
    /// large to list at once.
    async fn list_page(&self, after: Option<Hash>, limit: usize) -> Result<Vec<BlobMeta>>;

    /// Remove a blob. Idempotent: deleting an absent blob succeeds. Only
    /// garbage collection should call this.
    async fn delete(&self, hash: &Hash) -> Result<()>;
}

/// Changesets, refs and derived data. Changesets and derived data are
/// immutable once written; refs are the only mutable state.
#[async_trait]
pub trait MetaStore: Send + Sync + 'static {
    /// Store a changeset. Idempotent; returns its id.
    async fn put_changeset(&self, cs: &Changeset) -> Result<ChangesetId>;

    async fn get_changeset(&self, id: &ChangesetId) -> Result<Option<Changeset>>;

    /// [`get_changeset`](Self::get_changeset) for many ids in one round trip,
    /// so history walks pay one call per batch instead of one per changeset
    /// (ADR 0030). The answer has one slot per id, in order: `None` for an
    /// absent id, and a repeated id is answered at every position.
    ///
    /// The default makes one call per id; database backends override it.
    async fn get_changesets(&self, ids: &[ChangesetId]) -> Result<Vec<Option<Changeset>>> {
        let mut out = Vec::with_capacity(ids.len());
        for id in ids {
            out.push(self.get_changeset(id).await?);
        }
        Ok(out)
    }

    /// The parents of each changeset in `ids`, shaped like
    /// [`get_changesets`](Self::get_changesets): one slot per id, in order,
    /// `None` for an absent id. Walks that need only the graph use it, so a
    /// backend can drop each changeset's file changes as it reads instead of
    /// holding the whole batch. A damaged row fails as it does there.
    ///
    /// The default reads whole changesets; database backends override it.
    async fn get_parents(&self, ids: &[ChangesetId]) -> Result<Vec<Option<Vec<ChangesetId>>>> {
        Ok(self
            .get_changesets(ids)
            .await?
            .into_iter()
            .map(|c| c.map(|c| c.parents))
            .collect())
    }

    /// [`get_changesets`](Self::get_changesets) for a prefix of `ids` that
    /// holds about `budget` bytes once decoded, so a walk's read-ahead is
    /// bounded by what it holds rather than by a number of changesets.
    ///
    /// The answer has one slot per id of the prefix, in order, as there.
    /// Its length is how many ids were answered: at least one unless `ids`
    /// is empty, and all of them when the budget is not reached. A caller
    /// asks again from where it stopped. Sizes are
    /// [`changeset_held`](crate::heap_size::changeset_held); the answer
    /// stops after the changeset that takes their sum to `budget`, and may
    /// stop sooner (a backend cuts by what it stores, which is only an
    /// estimate of that). An absent id costs nothing, so a `None` is only
    /// ever an absent id, never one past the cut.
    ///
    /// Postgres stops sending at the cut. SQLite reads the whole request,
    /// so it may read more than the budget's worth of stored rows, and
    /// drops those past the cut undecoded. Both stop decoding at the
    /// budget: what one call holds decoded is at most twice the budget and
    /// one changeset per part it decodes side by side.
    ///
    /// A damaged row past where the answer ends can still fail the whole
    /// call: always with the default, and on SQLite and Postgres when a
    /// part decoded side by side reaches it. Callers then read one by one
    /// (the log's read-ahead and range derivation both do), so their
    /// answers stay right.
    ///
    /// The default reads them all with one
    /// [`get_changesets`](Self::get_changesets) and answers the prefix, so
    /// a wrapper that counts or fails those calls sees one; it bounds
    /// nothing. Backends that can stop early override it.
    async fn get_changesets_within(
        &self,
        ids: &[ChangesetId],
        budget: usize,
    ) -> Result<Vec<Option<Changeset>>> {
        let mut all = self.get_changesets(ids).await?;
        all.truncate(within_prefix(all.iter().map(Option::as_ref), budget));
        Ok(all)
    }

    /// Up to `limit` changeset ids strictly greater than `after`, in
    /// ascending byte order. Paged for garbage collection and other full
    /// scans.
    async fn list_changesets(
        &self,
        after: Option<ChangesetId>,
        limit: usize,
    ) -> Result<Vec<ChangesetId>>;

    /// Up to `limit` changeset ids that start with `prefix`, in ascending
    /// byte order: how a short id is resolved (ADR 0035). Asking for two
    /// tells a unique prefix from an ambiguous one.
    ///
    /// The default reads one page of [`list_changesets`](Self::list_changesets)
    /// from just below the prefix's range, which is already a range scan on
    /// stores that order ids; database backends override it with a bounded
    /// range query.
    async fn changesets_with_prefix(
        &self,
        prefix: &IdPrefix,
        limit: usize,
    ) -> Result<Vec<ChangesetId>> {
        if limit == 0 {
            return Ok(Vec::new());
        }
        let page = self.list_changesets(prefix.before_lower(), limit).await?;
        Ok(page
            .into_iter()
            .take_while(|id| prefix.matches(id))
            .collect())
    }

    /// When each of `ids` was first stored, in unix seconds by the store's
    /// writer (one slot per id, in order; `None` for an absent id). It ages
    /// changesets for garbage collection (ADR 0059), which must not trust
    /// `Changeset::timestamp`: the client sets that. Every `put_changeset*`
    /// records the time on the first store and keeps it on later ones. A
    /// changeset stored before a backend recorded times reads as stored when
    /// the backend started recording them (its migration's `applied_at`).
    ///
    /// Every backend must implement this (see
    /// [`list_derived`](Self::list_derived)): a wrapper that does not forward
    /// it fails loudly instead of making every changeset look new or old. A
    /// wrapper forwards [`supports_stored_at`](Self::supports_stored_at) with
    /// it: one that forgets says the store records no times, and its callers
    /// take their slower way without a word.
    async fn changesets_stored_at(&self, ids: &[ChangesetId]) -> Result<Vec<Option<u64>>> {
        let _ = ids;
        Err(Error::Other(
            "this metadata store cannot report when changesets were stored".into(),
        ))
    }

    async fn get_ref(&self, name: &str) -> Result<Option<ChangesetId>>;

    /// [`cas_ref_logged`](Self::cas_ref_logged) with no actor and the
    /// operation `cas`. For callers that have no better context.
    async fn cas_ref(
        &self,
        name: &str,
        expected: Option<ChangesetId>,
        new: Option<ChangesetId>,
    ) -> Result<bool> {
        self.cas_ref_logged(name, expected, new, &RefUpdateContext::new("cas"))
            .await
    }

    /// Atomically set `name` to `new` iff it currently equals `expected`
    /// (`None` = absent). `new = None` deletes the ref. Returns whether the
    /// swap happened.
    ///
    /// A swap that happens appends one [`RefLogEntry`] in the same atomic
    /// step, so a ref never moves unrecorded. A lost swap, and a swap that
    /// changes nothing (`expected == new`), write no entry.
    ///
    /// `ctx.land` is recorded with the entry. A land key on a delete is
    /// `Invalid`; one whose id `name` already recorded makes a swap that
    /// would happen fail with `Conflict` and change nothing.
    async fn cas_ref_logged(
        &self,
        name: &str,
        expected: Option<ChangesetId>,
        new: Option<ChangesetId>,
        ctx: &RefUpdateContext,
    ) -> Result<bool>;

    /// Move `name` from `expected` through every step in order, logging one
    /// entry per step whose `old` is the previous step's `new` (the first's is
    /// `expected`), as if each step were its own swap. Group commit of lands
    /// uses it so that each land keeps its own entry, actor and message while
    /// the ref moves once.
    ///
    /// Returns how many steps applied, always a prefix: `0` when `name` is not
    /// `expected`. Every step must change the ref, and the last must not
    /// return it to `expected`; anything else is `Invalid`. A `Conflict`
    /// means that no step applied; a land answers on the strength of that.
    ///
    /// Backends override this to apply every step in one atomic step, so the
    /// answer is `0` or `steps.len()`. The default applies the steps as
    /// consecutive [`cas_ref_logged`](Self::cas_ref_logged) calls, which stays
    /// correct but lets readers see the intermediate values and can stop part
    /// way if another writer moves the ref in between.
    async fn cas_ref_logged_chain(
        &self,
        name: &str,
        expected: Option<ChangesetId>,
        steps: &[RefStep],
    ) -> Result<usize> {
        check_ref_chain(expected, steps)?;
        let mut old = expected;
        for (done, step) in steps.iter().enumerate() {
            match self.cas_ref_logged(name, old, step.new, &step.ctx).await {
                Ok(true) => old = step.new,
                Ok(false) => return Ok(done),
                // A step did apply, so not a conflict: stopped part way.
                Err(Error::Conflict(_)) if done > 0 => return Ok(done),
                Err(e) => return Err(e),
            }
        }
        Ok(steps.len())
    }

    /// The moves of `name` recorded under each of `ids` (one answer per id,
    /// in order), at any age: a move whose context carries a
    /// [`LandKey`] stores it with its log entry, atomically with the move,
    /// and keeps it as long as the entry (ADR 0057).
    ///
    /// Every backend must implement this (see
    /// [`list_derived`](Self::list_derived)); `land` calls it only for lands
    /// that carry an id.
    async fn find_lands(&self, name: &str, ids: &[LandId]) -> Result<Vec<Option<LandRecord>>> {
        let _ = (name, ids);
        Err(Error::Other(
            "this metadata store cannot look up land ids".into(),
        ))
    }

    /// Delete the changesets `ids` and their derived rows of `kinds` keyed by
    /// the same ids, in one transaction: a reader or a backup snapshot sees
    /// all of it or none. Ids not stored are skipped, so a repeat is a no-op.
    /// Returns how many changesets were deleted. Only the changeset sweep
    /// calls it (ADR 0059), and only for changesets it has condemned and
    /// fenced; it deletes children before parents across calls.
    ///
    /// Every backend must implement this. The default refuses, so a wrapper
    /// that does not forward it fails loudly instead of deleting nothing.
    async fn delete_changesets(&self, ids: &[ChangesetId], kinds: &[&str]) -> Result<u64> {
        let _ = (ids, kinds);
        Err(Error::Other(
            "this metadata store cannot delete changesets".into(),
        ))
    }

    /// Delete the derived rows of `kinds` under each of `keys`, in one
    /// transaction; absent rows are skipped. Returns how many were deleted.
    /// The changeset sweep's tombstone pass removes rows written for a
    /// changeset after it was deleted (ADR 0059 section 3).
    ///
    /// Every backend must implement this (see
    /// [`delete_changesets`](Self::delete_changesets)).
    async fn delete_derived_keys(&self, kinds: &[&str], keys: &[Hash]) -> Result<u64> {
        let _ = (kinds, keys);
        Err(Error::Other(
            "this metadata store cannot delete derived rows by key".into(),
        ))
    }

    /// Delete each `(key, value)` row of `kind` whose value is still
    /// exactly `value`; a row rewritten meanwhile stays. Returns the rows
    /// deleted. One statement in the SQL backends, so a compare and a delete
    /// cannot be split by another writer (derived segments retire rows with
    /// it, ADR 0104). The default reads and then deletes, which is not
    /// atomic; every store and every wrapper that forwards deletes
    /// implements or forwards it.
    async fn delete_derived_values(&self, kind: &str, rows: &[(Hash, Bytes)]) -> Result<u64> {
        let keys: Vec<Hash> = rows.iter().map(|(k, _)| *k).collect();
        let now = self.get_derived_many(kind, &keys).await?;
        let equal: Vec<Hash> = rows
            .iter()
            .zip(now)
            .filter(|((_, want), got)| got.as_ref() == Some(want))
            .map(|((k, _), _)| *k)
            .collect();
        if equal.is_empty() {
            return Ok(0);
        }
        self.delete_derived_keys(&[kind], &equal).await
    }

    /// Ref log entries, newest first: those of `name` or of every ref, with
    /// `seq` below `before_seq` when given, at most `limit`.
    async fn ref_log(
        &self,
        name: Option<&str>,
        before_seq: Option<u64>,
        limit: usize,
    ) -> Result<Vec<RefLogEntry>>;

    async fn list_refs(&self) -> Result<BTreeMap<String, ChangesetId>>;

    /// Up to `limit` derived rows of `kind` with key strictly greater than
    /// `after`, in ascending key (byte) order. Paged so verification and
    /// repair can scan a kind too large to hold in memory.
    ///
    /// Every backend must implement this; the default exists only so test
    /// doubles that never list rows need not.
    async fn list_derived(
        &self,
        kind: &str,
        after: Option<Hash>,
        limit: usize,
    ) -> Result<Vec<(Hash, Bytes)>> {
        let _ = (kind, after, limit);
        Err(Error::Other(
            "this metadata store cannot list derived rows".into(),
        ))
    }

    /// The keys of [`list_derived`](Self::list_derived)'s page, without
    /// the values: for a pass that only needs to know which rows exist
    /// (search row retention, ADR 0102). Database backends read the primary
    /// key alone; the default pages through `list_derived`.
    async fn list_derived_keys(
        &self,
        kind: &str,
        after: Option<Hash>,
        limit: usize,
    ) -> Result<Vec<Hash>> {
        Ok(self
            .list_derived(kind, after, limit)
            .await?
            .into_iter()
            .map(|(k, _)| k)
            .collect())
    }

    /// How many rows of `kind` are stored. Database backends count without
    /// reading values (ADR 0052); the default pages through
    /// [`list_derived`](Self::list_derived).
    async fn count_derived(&self, kind: &str) -> Result<u64> {
        let mut n = 0;
        let mut after = None;
        loop {
            let page = self.list_derived(kind, after, 1000).await?;
            let Some((last, _)) = page.last() else {
                return Ok(n);
            };
            after = Some(*last);
            n += page.len() as u64;
        }
    }

    /// About how many rows of `kind` are stored, for plans and progress
    /// that should not scan a large kind to count it. Whether there are any
    /// is always exact. The default counts.
    async fn estimate_derived(&self, kind: &str) -> Result<RowCount> {
        Ok(RowCount {
            rows: self.count_derived(kind).await?,
            exact: true,
        })
    }

    /// Delete every row of `kinds`, one bounded step at a time (ADR 0052):
    /// start with `cursor` `None` and pass each step's `next` back until it
    /// is `None`. Each step is short and commits on its own, so the delete
    /// runs beside servers and an interrupted one is finished by starting
    /// again. Rows of other kinds are untouched. A row of these kinds
    /// written while the delete runs may survive it, as one written just
    /// after it would. Only the repair tools call it, and only for kinds
    /// that derive again from history (ADR 0025).
    ///
    /// Every backend must implement this (see [`list_derived`](Self::list_derived)).
    async fn delete_derived_step(
        &self,
        kinds: &[&str],
        cursor: Option<&[u8]>,
    ) -> Result<DeleteStep> {
        let _ = (kinds, cursor);
        Err(Error::Other(
            "this metadata store cannot delete derived rows".into(),
        ))
    }

    /// Delete every row of `kind` and return how many were removed: all
    /// [`delete_derived_step`](Self::delete_derived_step)s of it. Idempotent,
    /// and rows of other kinds are untouched.
    async fn delete_derived_kind(&self, kind: &str) -> Result<u64> {
        let mut total = 0;
        let mut cursor: Option<Vec<u8>> = None;
        loop {
            let step = self.delete_derived_step(&[kind], cursor.as_deref()).await?;
            total += step.deleted.iter().sum::<u64>();
            match step.next {
                Some(next) => cursor = Some(next),
                None => return Ok(total),
            }
        }
    }

    /// Derived data is keyed by (kind, key), e.g. ("root_tree", changeset id).
    /// Values are opaque bytes owned by `leep-derive`. Writing the same key
    /// twice must store the same value, so last-writer-wins is fine.
    async fn get_derived(&self, kind: &str, key: &Hash) -> Result<Option<Bytes>>;

    /// [`get_derived`](Self::get_derived) of one kind for many keys in one
    /// round trip (ADR 0030). One slot per key, in order, as in
    /// [`get_changesets`](Self::get_changesets).
    ///
    /// The default makes one call per key; database backends override it.
    async fn get_derived_many(&self, kind: &str, keys: &[Hash]) -> Result<Vec<Option<Bytes>>> {
        let mut out = Vec::with_capacity(keys.len());
        for key in keys {
            out.push(self.get_derived(kind, key).await?);
        }
        Ok(out)
    }

    /// [`get_derived_many`](Self::get_derived_many) for several kinds at
    /// once: one answer per `(kind, keys)` read, in order. Lets a request
    /// that needs rows of several kinds hold one connection for one round
    /// trip instead of one connection per kind.
    ///
    /// The default makes one `get_derived_many` per read, in order; database
    /// backends override it with one statement.
    async fn get_derived_kinds(
        &self,
        reads: &[(&str, &[Hash])],
    ) -> Result<Vec<Vec<Option<Bytes>>>> {
        let mut out = Vec::with_capacity(reads.len());
        for (kind, keys) in reads {
            out.push(self.get_derived_many(kind, keys).await?);
        }
        Ok(out)
    }

    /// Whether a row of `kind` is stored under each of `keys`, in order,
    /// without reading values: for a check of which rows exist (search row
    /// backfill, ADR 0102). The default reads them with
    /// [`get_derived_many`](Self::get_derived_many); database backends read
    /// the primary key alone.
    async fn derived_present(&self, kind: &str, keys: &[Hash]) -> Result<Vec<bool>> {
        Ok(self
            .get_derived_many(kind, keys)
            .await?
            .into_iter()
            .map(|v| v.is_some())
            .collect())
    }

    async fn put_derived(&self, kind: &str, key: &Hash, value: Bytes) -> Result<()>;

    /// Store `value` at `(kind, key)` unless a row is there already, and
    /// return the row there afterwards: `value` if this call stored it, the
    /// earlier row if not. Of concurrent callers on one key exactly one
    /// value wins, and every caller gets it back: what a value written once
    /// needs (the git commit style, ADR 0090).
    ///
    /// The database backends do it atomically. This default reads then
    /// writes, so two first writers racing through it can each see their own
    /// value; a wrapper store forwards to the store it wraps instead.
    async fn put_derived_if_absent(&self, kind: &str, key: &Hash, value: Bytes) -> Result<Bytes> {
        if let Some(v) = self.get_derived(kind, key).await? {
            return Ok(v);
        }
        self.put_derived(kind, key, value.clone()).await?;
        Ok(value)
    }

    /// Set `(kind, key)` to `new` iff the row there is now exactly
    /// `expected` (`None` = no row), in one atomic step. Returns whether it
    /// swapped. A row written by one holder at a time still needs this when
    /// a holder can outlive its lease: a stale holder's write then loses
    /// instead of overwriting a newer one (the GC mark manifest, ADR 0103).
    ///
    /// Required, with no default: a read-then-write default would let a
    /// new backend lose a race silently. The database backends do it in one
    /// statement; a wrapper store forwards to the store it wraps.
    async fn cas_derived(
        &self,
        kind: &str,
        key: &Hash,
        expected: Option<&[u8]>,
        new: Bytes,
    ) -> Result<bool>;

    /// [`cas_derived`](Self::cas_derived) of many keys of `kind` in one
    /// round trip: whether each swapped, in order. Each swap is atomic on
    /// its key, exactly as `cas_derived`, so a caller re-reads and retries
    /// only the keys that lost; the swaps are not one transaction, and
    /// after an error any of them may have been made. At most
    /// [`CAS_DERIVED_BATCH`] swaps, no key twice ([`check_derived_swaps`]).
    ///
    /// A swap may answer false without a concurrent change being visible
    /// afterwards (a backend that aborted the batch, having written nothing,
    /// answers every swap lost): a caller reads the row again, as after any
    /// lost swap. A kind written this way should not also be written by
    /// [`put_derived_many`](Self::put_derived_many), whose batches lock rows
    /// in another order.
    ///
    /// The default makes one `cas_derived` call per swap, which keeps the
    /// guarantee; the database backends make one statement or transaction,
    /// and a wrapper store forwards to the store it wraps.
    async fn cas_derived_many(&self, kind: &str, swaps: &[DerivedSwap]) -> Result<Vec<bool>> {
        check_derived_swaps(swaps)?;
        let mut won = Vec::with_capacity(swaps.len());
        for s in swaps {
            won.push(
                self.cas_derived(kind, &s.key, s.expected.as_deref(), s.new.clone())
                    .await?,
            );
        }
        Ok(won)
    }

    /// [`put_derived`](Self::put_derived) for many rows in one round trip
    /// (ADR 0031). The result is that of putting the rows one by one in
    /// order, so a key given twice keeps its last value.
    ///
    /// The default makes one call per row; database backends override it with
    /// one atomic statement or transaction. Callers must not depend on that:
    /// after an error any prefix of the rows may be stored.
    async fn put_derived_many(&self, rows: &[DerivedRow]) -> Result<()> {
        for r in rows {
            self.put_derived(&r.kind, &r.key, r.value.clone()).await?;
        }
        Ok(())
    }

    /// Set or remove the write guard of `kind`, one of [`GUARDED_KINDS`], so
    /// that a server from before the kind's rules cannot break them, not even
    /// one that is already running (ADR 0128). Returns the state afterwards.
    /// Idempotent. Any other kind is `Error::Invalid`.
    ///
    /// What a set guard stops depends on the backend, so
    /// [`WriteGuard::Set`] does not mean that this process's undeclared
    /// writes fail:
    /// - Postgres refuses every write of the kind that does not come through
    ///   [`put_derived_declared`](Self::put_derived_declared), whoever makes
    ///   it;
    /// - SQLite refuses every insert into or update of `derived` from a process that
    ///   predates the guard, and none from this one;
    /// - the in-memory store answers `Set` from the start and refuses
    ///   nothing: no other process reaches it.
    ///
    /// The default changes nothing and answers [`WriteGuard::Unsupported`], so
    /// a wrapper that does not forward it is never taken for guarded.
    async fn set_write_guard(&self, kind: &str, on: bool) -> Result<WriteGuard> {
        let _ = (kind, on);
        Ok(WriteGuard::Unsupported)
    }

    /// Whether the write guard of `kind` is set now.
    async fn write_guard(&self, kind: &str) -> Result<WriteGuard> {
        let _ = kind;
        Ok(WriteGuard::Unsupported)
    }

    /// [`put_derived_many`](Self::put_derived_many) by a writer that knows
    /// the rules of `kind`, one of [`GUARDED_KINDS`], whose rows may be among
    /// `rows`. The declaration holds for this write only.
    ///
    /// After an error, the rows stored are always the first ones of `rows`:
    /// the caller puts a row that others depend on before them. The default
    /// keeps that order, and must write the rows: a store without a guard has
    /// nothing to declare to.
    ///
    /// Never call it inside a transaction of the caller's: on Postgres the
    /// declaration lasts until its transaction ends, so it would let the
    /// later statements of that transaction through too.
    async fn put_derived_declared(&self, kind: &str, rows: &[DerivedRow]) -> Result<()> {
        let _ = kind;
        self.put_derived_many(rows).await
    }

    /// Store a changeset together with derived rows computed for it, in one
    /// round trip (ADR 0031). Idempotent like [`put_changeset`](Self::put_changeset);
    /// the rows are written as by [`put_derived_many`](Self::put_derived_many)
    /// even when the changeset was already stored.
    ///
    /// Database backends override it with one atomic write, so the changeset
    /// is never visible without its rows. The default writes the changeset,
    /// then the rows in order, the order changeset creation always used: a
    /// failure in between leaves the changeset with some rows missing, which
    /// derivation fills in later. Callers must stay correct under either.
    async fn put_changeset_with_derived(
        &self,
        cs: &Changeset,
        rows: &[DerivedRow],
    ) -> Result<ChangesetId> {
        let id = self.put_changeset(cs).await?;
        self.put_derived_many(rows).await?;
        Ok(id)
    }

    /// [`put_changeset_with_derived`](Self::put_changeset_with_derived), also
    /// writing `if_new` when this call is the one that inserted the changeset,
    /// in the same atomic step: never for a changeset that was already
    /// stored, and for exactly one of several concurrent calls. Returns
    /// whether it inserted. Rows that record who first stored a changeset
    /// (ADR 0086) depend on that. A row the inserting write finds under an
    /// `if_new` row's kind and key was left by a deleted changeset, and is
    /// replaced; the row of a stored changeset never changes, since no write
    /// inserts it again.
    ///
    /// Every backend must implement this. The default cannot tell whether it
    /// inserted, so it refuses `if_new` rows instead of dropping them; with
    /// none it writes the changeset and `rows`, and returns false.
    async fn put_changeset_with_derived_if_new(
        &self,
        cs: &Changeset,
        rows: &[DerivedRow],
        if_new: &[DerivedRow],
    ) -> Result<bool> {
        if !if_new.is_empty() {
            // Not `Invalid`: the request is fine, the server's store is not.
            return Err(Error::Other(
                "this metadata store cannot write rows only for a changeset it inserts".into(),
            ));
        }
        self.put_changeset_with_derived(cs, rows).await?;
        Ok(false)
    }

    /// Store many changesets and derived rows in one round trip: what a land
    /// batch built (ADR 0043). Idempotent; rows are written as by
    /// [`put_derived_many`](Self::put_derived_many).
    ///
    /// Database backends override it with one atomic write, so none of the
    /// changesets is visible without the rows. The default writes the
    /// changesets in order, then the rows, which callers must also survive
    /// stopping part way.
    async fn put_changesets_with_derived(
        &self,
        changesets: &[Changeset],
        rows: &[DerivedRow],
    ) -> Result<()> {
        for cs in changesets {
            self.put_changeset(cs).await?;
        }
        self.put_derived_many(rows).await
    }

    /// [`put_changesets_with_derived`](Self::put_changesets_with_derived),
    /// also writing each `if_new` row when this call is the one that inserted
    /// the changeset it is paired with, in the same atomic step, as
    /// [`put_changeset_with_derived_if_new`](Self::put_changeset_with_derived_if_new)
    /// does for one, under the same rule. Returns the ids it inserted. An `if_new` row paired with an id that is not in
    /// `changesets` is dropped. A rebased copy that a land batch stores gets
    /// rows that hold only for a first store (ADR 0129).
    ///
    /// Every backend must implement this. The default refuses `if_new` rows
    /// rather than drop them; with none it writes as the plain call does and
    /// returns no ids.
    async fn put_changesets_with_derived_if_new(
        &self,
        changesets: &[Changeset],
        rows: &[DerivedRow],
        if_new: &[(ChangesetId, DerivedRow)],
    ) -> Result<Vec<ChangesetId>> {
        if !if_new.is_empty() {
            return Err(Error::Other(
                "this metadata store cannot write rows only for changesets it inserts".into(),
            ));
        }
        self.put_changesets_with_derived(changesets, rows).await?;
        Ok(Vec::new())
    }

    /// Whether the lease methods below work. Without them every land is
    /// batched by the server that received it, as before ADR 0056.
    fn supports_leases(&self) -> bool {
        false
    }

    /// For a read-through view that answers some derived reads from
    /// elsewhere (leep-derive's derived segments, ADR 0104): the store it
    /// sits on. A new `Repo` over a view puts a view of its own on that
    /// store instead of stacking a second one, so a new handle starts cold.
    /// `None` for every store and for every other wrapper, which must not
    /// forward it: a wrapper above a view is a different store, and
    /// unwrapping through it would drop the wrapper.
    fn view_base(&self) -> Option<std::sync::Arc<dyn MetaStore>> {
        None
    }

    /// The lease row of `key`, live or not.
    async fn lease(&self, key: &LeaseKey, timing: LeaseTiming) -> Result<Option<Lease>> {
        let _ = (key, timing);
        Err(no_leases())
    }

    /// Take or keep the lease `claim.key` for `claim.holder`, in one atomic
    /// step: it succeeds when there is none, when it is the holder's own, or
    /// when its expiry has passed or its last renewal is older than
    /// `timing.stale_after`; a live lease of another holder is never taken.
    /// The epoch grows by one whenever the holder changes, and never falls.
    /// Returns the lease as it is afterwards: the claimant's when it got it.
    async fn acquire_lease(&self, claim: &LeaseClaim<'_>, timing: LeaseTiming) -> Result<Lease> {
        let _ = (claim, timing);
        Err(no_leases())
    }

    /// Renew every `(key, epoch)` lease `holder` still holds, in one atomic
    /// step. One slot per lease, in order: the time left after the renewal,
    /// or `None` when the lease is no longer `holder`'s at that epoch.
    async fn renew_leases(
        &self,
        holder: &str,
        held: &[(LeaseKey, u64)],
        timing: LeaseTiming,
    ) -> Result<Vec<Option<std::time::Duration>>> {
        let _ = (holder, held, timing);
        Err(no_leases())
    }

    /// Give the lease up so another server can take it at once, if it is
    /// still `holder`'s at `epoch`. The row stays, so epochs never repeat.
    async fn release_lease(&self, key: &LeaseKey, holder: &str, epoch: u64) -> Result<bool> {
        let _ = (key, holder, epoch);
        Err(no_leases())
    }

    /// Version of the newest schema migration applied (ADR 0023), for
    /// diagnostics. `None` for a store without a versioned schema.
    async fn schema_version(&self) -> Result<Option<u64>> {
        Ok(None)
    }

    /// The coordination store kept beside this store's tables, if it keeps
    /// one (ADR 0095). Coordination state is a trait of its own, never
    /// joined to a ref's transaction; this only lets a database that holds
    /// both hand out the second. Wrappers need not forward it: without one
    /// a server keeps no sessions and answers everything else the same.
    fn coord_store(&self) -> Option<std::sync::Arc<dyn crate::coord::CoordStore>> {
        None
    }

    /// The delegated identity store kept beside this store's tables, if
    /// its schema has one (ADR 0112). Without one, tokens cannot spawn and
    /// only tokens-file entries authenticate.
    fn identity_store(&self) -> Option<std::sync::Arc<dyn crate::agent::IdentityStore>> {
        None
    }

    /// Whether [`changesets_stored_at`](Self::changesets_stored_at) works:
    /// false for a store, or a schema, that does not record the times. A
    /// caller with another way asks this, never the error's kind.
    fn supports_stored_at(&self) -> bool {
        false
    }

    /// Whether the review request methods below work (ADR 0086). Without
    /// them the server answers the review request endpoints with 400 (it asks
    /// this first; the methods themselves refuse as a server error) and lands
    /// close nothing.
    fn supports_review_requests(&self) -> bool {
        false
    }

    /// Store a new open review request and return it with the id the store
    /// gave it. Ids only grow. Two calls are two requests, even when equal.
    async fn put_review_request(&self, req: &NewReviewRequest) -> Result<ReviewRequest> {
        let _ = req;
        Err(no_review_requests())
    }

    async fn get_review_request(&self, id: u64) -> Result<Option<ReviewRequest>> {
        let _ = id;
        Err(no_review_requests())
    }

    /// The requests `filter` matches, highest id first, at most
    /// `filter.limit`.
    async fn list_review_requests(
        &self,
        filter: &ReviewRequestFilter,
    ) -> Result<Vec<ReviewRequest>> {
        let _ = filter;
        Err(no_review_requests())
    }

    /// Move request `id` from open to `state` (not `Open`) at `closed`, in
    /// one conditional step. False, changing nothing, when it is absent or
    /// no longer open, so two closers never both win.
    async fn close_review_request(
        &self,
        id: u64,
        state: ReviewRequestState,
        landed_as: Option<ChangesetId>,
        closed: i64,
    ) -> Result<bool> {
        let _ = (id, state, landed_as, closed);
        Err(no_review_requests())
    }
}

fn no_review_requests() -> Error {
    Error::Other("this metadata store does not keep review requests".into())
}

/// The state a close must move to: anything but `Open`.
pub fn check_close_state(state: ReviewRequestState) -> Result<()> {
    if state == ReviewRequestState::Open {
        return Err(Error::Invalid("a review request cannot be reopened".into()));
    }
    Ok(())
}

/// A land key names where a land took the ref, so it never rides on a delete.
pub fn check_land_key(new: Option<ChangesetId>, ctx: &RefUpdateContext) -> Result<()> {
    if new.is_none() && ctx.land.is_some() {
        return Err(Error::Invalid(
            "a ref delete cannot record a land id".into(),
        ));
    }
    Ok(())
}

/// The error a store returns for a move whose land id the ref already
/// recorded.
pub fn land_id_taken(name: &str, id: &LandId) -> Error {
    Error::Conflict(format!("land id {id} is already recorded for ref {name:?}"))
}

/// The rules every [`MetaStore::cas_ref_logged_chain`] applies before moving
/// anything: steps exist, each changes the ref, and the chain does not end
/// where it started.
pub fn check_ref_chain(expected: Option<ChangesetId>, steps: &[RefStep]) -> Result<()> {
    let mut old = expected;
    let mut lands = std::collections::HashSet::new();
    for step in steps {
        if step.new == old {
            return Err(Error::Invalid("a ref chain step must move the ref".into()));
        }
        check_land_key(step.new, &step.ctx)?;
        if let Some(land) = &step.ctx.land {
            if !lands.insert(&land.id) {
                return Err(Error::Invalid(format!(
                    "land id {} appears twice in one ref chain",
                    land.id
                )));
            }
        }
        old = step.new;
    }
    match steps.last() {
        None => Err(Error::Invalid("a ref chain needs at least one step".into())),
        Some(last) if last.new == expected => Err(Error::Invalid(
            "a ref chain must not end where it started".into(),
        )),
        Some(_) => Ok(()),
    }
}
