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

/// `main` requires review; `bob` may review. The world of [`world`], with
/// `main`'s policy from the config, on stores whose blob reads can be
/// made to fail.
struct Reviewed {
    r: Repo,
    app: Router,
    blobs: Arc<leep_testkit::FaultPlan>,
    theirs: ChangesetId,
    /// Changes `b` on the base, as `theirs` did: conflicts.
    clash: ChangesetId,
    /// Changes `src/a` on the base: replays cleanly.
    mine: ChangesetId,
}

const BOB: &str = "bob-token-for-tests";

async fn reviewed() -> Reviewed {
    use leep_server::reload::{ConfigHandle, ReloadSources};
    let blobs = leep_testkit::FaultPlan::new(7);
    let r = Repo::new(
        Arc::new(leep_testkit::FaultyBlobStore::new(
            Arc::new(MemoryBlobStore::new()),
            blobs.clone(),
        )),
        Arc::new(MemoryMetaStore::new()),
    );
    let base = commit(&r, &[], "b", "1\n").await;
    r.land(base, "main").await.unwrap();
    let theirs = commit(&r, &[base], "b", "2\n").await;
    r.land(theirs, "main").await.unwrap();
    r.meta().cas_ref("dev", None, Some(theirs)).await.unwrap();
    let clash = commit(&r, &[base], "b", "3\n").await;
    let mine = commit(&r, &[base], "src/a", "x\n").await;
    let dir = tempfile::tempdir().unwrap();
    let tokens = dir.path().join("tokens.json");
    std::fs::write(
        &tokens,
        serde_json::json!({ "tokens": [
            { "name": "agent", "role": "write", "hash": hash_token(WRITE) },
            { "name": "bob", "role": "write", "hash": hash_token(BOB) },
        ]})
        .to_string(),
    )
    .unwrap();
    let config = ConfigHandle::load(ReloadSources {
        tokens_file: Some(tokens),
        require_review: vec!["main".into()],
        ..Default::default()
    })
    .unwrap();
    let app = leep_server::router_with_config(
        r.clone(),
        1 << 20,
        std::time::Duration::from_secs(60),
        config,
    );
    Reviewed {
        r,
        app,
        blobs,
        theirs,
        clash,
        mine,
    }
}

fn first_body(cs: ChangesetId, target: &str) -> serde_json::Value {
    serde_json::json!({ "changeset": cs, "target_ref": target, "conflicts_first": true })
}

/// `body` without its `request_id`, which each answer has its own of; the
/// rest byte for byte.
fn no_id(body: &[u8]) -> String {
    let s = String::from_utf8(body.to_vec()).unwrap();
    match s.find(",\"request_id\":\"") {
        Some(at) => {
            let end = at + s[at..].find("\"}").unwrap() + 1;
            format!("{}{}", &s[..at], &s[end..])
        }
        None => s,
    }
}

/// The JSON object's keys, sorted.
fn keys(body: &[u8]) -> Vec<String> {
    let v: serde_json::Value = serde_json::from_slice(body).unwrap();
    let mut k: Vec<String> = v.as_object().unwrap().keys().cloned().collect();
    k.sort();
    k
}

/// Without `conflicts_first`, a check answers as before: a refusal for
/// review is the land's 422 with its code and words and nothing else, a
/// conflict the land's answer and nothing else. With it, an answer that
/// involves no refusal is the same, byte for byte.
#[tokio::test]
async fn an_old_check_is_answered_as_before() {
    let w = reviewed().await;
    let old = post(
        &w.app,
        "/v1/land/check",
        Some(WRITE),
        land_body(w.clash, "main"),
    )
    .await;
    let land = post(&w.app, "/v1/land", Some(WRITE), land_body(w.clash, "main")).await;
    assert_eq!(old.status, StatusCode::UNPROCESSABLE_ENTITY);
    assert_eq!(land.status, StatusCode::UNPROCESSABLE_ENTITY);
    assert_eq!(keys(&old.body), keys(&land.body));
    assert_eq!(keys(&old.body), ["code", "error", "request_id"]);
    let (o, l): (leep_core::api::ErrorResponse, leep_core::api::ErrorResponse) = (
        serde_json::from_slice(&old.body).unwrap(),
        serde_json::from_slice(&land.body).unwrap(),
    );
    assert_eq!(
        (o.code.as_deref(), &o.error),
        (Some("needs_review"), &l.error)
    );

    let old = post(
        &w.app,
        "/v1/land/check",
        Some(WRITE),
        land_body(w.clash, "dev"),
    )
    .await;
    assert!(matches!(
        old.answer().answer,
        LandResponse::Conflicts { .. }
    ));
    assert_eq!(keys(&old.body), ["clean", "conflicts", "onto", "status"]);
    let asked = post(
        &w.app,
        "/v1/land/check",
        Some(WRITE),
        first_body(w.clash, "dev"),
    )
    .await;
    assert_eq!((asked.status, &asked.body), (old.status, &old.body));
    assert_eq!(w.r.meta().get_ref("main").await.unwrap(), Some(w.theirs));
}

