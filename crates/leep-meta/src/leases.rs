//! Leases on Postgres and SQLite (ADR 0056): one table for every kind of
//! work a server can hold (`scope`), keyed by scope, repository, name and
//! shard. Each call is one conditional statement (plus a read of the row it
//! settled), so two servers claiming a lease at once cannot both get it,
//! and a live lease of another holder is never taken. Postgres judges time
//! by its own clock; SQLite serves the processes of one host, so the process
//! clock is the store's.

use std::future::Future;
use std::time::Duration;

use leep_core::store::lease_remaining_ms;
use leep_core::{Error, Lease, LeaseClaim, LeaseKey, LeaseTiming, Result};
use sqlx::{AssertSqlSafe, PgPool, Row, SqlitePool};

use sqlx::pool::PoolConnection;
use sqlx::{Connection, PgConnection, Postgres, Transaction};

use crate::sqlite::begin_deferred;
use crate::{pg_storage, storage};

/// The longest a Postgres lease call may take once it has a connection,
/// bounded here because a limit set in Postgres does not cover time the
/// database never sees (a statement on its way, an answer on its way back).
/// Far above the lease TTL: an answer that late is of no use, and a slow
/// but answering database should not see its connections closed.
pub(crate) const LEASE_CALL_LIMIT: Duration = Duration::from_secs(5);

/// How long a lease call waits for a connection of the lease pool, opening
/// one included. The pool's connections are used for milliseconds at a time,
/// so a longer wait means they are stuck, and a lease call that waits longer
/// than the TTL is of no use.
pub(crate) const LEASE_POOL_WAIT: Duration = Duration::from_secs(2);

/// Run one lease call on a connection of `pool`, within
/// [`LEASE_CALL_LIMIT`] once it has the connection. A call that runs out of
/// time fails as the database's; nothing relies on it having done nothing,
/// since a claim is judged by the store and a holder acts on its lease only
/// through a ref's CAS, which checks nothing of the lease.
async fn bounded<T, F>(pool: &PgPool, call: impl FnOnce(CallConn) -> F) -> Result<T>
where
    F: Future<Output = (CallConn, Result<T>)>,
{
    let conn = CallConn {
        conn: Some(pool.acquire().await.map_err(pg_storage)?),
        transaction: false,
    };
    match tokio::time::timeout(LEASE_CALL_LIMIT, call(conn)).await {
        Ok((conn, r)) => {
            if r.is_ok() {
                conn.released();
            }
            r
        }
        Err(_) => {
            metrics::counter!("leep_meta_lease_calls_cut_total").increment(1);
            Err(Error::DatabaseUnavailable(format!(
                "a lease call got no answer from the database within {}s",
                LEASE_CALL_LIMIT.as_secs()
            )))
        }
    }
}

/// A lease pool connection in use by one call. Dropped before the call
/// finished (cut off by the limit, failed, or its caller gone), it goes back
/// to the pool only if it answers a ping within [`LEASE_CALL_LIMIT`], and is
/// closed otherwise: sqlx tests a connection on its way back to the pool
/// with no time limit of its own, and the lease pool has two. One whose call
/// began a transaction is closed: it may be inside one sqlx does not know
/// of (`transaction.rs`).
struct CallConn {
    conn: Option<PoolConnection<Postgres>>,
    transaction: bool,
}

impl CallConn {
    fn conn(&mut self) -> &mut PgConnection {
        self.conn.as_mut().expect("taken only when it ends")
    }

    /// The call finished: the pool gets the connection back as usual.
    fn released(mut self) {
        drop(self.conn.take());
    }
}

impl Drop for CallConn {
    fn drop(&mut self) {
        let Some(mut conn) = self.conn.take() else {
            return;
        };
        let rt = match tokio::runtime::Handle::try_current() {
            Ok(rt) if !self.transaction => rt,
            _ => {
                conn.close_on_drop();
                return;
            }
        };
        rt.spawn(async move {
            // A ping first reads whatever answers the cut call still owes.
            let answered = tokio::time::timeout(LEASE_CALL_LIMIT, conn.ping()).await;
            if !matches!(answered, Ok(Ok(()))) {
                conn.close_on_drop();
            }
        });
    }
}

