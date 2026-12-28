//! Turns at SQLite's one write lock, and joined commits.
//!
//! SQLite has one writer at a time. A connection that finds the lock taken
//! sleeps and asks again (1 ms, 2 ms, up to 100 ms), so under many small
//! writes the lock lies free while its waiters sleep, each holding one of
//! the store's few connections that readers need. Writers of one process
//! wait here instead, in order and without a connection, and SQLite's own
//! wait is left for other processes. The turn belongs to the database file, so
//! two stores a process opens on one file (the server's and its compactor's)
//! share it.
//!
//! A commit costs a sync whatever it holds, so plain writes (upserts whose
//! callers learn nothing but that they are stored) that wait together are
//! committed together. A caller is answered only once the commit that holds
//! its rows is done, and its rows are in one commit, whole, as before.
//!
//! GC's fence counts on a request writing nothing long after it ended (ADR
//! 0012), so a write whose caller went away is left out once the transaction
//! has the lock, however long that took to get.

use std::collections::HashMap;
use std::path::PathBuf;
use std::sync::{Arc, Mutex, MutexGuard, OnceLock, Weak};
use std::time::Duration;

use leep_core::{ChangesetId, DerivedRow, Error, Result};
use sqlx::{QueryBuilder, Sqlite, SqliteConnection, SqlitePool};
use tokio::sync::oneshot;
use tokio::time::Instant;

use crate::sqlite::begin_immediate;
use crate::storage;

/// Writes committed together at most, and the rows and bytes past which no
/// more join: a transaction holds the lock that lands wait for.
const MAX_JOINED: usize = 256;
const MAX_JOINED_ROWS: usize = 2048;
const MAX_JOINED_BYTES: usize = 4 << 20;

/// A plain write: changesets stored unless they are, then rows upserted in
/// order.
struct Plain {
    changesets: Vec<(ChangesetId, Vec<u8>)>,
    rows: Vec<DerivedRow>,
    since: Instant,
    done: oneshot::Sender<Result<()>>,
}

impl Plain {
    fn rows(&self) -> usize {
        self.rows.len() + self.changesets.len()
    }

    fn bytes(&self) -> usize {
        self.rows.iter().map(|r| r.value.len()).sum::<usize>()
            + self.changesets.iter().map(|(_, d)| d.len()).sum::<usize>()
    }
}

#[derive(Default)]
struct Queue {
    waiting: Vec<Plain>,
    /// A task is writing what waits.
    running: bool,
}

pub(crate) struct Writer {
    pool: SqlitePool,
    has_stored_at: bool,
    turn: Arc<Turn>,
    /// How long a write waits for its turn or the lock before it fails.
    wait: Duration,
    queue: Mutex<Queue>,
    /// The writes of each batch taken from the queue, for tests.
    #[cfg(test)]
    batches: Mutex<Vec<usize>>,
}

/// Held by the one writer of a database file whose turn it is.
type Turn = tokio::sync::Mutex<()>;
type Turns = Mutex<HashMap<PathBuf, Weak<Turn>>>;
static TURNS: OnceLock<Turns> = OnceLock::new();

/// The turn at the write lock of `pool`'s database file.
pub(crate) fn turn_of(pool: &SqlitePool) -> Arc<Turn> {
    let options = pool.connect_options();
    let file = options.get_filename();
    // An in-memory database has a name of its own and no file.
    let file = std::fs::canonicalize(file).unwrap_or_else(|_| file.to_path_buf());
    let turns = TURNS.get_or_init(Default::default);
    let mut turns = turns.lock().unwrap_or_else(|e| e.into_inner());
    if let Some(t) = turns.get(&file).and_then(Weak::upgrade) {
        return t;
    }
    turns.retain(|_, t| t.strong_count() > 0);
    let turn = Arc::default();
    turns.insert(file, Arc::downgrade(&turn));
    turn
}

/// The file of a test that drops calls while they commit: the turn is free
/// then, and the commit still runs on the connection's thread.
#[cfg(test)]
pub(crate) const COMMITS_DROPPED: &str = "commits-dropped.db";

