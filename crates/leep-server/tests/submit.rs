//! `POST /v1/submit` (ADR 0150): a small change's files, changeset and land
//! in one request answer and leave behind what the three requests would,
//! refusals say what was stored, and a failure between the steps leaves
//! only what a retry builds on.

use std::collections::BTreeMap;
use std::sync::Arc;
use std::time::Duration;

use axum::body::Body;
use axum::http::{header, Method, Request, StatusCode};
use axum::Router;
use http_body_util::BodyExt;
use leep_core::api::{
    ErrorResponse, LandRequest, LandResponse, SubmitLand, SubmitResponse, SubmitStored,
    MAX_SUBMIT_BYTES,
};
use leep_core::memory::{MemoryBlobStore, MemoryMetaStore};
use leep_core::submit::Parts;
use leep_core::{
    BlobStore, Changeset, ChangesetId, FileChange, FileKind, Hash, LandId, MetaStore, RepoPath,
};
use leep_derive::{LandPolicy, Repo};
use leep_meta::pg_test::TestSchema;
use leep_meta::{PostgresMetaStore, SqliteMetaStore};
use leep_server::auth::{hash_token, Auth};
use leep_server::limits::{Defaults, Limiter, ManualClock};
use leep_testkit::{Fault, FaultPlan, FaultyBlobStore, FaultyMetaStore, Op};
use tokio::sync::{Notify, Semaphore};
use tower::ServiceExt;

const WRITE: &str = "write-token-for-tests";
const READ: &str = "read-token-for-tests";
const SCOPED: &str = "scoped-token-for-tests";

/// Memory stores that a rig can wrap again: a restarted server's.
#[derive(Clone)]
struct Stores {
    blobs: Arc<dyn BlobStore>,
    meta: Arc<dyn MetaStore>,
}

impl Stores {
    fn memory() -> Stores {
        Stores {
            blobs: Arc::new(MemoryBlobStore::new()),
            meta: Arc::new(MemoryMetaStore::new()),
        }
    }

    fn app(&self) -> Router {
        leep_server::router(self.repo())
    }

    fn repo(&self) -> Repo {
        Repo::new(self.blobs.clone(), self.meta.clone())
    }

    /// A server whose stores fail as `plan` says.
    fn failing(&self, plan: &Arc<FaultPlan>) -> Router {
        leep_server::router(Repo::new(
            Arc::new(FaultyBlobStore::new(self.blobs.clone(), plan.clone())),
            Arc::new(FaultyMetaStore::new(self.meta.clone(), plan.clone())),
        ))
    }

    async fn head(&self) -> Option<ChangesetId> {
        self.meta.get_ref("main").await.unwrap()
    }

    async fn moves(&self) -> usize {
        self.meta
            .ref_log(Some("main"), None, 1000)
            .await
            .unwrap()
            .len()
    }

    async fn has_blob(&self, data: &str) -> bool {
        let h = Hash::of_blob(data.as_bytes());
        self.blobs.get(&h).await.unwrap().is_some()
    }

    async fn has(&self, id: ChangesetId) -> bool {
        self.meta.get_changeset(&id).await.unwrap().is_some()
    }
}

struct Reply {
    status: StatusCode,
    headers: header::HeaderMap,
    body: Vec<u8>,
}

impl Reply {
    #[track_caller]
    fn ok(&self) -> SubmitResponse {
        let text = String::from_utf8_lossy(&self.body);
        assert_eq!(self.status, StatusCode::OK, "{text}");
        serde_json::from_slice(&self.body).unwrap()
    }

    /// The refusal, and what it says was stored.
    #[track_caller]
    fn refused(&self, status: StatusCode) -> (ErrorResponse, Option<SubmitStored>) {
        let text = String::from_utf8_lossy(&self.body);
        assert_eq!(self.status, status, "{text}");
        let v: serde_json::Value = serde_json::from_slice(&self.body).unwrap();
        let stored = v
            .get("submitted")
            .map(|s| serde_json::from_value(s.clone()).unwrap());
        (serde_json::from_value(v).unwrap(), stored)
    }
}

