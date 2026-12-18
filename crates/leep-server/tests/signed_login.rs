//! GitHub login and agent delegation with signed tokens (ADR 0117),
//! against a fake GitHub API.

use std::sync::Arc;

use axum::body::Body;
use axum::extract::Path;
use axum::http::{header, HeaderMap, Method, Request, StatusCode};
use axum::routing::get;
use axum::{Json, Router};
use http_body_util::BodyExt;
use leep_core::api::*;
use leep_core::memory::{MemoryBlobStore, MemoryMetaStore};
use leep_derive::Repo;
use leep_server::auth::{hash_token, Auth};
use leep_server::signed::generate_key;
use tower::ServiceExt;

const FILE_TOKEN: &str = "file-token-for-tests";

/// GitHub as the server sees it: `gh-member` is octocat, an active member
/// of SidianLabs; `gh-outsider` is not a member; `gh-ci` is a member whose
/// login collides with a tokens-file name. Their tokens were issued to the
/// app `Ov23test`; `gh-other-app` and `gh-no-app` are octocat's too, issued
/// to another app and to none.
async fn fake_github() -> String {
    fn login(h: &HeaderMap) -> Option<&'static str> {
        match h.get(header::AUTHORIZATION)?.to_str().ok()? {
            "Bearer gh-member" | "Bearer gh-other-app" | "Bearer gh-no-app" => Some("Octocat"),
            "Bearer gh-outsider" => Some("stranger"),
            "Bearer gh-ci" => Some("ci"),
            "Bearer gh-collab" => Some("Collab"),
            "Bearer gh-reader" => Some("reader"),
            "Bearer gh-listed" => Some("Listed"),
            _ => None,
        }
    }
    let app = Router::new()
        .route(
            "/user",
            get(|h: HeaderMap| async move {
                let Some(l) = login(&h) else {
                    return Err(StatusCode::UNAUTHORIZED);
                };
                let mut answer = HeaderMap::new();
                let app = match h[header::AUTHORIZATION].to_str().unwrap() {
                    "Bearer gh-other-app" => Some("Ov23other"),
                    "Bearer gh-no-app" => None,
                    _ => Some("Ov23test"),
                };
                if let Some(app) = app {
                    answer.insert("x-oauth-client-id", app.parse().unwrap());
                }
                let user = serde_json::json!({
                    "login": l, "id": 42, "name": "The Octocat", "email": null
                });
                Ok((answer, Json(user)))
            }),
        )
        .route(
            "/user/memberships/orgs/{org}",
            get(|h: HeaderMap, Path(org): Path<String>| async move {
                match login(&h) {
                    Some(l) if org == "SidianLabs" && ["Octocat", "ci"].contains(&l) => {
                        Ok(Json(serde_json::json!({ "state": "active" })))
                    }
                    _ => Err(StatusCode::NOT_FOUND),
                }
            }),
        )
        .route(
            "/repos/{owner}/{repo}",
            get(
                |h: HeaderMap, Path((owner, repo)): Path<(String, String)>| async move {
                    let push = match login(&h) {
                        Some("Collab") => true,
                        Some(_) => false,
                        None => return Err(StatusCode::UNAUTHORIZED),
                    };
                    if (owner.as_str(), repo.as_str()) != ("SidianLabs", "leep") {
                        return Err(StatusCode::NOT_FOUND);
                    }
                    Ok(Json(serde_json::json!({
                        "full_name": "SidianLabs/leep",
                        "permissions": { "admin": false, "push": push, "pull": true }
                    })))
                },
            ),
        );
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
    format!("http://{addr}")
}

/// A tokens file with a `signed` section; `issue` adds the private key.
fn auth(
    dir: &std::path::Path,
    public: &str,
    secret: &str,
    api: &str,
    issue: bool,
    revoked: &[&str],
) -> Auth {
    let mut signed = serde_json::json!({
        "keys": { "k1": public },
        "key_id": "k1",
        "revoked": revoked,
        "github": { "client_id": "Ov23test", "org": "SidianLabs", "api_url": api },
    });
    if issue {
        std::fs::write(dir.join("signing.key"), secret).unwrap();
        signed["signing_key_file"] = "signing.key".into();
    }
    let file = serde_json::json!({
        "tokens": [{ "name": "ci", "role": "write", "hash": hash_token(FILE_TOKEN),
                     "spawn": true }],
        "signed": signed,
    });
    let path = dir.join(if issue {
        "tokens.json"
    } else {
        "verify-only.json"
    });
    std::fs::write(&path, file.to_string()).unwrap();
    Auth::from_file(&path).unwrap()
}