/// In this crate's unit tests, a commit made while nobody holds the file's
/// turn is refused, on every connection of every store: a new write that
/// forgets to take one fails the first test that makes it alone. Not in a
/// file of the name [`COMMITS_DROPPED`].
#[cfg(test)]
pub(crate) async fn check_turns(conn: &mut SqliteConnection) -> sqlx::Result<()> {
    let file: Option<String> =
        sqlx::query_scalar("SELECT NULLIF(file, '') FROM pragma_database_list WHERE name = 'main'")
            .fetch_one(&mut *conn)
            .await?;
    let Some(file) = file.and_then(|f| std::fs::canonicalize(f).ok()) else {
        return Ok(());
    };
    if file.ends_with(COMMITS_DROPPED) {
        return Ok(());
    }
    conn.lock_handle().await?.set_commit_hook(move || {
        let turn = TURNS.get().and_then(|t| {
            let t = t.lock().unwrap_or_else(|e| e.into_inner());
            t.get(&file).and_then(Weak::upgrade)
        });
        turn.is_some_and(|t| t.try_lock().is_err())
    });
    Ok(())
}

/// The turn, for a transaction that outlives the call that began it.
pub(crate) async fn take_owned(
    turn: Arc<Turn>,
    wait: Duration,
) -> Result<tokio::sync::OwnedMutexGuard<()>> {
    tokio::time::timeout(wait, turn.lock_owned())
        .await
        .map_err(|_| Error::Storage(no_turn(wait)))
}

pub(crate) async fn take(turn: &Turn, wait: Duration) -> Result<tokio::sync::MutexGuard<'_, ()>> {
    tokio::time::timeout(wait, turn.lock())
        .await
        .map_err(|_| Error::Storage(no_turn(wait)))
}

fn no_turn(wait: Duration) -> String {
    format!("database is locked: no turn to write within {wait:?}")
}

/// Ends the writing task's hold on the queue however it ends: a panic or a
/// runtime shutting down fails the writes left instead of stranding them.
struct Running<'a>(&'a Writer, bool);

impl Drop for Running<'_> {
    fn drop(&mut self) {
        if !self.1 {
            let mut q = self.0.lock();
            q.running = false;
            q.waiting.clear();
        }
    }
}

impl Writer {
    pub(crate) fn new(pool: SqlitePool, has_stored_at: bool, wait: Duration) -> Arc<Self> {
        Arc::new(Self {
            turn: turn_of(&pool),
            pool,
            has_stored_at,
            wait,
            queue: Mutex::default(),
            #[cfg(test)]
            batches: Mutex::default(),
        })
    }

