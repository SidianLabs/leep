//! `POST /v1/land/check` (ADR 0060 section 3): who may ask, that it answers
//! what the land then answers and moves nothing, its refusals, and a
//! squash sent in the body.

use std::collections::BTreeMap;
use std::sync::Arc;

use axum::body::Body;
use axum::http::{header, Method, Request, StatusCode};
use axum::Router;
use bytes::Bytes;
use http_body_util::BodyExt;
use leep_core::api::{LandAnswer, LandResponse, ReadyResponse, FEATURE_LAND_CHECK};
use leep_core::memory::{MemoryBlobStore, MemoryMetaStore};
use leep_core::{Changeset, ChangesetId, FileChange, FileKind, RepoPath};
use leep_derive::Repo;
use leep_server::auth::{hash_token, Auth};
use tower::ServiceExt;

const READ: &str = "read-token-for-tests";
const WRITE: &str = "write-token-for-tests";
const SCOPED: &str = "scoped-token-for-tests";

fn repo() -> Repo {
    Repo::new(
        Arc::new(MemoryBlobStore::new()),
        Arc::new(MemoryMetaStore::new()),
    )
}

fn auth() -> Auth {
    Auth::parse(
        &serde_json::json!({ "tokens": [
            { "name": "viewer", "role": "read", "hash": hash_token(READ) },
            { "name": "agent", "role": "write", "hash": hash_token(WRITE) },
            { "name": "lead", "role": "write", "hash": hash_token(SCOPED),
              "refs": ["review/lead-*"], "paths": ["src"] },
        ]})
        .to_string(),
    )
    .unwrap()
}

struct Reply {
    status: StatusCode,
    body: Vec<u8>,
}

impl Reply {
    fn answer(&self) -> LandAnswer {
        assert_eq!(
            self.status,
            StatusCode::OK,
            "{}",
            String::from_utf8_lossy(&self.body)
        );
        serde_json::from_slice(&self.body).unwrap()
    }
}

async fn post(app: &Router, uri: &str, token: Option<&str>, body: serde_json::Value) -> Reply {
    let mut b = Request::builder()
        .method(Method::POST)
        .uri(uri)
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
    let body = resp
        .into_body()
        .collect()
        .await
        .unwrap()
        .to_bytes()
        .to_vec();
    Reply { status, body }
}

async fn change(r: &Repo, text: &str) -> FileChange {
    let content = r.blobs().put(Bytes::from(text.to_string())).await.unwrap();
    FileChange::Modify {
        content,
        kind: FileKind::Regular,
        size: text.len() as u64,
    }
}

fn changeset(parents: &[ChangesetId], changes: BTreeMap<RepoPath, FileChange>) -> Changeset {
    Changeset {
        parents: parents.to_vec(),
        author: "t".into(),
        timestamp: 1,
        message: "m".into(),
        changes,
        extra: BTreeMap::new(),
    }
}

async fn commit(r: &Repo, parents: &[ChangesetId], path: &str, text: &str) -> ChangesetId {
    let changes = BTreeMap::from([(RepoPath::new(path).unwrap(), change(r, text).await)]);
    r.create_changeset(changeset(parents, changes))
        .await
        .unwrap()
}

/// `main` at `theirs`, which changed `b` after `base`; `mine` changes `a`
/// on `base`, and `clash` changes `b` on `base` too.
struct World {
    r: Repo,
    app: Router,
    base: ChangesetId,
    theirs: ChangesetId,
    mine: ChangesetId,
    clash: ChangesetId,
}

async fn world() -> World {
    let r = repo();
    let base = commit(&r, &[], "b", "1\n").await;
    r.land(base, "main").await.unwrap();
    let theirs = commit(&r, &[base], "b", "2\n").await;
    r.land(theirs, "main").await.unwrap();
    let mine = commit(&r, &[base], "src/a", "x\n").await;
    let clash = commit(&r, &[base], "b", "3\n").await;
    let app = leep_server::router_with_auth(r.clone(), 1 << 20, Some(auth()));
    World {
        r,
        app,
        base,
        theirs,
        mine,
        clash,
    }
}

fn land_body(cs: ChangesetId, target: &str) -> serde_json::Value {
    serde_json::json!({ "changeset": cs, "target_ref": target })
}

#[tokio::test]
async fn needs_a_write_token() {
    let w = world().await;
    let body = land_body(w.mine, "main");
    let check = |t| post(&w.app, "/v1/land/check", t, body.clone());
    assert_eq!(check(None).await.status, StatusCode::UNAUTHORIZED);
    assert_eq!(check(Some(READ)).await.status, StatusCode::FORBIDDEN);
    assert_eq!(check(Some(WRITE)).await.status, StatusCode::OK);
}

