//! Per-principal request limits (ADR 0020), through the real router.
//! Rate tests drive a manual clock, so none of them sleeps.

use std::convert::Infallible;
use std::future::Future;
use std::net::SocketAddr;
use std::sync::Arc;
use std::time::Duration;

use axum::body::{Body, Bytes};
use axum::extract::ConnectInfo;
use axum::http::{header, Method, Request, StatusCode};
use axum::Router;
use http_body_util::BodyExt;
use leep_core::api::ErrorResponse;
use leep_core::memory::{MemoryBlobStore, MemoryMetaStore};
use leep_core::Hash;
use leep_derive::Repo;
use leep_server::auth::{generate, hash_token, Auth, Role};
use leep_server::limits::{Defaults, Limiter, ManualClock, Quota};
use metrics_exporter_prometheus::PrometheusBuilder;
use tokio::sync::mpsc;
use tower::ServiceExt;

const A: &str = "token-a-for-tests";
const B: &str = "token-b-for-tests";
const V: &str = "viewer-token-for-tests";

fn repo() -> Repo {
    Repo::new(
        Arc::new(MemoryBlobStore::new()),
        Arc::new(MemoryMetaStore::new()),
    )
}

/// Tokens `a` and `b` (write) and `viewer` (read), each entry extended with
/// the extra fields given for its name.
fn auth(extra: &[(&str, serde_json::Value)]) -> Auth {
    let mut tokens = vec![
        serde_json::json!({ "name": "a", "role": "write", "hash": hash_token(A) }),
        serde_json::json!({ "name": "b", "role": "write", "hash": hash_token(B) }),
        serde_json::json!({ "name": "viewer", "role": "read", "hash": hash_token(V) }),
    ];
    for t in &mut tokens {
        for (name, fields) in extra {
            if t["name"] == *name {
                t.as_object_mut()
                    .unwrap()
                    .extend(fields.as_object().unwrap().clone());
            }
        }
    }
    Auth::parse(&serde_json::json!({ "tokens": tokens }).to_string()).unwrap()
}

struct Rig {
    app: Router,
    clock: Arc<ManualClock>,
}

fn rig(extra: &[(&str, serde_json::Value)], defaults: Defaults, timeout: Duration) -> Rig {
    let clock = Arc::new(ManualClock::new());
    let a = auth(extra);
    let limiter = Limiter::with_clock(Some(&a), &defaults, clock.clone())
        .unwrap()
        .map(Arc::new);
    let app =
        leep_server::router_with_limits(repo(), 1 << 20, Some(a), None, None, timeout, limiter);
    Rig { app, clock }
}

fn rig_with(extra: &[(&str, serde_json::Value)]) -> Rig {
    rig(extra, Defaults::default(), Duration::from_secs(60))
}

#[derive(Debug)]
struct Reply {
    status: StatusCode,
    retry_after: Option<String>,
    /// `Leep-Refused` (ADR 0060).
    refused: Option<String>,
    body: Vec<u8>,
}

impl Reply {
    fn error(&self) -> String {
        self.json().error
    }

    fn code(&self) -> Option<String> {
        self.json().code
    }

    fn json(&self) -> ErrorResponse {
        serde_json::from_slice::<ErrorResponse>(&self.body)
            .unwrap_or_else(|e| panic!("not a JSON error ({e}): {:?}", self.body))
    }
}

async fn send(app: &Router, req: Request<Body>) -> Reply {
    let resp = app.clone().oneshot(req).await.unwrap();
    let (parts, body) = resp.into_parts();
    Reply {
        status: parts.status,
        retry_after: parts
            .headers
            .get(header::RETRY_AFTER)
            .map(|v| v.to_str().unwrap().to_string()),
        refused: parts
            .headers
            .get(leep_core::api::REFUSED_HEADER)
            .map(|v| v.to_str().unwrap().to_string()),
        body: body.collect().await.unwrap().to_bytes().to_vec(),
    }
}

fn request(method: Method, uri: &str, token: &str, body: Body) -> Request<Body> {
    Request::builder()
        .method(method)
        .uri(uri)
        .header(header::AUTHORIZATION, format!("Bearer {token}"))
        .body(body)
        .unwrap()
}

async fn get(app: &Router, token: &str) -> Reply {
    send(app, request(Method::GET, "/v1/refs", token, Body::empty())).await
}

fn blob_uri(data: &[u8]) -> String {
    format!("/v1/blobs/{}", Hash::of_blob(data))
}

async fn put(app: &Router, token: &str, data: &[u8]) -> Reply {
    let req = request(
        Method::PUT,
        &blob_uri(data),
        token,
        Body::from(data.to_vec()),
    );
    send(app, req).await
}

async fn statuses(app: &Router, token: &str, n: usize) -> Vec<u16> {
    let mut out = Vec::new();
    for _ in 0..n {
        out.push(get(app, token).await.status.as_u16());
    }
    out
}

#[tokio::test]
async fn rate_limit_answers_429_with_retry_after_and_a_json_body() {
    let r = rig_with(&[("a", serde_json::json!({ "rate": 1, "burst": 2 }))]);
    assert_eq!(statuses(&r.app, A, 2).await, [200, 200]);
    let limited = get(&r.app, A).await;
    assert_eq!(limited.status, StatusCode::TOO_MANY_REQUESTS);
    assert_eq!(limited.retry_after.as_deref(), Some("1"));
    assert_eq!(limited.code().as_deref(), Some("rate_limited"));
    assert_eq!(limited.refused, None, "only the body budget's says so");
    assert!(limited.json().request_id.is_some());
    assert!(
        limited.error().contains("rate limit"),
        "{}",
        limited.error()
    );

    r.clock.advance(Duration::from_secs(1));
    assert_eq!(statuses(&r.app, A, 2).await, [200, 429]);
}

#[tokio::test]
async fn handler_errors_under_limits_carry_the_request_id() {
    let r = rig_with(&[("a", serde_json::json!({ "rate": 100, "burst": 10 }))]);
    let reply = send(
        &r.app,
        request(Method::GET, "/v1/resolve/nope", A, Body::empty()),
    )
    .await;
    assert_eq!(reply.status, StatusCode::NOT_FOUND);
    let e = reply.json();
    assert_eq!(e.code.as_deref(), Some("not_found"));
    assert_eq!(e.request_id.map(|i| i.len()), Some(32));
}

#[tokio::test]
async fn retry_after_rounds_up_to_whole_seconds() {
    let r = rig_with(&[("a", serde_json::json!({ "rate": 0.4, "burst": 1 }))]);
    assert_eq!(get(&r.app, A).await.status, StatusCode::OK);
    // One token takes 2.5s to come back.
    assert_eq!(get(&r.app, A).await.retry_after.as_deref(), Some("3"));
    r.clock.advance(Duration::from_secs(2));
    assert_eq!(get(&r.app, A).await.retry_after.as_deref(), Some("1"));
    r.clock.advance(Duration::from_millis(500));
    assert_eq!(get(&r.app, A).await.status, StatusCode::OK);
}

