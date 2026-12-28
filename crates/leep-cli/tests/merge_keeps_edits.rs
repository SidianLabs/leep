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
