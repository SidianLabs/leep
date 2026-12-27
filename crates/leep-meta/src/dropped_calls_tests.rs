//! Store calls dropped half way: a request that ran out of time or whose
//! client left, and the hooks with a time budget. What such a call leaves on
//! its connection must not reach the next call that gets the connection.

use std::collections::BTreeSet;
use std::future::Future;
use std::pin::{pin, Pin};
use std::task::Poll;
use std::time::Duration;

use bytes::Bytes;
use leep_core::agent::{Grants, Identity, NewIdentity};
use leep_core::coord::*;
use leep_core::review_request::NewReviewRequest;
use leep_core::store::{DerivedSwap, LeaseClaim, LeaseKey, LeaseTiming};
use leep_core::{Changeset, DerivedRow, Hash, MetaStore, RefStep, RefUpdateContext};
use sqlx::postgres::PgConnectOptions;
use sqlx::Executor as _;
use tokio::io::{AsyncReadExt as _, AsyncWriteExt as _};
use tokio::net::{TcpListener, TcpStream};

use crate::compact::Rows as _;
use crate::pg_test::TestSchema;
use crate::tests::cs;
use crate::transaction::outside_transaction;
use crate::{PostgresMetaStore, SqliteMetaStore};

/// Polls `call` until it has waited `waits` times, then drops it there:
/// after a statement is sent, before its answer is read. `false` when it
/// ended first.
async fn dropped_after<T>(waits: usize, call: impl Future<Output = T>) -> bool {
    let mut call = pin!(call);
    let mut left = waits;
    std::future::poll_fn(|cx| {
        if call.as_mut().poll(cx).is_ready() {
            return Poll::Ready(false);
        }
        left -= 1;
        if left == 0 {
            Poll::Ready(true)
        } else {
            Poll::Pending
        }
    })
    .await
}

/// Waits until the pool's connections are back in it, which they go in the
/// background. A call that wants one before then is polled again and again,
/// which would use up its waits.
async fn rested<DB: sqlx::Database>(pool: &sqlx::Pool<DB>) {
    while pool.num_idle() < pool.size() as usize {
        tokio::time::sleep(Duration::from_millis(1)).await;
    }
}

