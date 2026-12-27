//! `leep branch --status` against a real server (ADR 0153): each branch's
//! state, its words and its JSON; and against a server too old for it, and
//! one whose time limit cuts the answer, both stood in for by a fake.
#![cfg(unix)]

mod common;

use std::fs;
use std::io::{BufRead, BufReader, Read, Write};
use std::net::TcpListener;
use std::path::{Path, PathBuf};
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
    // In main's history with no commits of its own, as a branch just made
    // from main.
    assert!(
        line("review/old").starts_with("landed ")
            && line("review/old").contains("nothing that main lacks"),
        "{out}"
    );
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

    // From a working copy on a review ref the target is still main, and
    // the summary says what `-d` checks against from there.
    w.ok(&wc, &["switch", "review/open"]);
    let v = w.leep.json(&wc, &["branch", "--status"]);
    assert_eq!(v["target"], "main", "{v}");
    assert!(of_list_has(&v, "review/open"), "{v}");
    let out = w.ok(&wc, &["branch", "--status"]);
    assert!(
        out.contains(
            "`leep branch -d NAME` checks against review/open, the target of the \
             working copy it is run from, before it deletes."
        ),
        "{out}"
    );
    let out = w.ok(&wc, &["branch", "--status", "--target", "review/open"]);
    assert!(
        out.contains("`leep branch -d NAME` checks again before it deletes."),
        "{out}"
    );
}

fn of_list_has(v: &serde_json::Value, name: &str) -> bool {
    v["branches"]
        .as_array()
        .unwrap()
        .iter()
        .any(|x| x["name"] == name)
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

/// Runs `leep branch --status` (with `args`) against a fake server with
/// refs `main`, `review/a` and `review/b`, whose n-th `POST /v1/ref-status`
/// (from 0) is answered by `answer(n, body)`. Returns the output and the
/// bodies posted.
fn against_fake(
    args: &[&str],
    answer: impl Fn(usize, &str, &str) -> (u16, String) + Send + Sync + 'static,
) -> (std::process::Output, Vec<String>) {
    let _g = serial();
    let w = world();
    let wc = w.wc();
    let head = w.head(&wc, "main");
    let posts = Arc::new(std::sync::Mutex::new(Vec::<String>::new()));
    let seen = posts.clone();
    let h = head.clone();
    let url = fake(move |method, path, body| match (method, path) {
        ("GET", "/v1/ready") => (
            200,
            r#"{"status":"ready","features":["land-id","ref-status"]}"#.into(),
        ),
        ("GET", "/v1/refs") => (
            200,
            format!(r#"{{"refs":{{"main":"{h}","review/a":"{h}","review/b":"{h}"}}}}"#),
        ),
        ("POST", "/v1/ref-status") => {
            let mut seen = seen.lock().unwrap();
            seen.push(body.to_string());
            answer(seen.len() - 1, body, &h)
        }
        _ => not_found(),
    });
    let mut cmd = w.leep.cmd(&wc);
    let out = cmd
        .env("LEEP_SERVER", &url)
        .args(["branch", "--status"])
        .args(args)
        .output()
        .unwrap();
    let posts = posts.lock().unwrap().clone();
    (out, posts)
}

fn answer(head: &str, complete: bool, refs: &[String]) -> (u16, String) {
    answer_read(head, complete, true, refs)
}

fn answer_read(head: &str, complete: bool, read: bool, refs: &[String]) -> (u16, String) {
    (
        200,
        format!(
            r#"{{"target":"main","head":"{head}","complete":{complete},
            "copies_looked_up":true,"requests_read":{read},"refs":[{}]}}"#,
            refs.join(",")
        ),
    )
}

/// Cut in its state.
fn not_checked(name: &str) -> String {
    format!(r#"{{"name":"{name}","head":null,"held":{{"state":"not_checked"}},"cut":true}}"#)
}

/// Cut in its files.
fn files_cut(name: &str, head: &str) -> String {
    format!(
        r#"{{"name":"{name}","head":"{head}","held":{{"state":"not_known","ahead":1,
        "why":"nothing shows that it landed; files not compared within the time limit"}},
        "cut":true}}"#
    )
}

fn open(name: &str, head: &str) -> String {
    format!(
        r#"{{"name":"{name}","head":"{head}","held":{{"state":"not_known","ahead":1}},
        "files":{{"changed":1,"differ":1}}}}"#
    )
}

fn names(body: &str) -> Vec<String> {
    let v: serde_json::Value = serde_json::from_str(body).unwrap();
    serde_json::from_value(v["refs"].clone()).unwrap()
}

