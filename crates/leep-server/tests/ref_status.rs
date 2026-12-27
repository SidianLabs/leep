//! `POST /v1/ref-status` (ADR 0153): a read token may ask, only a write
//! token's answer looks up landed copies, and its errors.

use std::collections::BTreeMap;
use std::sync::Arc;

use axum::body::Body;
use axum::http::{header, Method, Request, StatusCode};
use axum::Router;
use bytes::Bytes;
use http_body_util::BodyExt;
use leep_core::api::{HeldState, RefStatusResponse, FEATURE_REF_STATUS, MAX_REF_STATUS};
use leep_core::memory::{MemoryBlobStore, MemoryMetaStore};
use leep_core::{Changeset, ChangesetId, FileChange, FileKind, RepoPath};
use leep_derive::Repo;
use leep_server::auth::{hash_token, Auth};
use tower::ServiceExt;

const READ: &str = "read-token-for-tests";
const WRITE: &str = "write-token-for-tests";

fn repo() -> Repo {
    Repo::new(
        Arc::new(MemoryBlobStore::new()),
        Arc::new(MemoryMetaStore::new()),
    )
}

async fn post(
    app: &Router,
    token: Option<&str>,
    body: serde_json::Value,
) -> (StatusCode, serde_json::Value) {
    let mut b = Request::builder()
        .method(Method::POST)
        .uri("/v1/ref-status")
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
    let bytes = resp.into_body().collect().await.unwrap().to_bytes();
    let json = serde_json::from_slice(&bytes).unwrap_or(serde_json::Value::Null);
    (status, json)
}

async fn commit(r: &Repo, parents: &[ChangesetId], path: &str) -> ChangesetId {
    let content = r.blobs().put(Bytes::from_static(b"x\n")).await.unwrap();
    r.create_changeset(Changeset {
        parents: parents.to_vec(),
        author: "t".into(),
        timestamp: 1,
        message: path.into(),
        changes: BTreeMap::from([(
            RepoPath::new(path).unwrap(),
            FileChange::Modify {
                content,
                kind: FileKind::Regular,
                size: 2,
            },
        )]),
        extra: BTreeMap::new(),
    })
    .await
    .unwrap()
}

/// `main` at `base` plus `m`; ref `copied` at a change landed as a
/// rebased copy; ref `open` at a change not landed.
async fn world() -> Repo {
    let r = repo();
    let base = commit(&r, &[], "a").await;
    r.land(base, "main").await.unwrap();
    let m = commit(&r, &[base], "m").await;
    r.land(m, "main").await.unwrap();
    let copied = commit(&r, &[base], "c").await;
    r.land(copied, "main").await.unwrap();
    r.meta()
        .cas_ref("copied", None, Some(copied))
        .await
        .unwrap();
    let open = commit(&r, &[base], "o").await;
    r.meta().cas_ref("open", None, Some(open)).await.unwrap();
    r
}

fn ask() -> serde_json::Value {
    serde_json::json!({ "target": "main", "refs": ["copied", "open", "nope"] })
}

#[tokio::test]
async fn a_read_token_may_ask_and_learns_no_copies() {
    let text = serde_json::json!({ "tokens": [
        { "name": "viewer", "role": "read", "hash": hash_token(READ) },
        { "name": "agent", "role": "write", "hash": hash_token(WRITE) },
    ]})
    .to_string();
    let app =
        leep_server::router_with_auth(world().await, 1 << 20, Some(Auth::parse(&text).unwrap()));
    assert_eq!(post(&app, None, ask()).await.0, StatusCode::UNAUTHORIZED);

    let (status, body) = post(&app, Some(READ), ask()).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    let got: RefStatusResponse = serde_json::from_value(body).unwrap();
    assert!(!got.copies_looked_up);
    assert!(got.complete);
    let states: Vec<_> = got.refs.iter().map(|s| s.held.state).collect();
    assert_eq!(
        states,
        [
            HeldState::NotKnown,
            HeldState::NotKnown,
            HeldState::NotKnown
        ]
    );
    let why = got.refs[0].held.why.clone().unwrap();
    assert!(why.contains("needs write access"), "{why}");
    let files = got.refs[0].files.clone().unwrap();
    assert_eq!((files.changed, files.differ), (1, 0));

    let (status, body) = post(&app, Some(WRITE), ask()).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    let got: RefStatusResponse = serde_json::from_value(body).unwrap();
    assert!(got.copies_looked_up);
    assert_eq!(got.refs[0].held.state, HeldState::Copies);
    assert!(got.refs[0].held.copy.is_some());
    assert_eq!(got.refs[1].held.state, HeldState::NotKnown);
    let files = got.refs[1].files.clone().unwrap();
    assert_eq!((files.changed, files.differ), (1, 1));
}

#[tokio::test]
async fn without_auth_copies_are_looked_up() {
    let app = leep_server::router(world().await);
    let (status, body) = post(&app, None, ask()).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    let got: RefStatusResponse = serde_json::from_value(body).unwrap();
    assert!(got.copies_looked_up);
    assert_eq!(got.refs[0].held.state, HeldState::Copies);
    assert_eq!(got.target, "main");
}

#[tokio::test]
async fn a_missing_target_is_404_and_too_many_refs_400() {
    let app = leep_server::router(world().await);
    let missing = serde_json::json!({ "target": "nope", "refs": ["open"] });
    assert_eq!(post(&app, None, missing).await.0, StatusCode::NOT_FOUND);
    let many = vec!["open"; MAX_REF_STATUS + 1];
    let many = serde_json::json!({ "target": "main", "refs": many });
    assert_eq!(post(&app, None, many).await.0, StatusCode::BAD_REQUEST);
    let bad = serde_json::json!({ "refs": ["open"] });
    assert_eq!(post(&app, None, bad).await.0, StatusCode::BAD_REQUEST);
}

#[tokio::test]
async fn the_server_names_the_feature() {
    assert!(leep_core::version::FEATURES.contains(&FEATURE_REF_STATUS));
    let app = leep_server::router(world().await);
    let resp = app
        .oneshot(
            Request::builder()
                .method(Method::POST)
                .uri("/v1/ref-status")
                .header(header::CONTENT_TYPE, "application/json")
                .body(Body::from(ask().to_string()))
                .unwrap(),
        )
        .await
        .unwrap();
    let named = resp.headers()[leep_core::version::FEATURES_HEADER]
        .to_str()
        .unwrap()
        .to_string();
    assert!(
        named.split(',').any(|f| f.trim() == FEATURE_REF_STATUS),
        "{named}"
    );
}
