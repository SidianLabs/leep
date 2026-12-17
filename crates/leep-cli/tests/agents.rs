//! `leep whoami` and `leep agent spawn|list|revoke` against a small mock
//! of `/v1/agents` (ADR 0112).

use std::net::TcpListener;
use std::sync::{Arc, Mutex};

use axum::extract::{Path, State};
use axum::http::StatusCode;
use axum::routing::{delete, get};
use axum::{Json, Router};
use leep_cli::cache::Cache;
use leep_cli::client::Client;
use leep_cli::commands::agent::{
    self, AgentCmd, AgentEntry, AgentsResponse, ListArgs, RevokeArgs, Revoked, SpawnArgs,
    SpawnRequest,
};
use leep_cli::commands::Remote;
use leep_cli::error::ErrorKind;
use leep_core::api::{AgentInfo, SpawnAgentResponse};

#[derive(Default)]
struct Data {
    spawned: Vec<SpawnRequest>,
    agents: Vec<AgentEntry>,
    /// The `{name}` path segment of every revoke, as decoded by the server.
    revoked: Vec<String>,
}

type Shared = Arc<Mutex<Data>>;

/// Plays a server where the token is `orch`, with or without ADR 0112.
fn start(with_agents: bool) -> (String, Shared) {
    let data: Shared = Arc::default();
    let mut app = Router::new().route(
        "/v1/whoami",
        get(|| async {
            Json(serde_json::json!({
                "name": "orch", "role": "write", "kind": "agent",
                "lineage": ["orch"], "expires": null,
                "grants": {"refs": [], "paths": [], "checks": [], "review": true, "spawn": true}
            }))
        }),
    );
    if with_agents {
        app = app
            .route("/v1/agents", get(list).post(spawn))
            .route("/v1/agents/{name}", delete(revoke));
    }
    let app = app.with_state(data.clone());
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    listener.set_nonblocking(true).unwrap();
    let addr = listener.local_addr().unwrap();
    std::thread::spawn(move || {
        tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap()
            .block_on(async {
                let l = tokio::net::TcpListener::from_std(listener).unwrap();
                axum::serve(l, app).await.unwrap();
            });
    });
    (format!("http://{addr}"), data)
}

async fn spawn(
    State(d): State<Shared>,
    Json(req): Json<SpawnRequest>,
) -> (StatusCode, Json<SpawnAgentResponse>) {
    let mut d = d.lock().unwrap();
    let agent = AgentEntry {
        name: format!("orch/{}", req.name),
        parent: Some("orch".into()),
        role: Some(req.role.clone().unwrap_or_else(|| "write".into())),
        refs: req.refs.clone(),
        paths: req.paths.clone(),
        checks: req.checks.clone(),
        review: req.review,
        spawn: req.spawn,
        created: Some(1),
        expires: req.ttl.map(|t| 4_000_000_000 + t as i64),
        revoked: None,
    };
    let info = AgentInfo {
        name: agent.name.clone(),
        parent: "orch".into(),
        state: "live".into(),
        grants: leep_core::agent::Grants {
            role: agent.role.clone().unwrap(),
            refs: req.refs.clone(),
            paths: req.paths.clone(),
            checks: req.checks.clone(),
            review: req.review,
            spawn: req.spawn,
            ..Default::default()
        },
        created: 1,
        expires: agent.expires.unwrap_or(4_000_000_000),
        revoked: None,
        revoked_by: None,
        github: None,
    };
    d.spawned.push(req);
    d.agents.push(agent);
    (
        StatusCode::CREATED,
        Json(SpawnAgentResponse {
            token: format!("tok-{}", d.agents.len()),
            lineage: vec!["orch".into(), info.name.clone()],
            agent: info,
        }),
    )
}

async fn list(State(d): State<Shared>) -> Json<AgentsResponse> {
    Json(AgentsResponse {
        agents: d.lock().unwrap().agents.clone(),
    })
}

async fn revoke(
    State(d): State<Shared>,
    Path(name): Path<String>,
) -> Result<Json<Revoked>, StatusCode> {
    let mut d = d.lock().unwrap();
    d.revoked.push(name.clone());
    let mut revoked = Vec::new();
    for a in d.agents.iter_mut() {
        if a.name == name || a.name.starts_with(&format!("{name}/")) {
            a.revoked = Some(2);
            revoked.push(a.name.clone());
        }
    }
    if revoked.is_empty() {
        return Err(StatusCode::NOT_FOUND);
    }
    Ok(Json(Revoked { revoked }))
}

struct Env {
    client: Client,
    cache: Cache,
    _dir: tempfile::TempDir,
}