    fn lock(&self) -> MutexGuard<'_, Queue> {
        self.queue.lock().unwrap_or_else(|e| e.into_inner())
    }

    /// This process's turn to write. Take it before a connection, never
    /// while holding one, and keep it to the end of the transaction. Fails
    /// after as long as SQLite would wait for its lock, so writers queued
    /// behind another process's transaction do not each wait that long in
    /// turn.
    pub(crate) async fn turn(&self) -> Result<tokio::sync::MutexGuard<'_, ()>> {
        take(&self.turn, self.wait).await
    }

    /// Store `changesets` (encoded) and `rows` in one commit, which other
    /// plain writes may share.
    pub(crate) async fn put(
        self: &Arc<Self>,
        changesets: Vec<(ChangesetId, Vec<u8>)>,
        rows: Vec<DerivedRow>,
    ) -> Result<()> {
        let (done, answer) = oneshot::channel();
        let start = {
            let mut q = self.lock();
            q.waiting.push(Plain {
                changesets,
                rows,
                since: Instant::now(),
                done,
            });
            !std::mem::replace(&mut q.running, true)
        };
        if start {
            // Spawned, so a caller that goes away does not take the writes
            // that joined its own with it.
            tokio::spawn(Arc::clone(self).run());
        }
        answer
            .await
            .unwrap_or_else(|_| Err(Error::Storage("the SQLite writer stopped".into())))
    }

    async fn run(self: Arc<Self>) {
        let mut running = Running(&self, false);
        // One place in the line for the turn, kept while writes that waited
        // too long fail: a new place would be the last, and the writes left
        // have less time than the line is long.
        let turn = self.turn.lock();
        tokio::pin!(turn);
        loop {
            let oldest = {
                let mut q = self.lock();
                q.waiting.retain(|w| !w.done.is_closed());
                let Some(w) = q.waiting.first() else {
                    q.running = false;
                    running.1 = true;
                    return;
                };
                w.since
            };
            // The turn first: what arrives while waiting for it joins.
            let got = tokio::time::timeout_at(oldest + self.wait, turn.as_mut()).await;
            let Ok(_turn) = got else {
                let all = std::mem::take(&mut self.lock().waiting);
                self.not_begun(all, no_turn(self.wait));
                continue;
            };
            turn.set(self.turn.lock());
            let mut batch = self.next_batch();
            if batch.is_empty() {
                continue;
            }
            #[cfg(test)]
            self.batches.lock().unwrap().push(batch.len());
            metrics::histogram!("leep_meta_sqlite_joined_writes").record(batch.len() as f64);
            match self.commit(&mut batch).await {
                Err(Failed::Written(_)) if batch.len() > 1 => {}
                done => {
                    self.settle(batch, done);
                    continue;
                }
            }
            // One write may have failed the others: each alone, so each gets
            // its own answer. Repeating one that did commit is harmless, as
            // its caller still waits and this holds the turn. A commit whose
            // sync failed is in the write-ahead log but not in its index, and
            // these overwrite it; it comes back only if the log is recovered
            // first (a kill, or the last connection closed without its
            // checkpoint), with rows these upserts write again anyway. A
            // refused land may turn out applied the same way ("Failure
            // model", docs/ARCHITECTURE.md).
            while !batch.is_empty() {
                let mut one: Vec<Plain> = batch.drain(..1).collect();
                let done = self.commit(&mut one).await;
                if matches!(done, Err(Failed::Begin { .. })) {
                    // The rest would fail the same way, each after as long.
                    one.append(&mut batch);
                }
                self.settle(one, done);
            }
        }
    }

    /// Take the writes of the next commit: the oldest, as many as may join.
    fn next_batch(&self) -> Vec<Plain> {
        let mut q = self.lock();
        let (mut rows, mut bytes) = (0, 0);
        let n = q
            .waiting
            .iter()
            .take(MAX_JOINED)
            .take_while(|w| {
                let room = rows < MAX_JOINED_ROWS && bytes < MAX_JOINED_BYTES;
                rows += w.rows();
                bytes += w.bytes();
                room
            })
            .count();
        q.waiting.drain(..n).collect()
    }

    fn settle(&self, writes: Vec<Plain>, done: std::result::Result<(), Failed>) {
        match done {
            Err(Failed::Begin { why, waited: true }) => self.not_begun(writes, why),
            Err(Failed::Begin { why, .. } | Failed::Written(why)) => answer(writes, Err(why)),
            Ok(()) => answer(writes, Ok(())),
        }
    }

    /// No transaction began for `writes` in the time one waits: those that
    /// waited as long fail, and those that came later wait on, first in line.
    fn not_begun(&self, writes: Vec<Plain>, why: String) {
        let (late, early): (Vec<_>, Vec<_>) = writes
            .into_iter()
            .partition(|w| w.since.elapsed() >= self.wait);
        answer(late, Err(why));
        self.lock().waiting.splice(..0, early);
    }

    /// Write `batch` in one transaction, without the writes whose callers
    /// went away before it had the lock: those are dropped from `batch`.
    async fn commit(&self, batch: &mut Vec<Plain>) -> std::result::Result<(), Failed> {
        let mut tx = begin_immediate(&self.pool)
            .await
            .map_err(|e| Failed::Begin {
                waited: matches!(e, sqlx::Error::PoolTimedOut) || crate::sqlite::is_busy(&e),
                why: e.to_string(),
            })?;
        batch.retain(|w| !w.done.is_closed());
        let written: Result<()> = async {
            let changesets: Vec<_> = batch.iter().flat_map(|w| &w.changesets).collect();
            put_changesets(&mut tx, self.has_stored_at, &changesets).await?;
            put_rows(&mut tx, batch.iter().flat_map(|w| &w.rows)).await?;
            tx.commit().await.map_err(storage)
        }
        .await;
        written.map_err(|e| {
            Failed::Written(match e {
                Error::Storage(why) => why,
                e => e.to_string(),
            })
        })
    }
}

/// A commit that did not happen, and why.
enum Failed {
    /// No transaction began, whatever the writes are; `waited`: for a
    /// connection or for the lock, which another process may hold.
    Begin { why: String, waited: bool },
    /// The database refused a write or the commit.
    Written(String),
}

fn answer(writes: Vec<Plain>, done: std::result::Result<(), String>) {
    for w in writes {
        let _ = w.done.send(done.clone().map_err(Error::Storage));
    }
}

/// Store one encoded changeset unless it is stored, with its store time on
/// schemas that have the column.
pub(crate) async fn insert_changeset(
    conn: &mut SqliteConnection,
    has_stored_at: bool,
    id: &ChangesetId,
    data: &[u8],
) -> Result<bool> {
    let q = if has_stored_at {
        sqlx::query(
            "INSERT INTO changesets (id, data, stored_at) VALUES (?, ?, ?) \
             ON CONFLICT DO NOTHING",
        )
        .bind(id.0.as_bytes().as_slice())
        .bind(data)
        .bind(crate::stored_now())
    } else {
        sqlx::query("INSERT INTO changesets (id, data) VALUES (?, ?) ON CONFLICT DO NOTHING")
            .bind(id.0.as_bytes().as_slice())
            .bind(data)
    };
    let n = q.execute(conn).await.map_err(storage)?.rows_affected();
    Ok(n == 1)
}

