use std::collections::{BTreeMap, BTreeSet};
use std::str::FromStr;
use std::sync::Arc;
use std::time::Duration;

use async_trait::async_trait;
use bytes::Bytes;
use leep_core::lane::Lane;
use leep_core::prefix::IdPrefix;
use leep_core::review_request::{
    NewReviewRequest, ReviewRequest, ReviewRequestFilter, ReviewRequestState,
};
use leep_core::store::{check_derived_swaps, guard_name, unix_now, DerivedSwap};
use leep_core::{
    check_land_key, check_ref_chain, Changeset, ChangesetId, DeleteStep, DerivedRow, Hash, LandId,
    LandRecord, MetaStore, RefLogEntry, RefStep, RefUpdateContext, Result, RowCount, WriteGuard,
};
use sqlx::postgres::{PgConnectOptions, PgPoolOptions};
use sqlx::{AssertSqlSafe, PgConnection, PgPool, Row};

use crate::codec::Codec;
use crate::drop::{self, nothing_left, Cursor, KEY_BATCH};
use crate::migrate::{self, AppliedMigration, Migration, MigrationReport, Session};
use crate::transaction::{begin, outside_transaction};
use crate::{
    derived_columns, land_columns, lands_in_order, log_entry,
    pg_log_insert_error as log_insert_error, pg_storage as storage, to_hash, to_id, unique,
    values_in_order, LandRow, LogRow, SchemaMode,
};

/// The compiled migration list (ADR 0023). Append only.
pub const MIGRATIONS: &[Migration] = &[
    Migration {
        version: 1,
        name: "initial",
        sql: include_str!("../migrations/postgres/0001_initial.sql"),
        satisfied_by: &["changesets", "refs", "derived", "ref_log", "ref_log_name"],
    },
    Migration {
        version: 2,
        name: "analyze_thresholds",
        sql: include_str!("../migrations/postgres/0002_analyze_thresholds.sql"),
        satisfied_by: &[],
    },
    Migration {
        version: 3,
        name: "changeset_dicts",
        sql: include_str!("../migrations/postgres/0003_changeset_dicts.sql"),
        satisfied_by: &[],
    },
    Migration {
        version: 4,
        name: "store_features",
        sql: include_str!("../migrations/postgres/0004_store_features.sql"),
        satisfied_by: &[],
    },
    Migration {
        version: 5,
        name: "land_ids",
        sql: include_str!("../migrations/postgres/0005_land_ids.sql"),
        satisfied_by: &[],
    },
    Migration {
        version: 6,
        name: "leases",
        sql: include_str!("../migrations/postgres/0006_leases.sql"),
        satisfied_by: &[],
    },
    Migration {
        version: 7,
        name: "changeset_stored_at",
        sql: include_str!("../migrations/postgres/0007_changeset_stored_at.sql"),
        satisfied_by: &[],
    },
    Migration {
        version: 8,
        name: "review_requests",
        sql: include_str!("../migrations/postgres/0008_review_requests.sql"),
        satisfied_by: &[],
    },
    Migration {
        version: 9,
        name: "sessions",
        sql: include_str!("../migrations/postgres/0009_sessions.sql"),
        satisfied_by: &[],
    },
    Migration {
        version: 10,
        name: "notes",
        sql: include_str!("../migrations/postgres/0010_notes.sql"),
        satisfied_by: &[],
    },
    Migration {
        version: 11,
        name: "events",
        sql: include_str!("../migrations/postgres/0011_events.sql"),
        satisfied_by: &[],
    },
    Migration {
        version: 12,
        name: "agent_identities",
        sql: include_str!("../migrations/postgres/0012_agent_identities.sql"),
        satisfied_by: &[],
    },
    Migration {
        version: 13,
        name: "note_anchors",
        sql: include_str!("../migrations/postgres/0013_note_anchors.sql"),
        satisfied_by: &[],
    },
];

/// Every table a bulk load fills, for [`PostgresMetaStore::analyze`].
pub(crate) const ANALYZE_TABLES: &str = "ANALYZE changesets, refs, derived, ref_log";

/// Serializes migrators. Servers older than ADR 0023 take it too, around
/// their `CREATE TABLE IF NOT EXISTS`.
const MIGRATE_LOCK: i64 = 7164737;

/// How long a migration waits for a table lock. `ALTER TABLE` takes ACCESS
/// EXCLUSIVE and queues behind any open transaction on the table (a backup
/// snapshot, `gc --unreachable --dry-run`); while it waits, every reader and
/// writer queues behind it. Failing fast keeps the store serving.
const MIGRATION_LOCK_TIMEOUT: &str = "5s";

/// Taken after a ref changes and before its log row is inserted, so `seq`
/// order is commit order. Nothing waits on a row lock while holding it.
/// The index warmer's ref-log tail (`leep_derive::warm`) depends on this:
/// it reads entries above the last `seq` it saw, which is only complete if
/// no transaction can commit a lower `seq` after a higher one is visible.
/// `seq` may still have gaps (a rolled-back insert consumes its value).
const LOG_LOCK: i64 = 7164738;

/// Connections reserved for lease calls of every scope: one renewal
/// statement per process and scope every renew interval, plus the odd
/// claim or release.
const LEASE_POOL_SIZE: u32 = 2;

/// Planned on each new connection of a warm floor, to load the catalog
/// entries of the tables data calls use; returns no row.
const TOUCH_DATA: &str = "SELECT 1 FROM changesets, refs, ref_log, derived LIMIT 0";

/// [`TOUCH_DATA`] for the lease pool.
const TOUCH_LEASES: &str = "SELECT 1 FROM leases LIMIT 0";

pub struct PostgresMetaStore {
    pub(crate) pool: PgPool,
    /// Data calls of tasks in [`Lane::Land`] (ADR 0067): land leaders and
    /// their ref moves, so request handlers holding every connection of
    /// `pool` cannot queue the task every land on a ref waits for. `None`
    /// (`--meta-land-pool-size 0`) shares `pool`. Connects on first use.
    pub(crate) land_pool: Option<PgPool>,
    /// Data calls of tasks in [`Lane::Index`] (ADR 0073): the index warmer,
    /// so queries scanning past a lagging index cannot starve the task that
    /// closes the lag. `None` (`--meta-index-pool-size 0`) shares `pool`.
    /// Connects on first use.
    pub(crate) index_pool: Option<PgPool>,
    /// Lease calls only (ADR 0056), every scope, so a renewal never waits
    /// for a connection behind data traffic: a lease not renewed in time is
    /// taken over. Connects on first use.
    pub(crate) lease_pool: PgPool,
    /// Changeset dictionaries (ADR 0053).
    /// Shared with the blocking threads that decode large rows.
    pub(crate) codec: Arc<Codec>,
    /// How much the changesets read within a budget hold per byte sent.
    pub(crate) held_per_sent: Arc<crate::HeldPerSent>,
    /// Whether the schema has `changeset_dicts`: tests open stores with
    /// shorter migration lists.
    pub(crate) has_dicts: bool,
    /// Whether `changesets` has `stored_at` (ADR 0059).
    pub(crate) has_stored_at: bool,
    /// Whether the schema has the review request tables (ADR 0086).
    pub(crate) has_review_requests: bool,
    /// Sessions (ADR 0095), when the schema has their tables.
    pub(crate) coord: Option<std::sync::Arc<dyn leep_core::coord::CoordStore>>,
    /// Delegated identities (ADR 0112), from migration 0012.
    pub(crate) identities: Option<std::sync::Arc<dyn leep_core::agent::IdentityStore>>,
    /// Whether the schema has `store_features` (ADR 0055).
    pub(crate) has_features: bool,
    /// Tops the pools up to their warm floor (ADR 0084); `None` without
    /// one.
    pub(crate) keeper: Option<crate::pool_floor::Keeper>,
    /// The `pool` label of the data pool in metrics: `data`, or `compact`
    /// for the automatic compaction's own store (ADR 0101), so its
    /// statements and connection are not counted as the server's.
    pub(crate) data_label: &'static str,
    /// The connection holding the automatic compaction's advisory lock
    /// (ADR 0101), from the lease pool, while a step runs.
    pub(crate) compact_lock: tokio::sync::Mutex<Option<crate::transaction::SessionLock>>,
}

impl PostgresMetaStore {
    /// Connect and migrate, using the connection's default schema.
    pub async fn connect(url: &str) -> Result<Self> {
        Self::connect_with(url, SchemaMode::Migrate).await
    }

    /// Connect; with [`SchemaMode::RequireCurrent`] refuse instead of
    /// migrating when the schema is not current.
    pub async fn connect_with(url: &str, mode: SchemaMode) -> Result<Self> {
        Self::connect_with_pool(url, mode, crate::DEFAULT_POSTGRES_POOL_SIZE).await
    }

    /// [`connect_with`](Self::connect_with), opening at most `pool_size`
    /// connections.
    pub async fn connect_with_pool(url: &str, mode: SchemaMode, pool_size: u32) -> Result<Self> {
        Self::open(url, None, mode, MIGRATIONS, Pools::new(pool_size), None).await
    }

    /// [`connect_with_pool`](Self::connect_with_pool), with every statement
    /// on the data pool bounded by `statement_timeout` (Postgres cancels it
    /// and the call fails). Lease calls, migrations and schema creation are
    /// not bounded.
    pub async fn connect_with_options(
        url: &str,
        mode: SchemaMode,
        pool_size: u32,
        statement_timeout: Option<Duration>,
    ) -> Result<Self> {
        let pools = Pools::new(pool_size);
        Self::open(url, None, mode, MIGRATIONS, pools, statement_timeout).await
    }

    /// [`connect_with_options`](Self::connect_with_options), with
    /// `land_pool_size` connections reserved for land leaders (ADR 0067)
    /// instead of [`default_land_pool_size`](crate::default_land_pool_size);
    /// 0 reserves none.
    pub async fn connect_with_lanes(
        url: &str,
        mode: SchemaMode,
        pool_size: u32,
        land_pool_size: u32,
        statement_timeout: Option<Duration>,
    ) -> Result<Self> {
        let pools = Pools {
            land: land_pool_size,
            ..Pools::new(pool_size)
        };
        Self::open(url, None, mode, MIGRATIONS, pools, statement_timeout).await
    }

    /// [`connect_with_lanes`](Self::connect_with_lanes), with
    /// `index_pool_size` connections reserved for the index warmer (ADR
    /// 0073) instead of
    /// [`default_index_pool_size`](crate::default_index_pool_size); 0
    /// reserves none.
    pub async fn connect_with_pools(
        url: &str,
        mode: SchemaMode,
        pool_size: u32,
        land_pool_size: u32,
        index_pool_size: u32,
        statement_timeout: Option<Duration>,
    ) -> Result<Self> {
        let pools = Pools {
            data: pool_size,
            land: land_pool_size,
            index: index_pool_size,
            min: 0,
        };
        Self::open(url, None, mode, MIGRATIONS, pools, statement_timeout).await
    }

