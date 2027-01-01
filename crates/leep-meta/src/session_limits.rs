//! Time limits for database sessions (ADR 0160), asked for on every
//! Postgres connection of a store.
//!
//! `statement_timeout` bounds a statement while Postgres runs it. These
//! bound the rest of a session's time: `idle_in_transaction_session_timeout`
//! the wait inside a transaction for the client's next statement, the
//! keepalive settings and `tcp_user_timeout` how long Postgres takes to
//! notice a client that is gone, and `client_connection_check_interval` the
//! same while it runs a statement.
//!
//! Each is asked for, not required: a Postgres too old for one, or a pooler
//! that refuses one, costs a warning and the connection is used without it.

use std::sync::atomic::{AtomicBool, Ordering};

use sqlx::{AssertSqlSafe, PgConnection};

/// Longest a transaction may wait for its client's next statement. Leep's
/// transactions send their statements back to back; the longest wait
/// measured between two of them, under load, on a slow link and with the
/// servers short of CPU, was a few milliseconds. Transactions that wait by
/// design (migrations, backup and restore) turn it off for themselves.
pub(crate) const IDLE_IN_TRANSACTION: &str = "30s";

/// The settings, in the order they are asked for.
pub(crate) const SETTINGS: &[(&str, &str)] = &[
    ("idle_in_transaction_session_timeout", IDLE_IN_TRANSACTION),
    // Keepalives from Postgres's end after 10 s of silence, every 5 s, 3
    // unanswered: a client that is gone is noticed in about 25 s.
    ("tcp_keepalives_idle", "10"),
    ("tcp_keepalives_interval", "5"),
    ("tcp_keepalives_count", "3"),
    // Data sent to the client and not acknowledged for this long ends the
    // connection (Postgres 12 and later; Linux).
    ("tcp_user_timeout", "30s"),
    // A statement running for a client that is gone stops within this long
    // (Postgres 14 and later).
    ("client_connection_check_interval", "5s"),
];

/// Turns the idle limit off for the transaction it runs in, for the
/// transactions that wait by design.
pub(crate) const NO_IDLE_LIMIT: &str = "SET LOCAL idle_in_transaction_session_timeout = 0";

static WARNED: AtomicBool = AtomicBool::new(false);

/// Ask for `settings` on `conn`: all in one round trip, and one at a time
/// if that is refused, so that each the database takes is set. The settings
/// it refuses are logged, as a warning the first time.
pub(crate) async fn apply(conn: &mut PgConnection, settings: &[(&str, &str)]) {
    if settings.is_empty() {
        return;
    }
    let one = |(name, value): &(&str, &str)| format!("SET {name} = '{value}'");
    let all: Vec<String> = settings.iter().map(one).collect();
    // The statements of one simple query run in one implicit transaction:
    // if one is refused, none is set.
    if sqlx::raw_sql(AssertSqlSafe(all.join("; ")))
        .execute(&mut *conn)
        .await
        .is_ok()
    {
        return;
    }
    for setting in settings {
        if let Err(e) = sqlx::raw_sql(AssertSqlSafe(one(setting)))
            .execute(&mut *conn)
            .await
        {
            refused(setting.0, &e);
        }
    }
}

fn refused(name: &str, e: &sqlx::Error) {
    if WARNED.swap(true, Ordering::Relaxed) {
        tracing::debug!("the database refused {name}: {e}; going on without it");
    } else {
        tracing::warn!(
            "the database refused {name}: {e}; going on without it. A connection \
             left by its client is then noticed later \
             (docs/OPERATIONS.md, \"Database session limits\")"
        );
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use sqlx::postgres::PgPoolOptions;

    fn pg_url() -> Option<String> {
        crate::pg_test::admin_url()
    }

    async fn show(conn: &mut PgConnection, name: &str) -> String {
        sqlx::query_scalar(AssertSqlSafe(format!("SHOW {name}")))
            .fetch_one(conn)
            .await
            .unwrap()
    }

    #[tokio::test]
    async fn every_setting_is_taken_by_postgres() {
        let Some(url) = pg_url() else { return };
        let pool = PgPoolOptions::new()
            .max_connections(1)
            .connect(&url)
            .await
            .unwrap();
        let mut conn = pool.acquire().await.unwrap();
        apply(&mut conn, SETTINGS).await;
        assert_eq!(
            show(&mut conn, "idle_in_transaction_session_timeout").await,
            "30s"
        );
        assert_eq!(
            show(&mut conn, "client_connection_check_interval").await,
            "5s"
        );
    }

    #[tokio::test]
    async fn a_refused_setting_leaves_the_others_set() {
        let Some(url) = pg_url() else { return };
        let pool = PgPoolOptions::new()
            .max_connections(1)
            .connect(&url)
            .await
            .unwrap();
        let mut conn = pool.acquire().await.unwrap();
        let settings = [
            ("idle_in_transaction_session_timeout", "7s"),
            ("no_such_setting", "1"),
            ("client_connection_check_interval", "3s"),
        ];
        apply(&mut conn, &settings).await;
        assert_eq!(
            show(&mut conn, "idle_in_transaction_session_timeout").await,
            "7s"
        );
        assert_eq!(
            show(&mut conn, "client_connection_check_interval").await,
            "3s"
        );
        // The connection is still usable, outside any transaction.
        assert!(crate::transaction::outside_transaction(&mut conn)
            .await
            .unwrap());
    }
}