/// A transaction on a lease call's connection. [`crate::transaction::begin`]
/// is not needed here: a call dropped from here on closes its connection,
/// which ends whatever transaction it had.
#[allow(clippy::disallowed_methods)]
async fn begin_on(c: &mut CallConn) -> sqlx::Result<Transaction<'_, Postgres>> {
    c.transaction = true;
    Transaction::begin(c.conn(), None).await
}

fn ms(d: Duration) -> i64 {
    i64::try_from(d.as_millis()).unwrap_or(i64::MAX)
}

fn epoch(e: u64) -> i64 {
    i64::try_from(e).unwrap_or(i64::MAX)
}

fn lease(key: &LeaseKey, row: &impl LeaseRow, now: i64, timing: LeaseTiming) -> Lease {
    Lease {
        key: key.clone(),
        holder: row.holder(),
        address: row.address(),
        protocol: u32::try_from(row.protocol()).unwrap_or(0),
        meta: row.meta(),
        epoch: u64::try_from(row.epoch()).unwrap_or(0),
        remaining: Duration::from_millis(lease_remaining_ms(
            now,
            row.renewed_at(),
            row.expires_at(),
            timing,
        ) as u64),
    }
}

trait LeaseRow {
    fn holder(&self) -> String;
    fn address(&self) -> String;
    fn protocol(&self) -> i64;
    fn meta(&self) -> String;
    fn epoch(&self) -> i64;
    fn renewed_at(&self) -> i64;
    fn expires_at(&self) -> i64;
}

macro_rules! lease_row {
    ($row:ty, $int:ty) => {
        impl LeaseRow for $row {
            fn holder(&self) -> String {
                self.get("holder")
            }
            fn address(&self) -> String {
                self.get("address")
            }
            fn protocol(&self) -> i64 {
                i64::from(self.get::<$int, _>("protocol"))
            }
            fn meta(&self) -> String {
                self.get("meta")
            }
            fn epoch(&self) -> i64 {
                self.get("epoch")
            }
            fn renewed_at(&self) -> i64 {
                self.get("renewed_at")
            }
            fn expires_at(&self) -> i64 {
                self.get("expires_at")
            }
        }
    };
}
lease_row!(sqlx::postgres::PgRow, i32);
lease_row!(sqlx::sqlite::SqliteRow, i64);

const PG_NOW: &str = "(EXTRACT(EPOCH FROM clock_timestamp()) * 1000)::BIGINT";
const COLUMNS: &str = "holder, address, protocol, meta, epoch, renewed_at, expires_at";

pub(crate) async fn pg_get(
    pool: &PgPool,
    key: &LeaseKey,
    timing: LeaseTiming,
) -> Result<Option<Lease>> {
    bounded(pool, |mut c| async move {
        let r = get_on(&mut c, key, timing).await;
        (c, r)
    })
    .await
}

async fn get_on(c: &mut CallConn, key: &LeaseKey, timing: LeaseTiming) -> Result<Option<Lease>> {
    let row = sqlx::query(AssertSqlSafe(format!(
        "SELECT {COLUMNS}, {PG_NOW} AS now FROM leases \
         WHERE scope = $1 AND repo_id = $2 AND name = $3 AND shard = $4"
    )))
    .bind(&key.scope)
    .bind(key.repo_id)
    .bind(&key.name)
    .bind(key.shard)
    .fetch_optional(c.conn())
    .await
    .map_err(pg_storage)?;
    Ok(row.map(|r| lease(key, &r, r.get("now"), timing)))
}

