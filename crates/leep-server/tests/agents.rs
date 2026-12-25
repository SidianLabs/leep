//! Agent identities (ADR 0112, 0119) through the HTTP API: spawn through
//! `/v1/agents` and `/v1/auth/agent`, signed tokens carrying the grants,
//! expiry, revocation by the operator's list, and scope enforcement.

use std::sync::Arc;

use axum::body::Body;
use axum::http::{header, Method, Request, StatusCode};
use axum::Router;
use http_body_util::BodyExt;
use leep_core::api::*;
use leep_core::memory::{MemoryBlobStore, MemoryMetaStore};
use leep_core::{Changeset, ChangesetId, FileChange, FileKind, Hash, RepoPath};
use leep_derive::Repo;
use leep_server::auth::{hash_token, Auth};
use leep_server::signed::generate_key;
use tower::ServiceExt;

const ORCH: &str = "orchestrator-token-for-tests";
const PLAIN: &str = "plain-write-token-for-tests";
const SCOPED: &str = "scoped-orchestrator-token";

/// One signing key pair for every server in a test run, as one operator's
/// servers share it.
fn key() -> &'static (String, String) {
    static KEY: std::sync::OnceLock<(String, String)> = std::sync::OnceLock::new();
    KEY.get_or_init(|| generate_key().unwrap())
}

/// The tokens file: `orch` may spawn, `plain` may not, `lead` is scoped
/// and may not review. `issue` adds the private key; `revoked` is the
/// operator's list; `orch_spawn` and `orch_review` are `orch`'s grants as
/// the file says now.
fn auth_with(issue: bool, revoked: &[&str], orch_spawn: bool, orch_review: bool) -> Auth {
    let (secret, public) = key();
    let a = Auth::parse(
        &serde_json::json!({ "tokens": [
            { "name": "orch", "role": "write", "hash": hash_token(ORCH), "spawn": orch_spawn,
              "checks": ["test"], "author": "Orch <o@example.com>", "review": orch_review },
            { "name": "plain", "role": "write", "hash": hash_token(PLAIN) },
            { "name": "lead", "role": "write", "hash": hash_token(SCOPED), "spawn": true,
              "refs": ["review/lead-*"], "paths": ["src"], "review": false },
        ], "signed": { "keys": { "k1": public }, "key_id": "k1", "revoked": revoked } })
        .to_string(),
    )
    .unwrap();
    if issue {
        a.with_signing_key(secret).unwrap()
    } else {
        a
    }
}

fn auth() -> Auth {
    auth_with(true, &[], true, true)
}

fn app() -> Router {
    app_and_repo().0
}

/// The router and a handle on its repository, which shares its events.
fn app_and_repo() -> (Router, Repo) {
    let repo = Repo::new(
        Arc::new(MemoryBlobStore::new()),
        Arc::new(MemoryMetaStore::new()),
    );
    (server(&repo, auth()), repo)
}

/// Another server over `repo` with `auth`: the operator's reload, or
/// another repository's server when `repo` is new.
fn server(repo: &Repo, auth: Auth) -> Router {
    let svc = Arc::new(
        leep_server::review::ReviewService::new(
            auth.reviewers(),
            leep_derive::review::ReviewRules::default(),
        )
        .with_delegated_roots(auth.review_roots())
        .with_revoked(auth.signed_revoked()),
    );
    leep_server::router_with_review(repo.clone(), 1 << 20, Some(auth), None, Some(svc))
}

fn fresh_repo() -> Repo {
    Repo::new(
        Arc::new(MemoryBlobStore::new()),
        Arc::new(MemoryMetaStore::new()),
    )
}

struct Reply {
    status: StatusCode,
    body: serde_json::Value,
}

impl Reply {
    fn code(&self) -> &str {
        self.body["code"].as_str().unwrap_or_default()
    }
    fn msg(&self) -> &str {
        self.body["error"].as_str().unwrap_or_default()
    }
    fn of<T: serde::de::DeserializeOwned>(&self) -> T {
        serde_json::from_value(self.body.clone()).unwrap()
    }
}

async fn call(app: &Router, method: Method, uri: &str, token: &str, body: Vec<u8>) -> Reply {
    let ty = if method == Method::PUT {
        "application/octet-stream"
    } else {
        "application/json"
    };
    let req = Request::builder()
        .method(method)
        .uri(uri)
        .header("content-type", ty)
        .header(header::AUTHORIZATION, format!("Bearer {token}"))
        .body(Body::from(body))
        .unwrap();
    let resp = app.clone().oneshot(req).await.unwrap();
    let status = resp.status();
    let bytes = resp.into_body().collect().await.unwrap().to_bytes();
    Reply {
        status,
        body: serde_json::from_slice(&bytes).unwrap_or(serde_json::Value::Null),
    }
}

async fn spawn(app: &Router, token: &str, req: serde_json::Value) -> Reply {
    call(
        app,
        Method::POST,
        "/v1/agents",
        token,
        serde_json::to_vec(&req).unwrap(),
    )
    .await
}

/// Spawn `name` under the token's identity and answer the child's token.
async fn child(app: &Router, token: &str, req: serde_json::Value) -> String {
    let r = spawn(app, token, req).await;
    assert_eq!(r.status, StatusCode::CREATED, "{}", r.body);
    r.of::<SpawnAgentResponse>().token
}

async fn whoami(app: &Router, token: &str) -> Reply {
    call(app, Method::GET, "/v1/whoami", token, vec![]).await
}

/// Store a changeset changing `path` on `parents`, created by `token`.
async fn commit(app: &Router, token: &str, parents: Vec<ChangesetId>, path: &str) -> ChangesetId {
    let data = path.as_bytes().to_vec();
    let h = Hash::of_blob(&data);
    let r = call(app, Method::PUT, &format!("/v1/blobs/{h}"), token, data).await;
    assert_eq!(r.status, StatusCode::NO_CONTENT, "{}", r.body);
    let cs = Changeset {
        parents,
        author: "t".into(),
        timestamp: 1,
        message: path.into(),
        changes: [(
            RepoPath::new(path).unwrap(),
            FileChange::Modify {
                content: h,
                kind: FileKind::Regular,
                size: path.len() as u64,
            },
        )]
        .into(),
        extra: Default::default(),
    };
    let r = call(
        app,
        Method::POST,
        "/v1/changesets",
        token,
        serde_json::to_vec(&cs).unwrap(),
    )
    .await;
    assert_eq!(r.status, StatusCode::OK, "{}", r.body);
    r.of::<CreateChangesetResponse>().id
}

async fn land(app: &Router, token: &str, id: ChangesetId, target: &str) -> Reply {
    call(
        app,
        Method::POST,
        "/v1/land",
        token,
        serde_json::to_vec(&LandRequest {
            changeset: id,
            target_ref: target.into(),
            create: Some(true),
            land_id: None,
            expect: None,
        })
        .unwrap(),
    )
    .await
}

