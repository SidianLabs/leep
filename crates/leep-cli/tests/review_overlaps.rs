//! Open review refs that change the same files (ADR 0140), on the client:
//! `leep status` on a review ref lists them when the server said it can,
//! and asks nothing otherwise; a land prints their notices as a line of
//! their own.

mod common;

use std::path::Path;
use std::process::{Command, Output};

use common::Mock;
use leep_core::api::Notice;
use leep_core::FileKind;

const REG: FileKind = FileKind::Regular;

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

    fn ok(&self, dir: &Path, args: &[&str]) -> Output {
        let out = self.run(dir, args);
        assert!(
            out.status.success(),
            "{args:?}: {}",
            String::from_utf8_lossy(&out.stderr)
        );
        out
    }
}

fn overlap(other: &str, who: &str, paths: &[&str]) -> Notice {
    serde_json::from_value(serde_json::json!({
        "level": "review_ref",
        "principal": who,
        "untrusted": { "title": other, "path": paths[0], "paths": paths },
    }))
    .unwrap()
}

fn stdout(o: &Output) -> String {
    String::from_utf8_lossy(&o.stdout).into_owned()
}

fn stderr(o: &Output) -> String {
    String::from_utf8_lossy(&o.stderr).into_owned()
}

/// A working copy on `target` with one commit of its own on the mock's
/// `main`.
fn on(leep: &Leep, mock: &Mock, target: &str) -> tempfile::TempDir {
    mock.seed(None, &[("a.txt", "a\n", REG), ("b.txt", "b\n", REG)], &[]);
    let wc = tempfile::tempdir().unwrap();
    leep.ok(wc.path(), &["--server", &mock.url, "init", "."]);
    if target != "main" {
        leep.ok(wc.path(), &["switch", "-c", target]);
    }
    std::fs::write(wc.path().join("a.txt"), "mine\n").unwrap();
    leep.ok(wc.path(), &["commit", "-m", "mine"]);
    wc
}

fn asked(mock: &Mock) -> usize {
    let d = mock.data.lock().unwrap();
    d.requests
        .iter()
        .filter(|r| r.ends_with("/overlaps"))
        .count()
}

#[test]
fn status_on_a_review_ref_lists_the_other_refs_on_its_files() {
    let leep = Leep::new();
    let mock = Mock::start();
    {
        let mut d = mock.data.lock().unwrap();
        d.feature_headers = true;
        d.review_overlaps = Some(vec![overlap("review/one", "bea", &["a.txt", "b.txt"])]);
    }
    let wc = on(&leep, &mock, "review/x");
    let out = stdout(&leep.ok(wc.path(), &["status"]));
    assert!(
        out.contains(
            "notice: [review_ref] \"review/one\", last moved by \"bea\" also changes your \
             \"a.txt\", \"b.txt\""
        ),
        "{out}"
    );
    let json: serde_json::Value =
        serde_json::from_slice(&leep.ok(wc.path(), &["--json", "status"]).stdout).unwrap();
    let listed = json["review_overlaps"].as_array().expect("listed");
    assert_eq!(listed.len(), 1);
    assert_eq!(listed[0]["untrusted"]["title"], "review/one");
}

/// Outside a review ref, against a server without the feature, and
/// offline, `status` sends no overlap request and prints what it always
/// did.
#[test]
fn status_asks_nothing_where_it_cannot_help() {
    // On main, with a server that could answer.
    let leep = Leep::new();
    let mock = Mock::start();
    {
        let mut d = mock.data.lock().unwrap();
        d.feature_headers = true;
        d.review_overlaps = Some(vec![overlap("review/one", "bea", &["a.txt"])]);
    }
    let wc = on(&leep, &mock, "main");
    let out = stdout(&leep.ok(wc.path(), &["status"]));
    assert!(!out.contains("review_ref"), "{out}");
    let json: serde_json::Value =
        serde_json::from_slice(&leep.ok(wc.path(), &["--json", "status"]).stdout).unwrap();
    assert!(json.get("review_overlaps").is_none(), "{json}");
    assert_eq!(asked(&mock), 0);

    // On a review ref, with a server that does not name the feature.
    let leep = Leep::new();
    let mock = Mock::start();
    mock.data.lock().unwrap().feature_headers = true;
    let wc = on(&leep, &mock, "review/x");
    let before = stdout(&leep.ok(wc.path(), &["status"]));
    assert!(!before.contains("review_ref"), "{before}");
    assert_eq!(asked(&mock), 0);

    // Offline: nothing listens, and status still answers.
    let offline = leep.ok(wc.path(), &["--server", "http://127.0.0.1:9", "status"]);
    assert!(!stdout(&offline).contains("review_ref"));
    assert_eq!(asked(&mock), 0);
}

/// A land's `review_ref` notices print as their own line, one per ref,
/// even when two refs share the first path; another agent's ref name is
/// escaped.
#[test]
fn a_land_prints_each_other_ref_on_its_own_line() {
    let leep = Leep::new();
    let mock = Mock::start();
    let wc = on(&leep, &mock, "review/x");
    let notices = vec![
        overlap("review/one", "bea", &["a.txt"]),
        overlap("review/t\u{1b}[31mwo", "cy", &["a.txt", "b.txt"]),
    ];
    mock.data.lock().unwrap().land_extra = Some(serde_json::json!({ "notices": notices }));
    let out = leep.ok(wc.path(), &["land"]);
    let err = stderr(&out);
    assert!(
        err.contains("notice: [review_ref] \"review/one\", last moved by \"bea\" also changes your \"a.txt\""),
        "{err}"
    );
    assert!(
        err.contains("\"review/t\\u{1b}[31mwo\", last moved by \"cy\" also changes your \"a.txt\", \"b.txt\""),
        "{err}"
    );
    assert!(!err.contains('\u{1b}'), "{err:?}");
}
