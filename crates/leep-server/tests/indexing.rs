//! Index-backed reads behind a lagging index (ADR 0058) through the router:
//! `Leep-Indexing: retry` gets 503 with `Retry-After`, `stale-ok` an answer
//! at the newest indexed ancestor, and every indexed read says how much it
//! scanned without the index.

use std::collections::BTreeMap;
use std::sync::Arc;
use std::time::Duration;

use axum::body::Body;
use axum::http::{Request, StatusCode};
use axum::Router;
use bytes::Bytes;
use http_body_util::BodyExt;
use leep_core::api::*;
use leep_core::memory::{MemoryBlobStore, MemoryMetaStore};
use leep_core::{
    BlobStore, Changeset, ChangesetId, FileChange, FileKind, LeaseClaim, LeaseKey, LeaseTiming,
    MetaStore, RepoPath,
};
use leep_derive::derived::{self, HistoryTree};
use leep_derive::indexing::{
    Budgets, IndexGroup, IndexLeaseConfig, IndexLeases, IndexMode, IndexPolicy,
};
use leep_derive::Repo;
use leep_server::read_limits::{ClassLimit, ReadConcurrency};
use metrics_exporter_prometheus::{PrometheusBuilder, PrometheusHandle};
use tower::ServiceExt;

struct Fixture {
    repo: Repo,
    ids: Vec<ChangesetId>,
}

/// A chain of `n` changesets editing `f` (and `g` every third), indexed up
/// to `indexed`, with every index lease held by a live holder.
async fn fixture(n: usize, indexed: usize) -> Fixture {
    let meta = Arc::new(MemoryMetaStore::new().with_lease_clock(Arc::new(|| 5_000)));
    let blobs = Arc::new(MemoryBlobStore::new());
    let repo = Repo::new(blobs.clone(), meta.clone());
    let mut ids = Vec::new();
    for i in 0..n {
        let mut changes = BTreeMap::new();
        for (path, every) in [("f", 1), ("g", 3)] {
            if i % every == 0 {
                let body = format!("line {i}\nneedle {i}\n");
                let content = blobs.put(Bytes::from(body.clone())).await.unwrap();
                changes.insert(
                    RepoPath::new(path).unwrap(),
                    FileChange::Modify {
                        content,
                        kind: FileKind::Regular,
                        size: body.len() as u64,
                    },
                );
            }
        }
        let id = repo
            .create_changeset(Changeset {
                parents: ids.last().copied().into_iter().collect(),
                author: format!("dev{}", i % 2),
                timestamp: i as i64,
                message: format!("c{i}"),
                changes,
                extra: BTreeMap::new(),
            })
            .await
            .unwrap();
        ids.push(id);
    }
    derived::derive::<HistoryTree>(&repo, ids[indexed])
        .await
        .unwrap();
    derived::derive::<derived::LogFilterIndex>(&repo, ids[indexed])
        .await
        .unwrap();
    repo.derive_search(ids[indexed]).await.unwrap();
    let timing = LeaseTiming {
        ttl: Duration::from_secs(15),
        stale_after: Duration::from_secs(6),
    };
    for g in IndexGroup::ALL {
        let key = LeaseKey::index(g.lease_name());
        meta.acquire_lease(
            &LeaseClaim {
                key: &key,
                holder: "indexer",
                address: "",
                protocol: 1,
                meta: "{\"rate\":10.0,\"backlog\":0}",
            },
            timing,
        )
        .await
        .unwrap();
    }
    Fixture { repo, ids }
}

fn router(repo: &Repo, budgets: Budgets) -> Router {
    let leases = IndexLeases::new(repo.meta().clone(), IndexLeaseConfig::new("query", ""));
    let policy = IndexPolicy::new(IndexMode::Off, leases)
        .with_budgets(budgets)
        .with_index_wait(Duration::ZERO, 4);
    leep_server::router(repo.clone().with_index_policy(Arc::new(policy)))
}

struct Reply {
    status: StatusCode,
    headers: axum::http::HeaderMap,
    body: Vec<u8>,
}

