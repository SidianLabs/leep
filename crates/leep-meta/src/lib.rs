//! `MetaStore` backends: SQLite (single node, tests) and Postgres
//! (production). Both keep changesets, refs and derived data in three tables
//! and implement `cas_ref` as a single conditional SQL statement. A fourth
//! table, `ref_log`, records every ref move in the same transaction. A fifth,
//! `changeset_dicts`, holds the dictionaries changeset rows are compressed
//! with ([`compact`], ADR 0053), and a sixth, `store_features`, the format
//! features rows use, which servers check on open ([`features`], ADR 0055).
//! The schema is versioned by forward-only migrations ([`migrate`], ADR
//! 0023).

use std::sync::Arc;

use leep_core::{Error, MetaStore, Result};

mod agents;
pub mod auto_compact;
mod codec;
pub mod compact;
pub mod coord;
#[cfg(test)]
#[allow(clippy::disallowed_methods)]
mod coord_tests;
mod drop;
pub mod features;
mod leases;
pub mod migrate;
#[doc(hidden)]
pub mod pg_test;
mod pool_floor;
mod postgres;
mod review_requests;
mod session_limits;
pub mod snapshot;
pub mod space;
mod sqlite;
mod sqlite_writer;
mod transaction;

pub use migrate::{AppliedMigration, Migration, MigrationRef, MigrationReport};
pub use postgres::{HeldConnections, PostgresMetaStore, MIGRATIONS as POSTGRES_MIGRATIONS};
pub use sqlite::{SqliteMetaStore, MIGRATIONS as SQLITE_MIGRATIONS};

/// What opening a store does about pending schema migrations.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SchemaMode {
    /// Apply them (the default).
    Migrate,
    /// Refuse to open unless there are none (`--no-migrate`). Writes nothing.
    RequireCurrent,
}

/// Open a meta store from a URL: `sqlite:...`, `postgres://...`,
/// `postgresql://...` or `mem://` (in-memory, not persistent). Pending schema
/// migrations are applied.
pub async fn open_meta_store(url: &str) -> Result<Arc<dyn MetaStore>> {
    open_meta_store_with(url, SchemaMode::Migrate).await
}

/// Connections a Postgres store opens at most unless told otherwise
/// (`leep-server --meta-pool-size`).
pub const DEFAULT_POSTGRES_POOL_SIZE: u32 = 16;

/// Connections a Postgres store reserves for land leaders (ADR 0067) unless
/// told otherwise (`leep-server --meta-land-pool-size`): an eighth of the
/// data pool, and at least 4, so a leader and its parallel prefetch reads
/// never wait for request handlers.
pub fn default_land_pool_size(pool_size: u32) -> u32 {
    (pool_size / 8).max(4)
}

/// [`open_meta_store`] with a choice of what to do about pending migrations.
/// Either way, a database newer than this binary is refused.
pub async fn open_meta_store_with(url: &str, mode: SchemaMode) -> Result<Arc<dyn MetaStore>> {
    open_meta_store_with_pool(url, mode, DEFAULT_POSTGRES_POOL_SIZE).await
}

/// [`open_meta_store_with`], with at most `pool_size` connections to
/// Postgres. SQLite keeps its own small pool: it has one writer at a time.
pub async fn open_meta_store_with_pool(
    url: &str,
    mode: SchemaMode,
    pool_size: u32,
) -> Result<Arc<dyn MetaStore>> {
    open_meta_store_with_options(url, mode, pool_size, None).await
}

/// [`open_meta_store_with_pool`], with each Postgres data statement bounded
/// by `statement_timeout`; see [`PostgresMetaStore::connect_with_options`].
/// SQLite and `mem://` ignore it.
pub async fn open_meta_store_with_options(
    url: &str,
    mode: SchemaMode,
    pool_size: u32,
    statement_timeout: Option<std::time::Duration>,
) -> Result<Arc<dyn MetaStore>> {
    open_meta_store_with_lanes(url, mode, pool_size, None, statement_timeout).await
}

/// Connections a Postgres store reserves for the index warmer (ADR 0073)
/// unless told otherwise (`leep-server --meta-index-pool-size`): a
/// sixteenth of the data pool, and at least 4, so each group's warming loop
/// has a read and a write in flight.
pub fn default_index_pool_size(pool_size: u32) -> u32 {
    (pool_size / 16).max(4)
}

/// A server's warm floor by default (ADR 0084): 4 data connections, so 4
/// of the land reserve and one each of the index and lease pools, 10 in
/// all.
pub const DEFAULT_SERVER_POOL_MIN: u32 = 4;

/// Postgres connections reserved beyond the data pool, per lane: `None`
/// reserves the default, `Some(0)` none.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct LanePools {
    /// Land leaders (ADR 0067); default [`default_land_pool_size`].
    pub land: Option<u32>,
    /// The index warmer (ADR 0073); default [`default_index_pool_size`].
    pub index: Option<u32>,
    /// The warm floor (ADR 0084): connections opened with the store and
    /// kept open, `min` of the data pool and of the land reserve and one of
    /// the index and lease pools. 0, the default, opens each on first use,
    /// right for a store opened for one command; a server keeps a floor.
    pub min: u32,
}

