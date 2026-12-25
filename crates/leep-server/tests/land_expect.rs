//! A land that names the head it expects (ADR 0141), over HTTP: the route
//! and its header, the refusal's status, code and text, the order of
//! refusals, the land check, and what `POST /v1/land` does with the field.

use std::collections::BTreeMap;
use std::sync::Arc;
use std::time::Duration;

use axum::body::Body;
use axum::http::{header, HeaderMap, Method, Request, StatusCode};
use axum::Router;
use bytes::Bytes;
use http_body_util::BodyExt;
use leep_core::api::{
    LandAnswer, LandResponse, ReadyResponse, FEATURE_LAND_EXPECT, LAND_EXPECT_HEADER,
};
use leep_core::memory::{MemoryBlobStore, MemoryMetaStore};
use leep_core::{Changeset, ChangesetId, FileChange, FileKind, LandId, RepoPath};
use leep_derive::Repo;
use leep_server::auth::{hash_token, Auth};
use leep_server::reload::{ConfigHandle, ReloadSources};
use serde_json::{json, Value};
use tower::ServiceExt;

const WRITE: &str = "write-token-for-tests";
const SCOPED: &str = "scoped-token-for-tests";

fn repo() -> Repo {
    Repo::new(
        Arc::new(MemoryBlobStore::new()),
        Arc::new(MemoryMetaStore::new()),
    )
}

fn auth() -> Auth {
    Auth::parse(
        &json!({ "tokens": [
            { "name": "agent", "role": "write", "hash": hash_token(WRITE) },
            { "name": "lead", "role": "write", "hash": hash_token(SCOPED),
              "refs": ["review/lead-*"] },
        ]})
        .to_string(),
    )
    .unwrap()
}

struct Reply {
    status: StatusCode,
    headers: HeaderMap,
    body: Vec<u8>,
}

impl Reply {
    fn json(&self) -> Value {
        serde_json::from_slice(&self.body).unwrap_or(Value::Null)
    }

    fn text(&self) -> String {
        String::from_utf8_lossy(&self.body).into_owned()
    }

    fn marked(&self) -> bool {
        self.headers.get(LAND_EXPECT_HEADER).is_some()
    }
}

async fn post(app: &Router, uri: &str, token: Option<&str>, body: Value) -> Reply {
    let mut b = Request::builder()
        .method(Method::POST)
        .uri(uri)
        .header(header::CONTENT_TYPE, "application/json");
    if let Some(t) = token {
        b = b.header(header::AUTHORIZATION, format!("Bearer {t}"));
    }
    let resp = app
        .clone()
        .oneshot(b.body(Body::from(body.to_string())).unwrap())
        .await
        .unwrap();
    let status = resp.status();
    let headers = resp.headers().clone();
    let body = resp
        .into_body()
        .collect()
        .await
        .unwrap()
        .to_bytes()
        .to_vec();
    Reply {
        status,
        headers,
        body,
    }
}

async fn commit(r: &Repo, parents: &[ChangesetId], path: &str, text: &str) -> ChangesetId {
    let content = r.blobs().put(Bytes::from(text.to_string())).await.unwrap();
    let change = FileChange::Modify {
        content,
        kind: FileKind::Regular,
        size: text.len() as u64,
    };
    r.create_changeset(Changeset {
        parents: parents.to_vec(),
        author: "t".into(),
        timestamp: 1,
        message: "m".into(),
        changes: BTreeMap::from([(RepoPath::new(path).unwrap(), change)]),
        extra: BTreeMap::new(),
    })
    .await
    .unwrap()
}

fn id(n: u8) -> String {
    LandId::from_bytes(&[n; 16]).unwrap().to_string()
}

fn body(cs: ChangesetId, target: &str, n: u8, expect: Value) -> Value {
    json!({ "changeset": cs, "target_ref": target, "land_id": id(n), "expect": expect })
}

/// `main` at `base`; `mine` changes `a` on it.
struct World {
    r: Repo,
    app: Router,
    base: ChangesetId,
    mine: ChangesetId,
}

async fn world() -> World {
    let r = repo();
    let base = commit(&r, &[], "b", "1\n").await;
    r.land(base, "main").await.unwrap();
    let mine = commit(&r, &[base], "a", "x\n").await;
    let app = leep_server::router_with_auth(r.clone(), 1 << 20, Some(auth()));
    World { r, app, base, mine }
}