async fn get(app: &Router, uri: &str, indexing: Option<&str>) -> Reply {
    let mut req = Request::builder().uri(uri);
    if let Some(v) = indexing {
        req = req.header(INDEXING_HEADER, v);
    }
    let resp = app
        .clone()
        .oneshot(req.body(Body::empty()).unwrap())
        .await
        .unwrap();
    let (parts, body) = resp.into_parts();
    Reply {
        status: parts.status,
        headers: parts.headers,
        body: body.collect().await.unwrap().to_bytes().to_vec(),
    }
}

fn json<T: serde::de::DeserializeOwned>(r: &Reply) -> T {
    serde_json::from_slice(&r.body)
        .unwrap_or_else(|e| panic!("{e}: {}", String::from_utf8_lossy(&r.body)))
}

fn scanned(r: &Reply) -> u64 {
    r.headers[INDEX_SCANNED_HEADER]
        .to_str()
        .unwrap()
        .parse()
        .unwrap()
}

#[tokio::test]
async fn retry_gets_503_with_retry_after_and_stale_ok_an_older_answer() {
    let fx = fixture(40, 9).await;
    let tip = *fx.ids.last().unwrap();
    let app = router(
        &fx.repo,
        Budgets {
            scan: 5,
            blame: 5,
            search_files: 0,
            ..Budgets::default()
        },
    );
    let plain = leep_server::router(fx.repo.clone());
    for uri in [
        format!("/v1/log/{tip}?path=g&limit=3"),
        format!("/v1/log/{tip}?author=dev1&limit=3"),
        format!("/v1/last-change/{tip}?path=g"),
        format!("/v1/blame/{tip}?path=f"),
        format!("/v1/search/{tip}?q=needle"),
    ] {
        let r = get(&app, &uri, Some("retry")).await;
        assert_eq!(r.status, StatusCode::SERVICE_UNAVAILABLE, "{uri}");
        let retry: u64 = r.headers["retry-after"].to_str().unwrap().parse().unwrap();
        assert!((1..=30).contains(&retry), "{uri}: {retry}");
        let hint = r.headers[INDEXING_HEADER].to_str().unwrap();
        assert!(
            hint.starts_with("kind=") && hint.contains("; behind="),
            "{hint}"
        );
        let e: ErrorResponse = json(&r);
        assert_eq!(e.code.as_deref(), Some("indexing"), "{uri}");
        let info = e.indexing.expect("indexing details");
        assert!(e.error.starts_with("indexing: "), "{}", e.error);
        assert_eq!(info.retry_after_ms, retry * 1000);
        if !uri.contains("/search/") {
            assert_eq!(info.behind, 30, "{uri}");
        }

        // stale-ok: 200 at the newest indexed first-parent ancestor.
        let r = get(&app, &uri, Some("stale-ok")).await;
        assert_eq!(
            r.status,
            StatusCode::OK,
            "{uri}: {}",
            String::from_utf8_lossy(&r.body)
        );
        let v: serde_json::Value = json(&r);
        assert_eq!(v["answered_at"], fx.ids[9].to_string(), "{uri}");
        assert_eq!(v["behind"], 30);
        // ... equal to the query at that changeset.
        let at_uri = uri.replace(&tip.to_string(), &fx.ids[9].to_string());
        let want: serde_json::Value = json(&get(&plain, &at_uri, None).await);
        let mut got = v.clone();
        got.as_object_mut().unwrap().remove("answered_at");
        got.as_object_mut().unwrap().remove("behind");
        if let Some(s) = got.get_mut("stats") {
            *s = want["stats"].clone();
        }
        let mut want = want;
        if want.get("next").is_some() {
            // Cursors differ in text (a stale one pins its changeset).
            want.as_object_mut().unwrap().remove("next");
            assert!(got.as_object_mut().unwrap().remove("next").is_some());
        }
        assert_eq!(got, want, "{uri}");
    }
}

