//! The coordination contract (ADR 0095) on both SQL backends.

use leep_core::coord::{CoordStore, SessionOrigin, SessionUpdate};
use leep_core::memory::check_coord_contract;
use leep_core::MetaStore;

use super::*;

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn sqlite_memory_passes_the_coord_contract() {
    let s = SqliteMetaStore::connect("sqlite::memory:").await.unwrap();
    check_coord_contract(&*s.coord_store().unwrap()).await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn sqlite_file_passes_the_coord_contract() {
    let dir = std::env::temp_dir().join(format!("leep-coord-{}", std::process::id()));
    std::fs::remove_dir_all(&dir).ok();
    std::fs::create_dir_all(&dir).unwrap();
    let url = format!("sqlite://{}?mode=rwc", dir.join("meta.db").display());
    let s = SqliteMetaStore::connect(&url).await.unwrap();
    check_coord_contract(&*s.coord_store().unwrap()).await;
    drop(s);
    std::fs::remove_dir_all(&dir).ok();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn postgres_passes_the_coord_contract() {
    let Some((s, _schema)) = crate::tests::pg_store("coord").await else {
        return;
    };
    check_coord_contract(&*s.coord_store().unwrap()).await;
}

/// A store opened with a schema from before migration 0009 keeps no
/// sessions; everything else works as before.
#[tokio::test]
async fn an_older_schema_has_no_coord_store() {
    let migs = &SQLITE_MIGRATIONS[..8];
    let s = SqliteMetaStore::connect_with_migrations("sqlite::memory:", SchemaMode::Migrate, migs)
        .await
        .unwrap();
    assert!(s.coord_store().is_none());
    let s = SqliteMetaStore::connect("sqlite::memory:").await.unwrap();
    let c = s.coord_store().unwrap();
    let u = SessionUpdate::new("ada", "k", SessionOrigin::Declared, 1);
    assert!(c.upsert_session(&u).await.unwrap().1);
}

/// A store opened with the schema of migration 0009 keeps sessions but no
/// notes (ADR 0098): note calls answer 404, and the sweep does nothing.
#[tokio::test]
async fn a_schema_before_notes_keeps_no_notes() {
    use leep_core::coord::{NoteFilter, NoteSweep};
    let migs = &SQLITE_MIGRATIONS[..9];
    let s = SqliteMetaStore::connect_with_migrations("sqlite::memory:", SchemaMode::Migrate, migs)
        .await
        .unwrap();
    let c = s.coord_store().unwrap();
    let u = SessionUpdate::new("ada", "k", SessionOrigin::Declared, 1);
    assert!(c.upsert_session(&u).await.unwrap().1);
    let f = NoteFilter {
        limit: 10,
        ..Default::default()
    };
    assert!(matches!(
        c.list_notes(&f).await,
        Err(leep_core::Error::NotFound(_))
    ));
    assert!(matches!(
        c.get_note(1).await,
        Err(leep_core::Error::NotFound(_))
    ));
    assert_eq!(c.sweep_notes(1, 10).await.unwrap(), NoteSweep::default());
}

/// A store opened with the schema of migration 0012 keeps path and
/// changeset notes but refuses the anchors of migration 0013 (ADR 0115),
/// which an older server sharing the database could not read; the full
/// schema takes them.
#[tokio::test]
async fn a_schema_before_note_anchors_refuses_them() {
    use leep_core::coord::{AnchorType, NewNote, NoteKind, NoteTrust};
    let n = |t: AnchorType, anchor: &str| NewNote {
        kind: NoteKind::Finding,
        anchor_type: t,
        anchor: anchor.into(),
        at_changeset: None,
        at_blob: None,
        lines: None,
        title: "t".into(),
        body: String::new(),
        principal: "ada".into(),
        agent_model: None,
        session_id: None,
        trust: NoteTrust::Agent,
        supersedes: None,
        created: 1,
        expires: None,
        max_open: 10,
        max_per_hour: 10,
        max_per_day: 10,
    };
    let migs = &SQLITE_MIGRATIONS[..12];
    let old =
        SqliteMetaStore::connect_with_migrations("sqlite::memory:", SchemaMode::Migrate, migs)
            .await
            .unwrap();
    let c = old.coord_store().unwrap();
    c.add_note(&n(AnchorType::Path, "a.rs")).await.unwrap();
    for (t, a) in [
        (AnchorType::Planned, "b.rs"),
        (AnchorType::Ref, "main"),
        (AnchorType::Review, "3"),
    ] {
        let e = c.add_note(&n(t, a)).await.unwrap_err();
        assert!(
            matches!(&e, Error::Storage(m) if m.contains("migration 0013")),
            "{e}"
        );
    }
    let new = SqliteMetaStore::connect("sqlite::memory:").await.unwrap();
    let c = new.coord_store().unwrap();
    for (t, a) in [
        (AnchorType::Planned, "b.rs"),
        (AnchorType::Ref, "main"),
        (AnchorType::Review, "3"),
    ] {
        assert_eq!(c.add_note(&n(t, a)).await.unwrap().anchor_type, t);
    }
}

/// A store opened with the schema of migration 0010 keeps notes but no
/// events (ADR 0099): event reads and appends answer 404, the sweep does
/// nothing.
#[tokio::test]
async fn a_schema_before_events_keeps_no_events() {
    let migs = &SQLITE_MIGRATIONS[..10];
    let s = SqliteMetaStore::connect_with_migrations("sqlite::memory:", SchemaMode::Migrate, migs)
        .await
        .unwrap();
    let c = s.coord_store().unwrap();
    assert!(matches!(
        c.events_after(0, 10).await,
        Err(leep_core::Error::NotFound(_))
    ));
    assert!(matches!(
        c.events_bounds().await,
        Err(leep_core::Error::NotFound(_))
    ));
    assert!(matches!(
        c.append_events(&[]).await,
        Err(leep_core::Error::NotFound(_))
    ));
    assert_eq!(c.sweep_events(i64::MAX, 10).await.unwrap(), 0);
}

/// A stuck appender holding the events lock costs the others a refusal
/// within the lock timeout (ADR 0099), never a data-pool connection held
/// until the statement timeout: bounds reads and appends are refused with
/// `events-lock` (safe to retry: nothing was read or written; the server
/// counts a refused append as dropped), and both work once it lets go.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_stuck_event_appender_does_not_hold_others_for_long() {
    use leep_core::coord::NewEvent;
    let Some((s, _schema)) = crate::tests::pg_store("coordeventlock").await else {
        return;
    };
    let c = s.coord_store().unwrap();
    let mut held = s.pool.acquire().await.unwrap();
    sqlx::query("SELECT pg_advisory_lock($1, 1)")
        .bind(crate::coord::EVENTS_LOCK)
        .execute(&mut *held)
        .await
        .unwrap();
    let e = NewEvent {
        kind: "note.added".into(),
        session_id: None,
        principal: "ada".into(),
        subject: "note:1".into(),
        paths: Vec::new(),
        payload: "{}".into(),
        created: T0,
    };
    let bound = std::time::Duration::from_secs(10);
    let r = tokio::time::timeout(bound, c.events_bounds())
        .await
        .expect("a bounds read fails within its lock timeout, not hung");
    assert_events_lock_refused(r);
    let r = tokio::time::timeout(bound, c.append_events(std::slice::from_ref(&e)))
        .await
        .expect("an append fails within its lock timeout, not hung");
    assert_events_lock_refused(r);
    assert!(c.events_after(0, 10).await.unwrap().is_empty());
    sqlx::query("SELECT pg_advisory_unlock($1, 1)")
        .bind(crate::coord::EVENTS_LOCK)
        .execute(&mut *held)
        .await
        .unwrap();
    let top = c.append_events(&[e]).await.unwrap();
    assert_eq!(c.events_bounds().await.unwrap().newest, top);
}

/// A statement behind the events lock that waits out the lock timeout on
/// the events table (held here by a lock on the table itself) is refused
/// the same way: nothing was written or read.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_held_events_table_refuses_the_append_and_the_bounds_read() {
    use leep_core::coord::NewEvent;
    let Some((s, _schema)) = crate::tests::pg_store("coordeventtable").await else {
        return;
    };
    let c = s.coord_store().unwrap();
    let e = NewEvent {
        kind: "note.added".into(),
        session_id: None,
        principal: "ada".into(),
        subject: "note:1".into(),
        paths: Vec::new(),
        payload: "{}".into(),
        created: T0,
    };
    let mut held = s.pool.begin().await.unwrap();
    sqlx::query("LOCK TABLE events IN ACCESS EXCLUSIVE MODE")
        .execute(&mut *held)
        .await
        .unwrap();
    let bound = std::time::Duration::from_secs(10);
    let r = tokio::time::timeout(bound, c.append_events(std::slice::from_ref(&e)))
        .await
        .expect("an append fails within its lock timeout, not hung");
    assert_events_lock_refused(r);
    let r = tokio::time::timeout(bound, c.events_bounds())
        .await
        .expect("a bounds read fails within its lock timeout, not hung");
    assert_events_lock_refused(r);
    held.rollback().await.unwrap();
    let top = c.append_events(&[e]).await.unwrap();
    assert_eq!(c.events_bounds().await.unwrap().newest, top);
}

