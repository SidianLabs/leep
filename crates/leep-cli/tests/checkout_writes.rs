//! How a checkout writes the working copy's files, through the real binary
//! against the mock server: a process killed while writing leaves nothing
//! a commit could pick up.

mod common;

use std::fs;
use std::path::{Path, PathBuf};
use std::process::{Command, Output, Stdio};
use std::time::{Duration, Instant};

use common::Mock;
use leep_core::FileKind;

fn leep(cache: &Path, dir: &Path, args: &[&str]) -> Command {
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
        .args(args);
    c
}

fn ok(out: Output) -> String {
    assert!(
        out.status.success(),
        "exit {:?}\nstdout: {}\nstderr: {}",
        out.status.code(),
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    );
    String::from_utf8_lossy(&out.stdout).into_owned()
}

/// Every path under `root` outside `.leep`.
fn working_files(root: &Path) -> Vec<PathBuf> {
    let mut out = Vec::new();
    let mut todo = vec![root.to_path_buf()];
    while let Some(d) = todo.pop() {
        for e in fs::read_dir(&d).unwrap() {
            let p = e.unwrap().path();
            if p.file_name().unwrap() == ".leep" {
                continue;
            }
            if fs::symlink_metadata(&p).unwrap().is_dir() {
                todo.push(p.clone());
            }
            out.push(p);
        }
    }
    out
}

/// A big enough tree that writing it takes a while: many files of some
/// size, so a kill lands while one is being written.
fn big_tree(mock: &Mock) -> leep_core::ChangesetId {
    let bodies: Vec<(String, String)> = (0..1500)
        .map(|i| {
            (
                format!("d{}/f{i:04}.txt", i % 10),
                format!("{i}\n").repeat(4000),
            )
        })
        .collect();
    let files: Vec<(&str, &str, FileKind)> = bodies
        .iter()
        .map(|(p, b)| (p.as_str(), b.as_str(), FileKind::Regular))
        .collect();
    mock.seed(None, &files, &[])
}

/// `init` killed while it writes files leaves no temp file among them, so
/// nothing named `.NAME.leep-tmp-PID` is listed by `status` or recorded by
/// a commit once the checkout is finished. Several kills, each at a
/// different point of the writing.
#[test]
fn a_checkout_killed_while_writing_leaves_no_temp_file_in_the_tree() {
    let mock = Mock::start();
    let head = big_tree(&mock);
    let cache = tempfile::tempdir().unwrap();
    // Every blob in the cache first, so the runs below only write.
    let warm = tempfile::tempdir().unwrap();
    ok(leep(
        cache.path(),
        warm.path(),
        &["--server", &mock.url, "init", "."],
    )
    .output()
    .unwrap());
    let mut killed_while_writing = 0;
    for run in 0..5 {
        let wc = tempfile::tempdir().unwrap();
        let mut child = leep(
            cache.path(),
            wc.path(),
            &["--server", &mock.url, "init", "."],
        )
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
        .unwrap();
        // Kill as soon as the first file is in place, a little later each run.
        let deadline = Instant::now() + Duration::from_secs(30);
        while working_files(wc.path()).is_empty() && Instant::now() < deadline {
            std::thread::sleep(Duration::from_micros(200));
        }
        std::thread::sleep(Duration::from_millis(run * 3));
        let _ = child.kill();
        let status = child.wait().unwrap();
        if status.success() {
            continue; // finished before the kill: nothing to check
        }
        killed_while_writing += 1;
        let left: Vec<PathBuf> = working_files(wc.path())
            .into_iter()
            .filter(|p| p.to_string_lossy().contains(".leep-tmp-"))
            .collect();
        assert_eq!(
            left,
            Vec::<PathBuf>::new(),
            "run {run}: temp files in the tree"
        );
        // Finishing the checkout leaves a clean working copy, and nothing
        // of the killed run in `.leep/tmp`.
        ok(
            leep(cache.path(), wc.path(), &["checkout", &head.to_string()])
                .output()
                .unwrap(),
        );
        let st = ok(leep(cache.path(), wc.path(), &["--json", "status"])
            .output()
            .unwrap());
        let v: serde_json::Value = serde_json::from_str(&st).unwrap();
        assert_eq!(v["changes"], serde_json::json!([]), "run {run}: {st}");
        let tmp = wc.path().join(".leep/tmp");
        assert!(
            !tmp.exists() || fs::read_dir(&tmp).unwrap().next().is_none(),
            "run {run}: .leep/tmp not cleared"
        );
    }
    assert!(killed_while_writing > 0, "no run was killed while writing");
}

/// A temp file an older leep left beside a tracked file is named on stderr
/// by `status` and `commit`, but still listed and committed like any new
/// file and never deleted: a user's file can look the same.
#[test]
fn a_temp_file_left_by_an_older_leep_is_named_never_hidden() {
    let mock = Mock::start();
    mock.seed(None, &[("src/a.rs", "a\n", FileKind::Regular)], &[]);
    let cache = tempfile::tempdir().unwrap();
    let wc = tempfile::tempdir().unwrap();
    ok(leep(
        cache.path(),
        wc.path(),
        &["--server", &mock.url, "init", "."],
    )
    .output()
    .unwrap());
    let old = wc.path().join("src/.a.rs.leep-tmp-4242");
    fs::write(&old, "half").unwrap();
    // Not the shape: no tracked `b.rs`, or not a process id.
    fs::write(wc.path().join("src/.b.rs.leep-tmp-1"), "x").unwrap();
    fs::write(wc.path().join("src/.a.rs.leep-tmp-x1"), "x").unwrap();
    let out = leep(cache.path(), wc.path(), &["status"]).output().unwrap();
    let (stdout, stderr) = (
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr),
    );
    assert!(stdout.contains("A src/.a.rs.leep-tmp-4242"), "{stdout}");
    assert!(
        stderr.contains("an older leep") && stderr.contains("src/.a.rs.leep-tmp-4242"),
        "{stderr}"
    );
    assert!(
        !stderr.contains(".b.rs") && !stderr.contains("tmp-x1"),
        "{stderr}"
    );
    let out = leep(cache.path(), wc.path(), &["commit", "-m", "t: all"])
        .output()
        .unwrap();
    assert!(out.status.success());
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(stderr.contains("committing it"), "{stderr}");
    assert!(old.exists(), "never deleted");
}
