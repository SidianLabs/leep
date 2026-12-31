//! Concurrency limits per class of expensive read (ADR 0060, section 1;
//! ADR 0074), through the real router on memory stores. A read holds its
//! permit until its response body is finished or dropped, so a read whose
//! body is left unread holds the class full without any sleep; a store that
//! stalls reads on demand holds one inside its handler.

use std::collections::BTreeMap;
use std::future::Future;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::Arc;
use std::time::Duration;

use axum::body::{Body, Bytes};
use axum::http::{header, Method, Request, Response, StatusCode};
use axum::Router;
use http_body_util::BodyExt;
use leep_core::api::{ErrorResponse, LandRequest, REFUSED_HEADER, REFUSED_READ_CLASS};
use leep_core::memory::{MemoryBlobStore, MemoryMetaStore};
use leep_core::{
    Changeset, ChangesetId, FileChange, FileKind, Hash, MetaStore, RefLogEntry, RefUpdateContext,
    RepoPath, Result,
};
use leep_derive::Repo;
use leep_server::read_limits::{ClassLimit, ReadConcurrency};
use metrics_exporter_prometheus::PrometheusBuilder;
use tokio::sync::{Notify, Semaphore};
use tower::ServiceExt;

/// Search reads of the trigram rows wait while `armed`, and every changeset
/// and derived read while `armed_all`, after saying so on `entered`, until
/// [`Gate::open`]. Everything else goes straight through.
struct Gate {
    armed: AtomicBool,
    armed_all: AtomicBool,
    entered: Notify,
    /// Never has permits; closing it lets every waiter through.
    release: Semaphore,
}

impl Default for Gate {
    fn default() -> Self {
        Gate {
            armed: AtomicBool::new(false),
            armed_all: AtomicBool::new(false),
            entered: Notify::new(),
            release: Semaphore::new(0),
        }
    }
}

impl Gate {
    fn open(&self) {
        self.armed.store(false, Ordering::SeqCst);
        self.armed_all.store(false, Ordering::SeqCst);
        self.release.close();
    }
}

struct GatedMeta {
    inner: MemoryMetaStore,
    gate: Arc<Gate>,
    /// Every call, to show a refused request read nothing.
    calls: AtomicUsize,
}

impl GatedMeta {
    async fn pass(&self, kind: &str) {
        let all = self.gate.armed_all.load(Ordering::SeqCst);
        if all || (kind == leep_derive::search::TREE_KIND && self.gate.armed.load(Ordering::SeqCst))
        {
            self.gate.entered.notify_one();
            let _ = self.gate.release.acquire().await;
        }
    }
    fn count(&self) {
        self.calls.fetch_add(1, Ordering::SeqCst);
    }
}

#[async_trait::async_trait]
impl MetaStore for GatedMeta {
    async fn put_changeset(&self, cs: &Changeset) -> Result<ChangesetId> {
        self.count();
        self.inner.put_changeset(cs).await
    }
    async fn get_changeset(&self, id: &ChangesetId) -> Result<Option<Changeset>> {
        self.count();
        self.pass("").await;
        self.inner.get_changeset(id).await
    }
    async fn list_changesets(
        &self,
        after: Option<ChangesetId>,
        limit: usize,
    ) -> Result<Vec<ChangesetId>> {
        self.count();
        self.inner.list_changesets(after, limit).await
    }
    async fn get_ref(&self, name: &str) -> Result<Option<ChangesetId>> {
        self.count();
        self.inner.get_ref(name).await
    }
    async fn cas_ref_logged(
        &self,
        name: &str,
        expected: Option<ChangesetId>,
        new: Option<ChangesetId>,
        ctx: &RefUpdateContext,
    ) -> Result<bool> {
        self.count();
        self.inner.cas_ref_logged(name, expected, new, ctx).await
    }
    async fn find_lands(
        &self,
        name: &str,
        ids: &[leep_core::LandId],
    ) -> Result<Vec<Option<leep_core::LandRecord>>> {
        self.count();
        self.inner.find_lands(name, ids).await
    }
    async fn ref_log(
        &self,
        name: Option<&str>,
        before_seq: Option<u64>,
        limit: usize,
    ) -> Result<Vec<RefLogEntry>> {
        self.count();
        self.inner.ref_log(name, before_seq, limit).await
    }
    async fn list_refs(&self) -> Result<BTreeMap<String, ChangesetId>> {
        self.count();
        self.inner.list_refs().await
    }
    async fn get_derived(&self, kind: &str, key: &Hash) -> Result<Option<Bytes>> {
        self.count();
        self.pass(kind).await;
        self.inner.get_derived(kind, key).await
    }
    async fn get_derived_many(&self, kind: &str, keys: &[Hash]) -> Result<Vec<Option<Bytes>>> {
        self.count();
        self.pass(kind).await;
        self.inner.get_derived_many(kind, keys).await
    }
    async fn put_derived(&self, kind: &str, key: &Hash, value: Bytes) -> Result<()> {
        self.count();
        self.inner.put_derived(kind, key, value).await
    }
    async fn cas_derived(
        &self,
        kind: &str,
        key: &Hash,
        expected: Option<&[u8]>,
        new: Bytes,
    ) -> Result<bool> {
        self.count();
        self.inner.cas_derived(kind, key, expected, new).await
    }
}