/// A check answers what the land then answers, names the copy the land
/// makes, and moves and stores nothing.
#[tokio::test]
async fn a_check_answers_as_the_land_and_moves_nothing() {
    let w = world().await;
    let checked = post(
        &w.app,
        "/v1/land/check",
        Some(WRITE),
        land_body(w.mine, "main"),
    )
    .await
    .answer();
    let LandResponse::Landed {
        landed,
        rebased: true,
        attempts: 0,
    } = checked.answer
    else {
        panic!("{:?}", checked.answer);
    };
    assert_eq!(checked.moved, Some(true));
    assert!(checked.notices.is_empty());
    assert_eq!(w.r.meta().get_ref("main").await.unwrap(), Some(w.theirs));
    assert!(w.r.meta().get_changeset(&landed).await.unwrap().is_none());
    assert!(w.r.meta().ref_log(None, None, 100).await.unwrap().len() == 2);

    let real = post(&w.app, "/v1/land", Some(WRITE), land_body(w.mine, "main"))
        .await
        .answer();
    assert!(matches!(real.answer, LandResponse::Landed { landed: l, .. } if l == landed));

    // Now in main's history: nothing to land, and the ref would stay.
    let again = post(
        &w.app,
        "/v1/land/check",
        Some(WRITE),
        land_body(w.mine, "main"),
    )
    .await
    .answer();
    assert_eq!(again.moved, Some(false));

    // A conflict is answered as the land would, with nothing stored.
    let clash = post(
        &w.app,
        "/v1/land/check",
        Some(WRITE),
        land_body(w.clash, "main"),
    )
    .await
    .answer();
    assert!(
        matches!(clash.answer, LandResponse::Conflicts { .. }),
        "{:?}",
        clash.answer
    );
    assert_eq!(clash.moved, None);
}

#[tokio::test]
async fn a_check_refuses_what_a_land_refuses() {
    let w = world().await;
    let missing = serde_json::json!({
        "changeset": w.mine, "target_ref": "nowhere", "create": false
    });
    // The same status as the land: a missing ref, `green/`, a tag, an
    // unknown changeset.
    for body in [
        missing,
        land_body(w.mine, "green/main"),
        land_body(w.mine, "tags/v1"),
        land_body(ChangesetId(leep_core::Hash::of_blob(b"none")), "main"),
    ] {
        let check = post(&w.app, "/v1/land/check", Some(WRITE), body.clone()).await;
        let land = post(&w.app, "/v1/land", Some(WRITE), body.clone()).await;
        assert_eq!(check.status, land.status, "{body}");
        assert!(check.status.is_client_error(), "{body}: {}", check.status);
    }
    // A scoped token's ref scope, as for a land.
    let r = post(
        &w.app,
        "/v1/land/check",
        Some(SCOPED),
        land_body(w.mine, "main"),
    )
    .await;
    assert_eq!(r.status, StatusCode::FORBIDDEN);
    assert_eq!(w.r.meta().get_ref("nowhere").await.unwrap(), None);
}