#[tokio::test]
async fn within_budget_answers_equal_the_indexed_ones_and_say_what_they_scanned() {
    let fx = fixture(30, 24).await;
    let tip = *fx.ids.last().unwrap();
    let app = router(&fx.repo, Budgets::default());
    let reference = fixture(30, 29).await;
    let full = leep_server::router(reference.repo.clone());
    for uri in [
        format!("/v1/log/{tip}?path=g&limit=4"),
        format!("/v1/log/{tip}?path=f&follow=true&limit=4"),
        format!("/v1/log/{tip}?author=dev1&limit=4"),
        format!("/v1/last-change/{tip}?path=g"),
        format!("/v1/blame/{tip}?path=g"),
    ] {
        let r = get(&app, &uri, Some("retry")).await;
        assert_eq!(r.status, StatusCode::OK, "{uri}");
        let want = get(&full, &uri, None).await;
        let (a, b): (serde_json::Value, serde_json::Value) = (json(&r), json(&want));
        assert_eq!(a.get("next").is_some(), b.get("next").is_some(), "{uri}");
        let strip = |mut v: serde_json::Value| {
            v.as_object_mut().unwrap().remove("next");
            v
        };
        assert_eq!(strip(a), strip(b), "{uri}");
        if !uri.contains("author") {
            assert!(scanned(&r) > 0, "{uri}");
        }
        // Without a header too, the same answer.
        assert_eq!(get(&app, &uri, None).await.status, StatusCode::OK);
    }
    // A fully indexed read scanned nothing.
    let r = get(&full, &format!("/v1/log/{tip}?path=g"), Some("retry")).await;
    assert_eq!(scanned(&r), 0);
}

#[tokio::test]
async fn old_clients_get_larger_budgets_and_the_ready_feature_is_listed() {
    let fx = fixture(40, 9).await;
    let tip = *fx.ids.last().unwrap();
    let app = router(
        &fx.repo,
        Budgets {
            scan: 5,
            legacy_factor: 8,
            ..Budgets::default()
        },
    );
    let uri = format!("/v1/log/{tip}?path=g");
    assert_eq!(
        get(&app, &uri, Some("retry")).await.status,
        StatusCode::SERVICE_UNAVAILABLE
    );
    let r = get(&app, &uri, None).await;
    assert_eq!(r.status, StatusCode::OK);
    assert_eq!(scanned(&r), 30);
    let ready: ReadyResponse = json(&get(&app, "/v1/ready", None).await);
    assert!(ready.features.iter().any(|f| f == FEATURE_INDEXING_RETRY));
}

/// Search rows in the store, of both kinds.
async fn search_rows(meta: &dyn MetaStore) -> usize {
    let mut n = 0;
    for kind in [
        leep_derive::search::TREE_KIND,
        leep_derive::search::BLOB_KIND,
    ] {
        n += meta
            .list_derived(kind, None, usize::MAX)
            .await
            .unwrap()
            .len();
    }
    n
}

/// A child of `base` with 300 files that no search row covers.
async fn wide_child(repo: &Repo, base: ChangesetId) -> ChangesetId {
    let mut changes = BTreeMap::new();
    for d in 0..30 {
        for f in 0..10 {
            let body = format!("needle {d} {f}\n");
            let content = repo.blobs().put(Bytes::from(body.clone())).await.unwrap();
            changes.insert(
                RepoPath::new(format!("w/d{d}/f{f}")).unwrap(),
                FileChange::Modify {
                    content,
                    kind: FileKind::Regular,
                    size: body.len() as u64,
                },
            );
        }
    }
    repo.create_changeset(Changeset {
        parents: vec![base],
        author: "dev0".into(),
        timestamp: 9,
        message: "wide".into(),
        changes,
        extra: BTreeMap::new(),
    })
    .await
    .unwrap()
}