    /// [`connect_with_pools`](Self::connect_with_pools), keeping a warm
    /// floor of connections open in every pool from the start (ADR 0084):
    /// `min` in the data pool and up to `min` in the land pool, one in the
    /// index pool and one in the lease pool. 0 opens each on first use, as
    /// a store opened for one command should.
    pub async fn connect_with_floor(
        url: &str,
        mode: SchemaMode,
        pool_size: u32,
        land_pool_size: u32,
        index_pool_size: u32,
        min: u32,
        statement_timeout: Option<Duration>,
    ) -> Result<Self> {
        let pools = Pools {
            data: pool_size,
            land: land_pool_size,
            index: index_pool_size,
            min,
        };
        Self::open(url, None, mode, MIGRATIONS, pools, statement_timeout).await
    }

    /// [`connect_with_floor`](Self::connect_with_floor) in `schema`, for
    /// tests of the floor.
    #[doc(hidden)]
    pub async fn connect_with_schema_and_floor(
        url: &str,
        schema: &str,
        pool_size: u32,
        min: u32,
    ) -> Result<Self> {
        let pools = Pools {
            min,
            ..Pools::new(pool_size)
        };
        let schema = Some(schema.to_string());
        Self::open(url, schema, SchemaMode::Migrate, MIGRATIONS, pools, None).await
    }

    /// A store in `schema` with the given pool sizes, for tests of the land
    /// lane.
    #[doc(hidden)]
    pub async fn connect_with_schema_and_lanes(
        url: &str,
        schema: &str,
        pool_size: u32,
        land_pool_size: u32,
    ) -> Result<Self> {
        let pools = Pools {
            land: land_pool_size,
            ..Pools::new(pool_size)
        };
        let schema = Some(schema.to_string());
        Self::open(url, schema, SchemaMode::Migrate, MIGRATIONS, pools, None).await
    }

    /// A store in `schema` with every pool size given, for tests of the
    /// index lane.
    #[doc(hidden)]
    pub async fn connect_with_schema_and_pools(
        url: &str,
        schema: &str,
        pool_size: u32,
        land_pool_size: u32,
        index_pool_size: u32,
    ) -> Result<Self> {
        let pools = Pools {
            data: pool_size,
            land: land_pool_size,
            index: index_pool_size,
            min: 0,
        };
        let schema = Some(schema.to_string());
        Self::open(url, schema, SchemaMode::Migrate, MIGRATIONS, pools, None).await
    }

    /// A store in `schema` whose data pool bounds statements, for tests of
    /// that bound.
    #[doc(hidden)]
    pub async fn connect_with_schema_and_timeout(
        url: &str,
        schema: &str,
        statement_timeout: Duration,
    ) -> Result<Self> {
        Self::open(
            url,
            Some(schema.to_string()),
            SchemaMode::Migrate,
            MIGRATIONS,
            Pools::new(crate::DEFAULT_POSTGRES_POOL_SIZE),
            Some(statement_timeout),
        )
        .await
    }

    /// Like [`connect`](Self::connect), but keeps all tables in `schema`
    /// (created if missing). Lets several stores share one database.
    pub async fn connect_with_schema(url: &str, schema: &str) -> Result<Self> {
        Self::open(
            url,
            Some(schema.to_string()),
            SchemaMode::Migrate,
            MIGRATIONS,
            Pools::new(crate::DEFAULT_POSTGRES_POOL_SIZE),
            None,
        )
        .await
    }

    /// [`connect_with_schema`](Self::connect_with_schema) with a mode and an
    /// explicit migration list, so tests can inject steps.
    #[doc(hidden)]
    pub async fn connect_with_migrations(
        url: &str,
        schema: Option<&str>,
        mode: SchemaMode,
        migrations: &[Migration],
    ) -> Result<Self> {
        Self::open(
            url,
            schema.map(str::to_string),
            mode,
            migrations,
            Pools::new(crate::DEFAULT_POSTGRES_POOL_SIZE),
            None,
        )
        .await
    }

    /// Apply pending migrations, or with `dry_run` only report them.
    pub async fn migrate(url: &str, dry_run: bool) -> Result<MigrationReport> {
        Self::migrate_with(url, None, MIGRATIONS, dry_run).await
    }

    #[doc(hidden)]
    pub async fn migrate_with(
        url: &str,
        schema: Option<&str>,
        migrations: &[Migration],
        dry_run: bool,
    ) -> Result<MigrationReport> {
        let pool = Self::pool(
            url,
            schema.map(str::to_string),
            crate::DEFAULT_POSTGRES_POOL_SIZE,
            0,
            None,
        )
        .await?;
        let r = Self::run(&pool, migrations, !dry_run).await;
        pool.close().await;
        r
    }

    /// Refresh the planner statistics of every table. Autovacuum would get
    /// there, but only a minute or more after a bulk load ends, and the
    /// queries that run right after one (deriving indexes over what was just
    /// imported) are the ones a stale estimate hurts (ADR 0042).
    pub async fn analyze(&self) -> Result<()> {
        use sqlx::Executor;
        self.pool
            .execute(ANALYZE_TABLES)
            .await
            .map(|_| ())
            .map_err(storage)
    }

    async fn open(
        url: &str,
        schema: Option<String>,
        mode: SchemaMode,
        migrations: &[Migration],
        pools: Pools,
        statement_timeout: Option<Duration>,
    ) -> Result<Self> {
        let floor = pools.floor();
        let pool = Self::pool(
            url,
            schema.clone(),
            pools.data,
            floor.data,
            statement_timeout,
        )
        .await?;
        let report = Self::run(&pool, migrations, mode == SchemaMode::Migrate).await?;
        if mode == SchemaMode::RequireCurrent {
            migrate::require_current(&report)?;
        }
        let opts = PgConnectOptions::from_str(url).map_err(storage)?;
        let own_plans = sets_plan_mode(&opts);
        // Bounded like the data pool: the leader's statements were on it
        // before, and the same runaway statement would hold a connection.
        let land_pool = (pools.land > 0).then(|| {
            Self::options(
                schema.clone(),
                pools.land,
                floor.land,
                statement_timeout,
                TOUCH_DATA,
                own_plans,
            )
            .connect_lazy_with(opts.clone())
        });
        // Bounded too: the warmer's statements were on the data pool.
        let index_pool = (pools.index > 0).then(|| {
            Self::options(
                schema.clone(),
                pools.index,
                floor.index,
                statement_timeout,
                TOUCH_DATA,
                own_plans,
            )
            .connect_lazy_with(opts.clone())
        });
        // No `statement_timeout`: each lease call is bounded by the client
        // instead (`leases::LEASE_CALL_LIMIT`), which also covers a statement
        // that never reached Postgres, and closes the connection.
        let lease_pool = Self::options(
            schema,
            LEASE_POOL_SIZE,
            floor.lease,
            None,
            TOUCH_LEASES,
            own_plans,
        )
        .acquire_timeout(crate::leases::LEASE_POOL_WAIT)
        .connect_lazy_with(opts);
        let mut store = Self::with_pool(pool, lease_pool, migrations);
        store.land_pool = land_pool;
        store.index_pool = index_pool;
        crate::features::check(&store.features().await?)?;
        store.load_dicts().await?;
        if pools.min > 0 {
            let floors = store.floors(floor);
            crate::pool_floor::fill_all(&floors, crate::pool_floor::OPEN_TIMEOUT).await;
            store.keeper = Some(crate::pool_floor::spawn_keeper(floors));
        }
        Ok(store)
    }

    /// Each pool with its warm floor (ADR 0084).
    fn floors(&self, floor: Floor) -> Vec<crate::pool_floor::Floor> {
        use crate::pool_floor::Floor as F;
        let mut floors = vec![F {
            name: "data",
            pool: self.pool.clone(),
            min: floor.data,
        }];
        if let Some(pool) = &self.land_pool {
            floors.push(F {
                name: "land",
                pool: pool.clone(),
                min: floor.land,
            });
        }
        if let Some(pool) = &self.index_pool {
            floors.push(F {
                name: "index",
                pool: pool.clone(),
                min: floor.index,
            });
        }
        floors.push(F {
            name: "lease",
            pool: self.lease_pool.clone(),
            min: floor.lease,
        });
        floors
    }

    /// The data pool's warm floor, for tests: 0 when it opens on first use.
    #[doc(hidden)]
    pub fn data_pool_floor(&self) -> u32 {
        self.pool.options().get_min_connections()
    }

    /// Open connections per pool, for tests of the warm floor: data, land,
    /// index and lease (0 for a lane pool the store does not have).
    #[doc(hidden)]
    pub fn open_connections(&self) -> [u32; 4] {
        let size = |p: &Option<PgPool>| p.as_ref().map_or(0, PgPool::size);
        [
            self.pool.size(),
            size(&self.land_pool),
            size(&self.index_pool),
            self.lease_pool.size(),
        ]
    }

    async fn pool(
        url: &str,
        schema: Option<String>,
        max: u32,
        min: u32,
        statement_timeout: Option<Duration>,
    ) -> Result<PgPool> {
        let opts = PgConnectOptions::from_str(url).map_err(storage)?;
        if let Some(schema) = &schema {
            let quoted = quote_ident(schema);
            let admin = PgPoolOptions::new()
                .max_connections(1)
                .connect_with(opts.clone())
                .await
                .map_err(storage)?;
            sqlx::query(AssertSqlSafe(format!(
                "CREATE SCHEMA IF NOT EXISTS {quoted}"
            )))
            .execute(&admin)
            .await
            .map_err(storage)?;
            admin.close().await;
        }
        // `connect_with` would open a floor of `min` as part of the open and
        // fail it for a floor short of its goal; one connection proves the
        // database is there, and the floor is opened with the others.
        let own_plans = sets_plan_mode(&opts);
        // Hundreds of requests at once may wait for this pool, and a warning
        // for each is a cost of its own. On the small reserves a slow wait
        // is rare and matters, so it stays a warning there.
        let pool = Self::options(schema, max, min, statement_timeout, TOUCH_DATA, own_plans)
            .acquire_slow_level(log::LevelFilter::Debug)
            .connect_lazy_with(opts);
        drop(pool.acquire().await.map_err(storage)?);
        Ok(pool)
    }