fn app(auth: Auth) -> Router {
    let repo = Repo::new(
        Arc::new(MemoryBlobStore::new()),
        Arc::new(MemoryMetaStore::new()),
    );
    leep_server::router_with_auth(repo, 1 << 20, Some(auth))
}

async fn call(
    app: &Router,
    method: Method,
    uri: &str,
    token: Option<&str>,
    body: serde_json::Value,
) -> (StatusCode, serde_json::Value) {
    let mut b = Request::builder()
        .method(method)
        .uri(uri)
        .header("content-type", "application/json");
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
    (
        status,
        serde_json::from_slice(&bytes).unwrap_or(serde_json::Value::Null),
    )
}

#[tokio::test]
async fn github_login_then_agents_work_on_every_server() {
    let api = fake_github().await;
    let dir = tempfile::tempdir().unwrap();
    let (secret, public) = generate_key().unwrap();
    let issuer = app(auth(dir.path(), &public, &secret, &api, true, &[]));

    // Public: what a client needs to start the browser login.
    let (s, cfg) = call(
        &issuer,
        Method::GET,
        "/v1/auth/config",
        None,
        serde_json::Value::Null,
    )
    .await;
    assert_eq!(s, StatusCode::OK);
    let cfg: AuthConfigResponse = serde_json::from_value(cfg).unwrap();
    assert!(cfg.signed);
    assert_eq!(cfg.github.unwrap().client_id, "Ov23test");

    // A member logs in.
    let (s, body) = call(
        &issuer,
        Method::POST,
        "/v1/auth/github",
        None,
        serde_json::json!({ "access_token": "gh-member" }),
    )
    .await;
    assert_eq!(s, StatusCode::OK, "{body}");
    let human: IssuedToken = serde_json::from_value(body).unwrap();
    assert_eq!(
        (
            human.name.as_str(),
            human.kind.as_str(),
            human.role.as_str()
        ),
        ("octocat", "human", "write")
    );
    assert!(human.token.starts_with("leep1."));
    let (s, who) = call(
        &issuer,
        Method::GET,
        "/v1/whoami",
        Some(&human.token),
        serde_json::Value::Null,
    )
    .await;
    assert_eq!(s, StatusCode::OK);
    assert_eq!(who["name"], "octocat");
    assert_eq!(
        who["author"],
        "The Octocat <42+Octocat@users.noreply.github.com>"
    );

    // Outsiders, bad GitHub tokens and tokens-file names are refused.
    let (s, _) = call(
        &issuer,
        Method::POST,
        "/v1/auth/github",
        None,
        serde_json::json!({ "access_token": "gh-outsider" }),
    )
    .await;
    assert_eq!(s, StatusCode::FORBIDDEN);
    let (s, _) = call(
        &issuer,
        Method::POST,
        "/v1/auth/github",
        None,
        serde_json::json!({ "access_token": "nope" }),
    )
    .await;
    assert_eq!(s, StatusCode::UNAUTHORIZED);
    let (s, _) = call(
        &issuer,
        Method::POST,
        "/v1/auth/github",
        None,
        serde_json::json!({ "access_token": "gh-ci" }),
    )
    .await;
    assert_eq!(s, StatusCode::CONFLICT);

    // The person delegates to an agent, which delegates further.
    let (s, body) = call(
        &issuer,
        Method::POST,
        "/v1/auth/agent",
        Some(&human.token),
        serde_json::json!({ "name": "w1", "ttl_secs": 3600 }),
    )
    .await;
    assert_eq!(s, StatusCode::OK, "{body}");
    let agent: IssuedToken = serde_json::from_value(body).unwrap();
    assert_eq!(
        (agent.name.as_str(), agent.kind.as_str()),
        ("octocat/w1", "agent")
    );
    let (s, body) = call(
        &issuer,
        Method::POST,
        "/v1/auth/agent",
        Some(&agent.token),
        serde_json::json!({ "name": "sub", "role": "read" }),
    )
    .await;
    assert_eq!(s, StatusCode::OK, "{body}");
    let sub: IssuedToken = serde_json::from_value(body).unwrap();
    assert_eq!(sub.name, "octocat/w1/sub");
    // A read token cannot write; delegation needs authentication.
    let (s, _) = call(
        &issuer,
        Method::POST,
        "/v1/auth/agent",
        Some(&sub.token),
        serde_json::json!({ "name": "x" }),
    )
    .await;
    assert_eq!(s, StatusCode::FORBIDDEN);
    let (s, _) = call(
        &issuer,
        Method::POST,
        "/v1/auth/agent",
        None,
        serde_json::json!({ "name": "x" }),
    )
    .await;
    assert_eq!(s, StatusCode::UNAUTHORIZED);
    // A tokens-file token may delegate too.
    let (s, body) = call(
        &issuer,
        Method::POST,
        "/v1/auth/agent",
        Some(FILE_TOKEN),
        serde_json::json!({ "name": "runner" }),
    )
    .await;
    assert_eq!(s, StatusCode::OK, "{body}");
    assert_eq!(body["name"], "ci/runner");
    // ... and its child works, as a child of the file entry (ADR 0119).
    let runner = body["token"].as_str().unwrap().to_string();
    let (s, who) = call(
        &issuer,
        Method::GET,
        "/v1/whoami",
        Some(&runner),
        serde_json::Value::Null,
    )
    .await;
    assert_eq!(s, StatusCode::OK, "{who}");
    assert_eq!(who["name"], "ci/runner");
    assert_eq!(who["lineage"], serde_json::json!(["ci", "ci/runner"]));

    // Another repository's server, with only the public key, accepts them all.
    let other_dir = tempfile::tempdir().unwrap();
    let other = app(auth(other_dir.path(), &public, &secret, &api, false, &[]));
    for t in [&human.token, &agent.token, &sub.token] {
        let (s, _) = call(
            &other,
            Method::GET,
            "/v1/whoami",
            Some(t),
            serde_json::Value::Null,
        )
        .await;
        assert_eq!(s, StatusCode::OK);
    }
    // It verifies but does not issue.
    let (_, cfg) = call(
        &other,
        Method::GET,
        "/v1/auth/config",
        None,
        serde_json::Value::Null,
    )
    .await;
    assert_eq!(cfg["signed"], false);

    // Revoking the agent revokes its children, not its parent.
    let revoking = app(auth(
        other_dir.path(),
        &public,
        &secret,
        &api,
        false,
        &["octocat/w1"],
    ));
    for (t, want) in [
        (&human.token, StatusCode::OK),
        (&agent.token, StatusCode::UNAUTHORIZED),
        (&sub.token, StatusCode::UNAUTHORIZED),
    ] {
        let (s, body) = call(
            &revoking,
            Method::GET,
            "/v1/whoami",
            Some(t),
            serde_json::Value::Null,
        )
        .await;
        assert_eq!(s, want, "{body}");
        if want != StatusCode::OK {
            assert_eq!(body["code"], "token_revoked");
        }
    }

    // A server with a different key accepts none of them.
    let stranger_dir = tempfile::tempdir().unwrap();
    let (secret2, public2) = generate_key().unwrap();
    let stranger = app(auth(
        stranger_dir.path(),
        &public2,
        &secret2,
        &api,
        true,
        &[],
    ));
    let (s, _) = call(
        &stranger,
        Method::GET,
        "/v1/whoami",
        Some(&human.token),
        serde_json::Value::Null,
    )
    .await;
    assert_eq!(s, StatusCode::UNAUTHORIZED);
}