struct Rig {
    app: Router,
    gate: Arc<Gate>,
    meta: Arc<GatedMeta>,
    /// Two changesets on `main`, and a child of the head to land.
    head: ChangesetId,
    child: ChangesetId,
}

async fn commit(repo: &Repo, parents: &[ChangesetId], path: &str, body: &str) -> ChangesetId {
    let content = repo
        .blobs()
        .put(Bytes::from(body.to_string()))
        .await
        .unwrap();
    repo.create_changeset(Changeset {
        parents: parents.to_vec(),
        author: "t".into(),
        timestamp: 1,
        message: path.into(),
        changes: BTreeMap::from([(
            RepoPath::new(path).unwrap(),
            FileChange::Modify {
                content,
                kind: FileKind::Regular,
                size: body.len() as u64,
            },
        )]),
        extra: BTreeMap::new(),
    })
    .await
    .unwrap()
}

async fn rig_with(classes: ReadConcurrency, timeout: Duration) -> Rig {
    let gate = Arc::new(Gate::default());
    let meta = Arc::new(GatedMeta {
        inner: MemoryMetaStore::new(),
        gate: gate.clone(),
        calls: AtomicUsize::new(0),
    });
    let repo = Repo::new(Arc::new(MemoryBlobStore::new()), meta.clone());
    let root = commit(&repo, &[], "a.txt", "needle one\n").await;
    let head = commit(&repo, &[root], "d/b.txt", "needle two\nhay\n").await;
    assert!(meta.cas_ref("main", None, Some(head)).await.unwrap());
    let child = commit(&repo, &[head], "c.txt", "new\n").await;
    let config = leep_server::reload::ConfigHandle::fixed(
        leep_server::reload::RuntimeConfig::fixed(None, None, None, None, None),
    );
    let app = leep_server::router_with_read_limits(
        repo,
        1 << 20,
        leep_server::limits::BodyLimits::under(1 << 20),
        timeout,
        config,
        leep_server::ReadyOptions::default(),
        classes,
    );
    Rig {
        app,
        gate,
        meta,
        head,
        child,
    }
}

/// Only the search class limited.
fn search_only(search: ClassLimit) -> ReadConcurrency {
    ReadConcurrency {
        search,
        ..ReadConcurrency::off()
    }
}

async fn rig(search: ClassLimit) -> Rig {
    rig_with(search_only(search), Duration::from_secs(60)).await
}

/// One permit each for blame and filtered log, search off.
fn one_each() -> ReadConcurrency {
    ReadConcurrency {
        blame: ClassLimit::Permits(1),
        log_filtered: ClassLimit::Permits(1),
        ..ReadConcurrency::off()
    }
}

const SEARCH: &str = "/v1/search/main?q=needle";

fn get_req(uri: &str) -> Request<Body> {
    Request::builder().uri(uri).body(Body::empty()).unwrap()
}

/// The response head only: its body, and with it any permit, stays held
/// until the response is read or dropped.
async fn start(app: &Router, uri: &str) -> Response<Body> {
    app.clone().oneshot(get_req(uri)).await.unwrap()
}

#[derive(Debug)]
struct Reply {
    status: StatusCode,
    headers: axum::http::HeaderMap,
    body: Vec<u8>,
}

impl Reply {
    fn error(&self) -> ErrorResponse {
        serde_json::from_slice(&self.body)
            .unwrap_or_else(|e| panic!("not a JSON error ({e}): {:?}", self.body))
    }
}

async fn read(resp: Response<Body>) -> Reply {
    let (parts, body) = resp.into_parts();
    Reply {
        status: parts.status,
        headers: parts.headers,
        body: body.collect().await.unwrap().to_bytes().to_vec(),
    }
}

async fn send(app: &Router, req: Request<Body>) -> Reply {
    read(app.clone().oneshot(req).await.unwrap()).await
}

async fn get(app: &Router, uri: &str) -> Reply {
    send(app, get_req(uri)).await
}

fn assert_refused(r: &Reply) {
    assert_eq!(r.status, StatusCode::SERVICE_UNAVAILABLE);
    assert_eq!(r.headers[REFUSED_HEADER], REFUSED_READ_CLASS);
    let secs: u64 = r.headers[header::RETRY_AFTER]
        .to_str()
        .unwrap()
        .parse()
        .unwrap();
    assert!((1..=10).contains(&secs), "Retry-After {secs}");
    let e = r.error();
    assert_eq!(e.code.as_deref(), Some("unavailable"));
    assert!(e.error.contains("--read-concurrency"), "{}", e.error);
    assert!(e.request_id.is_some());
}

/// Wait until a search is stalled inside its handler, holding its permit.
async fn until_stalled(gate: &Gate) {
    tokio::time::timeout(Duration::from_secs(10), gate.entered.notified())
        .await
        .expect("the search reached the store");
}

#[tokio::test]
async fn a_full_search_class_refuses_at_once_with_503_and_leep_refused() {
    let r = rig(ClassLimit::Permits(1)).await;
    let held = start(&r.app, SEARCH).await;
    assert_eq!(held.status(), StatusCode::OK);

    let refused = get(&r.app, "/v1/search/main?q=hay").await;
    assert_refused(&refused);

    // Finishing the held answer frees its permit.
    let done = read(held).await;
    assert_eq!(done.status, StatusCode::OK);
    assert!(done.headers.get(REFUSED_HEADER).is_none());
    assert_eq!(get(&r.app, SEARCH).await.status, StatusCode::OK);
}

