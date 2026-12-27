//! `leep branch --status` against a real server (ADR 0153): each branch's
//! state, its words and its JSON; and against a server too old for it, and
//! one whose time limit cuts the answer, both stood in for by a fake.
#![cfg(unix)]

mod common;

use std::fs;
use std::io::{BufRead, BufReader, Read, Write};
use std::net::TcpListener;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::Arc;

use common::*;

struct World {
    _server: Server,
    _stores: Stores,
    leep: Client,
    root: PathBuf,
    _tmp: tempfile::TempDir,
}

/// A server whose merges count squashes (`index-squash-holds`).
fn world() -> World {
    let tmp = tempfile::tempdir().unwrap();
    let stores = Stores::sqlite(tmp.path());
    let mut server = Server::start_with(0, &stores, tmp.path(), &[]);
    server.kill();
    assert_ok(
        &server_cmd(&stores, &["index-squash-holds"]),
        "index-squash-holds",
    );
    let server = Server::start_with(0, &stores, tmp.path(), &[]);
    let leep = Client::new(&server.url, &tmp.path().join("cache"));
    World {
        root: tmp.path().to_path_buf(),
        _tmp: tmp,
        _server: server,
        _stores: stores,
        leep,
    }
}

impl World {
    fn wc(&self) -> PathBuf {
        let p = self.root.join("wc");
        self.leep.ok(&self.root, &["init", p.to_str().unwrap()]);
        fs::write(p.join("f.txt"), "one\n").unwrap();
        self.ok(&p, &["commit", "-m", "seed"]);
        self.ok(&p, &["land"]);
        p
    }

    fn ok(&self, wc: &Path, args: &[&str]) -> String {
        self.leep.ok(wc, args)
    }

    /// `branch` from main with `file`, landed on the branch only.
    fn branch(&self, wc: &Path, branch: &str, file: &str, body: &str) {
        self.ok(wc, &["switch", "-c", branch]);
        fs::write(wc.join(file), body).unwrap();
        self.ok(wc, &["commit", "-m", &format!("{branch}: {file}")]);
        self.ok(wc, &["land"]);
    }

    fn head(&self, wc: &Path, rev: &str) -> String {
        self.leep.json(wc, &["log", "-n", "1", rev])["entries"][0]["id"]
            .as_str()
            .unwrap()
            .to_string()
    }
}

#[test]
fn each_branch_says_how_main_holds_it() {
    let _g = serial();
    let w = world();
    let wc = w.wc();
    let seed = w.head(&wc, "main");

    // Landed as a squash.
    w.branch(&wc, "review/sq", "sq.txt", "sq\n");
    w.ok(
        &wc,
        &["land", "--squash", "--ref", "main", "-m", "sq squashed"],
    );
    let squash = w.head(&wc, "main");
    w.ok(&wc, &["switch", "main"]);
    // Not landed.
    w.branch(&wc, "review/open", "open.txt", "open\n");
    w.ok(&wc, &["switch", "main"]);
    // Its file reached main by another change: maybe.
    w.branch(&wc, "review/same", "same.txt", "same\n");
    w.ok(&wc, &["switch", "main"]);
    fs::write(wc.join("same.txt"), "same\n").unwrap();
    w.ok(&wc, &["commit", "-m", "same, by hand"]);
    w.ok(&wc, &["land"]);
    // In main's history.
    w.ok(&wc, &["branch", "review/old", &seed]);

    let out = w.ok(&wc, &["branch", "--status"]);
    let line = |name: &str| {
        out.lines()
            .find(|l| l.split_whitespace().nth(1) == Some(name))
            .unwrap_or_else(|| panic!("no line for {name}:\n{out}"))
            .to_string()
    };
    let sq = line("review/sq");
    assert!(
        sq.starts_with("landed ") && sq.contains(&format!("squash {}", &squash[..12])),
        "{sq}"
    );
    assert!(line("review/old").contains("in main's history"), "{out}");
    let open = line("review/open");
    assert!(
        open.starts_with("open ") && open.contains("1 commit not in main"),
        "{open}"
    );
    assert!(
        open.contains("its changed file differs from main"),
        "{open}"
    );
    let same = line("review/same");
    assert!(
        same.starts_with("maybe ")
            && same.contains("not known to be landed; its 1 changed file matches main"),
        "{same}"
    );
    assert!(
        same.contains("no request") && same.contains(" land"),
        "{same}"
    );
    assert!(
        out.contains(
            "4 branches against main: 2 landed, 1 maybe landed, 1 open. \
             `leep branch -d NAME` checks again before it deletes."
        ),
        "{out}"
    );
    // It only read: every branch is still there.
    let refs = w.leep.json(&wc, &["branch"]);
    assert_eq!(refs["refs"].as_object().unwrap().len(), 5, "{refs}");

    let v = w.leep.json(&wc, &["branch", "--status"]);
    assert_eq!(v["target"], "main");
    assert_eq!(v["complete"], true);
    assert_eq!(v["copies_looked_up"], true);
    let b = v["branches"].as_array().unwrap();
    let of = |name: &str| b.iter().find(|x| x["name"] == name).unwrap().clone();
    assert_eq!(of("review/sq")["held"]["state"], "squash");
    assert_eq!(of("review/sq")["held"]["squash"], squash);
    assert_eq!(of("review/old")["held"]["state"], "ancestor");
    assert_eq!(of("review/same")["held"]["state"], "not_known");
    assert_eq!(of("review/same")["files"]["differ"], 0);
    assert_eq!(of("review/open")["held"]["ahead"], 1);

    // Against another target.
    let v = w
        .leep
        .json(&wc, &["branch", "--status", "--target", "review/open"]);
    assert_eq!(v["target"], "review/open");
    assert_eq!(of_list(&v, "review/old")["held"]["state"], "ancestor");
}