async fn post(app: &Router, uri: &str, ty: &str, token: Option<&str>, body: Vec<u8>) -> Reply {
    let mut b = Request::builder()
        .method(Method::POST)
        .uri(uri)
        .header(header::CONTENT_TYPE, ty);
    if let Some(t) = token {
        b = b.header(header::AUTHORIZATION, format!("Bearer {t}"));
    }
    let resp = app
        .clone()
        .oneshot(b.body(Body::from(body)).unwrap())
        .await
        .unwrap();
    let (parts, body) = resp.into_parts();
    Reply {
        status: parts.status,
        headers: parts.headers,
        body: body.collect().await.unwrap().to_bytes().to_vec(),
    }
}

async fn submit(app: &Router, token: Option<&str>, body: Vec<u8>) -> Reply {
    post(app, "/v1/submit", "application/octet-stream", token, body).await
}

/// `path` set to `text`, on `parent`.
fn change(parent: Option<ChangesetId>, path: &str, text: &str) -> Changeset {
    Changeset {
        parents: parent.into_iter().collect(),
        author: "agent".into(),
        timestamp: 1,
        message: format!("{path}: {text}"),
        changes: BTreeMap::from([(
            RepoPath::new(path).unwrap(),
            FileChange::Modify {
                content: Hash::of_blob(text.as_bytes()),
                kind: FileKind::Regular,
                size: text.len() as u64,
            },
        )]),
        extra: BTreeMap::new(),
    }
}

fn files(texts: &[&str]) -> Vec<u8> {
    let mut e = leep_core::blob_batch::Encoder::new();
    for t in texts {
        e.blob(&Hash::of_blob(t.as_bytes()), t.as_bytes());
    }
    e.finish()
}

fn onto(cs: &Changeset, target: &str, id: Option<u8>) -> SubmitLand {
    SubmitLand {
        land: LandRequest {
            changeset: cs.id(),
            target_ref: target.into(),
            create: None,
            land_id: id.map(|b| LandId::from_bytes(&[b; 32]).unwrap()),
        },
        stop_on_notices: false,
    }
}

fn body(cs: &Changeset, land: Option<&SubmitLand>, files: &[u8]) -> Vec<u8> {
    let land = land.map(|l| serde_json::to_vec(l).unwrap());
    leep_core::submit::encode(&Parts {
        changeset: &serde_json::to_vec(cs).unwrap(),
        land: land.as_deref(),
        files,
    })
    .unwrap()
}

#[track_caller]
fn landed(r: &SubmitResponse) -> ChangesetId {
    match &r.land.as_ref().expect("a land's answer").answer {
        LandResponse::Landed { landed, .. } => *landed,
        other => panic!("{other:?}"),
    }
}

/// Land, land again under the same id, conflict, and store without landing.
async fn lands_on(s: Stores) {
    let app = s.app();
    let first = change(None, "a", "one");
    let sent = body(
        &first,
        Some(&onto(&first, "main", Some(1))),
        &files(&["one"]),
    );
    let r = submit(&app, None, sent.clone()).await.ok();
    assert_eq!(r.stored.changeset, Some(first.id()));
    assert_eq!((r.stored.files, r.stopped), (1, false));
    let head = landed(&r);
    assert_eq!(s.head().await, Some(head));
    assert!(s.has_blob("one").await);

    // The same request again, on another server: the first one's answer.
    let again = submit(&s.app(), None, sent).await.ok();
    assert_eq!(landed(&again), head);
    assert_eq!(s.moves().await, 1, "landed once");

    // Two changes from one base: the second is rebased, a third conflicts.
    let b = change(Some(head), "b", "two");
    let c = change(Some(head), "c", "three");
    let clash = change(Some(head), "b", "other");
    for (cs, text) in [(&b, "two"), (&c, "three")] {
        let r = submit(
            &app,
            None,
            body(cs, Some(&onto(cs, "main", None)), &files(&[text])),
        )
        .await;
        landed(&r.ok());
    }
    let r = submit(
        &app,
        None,
        body(
            &clash,
            Some(&onto(&clash, "main", None)),
            &files(&["other"]),
        ),
    )
    .await
    .ok();
    // The answer a land of the stored changeset gives.
    let separate = post(
        &app,
        "/v1/land",
        "application/json",
        None,
        serde_json::to_vec(&onto(&clash, "main", None).land).unwrap(),
    )
    .await;
    assert_eq!(separate.status, StatusCode::OK);
    let got: serde_json::Value =
        serde_json::from_slice::<serde_json::Value>(&serde_json::to_vec(&r).unwrap()).unwrap();
    let want: serde_json::Value = serde_json::from_slice(&separate.body).unwrap();
    assert_eq!(got["land"], want);
    assert_eq!(want["status"], "conflicts");
    assert_eq!(s.moves().await, 3);

    // No land part: stored, and nothing moves. Files may be left out when
    // the server has them.
    let kept = change(s.head().await, "d", "two");
    let r = submit(&app, None, body(&kept, None, &files(&[])))
        .await
        .ok();
    assert_eq!((r.stored.changeset, r.stored.files), (Some(kept.id()), 0));
    assert_eq!((r.land, r.stopped), (None, false));
    assert!(s.has(kept.id()).await);
    assert_eq!(s.moves().await, 3);
}

