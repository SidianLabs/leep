//! The run's throwaway Postgres database. `leep_meta::pg_test` has one like
//! it, but the harness depends on no leep crate but `leep-core`: it must see
//! the server from outside, as a client does.

use std::future::Future;
use std::time::Duration;

use anyhow::{Context, Result};
use sqlx::{AssertSqlSafe, Connection, PgConnection};

/// Dropped when the guard goes out of scope unless [`keep`](PgDb::keep) was
/// called, so a run that stops on an error before its end leaves nothing
/// behind either.
pub struct PgDb {
    admin: String,
    pub name: String,
    pub url: String,
    keep: bool,
}

impl PgDb {
    /// A fresh `{prefix}_{pid}` database on the server of `admin`.
    pub fn create_in(admin: &str, prefix: &str) -> Result<PgDb> {
        let name = format!("{prefix}_{}", std::process::id());
        let plain = |b: u8| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'_';
        anyhow::ensure!(
            name.len() <= 63 && name.bytes().all(plain),
            "not a plain Postgres identifier: {name}"
        );
        exec(admin, format!("CREATE DATABASE {name}"))?;
        Ok(PgDb {
            admin: admin.to_string(),
            url: replace_db(admin, &name),
            name,
            keep: false,
        })
    }

    /// Leaves the database in place when the guard drops, for a failed run
    /// kept for inspection.
    pub fn keep(&mut self) {
        self.keep = true;
    }

    /// Drops the database now, so the caller sees the error.
    pub fn close(mut self) -> Result<()> {
        self.keep = true;
        self.drop_now()
    }

    fn drop_now(&self) -> Result<()> {
        // FORCE ends the connections the server left open.
        let sql = format!("DROP DATABASE IF EXISTS {} WITH (FORCE)", self.name);
        exec(&self.admin, sql)
    }
}

impl Drop for PgDb {
    fn drop(&mut self) {
        if !self.keep {
            if let Err(e) = self.drop_now() {
                eprintln!("could not drop database {}: {e:#}", self.name);
            }
        }
    }
}

/// Runs one statement, on a thread and runtime of its own so that it works
/// from `Drop` inside the harness's runtime.
fn exec(admin: &str, sql: String) -> Result<()> {
    let admin = admin.to_string();
    blocking(async move {
        let mut c = PgConnection::connect(&admin).await?;
        sqlx::query(AssertSqlSafe(sql)).execute(&mut c).await?;
        c.close().await
    })
}

fn blocking(f: impl Future<Output = Result<(), sqlx::Error>> + Send + 'static) -> Result<()> {
    std::thread::spawn(move || {
        let rt = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()?;
        Ok(rt.block_on(f)?)
    })
    .join()
    .ok()
    .context("the database thread panicked")?
}

/// `admin` with only the database name swapped: user, host, port and query
/// parameters (a Unix-socket `host=`) carry over. A `dbname=` parameter,
/// which sqlx lets override the path, is replaced too.
fn replace_db(admin: &str, db: &str) -> String {
    let (base, query) = match admin.split_once('?') {
        Some((b, q)) => (b, Some(q)),
        None => (admin, None),
    };
    let host = base.find("://").map_or(0, |i| i + 3);
    let end = base[host..].find('/').map_or(base.len(), |i| host + i);
    let mut out = format!("{}/{db}", &base[..end]);
    for (i, kv) in query.iter().flat_map(|q| q.split('&')).enumerate() {
        out.push(if i == 0 { '?' } else { '&' });
        match kv.split_once('=') {
            Some(("dbname", _)) => out.push_str(&format!("dbname={db}")),
            _ => out.push_str(kv),
        }
    }
    out
}