/// The claim and the read of the row it settled share one transaction and
/// one `now`, as in the memory store: `remaining` is counted from the
/// instant the claim stamped, not from a later read. Read by a separate
/// statement, a commit slowed by load past `stale_after` reported a lease
/// just taken as already free.
pub(crate) async fn pg_acquire(
    pool: &PgPool,
    claim: &LeaseClaim<'_>,
    timing: LeaseTiming,
) -> Result<Lease> {
    bounded(pool, |mut c| async move {
        let r = acquire_on(&mut c, claim, timing).await;
        (c, r)
    })
    .await
}

async fn acquire_on(
    c: &mut CallConn,
    claim: &LeaseClaim<'_>,
    timing: LeaseTiming,
) -> Result<Lease> {
    let key = claim.key;
    let mut tx = begin_on(c).await.map_err(pg_storage)?;
    // The data-modifying CTE runs whatever the outer query reads. The row is
    // locked from here to the commit, whether or not the claim updated it,
    // so the read below sees the version the claim judged.
    let now: i64 = sqlx::query_scalar(AssertSqlSafe(format!(
        "WITH now AS (SELECT {PG_NOW} AS ms), claim AS ( \
         INSERT INTO leases AS l (scope, repo_id, name, shard, {COLUMNS}) \
         SELECT $1, $2, $3, $4, $5, $6, $7, $8, 1, now.ms, now.ms + $9 FROM now \
         ON CONFLICT (scope, repo_id, name, shard) DO UPDATE SET \
           epoch = CASE WHEN l.holder = EXCLUDED.holder THEN l.epoch ELSE l.epoch + 1 END, \
           holder = EXCLUDED.holder, address = EXCLUDED.address, \
           protocol = EXCLUDED.protocol, meta = EXCLUDED.meta, \
           renewed_at = EXCLUDED.renewed_at, expires_at = EXCLUDED.expires_at \
         WHERE l.holder = EXCLUDED.holder OR l.expires_at <= EXCLUDED.renewed_at \
           OR l.renewed_at + $10 <= EXCLUDED.renewed_at) \
         SELECT ms FROM now"
    )))
    .bind(&key.scope)
    .bind(key.repo_id)
    .bind(&key.name)
    .bind(key.shard)
    .bind(claim.holder)
    .bind(claim.address)
    .bind(i32::try_from(claim.protocol).unwrap_or(i32::MAX))
    .bind(claim.meta)
    .bind(ms(timing.ttl))
    .bind(ms(timing.stale_after))
    .fetch_one(&mut *tx)
    .await
    .map_err(pg_storage)?;
    let row = sqlx::query(AssertSqlSafe(format!(
        "SELECT {COLUMNS} FROM leases \
         WHERE scope = $1 AND repo_id = $2 AND name = $3 AND shard = $4"
    )))
    .bind(&key.scope)
    .bind(key.repo_id)
    .bind(&key.name)
    .bind(key.shard)
    .fetch_optional(&mut *tx)
    .await
    .map_err(pg_storage)?
    .ok_or_else(|| pg_storage("lease vanished after it was claimed"))?;
    tx.commit().await.map_err(pg_storage)?;
    Ok(lease(key, &row, now, timing))
}

pub(crate) async fn pg_renew(
    pool: &PgPool,
    holder: &str,
    held: &[(LeaseKey, u64)],
    timing: LeaseTiming,
) -> Result<Vec<Option<Duration>>> {
    if held.is_empty() {
        return Ok(Vec::new());
    }
    bounded(pool, |mut c| async move {
        let r = renew_on(&mut c, holder, held, timing).await;
        (c, r)
    })
    .await
}

