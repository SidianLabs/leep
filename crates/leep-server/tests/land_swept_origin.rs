//! A server copy whose original the changeset sweep deleted (ADR 0059),
//! landed on a ref that needs a review: the missing original never counts
//! as reviewed, so the land is refused for the review it lacks, not let
//! through and not answered 404.

use std::collections::BTreeMap;
use std::sync::Arc;
use std::time::Duration;

use axum::body::Body;
use axum::http::{header, Method, Request, StatusCode};
use axum::Router;
use bytes::Bytes;
use http_body_util::BodyExt;
use leep_core::api::{AddReviewRequest, ErrorResponse, LandRequest, LandResponse, RebaseResponse};
use leep_core::memory::{MemoryBlobStore, MemoryMetaStore};
use leep_core::review::{Verdict, NEEDS_REVIEW_MARKER};
use leep_core::{Changeset, ChangesetId, FileChange, FileKind, MetaStore, RepoPath};
use leep_derive::changeset_sweep::{self, SweepOptions};
use leep_derive::gc::SystemClock;
use leep_derive::Repo;
use leep_server::auth::{hash_token, Auth};
use leep_server::review::{RequireReview, ReviewPolicy, ReviewService};
use tower::ServiceExt;

async fn commit(r: &Repo, parents: &[ChangesetId], path: &str) -> ChangesetId {
    let content = r.put_blob(Bytes::from(path.to_string())).await.unwrap();
    let changes = BTreeMap::from([(
        RepoPath::new(path).unwrap(),
        FileChange::Modify {
            content,
            kind: FileKind::Regular,
            size: path.len() as u64,
        },
    )]);
    r.create_changeset(Changeset {
        parents: parents.to_vec(),
        author: "t".into(),
        timestamp: 1_700_000_000,
        message: path.to_string(),
        changes,
        extra: BTreeMap::new(),
    })
    .await
    .unwrap()
}

fn landed(resp: LandResponse) -> ChangesetId {
    match resp {
        LandResponse::Landed { landed, .. } => landed,
        other => panic!("expected a land: {other:?}"),
    }
}

fn auth() -> Auth {
    let tokens: Vec<_> = ["alice", "bob"]
        .iter()
        .map(|n| serde_json::json!({ "name": n, "role": "write", "hash": hash_token(&format!("tok-{n}")) }))
        .collect();
    Auth::parse(&serde_json::json!({ "tokens": tokens }).to_string()).unwrap()
}

