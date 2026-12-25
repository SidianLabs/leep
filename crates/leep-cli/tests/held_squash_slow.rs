//! The notes `leep merge` and `leep land --squash` add about squashes
//! (ADR 0129, amendment of 2026-12-25) never hold the command up: against a
//! server that is slow to answer their lookups, the command finishes within
//! the lookups' limit and says the lookup failed.

mod common;

use std::path::Path;
use std::process::{Command, Output};
use std::time::{Duration, Instant};

use common::Mock;
use leep_core::FileKind;

const REG: FileKind = FileKind::Regular;

/// Far longer than the lookups' limit, and than the test allows.
const HUNG: Duration = Duration::from_secs(60);
/// The lookups' 5 s limit, and room for a loaded runner.
const WITHIN: Duration = Duration::from_secs(30);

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
        .env("NO_COLOR", "1")
        .args(args)
        .output()
        .unwrap()
}

fn ok(cache: &Path, dir: &Path, args: &[&str]) -> Output {
    let out = run(cache, dir, args);
    assert!(
        out.status.success(),
        "{args:?}: {}\n{}",
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    );
    out
}

/// main: P, then S, a squash of review/a's A1 (`a.txt`). review/b is B1
/// (`b.txt`) on A1. The mock counts what S holds. Returns the mock and a
/// working copy on review/b.
fn stacked() -> (Mock, tempfile::TempDir, tempfile::TempDir) {
    let mock = Mock::start();
    let p = mock.seed(None, &[("f.txt", "f\n", REG)], &[]);
    let a1 = mock.seed_on("review/a", Some(p), &[("a.txt", "a\n", REG)], &[]);
    mock.seed_on("review/b", Some(a1), &[("b.txt", "b\n", REG)], &[]);
    let s = mock.seed_as("main", "A squash", Some(p), &[("a.txt", "a\n", REG)], &[]);
    {
        let mut d = mock.data.lock().unwrap();
        d.squash_holds.push((s, a1));
        d.count_squashes = true;
    }
    let (cache, wc) = (tempfile::tempdir().unwrap(), tempfile::tempdir().unwrap());
    ok(
        cache.path(),
        wc.path(),
        &["--server", &mock.url, "init", "."],
    );
    ok(cache.path(), wc.path(), &["switch", "review/b"]);
    (mock, cache, wc)
}

#[test]
fn a_merge_whose_revert_lookup_hangs_finishes_and_says_so() {
    let (mock, cache, wc) = stacked();
    // Only the lookup's own read hangs: the merge's equal-tree look, which
    // can stop it, waits on the server like any other request.
    mock.data.lock().unwrap().full_log_delay = Some(HUNG);
    let started = Instant::now();
    let out = ok(cache.path(), wc.path(), &["merge", "main"]);
    let took = started.elapsed();
    let err = String::from_utf8_lossy(&out.stderr);
    assert!(took < WITHIN, "took {took:?}\n{err}");
    assert!(
        err.contains("whether main reverted a squash this merge counted")
            && err.contains("could not be looked up"),
        "{err}"
    );
}

#[test]
fn a_squash_whose_refs_list_hangs_lands_and_says_so_only_in_json() {
    let (mock, cache, wc) = stacked();
    ok(cache.path(), wc.path(), &["merge", "main"]);
    ok(cache.path(), wc.path(), &["land", "--ref", "review/b"]);
    mock.data.lock().unwrap().refs_delay = Some(HUNG);
    let started = Instant::now();
    let out = ok(
        cache.path(),
        wc.path(),
        &[
            "--json", "land", "--squash", "--ref", "main", "-m", "B squash",
        ],
    );
    let took = started.elapsed();
    let err = String::from_utf8_lossy(&out.stderr);
    assert!(took < WITHIN, "took {took:?}\n{err}");
    let v: serde_json::Value = serde_json::from_slice(&out.stdout).unwrap();
    assert_eq!(v["other_refs_checked"], false, "{v}");
    assert!(v.get("other_refs").is_none(), "{v}");
    assert!(!err.contains("other review refs"), "{err}");
}