async fn renew_on(
    c: &mut CallConn,
    holder: &str,
    held: &[(LeaseKey, u64)],
    timing: LeaseTiming,
) -> Result<Vec<Option<Duration>>> {
    let scopes: Vec<&str> = held.iter().map(|(k, _)| k.scope.as_str()).collect();
    let repos: Vec<i64> = held.iter().map(|(k, _)| k.repo_id).collect();
    let names: Vec<&str> = held.iter().map(|(k, _)| k.name.as_str()).collect();
    let shards: Vec<i32> = held.iter().map(|(k, _)| k.shard).collect();
    let epochs: Vec<i64> = held.iter().map(|(_, e)| epoch(*e)).collect();
    let rows = sqlx::query(AssertSqlSafe(format!(
        "WITH now AS (SELECT {PG_NOW} AS ms), \
              want AS (SELECT * FROM UNNEST($2::TEXT[], $3::BIGINT[], $4::TEXT[], \
                       $5::INTEGER[], $6::BIGINT[]) AS w(scope, repo_id, name, shard, epoch)) \
         UPDATE leases AS l SET renewed_at = now.ms, expires_at = now.ms + $7 \
         FROM now, want \
         WHERE l.holder = $1 AND l.scope = want.scope AND l.repo_id = want.repo_id \
           AND l.name = want.name AND l.shard = want.shard AND l.epoch = want.epoch \
         RETURNING l.scope, l.repo_id, l.name, l.shard, l.holder, l.address, l.protocol, \
           l.meta, l.epoch, l.renewed_at, l.expires_at, now.ms AS now"
    )))
    .bind(holder)
    .bind(&scopes)
    .bind(&repos)
    .bind(&names)
    .bind(&shards)
    .bind(&epochs)
    .bind(ms(timing.ttl))
    .fetch_all(c.conn())
    .await
    .map_err(pg_storage)?;
    let mut out = vec![None; held.len()];
    for r in &rows {
        let key = LeaseKey {
            scope: r.get("scope"),
            repo_id: r.get("repo_id"),
            name: r.get("name"),
            shard: r.get("shard"),
        };
        if let Some(i) = held.iter().position(|(k, _)| *k == key) {
            out[i] = Some(lease(&key, r, r.get("now"), timing).remaining);
        }
    }
    Ok(out)
}

pub(crate) async fn pg_release(
    pool: &PgPool,
    key: &LeaseKey,
    holder: &str,
    e: u64,
) -> Result<bool> {
    bounded(pool, |mut c| async move {
        let r = release_on(&mut c, key, holder, e).await;
        (c, r)
    })
    .await
}

async fn release_on(c: &mut CallConn, key: &LeaseKey, holder: &str, e: u64) -> Result<bool> {
    let done = sqlx::query(
        "UPDATE leases SET renewed_at = 0, expires_at = 0 \
         WHERE scope = $1 AND repo_id = $2 AND name = $3 AND shard = $4 \
           AND holder = $5 AND epoch = $6",
    )
    .bind(&key.scope)
    .bind(key.repo_id)
    .bind(&key.name)
    .bind(key.shard)
    .bind(holder)
    .bind(epoch(e))
    .execute(c.conn())
    .await
    .map_err(pg_storage)?;
    Ok(done.rows_affected() == 1)
}

fn now_ms() -> i64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |d| d.as_millis() as i64)
}

pub(crate) async fn sqlite_get(
    pool: &SqlitePool,
    key: &LeaseKey,
    timing: LeaseTiming,
) -> Result<Option<Lease>> {
    let row = sqlx::query(AssertSqlSafe(format!(
        "SELECT {COLUMNS} FROM leases \
         WHERE scope = ? AND repo_id = ? AND name = ? AND shard = ?"
    )))
    .bind(&key.scope)
    .bind(key.repo_id)
    .bind(&key.name)
    .bind(key.shard)
    .fetch_optional(pool)
    .await
    .map_err(storage)?;
    Ok(row.map(|r| lease(key, &r, now_ms(), timing)))
}

