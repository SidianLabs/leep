//! The review lineage rule over HTTP (ADR 0112): no verdict from the
//! creator of a changeset, its ancestors or its descendants (siblings when
//! the policy says so), and no review request asking one of them.

use std::collections::BTreeMap;
use std::sync::Arc;

use axum::body::Body;
use axum::http::{header, Method, Request, StatusCode};
use axum::Router;
use bytes::Bytes;
use http_body_util::BodyExt;
use leep_core::api::*;
use leep_core::lineage::REVIEW_LINEAGE_MARKER;
use leep_core::memory::{MemoryBlobStore, MemoryMetaStore};
use leep_core::review::Verdict;
use leep_core::{Changeset, ChangesetId, FileChange, FileKind, RepoPath};
use leep_derive::Repo;
use leep_server::auth::{hash_token, Auth};
use leep_server::review::{ReviewPolicy, ReviewService};
use tower::ServiceExt;

/// An orchestrator, two workers it spawned, a worker's own child, and a
/// stranger. File tokens named like delegated identities: the rule reads
/// lineage from the name.
const NAMES: [&str; 6] = [
    "orch",
    "orch/w1",
    "orch/w2",
    "orch/w1/sub",
    "other",
    "orchid",
];

fn token(name: &str) -> String {
    format!("tok-{}", name.replace('/', "-"))
}

fn auth() -> Auth {
    let tokens: Vec<_> = NAMES
        .iter()
        .map(|n| serde_json::json!({ "name": n, "role": "write", "hash": hash_token(&token(n)) }))
        .collect();
    Auth::parse(&serde_json::json!({ "tokens": tokens }).to_string()).unwrap()
}

struct Api {
    app: Router,
    repo: Repo,
}

struct Reply {
    status: StatusCode,
    body: Vec<u8>,
}

impl Reply {
    fn error(&self) -> ErrorResponse {
        serde_json::from_slice(&self.body)
            .unwrap_or_else(|e| panic!("{e}: {}", String::from_utf8_lossy(&self.body)))
    }
}

impl Api {
    async fn new(policy: &str) -> Api {
        let repo = Repo::new(
            Arc::new(MemoryBlobStore::new()),
            Arc::new(MemoryMetaStore::new()),
        );
        let policy = ReviewPolicy::parse(policy).unwrap();
        let svc = Arc::new(
            ReviewService::new(auth().reviewers(), policy.rules)
                .with_lineage_siblings(policy.lineage_siblings),
        );
        let app =
            leep_server::router_with_review(repo.clone(), 1 << 20, Some(auth()), None, Some(svc));
        let api = Api { app, repo };
        let base = api.commit(&[], None, "a", "0\n").await;
        assert!(api
            .repo
            .meta()
            .cas_ref("main", None, Some(base))
            .await
            .unwrap());
        api
    }

    /// A changeset changing `path`, recorded as created by `by` (none: no
    /// creator row, as without authentication).
    async fn commit(
        &self,
        parents: &[ChangesetId],
        by: Option<&str>,
        path: &str,
        text: &str,
    ) -> ChangesetId {
        let content = self
            .repo
            .blobs()
            .put(Bytes::copy_from_slice(text.as_bytes()))
            .await
            .unwrap();
        let cs = Changeset {
            parents: parents.to_vec(),
            author: "anyone <a@b>".into(),
            timestamp: 1,
            message: "m".into(),
            changes: BTreeMap::from([(
                RepoPath::new(path).unwrap(),
                FileChange::Modify {
                    content,
                    kind: FileKind::Regular,
                    size: text.len() as u64,
                },
            )]),
            extra: BTreeMap::new(),
        };
        self.repo.create_changeset_by(cs, by).await.unwrap()
    }

    async fn post<T: serde::Serialize>(&self, uri: &str, who: &str, body: &T) -> Reply {
        let req = Request::builder()
            .method(Method::POST)
            .uri(uri)
            .header("content-type", "application/json")
            .header(header::AUTHORIZATION, format!("Bearer {}", token(who)))
            .body(Body::from(serde_json::to_vec(body).unwrap()))
            .unwrap();
        let resp = self.app.clone().oneshot(req).await.unwrap();
        let (parts, body) = resp.into_parts();
        Reply {
            status: parts.status,
            body: body.collect().await.unwrap().to_bytes().to_vec(),
        }
    }

    async fn review(&self, id: ChangesetId, who: &str, verdict: Verdict) -> Reply {
        let body = AddReviewRequest {
            verdict,
            comment: String::new(),
            reviewer: None,
            source: None,
        };
        self.post(&format!("/v1/changesets/{id}/reviews"), who, &body)
            .await
    }

    async fn ask(&self, id: ChangesetId, who: &str, reviewers: &[&str]) -> Reply {
        let body = CreateReviewRequest {
            changeset: id,
            target_ref: "main".into(),
            reviewers: reviewers.iter().map(|s| s.to_string()).collect(),
            message: String::new(),
        };
        self.post("/v1/review-requests", who, &body).await
    }
}

