//! `leep status` names the open notes on the changed files, from one
//! `GET /v1/notes` with every changed path, and shows nothing when the
//! server cannot say: offline, slow, or from before `path` could repeat.

mod common;

use std::path::Path;
use std::process::{Command, Output};
use std::time::{Duration, Instant};

use common::Mock;
use leep_core::api::AddNoteRequest;
use leep_core::FileKind;

struct Leep {
    cache: tempfile::TempDir,
}

impl Leep {
    fn new() -> Leep {
        Leep {
            cache: tempfile::tempdir().unwrap(),
        }
    }

    fn run(&self, dir: &Path, args: &[&str]) -> Output {
        let mut c = Command::new(env!("CARGO_BIN_EXE_leep"));
        for (k, _) in std::env::vars() {
            if k.starts_with("LEEP_") {
                c.env_remove(k);
            }
        }
        c.current_dir(dir)
            .env("LEEP_CACHE_DIR", self.cache.path())
            .env("LEEP_AUTHOR", "tester")
            .env("NO_COLOR", "1")
            .args(args)
            .output()
            .unwrap()
    }

    fn ok(&self, dir: &Path, args: &[&str]) -> String {
        let out = self.run(dir, args);
        assert!(
            out.status.success(),
            "{args:?}: {}",
            String::from_utf8_lossy(&out.stderr)
        );
        String::from_utf8_lossy(&out.stdout).into_owned()
    }

    fn json(&self, dir: &Path, args: &[&str]) -> serde_json::Value {
        let mut all = vec!["--json"];
        all.extend_from_slice(args);
        serde_json::from_str(&self.ok(dir, &all)).unwrap()
    }
}

fn note(path: &str, title: &str) -> AddNoteRequest {
    serde_json::from_value(serde_json::json!({
        "kind": "gotcha",
        "anchor": { "type": "path", "value": path },
        "title": title,
    }))
    .unwrap()
}

/// A working copy of `src/a.rs`, `src/b.rs` and `docs/c.md`, with notes on
/// `src/a.rs`, on the directory `src`, and on `docs/c.md`.
fn setup(leep: &Leep, mock: &Mock) -> tempfile::TempDir {
    let files = [
        ("src/a.rs", "a\n", FileKind::Regular),
        ("src/b.rs", "b\n", FileKind::Regular),
        ("docs/c.md", "c\n", FileKind::Regular),
    ];
    mock.seed(None, &files, &[]);
    let wc = tempfile::tempdir().unwrap();
    leep.ok(wc.path(), &["--server", &mock.url, "init", "."]);
    let mut d = mock.data.lock().unwrap();
    d.notes.push(note("src/a.rs", "secret title one"));
    d.notes.push(note("src", "secret title two"));
    d.notes.push(note("docs/c.md", "secret title three"));
    wc
}

fn note_calls(mock: &Mock) -> Vec<Vec<(String, String)>> {
    mock.data.lock().unwrap().note_query_pairs.clone()
}

#[test]
fn status_counts_the_notes_on_changed_files() {
    let leep = Leep::new();
    let mock = Mock::start();
    let wc = setup(&leep, &mock);
    // Clean: nothing to ask about.
    let st = leep.json(wc.path(), &["status"]);
    assert!(st.get("notes").is_none(), "{st}");
    assert!(note_calls(&mock).is_empty());

    std::fs::write(wc.path().join("src/a.rs"), "a2\n").unwrap();
    std::fs::write(wc.path().join("src/b.rs"), "b2\n").unwrap();
    let st = leep.json(wc.path(), &["status"]);
    let notes = st["notes"].as_array().expect("notes");
    let got: Vec<(u64, &str)> = notes
        .iter()
        .map(|n| (n["id"].as_u64().unwrap(), n["path"].as_str().unwrap()))
        .collect();
    assert_eq!(got, [(1, "src/a.rs"), (2, "src")], "{st}");
    for n in notes {
        assert_eq!(n["kind"], "gotcha");
        assert_eq!(n["trust"], "agent");
        assert_eq!(n["endorsed"], false);
        assert!(n.get("stale").is_some(), "{n}");
    }
    assert!(!st.to_string().contains("secret title"), "{st}");
    // One request, every changed path, judged at the base.
    let calls = note_calls(&mock);
    assert_eq!(calls.len(), 1);
    let base = st["base"].as_str().unwrap().to_string();
    let mut sent = calls[0].clone();
    sent.sort();
    let want = [
        ("limit", "100"),
        ("path", "src/a.rs"),
        ("path", "src/b.rs"),
        ("ref", base.as_str()),
    ]
    .map(|(k, v)| (k.to_string(), v.to_string()));
    assert_eq!(sent, want);

    let out = leep.ok(wc.path(), &["status"]);
    assert!(
        out.contains("2 notes on changed files: leep note list src/a.rs"),
        "{out}"
    );
    assert!(!out.contains("secret title"), "{out}");

    // Notes on files of more than one change are named together.
    std::fs::write(wc.path().join("docs/c.md"), "c2\n").unwrap();
    let out = leep.ok(wc.path(), &["status"]);
    assert!(
        out.contains("3 notes on changed files (docs/c.md, src/a.rs): leep note list PATH"),
        "{out}"
    );
}