/// [`open_meta_store_with_options`], with `land_pool_size` Postgres
/// connections reserved for land leaders (ADR 0067); `None` reserves
/// [`default_land_pool_size`] and `Some(0)` none. SQLite and `mem://` ignore
/// it: SQLite has one writer at a time whatever the pool.
pub async fn open_meta_store_with_lanes(
    url: &str,
    mode: SchemaMode,
    pool_size: u32,
    land_pool_size: Option<u32>,
    statement_timeout: Option<std::time::Duration>,
) -> Result<Arc<dyn MetaStore>> {
    let lanes = LanePools {
        land: land_pool_size,
        ..LanePools::default()
    };
    open_meta_store_with_pools(url, mode, pool_size, lanes, statement_timeout).await
}

/// [`open_meta_store_with_options`], with Postgres connections reserved per
/// lane as `lanes` says. SQLite and `mem://` ignore lanes: SQLite has one
/// writer at a time whatever the pool.
pub async fn open_meta_store_with_pools(
    url: &str,
    mode: SchemaMode,
    pool_size: u32,
    lanes: LanePools,
    statement_timeout: Option<std::time::Duration>,
) -> Result<Arc<dyn MetaStore>> {
    if url.starts_with("sqlite:") {
        Ok(Arc::new(SqliteMetaStore::connect_with(url, mode).await?))
    } else if url.starts_with("postgres://") || url.starts_with("postgresql://") {
        let land = lanes
            .land
            .unwrap_or_else(|| default_land_pool_size(pool_size));
        let index = lanes
            .index
            .unwrap_or_else(|| default_index_pool_size(pool_size));
        Ok(Arc::new(
            PostgresMetaStore::connect_with_floor(
                url,
                mode,
                pool_size,
                land,
                index,
                lanes.min,
                statement_timeout,
            )
            .await?,
        ))
    } else if url.starts_with("mem://") {
        Ok(Arc::new(leep_core::memory::MemoryMetaStore::new()))
    } else {
        Err(Error::Invalid(format!(
            "unsupported meta store url: {}",
            leep_core::redact::url(url)
        )))
    }
}

/// Apply pending migrations to the database at `url`, or with `dry_run` only
/// report what would happen. Safe beside running servers of this version.
pub async fn migrate_meta_store(url: &str, dry_run: bool) -> Result<MigrationReport> {
    if url.starts_with("sqlite:") {
        SqliteMetaStore::migrate(url, dry_run).await
    } else if url.starts_with("postgres://") || url.starts_with("postgresql://") {
        PostgresMetaStore::migrate(url, dry_run).await
    } else if url.starts_with("mem://") {
        Err(Error::Invalid("mem:// has no schema to migrate".into()))
    } else {
        Err(Error::Invalid(format!(
            "unsupported meta store url: {}",
            leep_core::redact::url(url)
        )))
    }
}

/// After a bulk load into the store at `url`, refresh the planner statistics
/// of its tables so the queries that follow do not plan from estimates made
/// before the load (ADR 0042). Postgres only; returns whether it ran. SQLite
/// and `mem://` need nothing, and an unknown URL is refused as elsewhere.
pub async fn analyze_meta_store(url: &str) -> Result<bool> {
    if url.starts_with("postgres://") || url.starts_with("postgresql://") {
        let store = PostgresMetaStore::connect_with(url, SchemaMode::RequireCurrent).await?;
        let r = store.analyze().await;
        store.pool.close().await;
        r.map(|()| true)
    } else if url.starts_with("sqlite:") || url.starts_with("mem://") {
        Ok(false)
    } else {
        Err(Error::Invalid(format!(
            "unsupported meta store url: {}",
            leep_core::redact::url(url)
        )))
    }
}

fn storage(e: impl std::fmt::Display) -> Error {
    Error::Storage(e.to_string())
}

/// [`storage`] for Postgres: an error that means the database could not be
/// reached or gave no connection is [`Error::DatabaseUnavailable`], which
/// the server answers with a 503. SQLite keeps [`storage`]: its pool and
/// busy waits are not this.
fn pg_storage(e: impl std::fmt::Display + 'static) -> Error {
    match (&e as &dyn std::any::Any).downcast_ref::<sqlx::Error>() {
        Some(s) if unreachable(s) => Error::DatabaseUnavailable(s.to_string()),
        _ => storage(e),
    }
}

/// Whether `e` says that Postgres could not be reached or gave no
/// connection, rather than that it refused or failed one statement.
fn unreachable(e: &sqlx::Error) -> bool {
    use std::io::ErrorKind as K;
    match e {
        sqlx::Error::PoolTimedOut => true,
        sqlx::Error::Io(io) => matches!(
            io.kind(),
            K::ConnectionRefused
                | K::ConnectionReset
                | K::ConnectionAborted
                | K::NotConnected
                | K::BrokenPipe
                | K::UnexpectedEof
                | K::TimedOut
                | K::HostUnreachable
                | K::NetworkUnreachable
        ),
        sqlx::Error::Database(d) => d
            .try_downcast_ref::<sqlx::postgres::PgDatabaseError>()
            .is_some_and(|d| unreachable_state(d.code())),
        _ => false,
    }
}

