//! Review requests and the recorded creator of a changeset over HTTP
//! (ADR 0086).

use std::collections::BTreeMap;
use std::sync::Arc;
use std::time::Duration;

use axum::body::Body;
use axum::http::{header, Method, Request, StatusCode};
use axum::Router;
use bytes::Bytes;
use http_body_util::BodyExt;
use leep_core::api::*;
use leep_core::memory::{MemoryBlobStore, MemoryMetaStore};
use leep_core::review::Verdict;
use leep_core::{Changeset, ChangesetId, FileChange, FileKind, RepoPath};
use leep_derive::Repo;
use leep_server::auth::{hash_token, Auth};
use leep_server::review::{RequireReview, ReviewPolicy, ReviewService};
use tower::ServiceExt;

const VIEWER: &str = "tok-viewer";

fn token(name: &str) -> String {
    format!("tok-{name}")
}

fn auth() -> Auth {
    // `me` is a real name here too: `requester=me` must still mean the caller.
    let mut tokens: Vec<_> = ["alice", "bob", "carol", "me"]
        .iter()
        .map(|n| serde_json::json!({ "name": n, "role": "write", "hash": hash_token(&token(n)) }))
        .collect();
    tokens
        .push(serde_json::json!({ "name": "viewer", "role": "read", "hash": hash_token(VIEWER) }));
    tokens.push(serde_json::json!({
        "name": "agent", "role": "write", "review": false, "hash": hash_token(&token("agent"))
    }));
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
    fn json<T: serde::de::DeserializeOwned>(&self) -> T {
        serde_json::from_slice(&self.body)
            .unwrap_or_else(|e| panic!("{e}: {}", String::from_utf8_lossy(&self.body)))
    }

    fn error(&self) -> String {
        self.json::<ErrorResponse>().error
    }

    #[track_caller]
    fn ok<T: serde::de::DeserializeOwned>(&self) -> T {
        assert_eq!(
            self.status,
            StatusCode::OK,
            "{}",
            String::from_utf8_lossy(&self.body)
        );
        self.json()
    }
}

impl Api {
    /// With authentication, a review policy on `main`; without, nothing.
    fn new(with_auth: bool) -> Api {
        let mut repo = Repo::new(
            Arc::new(MemoryBlobStore::new()),
            Arc::new(MemoryMetaStore::new()),
        );
        let mut service = None;
        if with_auth {
            let policy = ReviewPolicy::parse(r#"{ "refs": ["main"] }"#).unwrap();
            let svc = Arc::new(ReviewService::new(auth().reviewers(), policy.rules));
            repo = repo.with_land_policy(Arc::new(RequireReview::new(svc.clone(), policy.refs)));
            service = Some(svc);
        }
        Api {
            app: leep_server::router_with_review(
                repo.clone(),
                1 << 20,
                with_auth.then(auth),
                None,
                service,
            ),
            repo,
        }
    }

    async fn call(&self, method: Method, uri: &str, tok: Option<&str>, body: Vec<u8>) -> Reply {
        let mut b = Request::builder()
            .method(method)
            .uri(uri)
            .header(header::HOST, "localhost")
            .header("content-type", "application/json");
        if let Some(t) = tok {
            b = b.header(header::AUTHORIZATION, format!("Bearer {t}"));
        }
        let resp = self
            .app
            .clone()
            .oneshot(b.body(Body::from(body)).unwrap())
            .await
            .unwrap();
        let (parts, body) = resp.into_parts();
        Reply {
            status: parts.status,
            body: body.collect().await.unwrap().to_bytes().to_vec(),
        }
    }

    async fn post<T: serde::Serialize>(&self, uri: &str, who: Option<&str>, body: &T) -> Reply {
        let tok = who.map(token);
        self.call(
            Method::POST,
            uri,
            tok.as_deref(),
            serde_json::to_vec(body).unwrap(),
        )
        .await
    }

    async fn get(&self, uri: &str) -> Reply {
        self.call(Method::GET, uri, Some(VIEWER), vec![]).await
    }

    /// Create a changeset through the API as `who` (no token for `None`).
    async fn commit(
        &self,
        who: Option<&str>,
        parents: &[ChangesetId],
        files: &[(&str, &str)],
        message: &str,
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
                RepoPath::new(*path).unwrap(),
                FileChange::Modify {
                    content,
                    kind: FileKind::Regular,
                    size: text.len() as u64,
                },
            );
        }
        let cs = Changeset {
            parents: parents.to_vec(),
            author: "Claude <noreply@anthropic.com>".into(),
            timestamp: 1,
            message: message.into(),
            changes,
            extra: BTreeMap::new(),
        };
        let r: CreateChangesetResponse = self.post("/v1/changesets", who, &cs).await.ok();
        r.id
    }

    async fn seed_main(&self, files: &[(&str, &str)]) -> ChangesetId {
        let head = self.commit(Some("alice"), &[], files, "seed").await;
        assert!(self
            .repo
            .meta()
            .cas_ref("main", None, Some(head))
            .await
            .unwrap());
        head
    }

    async fn request(&self, who: &str, c: ChangesetId, reviewers: &[&str], msg: &str) -> Reply {
        self.post(
            "/v1/review-requests",
            Some(who),
            &CreateReviewRequest {
                changeset: c,
                target_ref: "main".into(),
                reviewers: reviewers.iter().map(|s| s.to_string()).collect(),
                message: msg.into(),
            },
        )
        .await
    }

    async fn list(&self, query: &str) -> ReviewRequestsResponse {
        self.get(&format!("/v1/review-requests?{query}")).await.ok()
    }

    async fn ids(&self, query: &str) -> Vec<u64> {
        self.list(query)
            .await
            .requests
            .iter()
            .map(|e| e.request.id)
            .collect()
    }
}