/// Values in one statement. Each statement is handed to the connection's
/// thread and back, which costs more than the row it writes; a few fixed
/// sizes keep the statements prepared.
const STATEMENT_ROWS: [usize; 4] = [64, 16, 4, 1];

/// `items` cut into the largest pieces of [`STATEMENT_ROWS`], in order.
fn pieces<T>(mut items: &[T]) -> impl Iterator<Item = &[T]> {
    std::iter::from_fn(move || {
        let n = *STATEMENT_ROWS.iter().find(|n| **n <= items.len())?;
        let (piece, rest) = items.split_at(n);
        items = rest;
        Some(piece)
    })
}

/// Store encoded changesets unless they are stored.
async fn put_changesets(
    conn: &mut SqliteConnection,
    has_stored_at: bool,
    changesets: &[&(ChangesetId, Vec<u8>)],
) -> Result<()> {
    for piece in pieces(changesets) {
        let mut q = QueryBuilder::<Sqlite>::new(if has_stored_at {
            "INSERT INTO changesets (id, data, stored_at) "
        } else {
            "INSERT INTO changesets (id, data) "
        });
        q.push_values(piece, |mut v, (id, data)| {
            v.push_bind(id.0.as_bytes().as_slice())
                .push_bind(data.as_slice());
            if has_stored_at {
                v.push_bind(crate::stored_now());
            }
        });
        q.push(" ON CONFLICT DO NOTHING");
        q.build().execute(&mut *conn).await.map_err(storage)?;
    }
    Ok(())
}

/// Upsert `rows` in order: of two with one key the later stays, in one
/// statement as in two.
pub(crate) async fn put_rows(
    conn: &mut SqliteConnection,
    rows: impl IntoIterator<Item = &DerivedRow>,
) -> Result<()> {
    let rows: Vec<&DerivedRow> = rows.into_iter().collect();
    for piece in pieces(&rows) {
        let mut q = QueryBuilder::<Sqlite>::new("INSERT INTO derived (kind, key, value) ");
        q.push_values(piece, |mut v, r| {
            v.push_bind(r.kind.as_str())
                .push_bind(r.key.as_bytes().as_slice())
                .push_bind(r.value.as_ref());
        });
        q.push(
            " ON CONFLICT (kind, key) DO UPDATE SET value = excluded.value \
             WHERE derived.value IS NOT excluded.value",
        );
        q.build().execute(&mut *conn).await.map_err(storage)?;
    }
    Ok(())
}

#[cfg(test)]
#[allow(clippy::disallowed_methods)]
mod tests {
    use std::sync::atomic::{AtomicUsize, Ordering};

    use bytes::Bytes;
    use leep_core::{Hash, MetaStore};

    use super::*;
    use crate::SqliteMetaStore;

    async fn store() -> (tempfile::TempDir, SqliteMetaStore) {
        let dir = tempfile::tempdir().unwrap();
        let url = format!("sqlite://{}?mode=rwc", dir.path().join("meta.db").display());
        (dir, SqliteMetaStore::connect(&url).await.unwrap())
    }

    fn row(kind: &str, i: u32) -> DerivedRow {
        DerivedRow::new(
            kind,
            Hash::of_blob(&i.to_be_bytes()),
            Bytes::from(i.to_string()),
        )
    }

    async fn waiting(w: &Writer, n: usize) {
        while w.lock().waiting.len() != n {
            tokio::time::sleep(Duration::from_millis(1)).await;
        }
    }

    /// Queue one put per item while something else holds the turn, so they
    /// wait together, then let them go.
    async fn put_together(s: &SqliteMetaStore, puts: Vec<Vec<DerivedRow>>) -> Vec<Result<()>> {
        let turn = s.writer.turn().await.unwrap();
        let n = puts.len();
        let puts: Vec<_> = puts
            .into_iter()
            .map(|rows| {
                let w = Arc::clone(&s.writer);
                tokio::spawn(async move { w.put(Vec::new(), rows).await })
            })
            .collect();
        waiting(&s.writer, n).await;
        s.writer.batches.lock().unwrap().clear();
        drop(turn);
        let mut out = Vec::new();
        for p in puts {
            out.push(p.await.unwrap());
        }
        out
    }

