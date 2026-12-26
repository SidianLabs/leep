//! Every exit 5 answer with `--json`, a stop and an error alike, says in
//! `conflicted_count` how many paths the working copy records as in
//! conflict after the command (docs/CLI.md, "Exit 5 in JSON"); absent where
//! the state could not be read. Runs the `leep` binary against the mock
//! server.

mod common;

use std::path::Path;
use std::process::{Command, Output};
use std::time::Duration;

use common::Mock;
use leep_core::FileKind;
use serde_json::Value;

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
            .env("LEEP_LOCK_WAIT", "0")
            .env("NO_COLOR", "1")
            .args(args)
            .output()
            .unwrap()
    }

    fn ok(&self, dir: &Path, args: &[&str]) -> String {
        let out = self.run(dir, args);
        assert!(out.status.success(), "{args:?}: {}", text(&out.stderr));
        text(&out.stdout)
    }

    /// `args` with `--json`: exit 5 and its answer.
    fn stopped(&self, dir: &Path, args: &[&str]) -> Value {
        self.stopped_text(dir, args).0
    }

    /// [`Leep::stopped`] with the answer's text as printed.
    fn stopped_text(&self, dir: &Path, args: &[&str]) -> (Value, String) {
        let mut all = vec!["--json"];
        all.extend(args);
        let out = self.run(dir, &all);
        assert_eq!(
            out.status.code(),
            Some(5),
            "{args:?}: {}{}",
            text(&out.stdout),
            text(&out.stderr)
        );
        let v = serde_json::from_slice(&out.stdout)
            .unwrap_or_else(|e| panic!("{args:?}: not JSON ({e}): {}", text(&out.stdout)));
        (v, text(&out.stdout))
    }
}

fn text(b: &[u8]) -> String {
    String::from_utf8_lossy(b).into_owned()
}

fn init(leep: &Leep, mock: &Mock) -> tempfile::TempDir {
    let wc = tempfile::tempdir().unwrap();
    leep.ok(wc.path(), &["--server", &mock.url, "init", "."]);
    wc
}

/// A working copy whose `leep merge main` stopped on a conflict in a.txt,
/// with the stop's answer.
fn stopped_merge(leep: &Leep, mock: &Mock) -> (tempfile::TempDir, Value, String) {
    mock.seed(
        None,
        &[("a.txt", "base\n", REG), ("b.txt", "b\n", REG)],
        &[],
    );
    let (a, b) = (init(leep, mock), init(leep, mock));
    std::fs::write(a.path().join("a.txt"), "from a\n").unwrap();
    std::fs::write(b.path().join("a.txt"), "from b\n").unwrap();
    leep.ok(a.path(), &["commit", "-m", "a"]);
    leep.ok(a.path(), &["land"]);
    leep.ok(b.path(), &["commit", "-m", "b"]);
    let (v, printed) = leep.stopped_text(b.path(), &["merge", "main"]);
    (b, v, printed)
}

#[test]
fn a_stopped_merge_says_one_path_is_left() {
    let leep = Leep::new();
    let mock = Mock::start();
    let (_wc, v, printed) = stopped_merge(&leep, &mock);
    assert_eq!(v["status"], "conflicts", "{v}");
    assert_eq!(v["conflicted_count"], 1, "{v}");
    // The field comes last, after the answer's own.
    assert!(
        printed.ends_with(",\n  \"conflicted_count\": 1\n}\n"),
        "{printed}"
    );
}

#[test]
fn a_commit_refused_for_unresolved_paths_counts_them() {
    let leep = Leep::new();
    let mock = Mock::start();
    let (wc, _, _) = stopped_merge(&leep, &mock);
    let v = leep.stopped(wc.path(), &["commit", "-m", "too soon"]);
    assert_eq!(v["error"]["code"], "conflict", "{v}");
    assert_eq!(v["error"]["conflicted_count"], 1, "{v}");
    assert!(v.get("conflicted_count").is_none(), "{v}");
}

#[test]
fn a_refused_squash_in_a_clean_copy_says_nothing_is_left() {
    let leep = Leep::new();
    let mock = Mock::start();
    mock.data.lock().unwrap().land_ids = true;
    mock.seed(None, &[("a.txt", "a\n", REG)], &[]);
    let wc = init(&leep, &mock);
    leep.ok(wc.path(), &["switch", "-c", "review/x"]);
    std::fs::write(wc.path().join("a.txt"), "a2\n").unwrap();
    leep.ok(wc.path(), &["commit", "-m", "one"]);
    leep.ok(wc.path(), &["land"]);
    let main = mock.data.lock().unwrap().refs["main"];
    mock.seed(Some(main), &[("a.txt", "theirs\n", REG)], &[]);
    let v = leep.stopped(
        wc.path(),
        &["land", "--squash", "--ref", "main", "-m", "x: all"],
    );
    assert_eq!(v["error"]["code"], "conflict", "{v}");
    assert!(
        v["error"]["message"]
            .as_str()
            .unwrap()
            .contains("nothing landed"),
        "{v}"
    );
    assert_eq!(v["error"]["conflicted_count"], 0, "{v}");
}

