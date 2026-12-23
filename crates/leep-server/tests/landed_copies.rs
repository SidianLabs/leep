//! `POST /v1/landed-copies` (ADR 0135): who may ask, and its errors.

use std::collections::BTreeMap;
use std::sync::Arc;

use axum::body::Body;
use axum::http::{header, Method, Request, StatusCode};
use axum::Router;
use bytes::Bytes;
use http_body_util::BodyExt;
use leep_core::memory::{MemoryBlobStore, MemoryMetaStore};
use leep_core::{Changeset, ChangesetId, FileChange, FileKind, Hash, RepoPath};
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

async fn post(app: &Router, token: Option<&str>, body: serde_json::Value) -> StatusCode {
    let mut b = Request::builder()
        .method(Method::POST)
        .uri("/v1/landed-copies")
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
    let _ = resp.into_body().collect().await.unwrap().to_bytes();
    status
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

#[tokio::test]
async fn needs_a_write_token() {
    let text = serde_json::json!({ "tokens": [
        { "name": "viewer", "role": "read", "hash": hash_token(READ) },
        { "name": "agent", "role": "write", "hash": hash_token(WRITE) },
    ]})
    .to_string();
    let r = repo();
    let base = commit(&r, &[], "a").await;
    r.land(base, "main").await.unwrap();
    let app = leep_server::router_with_auth(r.clone(), 1 << 20, Some(Auth::parse(&text).unwrap()));
    let body = serde_json::json!({ "onto": base, "changesets": [base] });
    assert_eq!(
        post(&app, None, body.clone()).await,
        StatusCode::UNAUTHORIZED
    );
    assert_eq!(
        post(&app, Some(READ), body.clone()).await,
        StatusCode::FORBIDDEN
    );
    assert_eq!(post(&app, Some(WRITE), body).await, StatusCode::OK);
}

#[tokio::test]
async fn an_unknown_changeset_is_not_found() {
    let r = repo();
    let base = commit(&r, &[], "a").await;
    r.land(base, "main").await.unwrap();
    let app = leep_server::router(r.clone());
    let unknown = ChangesetId(Hash::of_blob(b"no such changeset"));
    let asked = serde_json::json!({ "onto": base, "changesets": [unknown] });
    assert_eq!(post(&app, None, asked).await, StatusCode::NOT_FOUND);
    let onto = serde_json::json!({ "onto": unknown, "changesets": [base] });
    assert_eq!(post(&app, None, onto).await, StatusCode::NOT_FOUND);
}
