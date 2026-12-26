//! A base whose target ref moved on: what `status` reports and what
//! `sync --no-rebase` does, checked by running the `leep` binary against the
//! in-memory mock server.

mod common;

use std::path::Path;
use std::process::{Command, Output};

use common::Mock;
use leep_core::{ChangesetId, FileKind};

/// Runs `leep` in `dir` with a private cache and none of the caller's
/// `LEEP_*` settings.
struct Leep {
    cache: tempfile::TempDir,
    env: Vec<(&'static str, &'static str)>,
}

impl Leep {
    fn new() -> Leep {
        Leep {
            cache: tempfile::tempdir().unwrap(),
            env: Vec::new(),
        }
    }

    /// Gives the count as long as a loaded runner needs.
    fn patient() -> Leep {
        Leep {
            env: vec![("LEEP_DEBUG_BEHIND_WITHIN_MS", "30000")],
            ..Leep::new()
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
            .envs(self.env.iter().copied())
            .args(args)
            .output()
            .unwrap()
    }

    fn ok(&self, dir: &Path, args: &[&str]) -> String {
        let out = self.run(dir, args);
        assert!(out.status.success(), "{args:?}: {}", text(&out.stderr));
        text(&out.stdout)
    }

    fn json(&self, dir: &Path, args: &[&str]) -> serde_json::Value {
        let mut all = vec!["--json"];
        all.extend_from_slice(args);
        serde_json::from_str(&self.ok(dir, &all)).unwrap()
    }
}

fn text(b: &[u8]) -> String {
    String::from_utf8_lossy(b).into_owned()
}

fn file(body: &str) -> [(&str, &str, FileKind); 1] {
    [("a.txt", body, FileKind::Regular)]
}

/// A working copy whose base is one local commit on top of main's first
/// changeset, after main moved on by two more. Returns the working copy,
/// the local commit and main's head.
fn forked(leep: &Leep, mock: &Mock) -> (tempfile::TempDir, String, ChangesetId) {
    let m1 = mock.seed(None, &file("1\n"), &[]);
    let wc = tempfile::tempdir().unwrap();
    leep.ok(wc.path(), &["--server", &mock.url, "init", "."]);
    std::fs::write(wc.path().join("local.txt"), "mine\n").unwrap();
    let local = leep.ok(wc.path(), &["commit", "-m", "local"]);
    let m2 = mock.seed(Some(m1), &file("2\n"), &[]);
    let m3 = mock.seed(Some(m2), &file("3\n"), &[]);
    (wc, local.trim().to_string(), m3)
}

#[test]
fn status_reports_a_diverged_base_as_ahead_and_behind() {
    let leep = Leep::new();
    let mock = Mock::start();
    let (wc, local, _) = forked(&leep, &mock);
    let st = leep.json(wc.path(), &["status"]);
    assert_eq!(st["base"], local.as_str());
    assert_eq!(st["on_target"], false, "{st}");
    assert_eq!(st["ahead"], 1, "{st}");
    assert_eq!(st["behind"], 2, "{st}");
    let out = leep.ok(wc.path(), &["status"]);
    assert!(
        out.contains("base is 1 commit ahead, 2 commits behind main"),
        "{out}"
    );
}

#[test]
fn status_on_a_base_ahead_of_its_target_has_no_behind() {
    let leep = Leep::new();
    let mock = Mock::start();
    mock.seed(None, &file("1\n"), &[]);
    let wc = tempfile::tempdir().unwrap();
    leep.ok(wc.path(), &["--server", &mock.url, "init", "."]);
    std::fs::write(wc.path().join("local.txt"), "mine\n").unwrap();
    leep.ok(wc.path(), &["commit", "-m", "local"]);
    let st = leep.json(wc.path(), &["status"]);
    assert_eq!(st["on_target"], false, "{st}");
    assert_eq!(st["ahead"], 1, "{st}");
    assert!(st.get("ahead_not_on_main").is_none(), "{st}");
    assert!(st.get("behind").is_none(), "{st}");
    let out = leep.ok(wc.path(), &["status"]);
    assert!(out.contains("base is 1 commit ahead of main\n"), "{out}");
}

#[test]
fn status_on_a_base_unrelated_to_its_target_says_so() {
    let leep = Leep::new();
    let mock = Mock::start();
    let (wc, _, _) = forked(&leep, &mock);
    // main now points at a root changeset that shares nothing with the base.
    mock.seed(None, &file("other\n"), &[]);
    let st = leep.json(wc.path(), &["status"]);
    assert_eq!(st["on_target"], false, "{st}");
    assert!(st["ahead"].is_null(), "{st}");
    assert!(st.get("behind").is_none(), "{st}");
    let out = leep.ok(wc.path(), &["status"]);
    assert!(out.contains("base shares no history with main"), "{out}");
}

fn base_of(leep: &Leep, dir: &Path) -> String {
    leep.json(dir, &["status"])["base"]
        .as_str()
        .unwrap()
        .to_string()
}

#[test]
fn sync_no_rebase_refuses_to_drop_a_local_commit() {
    let leep = Leep::new();
    let mock = Mock::start();
    let (wc, local, _) = forked(&leep, &mock);
    let out = leep.run(wc.path(), &["sync", "--no-rebase"]);
    let err = text(&out.stderr);
    assert_eq!(out.status.code(), Some(1), "{err}");
    assert!(err.contains(&local[..12]), "{err}");
    assert!(err.contains("not on main"), "{err}");
    assert!(err.contains("`leep sync`"), "{err}");
    assert!(err.contains("--discard"), "{err}");
    assert_eq!(base_of(&leep, wc.path()), local);
    assert_eq!(
        std::fs::read_to_string(wc.path().join("local.txt")).unwrap(),
        "mine\n"
    );
}

#[test]
fn sync_no_rebase_discard_abandons_the_local_commit_and_names_it() {
    let leep = Leep::new();
    let mock = Mock::start();
    let (wc, local, head) = forked(&leep, &mock);
    let out = leep.run(wc.path(), &["sync", "--no-rebase", "--discard"]);
    let err = text(&out.stderr);
    assert_eq!(out.status.code(), Some(0), "{err}");
    assert!(err.contains(&local[..12]), "{err}");
    assert_eq!(base_of(&leep, wc.path()), head.to_string());
    assert!(!wc.path().join("local.txt").exists());
}

#[test]
fn sync_no_rebase_still_moves_a_base_that_is_on_the_target() {
    let leep = Leep::new();
    let mock = Mock::start();
    let m1 = mock.seed(None, &file("1\n"), &[]);
    let wc = tempfile::tempdir().unwrap();
    leep.ok(wc.path(), &["--server", &mock.url, "init", "."]);
    let m2 = mock.seed(Some(m1), &file("2\n"), &[]);
    let out = leep.run(wc.path(), &["sync", "--no-rebase"]);
    assert_eq!(out.status.code(), Some(0), "{}", text(&out.stderr));
    assert_eq!(base_of(&leep, wc.path()), m2.to_string());
    assert_eq!(
        std::fs::read_to_string(wc.path().join("a.txt")).unwrap(),
        "2\n"
    );
}

#[test]
fn sync_discard_needs_no_rebase() {
    let leep = Leep::new();
    let mock = Mock::start();
    let (wc, local, _) = forked(&leep, &mock);
    let out = leep.run(wc.path(), &["sync", "--discard"]);
    assert_eq!(out.status.code(), Some(2), "{}", text(&out.stderr));
    assert_eq!(base_of(&leep, wc.path()), local);
}

#[test]
fn status_on_a_branch_counts_what_main_lacks() {
    let leep = Leep::new();
    let mock = Mock::start();
    let root = mock.seed(None, &file("0\n"), &[]);
    let own = |parent, body| mock.seed(Some(parent), &[("b.txt", body, FileKind::Regular)], &[]);
    let old_tip = own(root, "mine\n");
    let mut main = root;
    for body in ["1\n", "2\n", "3\n"] {
        main = mock.seed(Some(main), &file(body), &[]);
    }
    let rebased = own(main, "mine\n");
    {
        let mut d = mock.data.lock().unwrap();
        d.refs.insert("main".into(), main);
        d.refs.insert("review/x".into(), old_tip);
    }
    let wc = tempfile::tempdir().unwrap();
    let w = wc.path();
    leep.ok(
        w,
        &["--server", &mock.url, "init", "--ref", "review/x", "."],
    );

    leep.ok(w, &["checkout", &rebased.to_string()]);
    let out = leep.ok(w, &["status"]);
    assert!(
        out.contains("base is 4 commits ahead (1 of its own), 1 commit behind review/x"),
        "{out}"
    );
    let st = leep.json(w, &["status"]);
    assert_eq!(st["ahead"], 4, "{st}");
    assert_eq!(st["ahead_not_on_main"], 1, "{st}");
    assert_eq!(st["ahead_own"], 1, "{st}");

    leep.ok(w, &["checkout", "main"]);
    let out = leep.ok(w, &["status"]);
    assert!(out.contains("3 commits ahead (all on main),"), "{out}");

    // Nothing to tell apart: every commit ahead is the branch's own.
    mock.data
        .lock()
        .unwrap()
        .refs
        .insert("review/x".into(), main);
    leep.ok(w, &["checkout", &rebased.to_string()]);
    let out = leep.ok(w, &["status"]);
    assert!(
        out.contains("base is 1 commit ahead of review/x\n"),
        "{out}"
    );
}

/// The server rebased the land and then would not serve a file of the new
/// head: the land is done, so it is reported as one, in one JSON document.
#[test]
fn a_land_the_working_copy_cannot_follow_is_still_a_land() {
    for json in [false, true] {
        // A cache of its own each time: the file must be asked for.
        let (leep, mock) = (Leep::new(), Mock::start());
        let (wc, local, head) = forked(&leep, &mock);
        let w = wc.path();
        let blob = leep_core::Hash::of_blob(b"3\n");
        mock.data.lock().unwrap().fail_blobs.insert(blob);
        let out = leep.run(w, if json { &["--json", "land"] } else { &["land"] });
        mock.data.lock().unwrap().fail_blobs.clear();
        let (stdout, stderr) = (text(&out.stdout), text(&out.stderr));
        assert_eq!(out.status.code(), Some(0), "{stdout}{stderr}");
        let landed = mock.data.lock().unwrap().refs["main"];
        assert_ne!(landed, head, "it landed");
        assert!(
            stderr.contains("warning: it landed, but the working copy could not move"),
            "{stderr}"
        );
        if json {
            let v: serde_json::Value = serde_json::from_str(&stdout).expect("one document");
            assert_eq!(v["landed"], landed.to_string(), "{v}");
            assert!(v["working_copy_error"].is_string(), "{v}");
        } else {
            assert!(
                stdout.contains(&format!("Landed {landed} on main")),
                "{stdout}"
            );
        }
        assert_eq!(
            leep.json(w, &["status"])["base"],
            local,
            "still on its commit"
        );
        leep.ok(w, &["checkout", &landed.to_string()]);
        assert_eq!(std::fs::read_to_string(w.join("a.txt")).unwrap(), "3\n");
    }
}

/// A conflict answer whose local rebase cannot fetch a file (one main
/// changed and the stack did not; the conflicting file is written from the
/// server's marker text): nothing landed, the working copy is as it was,
/// `--json` prints one document (the error), and landing again once the
/// server serves the file gives the conflict.
#[test]
fn a_conflict_the_working_copy_cannot_take_is_one_error() {
    for json in [false, true] {
        let (leep, mock) = (Leep::new(), Mock::start());
        let m1 = mock.seed(None, &file("1\n"), &[]);
        let wc = tempfile::tempdir().unwrap();
        let w = wc.path();
        leep.ok(w, &["--server", &mock.url, "init", "."]);
        std::fs::write(w.join("a.txt"), "mine\n").unwrap();
        let local = leep.ok(w, &["commit", "-m", "local"]).trim().to_string();
        let theirs = [
            ("a.txt", "2\n", FileKind::Regular),
            ("b.txt", "b on main\n", FileKind::Regular),
        ];
        let m2 = mock.seed(Some(m1), &theirs, &[]);
        let blob = leep_core::Hash::of_blob(b"b on main\n");
        mock.data.lock().unwrap().fail_blobs.insert(blob);
        let land: &[&str] = if json { &["--json", "land"] } else { &["land"] };
        let out = leep.run(w, land);
        mock.data.lock().unwrap().fail_blobs.clear();
        let (stdout, stderr) = (text(&out.stdout), text(&out.stderr));
        assert_eq!(out.status.code(), Some(3), "{stdout}{stderr}");
        assert_eq!(mock.data.lock().unwrap().refs["main"], m2, "nothing landed");
        if json {
            let v: serde_json::Value = serde_json::from_str(&stdout).expect("one document");
            let hint = v["error"]["hint"].as_str().unwrap_or_default();
            assert!(hint.contains("nothing landed"), "{v}");
        } else {
            assert!(stderr.contains("nothing landed"), "{stderr}");
        }
        let st = leep.json(w, &["status"]);
        assert_eq!(st["base"], local.as_str(), "{st}");
        assert_eq!(st["changes"], serde_json::json!([]), "{st}");
        assert_eq!(std::fs::read_to_string(w.join("a.txt")).unwrap(), "mine\n");

        let out = leep.run(w, &["--json", "land"]);
        assert_eq!(out.status.code(), Some(5), "{}", text(&out.stderr));
        let v: serde_json::Value = serde_json::from_slice(&out.stdout).expect("one document");
        assert_eq!(v["conflicts"].as_array().map(Vec::len), Some(1), "{v}");
    }
}

/// A clean copy whose target moved on since its checkout: still on the
/// target (its base is in the target's history), and said to be behind,
/// with what to run.
#[test]
fn status_of_a_base_behind_its_target_says_so() {
    let leep = Leep::patient();
    let mock = Mock::start();
    let m1 = mock.seed(None, &file("1\n"), &[]);
    let wc = tempfile::tempdir().unwrap();
    leep.ok(wc.path(), &["--server", &mock.url, "init", "."]);
    let st = leep.json(wc.path(), &["status"]);
    assert_eq!(st["on_target"], true, "{st}");
    assert!(st.get("behind").is_none(), "at the head: {st}");
    let out = leep.ok(wc.path(), &["status"]);
    assert!(!out.contains("behind"), "{out}");

    let m2 = mock.seed(Some(m1), &file("2\n"), &[]);
    mock.seed(Some(m2), &file("3\n"), &[]);
    let st = leep.json(wc.path(), &["status"]);
    assert_eq!(st["on_target"], true, "{st}");
    assert_eq!(st["behind"], 2, "{st}");
    assert!(st.get("ahead").is_none_or(|a| a.is_null()), "{st}");
    let out = leep.ok(wc.path(), &["status"]);
    assert!(
        out.contains("base is 2 commits behind main; `leep sync` moves it to the head"),
        "{out}"
    );
    assert!(out.contains("working copy clean"), "{out}");
}

/// A server slow to answer the count costs status at most a moment, and
/// the line still says behind, without a number.
#[test]
fn status_behind_a_slow_server_says_behind_without_a_count() {
    let leep = Leep::new();
    let mock = Mock::start();
    let m1 = mock.seed(None, &file("1\n"), &[]);
    let wc = tempfile::tempdir().unwrap();
    leep.ok(wc.path(), &["--server", &mock.url, "init", "."]);
    mock.seed(Some(m1), &file("2\n"), &[]);
    mock.data.lock().unwrap().log_delay = Some(std::time::Duration::from_secs(5));
    let started = std::time::Instant::now();
    let out = leep.ok(wc.path(), &["status"]);
    let took = started.elapsed();
    assert!(
        out.contains("base is behind main; `leep sync` moves it to the head"),
        "{out}"
    );
    assert!(took < std::time::Duration::from_secs(3), "took {took:?}");
    let st = leep.json(wc.path(), &["status"]);
    assert_eq!(st["on_target"], true, "{st}");
    assert!(st.get("behind").is_none(), "{st}");
}

/// Where `leep sync` refuses (a merge left to finish) or would move the
/// copy off what is being tested (a bisect), the line says only how far
/// behind the base is.
#[test]
fn status_behind_with_work_unfinished_does_not_advise_sync() {
    // A merge stopped at a conflict, its base behind main.
    let leep = Leep::patient();
    let mock = Mock::start();
    let m0 = mock.seed(None, &file("0\n"), &[]);
    let m1 = mock.seed(Some(m0), &file("1\n"), &[]);
    mock.seed_on("side", Some(m0), &file("side\n"), &[]);
    let wc = tempfile::tempdir().unwrap();
    leep.ok(wc.path(), &["--server", &mock.url, "init", "."]);
    let m2 = mock.seed(Some(m1), &file("2\n"), &[]);
    mock.seed(Some(m2), &file("3\n"), &[]);
    let merged = leep.run(wc.path(), &["merge", "side"]);
    assert!(!merged.status.success(), "{}", text(&merged.stdout));
    let st = leep.json(wc.path(), &["status"]);
    assert!(!st["merging"].is_null(), "{st}");
    assert_eq!(st["behind"], 2, "{st}");
    let out = leep.ok(wc.path(), &["status"]);
    assert!(out.contains("base is 2 commits behind main\n"), "{out}");
    assert!(!out.contains("leep sync"), "{out}");

    // A bisect testing a revision below main's head.
    let leep = Leep::patient();
    let mock = Mock::start();
    let m1 = mock.seed(None, &file("1\n"), &[]);
    let m2 = mock.seed(Some(m1), &file("2\n"), &[]);
    let m3 = mock.seed(Some(m2), &file("3\n"), &[]);
    let m4 = mock.seed(Some(m3), &file("4\n"), &[]);
    let wc = tempfile::tempdir().unwrap();
    leep.ok(wc.path(), &["--server", &mock.url, "init", "."]);
    leep.ok(
        wc.path(),
        &["bisect", "start", &m4.to_string(), &m1.to_string()],
    );
    let st = leep.json(wc.path(), &["status"]);
    assert!(st["behind"].as_u64().is_some_and(|n| n >= 1), "{st}");
    let out = leep.ok(wc.path(), &["status"]);
    assert!(out.contains("behind main\n"), "{out}");
    assert!(!out.contains("leep sync"), "{out}");
    leep.ok(wc.path(), &["bisect", "reset"]);
    let out = leep.ok(wc.path(), &["status"]);
    assert!(!out.contains("behind"), "{out}");
}