/// Asked for, a land refused for want of review that would also conflict
/// is answered with the conflicts, the refusal beside them with the code
/// and words of the plain check's; nothing moves or is stored.
#[tokio::test]
async fn a_refused_land_that_conflicts_answers_the_conflicts_first() {
    let w = reviewed().await;
    let plain = post(
        &w.app,
        "/v1/land/check",
        Some(WRITE),
        land_body(w.clash, "main"),
    )
    .await;
    let plain: leep_core::api::ErrorResponse = serde_json::from_slice(&plain.body).unwrap();
    let asked = post(
        &w.app,
        "/v1/land/check",
        Some(WRITE),
        first_body(w.clash, "main"),
    )
    .await;
    let a = asked.answer();
    let LandResponse::Conflicts {
        onto, conflicts, ..
    } = &a.answer
    else {
        panic!("{:?}", a.answer);
    };
    assert_eq!(*onto, w.theirs);
    assert_eq!(conflicts.len(), 1);
    let refused = a.refused.expect("the refusal beside the conflicts");
    assert_eq!(refused.code, "needs_review");
    assert_eq!(refused.error, plain.error);
    assert_eq!(a.moved, None);
    assert_eq!(w.r.meta().get_ref("main").await.unwrap(), Some(w.theirs));
    // The land itself still refuses.
    let land = post(&w.app, "/v1/land", Some(WRITE), land_body(w.clash, "main")).await;
    assert_eq!(land.status, StatusCode::UNPROCESSABLE_ENTITY);
}

