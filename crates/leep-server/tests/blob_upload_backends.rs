//! Batched blob uploads (ADR 0134) through the router on the database
//! backends, over a filesystem blob store: every blob of a batch is stored
//! and claimed, a condemned one sent in a batch is rescued and survives the
//! collect, and a bad batch stores and claims nothing. On SQLite and, when
//! `LEEP_TEST_POSTGRES_URL` is set, on Postgres.

use std::sync::{Arc, Mutex};
use std::time::Duration;

use async_trait::async_trait;
use axum::body::Body;
use axum::http::{header, Method, Request, StatusCode};
use bytes::Bytes;
use http_body_util::BodyExt;
use leep_core::api::BlobUploadResponse;
use leep_core::{BlobStore, Hash, MetaStore};
use leep_derive::gc::{self, Clock, GcOptions, BLOB_CLAIM};
use leep_derive::Repo;
use leep_store::FsBlobStore;
use tower::ServiceExt;

struct Stepping(Mutex<i64>);

#[async_trait]
impl Clock for Stepping {
    fn now(&self) -> i64 {
        *self.0.lock().unwrap()
    }
    async fn sleep(&self, d: Duration) {
        *self.0.lock().unwrap() += d.as_secs() as i64;
    }
}

fn opts() -> GcOptions {
    GcOptions {
        grace: Duration::ZERO,
        fence: Duration::from_secs(600),
        unsafe_no_fence: false,
        dry_run: false,
        backup_fence: None,
    }
}

fn body(blobs: &[&[u8]]) -> Vec<u8> {
    let mut e = leep_core::blob_batch::Encoder::new();
    for d in blobs {
        e.blob(&Hash::of_blob(d), d);
    }
    e.finish()
}

async fn upload(app: &axum::Router, body: Vec<u8>) -> (StatusCode, Vec<u8>) {
    let req = Request::builder()
        .method(Method::POST)
        .uri("/v1/blobs/upload")
        .header(header::CONTENT_TYPE, "application/octet-stream")
        .body(Body::from(body))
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

async fn uploads_on(meta: Arc<dyn MetaStore>, dir: &std::path::Path, name: &str) {
    let blobs: Arc<dyn BlobStore> = Arc::new(FsBlobStore::new(dir));
    let r = Repo::new(blobs.clone(), meta.clone());
    let app = leep_server::router(r.clone());

    // An upload no changeset names, condemned once its grace is over.
    let orphan = r.put_blob(Bytes::from_static(b"orphan")).await.unwrap();
    let clock = Stepping(Mutex::new(gc::SystemClock.now() + 60));
    let c = gc::condemn(&r, &opts(), &clock).await.unwrap();
    assert_eq!(c.condemned, 1, "{name}: {c:?}");
    assert_eq!(
        r.missing_blobs(&[orphan]).await.unwrap(),
        [orphan],
        "{name}"
    );

    // Sent again in a batch, with two new blobs, during the fence.
    let (status, reply) = upload(&app, body(&[b"orphan", b"one", b""])).await;
    assert_eq!(
        status,
        StatusCode::OK,
        "{name}: {}",
        String::from_utf8_lossy(&reply)
    );
    let r1: BlobUploadResponse = serde_json::from_slice(&reply).unwrap();
    assert_eq!(r1.stored, 3, "{name}");
    let sent = [orphan, Hash::of_blob(b"one"), Hash::of_blob(b"")];
    assert!(r.missing_blobs(&sent).await.unwrap().is_empty(), "{name}");
    for h in &sent {
        assert!(blobs.get(h).await.unwrap().is_some(), "{name}: {h}");
        assert!(
            meta.get_derived(BLOB_CLAIM, h).await.unwrap().is_some(),
            "{name}: {h} not claimed"
        );
    }

    // The collect after the fence finds it rescued and deletes nothing.
    clock.sleep(Duration::from_secs(601)).await;
    let done = gc::collect(&r, &opts(), &clock).await.unwrap();
    assert_eq!(done.deleted, 0, "{name}: {done:?}");
    assert!(blobs.get(&orphan).await.unwrap().is_some(), "{name}");

    // One blob that does not hash to its hash: nothing stored or claimed.
    let good = Hash::of_blob(b"good");
    let mut e = leep_core::blob_batch::Encoder::new();
    e.blob(&good, b"good");
    e.blob(&Hash::of_blob(b"claimed"), b"other bytes");
    let (status, _) = upload(&app, e.finish()).await;
    assert_eq!(status, StatusCode::BAD_REQUEST, "{name}");
    assert!(blobs.get(&good).await.unwrap().is_none(), "{name}");
    assert!(
        meta.get_derived(BLOB_CLAIM, &good).await.unwrap().is_none(),
        "{name}"
    );
}

#[tokio::test]
async fn batch_uploads_on_sqlite() {
    let dir = tempfile::tempdir().unwrap();
    let url = format!("sqlite://{}?mode=rwc", dir.path().join("meta.db").display());
    let meta = leep_meta::SqliteMetaStore::connect(&url).await.unwrap();
    uploads_on(Arc::new(meta), &dir.path().join("blobs"), "sqlite").await;
}

#[tokio::test]
async fn batch_uploads_on_postgres() {
    let Some(schema) = leep_meta::pg_test::TestSchema::create("leep_test_blob_upload") else {
        return;
    };
    let meta = leep_meta::PostgresMetaStore::connect_with_schema(&schema.url, &schema.name)
        .await
        .unwrap();
    let dir = tempfile::tempdir().unwrap();
    uploads_on(Arc::new(meta), dir.path(), "postgres").await;
}
