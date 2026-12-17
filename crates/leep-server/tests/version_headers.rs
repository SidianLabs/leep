//! Every answer names the server's version and features (ADR 0120), so a
//! client learns it is older than its server from any request it makes:
//! answered, refused for want of a token, or to an unknown route.

use std::sync::Arc;

use axum::body::Body;
use axum::http::{Method, Request, StatusCode};
use leep_core::memory::{MemoryBlobStore, MemoryMetaStore};
use leep_core::version::{features_header, FEATURES, FEATURES_HEADER, VERSION_HEADER};
use leep_derive::Repo;
use leep_server::auth::{hash_token, Auth};
use tower::ServiceExt;

fn app() -> axum::Router {
    let tokens = serde_json::json!({ "tokens": [
        { "name": "viewer", "role": "read", "hash": hash_token("read-token-for-tests") },
    ]})
    .to_string();
    let repo = Repo::new(
        Arc::new(MemoryBlobStore::new()),
        Arc::new(MemoryMetaStore::new()),
    );
    leep_server::router_with_auth(repo, 1 << 20, Some(Auth::parse(&tokens).unwrap()))
}

#[tokio::test]
async fn every_answer_carries_version_and_features() {
    let app = app();
    for (path, token, status) in [
        ("/v1/health", None, StatusCode::OK),
        ("/v1/refs", None, StatusCode::UNAUTHORIZED),
        ("/v1/refs", Some("read-token-for-tests"), StatusCode::OK),
        (
            "/v1/no-such-thing",
            Some("read-token-for-tests"),
            StatusCode::NOT_FOUND,
        ),
    ] {
        let mut b = Request::builder().method(Method::GET).uri(path);
        if let Some(t) = token {
            b = b.header("authorization", format!("Bearer {t}"));
        }
        let r = app
            .clone()
            .oneshot(b.body(Body::empty()).unwrap())
            .await
            .unwrap();
        assert_eq!(r.status(), status, "{path}");
        let h = r.headers();
        assert_eq!(
            h.get(VERSION_HEADER).unwrap().to_str().unwrap(),
            env!("CARGO_PKG_VERSION"),
            "{path}"
        );
        assert_eq!(
            h.get(FEATURES_HEADER).unwrap().to_str().unwrap(),
            features_header(),
            "{path}"
        );
    }
}

#[tokio::test]
async fn ready_lists_the_same_features() {
    let r = app()
        .oneshot(
            Request::builder()
                .uri("/v1/ready")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    let body = http_body_util::BodyExt::collect(r.into_body())
        .await
        .unwrap()
        .to_bytes();
    let ready: leep_core::api::ReadyResponse = serde_json::from_slice(&body).unwrap();
    assert_eq!(ready.features, FEATURES);
}
