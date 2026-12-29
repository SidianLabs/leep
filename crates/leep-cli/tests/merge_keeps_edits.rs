//! `leep merge`, `cherry-pick` and `revert` with uncommitted changes: they
//! go on when none is on a path they write, keep those changes as they
//! are and out of the commit that ends them, and refuse, naming them and
//! writing nothing, when one is (ADR 0019).
#![cfg(all(unix, debug_assertions))]

mod common;

use std::collections::BTreeMap;
use std::fs;
use std::io::{BufRead, BufReader, Write};
use std::path::Path;
use std::process::{Command, Output, Stdio};

use common::Mock;
use leep_core::{ChangesetId, FileKind};

const R: FileKind = FileKind::Regular;

fn leep(cache: &Path, dir: &Path) -> Command {
    let mut c = Command::new(env!("CARGO_BIN_EXE_leep"));
    for (k, _) in std::env::vars() {
        if k.starts_with("LEEP_") {
            c.env_remove(k);
        }
    }
    c.current_dir(dir)
        .env("LEEP_CACHE_DIR", cache)
        .env("LEEP_AUTHOR", "tester")
        .env("NO_COLOR", "1");
    c
}

fn text(b: &[u8]) -> String {
    String::from_utf8_lossy(b).into_owned()
}

fn ok(out: Output) -> (String, String) {
    assert!(
        out.status.success(),
        "exit {:?}\nstdout: {}\nstderr: {}",
        out.status.code(),
        text(&out.stdout),
        text(&out.stderr)
    );
    (text(&out.stdout), text(&out.stderr))
}

struct Wc {
    cache: tempfile::TempDir,
    dir: tempfile::TempDir,
}

impl Wc {
    fn new(mock: &Mock, prefix: Option<&str>) -> Wc {
        let (cache, dir) = (tempfile::tempdir().unwrap(), tempfile::tempdir().unwrap());
        let mut init = vec!["--server", mock.url.as_str(), "init"];
        if let Some(p) = prefix {
            init.extend(["--prefix", p]);
        }
        init.push(".");
        ok(leep(cache.path(), dir.path()).args(&init).output().unwrap());
        Wc { cache, dir }
    }

    fn run(&self, args: &[&str]) -> Output {
        leep(self.cache.path(), self.dir.path())
            .args(args)
            .output()
            .unwrap()
    }

    fn ok(&self, args: &[&str]) -> (String, String) {
        ok(self.run(args))
    }

    fn path(&self, rel: &str) -> std::path::PathBuf {
        self.dir.path().join(rel)
    }

    fn write(&self, rel: &str, body: &str) {
        let p = self.path(rel);
        fs::create_dir_all(p.parent().unwrap()).unwrap();
        fs::write(p, body).unwrap();
    }

    fn read(&self, rel: &str) -> String {
        fs::read_to_string(self.path(rel)).unwrap()
    }

    /// Every file on disk but `.leep`, with its content.
    fn disk(&self) -> BTreeMap<String, String> {
        let mut out = BTreeMap::new();
        let mut stack = vec![self.dir.path().to_path_buf()];
        while let Some(d) = stack.pop() {
            for e in fs::read_dir(&d).unwrap().flatten() {
                let p = e.path();
                if p.file_name().unwrap() == ".leep" {
                    continue;
                }
                if p.is_dir() {
                    stack.push(p);
                } else {
                    let rel = p.strip_prefix(self.dir.path()).unwrap();
                    out.insert(
                        rel.to_string_lossy().replace('\\', "/"),
                        fs::read_to_string(&p).unwrap(),
                    );
                }
            }
        }
        out
    }

    /// `leep --json status`: the base and each change as `(path, change)`.
    fn status(&self) -> (String, Vec<(String, String)>) {
        let (out, _) = self.ok(&["--json", "status"]);
        let v: serde_json::Value = serde_json::from_str(&out).unwrap();
        let changes = v["changes"]
            .as_array()
            .unwrap()
            .iter()
            .map(|c| {
                (
                    c["path"].as_str().unwrap().to_string(),
                    c["status"].as_str().unwrap().to_string(),
                )
            })
            .collect();
        (v["base"].as_str().unwrap_or_default().to_string(), changes)
    }
}

impl Wc {
    fn json(&self, args: &[&str]) -> serde_json::Value {
        let mut all = vec!["--json"];
        all.extend_from_slice(args);
        let out = self.run(&all);
        serde_json::from_slice(&out.stdout)
            .unwrap_or_else(|e| panic!("{args:?}: {e}: {}", text(&out.stderr)))
    }

    fn head(&self) -> String {
        self.status().0
    }
}

/// Paths of `leep --json diff FROM TO`.
fn diff_paths(wc: &Wc, from: &str, to: &str) -> Vec<String> {
    wc.json(&["diff", from, to])["entries"]
        .as_array()
        .unwrap()
        .iter()
        .map(|e| e["path"].as_str().unwrap().to_string())
        .collect()
}

struct Repo {
    mock: Mock,
    /// The common base.
    base: ChangesetId,
    /// Other's head.
    other: ChangesetId,
}