#[tokio::test]
async fn spawn_authenticates_the_child_and_whoami_shows_its_lineage() {
    let app = app();
    let r = spawn(&app, ORCH, serde_json::json!({ "name": "w1", "ttl": 600 })).await;
    assert_eq!(r.status, StatusCode::CREATED, "{}", r.body);
    let s: SpawnAgentResponse = r.of();
    assert_eq!(s.agent.name, "orch/w1");
    assert_eq!(s.agent.parent, "orch");
    assert_eq!(s.agent.state, "live");
    assert_eq!(s.lineage, ["orch", "orch/w1"]);
    assert!(s.token.starts_with("leep1."), "a signed token");
    // Least by default: write inherited, no checks, no review, no spawn.
    assert!(s.agent.grants.is_write());
    assert!(s.agent.grants.checks.is_empty() && !s.agent.grants.review && !s.agent.grants.spawn);
    assert_eq!(s.agent.expires - s.agent.created, 600);

    let w: WhoAmIResponse = whoami(&app, &s.token).await.of();
    assert_eq!(w.name.as_deref(), Some("orch/w1"));
    assert_eq!(w.role.as_deref(), Some("write"));
    assert_eq!(w.kind.as_deref(), Some("agent"));
    assert_eq!(w.lineage, ["orch", "orch/w1"]);
    assert_eq!(w.expires, Some(s.agent.expires));
    // The author is the parent's, for the CLI to stamp on commits.
    assert_eq!(w.author.as_deref(), Some("Orch <o@example.com>"));
    let root: WhoAmIResponse = whoami(&app, ORCH).await.of();
    assert_eq!(root.lineage, ["orch"]);
    assert!(root.grants.unwrap().spawn);

    // The child works: it may write, and what it creates is its own.
    let id = commit(&app, &s.token, vec![], "a.txt").await;
    let r = land(&app, &s.token, id, "review/w1").await;
    assert_eq!(r.status, StatusCode::OK, "{}", r.body);

    // The same child on another repository's server, which stores
    // nothing and only verifies: the identity and its grants travel in the
    // token.
    let elsewhere = server(&fresh_repo(), auth_with(false, &[], true, true));
    let w: WhoAmIResponse = whoami(&elsewhere, &s.token).await.of();
    assert_eq!(w.name.as_deref(), Some("orch/w1"));
    assert_eq!(w.lineage, ["orch", "orch/w1"]);
    let id = commit(&elsewhere, &s.token, vec![], "b.txt").await;
    let r = land(&elsewhere, &s.token, id, "review/w1").await;
    assert_eq!(r.status, StatusCode::OK, "{}", r.body);
    // It issues nothing, though.
    let r = spawn(&elsewhere, ORCH, serde_json::json!({ "name": "w9" })).await;
    assert_eq!(
        (r.status, r.code()),
        (StatusCode::NOT_FOUND, "login_unavailable"),
        "{}",
        r.body
    );

    // Nothing is stored, so a name may be issued again (a fresh token for
    // the same identity); segments are checked.
    let r = spawn(&app, ORCH, serde_json::json!({ "name": "w1" })).await;
    assert_eq!(r.status, StatusCode::CREATED, "{}", r.body);
    for bad in ["W1", "a/b", "", "-x"] {
        let r = spawn(&app, ORCH, serde_json::json!({ "name": bad })).await;
        assert_eq!(r.status, StatusCode::BAD_REQUEST, "{bad:?}: {}", r.body);
    }
    // A token without the grant may not spawn, nor may a child it gave none.
    for t in [PLAIN, s.token.as_str()] {
        let r = spawn(&app, t, serde_json::json!({ "name": "x" })).await;
        assert_eq!(r.status, StatusCode::FORBIDDEN, "{}", r.body);
        assert!(r.msg().contains("\"spawn\" grant"), "{}", r.msg());
    }
    // A GitHub login rides along for the mirror; review_for is a grant.
    let r = spawn(
        &app,
        ORCH,
        serde_json::json!({ "name": "gh", "github": "octo-cat" }),
    )
    .await;
    assert_eq!(r.status, StatusCode::CREATED, "{}", r.body);
    assert_eq!(
        r.of::<SpawnAgentResponse>().agent.github.as_deref(),
        Some("octo-cat")
    );
    let r = spawn(
        &app,
        ORCH,
        serde_json::json!({ "name": "gh2", "github": "-bad-" }),
    )
    .await;
    assert_eq!(r.status, StatusCode::BAD_REQUEST, "{}", r.body);
    let r = spawn(
        &app,
        ORCH,
        serde_json::json!({ "name": "rf", "review_for": true }),
    )
    .await;
    assert_eq!(r.status, StatusCode::UNPROCESSABLE_ENTITY, "{}", r.body);
    assert!(r.msg().contains("(review_for)"), "{}", r.msg());
    // An unknown token is still a plain 401.
    let r = whoami(&app, &"0".repeat(64)).await;
    assert_eq!(
        (r.status, r.code()),
        (StatusCode::UNAUTHORIZED, "unauthorized")
    );
    // Nothing is stored to list or revoke: both say where to go instead.
    for (m, uri) in [
        (Method::GET, "/v1/agents"),
        (Method::DELETE, "/v1/agents/orch/w1"),
    ] {
        let r = call(&app, m, uri, ORCH, vec![]).await;
        assert_eq!(r.status, StatusCode::GONE, "{}", r.body);
        assert!(r.msg().contains("signed.revoked"), "{}", r.msg());
    }
}

/// `POST /v1/auth/agent` takes the same path: grants narrow, `spawn` is
/// inherited when not asked, and a token without the grant may not.
#[tokio::test]
async fn auth_agent_issues_the_same_identities() {
    let app = app();
    let call_agent = |t: &'static str, body: serde_json::Value| {
        let app = app.clone();
        async move {
            call(
                &app,
                Method::POST,
                "/v1/auth/agent",
                t,
                serde_json::to_vec(&body).unwrap(),
            )
            .await
        }
    };
    let r = call_agent(SCOPED, serde_json::json!({ "name": "a1" })).await;
    assert_eq!(r.status, StatusCode::OK, "{}", r.body);
    let issued: IssuedToken = r.of();
    assert_eq!(issued.name, "lead/a1");
    let w: WhoAmIResponse = whoami(&app, &issued.token).await.of();
    let g = w.grants.unwrap();
    assert_eq!(g.refs, ["review/lead-*"]);
    assert_eq!(g.paths, ["src"]);
    assert!(g.spawn, "inherited, as ADR 0117 issued children");
    // Wider than the caller: forbidden, as ADR 0117 answered it.
    let r = call_agent(
        SCOPED,
        serde_json::json!({ "name": "a2", "refs": ["main"] }),
    )
    .await;
    assert_eq!(r.status, StatusCode::FORBIDDEN, "{}", r.body);
    assert!(r.msg().contains("(refs)"), "{}", r.msg());
    let r = call_agent(PLAIN, serde_json::json!({ "name": "a3" })).await;
    assert_eq!(r.status, StatusCode::FORBIDDEN, "{}", r.body);
    assert!(r.msg().contains("\"spawn\" grant"), "{}", r.msg());
}

/// A child of a tokens-file entry lives as long as the entry may spawn,
/// and never does more than the entry may now.
#[tokio::test]
async fn a_file_root_bounds_its_lineage() {
    let (app, repo) = app_and_repo();
    let w = child(
        &app,
        ORCH,
        serde_json::json!({ "name": "w", "review": true, "checks": ["test"] }),
    )
    .await;
    let g = whoami(&app, &w)
        .await
        .of::<WhoAmIResponse>()
        .grants
        .unwrap();
    assert!(g.review);
    // The operator takes review from orch: the child loses it on the next
    // request.
    let narrowed = server(&repo, auth_with(true, &[], true, false));
    let g = whoami(&narrowed, &w)
        .await
        .of::<WhoAmIResponse>()
        .grants
        .unwrap();
    assert!(!g.review && g.checks == ["test"]);
    // And takes spawn: the whole lineage stops.
    let stopped = server(&repo, auth_with(true, &[], false, true));
    let r = whoami(&stopped, &w).await;
    assert_eq!(
        (r.status, r.code()),
        (StatusCode::UNAUTHORIZED, "token_revoked"),
        "{}",
        r.body
    );
    assert!(r.msg().contains("may no longer spawn"), "{}", r.msg());
}

/// A child asking for anything its parent lacks is refused with the rule;
/// so is a grandchild asking for what its parent was not given.
#[tokio::test]
async fn a_child_may_not_widen_its_grants() {
    let app = app();
    let cases = [
        (
            serde_json::json!({ "name": "c1", "checks": ["clippy"] }),
            "checks",
        ),
        (
            serde_json::json!({ "name": "c2", "review": true, "ttl": 60 }),
            "review",
        ),
        (
            serde_json::json!({ "name": "c3", "refs": ["main"] }),
            "refs",
        ),
        (
            serde_json::json!({ "name": "c4", "paths": ["docs"] }),
            "paths",
        ),
        (serde_json::json!({ "name": "c5", "paths": ["."] }), "paths"),
        (
            serde_json::json!({ "name": "c6", "refs": ["review/*"] }),
            "refs",
        ),
    ];
    // `lead` is scoped to review/lead-* and src, and may not review.
    for (req, rule) in &cases {
        let r = spawn(&app, SCOPED, req.clone()).await;
        assert_eq!(
            r.status,
            StatusCode::UNPROCESSABLE_ENTITY,
            "{rule}: {}",
            r.body
        );
        assert!(
            r.msg().contains("spawn would widen grants") && r.msg().contains(&format!("({rule})")),
            "{rule}: {}",
            r.msg()
        );
    }
    // Narrower is fine, and the grandchild is held to the child.
    let mid = child(
        &app,
        SCOPED,
        serde_json::json!({ "name": "mid", "role": "write", "spawn": true,
                            "refs": ["review/lead-x*"], "paths": ["src/a"] }),
    )
    .await;
    let r = spawn(
        &app,
        &mid,
        serde_json::json!({ "name": "g", "paths": ["src"] }),
    )
    .await;
    assert_eq!(r.status, StatusCode::UNPROCESSABLE_ENTITY, "{}", r.body);
    assert!(r.msg().contains("(paths)"), "{}", r.msg());
    let r = spawn(
        &app,
        &mid,
        serde_json::json!({ "name": "g", "spawn": true, "role": "read" }),
    )
    .await;
    assert_eq!(
        r.status,
        StatusCode::BAD_REQUEST,
        "spawn needs write: {}",
        r.body
    );
    let ro = child(
        &app,
        &mid,
        serde_json::json!({ "name": "ro", "role": "read" }),
    )
    .await;
    let w: WhoAmIResponse = whoami(&app, &ro).await.of();
    assert_eq!(w.lineage, ["lead", "lead/mid", "lead/mid/ro"]);
    let g = w.grants.unwrap();
    assert_eq!(
        (g.role.as_str(), g.refs.as_slice()),
        ("read", &["review/lead-x*".to_string()][..])
    );
    assert_eq!(g.paths, ["src/a"]);
    // A read identity is refused writes like a read token.
    let r = call(&app, Method::POST, "/v1/land", &ro, b"{}".to_vec()).await;
    assert_eq!(r.status, StatusCode::FORBIDDEN, "{}", r.body);
}