/// SQLSTATEs of a database that is not there for now: a connection
/// exception (class 08), too many connections (53300), a server shutting
/// down, crashed or starting up (57P01, 57P02, 57P03), and a session ended
/// for waiting too long inside a transaction (25P03,
/// [`session_limits::IDLE_IN_TRANSACTION`]). That last rolled the
/// transaction back, but it is answered to the statement sent after the
/// wait, as a connection lost at that point would be, and is answered the
/// same way: look before repeating the call.
fn unreachable_state(code: &str) -> bool {
    code.starts_with("08") || matches!(code, "25P03" | "53300" | "57P01" | "57P02" | "57P03")
}

fn to_id(bytes: &[u8]) -> Result<leep_core::ChangesetId> {
    let arr: [u8; 32] = bytes
        .try_into()
        .map_err(|_| storage("bad id length in db"))?;
    Ok(leep_core::ChangesetId(leep_core::Hash(arr)))
}

fn to_hash(bytes: &[u8]) -> Result<leep_core::Hash> {
    let arr: [u8; 32] = bytes
        .try_into()
        .map_err(|_| storage("bad key length in db"))?;
    Ok(leep_core::Hash(arr))
}

/// The migration that added `changesets.stored_at` (ADR 0059). Rows stored
/// before it have none and read as stored when it was applied.
pub const STORED_AT_SCHEMA_VERSION: i64 = 7;

/// Unix seconds now, for `changesets.stored_at`.
fn stored_now() -> i64 {
    leep_core::store::unix_now()
}

/// Answer a batched store-time read in request order from `(id, stored_at)`
/// rows. The queries already read a NULL or negative `stored_at` (a writer
/// with a clock before 1970) as the migration's `applied_at`, so a bad clock
/// cannot make a changeset look older than the column.
fn stored_at_in_order(
    ids: &[leep_core::ChangesetId],
    rows: impl Iterator<Item = (Vec<u8>, Option<i64>)>,
) -> Result<Vec<Option<u64>>> {
    let mut found = std::collections::HashMap::new();
    for (id, at) in rows {
        let at = at.ok_or_else(|| {
            storage("changeset stored before migration 0007 and no applied_at for it")
        })?;
        found.insert(to_id(&id)?, u64::try_from(at).unwrap_or(0));
    }
    Ok(ids.iter().map(|id| found.get(id).copied()).collect())
}

/// Distinct keys per SQLite batched read: well below its bound-parameter
/// limit (32,766 since 3.32, 999 before), with room for the other binds.
const BATCH_PARAMS: usize = 500;

/// `?, ?, ...` for `n` SQLite parameters.
fn placeholders(n: usize) -> String {
    let mut s = "?,".repeat(n);
    s.pop();
    s
}

/// Distinct keys in first-seen order, so a batched read sends each once.
fn unique<'a>(keys: impl Iterator<Item = &'a [u8]>) -> Vec<&'a [u8]> {
    let mut seen = std::collections::HashSet::new();
    keys.filter(|k| seen.insert(*k)).collect()
}

/// Decoded changeset bytes from which [`decode_changesets`] decodes on a
/// blocking thread: a MiB takes a few milliseconds to decompress, decode
/// and hash.
const DECODE_BLOCKING_FROM: usize = 1 << 20;

/// Decoded bytes of one step of [`decode_changesets`]: a batch of thousands
/// of rows is decoded in parts of about this much, each its own step, so no
/// one step holds a thread or a permit for long.
const DECODE_PART: usize = 4 << 20;

/// [`changesets_in_order`], on blocking threads when the rows decode to at
/// least [`DECODE_BLOCKING_FROM`] bytes, so a large changeset does not hold
/// an async worker while it is decoded. Rows are judged by what they decode
/// to, not by what they store: a small frame can hold a large changeset.
/// A land may wait on this while its batch holds the ref, so each part waits
/// only briefly for a CPU step permit ([`leep_core::cpu_step::run_soon`]).
async fn decode_changesets(
    codec: &Arc<codec::Codec>,
    ids: &[leep_core::ChangesetId],
    rows: Vec<(Vec<u8>, Vec<u8>)>,
) -> Result<Vec<Option<leep_core::Changeset>>> {
    if !decodes_off_the_worker(&rows) {
        return changesets_in_order(codec, ids, rows.into_iter());
    }
    let mut found = Decoded::with_capacity(rows.len());
    for part in decode_parts(rows) {
        let codec = codec.clone();
        let decoded = leep_core::cpu_step::run_soon("decoding changesets", move || {
            let mut found = Decoded::with_capacity(part.len());
            decode_rows(&codec, part.into_iter(), &mut found).map(|()| found)
        })
        .await??;
        found.extend(decoded);
    }
    Ok(in_request_order(ids, found))
}

fn decodes_off_the_worker(rows: &[(Vec<u8>, Vec<u8>)]) -> bool {
    rows.iter()
        .map(|r| codec::decoded_len(&r.1))
        .fold(0usize, usize::saturating_add)
        >= DECODE_BLOCKING_FROM
}