#[tokio::test]
async fn the_creating_token_is_recorded_and_shown() {
    let api = Api::new(true);
    let c = api.commit(Some("alice"), &[], &[("a", "1\n")], "one").await;
    let info: ChangesetInfo = api.get(&format!("/v1/changesets/{c}")).await.ok();
    let by = info.created_by.expect("recorded");
    assert_eq!(by.principal, "alice");
    assert!(by.timestamp > 1_700_000_000);
    // Posting the same changeset again, as anyone, keeps the first creator.
    let again = api.commit(Some("bob"), &[], &[("a", "1\n")], "one").await;
    assert_eq!(again, c);
    let info: ChangesetInfo = api.get(&format!("/v1/changesets/{c}")).await.ok();
    assert_eq!(info.created_by, Some(by));
    // By name too (ADR 0082).
    api.repo
        .meta()
        .cas_ref("main", None, Some(c))
        .await
        .unwrap();
    let raw = api.get("/v1/changesets/main").await;
    assert_eq!(
        raw.json::<serde_json::Value>()["created_by"]["principal"],
        "alice"
    );
}

/// Re-posting the bytes of a changeset that is already stored, here one
/// stored without a creator, never makes the poster its creator.
#[tokio::test]
async fn an_existing_changeset_cannot_be_claimed() {
    let api = Api::new(true);
    let cs = Changeset {
        parents: vec![],
        author: "someone".into(),
        timestamp: 7,
        message: "stored before creators were recorded".into(),
        changes: BTreeMap::new(),
        extra: BTreeMap::new(),
    };
    let id = api.repo.create_changeset(cs.clone()).await.unwrap();
    let r: CreateChangesetResponse = api.post("/v1/changesets", Some("bob"), &cs).await.ok();
    assert_eq!(r.id, id);
    let info: ChangesetInfo = api.get(&format!("/v1/changesets/{id}")).await.ok();
    assert_eq!(info.created_by, None);
}

/// A request must name a ref that exists, and one requester may have at
/// most `MAX_OPEN_REQUESTS` open, refused with a code of its own.
#[tokio::test]
async fn requests_need_a_ref_and_are_capped() {
    use leep_core::review_request::MAX_OPEN_REQUESTS;
    let api = Api::new(true);
    let head = api.seed_main(&[("a", "0\n")]).await;
    let first = api
        .commit(Some("alice"), &[head], &[("a", "x\n")], "x")
        .await;
    let r = api
        .post(
            "/v1/review-requests",
            Some("alice"),
            &serde_json::json!({ "changeset": first, "target_ref": "nowhere" }),
        )
        .await;
    assert_eq!(r.status, StatusCode::NOT_FOUND, "{}", r.error());
    assert!(r.error().contains("nowhere"), "{}", r.error());
    // A protected ref that does not exist yet may be asked about: the land
    // that creates it needs review too.
    let fresh = Api::new(true);
    let root = fresh
        .commit(Some("alice"), &[], &[("a", "1\n")], "first")
        .await;
    let r: CreateReviewRequestResponse = fresh.request("alice", root, &["bob"], "").await.ok();
    assert_eq!(r.request.request.target_ref, "main");
    for i in 0..MAX_OPEN_REQUESTS {
        let c = api
            .commit(Some("alice"), &[head], &[("a", &format!("{i}\n"))], "c")
            .await;
        let _: CreateReviewRequestResponse = api.request("alice", c, &["bob"], "").await.ok();
    }
    let r = api.request("alice", first, &["bob"], "").await;
    assert_eq!(r.status, StatusCode::BAD_REQUEST);
    let body: ErrorResponse = r.json();
    assert_eq!(
        body.code.as_deref(),
        Some(error_code::TOO_MANY_REVIEW_REQUESTS)
    );
    assert!(body.error.contains("leep review cancel"), "{}", body.error);
    // Someone else may still ask.
    let _: CreateReviewRequestResponse = api.request("carol", first, &["bob"], "").await.ok();
}