type Call<'a> = Pin<Box<dyn Future<Output = ()> + Send + 'a>>;
/// A store call by name; the number makes its rows its own.
type Named = (&'static str, for<'a> fn(&'a dyn MetaStore, u64) -> Call<'a>);

fn numbered(n: u64) -> Changeset {
    cs(1_000_000 + n as i64)
}

fn note(n: u64) -> NewNote {
    NewNote {
        kind: NoteKind::Finding,
        anchor_type: AnchorType::Path,
        anchor: format!("dir/{n}.rs"),
        at_changeset: None,
        at_blob: None,
        lines: None,
        title: format!("note {n}"),
        body: String::new(),
        principal: "ada".into(),
        agent_model: None,
        session_id: None,
        trust: NoteTrust::Agent,
        supersedes: None,
        created: n as i64,
        expires: None,
        max_open: usize::MAX >> 1,
        max_per_hour: usize::MAX >> 1,
        max_per_day: usize::MAX >> 1,
    }
}

fn event(n: u64) -> NewEvent {
    NewEvent {
        kind: "note.added".into(),
        session_id: None,
        principal: "ada".into(),
        subject: format!("note:{n}"),
        paths: Vec::new(),
        payload: "{}".into(),
        created: 1,
    }
}

const TIMING: LeaseTiming = LeaseTiming {
    ttl: Duration::from_secs(600),
    stale_after: Duration::from_secs(600),
};

/// Every kind of write a server makes, and the reads in a transaction. An
/// error is an answer too: only a dropped call has none.
const CALLS: &[Named] = &[
    ("changeset create", |s, n| {
        Box::pin(async move { drop(s.put_changeset(&numbered(n)).await) })
    }),
    ("changeset create with derived rows", |s, n| {
        Box::pin(async move {
            let c = numbered(n);
            let rows = [DerivedRow {
                kind: "k".into(),
                key: c.id().0,
                value: Bytes::from_static(b"v"),
            }];
            drop(s.put_changeset_with_derived(&c, &rows).await)
        })
    }),
    ("derived swap", |s, n| {
        Box::pin(async move {
            let swap = |i: u8| DerivedSwap {
                key: Hash::of_blob(&[&n.to_le_bytes()[..], &[i]].concat()),
                expected: None,
                new: Bytes::from_static(b"v"),
            };
            drop(s.cas_derived_many("k", &[swap(0), swap(1)]).await)
        })
    }),
    ("land", |s, n| {
        Box::pin(async move {
            let ctx = RefUpdateContext::new("land");
            let new = Some(numbered(n).id());
            drop(s.cas_ref_logged(&format!("r{n}"), None, new, &ctx).await)
        })
    }),
    ("land that lost its race", |s, n| {
        Box::pin(async move {
            let ctx = RefUpdateContext::new("land");
            let (was, new) = (Some(cs(1).id()), Some(cs(2).id()));
            drop(s.cas_ref_logged(&format!("none{n}"), was, new, &ctx).await)
        })
    }),
    ("batch land", |s, n| {
        Box::pin(async move {
            let step = |i: i64| RefStep {
                new: Some(cs(i).id()),
                ctx: RefUpdateContext::new("land"),
            };
            let steps = [step(1), step(2)];
            drop(s.cas_ref_logged_chain(&format!("b{n}"), None, &steps).await)
        })
    }),
    ("lease", |s, n| {
        Box::pin(async move {
            let key = LeaseKey::new("land", format!("l{n}"));
            let claim = LeaseClaim {
                key: &key,
                holder: "h",
                address: "a",
                protocol: 1,
                meta: "",
            };
            drop(s.acquire_lease(&claim, TIMING).await)
        })
    }),
    ("review request", |s, n| {
        Box::pin(async move {
            let req = NewReviewRequest {
                changeset: numbered(n).id(),
                target_ref: "main".into(),
                requester: "ada".into(),
                reviewers: vec!["bob".into()],
                message: format!("request {n}"),
                created: 1,
            };
            drop(s.put_review_request(&req).await)
        })
    }),
    ("session", |s, n| {
        Box::pin(async move {
            let c = s.coord_store().unwrap();
            let u = SessionUpdate::new("ada", &format!("s{n}"), SessionOrigin::Declared, 1);
            drop(c.upsert_session(&u).await)
        })
    }),
    ("note", |s, n| {
        Box::pin(async move { drop(s.coord_store().unwrap().add_note(&note(n)).await) })
    }),
    ("events", |s, n| {
        Box::pin(async move { drop(s.coord_store().unwrap().append_events(&[event(n)]).await) })
    }),
    ("events bounds", |s, _| {
        Box::pin(async move { drop(s.coord_store().unwrap().events_bounds().await) })
    }),
    ("identity", |s, n| {
        Box::pin(async move {
            let new = NewIdentity {
                identity: Identity {
                    name: format!("ada/{n}"),
                    parent: "ada".into(),
                    root: "ada".into(),
                    grants: Grants::default(),
                    author: None,
                    github: None,
                    created: 1,
                    expires: i64::MAX,
                    revoked: None,
                    revoked_by: None,
                },
                digest: *Hash::of_blob(&n.to_le_bytes()).as_bytes(),
            };
            drop(s.identity_store().unwrap().create_identity(&new).await)
        })
    }),
    ("sweep", |s, n| {
        Box::pin(async move { drop(s.delete_changesets(&[numbered(n).id()], &["k"]).await) })
    }),
];

/// Drops every call at every point it waits at, and after each looks at
/// `open`, the transactions left open, and through `other`, another server's
/// store, for a changeset whose create was then answered. Returns the drops
/// after which something was wrong.
async fn lost_after_drops(
    s: &dyn MetaStore,
    other: &dyn MetaStore,
    rested: impl AsyncFn(),
    open: impl AsyncFn() -> i64,
) -> Vec<String> {
    let mut lost = Vec::new();
    let mut n = 0;
    for (name, call) in CALLS {
        let mut waits = 1;
        for round in 1.. {
            assert!(round < 200, "{name} did not end; so far {lost:#?}");
            n += 2;
            // Opens a connection of the lease pool, if a drop closed it.
            s.lease(&LeaseKey::new("land", "main"), TIMING)
                .await
                .unwrap();
            rested().await;
            let dropped = dropped_after(waits, call(s, n)).await;
            // First, so the call itself ended its transaction, not the check
            // of the connection's next use.
            let open = open().await;
            let missing = match s.put_changeset(&numbered(n + 1)).await {
                Ok(id) => other.get_changeset(&id).await.unwrap().is_none(),
                Err(e) => panic!("after {name}, dropped at its wait {waits}: {e}"),
            };
            if missing || open > 0 {
                lost.push(format!(
                    "{name}, dropped at its wait {waits}: missing {missing}, open {open}"
                ));
            }
            // Ended: past its last wait, or, if it was held up itself, with
            // its first answer already there, which is tried again.
            if dropped {
                waits += 1;
            } else if waits > 1 {
                break;
            }
        }
    }
    lost
}

/// `url` by way of a relay that hands each answer of the server on 2 ms
/// late, so that a call waits for it. On a busy machine Postgres often
/// answered before the call first looked, and there was no wait to drop it
/// at. A Unix socket is used as it is.
async fn answering_late(url: &str) -> String {
    let to: PgConnectOptions = url.parse().unwrap();
    if to.get_socket().is_some() {
        return url.to_string();
    }
    let relay = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let port = relay.local_addr().unwrap().port();
    let to = (to.get_host().to_string(), to.get_port());
    tokio::spawn(async move {
        while let Ok((client, _)) = relay.accept().await {
            let server = TcpStream::connect(&to).await.unwrap();
            client.set_nodelay(true).unwrap();
            server.set_nodelay(true).unwrap();
            let (mut asked, mut answers) = client.into_split();
            let (mut answered, mut asks) = server.into_split();
            tokio::spawn(async move { tokio::io::copy(&mut asked, &mut asks).await });
            tokio::spawn(async move {
                let mut buf = vec![0; 1 << 16];
                while let Ok(n @ 1..) = answered.read(&mut buf).await {
                    tokio::time::sleep(Duration::from_millis(2)).await;
                    if answers.write_all(&buf[..n]).await.is_err() {
                        break;
                    }
                }
            });
        }
    });
    let and = if url.contains('?') { '&' } else { '?' };
    format!("{url}{and}host=127.0.0.1&port={port}")
}

/// A pool of one connection, so every call gets what the one before left,
/// and another server's store.
async fn one_connection(name: &str) -> Option<(PostgresMetaStore, PostgresMetaStore, TestSchema)> {
    let schema = TestSchema::create(&format!("leep_test_{name}"))?;
    let late = answering_late(&schema.url).await;
    let open =
        |url, size| PostgresMetaStore::connect_with_schema_and_pools(url, &schema.name, size, 0, 0);
    let (s, other) = (
        open(&late, 1).await.unwrap(),
        open(&schema.url, 8).await.unwrap(),
    );
    Some((s, other, schema))
}

/// The connections of the schema's stores left inside a transaction.
async fn in_transaction(other: &PostgresMetaStore, schema: &TestSchema) -> i64 {
    let mut n = 0;
    // A dropped call's connection is rolled back in the background.
    for _ in 0..100 {
        n = sqlx::query_scalar(
            "SELECT count(*) FROM pg_stat_activity WHERE application_name = $1 \
             AND pid <> pg_backend_pid() AND state LIKE 'idle in transaction%'",
        )
        .bind(&schema.name)
        .fetch_one(&other.pool)
        .await
        .unwrap();
        if n == 0 {
            break;
        }
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    n
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn postgres_a_dropped_call_loses_no_later_write() {
    let Some((s, other, schema)) = one_connection("dropped").await else {
        return;
    };
    let open = async || in_transaction(&other, &schema).await;
    let rested = async || {
        rested(&s.pool).await;
        rested(&s.lease_pool).await;
    };
    assert_eq!(lost_after_drops(&s, &other, rested, open).await, [""; 0]);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn sqlite_a_dropped_call_loses_no_later_write() {
    let dir = tempfile::tempdir().unwrap();
    let file = dir.path().join(crate::sqlite_writer::COMMITS_DROPPED);
    let url = format!("sqlite://{}?mode=rwc", file.display());
    let s = SqliteMetaStore::connect(&url).await.unwrap();
    let other = SqliteMetaStore::connect(&url).await.unwrap();
    let rested = async || rested(&s.pool).await;
    assert_eq!(
        lost_after_drops(&s, &other, rested, async || 0).await,
        [""; 0]
    );
}

/// Whatever left a pooled connection inside a transaction, the next call
/// does not get it: its write is stored when it is answered, whether a later
/// call on the connection commits, rolls back or fails, and other servers
/// can write the same row.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn postgres_a_connection_inside_a_transaction_is_not_handed_out() {
    let Some((s, other, schema)) = one_connection("handout").await else {
        return;
    };
    let ctx = RefUpdateContext::new("land");
    let mut wrong = BTreeSet::new();
    for (i, later) in ["nothing", "a commit", "a rollback", "a failed statement"]
        .into_iter()
        .enumerate()
    {
        let n = 10 * i as u64;
        let left = numbered(n);
        s.pool
            .execute(sqlx::raw_sql(sqlx::AssertSqlSafe(format!(
                "BEGIN; INSERT INTO derived VALUES ('left', '\\x{}', '')",
                left.id()
            ))))
            .await
            .unwrap();
        let id = s.put_changeset(&numbered(n + 1)).await.unwrap();
        let key = Hash::of_blob(b"row");
        s.put_derived("k", &key, Bytes::from(vec![i as u8]))
            .await
            .unwrap();
        if other.get_changeset(&id).await.unwrap().is_none() {
            wrong.insert(format!("{later}: an answered write is not stored"));
        }
        let write = other.put_derived("k", &key, Bytes::from_static(b"other"));
        if tokio::time::timeout(Duration::from_secs(5), write)
            .await
            .is_err()
        {
            wrong.insert(format!("{later}: another server waits for its row"));
        }
        match later {
            "a commit" => {
                let new = Some(cs(1).id());
                assert!(s.cas_ref_logged("r", None, new, &ctx).await.unwrap());
            }
            "a rollback" => {
                let (was, new) = (Some(cs(5).id()), Some(cs(6).id()));
                assert!(!s.cas_ref_logged("none", was, new, &ctx).await.unwrap());
            }
            "a failed statement" => {
                assert!(s.pool.execute("SELECT 1/0").await.is_err());
                if s.get_ref("r").await.is_err() {
                    wrong.insert(format!("{later}: later calls fail"));
                }
            }
            _ => {}
        }
        if other
            .get_derived("left", &left.id().0)
            .await
            .unwrap()
            .is_some()
        {
            wrong.insert(format!(
                "{later}: it stored a write that was never committed"
            ));
        }
        s.pool.execute("ROLLBACK").await.unwrap();
        if other.get_changeset(&id).await.unwrap().is_none() {
            wrong.insert(format!("{later}: an answered write is lost for good"));
        }
    }
    assert_eq!(wrong, BTreeSet::new());

    // One whose transaction a failed statement has aborted refuses the check
    // itself, and goes the same way.
    let aborted = s.pool.execute(sqlx::raw_sql("BEGIN; SELECT 1/0")).await;
    assert!(aborted.is_err());
    let id = s.put_changeset(&numbered(100)).await.unwrap();
    assert!(other.get_changeset(&id).await.unwrap().is_some());
    assert_eq!(in_transaction(&other, &schema).await, 0);
}

/// The check asks the server, so it sees a transaction whose `BEGIN` was
/// answered after the call that sent it was gone: at once, and also when
/// other statements ran in between.
#[tokio::test]
async fn postgres_the_check_sees_a_begin_nobody_read_the_answer_of() {
    let Some((s, _, _schema)) = one_connection("unread").await else {
        return;
    };
    for used in [false, true] {
        let mut conn = s.pool.acquire().await.unwrap().detach();
        // Again if the answer was there at once: that one rolls back.
        loop {
            assert!(outside_transaction(&mut conn).await.unwrap());
            #[allow(clippy::disallowed_methods)]
            let begin = async { drop(sqlx::Connection::begin(&mut conn).await.unwrap()) };
            if dropped_after(1, begin).await {
                break;
            }
        }
        if used {
            conn.execute("SELECT 1").await.unwrap();
        }
        assert!(!outside_transaction(&mut conn).await.unwrap(), "{used}");
    }
}

/// A connection that died while it was idle, as all do when the database
/// restarts or fails over, is found by the check and replaced.
#[tokio::test]
async fn postgres_a_dead_idle_connection_is_replaced() {
    let Some((s, other, _schema)) = one_connection("dead").await else {
        return;
    };
    for n in 0..3 {
        let pid: i32 = sqlx::query_scalar("SELECT pg_backend_pid()")
            .fetch_one(&s.pool)
            .await
            .unwrap();
        // Waits up to 5 s for it to end.
        let ended: bool = sqlx::query_scalar("SELECT pg_terminate_backend($1, 5000)")
            .bind(pid)
            .fetch_one(&other.pool)
            .await
            .unwrap();
        assert!(ended);
        let id = s.put_changeset(&numbered(n)).await.unwrap();
        assert!(other.get_changeset(&id).await.unwrap().is_some());
    }
}

/// The automatic compaction's lock belongs to a connection, not to a
/// transaction: taking it or giving it back, dropped half way, leaves it
/// free for other servers.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn postgres_a_dropped_lock_call_leaves_the_lock_free() {
    let Some((s, other, _schema)) = one_connection("droplock").await else {
        return;
    };
    for unlock in [false, true] {
        let mut waits = 1;
        for round in 1.. {
            assert!(round < 200, "unlock {unlock} did not end");
            // On a new connection each time: one that has prepared the
            // statement before has a wait less, the one before it runs.
            rested(&s.lease_pool).await;
            while s.lease_pool.size() > 0 {
                let old = s.lease_pool.acquire().await.unwrap();
                old.close().await.unwrap();
            }
            // Logged in before the count starts: with a password, sqlx gives
            // way hundreds of times while it hashes it.
            drop(s.lease_pool.acquire().await.unwrap());
            rested(&s.lease_pool).await;
            let dropped = if unlock {
                assert!(s.try_lock().await.unwrap());
                dropped_after(waits, s.unlock()).await
            } else {
                dropped_after(waits, s.try_lock()).await
            };
            if !dropped && !unlock {
                s.unlock().await.unwrap();
            }
            let mut free = false;
            for _ in 0..100 {
                free = other.try_lock().await.unwrap();
                if free {
                    break;
                }
                tokio::time::sleep(Duration::from_millis(20)).await;
            }
            assert!(free, "unlock {unlock}, dropped at its wait {waits}");
            other.unlock().await.unwrap();
            if dropped {
                waits += 1;
            } else if waits > 1 {
                break;
            }
        }
    }
}
