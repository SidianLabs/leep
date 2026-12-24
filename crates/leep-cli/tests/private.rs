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
    let at = set["path"].as_str().unwrap();
    assert!(at.ends_with("private.json"), "{at}");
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

/// A mark that cannot be read keeps the checkout private, `status` shows
/// it as set and unreadable, and `off` still clears it, even with the
/// checkout's own state unreadable.
#[test]
fn an_unreadable_mark_still_guards() {
    let wc = Wc::new();
    let mark = wc.dir.path().join(".leep/private.json");
    std::fs::write(&mark, "not json").unwrap();
    let (url, connections) = counting_server();
    let out = wc.run_at(&url, &["commit", "-m", "x"]);
    assert!(!out.status.success());
    assert_eq!(connections.load(Ordering::SeqCst), 0);
    let text = ok(&wc.run(&["status"]));
    assert!(
        text.starts_with("private (the mark cannot be read:"),
        "{text}"
    );
    let status = wc.json(&["status"]);
    assert!(status["private"]["unreadable"].is_string(), "{status}");
    assert_eq!(wc.json(&["private"])["private"], true);

    std::fs::write(wc.dir.path().join(".leep/state.json"), "broken").unwrap();
    ok(&wc.run(&["private", "off"]));
    assert!(!mark.exists());
}

/// A dangling link where the mark goes is a mark.
#[cfg(unix)]
#[test]
fn a_dangling_link_is_a_mark() {
    let wc = Wc::new();
    std::os::unix::fs::symlink(
        "/nonexistent/leep-mark",
        wc.dir.path().join(".leep/private.json"),
    )
    .unwrap();
    let (url, connections) = counting_server();
    let out = wc.run_at(&url, &["commit", "-m", "x"]);
    assert!(!out.status.success());
    assert!(String::from_utf8_lossy(&out.stderr).contains("this checkout is private"));
    assert_eq!(connections.load(Ordering::SeqCst), 0);
    ok(&wc.run(&["private", "off"]));
    assert!(std::fs::symlink_metadata(wc.dir.path().join(".leep/private.json")).is_err());
}

/// A `.leep` made inside a marked checkout does not lift the mark, and the
/// refusal names where the mark is.
#[test]
fn a_nested_leep_directory_is_still_guarded() {
    let wc = Wc::new();
    ok(&wc.run(&["private", "on"]));
    let sub = wc.dir.path().join("sub");
    std::fs::create_dir_all(sub.join(".leep")).unwrap();
    let (url, connections) = counting_server();
    let out = Command::new(env!("CARGO_BIN_EXE_leep"))
        .current_dir(&sub)
        .env("LEEP_CACHE_DIR", wc.cache.path())
        .env_remove("LEEP_TOKEN")
        .args(["--server", &url, "commit", "-m", "x"])
        .output()
        .unwrap();
    let err = String::from_utf8_lossy(&out.stderr);
    assert!(!out.status.success());
    let outer = std::fs::canonicalize(wc.dir.path()).unwrap();
    let named = err.contains(&wc.dir.path().display().to_string())
        || err.contains(&outer.display().to_string());
    assert!(named, "{err}");
    assert_eq!(connections.load(Ordering::SeqCst), 0);
}

/// Each answer names the directory; `off` in a nested checkout says when a
/// mark further up still guards.
#[test]
fn off_says_when_an_outer_mark_still_guards() {
    let wc = Wc::new();
    ok(&wc.run(&["private", "on"]));
    let sub = wc.dir.path().join("sub");
    std::fs::create_dir_all(sub.join(".leep")).unwrap();
    let run = |args: &[&str]| {
        let out = Command::new(env!("CARGO_BIN_EXE_leep"))
            .current_dir(&sub)
            .env("LEEP_CACHE_DIR", wc.cache.path())
            .args(args)
            .output()
            .unwrap();
        ok(&out)
    };
    let on = run(&["private", "on"]);
    assert!(on.contains("sub") && on.contains("private"), "{on}");
    let off = run(&["private", "off"]);
    assert!(off.contains("removed the mark at"), "{off}");
    assert!(off.contains("still private"), "{off}");
    let off = run(&["private", "off"]);
    assert!(off.contains("removed the mark at"), "{off}");
    assert!(off.contains("no longer private"), "{off}");
}

/// Every request leaves through the guarded sends in `Client`: a request
/// sent another way would skip the check for a private checkout. A new one
/// must be routed through `Client::send` or `Client::send_once`, or, for a
/// client of its own, call `private::check_request` and be counted here.
#[test]
fn no_request_skips_the_private_check() {
    let allowed: &[(&str, &str, usize)] = &[
        // `send`, `send_once` and `probe_changeset` (`leep config
        // server`), each after `guard`.
        ("client.rs", ".execute(", 3),
        // GitHub's device flow and the two Leep writes, which call
        // `check_request` first, and `GET /v1/auth/config`.
        ("auth_device.rs", ".send()", 5),
        // Release downloads, reads only.
        ("upgrade.rs", ".send()", 1),
    ];
    let mut found = Vec::new();
    let mut dirs = vec![std::path::PathBuf::from(concat!(
        env!("CARGO_MANIFEST_DIR"),
        "/src"
    ))];
    while let Some(d) = dirs.pop() {
        for e in std::fs::read_dir(&d).unwrap() {
            let p = e.unwrap().path();
            if p.is_dir() {
                dirs.push(p);
                continue;
            }
            let text = std::fs::read_to_string(&p).unwrap();
            let name = p.file_name().unwrap().to_string_lossy().into_owned();
            for pat in [".send()", ".execute("] {
                let n = text.matches(pat).count();
                if n > 0 {
                    found.push((name.clone(), pat, n));
                }
            }
        }
    }
    found.sort();
    let mut want: Vec<(String, &str, usize)> = allowed
        .iter()
        .map(|(f, p, n)| (f.to_string(), *p, *n))
        .collect();
    want.sort();
    assert_eq!(found, want);
    let auth = std::fs::read_to_string(concat!(
        env!("CARGO_MANIFEST_DIR"),
        "/src/commands/auth_device.rs"
    ))
    .unwrap();
    for endpoint in ["/v1/auth/github", "/v1/auth/agent"] {
        assert!(
            auth.contains(&format!(
                "check_request(&reqwest::Method::POST, &url, \"{endpoint}\")"
            )),
            "{endpoint}"
        );
    }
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