#[tokio::test]
async fn lands_on_memory() {
    lands_on(Stores::memory()).await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn lands_on_sqlite() {
    let dir = tempfile::tempdir().unwrap();
    let url = format!("sqlite://{}?mode=rwc", dir.path().join("m.db").display());
    lands_on(Stores {
        blobs: Arc::new(leep_store::FsBlobStore::new(dir.path().join("blobs"))),
        meta: Arc::new(SqliteMetaStore::connect(&url).await.unwrap()),
    })
    .await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn lands_on_postgres() {
    let Some(guard) = TestSchema::create("leep_test_submit") else {
        return;
    };
    let dir = tempfile::tempdir().unwrap();
    let meta = PostgresMetaStore::connect_with_schema(&guard.url, &guard.name)
        .await
        .unwrap();
    lands_on(Stores {
        blobs: Arc::new(leep_store::FsBlobStore::new(dir.path())),
        meta: Arc::new(meta),
    })
    .await;
}

/// What is wrong with the request itself is refused before anything is
/// stored, and says nothing of what was.
#[tokio::test]
async fn a_bad_request_stores_nothing() {
    let s = Stores::memory();
    let app = s.app();
    let cs = change(None, "a", "one");
    let other = change(None, "a", "else");
    let land = onto(&cs, "main", None);
    let mut wrong_bytes = leep_core::blob_batch::Encoder::new();
    wrong_bytes.blob(&Hash::of_blob(b"one"), b"not one");
    let cut = body(&cs, Some(&land), &files(&["one"]));
    let bad = [
        (
            "another changeset",
            body(&cs, Some(&onto(&other, "main", None)), &files(&["one"])),
        ),
        (
            "a file no path names",
            body(&cs, Some(&land), &files(&["one", "stowaway"])),
        ),
        (
            "bytes of another hash",
            body(&cs, Some(&land), &wrong_bytes.finish()),
        ),
        ("a cut body", cut[..cut.len() - 1].to_vec()),
        ("no body", vec![]),
        ("not a changeset", {
            let parts = Parts {
                changeset: b"{}",
                land: None,
                files: &files(&[]),
            };
            leep_core::submit::encode(&parts).unwrap()
        }),
    ];
    for (what, sent) in bad {
        let (_, stored) = submit(&app, None, sent)
            .await
            .refused(StatusCode::BAD_REQUEST);
        assert_eq!(stored, None, "{what}");
        for text in ["one", "stowaway", "not one"] {
            assert!(!s.has_blob(text).await, "{what}: {text} stored");
        }
        assert!(!s.has(cs.id()).await, "{what}");
        assert_eq!(s.head().await, None, "{what}");
    }
    // A JSON post from a page is not taken for one.
    let sent = body(&cs, Some(&land), &files(&["one"]));
    let r = post(&app, "/v1/submit", "application/json", None, sent).await;
    assert_eq!(r.status, StatusCode::UNSUPPORTED_MEDIA_TYPE);
    assert!(!s.has_blob("one").await);
}

#[tokio::test]
async fn a_body_over_the_cap_is_a_413() {
    let s = Stores::memory();
    let app = s.app();
    let big = "x".repeat(MAX_SUBMIT_BYTES as usize);
    let cs = change(None, "a", &big);
    let r = submit(&app, None, body(&cs, None, &files(&[&big]))).await;
    let (e, stored) = r.refused(StatusCode::PAYLOAD_TOO_LARGE);
    assert_eq!((e.code.as_deref(), stored), (Some("too_large"), None));
    assert!(!s.has_blob(&big).await);
}

/// A refused land says what is stored, and a retry need not send it again.
#[tokio::test]
async fn a_refused_land_names_what_was_stored() {
    let s = Stores::memory();
    let app = s.app();
    let cs = change(None, "a", "one");
    let mut land = onto(&cs, "main", Some(7));
    land.land.create = Some(false);
    let r = submit(&app, None, body(&cs, Some(&land), &files(&["one"]))).await;
    let (e, stored) = r.refused(StatusCode::NOT_FOUND);
    assert_eq!(e.code.as_deref(), Some("ref_missing"));
    let stored = stored.unwrap();
    assert_eq!((stored.files, stored.changeset), (1, Some(cs.id())));
    assert_eq!(s.head().await, None);

    // The land alone finishes it.
    land.land.create = Some(true);
    let r = post(
        &app,
        "/v1/land",
        "application/json",
        None,
        serde_json::to_vec(&land.land).unwrap(),
    )
    .await;
    assert_eq!(r.status, StatusCode::OK);
    assert_eq!(s.head().await, Some(cs.id()));

    // A land id already used for something else keeps its own refusal too.
    let next = change(Some(cs.id()), "b", "two");
    let r = submit(
        &app,
        None,
        body(&next, Some(&onto(&next, "main", Some(7))), &files(&["two"])),
    )
    .await;
    let status = r.status;
    let (e, stored) = r.refused(status);
    assert_eq!(e.code.as_deref(), Some("land_id_reused"));
    assert_eq!(e.land.unwrap().changeset, cs.id());
    assert_eq!(stored.unwrap().changeset, Some(next.id()));
    assert_eq!(s.head().await, Some(cs.id()));
}

fn auth() -> Auth {
    Auth::parse(
        &serde_json::json!({ "tokens": [
            { "name": "viewer", "role": "read", "hash": hash_token(READ) },
            { "name": "agent", "role": "write", "hash": hash_token(WRITE) },
            { "name": "lead", "role": "write", "hash": hash_token(SCOPED),
              "refs": ["review/lead-*"], "paths": ["src"] },
        ]})
        .to_string(),
    )
    .unwrap()
}

/// A token can do here what it can do with the separate requests, no more.
#[tokio::test]
async fn scopes_hold() {
    let s = Stores::memory();
    let app = leep_server::router_with_auth(s.repo(), 1 << 20, Some(auth()));
    let cs = change(None, "src/a", "one");
    let sent = body(&cs, Some(&onto(&cs, "main", None)), &files(&["one"]));
    let none = submit(&app, None, sent.clone()).await;
    assert_eq!(none.status, StatusCode::UNAUTHORIZED);
    // A read token, and a ref outside the token's: refused before storing.
    for token in [READ, SCOPED] {
        let r = submit(&app, Some(token), sent.clone()).await;
        let (_, stored) = r.refused(StatusCode::FORBIDDEN);
        assert_eq!(stored, None, "{token}");
        assert!(!s.has_blob("one").await, "{token}");
        assert!(!s.has(cs.id()).await, "{token}");
    }
    // A path outside the token's: anyone may store a changeset, and the
    // land refuses it, as it does on its own.
    let outside = change(None, "lib/a", "two");
    let land = onto(&outside, "review/lead-1", None);
    let sent = body(&outside, Some(&land), &files(&["two"]));
    let (e, stored) = submit(&app, Some(SCOPED), sent)
        .await
        .refused(StatusCode::FORBIDDEN);
    assert_eq!(e.code.as_deref(), Some("out_of_scope"));
    assert_eq!(stored.unwrap().changeset, Some(outside.id()));
    let alone = serde_json::to_vec(&land.land).unwrap();
    let r = post(&app, "/v1/land", "application/json", Some(SCOPED), alone).await;
    assert_eq!(r.refused(StatusCode::FORBIDDEN).0.error, e.error);
    assert_eq!(s.meta.get_ref("review/lead-1").await.unwrap(), None);
    // Inside both, it lands.
    let land = onto(&cs, "review/lead-1", None);
    let r = submit(&app, Some(SCOPED), body(&cs, Some(&land), &files(&["one"]))).await;
    landed(&r.ok());
    assert_eq!(s.head().await, None);
}

/// A submit counts as the three requests it stands for: over time a token
/// cannot land faster here than it could before, whatever its burst. One
/// token is enough to go, so a bucket that others keep near empty does not
/// hold a submit back for good.
#[tokio::test]
async fn a_submit_spends_three_writes() {
    // Burst, submits that go at once, seconds until the next one may.
    for (burst, at_once, wait) in [(7, 3, 3), (3, 1, 1), (1, 1, 3)] {
        spends_three_writes(burst, at_once, wait).await;
    }
}

async fn spends_three_writes(burst: u32, at_once: u32, wait: u64) {
    let s = Stores::memory();
    let tokens = Auth::parse(
        &serde_json::json!({ "tokens": [{ "name": "agent", "role": "write",
            "hash": hash_token(WRITE), "rate": 1, "burst": burst }] })
        .to_string(),
    )
    .unwrap();
    let clock = Arc::new(ManualClock::new());
    let limiter = Limiter::with_clock(Some(&tokens), &Defaults::default(), clock.clone())
        .unwrap()
        .map(Arc::new);
    let app = leep_server::router_with_limits(
        s.repo(),
        1 << 20,
        Some(tokens),
        None,
        None,
        Duration::from_secs(60),
        limiter,
    );
    let send = |n: u32| {
        let app = app.clone();
        async move {
            let cs = change(None, &format!("f{n}"), "x");
            submit(&app, Some(WRITE), body(&cs, None, &files(&["x"]))).await
        }
    };
    for n in 0..at_once {
        assert_eq!(send(n).await.status, StatusCode::OK, "burst {burst}");
    }
    let r = send(at_once).await;
    assert_eq!(r.status, StatusCode::TOO_MANY_REQUESTS, "burst {burst}");
    assert_eq!(r.headers[header::RETRY_AFTER], wait.to_string().as_str());
    clock.advance(Duration::from_secs(wait));
    assert_eq!(send(at_once).await.status, StatusCode::OK, "burst {burst}");
    // From here on, as often as it may: one in three seconds.
    let mut went = 0;
    for n in 0..30 {
        clock.advance(Duration::from_secs(1));
        went += u32::from(send(100 + n).await.status == StatusCode::OK);
    }
    assert_eq!(went, 10, "burst {burst}");
}

/// Lands wait here until told to go on.
struct Waits {
    here: Notify,
    go: Semaphore,
}

#[async_trait::async_trait]
impl LandPolicy for Waits {
    fn applies_to(&self, _: &str) -> bool {
        true
    }

    async fn check_land(
        &self,
        _: &Repo,
        _: &str,
        _: Option<ChangesetId>,
        _: &[ChangesetId],
    ) -> leep_core::Result<()> {
        self.here.notify_one();
        let _closed = self.go.acquire().await;
        Ok(())
    }
}

const KIB: usize = 1024;

/// A server over `s` whose lands wait, once they have read the ref, until
/// `go` is closed. Its body budget fits one body at a time (of no stated
/// length, so counted as the cap).
fn waiting(s: &Stores) -> (Router, Arc<Waits>) {
    let waits = Arc::new(Waits {
        here: Notify::new(),
        go: Semaphore::new(0),
    });
    let policy: Arc<dyn LandPolicy> = waits.clone();
    let config = leep_server::reload::RuntimeConfig::fixed(None, None, None, None, Some(policy));
    let app = leep_server::router_with_body_limits(
        s.repo(),
        1 << 20,
        leep_server::limits::BodyLimits {
            max_blob_bytes: 64 * KIB,
            max_json_bytes: 64 * KIB,
            max_inflight_bytes: 64 * KIB,
        },
        Duration::from_secs(60),
        leep_server::reload::ConfigHandle::fixed(config),
        leep_server::ReadyOptions::default(),
    );
    (app, waits)
}

/// While its land waits, a submit holds none of the in-flight byte budget:
/// its body is gone.
#[tokio::test]
async fn a_waiting_land_gives_the_body_budget_back() {
    let s = Stores::memory();
    let (app, waits) = waiting(&s);
    let big = "x".repeat(20 * KIB);
    let cs = change(None, "a", &big);
    let sent = body(&cs, Some(&onto(&cs, "main", None)), &files(&[&big]));
    let mut first = tokio::spawn({
        let app = app.clone();
        async move { submit(&app, None, sent).await }
    });
    tokio::select! {
        _ = waits.here.notified() => {}
        r = &mut first => panic!("it did not wait: {:?}", r.unwrap().ok()),
    }
    let other = "y".repeat(20 * KIB);
    let next = change(None, "b", &other);
    let r = submit(&app, None, body(&next, None, &files(&[&other]))).await;
    assert_eq!(r.ok().stored.changeset, Some(next.id()));
    assert_eq!(s.head().await, None, "the first still waits");
    waits.go.close();
    assert_eq!(landed(&first.await.unwrap().ok()), cs.id());
}

/// The server failing, or dying, after each step: what is there is only
/// what the steps before it made durable, the answer says so when there is
/// one, and the same request on a new server finishes the land once.
#[tokio::test]
async fn a_failure_between_the_steps_leaves_what_a_retry_builds_on() {
    // The call that fails, and whether its work was done anyway.
    let steps = [
        (Op::Put, Fault::Fail),
        (Op::PutChangeset, Fault::Fail),
        (Op::PutChangeset, Fault::FailAfter),
        (Op::CasRef, Fault::Fail),
        (Op::CasRef, Fault::FailAfter),
    ];
    for (op, fault) in steps {
        let s = Stores::memory();
        let base = change(None, "base", "base");
        let r = submit(
            &s.app(),
            None,
            body(&base, Some(&onto(&base, "main", None)), &files(&["base"])),
        )
        .await;
        landed(&r.ok());
        let cs = change(Some(base.id()), "a", "one");
        let sent = body(&cs, Some(&onto(&cs, "main", Some(9))), &files(&["one"]));
        let plan = FaultPlan::new(1);
        plan.rate(&[op], 1000, fault);
        let r = submit(&s.failing(&plan), None, sent.clone()).await;
        let what = format!("{op:?} {fault:?}");
        // A swap that was made and reported lost may be read back and
        // answered; every other failure is one.
        if !(op == Op::CasRef && r.status == StatusCode::OK) {
            assert!(r.status.is_server_error(), "{what}: {}", r.status);
            let (_, stored) = r.refused(r.status);
            match op {
                Op::Put => assert_eq!(stored, None, "{what}"),
                Op::PutChangeset => {
                    let stored = stored.unwrap();
                    assert_eq!((stored.files, stored.changeset), (1, None), "{what}");
                }
                _ => assert_eq!(stored.unwrap().changeset, Some(cs.id()), "{what}"),
            }
        }
        // Never a changeset without its files, or a ref at a changeset that
        // is not there.
        if s.has(cs.id()).await {
            assert!(s.has_blob("one").await, "{what}");
        }
        let head = s.head().await.unwrap();
        assert!(s.has(head).await, "{what}");
        if op != Op::CasRef {
            assert_eq!(head, base.id(), "{what}");
        }
        let again = submit(&s.app(), None, sent).await.ok();
        assert_eq!(landed(&again), cs.id(), "{what}");
        assert_eq!(s.head().await, Some(cs.id()), "{what}");
        assert_eq!(s.moves().await, 2, "{what}: landed once");
    }
}

/// A client that goes away while its land waits: the steps before it stand,
/// and the same request again lands once.
#[tokio::test]
async fn a_dropped_submit_can_be_sent_again() {
    let s = Stores::memory();
    let cs = change(None, "a", "one");
    let sent = body(&cs, Some(&onto(&cs, "main", Some(3))), &files(&["one"]));
    let (app, waits) = waiting(&s);
    tokio::select! {
        _ = waits.here.notified() => {}
        r = submit(&app, None, sent.clone()) => panic!("it did not wait: {:?}", r.ok()),
    }
    // Dropped by now, its land between reading the ref and moving it.
    assert!(s.has(cs.id()).await && s.has_blob("one").await);
    assert_eq!(s.head().await, None);
    let again = submit(&s.app(), None, sent).await.ok();
    assert_eq!(landed(&again), cs.id());
    // The server takes a ref's lands in turn, so once a later one is
    // answered the dropped one is over.
    waits.go.close();
    let next = change(Some(cs.id()), "b", "two");
    let land = onto(&next, "main", None);
    let r = submit(&app, None, body(&next, Some(&land), &files(&["two"]))).await;
    assert_eq!(landed(&r.ok()), next.id());
    assert_eq!(s.head().await, Some(next.id()));
    assert_eq!(s.moves().await, 2, "each landed once");
}