/// `main`: a.txt, b.txt, keep.txt, then a commit of its own (`ours`).
/// `other` from the base: `changes` over it. With `conflict`, both change
/// a.txt.
fn repo(changes: &[(&str, &str)], conflict: bool) -> (Repo, Wc) {
    let mock = Mock::start();
    let base = mock.seed(
        None,
        &[
            ("a.txt", "a\n", R),
            ("b.txt", "b\n", R),
            ("keep.txt", "keep\n", R),
        ],
        &[],
    );
    let f: Vec<(&str, &str, FileKind)> = changes.iter().map(|(p, b)| (*p, *b, R)).collect();
    let other = mock.seed_on("other", Some(base), &f, &[]);
    let ours = if conflict { "ours\n" } else { "a\n" };
    mock.seed(
        Some(base),
        &[("a.txt", ours, R), ("ours.txt", "ours\n", R)],
        &[],
    );
    let wc = Wc::new(&mock, None);
    (Repo { mock, base, other }, wc)
}

const CLEAN: &[(&str, &str)] = &[("b.txt", "theirs b\n")];
const CONFLICTS: &[(&str, &str)] = &[
    ("a.txt", "theirs\n"),
    ("c.txt", "new\n"),
    ("d/e.txt", "deep\n"),
];

/// A clean merge goes on with an edit it does not touch, keeps it, and
/// its commit holds what the same merge in a clean copy holds.
#[test]
fn a_clean_merge_keeps_an_edit_and_leaves_it_out_of_its_commit() {
    let (r, wc) = repo(CLEAN, false);
    wc.write("keep.txt", "mine\n");
    wc.write("notes.txt", "my new file\n");
    let (_, err) = wc.ok(&["merge", "other"]);
    assert!(
        err.contains("Kept 2 uncommitted changes the merge does not touch"),
        "{err}"
    );
    assert_eq!(wc.read("keep.txt"), "mine\n");
    assert_eq!(wc.read("b.txt"), "theirs b\n");
    let (merged, changes) = wc.status();
    assert_eq!(
        changes,
        [
            ("keep.txt".to_string(), "modified".to_string()),
            ("notes.txt".to_string(), "added".to_string())
        ]
    );
    let clean = Wc::new(&r.mock, None);
    clean.ok(&["merge", "other"]);
    assert!(diff_paths(&wc, &merged, &clean.head()).is_empty());
}

/// A fast-forward goes on with an edit it does not touch.
#[test]
fn a_fast_forward_keeps_an_edit() {
    let mock = Mock::start();
    let base = mock.seed(None, &[("a.txt", "a\n", R), ("keep.txt", "keep\n", R)], &[]);
    let wc = Wc::new(&mock, None);
    let other = mock.seed_on("other", Some(base), &[("a.txt", "theirs\n", R)], &[]);
    wc.write("keep.txt", "mine\n");
    let v = wc.json(&["merge", "other"]);
    assert_eq!(v["status"], "fast_forward", "{v}");
    assert_eq!(v["kept_aside"], serde_json::json!(["keep.txt"]), "{v}");
    assert_eq!(wc.read("keep.txt"), "mine\n");
    assert_eq!(wc.head(), other.to_string());
}

/// An edit on a path the merge writes, a file where it puts one, a folder
/// where it puts a file and a file where it needs a folder refuse it,
/// named, with nothing written and no merge in progress.
#[test]
fn a_merge_refuses_what_it_would_overwrite() {
    for (changes, conflict, path, body) in [
        (CLEAN, false, "b.txt", "mine\n"),
        (CONFLICTS, true, "a.txt", "mine\n"),
        (CONFLICTS, true, "c.txt", "an untracked file\n"),
        (
            CONFLICTS,
            true,
            "c.txt/below.txt",
            "a folder where a file goes\n",
        ),
        (CONFLICTS, true, "d", "a file where a folder goes\n"),
    ] {
        let (_r, wc) = repo(changes, conflict);
        wc.write(path, body);
        wc.write("keep.txt", "mine\n");
        let before = wc.disk();
        let out = wc.run(&["merge", "other"]);
        let err = text(&out.stderr);
        assert_eq!(out.status.code(), Some(1), "{path}: {err}");
        assert!(err.contains(path), "{path}: {err}");
        assert!(err.contains("nothing was written"), "{path}: {err}");
        assert_eq!(wc.disk(), before, "{path}");
        let st = wc.json(&["status"]);
        assert!(st.get("merging").is_none(), "{path}: {st}");
    }
}

/// A merge that stops on conflicts goes on with an edit it does not touch,
/// says so, and status names it; the commit that ends the merge leaves it
/// out, also after another edit of it during the merge, and names it; it
/// stays uncommitted.
#[test]
fn the_commit_that_ends_a_merge_leaves_the_kept_edit_out() {
    let (_r, wc) = repo(CONFLICTS, true);
    let ours = wc.head();
    wc.write("keep.txt", "mine\n");
    let out = wc.run(&["merge", "other"]);
    let err = text(&out.stderr);
    assert_eq!(out.status.code(), Some(5), "{err}");
    assert!(
        err.contains("Kept 1 uncommitted change the merge does not touch, as they are: keep.txt; the commit that ends the merge leaves them out"),
        "{err}"
    );
    let (st, _) = wc.ok(&["status"]);
    assert!(st.contains("left out of the merge: keep.txt"), "{st}");
    let v = wc.json(&["status"]);
    assert_eq!(v["kept_aside"], serde_json::json!(["keep.txt"]), "{v}");

    wc.write("a.txt", "resolved\n");
    wc.ok(&["resolve", "a.txt"]);
    // A path given to the commit that holds only the kept edit.
    let out = wc.run(&["commit", "keep.txt", "-m", "x"]);
    let err = text(&out.stderr);
    assert!(!out.status.success(), "{err}");
    assert!(
        err.contains("changes made before the merge started"),
        "{err}"
    );
    wc.write("keep.txt", "mine, edited again\n");
    let (_, err) = wc.ok(&["commit", "-m", "merge other"]);
    assert!(
        err.contains(
            "Left out of this commit, as they were uncommitted when the merge started: keep.txt"
        ),
        "{err}"
    );
    let (merged, changes) = wc.status();
    assert_eq!(changes, [("keep.txt".to_string(), "modified".to_string())]);
    assert_eq!(wc.read("keep.txt"), "mine, edited again\n");
    let mut paths = diff_paths(&wc, &ours, &merged);
    paths.sort();
    assert_eq!(paths, ["a.txt", "c.txt", "d/e.txt"]);
}