#[tokio::test]
async fn without_authentication_nothing_is_recorded_and_requests_refuse() {
    let api = Api::new(false);
    let c = api.commit(None, &[], &[("a", "1\n")], "anon").await;
    let raw = api
        .call(Method::GET, &format!("/v1/changesets/{c}"), None, vec![])
        .await;
    let v: serde_json::Value = raw.json();
    assert!(v.get("created_by").is_none(), "{v}");
    // The old shape: a `ChangesetInfo` without the field decodes.
    let info: ChangesetInfo = serde_json::from_value(v).unwrap();
    assert_eq!(info.created_by, None);
    let r = api
        .post(
            "/v1/review-requests",
            None,
            &CreateReviewRequest {
                changeset: c,
                target_ref: "main".into(),
                reviewers: vec![],
                message: String::new(),
            },
        )
        .await;
    assert_eq!(r.status, StatusCode::BAD_REQUEST);
    assert!(r.error().contains("authentication"), "{}", r.error());
}

#[tokio::test]
async fn requests_go_to_pending_owners_and_names_are_checked() {
    let api = Api::new(true);
    let head = api
        .seed_main(&[
            ("OWNERS", "bob\ncarol\nagent\nghost\n"),
            ("src/a.rs", "1\n"),
        ])
        .await;
    let c = api
        .commit(
            Some("alice"),
            &[head],
            &[("src/a.rs", "2\n")],
            "fix a\n\nbody",
        )
        .await;

    // Default: the owners of the pending paths who may review.
    let r: CreateReviewRequestResponse = api.request("alice", c, &[], "please").await.ok();
    assert!(!r.existing);
    let req = &r.request.request;
    assert_eq!(
        (
            req.requester.as_str(),
            req.reviewers.clone(),
            req.message.as_str()
        ),
        (
            "alice",
            vec!["bob".to_string(), "carol".to_string()],
            "please"
        )
    );
    assert_eq!(req.state, ReviewRequestState::Open);
    assert_eq!(r.request.title.as_deref(), Some("fix a"));
    assert_eq!(r.request.created_by.as_ref().unwrap().principal, "alice");
    // The same request again is the same request.
    let again: CreateReviewRequestResponse = api.request("alice", c, &[], "please").await.ok();
    assert!(again.existing);
    assert_eq!(again.request.request.id, req.id);

    // Names must be reviewers, and not the requester.
    for (name, why) in [
        ("zed", "not a reviewer"),
        ("viewer", "not a reviewer"),
        ("agent", "not a reviewer"),
        ("alice", "its own request"),
    ] {
        let r = api.request("alice", c, &[name], "").await;
        assert_eq!(r.status, StatusCode::BAD_REQUEST, "{name}");
        assert!(r.error().contains(why), "{name}: {}", r.error());
    }
    // A read token may list but not ask.
    let r = api
        .call(
            Method::POST,
            "/v1/review-requests",
            Some(VIEWER),
            serde_json::to_vec(&CreateReviewRequest {
                changeset: c,
                target_ref: "main".into(),
                reviewers: vec![],
                message: String::new(),
            })
            .unwrap(),
        )
        .await;
    assert_eq!(r.status, StatusCode::FORBIDDEN);
    // Unknown changeset, bad ref.
    let ghost = ChangesetId(leep_core::Hash::of_blob(b"ghost"));
    assert_eq!(
        api.request("alice", ghost, &[], "").await.status,
        StatusCode::NOT_FOUND
    );
    let r = api
        .post(
            "/v1/review-requests",
            Some("alice"),
            &serde_json::json!({ "changeset": c, "target_ref": "a..b" }),
        )
        .await;
    assert_eq!(r.status, StatusCode::BAD_REQUEST);
    // Already on the ref.
    assert_eq!(
        api.request("alice", head, &["bob"], "").await.status,
        StatusCode::BAD_REQUEST
    );

    // The inbox of each owner, and of nobody else.
    assert_eq!(api.ids("reviewer=bob&open=true").await, [req.id]);
    assert_eq!(api.ids("reviewer=carol").await, [req.id]);
    assert!(api.ids("reviewer=alice").await.is_empty());
    assert_eq!(api.ids("requester=alice").await, [req.id]);
}

