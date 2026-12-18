//! `POST /v1/changesets?squash_of=T` (ADR 0129) over HTTP: a claim that
//! holds is kept and named in the answer, one that does not is a 400 that
//! stores nothing, and a create without one (an old client) is answered as
//! before, with no new field.

use std::collections::BTreeMap;
use std::sync::Arc;

use axum::body::Body;
use axum::http::{header, Method, Request, StatusCode};
use axum::Router;
use bytes::Bytes;
use http_body_util::BodyExt;
use leep_core::api::CreateChangesetResponse;
use leep_core::memory::{MemoryBlobStore, MemoryMetaStore};
use leep_core::{Changeset, ChangesetId, FileChange, FileKind, RepoPath};
use leep_derive::Repo;
use tower::ServiceExt;

struct Api {
    app: Router,
    repo: Repo,
}

impl Api {
    fn new() -> Api {
        let repo = Repo::new(
            Arc::new(MemoryBlobStore::new()),
            Arc::new(MemoryMetaStore::new()),
        );
        Api {
            app: leep_server::router(repo.clone()),
            repo,
        }
    }

    async fn post(&self, uri: &str, cs: &Changeset) -> (StatusCode, Vec<u8>) {
        let req = Request::builder()
            .method(Method::POST)
            .uri(uri)
            .header(header::HOST, "localhost")
            .header("content-type", "application/json")
            .body(Body::from(serde_json::to_vec(cs).unwrap()))
            .unwrap();
        let resp = self.app.clone().oneshot(req).await.unwrap();
        let (parts, body) = resp.into_parts();
        (
            parts.status,
            body.collect().await.unwrap().to_bytes().to_vec(),
        )
    }

    async fn changeset(
        &self,
        parents: &[ChangesetId],
        files: &[(&str, &str)],
        who: &str,
    ) -> Changeset {
        let mut changes = BTreeMap::new();
        for (path, body) in files {
            let content = self
                .repo
                .put_blob(Bytes::from((*body).to_string()))
                .await
                .unwrap();
            changes.insert(
                RepoPath::new(*path).unwrap(),
                FileChange::Modify {
                    content,
                    kind: FileKind::Regular,
                    size: body.len() as u64,
                },
            );
        }
        Changeset {
            parents: parents.to_vec(),
            author: who.into(),
            timestamp: 1,
            message: who.into(),
            changes,
            extra: BTreeMap::new(),
        }
    }

    async fn create(&self, cs: &Changeset) -> ChangesetId {
        let (status, body) = self.post("/v1/changesets", cs).await;
        assert_eq!(status, StatusCode::OK, "{}", String::from_utf8_lossy(&body));
        serde_json::from_slice::<CreateChangesetResponse>(&body)
            .unwrap()
            .id
    }
}

/// `base`, and a review ref `t1` -> `t2` on it.
async fn world(api: &Api) -> (ChangesetId, ChangesetId, ChangesetId) {
    let base = api
        .create(&api.changeset(&[], &[("a", "a\n")], "base").await)
        .await;
    let t1 = api
        .create(&api.changeset(&[base], &[("b", "b\n")], "t1").await)
        .await;
    let t2 = api
        .create(&api.changeset(&[t1], &[("c", "c\n")], "t2").await)
        .await;
    (base, t1, t2)
}

#[tokio::test]
async fn a_claim_is_kept_and_named_in_the_answer() {
    let api = Api::new();
    let (base, t1, t2) = world(&api).await;
    let s = api
        .changeset(&[base], &[("b", "b\n"), ("c", "c\n")], "squash")
        .await;
    let (status, body) = api
        .post(&format!("/v1/changesets?squash_of={t2}"), &s)
        .await;
    assert_eq!(status, StatusCode::OK, "{}", String::from_utf8_lossy(&body));
    let v: serde_json::Value = serde_json::from_slice(&body).unwrap();
    assert_eq!(v["id"], serde_json::json!(s.id()));
    assert_eq!(v["squash_of"], serde_json::json!(t2));
    let row = api.repo.squash_of(s.id()).await.unwrap().unwrap();
    assert_eq!(row.holds, vec![t2, t1]);
}

#[tokio::test]
async fn a_claim_that_does_not_hold_is_a_400_and_stores_nothing() {
    let api = Api::new();
    let (base, _, t2) = world(&api).await;
    // `c` is missing: not the tip's tree.
    let s = api.changeset(&[base], &[("b", "b\n")], "squash").await;
    let (status, body) = api
        .post(&format!("/v1/changesets?squash_of={t2}"), &s)
        .await;
    assert_eq!(status, StatusCode::BAD_REQUEST);
    let text = String::from_utf8_lossy(&body);
    assert!(text.contains("squash_of="), "{text}");
    assert!(api
        .repo
        .meta()
        .get_changeset(&s.id())
        .await
        .unwrap()
        .is_none());
    // A claim that is not an id is refused before anything is read.
    let (status, _) = api.post("/v1/changesets?squash_of=main", &s).await;
    assert_eq!(status, StatusCode::BAD_REQUEST);
}

/// A client from before ADR 0129 sends no claim: the answer is the one it
/// always had, with no `squash_of` field, and no row is written.
#[tokio::test]
async fn an_old_client_gets_the_answer_it_knows() {
    let api = Api::new();
    let (base, _, _) = world(&api).await;
    let s = api
        .changeset(&[base], &[("b", "b\n"), ("c", "c\n")], "squash")
        .await;
    let (status, body) = api.post("/v1/changesets", &s).await;
    assert_eq!(status, StatusCode::OK);
    let v: serde_json::Value = serde_json::from_slice(&body).unwrap();
    assert_eq!(
        v.as_object().unwrap().keys().collect::<Vec<_>>(),
        ["id"],
        "{v}"
    );
    assert!(api.repo.squash_of(s.id()).await.unwrap().is_none());
}
