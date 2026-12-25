//! Snapshot export and import (ADR 0026) across both backends.

use std::sync::Arc;

use bytes::Bytes;
use leep_core::{Hash, LandId, LandKey, MetaStore, RefUpdateContext};
use sqlx::Connection;

use super::snapshot::*;
use super::tests::cs;
use super::*;
use crate::pg_test::TestDb;

fn land_id(i: i64) -> LandId {
    LandId::from_bytes(&[i as u8 + 1; 16]).unwrap()
}

/// A store with changesets, several refs with moves and deletes, land ids
/// on the even moves of `main`, and derived rows of two kinds.
async fn populate(store: &dyn MetaStore) {
    let mut prev = None;
    for i in 0..25 {
        let id = store.put_changeset(&cs(i)).await.unwrap();
        let ctx = RefUpdateContext::new("land")
            .actor(Some("alice"))
            .message("m")
            .land((i % 2 == 0).then(|| LandKey {
                id: land_id(i),
                changeset: id,
            }));
        assert!(store
            .cas_ref_logged("main", prev, Some(id), &ctx)
            .await
            .unwrap());
        prev = Some(id);
        store
            .put_derived("gen", &id.0, Bytes::from(vec![i as u8; 3]))
            .await
            .unwrap();
    }
    let side = store.put_changeset(&cs(100)).await.unwrap();
    // What a squash holds (ADR 0129): an attestation nothing derives again,
    // so only a backup keeps it.
    let row = leep_core::squash_of::SquashOf {
        tip: side,
        holds: vec![side],
    };
    store
        .put_derived(
            leep_core::squash_of::SQUASH_OF_KIND,
            &side.0,
            Bytes::from(row.encode()),
        )
        .await
        .unwrap();
    // And the looks of what it holds (ADR 0138), the same.
    let looks = leep_core::squash_of::SquashLooks {
        looks: vec![[7; 8]],
    };
    store
        .put_derived(
            leep_core::squash_of::SQUASH_LOOKS_KIND,
            &side.0,
            Bytes::from(looks.encode()),
        )
        .await
        .unwrap();
    assert!(store.cas_ref("tags/v1", None, Some(side)).await.unwrap());
    assert!(store.cas_ref("gone", None, Some(side)).await.unwrap());
    assert!(store.cas_ref("gone", Some(side), None).await.unwrap());
    store
        .put_derived(
            "blob-claim-v1",
            &Hash::of_blob(b"x"),
            Bytes::from_static(b"1234"),
        )
        .await
        .unwrap();
    // Review requests (ADR 0086): one open with reviewers, one open to
    // anyone, one closed.
    use leep_core::review_request::{NewReviewRequest, ReviewRequestState};
    let mut ids = Vec::new();
    for (i, reviewers) in [vec!["bo", "rhea"], vec![], vec!["cy"]]
        .into_iter()
        .enumerate()
    {
        let r = store
            .put_review_request(&NewReviewRequest {
                changeset: cs(i as i64).id(),
                target_ref: "main".into(),
                requester: "alice".into(),
                reviewers: reviewers.into_iter().map(String::from).collect(),
                message: format!("request {i}"),
                created: 1_700_000_000 + i as i64,
            })
            .await
            .unwrap();
        ids.push(r.id);
    }
    assert!(store
        .close_review_request(
            ids[2],
            ReviewRequestState::Landed,
            Some(side),
            1_700_000_100
        )
        .await
        .unwrap());
    // Notes (ADR 0098): an open agent note with every column set, an
    // endorsed human one on a changeset, and a superseded one.
    use leep_core::coord::{AnchorType, NewNote, NoteChange, NoteKind, NoteTrust};
    let coord = store.coord_store().expect("notes");
    let mut n = NewNote {
        kind: NoteKind::Gotcha,
        anchor_type: AnchorType::Path,
        anchor: "src/a.rs".into(),
        at_changeset: Some(cs(1).id()),
        at_blob: Some(Hash::of_blob(b"a")),
        lines: Some((3, 9)),
        title: "Refresh races the cache".into(),
        body: "Take the lock.\nThen refresh.".into(),
        principal: "alice".into(),
        agent_model: Some("model-a".into()),
        session_id: Some(7),
        trust: NoteTrust::Agent,
        supersedes: None,
        created: 1_700_000_200,
        expires: Some(1_800_000_000),
        max_open: 10,
        max_per_hour: 10,
        max_per_day: 10,
    };
    let first = coord.add_note(&n).await.unwrap();
    n.supersedes = Some(first.id);
    n.title = "Refresh races the cache (fixed in 1)".into();
    coord.add_note(&n).await.unwrap();
    let human = coord
        .add_note(&NewNote {
            kind: NoteKind::Decision,
            anchor_type: AnchorType::Changeset,
            anchor: side.to_string(),
            at_changeset: Some(side),
            at_blob: None,
            lines: None,
            title: "Kept for the audit".into(),
            body: String::new(),
            principal: "rhea".into(),
            agent_model: None,
            session_id: None,
            trust: NoteTrust::Human,
            supersedes: None,
            created: 1_700_000_300,
            expires: Some(1_900_000_000),
            max_open: 10,
            max_per_hour: 10,
            max_per_day: 10,
        })
        .await
        .unwrap();
    let by = NoteChange::Endorse { by: "bo".into() };
    assert!(coord
        .change_note(human.id, &by, 1_700_000_400)
        .await
        .unwrap());
    // Events (ADR 0099) are never in a snapshot.
    let e = leep_core::coord::NewEvent {
        kind: "note.added".into(),
        session_id: None,
        principal: "rhea".into(),
        subject: format!("note:{}", human.id),
        paths: Vec::new(),
        payload: "{}".into(),
        created: 1_700_000_300,
    };
    assert!(coord.append_events(&[e.clone(), e]).await.unwrap() > 0);
}

type Dump = (
    Vec<String>,
    Vec<String>,
    Vec<String>,
    Vec<String>,
    Vec<String>,
    Vec<Option<u64>>,
    Vec<String>,
    Vec<String>,
);

/// A dump without its land ids and store times, for a copy that went
/// through a schema from before them (ADR 0057, ADR 0059).
fn without_lands(d: Dump) -> (Vec<String>, Vec<String>, Vec<String>, Vec<String>) {
    (d.0, d.1, d.2, d.3)
}