/// `merge --abort` keeps the edit made before the merge, does not call it
/// discarded and keeps no copy of it.
#[test]
fn an_abort_keeps_the_edit_made_before_the_merge() {
    let (_r, wc) = repo(CONFLICTS, true);
    wc.write("keep.txt", "mine\n");
    let out = wc.run(&["merge", "other"]);
    assert_eq!(out.status.code(), Some(5), "{}", text(&out.stderr));
    let v = wc.json(&["merge", "--abort"]);
    // The merge's own paths are this ref's abort's to name; keep.txt is
    // not among them, nor among the copies.
    let has = |k: &str| {
        v[k].as_array()
            .is_some_and(|a| a.iter().any(|p| p == "keep.txt"))
    };
    assert!(!has("discarded_paths"), "{v}");
    assert_eq!(v["kept_paths"], serde_json::json!(["keep.txt"]), "{v}");
    let saved = v["saved"]["files"].as_array().cloned().unwrap_or_default();
    assert!(!saved.iter().any(|p| p == "keep.txt"), "{v}");
    assert_eq!(wc.read("keep.txt"), "mine\n");
    assert!(!wc.path("c.txt").exists());
}

/// A cherry-pick and a revert go on with an edit they do not touch, and
/// keep it out of what they make.
#[test]
fn a_pick_and_a_revert_keep_an_edit() {
    let (r, wc) = repo(CLEAN, false);
    wc.write("keep.txt", "mine\n");
    let before = wc.head();
    let (_, err) = wc.ok(&["cherry-pick", &r.other.to_string()]);
    assert!(err.contains("the cherry-pick does not touch"), "{err}");
    let picked = wc.head();
    assert_eq!(diff_paths(&wc, &before, &picked), ["b.txt"]);
    let (_, err) = wc.ok(&["revert", &picked]);
    assert!(err.contains("the revert does not touch"), "{err}");
    assert_eq!(diff_paths(&wc, &picked, &wc.head()), ["b.txt"]);
    assert_eq!(wc.read("keep.txt"), "mine\n");
    let (_, changes) = wc.status();
    assert_eq!(changes, [("keep.txt".to_string(), "modified".to_string())]);
    let _ = r.base;
}

/// An edit made after the merge looked, to a file it is about to write,
/// stops it there before that write, and is kept; so is the edit it went
/// on with.
#[test]
fn an_edit_between_the_look_and_the_write_stops_the_merge() {
    let (_r, wc) = repo(CONFLICTS, true);
    wc.write("keep.txt", "mine\n");
    let mut child = leep(wc.cache.path(), wc.dir.path())
        .env("LEEP_DEBUG_WAIT_BEFORE_WRITE", "c.txt")
        .args(["merge", "other"])
        .stdin(Stdio::piped())
        .stdout(Stdio::null())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    let mut err = BufReader::new(child.stderr.take().unwrap());
    let mut seen = String::new();
    loop {
        let mut line = String::new();
        assert!(err.read_line(&mut line).unwrap() > 0, "ended: {seen}");
        seen.push_str(&line);
        if line.contains("waiting before writing c.txt") {
            break;
        }
    }
    wc.write("c.txt", "made by hand meanwhile\n");
    child.stdin.take().unwrap().write_all(b"\n").unwrap();
    let mut rest = String::new();
    std::io::Read::read_to_string(&mut err, &mut rest).unwrap();
    let status = child.wait().unwrap();
    assert!(!status.success(), "{seen}{rest}");
    assert!(
        rest.contains("c.txt changed while leep was writing files"),
        "{rest}"
    );
    assert_eq!(wc.read("c.txt"), "made by hand meanwhile\n");
    assert_eq!(wc.read("keep.txt"), "mine\n");
}