fn other() -> ChangesetId {
    ChangesetId(leep_core::Hash::of_blob(b"elsewhere"))
}

/// The refusal: 409 `head_moved`, `retry: false`, naming what was sent and
/// never the ref's head.
fn assert_head_moved(reply: &Reply, head: ChangesetId) {
    assert_eq!(reply.status, StatusCode::CONFLICT, "{}", reply.text());
    let v = reply.json();
    assert_eq!(v["code"], "head_moved", "{v}");
    assert_eq!(v["retry"], false, "{v}");
    let text = reply.text();
    assert!(
        !text.contains(&head.to_string()[..12]),
        "names the head: {text}"
    );
    assert!(text.contains("nothing was done"), "{text}");
}

#[tokio::test]
async fn the_route_lands_on_the_expected_head_and_refuses_another() {
    let w = world().await;
    let stale = post(
        &w.app,
        "/v1/land/expect",
        Some(WRITE),
        body(w.mine, "main", 1, json!({ "head": other() })),
    )
    .await;
    assert_head_moved(&stale, w.base);
    assert!(stale.marked(), "the refusal carries the header");
    assert!(
        stale.text().contains(&other().to_string()),
        "{}",
        stale.text()
    );
    assert_eq!(w.r.meta().get_ref("main").await.unwrap(), Some(w.base));

    let ok = post(
        &w.app,
        "/v1/land/expect",
        Some(WRITE),
        body(w.mine, "main", 2, json!({ "head": w.base })),
    )
    .await;
    assert_eq!(ok.status, StatusCode::OK, "{}", ok.text());
    assert!(ok.marked());
    let a: LandAnswer = serde_json::from_slice(&ok.body).unwrap();
    assert!(matches!(a.answer, LandResponse::Landed { landed, .. } if landed == w.mine));

    // `absent` on an existing ref, and on a new one.
    let exists = post(
        &w.app,
        "/v1/land/expect",
        Some(WRITE),
        body(w.mine, "main", 3, json!("absent")),
    )
    .await;
    assert_head_moved(&exists, w.mine);
    let made = post(
        &w.app,
        "/v1/land/expect",
        Some(WRITE),
        body(w.mine, "review/new", 4, json!("absent")),
    )
    .await;
    assert_eq!(made.status, StatusCode::OK, "{}", made.text());
}

/// A compared land that moves nothing answers `landed` with a changeset
/// that is not on the expected head, but says `moved: false`; one that
/// moves the ref names a changeset on it and says `moved: true`, and so
/// does a resend answered from its record. The CLI tells a land compared
/// now from an earlier uncompared one by these (ADR 0141, the CLI).
#[tokio::test]
async fn a_compared_land_that_moves_nothing_says_so() {
    let w = world().await;
    let moved = post(
        &w.app,
        "/v1/land/expect",
        Some(WRITE),
        body(w.mine, "main", 1, json!({ "head": w.base })),
    )
    .await;
    assert_eq!(moved.status, StatusCode::OK, "{}", moved.text());
    assert_eq!(moved.json()["moved"], true, "{}", moved.text());
    let top = commit(&w.r, &[w.mine], "c", "y\n").await;
    w.r.land(top, "main").await.unwrap();

    // `base` and `mine` are in the head's history: nothing to move.
    for (cs, n) in [(w.base, 2), (w.mine, 3), (top, 4)] {
        let again = post(
            &w.app,
            "/v1/land/expect",
            Some(WRITE),
            body(cs, "main", n, json!({ "head": top })),
        )
        .await;
        assert_eq!(again.status, StatusCode::OK, "{}", again.text());
        let v = again.json();
        assert_eq!(v["landed"], json!(cs), "{v}");
        assert_eq!(v["moved"], false, "{v}");
    }
    assert_eq!(w.r.meta().get_ref("main").await.unwrap(), Some(top));

    // The first land's id again: answered from its record, which moved.
    let resent = post(
        &w.app,
        "/v1/land/expect",
        Some(WRITE),
        body(w.mine, "main", 1, json!({ "head": top })),
    )
    .await;
    assert_eq!(resent.status, StatusCode::OK, "{}", resent.text());
    assert_eq!(resent.json()["landed"], json!(w.mine));
    assert_eq!(resent.json()["moved"], true, "{}", resent.text());
}