#[tokio::test]
async fn an_expired_parent_takes_its_children_with_it() {
    let app = app();
    let parent = child(
        &app,
        ORCH,
        serde_json::json!({ "name": "short", "ttl": 2, "spawn": true }),
    )
    .await;
    // Asking to outlive the parent is refused; the default stops with it.
    let r = spawn(
        &app,
        &parent,
        serde_json::json!({ "name": "long", "ttl": 3600 }),
    )
    .await;
    assert_eq!(r.status, StatusCode::UNPROCESSABLE_ENTITY, "{}", r.body);
    assert!(r.msg().contains("(expiry)"), "{}", r.msg());
    let r = spawn(&app, &parent, serde_json::json!({ "name": "kid" })).await;
    assert_eq!(r.status, StatusCode::CREATED, "{}", r.body);
    let kid: SpawnAgentResponse = r.of();
    let p: WhoAmIResponse = whoami(&app, &parent).await.of();
    assert_eq!(Some(kid.agent.expires), p.expires);
    assert_eq!(whoami(&app, &kid.token).await.status, StatusCode::OK);

    tokio::time::sleep(std::time::Duration::from_millis(2100)).await;
    for t in [&parent, &kid.token] {
        let r = whoami(&app, t).await;
        assert_eq!(
            (r.status, r.code()),
            (StatusCode::UNAUTHORIZED, "token_expired"),
            "{}",
            r.body
        );
    }
}

/// Revocation is the operator's list (ADR 0117): a name revokes itself
/// and everything below it, not a sibling sharing a prefix; every spawn is
/// an event with the parent as the actor.
#[tokio::test]
async fn the_operator_revokes_a_subtree() {
    let (app, repo) = app_and_repo();
    let tail = call(&app, Method::GET, "/v1/events", ORCH, vec![])
        .await
        .body["next"]
        .as_str()
        .unwrap()
        .to_string();
    let a = child(
        &app,
        ORCH,
        serde_json::json!({ "name": "a", "spawn": true }),
    )
    .await;
    let b = child(&app, &a, serde_json::json!({ "name": "b", "spawn": true })).await;
    let c = child(&app, &b, serde_json::json!({ "name": "c" })).await;
    let sib = child(&app, &a, serde_json::json!({ "name": "bb" })).await;
    let reloaded = server(&repo, auth_with(true, &["orch/a/b"], true, true));
    for t in [&b, &c] {
        let r = whoami(&reloaded, t).await;
        assert_eq!(
            (r.status, r.code()),
            (StatusCode::UNAUTHORIZED, "token_revoked"),
            "{}",
            r.body
        );
    }
    assert_eq!(whoami(&reloaded, &a).await.status, StatusCode::OK);
    assert_eq!(whoami(&reloaded, &sib).await.status, StatusCode::OK);
    repo.flush_events().await.unwrap();
    let r = call(
        &app,
        Method::GET,
        &format!("/v1/events?after={tail}&kinds=agent.spawned"),
        ORCH,
        vec![],
    )
    .await;
    let seen: Vec<(String, String)> = r.body["events"]
        .as_array()
        .unwrap()
        .iter()
        .map(|e| {
            let s = |k: &str| e[k].as_str().unwrap_or_default().to_string();
            (s("principal"), s("subject"))
        })
        .collect();
    for (p, s) in [
        ("orch", "agent:orch/a"),
        ("orch/a", "agent:orch/a/b"),
        ("orch/a/b", "agent:orch/a/b/c"),
    ] {
        assert!(seen.contains(&(p.into(), s.into())), "{seen:?}");
    }
}

#[tokio::test]
async fn scopes_are_enforced_at_land_ref_cas_and_checks() {
    let app = app();
    let w = child(
        &app,
        SCOPED,
        serde_json::json!({ "name": "w", "refs": ["review/lead-w*"], "paths": ["src/w"] }),
    )
    .await;
    // Base history by someone else, outside the scope: not the worker's to
    // answer for.
    let base = commit(&app, PLAIN, vec![], "docs/readme").await;
    assert_eq!(land(&app, PLAIN, base, "main").await.status, StatusCode::OK);

    let ok = commit(&app, &w, vec![base], "src/w/lib.rs").await;
    let r = land(&app, &w, ok, "main").await;
    assert_eq!(
        (r.status, r.code()),
        (StatusCode::FORBIDDEN, "out_of_scope"),
        "{}",
        r.body
    );
    assert!(
        r.msg().contains("ref scope") && r.msg().contains("\"main\""),
        "{}",
        r.msg()
    );
    let r = land(&app, &w, ok, "review/lead-w1").await;
    assert_eq!(r.status, StatusCode::OK, "{}", r.body);

    // A path outside the scope, even under a commit that is inside it.
    let bad = commit(&app, &w, vec![ok], "src/other.rs").await;
    let top = commit(&app, &w, vec![bad], "src/w/more.rs").await;
    let r = land(&app, &w, top, "review/lead-w1").await;
    assert_eq!(
        (r.status, r.code()),
        (StatusCode::FORBIDDEN, "out_of_scope"),
        "{}",
        r.body
    );
    assert!(
        r.msg().contains("\"src/other.rs\"") && r.msg().contains("path scope"),
        "{}",
        r.msg()
    );
    // The parent's scope covers it, so the parent may land its child's work.
    let r = land(&app, SCOPED, top, "review/lead-w1").await;
    assert_eq!(r.status, StatusCode::OK, "{}", r.body);

    // Ref CAS: the ref scope, and the path scope of what the new value brings.
    let cas = |expected: Option<ChangesetId>, new: Option<ChangesetId>| {
        serde_json::to_vec(&CasRefRequest {
            expected,
            new,
            operation: None,
            message: None,
        })
        .unwrap()
    };
    let r = call(
        &app,
        Method::POST,
        "/v1/refs/main",
        &w,
        cas(Some(base), Some(ok)),
    )
    .await;
    assert_eq!(
        (r.status, r.code()),
        (StatusCode::FORBIDDEN, "out_of_scope"),
        "{}",
        r.body
    );
    let r = call(
        &app,
        Method::POST,
        "/v1/refs/review/lead-w2",
        &w,
        cas(None, Some(top)),
    )
    .await;
    assert_eq!(
        (r.status, r.code()),
        (StatusCode::FORBIDDEN, "out_of_scope"),
        "{}",
        r.body
    );
    let r = call(
        &app,
        Method::POST,
        "/v1/refs/review/lead-w2",
        &w,
        cas(None, Some(ok)),
    )
    .await;
    assert_eq!(r.status, StatusCode::OK, "{}", r.body);
    // Someone else's history only: nothing the worker wrote, so allowed.
    let r = call(
        &app,
        Method::POST,
        "/v1/refs/review/lead-w3",
        &w,
        cas(None, Some(base)),
    )
    .await;
    assert_eq!(r.status, StatusCode::OK, "{}", r.body);

    // Checks: a ref-scoped poster attests only what its refs hold.
    let ci = child(
        &app,
        ORCH,
        serde_json::json!({ "name": "ci", "checks": ["test"], "refs": ["review/*"] }),
    )
    .await;
    let post = serde_json::json!({ "check": "test", "outcome": "pass" })
        .to_string()
        .into_bytes();
    let r = call(
        &app,
        Method::POST,
        &format!("/v1/changesets/{base}/checks"),
        &ci,
        post.clone(),
    )
    .await;
    assert_eq!(
        r.status,
        StatusCode::OK,
        "held by review/lead-w3: {}",
        r.body
    );
    let other = commit(&app, PLAIN, vec![base], "x").await;
    assert_eq!(
        land(&app, PLAIN, other, "main").await.status,
        StatusCode::OK
    );
    let r = call(
        &app,
        Method::POST,
        &format!("/v1/changesets/{other}/checks"),
        &ci,
        post,
    )
    .await;
    assert_eq!(
        (r.status, r.code()),
        (StatusCode::FORBIDDEN, "out_of_scope"),
        "{}",
        r.body
    );
}

