//! A merge that stops on conflicts, on a server that did not say its
//! merges count what squashes hold (ADR 0129), says so in one line and
//! points to "A branch stacked on a squashed branch" in docs/CLI.md; a
//! clean merge, or a server that counts, adds nothing. Runs the `leep`
//! binary against the mock server.

mod common;

use std::path::Path;
use std::process::{Command, Output};

use common::Mock;
use leep_core::FileKind;
use serde_json::Value;

const REG: FileKind = FileKind::Regular;
const POINTER: &str = "see \"A branch stacked on a squashed branch\" in docs/CLI.md";

fn run(cache: &Path, dir: &Path, args: &[&str]) -> Output {
    let mut c = Command::new(env!("CARGO_BIN_EXE_leep"));
    for (k, _) in std::env::vars() {
        if k.starts_with("LEEP_") {
            c.env_remove(k);
        }
    }
    c.current_dir(dir)
        .env("LEEP_CACHE_DIR", cache)
        .env("LEEP_AUTHOR", "tester")
        .env("LEEP_LOCK_WAIT", "0")
        .env("NO_COLOR", "1")
        .args(args)
        .output()
        .unwrap()
}

fn ok(cache: &Path, dir: &Path, args: &[&str]) {
    let out = run(cache, dir, args);
    assert!(
        out.status.success(),
        "{args:?}: {}",
        String::from_utf8_lossy(&out.stderr)
    );
}

/// `leep merge main` in a working copy whose commit changed a.txt as
/// `ours`, after another landed `theirs` there: the merge's exit code,
/// stderr, and its `--json` answer from a second working copy in the same
/// state.
fn merge(mock: &Mock, ours: &str, theirs: &str) -> (Option<i32>, String, Value) {
    let cache = tempfile::tempdir().unwrap();
    let c = cache.path();
    mock.seed(None, &[("a.txt", "base\n", REG)], &[]);
    let wcs: Vec<_> = (0..3).map(|_| tempfile::tempdir().unwrap()).collect();
    for wc in &wcs {
        ok(c, wc.path(), &["--server", &mock.url, "init", "."]);
    }
    std::fs::write(wcs[0].path().join("a.txt"), theirs).unwrap();
    ok(c, wcs[0].path(), &["commit", "-m", "theirs"]);
    ok(c, wcs[0].path(), &["land"]);
    for wc in &wcs[1..] {
        std::fs::write(wc.path().join("a.txt"), ours).unwrap();
        std::fs::write(wc.path().join("b.txt"), "b\n").unwrap();
        ok(c, wc.path(), &["commit", "-m", "ours"]);
    }
    let text = run(c, wcs[1].path(), &["merge", "main"]);
    let json = run(c, wcs[2].path(), &["--json", "merge", "main"]);
    assert_eq!(text.status.code(), json.status.code());
    (
        text.status.code(),
        String::from_utf8_lossy(&text.stderr).into_owned(),
        serde_json::from_slice(&json.stdout).unwrap(),
    )
}

#[test]
fn a_conflict_on_a_server_that_did_not_say_points_to_the_stacked_section() {
    let mock = Mock::start();
    let (code, err, v) = merge(&mock, "ours\n", "theirs\n");
    assert_eq!(code, Some(5), "{err}");
    let notes: Vec<&str> = err.lines().filter(|l| l.contains(POINTER)).collect();
    assert_eq!(notes.len(), 1, "{err}");
    assert!(
        notes[0].contains("the server did not say that its merges count"),
        "{err}"
    );
    assert_eq!(v["status"], "conflicts", "{v}");
    assert!(
        v["squashes_counted"].is_null() && v.get("squashes_counted").is_some(),
        "{v}"
    );
}

#[test]
fn a_conflict_on_a_server_that_does_not_count_says_so() {
    let mock = Mock::start();
    mock.data.lock().unwrap().squashes_not_counted = true;
    let (code, err, v) = merge(&mock, "ours\n", "theirs\n");
    assert_eq!(code, Some(5), "{err}");
    assert!(
        err.contains("this server's merges do not count what squashes hold yet"),
        "{err}"
    );
    assert!(err.contains(POINTER), "{err}");
    assert_eq!(v["squashes_counted"], false, "{v}");
}

#[test]
fn a_conflict_on_a_server_that_counts_adds_nothing() {
    let mock = Mock::start();
    mock.data.lock().unwrap().count_squashes = true;
    let (code, err, v) = merge(&mock, "ours\n", "theirs\n");
    assert_eq!(code, Some(5), "{err}");
    assert!(!err.contains("squashes hold"), "{err}");
    assert!(v.get("squashes_counted").is_none(), "{v}");
}

#[test]
fn a_clean_merge_adds_nothing() {
    let mock = Mock::start();
    // Both sides make the same change: nothing conflicts.
    let (code, err, v) = merge(&mock, "same\n", "same\n");
    assert_eq!(code, Some(0), "{err}");
    assert!(!err.contains("squashes hold"), "{err}");
    assert!(v.get("squashes_counted").is_none(), "{v}");
}