/// Everything a store holds, in comparable form.
async fn dump(store: &dyn MetaStore) -> Dump {
    let mut ids = Vec::new();
    let mut stored = Vec::new();
    let mut after = None;
    loop {
        let page = store.list_changesets(after, 7).await.unwrap();
        let Some(last) = page.last().copied() else {
            break;
        };
        after = Some(last);
        stored.extend(store.changesets_stored_at(&page).await.unwrap());
        for id in page {
            let c = store.get_changeset(&id).await.unwrap().unwrap();
            ids.push(format!("{id:?} {}", c.message));
        }
    }
    let refs = store
        .list_refs()
        .await
        .unwrap()
        .into_iter()
        .map(|(n, t)| format!("{n} {t:?}"))
        .collect();
    // Land ids go with the other land data, so `without_lands` drops them.
    let mut log = Vec::new();
    let mut log_lands = Vec::new();
    for mut e in store.ref_log(None, None, 10_000).await.unwrap() {
        if let Some(id) = e.land_id.take() {
            log_lands.push(format!("{} {id} {:?}", e.seq, e.land_changeset.take()));
        }
        log.push(format!("{e:?}"));
    }
    let mut derived = Vec::new();
    for kind in [
        "gen",
        "blob-claim-v1",
        leep_core::squash_of::SQUASH_OF_KIND,
        leep_core::squash_of::SQUASH_LOOKS_KIND,
    ] {
        let mut after = None;
        loop {
            let page = store.list_derived(kind, after, 7).await.unwrap();
            let Some(last) = page.last().map(|p| p.0) else {
                break;
            };
            after = Some(last);
            for (k, v) in page {
                derived.push(format!("{kind} {k:?} {v:?}"));
            }
        }
    }
    let want: Vec<LandId> = (0..25).map(land_id).collect();
    let mut lands: Vec<String> = store
        .find_lands("main", &want)
        .await
        .unwrap()
        .into_iter()
        .map(|l| format!("{l:?}"))
        .collect();
    lands.extend(log_lands);
    let requests = store
        .list_review_requests(&leep_core::review_request::ReviewRequestFilter {
            limit: 1000,
            ..Default::default()
        })
        .await
        .unwrap()
        .into_iter()
        .map(|r| format!("{r:?}"))
        .collect();
    let all = leep_core::coord::NoteFilter {
        limit: 1000,
        ..Default::default()
    };
    let notes = match store.coord_store() {
        Some(c) => c.list_notes(&all).await.unwrap(),
        None => Vec::new(),
    }
    .into_iter()
    .map(|n| format!("{n:?}"))
    .collect();
    (ids, refs, log, derived, lands, stored, requests, notes)
}

/// A restored store gives its next note a higher id than any it restored.
async fn next_note_id_is_fresh(store: &dyn MetaStore) {
    use leep_core::coord::{AnchorType, NewNote, NoteFilter, NoteKind, NoteTrust};
    let coord = store.coord_store().unwrap();
    let f = NoteFilter {
        limit: 1,
        ..Default::default()
    };
    let top = coord.list_notes(&f).await.unwrap()[0].id;
    let next = coord
        .add_note(&NewNote {
            kind: NoteKind::Finding,
            anchor_type: AnchorType::Path,
            anchor: "late".into(),
            at_changeset: None,
            at_blob: None,
            lines: None,
            title: "late".into(),
            body: String::new(),
            principal: "late".into(),
            agent_model: None,
            session_id: None,
            trust: NoteTrust::Agent,
            supersedes: None,
            created: 1,
            expires: None,
            max_open: 10,
            max_per_hour: 10,
            max_per_day: 10,
        })
        .await
        .unwrap();
    assert!(next.id > top, "{} after {top}", next.id);
}

/// A restored store gives its next review request a higher id than any it
/// restored.
async fn next_request_id_is_fresh(store: &dyn MetaStore) {
    let f = leep_core::review_request::ReviewRequestFilter {
        limit: 1,
        ..Default::default()
    };
    let top = store.list_review_requests(&f).await.unwrap()[0].id;
    let next = store
        .put_review_request(&leep_core::review_request::NewReviewRequest {
            changeset: cs(1).id(),
            target_ref: "main".into(),
            requester: "late".into(),
            reviewers: vec![],
            message: String::new(),
            created: 1,
        })
        .await
        .unwrap();
    assert!(next.id > top, "{} after {top}", next.id);
}

fn sqlite_url(dir: &std::path::Path, name: &str) -> String {
    sqlite_file_url(&dir.join(name), true)
}

#[tokio::test]
async fn sqlite_round_trip_keeps_everything_and_the_ref_log_sequence() {
    let dir = tempfile::tempdir().unwrap();
    let src = open_meta_store(&sqlite_url(dir.path(), "src.db"))
        .await
        .unwrap();
    populate(&*src).await;
    // The newest log entry is gone (as if pruned): `seq` must still not be reused.
    let last = src.ref_log(None, None, 1).await.unwrap()[0].seq;
    let mut c = sqlx::SqliteConnection::connect(&sqlite_url(dir.path(), "src.db"))
        .await
        .unwrap();
    sqlx::query(sqlx::AssertSqlSafe(format!(
        "DELETE FROM ref_log WHERE seq = {last}"
    )))
    .execute(&mut c)
    .await
    .unwrap();
    // A row an older server stored, without a store time (ADR 0059): it
    // keeps its age, migration 0007's `applied_at`, through the restore.
    let old = cs(3).id();
    sqlx::query("UPDATE changesets SET stored_at = NULL WHERE id = ?")
        .bind(old.0.as_bytes().as_slice())
        .execute(&mut c)
        .await
        .unwrap();
    sqlx::query("UPDATE schema_migrations SET applied_at = 1000 WHERE version = 7")
        .execute(&mut c)
        .await
        .unwrap();
    drop(c);
    assert_eq!(
        src.changesets_stored_at(&[old]).await.unwrap(),
        vec![Some(1000)]
    );

    let snap = dir.path().join("snap.db");
    let info = export_snapshot(&sqlite_url(dir.path(), "src.db"), &snap)
        .await
        .unwrap();
    assert_eq!(info.changesets, 26);
    assert_eq!(info.refs.len(), 2);
    assert_eq!(info.derived, 28);
    assert_eq!(info.notes, 3, "notes are backed up (ADR 0098)");
    assert_eq!(info.schema_version, latest_schema_version());
    assert_eq!(info.ref_log_last_seq, last as u64);
    assert!(info.ref_log < last as u64);
    // One self-contained file.
    assert!(snap.is_file());
    assert!(!dir.path().join("snap.db-wal").exists());
    assert!(!dir.path().join("snap.db.partial").exists());
    assert_eq!(
        snapshot_schema_version(&snap).await.unwrap(),
        latest_schema_version()
    );

    let dest_url = sqlite_url(dir.path(), "restored.db");
    let imported = import_snapshot(&snap, &dest_url, false, SchemaMode::Migrate)
        .await
        .unwrap();
    assert_eq!(imported.changesets, 26);
    assert_eq!(imported.ref_log, info.ref_log);
    let dest = open_meta_store(&dest_url).await.unwrap();
    assert_eq!(dump(&*src).await, dump(&*dest).await);
    assert_eq!(
        dest.changesets_stored_at(&[old]).await.unwrap(),
        vec![Some(1000)]
    );
    // The next ref move gets the next sequence number, never a reused one.
    let id = dest.put_changeset(&cs(900)).await.unwrap();
    assert!(dest.cas_ref("fresh", None, Some(id)).await.unwrap());
    assert_eq!(
        dest.ref_log(None, None, 1).await.unwrap()[0].seq,
        last as u64 + 1
    );
    next_request_id_is_fresh(&*dest).await;
    next_note_id_is_fresh(&*dest).await;
}