/// A sparse copy: a file on disk outside its prefixes, at a path the
/// merge changes, is never written (the merge carries changes outside the
/// prefixes without writing them) nor committed (the commit takes them
/// from the server).
#[test]
fn a_file_outside_a_sparse_copy_is_neither_written_nor_committed() {
    let mock = Mock::start();
    let base = mock.seed(
        None,
        &[("src/x.txt", "x\n", R), ("docs/y.txt", "y\n", R)],
        &[],
    );
    mock.seed_on(
        "other",
        Some(base),
        &[
            ("docs/y.txt", "theirs\n", R),
            ("src/x.txt", "theirs x\n", R),
        ],
        &[],
    );
    mock.seed(Some(base), &[("src/x.txt", "ours x\n", R)], &[]);
    let wc = Wc::new(&mock, Some("src"));
    let ours = wc.head();
    assert!(!wc.path("docs").exists());
    wc.write("docs/y.txt", "mine, outside the prefix\n");
    let out = wc.run(&["merge", "other"]);
    assert_eq!(out.status.code(), Some(5), "{}", text(&out.stderr));
    assert_eq!(wc.read("docs/y.txt"), "mine, outside the prefix\n");
    wc.write("src/x.txt", "resolved\n");
    wc.ok(&["resolve", "src/x.txt"]);
    wc.ok(&["commit", "-m", "merge other"]);
    assert_eq!(wc.read("docs/y.txt"), "mine, outside the prefix\n");
    let merged = wc.head();
    let (out, _) = wc.ok(&["cat", &format!("{merged}:docs/y.txt")]);
    assert_eq!(out, "theirs\n");
    let mut paths = diff_paths(&wc, &ours, &merged);
    paths.sort();
    assert_eq!(paths, ["docs/y.txt", "src/x.txt"]);
}

/// What a merge in the kill tests does: clean, a fast-forward, or one that
/// stops on a conflict.
#[derive(Clone, Copy, Debug)]
enum Kind {
    Clean,
    FastForward,
    Conflict,
}

/// Where the kill tests stop it.
#[derive(Clone, Copy, Debug)]
enum Point {
    BeforeFirstWrite,
    BetweenWrites,
    BeforeLastSave,
}

/// `main`: a.txt, b.txt, keep.txt, del.txt; `other` from there changes
/// b.txt and adds c.txt (and a.txt, for a conflict). Main has a commit of
/// its own unless it is to fast-forward. Gives the paths the merge writes,
/// in the order it writes them.
fn kill_repo(kind: Kind) -> (Mock, Wc, Vec<&'static str>) {
    let mock = Mock::start();
    let base = mock.seed(
        None,
        &[
            ("a.txt", "a\n", R),
            ("b.txt", "b\n", R),
            ("keep.txt", "keep\n", R),
            ("del.txt", "del\n", R),
        ],
        &[],
    );
    let mut theirs = vec![("b.txt", "theirs b\n", R), ("c.txt", "new c\n", R)];
    match kind {
        Kind::FastForward => {}
        Kind::Clean => {
            mock.seed(Some(base), &[("ours.txt", "ours\n", R)], &[]);
        }
        Kind::Conflict => {
            theirs.push(("a.txt", "theirs a\n", R));
            mock.seed(
                Some(base),
                &[("a.txt", "ours a\n", R), ("ours.txt", "ours\n", R)],
                &[],
            );
        }
    }
    mock.seed_on("other", Some(base), &theirs, &[]);
    let wc = Wc::new(&mock, None);
    let writes = match kind {
        Kind::Conflict => vec!["a.txt", "b.txt", "c.txt"],
        _ => vec!["b.txt", "c.txt"],
    };
    (mock, wc, writes)
}

/// The three uncommitted changes each kill test keeps: an edit, a
/// deletion and an untracked file, none on a path the merge writes.
fn make_kept(wc: &Wc) {
    wc.write("keep.txt", "mine\n");
    fs::remove_file(wc.path("del.txt")).unwrap();
    wc.write("u.txt", "untracked\n");
}

fn kept_status() -> Vec<(String, String)> {
    [
        ("del.txt", "deleted"),
        ("keep.txt", "modified"),
        ("u.txt", "added"),
    ]
    .iter()
    .map(|(p, c)| (p.to_string(), c.to_string()))
    .collect()
}

#[track_caller]
fn assert_kept(wc: &Wc, what: &str) {
    assert_eq!(wc.read("keep.txt"), "mine\n", "{what}");
    assert!(!wc.path("del.txt").exists(), "{what}");
    assert_eq!(wc.read("u.txt"), "untracked\n", "{what}");
}

/// Run `args` and kill it at `point`: just before it writes that path, or
/// at a test point of its own.
fn killed_at(wc: &Wc, args: &[&str], point: &str) {
    let mut child = leep(wc.cache.path(), wc.dir.path())
        .env("LEEP_DEBUG_PAUSE_BEFORE_WRITE", point)
        .args(args)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    let mut err = BufReader::new(child.stderr.take().unwrap());
    let mut seen = String::new();
    loop {
        let mut line = String::new();
        if err.read_line(&mut line).unwrap() == 0 {
            let _ = child.wait();
            panic!("{args:?} ended before {point}: {seen}");
        }
        seen.push_str(&line);
        if line.contains(&format!("paused before writing {point}")) {
            break;
        }
    }
    child.kill().unwrap();
    child.wait().unwrap();
}

