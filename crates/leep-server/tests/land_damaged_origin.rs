//! A land refused for a `rebased-origin-v1` row that does not decode is a
//! 400 whose message reaches the client: it names the row's changeset and
//! the repair command. A 500 would have had its text replaced.

use std::collections::BTreeMap;
use std::sync::Arc;

use axum::body::Body;
use axum::http::{header, Method, Request, StatusCode};
use bytes::Bytes;
use http_body_util::BodyExt;
use leep_core::api::{ErrorResponse, LandRequest, LandResponse};
use leep_core::memory::{MemoryBlobStore, MemoryMetaStore};
use leep_core::{Changeset, ChangesetId, FileChange, FileKind, MetaStore, RepoPath};
use leep_derive::Repo;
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

#[tokio::test]
async fn a_refused_land_names_the_damaged_row_and_its_repair() {
    let meta = Arc::new(MemoryMetaStore::new());
    let blobs = Arc::new(MemoryBlobStore::new());
    let repo = Repo::new(blobs.clone(), meta.clone());
    let base = commit(&repo, &[], "base").await;
    repo.land(base, "main").await.unwrap();
    let o = commit(&repo, &[base], "o").await;
    let y = commit(&repo, &[base], "y").await;
    repo.land(y, "main").await.unwrap();
    let c = landed(repo.land(o, "main").await.unwrap());
    meta.put_derived("rebased-origin-v1", &c.0, Bytes::from_static(b"bad"))
        .await
        .unwrap();

    // A server started after the damage, as a restart would find it.
    let app = leep_server::router(Repo::new(blobs, meta.clone()));
    let body = serde_json::to_vec(&LandRequest {
        changeset: o,
        target_ref: "main".into(),
        create: None,
        land_id: None,
        expect: None,
    })
    .unwrap();
    let req = Request::builder()
        .method(Method::POST)
        .uri("/v1/land")
        .header(header::CONTENT_TYPE, "application/json")
        .body(Body::from(body))
        .unwrap();
    let resp = app.oneshot(req).await.unwrap();
    let status = resp.status();
    let bytes = resp.into_body().collect().await.unwrap().to_bytes();
    assert_eq!(
        status,
        StatusCode::BAD_REQUEST,
        "{}",
        String::from_utf8_lossy(&bytes)
    );
    let err: ErrorResponse = serde_json::from_slice(&bytes).unwrap();
    assert!(err.error.contains(&c.to_string()), "{}", err.error);
    assert!(
        err.error.contains("leep-server repair rebased-origin"),
        "{}",
        err.error
    );
    assert_eq!(
        meta.get_ref("main").await.unwrap(),
        Some(c),
        "nothing moved"
    );
}