#[tokio::test]
async fn import_refuses_a_non_empty_destination_unless_forced() {
    let dir = tempfile::tempdir().unwrap();
    let src = open_meta_store(&sqlite_url(dir.path(), "src.db"))
        .await
        .unwrap();
    populate(&*src).await;
    let snap = dir.path().join("snap.db");
    export_snapshot(&sqlite_url(dir.path(), "src.db"), &snap)
        .await
        .unwrap();
    // Exporting over an existing file is refused too.
    assert!(export_snapshot(&sqlite_url(dir.path(), "src.db"), &snap)
        .await
        .is_err());

    let dest_url = sqlite_url(dir.path(), "dest.db");
    let dest = open_meta_store(&dest_url).await.unwrap();
    let stray = dest.put_changeset(&cs(7777)).await.unwrap();
    let err = import_snapshot(&snap, &dest_url, false, SchemaMode::Migrate)
        .await
        .unwrap_err()
        .to_string();
    assert!(err.contains("not empty"), "{err}");
    // Refused, and nothing changed.
    assert!(dest.get_changeset(&stray).await.unwrap().is_some());
    assert!(dest.list_refs().await.unwrap().is_empty());

    import_snapshot(&snap, &dest_url, true, SchemaMode::Migrate)
        .await
        .unwrap();
    assert!(dest.get_changeset(&stray).await.unwrap().is_none());
    assert_eq!(dump(&*src).await, dump(&*dest).await);
}

#[tokio::test]
async fn export_never_writes_to_or_creates_the_source() {
    let dir = tempfile::tempdir().unwrap();
    let missing = dir.path().join("nope.db");
    let url = format!("sqlite://{}?mode=rw", missing.display());
    assert!(export_snapshot(&url, &dir.path().join("a.db"))
        .await
        .is_err());
    assert!(!missing.exists());
    assert!(!dir.path().join("a.db").exists());
    assert!(!dir.path().join("a.db.partial").exists());
    assert!(export_snapshot("mem://", &dir.path().join("b.db"))
        .await
        .is_err());
}

/// Writers keep landing while the snapshot is read: the snapshot is one
/// point in time, so each ref's newest log entry is its tip, and every tip's
/// changeset is in it.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn snapshot_during_writes_is_one_point_in_time() {
    let dir = tempfile::tempdir().unwrap();
    let src_url = sqlite_url(dir.path(), "src.db");
    let src: Arc<dyn MetaStore> = open_meta_store(&src_url).await.unwrap();
    populate(&*src).await;
    for i in 0..400 {
        src.put_changeset(&cs(10_000 + i)).await.unwrap();
    }
    let stop = Arc::new(std::sync::atomic::AtomicBool::new(false));
    let writer = {
        let (src, stop) = (src.clone(), stop.clone());
        tokio::spawn(async move {
            let mut n = 50_000;
            while !stop.load(std::sync::atomic::Ordering::Relaxed) {
                n += 1;
                let id = src.put_changeset(&cs(n)).await.unwrap();
                let name = format!("w/{}", n % 3);
                let cur = src.get_ref(&name).await.unwrap();
                let _ = src.cas_ref(&name, cur, Some(id)).await.unwrap();
            }
        })
    };
    let mut infos = Vec::new();
    for i in 0..3 {
        let snap = dir.path().join(format!("snap{i}.db"));
        infos.push((
            snap.clone(),
            export_snapshot(&src_url, &snap).await.unwrap(),
        ));
    }
    stop.store(true, std::sync::atomic::Ordering::Relaxed);
    writer.await.unwrap();
    for (snap, info) in infos {
        let opened = open_snapshot(&snap).await.unwrap();
        let m = open_meta_store(&opened.url).await.unwrap();
        for (name, tip) in &info.refs {
            assert_eq!(m.get_ref(name).await.unwrap(), Some(*tip));
            assert!(m.get_changeset(tip).await.unwrap().is_some(), "{name}");
            let newest = m.ref_log(Some(name), None, 1).await.unwrap();
            assert_eq!(newest[0].new, Some(*tip), "{name}");
        }
    }
}