/// A server from before repeated `path` refuses two or more (400): status
/// shows nothing rather than the notes on the first path. One changed
/// file it answers as ever.
#[test]
fn status_shows_no_notes_from_an_older_server_asked_about_two_paths() {
    let leep = Leep::new();
    let mock = Mock::start();
    let wc = setup(&leep, &mock);
    mock.data.lock().unwrap().notes_one_path = true;
    std::fs::write(wc.path().join("src/a.rs"), "a2\n").unwrap();
    let st = leep.json(wc.path(), &["status"]);
    assert_eq!(st["notes"].as_array().map(Vec::len), Some(2), "{st}");
    std::fs::write(wc.path().join("src/b.rs"), "b2\n").unwrap();
    let st = leep.json(wc.path(), &["status"]);
    assert!(st.get("notes").is_none(), "{st}");
    assert_eq!(st["changes"].as_array().map(Vec::len), Some(2), "{st}");
    let out = leep.ok(wc.path(), &["status"]);
    assert!(!out.contains("notes on changed files"), "{out}");
}

/// A server slower than 2 s costs status those 2 s and nothing else: one
/// request, given up on at the bound, and no line.
#[test]
fn status_does_not_wait_long_for_notes() {
    let leep = Leep::new();
    let mock = Mock::start();
    let wc = setup(&leep, &mock);
    mock.data.lock().unwrap().notes_delay = Some(Duration::from_secs(20));
    std::fs::write(wc.path().join("src/a.rs"), "a2\n").unwrap();
    let start = Instant::now();
    let out = leep.ok(wc.path(), &["status"]);
    let took = start.elapsed();
    assert!(
        took >= Duration::from_secs(2) && took < Duration::from_secs(8),
        "{took:?}"
    );
    assert_eq!(note_calls(&mock).len(), 1);
    assert!(out.contains("M src/a.rs"), "{out}");
    assert!(!out.contains("notes on changed files"), "{out}");
}

/// With the server unreachable status still answers, quickly, with no line.
#[test]
fn status_shows_no_notes_when_the_server_is_unreachable() {
    let leep = Leep::new();
    let mock = Mock::start();
    let wc = setup(&leep, &mock);
    std::fs::write(wc.path().join("src/a.rs"), "a2\n").unwrap();
    let closed = {
        let l = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        l.local_addr().unwrap().port()
    };
    let cfg = wc.path().join(".leep/config.json");
    let mut c: serde_json::Value = serde_json::from_slice(&std::fs::read(&cfg).unwrap()).unwrap();
    c["server"] = format!("http://127.0.0.1:{closed}").into();
    std::fs::write(&cfg, serde_json::to_vec(&c).unwrap()).unwrap();
    let start = Instant::now();
    let out = leep.ok(wc.path(), &["status"]);
    assert!(
        start.elapsed() < Duration::from_secs(5),
        "{:?}",
        start.elapsed()
    );
    assert!(out.contains("M src/a.rs"), "{out}");
    assert!(!out.contains("notes on"), "{out}");
    assert!(note_calls(&mock).is_empty());
}

/// Past three files the line counts the rest; a name a shell would split
/// or expand is quoted in the hint.
#[test]
fn status_names_three_files_and_quotes_odd_names() {
    let leep = Leep::new();
    let mock = Mock::start();
    let names = ["a.rs", "b.rs", "c.rs", "d.rs", "e.rs"];
    let mut files: Vec<(&str, &str, FileKind)> = names
        .iter()
        .map(|n| (*n, "x\n", FileKind::Regular))
        .collect();
    files.push(("my file.rs", "x\n", FileKind::Regular));
    files.push(("$(touch pwned).rs", "x\n", FileKind::Regular));
    mock.seed(None, &files, &[]);
    let wc = tempfile::tempdir().unwrap();
    leep.ok(wc.path(), &["--server", &mock.url, "init", "."]);
    {
        let mut d = mock.data.lock().unwrap();
        for n in names {
            d.notes.push(note(n, "t"));
        }
    }
    for n in names {
        std::fs::write(wc.path().join(n), "y\n").unwrap();
    }
    let out = leep.ok(wc.path(), &["status"]);
    assert!(
        out.contains("5 notes on changed files (a.rs, b.rs, c.rs and 2 more): leep note list PATH"),
        "{out}"
    );

    for odd in ["my file.rs", "$(touch pwned).rs"] {
        let mock = Mock::start();
        mock.seed(None, &files, &[]);
        let wc = tempfile::tempdir().unwrap();
        leep.ok(wc.path(), &["--server", &mock.url, "init", "."]);
        mock.data.lock().unwrap().notes.push(note(odd, "t"));
        std::fs::write(wc.path().join(odd), "y\n").unwrap();
        let out = leep.ok(wc.path(), &["status"]);
        assert!(
            out.contains(&format!("1 note on changed files: leep note list '{odd}'")),
            "{out}"
        );
        assert!(!wc.path().join("pwned").exists());
    }
}

/// A private checkout's status asks for no notes: the request would name
/// its changed files to the server. Unmarked again, it asks.
#[test]
fn status_in_a_private_checkout_asks_for_no_notes() {
    let leep = Leep::new();
    let mock = Mock::start();
    let wc = setup(&leep, &mock);
    std::fs::write(wc.path().join("src/a.rs"), "a2\n").unwrap();
    leep.ok(wc.path(), &["private", "on", "--note", "embargo"]);
    let out = leep.ok(wc.path(), &["status"]);
    assert!(out.contains("M src/a.rs"), "{out}");
    assert!(!out.contains("notes on changed files"), "{out}");
    let st = leep.json(wc.path(), &["status"]);
    assert!(st.get("notes").is_none(), "{st}");
    assert!(st.get("private").is_some(), "{st}");
    assert!(note_calls(&mock).is_empty(), "{:?}", note_calls(&mock));

    leep.ok(wc.path(), &["private", "off"]);
    let out = leep.ok(wc.path(), &["status"]);
    assert!(out.contains("notes on changed files"), "{out}");
    assert_eq!(note_calls(&mock).len(), 1);
}