/// A clean merge, a fast-forward and a merge that stops on a conflict,
/// killed before the first write, between two writes and after the last
/// before the final save, with an edit, a deletion and an untracked file
/// kept: the refusal names the merge's own abort, which writes only the
/// merge's paths; after it, and after the merge run again, the three are
/// as before and status lists exactly them (and the merge's paths).
#[test]
fn a_killed_merge_is_given_up_by_its_abort_and_keeps_the_rest() {
    for kind in [Kind::Clean, Kind::FastForward, Kind::Conflict] {
        for point in [
            Point::BeforeFirstWrite,
            Point::BetweenWrites,
            Point::BeforeLastSave,
        ] {
            let what = format!("{kind:?} {point:?}");
            let (_mock, wc, writes) = kill_repo(kind);
            let start = wc.head();
            let before: BTreeMap<String, String> = wc.disk();
            make_kept(&wc);
            let at = match point {
                Point::BeforeFirstWrite => writes[0],
                Point::BetweenWrites => writes[1],
                Point::BeforeLastSave => leep_cli::overlay::OVERLAY_WRITTEN,
            };
            killed_at(&wc, &["merge", "other"], at);

            let out = wc.run(&["commit", "-m", "x"]);
            let err = text(&out.stderr);
            assert!(!out.status.success(), "{what}: {err}");
            assert!(err.contains("`leep merge --abort`"), "{what}: {err}");
            assert!(!err.contains("checkout --force"), "{what}: {err}");

            let v = wc.json(&["merge", "--abort"]);
            assert_eq!(v["status"], "aborted", "{what}: {v}");
            assert_kept(&wc, &what);
            let (base, changes) = wc.status();
            assert_eq!(base, start, "{what}");
            assert_eq!(changes, kept_status(), "{what}");
            for p in &writes {
                assert_eq!(
                    fs::read_to_string(wc.path(p)).ok(),
                    before.get(*p).cloned(),
                    "{what}: {p}"
                );
            }

            let out = wc.run(&["merge", "other"]);
            let code = match kind {
                Kind::Conflict => 5,
                _ => 0,
            };
            assert_eq!(
                out.status.code(),
                Some(code),
                "{what}: {}",
                text(&out.stderr)
            );
            assert_kept(&wc, &what);
            let (_, mut changes) = wc.status();
            changes.retain(|(p, _)| !writes.contains(&p.as_str()));
            assert_eq!(changes, kept_status(), "{what}");
        }
    }
}

/// A path the killed clean merge wrote and the user edited after the
/// kill, and one it had not reached that the user created: the abort
/// keeps both as they are and says so; the path it reached and nobody
/// touched goes back.
#[test]
fn the_abort_of_a_killed_clean_merge_keeps_what_was_edited_after_the_kill() {
    let (_mock, wc, _) = kill_repo(Kind::Clean);
    make_kept(&wc);
    killed_at(&wc, &["merge", "other"], "c.txt");
    assert_eq!(wc.read("b.txt"), "theirs b\n");
    wc.write("b.txt", "edited after the kill\n");
    wc.write("c.txt", "made by hand\n");
    let v = wc.json(&["merge", "--abort"]);
    assert_eq!(v["status"], "aborted", "{v}");
    assert_eq!(
        v["not_reached_paths"],
        serde_json::json!(["b.txt", "c.txt"]),
        "{v}"
    );
    assert_eq!(wc.read("b.txt"), "edited after the kill\n");
    assert_eq!(wc.read("c.txt"), "made by hand\n");
    assert_kept(&wc, "after the abort");
}

/// The way back of a killed clean merge is the merge's own abort: a pick's
/// names it, and an older state without the record still names
/// `checkout --force`.
#[test]
fn a_killed_clean_merge_is_not_a_pick() {
    let (_mock, wc, _) = kill_repo(Kind::Clean);
    killed_at(&wc, &["merge", "other"], "c.txt");
    let out = wc.run(&["cherry-pick", "--abort"]);
    let err = text(&out.stderr);
    assert!(!out.status.success(), "{err}");
    assert!(err.contains("a merge was cut off while writing"), "{err}");
    assert!(err.contains("`leep merge --abort`"), "{err}");
    // What an older leep wrote: no record of the merge.
    let state = wc.path(".leep/state.json");
    let mut v: serde_json::Value = serde_json::from_slice(&fs::read(&state).unwrap()).unwrap();
    v["overlaying"]
        .as_object_mut()
        .unwrap()
        .remove("clean_op")
        .expect("the record");
    fs::write(&state, serde_json::to_vec(&v).unwrap()).unwrap();
    let out = wc.run(&["commit", "-m", "x"]);
    let err = text(&out.stderr);
    assert!(err.contains("leep checkout --force"), "{err}");
    let out = wc.run(&["merge", "--abort"]);
    assert!(text(&out.stderr).contains("no merge is in progress"));
}

/// A killed clean cherry-pick and revert are given up by their own abort.
#[test]
fn a_killed_clean_pick_or_revert_is_given_up_by_its_abort() {
    let (r, wc) = repo(&[("b.txt", "theirs b\n"), ("c.txt", "new c\n")], false);
    wc.write("keep.txt", "mine\n");
    let start = wc.head();
    killed_at(&wc, &["cherry-pick", &r.other.to_string()], "c.txt");
    let out = wc.run(&["commit", "-m", "x"]);
    assert!(text(&out.stderr).contains("`leep cherry-pick --abort`"));
    let v = wc.json(&["cherry-pick", "--abort"]);
    assert_eq!(v["status"], "aborted", "{v}");
    assert_eq!(wc.head(), start);
    assert_eq!(wc.read("b.txt"), "b\n");
    assert!(!wc.path("c.txt").exists());
    assert_eq!(wc.read("keep.txt"), "mine\n");

    wc.ok(&["cherry-pick", &r.other.to_string()]);
    let picked = wc.head();
    killed_at(&wc, &["revert", &picked], "c.txt");
    let out = wc.run(&["merge", "--abort"]);
    assert!(text(&out.stderr).contains("`leep revert --abort`"));
    wc.ok(&["revert", "--abort"]);
    assert_eq!(wc.head(), picked);
    assert_eq!(wc.read("c.txt"), "new c\n");
    let (_, changes) = wc.status();
    assert_eq!(changes, [("keep.txt".to_string(), "modified".to_string())]);
}