async fn rebase(app: &Router, token: &str, id: ChangesetId, onto: ChangesetId) -> ChangesetId {
    let req = RebaseRequest {
        changeset: id,
        onto,
    };
    let body = serde_json::to_vec(&req).unwrap();
    let r = call(app, Method::POST, "/v1/rebase", token, body).await;
    assert_eq!(r.status, StatusCode::OK, "{}", r.body);
    match r.of::<RebaseResponse>() {
        RebaseResponse::Rebased { id } => id,
        other => panic!("{other:?}"),
    }
}

/// A copy the server made of a changeset is held to the path scope like the
/// changeset itself, until it has landed.
#[tokio::test]
async fn path_scope_covers_rebased_copies() {
    let app = app();
    let base = commit(&app, PLAIN, vec![], "docs/readme").await;
    let next = commit(&app, PLAIN, vec![base], "docs/next").await;
    assert_eq!(land(&app, PLAIN, next, "main").await.status, StatusCode::OK);

    let wide = commit(&app, SCOPED, vec![base], "docs/wide").await;
    let mut copy = wide;
    for onto in [next, base, next] {
        copy = rebase(&app, SCOPED, copy, onto).await;
        let top = commit(&app, SCOPED, vec![copy], "src/top").await;
        for id in [copy, top] {
            let r = land(&app, SCOPED, id, "review/lead-a").await;
            assert_eq!(
                (r.status, r.code()),
                (StatusCode::FORBIDDEN, "out_of_scope"),
                "{}",
                r.body
            );
        }
    }
    // In scope, and somebody else's: both as before.
    let fine = commit(&app, SCOPED, vec![base], "src/fine").await;
    let fine = rebase(&app, SCOPED, fine, next).await;
    let r = land(&app, SCOPED, fine, "review/lead-b").await;
    assert_eq!(r.status, StatusCode::OK, "{}", r.body);
    let theirs = commit(&app, PLAIN, vec![base], "docs/theirs").await;
    let theirs = rebase(&app, SCOPED, theirs, next).await;
    let r = land(&app, SCOPED, theirs, "review/lead-c").await;
    assert_eq!(r.status, StatusCode::OK, "{}", r.body);

    // Landed by an identity that may, the copy is history to build on.
    let r = land(&app, PLAIN, copy, "main").await;
    assert_eq!(r.status, StatusCode::OK, "{}", r.body);
    let on_top = commit(&app, SCOPED, vec![copy], "src/on_top").await;
    let r = land(&app, SCOPED, on_top, "review/lead-d").await;
    assert_eq!(r.status, StatusCode::OK, "{}", r.body);
}

/// The base a ref is replayed onto joins its history, so it is held to the
/// path scope as a landed changeset is.
#[tokio::test]
async fn rebase_onto_is_held_to_the_path_scope() {
    let app = app();
    let base = commit(&app, PLAIN, vec![], "docs/readme").await;
    let mine = commit(&app, SCOPED, vec![base], "src/mine").await;
    let name = "review/lead-a";
    assert_eq!(land(&app, SCOPED, mine, name).await.status, StatusCode::OK);
    let onto = |token: &'static str, onto: ChangesetId| {
        let req = RebaseOntoRequest {
            onto,
            expected_base: base,
            land_id: None,
        };
        let (app, body) = (app.clone(), serde_json::to_vec(&req).unwrap());
        async move {
            let uri = format!("/v1/refs/{name}/rebase-onto");
            call(&app, Method::POST, &uri, token, body).await
        }
    };

    let wide = commit(&app, SCOPED, vec![base], "docs/wide").await;
    let above = commit(&app, SCOPED, vec![wide], "src/above").await;
    for id in [wide, above] {
        let r = onto(SCOPED, id).await;
        assert_eq!(
            (r.status, r.code()),
            (StatusCode::FORBIDDEN, "out_of_scope"),
            "{}",
            r.body
        );
    }
    // Somebody else's work, and its own in scope, as before.
    let theirs = commit(&app, PLAIN, vec![base], "docs/theirs").await;
    let fine = commit(&app, SCOPED, vec![theirs], "src/fine").await;
    let r = onto(SCOPED, fine).await;
    assert_eq!(r.status, StatusCode::OK, "{}", r.body);
    assert!(matches!(
        r.of::<RebaseOntoResponse>(),
        RebaseOntoResponse::Moved { .. }
    ));
    let r = onto(PLAIN, fine).await;
    assert_ne!(r.status, StatusCode::FORBIDDEN, "{}", r.body);
}

/// A path scope holds for a root and everything it spawns (ADR 0126): what
/// another identity of the caller's root created counts as the caller's
/// own, until a ref holds it.
#[tokio::test]
async fn path_scope_covers_the_callers_whole_root() {
    let app = app();
    let refused = |r: &Reply| {
        assert_eq!(
            (r.status, r.code()),
            (StatusCode::FORBIDDEN, "out_of_scope"),
            "{}",
            r.body
        );
    };
    let base = commit(&app, PLAIN, vec![], "src/base").await;
    let one = child(&app, SCOPED, serde_json::json!({ "name": "one" })).await;
    let two = child(&app, SCOPED, serde_json::json!({ "name": "two" })).await;
    // Its parent's, its sibling's, and its own on top of its sibling's.
    let parents = commit(&app, SCOPED, vec![base], "docs/parent").await;
    let siblings = commit(&app, &two, vec![base], "docs/sibling").await;
    let on_top = commit(&app, &one, vec![siblings], "src/on-top").await;
    for id in [parents, siblings, on_top] {
        refused(&land(&app, &one, id, "review/lead-a").await);
    }
    // In scope, each lands the others' work.
    let shared = commit(&app, &two, vec![base], "src/shared").await;
    let r = land(&app, &one, shared, "review/lead-b").await;
    assert_eq!(r.status, StatusCode::OK, "{}", r.body);

    // A root without a path scope, and a child with one: the root's wider
    // work is the child's to build on once a ref holds it, not before.
    let narrow = serde_json::json!({ "name": "narrow", "paths": ["src"] });
    let narrow = child(&app, ORCH, narrow).await;
    let wide = commit(&app, ORCH, vec![base], "docs/wide").await;
    let built = commit(&app, &narrow, vec![wide], "src/built").await;
    refused(&land(&app, &narrow, built, "review/n").await);
    let r = land(&app, ORCH, wide, "main").await;
    assert_eq!(r.status, StatusCode::OK, "{}", r.body);
    let r = land(&app, &narrow, built, "review/n").await;
    assert_eq!(r.status, StatusCode::OK, "{}", r.body);
    // Another root's work is not the caller's, landed or not.
    let theirs = commit(&app, PLAIN, vec![base], "docs/theirs").await;
    let r = land(&app, &narrow, theirs, "review/t").await;
    assert_eq!(r.status, StatusCode::OK, "{}", r.body);
}

/// Store a changeset that sets or deletes each of `files`.
async fn write(
    app: &Router,
    token: &str,
    parents: &[ChangesetId],
    files: &[(&str, Option<&str>)],
) -> ChangesetId {
    let mut changes = std::collections::BTreeMap::new();
    for (path, body) in files {
        let change = match body {
            Some(b) => {
                let h = Hash::of_blob(b.as_bytes());
                let uri = format!("/v1/blobs/{h}");
                let r = call(app, Method::PUT, &uri, token, b.as_bytes().to_vec()).await;
                assert_eq!(r.status, StatusCode::NO_CONTENT, "{}", r.body);
                FileChange::Modify {
                    content: h,
                    kind: FileKind::Regular,
                    size: b.len() as u64,
                }
            }
            None => FileChange::Delete,
        };
        changes.insert(RepoPath::new(*path).unwrap(), change);
    }
    let cs = Changeset {
        parents: parents.to_vec(),
        author: "t".into(),
        timestamp: 3,
        message: format!("{files:?}"),
        changes,
        extra: Default::default(),
    };
    let body = serde_json::to_vec(&cs).unwrap();
    let r = call(app, Method::POST, "/v1/changesets", token, body).await;
    assert_eq!(r.status, StatusCode::OK, "{}", r.body);
    r.of::<CreateChangesetResponse>().id
}