/// `rows` in parts of about [`DECODE_PART`] decoded bytes, in their order; a
/// row larger than that is a part of its own.
fn decode_parts(rows: Vec<(Vec<u8>, Vec<u8>)>) -> Vec<Vec<(Vec<u8>, Vec<u8>)>> {
    let mut parts: Vec<Vec<(Vec<u8>, Vec<u8>)>> = Vec::new();
    let mut size = 0usize;
    for row in rows {
        let n = codec::decoded_len(&row.1);
        if parts.is_empty() || (size > 0 && size.saturating_add(n) > DECODE_PART) {
            parts.push(Vec::new());
            size = 0;
        }
        size = size.saturating_add(n);
        parts.last_mut().expect("pushed").push(row);
    }
    parts
}

/// Plain changeset bytes from which [`encode_changeset`] compresses on a
/// blocking thread: zstd at level 9 takes about a millisecond for 64 KiB.
const COMPRESS_BLOCKING_FROM: usize = 64 << 10;

/// Plain bytes from which it hashes there even when it does not compress.
const HASH_BLOCKING_FROM: usize = 1 << 20;

/// A changeset's id and the row to store for it, encoded once. Compressing
/// and hashing a large changeset run on a blocking thread, so they hold no
/// async worker; the plain bytes are made here, so the changeset itself is
/// not copied. A land's flush waits on this while its batch holds the ref,
/// so it waits only briefly for a CPU step permit
/// ([`leep_core::cpu_step::run_soon`]).
async fn encode_changeset(
    codec: &Arc<codec::Codec>,
    cs: &leep_core::Changeset,
) -> Result<(leep_core::ChangesetId, Vec<u8>)> {
    let plain = cs.encode();
    let id_and_row = |codec: &codec::Codec, plain: Vec<u8>| {
        let id = leep_core::ChangesetId(leep_core::Hash::of_object(
            leep_core::Changeset::KIND,
            &plain,
        ));
        (id, codec.encode_plain(plain))
    };
    let off = plain.len() >= HASH_BLOCKING_FROM
        || (plain.len() >= COMPRESS_BLOCKING_FROM && codec.compresses(&plain));
    if !off {
        return Ok(id_and_row(codec, plain));
    }
    let codec = codec.clone();
    leep_core::cpu_step::run_soon("encoding a changeset", move || id_and_row(&codec, plain)).await
}

type Decoded = std::collections::HashMap<leep_core::ChangesetId, leep_core::Changeset>;

/// Answer a batched changeset read in request order from `(id, data)` rows,
/// decoding and checking each stored row once.
fn changesets_in_order(
    codec: &codec::Codec,
    ids: &[leep_core::ChangesetId],
    rows: impl Iterator<Item = (Vec<u8>, Vec<u8>)>,
) -> Result<Vec<Option<leep_core::Changeset>>> {
    let mut found = Decoded::new();
    decode_rows(codec, rows, &mut found)?;
    Ok(in_request_order(ids, found))
}

/// Decode and check `(id, data)` rows into `found`.
fn decode_rows(
    codec: &codec::Codec,
    rows: impl Iterator<Item = (Vec<u8>, Vec<u8>)>,
    found: &mut Decoded,
) -> Result<()> {
    for (id, data) in rows {
        let id = to_id(&id)?;
        let cs = codec.decode_checked(&id, &data)?;
        found.insert(id, cs);
    }
    Ok(())
}

/// The decoded changesets for `ids`, in their order.
fn in_request_order(
    ids: &[leep_core::ChangesetId],
    mut found: Decoded,
) -> Vec<Option<leep_core::Changeset>> {
    // The last request for an id takes the decoded changeset; only repeats
    // clone it. A long log reads thousands, and cloning each was as costly as
    // decoding it.
    let mut uses: std::collections::HashMap<&leep_core::ChangesetId, usize> =
        std::collections::HashMap::with_capacity(ids.len());
    for id in ids {
        *uses.entry(id).or_default() += 1;
    }
    ids.iter()
        .map(|id| {
            let left = uses.get_mut(id).expect("counted");
            *left -= 1;
            if *left > 0 {
                found.get(id).cloned()
            } else {
                found.remove(id)
            }
        })
        .collect()
}

type Parents = std::collections::HashMap<leep_core::ChangesetId, Vec<leep_core::ChangesetId>>;

/// A row as fetched: `(id, data)`.
type Row = (Vec<u8>, Vec<u8>);