/// A change made after the merge stopped, on a path it did not write, goes
/// into the merge commit and is named; an ordinary resolved merge names
/// nothing more.
#[test]
fn the_merge_commit_names_what_changed_since_the_merge_started() {
    for late in [false, true] {
        let (_r, wc) = repo(CONFLICTS, true);
        let ours = wc.head();
        wc.write("keep.txt", "mine\n");
        let out = wc.run(&["merge", "other"]);
        assert_eq!(out.status.code(), Some(5), "{}", text(&out.stderr));
        wc.write("a.txt", "resolved\n");
        wc.ok(&["resolve", "a.txt"]);
        if late {
            wc.write("ours.txt", "changed during the merge\n");
        }
        let out = wc.run(&["--json", "commit", "-m", "merge other"]);
        let err = text(&out.stderr);
        assert!(out.status.success(), "{err}");
        let v: serde_json::Value = serde_json::from_slice(&out.stdout).unwrap();
        assert_eq!(v["left_out_paths"], serde_json::json!(["keep.txt"]), "{v}");
        let merged = wc.head();
        if late {
            assert_eq!(
                v["changed_since_paths"],
                serde_json::json!(["ours.txt"]),
                "{v}"
            );
            assert!(diff_paths(&wc, &ours, &merged).contains(&"ours.txt".to_string()));
        } else {
            assert!(v.get("changed_since_paths").is_none(), "{v}");
        }
    }
    // The same in words.
    let (_r, wc) = repo(CONFLICTS, true);
    let out = wc.run(&["merge", "other"]);
    assert_eq!(out.status.code(), Some(5));
    wc.write("a.txt", "resolved\n");
    wc.ok(&["resolve", "a.txt"]);
    wc.write("ours.txt", "changed during the merge\n");
    let (_, err) = wc.ok(&["commit", "-m", "merge other"]);
    assert!(
        err.contains("Also in this commit, changed since the merge started: ours.txt"),
        "{err}"
    );
}

/// A kept deletion and a kept untracked file stay out of the commit that
/// ends the merge, named, and stay as they were.
#[test]
fn a_kept_deletion_and_untracked_file_stay_out_of_the_merge_commit() {
    let (_r, wc) = repo(CONFLICTS, true);
    let ours = wc.head();
    fs::remove_file(wc.path("keep.txt")).unwrap();
    wc.write("u.txt", "untracked\n");
    let out = wc.run(&["merge", "other"]);
    assert_eq!(out.status.code(), Some(5), "{}", text(&out.stderr));
    wc.write("a.txt", "resolved\n");
    wc.ok(&["resolve", "a.txt"]);
    let (_, err) = wc.ok(&["commit", "-m", "merge other"]);
    assert!(
        err.contains("Left out of this commit, as they were uncommitted when the merge started: keep.txt, u.txt"),
        "{err}"
    );
    let merged = wc.head();
    let mut paths = diff_paths(&wc, &ours, &merged);
    paths.sort();
    assert_eq!(paths, ["a.txt", "c.txt", "d/e.txt"]);
    let (_, changes) = wc.status();
    assert_eq!(
        changes,
        [
            ("keep.txt".to_string(), "deleted".to_string()),
            ("u.txt".to_string(), "added".to_string())
        ]
    );
    assert!(!wc.path("keep.txt").exists());
    assert_eq!(wc.read("u.txt"), "untracked\n");
}

fn chmod_x(p: &Path) {
    use std::os::unix::fs::PermissionsExt;
    fs::set_permissions(p, fs::Permissions::from_mode(0o755)).unwrap();
}

fn is_x(p: &Path) -> bool {
    use std::os::unix::fs::PermissionsExt;
    fs::metadata(p).unwrap().permissions().mode() & 0o111 != 0
}

#[track_caller]
fn refused_naming(wc: &Wc, path: &str, what: &str) {
    let before = wc.disk();
    let out = wc.run(&["merge", "other"]);
    let err = text(&out.stderr);
    assert_eq!(out.status.code(), Some(1), "{what}: {err}");
    assert!(err.contains(path), "{what}: {err}");
    assert!(err.contains("nothing was written"), "{what}: {err}");
    assert_eq!(wc.disk(), before, "{what}");
    assert!(wc.json(&["status"]).get("merging").is_none(), "{what}");
}

/// A change of mode alone is an uncommitted change like an edit: kept on a
/// path the merge does not write, refused on one it does; and the other
/// side's change of mode alone is a write the merge refuses over an edit.
#[test]
fn a_change_of_mode_alone_is_kept_or_refused_as_an_edit() {
    let (_r, wc) = repo(CLEAN, false);
    chmod_x(&wc.path("keep.txt"));
    wc.ok(&["merge", "other"]);
    assert!(is_x(&wc.path("keep.txt")));
    assert_eq!(wc.read("b.txt"), "theirs b\n");
    let (_, changes) = wc.status();
    assert_eq!(changes.len(), 1, "{changes:?}");
    assert_eq!(changes[0].0, "keep.txt");

    let (_r, wc) = repo(CLEAN, false);
    chmod_x(&wc.path("b.txt"));
    refused_naming(&wc, "b.txt", "mode of b.txt");
    assert!(is_x(&wc.path("b.txt")));

    // Theirs changes only the mode of b.txt.
    let mock = Mock::start();
    let base = mock.seed(None, &[("b.txt", "b\n", R), ("keep.txt", "keep\n", R)], &[]);
    mock.seed_on(
        "other",
        Some(base),
        &[("b.txt", "b\n", FileKind::Executable)],
        &[],
    );
    mock.seed(Some(base), &[("ours.txt", "ours\n", R)], &[]);
    let wc = Wc::new(&mock, None);
    wc.write("b.txt", "mine\n");
    refused_naming(&wc, "b.txt", "their mode of b.txt");
    assert_eq!(wc.read("b.txt"), "mine\n");
}