impl Env {
    fn new(url: &str) -> Env {
        let dir = tempfile::tempdir().unwrap();
        Env {
            client: Client::with_token(url, Some("tok-orch")),
            cache: Cache::new(dir.path()),
            _dir: dir,
        }
    }

    fn remote(&self, json: bool) -> Remote<'_> {
        Remote {
            client: &self.client,
            cache: &self.cache,
            base: None,
            target_ref: "main",
            json,
        }
    }
}

fn spawn_args(name: &str) -> SpawnArgs {
    SpawnArgs {
        name: name.into(),
        ttl: None,
        role: None,
        refs: vec![],
        paths: vec![],
        checks: vec![],
        review: false,
        spawn: false,
        token_file: None,
    }
}

#[test]
fn spawn_sends_the_grants_and_writes_the_token_file() {
    let (url, data) = start(true);
    let env = Env::new(&url);
    let dir = tempfile::tempdir().unwrap();
    let file = dir.path().join("w1.tok");
    let args = SpawnArgs {
        ttl: Some(7_200),
        role: Some("read".into()),
        refs: vec!["review/x/*".into()],
        paths: vec!["crates/a".into(), "docs".into()],
        checks: vec!["fmt".into()],
        review: true,
        token_file: Some(file.clone()),
        ..spawn_args("w1")
    };
    let code = agent::run(&env.remote(false), &AgentCmd::Spawn(args)).unwrap();
    assert_eq!(code, 0);
    let sent = data.lock().unwrap().spawned[0].clone();
    assert_eq!(
        sent,
        SpawnRequest {
            name: "w1".into(),
            ttl: Some(7_200),
            role: Some("read".into()),
            refs: vec!["review/x/*".into()],
            paths: vec!["crates/a".into(), "docs".into()],
            checks: vec!["fmt".into()],
            review: true,
            spawn: false,
        }
    );
    assert_eq!(std::fs::read_to_string(&file).unwrap(), "tok-1\n");
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt as _;
        let mode = std::fs::metadata(&file).unwrap().permissions().mode();
        assert_eq!(mode & 0o777, 0o600);
    }

    // An existing token file is refused before anything is made.
    let again = SpawnArgs {
        token_file: Some(file.clone()),
        ..spawn_args("w2")
    };
    let err = agent::run(&env.remote(false), &AgentCmd::Spawn(again)).unwrap_err();
    assert_eq!(err.kind(), ErrorKind::User);
    assert!(err.message().contains("exists"), "{}", err.message());
    assert_eq!(data.lock().unwrap().spawned.len(), 1);
    assert_eq!(std::fs::read_to_string(&file).unwrap(), "tok-1\n");
}

#[test]
fn revoke_names_the_child_under_the_caller_and_encodes_the_slash() {
    let (url, data) = start(true);
    let env = Env::new(&url);
    for name in ["w1", "w2"] {
        agent::run(&env.remote(true), &AgentCmd::Spawn(spawn_args(name))).unwrap();
    }
    agent::run(&env.remote(false), &AgentCmd::List(ListArgs { all: false })).unwrap();

    // A bare name is the caller's child; a full one is sent as it is.
    let bare = RevokeArgs { name: "w1".into() };
    agent::run(&env.remote(false), &AgentCmd::Revoke(bare)).unwrap();
    let full = RevokeArgs {
        name: "orch/w2".into(),
    };
    agent::run(&env.remote(false), &AgentCmd::Revoke(full)).unwrap();
    let d = data.lock().unwrap();
    assert_eq!(d.revoked, ["orch/w1", "orch/w2"]);
    assert!(d.agents.iter().all(|a| a.revoked.is_some()));
    drop(d);

    let missing = RevokeArgs {
        name: "nope".into(),
    };
    let err = agent::run(&env.remote(false), &AgentCmd::Revoke(missing)).unwrap_err();
    assert_eq!(err.kind(), ErrorKind::NotFound);
    assert!(
        err.hint().unwrap_or_default().contains("orch/nope"),
        "{:?}",
        err.hint()
    );
}

#[test]
fn an_older_server_is_named_as_such() {
    let (url, _) = start(false);
    let env = Env::new(&url);
    for cmd in [
        AgentCmd::Spawn(spawn_args("w1")),
        AgentCmd::List(ListArgs { all: true }),
    ] {
        let err = agent::run(&env.remote(false), &cmd).unwrap_err();
        assert_eq!(err.kind(), ErrorKind::User);
        assert!(err.message().contains("ADR 0112"), "{}", err.message());
    }
    // whoami still works, and reads the new fields when they are there.
    let me = env.client.identity().unwrap();
    assert_eq!(me.lineage, ["orch"]);
    assert_eq!(me.grants.unwrap().spawn, Some(true));
}