/// A connection for evidence, given up after 30 seconds: a store that
/// hangs must not hang what is saving evidence about it. Its statements are
/// bounded the same way.
async fn connect_within(url: &str, what: &str) -> Result<PgConnection> {
    let mut c = tokio::time::timeout(Duration::from_secs(30), PgConnection::connect(url))
        .await
        .map_err(|_| anyhow::anyhow!("{what}: no connection within 30s"))?
        .context(what.to_string())?;
    sqlx::query("SET statement_timeout = '30s'")
        .execute(&mut c)
        .await
        .context("setting statement_timeout")?;
    Ok(c)
}

/// pid, state, wait event type, wait event, seconds running, query.
type ActivityRow = (
    Option<i32>,
    Option<String>,
    Option<String>,
    Option<String>,
    Option<f64>,
    Option<String>,
);

/// `pg_stat_activity` of the store's database, as JSON rows: what a final
/// step that ran out of time was waiting on.
pub async fn activity(url: &str) -> Result<serde_json::Value> {
    let mut c = connect_within(url, "connecting for pg_stat_activity").await?;
    let rows: Vec<ActivityRow> = sqlx::query_as(
        "SELECT pid, state, wait_event_type, wait_event, \
             extract(epoch FROM now() - query_start)::float8, left(query, 1000) \
             FROM pg_stat_activity WHERE datname = current_database() ORDER BY query_start",
    )
    .fetch_all(&mut c)
    .await
    .context("reading pg_stat_activity")?;
    Ok(serde_json::Value::Array(
        rows.into_iter()
            .map(|(pid, state, wt, w, secs, q)| {
                serde_json::json!({
                    "pid": pid, "state": state, "wait_event_type": wt,
                    "wait_event": w, "running_secs": secs, "query": q,
                })
            })
            .collect(),
    ))
}

/// Every `derived` row keyed by `key` (a hash in hex), kind and value in
/// hex: gc's records of a blob (condemned, rescued, doomed) are keyed by it.
pub async fn rows_keyed(url: &str, key_hex: &str) -> Result<Vec<(String, String)>> {
    let mut c = connect_within(url, "connecting to read derived rows").await?;
    sqlx::query_as(
        "SELECT kind, encode(value, 'hex') FROM derived WHERE key = decode($1, 'hex') ORDER BY kind",
    )
    .bind(key_hex)
    .fetch_all(&mut c)
    .await
    .context("reading derived rows")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_the_database_name_is_swapped() {
        for (admin, want) in [
            (
                "postgres://u:p@h:5432/postgres?sslmode=disable",
                "postgres://u:p@h:5432/x?sslmode=disable",
            ),
            ("postgres://h", "postgres://h/x"),
            (
                "postgres:///a?host=/tmp&dbname=a",
                "postgres:///x?host=/tmp&dbname=x",
            ),
        ] {
            assert_eq!(replace_db(admin, "x"), want);
        }
    }

    #[test]
    fn the_database_goes_with_its_guard() {
        let Some(admin) = std::env::var("LEEP_TEST_POSTGRES_URL")
            .ok()
            .filter(|u| !u.is_empty())
        else {
            // As `leep_meta::pg_test`, which this crate does not depend on.
            assert!(
                std::env::var_os("LEEP_TEST_REQUIRE_POSTGRES").is_none(),
                "LEEP_TEST_REQUIRE_POSTGRES is set but LEEP_TEST_POSTGRES_URL is not"
            );
            use std::io::Write;
            let _ = writeln!(
                std::io::stderr().lock(),
                "SKIPPED: postgres (set LEEP_TEST_POSTGRES_URL) in leep_soak"
            );
            return;
        };
        let reachable = |url: &str| exec(url, "SELECT 1".into()).is_ok();
        let db = PgDb::create_in(&admin, "leep_soak_guard").unwrap();
        let url = db.url.clone();
        assert!(reachable(&url));
        drop(db);
        assert!(!reachable(&url));
        let mut kept = PgDb::create_in(&admin, "leep_soak_kept").unwrap();
        kept.keep();
        let (url, name) = (kept.url.clone(), kept.name.clone());
        drop(kept);
        assert!(reachable(&url));
        exec(&admin, format!("DROP DATABASE {name}")).unwrap();
    }
}