/// A link in place of a file is kept where the merge does not write, and
/// refuses it where it does.
#[test]
fn a_link_in_place_of_a_file_is_kept_or_refused() {
    let (_r, wc) = repo(CLEAN, false);
    fs::remove_file(wc.path("keep.txt")).unwrap();
    std::os::unix::fs::symlink("a.txt", wc.path("keep.txt")).unwrap();
    wc.ok(&["merge", "other"]);
    let md = fs::symlink_metadata(wc.path("keep.txt")).unwrap();
    assert!(md.file_type().is_symlink());
    assert_eq!(
        fs::read_link(wc.path("keep.txt")).unwrap(),
        Path::new("a.txt")
    );
    let (_, changes) = wc.status();
    assert_eq!(changes.len(), 1, "{changes:?}");
    assert_eq!(changes[0].0, "keep.txt");

    let (_r, wc) = repo(CLEAN, false);
    fs::remove_file(wc.path("b.txt")).unwrap();
    std::os::unix::fs::symlink("a.txt", wc.path("b.txt")).unwrap();
    refused_naming(&wc, "b.txt", "a link at b.txt");
    assert!(fs::symlink_metadata(wc.path("b.txt"))
        .unwrap()
        .file_type()
        .is_symlink());
}

/// An ignored file at a path a clean merge creates stops it before its
/// first write, named, and stays as it was.
#[test]
fn an_ignored_file_in_the_way_stops_a_clean_merge_before_it_writes() {
    let mock = Mock::start();
    let base = mock.seed(
        None,
        &[("a.txt", "a\n", R), (".leepignore", "c.txt\n", R)],
        &[],
    );
    mock.seed_on(
        "other",
        Some(base),
        &[("b.txt", "b\n", R), ("c.txt", "theirs c\n", R)],
        &[],
    );
    mock.seed(Some(base), &[("ours.txt", "ours\n", R)], &[]);
    let wc = Wc::new(&mock, None);
    wc.write("c.txt", "my ignored c\n");
    wc.write("a.txt", "kept edit\n");
    refused_naming(&wc, "c.txt", "an ignored c.txt");
    assert_eq!(wc.read("c.txt"), "my ignored c\n");
    assert!(!wc.path("b.txt").exists());
}

/// While a merge with kept changes is open: resolve leaves them alone;
/// restore of a kept path puts it back only with a copy it names, which
/// brings the edit back; reset --hard refuses without --force. Nothing
/// kept is lost without a word.
#[test]
fn an_open_merge_loses_no_kept_change_without_a_word() {
    let (_r, wc) = repo(CONFLICTS, true);
    let ours = wc.head();
    wc.write("keep.txt", "mine\n");
    fs::remove_file(wc.path("b.txt")).unwrap();
    wc.write("u.txt", "untracked\n");
    let out = wc.run(&["merge", "other"]);
    assert_eq!(out.status.code(), Some(5), "{}", text(&out.stderr));
    let kept = |what: &str| {
        assert_eq!(wc.read("keep.txt"), "mine\n", "{what}");
        assert!(!wc.path("b.txt").exists(), "{what}");
        assert_eq!(wc.read("u.txt"), "untracked\n", "{what}");
    };

    wc.write("a.txt", "resolved\n");
    wc.ok(&["resolve", "a.txt"]);
    kept("after resolve");

    let (out, err) = wc.ok(&["restore", "keep.txt"]);
    let err = format!("{out}{err}");
    assert!(err.contains("discarded uncommitted keep.txt"), "{err}");
    let n = err
        .split("leep saved restore ")
        .nth(1)
        .and_then(|r| r.split_whitespace().next())
        .unwrap_or_else(|| panic!("no copy named: {err}"))
        .to_string();
    assert_eq!(wc.read("keep.txt"), "keep\n");
    wc.ok(&["saved", "restore", &n]);
    kept("after restore and saved restore");

    for args in [
        vec!["reset", "--hard"],
        vec!["reset", "--hard", ours.as_str()],
    ] {
        let out = wc.run(&args);
        let err = text(&out.stderr);
        assert!(!out.status.success(), "{args:?}: {err}");
        assert!(err.contains("--force"), "{args:?}: {err}");
        kept(&format!("after {args:?}"));
    }
    let v = wc.json(&["status"]);
    assert_eq!(
        v["kept_aside"],
        serde_json::json!(["b.txt", "keep.txt", "u.txt"]),
        "{v}"
    );
}