#[tokio::test]
async fn limiting_one_token_leaves_the_others_alone() {
    let r = rig_with(&[("a", serde_json::json!({ "rate": 1, "burst": 1 }))]);
    assert_eq!(statuses(&r.app, A, 3).await, [200, 429, 429]);
    assert_eq!(statuses(&r.app, B, 10).await, [200; 10]);
    assert_eq!(statuses(&r.app, V, 10).await, [200; 10]);
}

#[tokio::test]
async fn reads_and_writes_have_separate_buckets() {
    let r = rig_with(&[("a", serde_json::json!({ "rate": 1, "burst": 1 }))]);
    assert_eq!(get(&r.app, A).await.status, StatusCode::OK);
    assert_eq!(get(&r.app, A).await.status, StatusCode::TOO_MANY_REQUESTS);
    // The read bucket is empty, the write bucket untouched.
    assert_eq!(put(&r.app, A, b"x").await.status, StatusCode::NO_CONTENT);
    assert_eq!(
        put(&r.app, A, b"y").await.status,
        StatusCode::TOO_MANY_REQUESTS
    );
    // `POST /v1/blobs/missing` is a query, so it draws on the read bucket.
    let req = request(
        Method::POST,
        "/v1/blobs/missing",
        A,
        Body::from("{\"hashes\":[]}"),
    );
    assert_eq!(
        send(&r.app, req).await.status,
        StatusCode::TOO_MANY_REQUESTS
    );
}

#[tokio::test]
async fn read_token_is_limited_independently_of_write_tokens() {
    let r = rig_with(&[("viewer", serde_json::json!({ "rate": 1, "burst": 1 }))]);
    assert_eq!(statuses(&r.app, V, 2).await, [200, 429]);
    assert_eq!(statuses(&r.app, A, 5).await, [200; 5]);
}

#[tokio::test]
async fn server_wide_defaults_apply_to_every_token_and_entries_override_them() {
    let defaults = Defaults {
        rate: Some(1.0),
        burst: Some(1),
        ..Default::default()
    };
    let r = rig(
        &[
            ("b", serde_json::json!({ "rate": 3, "burst": 3 })),
            ("viewer", serde_json::json!({ "rate": "unlimited" })),
        ],
        defaults,
        Duration::from_secs(60),
    );
    assert_eq!(statuses(&r.app, A, 2).await, [200, 429]);
    assert_eq!(statuses(&r.app, B, 4).await, [200, 200, 200, 429]);
    assert_eq!(statuses(&r.app, V, 5).await, [200; 5]);
}

#[tokio::test]
async fn unauthenticated_requests_never_spend_a_tokens_budget() {
    let r = rig_with(&[("a", serde_json::json!({ "rate": 1, "burst": 1 }))]);
    for _ in 0..3 {
        let bad = get(&r.app, "wrong").await;
        assert_eq!(bad.status, StatusCode::UNAUTHORIZED);
    }
    assert_eq!(get(&r.app, A).await.status, StatusCode::OK);
}

#[tokio::test]
async fn health_is_never_limited() {
    let defaults = Defaults {
        rate: Some(1.0),
        burst: Some(1),
        concurrency: Some(1),
        ..Default::default()
    };
    let clock = Arc::new(ManualClock::new());
    let limiter = Limiter::with_clock(None, &defaults, clock)
        .unwrap()
        .map(Arc::new);
    let app = leep_server::router_with_limits(
        repo(),
        1 << 20,
        None,
        None,
        None,
        Duration::from_secs(60),
        limiter,
    );
    for _ in 0..5 {
        let req = Request::builder()
            .uri("/v1/health")
            .body(Body::empty())
            .unwrap();
        assert_eq!(send(&app, req).await.status, StatusCode::OK);
    }
}

#[tokio::test]
async fn no_limits_configured_means_no_limiter_and_nothing_changes() {
    let a = auth(&[]);
    assert!(Limiter::build(Some(&a), &Defaults::default())
        .unwrap()
        .is_none());
    let app = leep_server::router_with_limits(
        repo(),
        1 << 20,
        Some(a),
        None,
        None,
        Duration::from_secs(60),
        None,
    );
    assert_eq!(statuses(&app, A, 50).await, [200; 50]);
    assert_eq!(put(&app, A, b"x").await.status, StatusCode::NO_CONTENT);
}

fn anonymous_app(defaults: Defaults) -> Router {
    let limiter = Limiter::with_clock(None, &defaults, Arc::new(ManualClock::new()))
        .unwrap()
        .map(Arc::new);
    leep_server::router_with_limits(
        repo(),
        1 << 20,
        None,
        None,
        None,
        Duration::from_secs(60),
        limiter,
    )
}

async fn get_from(app: &Router, addr: Option<&str>) -> StatusCode {
    let mut req = Request::builder()
        .uri("/v1/refs")
        .body(Body::empty())
        .unwrap();
    if let Some(a) = addr {
        let a: SocketAddr = a.parse().unwrap();
        req.extensions_mut().insert(ConnectInfo(a));
    }
    send(app, req).await.status
}

#[tokio::test]
async fn anonymous_mode_limits_each_client_address() {
    let app = anonymous_app(Defaults {
        rate: Some(1.0),
        burst: Some(2),
        ..Default::default()
    });
    let (x, y) = ("10.0.0.1:5000", "10.0.0.2:5000");
    assert_eq!(get_from(&app, Some(x)).await, StatusCode::OK);
    assert_eq!(get_from(&app, Some(x)).await, StatusCode::OK);
    assert_eq!(get_from(&app, Some(x)).await, StatusCode::TOO_MANY_REQUESTS);
    // The port is not part of the key; another address is.
    assert_eq!(
        get_from(&app, Some("10.0.0.1:6000")).await,
        StatusCode::TOO_MANY_REQUESTS
    );
    assert_eq!(get_from(&app, Some(y)).await, StatusCode::OK);
}

#[tokio::test]
async fn anonymous_requests_without_a_peer_address_share_one_bucket() {
    let app = anonymous_app(Defaults {
        rate: Some(1.0),
        burst: Some(1),
        ..Default::default()
    });
    assert_eq!(get_from(&app, None).await, StatusCode::OK);
    assert_eq!(get_from(&app, None).await, StatusCode::TOO_MANY_REQUESTS);
}

#[tokio::test]
async fn per_token_body_limit_is_a_413_with_a_json_body() {
    let r = rig_with(&[("a", serde_json::json!({ "max_body": 10 }))]);
    assert_eq!(
        put(&r.app, A, b"0123456789").await.status,
        StatusCode::NO_CONTENT
    );
    let big = put(&r.app, A, b"0123456789a").await;
    assert_eq!(big.status, StatusCode::PAYLOAD_TOO_LARGE);
    assert!(big.error().contains("10 bytes"), "{}", big.error());
    // Another token keeps the global limit.
    assert_eq!(
        put(&r.app, B, b"0123456789a").await.status,
        StatusCode::NO_CONTENT
    );
}