#[tokio::test]
async fn listing_filters_pages_and_withdraws() {
    let api = Api::new(true);
    let head = api.seed_main(&[("a", "1\n")]).await;
    let mut ids = Vec::new();
    for (i, (who, to)) in [
        ("alice", vec!["bob"]),
        ("alice", vec![]),
        ("bob", vec!["carol"]),
    ]
    .into_iter()
    .enumerate()
    {
        let c = api
            .commit(
                Some(who),
                &[head],
                &[("a", &format!("{i}\n"))],
                &format!("c{i}"),
            )
            .await;
        let r: CreateReviewRequestResponse = api.request(who, c, &to, "").await.ok();
        ids.push(r.request.request.id);
    }
    // No owners anywhere: the default is any reviewer.
    let any: ReviewRequestEntry = api
        .get(&format!("/v1/review-requests/{}", ids[1]))
        .await
        .ok();
    assert!(any.request.reviewers.is_empty());
    assert_eq!(api.ids("reviewer=bob").await, [ids[1], ids[0]]);
    assert_eq!(api.ids("reviewer=carol").await, [ids[2], ids[1]]);
    assert!(api.ids("reviewer=alice").await.is_empty(), "named nowhere");
    assert_eq!(api.ids("requester=alice").await, [ids[1], ids[0]]);
    assert_eq!(api.ids("ref=main").await, [ids[2], ids[1], ids[0]]);
    assert!(api.ids("ref=dev").await.is_empty());

    // Pages, newest first.
    let page = api.list("limit=2").await;
    assert_eq!(page.requests.len(), 2);
    let next = page.next.expect("a next page");
    assert_eq!(api.ids(&format!("limit=2&before={next}")).await, [ids[0]]);

    // Only the requester withdraws.
    let uri = format!("/v1/review-requests/{}/withdraw", ids[0]);
    let r = api.post(&uri, Some("bob"), &()).await;
    assert_eq!(r.status, StatusCode::FORBIDDEN);
    assert!(r.error().contains("only alice"), "{}", r.error());
    let w: ReviewRequestEntry = api.post(&uri, Some("alice"), &()).await.ok();
    assert_eq!(w.request.state, ReviewRequestState::Withdrawn);
    assert!(w.request.closed.is_some());
    assert_eq!(api.ids("reviewer=bob&open=true").await, [ids[1]]);
    assert_eq!(api.ids("open=false").await, [ids[0]]);
    assert_eq!(api.ids("state=withdrawn").await, [ids[0]]);

    // Bad queries.
    for q in [
        "state=closed",
        "state=open&open=true",
        "limit=0",
        "changeset=xyz",
        "reviewer=",
    ] {
        let r = api.get(&format!("/v1/review-requests?{q}")).await;
        assert_eq!(r.status, StatusCode::BAD_REQUEST, "{q}");
    }
    assert_eq!(
        api.get("/v1/review-requests/999").await.status,
        StatusCode::NOT_FOUND
    );
    assert_eq!(
        api.get("/v1/review-requests/x").await.status,
        StatusCode::BAD_REQUEST
    );
}