/// Only a path waiting for an approval waits behind the conflicts: a
/// clean replay, a fast-forward, a rejection, a bad `OWNERS` line and a
/// replay that fails are each answered as the plain check answers them.
#[tokio::test]
async fn anything_else_is_answered_as_without_the_ask() {
    let w = reviewed().await;
    let same = |cs: ChangesetId| {
        let app = w.app.clone();
        async move {
            let old = post(&app, "/v1/land/check", Some(WRITE), land_body(cs, "main")).await;
            let asked = post(&app, "/v1/land/check", Some(WRITE), first_body(cs, "main")).await;
            assert!(old.status.is_client_error(), "{}", old.status);
            assert_eq!(
                (asked.status, no_id(&asked.body)),
                (old.status, no_id(&old.body))
            );
            old
        }
    };
    // Clean, and a fast-forward: no conflicts to answer.
    same(w.mine).await;
    let ahead = commit(&w.r, &[w.theirs], "c", "c\n").await;
    same(ahead).await;

    // A bad OWNERS line, beside a conflicting change.
    let changes = BTreeMap::from([
        (RepoPath::new("b").unwrap(), change(&w.r, "4\n").await),
        (
            RepoPath::new("OWNERS").unwrap(),
            change(&w.r, "carry sometimes\n").await,
        ),
    ]);
    let base = w.r.get_changeset(w.clash).await.unwrap().parents[0];
    let owners =
        w.r.create_changeset(changeset(&[base], changes))
            .await
            .unwrap();
    let r = same(owners).await;
    let e: leep_core::api::ErrorResponse = serde_json::from_slice(&r.body).unwrap();
    assert_eq!(e.code.as_deref(), Some("invalid"), "{}", e.error);

    // A failed replay: blob reads fail once the policy has answered.
    let old = post(
        &w.app,
        "/v1/land/check",
        Some(WRITE),
        land_body(w.clash, "main"),
    )
    .await;
    w.blobs
        .rate(&[leep_testkit::Op::Get], 1000, leep_testkit::Fault::Fail);
    let asked = post(
        &w.app,
        "/v1/land/check",
        Some(WRITE),
        first_body(w.clash, "main"),
    )
    .await;
    w.blobs.clear();
    assert_eq!(
        (asked.status, no_id(&asked.body)),
        (old.status, no_id(&old.body))
    );

    // A bad `carry` line whose words are those of a waiting path.
    let changes = BTreeMap::from([
        (RepoPath::new("b").unwrap(), change(&w.r, "6\n").await),
        (
            RepoPath::new("OWNERS").unwrap(),
            change(
                &w.r,
                "carry needs review: path b needs approval from any reviewer\n",
            )
            .await,
        ),
    ]);
    let worded =
        w.r.create_changeset(changeset(&[base], changes))
            .await
            .unwrap();
    let r = same(worded).await;
    let e: leep_core::api::ErrorResponse = serde_json::from_slice(&r.body).unwrap();
    assert!(e.error.contains("needs approval from"), "{}", e.error);

    // A rejected path whose name has those words: still a rejection.
    let changes = BTreeMap::from([
        (RepoPath::new("b").unwrap(), change(&w.r, "7\n").await),
        (
            RepoPath::new("a needs approval from any reviewer").unwrap(),
            change(&w.r, "x\n").await,
        ),
    ]);
    let named =
        w.r.create_changeset(changeset(&[base], changes))
            .await
            .unwrap();
    let reject = post(
        &w.app,
        &format!("/v1/changesets/{named}/reviews"),
        Some(BOB),
        serde_json::json!({ "verdict": "reject", "comment": "" }),
    )
    .await;
    assert_eq!(reject.status, StatusCode::OK);
    let r = same(named).await;
    let e: leep_core::api::ErrorResponse = serde_json::from_slice(&r.body).unwrap();
    assert!(
        e.error
            .contains("needs approval from any reviewer rejected by bob"),
        "{}",
        e.error
    );

    // Rejected by bob: a rejection is not answered behind conflicts.
    let reject = post(
        &w.app,
        &format!("/v1/changesets/{}/reviews", w.clash),
        Some(BOB),
        serde_json::json!({ "verdict": "reject", "comment": "" }),
    )
    .await;
    assert_eq!(
        reject.status,
        StatusCode::OK,
        "{}",
        String::from_utf8_lossy(&reject.body)
    );
    let r = same(w.clash).await;
    let e: leep_core::api::ErrorResponse = serde_json::from_slice(&r.body).unwrap();
    assert!(e.error.contains("rejected by bob"), "{}", e.error);
}

/// The refusal names its first blocker only (ADR 0060, amendment of
/// 2026-12-27). A stack is judged newest first: one whose newer changeset
/// waits for an approval and whose older one is rejected is answered with
/// the conflicts first, and the rejection stays unseen until the newer one
/// is approved. Accepted, and fixed here on purpose.
#[tokio::test]
async fn a_waiting_blocker_before_a_rejected_one_answers_the_conflicts_first() {
    let w = reviewed().await;
    let waiting = commit(&w.r, &[w.clash], "c", "c\n").await;
    let review = |id: ChangesetId, verdict: &'static str| {
        let app = w.app.clone();
        async move {
            let r = post(
                &app,
                &format!("/v1/changesets/{id}/reviews"),
                Some(BOB),
                serde_json::json!({ "verdict": verdict, "comment": "" }),
            )
            .await;
            assert_eq!(
                r.status,
                StatusCode::OK,
                "{}",
                String::from_utf8_lossy(&r.body)
            );
        }
    };
    review(w.clash, "reject").await;
    let asked = post(
        &w.app,
        "/v1/land/check",
        Some(WRITE),
        first_body(waiting, "main"),
    )
    .await;
    let a = asked.answer();
    assert!(
        matches!(a.answer, LandResponse::Conflicts { .. }),
        "{:?}",
        a.answer
    );
    let refused = a.refused.expect("the first blocker's refusal");
    assert_eq!(refused.code, "needs_review");
    assert!(
        refused.error.contains(&waiting.to_string()) && !refused.error.contains("rejected by"),
        "{}",
        refused.error
    );
    // Approved, the rejection below is what holds it back.
    review(waiting, "approve").await;
    let plain = post(
        &w.app,
        "/v1/land/check",
        Some(WRITE),
        first_body(waiting, "main"),
    )
    .await;
    let e: leep_core::api::ErrorResponse = serde_json::from_slice(&plain.body).unwrap();
    assert!(e.error.contains("rejected by bob"), "{}", e.error);
}