/// A search whose unindexed files exceed the budget is a 503 and stores
/// nothing; within the budget it answers from rows computed in memory, and
/// still stores nothing.
#[tokio::test]
async fn search_over_budget_is_503_and_no_search_stores_rows() {
    let fx = fixture(3, 2).await;
    let tip = wide_child(&fx.repo, *fx.ids.last().unwrap()).await;
    let meta = fx.repo.meta().clone();
    let before = search_rows(meta.as_ref()).await;
    let uri = format!("/v1/search/{tip}?q=needle%207%20");
    let tight = router(
        &fx.repo,
        Budgets {
            search_files: 20,
            ..Budgets::default()
        },
    );
    let r = get(&tight, &uri, Some("retry")).await;
    assert_eq!(r.status, StatusCode::SERVICE_UNAVAILABLE);
    let e: ErrorResponse = json(&r);
    assert_eq!(e.code.as_deref(), Some("indexing"));
    assert_eq!(search_rows(meta.as_ref()).await, before);
    let roomy = router(&fx.repo, Budgets::default());
    let r = get(&roomy, &uri, Some("retry")).await;
    assert_eq!(r.status, StatusCode::OK);
    let v: SearchResponse = json(&r);
    assert_eq!(v.matches.len(), 10);
    assert_eq!(scanned(&r), 300);
    assert_eq!(search_rows(meta.as_ref()).await, before);
}

/// One search at once, behind an index that lacks the rows of `tip` until
/// [`Lagging::catch_up`], with a wait of `wait` for clients that send no
/// header.
struct Lagging {
    app: Router,
    repo: Repo,
    metrics: PrometheusHandle,
    /// Searched without a wait: its rows are stored.
    ready: String,
    /// Searched only after a wait.
    behind: String,
    tip: ChangesetId,
}

impl Lagging {
    async fn new(metrics: PrometheusHandle, wait: Duration) -> Lagging {
        Self::with(metrics, wait, 4, Duration::from_secs(120)).await
    }

    /// [`Lagging::new`] with `waiters` places to wait in and `timeout` for
    /// each request.
    async fn with(
        metrics: PrometheusHandle,
        wait: Duration,
        waiters: usize,
        timeout: Duration,
    ) -> Lagging {
        let fx = fixture(4, 2).await;
        let base = *fx.ids.last().unwrap();
        fx.repo.derive_search(base).await.unwrap();
        let tip = wide_child(&fx.repo, base).await;
        let leases = IndexLeases::new(fx.repo.meta().clone(), IndexLeaseConfig::new("query", ""));
        let policy = IndexPolicy::new(IndexMode::Off, leases)
            .with_budgets(Budgets {
                search_files: 20,
                // Less than the two changesets whose history is not indexed.
                scan: 1,
                ..Budgets::default()
            })
            .with_index_wait(wait, waiters)
            .with_request_timeout(timeout);
        let app = leep_server::router_with_read_limits(
            fx.repo.clone().with_index_policy(Arc::new(policy)),
            1 << 20,
            leep_server::limits::BodyLimits::under(1 << 20),
            timeout,
            leep_server::reload::ConfigHandle::fixed(leep_server::reload::RuntimeConfig::fixed(
                None, None, None, None, None,
            )),
            leep_server::ReadyOptions::default(),
            ReadConcurrency {
                search: ClassLimit::Permits(1),
                ..ReadConcurrency::off()
            },
        );
        Lagging {
            app,
            repo: fx.repo,
            metrics,
            ready: format!("/v1/search/{base}?q=needle"),
            behind: format!("/v1/search/{tip}?q=needle%207%20"),
            tip,
        }
    }

    fn metric(&self, name: &str) -> f64 {
        let text = self.metrics.render();
        let line = |l: &&str| {
            l.split(['{', ' ']).next() == Some(name)
                && (!l.contains("class=") || l.contains("class=\"search\""))
        };
        text.lines()
            .find(line)
            .map_or(0.0, |l| l.rsplit(' ').next().unwrap().parse().unwrap())
    }

    /// Run `search` until it waits for the indexer.
    async fn until_waiting<T>(&self, search: &mut (impl std::future::Future<Output = T> + Unpin)) {
        let started = std::time::Instant::now();
        while self.metric("leep_query_index_waiters") < 1.0 {
            let r = tokio::time::timeout(Duration::from_millis(5), &mut *search).await;
            assert!(r.is_err(), "answered without a wait");
            assert!(started.elapsed() < Duration::from_secs(60), "never waited");
        }
    }

