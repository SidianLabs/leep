use std::collections::{BTreeMap, BTreeSet};
use std::str::FromStr;
use std::sync::Arc;

use async_trait::async_trait;
use bytes::Bytes;
use leep_core::prefix::IdPrefix;
use leep_core::review_request::{
    NewReviewRequest, ReviewRequest, ReviewRequestFilter, ReviewRequestState,
};
use leep_core::store::{check_derived_swaps, guard_name, unix_now, DerivedSwap, GUARDED_KINDS};
use leep_core::{
    check_land_key, check_ref_chain, Changeset, ChangesetId, DeleteStep, DerivedRow, Hash, LandId,
    LandRecord, MetaStore, RefLogEntry, RefStep, RefUpdateContext, Result, WriteGuard,
};
use sqlx::sqlite::{SqliteConnectOptions, SqliteJournalMode, SqlitePoolOptions};
use sqlx::{AssertSqlSafe, Connection as _, Row, SqliteConnection, SqlitePool};

use crate::codec::Codec;
use crate::drop::{self, nothing_left, Cursor, KEY_BATCH};
use crate::migrate::{self, AppliedMigration, Migration, MigrationReport, Session};
use crate::sqlite_writer::{put_rows, Writer};
use crate::{
    land_columns, lands_in_order, log_entry, log_insert_error, placeholders, storage, to_hash,
    to_id, unique, values_in_order, LandRow, LogRow, SchemaMode, BATCH_PARAMS,
};

/// The compiled migration list (ADR 0023). Append only.
pub const MIGRATIONS: &[Migration] = &[
    Migration {
        version: 1,
        name: "initial",
        sql: include_str!("../migrations/sqlite/0001_initial.sql"),
        satisfied_by: &["changesets", "refs", "derived", "ref_log", "ref_log_name"],
    },
    Migration {
        version: 2,
        name: "analyze_thresholds",
        sql: include_str!("../migrations/sqlite/0002_analyze_thresholds.sql"),
        satisfied_by: &[],
    },
    Migration {
        version: 3,
        name: "changeset_dicts",
        sql: include_str!("../migrations/sqlite/0003_changeset_dicts.sql"),
        satisfied_by: &[],
    },
    Migration {
        version: 4,
        name: "store_features",
        sql: include_str!("../migrations/sqlite/0004_store_features.sql"),
        satisfied_by: &[],
    },
    Migration {
        version: 5,
        name: "land_ids",
        sql: include_str!("../migrations/sqlite/0005_land_ids.sql"),
        satisfied_by: &[],
    },
    Migration {
        version: 6,
        name: "leases",
        sql: include_str!("../migrations/sqlite/0006_leases.sql"),
        satisfied_by: &[],
    },
    Migration {
        version: 7,
        name: "changeset_stored_at",
        sql: include_str!("../migrations/sqlite/0007_changeset_stored_at.sql"),
        satisfied_by: &[],
    },
    Migration {
        version: 8,
        name: "review_requests",
        sql: include_str!("../migrations/sqlite/0008_review_requests.sql"),
        satisfied_by: &[],
    },
    Migration {
        version: 9,
        name: "sessions",
        sql: include_str!("../migrations/sqlite/0009_sessions.sql"),
        satisfied_by: &[],
    },
    Migration {
        version: 10,
        name: "notes",
        sql: include_str!("../migrations/sqlite/0010_notes.sql"),
        satisfied_by: &[],
    },
    Migration {
        version: 11,
        name: "events",
        sql: include_str!("../migrations/sqlite/0011_events.sql"),
        satisfied_by: &[],
    },
    Migration {
        version: 12,
        name: "agent_identities",
        sql: include_str!("../migrations/sqlite/0012_agent_identities.sql"),
        satisfied_by: &[],
    },
    Migration {
        version: 13,
        name: "note_anchors",
        sql: include_str!("../migrations/sqlite/0013_note_anchors.sql"),
        satisfied_by: &[],
    },
];

pub struct SqliteMetaStore {
    pub(crate) pool: SqlitePool,
    /// This process's turns at the write lock, and joined commits.
    pub(crate) writer: Arc<Writer>,
    /// Changeset dictionaries (ADR 0053).
    /// Shared with the blocking threads that decode large rows.
    pub(crate) codec: Arc<Codec>,
    /// How much the changesets read within a budget hold per byte read.
    pub(crate) held_per_sent: Arc<crate::HeldPerSent>,
    /// Whether the schema has `changeset_dicts`: tests open stores with
    /// shorter migration lists.
    pub(crate) has_dicts: bool,
    /// Whether the schema has `store_features` (ADR 0055).
    pub(crate) has_features: bool,
    /// The `pool` label of statements in metrics: `data`, or `compact` for
    /// the automatic compaction's own store (ADR 0101).
    pub(crate) data_label: &'static str,
    /// Whether `changesets` has `stored_at` (ADR 0059).
    pub(crate) has_stored_at: bool,
    /// Whether the schema has the review request tables (ADR 0086).
    pub(crate) has_review_requests: bool,
    /// Sessions (ADR 0095), when the schema has their tables.
    pub(crate) coord: Option<std::sync::Arc<dyn leep_core::coord::CoordStore>>,
    /// Delegated identities (ADR 0112), from migration 0012.
    pub(crate) identities: Option<std::sync::Arc<dyn leep_core::agent::IdentityStore>>,
}

/// How every connection that may write is opened: with the collations the
/// write guards name (ADR 0128), which is how this process passes them.
pub(crate) fn connect_options(url: &str) -> Result<SqliteConnectOptions> {
    let mut opts = SqliteConnectOptions::from_str(&sqlite_url(url)).map_err(storage)?;
    for (_, name) in GUARDED_KINDS {
        opts = opts.collation(format!("leep_{name}"), |a, b| a.cmp(b));
    }
    Ok(opts)
}

/// `sqlite:///C:/path` (a Windows drive letter after the third slash, as
/// in a `file://` URL) becomes `sqlite://C:/path`: sqlx takes what follows
/// `sqlite://` as the file name, and `/C:/path` is no Windows path.
fn sqlite_url(url: &str) -> std::borrow::Cow<'_, str> {
    match url.strip_prefix("sqlite:///") {
        Some(rest)
            if rest.len() >= 3
                && rest.as_bytes()[0].is_ascii_alphabetic()
                && rest.as_bytes()[1] == b':'
                && matches!(rest.as_bytes()[2], b'/' | b'\\') =>
        {
            format!("sqlite://{rest}").into()
        }
        _ => url.into(),
    }
}

/// A transaction that takes the write lock at its first write.
///
/// SQLite rolls a transaction back by itself when a write or the commit fails
/// for want of room or on an I/O error, and sqlx goes on counting it. Its own
/// `begin` then opens a savepoint, whose commit commits nothing once an
/// earlier one's rollback has left a transaction open around it. So every
/// SQLite transaction starts here or with [`begin_immediate`] (`clippy.toml`
/// refuses sqlx's): given the statement, sqlx refuses such a connection, and
/// a commit that is answered is SQLite's own.
///
/// A write with `RETURNING` outside a transaction has to read its rows with
/// `fetch_all`: `fetch_one` stops at the first row and never sees that the
/// commit failed.
#[allow(clippy::disallowed_methods)]
pub(crate) async fn begin_deferred(
    pool: &SqlitePool,
) -> sqlx::Result<sqlx::Transaction<'static, sqlx::Sqlite>> {
    pool.begin_with("BEGIN").await
}

/// [`begin_deferred`], with the write lock taken at once.
#[allow(clippy::disallowed_methods)]
pub(crate) async fn begin_immediate(
    pool: &SqlitePool,
) -> sqlx::Result<sqlx::Transaction<'static, sqlx::Sqlite>> {
    pool.begin_with("BEGIN IMMEDIATE").await
}

/// Whether a connection that comes back to its pool is outside a transaction
/// as sqlx counts (see [`begin_deferred`]); one that is not is closed, which
/// rolls back what it has open. Asked before anybody can get the connection,
/// as an open transaction would keep the write lock.
async fn outside_transaction(conn: &mut SqliteConnection) -> sqlx::Result<bool> {
    if !conn.is_in_transaction() {
        return Ok(true);
    }
    // A dropped transaction's rollback may still be under way: the ping is
    // answered after it.
    conn.ping().await?;
    let outside = !conn.is_in_transaction();
    if !outside {
        tracing::warn!("closing a SQLite connection whose transaction an error ended");
    }
    Ok(outside)
}