    /// `statement_timeout` is set per connection because sqlx never cancels
    /// a statement whose future is dropped: without it, a query of a request
    /// cut off by the server's request timeout runs on in Postgres to the
    /// end, holding its connection and locks.
    ///
    /// A pool with a warm floor (`min` > 0) also plans `touch` on each new
    /// connection: a backend loads a table's catalog entries on its first
    /// statement on it, 1-2 ms a table, and the floor's connections would
    /// otherwise each pay that inside a request (ADR 0084).
    ///
    /// Every connection also asks for the session limits of
    /// [`crate::session_limits`], and is used without those it is refused.
    ///
    /// Statements are planned for their own parameters unless the URL picks
    /// a `plan_cache_mode` itself (`own_plans`). After five runs of a
    /// prepared statement Postgres may keep one generic plan. It cannot use
    /// an index for a filter like `$1 IS NULL OR name = $1`, and one made
    /// while a table was small goes on reading all of it as it grows. Set
    /// here and not in the startup packet: PgBouncer refuses a connection
    /// with startup `options`.
    fn options(
        schema: Option<String>,
        max: u32,
        min: u32,
        statement_timeout: Option<Duration>,
        touch: &'static str,
        own_plans: bool,
    ) -> PgPoolOptions {
        let timeout = statement_timeout
            .filter(|t| !t.is_zero())
            .map(|t| format!("SET statement_timeout = {}", t.as_millis().max(1)));
        // sqlx reopens a connection of the floor right after its reaper
        // closes one; `pool_floor` opens it at the start.
        PgPoolOptions::new()
            .max_connections(max.max(1))
            .min_connections(min.min(max.max(1)))
            .test_before_acquire(false)
            .before_acquire(|conn, _| Box::pin(outside_transaction(conn)))
            .after_connect(move |conn, _| {
                let set = schema
                    .as_ref()
                    .map(|s| format!("SET search_path TO {}", quote_ident(s)));
                let timeout = timeout.clone();
                Box::pin(async move {
                    if let Some(set) = set {
                        sqlx::query(AssertSqlSafe(set)).execute(&mut *conn).await?;
                    }
                    if let Some(timeout) = timeout {
                        sqlx::query(AssertSqlSafe(timeout))
                            .execute(&mut *conn)
                            .await?;
                    }
                    if !own_plans {
                        sqlx::query("SET plan_cache_mode = force_custom_plan")
                            .execute(&mut *conn)
                            .await?;
                    }
                    crate::session_limits::apply(conn, crate::session_limits::SETTINGS).await;
                    if min > 0 {
                        // Fails before the first migration; the connection
                        // is fine either way.
                        let _ = sqlx::raw_sql(touch).execute(&mut *conn).await;
                    }
                    Ok(())
                })
            })
    }

    /// One transaction under the advisory lock, so servers starting together
    /// migrate once and the rest find it done. A read-only look takes no lock.
    async fn run(pool: &PgPool, migrations: &[Migration], write: bool) -> Result<MigrationReport> {
        let mut tx = begin(pool).await.map_err(storage)?;
        // A migration may rewrite a large table, and waits for another
        // server's; the data pool's statement bound is not meant for it.
        sqlx::query("SET LOCAL statement_timeout = 0")
            .execute(&mut *tx)
            .await
            .map_err(storage)?;
        // Nor the idle limit: a migration step may compute between its
        // statements.
        sqlx::query(crate::session_limits::NO_IDLE_LIMIT)
            .execute(&mut *tx)
            .await
            .map_err(storage)?;
        if write {
            sqlx::query("SELECT pg_advisory_xact_lock($1)")
                .bind(MIGRATE_LOCK)
                .execute(&mut *tx)
                .await
                .map_err(storage)?;
            // After the advisory lock, which may rightly wait for another
            // migrator.
            sqlx::query(AssertSqlSafe(format!(
                "SET LOCAL lock_timeout = '{MIGRATION_LOCK_TIMEOUT}'"
            )))
            .execute(&mut *tx)
            .await
            .map_err(storage)?;
        }
        let report = migrate::drive(&mut PgSession(&mut tx), migrations, write).await?;
        tx.commit().await.map_err(storage)?;
        Ok(report)
    }
}

/// Kinds with fewer rows than this are counted, not estimated; counting
/// this many takes milliseconds.
const EXACT_UP_TO: i64 = 100_000;

/// `reltuples`, and the most common values of `kind` with their frequencies.
type StatsRow = (f64, Option<Vec<String>>, Option<Vec<f64>>);

impl PostgresMetaStore {
    /// Rows of `kind` by the last `ANALYZE`: the table's row estimate times
    /// the kind's frequency among its most common values. `None` when the
    /// table was never analyzed or the kind is not among them.
    async fn planner_rows(&self, kind: &str) -> Result<Option<u64>> {
        let row: Option<StatsRow> = sqlx::query_as(
            "SELECT c.reltuples::float8, s.most_common_vals::text::text[], \
                    s.most_common_freqs::float8[] \
             FROM pg_class c JOIN pg_namespace n ON n.oid = c.relnamespace \
             LEFT JOIN pg_stats s ON s.schemaname = n.nspname AND s.tablename = c.relname \
                 AND s.attname = 'kind' \
             WHERE c.oid = 'derived'::regclass",
        )
        .fetch_optional(self.db_for("planner_rows"))
        .await
        .map_err(storage)?;
        let Some((tuples, Some(vals), Some(freqs))) = row else {
            return Ok(None);
        };
        if tuples <= 0.0 {
            return Ok(None);
        }
        Ok(vals
            .iter()
            .zip(&freqs)
            .find(|(v, _)| v.as_str() == kind)
            .map(|(_, f)| (tuples * f).round() as u64))
    }
}

/// What the database `conn` is open on needs from the migrations, read
/// without writing: the checks `connect_with` makes before it migrates, so
/// a schema it would refuse is refused with the same error.
pub(crate) async fn schema_report(conn: &mut PgConnection) -> Result<MigrationReport> {
    migrate::drive(&mut PgSession(conn), MIGRATIONS, false).await
}

struct PgSession<'a>(&'a mut PgConnection);