async fn merged(app: &Router, token: &str, ours: ChangesetId, theirs: ChangesetId) -> ChangesetId {
    let req = MergeRequest {
        parents: [ours, theirs],
        message: "merge".into(),
        authorship: Authorship {
            author: "t".into(),
            timestamp: Some(4),
        },
        extra: Default::default(),
    };
    let body = serde_json::to_vec(&req).unwrap();
    let r = call(app, Method::POST, "/v1/merge", token, body).await;
    match r.of::<MergeResponse>() {
        MergeResponse::Merged { id } => id,
        other => panic!("{other:?}"),
    }
}

#[track_caller]
fn landed(r: &Reply) {
    assert_eq!(r.status, StatusCode::OK, "{}", r.body);
}

#[track_caller]
fn out_of_scope(r: &Reply) {
    assert_eq!(
        (r.status, r.code()),
        (StatusCode::FORBIDDEN, "out_of_scope"),
        "{}",
        r.body
    );
}

/// Whoever asks for a copy chooses its parent, so that is checked too.
#[tokio::test]
async fn path_scope_covers_what_a_copy_is_based_on() {
    let app = app();
    let base = write(&app, PLAIN, &[], &[("docs/a", Some("a"))]).await;
    let head = write(&app, PLAIN, &[base], &[("docs/b", Some("b"))]).await;
    for name in ["main", "review/lead-a"] {
        landed(&land(&app, PLAIN, head, name).await);
    }
    let wide = write(&app, SCOPED, &[head], &[("docs/wide", Some("w"))]).await;
    let theirs = write(&app, PLAIN, &[head], &[("docs/theirs", Some("t"))]).await;
    // Of a landed change and of one that has not.
    for original in [head, theirs] {
        let copy = rebase(&app, SCOPED, original, wide).await;
        out_of_scope(&land(&app, SCOPED, copy, "review/lead-a").await);
        out_of_scope(&land(&app, SCOPED, copy, "review/lead-new").await);
        let req = RebaseOntoRequest {
            onto: copy,
            expected_base: head,
            land_id: None,
        };
        let uri = "/v1/refs/review/lead-a/rebase-onto";
        let body = serde_json::to_vec(&req).unwrap();
        out_of_scope(&call(&app, Method::POST, uri, SCOPED, body).await);
    }
    // On its own work in scope, somebody else's copy is as before.
    let fine = write(&app, SCOPED, &[head], &[("src/fine", Some("f"))]).await;
    let copy = rebase(&app, SCOPED, theirs, fine).await;
    landed(&land(&app, SCOPED, copy, "review/lead-a").await);
}

/// What the target ref or the trunk holds is history; what only some other
/// ref holds is not.
#[tokio::test]
async fn path_scope_starts_where_the_target_ref_ends() {
    let app = app();
    let base = write(&app, PLAIN, &[], &[("docs/a", Some("a"))]).await;
    let next = write(&app, PLAIN, &[base], &[("src/n", Some("n"))]).await;
    for name in ["main", "review/lead-a", "review/lead-b"] {
        landed(&land(&app, PLAIN, base, name).await);
    }
    let narrow = serde_json::json!({ "name": "narrow", "paths": ["src"] });
    let narrow = child(&app, ORCH, narrow).await;
    let wide = write(&app, SCOPED, &[base], &[("docs/wide", Some("w"))]).await;
    let copy = rebase(&app, SCOPED, wide, next).await;
    let roots = write(&app, ORCH, &[base], &[("docs/root", Some("r"))]).await;
    for id in [wide, copy, roots] {
        landed(&land(&app, PLAIN, id, &format!("review/other-{id}")).await);
    }
    out_of_scope(&land(&app, SCOPED, copy, "review/lead-a").await);
    out_of_scope(&land(&app, SCOPED, copy, "review/lead-new").await);
    out_of_scope(&land(&app, &narrow, roots, "main").await);

    // Landed there as it is by an identity that may, it is built on.
    landed(&land(&app, PLAIN, wide, "review/lead-a").await);
    let on_top = write(&app, SCOPED, &[wide], &[("src/on-top", Some("o"))]).await;
    landed(&land(&app, SCOPED, on_top, "review/lead-a").await);
    out_of_scope(&land(&app, SCOPED, on_top, "review/lead-b").await);
    // On the trunk, any branch may take it in, behind or new.
    landed(&land(&app, PLAIN, wide, "main").await);
    landed(&land(&app, SCOPED, on_top, "review/lead-b").await);
    landed(&land(&app, SCOPED, on_top, "review/lead-c").await);
}

/// A land policy on one ref that lets everything through.
struct Guards(&'static str);

#[async_trait::async_trait]
impl leep_derive::LandPolicy for Guards {
    fn applies_to(&self, target_ref: &str) -> bool {
        target_ref == self.0
    }

    async fn check_land(
        &self,
        _: &Repo,
        _: &str,
        _: Option<ChangesetId>,
        _: &[ChangesetId],
    ) -> leep_core::Result<()> {
        Ok(())
    }
}

/// A child narrower than its orchestrator brings its branch up to date with
/// the trunk the orchestrator lands on, but does not take that on to a ref
/// with rules of its own.
#[tokio::test]
async fn a_branch_is_brought_up_to_date_with_the_trunk() {
    for trunk in ["main", "trunk"] {
        let repo = fresh_repo()
            .with_default_ref(trunk)
            .with_land_policy(Arc::new(Guards("release")));
        let app = server(&repo, auth());
        let narrow = serde_json::json!({ "name": "narrow", "paths": ["src"] });
        let narrow = child(&app, ORCH, narrow).await;
        let base = write(&app, PLAIN, &[], &[("docs/a", Some("a"))]).await;
        for name in [trunk, "release", "review/m", "review/r"] {
            landed(&land(&app, PLAIN, base, name).await);
        }
        let mine = write(&app, &narrow, &[base], &[("src/mine", Some("m"))]).await;
        let wide = write(&app, ORCH, &[base], &[("docs/wide", Some("w"))]).await;
        landed(&land(&app, ORCH, wide, trunk).await);

        let by_merge = merged(&app, &narrow, mine, wide).await;
        let by_rebase = rebase(&app, &narrow, mine, wide).await;
        for (id, branch) in [(by_merge, "review/m"), (by_rebase, "review/r")] {
            out_of_scope(&land(&app, &narrow, id, "release").await);
            landed(&land(&app, &narrow, id, branch).await);
            landed(&land(&app, &narrow, id, &format!("{branch}-new")).await);
        }
        // Once that ref holds it, it is history there as well.
        landed(&land(&app, ORCH, wide, "release").await);
        landed(&land(&app, &narrow, by_merge, "release").await);
    }
}

/// Work in scope lands after the target moved through other paths, however
/// it is brought up to date.
#[tokio::test]
async fn work_in_scope_follows_a_moving_target() {
    let app = app();
    let a = write(&app, PLAIN, &[], &[("docs/a", Some("1\n2\n3\n4\n5\n"))]).await;
    let name = "review/lead-a";
    landed(&land(&app, PLAIN, a, name).await);
    let mine = |n: &'static str| {
        let app = app.clone();
        async move { write(&app, SCOPED, &[a], &[(n, Some(n))]).await }
    };
    let (by_land, by_rebase, by_merge) = (
        mine("src/l").await,
        mine("src/r").await,
        mine("src/m").await,
    );
    let b = write(&app, PLAIN, &[a], &[("docs/a", Some("1\n2\n3\n4\nfive\n"))]).await;
    landed(&land(&app, PLAIN, b, name).await);
    let m = merged(&app, SCOPED, by_merge, b).await;
    landed(&land(&app, SCOPED, m, name).await);
    landed(&land(&app, SCOPED, by_land, name).await);
    let copy = rebase(&app, SCOPED, by_rebase, b).await;
    landed(&land(&app, SCOPED, copy, name).await);
    // Both sides of this one changed docs/a, in different lines.
    let side = write(&app, PLAIN, &[a], &[("docs/a", Some("one\n2\n3\n4\n5\n"))]).await;
    let m = merged(&app, SCOPED, side, b).await;
    let top = write(&app, SCOPED, &[m], &[("src/top", Some("t"))]).await;
    landed(&land(&app, SCOPED, top, "review/lead-b").await);
}