/// A user-owned repository has no organization: access by repository
/// write permission or by an explicit list of logins.
#[tokio::test]
async fn repo_collaborators_and_listed_users_may_log_in() {
    let api = fake_github().await;
    let dir = tempfile::tempdir().unwrap();
    let (secret, public) = generate_key().unwrap();
    std::fs::write(dir.path().join("signing.key"), &secret).unwrap();
    let file = serde_json::json!({
        "signed": {
            "keys": { "k1": public }, "key_id": "k1", "signing_key_file": "signing.key",
            "github": { "client_id": "Ov23test", "repo": "SidianLabs/leep", "users": ["LISTED"], "api_url": api },
        },
    });
    std::fs::write(dir.path().join("tokens.json"), file.to_string()).unwrap();
    let issuer = app(Auth::from_file(&dir.path().join("tokens.json")).unwrap());
    let (_, cfg) = call(
        &issuer,
        Method::GET,
        "/v1/auth/config",
        None,
        serde_json::Value::Null,
    )
    .await;
    assert_eq!(cfg["github"]["repo"], "SidianLabs/leep");
    assert!(cfg["github"].get("org").is_none());
    for (gh, want, name) in [
        ("gh-collab", StatusCode::OK, Some("collab")),
        ("gh-listed", StatusCode::OK, Some("listed")),
        ("gh-reader", StatusCode::FORBIDDEN, None),
        ("gh-member", StatusCode::FORBIDDEN, None),
    ] {
        let (s, body) = call(
            &issuer,
            Method::POST,
            "/v1/auth/github",
            None,
            serde_json::json!({ "access_token": gh }),
        )
        .await;
        assert_eq!(s, want, "{gh}: {body}");
        if let Some(n) = name {
            assert_eq!(body["name"], n);
        } else {
            assert!(
                body["error"]
                    .as_str()
                    .unwrap()
                    .contains("write access to SidianLabs/leep"),
                "{body}"
            );
        }
    }
}