fn assert_events_lock_refused<T: std::fmt::Debug>(r: leep_core::Result<T>) {
    match r {
        Err(leep_core::Error::Refused {
            refused,
            retry_after_ms,
            ..
        }) => {
            assert_eq!(refused, leep_core::api::REFUSED_EVENTS_LOCK);
            assert!(retry_after_ms > 0);
        }
        r => panic!("expected an events-lock refusal, got {r:?}"),
    }
}

/// Paths compare bytewise on Postgres too: a directory's range scan holds
/// what is below it and nothing beside it, whatever the database's
/// collation would say about `/`, `-` and `.`.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn postgres_path_ranges_are_bytewise() {
    let Some((s, _schema)) = crate::tests::pg_store("coordcoll").await else {
        return;
    };
    path_ranges(&*s.coord_store().unwrap()).await;
    let s = SqliteMetaStore::connect("sqlite::memory:").await.unwrap();
    path_ranges(&*s.coord_store().unwrap()).await;
}

async fn path_ranges(c: &dyn CoordStore) {
    use leep_core::coord::SessionFilter;
    let paths = ["a-b/x", "a.b/x", "a/b", "a/b-c", "a0", "A/b", "a b/x"];
    for (n, p) in paths.iter().enumerate() {
        let mut u = SessionUpdate::new("ada", &format!("k{n}"), SessionOrigin::Inferred, 1);
        u.touch = vec![p.to_string()];
        c.upsert_session(&u).await.unwrap();
    }
    let under = |p: &str| SessionFilter {
        path: Some(p.into()),
        limit: 100,
        ..Default::default()
    };
    let found = |v: Vec<leep_core::coord::Session>| {
        let mut t: Vec<String> = v.into_iter().flat_map(|s| s.touched).collect();
        t.sort();
        t
    };
    assert_eq!(
        found(c.list_sessions(&under("a")).await.unwrap()),
        ["a/b", "a/b-c"]
    );
    assert_eq!(
        found(c.list_sessions(&under("a/b")).await.unwrap()),
        ["a/b"]
    );
    assert_eq!(
        found(c.list_sessions(&under("a-b")).await.unwrap()),
        ["a-b/x"]
    );
    assert_eq!(
        found(c.list_sessions(&under("a/b/c/d")).await.unwrap()),
        ["a/b"]
    );
}