    #[tokio::test]
    async fn plain_writes_that_wait_share_a_commit() {
        let (_dir, s) = store().await;
        let rows: Vec<DerivedRow> = (0..40).map(|i| row("k", i)).collect();
        let keys: Vec<Hash> = rows.iter().map(|r| r.key).collect();
        let done = put_together(&s, rows.into_iter().map(|r| vec![r]).collect()).await;
        assert!(done.iter().all(Result::is_ok));
        assert_eq!(*s.writer.batches.lock().unwrap(), [40]);
        let got = s.get_derived_many("k", &keys).await.unwrap();
        for (i, v) in got.into_iter().enumerate() {
            assert_eq!(v.unwrap(), i.to_string());
        }
        // The queue starts again after it ran dry.
        s.put_derived_many(&[row("k", 100)]).await.unwrap();
        assert!(!s.writer.lock().running);
    }

    /// Rows past one statement, with keys given more than once: the last
    /// value of each stays, whichever statement it falls in.
    #[tokio::test]
    async fn the_later_of_two_rows_stays() {
        let (_dir, s) = store().await;
        let mut rows: Vec<DerivedRow> = (0..150).map(|i| row("k", i % 50)).collect();
        for (i, r) in rows.iter_mut().enumerate() {
            r.value = Bytes::from(i.to_string());
        }
        let keys: Vec<Hash> = rows[..50].iter().map(|r| r.key).collect();
        s.put_derived_many(&rows).await.unwrap();
        for (i, v) in s
            .get_derived_many("k", &keys)
            .await
            .unwrap()
            .iter()
            .enumerate()
        {
            assert_eq!(v.as_deref().unwrap(), (100 + i).to_string().as_bytes());
        }
        assert_eq!(s.count_derived("k").await.unwrap(), 50);
    }

    /// A write the database refuses gets the refusal; those that waited with
    /// it are stored.
    #[tokio::test]
    async fn a_refused_write_fails_alone() {
        let (_dir, s) = store().await;
        let turn = s.writer.turn().await.unwrap();
        sqlx::query(
            "CREATE TRIGGER no_bad BEFORE INSERT ON derived WHEN NEW.kind = 'bad' \
             BEGIN SELECT RAISE(ABORT, 'refused'); END",
        )
        .execute(&s.pool)
        .await
        .unwrap();
        drop(turn);
        let rows = vec![vec![row("k", 0)], vec![row("bad", 1)], vec![row("k", 2)]];
        let done = put_together(&s, rows).await;
        assert!(done[0].is_ok() && done[2].is_ok());
        let e = done[1].as_ref().unwrap_err().to_string();
        assert!(e.contains("refused"), "{e}");
        let keys = [row("k", 0).key, row("k", 1).key, row("k", 2).key];
        let there = s.derived_present("k", &keys).await.unwrap();
        assert_eq!(there, [true, false, true]);
        assert_eq!(s.count_derived("bad").await.unwrap(), 0);
    }

    /// A commit holds at most so many writes, rows and bytes, and always at
    /// least one write.
    #[tokio::test]
    async fn a_commit_takes_only_so_much() {
        let (_dir, s) = store().await;
        let batches = |s: &SqliteMetaStore| s.writer.batches.lock().unwrap().clone();
        let one = |i| vec![row("k", i)];
        put_together(&s, (0..300).map(one).collect()).await;
        assert_eq!(batches(&s), [256, 44]);
        let many = |i: u32| (0..1000).map(|j| row("k", i * 1000 + j)).collect();
        put_together(&s, (0..5).map(many).collect()).await;
        assert_eq!(batches(&s), [3, 2]);
        let big = |i| {
            vec![DerivedRow::new(
                "k",
                row("k", i).key,
                vec![0u8; 3 << 20].into(),
            )]
        };
        put_together(&s, (0..5).map(big).collect()).await;
        assert_eq!(batches(&s), [2, 2, 1]);
    }

    /// A pool on a file of its own that gives up after `wait`, and a second
    /// one in place of another process.
    async fn pools(wait: Duration) -> (tempfile::TempDir, SqlitePool, SqlitePool) {
        let dir = tempfile::tempdir().unwrap();
        let options = sqlx::sqlite::SqliteConnectOptions::new()
            .filename(dir.path().join("w.db"))
            .create_if_missing(true)
            .journal_mode(sqlx::sqlite::SqliteJournalMode::Wal)
            .busy_timeout(wait);
        let pool = SqlitePool::connect_with(options.clone()).await.unwrap();
        sqlx::query(
            "CREATE TABLE derived (kind TEXT, key BLOB, value BLOB, PRIMARY KEY (kind, key))",
        )
        .execute(&pool)
        .await
        .unwrap();
        let other = SqlitePool::connect_with(options).await.unwrap();
        (dir, pool, other)
    }

