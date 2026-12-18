//! `leep private`: in a checkout marked private, every command that writes
//! to the server refuses before it connects; reads still work; `status`
//! shows the mark.

mod common;

use std::net::TcpListener;
use std::process::{Command, Output};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::Arc;

use common::Mock;
use leep_core::FileKind;
use serde_json::Value;

struct Wc {
    mock: Mock,
    cache: tempfile::TempDir,
    dir: tempfile::TempDir,
}

impl Wc {
    fn new() -> Wc {
        let mock = Mock::start();
        mock.seed(None, &[("a.txt", "a\n", FileKind::Regular)], &[]);
        let wc = Wc {
            mock,
            cache: tempfile::tempdir().unwrap(),
            dir: tempfile::tempdir().unwrap(),
        };
        ok(&wc.run(&["init"]));
        wc
    }

    fn run_at(&self, server: &str, args: &[&str]) -> Output {
        let mut c = Command::new(env!("CARGO_BIN_EXE_leep"));
        for (k, _) in std::env::vars() {
            if k.starts_with("LEEP_") {
                c.env_remove(k);
            }
        }
        c.current_dir(self.dir.path())
            .env("LEEP_CACHE_DIR", self.cache.path())
            .arg("--server")
            .arg(server)
            .args(args)
            .output()
            .unwrap()
    }

    fn run(&self, args: &[&str]) -> Output {
        self.run_at(&self.mock.url, args)
    }

    fn json(&self, args: &[&str]) -> Value {
        let mut all = vec!["--json"];
        all.extend_from_slice(args);
        serde_json::from_str(&ok(&self.run(&all))).expect("json output")
    }
}

fn ok(out: &Output) -> String {
    assert!(
        out.status.success(),
        "exit {:?}\nstdout: {}\nstderr: {}",
        out.status.code(),
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    );
    String::from_utf8_lossy(&out.stdout).into_owned()
}

/// A server that only counts the connections made to it.
fn counting_server() -> (String, Arc<AtomicUsize>) {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let url = format!("http://{}", listener.local_addr().unwrap());
    let count = Arc::new(AtomicUsize::new(0));
    let seen = count.clone();
    std::thread::spawn(move || {
        for conn in listener.incoming() {
            seen.fetch_add(1, Ordering::SeqCst);
            drop(conn);
        }
    });
    (url, count)
}

/// Every command that can write, with the name its refusal gives. Each
/// parses: a usage error would not name the checkout.
const WRITES: &[(&[&str], &str)] = &[
    (&["commit", "-m", "x"], "commit"),
    (&["amend", "-m", "x"], "amend"),
    (&["stash"], "stash"),
    (&["stash", "push"], "stash"),
    (&["stash", "apply"], "stash apply"),
    (&["stash", "pop"], "stash pop"),
    (&["merge", "main"], "merge"),
    (&["rebase", "main"], "rebase"),
    (&["cherry-pick", "main"], "cherry-pick"),
    (&["revert", "main"], "revert"),
    (&["land", "--ref", "main"], "land"),
    (&["land", "--squash", "--ref", "main", "-m", "x"], "land"),
    (&["sync"], "sync"),
    (&["branch", "b"], "branch"),
    (&["branch", "-D", "b"], "branch"),
    (&["switch", "-c", "b"], "switch -c"),
    (&["tag", "t"], "tag"),
    (&["tag", "-d", "t"], "tag"),
    (&["undo", "main"], "undo"),
    (&["review", "approve", "main"], "review approve"),
    (&["review", "reject", "main", "-m", "x"], "review reject"),
    (&["review", "withdraw", "main"], "review withdraw"),
    (&["review", "request", "main"], "review request"),
    (&["review", "cancel", "1"], "review cancel"),
    (&["checks", "post", "main", "test", "pass"], "checks post"),
    (&["session", "start", "-t", "x"], "session start"),
    (&["session", "update", "-t", "x"], "session update"),
    (&["session", "end"], "session end"),
    (&["note", "add", "a.txt", "-t", "x"], "note add"),
    (&["note", "retract", "1"], "note retract"),
    (&["note", "report", "1"], "note report"),
    (&["note", "endorse", "1"], "note endorse"),
    (&["work", "start", "-t", "x"], "work start"),
    (&["agent", "spawn", "w1"], "agent spawn"),
    (&["agent", "revoke", "w1"], "agent revoke"),
    (&["auth", "login"], "auth login"),
    (&["auth", "agent", "w1"], "auth agent"),
];

