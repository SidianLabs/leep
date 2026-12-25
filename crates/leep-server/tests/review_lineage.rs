//! The review lineage rule over HTTP (ADR 0113): no verdict from the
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
use leep_core::changeset::EXTRA_REBASED_FROM;
use leep_core::lineage::REVIEW_LINEAGE_MARKER;
use leep_core::memory::{MemoryBlobStore, MemoryMetaStore};
use leep_core::review::{Review, Verdict, NEEDS_REVIEW_MARKER};
use leep_core::{Changeset, ChangesetId, FileChange, FileKind, RepoPath};
use leep_derive::Repo;
use leep_server::auth::{hash_token, Auth};
use leep_server::review::{RequireReview, ReviewPolicy, ReviewService};
use tower::ServiceExt;

/// File tokens: an orchestrator that may spawn, a stranger, and a name that
/// only shares a prefix with the orchestrator's.
const FILE_NAMES: [&str; 3] = ["orch", "other", "orchid"];

fn file_token(name: &str) -> String {
    format!("tok-{name}")
}

/// The tokens file, with a signing key so that `orch` may spawn signed
/// child identities (ADR 0119).
fn auth() -> Auth {
    static KEY: std::sync::OnceLock<(String, String)> = std::sync::OnceLock::new();
    let (secret, public) = KEY.get_or_init(|| leep_server::signed::generate_key().unwrap());
    let mut tokens: Vec<_> = FILE_NAMES
        .iter()
        .map(|n| {
            serde_json::json!({ "name": n, "role": "write", "hash": hash_token(&file_token(n)),
                                "spawn": *n == "orch" })
        })
        .collect();
    // A read token, and a write token that may not review.
    tokens.push(serde_json::json!({ "name": "reader", "role": "read",
                                    "hash": hash_token(&file_token("reader")) }));
    tokens.push(
        serde_json::json!({ "name": "noreview", "role": "write", "review": false,
                                    "hash": hash_token(&file_token("noreview")) }),
    );
    Auth::parse(
        &serde_json::json!({
            "tokens": tokens,
            "signed": { "keys": { "k1": public }, "key_id": "k1" },
        })
        .to_string(),
    )
    .unwrap()
    .with_signing_key(secret)
    .unwrap()
}

struct Api {
    app: Router,
    repo: Repo,
    /// Every principal's bearer token: the file tokens, and the signed
    /// delegated identities (ADR 0119) spawned in `new`: `orch/w1`, `orch/w2` and
    /// `orch/w1/sub`. Lineage is read from these names.
    tokens: BTreeMap<String, String>,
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
        let policy = ReviewPolicy::parse(policy).unwrap();
        let svc = Arc::new(
            ReviewService::new(auth().reviewers(), policy.rules)
                .with_lineage_siblings(policy.lineage_siblings)
                .with_delegated_roots(auth().review_roots()),
        );
        // Lands on the policy's refs need the reviews it asks for.
        let repo = Repo::new(
            Arc::new(MemoryBlobStore::new()),
            Arc::new(MemoryMetaStore::new()),
        )
        .with_land_policy(Arc::new(RequireReview::new(svc.clone(), policy.refs)));
        let app =
            leep_server::router_with_review(repo.clone(), 1 << 20, Some(auth()), None, Some(svc));
        let tokens = FILE_NAMES
            .iter()
            .chain(&["reader", "noreview"])
            .map(|n| (n.to_string(), file_token(n)))
            .collect();
        let mut api = Api { app, repo, tokens };
        // Two workers spawned by the orchestrator, and a worker's own child.
        for (parent, name, spawn) in [
            ("orch", "w1", true),
            ("orch", "w2", false),
            ("orch/w1", "sub", false),
        ] {
            let body = serde_json::json!({ "name": name, "review": true, "spawn": spawn });
            let r = api.post("/v1/agents", parent, &body).await;
            assert_eq!(
                r.status,
                StatusCode::CREATED,
                "{}",
                String::from_utf8_lossy(&r.body)
            );
            let child: SpawnAgentResponse = serde_json::from_slice(&r.body).unwrap();
            api.tokens.insert(format!("{parent}/{name}"), child.token);
        }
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

