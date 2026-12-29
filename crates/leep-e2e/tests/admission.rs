//! Land admission (ADR 0060, section 2) with the real binaries: `leep land`
//! against a server started with `--land-queue-batches 1`, so every land
//! that arrives while a batch replays is refused with 503 and
//! `Leep-Refused: admission`, and the bound the server starts with by
//! default. Run `cargo build --workspace` first.

mod common;

use std::collections::HashMap;
use std::path::PathBuf;

use common::*;

/// Working copies landing at once in a round.
const AGENTS: usize = 12;
/// Rounds tried until one of them saw `leep land` resend after a refusal.
const ROUNDS: usize = 5;

/// `GET` a JSON answer from the server.
fn get_json(addr: std::net::SocketAddr, path: &str) -> serde_json::Value {
    let (status, _, body) = http_get(addr, path, None);
    assert_eq!(status, 200, "{path}: {body}");
    serde_json::from_str(&body).unwrap()
}

/// Many `leep land`s at once against a bound of one batch: the ones
/// refused wait the `Retry-After`, send the land again under the same land
/// id and land it, each exactly once, with one ref move per land.
#[test]
fn leep_land_resends_a_land_not_admitted_and_lands_it_once() {
    let _g = serial();
    let tmp = tempfile::tempdir().unwrap();
    let root = tmp.path();
    let stores = Stores::sqlite(&root.join("data"));
    let server = Server::start_with(0, &stores, root, &["--land-queue-batches", "1"]);
    let client = Client::new(&server.url, &root.join("cache"));
    let seed = root.join("seed");
    client.ok(root, &["init", seed.to_str().unwrap()]);
    write(&seed, "seed.txt", "seed\n");
    client.ok(&seed, &["commit", "-m", "seed"]);
    client.ok(&seed, &["land"]);

    let mut landed: Vec<(String, String)> = Vec::new();
    let mut resent = 0;
    for round in 0..ROUNDS {
        let wcs: Vec<PathBuf> = (0..AGENTS)
            .map(|n| {
                let wc = root.join(format!("wc-{round}-{n}"));
                client.ok(root, &["init", wc.to_str().unwrap()]);
                let path = format!("r{round}/agent-{n}.txt");
                write(&wc, &path, &format!("round {round} agent {n}\n"));
                client.ok(&wc, &["commit", "-m", &format!("r{round}a{n}")]);
                wc
            })
            .collect();
        let outs: Vec<_> = std::thread::scope(|s| {
            let handles: Vec<_> = wcs
                .iter()
                .map(|wc| s.spawn(|| client.run(wc, &["land"])))
                .collect();
            handles.into_iter().map(|h| h.join().unwrap()).collect()
        });
        for (n, out) in outs.iter().enumerate() {
            let err = stderr(out);
            if err.contains("so the land was not admitted (nothing was done); trying again") {
                assert!(err.contains("s of 300s waited)"), "{err}");
                resent += 1;
            }
            // Out of its 300 s of waiting: the land stays pending and
            // the next `leep land` sends it again under its id.
            let mut tries = 0;
            let mut last = out.status.success();
            while !last {
                assert_eq!(out.status.code(), Some(3), "{err}");
                tries += 1;
                assert!(tries < 10, "agent {n} never landed: {err}");
                last = client.run(&wcs[n], &["land"]).status.success();
            }
            landed.push((
                format!("r{round}/agent-{n}.txt"),
                format!("round {round} agent {n}\n"),
            ));
        }
        if resent > 0 {
            break;
        }
    }
    assert!(
        resent > 0,
        "no `leep land` was refused and resent in {ROUNDS} rounds"
    );

    // Exactly once: one ref move per land, every commit once in history,
    // every file as written.
    let log = get_json(server.addr, "/v1/reflog/main?limit=1000");
    let moves = log["entries"]
        .as_array()
        .unwrap()
        .iter()
        .filter(|e| e["operation"] == "land")
        .count();
    assert_eq!(moves, landed.len() + 1, "one ref move per land");
    let head = get_json(server.addr, "/v1/resolve/main")["id"]
        .as_str()
        .unwrap()
        .to_string();
    let history = get_json(server.addr, &format!("/v1/log/{head}?limit=1000"));
    let mut messages: HashMap<String, usize> = HashMap::new();
    for e in history["entries"].as_array().unwrap() {
        let m = e["message"]
            .as_str()
            .or(e["changeset"]["message"].as_str())
            .expect("a message")
            .to_string();
        *messages.entry(m).or_default() += 1;
    }
    assert!(
        messages.values().all(|n| *n == 1),
        "a commit landed twice: {messages:?}"
    );
    assert_eq!(messages.len(), landed.len() + 1);
    let fresh = root.join("fresh");
    client.ok(root, &["init", fresh.to_str().unwrap()]);
    for (path, body) in &landed {
        assert_eq!(
            std::fs::read_to_string(fresh.join(path)).unwrap(),
            *body,
            "{path}"
        );
    }
}