    async fn catch_up(&self) {
        self.repo.derive_search(self.tip).await.unwrap();
    }

    /// A search whose answer is not read yet, which holds the one permit.
    async fn hold(&self) -> axum::response::Response {
        let r = self.unread(&self.ready, Some("retry")).await;
        assert_eq!(r.status(), StatusCode::OK);
        r
    }

    /// An answer with its body not read yet.
    async fn unread(&self, uri: &str, freshness: Option<&str>) -> axum::response::Response {
        let mut req = Request::builder().uri(uri);
        if let Some(f) = freshness {
            req = req.header(INDEXING_HEADER, f);
        }
        let req = req.body(Body::empty()).unwrap();
        self.app.clone().oneshot(req).await.unwrap()
    }
}

/// Run `test` on one thread with a recorder of its own.
fn measured<F: std::future::Future<Output = ()>>(test: impl FnOnce(PrometheusHandle) -> F) {
    let recorder = PrometheusBuilder::new().build_recorder();
    let handle = recorder.handle();
    metrics::with_local_recorder(&recorder, || {
        tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap()
            .block_on(test(handle))
    });
}

fn assert_class_full(r: &Reply) {
    assert_eq!(r.status, StatusCode::SERVICE_UNAVAILABLE);
    assert_eq!(r.headers[REFUSED_HEADER], REFUSED_READ_CLASS);
    let secs: u64 = r.headers["retry-after"].to_str().unwrap().parse().unwrap();
    assert!((1..=10).contains(&secs), "Retry-After {secs}");
    let e: ErrorResponse = json(r);
    assert_eq!(e.code.as_deref(), Some("unavailable"));
}

/// A search without the header waits for the indexer without its permit:
/// others are answered meanwhile, and it is answered once the index is
/// there.
#[test]
fn a_search_that_waits_for_the_index_leaves_its_place_to_others() {
    measured(|m| async move {
        let l = Lagging::new(m, Duration::from_secs(60)).await;
        let mut old = Box::pin(get(&l.app, &l.behind, None));
        l.until_waiting(&mut old).await;
        assert_eq!(l.metric("leep_read_class_in_flight"), 0.0);
        for freshness in [Some("retry"), Some("stale-ok"), None] {
            let r = get(&l.app, &l.ready, freshness).await;
            assert_eq!(r.status, StatusCode::OK, "{freshness:?}");
        }
        // The class still bounds the others.
        let held = l.hold().await;
        assert_eq!(l.metric("leep_read_class_in_flight"), 1.0);
        assert_class_full(&get(&l.app, &l.ready, Some("retry")).await);
        drop(held);

        l.catch_up().await;
        let r = old.await;
        assert_eq!(r.status, StatusCode::OK);
        assert_eq!(json::<SearchResponse>(&r).matches.len(), 10);
        assert_eq!(l.metric("leep_read_class_in_flight"), 0.0);
        assert_eq!(l.metric("leep_read_class_shed_total"), 1.0);
        drop(l.hold().await);
    });
}

/// After its wait a search has a permit again before it goes on: the next
/// one that frees, ahead of a new search.
#[test]
fn a_search_takes_the_next_place_that_frees_after_its_wait() {
    measured(|m| async move {
        let l = Lagging::new(m, Duration::from_secs(60)).await;
        let mut old = Box::pin(get(&l.app, &l.behind, None));
        l.until_waiting(&mut old).await;
        let held = l.hold().await;
        l.catch_up().await;
        // Its wait looks at the index once a second, then ends.
        let more = tokio::time::timeout(Duration::from_secs(3), &mut old).await;
        assert!(more.is_err(), "it went on without a permit");
        drop(held);
        assert_class_full(&get(&l.app, &l.ready, Some("retry")).await);
        assert_eq!(old.await.status, StatusCode::OK);
        assert_eq!(l.metric("leep_read_class_in_flight"), 0.0);
        drop(l.hold().await);
    });
}