/// Every answer of the route carries the header, a 404 for an unknown
/// changeset included; a 404 for a route the server does not have does
/// not, which is how a client and a follower tell an older server.
#[tokio::test]
async fn only_the_routes_own_answers_carry_the_header() {
    let w = world().await;
    let missing = ChangesetId(leep_core::Hash::of_blob(b"never stored"));
    let unknown_cs = post(
        &w.app,
        "/v1/land/expect",
        Some(WRITE),
        body(missing, "main", 1, json!({ "head": w.base })),
    )
    .await;
    assert_eq!(
        unknown_cs.status,
        StatusCode::NOT_FOUND,
        "{}",
        unknown_cs.text()
    );
    assert_eq!(unknown_cs.json()["code"], "not_found");
    assert!(unknown_cs.marked(), "the route's own 404");

    let unknown_route = post(
        &w.app,
        "/v1/land/expected",
        Some(WRITE),
        body(w.mine, "main", 2, json!({ "head": w.base })),
    )
    .await;
    assert_eq!(unknown_route.status, StatusCode::NOT_FOUND);
    assert_eq!(unknown_route.json()["code"], "not_found");
    assert!(!unknown_route.marked(), "an unknown route's 404");

    // An authentication failure on the route carries it too.
    let unauth = post(
        &w.app,
        "/v1/land/expect",
        None,
        body(w.mine, "main", 3, json!({ "head": w.base })),
    )
    .await;
    assert_eq!(unauth.status, StatusCode::UNAUTHORIZED);
    assert!(unauth.marked());
}

/// Both refusals of the host check on a server without authentication, a
/// foreign `Origin` and a `Host` outside the allow-list, are made inside
/// the router, so their 403s carry the header like the route's other
/// answers (ADR 0141).
#[tokio::test]
async fn the_host_checks_refusals_carry_the_header() {
    let r = repo();
    let base = commit(&r, &[], "b", "1\n").await;
    r.land(base, "main").await.unwrap();
    let mine = commit(&r, &[base], "a", "x\n").await;
    let open = leep_server::router_with_auth(r, 1 << 20, None);
    for (name, value) in [
        (header::ORIGIN, "https://elsewhere.example"),
        (header::HOST, "leep.elsewhere.example"),
    ] {
        let req = Request::builder()
            .method(Method::POST)
            .uri("/v1/land/expect")
            .header(header::CONTENT_TYPE, "application/json")
            .header(name.clone(), value)
            .body(Body::from(
                body(mine, "main", 1, json!({ "head": base })).to_string(),
            ))
            .unwrap();
        let resp = open.clone().oneshot(req).await.unwrap();
        assert_eq!(resp.status(), StatusCode::FORBIDDEN, "{name}");
        assert_eq!(
            resp.headers().get(LAND_EXPECT_HEADER).map(|v| v.as_bytes()),
            Some(&b"1"[..]),
            "{name}: the route header"
        );
    }
}

/// What the route refuses before anything is read.
#[tokio::test]
async fn the_route_refuses_what_cannot_be_checked() {
    let w = world().await;
    let cases = [
        // `expect` is required here.
        json!({ "changeset": w.mine, "target_ref": "main", "land_id": id(1) }),
        // ...and needs a land id.
        json!({ "changeset": w.mine, "target_ref": "main", "expect": { "head": w.base } }),
        // `"absent"` on a land that may not create the ref.
        json!({ "changeset": w.mine, "target_ref": "x", "land_id": id(2),
                "create": false, "expect": "absent" }),
        // `null` and other forms.
        json!({ "changeset": w.mine, "target_ref": "main", "land_id": id(3), "expect": null }),
        json!({ "changeset": w.mine, "target_ref": "main", "land_id": id(4), "expect": "none" }),
        json!({ "changeset": w.mine, "target_ref": "main", "land_id": id(5),
                "expect": { "head": null } }),
    ];
    for c in cases {
        let r = post(&w.app, "/v1/land/expect", Some(WRITE), c.clone()).await;
        assert_eq!(r.status, StatusCode::BAD_REQUEST, "{c}: {}", r.text());
        assert!(r.marked());
    }
    assert_eq!(w.r.meta().get_ref("main").await.unwrap(), Some(w.base));
}