/// Outside its scope, a merge must hold what a clean merge of its parents
/// does, whichever parent comes first and whatever it records.
#[tokio::test]
async fn a_scoped_merge_is_a_clean_merge_outside_its_scope() {
    let app = app();
    let root = write(&app, PLAIN, &[], &[("src/r", Some("r"))]).await;
    let a = write(&app, PLAIN, &[root], &[("docs/a", Some("v1"))]).await;
    let both = [("docs/a", Some("v2")), ("docs/b", Some("b"))];
    let head = write(&app, PLAIN, &[a], &both).await;
    let x = write(&app, PLAIN, &[a], &[("docs/a", Some("x"))]).await;
    let name = "review/lead-a";
    landed(&land(&app, PLAIN, head, name).await);
    landed(&land(&app, PLAIN, head, "main").await);
    type Files<'a> = &'a [(&'a str, Option<&'a str>)];
    let cases: [(&[ChangesetId], Files); 8] = [
        (&[head, a], &[("docs/a", Some("v1"))]),
        (&[head, root], &[("docs/a", None), ("docs/b", None)]),
        (&[a, head], &[("src/x", Some("x"))]),
        (&[a, head], &[("docs/a", Some("v2"))]),
        (&[head, head], &[("docs/a", Some("v1"))]),
        // The parents conflict there: either side is a choice.
        (&[head, x], &[]),
        (&[head, x], &[("docs/a", Some("x"))]),
        (&[head, a, root], &[("docs/a", Some("v1"))]),
    ];
    for (parents, files) in cases {
        let m = write(&app, SCOPED, parents, files).await;
        out_of_scope(&land(&app, SCOPED, m, name).await);
        let top = write(&app, SCOPED, &[m], &[("src/top", Some("t"))]).await;
        out_of_scope(&land(&app, SCOPED, top, name).await);
    }
    // The same merges, clean; a change that repeats the parent is none.
    let fine: [(&[ChangesetId], Files); 4] = [
        (&[a, head], &both),
        (&[head, a], &[("src/y", Some("y"))]),
        (&[head, a], &[("docs/a", Some("v2"))]),
        (&[head, head, head], &[("src/z", Some("z"))]),
    ];
    for (i, (parents, files)) in fine.into_iter().enumerate() {
        let m = write(&app, SCOPED, parents, files).await;
        landed(&land(&app, SCOPED, m, &format!("review/lead-m{i}")).await);
    }
}

/// A changeset nothing recorded the creator of, as an older server or an
/// import leaves it.
async fn unrecorded(repo: &Repo, parents: &[ChangesetId], path: &str) -> ChangesetId {
    let content = Hash::of_blob(b"u");
    repo.put_blob(bytes::Bytes::from_static(b"u"))
        .await
        .unwrap();
    let change = FileChange::Modify {
        content,
        kind: FileKind::Regular,
        size: 1,
    };
    let cs = Changeset {
        parents: parents.to_vec(),
        author: "t".into(),
        timestamp: 5,
        message: path.into(),
        changes: [(RepoPath::new(path).unwrap(), change)].into(),
        extra: Default::default(),
    };
    repo.create_changeset(cs).await.unwrap()
}

/// Work of others, or of nobody known, is not the caller's to answer for,
/// but it does not hide what lies below it.
#[tokio::test]
async fn path_scope_looks_below_the_work_of_others() {
    let (app, repo) = app_and_repo();
    let base = write(&app, PLAIN, &[], &[("docs/a", Some("a"))]).await;
    landed(&land(&app, PLAIN, base, "main").await);
    landed(&land(&app, PLAIN, base, "review/lead-a").await);
    let wide = write(&app, SCOPED, &[base], &[("docs/wide", Some("w"))]).await;
    let fine = write(&app, SCOPED, &[base], &[("src/fine", Some("f"))]).await;
    for (below, ok) in [(wide, false), (fine, true)] {
        let others = write(&app, PLAIN, &[below], &[("docs/o", Some("o"))]).await;
        let old = unrecorded(&repo, &[below], "docs/old").await;
        for id in [others, old] {
            let top = write(&app, SCOPED, &[id], &[("src/top", Some("t"))]).await;
            for id in [id, top] {
                let r = land(&app, SCOPED, id, &format!("review/lead-{id}")).await;
                if ok {
                    landed(&r);
                } else {
                    out_of_scope(&r);
                }
            }
        }
    }
}

/// The caller asked for the copy, or cannot show who did.
#[tokio::test]
async fn a_copy_of_unrecorded_work_is_the_callers() {
    let (app, repo) = app_and_repo();
    let base = write(&app, PLAIN, &[], &[("docs/a", Some("a"))]).await;
    let next = write(&app, PLAIN, &[base], &[("docs/b", Some("b"))]).await;
    landed(&land(&app, PLAIN, next, "main").await);
    for (path, ok) in [("docs/old", false), ("src/old", true)] {
        let old = unrecorded(&repo, &[base], path).await;
        let once = rebase(&app, SCOPED, old, next).await;
        let twice = rebase(&app, SCOPED, once, base).await;
        for id in [once, twice] {
            let r = land(&app, SCOPED, id, &format!("review/lead-{id}")).await;
            if ok {
                landed(&r);
            } else {
                out_of_scope(&r);
            }
        }
    }
}

/// Where no ref bounds the walk it goes down to the first changeset, and
/// the trunk is no shortcut to itself or to a guarded ref.
#[tokio::test]
async fn path_scope_without_a_ref_to_start_from() {
    let repo = fresh_repo().with_land_policy(Arc::new(Guards("release")));
    let app = server(&repo, auth());
    let narrow = serde_json::json!({ "name": "narrow", "paths": ["src"] });
    let narrow = child(&app, ORCH, narrow).await;
    let wide = write(&app, ORCH, &[], &[("docs/wide", Some("w"))]).await;
    let top = write(&app, &narrow, &[wide], &[("src/top", Some("t"))]).await;
    let fine = write(&app, &narrow, &[], &[("src/fine", Some("f"))]).await;
    // Neither the target nor the default ref exists.
    out_of_scope(&land(&app, &narrow, top, "review/new").await);
    out_of_scope(&land(&app, &narrow, top, "main").await);
    landed(&land(&app, &narrow, fine, "review/fine").await);
    // The default ref does, and is the target.
    landed(&land(&app, ORCH, wide, "main").await);
    let more = write(&app, ORCH, &[wide], &[("docs/more", Some("m"))]).await;
    let over = write(&app, &narrow, &[more], &[("src/over", Some("o"))]).await;
    out_of_scope(&land(&app, &narrow, over, "main").await);
    // A guarded ref that does not exist yet.
    out_of_scope(&land(&app, &narrow, top, "release").await);
    landed(&land(&app, &narrow, top, "review/new").await);
    landed(&land(&app, &narrow, top, "main").await);
}

/// The merge bases of a criss-cross are several; what Leep's merge makes of
/// them is what counts.
#[tokio::test]
async fn a_scoped_criss_cross_merge_is_a_clean_merge_too() {
    let app = app();
    let root = write(&app, PLAIN, &[], &[("docs/a", Some("v1"))]).await;
    landed(&land(&app, PLAIN, root, "main").await);
    let one = write(&app, PLAIN, &[root], &[("docs/one", Some("1"))]).await;
    let two = write(&app, PLAIN, &[root], &[("docs/a", Some("v2"))]).await;
    let (l, r) = (
        merged(&app, PLAIN, one, two).await,
        merged(&app, PLAIN, two, one).await,
    );
    let l = write(&app, PLAIN, &[l], &[("docs/l", Some("l"))]).await;
    let r = write(&app, PLAIN, &[r], &[("docs/r", Some("r"))]).await;
    let m = merged(&app, SCOPED, l, r).await;
    landed(&land(&app, SCOPED, m, "review/lead-a").await);
    let r_too = ("docs/r", Some("r"));
    for files in [
        vec![("docs/a", Some("v1")), r_too],
        vec![("docs/one", None), r_too],
        vec![("docs/new", Some("n")), r_too],
        vec![],
    ] {
        let m = write(&app, SCOPED, &[l, r], &files).await;
        out_of_scope(&land(&app, SCOPED, m, "review/lead-b").await);
    }
}

/// One request checks so many merges; the next goes on from there.
#[tokio::test]
async fn a_long_line_of_merges_is_checked_in_steps() {
    let app = app();
    let mut trunk = write(&app, PLAIN, &[], &[("docs/a", Some("a"))]).await;
    landed(&land(&app, PLAIN, trunk, "main").await);
    let mut mine = write(&app, SCOPED, &[trunk], &[("src/m", Some("m"))]).await;
    for i in 0..300 {
        let n = i.to_string();
        trunk = write(&app, PLAIN, &[trunk], &[("docs/n", Some(&n))]).await;
        mine = merged(&app, SCOPED, mine, trunk).await;
    }
    let r = land(&app, SCOPED, mine, "review/lead-a").await;
    out_of_scope(&r);
    assert!(r.body.to_string().contains("smaller steps"), "{}", r.body);
    landed(&land(&app, SCOPED, mine, "review/lead-a").await);
}