/// A rename split by the start of a merge: the deletion before it is left
/// out and named, the new file made after goes in and is named.
#[test]
fn a_rename_split_by_the_start_of_a_merge_commits_only_the_new_name() {
    let (_r, wc) = repo(CONFLICTS, true);
    let ours = wc.head();
    fs::remove_file(wc.path("keep.txt")).unwrap();
    let out = wc.run(&["merge", "other"]);
    assert_eq!(out.status.code(), Some(5), "{}", text(&out.stderr));
    wc.write("kept.txt", "keep\n");
    wc.write("a.txt", "resolved\n");
    wc.ok(&["resolve", "a.txt"]);
    let v = wc.json(&["commit", "-m", "merge other"]);
    assert_eq!(v["left_out_paths"], serde_json::json!(["keep.txt"]), "{v}");
    assert_eq!(
        v["changed_since_paths"],
        serde_json::json!(["kept.txt"]),
        "{v}"
    );
    let mut paths = diff_paths(&wc, &ours, &wc.head());
    paths.sort();
    assert_eq!(paths, ["a.txt", "c.txt", "d/e.txt", "kept.txt"]);
    let (_, changes) = wc.status();
    assert_eq!(changes, [("keep.txt".to_string(), "deleted".to_string())]);
}

/// `sync --abort` after a cut-off clean merge names the merge's abort.
#[test]
fn sync_abort_names_the_abort_of_a_cut_off_merge() {
    let (_mock, wc, _) = kill_repo(Kind::Clean);
    killed_at(&wc, &["merge", "other"], "c.txt");
    let out = wc.run(&["sync", "--abort"]);
    let err = text(&out.stderr);
    assert!(!out.status.success(), "{err}");
    assert!(err.contains("a merge was cut off while writing"), "{err}");
    assert!(err.contains("`leep merge --abort`"), "{err}");
    wc.ok(&["merge", "--abort"]);
}

/// The abort of a killed merge, killed itself between two of its writes
/// and run again, ends as an abort that was not cut: the same files, and
/// the kept edit, deletion and untracked file still there.
#[test]
fn a_killed_abort_run_again_ends_as_one_not_cut() {
    for (kind, second) in [(Kind::Clean, "c.txt"), (Kind::Conflict, "b.txt")] {
        let what = format!("{kind:?}");
        let ends = |cut: bool| {
            let (_mock, wc, _) = kill_repo(kind);
            make_kept(&wc);
            killed_at(&wc, &["merge", "other"], leep_cli::overlay::OVERLAY_WRITTEN);
            if cut {
                killed_at(&wc, &["merge", "--abort"], second);
                let out = wc.run(&["commit", "-m", "x"]);
                let err = text(&out.stderr);
                assert!(
                    err.contains("an abort of a merge was cut off"),
                    "{what}: {err}"
                );
                assert!(err.contains("`leep merge --abort`"), "{what}: {err}");
            }
            let v = wc.json(&["merge", "--abort"]);
            assert_eq!(v["status"], "aborted", "{what}: {v}");
            assert_kept(&wc, &what);
            let (base, changes) = wc.status();
            assert_eq!(changes, kept_status(), "{what} cut {cut}");
            (wc.disk(), base, wc)
        };
        let (plain, base, _a) = ends(false);
        let (cut, cut_base, _b) = ends(true);
        assert_eq!(cut, plain, "{what}");
        let _ = (base, cut_base);
    }
}

/// A path the killed merge removes, deleted by the user too after the
/// kill: the disk holds what the merge meant to leave there, so the abort
/// puts the base's file back.
#[test]
fn a_path_the_merge_removes_and_the_user_deletes_too_comes_back() {
    let mock = Mock::start();
    let base = mock.seed(
        None,
        &[
            ("a.txt", "a\n", R),
            ("b.txt", "b\n", R),
            ("gone.txt", "gone\n", R),
        ],
        &[],
    );
    mock.seed_on(
        "other",
        Some(base),
        &[("b.txt", "theirs b\n", R)],
        &["gone.txt"],
    );
    mock.seed(Some(base), &[("ours.txt", "ours\n", R)], &[]);
    let wc = Wc::new(&mock, None);
    wc.write("a.txt", "kept edit\n");
    killed_at(&wc, &["merge", "other"], "gone.txt");
    assert_eq!(wc.read("gone.txt"), "gone\n");
    fs::remove_file(wc.path("gone.txt")).unwrap();
    let v = wc.json(&["merge", "--abort"]);
    assert_eq!(v["status"], "aborted", "{v}");
    assert_eq!(wc.read("gone.txt"), "gone\n");
    assert_eq!(wc.read("b.txt"), "b\n");
    assert_eq!(wc.read("a.txt"), "kept edit\n");
    let (_, changes) = wc.status();
    assert_eq!(changes, [("a.txt".to_string(), "modified".to_string())]);
}

/// A clean merge the server made that a full disk stops before its record
/// is saved wrote nothing, says so, and runs again.
#[test]
fn a_merge_a_full_disk_stops_before_its_record_says_to_run_it_again() {
    let (_r, wc) = repo(CLEAN, false);
    let out = leep(wc.cache.path(), wc.dir.path())
        .env("LEEP_DEBUG_STATE_FULL", "1")
        .args(["merge", "other"])
        .output()
        .unwrap();
    let err = text(&out.stderr);
    assert!(!out.status.success(), "{err}");
    assert!(
        err.contains("on the server, but could not take it here"),
        "{err}"
    );
    assert!(err.contains("nothing of it was written"), "{err}");
    assert_eq!(wc.read("b.txt"), "b\n");
    wc.ok(&["merge", "other"]);
    assert_eq!(wc.read("b.txt"), "theirs b\n");
}