/// Read `(id, data)` rows from a stream into `found`, keeping only each
/// changeset's parents. Rows are gathered in parts of about
/// [`DECODE_PART`] decoded bytes (a larger row is a part of its own). Each
/// part is decoded and checked row by row, as [`decode_changesets`] does,
/// and only the parents are kept. So what is held at once is one part's
/// encoded rows, one decoded changeset, and what the driver reads ahead.
/// On SQLite that is up to 50 encoded rows in its row channel.
///
/// A part that decodes to [`DECODE_BLOCKING_FROM`] or more runs on a
/// blocking thread. The stream holds a pool connection meanwhile, so only
/// the first such part of a whole `get_parents` call may wait for a CPU step
/// permit, and for at most [`SOON`](leep_core::cpu_step::SOON): the call
/// passes the same `waited` to each of its queries. Later parts take a free
/// permit or run without one; the permits only keep the load down.
///
/// With `defer`, a row naming a dictionary the codec has not loaded is not
/// decoded but returned, still encoded: loading a dictionary takes a
/// connection, and the stream may hold the last one in the pool.
async fn parents_from_rows<S>(
    codec: &Arc<codec::Codec>,
    mut rows: S,
    defer: bool,
    waited: &mut bool,
    found: &mut Parents,
) -> Result<Vec<Row>>
where
    S: futures_util::Stream<Item = Result<Row>> + Unpin,
{
    use futures_util::StreamExt;
    let mut later = Vec::new();
    let mut part: Vec<Row> = Vec::new();
    let mut size = 0usize;
    while let Some(row) = rows.next().await {
        let row = row?;
        if defer && codec.missing([row.1.as_slice()]).is_some() {
            later.push(row);
            continue;
        }
        let n = codec::decoded_len(&row.1);
        if size > 0 && size.saturating_add(n) > DECODE_PART {
            let full = std::mem::take(&mut part);
            parents_of_part(codec, full, size, waited, found).await?;
            size = 0;
        }
        size = size.saturating_add(n);
        part.push(row);
    }
    if !part.is_empty() {
        parents_of_part(codec, part, size, waited, found).await?;
    }
    Ok(later)
}

/// The parents of a part of rows that decodes to `size` bytes, here or on
/// a blocking thread; see [`parents_from_rows`] for the permit.
async fn parents_of_part(
    codec: &Arc<codec::Codec>,
    part: Vec<Row>,
    size: usize,
    waited: &mut bool,
    found: &mut Parents,
) -> Result<()> {
    if size < DECODE_BLOCKING_FROM {
        return parents_of_rows(codec, part, found);
    }
    let permits = leep_core::cpu_step::permits();
    let permit = if std::mem::replace(waited, true) {
        permits.try_acquire_owned().ok()
    } else {
        let soon = leep_core::cpu_step::SOON;
        tokio::time::timeout(soon, permits.acquire_owned())
            .await
            .ok()
            .and_then(|p| p.ok())
    };
    let codec = codec.clone();
    let got = tokio::task::spawn_blocking(move || {
        let _permit = permit;
        let mut got = Parents::with_capacity(part.len());
        parents_of_rows(&codec, part, &mut got).map(|()| got)
    })
    .await
    .map_err(|e| Error::Other(format!("decoding changesets: {e}")))??;
    found.extend(got);
    Ok(())
}

/// Decode and check each of `rows`, keeping only its parents.
fn parents_of_rows(codec: &codec::Codec, rows: Vec<Row>, found: &mut Parents) -> Result<()> {
    for (id, data) in rows {
        let id = to_id(&id)?;
        found.insert(id, codec.decode_checked(&id, &data)?.parents);
    }
    Ok(())
}

/// The parents for `ids`, in their order; see [`in_request_order`].
fn parents_in_request_order(
    ids: &[leep_core::ChangesetId],
    found: &Parents,
) -> Vec<Option<Vec<leep_core::ChangesetId>>> {
    ids.iter().map(|id| found.get(id).cloned()).collect()
}

/// Held bytes ([`leep_core::heap_size::changeset_held`]) per byte sent of
/// the changesets a store has read within a budget, in sixteenths. A cut
/// read sends rows up to the budget divided by this, so on a store of
/// compressed rows it does not send many times what the caller keeps.
#[derive(Debug)]
pub(crate) struct HeldPerSent(std::sync::atomic::AtomicU64);

/// Sixteenths in one.
const RATIO_ONE: u64 = 16;

/// The first guess, before a store has read anything: plain rows of
/// ordinary changesets hold about this many times their size.
const RATIO_FIRST: u64 = 3 * RATIO_ONE;

/// Largest ratio taken, so a cut never falls to nothing on a misread.
const RATIO_MAX: u64 = 1024 * RATIO_ONE;

impl Default for HeldPerSent {
    fn default() -> Self {
        HeldPerSent(std::sync::atomic::AtomicU64::new(RATIO_FIRST))
    }
}

impl HeldPerSent {
    /// Bytes the server may send for `budget` held bytes. Scaled before it
    /// is divided, so only a budget below the ratio itself gives nothing,
    /// not every one below sixteen times it.
    pub(crate) fn cut(&self, budget: usize) -> i64 {
        let r = self.0.load(std::sync::atomic::Ordering::Relaxed).max(1);
        let sent = budget as u128 * RATIO_ONE as u128 / r as u128;
        i64::try_from(sent).unwrap_or(i64::MAX)
    }

    /// Take a read's own ratio into the estimate, weighted as much as all
    /// earlier ones: a walk's rows are much alike, so the second read of a
    /// walk is already near.
    fn observe(&self, held: usize, sent: usize) {
        if sent == 0 {
            return;
        }
        let seen = (held as u128 * RATIO_ONE as u128 / sent as u128)
            .clamp(RATIO_ONE as u128, RATIO_MAX as u128) as u64;
        let _ = self.0.fetch_update(
            std::sync::atomic::Ordering::Relaxed,
            std::sync::atomic::Ordering::Relaxed,
            |old| Some((old + seen) / 2),
        );
    }