fn of_list(v: &serde_json::Value, name: &str) -> serde_json::Value {
    v["branches"]
        .as_array()
        .unwrap()
        .iter()
        .find(|x| x["name"] == name)
        .unwrap()
        .clone()
}

/// A fake server on a free port, answering each request with `answer`
/// (method, path, body) -> (status, JSON body). One request per connection.
fn fake(answer: impl Fn(&str, &str, &str) -> (u16, String) + Send + 'static) -> String {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let url = format!("http://{}", listener.local_addr().unwrap());
    std::thread::spawn(move || {
        for stream in listener.incoming() {
            let Ok(mut stream) = stream else { continue };
            let mut reader = BufReader::new(stream.try_clone().unwrap());
            let mut first = String::new();
            if reader.read_line(&mut first).is_err() {
                continue;
            }
            let mut len = 0;
            loop {
                let mut h = String::new();
                if reader.read_line(&mut h).is_err() || h == "\r\n" || h.is_empty() {
                    break;
                }
                if let Some((k, v)) = h.split_once(':') {
                    if k.eq_ignore_ascii_case("content-length") {
                        len = v.trim().parse().unwrap_or(0);
                    }
                }
            }
            let mut body = vec![0; len];
            let _ = reader.read_exact(&mut body);
            let mut parts = first.split_whitespace();
            let (method, path) = (parts.next().unwrap_or(""), parts.next().unwrap_or(""));
            let (status, text) = answer(method, path, &String::from_utf8_lossy(&body));
            let _ = write!(
                stream,
                "HTTP/1.1 {status} X\r\ncontent-type: application/json\r\n\
                 content-length: {}\r\nconnection: close\r\n\r\n{text}",
                text.len()
            );
        }
    });
    url
}

fn not_found() -> (u16, String) {
    (404, r#"{"error":"not found"}"#.into())
}

#[test]
fn a_server_too_old_for_it_is_named_and_nothing_is_listed() {
    let _g = serial();
    let w = world();
    let wc = w.wc();
    let url = fake(|method, path, _| match (method, path) {
        ("GET", "/v1/ready") => (200, r#"{"status":"ready","features":["land-id"]}"#.into()),
        _ => not_found(),
    });
    let mut cmd = w.leep.cmd(&wc);
    let out = cmd
        .env("LEEP_SERVER", &url)
        .args(["branch", "--status"])
        .output()
        .unwrap();
    assert_eq!(out.status.code(), Some(1), "{}", stderr(&out));
    let e = stderr(&out);
    assert!(e.contains("too old for `leep branch --status`"), "{e}");
    assert!(e.contains("leep branch -d NAME"), "{e}");
    assert!(stdout(&out).is_empty());
}

#[test]
fn refs_the_time_limit_cut_are_asked_again_once_then_shown_not_checked() {
    let _g = serial();
    let w = world();
    let wc = w.wc();
    let head = w.head(&wc, "main");
    let posts = Arc::new(AtomicUsize::new(0));
    let seen = posts.clone();
    let url = fake(move |method, path, _| match (method, path) {
        ("GET", "/v1/ready") => (
            200,
            r#"{"status":"ready","features":["land-id","ref-status"]}"#.into(),
        ),
        ("GET", "/v1/refs") => (
            200,
            format!(r#"{{"refs":{{"main":"{head}","review/x":"{head}"}}}}"#),
        ),
        ("POST", "/v1/ref-status") => {
            seen.fetch_add(1, Ordering::SeqCst);
            (
                200,
                format!(
                    r#"{{"target":"main","head":"{head}","complete":false,
                    "copies_looked_up":true,"requests_read":true,
                    "refs":[{{"name":"review/x","head":null,
                    "held":{{"state":"not_checked"}}}}]}}"#
                ),
            )
        }
        _ => not_found(),
    });
    let mut cmd = w.leep.cmd(&wc);
    let out = cmd
        .env("LEEP_SERVER", &url)
        .args(["branch", "--status"])
        .output()
        .unwrap();
    assert_ok(&out, "branch --status against a server out of time");
    assert_eq!(posts.load(Ordering::SeqCst), 2, "asked once, then again");
    let text = stdout(&out);
    assert!(
        text.lines()
            .any(|l| l.starts_with("unchecked review/x") && l.contains("run again")),
        "{text}"
    );
    assert!(
        text.contains("The server ran out of time for 1 branch; run again."),
        "{text}"
    );
}
