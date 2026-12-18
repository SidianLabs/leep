//! `leep cache status` and `leep cache prune` through the real binary
//! against the mock server: prune keeps what working copies have checked
//! out, never touches their files, and waits for (or refuses while) another
//! command uses the cache.

mod common;

use std::path::{Path, PathBuf};
use std::process::{Command, Output};
use std::time::Duration;

use common::Mock;
use leep_core::{FileKind, Hash};
use serde_json::Value;

fn leep_cmd(mock: &Mock, cache: &Path, dir: &Path, args: &[&str]) -> Command {
    let mut c = Command::new(env!("CARGO_BIN_EXE_leep"));
    for (k, _) in std::env::vars() {
        if k.starts_with("LEEP_") {
            c.env_remove(k);
        }
    }
    c.current_dir(dir)
        .env("LEEP_CACHE_DIR", cache)
        .arg("--server")
        .arg(&mock.url)
        .args(args);
    c
}

fn leep(mock: &Mock, cache: &Path, dir: &Path, args: &[&str]) -> Output {
    leep_cmd(mock, cache, dir, args).output().unwrap()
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

fn json(out: &Output) -> Value {
    serde_json::from_str(&ok(out)).unwrap()
}

fn blob_path(cache: &Path, content: &str) -> PathBuf {
    let hex = Hash::of_blob(content.as_bytes()).to_hex();
    cache.join(&hex[..2]).join(&hex[2..])
}

#[test]
fn prune_keeps_what_working_copies_have_checked_out() {
    let mock = Mock::start();
    let v1 = mock.seed(
        None,
        &[
            ("a.txt", "a one\n", FileKind::Regular),
            ("b.txt", "b\n", FileKind::Regular),
        ],
        &[],
    );
    let cache = tempfile::tempdir().unwrap();
    let cache = cache.path();
    let (one, two) = (tempfile::tempdir().unwrap(), tempfile::tempdir().unwrap());
    ok(&leep(&mock, cache, one.path(), &["init"]));
    mock.seed(Some(v1), &[("a.txt", "a two\n", FileKind::Regular)], &[]);
    ok(&leep(&mock, cache, two.path(), &["init"]));

    let s = json(&leep(
        &mock,
        cache,
        one.path(),
        &["--json", "cache", "status"],
    ));
    assert_eq!(s["blobs"], 3, "{s}");
    assert!(s["needed"].as_u64().unwrap() >= 3, "{s}");
    let copies = s["working_copies"].as_array().unwrap();
    assert_eq!(copies.len(), 2, "{s}");
    assert!(copies.iter().all(|w| w["status"] == "present"), "{s}");

    // Both versions of a.txt are checked out somewhere: nothing goes.
    let r = json(&leep(
        &mock,
        cache,
        one.path(),
        &["--json", "cache", "prune", "--older-than", "0"],
    ));
    assert_eq!(r["removed"], 0, "{r}");

    // Once `one` moves on, the old a.txt is needed by nobody.
    ok(&leep(&mock, cache, one.path(), &["checkout", "main"]));
    let dry = json(&leep(
        &mock,
        cache,
        one.path(),
        &["--json", "cache", "prune", "--older-than", "0", "--dry-run"],
    ));
    assert!(dry["removed"].as_u64().unwrap() >= 1, "{dry}");
    assert!(blob_path(cache, "a one\n").exists(), "dry run removed it");
    ok(&leep(
        &mock,
        cache,
        one.path(),
        &["cache", "prune", "--older-than", "0"],
    ));
    assert!(!blob_path(cache, "a one\n").exists());
    for kept in ["a two\n", "b\n"] {
        assert!(blob_path(cache, kept).exists(), "{kept:?} pruned");
    }

    // `--all` empties it; the working copies keep their files and work on.
    ok(&leep(
        &mock,
        cache,
        one.path(),
        &["cache", "prune", "--all"],
    ));
    assert!(!blob_path(cache, "a two\n").exists());
    for dir in [one.path(), two.path()] {
        assert_eq!(
            std::fs::read_to_string(dir.join("a.txt")).unwrap(),
            "a two\n"
        );
        let st = ok(&leep(&mock, cache, dir, &["status"]));
        assert!(st.contains("working copy clean"), "{st}");
    }
    std::fs::write(two.path().join("a.txt"), "edited\n").unwrap();
    let diff = ok(&leep(&mock, cache, two.path(), &["diff"]));
    assert!(
        diff.contains("-a two") && diff.contains("+edited"),
        "{diff}"
    );

    // A working copy deleted from disk shows as missing.
    let gone = two.path().to_path_buf();
    drop(two);
    let s = json(&leep(
        &mock,
        cache,
        one.path(),
        &["--json", "cache", "status"],
    ));
    let missing: Vec<&Value> = s["working_copies"]
        .as_array()
        .unwrap()
        .iter()
        .filter(|w| w["status"] == "missing")
        .collect();
    assert_eq!(missing.len(), 1, "{s}");
    assert_eq!(
        PathBuf::from(missing[0]["root"].as_str().unwrap()),
        // As the CLI shows it: on Windows without the `\\?\` prefix.
        leep_cli::paths::canonical(gone.parent().unwrap())
            .unwrap()
            .join(gone.file_name().unwrap()),
        "{s}"
    );
}

/// A checkout downloading slowly holds the cache: a prune that will not
/// wait is refused and removes nothing, and the checkout completes.
#[test]
fn prune_refuses_while_a_checkout_uses_the_cache() {
    let mock = Mock::start();
    let files: Vec<(String, String)> = (0..20)
        .map(|i| (format!("f{i}.txt"), format!("body {i}\n")))
        .collect();
    let seeded: Vec<(&str, &str, FileKind)> = files
        .iter()
        .map(|(p, b)| (p.as_str(), b.as_str(), FileKind::Regular))
        .collect();
    mock.seed(None, &seeded, &[]);
    mock.data.lock().unwrap().blob_delay = Some(Duration::from_secs(2));
    let cache = tempfile::tempdir().unwrap();
    let wc = tempfile::tempdir().unwrap();
    let init = leep_cmd(&mock, cache.path(), wc.path(), &["init"])
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::piped())
        .spawn()
        .unwrap();
    // Until the checkout has taken the lock (it creates it at first use).
    let lock = cache.path().join(".lock");
    for _ in 0..100 {
        if lock.exists() {
            break;
        }
        std::thread::sleep(Duration::from_millis(50));
    }
    std::thread::sleep(Duration::from_millis(200));
    let out = leep(
        &mock,
        cache.path(),
        wc.path(),
        &["cache", "prune", "--all", "--wait", "0"],
    );
    assert_eq!(out.status.code(), Some(5), "{out:?}");
    let err = String::from_utf8_lossy(&out.stderr);
    assert!(err.contains("in use by another leep command"), "{err}");
    let done = init.wait_with_output().unwrap();
    ok(&done);
    for (p, b) in &files {
        assert_eq!(std::fs::read_to_string(wc.path().join(p)).unwrap(), *b);
    }
    // With the checkout done, a prune that waits goes ahead.
    mock.data.lock().unwrap().blob_delay = None;
    let r = json(&leep(
        &mock,
        cache.path(),
        wc.path(),
        &["--json", "cache", "prune", "--all", "--wait", "30s"],
    ));
    assert!(r["removed"].as_u64().unwrap() >= 20, "{r}");
}

#[test]
fn cache_commands_need_no_working_copy_or_server() {
    let cache = tempfile::tempdir().unwrap();
    let dir = tempfile::tempdir().unwrap();
    let run = |args: &[&str]| {
        let mut c = Command::new(env!("CARGO_BIN_EXE_leep"));
        for (k, _) in std::env::vars() {
            if k.starts_with("LEEP_") {
                c.env_remove(k);
            }
        }
        c.current_dir(dir.path())
            .env("LEEP_CACHE_DIR", cache.path())
            .args(args)
            .output()
            .unwrap()
    };
    let text = ok(&run(&["cache", "status"]));
    assert!(text.contains("0 blobs"), "{text}");
    let text = ok(&run(&["cache", "prune"]));
    assert!(text.starts_with("Removed 0 objects"), "{text}");
    let out = run(&["cache", "prune", "--all", "--older-than", "1d"]);
    assert_eq!(out.status.code(), Some(2), "{out:?}");
}