#[tokio::test]
async fn schema_version_rules_follow_adr_0023() {
    let dir = tempfile::tempdir().unwrap();
    let src = open_meta_store(&sqlite_url(dir.path(), "src.db"))
        .await
        .unwrap();
    populate(&*src).await;
    let snap = dir.path().join("snap.db");
    export_snapshot(&sqlite_url(dir.path(), "src.db"), &snap)
        .await
        .unwrap();

    let edit = |name: &str, sql: &str| {
        let path = dir.path().join(name);
        std::fs::copy(&snap, &path).unwrap();
        let sql = sql.to_string();
        let url = sqlite_file_url(&path, false);
        async move {
            let mut c = sqlx::SqliteConnection::connect(&url).await.unwrap();
            for stmt in sql.split(';') {
                sqlx::query(sqlx::AssertSqlSafe(stmt))
                    .execute(&mut c)
                    .await
                    .unwrap();
            }
            path
        }
    };
    // From a newer release: refused, and the destination is untouched.
    let newer = edit(
        "newer.db",
        "INSERT INTO schema_migrations VALUES (99, 'future', 1, 'abc')",
    )
    .await;
    let dest_url = sqlite_url(dir.path(), "d1.db");
    let err = import_snapshot(&newer, &dest_url, false, SchemaMode::Migrate)
        .await
        .unwrap_err()
        .to_string();
    assert!(err.contains("newer"), "{err}");
    let d1 = open_meta_store(&dest_url).await.unwrap();
    assert!(d1.list_refs().await.unwrap().is_empty());
    assert_eq!(snapshot_schema_version(&newer).await.unwrap(), 99);

    // From an un-versioned database (before ADR 0023): adopted, then restored.
    let older = edit(
        "older.db",
        "DROP TABLE agent_identities; DROP TABLE events; DROP TABLE events_epoch; DROP TABLE notes; DROP TABLE sessions; DROP TABLE session_paths; DROP TABLE session_beats; \
         DROP TABLE review_requests; DROP TABLE review_request_reviewers; DROP TABLE schema_migrations; DROP TABLE changeset_dicts; DROP TABLE store_features; \
         DROP INDEX ref_log_land_id; ALTER TABLE ref_log DROP COLUMN land_changeset; \
         ALTER TABLE ref_log DROP COLUMN land_id; \
         DROP TABLE leases; ALTER TABLE changesets DROP COLUMN stored_at",
    )
    .await;
    let dest_url = sqlite_url(dir.path(), "d2.db");
    import_snapshot(&older, &dest_url, false, SchemaMode::Migrate)
        .await
        .unwrap();
    let d2 = open_meta_store(&dest_url).await.unwrap();
    assert_eq!(
        d2.schema_version().await.unwrap(),
        Some(latest_schema_version())
    );
    assert_eq!(
        without_lands(dump(&*src).await),
        without_lands(dump(&*d2).await)
    );

    // From v1, the schema before migration 2 (which changes nothing in
    // SQLite) and 3: migrated on the scratch copy, then restored.
    let v1 = edit(
        "v1.db",
        "DROP TABLE agent_identities; DROP TABLE events; DROP TABLE events_epoch; DROP TABLE notes; DROP TABLE sessions; DROP TABLE session_paths; DROP TABLE session_beats; \
         DROP TABLE review_requests; DROP TABLE review_request_reviewers; DROP TABLE changeset_dicts; DROP TABLE store_features; DROP TABLE leases; DROP INDEX ref_log_land_id; ALTER TABLE ref_log DROP COLUMN land_changeset; \
         ALTER TABLE ref_log DROP COLUMN land_id; ALTER TABLE changesets DROP COLUMN stored_at; \
         DELETE FROM schema_migrations WHERE version > 1",
    )
    .await;
    assert_eq!(snapshot_schema_version(&v1).await.unwrap(), 1);
    let dest_url = sqlite_url(dir.path(), "d4.db");
    import_snapshot(&v1, &dest_url, false, SchemaMode::Migrate)
        .await
        .unwrap();
    let d4 = open_meta_store(&dest_url).await.unwrap();
    assert_eq!(
        d4.schema_version().await.unwrap(),
        Some(latest_schema_version())
    );
    assert_eq!(
        without_lands(dump(&*src).await),
        without_lands(dump(&*d4).await)
    );

    // From v2, before `changeset_dicts` (ADR 0053): the table is created on
    // the scratch copy, empty, and the plain rows restore as they were.
    let v2 = edit(
        "v2.db",
        "DROP TABLE agent_identities; DROP TABLE events; DROP TABLE events_epoch; DROP TABLE notes; DROP TABLE sessions; DROP TABLE session_paths; DROP TABLE session_beats; \
         DROP TABLE review_requests; DROP TABLE review_request_reviewers; DROP TABLE changeset_dicts; DROP TABLE store_features; DROP TABLE leases; DROP INDEX ref_log_land_id; ALTER TABLE ref_log DROP COLUMN land_changeset; \
         ALTER TABLE ref_log DROP COLUMN land_id; ALTER TABLE changesets DROP COLUMN stored_at; \
         DELETE FROM schema_migrations WHERE version > 2",
    )
    .await;
    assert_eq!(snapshot_schema_version(&v2).await.unwrap(), 2);
    let dest_url = sqlite_url(dir.path(), "d5.db");
    import_snapshot(&v2, &dest_url, false, SchemaMode::Migrate)
        .await
        .unwrap();
    let d5 = open_meta_store(&dest_url).await.unwrap();
    assert_eq!(
        d5.schema_version().await.unwrap(),
        Some(latest_schema_version())
    );
    assert_eq!(
        without_lands(dump(&*src).await),
        without_lands(dump(&*d5).await)
    );

    // From v3, before `store_features` (ADR 0055): created on the scratch
    // copy; the source had no dictionary, so it names no feature.
    let v3 = edit(
        "v3.db",
        "DROP TABLE agent_identities; DROP TABLE events; DROP TABLE events_epoch; DROP TABLE notes; DROP TABLE sessions; DROP TABLE session_paths; DROP TABLE session_beats; \
         DROP TABLE review_requests; DROP TABLE review_request_reviewers; DROP TABLE store_features; DROP TABLE leases; DROP INDEX ref_log_land_id; ALTER TABLE ref_log DROP COLUMN land_changeset; \
         ALTER TABLE ref_log DROP COLUMN land_id; ALTER TABLE changesets DROP COLUMN stored_at; \
         DELETE FROM schema_migrations WHERE version > 3",
    )
    .await;
    assert_eq!(snapshot_schema_version(&v3).await.unwrap(), 3);
    let dest_url = sqlite_url(dir.path(), "d6.db");
    import_snapshot(&v3, &dest_url, false, SchemaMode::Migrate)
        .await
        .unwrap();
    let d6 = open_meta_store(&dest_url).await.unwrap();
    assert_eq!(
        d6.schema_version().await.unwrap(),
        Some(latest_schema_version())
    );
    assert_eq!(
        without_lands(dump(&*src).await),
        without_lands(dump(&*d6).await)
    );
    assert!(stored_features(&dest_url).await.is_empty());

    // From v4, before land ids (ADR 0057): the columns are added on the
    // scratch copy, and every restored entry has none.
    let v4 = edit(
        "v4.db",
        "DROP TABLE agent_identities; DROP TABLE events; DROP TABLE events_epoch; DROP TABLE notes; DROP TABLE sessions; DROP TABLE session_paths; DROP TABLE session_beats; \
         DROP TABLE review_requests; DROP TABLE review_request_reviewers; DROP INDEX ref_log_land_id; ALTER TABLE ref_log DROP COLUMN land_changeset; \
         ALTER TABLE ref_log DROP COLUMN land_id; DROP TABLE leases; \
         ALTER TABLE changesets DROP COLUMN stored_at; \
         DELETE FROM schema_migrations WHERE version > 4",
    )
    .await;
    assert_eq!(snapshot_schema_version(&v4).await.unwrap(), 4);
    let dest_url = sqlite_url(dir.path(), "d7.db");
    import_snapshot(&v4, &dest_url, false, SchemaMode::Migrate)
        .await
        .unwrap();
    let d7 = open_meta_store(&dest_url).await.unwrap();
    assert_eq!(
        d7.schema_version().await.unwrap(),
        Some(latest_schema_version())
    );
    assert_eq!(
        without_lands(dump(&*src).await),
        without_lands(dump(&*d7).await)
    );
    assert!(dump(&*d7).await.4.iter().all(|l| l == "None"));
    assert!(dump(&*src).await.4.iter().any(|l| l != "None"));

    // From v6, before `changesets.stored_at` (ADR 0059): the column is added
    // on the scratch copy, and every restored row reads as stored when that
    // migration ran.
    let v6 = edit(
        "v6.db",
        "DROP TABLE agent_identities; DROP TABLE events; DROP TABLE events_epoch; DROP TABLE notes; DROP TABLE sessions; DROP TABLE session_paths; DROP TABLE session_beats; \
         DROP TABLE review_requests; DROP TABLE review_request_reviewers; ALTER TABLE changesets DROP COLUMN stored_at; \
         DELETE FROM schema_migrations WHERE version > 6",
    )
    .await;
    assert_eq!(snapshot_schema_version(&v6).await.unwrap(), 6);
    let dest_url = sqlite_url(dir.path(), "d8.db");
    let before = leep_core::store::unix_now() as u64;
    import_snapshot(&v6, &dest_url, false, SchemaMode::Migrate)
        .await
        .unwrap();
    let d8 = open_meta_store(&dest_url).await.unwrap();
    assert_eq!(
        d8.schema_version().await.unwrap(),
        Some(latest_schema_version())
    );
    let (d, src_dump) = (dump(&*d8).await, dump(&*src).await);
    assert_eq!(d.4, src_dump.4, "land ids survive");
    assert_eq!(without_lands(d.clone()), without_lands(src_dump));
    let first = d.5[0].unwrap();
    assert!(first >= before, "{first} < {before}");
    assert!(d.5.iter().all(|t| *t == Some(first)), "{:?}", d.5);

    // From v7, before review requests (ADR 0086): the tables are created on
    // the scratch copy, empty, and everything else restores as it was.
    let v7 = edit(
        "v7.db",
        "DROP TABLE agent_identities; DROP TABLE events; DROP TABLE events_epoch; DROP TABLE notes; DROP TABLE sessions; DROP TABLE session_paths; DROP TABLE session_beats; \
         DROP TABLE review_requests; DROP TABLE review_request_reviewers; \
         DELETE FROM schema_migrations WHERE version > 7",
    )
    .await;
    assert_eq!(snapshot_schema_version(&v7).await.unwrap(), 7);
    let dest_url = sqlite_url(dir.path(), "d9.db");
    import_snapshot(&v7, &dest_url, false, SchemaMode::Migrate)
        .await
        .unwrap();
    let d9 = open_meta_store(&dest_url).await.unwrap();
    assert_eq!(
        d9.schema_version().await.unwrap(),
        Some(latest_schema_version())
    );
    let (d, mut src_dump) = (dump(&*d9).await, dump(&*src).await);
    assert!(d.6.is_empty() && !src_dump.6.is_empty());
    src_dump.6.clear();
    src_dump.7.clear();
    assert_eq!(d, src_dump);

    // From v8, before sessions (ADR 0095): the tables are created on the
    // scratch copy, empty, and everything else restores as it was.
    let v8 = edit(
        "v8.db",
        "DROP TABLE agent_identities; DROP TABLE events; DROP TABLE events_epoch; DROP TABLE notes; DROP TABLE sessions; DROP TABLE session_paths; DROP TABLE session_beats; \
         DELETE FROM schema_migrations WHERE version > 8",
    )
    .await;
    assert_eq!(snapshot_schema_version(&v8).await.unwrap(), 8);
    let dest_url = sqlite_url(dir.path(), "d10.db");
    import_snapshot(&v8, &dest_url, false, SchemaMode::Migrate)
        .await
        .unwrap();
    let d10 = open_meta_store(&dest_url).await.unwrap();
    assert_eq!(
        d10.schema_version().await.unwrap(),
        Some(latest_schema_version())
    );
    let mut src_dump = dump(&*src).await;
    src_dump.7.clear();
    assert_eq!(dump(&*d10).await, src_dump);

    // From v9, before notes (ADR 0098): the table is created on the
    // scratch copy, empty, and everything else restores as it was.
    let v9 = edit(
        "v9.db",
        "DROP TABLE agent_identities; DROP TABLE events; DROP TABLE events_epoch; DROP TABLE notes; DELETE FROM schema_migrations WHERE version > 9",
    )
    .await;
    assert_eq!(snapshot_schema_version(&v9).await.unwrap(), 9);
    let dest_url = sqlite_url(dir.path(), "d11.db");
    import_snapshot(&v9, &dest_url, false, SchemaMode::Migrate)
        .await
        .unwrap();
    let d11 = open_meta_store(&dest_url).await.unwrap();
    assert_eq!(
        d11.schema_version().await.unwrap(),
        Some(latest_schema_version())
    );
    let (d, src_dump) = (dump(&*d11).await, dump(&*src).await);
    assert!(d.7.is_empty() && src_dump.7.len() == 3, "{:?}", src_dump.7);
    let mut want = src_dump;
    want.7.clear();
    assert_eq!(d, want);

    // From v10, before events (ADR 0099): the table is created on the
    // scratch copy, and everything restores as it was; events are never
    // in a snapshot.
    let v10 = edit(
        "v10.db",
        "DROP TABLE agent_identities; DROP TABLE events; DROP TABLE events_epoch; DROP INDEX notes_planned; DELETE FROM schema_migrations WHERE version > 10",
    )
    .await;
    assert_eq!(snapshot_schema_version(&v10).await.unwrap(), 10);
    let dest_url = sqlite_url(dir.path(), "d12.db");
    import_snapshot(&v10, &dest_url, false, SchemaMode::Migrate)
        .await
        .unwrap();
    let d12 = open_meta_store(&dest_url).await.unwrap();
    assert_eq!(
        d12.schema_version().await.unwrap(),
        Some(latest_schema_version())
    );
    assert_eq!(dump(&*d12).await, dump(&*src).await);
    let c = d12.coord_store().unwrap();
    assert_eq!(c.events_bounds().await.unwrap().newest, 0);
    let src_epoch = src
        .coord_store()
        .unwrap()
        .events_bounds()
        .await
        .unwrap()
        .epoch;
    assert_ne!(
        c.events_bounds().await.unwrap().epoch,
        src_epoch,
        "a restored store has an epoch of its own"
    );
    assert!(
        src.coord_store()
            .unwrap()
            .events_after(0, 10)
            .await
            .unwrap()
            .len()
            == 2
    );

    // Not a snapshot at all.
    let junk = dir.path().join("junk.db");
    std::fs::write(&junk, b"not a database").unwrap();
    assert!(import_snapshot(
        &junk,
        &sqlite_url(dir.path(), "d3.db"),
        false,
        SchemaMode::Migrate
    )
    .await
    .is_err());
}