/// A merge the scoped worker makes may bring in others' paths unchanged;
/// only what it writes itself is held to its scope.
#[tokio::test]
async fn a_merge_is_held_only_to_what_it_writes() {
    let app = app();
    let w = child(
        &app,
        SCOPED,
        serde_json::json!({ "name": "m", "paths": ["src"] }),
    )
    .await;
    let base = commit(&app, PLAIN, vec![], "docs/a").await;
    let theirs = commit(&app, PLAIN, vec![base], "docs/b").await;
    let mine = commit(&app, &w, vec![base], "src/x").await;
    // The merge, relative to its first parent, adds docs/b as theirs has it.
    let h = Hash::of_blob(b"docs/b");
    let merge = |content: Hash| Changeset {
        parents: vec![mine, theirs],
        author: "t".into(),
        timestamp: 2,
        message: "merge".into(),
        changes: [(
            RepoPath::new("docs/b").unwrap(),
            FileChange::Modify {
                content,
                kind: FileKind::Regular,
                size: 6,
            },
        )]
        .into(),
        extra: Default::default(),
    };
    let r = call(
        &app,
        Method::POST,
        "/v1/changesets",
        &w,
        serde_json::to_vec(&merge(h)).unwrap(),
    )
    .await;
    let m = r.of::<CreateChangesetResponse>().id;
    let r = land(&app, &w, m, "review/lead-m").await;
    assert_eq!(r.status, StatusCode::OK, "{}", r.body);
    // Writing its own content there instead is out of scope.
    let other = Hash::of_blob(b"mine!!");
    let r = call(
        &app,
        Method::PUT,
        &format!("/v1/blobs/{other}"),
        &w,
        b"mine!!".to_vec(),
    )
    .await;
    assert_eq!(r.status, StatusCode::NO_CONTENT);
    let r = call(
        &app,
        Method::POST,
        "/v1/changesets",
        &w,
        serde_json::to_vec(&merge(other)).unwrap(),
    )
    .await;
    let m2 = r.of::<CreateChangesetResponse>().id;
    let r = land(&app, &w, m2, "review/lead-m2").await;
    assert_eq!(
        (r.status, r.code()),
        (StatusCode::FORBIDDEN, "out_of_scope"),
        "{}",
        r.body
    );
}

/// A delegated identity with the `review` grant reviews like a tokens-file
/// reviewer: its verdict is listed and it may be asked; once revoked, its
/// verdict stops counting on the next read.
#[tokio::test]
async fn delegated_reviewers_count_until_revoked() {
    let (app, repo) = app_and_repo();
    let reviewer = child(
        &app,
        ORCH,
        serde_json::json!({ "name": "rev", "review": true }),
    )
    .await;
    let mute = child(&app, ORCH, serde_json::json!({ "name": "mute" })).await;
    let base = commit(&app, PLAIN, vec![], "base").await;
    assert_eq!(land(&app, PLAIN, base, "main").await.status, StatusCode::OK);
    let id = commit(&app, PLAIN, vec![base], "f").await;
    let approve = serde_json::to_vec(&AddReviewRequest {
        verdict: leep_core::review::Verdict::Approve,
        comment: "ok".into(),
        reviewer: None,
        source: None,
    })
    .unwrap();
    let uri = format!("/v1/changesets/{id}/reviews");
    let r = call(&app, Method::POST, &uri, &mute, approve.clone()).await;
    assert_eq!(
        r.status,
        StatusCode::FORBIDDEN,
        "no review grant: {}",
        r.body
    );
    let r = call(&app, Method::POST, &uri, &reviewer, approve).await;
    assert_eq!(r.status, StatusCode::OK, "{}", r.body);
    let listed = |r: Reply| -> Vec<String> {
        r.of::<ReviewsResponse>()
            .reviews
            .into_iter()
            .map(|e| e.review.reviewer)
            .collect()
    };
    assert_eq!(
        listed(call(&app, Method::GET, &uri, PLAIN, vec![]).await),
        ["orch/rev"]
    );
    // It may be asked for a review; one without the grant may not.
    let ask = |who: &str| {
        serde_json::to_vec(&CreateReviewRequest {
            changeset: id,
            target_ref: "main".into(),
            reviewers: vec![who.into()],
            message: String::new(),
        })
        .unwrap()
    };
    let r = call(
        &app,
        Method::POST,
        "/v1/review-requests",
        PLAIN,
        ask("orch/rev"),
    )
    .await;
    assert!(r.status.is_success(), "{}", r.body);
    // Under a root that may not review, nobody may be asked.
    let r = call(
        &app,
        Method::POST,
        "/v1/review-requests",
        PLAIN,
        ask("lead/x"),
    )
    .await;
    assert_eq!(r.status, StatusCode::BAD_REQUEST, "{}", r.body);
    let l = call(&app, Method::GET, "/v1/review-requests", PLAIN, vec![]).await;
    assert!(
        l.body
            .to_string()
            .contains("\"approved_by\":[\"orch/rev\"]"),
        "{}",
        l.body
    );
    // On another server over the same repository (the next process, or
    // after a reload) it still counts: the roster is in the repository.
    let next = server(&repo, auth());
    assert_eq!(
        listed(call(&next, Method::GET, &uri, PLAIN, vec![]).await),
        ["orch/rev"]
    );
    // Revoked by the operator, by name or by token id: the verdict no
    // longer counts.
    let revoked = server(&repo, auth_with(true, &["orch/rev"], true, true));
    assert!(listed(call(&revoked, Method::GET, &uri, PLAIN, vec![]).await).is_empty());
    let id_of = |t: &str| -> String {
        let claims = t.strip_prefix("leep1.").unwrap().split('.').next().unwrap();
        use base64::Engine as _;
        let raw = base64::engine::general_purpose::URL_SAFE_NO_PAD
            .decode(claims)
            .unwrap();
        let v: serde_json::Value = serde_json::from_slice(&raw).unwrap();
        v["jti"].as_str().unwrap().to_string()
    };
    let by_id = format!("jti:{}", id_of(&reviewer));
    let revoked = server(&repo, auth_with(true, &[by_id.as_str()], true, true));
    assert!(listed(call(&revoked, Method::GET, &uri, PLAIN, vec![]).await).is_empty());
    // A root that may no longer review takes its lineage's verdicts too.
    let narrowed = server(&repo, auth_with(true, &[], true, false));
    assert!(listed(call(&narrowed, Method::GET, &uri, PLAIN, vec![]).await).is_empty());
}