    fn put_one(w: &Arc<Writer>, r: DerivedRow) -> tokio::task::JoinHandle<Result<()>> {
        let w = Arc::clone(w);
        tokio::spawn(async move { w.put(Vec::new(), vec![r]).await })
    }

    async fn stored(pool: &SqlitePool) -> Vec<String> {
        sqlx::query_scalar("SELECT kind FROM derived ORDER BY kind")
            .fetch_all(pool)
            .await
            .unwrap()
    }

    /// While another process keeps the lock, writes that wait together fail
    /// after one wait for it, not one each.
    #[tokio::test]
    async fn a_lock_kept_elsewhere_fails_all_after_one_wait() {
        let wait = Duration::from_millis(300);
        let (_dir, pool, other) = pools(wait).await;
        let held = other.begin_with("BEGIN IMMEDIATE").await.unwrap();
        let w = Writer::new(pool, true, wait);
        let turn = w.turn().await.unwrap();
        let puts: Vec<_> = (0..20).map(|i| put_one(&w, row("k", i))).collect();
        waiting(&w, 20).await;
        let started = Instant::now();
        drop(turn);
        for p in puts {
            let e = p.await.unwrap().unwrap_err().to_string();
            assert!(e.contains("locked"), "{e}");
        }
        assert!(started.elapsed() < wait * 5, "{:?}", started.elapsed());
        held.rollback().await.unwrap();
    }

    /// Writers with a transaction of their own fail together too, not one
    /// after another.
    #[tokio::test]
    async fn queued_writers_give_up_together() {
        let wait = Duration::from_millis(300);
        let (_dir, pool, other) = pools(wait).await;
        let held = other.begin_with("BEGIN IMMEDIATE").await.unwrap();
        let w = Writer::new(pool.clone(), true, wait);
        let started = Instant::now();
        let writers: Vec<_> = (0..20)
            .map(|_| {
                let (w, pool) = (Arc::clone(&w), pool.clone());
                tokio::spawn(async move {
                    let _turn = w.turn().await?;
                    let tx = pool.begin_with("BEGIN IMMEDIATE").await.map_err(storage)?;
                    tx.commit().await.map_err(storage)
                })
            })
            .collect();
        for t in writers {
            let e = t.await.unwrap().unwrap_err().to_string();
            assert!(e.contains("locked"), "{e}");
        }
        assert!(started.elapsed() < wait * 5, "{:?}", started.elapsed());
        held.rollback().await.unwrap();
    }

    /// A write has its own time to wait: one that came later does not fail
    /// with the one before it.
    #[tokio::test]
    async fn a_later_write_outlives_an_earlier_one() {
        let wait = Duration::from_secs(1);
        let (_dir, pool, _other) = pools(wait).await;
        let w = Writer::new(pool.clone(), true, wait);
        let turn = w.turn().await.unwrap();
        let early = put_one(&w, row("early", 0));
        waiting(&w, 1).await;
        tokio::time::sleep(wait / 2).await;
        let late = put_one(&w, row("late", 0));
        early.await.unwrap().unwrap_err();
        drop(turn);
        late.await.unwrap().unwrap();
        assert_eq!(stored(&pool).await, ["late"]);
    }

    /// The writer keeps its place in the line for the turn when a write that
    /// waited too long fails. Here other writers always wait behind it, each
    /// for longer than the late write has left.
    #[tokio::test]
    async fn a_write_that_gives_up_keeps_the_place_of_the_next() {
        let wait = Duration::from_secs(2);
        let (_dir, pool, _other) = pools(wait).await;
        let w = Writer::new(pool.clone(), true, wait);
        let turn = w.turn().await.unwrap();
        let early = put_one(&w, row("early", 0));
        waiting(&w, 1).await;
        tokio::time::sleep(wait / 2).await;
        let late = put_one(&w, row("late", 0));
        // In line behind the writer, and together longer than `late` waits.
        let others: Vec<_> = (0..20)
            .map(|_| {
                let t = Arc::clone(&w.turn);
                tokio::spawn(async move {
                    let _turn = t.lock().await;
                    tokio::time::sleep(wait / 4).await;
                })
            })
            .collect();
        early.await.unwrap().unwrap_err();
        drop(turn);
        late.await.unwrap().unwrap();
        assert_eq!(stored(&pool).await, ["late"]);
        for o in others {
            o.abort();
        }
    }