pub(crate) async fn sqlite_acquire(
    pool: &SqlitePool,
    claim: &LeaseClaim<'_>,
    timing: LeaseTiming,
) -> Result<Lease> {
    let key = claim.key;
    let now = now_ms();
    // One transaction and one `now` for the claim and its read, as on
    // Postgres: `remaining` counts from the claim's own stamp.
    let mut tx = begin_deferred(pool).await.map_err(storage)?;
    sqlx::query(AssertSqlSafe(format!(
        "INSERT INTO leases (scope, repo_id, name, shard, {COLUMNS}) \
         VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, 1, ?9, ?9 + ?10) \
         ON CONFLICT (scope, repo_id, name, shard) DO UPDATE SET \
           epoch = CASE WHEN leases.holder = excluded.holder \
                   THEN leases.epoch ELSE leases.epoch + 1 END, \
           holder = excluded.holder, address = excluded.address, \
           protocol = excluded.protocol, meta = excluded.meta, \
           renewed_at = excluded.renewed_at, expires_at = excluded.expires_at \
         WHERE leases.holder = excluded.holder \
           OR leases.expires_at <= excluded.renewed_at \
           OR leases.renewed_at + ?11 <= excluded.renewed_at"
    )))
    .bind(&key.scope)
    .bind(key.repo_id)
    .bind(&key.name)
    .bind(key.shard)
    .bind(claim.holder)
    .bind(claim.address)
    .bind(i64::from(claim.protocol))
    .bind(claim.meta)
    .bind(now)
    .bind(ms(timing.ttl))
    .bind(ms(timing.stale_after))
    .execute(&mut *tx)
    .await
    .map_err(storage)?;
    let row = sqlx::query(AssertSqlSafe(format!(
        "SELECT {COLUMNS} FROM leases \
         WHERE scope = ? AND repo_id = ? AND name = ? AND shard = ?"
    )))
    .bind(&key.scope)
    .bind(key.repo_id)
    .bind(&key.name)
    .bind(key.shard)
    .fetch_optional(&mut *tx)
    .await
    .map_err(storage)?
    .ok_or_else(|| storage("lease vanished after it was claimed"))?;
    tx.commit().await.map_err(storage)?;
    Ok(lease(key, &row, now, timing))
}

pub(crate) async fn sqlite_renew(
    pool: &SqlitePool,
    holder: &str,
    held: &[(LeaseKey, u64)],
    timing: LeaseTiming,
) -> Result<Vec<Option<Duration>>> {
    let now = now_ms();
    let mut tx = begin_deferred(pool).await.map_err(storage)?;
    let mut out = Vec::with_capacity(held.len());
    for (key, e) in held {
        let done = sqlx::query(
            "UPDATE leases SET renewed_at = ?1, expires_at = ?1 + ?2 \
             WHERE scope = ?3 AND repo_id = ?4 AND name = ?5 AND shard = ?6 \
               AND holder = ?7 AND epoch = ?8",
        )
        .bind(now)
        .bind(ms(timing.ttl))
        .bind(&key.scope)
        .bind(key.repo_id)
        .bind(&key.name)
        .bind(key.shard)
        .bind(holder)
        .bind(epoch(*e))
        .execute(&mut *tx)
        .await
        .map_err(storage)?;
        out.push((done.rows_affected() == 1).then(|| {
            Duration::from_millis(lease_remaining_ms(
                now,
                now,
                now.saturating_add(ms(timing.ttl)),
                timing,
            ) as u64)
        }));
    }
    tx.commit().await.map_err(storage)?;
    Ok(out)
}

pub(crate) async fn sqlite_release(
    pool: &SqlitePool,
    key: &LeaseKey,
    holder: &str,
    e: u64,
) -> Result<bool> {
    let done = sqlx::query(
        "UPDATE leases SET renewed_at = 0, expires_at = 0 \
         WHERE scope = ? AND repo_id = ? AND name = ? AND shard = ? \
           AND holder = ? AND epoch = ?",
    )
    .bind(&key.scope)
    .bind(key.repo_id)
    .bind(&key.name)
    .bind(key.shard)
    .bind(holder)
    .bind(epoch(e))
    .execute(pool)
    .await
    .map_err(storage)?;
    Ok(done.rows_affected() == 1)
}
