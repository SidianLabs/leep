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

/// Start `args` in `wc` with every blob download held, wait until it holds
/// the working copy lock (so its clean check is done and it is
/// downloading), run `edit`, and return its output.
fn edit_while_downloading(
    mock: &Mock,
    cache: &Path,
    wc: &Path,
    args: &[&str],
    edit: impl FnOnce(),
) -> Output {
    mock.data.lock().unwrap().blob_delay = Some(Duration::from_millis(1500));
    let child = leep(cache, wc, args)
        .env("LEEP_BLOB_BATCH", "0")
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    let holder = wc.join(".leep/lock.holder");
    let deadline = Instant::now() + Duration::from_secs(30);
    while !holder.exists() && Instant::now() < deadline {
        std::thread::sleep(Duration::from_millis(5));
    }
    std::thread::sleep(Duration::from_millis(300));
    edit();
    let out = child.wait_with_output().unwrap();
    mock.data.lock().unwrap().blob_delay = None;
    out
}

/// A tracked file edited while a command downloads what it will write is
/// not overwritten: the command stops before its first write, nothing in
/// the working copy changes, and the edit is kept. For each command that
/// moves the working copy to another changeset.
#[test]
fn an_edit_made_during_the_download_is_kept_and_nothing_is_written() {
    for case in ["switch", "checkout", "sync", "sync with edits", "merge"] {
        let mock = Mock::start();
        let main = mock.seed(
            None,
            &[
                ("a.txt", "a\n", FileKind::Regular),
                ("x.txt", "x\n", FileKind::Regular),
            ],
            &[],
        );
        let cache = tempfile::tempdir().unwrap();
        let wc = tempfile::tempdir().unwrap();
        ok(leep(
            cache.path(),
            wc.path(),
            &["--server", &mock.url, "init", "."],
        )
        .output()
        .unwrap());
        // The other side changes a.txt and adds c.txt, with new blobs.
        let other_files = [
            ("a.txt", "a on the other side\n", FileKind::Regular),
            ("c.txt", "c\n", FileKind::Regular),
        ];
        let id = match case {
            "sync" | "sync with edits" => mock.seed(Some(main), &other_files, &[]),
            _ => mock.seed_on("b", Some(main), &other_files, &[]),
        };
        if case == "merge" {
            // Diverged, so a real merge rather than a fast-forward.
            mock.seed(Some(main), &[("m.txt", "m\n", FileKind::Regular)], &[]);
            ok(leep(cache.path(), wc.path(), &["sync"]).output().unwrap());
        }
        if case == "sync with edits" {
            fs::write(wc.path().join("x.txt"), "x edited before\n").unwrap();
        }
        let id = id.to_string();
        let args: Vec<&str> = match case {
            "switch" => vec!["switch", "b"],
            "checkout" => vec!["checkout", &id],
            "merge" => vec!["merge", "b"],
            _ => vec!["sync"],
        };
        let before = fs::read_to_string(wc.path().join("x.txt")).unwrap();
        let out = edit_while_downloading(&mock, cache.path(), wc.path(), &args, || {
            fs::write(wc.path().join("a.txt"), "my edit\n").unwrap();
        });
        let err = String::from_utf8_lossy(&out.stderr);
        assert!(
            !out.status.success(),
            "{case}: the edit was overwritten: {err}"
        );
        assert!(
            err.contains("a.txt") && err.contains("changed"),
            "{case}: {err}"
        );
        assert_eq!(
            fs::read_to_string(wc.path().join("a.txt")).unwrap(),
            "my edit\n",
            "{case}"
        );
        assert!(!wc.path().join("c.txt").exists(), "{case}: nothing written");
        assert_eq!(
            fs::read_to_string(wc.path().join("x.txt")).unwrap(),
            before,
            "{case}"
        );
        // Commands work as before: the edit is a plain local change.
        let st = ok(leep(cache.path(), wc.path(), &["--json", "status"])
            .output()
            .unwrap());
        let v: serde_json::Value = serde_json::from_str(&st).unwrap();
        let changed: Vec<&str> = v["changes"]
            .as_array()
            .unwrap()
            .iter()
            .map(|c| c["path"].as_str().unwrap())
            .collect();
        assert!(changed.contains(&"a.txt"), "{case}: {st}");
    }
}

/// `init` killed while it downloads, before it writes any file, leaves a
/// `.leep` with nothing checked out. Both the second `init`, which is
/// refused, and `status` say that `leep sync` finishes it, and it does.
#[test]
fn an_init_killed_before_writing_says_how_to_finish_it() {
    let mock = Mock::start();
    let main = mock.seed(
        None,
        &[
            ("a.txt", "a\n", FileKind::Regular),
            ("d/b.txt", "b\n", FileKind::Regular),
        ],
        &[],
    );
    let cache = tempfile::tempdir().unwrap();
    let wc = tempfile::tempdir().unwrap();
    mock.data.lock().unwrap().blob_delay = Some(Duration::from_secs(5));
    let mut child = leep(
        cache.path(),
        wc.path(),
        &["--server", &mock.url, "init", "."],
    )
    .env("LEEP_BLOB_BATCH", "0")
    .stdout(Stdio::null())
    .stderr(Stdio::null())
    .spawn()
    .unwrap();
    let state = wc.path().join(".leep/state.json");
    let deadline = Instant::now() + Duration::from_secs(30);
    while !state.exists() && Instant::now() < deadline {
        std::thread::sleep(Duration::from_millis(5));
    }
    std::thread::sleep(Duration::from_millis(300));
    child.kill().unwrap();
    child.wait().unwrap();
    mock.data.lock().unwrap().blob_delay = None;
    assert!(state.exists(), "init got as far as making .leep");
    assert_eq!(working_files(wc.path()), Vec::<PathBuf>::new());

    let again = leep(
        cache.path(),
        wc.path(),
        &["--server", &mock.url, "init", "."],
    )
    .output()
    .unwrap();
    let err = String::from_utf8_lossy(&again.stderr);
    assert!(!again.status.success(), "{err}");
    assert!(
        err.contains("already a leep working copy") && err.contains("`leep sync`"),
        "the refusal says how to finish: {err}"
    );

    let st = ok(leep(cache.path(), wc.path(), &["status"]).output().unwrap());
    assert!(
        st.contains("no base yet") && st.contains("`leep sync`"),
        "status says how to finish: {st}"
    );

    ok(leep(cache.path(), wc.path(), &["sync"]).output().unwrap());
    assert_eq!(
        fs::read_to_string(wc.path().join("d/b.txt")).unwrap(),
        "b\n"
    );
    let st = ok(leep(cache.path(), wc.path(), &["--json", "status"])
        .output()
        .unwrap());
    let v: serde_json::Value = serde_json::from_str(&st).unwrap();
    assert_eq!(v["base"], main.to_string());
    assert_eq!(v["changes"], serde_json::json!([]));
}