/// A land closes the request of what it landed, even through a rebase,
/// and never fails or waits for it.
#[tokio::test]
async fn landing_closes_the_request() {
    let api = Api::new(true);
    let head = api
        .seed_main(&[("OWNERS", "bob\n"), ("a", "1\n"), ("b", "1\n")])
        .await;
    let c = api
        .commit(Some("alice"), &[head], &[("a", "2\n")], "change a")
        .await;
    let r: CreateReviewRequestResponse = api.request("alice", c, &[], "").await.ok();
    let id = r.request.request.id;
    assert_eq!(r.request.request.reviewers, ["bob"]);
    // Someone lands first, so this land replays `c`.
    let other = api
        .commit(Some("carol"), &[head], &[("b", "2\n")], "change b")
        .await;
    let review = |x: ChangesetId, who: &'static str, verdict: Verdict| {
        let api = &api;
        async move {
            let r = api
                .post(
                    &format!("/v1/changesets/{x}/reviews"),
                    Some(who),
                    &AddReviewRequest {
                        verdict,
                        comment: String::new(),
                        reviewer: None,
                        source: None,
                    },
                )
                .await;
            r.ok::<AddReviewResponse>()
        }
    };
    let entry_of = |e: &ReviewRequestsResponse| {
        let e = &e.requests[0];
        (e.approved_by.clone(), e.rejected_by.clone())
    };
    // The listing says who has answered (ADR 0087).
    let none: (Vec<String>, Vec<String>) = Default::default();
    assert_eq!(entry_of(&api.list("reviewer=bob").await), none);
    review(c, "carol", Verdict::Reject).await;
    review(c, "bob", Verdict::Approve).await;
    assert_eq!(
        entry_of(&api.list("reviewer=bob").await),
        (vec!["bob".to_string()], vec!["carol".to_string()])
    );
    review(c, "carol", Verdict::Withdrawn).await;
    let raw: serde_json::Value = api.get("/v1/review-requests?reviewer=bob").await.json();
    assert_eq!(raw["requests"][0]["approved_by"][0], "bob");
    assert!(raw["requests"][0].get("rejected_by").is_none());
    review(other, "bob", Verdict::Approve).await;
    let land = |x: ChangesetId| LandRequest {
        changeset: x,
        target_ref: "main".into(),
        create: None,
        land_id: None,
    };
    let _: LandResponse = api.post("/v1/land", Some("carol"), &land(other)).await.ok();
    let landed = match api.post("/v1/land", Some("alice"), &land(c)).await.ok() {
        LandResponse::Landed {
            landed, rebased, ..
        } => {
            assert!(rebased);
            landed
        }
        other => panic!("{other:?}"),
    };
    // Closing runs beside the land's answer.
    let mut entry = None;
    for _ in 0..200 {
        let e: ReviewRequestEntry = api.get(&format!("/v1/review-requests/{id}")).await.ok();
        if e.request.state != ReviewRequestState::Open {
            entry = Some(e);
            break;
        }
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    let entry = entry.expect("closed by the land");
    assert_eq!(entry.request.state, ReviewRequestState::Landed);
    assert_eq!(entry.request.landed_as, Some(landed));
    assert!(api.ids("reviewer=bob&open=true").await.is_empty());
    assert_eq!(api.ids("state=landed").await, [id]);
    // A verdict on what already landed is kept, and says so.
    assert_eq!(
        review(landed, "bob", Verdict::Approve).await.on_refs,
        ["main"]
    );
}