impl SqliteMetaStore {
    /// Connect and migrate. `url` is e.g. `sqlite://path?mode=rwc` or
    /// `sqlite::memory:` (single connection so every query sees one DB).
    pub async fn connect(url: &str) -> Result<Self> {
        Self::connect_with(url, SchemaMode::Migrate).await
    }

    /// Connect; with [`SchemaMode::RequireCurrent`] refuse instead of
    /// migrating when the schema is not current.
    pub async fn connect_with(url: &str, mode: SchemaMode) -> Result<Self> {
        Self::connect_with_migrations(url, mode, MIGRATIONS).await
    }

    /// Like [`connect_with`](Self::connect_with) with an explicit migration
    /// list, so tests can inject steps.
    #[doc(hidden)]
    pub async fn connect_with_migrations(
        url: &str,
        mode: SchemaMode,
        migrations: &[Migration],
    ) -> Result<Self> {
        Self::connect_with_max(url, mode, migrations, 8).await
    }

    /// [`connect_with_migrations`](Self::connect_with_migrations) with at
    /// most `max` connections to a file (an in-memory database has one).
    pub(crate) async fn connect_with_max(
        url: &str,
        mode: SchemaMode,
        migrations: &[Migration],
        max: u32,
    ) -> Result<Self> {
        let pool = Self::pool_with(url, max).await?;
        let report = Self::run(&pool, migrations, mode == SchemaMode::Migrate).await?;
        if mode == SchemaMode::RequireCurrent {
            migrate::require_current(&report)?;
        }
        let store = Self::with_pool(pool, migrations);
        crate::features::check(&store.features().await?)?;
        store.load_dicts().await?;
        Ok(store)
    }

    /// Apply pending migrations, or with `dry_run` only report them.
    pub async fn migrate(url: &str, dry_run: bool) -> Result<MigrationReport> {
        Self::migrate_with(url, MIGRATIONS, dry_run).await
    }

    #[doc(hidden)]
    pub async fn migrate_with(
        url: &str,
        migrations: &[Migration],
        dry_run: bool,
    ) -> Result<MigrationReport> {
        let pool = Self::pool(url).await?;
        let r = Self::run(&pool, migrations, !dry_run).await;
        pool.close().await;
        r
    }

    /// A new database file at the current schema, through one connection in
    /// rollback-journal mode: a snapshot is written once, by one writer, and
    /// ends as a single file with no write-ahead log to carry along.
    pub(crate) async fn create_single(url: &str) -> Result<Self> {
        let opts = connect_options(url)?
            .journal_mode(SqliteJournalMode::Delete)
            .busy_timeout(std::time::Duration::from_secs(30));
        let pool = SqlitePoolOptions::new()
            .max_connections(1)
            .after_release(|conn, _| Box::pin(outside_transaction(conn)));
        #[cfg(test)]
        let pool = pool.after_connect(|c, _| Box::pin(crate::sqlite_writer::check_turns(c)));
        let pool = pool.connect_with(opts).await.map_err(storage)?;
        Self::run(&pool, MIGRATIONS, true).await?;
        Ok(Self::with_pool(pool, MIGRATIONS))
    }

    async fn pool(url: &str) -> Result<SqlitePool> {
        Self::pool_with(url, 8).await
    }

    async fn pool_with(url: &str, file_max: u32) -> Result<SqlitePool> {
        let opts = connect_options(url)?;
        let memory = url.contains(":memory:") || url.contains("mode=memory");
        let (opts, max) = if memory {
            (opts, 1)
        } else {
            (
                opts.journal_mode(SqliteJournalMode::Wal)
                    .busy_timeout(BUSY_TIMEOUT),
                file_max,
            )
        };
        let mut pool = SqlitePoolOptions::new().max_connections(max);
        #[cfg(test)]
        {
            pool = pool.after_connect(|conn, _| Box::pin(crate::sqlite_writer::check_turns(conn)));
        }
        if memory {
            // Dropping the only connection would discard the database.
            pool = pool
                .min_connections(1)
                .idle_timeout(None)
                .max_lifetime(None);
        } else {
            pool = pool.after_release(|conn, _| Box::pin(outside_transaction(conn)));
        }
        // Switching a new file to WAL needs an exclusive lock, and SQLite can
        // report a busy database at once instead of waiting out the busy
        // timeout, so processes opening a fresh file together retry here.
        let deadline = std::time::Instant::now() + BUSY_TIMEOUT;
        loop {
            match pool.clone().connect_with(opts.clone()).await {
                Err(e) if is_busy(&e) && std::time::Instant::now() < deadline => {
                    tokio::time::sleep(std::time::Duration::from_millis(20)).await;
                }
                r => return r.map_err(storage),
            }
        }
    }

    /// One transaction. `BEGIN IMMEDIATE` takes the write lock first, so
    /// concurrent migrators queue (up to the busy timeout) and the later ones
    /// find the work done.
    async fn run(
        pool: &SqlitePool,
        migrations: &[Migration],
        write: bool,
    ) -> Result<MigrationReport> {
        // Every store opened by URL comes here, on a serving database too.
        let turn = crate::sqlite_writer::turn_of(pool);
        let _turn = match write {
            true => Some(crate::sqlite_writer::take(&turn, BUSY_TIMEOUT).await?),
            false => None,
        };
        let mut tx = if write {
            begin_immediate(pool).await
        } else {
            begin_deferred(pool).await
        }
        .map_err(storage)?;
        let report = migrate::drive(&mut SqliteSession(&mut tx), migrations, write).await?;
        tx.commit().await.map_err(storage)?;
        Ok(report)
    }
}

/// The ref log's newest entries first, with only the filters asked for:
/// SQLite cannot use an index for `? IS NULL OR name = ?`, and read the whole
/// log backwards for a ref that has not moved lately.
fn ref_log_query(
    explain: &str,
    name: Option<&str>,
    before_seq: Option<u64>,
    limit: usize,
) -> sqlx::QueryBuilder<sqlx::Sqlite> {
    let mut q = sqlx::QueryBuilder::new(format!(
        "{explain}SELECT seq, name, old_target, new_target, time, actor, operation, message, \
         land_id, land_changeset FROM ref_log WHERE 1"
    ));
    if let Some(name) = name {
        q.push(" AND name = ").push_bind(name);
    }
    if let Some(before) = before_seq {
        q.push(" AND seq < ")
            .push_bind(i64::try_from(before).unwrap_or(i64::MAX));
    }
    q.push(" ORDER BY seq DESC LIMIT ")
        .push_bind(i64::try_from(limit).unwrap_or(i64::MAX));
    q
}

/// How long a writer waits for the database lock before giving up.
pub(crate) const BUSY_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(30);

/// `SQLITE_BUSY`: another connection holds a lock this one needs. sqlx gives
/// the extended code, which says why in its upper bits: 261 while another
/// process recovers the write-ahead log, 517 when a read is too old to write.
pub(crate) fn is_busy(e: &sqlx::Error) -> bool {
    let sqlx::Error::Database(d) = e else {
        return false;
    };
    let code = d.code().and_then(|c| c.parse::<i32>().ok());
    code.is_some_and(|c| c & 0xff == 5)
}

/// What the database `conn` is open on needs from the migrations, read
/// without writing: the checks `connect_with` makes before it migrates, so
/// a schema it would refuse is refused with the same error.
pub(crate) async fn schema_report(conn: &mut SqliteConnection) -> Result<MigrationReport> {
    migrate::drive(&mut SqliteSession(conn), MIGRATIONS, false).await
}

struct SqliteSession<'a>(&'a mut SqliteConnection);