/// A token that may not land on the ref is refused for that, never told
/// whether the head matches.
#[tokio::test]
async fn scope_is_refused_before_the_head_is_compared() {
    let w = world().await;
    for expect in [json!({ "head": other() }), json!({ "head": w.base })] {
        let r = post(
            &w.app,
            "/v1/land/expect",
            Some(SCOPED),
            body(w.mine, "main", 1, expect),
        )
        .await;
        assert_eq!(r.status, StatusCode::FORBIDDEN, "{}", r.text());
        assert!(!r.text().contains("expected"), "{}", r.text());
    }
}

/// A policy refusal (422) comes after the head: a stale land gets 409, a
/// current one the policy's 422.
#[tokio::test]
async fn the_head_is_compared_before_the_policy() {
    let dir = tempfile::tempdir().unwrap();
    let keys = dir.path().join("keys.json");
    let key = ed25519_dalek::SigningKey::from_bytes(&[1; 32]);
    let public_key = leep_core::signature::format_public_key(key.verifying_key().as_bytes());
    std::fs::write(
        &keys,
        json!({ "keys": [{ "name": "alice", "public_key": public_key }] }).to_string(),
    )
    .unwrap();
    let config = ConfigHandle::load(ReloadSources {
        require_signatures: vec!["main".into()],
        signing_keys_file: Some(keys),
        ..Default::default()
    })
    .unwrap();
    let r = repo();
    let base = commit(&r, &[], "b", "1\n").await;
    r.meta().cas_ref("main", None, Some(base)).await.unwrap();
    let mine = commit(&r, &[base], "a", "x\n").await;
    let app = leep_server::router_with_config(r.clone(), 1 << 20, Duration::from_secs(60), config);
    let stale = post(
        &app,
        "/v1/land/expect",
        None,
        body(mine, "main", 1, json!({ "head": other() })),
    )
    .await;
    assert_head_moved(&stale, base);
    let current = post(
        &app,
        "/v1/land/expect",
        None,
        body(mine, "main", 2, json!({ "head": base })),
    )
    .await;
    assert_eq!(
        current.status,
        StatusCode::UNPROCESSABLE_ENTITY,
        "{}",
        current.text()
    );
    assert_eq!(current.json()["code"], "not_signed");
}

/// A land check gives the same refusal, and says it compared the head.
#[tokio::test]
async fn a_land_check_compares_the_head_too() {
    let w = world().await;
    let stale = body(w.mine, "main", 1, json!({ "head": other() }));
    let checked = post(&w.app, "/v1/land/check", Some(WRITE), stale.clone()).await;
    assert_head_moved(&checked, w.base);
    let landed = post(&w.app, "/v1/land/expect", Some(WRITE), stale).await;
    let without_id = |mut v: serde_json::Value| {
        v.as_object_mut().unwrap().remove("request_id");
        v
    };
    assert_eq!(
        without_id(checked.json()),
        without_id(landed.json()),
        "the same refusal"
    );

    let current = body(w.mine, "main", 2, json!({ "head": w.base }));
    let ok = post(&w.app, "/v1/land/check", Some(WRITE), current).await;
    assert_eq!(ok.status, StatusCode::OK, "{}", ok.text());
    assert_eq!(ok.json()["expect_checked"], true);
    // Without `expect`, the answer says nothing about it.
    let plain = json!({ "changeset": w.mine, "target_ref": "main" });
    let ok = post(&w.app, "/v1/land/check", Some(WRITE), plain).await;
    assert!(ok.json().get("expect_checked").is_none(), "{}", ok.text());
    assert_eq!(w.r.meta().get_ref("main").await.unwrap(), Some(w.base));
}

/// `POST /v1/land` on this server honours `expect` too, from the same code;
/// clients send it only to the new route.
#[tokio::test]
async fn post_land_honours_expect() {
    let w = world().await;
    let stale = post(
        &w.app,
        "/v1/land",
        Some(WRITE),
        body(w.mine, "main", 1, json!({ "head": other() })),
    )
    .await;
    assert_head_moved(&stale, w.base);
    assert!(!stale.marked(), "only the new route carries the header");
}

#[tokio::test]
async fn ready_lists_the_feature() {
    let w = world().await;
    let resp = w
        .app
        .clone()
        .oneshot(Request::get("/v1/ready").body(Body::empty()).unwrap())
        .await
        .unwrap();
    let bytes = resp.into_body().collect().await.unwrap().to_bytes();
    let ready: ReadyResponse = serde_json::from_slice(&bytes).unwrap();
    assert!(ready.features.contains(&FEATURE_LAND_EXPECT.to_string()));
}

