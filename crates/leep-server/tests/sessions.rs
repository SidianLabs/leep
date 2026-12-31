//! Sessions over HTTP (ADR 0095): declare, list who works on or near a
//! path, end, heartbeats, and sessions inferred from changesets and ended
//! by lands.

use std::collections::BTreeMap;
use std::sync::Arc;
use std::time::Duration;

use axum::body::Body;
use axum::http::{header, Method, Request, StatusCode};
use axum::Router;
use bytes::Bytes;
use http_body_util::BodyExt;
use leep_core::api::*;
use leep_core::changeset::{EXTRA_AGENT_MODEL, EXTRA_AGENT_SESSION};
use leep_core::memory::{MemoryBlobStore, MemoryMetaStore};
use leep_core::{Changeset, ChangesetId, FileChange, FileKind, RepoPath};
use leep_derive::Repo;
use leep_server::auth::{hash_token, Auth};
use tower::ServiceExt;

const VIEWER: &str = "tok-viewer";

fn token(name: &str) -> String {
    format!("tok-{name}")
}

fn auth() -> Auth {
    let mut tokens: Vec<_> = ["alice", "bob"]
        .iter()
        .map(|n| serde_json::json!({ "name": n, "role": "write", "hash": hash_token(&token(n)) }))
        .collect();
    tokens
        .push(serde_json::json!({ "name": "viewer", "role": "read", "hash": hash_token(VIEWER) }));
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

    fn code(&self) -> Option<String> {
        self.json::<ErrorResponse>().code
    }
}

impl Api {
    fn new(with_auth: bool) -> Api {
        Self::over(
            Repo::new(
                Arc::new(MemoryBlobStore::new()),
                Arc::new(MemoryMetaStore::new()),
            ),
            with_auth,
        )
    }

    fn over(repo: Repo, with_auth: bool) -> Api {
        Api {
            app: leep_server::router_with_auth(repo.clone(), 1 << 20, with_auth.then(auth)),
            repo,
        }
    }