#[tokio::test]
async fn the_class_admits_as_many_searches_as_it_has_permits() {
    let r = rig(ClassLimit::Permits(2)).await;
    let a = start(&r.app, SEARCH).await;
    let b = start(&r.app, SEARCH).await;
    assert_eq!((a.status(), b.status()), (StatusCode::OK, StatusCode::OK));
    assert_refused(&get(&r.app, SEARCH).await);
    drop(a);
    assert_eq!(get(&r.app, SEARCH).await.status, StatusCode::OK);
    drop(b);
}

#[tokio::test]
async fn the_permit_is_released_when_a_search_fails() {
    let r = rig(ClassLimit::Permits(1)).await;
    for uri in [
        "/v1/search/nope?q=needle",
        "/v1/search/main?q=(&regex=true",
        "/v1/search/main",
    ] {
        let failed = get(&r.app, uri).await;
        assert!(failed.status.is_client_error(), "{uri}: {}", failed.status);
        assert!(failed.headers.get(REFUSED_HEADER).is_none());
        assert_eq!(get(&r.app, SEARCH).await.status, StatusCode::OK, "{uri}");
    }
}

#[tokio::test]
async fn the_permit_is_released_when_an_answer_is_dropped_unread() {
    let r = rig(ClassLimit::Permits(1)).await;
    let held = start(&r.app, SEARCH).await;
    assert_refused(&get(&r.app, SEARCH).await);
    drop(held);
    assert_eq!(get(&r.app, SEARCH).await.status, StatusCode::OK);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn the_permit_is_released_when_the_client_cancels_mid_search() {
    let r = rig(ClassLimit::Permits(1)).await;
    r.gate.armed.store(true, Ordering::SeqCst);
    let app = r.app.clone();
    let stalled = tokio::spawn(async move { get(&app, SEARCH).await });
    until_stalled(&r.gate).await;
    assert_refused(&get(&r.app, SEARCH).await);

    stalled.abort();
    assert!(stalled.await.unwrap_err().is_cancelled());
    r.gate.open();
    assert_eq!(get(&r.app, SEARCH).await.status, StatusCode::OK);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn the_permit_is_released_when_a_search_times_out() {
    let r = rig_with(
        search_only(ClassLimit::Permits(1)),
        Duration::from_millis(300),
    )
    .await;
    r.gate.armed.store(true, Ordering::SeqCst);
    let app = r.app.clone();
    let stalled = tokio::spawn(async move { get(&app, SEARCH).await });
    until_stalled(&r.gate).await;
    assert_refused(&get(&r.app, SEARCH).await);

    assert_eq!(stalled.await.unwrap().status, StatusCode::REQUEST_TIMEOUT);
    r.gate.open();
    // The permit is free again: a search is let in. The 300 ms timeout
    // still applies to it, and a slow runner can run past it (408), which
    // is no refusal; a permit still held is refused at once (503).
    let mut reply = get(&r.app, SEARCH).await;
    for _ in 0..20 {
        if reply.status != StatusCode::REQUEST_TIMEOUT {
            break;
        }
        reply = get(&r.app, SEARCH).await;
    }
    assert_eq!(reply.status, StatusCode::OK);
}

#[tokio::test]
async fn off_lifts_the_limit() {
    let r = rig(ClassLimit::Off).await;
    let held: Vec<_> = futures_util::future::join_all((0..8).map(|_| start(&r.app, SEARCH))).await;
    assert!(held.iter().all(|h| h.status() == StatusCode::OK));
    assert_eq!(get(&r.app, SEARCH).await.status, StatusCode::OK);
}

/// With every search permit held, lands, ref reads, file reads and the
/// other expensive reads (whose classes are not built) all go through.
#[tokio::test]
async fn lands_and_cheap_reads_go_through_while_searches_are_refused() {
    let r = rig(ClassLimit::Permits(1)).await;
    let held = start(&r.app, SEARCH).await;
    assert_refused(&get(&r.app, SEARCH).await);

    let head = r.head.to_string();
    for uri in [
        "/v1/refs".to_string(),
        "/v1/refs/main".into(),
        "/v1/resolve/main".into(),
        "/v1/reflog".into(),
        "/v1/reflog/main".into(),
        format!("/v1/tree/{head}"),
        format!("/v1/files/{head}"),
        format!("/v1/file/{head}?path=a.txt"),
        format!("/v1/changesets/{head}"),
        format!("/v1/log/{head}?path=a.txt"),
        format!("/v1/blame/{head}?path=a.txt"),
        format!("/v1/diff?to={head}"),
        "/v1/health".into(),
        "/v1/ready".into(),
    ] {
        let reply = get(&r.app, &uri).await;
        assert_eq!(reply.status, StatusCode::OK, "{uri}");
    }
    let land = LandRequest {
        changeset: r.child,
        target_ref: "main".into(),
        create: None,
        land_id: None,
    };
    let req = Request::builder()
        .method(Method::POST)
        .uri("/v1/land")
        .header(header::CONTENT_TYPE, "application/json")
        .body(Body::from(serde_json::to_vec(&land).unwrap()))
        .unwrap();
    let landed = send(&r.app, req).await;
    assert_eq!(landed.status, StatusCode::OK, "{:?}", landed.body);
    let moved = get(&r.app, "/v1/resolve/main").await;
    assert!(
        String::from_utf8_lossy(&moved.body).contains(&r.child.to_string()),
        "a fast-forward land moved main"
    );
    drop(held);
}

/// The blame and filtered-log reads of the rig, each with its class.
fn heavy(r: &Rig) -> Vec<(String, &'static str)> {
    let h = r.head;
    vec![
        (format!("/v1/blame/{h}?path=a.txt"), "blame"),
        (format!("/v1/log/{h}?path=a.txt"), "log_filtered"),
        (format!("/v1/log/{h}?author=t&limit=5"), "log_filtered"),
        (format!("/v1/last-change/{h}?path=d/b.txt"), "log_filtered"),
    ]
}

/// Over its class's permits, a blame or filtered log is refused with the
/// documented 503 before it reads anything from the metadata store.
#[tokio::test]
async fn full_blame_and_log_classes_refuse_before_any_store_read() {
    let r = rig_with(one_each(), Duration::from_secs(60)).await;
    let h = r.head;
    let blame = start(&r.app, &format!("/v1/blame/{h}?path=a.txt")).await;
    let log = start(&r.app, &format!("/v1/log/{h}?path=d/b.txt")).await;
    assert_eq!(
        (blame.status(), log.status()),
        (StatusCode::OK, StatusCode::OK)
    );
    for (uri, class) in heavy(&r) {
        let before = r.meta.calls.load(Ordering::SeqCst);
        let refused = get(&r.app, &uri).await;
        assert_refused(&refused);
        assert!(refused.error().error.contains(class), "{uri}");
        assert_eq!(
            r.meta.calls.load(Ordering::SeqCst),
            before,
            "{uri} read the store"
        );
    }
    // An unfiltered log is not in the class, and other classes are apart.
    assert_eq!(
        get(&r.app, &format!("/v1/log/{h}")).await.status,
        StatusCode::OK
    );
    drop(blame);
    let before = r.meta.calls.load(Ordering::SeqCst);
    assert_eq!(
        get(&r.app, &format!("/v1/blame/{h}?path=d/b.txt"))
            .await
            .status,
        StatusCode::OK
    );
    assert!(
        r.meta.calls.load(Ordering::SeqCst) > before,
        "an admitted blame reads"
    );
    assert_refused(&get(&r.app, &format!("/v1/last-change/{h}?path=a.txt")).await);
    drop(log);
    for (uri, _) in heavy(&r) {
        assert_eq!(get(&r.app, &uri).await.status, StatusCode::OK, "{uri}");
    }
}

/// A limited answer keeps its exact length, so it is sent with
/// `Content-Length` rather than chunked, as without a limit.
#[tokio::test]
async fn limited_answers_keep_their_length() {
    use http_body::Body as _;
    let r = rig_with(one_each(), Duration::from_secs(60)).await;
    let mut uris: Vec<String> = heavy(&r).into_iter().map(|(u, _)| u).collect();
    uris.push(format!("/v1/blame/{}?path=missing.txt", r.head));
    for uri in uris {
        let resp = start(&r.app, &uri).await;
        let len = resp.body().size_hint().exact();
        let body = read(resp).await.body;
        assert_eq!(len, Some(body.len() as u64), "{uri}");
    }
    let r = rig(ClassLimit::Permits(1)).await;
    let resp = start(&r.app, SEARCH).await;
    assert!(resp.body().size_hint().exact().is_some());
}

#[tokio::test]
async fn blame_and_log_permits_are_released_on_error_and_dropped_answers() {
    let r = rig_with(one_each(), Duration::from_secs(60)).await;
    let h = r.head;
    for (bad, good) in [
        (
            format!("/v1/blame/{h}?path=missing.txt"),
            format!("/v1/blame/{h}?path=a.txt"),
        ),
        (
            "/v1/blame/nope?path=a.txt".to_string(),
            format!("/v1/blame/{h}?path=a.txt"),
        ),
        (
            format!("/v1/log/{h}?path=a.txt&limit=x"),
            format!("/v1/log/{h}?path=a.txt"),
        ),
        (
            "/v1/last-change/nope?path=a.txt".to_string(),
            format!("/v1/last-change/{h}?path=a.txt"),
        ),
    ] {
        let failed = get(&r.app, &bad).await;
        assert!(failed.status.is_client_error(), "{bad}: {}", failed.status);
        assert!(failed.headers.get(REFUSED_HEADER).is_none(), "{bad}");
        assert_eq!(get(&r.app, &good).await.status, StatusCode::OK, "{good}");
    }
    for (uri, _) in heavy(&r) {
        let held = start(&r.app, &uri).await;
        assert_refused(&get(&r.app, &uri).await);
        drop(held);
        assert_eq!(get(&r.app, &uri).await.status, StatusCode::OK, "{uri}");
    }
}

/// The first answer to `uri` that is not a read-class refusal, within ten
/// seconds: a detached blame gives its permit back when it ends, a moment
/// after the request that started it.
async fn until_admitted(app: &Router, uri: &str) -> Reply {
    let deadline = std::time::Instant::now() + Duration::from_secs(10);
    loop {
        let r = get(app, uri).await;
        if r.headers.get(REFUSED_HEADER).is_none() {
            return r;
        }
        assert!(std::time::Instant::now() < deadline, "{uri} still refused");
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
}

/// A filtered log's permit is released when its client cancels. A blame
/// goes on detached (ADR 0078) and keeps its permit until it ends, so the
/// class still counts it, then gives it back.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn blame_and_log_permits_are_released_when_the_client_cancels() {
    for i in 0..2 {
        let r = rig_with(one_each(), Duration::from_secs(60)).await;
        let (uri, class) = heavy(&r)[i].clone();
        r.gate.armed_all.store(true, Ordering::SeqCst);
        let (app, u) = (r.app.clone(), uri.clone());
        let stalled = tokio::spawn(async move { get(&app, &u).await });
        until_stalled(&r.gate).await;
        assert_refused(&get(&r.app, &uri).await);

        stalled.abort();
        assert!(stalled.await.unwrap_err().is_cancelled());
        if class == "blame" {
            assert_refused(&get(&r.app, &uri).await);
        }
        r.gate.open();
        assert_eq!(
            until_admitted(&r.app, &uri).await.status,
            StatusCode::OK,
            "{uri}"
        );
    }
}

/// As for a cancel: a timed-out filtered log gives its permit back at once,
/// a timed-out blame when it has finished in the background.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn blame_and_log_permits_are_released_when_a_request_times_out() {
    for i in 0..2 {
        let r = rig_with(one_each(), Duration::from_millis(300)).await;
        let (uri, class) = heavy(&r)[i].clone();
        r.gate.armed_all.store(true, Ordering::SeqCst);
        let (app, u) = (r.app.clone(), uri.clone());
        let stalled = tokio::spawn(async move { get(&app, &u).await });
        until_stalled(&r.gate).await;
        assert_refused(&get(&r.app, &uri).await);

        assert_eq!(stalled.await.unwrap().status, StatusCode::REQUEST_TIMEOUT);
        if class == "blame" {
            assert_refused(&get(&r.app, &uri).await);
        }
        r.gate.open();
        assert_eq!(
            until_admitted(&r.app, &uri).await.status,
            StatusCode::OK,
            "{uri}"
        );
    }
}

#[tokio::test]
async fn off_lifts_the_blame_and_log_limits() {
    let r = rig_with(ReadConcurrency::off(), Duration::from_secs(60)).await;
    for (uri, _) in heavy(&r) {
        let held: Vec<_> =
            futures_util::future::join_all((0..8).map(|_| start(&r.app, &uri))).await;
        assert!(held.iter().all(|h| h.status() == StatusCode::OK), "{uri}");
        assert_eq!(get(&r.app, &uri).await.status, StatusCode::OK, "{uri}");
    }
}

/// The server's defaults limit blame and filtered log, at least two each.
#[tokio::test]
async fn the_default_limits_blame_and_filtered_log() {
    let r = rig_with(ReadConcurrency::default(), Duration::from_secs(60)).await;
    for (uri, class) in heavy(&r) {
        let permits = match class {
            "blame" => leep_server::read_limits::default_blame_permits(),
            _ => leep_server::read_limits::default_log_filtered_permits(),
        };
        assert!(permits >= 2, "{class}");
        let held: Vec<_> =
            futures_util::future::join_all((0..permits).map(|_| start(&r.app, &uri))).await;
        assert!(held.iter().all(|h| h.status() == StatusCode::OK), "{uri}");
        assert_refused(&get(&r.app, &uri).await);
    }
}

/// With every blame and filtered-log permit held, lands, creates and cheap
/// reads go through.
#[tokio::test]
async fn lands_and_cheap_reads_go_through_while_blame_and_log_are_refused() {
    let r = rig_with(one_each(), Duration::from_secs(60)).await;
    let h = r.head;
    let blame = start(&r.app, &format!("/v1/blame/{h}?path=a.txt")).await;
    let log = start(&r.app, &format!("/v1/log/{h}?path=a.txt")).await;
    for (uri, _) in heavy(&r) {
        assert_refused(&get(&r.app, &uri).await);
    }
    for uri in [
        "/v1/refs/main".to_string(),
        format!("/v1/files/{h}"),
        format!("/v1/file/{h}?path=a.txt"),
        format!("/v1/log/{h}?limit=5"),
        format!("/v1/diff?to={h}"),
        "/v1/search/main?q=needle".into(),
    ] {
        assert_eq!(get(&r.app, &uri).await.status, StatusCode::OK, "{uri}");
    }
    let land = LandRequest {
        changeset: r.child,
        target_ref: "main".into(),
        create: None,
        land_id: None,
    };
    let req = Request::builder()
        .method(Method::POST)
        .uri("/v1/land")
        .header(header::CONTENT_TYPE, "application/json")
        .body(Body::from(serde_json::to_vec(&land).unwrap()))
        .unwrap();
    assert_eq!(send(&r.app, req).await.status, StatusCode::OK);
    drop((blame, log));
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

fn value(text: &str, name: &str, parts: &[&str]) -> f64 {
    let line = text
        .lines()
        .find(|l| l.split(['{', ' ']).next() == Some(name) && parts.iter().all(|p| l.contains(p)))
        .unwrap_or_else(|| panic!("no {name} line with {parts:?} in:\n{text}"));
    line.rsplit(' ').next().unwrap().parse().unwrap()
}

#[test]
fn permits_in_flight_and_sheds_are_counted_by_class() {
    let text = with_metrics(async {
        let r = rig(ClassLimit::Permits(1)).await;
        let held = start(&r.app, SEARCH).await;
        assert_refused(&get(&r.app, SEARCH).await);
        assert_refused(&get(&r.app, SEARCH).await);
        drop(held);
        assert_eq!(get(&r.app, SEARCH).await.status, StatusCode::OK);
    });
    let class = r#"class="search""#;
    assert_eq!(value(&text, "leep_read_class_permits", &[class]), 1.0);
    assert_eq!(value(&text, "leep_read_class_shed_total", &[class]), 2.0);
    assert_eq!(value(&text, "leep_read_class_in_flight", &[class]), 0.0);
    // Sheds are 503s in the request counter, which LeepServerErrors
    // subtracts them from; no other label carries a ref or a query.
    assert_eq!(
        value(
            &text,
            "leep_http_requests_total",
            &[r#"status="503""#, "/v1/search"]
        ),
        2.0
    );
    for line in text.lines().filter(|l| l.starts_with("leep_read_class")) {
        assert!(!line.contains("main") && !line.contains("needle"), "{line}");
    }
}

#[test]
fn admitted_and_completed_reads_are_counted_by_class() {
    let text = with_metrics(async {
        let r = rig_with(one_each(), Duration::from_secs(60)).await;
        let h = r.head;
        let held = start(&r.app, &format!("/v1/blame/{h}?path=a.txt")).await;
        assert_refused(&get(&r.app, &format!("/v1/blame/{h}?path=a.txt")).await);
        drop(held);
        let ok = format!("/v1/blame/{h}?path=a.txt");
        assert_eq!(get(&r.app, &ok).await.status, StatusCode::OK);
        let missing = format!("/v1/blame/{h}?path=missing.txt");
        assert!(get(&r.app, &missing).await.status.is_client_error());
        let log = format!("/v1/log/{h}?path=a.txt");
        assert_eq!(get(&r.app, &log).await.status, StatusCode::OK);
    });
    let blame = r#"class="blame""#;
    let log = r#"class="log_filtered""#;
    assert_eq!(value(&text, "leep_read_class_permits", &[blame]), 1.0);
    assert_eq!(value(&text, "leep_read_class_shed_total", &[blame]), 1.0);
    // The dropped answer, the 200 and the 404.
    assert_eq!(
        value(&text, "leep_read_class_admitted_total", &[blame]),
        3.0
    );
    // A 2xx whose body was dropped is still answered; the 404 is not.
    assert_eq!(
        value(&text, "leep_read_class_completed_total", &[blame]),
        2.0
    );
    assert_eq!(value(&text, "leep_read_class_in_flight", &[blame]), 0.0);
    assert_eq!(value(&text, "leep_read_class_admitted_total", &[log]), 1.0);
    assert_eq!(value(&text, "leep_read_class_completed_total", &[log]), 1.0);
    assert_eq!(value(&text, "leep_read_class_shed_total", &[log]), 0.0);
}

fn start_server(args: &[&str]) -> std::process::Output {
    std::process::Command::new(env!("CARGO_BIN_EXE_leep-server"))
        .args([
            "--listen",
            "127.0.0.1:0",
            "--meta",
            "mem://",
            "--blobs",
            "mem://",
        ])
        .args(args)
        .output()
        .unwrap()
}

#[test]
fn bad_read_limit_settings_fail_startup_with_a_clear_error() {
    let cases: [(&[&str], &str); 7] = [
        (&["--read-concurrency", "search=0"], "whole number"),
        (&["--read-concurrency", "grep=1"], "unknown class"),
        (&["--read-concurrency", "diff_large=2"], "does not limit"),
        (&["--read-concurrency", "blame=0"], "whole number"),
        (&["--read-concurrency", "search"], "CLASS=N"),
        (&["--search-pool-permits", "0"], "at least 1"),
        (&["--search-pool-permits", "lots"], "or off"),
    ];
    for (args, want) in cases {
        let out = start_server(args);
        assert!(!out.status.success(), "{args:?}");
        let err = String::from_utf8_lossy(&out.stderr);
        assert!(err.contains(want), "{args:?}: {err}");
    }
}

/// A context pack (ADR 0097) runs a code search, so it takes a `search`
/// permit: a full class sheds it at once, as it sheds a search, and it is
/// admitted again once the permit is free.
#[tokio::test]
async fn a_full_search_class_sheds_a_context_pack() {
    let r = rig(ClassLimit::Permits(1)).await;
    let context = || {
        Request::builder()
            .method("POST")
            .uri("/v1/context")
            .header(header::CONTENT_TYPE, "application/json")
            .body(Body::from(r#"{"task":"find the needle"}"#))
            .unwrap()
    };
    let held = start(&r.app, SEARCH).await;
    assert_eq!(held.status(), StatusCode::OK);
    assert_refused(&send(&r.app, context()).await);
    assert_eq!(read(held).await.status, StatusCode::OK);
    let ok = send(&r.app, context()).await;
    assert_eq!(
        ok.status,
        StatusCode::OK,
        "{}",
        String::from_utf8_lossy(&ok.body)
    );
}

fn post_json(uri: &str, body: serde_json::Value) -> Request<Body> {
    Request::builder()
        .method(Method::POST)
        .uri(uri)
        .header(header::CONTENT_TYPE, "application/json")
        .body(Body::from(body.to_string()))
        .unwrap()
}

/// `POST /v1/land/check` is the `land_check` class (ADR 0060 section 3): a
/// check that holds the only permit sheds the next at once, before it
/// reads anything; once it answers, checks run again.
#[tokio::test]
async fn a_full_land_check_class_refuses_the_next_check() {
    let r = rig_with(
        ReadConcurrency {
            land_check: ClassLimit::Permits(1),
            ..ReadConcurrency::off()
        },
        Duration::from_secs(60),
    )
    .await;
    let body = serde_json::json!({ "changeset": r.child, "target_ref": "main" });
    r.gate.armed_all.store(true, Ordering::SeqCst);
    let app = r.app.clone();
    let first_body = body.clone();
    let first =
        tokio::spawn(async move { send(&app, post_json("/v1/land/check", first_body)).await });
    until_stalled(&r.gate).await;
    let before = r.meta.calls.load(Ordering::SeqCst);
    let refused = send(&r.app, post_json("/v1/land/check", body.clone())).await;
    assert_refused(&refused);
    assert_eq!(
        r.meta.calls.load(Ordering::SeqCst),
        before,
        "a shed check reads nothing"
    );
    r.gate.open();
    let done = first.await.unwrap();
    assert_eq!(
        done.status,
        StatusCode::OK,
        "{:?}",
        String::from_utf8_lossy(&done.body)
    );
    let again = send(&r.app, post_json("/v1/land/check", body)).await;
    assert_eq!(again.status, StatusCode::OK);
    assert_eq!(
        r.meta.get_ref("main").await.unwrap(),
        Some(r.head),
        "no check moved the ref"
    );
}

/// Reads of `held` after the first wait while armed, after saying so on
/// `entered`: a blame reads the asked version once to count its lines,
/// then again in its replay.
struct HeldBlobs {
    inner: MemoryBlobStore,
    held: std::sync::Mutex<Option<Hash>>,
    reads: AtomicUsize,
    entered: Notify,
    release: Semaphore,
}

impl HeldBlobs {
    async fn pass(&self, hashes: &[Hash]) {
        let h = *self.held.lock().unwrap();
        if h.is_some_and(|h| hashes.contains(&h)) && self.reads.fetch_add(1, Ordering::SeqCst) > 0 {
            self.entered.notify_one();
            let _ = self.release.acquire().await;
        }
    }
}

#[async_trait::async_trait]
impl leep_core::BlobStore for HeldBlobs {
    async fn put_with_hash(&self, hash: Hash, data: Bytes) -> Result<()> {
        self.inner.put_with_hash(hash, data).await
    }
    async fn get(&self, hash: &Hash) -> Result<Option<Bytes>> {
        self.pass(std::slice::from_ref(hash)).await;
        self.inner.get(hash).await
    }
    async fn get_many(&self, hashes: &[Hash]) -> Result<Vec<Option<Bytes>>> {
        self.pass(hashes).await;
        self.inner.get_many(hashes).await
    }
    async fn list_page(
        &self,
        after: Option<Hash>,
        limit: usize,
    ) -> Result<Vec<leep_core::store::BlobMeta>> {
        self.inner.list_page(after, limit).await
    }
    async fn delete(&self, hash: &Hash) -> Result<()> {
        self.inner.delete(hash).await
    }
}

/// A file of short lines, which a blame replay holds more for than its
/// bytes say.
fn short_lines(tag: char) -> String {
    (0..300_000).map(|i| format!("{tag}{}\n", i % 7)).collect()
}

/// A repository with a blame memory budget that fits one replay of a
/// [`short_lines`] file, not two, and one such file per tag, with
/// `small.txt`; behind the read classes, with `slots` detached blames.
async fn budget_rig(slots: usize, tags: &[char]) -> (Router, Arc<HeldBlobs>, ChangesetId, Repo) {
    let blobs = Arc::new(HeldBlobs {
        inner: MemoryBlobStore::new(),
        held: Default::default(),
        reads: AtomicUsize::new(0),
        entered: Notify::new(),
        release: Semaphore::new(0),
    });
    let repo = Repo::new(blobs.clone(), Arc::new(MemoryMetaStore::new()))
        .with_blame_memory(100 << 20)
        .with_detached_blames(slots);
    let mut head = commit(&repo, &[], "small.txt", "s\n").await;
    for &t in tags {
        head = commit(&repo, &[head], &format!("{t}.txt"), &short_lines(t)).await;
    }
    let config = leep_server::reload::ConfigHandle::fixed(
        leep_server::reload::RuntimeConfig::fixed(None, None, None, None, None),
    );
    let app = leep_server::router_with_read_limits(
        repo.clone(),
        1 << 20,
        leep_server::limits::BodyLimits::under(1 << 20),
        Duration::from_secs(60),
        config,
        leep_server::ReadyOptions::default(),
        ReadConcurrency {
            blame: ClassLimit::Permits(2),
            ..ReadConcurrency::off()
        },
    );
    *blobs.held.lock().unwrap() = Some(Hash::of_blob(short_lines(tags[0]).as_bytes()));
    (app, blobs, head, repo)
}

/// Wait for `cond`, failing with `what` after a minute.
async fn until(what: &str, cond: impl Fn() -> bool) {
    let deadline = std::time::Instant::now() + Duration::from_secs(60);
    while !cond() {
        assert!(std::time::Instant::now() < deadline, "{what}");
        tokio::time::sleep(Duration::from_millis(5)).await;
    }
}

fn blame_of(app: &Router, head: ChangesetId, path: &str) -> tokio::task::JoinHandle<Reply> {
    let (app, uri) = (app.clone(), format!("/v1/blame/{head}?path={path}"));
    tokio::spawn(async move { get(&app, &uri).await })
}

/// With a memory budget for blame replays, a detached blame that waits
/// for memory gives its read-class permit back: one large blame running
/// and one waiting leave room in a class of two for a small blame.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn large_blames_waiting_for_memory_leave_the_blame_class_free() {
    let (app, blobs, head, repo) = budget_rig(8, &['a', 'b']).await;
    // The first reserves its memory and stalls reading its replay.
    let first = blame_of(&app, head, "a.txt");
    tokio::time::timeout(Duration::from_secs(10), blobs.entered.notified())
        .await
        .expect("the first blame reached its replay");
    // The second waits for memory, its permit given back.
    let second = blame_of(&app, head, "b.txt");
    until("the second blame waits for memory", || {
        repo.blame_memory_queued() == 1
    })
    .await;
    assert!(!second.is_finished());
    let small = get(&app, &format!("/v1/blame/{head}?path=small.txt")).await;
    assert_eq!(small.status, StatusCode::OK);
    *blobs.held.lock().unwrap() = None;
    blobs.release.close();
    assert_eq!(first.await.unwrap().status, StatusCode::OK);
    assert_eq!(second.await.unwrap().status, StatusCode::OK);
}

/// With every flight slot taken, a large blame that cannot have its memory
/// at once is refused with the class's 503, and a small one still runs.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn with_every_slot_taken_a_large_blame_is_refused() {
    let (app, blobs, head, _repo) = budget_rig(1, &['a', 'b']).await;
    let first = blame_of(&app, head, "a.txt");
    tokio::time::timeout(Duration::from_secs(10), blobs.entered.notified())
        .await
        .expect("the first blame reached its replay");
    let small = get(&app, &format!("/v1/blame/{head}?path=small.txt")).await;
    assert_eq!(small.status, StatusCode::OK);
    let refused = get(&app, &format!("/v1/blame/{head}?path=b.txt")).await;
    assert_eq!(refused.status, StatusCode::SERVICE_UNAVAILABLE);
    assert_eq!(refused.headers[REFUSED_HEADER], REFUSED_READ_CLASS);
    assert!(refused.headers.contains_key(header::RETRY_AFTER));
    assert!(refused.error().error.contains("--blame-memory"));
    *blobs.held.lock().unwrap() = None;
    blobs.release.close();
    assert_eq!(first.await.unwrap().status, StatusCode::OK);
    assert_eq!(
        get(&app, &format!("/v1/blame/{head}?path=b.txt"))
            .await
            .status,
        StatusCode::OK
    );
}

/// A client asking again for a blame that waits for memory joins it, and
/// takes neither a flight slot nor a permit while it waits.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn asking_again_for_a_waiting_blame_joins_it() {
    let (app, blobs, head, repo) = budget_rig(2, &['a', 'b', 'c']).await;
    let first = blame_of(&app, head, "a.txt");
    tokio::time::timeout(Duration::from_secs(10), blobs.entered.notified())
        .await
        .expect("the first blame reached its replay");
    let waiting = blame_of(&app, head, "b.txt");
    until("the blame waits for memory", || {
        repo.blame_memory_queued() == 1
    })
    .await;
    // A joiner is admitted by the class before it sees the flight waiting and
    // gives its permit back, so two joiners arriving at once can still find
    // the class full; the second is sent once the first has joined (its
    // permit is given back before it is counted).
    let again = blame_of(&app, head, "b.txt");
    until("the first joins", || repo.blame_joins() == 1).await;
    let again2 = blame_of(&app, head, "b.txt");
    until("the second joins", || repo.blame_joins() == 2).await;
    assert!(
        !again.is_finished() && !again2.is_finished(),
        "both requests wait on the waiting blame"
    );
    assert_eq!(repo.blame_memory_queued(), 1);
    // Both slots are taken; a third large file is refused, a small one runs.
    let refused = get(&app, &format!("/v1/blame/{head}?path=c.txt")).await;
    assert_eq!(refused.status, StatusCode::SERVICE_UNAVAILABLE);
    let small = get(&app, &format!("/v1/blame/{head}?path=small.txt")).await;
    assert_eq!(small.status, StatusCode::OK);
    *blobs.held.lock().unwrap() = None;
    blobs.release.close();
    for t in [first, waiting, again, again2] {
        assert_eq!(t.await.unwrap().status, StatusCode::OK);
    }
}