/// One ref cut in its state and one in its files are asked again, both
/// and only those, and the second answer makes the list complete.
#[test]
fn refs_the_time_limit_cut_are_asked_again_and_then_complete() {
    let (out, posts) = against_fake(&["--json"], |n, _, head| match n {
        0 => answer(
            head,
            false,
            &[not_checked("review/a"), files_cut("review/b", head)],
        ),
        _ => answer(
            head,
            true,
            &[open("review/a", head), open("review/b", head)],
        ),
    });
    assert_ok(&out, "branch --status --json against a server out of time");
    assert_eq!(posts.len(), 2, "asked once, then again: {posts:?}");
    assert_eq!(names(&posts[1]), ["review/a", "review/b"]);
    let v: serde_json::Value = serde_json::from_slice(&out.stdout).unwrap();
    assert_eq!(v["complete"], true, "{v}");
    assert_eq!(of_list(&v, "review/b")["files"]["differ"], 1, "{v}");
}

/// What the second ask still cuts shows as not checked, each kind with
/// its note, and the answer is not complete.
#[test]
fn refs_still_cut_are_shown_not_checked_with_their_notes() {
    let (out, posts) = against_fake(&[], |_, _, head| {
        answer(
            head,
            false,
            &[not_checked("review/a"), files_cut("review/b", head)],
        )
    });
    assert_ok(&out, "branch --status against a server out of time");
    assert_eq!(posts.len(), 2, "asked once, then again: {posts:?}");
    let text = stdout(&out);
    for name in ["review/a", "review/b"] {
        assert!(
            text.lines()
                .any(|l| l.starts_with(&format!("unchecked {name}"))),
            "{text}"
        );
    }
    assert!(text.contains("2 not checked."), "{text}");
    assert!(
        text.contains("The server ran out of time for 1 branch; run again."),
        "{text}"
    );
    assert!(
        text.contains("Files were not compared in time for 1 branch; run again."),
        "{text}"
    );
}

/// A second ask that fails keeps the first answer and says why.
#[test]
fn a_failed_second_ask_keeps_the_first_answer() {
    let (out, posts) = against_fake(&["--json"], |n, _, head| match n {
        0 => answer(
            head,
            false,
            &[not_checked("review/a"), open("review/b", head)],
        ),
        _ => (500, r#"{"error":"boom"}"#.into()),
    });
    assert_ok(&out, "branch --status --json, second ask failing");
    assert!(posts.len() >= 2, "{posts:?}");
    assert_eq!(names(&posts[1]), ["review/a"]);
    let v: serde_json::Value = serde_json::from_slice(&out.stdout).unwrap();
    assert_eq!(v["complete"], false, "{v}");
    assert_eq!(of_list(&v, "review/a")["held"]["state"], "not_checked");
    assert_eq!(of_list(&v, "review/b")["files"]["differ"], 1);
    let note = v["notes"][0].as_str().unwrap();
    assert!(
        note.starts_with("Asking again for the 1 branch the time limit cut failed"),
        "{note}"
    );
}

/// An answer that does not hold one entry per ref asked, in order, is the
/// server's fault: nothing is listed.
#[test]
fn an_answer_with_other_entries_is_a_server_error() {
    let (out, _) = against_fake(&[], |_, _, head| {
        answer(head, true, &[open("review/a", head)])
    });
    assert!(!out.status.success(), "{}", stdout(&out));
    let e = stderr(&out);
    assert!(
        e.contains("has 1 entry for the 2 refs asked") && e.contains("nothing was listed"),
        "{e}"
    );
    assert!(stdout(&out).is_empty());
    let (out, _) = against_fake(&[], |_, _, head| {
        answer(
            head,
            true,
            &[open("review/b", head), open("review/a", head)],
        )
    });
    assert!(!out.status.success(), "{}", stdout(&out));
    assert!(stdout(&out).is_empty());
}

/// A page whose requests were cut, and which had a cut entry too, stays
/// not complete after the second ask answers that entry in full: its
/// other branches' requests were never read.
#[test]
fn cut_requests_are_not_forgotten_beside_a_cut_entry() {
    let (out, posts) = against_fake(&["--json"], |n, _, head| match n {
        0 => answer_read(
            head,
            false,
            false,
            &[not_checked("review/a"), open("review/b", head)],
        ),
        _ => answer(head, true, &[open("review/a", head)]),
    });
    assert_ok(&out, "branch --status --json, requests cut");
    assert_eq!(posts.len(), 2, "{posts:?}");
    assert_eq!(names(&posts[1]), ["review/a"]);
    let v: serde_json::Value = serde_json::from_slice(&out.stdout).unwrap();
    assert_eq!(v["complete"], false, "{v}");
    assert_eq!(v["requests_read"], false, "{v}");
    assert_eq!(of_list(&v, "review/a")["held"]["state"], "not_known");
}