#[test]
fn every_write_refuses_before_it_connects() {
    let wc = Wc::new();
    ok(&wc.run(&["private", "on"]));
    let (url, connections) = counting_server();
    let mut wrong = Vec::new();
    for (args, what) in WRITES {
        let out = wc.run_at(&url, args);
        let err = String::from_utf8_lossy(&out.stderr);
        if out.status.success()
            || !err.contains("this checkout is private")
            || !err.contains(&format!("`leep {what}`"))
            || !err.contains("leep private off")
        {
            wrong.push(format!("{args:?}: {err}"));
        }
        assert_eq!(connections.load(Ordering::SeqCst), 0, "{args:?} connected");
    }
    assert!(wrong.is_empty(), "{}", wrong.join("\n"));
}

#[test]
fn reads_still_work_and_the_mark_clears() {
    let wc = Wc::new();
    ok(&wc.run(&["private", "on", "--note", "until the release"]));
    std::fs::write(wc.dir.path().join("a.txt"), "b\n").unwrap();
    for args in [&["log"][..], &["diff"], &["search", "a"], &["refs"]] {
        let out = wc.run(args);
        assert!(
            out.status.success(),
            "{args:?}: {}",
            String::from_utf8_lossy(&out.stderr)
        );
    }
    let text = ok(&wc.run(&["status"]));
    assert!(text.starts_with("private (until the release):"), "{text}");
    assert!(wc.mock.data.lock().unwrap().puts.is_empty());

    ok(&wc.run(&["private", "off"]));
    let text = ok(&wc.run(&["status"]));
    assert!(!text.contains("private"), "{text}");
    ok(&wc.run(&["commit", "-m", "now public"]));
    assert!(!wc.mock.data.lock().unwrap().puts.is_empty());
}

#[test]
fn the_json_shapes() {
    let wc = Wc::new();
    assert_eq!(
        wc.json(&["private"]),
        serde_json::json!({ "private": false })
    );
    assert!(wc.json(&["status"]).get("private").is_none());

    let set = wc.json(&["private", "on", "--note", "n"]);
    assert_eq!(set["private"], true);
    assert_eq!(set["note"], "n");
    assert!(set["since"].as_i64().unwrap() > 0);
    assert_eq!(wc.json(&["private"]), set);
    let status = wc.json(&["status"]);
    assert_eq!(status["private"]["note"], "n");
    assert_eq!(status["private"]["since"], set["since"]);

    // Without a note there is no `note` key.
    let bare = wc.json(&["private", "on"]);
    assert!(bare.get("note").is_none(), "{bare}");

    assert_eq!(
        wc.json(&["private", "off"]),
        serde_json::json!({ "private": false })
    );
}

/// A mark that cannot be read keeps the checkout private, and `off` still
/// clears it.
#[test]
fn an_unreadable_mark_still_guards() {
    let wc = Wc::new();
    std::fs::write(wc.dir.path().join(".leep/private.json"), "not json").unwrap();
    let (url, connections) = counting_server();
    let out = wc.run_at(&url, &["commit", "-m", "x"]);
    assert!(!out.status.success());
    assert_eq!(connections.load(Ordering::SeqCst), 0);
    ok(&wc.run(&["private", "off"]));
    assert!(!wc.dir.path().join(".leep/private.json").exists());
}

/// From a subdirectory too.
#[test]
fn a_subdirectory_is_guarded() {
    let wc = Wc::new();
    ok(&wc.run(&["private", "on"]));
    let sub = wc.dir.path().join("sub");
    std::fs::create_dir(&sub).unwrap();
    let (url, connections) = counting_server();
    let out = Command::new(env!("CARGO_BIN_EXE_leep"))
        .current_dir(&sub)
        .env("LEEP_CACHE_DIR", wc.cache.path())
        .env_remove("LEEP_TOKEN")
        .args(["--server", &url, "commit", "-m", "x"])
        .output()
        .unwrap();
    assert!(!out.status.success());
    assert!(String::from_utf8_lossy(&out.stderr).contains("this checkout is private"));
    assert_eq!(connections.load(Ordering::SeqCst), 0);
}