/// Beats lost (Postgres empties the UNLOGGED table after a crash) never
/// expire live sessions: the sweep first gives each active session
/// without a beat one at `now`.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn lost_beats_do_not_expire_live_sessions() {
    let s = SqliteMetaStore::connect("sqlite::memory:").await.unwrap();
    let c = s.coord_store().unwrap();
    let id = lose_beats_setup(&*c).await;
    sqlx::query("DELETE FROM session_beats")
        .execute(&s.pool)
        .await
        .unwrap();
    lose_beats_check(&*c, id).await;
    if let Some((s, _schema)) = crate::tests::pg_store("coordbeats").await {
        let c = s.coord_store().unwrap();
        let id = lose_beats_setup(&*c).await;
        sqlx::query("DELETE FROM session_beats")
            .execute(&s.pool)
            .await
            .unwrap();
        lose_beats_check(&*c, id).await;
    }
}

const T0: i64 = 1_700_000_000;

async fn lose_beats_setup(c: &dyn CoordStore) -> u64 {
    let u = SessionUpdate::new("ada", "k", SessionOrigin::Declared, T0);
    c.upsert_session(&u).await.unwrap().0.id
}

async fn lose_beats_check(c: &dyn CoordStore, id: u64) {
    use leep_core::coord::{SessionState, EXPIRE_AFTER_SECS};
    let later = T0 + EXPIRE_AFTER_SECS + 5;
    let r = c.sweep_sessions(later, 100).await.unwrap();
    assert_eq!(r.expired, 0, "{r:?}");
    let s = c.get_session(id).await.unwrap().unwrap();
    assert_eq!((s.state, s.last_seen), (SessionState::Active, later));
    // Without new beats it expires a day after that.
    let r = c
        .sweep_sessions(later + EXPIRE_AFTER_SECS + 1, 100)
        .await
        .unwrap();
    assert_eq!(r.expired, 1);
}

