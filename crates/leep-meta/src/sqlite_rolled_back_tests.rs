//! Writes SQLite refuses for want of room or on an I/O error, most of which
//! end the transaction they are in. What the store answered is stored, what
//! it refused is not, and it goes on without a restart.
//! `tests/sqlite_no_room.rs` does the same with real I/O errors.

use bytes::Bytes;
use leep_core::{ChangesetId, Hash, MetaStore, RefUpdateContext};
use sqlx::{AssertSqlSafe, Connection as _, Executor as _, SqliteConnection};

use crate::sqlite::MIGRATIONS;
use crate::tests::cs;
use crate::{SchemaMode, SqliteMetaStore};

#[derive(Clone, Copy, Debug)]
enum Fails {
    /// A statement finds no page left for its row.
    Room,
    /// A statement fails and ends the transaction, on any connection.
    Statement,
    /// The commit fails and ends the transaction, as on a write or sync that
    /// fails.
    Commit,
    /// The commit finds the file in use and leaves the transaction open.
    Busy,
}

const REFUSE: &str = "CREATE TRIGGER refuse BEFORE INSERT ON derived WHEN NEW.kind = 'x-v1' \
     BEGIN SELECT RAISE(ROLLBACK, 'refused'); END";

async fn set(s: &SqliteMetaStore, how: Fails, failing: bool) {
    let _turn = s.writer.turn().await.unwrap();
    let mut c = s.pool.acquire().await.unwrap();
    let sql = match (how, failing) {
        // Never set below what the file holds.
        (Fails::Room, true) => "PRAGMA max_page_count = 1",
        (Fails::Room, false) => "PRAGMA max_page_count = 1000000",
        (Fails::Statement, true) => REFUSE,
        (Fails::Statement, false) => "DROP TRIGGER refuse",
        (Fails::Commit, _) => {
            let mut c = c.lock_handle().await.unwrap();
            return c.set_commit_hook(move || !failing);
        }
        (Fails::Busy, _) => "PRAGMA busy_timeout = 0",
    };
    c.execute(AssertSqlSafe(sql)).await.unwrap();
}

async fn moved(s: &SqliteMetaStore, from: ChangesetId, to: ChangesetId) -> bool {
    let ctx = RefUpdateContext::new("land");
    let done = s.cas_ref_logged("main", Some(from), Some(to), &ctx).await;
    done.unwrap()
}

#[tokio::test]
async fn a_refused_write_costs_no_later_write() {
    for how in [Fails::Room, Fails::Statement, Fails::Commit, Fails::Busy] {
        let dir = tempfile::tempdir().unwrap();
        let url = format!("sqlite://{}?mode=rwc", dir.path().join("m.db").display());
        // One connection, so that the next call gets the one that failed. A
        // commit waits for readers only without a write-ahead log.
        let s = match how {
            Fails::Busy => SqliteMetaStore::create_single(&url).await,
            _ => SqliteMetaStore::connect_with_max(&url, SchemaMode::Migrate, MIGRATIONS, 1).await,
        };
        let s = s.unwrap();
        let a = s.put_changeset(&cs(1)).await.unwrap();
        let b = s.put_changeset(&cs(2)).await.unwrap();
        let ctx = RefUpdateContext::new("land");
        assert!(s.cas_ref_logged("main", None, Some(a), &ctx).await.unwrap());

        let mut other = SqliteConnection::connect(&url).await.unwrap();
        if matches!(how, Fails::Busy) {
            let read = "BEGIN; SELECT * FROM refs";
            other.execute(sqlx::raw_sql(read)).await.unwrap();
        }
        set(&s, how, true).await;
        let (x, y) = (Hash::of_blob(b"x"), Hash::of_blob(b"y"));
        let big = Bytes::from(vec![1; 100_000]);
        let refused = s.put_derived_if_absent("x-v1", &x, big).await;
        assert!(refused.is_err(), "{how:?}");
        if matches!(how, Fails::Busy) {
            other.execute("ROLLBACK").await.unwrap();
        }
        set(&s, how, false).await;

        // A move that finds the ref elsewhere rolls back; the next commits.
        assert!(!moved(&s, b, a).await, "{how:?}");
        assert!(moved(&s, a, b).await, "{how:?}");
        let put = s.put_derived("y-v1", &y, Bytes::from_static(b"y")).await;

        let head: Vec<u8> = sqlx::query_scalar("SELECT target FROM refs WHERE name = 'main'")
            .fetch_one(&mut other)
            .await
            .unwrap();
        assert_eq!(head, b.0.as_bytes(), "{how:?}: an answered move is lost");
        put.unwrap();
        let kinds: Vec<String> = sqlx::query_scalar("SELECT kind FROM derived")
            .fetch_all(&mut other)
            .await
            .unwrap();
        assert_eq!(kinds, ["y-v1"], "{how:?}");
    }
}

/// sqlx's own `begin` would open a savepoint on such a connection.
#[tokio::test]
async fn no_transaction_begins_inside_one() {
    let s = SqliteMetaStore::connect("sqlite::memory:").await.unwrap();
    set(&s, Fails::Statement, true).await;
    let key = Hash::of_blob(b"x");
    let put = s.put_derived_if_absent("x-v1", &key, Bytes::new()).await;
    put.unwrap_err();
    // An in-memory store keeps its one connection.
    let begun = crate::sqlite::begin_deferred(&s.pool).await;
    assert!(matches!(begun, Err(sqlx::Error::InvalidSavePointStatement)));
}

/// A dropped call's rollback is only queued when its connection comes back:
/// that one is waited for, not closed.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_connection_whose_call_was_dropped_is_kept() {
    let dir = tempfile::tempdir().unwrap();
    let url = format!("sqlite://{}?mode=rwc", dir.path().join("m.db").display());
    let s = SqliteMetaStore::connect_with_max(&url, SchemaMode::Migrate, MIGRATIONS, 1).await;
    let s = s.unwrap();
    // Only the connection that made it sees a temporary table.
    let mark = "CREATE TEMP TABLE mark (id INTEGER)";
    let turn = s.writer.turn().await.unwrap();
    s.pool.execute(mark).await.unwrap();
    drop(turn);

    let mut tx = crate::sqlite::begin_deferred(&s.pool).await.unwrap();
    // The connection is still at this when the rollback is queued.
    let long = "WITH RECURSIVE n(i) AS (SELECT 1 UNION ALL SELECT i + 1 FROM n WHERE i < 1000000) \
         SELECT count(*) FROM n";
    let short = std::time::Duration::from_millis(1);
    let done = tokio::time::timeout(short, tx.execute(long)).await;
    assert!(
        done.is_err(),
        "the statement ended before the call was dropped"
    );
    drop(tx);

    let marks = sqlx::query("SELECT * FROM mark").fetch_all(&s.pool).await;
    assert!(marks.is_ok(), "a good connection was closed: {marks:?}");
}