/// A verdict is shown as the request's outcome, with a reject's reason, but
/// does not close it: only a land or a withdrawal does (ADR 0121).
#[tokio::test]
async fn a_verdict_sets_the_outcome_and_leaves_the_request_open() {
    let api = Api::new(true);
    let head = api.seed_main(&[("OWNERS", "bob\n"), ("a", "1\n")]).await;
    let c = api
        .commit(Some("alice"), &[head], &[("a", "2\n")], "change a")
        .await;
    let r: CreateReviewRequestResponse = api.request("alice", c, &["bob"], "").await.ok();
    let id = r.request.request.id;
    assert_eq!(r.request.outcome, Some(ReviewOutcome::Pending));
    assert!(r.request.verdicts.is_empty());
    let review = |who: &'static str, verdict: Verdict, comment: &str| {
        let api = &api;
        let comment = comment.to_string();
        async move {
            let _: AddReviewResponse = api
                .post(
                    &format!("/v1/changesets/{c}/reviews"),
                    Some(who),
                    &AddReviewRequest {
                        verdict,
                        comment,
                        reviewer: None,
                        source: None,
                    },
                )
                .await
                .ok();
        }
    };
    let get = || async {
        let e: ReviewRequestEntry = api.get(&format!("/v1/review-requests/{id}")).await.ok();
        e
    };

    review("bob", Verdict::Reject, "needs a test").await;
    let e = get().await;
    assert_eq!(e.request.state, ReviewRequestState::Open);
    assert_eq!(e.outcome, Some(ReviewOutcome::Rejected));
    assert_eq!(e.verdicts.len(), 1);
    assert_eq!(
        (e.verdicts[0].reviewer.as_str(), e.verdicts[0].verdict),
        ("bob", Verdict::Reject)
    );
    assert_eq!(e.verdicts[0].comment, "needs a test");
    assert!(e.verdicts[0].timestamp > 0);
    // Still open, so the requester's own list and the open filter keep it.
    assert_eq!(api.ids("requester=alice&open=true").await, [id]);

    // Someone not asked approving does not make it approved; bob does.
    review("bob", Verdict::Withdrawn, "").await;
    review("carol", Verdict::Approve, "").await;
    let e = get().await;
    assert_eq!(e.outcome, Some(ReviewOutcome::Pending));
    assert_eq!(e.verdicts.len(), 1, "withdrawn verdicts are not listed");
    review("bob", Verdict::Approve, "ok").await;
    let raw: serde_json::Value = api.get(&format!("/v1/review-requests/{id}")).await.json();
    assert_eq!(raw["state"], "open");
    assert_eq!(raw["outcome"], "approved");
    assert_eq!(raw["verdicts"][0]["reviewer"], "bob");
    assert_eq!(raw["verdicts"][0]["comment"], "ok");
    assert_eq!(raw["verdicts"][1]["reviewer"], "carol");
    assert!(raw["verdicts"][1].get("comment").is_none());
    let listed = api.list("requester=alice").await;
    assert_eq!(listed.requests[0].outcome, Some(ReviewOutcome::Approved));
}

impl Api {
    async fn verdict(&self, x: ChangesetId, who: &str, verdict: Verdict) {
        let _: AddReviewResponse = self
            .post(
                &format!("/v1/changesets/{x}/reviews"),
                Some(who),
                &AddReviewRequest {
                    verdict,
                    comment: String::new(),
                    reviewer: None,
                    source: None,
                },
            )
            .await
            .ok();
    }
}

/// A request asking about work its requester changed since: superseded by
/// the newer request, out of the inbox, and listed with why.
#[tokio::test]
async fn asking_again_after_more_work_supersedes_the_request() {
    let api = Api::new(true);
    let head = api.seed_main(&[("a", "0\n")]).await;
    let c1 = api
        .commit(Some("alice"), &[head], &[("a", "1\n")], "one")
        .await;
    let first: CreateReviewRequestResponse = api.request("alice", c1, &["bob"], "").await.ok();
    // A creation time strictly after the request's, in whole seconds.
    tokio::time::sleep(Duration::from_millis(1100)).await;
    let c2 = api
        .commit(Some("alice"), &[c1], &[("a", "2\n")], "two")
        .await;
    let second: CreateReviewRequestResponse = api.request("alice", c2, &["bob"], "").await.ok();
    assert_eq!(
        api.ids("reviewer=bob&open=true").await,
        [second.request.request.id]
    );
    let all = api.list("requester=alice").await;
    let old = all
        .requests
        .iter()
        .find(|e| e.request.id == first.request.request.id)
        .unwrap();
    assert_eq!(old.request.state, ReviewRequestState::Withdrawn);
    assert_eq!(old.closed_reason, Some(CloseReason::Superseded));
    assert_eq!(old.superseded_by, Some(c2));
    assert_eq!(old.request.landed_as, None);
    let raw: serde_json::Value = api
        .get(&format!("/v1/review-requests/{}", first.request.request.id))
        .await
        .json();
    assert_eq!(raw["state"], "withdrawn", "what older clients read");
    assert_eq!(raw["closed_reason"], "superseded");
    assert_eq!(raw["superseded_by"], c2.to_string());
}