    /// [`Api::commit`] writing every one of `files`.
    async fn commit_files(
        &self,
        parents: &[ChangesetId],
        by: Option<&str>,
        files: &[(String, String)],
    ) -> ChangesetId {
        let mut changes = BTreeMap::new();
        for (path, text) in files {
            let content = self
                .repo
                .blobs()
                .put(Bytes::copy_from_slice(text.as_bytes()))
                .await
                .unwrap();
            changes.insert(
                RepoPath::new(path).unwrap(),
                FileChange::Modify {
                    content,
                    kind: FileKind::Regular,
                    size: text.len() as u64,
                },
            );
        }
        let cs = Changeset {
            parents: parents.to_vec(),
            author: "anyone <a@b>".into(),
            timestamp: 1,
            message: "m".into(),
            changes,
            extra: BTreeMap::new(),
        };
        self.repo.create_changeset_by(cs, by).await.unwrap()
    }

    async fn post<T: serde::Serialize>(&self, uri: &str, who: &str, body: &T) -> Reply {
        let req = Request::builder()
            .method(Method::POST)
            .uri(uri)
            .header("content-type", "application/json")
            .header(
                header::AUTHORIZATION,
                format!("Bearer {}", self.tokens[who]),
            )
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

    /// A changeset changing `path`, created through `POST /v1/changesets`
    /// by `who`, naming `from` as its origin as a client's rebase does.
    async fn create(
        &self,
        parents: &[ChangesetId],
        who: &str,
        path: &str,
        text: &str,
        from: Option<ChangesetId>,
    ) -> ChangesetId {
        let from: Vec<ChangesetId> = from.into_iter().collect();
        self.create_as(parents, who, path, text, &from, "m").await
    }

    /// [`Api::create`] naming every one of `from`, with `message`, so two
    /// changesets may make the same change.
    async fn create_as(
        &self,
        parents: &[ChangesetId],
        who: &str,
        path: &str,
        text: &str,
        from: &[ChangesetId],
        message: &str,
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
            message: message.into(),
            changes: BTreeMap::from([(
                RepoPath::new(path).unwrap(),
                FileChange::Modify {
                    content,
                    kind: FileKind::Regular,
                    size: text.len() as u64,
                },
            )]),
            extra: if from.is_empty() {
                BTreeMap::new()
            } else {
                let ids: Vec<String> = from.iter().map(|f| f.to_string()).collect();
                BTreeMap::from([(EXTRA_REBASED_FROM.to_string(), ids.join(","))])
            },
        };
        let r = self.post("/v1/changesets", who, &cs).await;
        ok(&r);
        serde_json::from_slice::<CreateChangesetResponse>(&r.body)
            .unwrap()
            .id
    }

    /// A review stored as given, at `timestamp`, as if posted then.
    async fn review_at(&self, id: ChangesetId, who: &str, verdict: Verdict, timestamp: i64) {
        let review = Review {
            reviewer: who.into(),
            verdict,
            comment: String::new(),
            timestamp,
        };
        self.repo
            .put_review(id, &review, leep_core::review_index::Posted::Unknown)
            .await
            .unwrap();
    }

    async fn status(&self, id: ChangesetId) -> ReviewStatusResponse {
        self.read(&format!("/v1/changesets/{id}/review-status?ref=main"))
            .await
    }

    async fn reviews(&self, id: ChangesetId) -> ReviewsResponse {
        self.read(&format!("/v1/changesets/{id}/reviews")).await
    }

    async fn read<T: serde::de::DeserializeOwned>(&self, uri: &str) -> T {
        self.read_as(uri, "other").await
    }

    async fn read_as<T: serde::de::DeserializeOwned>(&self, uri: &str, who: &str) -> T {
        let req = Request::builder()
            .uri(uri)
            .header(
                header::AUTHORIZATION,
                format!("Bearer {}", self.tokens[who]),
            )
            .body(Body::empty())
            .unwrap();
        let resp = self.app.clone().oneshot(req).await.unwrap();
        assert_eq!(resp.status(), StatusCode::OK);
        let body = resp.into_body().collect().await.unwrap().to_bytes();
        serde_json::from_slice(&body).unwrap()
    }