/// Every changeset row's stored bytes, in id order.
async fn stored_rows(url: &str) -> Vec<(Vec<u8>, Vec<u8>)> {
    let q = "SELECT id, data FROM changesets ORDER BY id";
    if url.starts_with("sqlite:") {
        let mut c = sqlx::SqliteConnection::connect(url).await.unwrap();
        sqlx::query_as(q).fetch_all(&mut c).await.unwrap()
    } else {
        let mut c = sqlx::PgConnection::connect(url).await.unwrap();
        sqlx::query_as(q).fetch_all(&mut c).await.unwrap()
    }
}

/// The `store_features` rows (ADR 0055), by name.
async fn stored_features(url: &str) -> Vec<(String, i64)> {
    let q = "SELECT name, added_at FROM store_features ORDER BY name";
    if url.starts_with("sqlite:") {
        let mut c = sqlx::SqliteConnection::connect(url).await.unwrap();
        sqlx::query_as(q).fetch_all(&mut c).await.unwrap()
    } else {
        let mut c = sqlx::PgConnection::connect(url).await.unwrap();
        sqlx::query_as(q).fetch_all(&mut c).await.unwrap()
    }
}

/// Add history worth compressing to the store at `url` and compress it
/// (ADR 0053); returns the history.
async fn compacted(url: &str, store: &dyn MetaStore) -> Vec<leep_core::Changeset> {
    let history = crate::compact_tests::history(crate::compact::MIN_TRAINING_ROWS, 4);
    for chunk in history.chunks(200) {
        store.put_changesets_with_derived(chunk, &[]).await.unwrap();
    }
    let r = crate::compact::compact_changesets(
        url,
        SchemaMode::RequireCurrent,
        &Default::default(),
        &mut |_| {},
    )
    .await
    .unwrap();
    assert_eq!(r.dictionary, 1);
    history
}