#[async_trait]
impl Session for SqliteSession<'_> {
    async fn objects(&mut self) -> Result<BTreeSet<String>> {
        let rows = sqlx::query("SELECT name FROM sqlite_master WHERE type IN ('table', 'index')")
            .fetch_all(&mut *self.0)
            .await
            .map_err(storage)?;
        Ok(rows.into_iter().map(|r| r.get(0)).collect())
    }

    async fn applied(&mut self) -> Result<Vec<AppliedMigration>> {
        let rows = sqlx::query(
            "SELECT version, name, applied_at, checksum FROM schema_migrations ORDER BY version",
        )
        .fetch_all(&mut *self.0)
        .await
        .map_err(storage)?;
        Ok(rows
            .into_iter()
            .map(|r| AppliedMigration {
                version: r.get(0),
                name: r.get(1),
                applied_at: r.get(2),
                checksum: r.get(3),
            })
            .collect())
    }

    async fn create_table(&mut self) -> Result<()> {
        sqlx::query(
            "CREATE TABLE IF NOT EXISTS schema_migrations (version INTEGER PRIMARY KEY, \
             name TEXT NOT NULL, applied_at INTEGER NOT NULL, checksum TEXT NOT NULL)",
        )
        .execute(&mut *self.0)
        .await
        .map_err(storage)?;
        Ok(())
    }

    async fn execute(&mut self, sql: &'static str) -> Result<()> {
        use sqlx::Executor;
        // A bare string takes the multi-statement path.
        self.0.execute(sql).await.map(|_| ()).map_err(storage)
    }

    async fn record(&mut self, m: &AppliedMigration) -> Result<()> {
        sqlx::query(
            "INSERT INTO schema_migrations (version, name, applied_at, checksum) \
             VALUES (?, ?, ?, ?)",
        )
        .bind(m.version)
        .bind(&m.name)
        .bind(m.applied_at)
        .bind(&m.checksum)
        .execute(&mut *self.0)
        .await
        .map_err(storage)?;
        Ok(())
    }
}

impl SqliteMetaStore {
    /// The pool, with the data call `op` counted in
    /// `leep_meta_statements_total` (ADR 0081): one query, or one
    /// transaction, per call of this.
    fn db_for(&self, op: &'static str) -> &SqlitePool {
        self.count(op);
        &self.pool
    }

    fn count(&self, op: &'static str) {
        metrics::counter!("leep_meta_statements_total", "op" => op, "pool" => self.data_label)
            .increment(1);
    }

    fn with_pool(pool: SqlitePool, migrations: &[Migration]) -> Self {
        let has_stored_at = migrations
            .iter()
            .any(|m| m.version >= crate::STORED_AT_SCHEMA_VERSION);
        let writer = Writer::new(pool.clone(), has_stored_at, BUSY_TIMEOUT);
        let coord = migrations
            .iter()
            .any(|m| m.version >= crate::coord::SESSIONS_SCHEMA_VERSION)
            .then(|| {
                std::sync::Arc::new(crate::coord::SqliteCoordStore {
                    pool: pool.clone(),
                    writer: writer.clone(),
                    notes: migrations
                        .iter()
                        .any(|m| m.version >= crate::coord::NOTES_SCHEMA_VERSION),
                    events: migrations
                        .iter()
                        .any(|m| m.version >= crate::coord::EVENTS_SCHEMA_VERSION),
                    note_anchors: migrations
                        .iter()
                        .any(|m| m.version >= crate::coord::NOTE_ANCHORS_SCHEMA_VERSION),
                }) as std::sync::Arc<dyn leep_core::coord::CoordStore>
            });
        let identities = migrations
            .iter()
            .any(|m| m.version >= crate::agents::IDENTITIES_SCHEMA_VERSION)
            .then(|| {
                std::sync::Arc::new(crate::agents::SqliteIdentityStore {
                    pool: pool.clone(),
                    writer: writer.clone(),
                }) as std::sync::Arc<dyn leep_core::agent::IdentityStore>
            });
        Self {
            pool,
            writer,
            codec: Arc::default(),
            held_per_sent: Arc::default(),
            data_label: "data",
            has_dicts: migrations
                .iter()
                .any(|m| m.version >= crate::compact::DICTS_SCHEMA_VERSION),
            has_features: migrations
                .iter()
                .any(|m| m.version >= crate::features::FEATURES_SCHEMA_VERSION),
            has_stored_at,
            has_review_requests: migrations
                .iter()
                .any(|m| m.version >= crate::review_requests::REVIEW_REQUESTS_SCHEMA_VERSION),
            coord,
            identities,
        }
    }

    /// Store one encoded changeset unless it is stored.
    async fn insert_changeset(
        &self,
        conn: &mut SqliteConnection,
        id: &ChangesetId,
        data: &[u8],
    ) -> Result<bool> {
        crate::sqlite_writer::insert_changeset(conn, self.has_stored_at, id, data).await
    }

    /// Count the write `op` and wait for this process's turn at the write
    /// lock; the transaction begins after it and ends before it is let go.
    async fn turn_for(&self, op: &'static str) -> Result<tokio::sync::MutexGuard<'_, ()>> {
        self.count(op);
        self.writer.turn().await
    }

    /// The format features the store names (ADR 0055).
    pub async fn features(&self) -> Result<Vec<String>> {
        if !self.has_features {
            return Ok(Vec::new());
        }
        sqlx::query_scalar("SELECT name FROM store_features ORDER BY name")
            .fetch_all(self.db_for("features"))
            .await
            .map_err(storage)
    }

    /// Record that the store's rows may use `name`; idempotent.
    pub(crate) async fn add_feature(&self, name: &str) -> Result<()> {
        if !self.has_features {
            return Err(leep_core::Error::Other(format!(
                "the schema predates store features (v{}); run `leep-server migrate` first",
                crate::features::FEATURES_SCHEMA_VERSION
            )));
        }
        let _turn = self.writer.turn().await?;
        sqlx::query(
            "INSERT INTO store_features (name, added_at) VALUES (?, ?) ON CONFLICT DO NOTHING",
        )
        .bind(name)
        .bind(unix_now())
        .execute(self.db_for("add_feature"))
        .await
        .map_err(storage)?;
        Ok(())
    }

    /// Undo [`Self::add_feature`]; idempotent.
    pub(crate) async fn remove_feature(&self, name: &str) -> Result<()> {
        if self.has_features {
            let _turn = self.writer.turn().await?;
            sqlx::query("DELETE FROM store_features WHERE name = ?")
                .bind(name)
                .execute(self.db_for("remove_feature"))
                .await
                .map_err(storage)?;
        }
        Ok(())
    }

    /// Learn the changeset dictionaries added since this store last looked.
    pub(crate) async fn load_dicts(&self) -> Result<()> {
        if !self.has_dicts {
            return Ok(());
        }
        let ids: Vec<i64> = sqlx::query_scalar("SELECT id FROM changeset_dicts ORDER BY id")
            .fetch_all(self.db_for("load_dicts"))
            .await
            .map_err(storage)?;
        let mut rows = Vec::new();
        for id in ids {
            if u32::try_from(id).is_ok_and(|i| self.codec.knows(i)) {
                continue;
            }
            let data: Vec<u8> = sqlx::query_scalar("SELECT data FROM changeset_dicts WHERE id = ?")
                .bind(id)
                .fetch_one(self.db_for("load_dicts"))
                .await
                .map_err(storage)?;
            rows.push((id, data));
        }
        self.codec.add(rows)?;
        self.codec.mark_checked();
        Ok(())
    }

    /// The id of `cs` and its row bytes, with the newest dictionary any
    /// writer could know of a minute ago.
    async fn encode(&self, cs: &Changeset) -> Result<(ChangesetId, Vec<u8>)> {
        if self.has_dicts && self.codec.due() {
            self.load_dicts().await?;
        }
        crate::encode_changeset(&self.codec, cs).await
    }

    /// Decode fetched rows, first learning any dictionary they name that
    /// this store has not seen (a compaction ran since it started).
    async fn decode_rows(
        &self,
        ids: &[ChangesetId],
        rows: Vec<(Vec<u8>, Vec<u8>)>,
    ) -> Result<Vec<Option<Changeset>>> {
        if self
            .codec
            .missing(rows.iter().map(|r| r.1.as_slice()))
            .is_some()
        {
            self.load_dicts().await?;
        }
        crate::decode_changesets(&self.codec, ids, rows).await
    }

    /// One past the largest `rowid` in `derived`; a walk ends there.
    async fn rowid_end(&self) -> Result<u64> {
        let n: Option<i64> = sqlx::query_scalar("SELECT max(rowid) FROM derived")
            .fetch_one(self.db_for("rowid_end"))
            .await
            .map_err(storage)?;
        Ok(n.map_or(0, |n| n as u64 + 1))
    }

    /// Delete the rows of `kinds` with `rowid` in `[at, at + span)`. `+kind`
    /// keeps SQLite on the `rowid` range instead of the key index.
    async fn walk_step(&self, kinds: &[&str], at: u64, span: u64) -> Result<DeleteStep> {
        let rowids = self.rowid_end().await?;
        let mut deleted = vec![0; kinds.len()];
        if at >= rowids {
            return Ok(DeleteStep {
                deleted,
                next: None,
                done: rowids,
                total: rowids,
                unit: "rowids",
            });
        }
        let end = (at + span).min(i64::MAX as u64);
        let _turn = self.writer.turn().await?;
        let started = std::time::Instant::now();
        let sql = format!(
            "DELETE FROM derived WHERE rowid >= ? AND rowid < ? AND +kind IN ({}) RETURNING kind",
            placeholders(kinds.len())
        );
        let mut q = sqlx::query_scalar::<_, String>(AssertSqlSafe(sql))
            .bind(at as i64)
            .bind(end as i64);
        for k in kinds {
            q = q.bind(*k);
        }
        let gone = q
            .fetch_all(self.db_for("walk_step"))
            .await
            .map_err(storage)?;
        drop::tally(kinds, &mut deleted, gone.into_iter().map(|k| (k, 1)));
        let next = Cursor::Walk {
            at: end,
            span: drop::next_span(span, started.elapsed()),
        };
        Ok(DeleteStep {
            deleted,
            next: Some(next.encode()),
            done: end.min(rowids),
            total: rowids,
            unit: "rowids",
        })
    }

    /// Delete the next [`KEY_BATCH`] rows of `kinds[kind]` after `after`.
    async fn keys_step(
        &self,
        kinds: &[&str],
        kind: usize,
        after: Vec<u8>,
        done: u64,
        total: u64,
    ) -> Result<DeleteStep> {
        let mut deleted = vec![0; kinds.len()];
        let Some(name) = kinds.get(kind) else {
            return Ok(nothing_left(kinds));
        };
        let _turn = self.writer.turn().await?;
        let keys: Vec<Vec<u8>> = sqlx::query_scalar(
            "DELETE FROM derived WHERE kind = ?1 AND key IN \
             (SELECT key FROM derived WHERE kind = ?1 AND key > ?2 ORDER BY key LIMIT ?3) \
             RETURNING key",
        )
        .bind(name)
        .bind(after)
        .bind(KEY_BATCH)
        .fetch_all(self.db_for("keys_step"))
        .await
        .map_err(storage)?;
        deleted[kind] = keys.len() as u64;
        let done = done + keys.len() as u64;
        let next = match keys.into_iter().max() {
            Some(key) => Some(Cursor::Keys {
                kind,
                after: key,
                done,
                total,
            }),
            None if kind + 1 < kinds.len() => Some(Cursor::Keys {
                kind: kind + 1,
                after: Vec::new(),
                done,
                total,
            }),
            None => None,
        };
        Ok(DeleteStep {
            deleted,
            next: next.map(|c| c.encode()),
            done,
            total: total.max(done),
            unit: "rows",
        })
    }
}

/// What sets or removes the write guard `name` of `kind`: a trigger on
/// inserts and one on updates, as the Postgres guard covers both.
pub(crate) fn guard_sql(kind: &str, name: &str, on: bool) -> Vec<String> {
    // The kind and the name are constants of this binary.
    [("", "INSERT"), ("_update", "UPDATE")]
        .iter()
        .map(|(suffix, op)| {
            if on {
                format!(
                    "CREATE TRIGGER IF NOT EXISTS leep_guard_{name}{suffix} BEFORE {op} ON derived \
                     WHEN NEW.kind = '{kind}' COLLATE leep_{name} BEGIN SELECT 1; END"
                )
            } else {
                format!("DROP TRIGGER IF EXISTS leep_guard_{name}{suffix}")
            }
        })
        .collect()
}

#[async_trait]
impl MetaStore for SqliteMetaStore {
    async fn put_changeset(&self, cs: &Changeset) -> Result<ChangesetId> {
        let (id, data) = self.encode(cs).await?;
        self.count("put_changeset");
        self.writer.put(vec![(id, data)], Vec::new()).await?;
        Ok(id)
    }

