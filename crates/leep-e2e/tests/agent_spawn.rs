//! Delegated agent identities with the real binaries (ADR 0112): one
//! orchestrator token with the `spawn` grant makes an identity per worker,
//! each worker lands on its own review ref and nowhere else, the workers
//! review each other under the lineage rule, and revoking them ends their
//! access on the next request.

mod common;

use std::io::{Read, Write};
use std::net::{SocketAddr, TcpStream};
use std::path::{Path, PathBuf};
use std::process::Output;

use common::*;
use serde_json::{json, Value};

const WORKERS: usize = 20;

/// A real token and its tokens-file entry, from `leep-server gen-token`.
fn gen_token(name: &str) -> (String, Value) {
    let out = std::process::Command::new(bin("leep-server"))
        .args(["gen-token", "--name", name, "--role", "write"])
        .output()
        .unwrap();
    assert_ok(&out, "leep-server gen-token");
    let text = stdout(&out);
    let field = |key: &str| {
        text.lines()
            .find_map(|l| l.strip_prefix(key))
            .unwrap_or_else(|| panic!("no {key} in {text}"))
            .trim()
            .to_string()
    };
    (
        field("token:"),
        serde_json::from_str(&field("entry:")).unwrap(),
    )
}

/// One authenticated JSON request straight to the server: the status and
/// the body (`Value::Null` when it is not JSON).
fn api(addr: SocketAddr, token: &str, method: &str, path: &str, body: Option<Value>) -> (u16, Value) {
    let body = body.map(|b| b.to_string()).unwrap_or_default();
    let mut s = TcpStream::connect(addr).expect("connect");
    let head = format!(
        "{method} {path} HTTP/1.1\r\nHost: localhost\r\nConnection: close\r\n\
         Authorization: Bearer {token}\r\nContent-Type: application/json\r\n\
         Content-Length: {}\r\n\r\n",
        body.len()
    );
    s.write_all(head.as_bytes()).unwrap();
    s.write_all(body.as_bytes()).unwrap();
    let mut resp = Vec::new();
    s.read_to_end(&mut resp).unwrap();
    let split = resp
        .windows(4)
        .position(|w| w == b"\r\n\r\n")
        .expect("response head");
    let head = String::from_utf8_lossy(&resp[..split]).into_owned();
    let status = head.split_whitespace().nth(1).unwrap().parse().unwrap();
    let raw = &resp[split + 4..];
    // Small answers; a chunked one is a single chunk here.
    let text = String::from_utf8_lossy(raw).into_owned();
    let text = if head.to_ascii_lowercase().contains("transfer-encoding: chunked") {
        text.split_once("\r\n")
            .map(|(_, rest)| rest.rsplit_once("\r\n0\r\n").map_or(rest, |(b, _)| b))
            .unwrap_or(&text)
            .trim_end_matches("\r\n")
            .to_string()
    } else {
        text
    };
    (status, serde_json::from_str(&text).unwrap_or(Value::Null))
}

struct Agent {
    name: String,
    token: String,
    wc: PathBuf,
}