    async fn land(&self, id: ChangesetId, who: &str) -> Reply {
        let body = LandRequest {
            changeset: id,
            target_ref: "main".into(),
            create: None,
            land_id: None,
        };
        self.post("/v1/land", who, &body).await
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

/// A land refused for want of review, with `why` in the refusal.
fn needs_review(r: &Reply, why: &str) {
    assert_eq!(
        r.status,
        StatusCode::UNPROCESSABLE_ENTITY,
        "{}",
        String::from_utf8_lossy(&r.body)
    );
    let e = r.error();
    assert_eq!(
        e.code.as_deref(),
        Some(error_code::NEEDS_REVIEW),
        "{}",
        e.error
    );
    assert!(e.error.contains(NEEDS_REVIEW_MARKER), "{}", e.error);
    assert!(e.error.contains(why), "{}", e.error);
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

/// A carried approval is judged as if it were posted on the changeset it
/// carries to: one from that changeset's creator's lineage does not count.
#[tokio::test]
async fn a_carried_approval_is_judged_against_the_changeset_it_carries_to() {
    for siblings in [false, true] {
        let policy = format!(r#"{{ "refs": ["main"], "lineage": {{ "siblings": {siblings} }} }}"#);
        let api = Api::new(&policy).await;
        let main = api.repo.meta().get_ref("main").await.unwrap().unwrap();
        // `other`'s change may be approved by `orch`; `orch/w1` makes the
        // same change, naming it.
        let x = api.create(&[main], "other", "a", "1\n", None).await;
        ok(&api.review(x, "orch", Verdict::Approve).await);
        let y = api.create(&[main], "orch/w1", "a", "1\n", Some(x)).await;
        let r = api.land(y, "orch/w1").await;
        needs_review(&r, "needs approval");
        // The refusal names the approval that did not count, and why.
        needs_review(
            &r,
            &format!("the approval by orch of {x} does not count here"),
        );
        assert_eq!(api.repo.meta().get_ref("main").await.unwrap(), Some(main));
        let status = api.status(y).await;
        assert!(!status.approved);
        let origin = &status.origins[0];
        assert!(!origin.carried && origin.reviews.is_empty(), "{origin:?}");
        assert_eq!(origin.not_counted.len(), 1, "{origin:?}");
        assert_eq!(origin.not_counted[0].reviewer, "orch");
        assert!(
            origin.not_counted[0].reason.contains(REVIEW_LINEAGE_MARKER),
            "{origin:?}"
        );
        let why = origin.reason.as_deref().unwrap_or_default();
        assert!(
            why.contains("approval by orch does not count here"),
            "{why}"
        );
        assert!(why.contains(REVIEW_LINEAGE_MARKER), "{why}");
        // Nor is it listed among the reviews that carry.
        let listed = api.reviews(y).await;
        assert!(listed.reviews.is_empty(), "{:?}", listed.reviews);
        // From outside the lineage it counts, and the same land goes in.
        ok(&api.review(x, "orchid", Verdict::Approve).await);
        ok(&api.land(y, "orch/w1").await);
    }
}

/// Beside an approval that carries, one set aside is still listed with
/// its reason, and a rejection names no set-aside approval.
#[tokio::test]
async fn an_origin_that_carries_lists_the_approvals_set_aside() {
    let api = Api::new(r#"{ "refs": ["main"] }"#).await;
    let main = api.repo.meta().get_ref("main").await.unwrap().unwrap();
    let x = api.create(&[main], "other", "a", "1\n", None).await;
    ok(&api.review(x, "orch", Verdict::Approve).await);
    ok(&api.review(x, "orchid", Verdict::Approve).await);
    let y = api.create(&[main], "orch/w1", "a", "1\n", Some(x)).await;
    let status = api.status(y).await;
    let origin = &status.origins[0];
    assert!(origin.carried, "{origin:?}");
    let listed: Vec<&str> = origin.reviews.iter().map(|r| r.reviewer.as_str()).collect();
    assert_eq!(listed, ["orchid"]);
    let set_aside: Vec<&str> = origin
        .not_counted
        .iter()
        .map(|n| n.reviewer.as_str())
        .collect();
    assert_eq!(set_aside, ["orch"]);
    ok(&api.review(x, "orchid", Verdict::Reject).await);
    let r = api.land(y, "orch/w1").await;
    needs_review(&r, "rejected by orchid");
    assert!(
        !r.error().error.contains("does not count"),
        "{}",
        r.error().error
    );
}

/// A sibling's carried approval counts only where the policy leaves
/// siblings out of the lineage, as it would if posted.
#[tokio::test]
async fn a_carried_approval_by_a_sibling_follows_the_policy() {
    for siblings in [false, true] {
        let policy = format!(r#"{{ "refs": ["main"], "lineage": {{ "siblings": {siblings} }} }}"#);
        let api = Api::new(&policy).await;
        let main = api.repo.meta().get_ref("main").await.unwrap().unwrap();
        let x = api.create(&[main], "other", "a", "1\n", None).await;
        ok(&api.review(x, "orch/w2", Verdict::Approve).await);
        let y = api.create(&[main], "orch/w1", "a", "1\n", Some(x)).await;
        let r = api.land(y, "orch/w1").await;
        if siblings {
            needs_review(&r, "needs approval");
        } else {
            ok(&r);
        }
    }
}

/// A carried rejection counts whoever gave it, until its reviewer
/// replaces it.
#[tokio::test]
async fn a_carried_rejection_stands_until_its_reviewer_replaces_it() {
    let api = Api::new(r#"{ "refs": ["main"] }"#).await;
    let main = api.repo.meta().get_ref("main").await.unwrap().unwrap();
    let x = api.create(&[main], "other", "b", "1\n", None).await;
    ok(&api.review(x, "orchid", Verdict::Approve).await);
    ok(&api.review(x, "orch", Verdict::Reject).await);
    let z = api.create(&[main], "orch/w1", "b", "1\n", Some(x)).await;
    needs_review(&api.land(z, "orch/w1").await, "rejected by orch");
    // Its reviewer's own word on the copy replaces it, and `orchid`'s
    // approval carries.
    ok(&api.review(z, "orch", Verdict::Withdrawn).await);
    ok(&api.land(z, "orch/w1").await);
}

/// An approval two origins back is judged against the creator of the
/// changeset it carries to, like one on its nearest origin.
#[tokio::test]
async fn a_lineage_approval_on_an_origin_of_an_origin_is_set_aside() {
    let api = Api::new(r#"{ "refs": ["main"] }"#).await;
    let main = api.repo.meta().get_ref("main").await.unwrap().unwrap();
    let x2 = api.create(&[main], "other", "a", "1\n", None).await;
    ok(&api.review(x2, "orch", Verdict::Approve).await);
    let x1 = api
        .create_as(&[main], "other", "a", "1\n", &[x2], "copy")
        .await;
    let y = api.create(&[main], "orch/w1", "a", "1\n", Some(x1)).await;
    needs_review(&api.land(y, "orch/w1").await, "needs approval");
}

/// The creator's own approval of the change it copies does not count on
/// the copy.
#[tokio::test]
async fn the_creators_own_approval_of_an_origin_is_set_aside() {
    let api = Api::new(r#"{ "refs": ["main"] }"#).await;
    let main = api.repo.meta().get_ref("main").await.unwrap().unwrap();
    let x = api.create(&[main], "other", "a", "1\n", None).await;
    ok(&api.review(x, "orch/w1", Verdict::Approve).await);
    let y = api.create(&[main], "orch/w1", "a", "1\n", Some(x)).await;
    needs_review(&api.land(y, "orch/w1").await, "needs approval");
}

/// A server-made copy has its original's creator, so an approval of the
/// original by someone outside that creator's lineage still carries, whoever
/// asks for the land.
#[tokio::test]
async fn a_server_rebase_keeps_the_originals_approval() {
    let api = Api::new(r#"{ "refs": ["main"] }"#).await;
    let main = api.repo.meta().get_ref("main").await.unwrap().unwrap();
    let x = api.create(&[main], "other", "a", "1\n", None).await;
    ok(&api.review(x, "orch", Verdict::Approve).await);
    // `main` moves, so landing `x` makes a copy of it on the new head.
    let z = api.create(&[main], "other", "b", "1\n", None).await;
    ok(&api.review(z, "orchid", Verdict::Approve).await);
    ok(&api.land(z, "other").await);
    ok(&api.land(x, "orch/w1").await);
    let head = api.repo.meta().get_ref("main").await.unwrap().unwrap();
    assert_ne!(head, x, "the land should have made a copy");
}

/// Where an origin does not carry for another reason, its status lists
/// its reviews as they are and gives that reason, the lineage rule aside.
#[tokio::test]
async fn an_origin_that_differs_lists_its_reviews_with_that_reason() {
    let api = Api::new(r#"{ "refs": ["main"] }"#).await;
    let main = api.repo.meta().get_ref("main").await.unwrap().unwrap();
    let x = api.create(&[main], "other", "a", "1\n", None).await;
    ok(&api.review(x, "orch", Verdict::Approve).await);
    let y = api.create(&[main], "orch/w1", "a", "2\n", Some(x)).await;
    let status = api.status(y).await;
    let origin = &status.origins[0];
    assert!(!origin.carried, "{origin:?}");
    assert_eq!(origin.differs, [RepoPath::new("a").unwrap()], "{origin:?}");
    assert_eq!(origin.reviews.len(), 1, "{origin:?}");
    assert_eq!(origin.reviews[0].verdict, Verdict::Approve);
    assert_eq!(origin.reason, None, "{origin:?}");
}

/// Each reviewer's newest carried review is chosen before the lineage rule
/// sets an approval aside, so a rejection that reviewer replaced with it
/// does not come back.
#[tokio::test]
async fn a_lineage_approval_set_aside_does_not_bring_back_an_older_rejection() {
    let api = Api::new(r#"{ "refs": ["main"] }"#).await;
    let main = api.repo.meta().get_ref("main").await.unwrap().unwrap();
    // The same change twice; `orch` rejected one, then approved the other.
    let x1 = api
        .create_as(&[main], "other", "a", "1\n", &[], "one")
        .await;
    let x2 = api
        .create_as(&[main], "other", "a", "1\n", &[], "two")
        .await;
    api.review_at(x2, "orch", Verdict::Reject, 100).await;
    api.review_at(x1, "orch", Verdict::Approve, 200).await;
    let y = api
        .create_as(&[main], "orch/w1", "a", "1\n", &[x1, x2], "m")
        .await;
    // `orch` has no verdict on `y`: it neither approves nor rejects it.
    needs_review(&api.land(y, "orch/w1").await, "needs approval");
    ok(&api.review(x1, "orchid", Verdict::Approve).await);
    ok(&api.land(y, "orch/w1").await);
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

/// `approvable` says, to a write token, whether one of a pending path's
/// owners may approve it now: a reviewing token or a delegated identity
/// with the grant, outside the author's lineage. It agrees with what `POST
/// /v1/review-requests` tells the same caller about each owner. A read
/// token, a path without owners and an approved path get nothing.
#[tokio::test]
async fn approvable_says_whether_an_owner_may_approve() {
    let api = Api::new(r#"{ "refs": ["main"] }"#).await;
    let main = api.repo.meta().get_ref("main").await.unwrap().unwrap();
    // One directory per kind of owner; `x` has none.
    let owners = [
        ("token", "other"),
        ("delegated", "orch/w2"),
        ("unknown", "nobody"),
        ("no-review", "noreview"),
        ("lineage", "orch"),
    ];
    let mut files: Vec<(String, String)> = owners
        .iter()
        .map(|(d, o)| (format!("{d}/OWNERS"), format!("{o}\n")))
        .collect();
    files.extend(
        owners
            .iter()
            .map(|(d, _)| (format!("{d}/f"), "0\n".to_string())),
    );
    let head = api.commit_files(&[main], None, &files).await;
    assert!(api
        .repo
        .meta()
        .cas_ref("main", Some(main), Some(head))
        .await
        .unwrap());
    let mut changed: Vec<(String, String)> = owners
        .iter()
        .map(|(d, _)| (format!("{d}/f"), "1\n".to_string()))
        .collect();
    changed.push(("x".into(), "1\n".into()));
    let c = api.commit_files(&[head], Some("orch/w1"), &changed).await;

    let uri = format!("/v1/changesets/{c}/review-status?ref=main");
    let st: ReviewStatusResponse = api.read(&uri).await;
    let of = |st: &ReviewStatusResponse, p: &str| {
        st.paths
            .iter()
            .find(|q| q.path.as_str() == p)
            .unwrap_or_else(|| panic!("{p} in {st:?}"))
            .approvable
    };
    let want = [
        ("token", Some(true)),
        ("delegated", Some(true)),
        ("unknown", Some(false)),
        ("no-review", Some(false)),
        ("lineage", Some(false)),
    ];
    for (d, w) in want {
        assert_eq!(of(&st, &format!("{d}/f")), w, "{d}");
    }
    assert_eq!(of(&st, "x"), None, "no owners: any reviewer");

    // The same, owner by owner, from a review request by a write token.
    for ((d, owner), (_, w)) in owners.iter().zip(want) {
        let r = api.ask(c, "orchid", &[owner]).await;
        assert_eq!(
            r.status == StatusCode::OK,
            w == Some(true),
            "{d}: {} {}",
            r.status,
            String::from_utf8_lossy(&r.body)
        );
    }

    // A read token is told nothing.
    let st: ReviewStatusResponse = api.read_as(&uri, "reader").await;
    assert!(st.paths.iter().all(|p| p.approvable.is_none()), "{st:?}");

    // An approved path is not asked about.
    ok(&api.review(c, "other", Verdict::Approve).await);
    let st: ReviewStatusResponse = api.read(&uri).await;
    assert_eq!(of(&st, "token/f"), None);
    assert_eq!(of(&st, "unknown/f"), Some(false));
}