#[test]
fn with_the_lock_held_elsewhere_it_is_left_out() {
    let leep = Leep::new();
    let mock = Mock::start();
    let (wc, _, _) = stopped_merge(&leep, &mock);
    let root = std::fs::canonicalize(wc.path()).unwrap();
    let held = leep_cli::wc_lock::take(
        &root,
        leep_cli::wc_lock::Mode::Exclusive,
        "test",
        Duration::ZERO,
    )
    .unwrap();
    assert!(held.is_held(), "this file system has no locks");
    let v = leep.stopped(wc.path(), &["commit", "-m", "while held"]);
    assert_eq!(v["error"]["code"], "conflict", "{v}");
    assert!(
        v["error"]["message"]
            .as_str()
            .unwrap()
            .contains("in use by another leep"),
        "{v}"
    );
    assert!(v["error"].get("conflicted_count").is_none(), "{v}");
    drop(held);
    let v = leep.stopped(wc.path(), &["commit", "-m", "now"]);
    assert_eq!(v["error"]["conflicted_count"], 1, "{v}");
}

#[test]
fn sync_and_stash_apply_stops_count_too() {
    let leep = Leep::new();
    let mock = Mock::start();
    mock.seed(None, &[("a.txt", "base\n", REG)], &[]);
    let (a, b, c) = (init(&leep, &mock), init(&leep, &mock), init(&leep, &mock));
    let d = init(&leep, &mock);
    std::fs::write(a.path().join("a.txt"), "from a\n").unwrap();
    leep.ok(a.path(), &["commit", "-m", "a"]);
    leep.ok(a.path(), &["land"]);

    // A local commit that conflicts is refused before anything is written.
    std::fs::write(b.path().join("a.txt"), "from b\n").unwrap();
    leep.ok(b.path(), &["commit", "-m", "b"]);
    let v = leep.stopped(b.path(), &["sync"]);
    assert_eq!(v["error"]["conflicted_count"], 0, "{v}");

    // An uncommitted edit that conflicts stops the sync with markers.
    std::fs::write(d.path().join("a.txt"), "from d\n").unwrap();
    let v = leep.stopped(d.path(), &["sync"]);
    assert_eq!(v["conflicted_count"], 1, "{v}");

    std::fs::write(c.path().join("a.txt"), "from c\n").unwrap();
    leep.ok(c.path(), &["stash", "push"]);
    leep.ok(c.path(), &["sync"]);
    let v = leep.stopped(c.path(), &["stash", "apply"]);
    assert_eq!(v["conflicted_count"], 1, "{v}");
}

#[test]
fn a_file_whose_markers_were_removed_by_hand_is_not_counted() {
    let leep = Leep::new();
    let mock = Mock::start();
    mock.seed(
        None,
        &[("a.txt", "base\n", REG), ("b.txt", "base\n", REG)],
        &[],
    );
    let (a, b) = (init(&leep, &mock), init(&leep, &mock));
    for (wc, side) in [(&a, "a"), (&b, "b")] {
        for f in ["a.txt", "b.txt"] {
            std::fs::write(wc.path().join(f), format!("from {side}\n")).unwrap();
        }
        leep.ok(wc.path(), &["commit", "-m", side]);
    }
    leep.ok(a.path(), &["land"]);
    let v = leep.stopped(b.path(), &["merge", "main"]);
    assert_eq!(v["conflicted_count"], 2, "{v}");
    // The markers of a.txt taken out by hand, without `leep resolve`.
    std::fs::write(b.path().join("a.txt"), "both\n").unwrap();
    let v = leep.stopped(b.path(), &["commit", "-m", "too soon"]);
    assert_eq!(v["error"]["conflicted_count"], 1, "{v}");
    let st: Value = serde_json::from_str(&leep.ok(b.path(), &["--json", "status"])).unwrap();
    let conflicted = st["changes"]
        .as_array()
        .unwrap()
        .iter()
        .filter(|e| e["status"] == "conflicted")
        .count();
    assert_eq!(conflicted, 1, "{st}");
}