/// `unanswered` leaves out what the reviewer answered, and a request open
/// to anyone once anyone answered it.
#[tokio::test]
async fn unanswered_leaves_out_answered_requests() {
    let api = Api::new(true);
    let head = api.seed_main(&[("a", "0\n"), ("b", "0\n")]).await;
    let named = api
        .commit(Some("alice"), &[head], &[("a", "1\n")], "named")
        .await;
    let anyone = api
        .commit(Some("alice"), &[head], &[("b", "1\n")], "anyone")
        .await;
    let n: CreateReviewRequestResponse = api
        .request("alice", named, &["bob", "carol"], "")
        .await
        .ok();
    let a: CreateReviewRequestResponse = api.request("alice", anyone, &[], "").await.ok();
    assert!(a.request.request.reviewers.is_empty());
    let (n, a) = (n.request.request.id, a.request.request.id);
    api.verdict(named, "bob", Verdict::Approve).await;
    api.verdict(anyone, "bob", Verdict::Reject).await;
    assert_eq!(api.ids("reviewer=carol&open=true").await, [a, n]);
    assert_eq!(
        api.ids("reviewer=carol&open=true&unanswered=true").await,
        [n]
    );
    assert!(api
        .ids("reviewer=bob&open=true&unanswered=true")
        .await
        .is_empty());
    // A withdrawn verdict is no answer.
    api.verdict(named, "bob", Verdict::Withdrawn).await;
    assert_eq!(api.ids("reviewer=bob&unanswered=true").await, [n]);
    let r = api.get("/v1/review-requests?unanswered=true").await;
    assert_eq!(r.status, StatusCode::BAD_REQUEST);
}

/// A waiting listing answers as soon as a request for the reviewer
/// arrives, and with an empty page when the wait is over.
#[tokio::test]
async fn a_waiting_inbox_answers_when_a_request_arrives() {
    let api = Arc::new(Api::new(true));
    let head = api.seed_main(&[("a", "0\n")]).await;
    let c = api
        .commit(Some("alice"), &[head], &[("a", "1\n")], "c")
        .await;
    let started = std::time::Instant::now();
    let empty = api.list("reviewer=bob&open=true&wait=1").await;
    assert!(empty.requests.is_empty());
    assert!(started.elapsed() >= Duration::from_millis(900));

    let waiting = {
        let api = api.clone();
        tokio::spawn(async move {
            let started = std::time::Instant::now();
            let page = api
                .list("reviewer=bob&open=true&unanswered=true&wait=20")
                .await;
            (page, started.elapsed())
        })
    };
    tokio::time::sleep(Duration::from_millis(300)).await;
    let made: CreateReviewRequestResponse = api.request("alice", c, &["bob"], "").await.ok();
    let (page, took) = waiting.await.unwrap();
    assert_eq!(page.requests.len(), 1);
    assert_eq!(page.requests[0].request.id, made.request.request.id);
    assert!(
        took < Duration::from_secs(4),
        "woken, not rechecked: {took:?}"
    );

    // Something listed already: no wait.
    let started = std::time::Instant::now();
    assert_eq!(api.ids("reviewer=bob&open=true&wait=20").await.len(), 1);
    assert!(started.elapsed() < Duration::from_secs(2));
    let r = api.get("/v1/review-requests?wait=-1").await;
    assert_eq!(r.status, StatusCode::BAD_REQUEST);
}

/// Past the server's expiry a request closes as expired and leaves the
/// inbox; its requester may ask again.
#[tokio::test]
async fn an_unanswered_request_expires() {
    use leep_core::review_request::NewReviewRequest;
    let api = Api::new(true);
    let _ = api.repo.clone().with_review_request_expiry(Some(3600));
    let head = api.seed_main(&[("a", "0\n")]).await;
    let c = api
        .commit(Some("alice"), &[head], &[("a", "1\n")], "c")
        .await;
    let old = api
        .repo
        .meta()
        .put_review_request(&NewReviewRequest {
            changeset: c,
            target_ref: "main".into(),
            requester: "alice".into(),
            reviewers: vec!["bob".into()],
            message: String::new(),
            created: leep_core::store::unix_now() - 3601,
        })
        .await
        .unwrap();
    assert!(api.ids("reviewer=bob&open=true").await.is_empty());
    let e: ReviewRequestEntry = api
        .get(&format!("/v1/review-requests/{}", old.id))
        .await
        .ok();
    assert_eq!(e.request.state, ReviewRequestState::Withdrawn);
    assert_eq!(e.closed_reason, Some(CloseReason::Expired));
    assert_eq!((e.request.landed_as, e.superseded_by), (None, None));
    assert_eq!(api.ids("state=withdrawn").await, [old.id]);
    let again: CreateReviewRequestResponse = api.request("alice", c, &["bob"], "").await.ok();
    assert!(!again.existing);
    assert_eq!(
        api.ids("reviewer=bob&open=true").await,
        [again.request.request.id]
    );
}

