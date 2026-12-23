//! Two `leep` processes in one working copy, through the real binary
//! against the mock server: commands that write the working copy take
//! turns (`.leep/lock`), so files and state never come from two of them.

mod common;

use std::collections::BTreeMap;
use std::path::Path;
use std::process::{Command, Output, Stdio};
use std::time::Duration;

use common::Mock;
use leep_core::FileKind;
use serde_json::Value;

fn leep_cmd(mock: &Mock, cache: &Path, dir: &Path, args: &[&str]) -> Command {
    let mut c = Command::new(env!("CARGO_BIN_EXE_leep"));
    for (k, _) in std::env::vars() {
        if k.starts_with("LEEP_") {
            c.env_remove(k);
        }
    }
    // One blob to a request, so the mock's delay holds every download.
    c.current_dir(dir)
        .env("LEEP_CACHE_DIR", cache)
        .env("LEEP_BLOB_BATCH", "0")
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

fn spawn(c: &mut Command) -> std::process::Child {
    c.stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap()
}

/// Every file under `root` but `.leep`, with its text.
fn files(root: &Path) -> BTreeMap<String, String> {
    let mut out = BTreeMap::new();
    let mut todo = vec![root.to_path_buf()];
    while let Some(dir) = todo.pop() {
        for e in std::fs::read_dir(&dir).unwrap() {
            let e = e.unwrap();
            let p = e.path();
            if p.file_name().unwrap() == ".leep" {
                continue;
            }
            if p.is_dir() {
                todo.push(p);
            } else {
                let rel = p
                    .strip_prefix(root)
                    .unwrap()
                    .to_string_lossy()
                    .replace('\\', "/");
                out.insert(rel, std::fs::read_to_string(&p).unwrap());
            }
        }
    }
    out
}

fn tree(files: &[(&str, &str)]) -> BTreeMap<String, String> {
    files
        .iter()
        .map(|(p, b)| (p.to_string(), b.to_string()))
        .collect()
}

/// Give a command just spawned time to start (and take the lock), but
/// not to finish: each of them first waits on the mock's slow downloads.
fn started(wc: &Path) {
    for _ in 0..40 {
        if wc.join(".leep").join("lock.holder").exists() {
            break;
        }
        std::thread::sleep(Duration::from_millis(10));
    }
    std::thread::sleep(Duration::from_millis(150));
}

/// Two switches started together, to branches with different files: the
/// working copy ends on one branch with exactly that branch's files and a
/// clean status, never with files of both.
#[test]
fn two_switches_at_once_never_mix_branches() {
    let mock = Mock::start();
    let root = mock.seed(None, &[("base.txt", "base\n", FileKind::Regular)], &[]);
    let b = [("x.txt", "x on b\n"), ("only-b.txt", "b\n")];
    let c = [("x.txt", "x on c\n"), ("only-c.txt", "c\n")];
    let kinds =
        |fs: &[(&'static str, &'static str)]| -> Vec<(&'static str, &'static str, FileKind)> {
            fs.iter()
                .map(|(p, t)| (*p, *t, FileKind::Regular))
                .collect()
        };
    mock.seed_on("b", Some(root), &kinds(&b), &[]);
    mock.seed_on("c", Some(root), &kinds(&c), &[]);
    let cache = tempfile::tempdir().unwrap();
    let wc = tempfile::tempdir().unwrap();
    ok(&leep(&mock, cache.path(), wc.path(), &["init"]));

    // Each switch spends a second downloading before it writes a file.
    mock.data.lock().unwrap().blob_delay = Some(Duration::from_secs(1));
    let one = spawn(&mut leep_cmd(
        &mock,
        cache.path(),
        wc.path(),
        &["switch", "b"],
    ));
    started(wc.path());
    let two = spawn(
        leep_cmd(&mock, cache.path(), wc.path(), &["switch", "c"]).env("LEEP_LOCK_WAIT", "60"),
    );
    let one = one.wait_with_output().unwrap();
    let two = two.wait_with_output().unwrap();
    mock.data.lock().unwrap().blob_delay = None;
    ok(&one);
    ok(&two);

    let status: Value = serde_json::from_str(&ok(&leep(
        &mock,
        cache.path(),
        wc.path(),
        &["--json", "status"],
    )))
    .unwrap();
    let on = status["target_ref"]
        .as_str()
        .unwrap_or_default()
        .to_string();
    let mut want = tree(&[("base.txt", "base\n")]);
    want.extend(tree(if on == "b" { &b } else { &c }));
    assert_eq!(files(wc.path()), want, "on {on}; status {status}");
    assert_eq!(status["changes"], serde_json::json!([]), "{status}");
}

/// A command that cannot get the lock within `LEEP_LOCK_WAIT` fails with
/// the conflict exit code, says who has it, and changes nothing.
#[test]
fn a_writer_that_cannot_wait_fails_with_the_conflict_code() {
    let mock = Mock::start();
    let root = mock.seed(None, &[("a.txt", "a\n", FileKind::Regular)], &[]);
    mock.seed_on(
        "b",
        Some(root),
        &[("a.txt", "a on b\n", FileKind::Regular)],
        &[],
    );
    let cache = tempfile::tempdir().unwrap();
    let wc = tempfile::tempdir().unwrap();
    ok(&leep(&mock, cache.path(), wc.path(), &["init"]));
    mock.data.lock().unwrap().blob_delay = Some(Duration::from_secs(2));
    let one = spawn(&mut leep_cmd(
        &mock,
        cache.path(),
        wc.path(),
        &["switch", "b"],
    ));
    started(wc.path());

    let out = leep_cmd(
        &mock,
        cache.path(),
        wc.path(),
        &["config", "author", "other"],
    )
    .env("LEEP_LOCK_WAIT", "0")
    .output()
    .unwrap();
    assert_eq!(out.status.code(), Some(5), "{out:?}");
    let err = String::from_utf8_lossy(&out.stderr);
    assert!(err.contains("`leep config` did not run"), "{err}");
    assert!(err.contains("another leep command"), "{err}");
    assert!(
        err.contains("(leep switch, pid "),
        "names the holder: {err}"
    );

    // A reader waits instead, and sees the switch whole: never a checkout
    // cut off part-way.
    let st = leep_cmd(&mock, cache.path(), wc.path(), &["--json", "status"])
        .env("LEEP_LOCK_WAIT", "60")
        .output()
        .unwrap();
    ok(&one.wait_with_output().unwrap());
    mock.data.lock().unwrap().blob_delay = None;
    let st: Value = serde_json::from_str(&ok(&st)).unwrap();
    assert_eq!(st["target_ref"], "b", "{st}");
    assert_eq!(st["changes"], serde_json::json!([]), "{st}");
    assert_eq!(
        std::fs::read_to_string(wc.path().join("a.txt")).unwrap(),
        "a on b\n"
    );
    let config = std::fs::read_to_string(wc.path().join(".leep/config.json")).unwrap();
    assert!(
        !config.contains("other"),
        "the refused command changed nothing: {config}"
    );
}

/// A lock dies with its process: a command killed while it holds it does
/// not keep the next one out.
#[test]
fn a_killed_holder_releases_the_lock() {
    let mock = Mock::start();
    let root = mock.seed(None, &[("a.txt", "a\n", FileKind::Regular)], &[]);
    mock.seed_on(
        "b",
        Some(root),
        &[("a.txt", "a on b\n", FileKind::Regular)],
        &[],
    );
    let cache = tempfile::tempdir().unwrap();
    let wc = tempfile::tempdir().unwrap();
    ok(&leep(&mock, cache.path(), wc.path(), &["init"]));
    mock.data.lock().unwrap().blob_delay = Some(Duration::from_secs(30));
    let mut one = spawn(&mut leep_cmd(
        &mock,
        cache.path(),
        wc.path(),
        &["switch", "b"],
    ));
    started(wc.path());
    one.kill().unwrap();
    one.wait().unwrap();
    mock.data.lock().unwrap().blob_delay = None;
    let out = leep_cmd(&mock, cache.path(), wc.path(), &["switch", "b"])
        .env("LEEP_LOCK_WAIT", "0")
        .output()
        .unwrap();
    ok(&out);
    assert_eq!(
        std::fs::read_to_string(wc.path().join("a.txt")).unwrap(),
        "a on b\n"
    );
}

/// Two agent sessions taking turns in one folder: the second one's command
/// that writes warns, naming the first by the start of its key only.
#[test]
fn a_second_session_writing_here_is_warned() {
    let mock = Mock::start();
    mock.seed(None, &[("a.txt", "a\n", FileKind::Regular)], &[]);
    let cache = tempfile::tempdir().unwrap();
    let wc = tempfile::tempdir().unwrap();
    ok(&leep(&mock, cache.path(), wc.path(), &["init"]));
    let run = |key: &str, args: &[&str]| {
        leep_cmd(&mock, cache.path(), wc.path(), args)
            .env("LEEP_AGENT_SESSION", key)
            .output()
            .unwrap()
    };
    let one = "leep-1111111111111111";
    let two = "leep-2222222222222222";
    std::fs::write(wc.path().join("a.txt"), "one\n").unwrap();
    let out = run(one, &["commit", "-m", "one"]);
    ok(&out);
    assert!(!String::from_utf8_lossy(&out.stderr).contains("warning: another agent"));
    // Reading commands never warn.
    let out = run(two, &["status"]);
    assert!(!String::from_utf8_lossy(&out.stderr).contains("warning: another agent"));
    std::fs::write(wc.path().join("a.txt"), "two\n").unwrap();
    let out = run(two, &["commit", "-m", "two"]);
    ok(&out);
    let err = String::from_utf8_lossy(&out.stderr);
    assert!(
        err.contains("warning: another agent session (leep-1111…)"),
        "{err}"
    );
    assert!(!err.contains(one), "{err}");
    // LEEP_SESSION_WARN=0 silences only this command's warning ...
    std::fs::write(wc.path().join("a.txt"), "three\n").unwrap();
    let out = leep_cmd(&mock, cache.path(), wc.path(), &["commit", "-m", "three"])
        .env("LEEP_AGENT_SESSION", one)
        .env("LEEP_SESSION_WARN", "0")
        .output()
        .unwrap();
    ok(&out);
    assert!(!String::from_utf8_lossy(&out.stderr).contains("warning: another agent"));
    // ... and still records it, so the other session hears of this one.
    std::fs::write(wc.path().join("a.txt"), "four\n").unwrap();
    let out = run(two, &["commit", "-m", "four"]);
    ok(&out);
    let err = String::from_utf8_lossy(&out.stderr);
    assert!(
        err.contains("warning: another agent session (leep-1111…)"),
        "{err}"
    );
}