#[async_trait]
impl Session for PgSession<'_> {
    async fn objects(&mut self) -> Result<BTreeSet<String>> {
        let rows = sqlx::query(
            "SELECT tablename::text FROM pg_tables WHERE schemaname = current_schema() \
             UNION ALL \
             SELECT indexname::text FROM pg_indexes WHERE schemaname = current_schema()",
        )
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
            "CREATE TABLE IF NOT EXISTS schema_migrations (version BIGINT PRIMARY KEY, \
             name TEXT NOT NULL, applied_at BIGINT NOT NULL, checksum TEXT NOT NULL)",
        )
        .execute(&mut *self.0)
        .await
        .map_err(storage)?;
        Ok(())
    }

    async fn execute(&mut self, sql: &'static str) -> Result<()> {
        use sqlx::Executor;
        // A bare string takes the multi-statement path.
        self.0.execute(sql).await.map(|_| ()).map_err(|e| {
            // 55P03 lock_not_available: `lock_timeout` expired.
            if e.as_database_error().and_then(|d| d.code()).as_deref() == Some("55P03") {
                storage(format!(
                    "could not lock a table within {MIGRATION_LOCK_TIMEOUT}: a long \
                     transaction holds it (a backup, gc --unreachable --dry-run?). \
                     Nothing was changed; retry when it has finished ({e})"
                ))
            } else {
                storage(e)
            }
        })
    }

    async fn record(&mut self, m: &AppliedMigration) -> Result<()> {
        sqlx::query(
            "INSERT INTO schema_migrations (version, name, applied_at, checksum) \
             VALUES ($1, $2, $3, $4)",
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

/// Whether the URL's `options` (or `PGOPTIONS`) set `plan_cache_mode`, in
/// either spelling Postgres takes.
fn sets_plan_mode(opts: &PgConnectOptions) -> bool {
    opts.get_options().is_some_and(|o| {
        o.replace('-', "_")
            .to_ascii_lowercase()
            .contains("plan_cache_mode")
    })
}

/// The ref log's statement, one per filter. Not `$1 IS NULL OR name = $1`:
/// under a generic plan that form cannot use `ref_log_name` and reads the
/// log of every ref. A page of one ref's log compares `(name, seq)`, which
/// only that index serves, for the same reason.
pub(crate) fn ref_log_sql(by_name: bool, before: bool) -> &'static str {
    match (by_name, before) {
        (true, true) => {
            "SELECT seq, name, old_target, new_target, time, actor, operation, message, \
             land_id, land_changeset FROM ref_log \
             WHERE name = $1 AND (name, seq) < ($1, $2) ORDER BY seq DESC LIMIT $3"
        }
        (true, false) => {
            "SELECT seq, name, old_target, new_target, time, actor, operation, message, \
             land_id, land_changeset FROM ref_log \
             WHERE name = $1 ORDER BY seq DESC LIMIT $2"
        }
        (false, true) => {
            "SELECT seq, name, old_target, new_target, time, actor, operation, message, \
             land_id, land_changeset FROM ref_log \
             WHERE seq < $1 ORDER BY seq DESC LIMIT $2"
        }
        (false, false) => {
            "SELECT seq, name, old_target, new_target, time, actor, operation, message, \
             land_id, land_changeset FROM ref_log ORDER BY seq DESC LIMIT $1"
        }
    }
}

fn quote_ident(s: &str) -> String {
    format!("\"{}\"", s.replace('"', "\"\""))
}

/// Connections checked out by
/// [`hold_data_pool`](PostgresMetaStore::hold_data_pool), returned on drop.
#[doc(hidden)]
pub struct HeldConnections(#[allow(dead_code)] Vec<sqlx::pool::PoolConnection<sqlx::Postgres>>);

/// Connections per pool, as `--meta-pool-size`, `--meta-land-pool-size`
/// and `--meta-index-pool-size` set them.
#[derive(Debug, Clone, Copy)]
pub(crate) struct Pools {
    data: u32,
    land: u32,
    index: u32,
    /// The warm floor (ADR 0084); 0 opens every pool on first use.
    min: u32,
}

impl Pools {
    fn new(data: u32) -> Self {
        Self {
            data,
            land: crate::default_land_pool_size(data),
            index: crate::default_index_pool_size(data),
            min: 0,
        }
    }

    /// Connections kept open per pool: `min` of the data pool and of the
    /// land reserve (all of it at the defaults: one land leader per ref
    /// and its ref move), and one each of the index and lease pools, whose
    /// single loops use one at a time.
    fn floor(&self) -> Floor {
        let m = self.min;
        Floor {
            data: m.min(self.data.max(1)),
            land: m.min(self.land),
            index: m.min(1).min(self.index),
            lease: m.min(1),
        }
    }
}

/// See [`Pools::floor`].
#[derive(Debug, Clone, Copy)]
struct Floor {
    data: u32,
    land: u32,
    index: u32,
    lease: u32,
}

/// Bring `leep_meta_pool_connections` for pool `name` up to date.
pub(crate) fn pool_gauges(name: &'static str, pool: &PgPool) {
    let size = pool.size();
    let idle = u32::try_from(pool.num_idle()).unwrap_or(u32::MAX).min(size);
    metrics::gauge!("leep_meta_pool_connections", "pool" => name, "state" => "in_use")
        .set(f64::from(size - idle));
    metrics::gauge!("leep_meta_pool_connections", "pool" => name, "state" => "idle")
        .set(f64::from(idle));
}

impl PostgresMetaStore {
    /// The pool the running task's data call `op` draws on (ADR 0067,
    /// 0073), with the connection gauges of that pool brought up to date
    /// and the call counted in `leep_meta_statements_total` (ADR 0081):
    /// one query, or one transaction, per call of this.
    fn db_for(&self, op: &'static str) -> &PgPool {
        let lane = leep_core::lane::current();
        let (name, pool) = match (lane, &self.land_pool, &self.index_pool) {
            (Lane::Land, Some(land), _) => ("land", land),
            (Lane::Index, _, Some(index)) => ("index", index),
            _ => (self.data_label, &self.pool),
        };
        pool_gauges(name, pool);
        metrics::counter!("leep_meta_statements_total", "op" => op, "pool" => name).increment(1);
        pool
    }

    /// Connections the land pool may open; 0 when it shares the data pool.
    pub fn land_pool_size(&self) -> u32 {
        self.land_pool
            .as_ref()
            .map_or(0, |p| p.options().get_max_connections())
    }

    /// Connections the index pool may open; 0 when it shares the data pool.
    pub fn index_pool_size(&self) -> u32 {
        self.index_pool
            .as_ref()
            .map_or(0, |p| p.options().get_max_connections())
    }

    /// Check out every connection of the data pool and keep them until the
    /// result is dropped, so tests can saturate it.
    #[doc(hidden)]
    pub async fn hold_data_pool(&self) -> Result<HeldConnections> {
        let mut held = Vec::new();
        for _ in 0..self.pool.options().get_max_connections() {
            held.push(self.pool.acquire().await.map_err(storage)?);
        }
        Ok(HeldConnections(held))
    }

    fn with_pool(pool: PgPool, lease_pool: PgPool, migrations: &[Migration]) -> Self {
        let coord = migrations
            .iter()
            .any(|m| m.version >= crate::coord::SESSIONS_SCHEMA_VERSION)
            .then(|| {
                std::sync::Arc::new(crate::coord::PgCoordStore {
                    pool: pool.clone(),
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
                std::sync::Arc::new(crate::agents::PgIdentityStore { pool: pool.clone() })
                    as std::sync::Arc<dyn leep_core::agent::IdentityStore>
            });
        Self {
            pool,
            land_pool: None,
            index_pool: None,
            lease_pool,
            codec: Arc::default(),
            held_per_sent: Arc::default(),
            has_dicts: migrations
                .iter()
                .any(|m| m.version >= crate::compact::DICTS_SCHEMA_VERSION),
            has_features: migrations
                .iter()
                .any(|m| m.version >= crate::features::FEATURES_SCHEMA_VERSION),
            has_stored_at: migrations
                .iter()
                .any(|m| m.version >= crate::STORED_AT_SCHEMA_VERSION),
            has_review_requests: migrations
                .iter()
                .any(|m| m.version >= crate::review_requests::REVIEW_REQUESTS_SCHEMA_VERSION),
            coord,
            identities,
            keeper: None,
            data_label: "data",
            compact_lock: tokio::sync::Mutex::new(None),
        }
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
        sqlx::query(
            "INSERT INTO store_features (name, added_at) VALUES ($1, $2) ON CONFLICT DO NOTHING",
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
            sqlx::query("DELETE FROM store_features WHERE name = $1")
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
            let data: Vec<u8> =
                sqlx::query_scalar("SELECT data FROM changeset_dicts WHERE id = $1")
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
}

/// [`PostgresMetaStore::get_changesets_within`]: positions `n` of `$1`
/// (from 1) while the bytes sent before them are under `$2`, and always
/// the first. `octet_length` gives a value's length as sent, with any
/// compression of Postgres's own undone, without reading it.
/// Each id is looked up by its own index probe: as a join, Postgres planned
/// a scan of every changeset for a few hundred ids.
const WITHIN: &str = "SELECT n, data FROM (\
     SELECT r.n, c.data, sum(coalesce(octet_length(c.data), 0)) OVER (ORDER BY r.n) \
     - coalesce(octet_length(c.data), 0) AS before \
     FROM unnest($1::bytea[]) WITH ORDINALITY AS r(id, n) \
     LEFT JOIN LATERAL (SELECT data FROM changesets WHERE id = r.id LIMIT 1) c ON true) w \
     WHERE before < $2 OR n = 1 ORDER BY n";

/// Run first in a walk step's transaction; see [`PostgresMetaStore::walk_step`].
pub(crate) const NO_INDEX_PATHS: &str = "SELECT set_config('enable_indexscan', 'off', true), \
     set_config('enable_indexonlyscan', 'off', true), \
     set_config('enable_bitmapscan', 'off', true)";

/// One walk step: the rows of kinds `$1` on pages `[$2, $3)`, counted per kind.
pub(crate) const WALK_DELETE: &str = "WITH gone AS (DELETE FROM derived \
     WHERE ctid >= $2::tid AND ctid < $3::tid AND kind = ANY($1) RETURNING kind) \
     SELECT kind, count(*) FROM gone GROUP BY kind";

impl PostgresMetaStore {
    /// Pages in `derived` now; a walk ends when it reaches the current end.
    async fn derived_pages(&self) -> Result<u64> {
        let n: i64 = sqlx::query_scalar(
            "SELECT pg_relation_size('derived') / current_setting('block_size')::bigint",
        )
        .fetch_one(self.db_for("derived_pages"))
        .await
        .map_err(storage)?;
        Ok(n as u64)
    }

    /// Delete the rows of `kinds` on pages `[at, at + span)`. Index paths are
    /// switched off for the statement: with an estimate of a row or two for
    /// a kind (ADR 0042) Postgres would otherwise walk the whole kind
    /// through the primary key for every page range.
    async fn walk_step(&self, kinds: &[&str], at: u64, span: u64) -> Result<DeleteStep> {
        let pages = self.derived_pages().await?;
        let mut deleted = vec![0; kinds.len()];
        if at >= pages {
            return Ok(DeleteStep {
                deleted,
                next: None,
                done: pages,
                total: pages,
                unit: "pages",
            });
        }
        // Block numbers are 32 bits; the last range ends past every block.
        let end = (at + span).min(u64::from(u32::MAX));
        let started = std::time::Instant::now();
        let mut tx = begin(self.db_for("walk_step")).await.map_err(storage)?;
        sqlx::query(NO_INDEX_PATHS)
            .execute(&mut *tx)
            .await
            .map_err(storage)?;
        let gone: Vec<(String, i64)> = sqlx::query_as(WALK_DELETE)
            .bind(kinds)
            .bind(format!("({at},0)"))
            .bind(format!("({end},0)"))
            .fetch_all(&mut *tx)
            .await
            .map_err(storage)?;
        tx.commit().await.map_err(storage)?;
        drop::tally(
            kinds,
            &mut deleted,
            gone.into_iter().map(|(k, n)| (k, n as u64)),
        );
        let next = Cursor::Walk {
            at: end,
            span: drop::next_span(span, started.elapsed()),
        };
        Ok(DeleteStep {
            deleted,
            next: Some(next.encode()),
            done: end.min(pages),
            total: pages,
            unit: "pages",
        })
    }

    /// Delete the next [`KEY_BATCH`] rows of `kinds[kind]` after `after`, by
    /// one ordered walk of the primary key deleted by `ctid`: a plan no
    /// estimate can change (ADR 0042). The cursor moves past every row the
    /// batch selected, so dead index entries of earlier batches are not
    /// walked again.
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
        let (last, n): (Option<Vec<u8>>, i64) = sqlx::query_as(
            "WITH batch AS MATERIALIZED ( \
               SELECT ctid, key FROM derived WHERE kind = $1 AND key > $2 ORDER BY key LIMIT $3), \
             gone AS (DELETE FROM derived \
               WHERE ctid = ANY(ARRAY(SELECT ctid FROM batch)) RETURNING 1) \
             SELECT (SELECT key FROM batch ORDER BY key DESC LIMIT 1), (SELECT count(*) FROM gone)",
        )
        .bind(name)
        .bind(after)
        .bind(KEY_BATCH)
        .fetch_one(self.db_for("keys_step"))
        .await
        .map_err(storage)?;
        deleted[kind] = n as u64;
        let done = done + n as u64;
        let next = match last {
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

/// What sets or removes the write guard `name` of `kind`: each statement
/// with the lock it may wait for, for [`guard_lock_error`].
pub(crate) fn guard_sql(kind: &str, name: &str, on: bool) -> [(&'static str, String); 2] {
    // CREATE TRIGGER waits for writers of `derived`, DROP TRIGGER for any
    // transaction that uses it, a read included.
    let on_create = "its lock on `derived`, behind a long write";
    let on_drop = "its lock on `derived`, behind a long transaction that uses it";
    let on_function = "the lock on its trigger function, held by another change to it";
    if on {
        // The kind and the name are constants of this binary.
        [
            (on_function, format!(
                "CREATE OR REPLACE FUNCTION leep_guard_{name}() RETURNS trigger \
                 LANGUAGE plpgsql AS $$ BEGIN \
                 IF current_setting('leep.{name}', true) IS DISTINCT FROM 'on' THEN \
                   RAISE EXCEPTION 'this store needs a newer leep-server to write % rows', NEW.kind \
                     USING HINT = 'upgrade this server (ADR 0128)'; \
                 END IF; RETURN NEW; END $$"
            )),
            (on_create, format!(
                "CREATE OR REPLACE TRIGGER leep_guard_{name} \
                 BEFORE INSERT OR UPDATE ON derived FOR EACH ROW \
                 WHEN (NEW.kind = '{kind}') EXECUTE FUNCTION leep_guard_{name}()"
            )),
        ]
    } else {
        [
            (
                on_drop,
                format!("DROP TRIGGER IF EXISTS leep_guard_{name} ON derived"),
            ),
            (
                on_function,
                format!("DROP FUNCTION IF EXISTS leep_guard_{name}()"),
            ),
        ]
    }
}

/// How long setting or removing a write guard waits for each of its locks
/// (the guard lock, then `derived`: behind long writes to set it, behind any
/// long transaction on it to remove it) before it gives up.
pub(crate) const GUARD_LOCK_TIMEOUT: &str = "5s";

/// `waited_for` names the lock, as the two waits have different causes.
pub(crate) fn guard_lock_error(
    waited_for: &str,
) -> impl FnOnce(sqlx::Error) -> leep_core::Error + '_ {
    move |e| {
        // 55P03 lock_not_available: `lock_timeout` expired.
        if e.as_database_error().and_then(|d| d.code()).as_deref() == Some("55P03") {
            return leep_core::Error::Conflict(format!(
                "the write guard could not take {waited_for} within {GUARD_LOCK_TIMEOUT}; \
                 nothing was changed, retry ({e})"
            ));
        }
        storage(e)
    }
}

/// Whether the trigger named `$1` guards `derived`. A disabled one does not.
const GUARD_SET: &str = "SELECT EXISTS (SELECT 1 FROM pg_trigger \
     WHERE tgrelid = 'derived'::regclass AND tgname = $1 AND tgenabled IN ('O', 'A'))";

/// Taken by whoever sets or removes a write guard, as the pair
/// (`GUARD_LOCK`, hashtext(current_schema())): the guard's function and
/// trigger belong to one schema, so stores in different schemas of one
/// database lock apart, and one waiting behind a long write holds back no
/// other.
pub(crate) const GUARD_LOCK: i32 = 7164739;

#[async_trait]
impl MetaStore for PostgresMetaStore {
    async fn put_changeset(&self, cs: &Changeset) -> Result<ChangesetId> {
        let (id, data) = self.encode(cs).await?;
        let q = if self.has_stored_at {
            sqlx::query(
                "INSERT INTO changesets (id, data, stored_at) VALUES ($1, $2, $3) \
                 ON CONFLICT DO NOTHING",
            )
            .bind(id.0.as_bytes().as_slice())
            .bind(data)
            .bind(crate::stored_now())
        } else {
            sqlx::query("INSERT INTO changesets (id, data) VALUES ($1, $2) ON CONFLICT DO NOTHING")
                .bind(id.0.as_bytes().as_slice())
                .bind(data)
        };
        q.execute(self.db_for("put_changeset"))
            .await
            .map_err(storage)?;
        Ok(id)
    }

    /// One `= ANY($1)` query whatever the number of ids; rows from before
    /// migration 0007 read as stored when it was applied.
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
        if ids.is_empty() {
            return Ok(Vec::new());
        }
        let keys: Vec<&[u8]> = unique(ids.iter().map(|i| i.0.as_bytes().as_slice()));
        let rows = sqlx::query(
            "SELECT id, CASE WHEN stored_at >= 0 THEN stored_at ELSE (SELECT applied_at \
             FROM schema_migrations WHERE version = $2) END FROM changesets WHERE id = ANY($1)",
        )
        .bind(keys)
        .bind(crate::STORED_AT_SCHEMA_VERSION)
        .fetch_all(self.db_for("changesets_stored_at"))
        .await
        .map_err(storage)?;
        crate::stored_at_in_order(ids, rows.iter().map(|r| (r.get(0), r.get(1))))
    }

    async fn get_changeset(&self, id: &ChangesetId) -> Result<Option<Changeset>> {
        let row = sqlx::query("SELECT data FROM changesets WHERE id = $1")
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

    /// One `= ANY($1)` query whatever the number of ids.
    async fn get_changesets(&self, ids: &[ChangesetId]) -> Result<Vec<Option<Changeset>>> {
        if ids.is_empty() {
            return Ok(Vec::new());
        }
        let keys: Vec<&[u8]> = unique(ids.iter().map(|i| i.0.as_bytes().as_slice()));
        let rows = sqlx::query("SELECT id, data FROM changesets WHERE id = ANY($1)")
            .bind(keys)
            .fetch_all(self.db_for("get_changesets"))
            .await
            .map_err(storage)?;
        self.decode_rows(ids, rows.iter().map(|r| (r.get(0), r.get(1))).collect())
            .await
    }

    /// One query over the distinct ids, in the order they first appear. The
    /// server sends every one up to where the bytes sent before it reach
    /// the budget scaled by what rows have held per byte sent: absent ones
    /// too, so the answer's length is where it stopped.
    async fn get_changesets_within(
        &self,
        ids: &[ChangesetId],
        budget: usize,
    ) -> Result<Vec<Option<Changeset>>> {
        if ids.is_empty() {
            return Ok(Vec::new());
        }
        let (keys, at) = crate::first_seen(ids);
        let rows = sqlx::query(WITHIN)
            .bind(keys)
            .bind(self.held_per_sent.cut(budget))
            .fetch_all(self.db_for("get_changesets_within"))
            .await
            .map_err(storage)?;
        // Each row is dropped once copied, so the data is not held twice.
        let got = rows
            .into_iter()
            .map(|r| {
                let n: i64 = r.get(0);
                (usize::try_from(n - 1).unwrap_or(usize::MAX), r.get(1))
            })
            .collect();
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

    /// The same query as [`get_changesets`](Self::get_changesets), read as a
    /// stream so each row is dropped once its parents are taken.
    async fn get_parents(&self, ids: &[ChangesetId]) -> Result<Vec<Option<Vec<ChangesetId>>>> {
        use futures_util::StreamExt;
        if ids.is_empty() {
            return Ok(Vec::new());
        }
        let keys: Vec<&[u8]> = unique(ids.iter().map(|i| i.0.as_bytes().as_slice()));
        let mut found = crate::Parents::with_capacity(keys.len());
        let rows = sqlx::query("SELECT id, data FROM changesets WHERE id = ANY($1)")
            .bind(keys)
            .fetch(self.db_for("get_parents"))
            .map(|r| r.map(|r| (r.get(0), r.get(1))).map_err(storage));
        let mut waited = false;
        let later = crate::parents_from_rows(&self.codec, rows, true, &mut waited, &mut found);
        let later = later.await?;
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
        let rows = sqlx::query("SELECT id FROM changesets WHERE id > $1 ORDER BY id LIMIT $2")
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
        let rows = sqlx::query(
            "SELECT id FROM changesets WHERE id >= $1 AND id <= $2 ORDER BY id LIMIT $3",
        )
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
        let row = sqlx::query("SELECT target FROM refs WHERE name = $1")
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
        let mut tx = begin(self.db_for("cas_ref_logged"))
            .await
            .map_err(storage)?;
        let q = match (&exp, &new) {
            (None, Some(n)) => sqlx::query(
                "INSERT INTO refs (name, target) VALUES ($1, $2) ON CONFLICT DO NOTHING",
            )
            .bind(name)
            .bind(n),
            (Some(e), Some(n)) => {
                sqlx::query("UPDATE refs SET target = $1 WHERE name = $2 AND target = $3")
                    .bind(n)
                    .bind(name)
                    .bind(e)
            }
            (Some(e), None) => sqlx::query("DELETE FROM refs WHERE name = $1 AND target = $2")
                .bind(name)
                .bind(e),
            (None, None) => unreachable!("expected == new returned above"),
        };
        if q.execute(&mut *tx).await.map_err(storage)?.rows_affected() != 1 {
            tx.rollback().await.map_err(storage)?;
            return Ok(false);
        }
        sqlx::query("SELECT pg_advisory_xact_lock($1)")
            .bind(LOG_LOCK)
            .execute(&mut *tx)
            .await
            .map_err(storage)?;
        // The land columns only when used: a move without a land id writes
        // the row a v4 schema expects.
        let sql = if ctx.land.is_some() {
            "INSERT INTO ref_log (name, old_target, new_target, time, actor, operation, message, \
             land_id, land_changeset) VALUES ($1, $2, $3, $4, $5, $6, $7, $8, $9)"
        } else {
            "INSERT INTO ref_log (name, old_target, new_target, time, actor, operation, message) \
             VALUES ($1, $2, $3, $4, $5, $6, $7)"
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
        crate::review_requests::pg_put(self.db_for("review_requests"), req).await
    }

    async fn get_review_request(&self, id: u64) -> Result<Option<ReviewRequest>> {
        crate::review_requests::pg_get(self.db_for("review_requests"), id).await
    }

    async fn list_review_requests(
        &self,
        filter: &ReviewRequestFilter,
    ) -> Result<Vec<ReviewRequest>> {
        crate::review_requests::pg_list(self.db_for("review_requests"), filter).await
    }

    async fn close_review_request(
        &self,
        id: u64,
        state: ReviewRequestState,
        landed_as: Option<ChangesetId>,
        closed: i64,
    ) -> Result<bool> {
        crate::review_requests::pg_close(
            self.db_for("review_requests"),
            id,
            state,
            landed_as,
            closed,
        )
        .await
    }

    fn supports_leases(&self) -> bool {
        true
    }

    async fn lease(
        &self,
        key: &leep_core::LeaseKey,
        timing: leep_core::LeaseTiming,
    ) -> Result<Option<leep_core::Lease>> {
        crate::leases::pg_get(&self.lease_pool, key, timing).await
    }

    async fn acquire_lease(
        &self,
        claim: &leep_core::LeaseClaim<'_>,
        timing: leep_core::LeaseTiming,
    ) -> Result<leep_core::Lease> {
        crate::leases::pg_acquire(&self.lease_pool, claim, timing).await
    }

    async fn renew_leases(
        &self,
        holder: &str,
        held: &[(leep_core::LeaseKey, u64)],
        timing: leep_core::LeaseTiming,
    ) -> Result<Vec<Option<std::time::Duration>>> {
        crate::leases::pg_renew(&self.lease_pool, holder, held, timing).await
    }

    async fn release_lease(
        &self,
        key: &leep_core::LeaseKey,
        holder: &str,
        epoch: u64,
    ) -> Result<bool> {
        crate::leases::pg_release(&self.lease_pool, key, holder, epoch).await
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
        let mut tx = begin(self.db_for("cas_ref_logged_chain"))
            .await
            .map_err(storage)?;
        let q = match (&exp, &last) {
            (None, Some(n)) => sqlx::query(
                "INSERT INTO refs (name, target) VALUES ($1, $2) ON CONFLICT DO NOTHING",
            )
            .bind(name)
            .bind(n),
            (Some(e), Some(n)) => {
                sqlx::query("UPDATE refs SET target = $1 WHERE name = $2 AND target = $3")
                    .bind(n)
                    .bind(name)
                    .bind(e)
            }
            (Some(e), None) => sqlx::query("DELETE FROM refs WHERE name = $1 AND target = $2")
                .bind(name)
                .bind(e),
            (None, None) => unreachable!("check_ref_chain refuses a chain back to the start"),
        };
        if q.execute(&mut *tx).await.map_err(storage)?.rows_affected() != 1 {
            tx.rollback().await.map_err(storage)?;
            return Ok(0);
        }
        sqlx::query("SELECT pg_advisory_xact_lock($1)")
            .bind(LOG_LOCK)
            .execute(&mut *tx)
            .await
            .map_err(storage)?;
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
        if ids.is_empty() {
            return Ok(Vec::new());
        }
        let keys: Vec<&[u8]> = ids.iter().map(|i| i.as_bytes()).collect();
        let rows: Vec<LandRow> = sqlx::query_as(
            "SELECT land_id, land_changeset, new_target, seq FROM ref_log \
             WHERE name = $1 AND land_id = ANY($2) AND land_id IS NOT NULL",
        )
        .bind(name)
        .bind(&keys)
        .fetch_all(self.db_for("find_lands"))
        .await
        .map_err(storage)?;
        lands_in_order(ids, rows)
    }

    async fn ref_log(
        &self,
        name: Option<&str>,
        before_seq: Option<u64>,
        limit: usize,
    ) -> Result<Vec<RefLogEntry>> {
        let before = before_seq.map(|s| i64::try_from(s).unwrap_or(i64::MAX));
        let mut query = sqlx::query_as(ref_log_sql(name.is_some(), before.is_some()));
        if let Some(name) = name {
            query = query.bind(name);
        }
        if let Some(before) = before {
            query = query.bind(before);
        }
        let rows: Vec<LogRow> = query
            .bind(i64::try_from(limit).unwrap_or(i64::MAX))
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
        let row = sqlx::query("SELECT value FROM derived WHERE kind = $1 AND key = $2")
            .bind(kind)
            .bind(key.as_bytes().as_slice())
            .fetch_optional(self.db_for("get_derived"))
            .await
            .map_err(storage)?;
        Ok(row.map(|r| Bytes::from(r.get::<Vec<u8>, _>(0))))
    }

    /// One `= ANY($2)` query whatever the number of keys. The kind goes in
    /// through a sub-select so stale statistics can't steer the plan: a kind
    /// that grew since the last `ANALYZE` is estimated at a row or two, and
    /// the planner then scans every row of the kind instead of looking the
    /// keys up (2.3 s instead of 3 ms per lookup on Linux).
    async fn get_derived_many(&self, kind: &str, keys: &[Hash]) -> Result<Vec<Option<Bytes>>> {
        if keys.is_empty() {
            return Ok(Vec::new());
        }
        let wanted: Vec<&[u8]> = unique(keys.iter().map(|k| k.as_bytes().as_slice()));
        let rows = sqlx::query(
            "SELECT key, value FROM derived WHERE kind = (SELECT $1::text) AND key = ANY($2)",
        )
        .bind(kind)
        .bind(wanted)
        .fetch_all(self.db_for("get_derived_many"))
        .await
        .map_err(storage)?;
        Ok(values_in_order(
            keys,
            rows.iter().map(|r| (r.get(0), r.get(1))),
        ))
    }

    async fn derived_present(&self, kind: &str, keys: &[Hash]) -> Result<Vec<bool>> {
        if keys.is_empty() {
            return Ok(Vec::new());
        }
        let wanted: Vec<&[u8]> = unique(keys.iter().map(|k| k.as_bytes().as_slice()));
        let found: Vec<Vec<u8>> = sqlx::query_scalar(
            "SELECT key FROM derived WHERE kind = (SELECT $1::text) AND key = ANY($2)",
        )
        .bind(kind)
        .bind(wanted)
        .fetch_all(self.db_for("derived_present"))
        .await
        .map_err(storage)?;
        let found: std::collections::HashSet<Vec<u8>> = found.into_iter().collect();
        Ok(keys
            .iter()
            .map(|k| found.contains(k.as_bytes().as_slice()))
            .collect())
    }

    /// One statement: a `UNION ALL` of the `get_derived_many` query per
    /// non-empty read, each tagged with its read's index, so every branch
    /// keeps that query's plan.
    async fn get_derived_kinds(
        &self,
        reads: &[(&str, &[Hash])],
    ) -> Result<Vec<Vec<Option<Bytes>>>> {
        let asked: Vec<usize> = (0..reads.len())
            .filter(|&i| !reads[i].1.is_empty())
            .collect();
        if asked.is_empty() {
            return Ok(reads.iter().map(|_| Vec::new()).collect());
        }
        let mut q = sqlx::QueryBuilder::new("");
        for (n, &i) in asked.iter().enumerate() {
            let (kind, keys) = reads[i];
            if n > 0 {
                q.push(" UNION ALL ");
            }
            let wanted: Vec<Vec<u8>> = unique(keys.iter().map(|k| k.as_bytes().as_slice()))
                .into_iter()
                .map(<[u8]>::to_vec)
                .collect();
            q.push("SELECT ")
                .push_bind(i32::try_from(i).map_err(|_| {
                    leep_core::Error::Invalid("too many derived reads in one call".into())
                })?)
                .push("::int4, key, value FROM derived WHERE kind = (SELECT ")
                .push_bind(kind)
                .push("::text) AND key = ANY(")
                .push_bind(wanted)
                .push(")");
        }
        let rows = q
            .build()
            .fetch_all(self.db_for("get_derived_kinds"))
            .await
            .map_err(storage)?;
        let mut found: Vec<Vec<(Vec<u8>, Vec<u8>)>> = reads.iter().map(|_| Vec::new()).collect();
        for r in rows {
            let i: i32 = r.get(0);
            let slot = usize::try_from(i)
                .ok()
                .and_then(|i| found.get_mut(i))
                .ok_or_else(|| leep_core::Error::Storage(format!("unasked derived read {i}")))?;
            slot.push((r.get(1), r.get(2)));
        }
        Ok(reads
            .iter()
            .zip(found)
            .map(|((_, keys), rows)| {
                if keys.is_empty() {
                    Vec::new()
                } else {
                    values_in_order(keys, rows.into_iter())
                }
            })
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
            "SELECT key, value FROM derived WHERE kind = $1 AND key > $2 ORDER BY key LIMIT $3",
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
            "SELECT key FROM derived WHERE kind = $1 AND key > $2 ORDER BY key LIMIT $3",
        )
        .bind(kind)
        .bind(after)
        .bind(i64::try_from(limit).unwrap_or(i64::MAX))
        .fetch_all(self.db_for("list_derived_keys"))
        .await
        .map_err(storage)?;
        rows.iter().map(|k| to_hash(k)).collect()
    }

    /// An index-only scan of the primary key: no value is read.
    async fn count_derived(&self, kind: &str) -> Result<u64> {
        let n: i64 = sqlx::query_scalar("SELECT count(*) FROM derived WHERE kind = $1")
            .bind(kind)
            .fetch_one(self.db_for("count_derived"))
            .await
            .map_err(storage)?;
        Ok(n as u64)
    }

    /// Up to [`EXACT_UP_TO`] rows are counted; past that, the planner's
    /// statistics give the kind's share of the table (ADR 0052). Counting
    /// a large kind reads its whole index: about 30 s a kind on all of
    /// Linux.
    async fn estimate_derived(&self, kind: &str) -> Result<RowCount> {
        let n: i64 = sqlx::query_scalar(
            "SELECT count(*) FROM (SELECT 1 FROM derived WHERE kind = $1 LIMIT $2) t",
        )
        .bind(kind)
        .bind(EXACT_UP_TO)
        .fetch_one(self.db_for("estimate_derived"))
        .await
        .map_err(storage)?;
        if n < EXACT_UP_TO {
            return Ok(RowCount {
                rows: n as u64,
                exact: true,
            });
        }
        match self.planner_rows(kind).await? {
            Some(est) => Ok(RowCount {
                rows: est.max(EXACT_UP_TO as u64),
                exact: false,
            }),
            // Not analyzed since the kind grew: count.
            None => Ok(RowCount {
                rows: self.count_derived(kind).await?,
                exact: true,
            }),
        }
    }

    /// See [`crate::drop`]: the first step counts the rows and the table's
    /// pages and picks a walk by `ctid` range or key-order batches.
    async fn delete_derived_step(
        &self,
        kinds: &[&str],
        cursor: Option<&[u8]>,
    ) -> Result<DeleteStep> {
        let cursor = match cursor {
            Some(b) => Cursor::decode(b)?,
            None => {
                let rows: i64 =
                    sqlx::query_scalar("SELECT count(*) FROM derived WHERE kind = ANY($1)")
                        .bind(kinds)
                        .fetch_one(self.db_for("delete_derived_step"))
                        .await
                        .map_err(storage)?;
                match drop::plan(rows as u64, self.derived_pages().await?) {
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

    /// Every derived upsert here skips a row whose stored value is already
    /// the same bytes: derivation is deterministic, so a repeated or racing
    /// write would otherwise only add a dead row version and WAL (ADR 0058).
    async fn put_derived(&self, kind: &str, key: &Hash, value: Bytes) -> Result<()> {
        sqlx::query(
            "INSERT INTO derived (kind, key, value) VALUES ($1, $2, $3) \
             ON CONFLICT (kind, key) DO UPDATE SET value = excluded.value \
             WHERE derived.value IS DISTINCT FROM excluded.value",
        )
        .bind(kind)
        .bind(key.as_bytes().as_slice())
        .bind(value.as_ref())
        .execute(self.db_for("put_derived"))
        .await
        .map_err(storage)?;
        Ok(())
    }

    /// The insert waits for a racing insert of the same key to commit or
    /// roll back, and the select that follows sees the winner.
    async fn put_derived_if_absent(&self, kind: &str, key: &Hash, value: Bytes) -> Result<Bytes> {
        let mut tx = begin(self.db_for("put_derived_if_absent"))
            .await
            .map_err(storage)?;
        sqlx::query(
            "INSERT INTO derived (kind, key, value) VALUES ($1, $2, $3) \
             ON CONFLICT (kind, key) DO NOTHING",
        )
        .bind(kind)
        .bind(key.as_bytes().as_slice())
        .bind(value.as_ref())
        .execute(&mut *tx)
        .await
        .map_err(storage)?;
        let won: Vec<u8> =
            sqlx::query_scalar("SELECT value FROM derived WHERE kind = $1 AND key = $2")
                .bind(kind)
                .bind(key.as_bytes().as_slice())
                .fetch_one(&mut *tx)
                .await
                .map_err(storage)?;
        tx.commit().await.map_err(storage)?;
        Ok(Bytes::from(won))
    }

    /// One statement each way: an update matching the expected bytes (a
    /// racing update waits for the row lock and re-checks), or an insert that
    /// does nothing over a row. Postgres counts a matched row even when the
    /// bytes are the same.
    async fn cas_derived(
        &self,
        kind: &str,
        key: &Hash,
        expected: Option<&[u8]>,
        new: Bytes,
    ) -> Result<bool> {
        let db = self.db_for("cas_derived");
        let done = match expected {
            Some(old) => sqlx::query("UPDATE derived SET value = $1 WHERE kind = $2 AND key = $3 AND value = $4")
                .bind(new.as_ref())
                .bind(kind)
                .bind(key.as_bytes().as_slice())
                .bind(old)
                .execute(db)
                .await
                .map_err(storage)?,
            None => sqlx::query("INSERT INTO derived (kind, key, value) VALUES ($1, $2, $3) ON CONFLICT (kind, key) DO NOTHING")
                .bind(kind)
                .bind(key.as_bytes().as_slice())
                .bind(new.as_ref())
                .execute(db)
                .await
                .map_err(storage)?,
        };
        Ok(done.rows_affected() == 1)
    }

    /// One statement. The rows swapped from a value are locked first in key
    /// order (the `ORDER BY` under `FOR UPDATE`), then the rows swapped from
    /// none are inserted in key order, so two batches of swaps sharing keys
    /// wait for each other instead of deadlocking. A row another writer
    /// changed after the statement began is locked in its new version, which
    /// the update, reading the statement's snapshot, does not see: that swap
    /// answers false without a write, and the caller reads the row again.
    ///
    /// Against another kind of batched write of the same rows (which locks
    /// them in one pass) Postgres may still find a deadlock and abort this
    /// statement, which then wrote nothing: that is answered as every swap
    /// lost, so the caller reads the rows again and retries.
    async fn cas_derived_many(&self, kind: &str, swaps: &[DerivedSwap]) -> Result<Vec<bool>> {
        check_derived_swaps(swaps)?;
        if swaps.is_empty() {
            return Ok(Vec::new());
        }
        let keys: Vec<&[u8]> = swaps.iter().map(|s| s.key.as_bytes().as_slice()).collect();
        let from: Vec<bool> = swaps.iter().map(|s| s.expected.is_some()).collect();
        let expected: Vec<&[u8]> = swaps
            .iter()
            .map(|s| s.expected.as_deref().unwrap_or_default())
            .collect();
        let new: Vec<&[u8]> = swaps.iter().map(|s| s.new.as_ref()).collect();
        let won: std::result::Result<Vec<i64>, sqlx::Error> = sqlx::query_scalar(
            "WITH input AS (\
               SELECT * FROM UNNEST($2::bytea[], $3::bool[], $4::bytea[], $5::bytea[]) \
                 WITH ORDINALITY AS t(key, from_value, expected, new, ord)), \
             updated AS (\
               UPDATE derived d SET value = i.new FROM input i \
               WHERE d.ctid IN (\
                   SELECT ctid FROM derived \
                   WHERE kind = $1 AND key IN (SELECT key FROM input WHERE from_value) \
                   ORDER BY key FOR UPDATE) \
                 AND d.kind = $1 AND d.key = i.key AND i.from_value AND d.value = i.expected \
               RETURNING i.ord), \
             inserted AS (\
               INSERT INTO derived (kind, key, value) \
               SELECT $1, key, new FROM input WHERE NOT from_value ORDER BY key \
               ON CONFLICT (kind, key) DO NOTHING \
               RETURNING key) \
             SELECT ord FROM updated \
             UNION ALL \
             SELECT i.ord FROM inserted JOIN input i ON i.key = inserted.key AND NOT i.from_value",
        )
        .bind(kind)
        .bind(&keys)
        .bind(&from)
        .bind(&expected)
        .bind(&new)
        .fetch_all(self.db_for("cas_derived_many"))
        .await;
        let won = match won {
            Err(e) if e.as_database_error().and_then(|d| d.code()).as_deref() == Some("40P01") => {
                tracing::debug!("cas_derived_many aborted as a deadlock; every swap lost");
                return Ok(vec![false; swaps.len()]);
            }
            r => r.map_err(storage)?,
        };
        let mut out = vec![false; swaps.len()];
        for ord in won {
            let slot = usize::try_from(ord - 1)
                .ok()
                .and_then(|i| out.get_mut(i))
                .ok_or_else(|| {
                    leep_core::Error::Storage(format!("cas_derived_many answered row {ord}"))
                })?;
            *slot = true;
        }
        Ok(out)
    }

    /// One transaction of two statements, whatever the number of ids.
    async fn delete_changesets(&self, ids: &[ChangesetId], kinds: &[&str]) -> Result<u64> {
        if ids.is_empty() {
            return Ok(0);
        }
        let keys: Vec<&[u8]> = unique(ids.iter().map(|i| i.0.as_bytes().as_slice()));
        let mut tx = begin(self.db_for("delete_changesets"))
            .await
            .map_err(storage)?;
        if !kinds.is_empty() {
            sqlx::query("DELETE FROM derived WHERE kind = ANY($1) AND key = ANY($2)")
                .bind(kinds)
                .bind(&keys)
                .execute(&mut *tx)
                .await
                .map_err(storage)?;
        }
        let n = sqlx::query("DELETE FROM changesets WHERE id = ANY($1)")
            .bind(&keys)
            .execute(&mut *tx)
            .await
            .map_err(storage)?
            .rows_affected();
        tx.commit().await.map_err(storage)?;
        Ok(n)
    }

    /// One statement. The rows are locked first in `(kind, key)` order, as
    /// batched writes take them (`put_derived_many`), so the two wait for
    /// each other instead of deadlocking.
    async fn delete_derived_keys(&self, kinds: &[&str], keys: &[Hash]) -> Result<u64> {
        if keys.is_empty() || kinds.is_empty() {
            return Ok(0);
        }
        let keys: Vec<&[u8]> = unique(keys.iter().map(|k| k.as_bytes().as_slice()));
        let n = sqlx::query(
            "DELETE FROM derived WHERE ctid IN (\
               SELECT ctid FROM derived WHERE kind = ANY($1) AND key = ANY($2) \
               ORDER BY kind, key FOR UPDATE)",
        )
        .bind(kinds)
        .bind(&keys)
        .execute(self.db_for("delete_derived_keys"))
        .await
        .map_err(storage)?
        .rows_affected();
        Ok(n)
    }

    /// One statement: a row is deleted only if its value is still the one
    /// given. The rows are locked first in key order (the `ORDER BY` under
    /// `FOR UPDATE`), as batched writes take them (`put_derived_many`), so
    /// the two wait for each other instead of deadlocking.
    async fn delete_derived_values(&self, kind: &str, rows: &[(Hash, Bytes)]) -> Result<u64> {
        if rows.is_empty() {
            return Ok(0);
        }
        let keys: Vec<&[u8]> = rows.iter().map(|(k, _)| k.as_bytes().as_slice()).collect();
        let values: Vec<&[u8]> = rows.iter().map(|(_, v)| v.as_ref()).collect();
        let n = sqlx::query(
            "DELETE FROM derived WHERE ctid IN (\
               SELECT d.ctid FROM derived d \
               JOIN UNNEST($2::bytea[], $3::bytea[]) AS r(key, value) \
                 ON d.key = r.key AND d.value = r.value \
               WHERE d.kind = $1 ORDER BY d.key FOR UPDATE OF d)",
        )
        .bind(kind)
        .bind(&keys)
        .bind(&values)
        .execute(self.db_for("delete_derived_values"))
        .await
        .map_err(storage)?
        .rows_affected();
        Ok(n)
    }

    /// One `INSERT ... SELECT FROM UNNEST` statement, so the batch is atomic.
    /// Rows go in `(kind, key)` order: every batched write then locks rows in
    /// one global order, so two batches sharing keys (claims for the same
    /// blob, say) wait for each other instead of deadlocking.
    async fn put_derived_many(&self, rows: &[DerivedRow]) -> Result<()> {
        if rows.is_empty() {
            return Ok(());
        }
        let (kinds, keys, values) = derived_columns(rows);
        sqlx::query(
            "INSERT INTO derived (kind, key, value) \
             SELECT * FROM UNNEST($1::text[], $2::bytea[], $3::bytea[]) ORDER BY 1, 2 \
             ON CONFLICT (kind, key) DO UPDATE SET value = excluded.value \
             WHERE derived.value IS DISTINCT FROM excluded.value",
        )
        .bind(kinds)
        .bind(keys)
        .bind(values)
        .execute(self.db_for("put_derived_many"))
        .await
        .map_err(storage)?;
        Ok(())
    }

    /// A trigger that looks for a setting only
    /// [`put_derived_declared`](Self::put_derived_declared) makes.
    /// `CREATE TRIGGER` waits for the writes in progress, so once this
    /// returns every row of the kind is stored or will be refused.
    ///
    /// `CREATE TRIGGER` takes a SHARE ROW EXCLUSIVE lock on `derived`, which
    /// waits for every write in progress and holds back the writes that come
    /// after it; `DROP TRIGGER` takes ACCESS EXCLUSIVE, which holds back reads
    /// too. So it waits for the lock [`GUARD_LOCK_TIMEOUT`] at most, and then
    /// gives up having changed nothing.
    async fn set_write_guard(&self, kind: &str, on: bool) -> Result<WriteGuard> {
        let name = guard_name(kind)?;
        // Removal always takes the lock: write_guard does not see a
        // disabled trigger.
        if !on || self.write_guard(kind).await? != WriteGuard::Set {
            let mut tx = begin(self.db_for("set_write_guard"))
                .await
                .map_err(storage)?;
            sqlx::query(AssertSqlSafe(format!(
                "SET LOCAL lock_timeout = '{GUARD_LOCK_TIMEOUT}'"
            )))
            .execute(&mut *tx)
            .await
            .map_err(storage)?;
            // Two servers at once would collide making the function. The wait
            // is bounded by the timeout too.
            sqlx::query("SELECT pg_advisory_xact_lock($1, hashtext(current_schema()::text))")
                .bind(GUARD_LOCK)
                .execute(&mut *tx)
                .await
                .map_err(guard_lock_error(
                    "the guard lock, held by another server setting or removing a guard on \
                     this store",
                ))?;
            // Removal always drops both, whatever is left: a disabled
            // trigger would arm again on an operator's ENABLE, and a
            // function would stay behind.
            let done = on
                && sqlx::query_scalar::<_, bool>(GUARD_SET)
                    .bind(format!("leep_guard_{name}"))
                    .fetch_one(&mut *tx)
                    .await
                    .map_err(storage)?;
            let sql = if done {
                // Done by the other meanwhile.
                Vec::new()
            } else {
                guard_sql(kind, name, on).to_vec()
            };
            for (waits_for, s) in sql {
                sqlx::query(AssertSqlSafe(s))
                    .execute(&mut *tx)
                    .await
                    .map_err(guard_lock_error(waits_for))?;
            }
            tx.commit().await.map_err(storage)?;
        }
        self.write_guard(kind).await
    }

    /// A disabled trigger is no guard.
    async fn write_guard(&self, kind: &str) -> Result<WriteGuard> {
        let set: bool = sqlx::query_scalar(GUARD_SET)
            .bind(format!("leep_guard_{}", guard_name(kind)?))
            .fetch_one(self.db_for("write_guard"))
            .await
            .map_err(storage)?;
        Ok(if set {
            WriteGuard::Set
        } else {
            WriteGuard::Unset
        })
    }

    /// One statement, whose `WITH` makes the setting the guard looks for
    /// before the first row is inserted. It ends with the statement's
    /// transaction, so nothing stays on the connection and a pooler in
    /// transaction mode changes nothing.
    async fn put_derived_declared(&self, kind: &str, rows: &[DerivedRow]) -> Result<()> {
        let setting = format!("leep.{}", guard_name(kind)?);
        if rows.is_empty() {
            return Ok(());
        }
        let (kinds, keys, values) = derived_columns(rows);
        sqlx::query(
            "WITH g AS MATERIALIZED (SELECT set_config($4, 'on', true) AS v) \
             INSERT INTO derived (kind, key, value) \
             SELECT u.* FROM g, UNNEST($1::text[], $2::bytea[], $3::bytea[]) u \
             WHERE g.v = 'on' ORDER BY 1, 2 \
             ON CONFLICT (kind, key) DO UPDATE SET value = excluded.value \
             WHERE derived.value IS DISTINCT FROM excluded.value",
        )
        .bind(kinds)
        .bind(keys)
        .bind(values)
        .bind(setting)
        .execute(self.db_for("put_derived_declared"))
        .await
        .map_err(storage)?;
        Ok(())
    }

    /// One statement: the changeset insert is a data-modifying `WITH`, which
    /// Postgres runs to completion even though nothing reads it, so the
    /// changeset and its rows commit together or not at all. Rows are ordered
    /// as in [`put_derived_many`](Self::put_derived_many); the changeset row
    /// is a key no other statement locks along with derived rows.
    async fn put_changeset_with_derived(
        &self,
        cs: &Changeset,
        rows: &[DerivedRow],
    ) -> Result<ChangesetId> {
        let (id, data) = self.encode(cs).await?;
        let (kinds, keys, values) = derived_columns(rows);
        let insert = if self.has_stored_at {
            "INSERT INTO changesets (id, data, stored_at) VALUES ($1, $2, $6)"
        } else {
            "INSERT INTO changesets (id, data) VALUES ($1, $2)"
        };
        let sql = format!(
            "WITH c AS ({insert} ON CONFLICT DO NOTHING) \
             INSERT INTO derived (kind, key, value) \
             SELECT * FROM UNNEST($3::text[], $4::bytea[], $5::bytea[]) ORDER BY 1, 2 \
             ON CONFLICT (kind, key) DO UPDATE SET value = excluded.value \
             WHERE derived.value IS DISTINCT FROM excluded.value"
        );
        let mut q = sqlx::query(AssertSqlSafe(sql))
            .bind(id.0.as_bytes().as_slice())
            .bind(data)
            .bind(kinds)
            .bind(keys)
            .bind(values);
        if self.has_stored_at {
            q = q.bind(crate::stored_now());
        }
        q.execute(self.db_for("put_changeset_with_derived"))
            .await
            .map_err(storage)?;
        Ok(id)
    }

    /// One statement, as for `put_changeset_with_derived`: `if_new` is
    /// inserted only when the changeset insert returned a row, which only
    /// the one statement that inserted the id sees (a concurrent one waits
    /// on the unique index, then does nothing).
    async fn put_changeset_with_derived_if_new(
        &self,
        cs: &Changeset,
        rows: &[DerivedRow],
        if_new: &[DerivedRow],
    ) -> Result<bool> {
        let (id, data) = self.encode(cs).await?;
        let (kinds, keys, values) = derived_columns(rows);
        let (new_kinds, new_keys, new_values) = derived_columns(if_new);
        let insert = if self.has_stored_at {
            "INSERT INTO changesets (id, data, stored_at) VALUES ($1, $2, $9)"
        } else {
            "INSERT INTO changesets (id, data) VALUES ($1, $2)"
        };
        let sql = format!(
            "WITH c AS ({insert} ON CONFLICT DO NOTHING RETURNING id), \
             d AS (INSERT INTO derived (kind, key, value) \
               SELECT * FROM UNNEST($3::text[], $4::bytea[], $5::bytea[]) ORDER BY 1, 2 \
               ON CONFLICT (kind, key) DO UPDATE SET value = excluded.value \
               WHERE derived.value IS DISTINCT FROM excluded.value), \
             n AS (INSERT INTO derived (kind, key, value) \
               SELECT * FROM UNNEST($6::text[], $7::bytea[], $8::bytea[]) \
               WHERE EXISTS (SELECT 1 FROM c) ORDER BY 1, 2 \
               ON CONFLICT (kind, key) DO UPDATE SET value = excluded.value) \
             SELECT EXISTS (SELECT 1 FROM c)"
        );
        let mut q = sqlx::query_scalar(AssertSqlSafe(sql))
            .bind(id.0.as_bytes().as_slice())
            .bind(data)
            .bind(kinds)
            .bind(keys)
            .bind(values)
            .bind(new_kinds)
            .bind(new_keys)
            .bind(new_values);
        if self.has_stored_at {
            q = q.bind(crate::stored_now());
        }
        q.fetch_one(self.db_for("put_changeset_with_derived"))
            .await
            .map_err(storage)
    }

    /// One statement, as for `put_changeset_with_derived`, with the
    /// changesets in id order so concurrent batches lock them in one order.
    async fn put_changesets_with_derived(
        &self,
        changesets: &[Changeset],
        rows: &[DerivedRow],
    ) -> Result<()> {
        if changesets.is_empty() && rows.is_empty() {
            return Ok(());
        }
        let mut encoded: Vec<(ChangesetId, Vec<u8>)> = Vec::with_capacity(changesets.len());
        for c in changesets {
            encoded.push(self.encode(c).await?);
        }
        let ids: Vec<&[u8]> = encoded
            .iter()
            .map(|(id, _)| id.0.as_bytes().as_slice())
            .collect();
        let data: Vec<&[u8]> = encoded.iter().map(|(_, d)| d.as_slice()).collect();
        let (kinds, keys, values) = derived_columns(rows);
        let insert = if self.has_stored_at {
            "INSERT INTO changesets (id, data, stored_at) \
             SELECT i, d, $6 FROM UNNEST($1::bytea[], $2::bytea[]) AS u (i, d) ORDER BY 1"
        } else {
            "INSERT INTO changesets (id, data) \
             SELECT * FROM UNNEST($1::bytea[], $2::bytea[]) ORDER BY 1"
        };
        let sql = format!(
            "WITH c AS ({insert} ON CONFLICT DO NOTHING) \
             INSERT INTO derived (kind, key, value) \
             SELECT * FROM UNNEST($3::text[], $4::bytea[], $5::bytea[]) ORDER BY 1, 2 \
             ON CONFLICT (kind, key) DO UPDATE SET value = excluded.value \
             WHERE derived.value IS DISTINCT FROM excluded.value"
        );
        let mut q = sqlx::query(AssertSqlSafe(sql))
            .bind(ids)
            .bind(data)
            .bind(kinds)
            .bind(keys)
            .bind(values);
        if self.has_stored_at {
            q = q.bind(crate::stored_now());
        }
        q.execute(self.db_for("put_changesets_with_derived"))
            .await
            .map_err(storage)?;
        Ok(())
    }

    /// One statement, as for `put_changesets_with_derived`: each `if_new`
    /// row is inserted only when its changeset is among the ids the insert
    /// returned, which only the statement that inserted it sees.
    async fn put_changesets_with_derived_if_new(
        &self,
        changesets: &[Changeset],
        rows: &[DerivedRow],
        if_new: &[(ChangesetId, DerivedRow)],
    ) -> Result<Vec<ChangesetId>> {
        if changesets.is_empty() {
            self.put_derived_many(rows).await?;
            return Ok(Vec::new());
        }
        let mut encoded: Vec<(ChangesetId, Vec<u8>)> = Vec::with_capacity(changesets.len());
        for c in changesets {
            encoded.push(self.encode(c).await?);
        }
        let ids: Vec<&[u8]> = encoded
            .iter()
            .map(|(id, _)| id.0.as_bytes().as_slice())
            .collect();
        let data: Vec<&[u8]> = encoded.iter().map(|(_, d)| d.as_slice()).collect();
        let (kinds, keys, values) = derived_columns(rows);
        // Columns of one length: `derived_columns` would drop a repeated
        // row from the values but not from the ids, and UNNEST pads the
        // short arrays with NULLs, and DO UPDATE may not touch one row
        // twice in a statement. The first of a repeated row stands.
        let mut seen = std::collections::HashSet::new();
        let first: Vec<&(ChangesetId, DerivedRow)> = if_new
            .iter()
            .filter(|(id, r)| seen.insert((*id, r.kind.as_str(), r.key)))
            .collect();
        let new_ids: Vec<&[u8]> = first
            .iter()
            .map(|(id, _)| id.0.as_bytes().as_slice())
            .collect();
        let new_kinds: Vec<&str> = first.iter().map(|(_, r)| r.kind.as_str()).collect();
        let new_keys: Vec<&[u8]> = first
            .iter()
            .map(|(_, r)| r.key.as_bytes().as_slice())
            .collect();
        let new_values: Vec<&[u8]> = first.iter().map(|(_, r)| r.value.as_ref()).collect();
        let insert = if self.has_stored_at {
            "INSERT INTO changesets (id, data, stored_at) \
             SELECT i, d, $10 FROM UNNEST($1::bytea[], $2::bytea[]) AS u (i, d) ORDER BY 1"
        } else {
            "INSERT INTO changesets (id, data) \
             SELECT * FROM UNNEST($1::bytea[], $2::bytea[]) ORDER BY 1"
        };
        let sql = format!(
            "WITH c AS ({insert} ON CONFLICT DO NOTHING RETURNING id), \
             d AS (INSERT INTO derived (kind, key, value) \
               SELECT * FROM UNNEST($3::text[], $4::bytea[], $5::bytea[]) ORDER BY 1, 2 \
               ON CONFLICT (kind, key) DO UPDATE SET value = excluded.value \
               WHERE derived.value IS DISTINCT FROM excluded.value), \
             n AS (INSERT INTO derived (kind, key, value) \
               SELECT t.k, t.y, t.v \
               FROM UNNEST($6::bytea[], $7::text[], $8::bytea[], $9::bytea[]) AS t (cs, k, y, v) \
               WHERE t.cs IN (SELECT id FROM c) ORDER BY 1, 2 \
               ON CONFLICT (kind, key) DO UPDATE SET value = excluded.value) \
             SELECT id FROM c"
        );
        let mut q = sqlx::query_scalar::<_, Vec<u8>>(AssertSqlSafe(sql))
            .bind(ids)
            .bind(data)
            .bind(kinds)
            .bind(keys)
            .bind(values)
            .bind(new_ids)
            .bind(new_kinds)
            .bind(new_keys)
            .bind(new_values);
        if self.has_stored_at {
            q = q.bind(crate::stored_now());
        }
        let got = q
            .fetch_all(self.db_for("put_changesets_with_derived"))
            .await
            .map_err(storage)?;
        got.iter()
            .map(|b| crate::to_hash(b).map(ChangesetId))
            .collect()
    }

    async fn schema_version(&self) -> Result<Option<u64>> {
        let v: Option<i64> = sqlx::query_scalar("SELECT MAX(version) FROM schema_migrations")
            .fetch_one(self.db_for("schema_version"))
            .await
            .map_err(storage)?;
        Ok(Some(v.unwrap_or(0) as u64))
    }
}