/// `requester=me` and `reviewer=me` name the caller, whatever tokens exist:
/// a token really named `me` finds its own requests that way, and nobody
/// else finds them that way. The answer names who `me` was.
#[tokio::test]
async fn me_names_the_caller() {
    let api = Api::new(true);
    let c = api.commit(Some("alice"), &[], &[("a", "1\n")], "one").await;
    let by_alice = api
        .request("alice", c, &["bob"], "")
        .await
        .ok::<CreateReviewRequestResponse>();
    let by_me = api
        .request("me", c, &["carol"], "")
        .await
        .ok::<CreateReviewRequestResponse>();
    let for_me = api
        .request("carol", c, &["me"], "")
        .await
        .ok::<CreateReviewRequestResponse>();
    let ids = |l: &ReviewRequestsResponse| -> Vec<u64> {
        l.requests.iter().map(|e| e.request.id).collect()
    };
    let (tok_alice, tok_me, tok_bob) = (token("alice"), token("me"), token("bob"));

    let l = list_as(&api, &tok_alice, "requester=me").await;
    assert_eq!(ids(&l), [by_alice.request.request.id]);
    assert_eq!(l.me.as_deref(), Some("alice"));
    let l = list_as(&api, &tok_bob, "reviewer=me").await;
    assert_eq!(ids(&l), [by_alice.request.request.id]);
    assert_eq!(l.me.as_deref(), Some("bob"));
    // The token named `me`.
    let l = list_as(&api, &tok_me, "requester=me").await;
    assert_eq!(ids(&l), [by_me.request.request.id]);
    assert_eq!(l.me.as_deref(), Some("me"));
    let l = list_as(&api, &tok_me, "reviewer=me").await;
    assert_eq!(ids(&l), [for_me.request.request.id]);
    // A read token is the caller too.
    let l = list_as(&api, VIEWER, "requester=me").await;
    assert!(l.requests.is_empty());
    assert_eq!(l.me.as_deref(), Some("viewer"));
    // Without `me`, nothing is named.
    let l = list_as(&api, &tok_alice, "requester=alice").await;
    assert_eq!(ids(&l), [by_alice.request.request.id]);
    assert_eq!(l.me, None);

    // Over pages: `before` keeps naming the caller.
    let c2 = api.commit(Some("alice"), &[], &[("b", "1\n")], "two").await;
    let c3 = api
        .commit(Some("alice"), &[], &[("c", "1\n")], "three")
        .await;
    let mut mine = vec![by_alice.request.request.id];
    for c in [c2, c3] {
        let r = api.request("alice", c, &["bob"], "").await;
        mine.push(r.ok::<CreateReviewRequestResponse>().request.request.id);
    }
    mine.reverse();
    let first = list_as(&api, &tok_alice, "requester=me&limit=2").await;
    assert_eq!(ids(&first), mine[..2]);
    assert_eq!(first.me.as_deref(), Some("alice"));
    let next = first.next.expect("a second page");
    let second = list_as(
        &api,
        &tok_alice,
        &format!("requester=me&limit=2&before={next}"),
    )
    .await;
    assert_eq!(ids(&second), mine[2..]);
    assert_eq!(second.me.as_deref(), Some("alice"));
    // A waiting listing names the caller too: at once when something is
    // listed, and after the wait when nothing is.
    let l = list_as(&api, &tok_alice, "requester=me&wait=5").await;
    assert_eq!(ids(&l), mine);
    assert_eq!(l.me.as_deref(), Some("alice"));
    let l = list_as(&api, VIEWER, "requester=me&wait=0.2").await;
    assert!(l.requests.is_empty());
    assert_eq!(l.me.as_deref(), Some("viewer"));

    // Without authentication there is nobody to be.
    let open = Api::new(false);
    let r = open
        .call(
            Method::GET,
            "/v1/review-requests?requester=me",
            None,
            vec![],
        )
        .await;
    assert_eq!(
        r.status,
        StatusCode::BAD_REQUEST,
        "{}",
        String::from_utf8_lossy(&r.body)
    );

    // Advertised, so clients send `me` only where it is understood.
    let ready = api.call(Method::GET, "/v1/ready", None, vec![]).await;
    let ready: ReadyResponse = ready.ok();
    assert!(ready
        .features
        .iter()
        .any(|f| f == FEATURE_REVIEW_REQUESTS_ME));
}

async fn list_as(api: &Api, tok: &str, q: &str) -> ReviewRequestsResponse {
    api.call(
        Method::GET,
        &format!("/v1/review-requests?{q}"),
        Some(tok),
        vec![],
    )
    .await
    .ok()
}