#[tokio::test]
async fn a_login_takes_a_token_of_the_servers_own_app() {
    let api = fake_github().await;
    let dir = tempfile::tempdir().unwrap();
    let (secret, public) = generate_key().unwrap();
    let issuer = app(auth(dir.path(), &public, &secret, &api, true, &[]));
    for (token, want) in [
        ("gh-member", StatusCode::OK),
        ("gh-other-app", StatusCode::UNAUTHORIZED),
        ("gh-no-app", StatusCode::UNAUTHORIZED),
    ] {
        let (s, body) = call(
            &issuer,
            Method::POST,
            "/v1/auth/github",
            None,
            serde_json::json!({ "access_token": token }),
        )
        .await;
        assert_eq!(s, want, "{token}: {body}");
        if want != StatusCode::OK {
            let said = body["error"].as_str().unwrap();
            assert!(said.contains("this server's own GitHub app"), "{said}");
        }
    }
}

/// Space around the app's id in the file is not part of it.
#[tokio::test]
async fn the_client_id_is_trimmed() {
    let api = fake_github().await;
    let (secret, public) = generate_key().unwrap();
    let file = serde_json::json!({ "signed": {
        "keys": { "k1": public }, "key_id": "k1",
        "github": { "client_id": " Ov23test\n", "org": "SidianLabs", "api_url": api },
    } });
    let auth = Auth::parse(&file.to_string()).unwrap();
    let app = app(auth.with_signing_key(&secret).unwrap());
    let config = call(
        &app,
        Method::GET,
        "/v1/auth/config",
        None,
        serde_json::Value::Null,
    );
    let (_, body) = config.await;
    assert!(body.to_string().contains("\"Ov23test\""), "{body}");
    let login = serde_json::json!({ "access_token": "gh-member" });
    let (s, body) = call(&app, Method::POST, "/v1/auth/github", None, login).await;
    assert_eq!(s, StatusCode::OK, "{body}");
}

/// The exchange needs no token, so the server caps it as a whole.
#[tokio::test]
async fn logins_over_the_servers_cap_are_told_when_to_retry() {
    let api = fake_github().await;
    let (secret, public) = generate_key().unwrap();
    let parse = |limits: serde_json::Value| {
        let mut github = serde_json::json!({
            "client_id": "Ov23test", "org": "SidianLabs", "api_url": api,
        });
        let fields = limits.as_object().unwrap().clone();
        github.as_object_mut().unwrap().extend(fields);
        let file = serde_json::json!({
            "signed": { "keys": { "k1": public }, "key_id": "k1", "github": github },
        });
        Auth::parse(&file.to_string())
    };
    let signing = parse(serde_json::json!({ "logins_per_minute": 2 })).unwrap();
    let issuer = app(signing.with_signing_key(&secret).unwrap());
    let login = |token: &'static str| {
        let body = serde_json::json!({ "access_token": token }).to_string();
        let req = Request::builder()
            .method(Method::POST)
            .uri("/v1/auth/github")
            .header("content-type", "application/json")
            .body(Body::from(body))
            .unwrap();
        issuer.clone().oneshot(req)
    };
    assert_eq!(login("nope").await.unwrap().status(), 401);
    assert_eq!(login("gh-member").await.unwrap().status(), 200);
    let refused = login("gh-member").await.unwrap();
    assert_eq!(refused.status(), StatusCode::TOO_MANY_REQUESTS);
    let wait = refused.headers()[header::RETRY_AFTER].to_str().unwrap();
    assert!((1..=30).contains(&wait.parse::<u64>().unwrap()), "{wait}");
    // Everything else answers as before.
    let (s, _) = call(
        &issuer,
        Method::GET,
        "/v1/auth/config",
        None,
        serde_json::Value::Null,
    )
    .await;
    assert_eq!(s, StatusCode::OK);

    for (bad, why) in [
        (serde_json::json!({ "logins_per_minute": 0 }), "at least 1"),
        (serde_json::json!({ "logins_at_once": 0 }), "at least 1"),
        (
            serde_json::json!({ "client_address_header": "not a name" }),
            "bad name",
        ),
        (
            serde_json::json!({ "logins_per_minute_per_address": 5 }),
            "needs client_address_header",
        ),
    ] {
        let e = parse(bad).err().expect("refused");
        assert!(e.contains(why), "{e}");
    }
}