/// The reviewers the server counts are those whose token is live, however
/// many have come and gone before them.
#[tokio::test]
async fn live_reviewers_count_after_many_have_expired() {
    use leep_core::review::{
        delegated_reviewer_key, DelegatedReviewer, Verdict, DELEGATED_REVIEWER_KIND,
    };
    use leep_server::review::{RequireReview, ReviewPolicy, ReviewService};
    let policy = ReviewPolicy::parse(r#"{"refs": ["main"]}"#).unwrap();
    let svc = Arc::new(
        ReviewService::new(auth().reviewers(), policy.rules)
            .with_delegated_roots(auth().review_roots()),
    );
    let repo = fresh_repo();
    let repo = repo.with_land_policy(Arc::new(RequireReview::new(svc.clone(), policy.refs)));
    let app = leep_server::router_with_review(repo.clone(), 1 << 20, Some(auth()), None, Some(svc));

    let id = commit(&app, PLAIN, vec![], "f").await;
    let uri = format!("/v1/changesets/{id}/reviews");
    let post = |token: String, verdict: Verdict| {
        let body = serde_json::to_vec(&AddReviewRequest {
            verdict,
            comment: String::new(),
            reviewer: None,
            source: None,
        })
        .unwrap();
        let (app, uri) = (app.clone(), uri.clone());
        async move {
            let r = call(&app, Method::POST, &uri, &token, body).await;
            assert_eq!(r.status, StatusCode::OK, "{}", r.body);
        }
    };
    let grant = serde_json::json!({ "name": "rev", "review": true });
    let rev = child(&app, ORCH, grant).await;
    post(rev, Verdict::Reject).await;
    post(ORCH.into(), Verdict::Approve).await;
    let r = land(&app, PLAIN, id, "main").await;
    assert!(r.msg().contains("rejected by orch/rev"), "{}", r.body);

    // Those that came before, all ahead of it in key order.
    let mine = delegated_reviewer_key("orch/rev");
    let gone = (0..)
        .map(|i| format!("orch/w{i}"))
        .filter(|n| delegated_reviewer_key(n) < mine)
        .take(4096);
    for name in gone {
        let key = delegated_reviewer_key(&name);
        let row = DelegatedReviewer {
            jti: name.clone(),
            name,
            expires: 1,
        };
        repo.meta()
            .put_derived(DELEGATED_REVIEWER_KIND, &key, row.encode().into())
            .await
            .unwrap();
    }
    let r = land(&app, PLAIN, id, "main").await;
    assert!(r.msg().contains("rejected by orch/rev"), "{}", r.body);
}

/// The live delegated reviewers have no limit on their number, so a decision
/// never reads their list where the review index names who reviewed, only one
/// range for each changeset (ADR 0128). Without the index it reads the list
/// once, however many origins it compares.
#[tokio::test]
async fn a_decision_reads_the_delegated_reviewers_at_most_once() {
    list_reads_of_a_decision(true, 11).await;
    list_reads_of_a_decision(false, 1).await;
}

async fn list_reads_of_a_decision(indexed: bool, reads: u64) {
    use leep_core::review::Verdict;
    use leep_server::review::{RequireReview, ReviewPolicy, ReviewService};
    use leep_testkit::budget::Budget;
    let budget = Budget::new(
        Arc::new(MemoryBlobStore::new()),
        Arc::new(MemoryMetaStore::new()),
    );
    let policy = ReviewPolicy::parse(r#"{"refs": ["main"]}"#).unwrap();
    let svc = Arc::new(
        ReviewService::new(auth().reviewers(), policy.rules)
            .with_delegated_roots(auth().review_roots()),
    );
    let repo = Repo::new(budget.clone(), budget.clone())
        .with_land_policy(Arc::new(RequireReview::new(svc.clone(), policy.refs)));
    if !indexed {
        repo.unmark_review_index().await.unwrap();
    }
    let app = leep_server::router_with_review(repo.clone(), 1 << 20, Some(auth()), None, Some(svc));
    let grant = serde_json::json!({ "name": "rev", "review": true });
    let rev = child(&app, ORCH, grant).await;
    let approve = serde_json::to_vec(&AddReviewRequest {
        verdict: Verdict::Approve,
        comment: String::new(),
        reviewer: None,
        source: None,
    })
    .unwrap();

    // Ten reviewed copies of one change, all named by the one that lands.
    let first = commit(&app, PLAIN, vec![], "f").await;
    let mut cs = repo.get_changeset(first).await.unwrap();
    let mut origins = Vec::new();
    for i in 0..10 {
        cs.message = format!("copy {i}");
        let id = repo.create_changeset(cs.clone()).await.unwrap();
        let uri = format!("/v1/changesets/{id}/reviews");
        let r = call(&app, Method::POST, &uri, &rev, approve.clone()).await;
        assert_eq!(r.status, StatusCode::OK, "{}", r.body);
        origins.push(id.to_string());
    }
    cs.message = "last".into();
    cs.extra
        .insert("leep.rebased_from".into(), origins.join(","));
    let id = repo.create_changeset(cs.clone()).await.unwrap();

    let list = || format!("/v1/changesets/{id}/reviews");
    let status = || format!("/v1/changesets/{id}/review-status?ref=main");
    for uri in [list(), status()] {
        budget.start();
        let r = call(&app, Method::GET, &uri, PLAIN, vec![]).await;
        let used = budget.stop();
        assert!(r.body.to_string().contains("orch/rev"), "{}", r.body);
        assert_eq!(used.calls("meta.list_derived"), reads, "{uri}");
    }
    budget.start();
    let r = land(&app, PLAIN, id, "main").await;
    let used = budget.stop();
    assert_eq!(r.status, StatusCode::OK, "{}", r.body);
    assert_eq!(used.calls("meta.list_derived"), reads, "land");
}

fn claims_of(token: &str) -> serde_json::Value {
    use base64::Engine as _;
    let payload = token.split('.').nth(1).unwrap();
    let raw = base64::engine::general_purpose::URL_SAFE_NO_PAD
        .decode(payload)
        .unwrap();
    serde_json::from_slice(&raw).unwrap()
}

/// Revoking a token by its id ends the verdicts of the tokens below it, as
/// revoking its name does.
#[tokio::test]
async fn revoking_an_id_ends_the_verdicts_below_it() {
    use leep_core::review::*;
    let (app, repo) = app_and_repo();
    let grants = |name: &str| serde_json::json!({ "name": name, "review": true, "spawn": true });
    let lead = child(&app, ORCH, grants("lead")).await;
    let below = child(&app, &lead, grants("rev")).await;
    let beside = child(&app, ORCH, grants("rev")).await;
    let base = commit(&app, PLAIN, vec![], "base").await;
    assert_eq!(land(&app, PLAIN, base, "main").await.status, StatusCode::OK);
    let id = commit(&app, PLAIN, vec![base], "f").await;
    let uri = format!("/v1/changesets/{id}/reviews");
    let approve = serde_json::json!({ "verdict": "approve", "comment": "" });
    for t in [&below, &beside] {
        let body = approve.to_string().into_bytes();
        let r = call(&app, Method::POST, &uri, t, body).await;
        assert_eq!(r.status, StatusCode::OK, "{}", r.body);
    }
    let jti = |t: &str| claims_of(t)["jti"].as_str().unwrap().to_string();
    let counted = |revoked: Vec<String>| {
        let list: Vec<&str> = revoked.iter().map(String::as_str).collect();
        let next = server(&repo, auth_with(true, &list, true, true));
        let uri = uri.clone();
        async move {
            let r = call(&next, Method::GET, &uri, PLAIN, vec![]).await;
            assert_eq!(r.status, StatusCode::OK, "{}", r.body);
            let mut names: Vec<String> = r
                .of::<ReviewsResponse>()
                .reviews
                .into_iter()
                .map(|e| e.review.reviewer)
                .collect();
            names.sort();
            names
        }
    };
    let by_lead = vec![format!("jti:{}", jti(&lead))];
    let both = ["orch/lead/rev", "orch/rev"];
    assert_eq!(counted(vec![]).await, both);
    assert_eq!(counted(by_lead.clone()).await, ["orch/rev"]);
    // Ids of live tokens that are not above a reviewer: one beside them, and
    // one below.
    let idle = child(&app, ORCH, grants("idle")).await;
    let under = child(&app, &below, grants("under")).await;
    for t in [&idle, &under] {
        assert_eq!(counted(vec![format!("jti:{}", jti(t))]).await, both);
    }

    // Known limit (ADR 0119): a reviewer row an older server wrote names a
    // token whose ancestors no row holds, so the verdict ends by that
    // token's own id or by name only.
    let older = DelegatedReviewer {
        name: "orch/lead/rev".into(),
        expires: i64::MAX,
        jti: "older".into(),
    };
    let key = delegated_reviewer_key(&older.name);
    repo.meta()
        .put_derived(DELEGATED_REVIEWER_KIND, &key, older.encode().into())
        .await
        .unwrap();
    assert_eq!(counted(by_lead).await, both);
    assert_eq!(counted(vec!["jti:older".into()]).await, ["orch/rev"]);
    assert_eq!(counted(vec!["orch/lead".into()]).await, ["orch/rev"]);
}

/// Old rows that cannot be removed do not cost a reviewer their review.
#[tokio::test]
async fn a_review_is_stored_when_old_reviewer_rows_cannot_be_removed() {
    use leep_testkit::{Fault, FaultPlan, FaultyMetaStore, Op};
    let plan = FaultPlan::new(1);
    let meta = FaultyMetaStore::new(Arc::new(MemoryMetaStore::new()), plan.clone());
    let repo = Repo::new(Arc::new(MemoryBlobStore::new()), Arc::new(meta));
    let app = server(&repo, auth());
    let grants = |name: &str| serde_json::json!({ "name": name, "review": true, "spawn": true });
    let lead = child(&app, ORCH, grants("lead")).await;
    let rev = child(&app, &lead, grants("rev")).await;
    let id = commit(&app, PLAIN, vec![], "f").await;
    let uri = format!("/v1/changesets/{id}/reviews");
    let before = plan.calls(Op::ListDerived);
    plan.rate(&[Op::ListDerived], 1000, Fault::Fail);
    let body = br#"{"verdict":"approve","comment":""}"#.to_vec();
    let r = call(&app, Method::POST, &uri, &rev, body).await;
    assert_eq!(r.status, StatusCode::OK, "{}", r.body);
    assert_eq!(plan.calls(Op::ListDerived) - before, 2);
    plan.clear();
    let r = call(&app, Method::GET, &uri, PLAIN, vec![]).await;
    let reviews = r.of::<ReviewsResponse>().reviews;
    assert_eq!(reviews[0].review.reviewer, "orch/lead/rev");
}