#[tokio::test]
async fn per_token_body_limit_covers_bodies_with_no_declared_length() {
    let r = rig_with(&[("a", serde_json::json!({ "max_body": 10 }))]);
    let chunks = futures_util::stream::iter(
        ["0123456", "789abcd"].map(|c| Ok::<_, Infallible>(Bytes::from(c))),
    );
    let req = request(
        Method::PUT,
        &blob_uri(b"0123456789abcd"),
        A,
        Body::from_stream(chunks),
    );
    let reply = send(&r.app, req).await;
    assert_eq!(reply.status, StatusCode::PAYLOAD_TOO_LARGE);
    assert!(reply.error().contains("10 bytes"), "{}", reply.error());
    assert_eq!(reply.code().as_deref(), Some("too_large"));
}

#[tokio::test]
async fn read_tokens_get_a_small_body_limit_by_default() {
    let defaults = Defaults {
        read_max_body: Some(64),
        ..Default::default()
    };
    let r = rig(&[], defaults, Duration::from_secs(60));
    let missing = |n: usize| {
        let hashes = vec![Hash::of_blob(b"x").to_string(); n];
        let body = serde_json::json!({ "hashes": hashes }).to_string();
        request(Method::POST, "/v1/blobs/missing", V, Body::from(body))
    };
    assert_eq!(send(&r.app, missing(0)).await.status, StatusCode::OK);
    assert_eq!(
        send(&r.app, missing(5)).await.status,
        StatusCode::PAYLOAD_TOO_LARGE
    );
    // Write tokens are not affected by the read default.
    let body = serde_json::json!({ "hashes": vec![Hash::of_blob(b"x").to_string(); 5] });
    let req = request(
        Method::POST,
        "/v1/blobs/missing",
        A,
        Body::from(body.to_string()),
    );
    assert_eq!(send(&r.app, req).await.status, StatusCode::OK);
}

#[tokio::test]
async fn a_token_can_lift_the_read_body_default() {
    let defaults = Defaults {
        read_max_body: Some(8),
        ..Default::default()
    };
    let r = rig(
        &[("viewer", serde_json::json!({ "max_body": "unlimited" }))],
        defaults,
        Duration::from_secs(60),
    );
    let body = serde_json::json!({ "hashes": [Hash::of_blob(b"x").to_string()] });
    let req = request(
        Method::POST,
        "/v1/blobs/missing",
        V,
        Body::from(body.to_string()),
    );
    assert_eq!(send(&r.app, req).await.status, StatusCode::OK);
}

/// A PUT whose body the test controls: it stays in flight until `tx` sends
/// the blob and is dropped, which completes it.
fn held_put(token: &'static str) -> (mpsc::Sender<Bytes>, Request<Body>) {
    let (tx, rx) = mpsc::channel::<Bytes>(4);
    let stream = futures_util::stream::unfold(rx, |mut rx| async move {
        rx.recv().await.map(|b| (Ok::<_, Infallible>(b), rx))
    });
    let req = request(
        Method::PUT,
        &blob_uri(b"x"),
        token,
        Body::from_stream(stream),
    );
    (tx, req)
}

/// Yield until a request by `token` is refused, which means the permit held by
/// the request started earlier is really taken.
async fn until_busy(app: &Router, token: &str) {
    for _ in 0..200 {
        if get(app, token).await.status == StatusCode::TOO_MANY_REQUESTS {
            return;
        }
        tokio::task::yield_now().await;
    }
    panic!("the held request never took its permit");
}

fn one_at_a_time() -> [(&'static str, serde_json::Value); 1] {
    [("a", serde_json::json!({ "concurrency": 1 }))]
}

fn spawn_request(app: &Router, req: Request<Body>) -> tokio::task::JoinHandle<Reply> {
    let app = app.clone();
    tokio::spawn(async move { send(&app, req).await })
}

#[tokio::test]
async fn concurrency_limit_answers_429_while_a_request_is_in_flight() {
    let r = rig_with(&one_at_a_time());
    let (tx, req) = held_put(A);
    let first = spawn_request(&r.app, req);
    until_busy(&r.app, A).await;

    let busy = get(&r.app, A).await;
    assert_eq!(busy.status, StatusCode::TOO_MANY_REQUESTS);
    assert_eq!(busy.retry_after.as_deref(), Some("1"));
    assert_eq!(busy.refused, None, "only the body budget's says so");
    assert!(busy.error().contains("concurrent"), "{}", busy.error());
    // The limit is per token, and covers reads and writes together.
    assert_eq!(get(&r.app, B).await.status, StatusCode::OK);
    assert_eq!(
        put(&r.app, A, b"y").await.status,
        StatusCode::TOO_MANY_REQUESTS
    );

    // Finishing the request frees the permit.
    tx.send(Bytes::from_static(b"x")).await.unwrap();
    drop(tx);
    assert_eq!(first.await.unwrap().status, StatusCode::NO_CONTENT);
    assert_eq!(get(&r.app, A).await.status, StatusCode::OK);
}

/// A waiting `GET /v1/events` (ADR 0099) holds no concurrency permit: it
/// is admitted by the events waiter class, so a token limited to one
/// request at a time still gets its other answers while it waits.
#[tokio::test(start_paused = true)]
async fn a_waiting_event_read_holds_no_concurrency_permit() {
    let r = rig_with(&one_at_a_time());
    let tail: leep_core::api::EventsResponse = serde_json::from_slice(
        &send(&r.app, request(Method::GET, "/v1/events", A, Body::empty()))
            .await
            .body,
    )
    .unwrap();
    let uri = format!("/v1/events?after={}&wait=30", tail.next);
    let waiting = spawn_request(&r.app, request(Method::GET, &uri, A, Body::empty()));
    tokio::time::sleep(Duration::from_secs(1)).await;
    assert!(!waiting.is_finished());
    assert_eq!(get(&r.app, A).await.status, StatusCode::OK);
    // A request that does not wait is an ordinary one.
    let (tx, req) = held_put(A);
    let held = spawn_request(&r.app, req);
    until_busy(&r.app, A).await;
    let now = format!("/v1/events?after={}", tail.next);
    let busy = send(&r.app, request(Method::GET, &now, A, Body::empty())).await;
    assert_eq!(busy.status, StatusCode::TOO_MANY_REQUESTS);
    // The last `wait` decides, as in the handler: `wait=1&wait=0` does not
    // wait, so it needs the permit.
    let twice = format!("/v1/events?after={}&wait=1&wait=0", tail.next);
    let busy = send(&r.app, request(Method::GET, &twice, A, Body::empty())).await;
    assert_eq!(busy.status, StatusCode::TOO_MANY_REQUESTS);
    drop(tx);
    held.await.unwrap();
    assert_eq!(waiting.await.unwrap().status, StatusCode::OK);
}

#[tokio::test]
async fn permit_is_released_when_the_client_cancels() {
    let r = rig_with(&one_at_a_time());
    let (_tx, req) = held_put(A);
    let first = spawn_request(&r.app, req);
    until_busy(&r.app, A).await;

    first.abort();
    assert!(first.await.unwrap_err().is_cancelled());
    assert_eq!(statuses(&r.app, A, 3).await, [200; 3]);
}

#[tokio::test]
async fn permit_is_released_when_the_request_times_out() {
    let r = rig(
        &one_at_a_time(),
        Defaults::default(),
        Duration::from_millis(100),
    );
    let (_tx, req) = held_put(A);
    let first = spawn_request(&r.app, req);
    until_busy(&r.app, A).await;

    let timed_out = first.await.unwrap();
    assert_eq!(timed_out.status, StatusCode::REQUEST_TIMEOUT);
    assert_eq!(timed_out.code().as_deref(), Some("timeout"));
    assert_eq!(statuses(&r.app, A, 3).await, [200; 3]);
}

#[tokio::test]
async fn permit_is_held_until_the_response_body_is_finished() {
    let r = rig_with(&one_at_a_time());
    let resp = r
        .app
        .clone()
        .oneshot(request(Method::GET, "/v1/refs", A, Body::empty()))
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::OK);
    // The head has been returned but the body not read: still in flight.
    assert_eq!(get(&r.app, A).await.status, StatusCode::TOO_MANY_REQUESTS);
    resp.into_body().collect().await.unwrap();
    assert_eq!(get(&r.app, A).await.status, StatusCode::OK);
}

