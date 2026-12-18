//! Throwaway Postgres schemas and databases for tests, here and in the
//! crates that test against `LEEP_TEST_POSTGRES_URL` (leep-server, the
//! end-to-end suite, the soak harness). Each is dropped when its guard goes
//! out of scope, a panicking test's included: a schema left per test and run
//! filled a shared test database with thousands of them.
//!
//! The drop runs on a thread of its own with its own runtime, so it works
//! from `Drop` inside a test's runtime, and never panics while a test is
//! already unwinding (that would abort the whole test binary).

use std::future::Future;
use std::sync::atomic::{AtomicU32, Ordering};

use sqlx::{AssertSqlSafe, Connection, PgConnection};

/// The variable naming the server tests may create schemas and databases on.
pub const URL_VAR: &str = "LEEP_TEST_POSTGRES_URL";

/// Set (to anything) to make a missing [`URL_VAR`] fail the tests that
/// need it instead of skipping them: `scripts/test-all.sh` sets it, so a
/// run meant to cover Postgres cannot pass without it.
pub const REQUIRE_VAR: &str = "LEEP_TEST_REQUIRE_POSTGRES";

/// The admin URL, or `None` when it is unset (after [`note_skipped`]).
/// Panics when it is unset but [`REQUIRE_VAR`] is set.
pub fn admin_url() -> Option<String> {
    let url = std::env::var(URL_VAR).ok().filter(|u| !u.is_empty());
    if url.is_none() {
        assert!(
            std::env::var_os(REQUIRE_VAR).is_none(),
            "{REQUIRE_VAR} is set but {URL_VAR} is not: start a Postgres \
             (scripts/test-postgres.sh) and export its URL"
        );
        note_skipped();
    }
    url
}

/// Say once per test binary, on the real stderr, that its Postgres tests
/// are passing without running. `eprintln!` inside a test is captured and
/// shown only when the test fails, so the skips used to be silent: every
/// Postgres test reported `ok`.
pub fn note_skipped() {
    static SAID: std::sync::Once = std::sync::Once::new();
    SAID.call_once(|| {
        use std::io::Write;
        // `target/debug/deps/leep_meta-0123abcd` -> `leep_meta`.
        let exe = std::env::current_exe().ok();
        let name = exe
            .as_deref()
            .and_then(|p| p.file_stem())
            .map(|s| s.to_string_lossy().into_owned())
            .unwrap_or_default();
        let name = name.rsplit_once('-').map_or(name.as_str(), |(n, _)| n);
        // Writing to the handle, not through `eprintln!`, gets past the
        // test harness's capture.
        let _ = writeln!(
            std::io::stderr().lock(),
            "SKIPPED: postgres (set {URL_VAR}) in {name}"
        );
    });
}

/// `{prefix}_{pid}_{n}`: unique among the guards of this process, so two
/// tests never share one, and among live processes by the pid.
fn unique(prefix: &str) -> String {
    static NEXT: AtomicU32 = AtomicU32::new(0);
    let name = format!(
        "{prefix}_{}_{}",
        std::process::id(),
        NEXT.fetch_add(1, Ordering::Relaxed)
    );
    assert!(
        name.len() <= 63
            && name
                .bytes()
                .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'_'),
        "not a plain Postgres identifier: {name}"
    );
    name
}

/// Runs `f` to completion on a thread and runtime of its own.
fn blocking<T: Send + 'static>(f: impl Future<Output = T> + Send + 'static) -> T {
    std::thread::spawn(move || {
        tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .expect("cleanup runtime")
            .block_on(f)
    })
    .join()
    .unwrap_or_else(|p| std::panic::resume_unwind(p))
}

async fn exec(admin: &str, sql: &[String]) -> Result<(), sqlx::Error> {
    let mut c = PgConnection::connect(admin).await?;
    for s in sql {
        sqlx::query(AssertSqlSafe(s.as_str()))
            .execute(&mut c)
            .await?;
    }
    c.close().await
}

/// Reports a failed drop: a panic that fails the test when it is not
/// already failing, a note otherwise.
fn cleanup_failed(what: &str, e: impl std::fmt::Display) {
    if std::thread::panicking() {
        eprintln!("could not drop {what}: {e}");
    } else {
        panic!("could not drop {what}: {e}");
    }
}

/// `admin` with only the database name swapped, so user, host, port and
/// query parameters (a Unix-socket `host=`) carry over. A URL with no path
/// gets one, and a `dbname=` query parameter (which sqlx lets override the
/// path) is replaced too so the new name wins.
pub fn replace_db(admin: &str, db: &str) -> String {
    let (base, query) = match admin.split_once('?') {
        Some((b, q)) => (b, Some(q)),
        None => (admin, None),
    };
    let after_scheme = base.find("://").map_or(0, |i| i + 3);
    let authority_end = base[after_scheme..]
        .find('/')
        .map_or(base.len(), |i| after_scheme + i);
    let root = &base[..authority_end];
    let mut out = format!("{root}/{db}");
    if let Some(q) = query {
        let q = q
            .split('&')
            .map(|kv| match kv.split_once('=') {
                Some(("dbname", _)) => format!("dbname={db}"),
                _ => kv.to_string(),
            })
            .collect::<Vec<_>>()
            .join("&");
        out.push('?');
        out.push_str(&q);
    }
    out
}

