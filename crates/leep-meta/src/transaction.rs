//! Postgres transactions of calls that may be dropped half way: a request
//! that ran out of time or whose client left, a hook with a time budget.
//!
//! sqlx rolls back a [`Transaction`] that is dropped, but only once it knows
//! the transaction began. A `begin` dropped between sending `BEGIN` and
//! reading the answer returned its connection to the pool inside a
//! transaction. Writes of later calls on that connection were then answered
//! and not stored, or committed and rolled back with calls they had nothing
//! to do with.
//!
//! So every Postgres transaction starts with [`begin`] or [`begin_with`]
//! (`clippy.toml` refuses sqlx's own), and every pool refuses to hand out a
//! connection that is inside one ([`outside_transaction`]). SQLite does not
//! need it: its worker rolls a `BEGIN` back when nobody waits for the answer.
//! It has helpers of its own, for another reason (`sqlite::begin_deferred`).

use std::future::Future;
use std::pin::Pin;
use std::task::{ready, Context, Poll};

use sqlx::pool::PoolConnection;
use sqlx::{PgConnection, PgPool, Postgres, SqlSafeStr, SqlStr, Transaction};

type Begun = sqlx::Result<Transaction<'static, Postgres>>;

/// Start a transaction. Dropping this at any point leaves no transaction
/// open.
pub(crate) async fn begin(pool: &PgPool) -> Begun {
    start(pool, None).await
}

/// [`begin`] with a `BEGIN` statement of its own.
pub(crate) async fn begin_with(pool: &PgPool, statement: &'static str) -> Begun {
    start(pool, Some(statement.into_sql_str())).await
}

#[allow(clippy::disallowed_methods)]
async fn start(pool: &PgPool, statement: Option<SqlStr>) -> Begun {
    // Dropped while it waits for a connection, it gives up its place.
    let conn = pool.acquire().await?;
    Finish(Some(Transaction::begin(conn, statement))).await
}

/// A `BEGIN` on its way. Dropped before the answer is read, it reads the
/// answer in the background, and the transaction it then has rolls back and
/// returns the connection. Closing the connection instead would be as safe,
/// but many clients leaving at once would have as many opened again.
struct Finish(Option<Pin<Box<dyn Future<Output = Begun> + Send>>>);

impl Future for Finish {
    type Output = Begun;

    fn poll(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Begun> {
        let begin = self.0.as_mut().expect("polled after it was ready");
        let begun = ready!(begin.as_mut().poll(cx));
        self.0 = None;
        Poll::Ready(begun)
    }
}

impl Drop for Finish {
    fn drop(&mut self) {
        // Without a runtime no pool works either.
        if let (Some(begin), Ok(rt)) = (self.0.take(), tokio::runtime::Handle::try_current()) {
            rt.spawn(async move { drop(begin.await) });
        }
    }
}

/// Whether an idle connection may be handed out, asked in place of sqlx's
/// ping (`test_before_acquire`): it costs the same one round trip, and fails
/// the same way on a broken connection.
///
/// Postgres says with the end of every answer whether the connection is
/// inside a transaction. sqlx shows that only here: its `begin` sends the
/// statement, reads every answer still owed on the connection up to that
/// statement's, and fails if the last one names no transaction. So this sees
/// one whose `BEGIN` nobody read the answer of. `CLOSE ALL` starts none and
/// has nothing to do, as the pools' connections keep no cursors. sqlx takes
/// an aborted transaction for none, but there `CLOSE ALL` is an error. A
/// `SELECT` could compare `now()` with `statement_timestamp()`, but it costs
/// a plan, a snapshot and a row at every use of a connection.
#[allow(clippy::disallowed_methods)]
pub(crate) async fn outside_transaction(conn: &mut PgConnection) -> sqlx::Result<bool> {
    let ask = "CLOSE ALL".into_sql_str();
    match Transaction::<Postgres>::begin(conn, Some(ask)).await {
        Err(sqlx::Error::BeginFailed) => Ok(true),
        Err(e) => Err(e),
        Ok(_) => {
            tracing::error!(
                "a pooled connection was inside a transaction; closing it, which rolls that back"
            );
            Ok(false)
        }
    }
}

/// A pooled connection that holds, or may hold, a session advisory lock.
/// Such a lock lasts as long as the connection, so one dropped before the
/// lock is known to be free is closed, not returned.
pub(crate) struct SessionLock(Option<PoolConnection<Postgres>>);

impl SessionLock {
    pub(crate) fn on(conn: PoolConnection<Postgres>) -> Self {
        SessionLock(Some(conn))
    }

    pub(crate) fn conn(&mut self) -> &mut PgConnection {
        self.0.as_mut().expect("taken only when it ends")
    }

    /// The lock is free, or was never taken: the pool gets its connection
    /// back.
    pub(crate) fn released(mut self) {
        self.0 = None;
    }
}

impl Drop for SessionLock {
    fn drop(&mut self) {
        if let Some(conn) = &mut self.0 {
            conn.close_on_drop();
        }
    }
}