    /// One `IN (...)` query per [`BATCH_PARAMS`] distinct ids; rows from
    /// before migration 0007 read as stored when it was applied.
    fn supports_stored_at(&self) -> bool {
        self.has_stored_at
    }

    async fn changesets_stored_at(&self, ids: &[ChangesetId]) -> Result<Vec<Option<u64>>> {
        if !self.has_stored_at {
            return Err(leep_core::Error::Other(
                "the schema predates changesets.stored_at (v7); run `leep-server migrate` first"
                    .into(),
            ));
        }
        let keys: Vec<&[u8]> = unique(ids.iter().map(|i| i.0.as_bytes().as_slice()));
        let mut found: Vec<(Vec<u8>, Option<i64>)> = Vec::with_capacity(keys.len());
        for chunk in keys.chunks(BATCH_PARAMS) {
            let sql = format!(
                "SELECT id, CASE WHEN stored_at >= 0 THEN stored_at ELSE (SELECT applied_at \
                 FROM schema_migrations WHERE version = {}) END FROM changesets WHERE id IN ({})",
                crate::STORED_AT_SCHEMA_VERSION,
                placeholders(chunk.len())
            );
            let mut q = sqlx::query(AssertSqlSafe(sql));
            for k in chunk {
                q = q.bind(*k);
            }
            let rows = q
                .fetch_all(self.db_for("changesets_stored_at"))
                .await
                .map_err(storage)?;
            found.extend(rows.iter().map(|r| (r.get(0), r.get(1))));
        }
        crate::stored_at_in_order(ids, found.into_iter())
    }

    async fn get_changeset(&self, id: &ChangesetId) -> Result<Option<Changeset>> {
        let row = sqlx::query("SELECT data FROM changesets WHERE id = ?")
            .bind(id.0.as_bytes().as_slice())
            .fetch_optional(self.db_for("get_changeset"))
            .await
            .map_err(storage)?;
        let Some(row) = row else { return Ok(None) };
        let data: Vec<u8> = row.get(0);
        let id_bytes = id.0.as_bytes().to_vec();
        Ok(self
            .decode_rows(std::slice::from_ref(id), vec![(id_bytes, data)])
            .await?
            .pop()
            .flatten())
    }

    /// One `IN (...)` query per [`BATCH_PARAMS`] distinct ids.
    async fn get_changesets(&self, ids: &[ChangesetId]) -> Result<Vec<Option<Changeset>>> {
        let keys: Vec<&[u8]> = unique(ids.iter().map(|i| i.0.as_bytes().as_slice()));
        let mut found: Vec<(Vec<u8>, Vec<u8>)> = Vec::with_capacity(keys.len());
        for chunk in keys.chunks(BATCH_PARAMS) {
            let sql = format!(
                "SELECT id, data FROM changesets WHERE id IN ({})",
                placeholders(chunk.len())
            );
            let mut q = sqlx::query(AssertSqlSafe(sql));
            for k in chunk {
                q = q.bind(*k);
            }
            let rows = q
                .fetch_all(self.db_for("get_changesets"))
                .await
                .map_err(storage)?;
            found.extend(rows.iter().map(|r| (r.get(0), r.get(1))));
        }
        self.decode_rows(ids, found).await
    }

    /// The queries of [`get_changesets`](Self::get_changesets), cut here as
    /// Postgres cuts on its server: SQLite runs in the process, so the rows
    /// past the cut cost a read and no transfer, and a windowed query to cut
    /// them in SQL was slower for the walks that use this. The rows past the
    /// cut are dropped undecoded.
    async fn get_changesets_within(
        &self,
        ids: &[ChangesetId],
        budget: usize,
    ) -> Result<Vec<Option<Changeset>>> {
        let (keys, at) = crate::first_seen(ids);
        let mut found: std::collections::HashMap<Vec<u8>, Vec<u8>> =
            std::collections::HashMap::with_capacity(keys.len());
        for chunk in keys.chunks(BATCH_PARAMS) {
            let sql = format!(
                "SELECT id, data FROM changesets WHERE id IN ({})",
                placeholders(chunk.len())
            );
            let mut q = sqlx::query(AssertSqlSafe(sql));
            for k in chunk {
                q = q.bind(*k);
            }
            let rows = q
                .fetch_all(self.db_for("get_changesets_within"))
                .await
                .map_err(storage)?;
            // Each row is dropped once copied, so the data is not held twice.
            found.extend(rows.into_iter().map(|r| (r.get(0), r.get(1))));
        }
        let cut = usize::try_from(self.held_per_sent.cut(budget)).unwrap_or(0);
        let mut before = 0usize;
        let mut got: Vec<(usize, Option<Vec<u8>>)> = Vec::new();
        for (i, k) in keys.iter().enumerate() {
            if i > 0 && before >= cut {
                break;
            }
            let data = found.remove(*k);
            before = before.saturating_add(data.as_ref().map_or(0, Vec::len));
            got.push((i, data));
        }
        // The rows past the cut, before decoding.
        drop(found);
        let rows = crate::rows_by_position(&at, got)?;
        if self
            .codec
            .missing(rows.iter().filter_map(|r| r.1.as_deref()))
            .is_some()
        {
            self.load_dicts().await?;
        }
        crate::within_from_rows(&self.codec, &self.held_per_sent, ids, rows, budget).await
    }