    /// For tests: a cut `ratio` sixteenths tighter than the budget.
    #[cfg(test)]
    pub(crate) fn set(&self, ratio: u64) {
        self.0.store(ratio, std::sync::atomic::Ordering::Relaxed);
    }
}

/// A row of a cut read, at its position in the request (from 0): the
/// stored data at the first position of a stored id, `None` at any other.
type CutRow = (usize, Option<Vec<u8>>);

/// The distinct ids of a cut read, in the order they first appear, and for
/// each requested position the index of its id among them. The server reads
/// each id once and cuts on these.
fn first_seen(ids: &[leep_core::ChangesetId]) -> (Vec<&[u8]>, Vec<usize>) {
    let mut index: std::collections::HashMap<&[u8], usize> =
        std::collections::HashMap::with_capacity(ids.len());
    let mut keys = Vec::new();
    let at = ids
        .iter()
        .map(|id| {
            let k = id.0.as_bytes().as_slice();
            *index.entry(k).or_insert_with(|| {
                keys.push(k);
                keys.len() - 1
            })
        })
        .collect();
    (keys, at)
}

/// The rows of a cut read of distinct ids (`(i, data)`, every index from 0
/// up to where the server stopped) as the [`CutRow`]s of the request:
/// positions up to the first whose id the server did not reach, with the
/// data at each id's first position.
fn rows_by_position(at: &[usize], got: Vec<(usize, Option<Vec<u8>>)>) -> Result<Vec<CutRow>> {
    if got.iter().enumerate().any(|(i, r)| r.0 != i) {
        return Err(Error::Storage(
            "a cut changeset read skipped a position".into(),
        ));
    }
    let reached = got.len();
    let mut data: Vec<Option<Vec<u8>>> = got.into_iter().map(|r| r.1).collect();
    Ok(at
        .iter()
        .take_while(|&&u| u < reached)
        .enumerate()
        .map(|(pos, &u)| (pos, data[u].take()))
        .collect())
}

/// Decoded bytes of the smallest part [`within_from_rows`] decodes on a
/// thread of its own.
const WITHIN_PART: usize = 256 << 10;

/// Answer [`get_changesets_within`](leep_core::MetaStore::get_changesets_within)
/// from the rows of a cut read. The rows are every position up to where
/// the server cut, so their count says where it stopped, and an id it did
/// not reach is never answered `None`. The answer ends after the changeset
/// that takes the held total to `budget`.
async fn within_from_rows(
    codec: &Arc<codec::Codec>,
    ratio: &HeldPerSent,
    ids: &[leep_core::ChangesetId],
    rows: Vec<CutRow>,
    budget: usize,
) -> Result<Vec<Option<leep_core::Changeset>>> {
    Ok(within_decoding(codec, ratio, ids, rows, budget).await?.0)
}

