//! The identity tools (ADR 0112) against a real in-process server: a lead
//! with the `spawn` grant spawns a worker, the worker's own MCP server sees
//! its lineage, and revoking it locks it out.

mod common;

use common::{call, config, repo, serve, text};
use leep_mcp::Server;
use leep_server::auth::{self, Auth};
use serde_json::{json, Value};

fn data(r: &Value) -> Value {
    assert_eq!(r["isError"], false, "{}", text(r));
    r["structuredContent"].clone()
}

fn as_token(url: &str, token: &str) -> Server {
    let mut cfg = config(url);
    cfg.token = Some(token.into());
    Server::new(cfg)
}

#[test]
fn lead_spawns_a_worker_that_sees_its_lineage_until_revoked() {
    let tokens = json!({ "tokens": [
        { "name": "lead", "role": "write", "spawn": true, "review": true,
          "hash": auth::hash_token("lead-t") } ] });
    let auth = Auth::parse(&tokens.to_string()).unwrap();
    let url = serve(leep_server::router_with_auth(
        repo(),
        leep_server::DEFAULT_MAX_BODY_BYTES,
        Some(auth),
    ));
    let lead = as_token(&url, "lead-t");

    let me = data(&call(&lead, "leep_whoami", json!({})));
    assert_eq!(me["name"], "lead");

    // A `/` in the short name is refused before anything is sent.
    let bad = call(&lead, "leep_agent_spawn", json!({ "name": "a/b" }));
    assert_eq!(bad["isError"], true);

    // With env_file, the token is written there and not returned.
    let dir = tempfile::tempdir().unwrap();
    let env = dir.path().join("w1.env");
    let r = call(
        &lead,
        "leep_agent_spawn",
        json!({ "name": "w1", "ttl": 600, "refs": ["review/w1"], "review": true,
                "env_file": env.to_str().unwrap() }),
    );
    let made = data(&r);
    assert_eq!(made["agent"]["name"], "lead/w1");
    assert_eq!(made["agent"]["grants"]["refs"], json!(["review/w1"]));
    assert_eq!(made["lineage"], json!(["lead", "lead/w1"]));
    assert!(made.get("token").is_none(), "{made}");
    let body = std::fs::read_to_string(&env).unwrap();
    let token = body
        .lines()
        .find_map(|l| l.strip_prefix("export LEEP_TOKEN='"))
        .and_then(|t| t.strip_suffix('\''))
        .expect("token line")
        .to_string();
    assert!(!text(&r).contains(&token), "the token leaked into the text");

    // Without a file, it is returned once.
    let made2 = data(&call(
        &lead,
        "leep_agent_spawn",
        json!({ "name": "w2", "ttl": 600 }),
    ));
    assert!(made2["token"].as_str().is_some_and(|t| !t.is_empty()));

    let worker = as_token(&url, &token);
    let me = data(&call(&worker, "leep_whoami", json!({})));
    assert_eq!(me["name"], "lead/w1");
    assert_eq!(me["lineage"], json!(["lead", "lead/w1"]));
    assert!(text(&call(&worker, "leep_whoami", json!({}))).contains("lead -> lead/w1"));

    // The worker has no spawn grant.
    let r = call(&worker, "leep_agent_spawn", json!({ "name": "sub" }));
    assert_eq!(r["isError"], true, "{}", text(&r));

    // An existing target is refused before anything is spawned.
    let r = call(
        &lead,
        "leep_agent_spawn",
        json!({ "name": "w3", "env_file": env.to_str().unwrap() }),
    );
    assert_eq!(r["isError"], true);
    assert!(text(&r).contains("Nothing was spawned"), "{}", text(&r));
    // A write that fails after the spawn takes the child back: its token
    // would exist nowhere.
    let blocker = dir.path().join("a-file");
    std::fs::write(&blocker, "x").unwrap();
    let r = call(
        &lead,
        "leep_agent_spawn",
        json!({ "name": "w4", "token_file": blocker.join("tok").to_str().unwrap() }),
    );
    assert_eq!(r["isError"], true);
    assert!(
        text(&r).contains("lead/w4 was revoked again"),
        "{}",
        text(&r)
    );

    let listed = data(&call(&lead, "leep_agents", json!({})));
    let names: Vec<&str> = listed["agents"]
        .as_array()
        .unwrap()
        .iter()
        .filter(|a| a["state"] == "live")
        .map(|a| a["name"].as_str().unwrap())
        .collect();
    assert_eq!(names, ["lead/w1", "lead/w2"], "{listed}");
    assert!(!listed.to_string().contains(&token));

    let r = data(&call(&lead, "leep_agent_revoke", json!({ "name": "w1" })));
    assert!(r["revoked"].to_string().contains("lead/w1"), "{r}");
    let r = call(&worker, "leep_whoami", json!({}));
    assert_eq!(r["isError"], true, "a revoked worker must be refused");
}