fn refused(r: &Reply, rule: &str) {
    assert_eq!(
        r.status,
        StatusCode::FORBIDDEN,
        "{}",
        String::from_utf8_lossy(&r.body)
    );
    let e = r.error();
    assert_eq!(e.code.as_deref(), Some(error_code::REVIEW_LINEAGE));
    assert!(e.error.contains(REVIEW_LINEAGE_MARKER), "{}", e.error);
    assert!(
        e.error.ends_with(&format!("(review lineage rule: {rule})")),
        "{}",
        e.error
    );
}

fn ok(r: &Reply) {
    assert_eq!(
        r.status,
        StatusCode::OK,
        "{}",
        String::from_utf8_lossy(&r.body)
    );
}

#[tokio::test]
async fn the_author_and_its_lineage_may_not_give_a_verdict() {
    let api = Api::new(r#"{ "refs": ["main"] }"#).await;
    let main = api.repo.meta().get_ref("main").await.unwrap().unwrap();
    let c = api.commit(&[main], Some("orch/w1"), "a", "1\n").await;

    refused(&api.review(c, "orch/w1", Verdict::Approve).await, "self");
    refused(&api.review(c, "orch", Verdict::Approve).await, "ancestor");
    refused(
        &api.review(c, "orch/w1/sub", Verdict::Approve).await,
        "descendant",
    );
    // A reject is a verdict too.
    refused(&api.review(c, "orch", Verdict::Reject).await, "ancestor");
    // Withdrawing takes nothing for granted, so it stays allowed.
    ok(&api.review(c, "orch", Verdict::Withdrawn).await);
    // Siblings are allowed unless the policy says otherwise; so is a name
    // that only starts with the author's parent.
    ok(&api.review(c, "orch/w2", Verdict::Approve).await);
    ok(&api.review(c, "orchid", Verdict::Approve).await);
    ok(&api.review(c, "other", Verdict::Approve).await);
    // Nothing refused was stored.
    let stored = api
        .repo
        .reviews_by(&[c], &["orch".to_string()])
        .await
        .unwrap();
    assert!(stored
        .get(&c)
        .into_iter()
        .flatten()
        .all(|r| r.verdict == Verdict::Withdrawn));
}

#[tokio::test]
async fn siblings_are_refused_when_the_policy_says_so() {
    let api = Api::new(r#"{ "refs": ["main"], "lineage": { "siblings": true } }"#).await;
    let main = api.repo.meta().get_ref("main").await.unwrap().unwrap();
    let c = api.commit(&[main], Some("orch/w1"), "a", "1\n").await;
    refused(&api.review(c, "orch/w2", Verdict::Approve).await, "sibling");
    // A child's sibling's child is a cousin, not refused.
    let d = api.commit(&[main], Some("orch/w1/sub"), "b", "1\n").await;
    ok(&api.review(d, "orch/w2", Verdict::Approve).await);
    // Root identities have no siblings.
    let e = api.commit(&[main], Some("other"), "c", "1\n").await;
    ok(&api.review(e, "orch", Verdict::Approve).await);
}

#[tokio::test]
async fn a_changeset_without_a_recorded_creator_is_not_refused() {
    let api = Api::new(r#"{ "refs": ["main"] }"#).await;
    let main = api.repo.meta().get_ref("main").await.unwrap().unwrap();
    let c = api.commit(&[main], None, "a", "1\n").await;
    ok(&api.review(c, "orch", Verdict::Approve).await);
}

#[tokio::test]
async fn review_requests_refuse_the_authors_lineage_up_front() {
    let api = Api::new(r#"{ "refs": ["main"] }"#).await;
    let main = api.repo.meta().get_ref("main").await.unwrap().unwrap();
    let c = api.commit(&[main], Some("orch/w1"), "a", "1\n").await;
    refused(&api.ask(c, "orch/w1", &["orch"]).await, "ancestor");
    refused(
        &api.ask(c, "orch/w1", &["other", "orch/w1/sub"]).await,
        "descendant",
    );
    // Someone else asking the author's lineage is refused just the same.
    refused(&api.ask(c, "other", &["orch"]).await, "ancestor");
    ok(&api.ask(c, "orch/w1", &["other", "orch/w2"]).await);
}

#[test]
fn the_policy_file_takes_lineage_strictly() {
    assert!(!ReviewPolicy::parse("{}").unwrap().lineage_siblings);
    assert!(
        ReviewPolicy::parse(r#"{ "lineage": { "siblings": true } }"#)
            .unwrap()
            .lineage_siblings
    );
    let e = ReviewPolicy::parse(r#"{ "lineage": { "cousins": true } }"#)
        .err()
        .unwrap();
    assert!(e.contains("unknown field"), "{e}");
}