#[tokio::test]
async fn permit_is_released_when_a_response_body_is_dropped_unread() {
    let r = rig_with(&one_at_a_time());
    let resp = r
        .app
        .clone()
        .oneshot(request(Method::GET, "/v1/refs", A, Body::empty()))
        .await
        .unwrap();
    assert_eq!(get(&r.app, A).await.status, StatusCode::TOO_MANY_REQUESTS);
    drop(resp);
    assert_eq!(get(&r.app, A).await.status, StatusCode::OK);
}

#[tokio::test]
async fn rejected_requests_do_not_leak_permits() {
    let r = rig_with(&[(
        "a",
        serde_json::json!({ "concurrency": 2, "rate": 1, "burst": 1 }),
    )]);
    assert_eq!(statuses(&r.app, A, 20).await[0], 200);
    r.clock.advance(Duration::from_secs(1));
    assert_eq!(get(&r.app, A).await.status, StatusCode::OK);
}

fn with_metrics<F: Future<Output = ()>>(fut: F) -> String {
    let recorder = PrometheusBuilder::new().build_recorder();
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

fn series<'a>(text: &'a str, name: &str, parts: &[&str]) -> &'a str {
    text.lines()
        .find(|l| l.starts_with(name) && parts.iter().all(|p| l.contains(p)))
        .unwrap_or_else(|| panic!("no {name} line with {parts:?} in:\n{text}"))
}

fn value(line: &str) -> f64 {
    line.rsplit(' ').next().unwrap().parse().unwrap()
}

#[test]
fn limited_requests_are_counted_by_reason_and_token_name() {
    let text = with_metrics(async {
        let r = rig_with(&[(
            "a",
            serde_json::json!({ "rate": 1, "burst": 1, "concurrency": 1, "max_body": 4 }),
        )]);
        get(&r.app, A).await;
        get(&r.app, A).await; // rate
        get(&r.app, A).await; // rate
        r.clock.advance(Duration::from_secs(1));
        let held = r
            .app
            .clone()
            .oneshot(request(Method::GET, "/v1/refs", A, Body::empty()))
            .await
            .unwrap();
        r.clock.advance(Duration::from_secs(1));
        get(&r.app, A).await; // concurrency
        drop(held);
        r.clock.advance(Duration::from_secs(1));
        put(&r.app, A, b"too big").await; // size
    });
    let limited = |reason: &str| {
        value(series(
            &text,
            "leep_requests_limited_total",
            &[&format!("reason=\"{reason}\""), "token=\"a\""],
        ))
    };
    assert_eq!(limited("rate"), 2.0);
    assert_eq!(limited("concurrency"), 1.0);
    assert_eq!(limited("size"), 1.0);
    assert!(!text.contains(A) && !text.contains(&hash_token(A)));
    // Everything finished, so nothing is left in flight.
    let g = series(&text, "leep_requests_in_flight", &["token=\"a\""]);
    assert_eq!(value(g), 0.0, "{text}");
}

#[test]
fn tokens_file_without_limit_fields_still_parses() {
    let text = serde_json::json!({ "tokens": [
        { "name": "ci", "role": "write", "hash": hash_token("a") },
    ]})
    .to_string();
    let a = Auth::parse(&text).unwrap();
    assert!(a.token_limits().all(|(_, _, l)| l.rate.is_none()));
    assert!(Limiter::build(Some(&a), &Defaults::default())
        .unwrap()
        .is_none());
}

#[test]
fn generated_entries_carry_no_limit_fields() {
    let (_, entry) = generate("ci", Role::Write).unwrap();
    let v = serde_json::to_value(&entry).unwrap();
    assert_eq!(v.as_object().unwrap().len(), 3, "{v}");
}

#[test]
fn tokens_file_rejects_bad_limits_and_unknown_fields() {
    let parse = |extra: serde_json::Value| {
        let mut t = serde_json::json!({ "name": "ci", "role": "write", "hash": hash_token("a") });
        t.as_object_mut()
            .unwrap()
            .extend(extra.as_object().unwrap().clone());
        Auth::parse(&serde_json::json!({ "tokens": [t] }).to_string()).map(|_| ())
    };
    assert!(parse(
        serde_json::json!({ "rate": 5, "burst": 10, "concurrency": 2, "max_body": 100 })
    )
    .is_ok());
    assert!(parse(serde_json::json!({ "rate": "unlimited", "concurrency": "unlimited", "max_body": "unlimited" })).is_ok());
    for (extra, want) in [
        (serde_json::json!({ "rate": 0 }), "rate must be"),
        (serde_json::json!({ "rate": -1 }), "rate must be"),
        (serde_json::json!({ "burst": 0 }), "burst must be"),
        (serde_json::json!({ "burst": 1.5 }), "burst must be"),
        (
            serde_json::json!({ "concurrency": 0 }),
            "concurrency must be",
        ),
        (serde_json::json!({ "max_body": 0 }), "max_body must be"),
        (serde_json::json!({ "rate": "fast" }), "unlimited"),
        (serde_json::json!({ "rate": true }), "unlimited"),
        (serde_json::json!({ "rps": 5 }), "unknown field"),
    ] {
        let e = parse(extra.clone()).unwrap_err();
        assert!(e.contains(want), "{extra}: {e}");
    }
}