/// The server: `main` needs a review.
fn app(blobs: Arc<MemoryBlobStore>, meta: Arc<MemoryMetaStore>) -> Router {
    let policy = ReviewPolicy::parse(r#"{ "refs": ["main"] }"#).unwrap();
    let a = auth();
    let svc = Arc::new(ReviewService::new(a.reviewers(), policy.rules));
    let repo = Repo::new(blobs, meta)
        .with_land_policy(Arc::new(RequireReview::new(svc.clone(), policy.refs)));
    leep_server::router_with_review(repo, 1 << 20, Some(a), None, Some(svc))
}

async fn post(
    app: &Router,
    uri: &str,
    who: &str,
    body: &impl serde::Serialize,
) -> (StatusCode, Vec<u8>) {
    let req = Request::builder()
        .method(Method::POST)
        .uri(uri)
        .header(header::CONTENT_TYPE, "application/json")
        .header(header::AUTHORIZATION, format!("Bearer tok-{who}"))
        .body(Body::from(serde_json::to_vec(body).unwrap()))
        .unwrap();
    let resp = app.clone().oneshot(req).await.unwrap();
    let status = resp.status();
    (
        status,
        resp.into_body()
            .collect()
            .await
            .unwrap()
            .to_bytes()
            .to_vec(),
    )
}

async fn land(app: &Router, id: ChangesetId) -> (StatusCode, Vec<u8>) {
    let req = LandRequest {
        changeset: id,
        target_ref: "main".into(),
        create: None,
        land_id: None,
        expect: None,
    };
    post(app, "/v1/land", "alice", &req).await
}

async fn approve(app: &Router, id: ChangesetId, who: &str) {
    let req = AddReviewRequest {
        verdict: Verdict::Approve,
        comment: String::new(),
        reviewer: None,
        source: None,
    };
    let (status, body) = post(app, &format!("/v1/changesets/{id}/reviews"), who, &req).await;
    assert_eq!(status, StatusCode::OK, "{}", String::from_utf8_lossy(&body));
}

/// `o`, approved by bob when `reviewed`, copied by `/v1/rebase` as `m`,
/// which a land copied as `x` on `review/r`; the ref then moved on, and a
/// sweep deleted `m`, and `o` unless its review kept it. Built without the policy, as history that
/// predates it.
async fn swept(
    blobs: &Arc<MemoryBlobStore>,
    meta: &Arc<MemoryMetaStore>,
    reviewed: bool,
) -> (ChangesetId, [ChangesetId; 2]) {
    let r = Repo::new(blobs.clone(), meta.clone());
    let base = commit(&r, &[], "base").await;
    r.land(base, "main").await.unwrap();
    r.land(base, "review/r").await.unwrap();
    let r1 = commit(&r, &[base], "r1").await;
    r.land(r1, "review/r").await.unwrap();
    let o = commit(&r, &[base], "o").await;
    if reviewed {
        approve(&app(blobs.clone(), meta.clone()), o, "bob").await;
    }
    let RebaseResponse::Rebased { id: m } = r.rebase(o, r1).await.unwrap() else {
        panic!("rebase");
    };
    let r2 = commit(&r, &[r1], "r2").await;
    r.land(r2, "review/r").await.unwrap();
    let x = landed(r.land(m, "review/r").await.unwrap());
    assert!(meta.cas_ref("review/r", Some(x), Some(r2)).await.unwrap());
    let m1 = commit(&r, &[base], "m1").await;
    r.land(m1, "main").await.unwrap();
    let opts = SweepOptions {
        grace: Duration::ZERO,
        fence: Duration::ZERO,
        unsafe_no_fence: true,
        index_fence: Duration::ZERO,
        ..SweepOptions::default()
    };
    changeset_sweep::condemn(&r, &opts, &SystemClock)
        .await
        .unwrap();
    changeset_sweep::collect(&r, &opts, &SystemClock)
        .await
        .unwrap();
    // A review keeps `o` (ADR 0059); `m`, the copy between, is swept.
    let stored = |id| async move { meta.get_changeset(&id).await.unwrap().is_some() };
    assert!(!stored(m).await, "m swept");
    assert_eq!(stored(o).await, reviewed);
    (x, [r1, r2])
}

fn refused_for_review(status: StatusCode, body: &[u8], x: ChangesetId) {
    assert_eq!(
        status,
        StatusCode::UNPROCESSABLE_ENTITY,
        "{}",
        String::from_utf8_lossy(body)
    );
    let e: ErrorResponse = serde_json::from_slice(body).unwrap();
    assert!(e.error.contains(NEEDS_REVIEW_MARKER), "{}", e.error);
    assert!(e.error.contains(&format!("changeset {x} ")), "{}", e.error);
}

#[tokio::test]
async fn a_copy_whose_original_was_swept_needs_its_own_review() {
    for reviewed in [false, true] {
        let blobs = Arc::new(MemoryBlobStore::new());
        let meta = Arc::new(MemoryMetaStore::new());
        let (x, below) = swept(&blobs, &meta, reviewed).await;
        let app = app(blobs, meta);
        for id in below {
            approve(&app, id, "bob").await;
        }
        let (status, body) = land(&app, x).await;
        refused_for_review(status, &body, x);
        approve(&app, x, "bob").await;
        let (status, body) = land(&app, x).await;
        assert_eq!(status, StatusCode::OK, "{}", String::from_utf8_lossy(&body));
    }
}