    /// The same queries as [`get_changesets`](Self::get_changesets), read as
    /// streams so each row is dropped once its parents are taken.
    async fn get_parents(&self, ids: &[ChangesetId]) -> Result<Vec<Option<Vec<ChangesetId>>>> {
        use futures_util::StreamExt;
        let keys: Vec<&[u8]> = unique(ids.iter().map(|i| i.0.as_bytes().as_slice()));
        let mut found = crate::Parents::with_capacity(keys.len());
        let mut later = Vec::new();
        // One wait for a CPU step permit a call, not one a chunk.
        let mut waited = false;
        for chunk in keys.chunks(BATCH_PARAMS) {
            let sql = format!(
                "SELECT id, data FROM changesets WHERE id IN ({})",
                placeholders(chunk.len())
            );
            let mut q = sqlx::query(AssertSqlSafe(sql));
            for k in chunk {
                q = q.bind(*k);
            }
            let rows = q
                .fetch(self.db_for("get_parents"))
                .map(|r| r.map(|r| (r.get(0), r.get(1))).map_err(storage));
            let rows = crate::parents_from_rows(&self.codec, rows, true, &mut waited, &mut found);
            later.extend(rows.await?);
        }
        if !later.is_empty() {
            self.load_dicts().await?;
            let rows = futures_util::stream::iter(later.into_iter().map(Ok));
            crate::parents_from_rows(&self.codec, rows, false, &mut waited, &mut found).await?;
        }
        Ok(crate::parents_in_request_order(ids, &found))
    }

    /// An empty `after` sorts below every 32-byte id, so `None` needs no
    /// separate query.
    async fn list_changesets(
        &self,
        after: Option<ChangesetId>,
        limit: usize,
    ) -> Result<Vec<ChangesetId>> {
        let after = after.map_or_else(Vec::new, |i| i.0 .0.to_vec());
        let rows = sqlx::query("SELECT id FROM changesets WHERE id > ? ORDER BY id LIMIT ?")
            .bind(after)
            .bind(i64::try_from(limit).unwrap_or(i64::MAX))
            .fetch_all(self.db_for("list_changesets"))
            .await
            .map_err(storage)?;
        rows.into_iter()
            .map(|r| to_id(&r.get::<Vec<u8>, _>(0)))
            .collect()
    }

    /// One bounded range scan of the primary key.
    async fn changesets_with_prefix(
        &self,
        prefix: &IdPrefix,
        limit: usize,
    ) -> Result<Vec<ChangesetId>> {
        let rows =
            sqlx::query("SELECT id FROM changesets WHERE id >= ? AND id <= ? ORDER BY id LIMIT ?")
                .bind(prefix.lower().0 .0.to_vec())
                .bind(prefix.upper().0 .0.to_vec())
                .bind(i64::try_from(limit).unwrap_or(i64::MAX))
                .fetch_all(self.db_for("changesets_with_prefix"))
                .await
                .map_err(storage)?;
        rows.into_iter()
            .map(|r| to_id(&r.get::<Vec<u8>, _>(0)))
            .collect()
    }

    async fn get_ref(&self, name: &str) -> Result<Option<ChangesetId>> {
        let row = sqlx::query("SELECT target FROM refs WHERE name = ?")
            .bind(name)
            .fetch_optional(self.db_for("get_ref"))
            .await
            .map_err(storage)?;
        row.map(|r| to_id(&r.get::<Vec<u8>, _>(0))).transpose()
    }

    async fn cas_ref_logged(
        &self,
        name: &str,
        expected: Option<ChangesetId>,
        new: Option<ChangesetId>,
        ctx: &RefUpdateContext,
    ) -> Result<bool> {
        check_land_key(new, ctx)?;
        if expected == new {
            return Ok(self.get_ref(name).await? == expected);
        }
        let exp = expected.map(|i| i.0 .0.to_vec());
        let new = new.map(|i| i.0 .0.to_vec());
        let (land_id, land_changeset) = land_columns(ctx);
        // The ref update is the transaction's first statement, so SQLite takes
        // the write lock up front and never has to upgrade a read lock.
        let _turn = self.turn_for("cas_ref_logged").await?;
        let mut tx = begin_deferred(&self.pool).await.map_err(storage)?;
        let q = match (&exp, &new) {
            (None, Some(n)) => {
                sqlx::query("INSERT INTO refs (name, target) VALUES (?, ?) ON CONFLICT DO NOTHING")
                    .bind(name)
                    .bind(n)
            }
            (Some(e), Some(n)) => {
                sqlx::query("UPDATE refs SET target = ? WHERE name = ? AND target = ?")
                    .bind(n)
                    .bind(name)
                    .bind(e)
            }
            (Some(e), None) => sqlx::query("DELETE FROM refs WHERE name = ? AND target = ?")
                .bind(name)
                .bind(e),
            (None, None) => unreachable!("expected == new returned above"),
        };
        if q.execute(&mut *tx).await.map_err(storage)?.rows_affected() != 1 {
            tx.rollback().await.map_err(storage)?;
            return Ok(false);
        }
        // The land columns only when used: a move without a land id writes
        // the row a v4 schema expects.
        let sql = if ctx.land.is_some() {
            "INSERT INTO ref_log (name, old_target, new_target, time, actor, operation, message, \
             land_id, land_changeset) VALUES (?, ?, ?, ?, ?, ?, ?, ?, ?)"
        } else {
            "INSERT INTO ref_log (name, old_target, new_target, time, actor, operation, message) \
             VALUES (?, ?, ?, ?, ?, ?, ?)"
        };
        let mut q = sqlx::query(sql)
            .bind(name)
            .bind(exp)
            .bind(new)
            .bind(unix_now())
            .bind(ctx.actor.as_deref())
            .bind(&ctx.operation)
            .bind(ctx.message.as_deref());
        if ctx.land.is_some() {
            q = q.bind(land_id).bind(land_changeset);
        }
        q.execute(&mut *tx)
            .await
            .map_err(|e| log_insert_error(name, e))?;
        tx.commit().await.map_err(storage)?;
        Ok(true)
    }

    fn coord_store(&self) -> Option<std::sync::Arc<dyn leep_core::coord::CoordStore>> {
        self.coord.clone()
    }

    fn identity_store(&self) -> Option<std::sync::Arc<dyn leep_core::agent::IdentityStore>> {
        self.identities.clone()
    }

    fn supports_review_requests(&self) -> bool {
        self.has_review_requests
    }

    async fn put_review_request(&self, req: &NewReviewRequest) -> Result<ReviewRequest> {
        let _turn = self.writer.turn().await?;
        crate::review_requests::sqlite_put(&self.pool, req).await
    }

    async fn get_review_request(&self, id: u64) -> Result<Option<ReviewRequest>> {
        crate::review_requests::sqlite_get(&self.pool, id).await
    }

    async fn list_review_requests(
        &self,
        filter: &ReviewRequestFilter,
    ) -> Result<Vec<ReviewRequest>> {
        crate::review_requests::sqlite_list(&self.pool, filter).await
    }

    async fn close_review_request(
        &self,
        id: u64,
        state: ReviewRequestState,
        landed_as: Option<ChangesetId>,
        closed: i64,
    ) -> Result<bool> {
        let _turn = self.writer.turn().await?;
        crate::review_requests::sqlite_close(&self.pool, id, state, landed_as, closed).await
    }

    fn supports_leases(&self) -> bool {
        true
    }

    async fn lease(
        &self,
        key: &leep_core::LeaseKey,
        timing: leep_core::LeaseTiming,
    ) -> Result<Option<leep_core::Lease>> {
        crate::leases::sqlite_get(&self.pool, key, timing).await
    }