/// `leep land --squash --check` sends the squash it would make: checked
/// as stored, with the claim and the caller's path scope, and not stored.
#[tokio::test]
async fn a_squash_in_the_body_is_checked_unstored() {
    let w = world().await;
    let tip = commit(&w.r, &[w.mine], "src/c", "y\n").await;
    let mut changes =
        w.r.meta()
            .get_changeset(&w.mine)
            .await
            .unwrap()
            .unwrap()
            .changes;
    changes.extend(
        w.r.meta()
            .get_changeset(&tip)
            .await
            .unwrap()
            .unwrap()
            .changes,
    );
    let squash = changeset(&[w.base], changes);
    let id = squash.id();
    let body = |target: &str, cs: &Changeset, tip: ChangesetId| {
        serde_json::json!({
            "changeset": cs.id(), "target_ref": target,
            "squash": { "changeset": cs, "tip": tip },
        })
    };
    let checked = post(
        &w.app,
        "/v1/land/check",
        Some(WRITE),
        body("main", &squash, tip),
    )
    .await
    .answer();
    assert!(
        matches!(checked.answer, LandResponse::Landed { rebased: true, .. }),
        "{:?}",
        checked.answer
    );
    assert!(w.r.meta().get_changeset(&id).await.unwrap().is_none());

    // The scoped token may land `src` on its review refs, not `b`.
    w.r.meta()
        .cas_ref("review/lead-x", None, Some(w.theirs))
        .await
        .unwrap();
    let r = post(
        &w.app,
        "/v1/land/check",
        Some(SCOPED),
        body("review/lead-x", &squash, tip),
    )
    .await;
    r.answer();
    let mut outside = squash.clone();
    outside
        .changes
        .insert(RepoPath::new("b").unwrap(), change(&w.r, "4\n").await);
    let outside_tip =
        w.r.create_changeset(changeset(
            &[tip],
            BTreeMap::from([(RepoPath::new("b").unwrap(), change(&w.r, "4\n").await)]),
        ))
        .await
        .unwrap();
    let r = post(
        &w.app,
        "/v1/land/check",
        Some(SCOPED),
        body("review/lead-x", &outside, outside_tip),
    )
    .await;
    assert_eq!(
        r.status,
        StatusCode::FORBIDDEN,
        "{}",
        String::from_utf8_lossy(&r.body)
    );

    // A claim that does not hold, and a body that is not the changeset.
    let mut wrong = squash.clone();
    wrong.changes.clear();
    let r = post(
        &w.app,
        "/v1/land/check",
        Some(WRITE),
        body("main", &wrong, tip),
    )
    .await;
    assert_eq!(r.status, StatusCode::BAD_REQUEST);
    let mut other = body("main", &squash, tip);
    other["changeset"] = serde_json::json!(w.mine);
    let r = post(&w.app, "/v1/land/check", Some(WRITE), other).await;
    assert_eq!(r.status, StatusCode::BAD_REQUEST);

    // A token that may not land on the ref is refused before the body's
    // squash is read: 403 for a false claim and for a body that names
    // another changeset alike, as for a true one.
    let mut other = body("main", &wrong, tip);
    for b in [body("main", &wrong, tip), body("main", &squash, tip), {
        other["changeset"] = serde_json::json!(w.mine);
        other
    }] {
        let r = post(&w.app, "/v1/land/check", Some(SCOPED), b).await;
        assert_eq!(
            r.status,
            StatusCode::FORBIDDEN,
            "{}",
            String::from_utf8_lossy(&r.body)
        );
    }
}

#[tokio::test]
async fn ready_lists_the_feature() {
    let w = world().await;
    let mut b = Request::builder().uri("/v1/ready");
    b = b.header(header::AUTHORIZATION, format!("Bearer {READ}"));
    let resp = w
        .app
        .clone()
        .oneshot(b.body(Body::empty()).unwrap())
        .await
        .unwrap();
    let body = resp.into_body().collect().await.unwrap().to_bytes();
    let ready: ReadyResponse = serde_json::from_slice(&body).unwrap();
    assert!(ready.features.contains(&FEATURE_LAND_CHECK.to_string()));
}

/// Answers 409 for a changeset whose message asks for it: `Conflict` (a
/// race; sending again may work) or `Stale` (read the new state first).
struct Answers409;

#[async_trait::async_trait]
impl leep_derive::LandPolicy for Answers409 {
    fn applies_to(&self, target_ref: &str) -> bool {
        target_ref == "main"
    }

    async fn check_land(
        &self,
        repo: &Repo,
        _: &str,
        _: Option<ChangesetId>,
        new_history: &[ChangesetId],
    ) -> leep_core::Result<()> {
        for id in new_history {
            match repo.get_changeset(*id).await?.message.as_str() {
                "conflict" => return Err(leep_core::Error::Conflict("raced".into())),
                "stale" => return Err(leep_core::Error::Stale("moved".into())),
                _ => {}
            }
        }
        Ok(())
    }
}

/// A 409 from a check carries the `retry` the same 409 from the land
/// carries: true for a race, false for a state that changed.
#[tokio::test]
async fn a_409_carries_the_lands_retry() {
    let r = repo().with_land_policy(Arc::new(Answers409));
    let base = commit(&r, &[], "b", "1\n").await;
    r.land(base, "main").await.unwrap();
    let app = leep_server::router_with_auth(r.clone(), 1 << 20, Some(auth()));
    for (message, retry) in [("conflict", true), ("stale", false)] {
        let changes = BTreeMap::from([(RepoPath::new("a").unwrap(), change(&r, message).await)]);
        let mut cs = changeset(&[base], changes);
        cs.message = message.into();
        let id = r.create_changeset(cs).await.unwrap();
        let body = land_body(id, "main");
        let mut seen = Vec::new();
        for uri in ["/v1/land/check", "/v1/land"] {
            let reply = post(&app, uri, Some(WRITE), body.clone()).await;
            assert_eq!(reply.status, StatusCode::CONFLICT, "{uri} {message}");
            let e: leep_core::api::ErrorResponse = serde_json::from_slice(&reply.body).unwrap();
            seen.push((e.code, e.retry));
        }
        assert_eq!(seen[0], seen[1], "{message}");
        assert_eq!(seen[0].1, Some(retry), "{message}");
    }
    assert_eq!(r.meta().get_ref("main").await.unwrap(), Some(base));
}