#[test]
fn burst_without_a_rate_fails_at_startup_with_the_token_name() {
    let a = auth(&[("b", serde_json::json!({ "burst": 3 }))]);
    let e = Limiter::build(Some(&a), &Defaults::default())
        .err()
        .expect("must fail");
    assert!(
        e.contains("token \"b\"") && e.contains("burst needs a rate"),
        "{e}"
    );
}

fn start(args: &[&str], tokens: Option<&str>) -> std::process::Output {
    let dir = tempfile::tempdir().unwrap();
    let mut cmd = std::process::Command::new(env!("CARGO_BIN_EXE_leep-server"));
    cmd.args([
        "--listen",
        "127.0.0.1:0",
        "--meta",
        "mem://",
        "--blobs",
        "mem://",
    ])
    .args(args);
    if let Some(t) = tokens {
        let path = dir.path().join("tokens.json");
        std::fs::write(&path, t).unwrap();
        cmd.arg("--tokens-file").arg(path);
    }
    cmd.output().unwrap()
}

#[test]
fn invalid_limit_settings_fail_startup_with_a_clear_error() {
    let entry = |extra: &str| {
        format!(
            r#"{{"tokens":[{{"name":"ci","role":"write","hash":"{}"{extra}}}]}}"#,
            hash_token("x")
        )
    };
    let cases: [(&[&str], Option<String>, &str); 8] = [
        (&["--rate-limit", "0"], None, "--rate-limit"),
        (&["--rate-limit=-3"], None, "--rate-limit"),
        (
            &["--rate-burst", "5"],
            None,
            "--rate-burst needs --rate-limit",
        ),
        (
            &["--max-concurrent-per-token", "0"],
            None,
            "--max-concurrent-per-token",
        ),
        (&["--read-max-body-bytes", "10"], None, "--tokens-file"),
        (&[], Some(entry(r#","burst":3"#)), "burst needs a rate"),
        (&["--max-blob-bytes", "0"], None, "--max-blob-bytes"),
        (
            &["--max-blob-bytes", "2000", "--max-inflight-bytes", "1000"],
            None,
            "must not exceed --max-inflight-bytes",
        ),
    ];
    for (args, tokens, want) in cases {
        let out = start(args, tokens.as_deref());
        assert!(!out.status.success(), "{args:?}");
        let err = String::from_utf8_lossy(&out.stderr);
        assert!(err.contains(want), "{args:?}: {err}");
    }
}

// Server-wide body limits: per-route caps and the in-flight byte budget.

const KIB: usize = 1024;

/// Blobs up to 64 KiB, JSON up to 8 KiB, 100 KiB in flight in all.
fn budget_rig() -> Router {
    let limits = leep_server::limits::BodyLimits {
        max_blob_bytes: 64 * KIB,
        max_json_bytes: 8 * KIB,
        max_inflight_bytes: 100 * KIB,
    };
    let config = leep_server::reload::RuntimeConfig::fixed(Some(auth(&[])), None, None, None, None);
    leep_server::router_with_body_limits(
        repo(),
        1 << 30,
        limits,
        Duration::from_secs(60),
        leep_server::reload::ConfigHandle::fixed(config),
        leep_server::ReadyOptions::default(),
    )
}

/// A body that sends nothing until its sender is dropped, so the request
/// stays in flight with no declared length.
fn held_body() -> (mpsc::Sender<Bytes>, Body) {
    let (tx, rx) = mpsc::channel::<Bytes>(1);
    let stream = futures_util::stream::unfold(rx, |mut rx| async move {
        rx.recv().await.map(|c| (Ok::<_, Infallible>(c), rx))
    });
    (tx, Body::from_stream(stream))
}

fn put_declared(token: &str, data: &[u8]) -> Request<Body> {
    Request::builder()
        .method(Method::PUT)
        .uri(blob_uri(data))
        .header(header::AUTHORIZATION, format!("Bearer {token}"))
        .header(header::CONTENT_LENGTH, data.len())
        .body(Body::from(data.to_vec()))
        .unwrap()
}

#[tokio::test]
async fn each_route_class_has_its_own_body_cap() {
    let app = budget_rig();
    let at_cap = vec![b'x'; 64 * KIB];
    assert_eq!(put(&app, A, &at_cap).await.status, StatusCode::NO_CONTENT);
    let over = vec![b'x'; 64 * KIB + 1];
    let r = send(&app, put_declared(A, &over)).await;
    assert_eq!(r.status, StatusCode::PAYLOAD_TOO_LARGE);
    assert_eq!(r.code().as_deref(), Some("too_large"));
    assert!(r.error().contains("--max-blob-bytes"), "{}", r.error());

    // JSON routes have the smaller cap: a body a blob may have is refused.
    let big_json = serde_json::json!({ "hashes": [], "pad": "x".repeat(9 * KIB) }).to_string();
    let req = request(Method::POST, "/v1/blobs/missing", A, Body::from(big_json));
    let r = send(&app, req).await;
    assert_eq!(r.status, StatusCode::PAYLOAD_TOO_LARGE);
    assert_eq!(r.code().as_deref(), Some("too_large"));
    assert!(r.error().contains("--max-json-body-bytes"), "{}", r.error());
}

#[tokio::test]
async fn a_body_without_a_declared_length_is_capped_while_it_streams() {
    let app = budget_rig();
    let chunks = futures_util::stream::iter(
        (0..9).map(|_| Ok::<_, Infallible>(Bytes::from(vec![b'{'; KIB]))),
    );
    let req = request(Method::POST, "/v1/changesets", A, Body::from_stream(chunks));
    let r = send(&app, req).await;
    assert_eq!(r.status, StatusCode::PAYLOAD_TOO_LARGE);
    assert_eq!(r.code().as_deref(), Some("too_large"));
    assert!(r.error().contains("8192 bytes"), "{}", r.error());
}

#[tokio::test]
async fn a_spent_budget_answers_503_with_retry_after_until_bodies_finish() {
    let app = budget_rig();
    // An upload with no declared length holds the blob cap, 64 KiB.
    let (tx, body) = held_body();
    let held =
        tokio::spawn(
            app.clone()
                .oneshot(request(Method::PUT, &blob_uri(b"never sent"), A, body)),
        );
    for _ in 0..20 {
        tokio::task::yield_now().await;
    }

    // 64 + 40 KiB would exceed the 100 KiB budget.
    let forty = vec![b'y'; 40 * KIB];
    let r = send(&app, put_declared(B, &forty)).await;
    assert_eq!(r.status, StatusCode::SERVICE_UNAVAILABLE);
    assert_eq!(r.code().as_deref(), Some("unavailable"));
    assert_eq!(r.retry_after.as_deref(), Some("1"));
    // Refused before the handler ran: nothing was done (ADR 0060).
    assert_eq!(r.refused.as_deref(), Some("body-budget"));
    assert!(r.error().contains("retry"), "{}", r.error());
    // A smaller one still fits, and requests without a body cost nothing.
    let thirty = vec![b'z'; 30 * KIB];
    assert_eq!(
        send(&app, put_declared(B, &thirty)).await.status,
        StatusCode::NO_CONTENT
    );
    assert_eq!(get(&app, B).await.status, StatusCode::OK);
    // Without a valid token nothing is charged and the answer is 401.
    let r = send(&app, put_declared("wrong", &forty)).await;
    assert_eq!(r.status, StatusCode::UNAUTHORIZED);

    // The held upload ends (its client went away): its share comes back.
    drop(tx);
    let resp = held.await.unwrap().unwrap();
    assert_eq!(resp.status(), StatusCode::BAD_REQUEST, "hash mismatch");
    assert_eq!(
        send(&app, put_declared(B, &forty)).await.status,
        StatusCode::NO_CONTENT
    );
}

#[tokio::test]
async fn a_cut_batch_upload_gives_its_budget_back() {
    let app = budget_rig();
    // A batch has the blob cap here (64 KiB, under the 8 MiB batch cap).
    let over = vec![b'x'; 64 * KIB + 1];
    let req = Request::builder()
        .method(Method::POST)
        .uri("/v1/blobs/upload")
        .header(header::AUTHORIZATION, format!("Bearer {A}"))
        .header(header::CONTENT_LENGTH, over.len())
        .body(Body::from(over))
        .unwrap();
    let r = send(&app, req).await;
    assert_eq!(r.status, StatusCode::PAYLOAD_TOO_LARGE);
    assert!(r.error().contains("a batch of blobs"), "{}", r.error());

    // A batch with no declared length is charged the whole cap while it
    // streams, so a 40 KiB upload no longer fits in the 100 KiB budget.
    let (tx, body) = held_body();
    let held =
        tokio::spawn(
            app.clone()
                .oneshot(request(Method::POST, "/v1/blobs/upload", A, body)),
        );
    for _ in 0..20 {
        tokio::task::yield_now().await;
    }
    let forty = vec![b'y'; 40 * KIB];
    let r = send(&app, put_declared(B, &forty)).await;
    assert_eq!(r.status, StatusCode::SERVICE_UNAVAILABLE);

    // The client goes away mid-batch: the cut body is refused, nothing is
    // stored, and the charge comes back.
    tx.send(Bytes::from_static(&[1, 1, 2, 3])).await.unwrap();
    drop(tx);
    let resp = held.await.unwrap().unwrap();
    assert_eq!(resp.status(), StatusCode::BAD_REQUEST);
    assert_eq!(
        send(&app, put_declared(B, &forty)).await.status,
        StatusCode::NO_CONTENT
    );
}

#[tokio::test]
async fn a_cancelled_batch_upload_gives_its_budget_back() {
    let app = budget_rig();
    let (tx, body) = held_body();
    let held =
        tokio::spawn(
            app.clone()
                .oneshot(request(Method::POST, "/v1/blobs/upload", A, body)),
        );
    for _ in 0..20 {
        tokio::task::yield_now().await;
    }
    let forty = vec![b'y'; 40 * KIB];
    assert_eq!(
        send(&app, put_declared(B, &forty)).await.status,
        StatusCode::SERVICE_UNAVAILABLE
    );
    // The connection drops: the server stops the request's future.
    held.abort();
    let _ = held.await;
    drop(tx);
    assert_eq!(
        send(&app, put_declared(B, &forty)).await.status,
        StatusCode::NO_CONTENT
    );
}

#[test]
fn body_refusals_are_counted_and_the_gauge_returns_to_zero() {
    let text = with_metrics(async {
        let app = budget_rig();
        let (tx, body) = held_body();
        let held =
            tokio::spawn(
                app.clone()
                    .oneshot(request(Method::PUT, &blob_uri(b"held"), A, body)),
            );
        for _ in 0..20 {
            tokio::task::yield_now().await;
        }
        send(&app, put_declared(B, &vec![b'y'; 40 * KIB])).await; // budget
        send(&app, put_declared(B, &vec![b'y'; 65 * KIB])).await; // size
        drop(tx);
        held.await.unwrap().unwrap();
    });
    let refused = |reason: &str| {
        value(series(
            &text,
            "leep_request_body_refused_total",
            &[&format!("reason=\"{reason}\""), "class=\"blob\""],
        ))
    };
    assert_eq!(refused("budget"), 1.0);
    assert_eq!(refused("size"), 1.0);
    let g = series(&text, "leep_request_body_bytes_in_flight", &[]);
    assert_eq!(value(g), 0.0, "{text}");
    let b = series(&text, "leep_request_body_budget_bytes", &[]);
    assert_eq!(value(b), (100 * KIB) as f64);
}

fn budget_rig_with(limits: leep_server::limits::BodyLimits) -> Router {
    let config = leep_server::reload::RuntimeConfig::fixed(Some(auth(&[])), None, None, None, None);
    leep_server::router_with_body_limits(
        repo(),
        1 << 30,
        limits,
        Duration::from_secs(60),
        leep_server::reload::ConfigHandle::fixed(config),
        leep_server::ReadyOptions::default(),
    )
}

#[tokio::test]
async fn one_token_cannot_hold_more_than_its_share_of_the_budget() {
    // A share is a quarter of 400 KiB: 100 KiB.
    let app = budget_rig_with(leep_server::limits::BodyLimits {
        max_blob_bytes: 64 * KIB,
        max_json_bytes: 8 * KIB,
        max_inflight_bytes: 400 * KIB,
    });
    let (tx, body) = held_body();
    let held = tokio::spawn(
        app.clone()
            .oneshot(request(Method::PUT, &blob_uri(b"slow"), A, body)),
    );
    for _ in 0..20 {
        tokio::task::yield_now().await;
    }
    // `a` holds 64 KiB; 40 more would pass its 100 KiB share.
    let forty = vec![b'y'; 40 * KIB];
    let r = send(&app, put_declared(A, &forty)).await;
    assert_eq!(r.status, StatusCode::TOO_MANY_REQUESTS);
    assert_eq!(r.code().as_deref(), Some("rate_limited"));
    assert_eq!(r.retry_after.as_deref(), Some("1"));
    // Refused before the handler, and says so.
    assert_eq!(r.refused.as_deref(), Some("body-budget"));
    assert!(r.error().contains("this token"), "{}", r.error());
    // The budget is far from spent, so another token is unaffected, and `a`
    // can still send what fits its share.
    assert_eq!(
        send(&app, put_declared(B, &forty)).await.status,
        StatusCode::NO_CONTENT
    );
    let thirty = vec![b'z'; 30 * KIB];
    assert_eq!(
        send(&app, put_declared(A, &thirty)).await.status,
        StatusCode::NO_CONTENT
    );
    drop(tx);
    held.await.unwrap().unwrap();
    // Its share comes back when the slow upload ends.
    assert_eq!(
        send(&app, put_declared(A, &forty)).await.status,
        StatusCode::NO_CONTENT
    );
}

/// A thousand agents on one token that ask again and again for room in its
/// share: another token never waits, and each of them is served in the end.
#[tokio::test]
async fn a_crowd_waiting_on_one_token_does_not_hold_up_another() {
    let app = budget_rig_with(leep_server::limits::BodyLimits {
        max_blob_bytes: 64 * KIB,
        max_json_bytes: 8 * KIB,
        max_inflight_bytes: 400 * KIB,
    });
    let (tx, body) = held_body();
    let held = spawn_request(&app, request(Method::PUT, &blob_uri(b"slow"), A, body));
    let refusals = Arc::new(std::sync::atomic::AtomicUsize::new(0));
    let crowd: Vec<_> = (0..1000)
        .map(|i| {
            let (app, refusals) = (app.clone(), refusals.clone());
            tokio::spawn(async move {
                // Over the 100 KiB share while the 64 KiB are held.
                let data = vec![(i % 251) as u8; 40 * KIB];
                loop {
                    let r = send(&app, put_declared(A, &data)).await;
                    if r.status == StatusCode::NO_CONTENT {
                        return;
                    }
                    assert_eq!(r.status, StatusCode::TOO_MANY_REQUESTS);
                    assert_eq!(r.refused.as_deref(), Some("body-budget"));
                    refusals.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
                    tokio::time::sleep(Duration::from_millis(20)).await;
                }
            })
        })
        .collect();
    while refusals.load(std::sync::atomic::Ordering::Relaxed) < 1000 {
        tokio::time::sleep(Duration::from_millis(1)).await;
    }
    for i in 0..50u8 {
        let r = send(&app, put_declared(B, &vec![i; 40 * KIB])).await;
        assert_eq!(r.status, StatusCode::NO_CONTENT);
    }
    assert!(crowd.iter().all(|c| !c.is_finished()));
    drop(tx);
    held.await.unwrap();
    for c in crowd {
        c.await.unwrap();
    }
}

#[test]
fn a_json_body_without_a_length_holds_one_mib_not_the_cap() {
    let recorder = PrometheusBuilder::new().build_recorder();
    let handle = recorder.handle();
    metrics::with_local_recorder(&recorder, || {
        tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap()
            .block_on(async {
                let app = budget_rig_with(leep_server::limits::BodyLimits {
                    max_blob_bytes: 64 * KIB,
                    max_json_bytes: 8 << 20,
                    max_inflight_bytes: 64 << 20,
                });
                let (tx, body) = held_body();
                let held = tokio::spawn(app.clone().oneshot(request(
                    Method::POST,
                    "/v1/changesets",
                    A,
                    body,
                )));
                for _ in 0..20 {
                    tokio::task::yield_now().await;
                }
                let text = handle.render();
                let g = series(&text, "leep_request_body_bytes_in_flight", &[]);
                assert_eq!(value(g), (1 << 20) as f64, "{text}");
                drop(tx);
                held.await.unwrap().unwrap();
                let text = handle.render();
                let g = series(&text, "leep_request_body_bytes_in_flight", &[]);
                assert_eq!(value(g), 0.0, "{text}");
            })
    });
}

/// A server with a tokens-file entry `boss`, which may spawn and has no
/// limits of its own, and a key to sign its children's tokens.
fn signing_rig(defaults: Defaults) -> Rig {
    signing_rig_with(serde_json::json!({}), defaults)
}

/// The same, with more fields on `boss`.
fn signing_rig_with(extra: serde_json::Value, defaults: Defaults) -> Rig {
    let (secret, public) = leep_server::signed::generate_key().unwrap();
    let mut boss = serde_json::json!({
        "name": "boss", "role": "write", "hash": hash_token(A), "spawn": true,
        "rate": "unlimited", "concurrency": "unlimited",
    });
    let extra = extra.as_object().unwrap().clone();
    boss.as_object_mut().unwrap().extend(extra);
    let a = Auth::parse(
        &serde_json::json!({
            "tokens": [boss],
            "signed": { "keys": { "k1": public }, "key_id": "k1" },
        })
        .to_string(),
    )
    .unwrap()
    .with_signing_key(&secret)
    .unwrap();
    let clock = Arc::new(ManualClock::new());
    let limiter = Limiter::with_clock(Some(&a), &defaults, clock.clone())
        .unwrap()
        .map(Arc::new);
    let timeout = Duration::from_secs(60);
    let app =
        leep_server::router_with_limits(repo(), 1 << 20, Some(a), None, None, timeout, limiter);
    Rig { app, clock }
}

async fn child(app: &Router, name: &str, role: &str) -> String {
    child_of(app, A, name, role).await
}

async fn child_of(app: &Router, parent: &str, name: &str, role: &str) -> String {
    let spawn = role == "write";
    let body = serde_json::json!({ "name": name, "role": role, "spawn": spawn }).to_string();
    let mut req = request(Method::POST, "/v1/agents", parent, Body::from(body));
    req.headers_mut().insert(
        header::CONTENT_TYPE,
        header::HeaderValue::from_static("application/json"),
    );
    let reply = send(app, req).await;
    let text = String::from_utf8_lossy(&reply.body);
    assert_eq!(reply.status, StatusCode::CREATED, "{text}");
    let body: serde_json::Value = serde_json::from_slice(&reply.body).unwrap();
    body["token"].as_str().unwrap().to_string()
}

#[tokio::test]
async fn signed_tokens_get_the_default_limits_each_its_own() {
    let r = signing_rig(Defaults {
        rate: Some(1.0),
        burst: Some(2),
        ..Default::default()
    });
    let one = child(&r.app, "one", "write").await;
    let two = child(&r.app, "two", "write").await;
    assert_eq!(statuses(&r.app, &one, 3).await, [200, 200, 429]);
    assert_eq!(statuses(&r.app, &two, 3).await, [200, 200, 429]);
    // The entry they descend from keeps its own, which is no limit.
    assert_eq!(statuses(&r.app, A, 5).await, [200; 5]);
    // A second token of the same name is the same principal.
    let again = child(&r.app, "one", "write").await;
    assert_eq!(statuses(&r.app, &again, 1).await, [429]);
    let reader = child(&r.app, "one", "read").await;
    assert_eq!(statuses(&r.app, &reader, 1).await, [429]);
    r.clock.advance(Duration::from_secs(1));
    assert_eq!(statuses(&r.app, &reader, 1).await, [200]);
    assert_eq!(statuses(&r.app, &one, 1).await, [429]);
}

#[tokio::test]
async fn signed_read_tokens_get_the_default_read_body_limit() {
    let r = signing_rig(Defaults {
        read_max_body: Some(64),
        ..Default::default()
    });
    let reader = child(&r.app, "reader", "read").await;
    let writer = child(&r.app, "writer", "write").await;
    let missing = |token: &str| {
        let hashes = vec![Hash::of_blob(b"x").to_string(); 5];
        let body = serde_json::json!({ "hashes": hashes }).to_string();
        request(Method::POST, "/v1/blobs/missing", token, Body::from(body))
    };
    assert_eq!(
        send(&r.app, missing(&reader)).await.status,
        StatusCode::PAYLOAD_TOO_LARGE
    );
    assert_eq!(send(&r.app, missing(&writer)).await.status, StatusCode::OK);
}

#[tokio::test]
async fn the_agents_below_one_root_share_a_budget() {
    let r = signing_rig(Defaults {
        rate: Some(1.0),
        burst: Some(2),
        agents_factor: Some(Quota::Limit(2.0)),
        ..Default::default()
    });
    let one = child(&r.app, "one", "write").await;
    let below = child_of(&r.app, &one, "below", "read").await;
    let two = child(&r.app, "two", "read").await;
    // Refused by its own limit, an agent spends nothing of the others'.
    assert_eq!(statuses(&r.app, &one, 5).await, [200, 200, 429, 429, 429]);
    assert_eq!(statuses(&r.app, &below, 2).await, [200, 200]);
    let refused = get(&r.app, &two).await;
    assert_eq!(refused.status, StatusCode::TOO_MANY_REQUESTS);
    assert_eq!(refused.code().as_deref(), Some("rate_limited"));
    let said = refused.error();
    assert!(said.contains("agents of one root together"), "{said}");
    // The root itself is not one of its agents.
    assert_eq!(statuses(&r.app, A, 3).await, [200; 3]);
    r.clock.advance(Duration::from_secs(1));
    assert_eq!(statuses(&r.app, &two, 3).await, [200, 200, 429]);
}

/// An agent over its own concurrency, or refused because the root's agents
/// are over theirs together, takes no requests from the shared rate.
#[tokio::test]
async fn a_refusal_for_concurrency_costs_the_other_agents_nothing() {
    for (factor, refused_by_own) in [(2.0, true), (1.0, false)] {
        let r = signing_rig(Defaults {
            rate: Some(1.0),
            burst: Some(3),
            concurrency: Some(1),
            agents_factor: Some(Quota::Limit(factor)),
            ..Default::default()
        });
        let busy: &'static str = child(&r.app, "busy", "write").await.leak();
        let other = child(&r.app, "other", "write").await;
        let third = child(&r.app, "third", "write").await;
        let (tx, req) = held_put(busy);
        let held = spawn_request(&r.app, req);
        for _ in 0..20 {
            tokio::task::yield_now().await;
        }
        if refused_by_own {
            assert_eq!(statuses(&r.app, busy, 5).await, [429; 5]);
            // The six the agents have together are all still there.
            assert_eq!(statuses(&r.app, &other, 3).await, [200; 3]);
            assert_eq!(statuses(&r.app, &third, 4).await, [200, 200, 200, 429]);
        } else {
            assert_eq!(statuses(&r.app, &other, 5).await, [429; 5]);
        }
        tx.send(Bytes::from_static(b"x")).await.unwrap();
        drop(tx);
        assert_eq!(held.await.unwrap().status, StatusCode::NO_CONTENT);
        if !refused_by_own {
            assert_eq!(statuses(&r.app, &other, 4).await, [200, 200, 200, 429]);
        }
    }
}

/// The root's agents are over their rate together: what that refuses costs
/// the agent nothing of its own.
#[tokio::test]
async fn a_refusal_by_the_shared_rate_costs_the_agent_nothing() {
    let r = signing_rig(Defaults {
        rate: Some(1.0),
        burst: Some(2),
        agents_factor: Some(Quota::Limit(1.0)),
        ..Default::default()
    });
    let one = child(&r.app, "one", "write").await;
    let two = child(&r.app, "two", "write").await;
    assert_eq!(statuses(&r.app, &one, 2).await, [200, 200]);
    assert_eq!(statuses(&r.app, &two, 5).await, [429; 5]);
    // Both refill by two; `two` still has its whole burst.
    r.clock.advance(Duration::from_secs(2));
    assert_eq!(statuses(&r.app, &two, 3).await, [200, 200, 429]);
}

/// A request over the concurrency limit did no work, so it costs no rate.
#[tokio::test]
async fn a_refusal_for_concurrency_costs_no_rate() {
    let limits = serde_json::json!({ "rate": 1, "burst": 200, "concurrency": 1 });
    let r = rig_with(&[("a", limits)]);
    let (tx, req) = held_put(A);
    let held = spawn_request(&r.app, req);
    // Its reads may be admitted until then, so the rate is made whole again;
    // the burst is as many as it ever sends, so it never ends on the rate.
    until_busy(&r.app, A).await;
    r.clock.advance(Duration::from_secs(200));
    assert_eq!(statuses(&r.app, A, 5).await, [429; 5]);
    tx.send(Bytes::from_static(b"x")).await.unwrap();
    drop(tx);
    assert_eq!(held.await.unwrap().status, StatusCode::NO_CONTENT);
    assert_eq!(statuses(&r.app, A, 200).await, [200; 200]);
    assert_eq!(get(&r.app, A).await.status, StatusCode::TOO_MANY_REQUESTS);
}

#[tokio::test]
async fn a_tokens_file_entry_sets_its_agents_factor() {
    let defaults = Defaults {
        rate: Some(1.0),
        burst: Some(1),
        agents_factor: Some(Quota::Limit(1.0)),
        ..Default::default()
    };
    for (own, want) in [
        (serde_json::json!({}), [200, 429, 429]),
        (
            serde_json::json!({ "agents_limit_factor": 2 }),
            [200, 200, 429],
        ),
        (
            serde_json::json!({ "agents_limit_factor": "unlimited" }),
            [200, 200, 200],
        ),
    ] {
        let r = signing_rig_with(own.clone(), defaults.clone());
        let mut got = Vec::new();
        for name in ["a", "b", "c"] {
            let agent = child(&r.app, name, "read").await;
            got.push(get(&r.app, &agent).await.status.as_u16());
        }
        assert_eq!(got, want, "{own}");
    }
}

#[test]
fn an_agents_factor_needs_spawn_and_a_whole_number() {
    let parse = |fields: serde_json::Value| {
        let mut t = serde_json::json!({ "name": "a", "role": "write", "hash": hash_token(A) });
        let fields = fields.as_object().unwrap().clone();
        t.as_object_mut().unwrap().extend(fields);
        Auth::parse(&serde_json::json!({ "tokens": [t] }).to_string()).map(|_| ())
    };
    let e = parse(serde_json::json!({ "agents_limit_factor": 2 })).unwrap_err();
    assert!(e.contains("needs \"spawn\""), "{e}");
    let e = parse(serde_json::json!({ "agents_limit_factor": 0.5, "spawn": true })).unwrap_err();
    assert!(
        e.contains("agents_limit_factor must be a whole number"),
        "{e}"
    );
    parse(serde_json::json!({ "agents_limit_factor": 3, "spawn": true })).unwrap();
}