    async fn acquire_lease(
        &self,
        claim: &leep_core::LeaseClaim<'_>,
        timing: leep_core::LeaseTiming,
    ) -> Result<leep_core::Lease> {
        let _turn = self.writer.turn().await?;
        crate::leases::sqlite_acquire(&self.pool, claim, timing).await
    }

    async fn renew_leases(
        &self,
        holder: &str,
        held: &[(leep_core::LeaseKey, u64)],
        timing: leep_core::LeaseTiming,
    ) -> Result<Vec<Option<std::time::Duration>>> {
        let _turn = self.writer.turn().await?;
        crate::leases::sqlite_renew(&self.pool, holder, held, timing).await
    }

    async fn release_lease(
        &self,
        key: &leep_core::LeaseKey,
        holder: &str,
        epoch: u64,
    ) -> Result<bool> {
        let _turn = self.writer.turn().await?;
        crate::leases::sqlite_release(&self.pool, key, holder, epoch).await
    }

    async fn cas_ref_logged_chain(
        &self,
        name: &str,
        expected: Option<ChangesetId>,
        steps: &[RefStep],
    ) -> Result<usize> {
        check_ref_chain(expected, steps)?;
        let exp = expected.map(|i| i.0 .0.to_vec());
        let last = steps.last().and_then(|s| s.new).map(|i| i.0 .0.to_vec());
        // The ref update is the transaction's first statement, as in
        // `cas_ref_logged`.
        let _turn = self.turn_for("cas_ref_logged_chain").await?;
        let mut tx = begin_deferred(&self.pool).await.map_err(storage)?;
        let q = match (&exp, &last) {
            (None, Some(n)) => {
                sqlx::query("INSERT INTO refs (name, target) VALUES (?, ?) ON CONFLICT DO NOTHING")
                    .bind(name)
                    .bind(n)
            }
            (Some(e), Some(n)) => {
                sqlx::query("UPDATE refs SET target = ? WHERE name = ? AND target = ?")
                    .bind(n)
                    .bind(name)
                    .bind(e)
            }
            (Some(e), None) => sqlx::query("DELETE FROM refs WHERE name = ? AND target = ?")
                .bind(name)
                .bind(e),
            (None, None) => unreachable!("check_ref_chain refuses a chain back to the start"),
        };
        if q.execute(&mut *tx).await.map_err(storage)?.rows_affected() != 1 {
            tx.rollback().await.map_err(storage)?;
            return Ok(0);
        }
        // One statement; rows take increasing `seq` in the order given.
        let time = unix_now();
        let mut old = exp;
        // The land columns only when used, as in `cas_ref_logged`.
        let with_land = steps.iter().any(|s| s.ctx.land.is_some());
        let mut insert = sqlx::QueryBuilder::new(if with_land {
            "INSERT INTO ref_log (name, old_target, new_target, time, actor, operation, message, \
             land_id, land_changeset) "
        } else {
            "INSERT INTO ref_log (name, old_target, new_target, time, actor, operation, message) "
        });
        insert.push_values(steps, |mut row, step| {
            let new = step.new.map(|i| i.0 .0.to_vec());
            row.push_bind(name)
                .push_bind(std::mem::replace(&mut old, new.clone()))
                .push_bind(new)
                .push_bind(time)
                .push_bind(step.ctx.actor.as_deref())
                .push_bind(step.ctx.operation.as_str())
                .push_bind(step.ctx.message.as_deref());
            if with_land {
                let (land_id, land_changeset) = land_columns(&step.ctx);
                row.push_bind(land_id).push_bind(land_changeset);
            }
        });
        insert
            .build()
            .execute(&mut *tx)
            .await
            .map_err(|e| log_insert_error(name, e))?;
        tx.commit().await.map_err(storage)?;
        Ok(steps.len())
    }

    async fn find_lands(&self, name: &str, ids: &[LandId]) -> Result<Vec<Option<LandRecord>>> {
        let mut rows: Vec<LandRow> = Vec::new();
        for chunk in ids.chunks(BATCH_PARAMS - 1) {
            let sql = format!(
                "SELECT land_id, land_changeset, new_target, seq FROM ref_log \
                 WHERE name = ? AND land_id IN ({}) AND land_id IS NOT NULL",
                placeholders(chunk.len())
            );
            let mut q = sqlx::query_as(AssertSqlSafe(sql)).bind(name);
            for id in chunk {
                q = q.bind(id.as_bytes());
            }
            rows.extend(
                q.fetch_all(self.db_for("find_lands"))
                    .await
                    .map_err(storage)?,
            );
        }
        lands_in_order(ids, rows)
    }

    async fn ref_log(
        &self,
        name: Option<&str>,
        before_seq: Option<u64>,
        limit: usize,
    ) -> Result<Vec<RefLogEntry>> {
        let rows: Vec<LogRow> = ref_log_query("", name, before_seq, limit)
            .build_query_as()
            .fetch_all(self.db_for("ref_log"))
            .await
            .map_err(storage)?;
        rows.into_iter().map(log_entry).collect()
    }

    async fn list_refs(&self) -> Result<BTreeMap<String, ChangesetId>> {
        let rows = sqlx::query("SELECT name, target FROM refs")
            .fetch_all(self.db_for("list_refs"))
            .await
            .map_err(storage)?;
        rows.into_iter()
            .map(|r| Ok((r.get::<String, _>(0), to_id(&r.get::<Vec<u8>, _>(1))?)))
            .collect()
    }

    async fn get_derived(&self, kind: &str, key: &Hash) -> Result<Option<Bytes>> {
        let row = sqlx::query("SELECT value FROM derived WHERE kind = ? AND key = ?")
            .bind(kind)
            .bind(key.as_bytes().as_slice())
            .fetch_optional(self.db_for("get_derived"))
            .await
            .map_err(storage)?;
        Ok(row.map(|r| Bytes::from(r.get::<Vec<u8>, _>(0))))
    }

    /// One `IN (...)` query per [`BATCH_PARAMS`] distinct keys.
    async fn get_derived_many(&self, kind: &str, keys: &[Hash]) -> Result<Vec<Option<Bytes>>> {
        let wanted: Vec<&[u8]> = unique(keys.iter().map(|k| k.as_bytes().as_slice()));
        let mut found: Vec<(Vec<u8>, Vec<u8>)> = Vec::with_capacity(wanted.len());
        for chunk in wanted.chunks(BATCH_PARAMS) {
            let sql = format!(
                "SELECT key, value FROM derived WHERE kind = ? AND key IN ({})",
                placeholders(chunk.len())
            );
            let mut q = sqlx::query(AssertSqlSafe(sql)).bind(kind);
            for k in chunk {
                q = q.bind(*k);
            }
            let rows = q
                .fetch_all(self.db_for("get_derived_many"))
                .await
                .map_err(storage)?;
            found.extend(rows.iter().map(|r| (r.get(0), r.get(1))));
        }
        Ok(values_in_order(keys, found.into_iter()))
    }

    async fn derived_present(&self, kind: &str, keys: &[Hash]) -> Result<Vec<bool>> {
        let wanted: Vec<&[u8]> = unique(keys.iter().map(|k| k.as_bytes().as_slice()));
        let mut found: std::collections::HashSet<Vec<u8>> = std::collections::HashSet::new();
        for chunk in wanted.chunks(BATCH_PARAMS) {
            let sql = format!(
                "SELECT key FROM derived WHERE kind = ? AND key IN ({})",
                placeholders(chunk.len())
            );
            let mut q = sqlx::query_scalar::<_, Vec<u8>>(AssertSqlSafe(sql)).bind(kind);
            for k in chunk {
                q = q.bind(*k);
            }
            found.extend(
                q.fetch_all(self.db_for("derived_present"))
                    .await
                    .map_err(storage)?,
            );
        }
        Ok(keys
            .iter()
            .map(|k| found.contains(k.as_bytes().as_slice()))
            .collect())
    }