    async fn call(
        &self,
        method: Method,
        uri: &str,
        tok: Option<&str>,
        session: Option<&str>,
        body: Vec<u8>,
    ) -> Reply {
        let mut b = Request::builder()
            .method(method)
            .uri(uri)
            .header(header::HOST, "localhost")
            .header("content-type", "application/json");
        if let Some(t) = tok {
            b = b.header(header::AUTHORIZATION, format!("Bearer {t}"));
        }
        if let Some(s) = session {
            b = b.header(SESSION_HEADER, s);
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

    async fn declare(&self, who: &str, req: serde_json::Value) -> Reply {
        let t = token(who);
        self.call(
            Method::POST,
            "/v1/sessions",
            Some(&t),
            None,
            req.to_string().into(),
        )
        .await
    }

    async fn who(&self, query: &str) -> SessionsResponse {
        self.call(
            Method::GET,
            &format!("/v1/sessions{query}"),
            Some(VIEWER),
            None,
            vec![],
        )
        .await
        .ok()
    }

    /// Store a changeset changing `paths` as `who`, carrying `session`.
    async fn commit(
        &self,
        who: &str,
        session: &str,
        parents: &[ChangesetId],
        paths: &[&str],
    ) -> ChangesetId {
        let content = self
            .repo
            .put_blob(Bytes::from_static(b"x\n"))
            .await
            .unwrap();
        let changes: BTreeMap<RepoPath, FileChange> = paths
            .iter()
            .map(|p| {
                (
                    RepoPath::new(*p).unwrap(),
                    FileChange::Modify {
                        content,
                        kind: FileKind::Regular,
                        size: 2,
                    },
                )
            })
            .collect();
        let cs = Changeset {
            parents: parents.to_vec(),
            author: who.into(),
            timestamp: 1_700_000_000,
            message: format!("{who} changes {}\n\nmore", paths.join(", ")),
            changes,
            extra: [
                (EXTRA_AGENT_SESSION.to_string(), session.to_string()),
                (EXTRA_AGENT_MODEL.to_string(), "model-x".to_string()),
            ]
            .into(),
        };
        self.create(who, &cs).await.id
    }

    /// Create `cs` as `who`, with the whole answer.
    async fn create(&self, who: &str, cs: &Changeset) -> CreateChangesetResponse {
        let t = token(who);
        self.call(
            Method::POST,
            "/v1/changesets",
            Some(&t),
            None,
            serde_json::to_vec(cs).unwrap(),
        )
        .await
        .ok()
    }

    /// Wait for the hooks the server runs after an answer.
    async fn settle(&self, cond: impl AsyncFn() -> bool) {
        for _ in 0..200 {
            if cond().await {
                return;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        panic!("condition never held");
    }
}

#[tokio::test]
async fn declare_list_and_end_sessions() {
    let api = Api::new(true);
    let r = api
        .declare(
            "alice",
            serde_json::json!({
                "session": "a-1",
                "title": "Refactor auth",
                "approach": "split the module",
                "task_key": "L-12",
                "scope": ["src/auth/", "./docs"],
                "claims": ["src/auth/token.rs"],
            }),
        )
        .await;
    let made: DeclareSessionResponse = r.ok();
    assert!(made.created);
    let a = made.session;
    assert_eq!((a.principal.as_str(), a.session.as_str()), ("alice", "a-1"));
    assert_eq!(a.untrusted.title, "Refactor auth");
    assert_eq!(a.scope, ["docs", "src/auth"]);
    assert_eq!(
        (a.origin.as_str(), a.state.as_str()),
        ("declared", "active")
    );
    assert!(a.expires.is_some());
    // Declaring again updates the same session.
    let again: DeclareSessionResponse = api
        .declare(
            "alice",
            serde_json::json!({ "session": "a-1", "approach": "rewrite it" }),
        )
        .await
        .ok();
    assert!(!again.created);
    assert_eq!(again.session.id, a.id);
    assert_eq!(again.session.untrusted.title, "Refactor auth");
    assert_eq!(again.session.untrusted.approach, "rewrite it");
    let b: DeclareSessionResponse = api
        .declare(
            "bob",
            serde_json::json!({ "session": "b-1", "task_key": "L-12", "scope": ["src/auth/token.rs"] }),
        )
        .await
        .ok();

    // Who works on or near a path: the path, a directory above, or below.
    let ids = |r: SessionsResponse| r.sessions.iter().map(|s| s.id).collect::<Vec<_>>();
    let both = vec![b.session.id, a.id];
    assert_eq!(ids(api.who("?path=src/auth/token.rs").await), both);
    assert_eq!(ids(api.who("?path=src").await), both);
    assert_eq!(ids(api.who("?path=docs/x.md").await), [a.id]);
    assert!(ids(api.who("?path=web").await).is_empty());
    assert_eq!(ids(api.who("?task=L-12").await), both);
    assert_eq!(ids(api.who("?principal=bob").await), [b.session.id]);
    assert_eq!(ids(api.who("?session=a-1").await), [a.id]);
    let page = api.who("?limit=1").await;
    assert_eq!(
        (ids(page.clone()), page.next),
        (vec![b.session.id], Some(b.session.id))
    );
    assert_eq!(
        ids(api.who(&format!("?limit=1&before={}", b.session.id)).await),
        [a.id]
    );
    let t = token("bob");
    let mine: SessionsResponse = api
        .call(
            Method::GET,
            "/v1/sessions?mine=true",
            Some(&t),
            None,
            vec![],
        )
        .await
        .ok();
    assert_eq!(ids(mine), [b.session.id]);
    let one: SessionEntry = api
        .call(
            Method::GET,
            &format!("/v1/sessions/{}", a.id),
            Some(VIEWER),
            None,
            vec![],
        )
        .await
        .ok();
    assert_eq!(one.claims, ["src/auth/token.rs"]);

    // Bad input is 400; an unknown session 404.
    for (q, what) in [
        ("?state=open", "state"),
        ("?limit=0", "limit"),
        ("?all=yes", "all"),
        ("?path=a/../b", "path"),
    ] {
        let r = api
            .call(
                Method::GET,
                &format!("/v1/sessions{q}"),
                Some(VIEWER),
                None,
                vec![],
            )
            .await;
        assert_eq!(r.status, StatusCode::BAD_REQUEST, "{what}");
    }
    let r = api
        .call(Method::GET, "/v1/sessions/999", Some(VIEWER), None, vec![])
        .await;
    assert_eq!(r.status, StatusCode::NOT_FOUND);
    let r = api
        .declare("alice", serde_json::json!({ "session": "has space" }))
        .await;
    assert_eq!(r.status, StatusCode::BAD_REQUEST);
    let r = api
        .declare(
            "alice",
            serde_json::json!({ "session": "a-2", "title": "two\nlines" }),
        )
        .await;
    assert_eq!(r.status, StatusCode::BAD_REQUEST);
    let r = api
        .declare(
            "alice",
            serde_json::json!({ "session": "a-2", "base": ChangesetId(leep_core::Hash::of_blob(b"nope")) }),
        )
        .await;
    assert_eq!(r.status, StatusCode::NOT_FOUND);

    // A read token lists but cannot declare or end.
    let r = api
        .call(
            Method::POST,
            "/v1/sessions",
            Some(VIEWER),
            None,
            br#"{"session":"v"}"#.to_vec(),
        )
        .await;
    assert_eq!(r.status, StatusCode::FORBIDDEN);
    let r = api
        .call(
            Method::DELETE,
            &format!("/v1/sessions/{}", a.id),
            Some(VIEWER),
            None,
            vec![],
        )
        .await;
    assert_eq!(r.status, StatusCode::FORBIDDEN);

    // Only its principal ends a session; ending is answered as it is after.
    let t = token("bob");
    let r = api
        .call(
            Method::DELETE,
            &format!("/v1/sessions/{}", a.id),
            Some(&t),
            None,
            vec![],
        )
        .await;
    assert_eq!(r.status, StatusCode::FORBIDDEN);
    assert_eq!(r.code().as_deref(), Some(error_code::FORBIDDEN));
    let t = token("alice");
    for _ in 0..2 {
        let ended: SessionEntry = api
            .call(
                Method::DELETE,
                &format!("/v1/sessions/{}", a.id),
                Some(&t),
                None,
                vec![],
            )
            .await
            .ok();
        assert_eq!(ended.state, "abandoned");
        assert!(ended.ended.is_some() && ended.expires.is_none());
    }
    assert_eq!(ids(api.who("?path=src").await), [b.session.id]);
    assert_eq!(ids(api.who("?path=src&all=true").await), both);
    assert_eq!(ids(api.who("?state=abandoned").await), [a.id]);
}

/// Scope, claims and `?path=` read empty and `.` components as the other
/// path reads do. The forms that name the root keep their answer: `./` is
/// no path filter, as an empty one is, and `.` is refused.
#[tokio::test]
async fn session_paths_take_the_path_forms() {
    let api = Api::new(true);
    let a: DeclareSessionResponse = api
        .declare(
            "alice",
            serde_json::json!({
                "session": "a-1",
                "scope": ["src//auth", "/docs/./"],
                "claims": ["./src/auth//token.rs"],
            }),
        )
        .await
        .ok();
    let a = a.session;
    assert_eq!(a.scope, ["docs", "src/auth"]);
    assert_eq!(a.claims, ["src/auth/token.rs"]);
    let b: DeclareSessionResponse = api
        .declare(
            "bob",
            serde_json::json!({ "session": "b-1", "scope": ["web"] }),
        )
        .await
        .ok();
    let ids = |r: SessionsResponse| r.sessions.iter().map(|s| s.id).collect::<Vec<_>>();
    for q in ["src//auth/token.rs", "/src/./auth", "./docs/x.md"] {
        assert_eq!(ids(api.who(&format!("?path={q}")).await), [a.id], "{q}");
    }
    for unfiltered in ["", "./", "/"] {
        assert_eq!(
            ids(api.who(&format!("?path={unfiltered}")).await),
            [b.session.id, a.id],
            "{unfiltered:?}"
        );
    }
    for refused in [".", "/./"] {
        let r = api
            .call(
                Method::GET,
                &format!("/v1/sessions?path={refused}"),
                Some(VIEWER),
                None,
                vec![],
            )
            .await;
        assert_eq!(r.status, StatusCode::BAD_REQUEST, "{refused:?}");
    }
    let bad = api
        .declare(
            "alice",
            serde_json::json!({ "session": "a-2", "scope": ["."] }),
        )
        .await;
    assert_eq!(bad.status, StatusCode::BAD_REQUEST);
}

#[tokio::test]
async fn changesets_and_lands_drive_inferred_sessions() {
    let api = Api::new(true);
    let first = api.commit("alice", "a-1", &[], &["src/a.rs"]).await;
    api.settle(async || !api.who("?path=src").await.sessions.is_empty())
        .await;
    let s = api.who("?path=src/a.rs").await.sessions.remove(0);
    assert_eq!((s.principal.as_str(), s.session.as_str()), ("alice", "a-1"));
    assert_eq!(s.origin, "inferred");
    assert_eq!(s.untrusted.title, "alice changes src/a.rs");
    assert_eq!(s.head, Some(first));
    assert_eq!(s.agent_model.as_deref(), Some("model-x"));
    // Bob's work elsewhere is his own session.
    let bobs = api.commit("bob", "b-1", &[], &["web/b.ts"]).await;
    api.settle(async || api.who("?principal=bob").await.sessions.len() == 1)
        .await;
    // A second commit of alice adds paths and moves the head.
    let second = api.commit("alice", "a-1", &[first], &["src/c.rs"]).await;
    api.settle(async || api.who("?path=src/c.rs").await.sessions.len() == 1)
        .await;
    let s = api.who("?session=a-1").await.sessions.remove(0);
    assert_eq!(s.touched, ["src/a.rs", "src/c.rs"]);
    assert_eq!(s.head, Some(second));

    // Landing the first commit does not end the session: its head moved on.
    let t = token("alice");
    let land = |cs: ChangesetId| {
        serde_json::to_vec(&LandRequest {
            changeset: cs,
            target_ref: "main".into(),
            create: Some(true),
            land_id: None,
        })
        .unwrap()
    };
    let r: LandResponse = api
        .call(Method::POST, "/v1/land", Some(&t), None, land(first))
        .await
        .ok();
    assert!(matches!(r, LandResponse::Landed { .. }));
    tokio::time::sleep(Duration::from_millis(50)).await;
    assert_eq!(api.who("?session=a-1").await.sessions.len(), 1);
    // Landing its head ends it as landed.
    let r: LandResponse = api
        .call(Method::POST, "/v1/land", Some(&t), None, land(second))
        .await
        .ok();
    let LandResponse::Landed { landed, .. } = r else {
        panic!("{r:?}")
    };
    api.settle(async || api.who("?session=a-1").await.sessions.is_empty())
        .await;
    let done = api
        .who("?session=a-1&state=landed")
        .await
        .sessions
        .remove(0);
    assert_eq!(done.landed_as, Some(landed));
    // Bob's land of his own work ends only his.
    let t = token("bob");
    let r: LandResponse = api
        .call(Method::POST, "/v1/land", Some(&t), None, land(bobs))
        .await
        .ok();
    assert!(matches!(r, LandResponse::Landed { .. }), "{r:?}");
    api.settle(async || api.who("").await.sessions.is_empty())
        .await;
}

#[tokio::test]
async fn a_session_header_is_a_heartbeat() {
    let api = Api::new(true);
    let made: DeclareSessionResponse = api
        .declare("alice", serde_json::json!({ "session": "a-1" }))
        .await
        .ok();
    let t = token("alice");
    // Any request with the header, a read included, and a bad value is
    // ignored rather than refused.
    let r = api
        .call(Method::GET, "/v1/refs", Some(&t), Some("a-1"), vec![])
        .await;
    assert_eq!(r.status, StatusCode::OK);
    let r = api
        .call(Method::GET, "/v1/refs", Some(&t), Some("not ok"), vec![])
        .await;
    assert_eq!(r.status, StatusCode::OK);
    // A beat of someone else's key changes nothing.
    let r = api
        .call(Method::GET, "/v1/refs", Some(VIEWER), Some("a-1"), vec![])
        .await;
    assert_eq!(r.status, StatusCode::OK);
    assert_eq!(api.repo.flush_beats().await.unwrap(), 1);
    let s: SessionEntry = api
        .call(
            Method::GET,
            &format!("/v1/sessions/{}", made.session.id),
            Some(VIEWER),
            None,
            vec![],
        )
        .await
        .ok();
    assert!(s.last_seen >= made.session.last_seen);
}

#[tokio::test]
async fn without_authentication_sessions_are_anonymous() {
    let api = Api::new(false);
    let r: DeclareSessionResponse = api
        .call(
            Method::POST,
            "/v1/sessions",
            None,
            None,
            br#"{"session":"k","scope":["src"]}"#.to_vec(),
        )
        .await
        .ok();
    assert_eq!(r.session.principal, "anonymous");
    let mine: SessionsResponse = api
        .call(Method::GET, "/v1/sessions?mine=true", None, None, vec![])
        .await
        .ok();
    assert_eq!(mine.sessions.len(), 1);
}

#[tokio::test]
async fn a_server_without_sessions_answers_404_and_lands_as_ever() {
    let repo = Repo::new(
        Arc::new(MemoryBlobStore::new()),
        Arc::new(MemoryMetaStore::new()),
    )
    .with_coord(None);
    let api = Api::over(repo, true);
    let r = api
        .declare("alice", serde_json::json!({ "session": "k" }))
        .await;
    assert_eq!(r.status, StatusCode::NOT_FOUND);
    let r = api
        .call(Method::GET, "/v1/sessions", Some(VIEWER), None, vec![])
        .await;
    assert_eq!(r.status, StatusCode::NOT_FOUND);
    let cs = api.commit("alice", "a-1", &[], &["src/a.rs"]).await;
    let t = token("alice");
    let body = serde_json::to_vec(&LandRequest {
        changeset: cs,
        target_ref: "main".into(),
        create: Some(true),
        land_id: None,
    })
    .unwrap();
    let r: LandResponse = api
        .call(Method::POST, "/v1/land", Some(&t), Some("a-1"), body)
        .await
        .ok();
    assert!(matches!(r, LandResponse::Landed { .. }));
}

#[tokio::test]
async fn too_many_sessions_has_its_own_code() {
    use leep_core::coord::{SessionOrigin, SessionUpdate, MAX_ACTIVE_PER_PRINCIPAL};
    let api = Api::new(true);
    let coord = api.repo.coord().unwrap().clone();
    for n in 0..MAX_ACTIVE_PER_PRINCIPAL {
        let u = SessionUpdate::new("alice", &format!("k{n}"), SessionOrigin::Declared, 1);
        coord.upsert_session(&u).await.unwrap();
    }
    let r = api
        .declare("alice", serde_json::json!({ "session": "one-more" }))
        .await;
    assert_eq!(r.status, StatusCode::BAD_REQUEST);
    assert_eq!(r.code().as_deref(), Some(error_code::TOO_MANY_SESSIONS));
    // Updating one that exists is fine, and so is another principal.
    let r = api
        .declare("alice", serde_json::json!({ "session": "k1" }))
        .await;
    assert_eq!(r.status, StatusCode::OK);
    let r = api
        .declare("bob", serde_json::json!({ "session": "k1" }))
        .await;
    assert_eq!(r.status, StatusCode::OK);
}

/// A coordination store that never answers.
struct Hanging;

#[async_trait::async_trait]
impl leep_core::coord::CoordStore for Hanging {
    async fn upsert_session(
        &self,
        _: &leep_core::coord::SessionUpdate,
    ) -> leep_core::Result<(leep_core::coord::Session, bool)> {
        std::future::pending().await
    }
    async fn get_session(&self, _: u64) -> leep_core::Result<Option<leep_core::coord::Session>> {
        std::future::pending().await
    }
    async fn list_sessions(
        &self,
        _: &leep_core::coord::SessionFilter,
    ) -> leep_core::Result<Vec<leep_core::coord::Session>> {
        std::future::pending().await
    }
    async fn end_session(
        &self,
        _: u64,
        _: &leep_core::coord::SessionEnd,
    ) -> leep_core::Result<bool> {
        std::future::pending().await
    }
    async fn move_session_head(
        &self,
        _: u64,
        _: leep_core::ChangesetId,
        _: leep_core::ChangesetId,
    ) -> leep_core::Result<bool> {
        std::future::pending().await
    }
    async fn beat_sessions(&self, _: &[leep_core::coord::Beat]) -> leep_core::Result<u64> {
        std::future::pending().await
    }
    async fn sweep_sessions(
        &self,
        _: i64,
        _: usize,
    ) -> leep_core::Result<leep_core::coord::SweepReport> {
        std::future::pending().await
    }
    async fn count_sessions(
        &self,
        _: leep_core::coord::SessionState,
        _: usize,
    ) -> leep_core::Result<u64> {
        std::future::pending().await
    }
    async fn near_paths(
        &self,
        _: &leep_core::coord::NearQuery,
    ) -> leep_core::Result<Vec<leep_core::coord::NearRow>> {
        std::future::pending().await
    }
    async fn add_note(
        &self,
        _: &leep_core::coord::NewNote,
    ) -> leep_core::Result<leep_core::coord::Note> {
        std::future::pending().await
    }
    async fn get_note(&self, _: u64) -> leep_core::Result<Option<leep_core::coord::Note>> {
        std::future::pending().await
    }
    async fn list_notes(
        &self,
        _: &leep_core::coord::NoteFilter,
    ) -> leep_core::Result<Vec<leep_core::coord::Note>> {
        std::future::pending().await
    }
    async fn notes_at(
        &self,
        _: &[String],
        _: usize,
    ) -> leep_core::Result<Vec<leep_core::coord::Note>> {
        std::future::pending().await
    }
    async fn change_note(
        &self,
        _: u64,
        _: &leep_core::coord::NoteChange,
        _: i64,
    ) -> leep_core::Result<bool> {
        std::future::pending().await
    }
    async fn revoke_notes(&self, _: &str, _: i64) -> leep_core::Result<u64> {
        std::future::pending().await
    }
    async fn sweep_notes(
        &self,
        _: i64,
        _: usize,
    ) -> leep_core::Result<leep_core::coord::NoteSweep> {
        std::future::pending().await
    }
    async fn unreport_notes(&self, _: Option<u64>, _: Option<&str>) -> leep_core::Result<u64> {
        std::future::pending().await
    }
}

/// A coordination store that hangs changes neither the land's answer nor
/// the ref log (ADR 0095): the same commits and lands on a server without
/// sessions answer the same. Only liveness is timed here, generously; the
/// 250 ms bound on a create is tested on a paused clock beside the hook
/// (`leep-server`'s `sessions::tests`).
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_hanging_coordination_store_changes_no_answer() {
    tokio::time::timeout(Duration::from_secs(10), hanging_store_answers_the_same())
        .await
        .expect("a hanging store never holds a request for long");
}

async fn hanging_store_answers_the_same() {
    let fresh = || {
        Repo::new(
            Arc::new(MemoryBlobStore::new()),
            Arc::new(MemoryMetaStore::new()),
        )
    };
    let hung = Api::over(fresh().with_coord(Some(Arc::new(Hanging))), true);
    let none = Api::over(fresh().with_coord(None), true);
    let mut answers = Vec::new();
    let mut logs = Vec::new();
    for api in [&hung, &none] {
        let first = api.commit("alice", "a-1", &[], &["src/a.rs"]).await;
        let second = api.commit("bob", "b-1", &[], &["web/b.ts"]).await;
        let t = token("alice");
        let mut got = Vec::new();
        for cs in [first, second] {
            let body = serde_json::to_vec(&LandRequest {
                changeset: cs,
                target_ref: "main".into(),
                create: Some(true),
                land_id: None,
            })
            .unwrap();
            let r = api
                .call(Method::POST, "/v1/land", Some(&t), Some("a-1"), body)
                .await;
            got.push((r.status, String::from_utf8(r.body).unwrap()));
        }
        answers.push(got);
        let log: RefLogResponse = api
            .call(Method::GET, "/v1/reflog", Some(VIEWER), None, vec![])
            .await
            .ok();
        logs.push(
            log.entries
                .into_iter()
                .map(|e| (e.name, e.old, e.new, e.actor, e.operation))
                .collect::<Vec<_>>(),
        );
    }
    assert_eq!(answers[0], answers[1]);
    assert_eq!(logs[0], logs[1]);
    assert_eq!(logs[0].len(), 2);
}

/// A land onto a review ref is a round of work: the session stays active
/// with its task key and paths, and its head follows a rebased copy. The
/// squash onto `main` ends it (ADR 0095, amendment of 2026-12-28).
#[tokio::test]
async fn review_rounds_keep_the_session_and_the_squash_onto_main_ends_it() {
    let api = Api::new(true);
    let made: DeclareSessionResponse = api
        .declare(
            "alice",
            serde_json::json!({ "session": "a-2", "title": "Rounds", "task_key": "L-7" }),
        )
        .await
        .ok();
    assert!(made.created);
    let land = async |who: &str, cs: ChangesetId, target: &str| -> LandAnswer {
        let body = serde_json::to_vec(&LandRequest {
            changeset: cs,
            target_ref: target.into(),
            create: Some(true),
            land_id: None,
        })
        .unwrap();
        api.call(Method::POST, "/v1/land", Some(&token(who)), None, body)
            .await
            .ok()
    };
    let review = "review/alice-rounds";
    let mine = async || api.who("?session=a-2").await.sessions;

    // Round one.
    let c1 = api.commit("alice", "a-2", &[], &["src/a.rs"]).await;
    let a = land("alice", c1, review).await;
    assert!(matches!(a.answer, LandResponse::Landed { .. }), "{a:?}");
    assert_eq!(a.session_ended, Some(false));
    // Round two, on top.
    let c2 = api.commit("alice", "a-2", &[c1], &["src/c.rs"]).await;
    let a = land("alice", c2, review).await;
    assert_eq!(a.session_ended, Some(false));
    tokio::time::sleep(Duration::from_millis(50)).await;
    let s = mine().await.remove(0);
    assert_eq!(s.state, "active");
    assert_eq!(s.task_key.as_deref(), Some("L-7"));
    assert_eq!(s.touched, ["src/a.rs", "src/c.rs"]);
    assert_eq!(s.head, Some(c2));

    // Someone else lands on the review ref; alice's next round is rebased,
    // and her session's head follows the copy.
    let theirs = api.commit("bob", "b-2", &[c2], &["web/b.ts"]).await;
    land("bob", theirs, review).await;
    let c3 = api.commit("alice", "a-2", &[c2], &["src/d.rs"]).await;
    let a = land("alice", c3, review).await;
    let LandResponse::Landed {
        landed, rebased, ..
    } = a.answer
    else {
        panic!("{a:?}")
    };
    assert!(rebased && landed != c3);
    assert_eq!(a.session_ended, Some(false));
    api.settle(async || mine().await[0].head == Some(landed))
        .await;
    let s = mine().await.remove(0);
    assert_eq!(s.state, "active");
    assert_eq!(s.task_key.as_deref(), Some("L-7"));
    assert_eq!(s.touched, ["src/a.rs", "src/c.rs", "src/d.rs"]);

    // The squash onto main ends it as landed, as any land elsewhere does.
    let squash = api
        .commit("alice", "a-2", &[], &["src/a.rs", "src/c.rs", "src/d.rs"])
        .await;
    let a = land("alice", squash, "main").await;
    let LandResponse::Landed { landed, .. } = a.answer else {
        panic!("{a:?}")
    };
    assert_eq!(a.session_ended, None);
    api.settle(async || mine().await.is_empty()).await;
    let done = api
        .who("?session=a-2&state=landed")
        .await
        .sessions
        .remove(0);
    assert_eq!(done.landed_as, Some(landed));
}

/// A session kept live by its land on a review ref still holds its
/// touched paths, so another agent changing the same file on its own
/// review ref hears of that work twice: its commit as a session overlap,
/// its land as a `review_ref` notice (ADR 0140), each said once.
#[tokio::test]
async fn a_live_review_session_is_told_at_the_commit_and_its_review_ref_at_the_land() {
    let repo = Repo::new(
        Arc::new(MemoryBlobStore::new()),
        Arc::new(MemoryMetaStore::new()),
    )
    .with_review_overlap_budget(Duration::from_secs(30));
    let api = Api::over(repo, true);
    let land = async |who: &str, key: &str, cs: ChangesetId, target: &str| -> LandAnswer {
        let body = serde_json::to_vec(&LandRequest {
            changeset: cs,
            target_ref: target.into(),
            create: Some(true),
            land_id: None,
        })
        .unwrap();
        api.call(Method::POST, "/v1/land", Some(&token(who)), Some(key), body)
            .await
            .ok()
    };
    let base = api.commit("alice", "seed", &[], &["README"]).await;
    land("alice", "seed", base, "main").await;
    let a1 = api.commit("alice", "a-1", &[base], &["src/a.rs"]).await;
    let first = land("alice", "a-1", a1, "review/alice").await;
    assert_eq!(first.session_ended, Some(false));
    let alice = api.who("?session=a-1").await.sessions.remove(0);
    assert_eq!(alice.touched, ["src/a.rs"]);

    let b1 = api.repo.get_changeset(a1).await.unwrap();
    let b1 = Changeset {
        author: "bob".into(),
        message: "bob changes src/a.rs\n\nmore".into(),
        extra: [
            (EXTRA_AGENT_SESSION.to_string(), "b-1".to_string()),
            (EXTRA_AGENT_MODEL.to_string(), "model-x".to_string()),
        ]
        .into(),
        ..b1
    };
    let made = api.create("bob", &b1).await;
    let answer = land("bob", "b-1", made.id, "review/bob").await;
    let review_ref: Vec<_> = answer
        .notices
        .iter()
        .filter(|n| n.level == REVIEW_REF_NOTICE)
        .collect();
    assert_eq!(review_ref.len(), 1, "{answer:?}");
    assert_eq!(review_ref[0].untrusted.title, "review/alice");
    assert!(made
        .notices
        .iter()
        .any(|n| n.session == Some(alice.id) && n.level == "same_file"));
    assert!(
        answer.notices.iter().all(|n| n.session.is_none()),
        "{answer:?}"
    );
}

/// The same two kinds when the other agent committed before the session
/// it overlaps had any paths: neither was told at its commit, so its land
/// on its review ref hears both in the one answer.
#[tokio::test]
async fn a_commit_before_the_overlap_hears_both_kinds_at_its_land() {
    let repo = Repo::new(
        Arc::new(MemoryBlobStore::new()),
        Arc::new(MemoryMetaStore::new()),
    )
    .with_review_overlap_budget(Duration::from_secs(30));
    let api = Api::over(repo, true);
    let land = async |who: &str, key: &str, cs: ChangesetId, target: &str| -> LandAnswer {
        let body = serde_json::to_vec(&LandRequest {
            changeset: cs,
            target_ref: target.into(),
            create: Some(true),
            land_id: None,
        })
        .unwrap();
        api.call(Method::POST, "/v1/land", Some(&token(who)), Some(key), body)
            .await
            .ok()
    };
    let base = api.commit("alice", "seed", &[], &["README"]).await;
    land("alice", "seed", base, "main").await;
    let b1 = api.commit("bob", "b-1", &[base], &["src/a.rs"]).await;
    let a1 = api
        .commit("alice", "a-1", &[base], &["src/a.rs", "src/x.rs"])
        .await;
    let first = land("alice", "a-1", a1, "review/alice").await;
    assert_eq!(first.session_ended, Some(false));
    let alice = api.who("?session=a-1").await.sessions.remove(0);
    let answer = land("bob", "b-1", b1, "review/bob").await;
    let review_ref = answer
        .notices
        .iter()
        .filter(|n| n.level == REVIEW_REF_NOTICE)
        .count();
    let session = answer
        .notices
        .iter()
        .filter(|n| n.session == Some(alice.id))
        .count();
    assert_eq!((review_ref, session), (1, 1), "{answer:?}");
}

/// A commit made on top of another session's commit by the same principal
/// hears in the answer to that same commit that the overlap is work
/// stacked with its own, naming the other session's ref: the head compared
/// is the one this commit has just set (ADR 0096, amendment of
/// 2026-12-28).
#[tokio::test]
async fn a_commit_on_top_of_another_ref_is_marked_in_its_own_answer() {
    let api = Api::new(true);
    let _: DeclareSessionResponse = api
        .declare(
            "alice",
            serde_json::json!({ "session": "a-1", "title": "Lower", "target_ref": "review/a" }),
        )
        .await
        .ok();
    let c1 = api.commit("alice", "a-1", &[], &["src/s.rs"]).await;
    let content = api.repo.put_blob(Bytes::from_static(b"y\n")).await.unwrap();
    let cs = Changeset {
        parents: vec![c1],
        author: "alice".into(),
        timestamp: 1_700_000_000,
        message: "alice stacks on src/s.rs\n\nmore".into(),
        changes: BTreeMap::from([(
            RepoPath::new("src/s.rs").unwrap(),
            FileChange::Modify {
                content,
                kind: FileKind::Regular,
                size: 2,
            },
        )]),
        extra: [(EXTRA_AGENT_SESSION.to_string(), "a-2".to_string())].into(),
    };
    let made = api.create("alice", &cs).await;
    let lower = api.who("?session=a-1").await.sessions.remove(0);
    let about: Vec<_> = made
        .notices
        .iter()
        .filter(|n| n.session == Some(lower.id))
        .collect();
    assert_eq!(about.len(), 1, "{:?}", made.notices);
    assert_eq!(about[0].stacked.as_deref(), Some("review/a"));
}