#[test]
fn orchestrator_spawns_twenty_workers_that_land_review_and_are_revoked() {
    let _g = serial();
    let tmp = tempfile::tempdir().unwrap();
    let root = tmp.path();
    let stores = Stores::sqlite(&root.join("data"));
    let (orch_t, mut orch_e) = gen_token("orch");
    orch_e["spawn"] = json!(true);
    orch_e["review"] = json!(true);
    let tokens = root.join("tokens.json");
    std::fs::write(&tokens, json!({ "tokens": [orch_e] }).to_string()).unwrap();
    let server = Server::start_with(
        free_port(),
        &stores,
        root,
        &["--tokens-file", tokens.to_str().unwrap()],
    );
    let client = Client::new(&server.url, &root.join("cache"));
    let run = |token: &str, cwd: &Path, args: &[&str]| -> Output {
        client
            .cmd(cwd)
            .env("LEEP_TOKEN", token)
            .args(args)
            .output()
            .unwrap()
    };
    let ok = |token: &str, cwd: &Path, args: &[&str]| -> String {
        let out = run(token, cwd, args);
        assert_ok(&out, &format!("leep {args:?} in {}", cwd.display()));
        stdout(&out)
    };

    // The orchestrator puts a first changeset on main.
    let lead_wc = root.join("lead");
    ok(&orch_t, root, &["init", lead_wc.to_str().unwrap()]);
    write(&lead_wc, "README.md", "shared base\n");
    ok(&orch_t, &lead_wc, &["commit", "-m", "base"]);
    ok(&orch_t, &lead_wc, &["land"]);

    // One identity per worker, each limited to its own review ref.
    let mut agents = Vec::new();
    for i in 1..=WORKERS {
        let short = format!("w{i:02}");
        let (status, body) = api(
            server.addr,
            &orch_t,
            "POST",
            "/v1/agents",
            Some(json!({
                "name": short,
                "ttl": 3600,
                "role": "write",
                "refs": [format!("review/{short}")],
                "review": true,
            })),
        );
        assert!((200..300).contains(&status), "spawn {short}: {status} {body}");
        assert_eq!(body["name"], format!("orch/{short}"), "{body}");
        let token = body["token"].as_str().expect("token in spawn answer").to_string();
        assert_ne!(token, orch_t);
        agents.push(Agent {
            name: format!("orch/{short}"),
            token,
            wc: root.join(&short),
        });
    }
    // The token is shown once: listing never repeats it.
    let (status, list) = api(server.addr, &orch_t, "GET", "/v1/agents", None);
    assert_eq!(status, 200, "{list}");
    let listed = list["agents"].as_array().expect("agents list");
    assert_eq!(listed.len(), WORKERS, "{list}");
    assert!(!list.to_string().contains(&agents[0].token), "token leaked in list");

    // Spawning keeps grants at or under the parent's: a worker without the
    // spawn grant cannot make a child of its own.
    let (status, body) = api(
        server.addr,
        &agents[0].token,
        "POST",
        "/v1/agents",
        Some(json!({ "name": "sub", "ttl": 60 })),
    );
    assert_eq!(status, 403, "a worker without spawn must be refused: {body}");

    // Each worker knows who it is and where it comes from, works in its
    // own checkout, and lands on its own ref.
    let mut landed = Vec::new();
    for a in &agents {
        let (status, me) = api(server.addr, &a.token, "GET", "/v1/whoami", None);
        assert_eq!(status, 200, "{me}");
        assert_eq!(me["name"], a.name.as_str(), "{me}");
        assert_eq!(me["lineage"], json!(["orch", a.name]), "{me}");
        assert!(me["expires"].as_u64().is_some(), "a ttl gives an expiry: {me}");

        let short = a.name.trim_start_matches("orch/");
        let ref_name = format!("review/{short}");
        ok(&a.token, root, &["init", a.wc.to_str().unwrap()]);
        write(&a.wc, &format!("work/{short}.txt"), &format!("{short} was here\n"));
        ok(&a.token, &a.wc, &["commit", "-m", &format!("work: {short}")]);
        ok(&a.token, &a.wc, &["land", "--ref", &ref_name, "--create"]);
        let id = ok(&a.token, &a.wc, &["--json", "log", "-n", "1", &ref_name]);
        let id: Value = serde_json::from_str(&id).unwrap();
        landed.push(id["entries"][0]["id"].as_str().unwrap().to_string());
    }

    // The ref scope holds at land: w01 cannot land on w02's ref.
    let first = &agents[0];
    write(&first.wc, "work/stray.txt", "not mine to land\n");
    ok(&first.token, &first.wc, &["commit", "-m", "stray"]);
    let out = run(&first.token, &first.wc, &["land", "--ref", "review/w02"]);
    assert!(
        !out.status.success(),
        "landing outside the ref scope must fail\n{}",
        stdout(&out)
    );

    // Lineage review rule: nobody approves their own work or that of an
    // ancestor or descendant; siblings may (the default policy).
    for (i, id) in landed.iter().enumerate() {
        let next = &agents[(i + 1) % WORKERS];
        let out = run(
            &next.token,
            &next.wc,
            &["review", "approve", id, "-m", "sibling review"],
        );
        assert_ok(&out, &format!("{} approves {}", next.name, agents[i].name));
    }
    let own = run(&first.token, &first.wc, &["review", "approve", &landed[0]]);
    assert!(!own.status.success(), "self-approval must be refused");
    let parent = run(&orch_t, &lead_wc, &["review", "approve", &landed[0]]);
    assert!(!parent.status.success(), "the parent must not approve its child");
    let why = stderr(&parent);
    assert!(why.contains("lineage") || why.contains("ancestor"), "{why}");

    // Revoke every worker: the next request of each fails, and the list
    // shows them gone or revoked.
    for a in &agents {
        let path = format!("/v1/agents/{}", a.name.replace('/', "%2F"));
        let (status, body) = api(server.addr, &orch_t, "DELETE", &path, None);
        assert!((200..300).contains(&status), "revoke {}: {status} {body}", a.name);
        assert!(body["revoked"].to_string().contains(&a.name), "{body}");
    }
    for a in &agents {
        let (status, _) = api(server.addr, &a.token, "GET", "/v1/whoami", None);
        assert_eq!(status, 401, "{} must be locked out after revocation", a.name);
        let out = run(&a.token, &a.wc, &["status"]);
        let out2 = run(&a.token, &a.wc, &["land", "--ref", &format!("review/{}", a.name.trim_start_matches("orch/"))]);
        assert!(!out2.status.success(), "{}: land after revoke must fail", a.name);
        let _ = out;
    }
    // The orchestrator itself is untouched.
    let (status, me) = api(server.addr, &orch_t, "GET", "/v1/whoami", None);
    assert_eq!(status, 200, "{me}");
    assert_eq!(me["lineage"], json!(["orch"]), "{me}");
}