/// A note write waits at most 2 s for the same principal's other write
/// (the per-principal advisory lock on Postgres), then is refused before
/// writing anything: it never holds a pool connection behind a stuck one.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_stuck_note_writer_does_not_hold_others_for_long() {
    use leep_core::coord::{AnchorType, NewNote, NoteFilter, NoteKind, NoteTrust};
    let Some((s, _schema)) = crate::tests::pg_store("coordnotelock").await else {
        return;
    };
    let c = s.coord_store().unwrap();
    let mut held = s.pool.acquire().await.unwrap();
    sqlx::query("SELECT pg_advisory_lock($1, hashtext($2))")
        .bind(crate::coord::NOTES_LOCK)
        .bind("ada")
        .execute(&mut *held)
        .await
        .unwrap();
    let n = NewNote {
        kind: NoteKind::Finding,
        anchor_type: AnchorType::Path,
        anchor: "a".into(),
        at_changeset: None,
        at_blob: None,
        lines: None,
        title: "t".into(),
        body: String::new(),
        principal: "ada".into(),
        agent_model: None,
        session_id: None,
        trust: NoteTrust::Agent,
        supersedes: None,
        created: T0,
        expires: None,
        max_open: 10,
        max_per_hour: 10,
        max_per_day: 10,
    };
    let r = tokio::time::timeout(std::time::Duration::from_secs(20), c.add_note(&n))
        .await
        .expect("refused within its lock timeout, not hung");
    assert!(matches!(r, Err(leep_core::Error::Refused { .. })), "{r:?}");
    let all = NoteFilter {
        limit: 10,
        ..Default::default()
    };
    assert!(c.list_notes(&all).await.unwrap().is_empty());
    // Another principal is not held back, and ada writes once it is free.
    let mut bo = n.clone();
    bo.principal = "bo".into();
    c.add_note(&bo).await.unwrap();
    sqlx::query("SELECT pg_advisory_unlock($1, hashtext($2))")
        .bind(crate::coord::NOTES_LOCK)
        .bind("ada")
        .execute(&mut *held)
        .await
        .unwrap();
    drop(held);
    c.add_note(&n).await.unwrap();
}

/// A note write that waits past the note lock timeout on a row another
/// transaction holds (a report by someone else, a slow supersession) is
/// refused like one that waits on the note lock: 503 with a retry and
/// nothing written, never a storage error (500).
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn postgres_a_note_row_held_past_the_lock_timeout_refuses_the_write() {
    use leep_core::coord::{AnchorType, NewNote, NoteChange, NoteKind, NoteState, NoteTrust};
    let Some((s, _schema)) = crate::tests::pg_store("coord_row_lock").await else {
        return;
    };
    let c = s.coord_store().unwrap();
    let t0 = leep_core::store::unix_now();
    let new = |who: &str, title: &str| NewNote {
        kind: NoteKind::Finding,
        anchor_type: AnchorType::Path,
        anchor: "race/a.rs".into(),
        at_changeset: None,
        at_blob: None,
        lines: None,
        title: title.into(),
        body: String::new(),
        principal: who.into(),
        agent_model: None,
        session_id: None,
        trust: NoteTrust::Agent,
        supersedes: None,
        created: t0,
        expires: Some(t0 + 3600),
        max_open: 100,
        max_per_hour: 1000,
        max_per_day: 1000,
    };
    // Principals no other test uses: the note lock's keys are database-wide.
    let target = c.add_note(&new("row-lock-eve", "v0")).await.unwrap();
    let mut hold = s.pool.begin().await.unwrap();
    sqlx::query("SELECT 1 FROM notes WHERE id = $1 FOR UPDATE")
        .bind(target.id as i64)
        .execute(&mut *hold)
        .await
        .unwrap();
    let mut next = new("row-lock-eve", "v1");
    next.supersedes = Some(target.id);
    // Refused for the held row, not for another test's hold on the
    // principal's note lock.
    let refused = |what: &str, e: leep_core::Error| {
        assert!(
            matches!(&e, leep_core::Error::Refused { message, .. }
                if message.contains("holds this note")),
            "{what}: {e:?}"
        );
    };
    refused("supersede", c.add_note(&next).await.unwrap_err());
    let report = NoteChange::Report {
        by: "row-lock-bob".into(),
        max_per_hour: 10,
        owner: false,
    };
    refused(
        "report",
        c.change_note(target.id, &report, t0).await.unwrap_err(),
    );
    hold.rollback().await.unwrap();
    // Nothing was written, and both go through once the row is free.
    assert_eq!(
        c.get_note(target.id).await.unwrap().unwrap().state,
        NoteState::Open
    );
    let won = c.add_note(&next).await.unwrap();
    assert_eq!(
        c.get_note(target.id).await.unwrap().unwrap().superseded_by,
        Some(won.id)
    );
}