/// With the server's body budget spent, `leep commit` waits for room in it
/// and then stores its change, as `leep land` waits to be admitted.
#[test]
fn leep_commit_waits_while_the_body_budget_is_spent() {
    use std::io::{BufRead, BufReader, Read, Write};
    let _g = serial();
    let tmp = tempfile::tempdir().unwrap();
    let root = tmp.path();
    let stores = Stores::sqlite(&root.join("data"));
    let budget = 2 * 1024 * 1024;
    let max = budget.to_string();
    let args = [
        "--max-inflight-bytes",
        "--max-blob-bytes",
        "--max-json-body-bytes",
    ];
    let args: Vec<&str> = args.iter().flat_map(|a| [*a, &max]).collect();
    let server = Server::start_with(0, &stores, root, &args);
    let client = Client::new(&server.url, &root.join("cache"));
    let wc = root.join("wc");
    client.ok(root, &["init", wc.to_str().unwrap()]);
    write(&wc, "a.txt", "one\n");

    // An upload that has declared the whole budget and sends none of it.
    let mut upload = std::net::TcpStream::connect(server.addr).unwrap();
    let head = format!(
        "PUT /v1/blobs/{} HTTP/1.1\r\nHost: localhost\r\n\
         Content-Type: application/octet-stream\r\nExpect: 100-continue\r\nContent-Length: {budget}\r\n\r\n",
        "0".repeat(64)
    );
    upload.write_all(head.as_bytes()).unwrap();
    // The server asks for the body once the upload holds its share.
    let mut asked = [0; 12];
    upload.read_exact(&mut asked).unwrap();
    assert_eq!(&asked, b"HTTP/1.1 100");
    assert_eq!(http_get(server.addr, "/v1/refs", None).0, 503);

    let mut commit = client
        .cmd(&wc)
        .args(["commit", "-m", "one"])
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::piped())
        .spawn()
        .unwrap();
    let mut lines = BufReader::new(commit.stderr.take().unwrap()).lines();
    let said = lines
        .by_ref()
        .map(|l| l.unwrap())
        .find(|l| l.contains("server busy"))
        .expect("the commit says that it waits");
    assert!(said.contains("(body-budget at its limit)"), "{said}");
    drop(upload);
    let rest: Vec<String> = lines.map(|l| l.unwrap()).collect();
    assert!(commit.wait().unwrap().success(), "{rest:?}");
    client.ok(&wc, &["land"]);
}

/// The startup line of a `leep-server` run with `extra`, read at `info`.
fn admission_startup_line(root: &std::path::Path, extra: &[&str]) -> String {
    let stores = Stores::sqlite(&root.join("data"));
    let log = root.join(format!("startup-{}.log", extra.join("-")));
    let out = std::fs::File::create(&log).unwrap();
    let err = out.try_clone().unwrap();
    let mut child = std::process::Command::new(bin("leep-server"))
        .args(["--listen", "127.0.0.1:0"])
        .args(["--meta", &stores.meta, "--blobs", &stores.blobs])
        .args(extra)
        .env("RUST_LOG", "info")
        .env_remove("LEEP_LAND_QUEUE_BATCHES")
        .env_remove("LEEP_LAND_QUEUE_SECONDS")
        .stdin(std::process::Stdio::null())
        .stdout(out)
        .stderr(err)
        .spawn()
        .expect("spawn leep-server");
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(30);
    let line = loop {
        let text = std::fs::read_to_string(&log).unwrap_or_default();
        if let Some(l) = text.lines().find(|l| l.contains("land admission limits")) {
            break l.to_string();
        }
        if std::time::Instant::now() > deadline || child.try_wait().unwrap().is_some() {
            let _ = child.kill();
            panic!("no admission startup line; log:\n{text}");
        }
        std::thread::sleep(std::time::Duration::from_millis(50));
    };
    let _ = child.kill();
    let _ = child.wait();
    line
}

/// Admission is on by default (ADR 0060), bounded in seconds since ADR
/// 0068; `--land-queue-batches N` still bounds it in batches, and `off`
/// still turns it off.
#[test]
fn land_queue_defaults_to_fifteen_seconds_and_off_turns_it_off() {
    let _g = serial();
    let tmp = tempfile::tempdir().unwrap();
    let line = admission_startup_line(&tmp.path().join("default"), &[]);
    assert!(line.contains("land_queue=Some(Seconds(15s))"), "{line}");
    let line = admission_startup_line(&tmp.path().join("batches"), &["--land-queue-batches", "4"]);
    assert!(line.contains("land_queue=Some(Batches(4))"), "{line}");
    let line = admission_startup_line(&tmp.path().join("off"), &["--land-queue-batches", "off"]);
    assert!(line.contains("land_queue=None"), "{line}");
}