    /// A caller that goes away after a first try of its write failed has
    /// nothing written by a later one.
    #[tokio::test]
    async fn a_write_abandoned_after_a_try_is_not_made() {
        let wait = Duration::from_millis(500);
        let (_dir, pool, other) = pools(wait).await;
        let w = Writer::new(pool.clone(), true, Duration::from_secs(30));
        let held = other.begin_with("BEGIN IMMEDIATE").await.unwrap();
        let gone = put_one(&w, row("gone", 0));
        let kept = put_one(&w, row("kept", 0));
        // SQLite gives up after `wait`, long before the writes do: each try
        // takes them out of the queue and puts them back.
        while w.batches.lock().unwrap().len() < 2 {
            tokio::time::sleep(Duration::from_millis(1)).await;
        }
        gone.abort();
        let _ = gone.await;
        held.rollback().await.unwrap();
        kept.await.unwrap().unwrap();
        assert_eq!(stored(&pool).await, ["kept"]);
    }

    /// A caller that goes away after its write left the queue, while the
    /// commit still waits for the lock, has nothing written later: GC's
    /// fence counts on it.
    #[tokio::test]
    async fn a_write_abandoned_before_the_lock_is_not_made() {
        let (_dir, pool, other) = pools(Duration::from_secs(30)).await;
        let w = Writer::new(pool.clone(), true, Duration::from_secs(30));
        let held = other.begin_with("BEGIN IMMEDIATE").await.unwrap();
        let turn = w.turn().await.unwrap();
        let gone = put_one(&w, row("gone", 0));
        let kept = put_one(&w, row("kept", 0));
        waiting(&w, 2).await;
        drop(turn);
        waiting(&w, 0).await;
        gone.abort();
        let _ = gone.await;
        held.rollback().await.unwrap();
        kept.await.unwrap().unwrap();
        assert_eq!(stored(&pool).await, ["kept"]);
    }

    /// When a refused write makes the others go one by one, those whose
    /// callers have left by their turn are not made either.
    #[tokio::test]
    async fn a_write_abandoned_while_others_go_alone_is_not_made() {
        let wait = Duration::from_secs(30);
        let (_dir, pool, _other) = pools(wait).await;
        // The trigger that refuses "bad" compares with this collation, which
        // stops the second try, the one alone, until the test goes on.
        let (at_second, mut second) = tokio::sync::mpsc::unbounded_channel();
        let (go_on, wait_here) = std::sync::mpsc::channel::<()>();
        let (tries, wait_here) = (AtomicUsize::new(0), Mutex::new(wait_here));
        let options = pool.connect_options().as_ref().clone();
        let options = options.collation("gate", move |a, b| {
            if a == b && tries.fetch_add(1, Ordering::SeqCst) == 1 {
                let _ = at_second.send(());
                let _ = wait_here.lock().unwrap().recv();
            }
            a.cmp(b)
        });
        let pool = SqlitePool::connect_with(options).await.unwrap();
        sqlx::query(
            "CREATE TRIGGER no_bad BEFORE INSERT ON derived \
             WHEN NEW.kind = 'bad' COLLATE gate \
             BEGIN SELECT RAISE(ABORT, 'refused'); END",
        )
        .execute(&pool)
        .await
        .unwrap();
        let w = Writer::new(pool.clone(), true, wait);
        let turn = w.turn().await.unwrap();
        let mut puts = Vec::new();
        for (i, kind) in ["bad", "gone", "kept"].into_iter().enumerate() {
            puts.push(put_one(&w, row(kind, 0)));
            waiting(&w, i + 1).await;
        }
        drop(turn);
        second.recv().await.unwrap();
        let (kept, gone) = (puts.pop().unwrap(), puts.pop().unwrap());
        gone.abort();
        let _ = gone.await;
        go_on.send(()).unwrap();
        let e = puts.pop().unwrap().await.unwrap().unwrap_err().to_string();
        assert!(e.contains("refused"), "{e}");
        kept.await.unwrap().unwrap();
        assert_eq!(*w.batches.lock().unwrap(), [3]);
        assert_eq!(stored(&pool).await, ["kept"]);
    }

    /// A lock another connection holds is told by the extended code too,
    /// here 517: the row a transaction read has changed since.
    #[tokio::test]
    async fn every_kind_of_busy_is_busy() {
        let code = |e: &sqlx::Error| match e {
            sqlx::Error::Database(d) => d.code().map(|c| c.into_owned()),
            _ => None,
        };
        let (_dir, pool, other) = pools(Duration::from_millis(50)).await;
        let insert = "INSERT INTO derived VALUES ('k', x'00', x'00')";
        let mut read = pool.begin().await.unwrap();
        sqlx::query("SELECT * FROM derived")
            .fetch_all(&mut *read)
            .await
            .unwrap();
        sqlx::query(insert).execute(&other).await.unwrap();
        let e = sqlx::query(insert).execute(&mut *read).await.unwrap_err();
        assert_eq!(code(&e).as_deref(), Some("517"));
        assert!(crate::sqlite::is_busy(&e), "{e}");
        read.rollback().await.unwrap();

        let held = other.begin_with("BEGIN IMMEDIATE").await.unwrap();
        let e = pool.begin_with("BEGIN IMMEDIATE").await.unwrap_err();
        assert_eq!(code(&e).as_deref(), Some("5"));
        assert!(crate::sqlite::is_busy(&e), "{e}");
        held.rollback().await.unwrap();

        let e = sqlx::query(insert).execute(&pool).await.unwrap_err();
        assert!(!crate::sqlite::is_busy(&e), "{e}");
    }