    /// An empty `after` sorts below every 32-byte key, so `None` needs no
    /// separate query; `(kind, key)` is the primary key, so this is a range scan.
    async fn list_derived(
        &self,
        kind: &str,
        after: Option<Hash>,
        limit: usize,
    ) -> Result<Vec<(Hash, Bytes)>> {
        let after = after.map_or_else(Vec::new, |h| h.0.to_vec());
        let rows = sqlx::query(
            "SELECT key, value FROM derived WHERE kind = ? AND key > ? ORDER BY key LIMIT ?",
        )
        .bind(kind)
        .bind(after)
        .bind(i64::try_from(limit).unwrap_or(i64::MAX))
        .fetch_all(self.db_for("list_derived"))
        .await
        .map_err(storage)?;
        rows.into_iter()
            .map(|r| {
                Ok((
                    to_hash(&r.get::<Vec<u8>, _>(0))?,
                    Bytes::from(r.get::<Vec<u8>, _>(1)),
                ))
            })
            .collect()
    }

    /// The primary key alone: no value is read.
    async fn list_derived_keys(
        &self,
        kind: &str,
        after: Option<Hash>,
        limit: usize,
    ) -> Result<Vec<Hash>> {
        let after = after.map_or_else(Vec::new, |h| h.0.to_vec());
        let rows: Vec<Vec<u8>> = sqlx::query_scalar(
            "SELECT key FROM derived WHERE kind = ? AND key > ? ORDER BY key LIMIT ?",
        )
        .bind(kind)
        .bind(after)
        .bind(i64::try_from(limit).unwrap_or(i64::MAX))
        .fetch_all(self.db_for("list_derived_keys"))
        .await
        .map_err(storage)?;
        rows.iter().map(|k| to_hash(k)).collect()
    }

    async fn count_derived(&self, kind: &str) -> Result<u64> {
        let n: i64 = sqlx::query_scalar("SELECT count(*) FROM derived WHERE kind = ?")
            .bind(kind)
            .fetch_one(self.db_for("count_derived"))
            .await
            .map_err(storage)?;
        Ok(n as u64)
    }

    /// As in Postgres (see [`crate::drop`]), walking `rowid` ranges.
    async fn delete_derived_step(
        &self,
        kinds: &[&str],
        cursor: Option<&[u8]>,
    ) -> Result<DeleteStep> {
        let cursor = match cursor {
            Some(b) => Cursor::decode(b)?,
            None => {
                let sql = format!(
                    "SELECT count(*) FROM derived WHERE kind IN ({})",
                    placeholders(kinds.len())
                );
                let mut q = sqlx::query_scalar::<_, i64>(AssertSqlSafe(sql));
                for k in kinds {
                    q = q.bind(*k);
                }
                let rows = q
                    .fetch_one(self.db_for("delete_derived_step"))
                    .await
                    .map_err(storage)?;
                match drop::plan(rows as u64, self.rowid_end().await?) {
                    Some(c) => c,
                    None => return Ok(nothing_left(kinds)),
                }
            }
        };
        match cursor {
            Cursor::Walk { at, span } => self.walk_step(kinds, at, span).await,
            Cursor::Keys {
                kind,
                after,
                done,
                total,
            } => self.keys_step(kinds, kind, after, done, total).await,
        }
    }

    async fn put_derived(&self, kind: &str, key: &Hash, value: Bytes) -> Result<()> {
        self.count("put_derived");
        let row = DerivedRow::new(kind, *key, value);
        self.writer.put(Vec::new(), vec![row]).await
    }

    /// SQLite runs one writer at a time, so the select after the insert
    /// sees whichever insert won.
    async fn put_derived_if_absent(&self, kind: &str, key: &Hash, value: Bytes) -> Result<Bytes> {
        let _turn = self.turn_for("put_derived_if_absent").await?;
        let mut tx = begin_deferred(&self.pool).await.map_err(storage)?;
        sqlx::query(
            "INSERT INTO derived (kind, key, value) VALUES (?, ?, ?) \
             ON CONFLICT (kind, key) DO NOTHING",
        )
        .bind(kind)
        .bind(key.as_bytes().as_slice())
        .bind(value.as_ref())
        .execute(&mut *tx)
        .await
        .map_err(storage)?;
        let won: Vec<u8> =
            sqlx::query_scalar("SELECT value FROM derived WHERE kind = ? AND key = ?")
                .bind(kind)
                .bind(key.as_bytes().as_slice())
                .fetch_one(&mut *tx)
                .await
                .map_err(storage)?;
        tx.commit().await.map_err(storage)?;
        Ok(Bytes::from(won))
    }

    /// One statement each way: an update matching the expected bytes, or an
    /// insert that does nothing over a row. SQLite counts a matched row as
    /// changed even when the bytes are the same.
    async fn cas_derived(
        &self,
        kind: &str,
        key: &Hash,
        expected: Option<&[u8]>,
        new: Bytes,
    ) -> Result<bool> {
        let _turn = self.turn_for("cas_derived").await?;
        let db = &self.pool;
        let done = match expected {
            Some(old) => sqlx::query("UPDATE derived SET value = ? WHERE kind = ? AND key = ? AND value = ?")
                .bind(new.as_ref())
                .bind(kind)
                .bind(key.as_bytes().as_slice())
                .bind(old)
                .execute(db)
                .await
                .map_err(storage)?,
            None => sqlx::query("INSERT INTO derived (kind, key, value) VALUES (?, ?, ?) ON CONFLICT (kind, key) DO NOTHING")
                .bind(kind)
                .bind(key.as_bytes().as_slice())
                .bind(new.as_ref())
                .execute(db)
                .await
                .map_err(storage)?,
        };
        Ok(done.rows_affected() == 1)
    }

    /// One `BEGIN IMMEDIATE` transaction, a statement per swap: the
    /// database's write lock is taken first and held for the whole batch,
    /// so the batch is one commit and atomic here, which the trait does not
    /// promise. Other writers wait for it, up to the busy timeout.
    async fn cas_derived_many(&self, kind: &str, swaps: &[DerivedSwap]) -> Result<Vec<bool>> {
        check_derived_swaps(swaps)?;
        if swaps.is_empty() {
            return Ok(Vec::new());
        }
        let _turn = self.turn_for("cas_derived_many").await?;
        let mut tx = begin_immediate(&self.pool).await.map_err(storage)?;
        let mut won = Vec::with_capacity(swaps.len());
        for s in swaps {
            let done = match &s.expected {
                Some(old) => sqlx::query("UPDATE derived SET value = ? WHERE kind = ? AND key = ? AND value = ?")
                    .bind(s.new.as_ref())
                    .bind(kind)
                    .bind(s.key.as_bytes().as_slice())
                    .bind(old.as_ref())
                    .execute(&mut *tx)
                    .await
                    .map_err(storage)?,
                None => sqlx::query("INSERT INTO derived (kind, key, value) VALUES (?, ?, ?) ON CONFLICT (kind, key) DO NOTHING")
                    .bind(kind)
                    .bind(s.key.as_bytes().as_slice())
                    .bind(s.new.as_ref())
                    .execute(&mut *tx)
                    .await
                    .map_err(storage)?,
            };
            won.push(done.rows_affected() == 1);
        }
        tx.commit().await.map_err(storage)?;
        Ok(won)
    }

    /// One transaction: the rows of every listed kind, then the changesets,
    /// one `IN (...)` statement per [`BATCH_PARAMS`] ids each.
    async fn delete_changesets(&self, ids: &[ChangesetId], kinds: &[&str]) -> Result<u64> {
        if ids.is_empty() {
            return Ok(0);
        }
        let keys: Vec<&[u8]> = unique(ids.iter().map(|i| i.0.as_bytes().as_slice()));
        let _turn = self.turn_for("delete_changesets").await?;
        let mut tx = begin_deferred(&self.pool).await.map_err(storage)?;
        let mut n = 0;
        for chunk in keys.chunks(BATCH_PARAMS) {
            for kind in kinds {
                let sql = format!(
                    "DELETE FROM derived WHERE kind = ? AND key IN ({})",
                    placeholders(chunk.len())
                );
                let mut q = sqlx::query(AssertSqlSafe(sql)).bind(*kind);
                for k in chunk {
                    q = q.bind(*k);
                }
                q.execute(&mut *tx).await.map_err(storage)?;
            }
            let sql = format!(
                "DELETE FROM changesets WHERE id IN ({})",
                placeholders(chunk.len())
            );
            let mut q = sqlx::query(AssertSqlSafe(sql));
            for k in chunk {
                q = q.bind(*k);
            }
            n += q.execute(&mut *tx).await.map_err(storage)?.rows_affected();
        }
        tx.commit().await.map_err(storage)?;
        Ok(n)
    }