/// The permit it took after its wait is held until its answer is sent, like
/// any other search's.
#[test]
fn a_search_holds_its_place_after_its_wait() {
    measured(|m| async move {
        let l = Lagging::new(m, Duration::from_secs(60)).await;
        let mut old = Box::pin(l.unread(&l.behind, None));
        l.until_waiting(&mut old).await;
        l.catch_up().await;
        let answer = old.await;
        assert_eq!(answer.status(), StatusCode::OK);
        assert_eq!(l.metric("leep_read_class_in_flight"), 1.0);
        assert_class_full(&get(&l.app, &l.ready, Some("retry")).await);
        drop(answer);
        assert_eq!(l.metric("leep_read_class_in_flight"), 0.0);
        drop(l.hold().await);
    });
}

/// A search that queues for its permit keeps its place among
/// `--index-waiters`, so no more than that many queue: the class refuses
/// the next search, and a log finds no place to wait in.
#[test]
fn searches_that_queue_for_a_place_count_as_index_waiters() {
    measured(|m| async move {
        let l = Lagging::with(m, Duration::from_secs(60), 1, Duration::from_secs(120)).await;
        let mut old = Box::pin(get(&l.app, &l.behind, None));
        l.until_waiting(&mut old).await;
        let held = l.hold().await;
        l.catch_up().await;
        let more = tokio::time::timeout(Duration::from_secs(3), &mut old).await;
        assert!(more.is_err(), "it went on without a permit");
        assert_eq!(l.metric("leep_query_index_waiters"), 1.0);
        assert_class_full(&get(&l.app, &l.behind, None).await);
        assert_eq!(l.metric("leep_query_index_wait_refused_total"), 0.0);
        let log = format!("/v1/log/{}?path=g", l.tip);
        assert_eq!(get(&l.app, &log, None).await.status, StatusCode::OK);
        assert_eq!(l.metric("leep_query_index_wait_refused_total"), 1.0);
        drop(held);
        assert_eq!(old.await.status, StatusCode::OK);
        assert_eq!(l.metric("leep_query_index_waiters"), 0.0);
    });
}

/// It queues no longer than its request may take: it is refused with a
/// `Retry-After` before the request times out.
#[test]
fn a_search_stops_queueing_before_its_request_times_out() {
    measured(|m| async move {
        let l = Lagging::with(m, Duration::from_secs(60), 4, Duration::from_secs(5)).await;
        let mut old = Box::pin(get(&l.app, &l.behind, None));
        l.until_waiting(&mut old).await;
        let held = l.hold().await;
        l.catch_up().await;
        assert_class_full(&old.await);
        drop(held);
    });
}

/// Without a permit within `--index-wait` again it is refused as by a full
/// class, and holds nothing.
#[test]
fn a_search_without_a_place_after_its_wait_is_refused() {
    measured(|m| async move {
        let l = Lagging::new(m, Duration::from_secs(2)).await;
        let mut old = Box::pin(get(&l.app, &l.behind, None));
        l.until_waiting(&mut old).await;
        let held = l.hold().await;
        assert_class_full(&old.await);
        assert_eq!(l.metric("leep_read_class_in_flight"), 1.0);
        assert_eq!(l.metric("leep_query_index_waiters"), 0.0);
        drop(held);
        drop(l.hold().await);
        assert_eq!(l.metric("leep_read_class_in_flight"), 0.0);
    });
}

/// A client that goes away during the wait holds no permit, so none is
/// given back for it: the class admits one search after it, not two.
#[test]
fn a_search_cancelled_in_its_wait_gives_back_no_place_twice() {
    measured(|m| async move {
        let l = Lagging::new(m, Duration::from_secs(60)).await;
        let mut old = Box::pin(get(&l.app, &l.behind, None));
        l.until_waiting(&mut old).await;
        drop(old);
        assert_eq!(l.metric("leep_query_index_waiters"), 0.0);
        assert_eq!(l.metric("leep_read_class_in_flight"), 0.0);
        let held = l.hold().await;
        assert_class_full(&get(&l.app, &l.ready, Some("retry")).await);
        drop(held);
    });
}