/// One server of a coordinated pair (ADR 0056), serving on `listener`.
async fn coordinated(
    listener: tokio::net::TcpListener,
    meta: Arc<dyn leep_core::MetaStore>,
    repo: Repo,
    holder: &str,
) -> Arc<leep_derive::land_coord::LandCoordinator> {
    use leep_derive::land_coord::{CoordinatorConfig, LandCoordinator};
    let addr = listener.local_addr().unwrap();
    let mut cfg = CoordinatorConfig::new(holder, format!("http://{addr}/"));
    cfg.forward_wait = Duration::from_secs(5);
    // Long, so a late renewal on a loaded machine never hands the lease
    // to the follower mid-test.
    cfg.ttl = Duration::from_secs(600);
    let coordinator = LandCoordinator::new(meta, cfg);
    coordinator.start();
    let repo = repo.with_land_coordinator(coordinator.clone());
    let policy = leep_server::coord::PeerPolicy {
        prefixes: vec!["http://127.0.0.1:".into()],
        ..Default::default()
    };
    let http = leep_server::coord::Coordination::new(policy, holder.into()).unwrap();
    let app = leep_server::coord::layer(leep_server::router(repo), http);
    tokio::spawn(leep_server::serve(listener, app, std::future::pending()));
    coordinator
}

async fn post_to(addr: std::net::SocketAddr, body: Value) -> (StatusCode, Value) {
    let resp = reqwest::Client::new()
        .post(format!("http://{addr}/v1/land/expect"))
        .header("content-type", "application/json")
        .body(body.to_string())
        .send()
        .await
        .unwrap();
    let status = StatusCode::from_u16(resp.status().as_u16()).unwrap();
    let v = serde_json::from_slice(&resp.bytes().await.unwrap()).unwrap_or(Value::Null);
    (status, v)
}

/// `expect` reaches the land on every path a request can take through a
/// server (ADR 0141): it travels in a task-local, so a land moved onto
/// another task before reading it would land unchecked. Uncoordinated
/// lands are covered above; here the lease holder batches one itself and
/// a follower forwards one, and each refuses a head that is not the ref's
/// and lands on the one that is.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn expect_is_compared_on_coordinated_and_forwarded_lands() {
    let origin = std::time::Instant::now();
    let clock = Arc::new(move || origin.elapsed().as_millis() as i64);
    let meta: Arc<dyn leep_core::MetaStore> =
        Arc::new(MemoryMetaStore::new().with_lease_clock(clock));
    let blobs = Arc::new(MemoryBlobStore::new());
    let r = Repo::new(blobs.clone(), meta.clone());
    let base = commit(&r, &[], "b", "1\n").await;
    r.land(base, "main").await.unwrap();
    let leader_l = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let follower_l = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let (leader_addr, follower_addr) = (
        leader_l.local_addr().unwrap(),
        follower_l.local_addr().unwrap(),
    );
    let leader = coordinated(leader_l, meta.clone(), r.clone(), "leader").await;
    let follower = coordinated(
        follower_l,
        meta.clone(),
        Repo::new(blobs, meta.clone()),
        "follower",
    )
    .await;

    // The leader batches it itself, taking the lease.
    let a = commit(&r, &[base], "a", "x\n").await;
    let (s, v) = post_to(leader_addr, body(a, "main", 1, json!({ "head": other() }))).await;
    assert_eq!(s, StatusCode::CONFLICT, "{v}");
    assert_eq!(v["code"], "head_moved", "{v}");
    assert_eq!(meta.get_ref("main").await.unwrap(), Some(base));
    let (s, v) = post_to(leader_addr, body(a, "main", 2, json!({ "head": base }))).await;
    assert_eq!(s, StatusCode::OK, "{v}");
    assert_eq!(leader.held_epoch("main"), Some(1));
    let head = meta.get_ref("main").await.unwrap().unwrap();

    // The follower forwards it to the leader.
    let b = commit(&r, &[base], "c", "y\n").await;
    let (s, v) = post_to(follower_addr, body(b, "main", 3, json!({ "head": base }))).await;
    assert_eq!(s, StatusCode::CONFLICT, "{v}");
    assert_eq!(v["code"], "head_moved", "{v}");
    assert_eq!(meta.get_ref("main").await.unwrap(), Some(head));
    let (s, v) = post_to(follower_addr, body(b, "main", 4, json!({ "head": head }))).await;
    assert_eq!(s, StatusCode::OK, "{v}");
    assert_eq!(follower.held_epoch("main"), None, "forwarded, not led");
    assert_ne!(meta.get_ref("main").await.unwrap(), Some(head));
}