/// Compressed changeset rows and their dictionary travel with a snapshot
/// byte for byte, and the restored store reads them and writes new ones.
#[tokio::test]
async fn compressed_changesets_and_their_dictionary_round_trip() {
    let dir = tempfile::tempdir().unwrap();
    let src_url = sqlite_url(dir.path(), "src.db");
    let src = open_meta_store(&src_url).await.unwrap();
    populate(&*src).await;
    let history = compacted(&src_url, &*src).await;
    let snap = dir.path().join("snap.db");
    let info = export_snapshot(&src_url, &snap).await.unwrap();
    assert_eq!(info.changeset_dicts, 1);
    assert_eq!(info.changesets, 26 + history.len() as u64);
    let rows = stored_rows(&src_url).await;
    assert_eq!(stored_rows(&sqlite_file_url(&snap, false)).await, rows);
    let features = stored_features(&src_url).await;
    assert_eq!(features.len(), 1);
    assert_eq!(
        stored_features(&sqlite_file_url(&snap, false)).await,
        features
    );

    let dest_url = sqlite_url(dir.path(), "restored.db");
    import_snapshot(&snap, &dest_url, false, SchemaMode::Migrate)
        .await
        .unwrap();
    assert_eq!(stored_rows(&dest_url).await, rows);
    assert_eq!(stored_features(&dest_url).await, features);
    let dest = open_meta_store(&dest_url).await.unwrap();
    assert_eq!(dump(&*src).await, dump(&*dest).await);
    for c in &history {
        assert_eq!(dest.get_changeset(&c.id()).await.unwrap().as_ref(), Some(c));
    }
    let next = crate::compact_tests::history(3, 11);
    dest.put_changesets_with_derived(&next, &[]).await.unwrap();
    let after = stored_rows(&dest_url).await;
    for c in &next {
        let row = &after.iter().find(|r| r.0 == c.id().0 .0).unwrap().1;
        assert!(crate::codec::Codec::uses(row, 1));
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn postgres_to_sqlite_to_postgres() {
    let Some(a) = TestDb::create("leep_test_snap_a") else {
        return;
    };
    let b = TestDb::create("leep_test_snap_b").unwrap();
    let src = open_meta_store(&a.url).await.unwrap();
    populate(&*src).await;
    let history = compacted(&a.url, &*src).await;
    let rows = stored_rows(&a.url).await;
    let last = src.ref_log(None, None, 1).await.unwrap()[0].seq;
    let dir = tempfile::tempdir().unwrap();

    // Postgres to a snapshot file, and from it to a different Postgres.
    let snap = dir.path().join("pg.db");
    let info = export_snapshot(&a.url, &snap).await.unwrap();
    assert_eq!(info.changesets, 26 + history.len() as u64);
    assert_eq!(info.changeset_dicts, 1);
    assert_eq!(info.ref_log_last_seq, last);
    import_snapshot(&snap, &b.url, false, SchemaMode::Migrate)
        .await
        .unwrap();
    let dest = open_meta_store(&b.url).await.unwrap();
    assert_eq!(dump(&*src).await, dump(&*dest).await);
    // The restore analyzed what it loaded: a table never analyzed or
    // vacuumed has `reltuples = -1` (ADR 0042).
    let mut c = sqlx::PgConnection::connect(&b.url).await.unwrap();
    let tuples: f32 =
        sqlx::query_scalar("SELECT reltuples FROM pg_class WHERE relname = 'changesets'")
            .fetch_one(&mut c)
            .await
            .unwrap();
    assert_eq!(tuples, 26.0 + history.len() as f32);
    assert_eq!(stored_rows(&b.url).await, rows);
    let features = stored_features(&a.url).await;
    assert_eq!(features.len(), 1);
    assert_eq!(stored_features(&b.url).await, features);
    let id = dest.put_changeset(&cs(900)).await.unwrap();
    assert!(dest.cas_ref("fresh", None, Some(id)).await.unwrap());
    assert_eq!(dest.ref_log(None, None, 1).await.unwrap()[0].seq, last + 1);
    next_request_id_is_fresh(&*dest).await;
    next_note_id_is_fresh(&*dest).await;
    // A second import into the now non-empty database is refused; forced, it replaces.
    assert!(import_snapshot(&snap, &b.url, false, SchemaMode::Migrate)
        .await
        .is_err());
    import_snapshot(&snap, &b.url, true, SchemaMode::Migrate)
        .await
        .unwrap();
    assert_eq!(dump(&*src).await, dump(&*dest).await);

    // Postgres snapshot into SQLite, and a SQLite snapshot into Postgres.
    let sq = sqlite_url(dir.path(), "from-pg.db");
    import_snapshot(&snap, &sq, false, SchemaMode::Migrate)
        .await
        .unwrap();
    let sqm = open_meta_store(&sq).await.unwrap();
    assert_eq!(dump(&*src).await, dump(&*sqm).await);
    assert_eq!(stored_rows(&sq).await, rows);
    assert_eq!(stored_features(&sq).await, features);
    let snap2 = dir.path().join("sq.db");
    export_snapshot(&sq, &snap2).await.unwrap();
    import_snapshot(&snap2, &b.url, true, SchemaMode::Migrate)
        .await
        .unwrap();
    assert_eq!(dump(&*src).await, dump(&*dest).await);
    assert_eq!(stored_features(&b.url).await, features);

    drop((src, dest));
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn postgres_snapshot_during_writes_is_one_point_in_time() {
    let Some(a) = TestDb::create("leep_test_snap_w") else {
        return;
    };
    let src: Arc<dyn MetaStore> = open_meta_store(&a.url).await.unwrap();
    populate(&*src).await;
    let stop = Arc::new(std::sync::atomic::AtomicBool::new(false));
    let writer = {
        let (src, stop) = (src.clone(), stop.clone());
        tokio::spawn(async move {
            let mut n = 50_000;
            while !stop.load(std::sync::atomic::Ordering::Relaxed) {
                n += 1;
                let id = src.put_changeset(&cs(n)).await.unwrap();
                let name = format!("w/{}", n % 3);
                let cur = src.get_ref(&name).await.unwrap();
                let _ = src.cas_ref(&name, cur, Some(id)).await.unwrap();
            }
        })
    };
    let dir = tempfile::tempdir().unwrap();
    let mut infos = Vec::new();
    for i in 0..3 {
        let snap = dir.path().join(format!("snap{i}.db"));
        infos.push((snap.clone(), export_snapshot(&a.url, &snap).await.unwrap()));
    }
    stop.store(true, std::sync::atomic::Ordering::Relaxed);
    writer.await.unwrap();
    for (snap, info) in infos {
        let opened = open_snapshot(&snap).await.unwrap();
        let m = open_meta_store(&opened.url).await.unwrap();
        for (name, tip) in &info.refs {
            assert_eq!(m.get_ref(name).await.unwrap(), Some(*tip));
            assert!(m.get_changeset(tip).await.unwrap().is_some());
            assert_eq!(
                m.ref_log(Some(name), None, 1).await.unwrap()[0].new,
                Some(*tip)
            );
        }
    }
    drop(src);
}

async fn has_marker(store: &dyn MetaStore) -> bool {
    use leep_core::squash_of::{squash_held_complete_key, SQUASH_HELD_COMPLETE_KIND};
    store
        .get_derived(SQUASH_HELD_COMPLETE_KIND, &squash_held_complete_key())
        .await
        .unwrap()
        .is_some()
}

async fn set_marker(store: &dyn MetaStore) {
    use leep_core::squash_of::{squash_held_complete_key, SQUASH_HELD_COMPLETE_KIND};
    store
        .put_derived(
            SQUASH_HELD_COMPLETE_KIND,
            &squash_held_complete_key(),
            Bytes::new(),
        )
        .await
        .unwrap();
}

/// A server started on an empty store marks it (ADR 0129, "A new store").
/// The restore still takes that store without `--force`, and afterwards
/// the store has the marker only if the snapshot had it.
async fn restore_into_a_marked_new_store(src_url: &str, dest_url: &str, other_url: &str) {
    let dir = tempfile::tempdir().unwrap();
    let src = open_meta_store(src_url).await.unwrap();
    populate(&*src).await;
    let unmarked = dir.path().join("unmarked.db");
    export_snapshot(src_url, &unmarked).await.unwrap();
    set_marker(&*src).await;
    let marked = dir.path().join("marked.db");
    export_snapshot(src_url, &marked).await.unwrap();

    let dest = open_meta_store(dest_url).await.unwrap();
    set_marker(&*dest).await;
    import_snapshot(&unmarked, dest_url, false, SchemaMode::Migrate)
        .await
        .unwrap();
    assert!(!has_marker(&*dest).await, "the snapshot had no marker");
    assert_eq!(dest.list_refs().await.unwrap().len(), 2);

    let other = open_meta_store(other_url).await.unwrap();
    set_marker(&*other).await;
    import_snapshot(&marked, other_url, false, SchemaMode::Migrate)
        .await
        .unwrap();
    assert!(has_marker(&*other).await, "the snapshot's marker is kept");
    assert_eq!(dump(&*src).await, dump(&*other).await);

    // Anything else derived still makes the store one in use.
    let busy_url = sqlite_url(dir.path(), "busy.db");
    let b = open_meta_store(&busy_url).await.unwrap();
    set_marker(&*b).await;
    b.put_derived("gen", &cs(1).id().0, Bytes::from_static(b"x"))
        .await
        .unwrap();
    let err = import_snapshot(&marked, &busy_url, false, SchemaMode::Migrate)
        .await
        .unwrap_err()
        .to_string();
    assert!(err.contains("not empty"), "{err}");
}

#[tokio::test]
async fn sqlite_restore_into_a_marked_new_store() {
    let dir = tempfile::tempdir().unwrap();
    restore_into_a_marked_new_store(
        &sqlite_url(dir.path(), "src.db"),
        &sqlite_url(dir.path(), "dest.db"),
        &sqlite_url(dir.path(), "other.db"),
    )
    .await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn postgres_restore_into_a_marked_new_store() {
    let Some(a) = TestDb::create("leep_test_snap_mark_a") else {
        return;
    };
    let b = TestDb::create("leep_test_snap_mark_b").unwrap();
    let c = TestDb::create("leep_test_snap_mark_c").unwrap();
    restore_into_a_marked_new_store(&a.url, &b.url, &c.url).await;
}

/// Passes everything to `inner`, but the first write of the squash marker
/// tells `paused` and waits for `resume`.
struct PauseAtMarker {
    inner: Arc<dyn MetaStore>,
    gate: std::sync::Mutex<
        Option<(
            tokio::sync::oneshot::Sender<()>,
            tokio::sync::oneshot::Receiver<()>,
        )>,
    >,
}

#[async_trait::async_trait]
impl MetaStore for PauseAtMarker {
    async fn put_changeset(
        &self,
        c: &leep_core::Changeset,
    ) -> leep_core::Result<leep_core::ChangesetId> {
        self.inner.put_changeset(c).await
    }
    async fn get_changeset(
        &self,
        id: &leep_core::ChangesetId,
    ) -> leep_core::Result<Option<leep_core::Changeset>> {
        self.inner.get_changeset(id).await
    }
    async fn list_changesets(
        &self,
        after: Option<leep_core::ChangesetId>,
        limit: usize,
    ) -> leep_core::Result<Vec<leep_core::ChangesetId>> {
        self.inner.list_changesets(after, limit).await
    }
    async fn get_ref(&self, name: &str) -> leep_core::Result<Option<leep_core::ChangesetId>> {
        self.inner.get_ref(name).await
    }
    async fn cas_ref_logged(
        &self,
        name: &str,
        expected: Option<leep_core::ChangesetId>,
        new: Option<leep_core::ChangesetId>,
        ctx: &RefUpdateContext,
    ) -> leep_core::Result<bool> {
        self.inner.cas_ref_logged(name, expected, new, ctx).await
    }
    async fn ref_log(
        &self,
        name: Option<&str>,
        before_seq: Option<u64>,
        limit: usize,
    ) -> leep_core::Result<Vec<leep_core::RefLogEntry>> {
        self.inner.ref_log(name, before_seq, limit).await
    }
    async fn list_refs(
        &self,
    ) -> leep_core::Result<std::collections::BTreeMap<String, leep_core::ChangesetId>> {
        self.inner.list_refs().await
    }
    async fn get_derived(&self, kind: &str, key: &Hash) -> leep_core::Result<Option<Bytes>> {
        self.inner.get_derived(kind, key).await
    }
    async fn put_derived(&self, kind: &str, key: &Hash, value: Bytes) -> leep_core::Result<()> {
        if kind == leep_core::squash_of::SQUASH_HELD_COMPLETE_KIND {
            let gate = self.gate.lock().unwrap().take();
            if let Some((paused, resume)) = gate {
                let _ = paused.send(());
                let _ = resume.await;
            }
        }
        self.inner.put_derived(kind, key, value).await
    }
    async fn cas_derived(
        &self,
        kind: &str,
        key: &Hash,
        expected: Option<&[u8]>,
        new: Bytes,
    ) -> leep_core::Result<bool> {
        self.inner.cas_derived(kind, key, expected, new).await
    }
    async fn list_derived(
        &self,
        kind: &str,
        after: Option<Hash>,
        limit: usize,
    ) -> leep_core::Result<Vec<(Hash, Bytes)>> {
        self.inner.list_derived(kind, after, limit).await
    }
    async fn delete_derived_keys(&self, kinds: &[&str], keys: &[Hash]) -> leep_core::Result<u64> {
        self.inner.delete_derived_keys(kinds, keys).await
    }
}

/// When a starting server's marking meets a restore of a snapshot whose
/// squash has a `squash-of-v1` row but no `squash-held-v1` entries (a store
/// from before them).
#[derive(Clone, Copy, Debug)]
enum Meet {
    /// The marking starts while the restore is held between its check and
    /// its commit.
    StartsDuring,
    /// The marking found the store empty before the restore began, and
    /// writes the marker while the restore is held.
    MarksDuring,
}

/// If the store has the marker afterwards, the restored squash has its
/// entries (ADR 0129, amendment of 2026-12-25, "Restore").
async fn a_server_starting_during_a_restore(src_url: &str, dest_url: &str, meet: Meet) {
    use leep_core::squash_of::{SquashHeld, SquashOf, SQUASH_HELD_KIND, SQUASH_OF_KIND};
    use tokio::sync::oneshot;

    let dir = tempfile::tempdir().unwrap();
    let src = open_meta_store(src_url).await.unwrap();
    let held = src.put_changeset(&cs(1)).await.unwrap();
    let squash = src.put_changeset(&cs(2)).await.unwrap();
    assert!(src.cas_ref("main", None, Some(squash)).await.unwrap());
    let row = SquashOf {
        tip: held,
        holds: vec![held],
    };
    src.put_derived(SQUASH_OF_KIND, &squash.0, Bytes::from(row.encode()))
        .await
        .unwrap();
    let snap = dir.path().join("snap.db");
    export_snapshot(src_url, &snap).await.unwrap();

    // The destination exists, migrated, before either starts.
    let dest = open_meta_store(dest_url).await.unwrap();
    let (paused_tx, paused) = oneshot::channel();
    let (resume, resume_rx) = oneshot::channel();
    let gate = match meet {
        Meet::StartsDuring => None,
        Meet::MarksDuring => Some((paused_tx, resume_rx)),
    };
    let meta: Arc<dyn MetaStore> = Arc::new(PauseAtMarker {
        inner: dest.clone(),
        gate: std::sync::Mutex::new(gate),
    });
    let repo = leep_derive::Repo::new(Arc::new(leep_core::memory::MemoryBlobStore::new()), meta);
    let mark = |repo: leep_derive::Repo| {
        tokio::spawn(async move { repo.mark_new_store_squash_held().await })
    };
    let restore = |held_rx| {
        let (snap, url) = (snap.clone(), dest_url.to_string());
        let task =
            tokio::spawn(
                async move { import_snapshot(&snap, &url, false, SchemaMode::Migrate).await },
            );
        (task, held_rx)
    };

    let (marking, restoring, go) = match meet {
        Meet::StartsDuring => {
            let (held_rx, go) = hold::set(dest_url);
            let (restoring, held_rx) = restore(held_rx);
            held_rx.await.unwrap();
            (mark(repo), restoring, go)
        }
        Meet::MarksDuring => {
            let marking = mark(repo);
            paused.await.unwrap();
            let (held_rx, go) = hold::set(dest_url);
            let (restoring, held_rx) = restore(held_rx);
            held_rx.await.unwrap();
            let _ = resume.send(());
            (marking, restoring, go)
        }
    };
    // Long enough for the marking to finish if nothing holds it back.
    tokio::time::sleep(std::time::Duration::from_millis(500)).await;
    go.send(()).unwrap();
    restoring.await.unwrap().unwrap();
    // A lock or statement timeout would end the marking with an error and
    // the store unmarked, which is safe; the test stores set none.
    let marked = marking.await.unwrap().unwrap();

    let entry = dest.get_derived(SQUASH_HELD_KIND, &held.0).await.unwrap();
    let squashes = entry.map(|b| SquashHeld::decode(&b).unwrap().squashes);
    if has_marker(&*dest).await {
        assert_eq!(
            squashes,
            Some(vec![squash]),
            "{meet:?}: the store is marked ({marked:?}) but the restored squash has no entries"
        );
    }
    match meet {
        // Postgres: the restore's lock makes the marking's reads wait, so it
        // sees the restored store. SQLite: the reads go on, the marker
        // waits for the commit, and the second pass indexes the squash.
        Meet::StartsDuring => assert!(
            matches!(
                marked,
                leep_derive::NewStoreMark::NotNew | leep_derive::NewStoreMark::Set
            ),
            "{marked:?}"
        ),
        // The marker waits for the commit on both.
        Meet::MarksDuring => {
            assert_eq!(marked, leep_derive::NewStoreMark::Set);
            assert!(has_marker(&*dest).await);
        }
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn sqlite_a_server_starting_during_a_restore() {
    for meet in [Meet::StartsDuring, Meet::MarksDuring] {
        let dir = tempfile::tempdir().unwrap();
        a_server_starting_during_a_restore(
            &sqlite_url(dir.path(), "src.db"),
            &sqlite_url(dir.path(), "dest.db"),
            meet,
        )
        .await;
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn postgres_a_server_starting_during_a_restore() {
    for (i, meet) in [Meet::StartsDuring, Meet::MarksDuring]
        .into_iter()
        .enumerate()
    {
        let Some(a) = TestDb::create(&format!("leep_test_snap_race_a{i}")) else {
            return;
        };
        let b = TestDb::create(&format!("leep_test_snap_race_b{i}")).unwrap();
        a_server_starting_during_a_restore(&a.url, &b.url, meet).await;
    }
}