    /// One transaction; each row deleted only if its value is still the
    /// one given.
    async fn delete_derived_values(&self, kind: &str, rows: &[(Hash, Bytes)]) -> Result<u64> {
        if rows.is_empty() {
            return Ok(0);
        }
        let _turn = self.turn_for("delete_derived_values").await?;
        let mut tx = begin_deferred(&self.pool).await.map_err(storage)?;
        let mut n = 0;
        for (key, value) in rows {
            n += sqlx::query("DELETE FROM derived WHERE kind = ? AND key = ? AND value = ?")
                .bind(kind)
                .bind(key.as_bytes().as_slice())
                .bind(value.as_ref())
                .execute(&mut *tx)
                .await
                .map_err(storage)?
                .rows_affected();
        }
        tx.commit().await.map_err(storage)?;
        Ok(n)
    }

    async fn delete_derived_keys(&self, kinds: &[&str], keys: &[Hash]) -> Result<u64> {
        if keys.is_empty() || kinds.is_empty() {
            return Ok(0);
        }
        let keys: Vec<&[u8]> = unique(keys.iter().map(|k| k.as_bytes().as_slice()));
        let _turn = self.turn_for("delete_derived_keys").await?;
        let mut tx = begin_deferred(&self.pool).await.map_err(storage)?;
        let mut n = 0;
        for chunk in keys.chunks(BATCH_PARAMS) {
            for kind in kinds {
                let sql = format!(
                    "DELETE FROM derived WHERE kind = ? AND key IN ({})",
                    placeholders(chunk.len())
                );
                let mut q = sqlx::query(AssertSqlSafe(sql)).bind(*kind);
                for k in chunk {
                    q = q.bind(*k);
                }
                n += q.execute(&mut *tx).await.map_err(storage)?.rows_affected();
            }
        }
        tx.commit().await.map_err(storage)?;
        Ok(n)
    }

    /// One commit (and one sync) for the whole batch and what joins it.
    async fn put_derived_many(&self, rows: &[DerivedRow]) -> Result<()> {
        if rows.is_empty() {
            return Ok(());
        }
        self.count("put_derived_many");
        self.writer.put(Vec::new(), rows.to_vec()).await
    }

    /// A trigger that does nothing but name a collation
    /// ([`connect_options`]). SQLite compiles a table's triggers into every
    /// insert, so a process without the collation cannot insert into
    /// `derived` at all, rows of other kinds included. It stops older
    /// processes only: this one passes, declared or not.
    async fn set_write_guard(&self, kind: &str, on: bool) -> Result<WriteGuard> {
        let name = guard_name(kind)?;
        let _turn = self.turn_for("set_write_guard").await?;
        let mut tx = begin_deferred(&self.pool).await.map_err(storage)?;
        for sql in guard_sql(kind, name, on) {
            sqlx::query(AssertSqlSafe(sql))
                .execute(&mut *tx)
                .await
                .map_err(storage)?;
        }
        tx.commit().await.map_err(storage)?;
        self.write_guard(kind).await
    }

    async fn write_guard(&self, kind: &str) -> Result<WriteGuard> {
        // Both, for inserts and for updates.
        let name = guard_name(kind)?;
        let set: bool = sqlx::query_scalar(
            "SELECT COUNT(*) = 2 FROM sqlite_master \
             WHERE type = 'trigger' AND tbl_name = 'derived' AND name IN (?, ?)",
        )
        .bind(format!("leep_guard_{name}"))
        .bind(format!("leep_guard_{name}_update"))
        .fetch_one(self.db_for("write_guard"))
        .await
        .map_err(storage)?;
        Ok(if set {
            WriteGuard::Set
        } else {
            WriteGuard::Unset
        })
    }

    async fn put_derived_declared(&self, kind: &str, rows: &[DerivedRow]) -> Result<()> {
        guard_name(kind)?;
        self.put_derived_many(rows).await
    }

    /// One commit, which other plain writes may share.
    async fn put_changeset_with_derived(
        &self,
        cs: &Changeset,
        rows: &[DerivedRow],
    ) -> Result<ChangesetId> {
        let (id, data) = self.encode(cs).await?;
        self.count("put_changeset_with_derived");
        self.writer.put(vec![(id, data)], rows.to_vec()).await?;
        Ok(id)
    }

    /// One transaction; whether the insert happened decides `if_new`.
    async fn put_changeset_with_derived_if_new(
        &self,
        cs: &Changeset,
        rows: &[DerivedRow],
        if_new: &[DerivedRow],
    ) -> Result<bool> {
        let (id, data) = self.encode(cs).await?;
        let _turn = self.turn_for("put_changeset_with_derived").await?;
        let mut tx = begin_immediate(&self.pool).await.map_err(storage)?;
        let inserted = self.insert_changeset(&mut tx, &id, &data).await?;
        put_rows(&mut tx, rows).await?;
        if inserted {
            put_rows(&mut tx, if_new).await?;
        }
        tx.commit().await.map_err(storage)?;
        Ok(inserted)
    }

    /// One commit, as for `put_changeset_with_derived`.
    async fn put_changesets_with_derived(
        &self,
        changesets: &[Changeset],
        rows: &[DerivedRow],
    ) -> Result<()> {
        if changesets.is_empty() && rows.is_empty() {
            return Ok(());
        }
        let mut encoded = Vec::with_capacity(changesets.len());
        for cs in changesets {
            encoded.push(self.encode(cs).await?);
        }
        self.count("put_changesets_with_derived");
        self.writer.put(encoded, rows.to_vec()).await
    }

    /// One immediate transaction; each insert decides its `if_new` rows.
    async fn put_changesets_with_derived_if_new(
        &self,
        changesets: &[Changeset],
        rows: &[DerivedRow],
        if_new: &[(ChangesetId, DerivedRow)],
    ) -> Result<Vec<ChangesetId>> {
        let mut encoded = Vec::with_capacity(changesets.len());
        for cs in changesets {
            encoded.push(self.encode(cs).await?);
        }
        let _turn = self.turn_for("put_changesets_with_derived").await?;
        let mut tx = begin_immediate(&self.pool).await.map_err(storage)?;
        let mut inserted = Vec::new();
        for (id, data) in &encoded {
            if self.insert_changeset(&mut tx, id, data).await? {
                inserted.push(*id);
            }
        }
        put_rows(&mut tx, rows).await?;
        let new: Vec<DerivedRow> = if_new
            .iter()
            .filter(|(id, _)| inserted.contains(id))
            .map(|(_, r)| r.clone())
            .collect();
        put_rows(&mut tx, &new).await?;
        tx.commit().await.map_err(storage)?;
        Ok(inserted)
    }

    async fn schema_version(&self) -> Result<Option<u64>> {
        let v: Option<i64> = sqlx::query_scalar("SELECT MAX(version) FROM schema_migrations")
            .fetch_one(self.db_for("schema_version"))
            .await
            .map_err(storage)?;
        Ok(Some(v.unwrap_or(0) as u64))
    }
}

#[cfg(test)]
mod ref_log_tests {
    use sqlx::Row;

    /// The log of one ref is read by its index, with and without a start.
    #[tokio::test]
    async fn one_refs_log_is_read_by_its_index() {
        let s = super::SqliteMetaStore::connect("sqlite::memory:")
            .await
            .unwrap();
        for before in [None, Some(9)] {
            let mut q = super::ref_log_query("EXPLAIN QUERY PLAN ", Some("main"), before, 5);
            let plan = q.build().fetch_all(&s.pool).await.unwrap();
            let plan: Vec<String> = plan.iter().map(|r| r.get("detail")).collect();
            assert!(plan[0].contains("(name=?"), "{plan:?}");
        }
    }
}

#[cfg(test)]
mod url_tests {
    use super::sqlite_url;

    #[test]
    fn drive_letters_after_the_third_slash_are_paths() {
        assert_eq!(
            sqlite_url("sqlite:///C:/leep/meta.db?mode=rwc"),
            "sqlite://C:/leep/meta.db?mode=rwc"
        );
        assert_eq!(
            sqlite_url(r"sqlite:///d:\leep\meta.db"),
            r"sqlite://d:\leep\meta.db"
        );
        for same in [
            "sqlite:///var/lib/leep/meta.db?mode=rwc",
            "sqlite://C:/leep/meta.db",
            "sqlite::memory:",
            "sqlite:///c",
        ] {
            assert_eq!(sqlite_url(same), same);
        }
    }
}