/// [`within_from_rows`], with the held bytes of every changeset it
/// decoded, also those past where the answer ends.
///
/// Decoding stops at the budget, so rows that hold far more than the ratio
/// guessed cost at most twice the budget and one changeset per part running
/// at once, not the whole reply. A read that decodes to
/// [`DECODE_BLOCKING_FROM`] or more is split into parts of at least about
/// [`WITHIN_PART`] and at most about [`DECODE_PART`], decoded side by side
/// on the CPU step permits free at the time but one, and at least one; more
/// parts than that run in turn. A walk that holds little has one read out
/// at a time, and decoding is most of what it waits for, while the permit
/// left over and the bounded part keep other work from waiting long behind
/// one log page. A part stops when its own rows hold the budget, or when
/// all parts together hold twice it; after the second the answer ends at
/// the first row not decoded, which a cut read may do. Once the parts
/// returned, in order, hold the budget or one stopped short, no further
/// part is started; those already decoding finish, and what they decoded
/// is dropped.
async fn within_decoding(
    codec: &Arc<codec::Codec>,
    ratio: &HeldPerSent,
    ids: &[leep_core::ChangesetId],
    mut rows: Vec<CutRow>,
    budget: usize,
) -> Result<(Vec<Option<leep_core::Changeset>>, usize)> {
    if rows.iter().enumerate().any(|(i, r)| r.0 != i) || rows.len() > ids.len() {
        return Err(Error::Storage(
            "a cut changeset read skipped a position".into(),
        ));
    }
    if !ids.is_empty() && rows.is_empty() {
        return Err(Error::Storage(
            "a cut changeset read answered nothing".into(),
        ));
    }
    let sent_at: Vec<bool> = rows.iter().map(|r| r.1.is_some()).collect();
    let sent: Vec<(usize, leep_core::ChangesetId, Vec<u8>)> = rows
        .iter_mut()
        .filter_map(|r| r.1.take().map(|d| (r.0, ids[r.0], d)))
        .collect();
    let total = sent
        .iter()
        .map(|r| codec::decoded_len(&r.2))
        .fold(0usize, usize::saturating_add);
    let count = Arc::new(std::sync::atomic::AtomicUsize::new(0));
    let decoded = if total < DECODE_BLOCKING_FROM {
        decode_within(codec, sent, &count, budget, true)?
    } else {
        use futures_util::{StreamExt, TryStreamExt};
        let free = leep_core::cpu_step::permits().available_permits();
        let (n, side) = within_parts(total, free);
        let parts = split_by_decoded(sent, n, total);
        let lens: Vec<usize> = parts.iter().map(Vec::len).collect();
        let steps = parts.into_iter().enumerate().map(|(i, part)| {
            let (codec, count) = (codec.clone(), count.clone());
            leep_core::cpu_step::run_soon("decoding changesets", move || {
                decode_within(&codec, part, &count, budget, i == 0)
            })
        });
        let mut done = futures_util::stream::iter(steps).buffered(side);
        let (mut all, mut held) = (Vec::new(), 0usize);
        for len in lens {
            let Some(got) = done.try_next().await? else {
                break;
            };
            let got = got?;
            let whole = got.len() == len;
            held = got.iter().fold(held, |n, r| n.saturating_add(r.2));
            all.extend(got);
            // The parts come in order: once those here hold the budget, or
            // one stopped short, the answer ends in them, and the rest do
            // not wait for a permit to decode what it leaves out.
            if held >= budget || !whole {
                break;
            }
        }
        all
    };
    let (mut seen_held, mut seen_sent) = (0usize, 0usize);
    let mut at: Vec<Option<(leep_core::Changeset, usize)>> =
        (0..rows.len()).map(|_| None).collect();
    for (pos, cs, size, len) in decoded {
        seen_held += size;
        seen_sent += len;
        at[pos] = Some((cs, size));
    }
    ratio.observe(seen_held, seen_sent);
    // A repeated id is sent at its first position only.
    let mut first: std::collections::HashMap<leep_core::ChangesetId, usize> =
        std::collections::HashMap::new();
    let mut out = Vec::with_capacity(rows.len());
    let mut held = 0usize;
    for (i, slot) in at.into_iter().enumerate() {
        let slot = match slot {
            Some(s) => {
                first.entry(ids[i]).or_insert(i);
                Some(s)
            }
            // Sent but not decoded: decoding stopped before it.
            None if sent_at[i] => break,
            None => first.get(&ids[i]).and_then(|&p| {
                let cs: &Option<leep_core::Changeset> = &out[p];
                cs.clone().map(|c| {
                    let n = leep_core::heap_size::changeset_held(&c);
                    (c, n)
                })
            }),
        };
        held = held.saturating_add(slot.as_ref().map_or(0, |s| s.1));
        out.push(slot.map(|s| s.0));
        if held >= budget {
            break;
        }
    }
    Ok((out, seen_held))
}

/// How many parts a read that decodes to `total` bytes is split into, and
/// how many of them run at once, with `free` CPU step permits free.
fn within_parts(total: usize, free: usize) -> (usize, usize) {
    let side = free.saturating_sub(1).max(1);
    let n = (total / WITHIN_PART)
        .clamp(1, side)
        .max(total.div_ceil(DECODE_PART));
    (n, side)
}

/// `rows` in order, in at most `n` parts of about equal decoded bytes
/// (`total` in all), each row in the part where its first byte falls; the
/// first part holds the first row.
fn split_by_decoded<T>(
    rows: Vec<(usize, T, Vec<u8>)>,
    n: usize,
    total: usize,
) -> Vec<Vec<(usize, T, Vec<u8>)>> {
    let n = n.max(1);
    let mut parts: Vec<Vec<(usize, T, Vec<u8>)>> = (0..n).map(|_| Vec::new()).collect();
    let mut before = 0usize;
    for row in rows {
        let k = (before as u128 * n as u128 / total.max(1) as u128) as usize;
        before = before.saturating_add(codec::decoded_len(&row.2));
        parts[k.min(n - 1)].push(row);
    }
    parts.retain(|p| !p.is_empty());
    parts
}

/// Decode and check rows in order, with each changeset's held size and
/// length as sent, until the part's own rows hold `budget` (any later row
/// is past where the answer ends) or `count`, shared by the parts of one
/// read, holds twice it. The first part always decodes its first row, so
/// a read answers at least one changeset.
fn decode_within(
    codec: &codec::Codec,
    rows: Vec<(usize, leep_core::ChangesetId, Vec<u8>)>,
    count: &std::sync::atomic::AtomicUsize,
    budget: usize,
    first: bool,
) -> Result<Vec<(usize, leep_core::Changeset, usize, usize)>> {
    use std::sync::atomic::Ordering::Relaxed;
    let mut out = Vec::new();
    let mut own = 0usize;
    for (i, (pos, id, data)) in rows.into_iter().enumerate() {
        if !(first && i == 0) && (own >= budget || count.load(Relaxed) >= budget.saturating_mul(2))
        {
            break;
        }
        let cs = codec.decode_checked(&id, &data)?;
        let size = leep_core::heap_size::changeset_held(&cs);
        own = own.saturating_add(size);
        count.fetch_add(size, Relaxed);
        out.push((pos, cs, size, data.len()));
    }
    Ok(out)
}