/// A schema of its own, for a test that opens stores with
/// `connect_with_schema*`, in a database of its own: advisory locks (the
/// events and note locks) are per database, so tests sharing one would
/// wait on each other's keys and time out under a full run. Dropped with
/// everything in it.
pub struct TestSchema {
    db: TestDb,
    pub name: String,
    /// The database's URL with the schema's name as `application_name`, so
    /// a test can tell its connections apart.
    pub url: String,
}

impl TestSchema {
    /// A fresh `{prefix}_{pid}_{n}` schema in a database of the same name,
    /// or `None` when `LEEP_TEST_POSTGRES_URL` is unset.
    pub fn create(prefix: &str) -> Option<TestSchema> {
        let admin = admin_url()?;
        let db = TestDb::create_in(&admin, prefix)
            .unwrap_or_else(|e| panic!("creating a database for a schema: {e}"));
        let name = db.name.clone();
        let sql = vec![format!("CREATE SCHEMA {name}")];
        let u = db.url.clone();
        blocking(async move { exec(&u, &sql).await })
            .unwrap_or_else(|e| panic!("creating schema {name}: {e}"));
        let sep = if db.url.contains('?') { '&' } else { '?' };
        let url = format!("{}{sep}application_name={name}", db.url);
        Some(TestSchema { db, name, url })
    }

    /// Another schema in this one's database, dropped with it, for a test
    /// of two stores sharing a database.
    pub fn sibling(&self, suffix: &str) -> String {
        let name = format!("{}_{suffix}", self.name);
        let sql = vec![format!("CREATE SCHEMA {name}")];
        let u = self.db.url.clone();
        blocking(async move { exec(&u, &sql).await })
            .unwrap_or_else(|e| panic!("creating a sibling schema: {e}"));
        name
    }
}

/// A database of its own, for a test that opens a store by URL alone (and
/// so in its `public` schema), or runs a server on it.
pub struct TestDb {
    admin: String,
    pub name: String,
    pub url: String,
    keep: bool,
}

impl TestDb {
    /// A fresh `{prefix}_{pid}_{n}` database, or `None` when
    /// `LEEP_TEST_POSTGRES_URL` is unset.
    pub fn create(prefix: &str) -> Option<TestDb> {
        let admin = admin_url()?;
        Some(Self::create_in(&admin, prefix).unwrap_or_else(|e| panic!("creating a database: {e}")))
    }

    /// A fresh `{prefix}_{pid}_{n}` database on the server of `admin`.
    pub fn create_in(admin: &str, prefix: &str) -> Result<TestDb, sqlx::Error> {
        let name = unique(prefix);
        // The name of a killed earlier process with this pid may be left.
        let sql = vec![
            format!("DROP DATABASE IF EXISTS {name} WITH (FORCE)"),
            format!("CREATE DATABASE {name}"),
        ];
        let a = admin.to_string();
        blocking(async move { exec(&a, &sql).await })?;
        Ok(TestDb {
            admin: admin.to_string(),
            url: replace_db(admin, &name),
            name,
            keep: false,
        })
    }

    /// Leaves the database in place when the guard drops, for a run kept
    /// for inspection.
    pub fn keep(&mut self) {
        self.keep = true;
    }

    /// Drops the database now, returning the error that a drop by `Drop`
    /// would panic with.
    pub fn close(mut self) -> Result<(), sqlx::Error> {
        self.keep = true;
        self.drop_now()
    }

    fn drop_now(&self) -> Result<(), sqlx::Error> {
        let admin = self.admin.clone();
        // FORCE ends the connections a test or its servers left open.
        let sql = vec![format!(
            "DROP DATABASE IF EXISTS {} WITH (FORCE)",
            self.name
        )];
        blocking(async move { exec(&admin, &sql).await })
    }
}

impl Drop for TestDb {
    fn drop(&mut self) {
        if self.keep {
            return;
        }
        if let Err(e) = self.drop_now() {
            cleanup_failed(&format!("database {}", self.name), e);
        }
    }
}

/// Whether a database named `name` exists on the admin URL's server.
pub fn database_exists(admin: &str, name: &str) -> bool {
    let (admin, name) = (admin.to_string(), name.to_string());
    blocking(async move {
        let mut c = PgConnection::connect(&admin).await?;
        let n: i64 = sqlx::query_scalar("SELECT count(*) FROM pg_database WHERE datname = $1")
            .bind(&name)
            .fetch_one(&mut c)
            .await?;
        Ok::<_, sqlx::Error>(n > 0)
    })
    .unwrap()
}