fn with_metrics<F: std::future::Future<Output = ()>>(fut: F) -> String {
    let recorder = metrics_exporter_prometheus::PrometheusBuilder::new().build_recorder();
    let handle = recorder.handle();
    metrics::with_local_recorder(&recorder, || {
        tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap()
            .block_on(fut)
    });
    handle.render()
}

fn metric(text: &str, name: &str, part: &str) -> f64 {
    let line = text
        .lines()
        .find(|l| l.split(['{', ' ']).next() == Some(name) && l.contains(part))
        .unwrap_or_else(|| panic!("no {name} line with {part} in:\n{text}"));
    line.rsplit(' ').next().unwrap().parse().unwrap()
}

/// Each 503 `Leep-Refused: land-expect` a follower answers is counted once
/// in `leep_land_expect_refused_total`: `lease` when the holder's lease
/// does not list `land-expect` (nothing sent), `holder` when the holder
/// answered the route 404 without its header (ADR 0141).
#[test]
fn each_expect_refusal_is_counted_once_by_reason() {
    use leep_core::{LeaseClaim, LeaseKey, MetaStore};
    use leep_derive::land_coord::{
        CoordinatorConfig, LandCoordinator, LAND_FORWARD_PROTOCOL, LAND_LEASE_META,
    };
    let text = with_metrics(async {
        let older_l = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let older = format!("http://{}/", older_l.local_addr().unwrap());
        let older_app =
            Router::new().route("/v1/land", axum::routing::post(|| async { StatusCode::OK }));
        tokio::spawn(leep_server::serve(
            older_l,
            older_app,
            std::future::pending(),
        ));
        for (meta, address) in [
            ("", "http://127.0.0.1:1/"),
            (LAND_LEASE_META, older.as_str()),
        ] {
            let store: Arc<dyn MetaStore> = Arc::new(MemoryMetaStore::new());
            let mut cfg = CoordinatorConfig::new("follower", "http://127.0.0.1:2/");
            // Long, so the lease outlives any pause of a loaded machine.
            cfg.ttl = Duration::from_secs(600);
            store
                .acquire_lease(
                    &LeaseClaim {
                        key: &LeaseKey::land("main"),
                        holder: "leader",
                        address,
                        protocol: LAND_FORWARD_PROTOCOL,
                        meta,
                    },
                    cfg.timing(),
                )
                .await
                .unwrap();
            let r = Repo::new(Arc::new(MemoryBlobStore::new()), store.clone())
                .with_land_coordinator(LandCoordinator::new(store.clone(), cfg));
            let base = commit(&r, &[], "b", "1\n").await;
            assert!(store.cas_ref("main", None, Some(base)).await.unwrap());
            let mine = commit(&r, &[base], "a", "x\n").await;
            let policy = leep_server::coord::PeerPolicy {
                prefixes: vec!["http://127.0.0.1:".into()],
                ..Default::default()
            };
            let http = leep_server::coord::Coordination::new(policy, "follower".into()).unwrap();
            let app = leep_server::coord::layer(leep_server::router(r), http);
            let reply = post(
                &app,
                "/v1/land/expect",
                None,
                body(mine, "main", 1, json!({ "head": base })),
            )
            .await;
            assert_eq!(
                reply.status,
                StatusCode::SERVICE_UNAVAILABLE,
                "meta {meta:?}: {}",
                reply.text()
            );
            assert_eq!(
                reply.headers[leep_core::api::REFUSED_HEADER],
                leep_core::api::REFUSED_LAND_EXPECT
            );
            assert_eq!(store.get_ref("main").await.unwrap(), Some(base));
        }
    });
    let name = "leep_land_expect_refused_total";
    assert_eq!(metric(&text, name, "reason=\"lease\""), 1.0, "{text}");
    assert_eq!(metric(&text, name, "reason=\"holder\""), 1.0, "{text}");
}