/// Answer a batched derived read in request order from `(key, value)` rows.
fn values_in_order(
    keys: &[leep_core::Hash],
    rows: impl Iterator<Item = (Vec<u8>, Vec<u8>)>,
) -> Vec<Option<bytes::Bytes>> {
    let found: std::collections::HashMap<Vec<u8>, bytes::Bytes> =
        rows.map(|(k, v)| (k, bytes::Bytes::from(v))).collect();
    keys.iter()
        .map(|k| found.get(k.as_bytes().as_slice()).cloned())
        .collect()
}

/// The rows of a batched derived write as three columns, keeping only the
/// last row for each `(kind, key)`: that is what writing them in order leaves,
/// and Postgres refuses to update one row twice in a statement.
fn derived_columns(rows: &[leep_core::DerivedRow]) -> (Vec<&str>, Vec<&[u8]>, Vec<&[u8]>) {
    let mut seen = std::collections::HashSet::new();
    let mut last: Vec<&leep_core::DerivedRow> = rows
        .iter()
        .rev()
        .filter(|r| seen.insert((r.kind.as_str(), r.key)))
        .collect();
    last.reverse();
    (
        last.iter().map(|r| r.kind.as_str()).collect(),
        last.iter().map(|r| r.key.as_bytes().as_slice()).collect(),
        last.iter().map(|r| r.value.as_ref()).collect(),
    )
}

/// The `land_id` and `land_changeset` columns of a move's log entry
/// (ADR 0057).
fn land_columns(ctx: &leep_core::RefUpdateContext) -> (Option<Vec<u8>>, Option<Vec<u8>>) {
    match &ctx.land {
        Some(l) => (
            Some(l.id.as_bytes().to_vec()),
            Some(l.changeset.0 .0.to_vec()),
        ),
        None => (None, None),
    }
}

/// The error of a ref log insert: one that hit `ref_log_land_id` recorded a
/// land id twice for the ref, which the contract makes `Conflict`.
fn log_insert_error(name: &str, e: sqlx::Error) -> Error {
    if e.as_database_error()
        .is_some_and(|d| d.is_unique_violation())
    {
        return Error::Conflict(format!(
            "a land id of this move is already recorded for ref {name:?}"
        ));
    }
    storage(e)
}

/// [`log_insert_error`] for Postgres, through [`pg_storage`].
fn pg_log_insert_error(name: &str, e: sqlx::Error) -> Error {
    if unreachable(&e) {
        return pg_storage(e);
    }
    log_insert_error(name, e)
}

/// `(land_id, land_changeset, new_target, seq)` as selected by `find_lands`.
type LandRow = (Vec<u8>, Option<Vec<u8>>, Option<Vec<u8>>, i64);

/// Answer `find_lands` in request order.
fn lands_in_order(
    ids: &[leep_core::LandId],
    rows: Vec<LandRow>,
) -> Result<Vec<Option<leep_core::LandRecord>>> {
    let mut found = std::collections::HashMap::new();
    for (id, cs, new, seq) in rows {
        let (Some(cs), Some(new)) = (cs, new) else {
            return Err(storage("ref log row has a land id but no changesets"));
        };
        found.insert(
            id,
            leep_core::LandRecord {
                changeset: to_id(&cs)?,
                landed: to_id(&new)?,
                seq: u64::try_from(seq).map_err(|_| storage("negative ref log seq in db"))?,
            },
        );
    }
    Ok(ids
        .iter()
        .map(|id| found.get(id.as_bytes()).copied())
        .collect())
}

/// The row layout both backends select from `ref_log`.
type LogRow = (
    i64,
    String,
    Option<Vec<u8>>,
    Option<Vec<u8>>,
    i64,
    Option<String>,
    String,
    Option<String>,
    Option<Vec<u8>>,
    Option<Vec<u8>>,
);

fn log_entry(row: LogRow) -> Result<leep_core::RefLogEntry> {
    let (seq, name, old, new, time, actor, operation, message, land_id, land_changeset) = row;
    Ok(leep_core::RefLogEntry {
        seq: u64::try_from(seq).map_err(|_| storage("negative ref log seq in db"))?,
        name,
        old: old.map(|b| to_id(&b)).transpose()?,
        new: new.map(|b| to_id(&b)).transpose()?,
        time,
        actor,
        operation,
        message,
        land_id: land_id
            .map(|b| leep_core::LandId::from_bytes(&b))
            .transpose()
            .map_err(|_| storage("bad land id in ref log"))?,
        land_changeset: land_changeset.map(|b| to_id(&b)).transpose()?,
    })
}

#[cfg(test)]
mod compact_tests;
#[cfg(test)]
mod dropped_calls_tests;
#[cfg(test)]
#[allow(clippy::disallowed_methods)]
mod migrate_tests;
#[cfg(test)]
mod snapshot_tests;
#[cfg(test)]
mod sqlite_rolled_back_tests;
#[cfg(test)]
#[allow(clippy::disallowed_methods)]
mod tests;