    /// Writers that wait for their turn hold no connection, so reads go on.
    #[tokio::test]
    async fn waiting_writers_leave_the_connections_to_readers() {
        let (_dir, s) = store().await;
        let s = Arc::new(s);
        let turn = s.writer.turn().await.unwrap();
        let writers: Vec<_> = (0..20u32)
            .map(|i| {
                let s = Arc::clone(&s);
                tokio::spawn(async move {
                    let r = row("k", i);
                    s.cas_derived("k", &r.key, None, r.value.clone()).await
                })
            })
            .collect();
        tokio::time::sleep(Duration::from_millis(200)).await;
        assert_eq!(s.pool.num_idle(), s.pool.size() as usize);
        let key = row("k", 0).key;
        let read = s.get_derived("k", &key);
        let read = tokio::time::timeout(Duration::from_secs(5), read).await;
        assert_eq!(read.unwrap().unwrap(), None);
        drop(turn);
        for t in writers {
            assert!(t.await.unwrap().unwrap());
        }
    }

    /// Two stores on one file take turns with each other, whatever path each
    /// was opened by; two files do not.
    #[tokio::test]
    async fn stores_on_one_file_share_the_turn() {
        let (dir, a) = store().await;
        let url = format!("sqlite://{}/./meta.db", dir.path().display());
        let b = SqliteMetaStore::connect(&url).await.unwrap();
        let (_other, c) = store().await;
        let _turn = a.writer.turn().await.unwrap();
        assert!(b.writer.turn.try_lock().is_err());
        assert!(c.writer.turn.try_lock().is_ok());
    }

    /// The check the other tests rest on: a write outside a turn is refused.
    #[tokio::test]
    async fn a_commit_without_a_turn_is_refused() {
        let (_dir, s) = store().await;
        let write = "INSERT INTO derived (kind, key, value) VALUES ('k', x'00', x'00')";
        sqlx::query(write).execute(&s.pool).await.unwrap_err();
        let _turn = s.writer.turn().await.unwrap();
        sqlx::query(write).execute(&s.pool).await.unwrap();
    }

    /// Callers that go away while they wait write nothing, and stop nobody.
    #[tokio::test]
    async fn an_abandoned_write_leaves_the_others() {
        let (_dir, s) = store().await;
        let turn = s.writer.turn().await.unwrap();
        let gone = put_one(&s.writer, row("gone", 1));
        let kept = put_one(&s.writer, row("kept", 1));
        waiting(&s.writer, 2).await;
        gone.abort();
        let _ = gone.await;
        drop(turn);
        kept.await.unwrap().unwrap();
        assert_eq!(s.count_derived("gone").await.unwrap(), 0);
        assert_eq!(s.count_derived("kept").await.unwrap(), 1);
    }

    /// Writes that share a commit SQLite rolls back are each tried alone, and
    /// each caller learns what became of its own.
    #[tokio::test]
    async fn a_shared_commit_that_fails_answers_each_write_by_itself() {
        let (_dir, s) = store().await;
        let turn = s.writer.turn().await.unwrap();
        sqlx::query(
            "CREATE TRIGGER refuse BEFORE INSERT ON derived WHEN NEW.kind = 'bad' \
             BEGIN SELECT RAISE(ROLLBACK, 'refused'); END",
        )
        .execute(&s.pool)
        .await
        .unwrap();
        drop(turn);
        for _ in 0..3 {
            let kinds = ["a", "bad", "b", "bad", "c"];
            let puts = kinds.iter().zip(0..).map(|(k, i)| vec![row(k, i)]);
            let done = put_together(&s, puts.collect()).await;
            for ((kind, i), done) in kinds.iter().zip(0..).zip(done) {
                assert_eq!(done.is_ok(), *kind != "bad", "{kind} {i}: {done:?}");
                let stored = s.get_derived(kind, &row(kind, i).key).await.unwrap();
                assert_eq!(stored.is_some(), *kind != "bad", "{kind} {i}");
            }
        }
    }
}
