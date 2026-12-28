//! `leep switch` with uncommitted changes: it goes on when none is on a
//! path it writes, keeps them as they are, and refuses, naming them and
//! writing nothing, when one is.
#![cfg(all(unix, debug_assertions))]

mod common;

use std::collections::BTreeMap;
use std::fs;
use std::path::Path;
use std::process::{Command, Output};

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

    /// Run `leep args` until it pauses just before writing or removing
    /// `at`, and kill it there, as a power cut or `kill -9` would.
    fn killed_at(&self, args: &[&str], at: &str) {
        use std::io::{BufRead, BufReader};
        let mut child = leep(self.cache.path(), self.dir.path())
            .env("LEEP_DEBUG_PAUSE_BEFORE_WRITE", at)
            .args(args)
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::piped())
            .spawn()
            .unwrap();
        let mut seen = Vec::new();
        for l in BufReader::new(child.stderr.take().unwrap()).lines() {
            let l = l.unwrap();
            let paused = l.contains(&format!("paused before writing {at}"));
            seen.push(l);
            if paused {
                break;
            }
        }
        child.kill().unwrap();
        child.wait().unwrap();
        let paused = seen.last().is_some_and(|l| l.contains("paused before"));
        assert!(paused, "{args:?} never got to writing {at}: {seen:?}");
    }
}

fn seed_on(
    mock: &Mock,
    name: &str,
    parent: ChangesetId,
    files: &[(String, String)],
) -> ChangesetId {
    let f: Vec<(&str, &str, FileKind)> = files
        .iter()
        .map(|(p, b)| (p.as_str(), b.as_str(), R))
        .collect();
    mock.seed_on(name, Some(parent), &f, &[])
}

/// `src/fNN.txt` for `n` in `range`, holding `body` and the number.
fn files(range: std::ops::Range<usize>, body: &str) -> Vec<(String, String)> {
    range
        .map(|n| (format!("src/f{n:02}.txt"), format!("{body} {n}\n")))
        .collect()
}

/// `main` with ten files in `src`, `keep.txt` and `docs/a.md`; `other`
/// changes the ten, adds `new.txt` and `dir/inside.txt`, and has `docs`
/// as it is. A copy of `main`, and other's head.
fn repo(prefix: Option<&str>) -> (Mock, Wc, ChangesetId) {
    let mock = Mock::start();
    let mut first = files(0..10, "main");
    first.push(("keep.txt".into(), "keep\n".into()));
    first.push(("docs/a.md".into(), "docs\n".into()));
    let f: Vec<(&str, &str, FileKind)> = first
        .iter()
        .map(|(p, b)| (p.as_str(), b.as_str(), R))
        .collect();
    let base = mock.seed(None, &f, &[]);
    let mut theirs = files(0..10, "other");
    theirs.push(("new.txt".into(), "new\n".into()));
    theirs.push(("dir/inside.txt".into(), "inside\n".into()));
    let other = seed_on(&mock, "other", base, &theirs);
    let wc = Wc::new(&mock, prefix);
    (mock, wc, other)
}

fn json(out: &str) -> serde_json::Value {
    serde_json::from_str(out).unwrap()
}

/// other's files, with `extra` as the user left them.
fn switched(extra: &[(&str, &str)]) -> BTreeMap<String, String> {
    let mut want: BTreeMap<String, String> = files(0..10, "other").into_iter().collect();
    want.insert("keep.txt".into(), "keep\n".into());
    want.insert("docs/a.md".into(), "docs\n".into());
    want.insert("new.txt".into(), "new\n".into());
    want.insert("dir/inside.txt".into(), "inside\n".into());
    for (p, b) in extra {
        want.insert(p.to_string(), b.to_string());
    }
    want
}

/// An edit of a tracked file the switch does not write, a new file where
/// the target has none and a deleted file it leaves as it is all stay, and
/// the output says so.
#[test]
fn a_switch_keeps_changes_on_paths_it_does_not_write() {
    let (_mock, wc, other) = repo(None);
    wc.write("keep.txt", "mine\n");
    wc.write("notes/todo.txt", "my own new file\n");
    fs::remove_file(wc.path("docs/a.md")).unwrap();
    let (out, err) = wc.ok(&["switch", "other"]);
    assert!(out.contains("3 uncommitted changes kept"), "{out} {err}");
    let mut want = switched(&[
        ("keep.txt", "mine\n"),
        ("notes/todo.txt", "my own new file\n"),
    ]);
    want.remove("docs/a.md");
    assert_eq!(wc.disk(), want);
    let (base, changes) = wc.status();
    assert_eq!(base, other.to_string());
    let paths: Vec<&str> = changes.iter().map(|(p, _)| p.as_str()).collect();
    assert_eq!(
        paths,
        ["docs/a.md", "keep.txt", "notes/todo.txt"],
        "{changes:?}"
    );
    let (out, _) = wc.ok(&["--json", "status"]);
    assert_eq!(json(&out)["target_ref"], "other");

    let (_mock, wc, _) = repo(None);
    wc.write("keep.txt", "mine\n");
    let (out, _) = wc.ok(&["--json", "switch", "other"]);
    assert_eq!(
        json(&out)["kept_paths"],
        serde_json::json!(["keep.txt"]),
        "{out}"
    );
}

/// A change on a path the switch writes or removes stops it before the
/// first write, naming every such path: nothing changes on disk.
#[test]
fn a_switch_refuses_a_change_it_would_write_over() {
    // Edited, deleted, and a rename whose old name the switch writes.
    let (_mock, wc, _) = repo(None);
    wc.write("src/f03.txt", "mine\n");
    wc.write("keep.txt", "mine too\n");
    fs::remove_file(wc.path("src/f05.txt")).unwrap();
    fs::rename(wc.path("src/f07.txt"), wc.path("src/g07.txt")).unwrap();
    let before = wc.disk();
    let out = wc.run(&["switch", "other"]);
    let err = text(&out.stderr);
    assert!(!out.status.success(), "{err}");
    for p in ["src/f03.txt", "src/f05.txt", "src/f07.txt"] {
        assert!(err.contains(p), "{p}: {err}");
    }
    assert!(!err.contains("keep.txt"), "{err}");
    assert!(err.contains("nothing was written"), "{err}");
    assert!(err.contains("`leep stash`"), "{err}");
    assert_eq!(wc.disk(), before);
    let (out, _) = wc.ok(&["--json", "status"]);
    assert_eq!(json(&out)["target_ref"], "main");
}

/// A file or folder of the user's where the switch writes is in the way:
/// an untracked file at a path the target adds, a folder where it adds a
/// file, and a file where it needs a folder. Refused, naming it, with
/// nothing written.
#[test]
fn a_switch_refuses_what_is_in_the_way_of_its_files() {
    for (path, body) in [
        ("new.txt", "an untracked file\n"),
        ("new.txt/below.txt", "a folder where a file goes\n"),
        ("dir", "a file where a folder goes\n"),
    ] {
        let (_mock, wc, _) = repo(None);
        wc.write(path, body);
        let before = wc.disk();
        let out = wc.run(&["switch", "other"]);
        let err = text(&out.stderr);
        assert!(!out.status.success(), "{path}: {err}");
        let named = path.split('/').next().unwrap();
        assert!(err.contains(named), "{path}: {err}");
        assert!(err.contains("nothing was written"), "{path}: {err}");
        assert_eq!(wc.disk(), before, "{path}");
    }
}

/// An edit made after the switch looked, to a file it is about to write,
/// stops it there and is kept; the switch, cut off, refuses the file when
/// run again. An edit then of a file it does not write is kept too.
#[test]
fn an_edit_between_the_look_and_the_write_is_kept() {
    use std::io::{BufRead, BufReader, Write};
    let (_mock, wc, _) = repo(None);
    wc.write("keep.txt", "mine\n");
    let mut child = leep(wc.cache.path(), wc.dir.path())
        .env("LEEP_DEBUG_WAIT_BEFORE_WRITE", "src/f05.txt")
        .args(["switch", "other"])
        .stdin(std::process::Stdio::piped())
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::piped())
        .spawn()
        .unwrap();
    let mut lines = BufReader::new(child.stderr.take().unwrap()).lines();
    for l in lines.by_ref() {
        if l.unwrap().contains("waiting before writing src/f05.txt") {
            break;
        }
    }
    wc.write("src/f08.txt", "edited while it wrote\n");
    wc.write("keep.txt", "edited again\n");
    child.stdin.take().unwrap().write_all(b"\n").unwrap();
    let rest: Vec<String> = lines.map(|l| l.unwrap()).collect();
    assert!(!child.wait().unwrap().success(), "{rest:?}");
    assert!(rest.iter().any(|l| l.contains("src/f08.txt")), "{rest:?}");
    assert_eq!(wc.read("src/f08.txt"), "edited while it wrote\n");
    assert_eq!(wc.read("keep.txt"), "edited again\n");
    let out = wc.run(&["switch", "other"]);
    assert!(!out.status.success());
    assert!(
        text(&out.stderr).contains("src/f08.txt"),
        "{}",
        text(&out.stderr)
    );
    assert_eq!(wc.read("src/f08.txt"), "edited while it wrote\n");
}

/// Cut off part way with an edit of a file it does not write, the switch
/// run again keeps the edit.
#[test]
fn a_cut_off_switch_keeps_an_edit_made_before_it() {
    let (_mock, wc, other) = repo(None);
    wc.write("keep.txt", "mine\n");
    wc.killed_at(&["switch", "other"], "src/f05.txt");
    wc.ok(&["switch", "other"]);
    assert_eq!(wc.disk(), switched(&[("keep.txt", "mine\n")]));
    let (base, changes) = wc.status();
    assert_eq!(base, other.to_string());
    assert_eq!(changes, [("keep.txt".to_string(), "modified".to_string())]);
}

/// A sparse copy: a file outside its prefix that is on disk anyway is
/// never written by the switch, so it stays as it is, though the target
/// changes that path.
#[test]
fn a_sparse_switch_leaves_a_file_outside_its_prefix() {
    let (_mock, wc, _) = repo(Some("src"));
    wc.write("keep.txt", "on disk outside the prefix\n");
    wc.write("new.txt", "also outside\n");
    wc.ok(&["switch", "other"]);
    assert_eq!(wc.read("keep.txt"), "on disk outside the prefix\n");
    assert_eq!(wc.read("new.txt"), "also outside\n");
    assert_eq!(wc.read("src/f00.txt"), "other 0\n");
}

/// Where the disk folds case, an edit under another spelling of a path the
/// switch writes is that path.
#[test]
fn a_change_under_another_spelling_is_refused_where_case_folds() {
    let (_mock, wc, _) = repo(None);
    let probe = wc.path("Probe-Case");
    fs::write(&probe, "x").unwrap();
    let folds = wc.path("probe-case").exists();
    fs::remove_file(&probe).unwrap();
    if !folds {
        return;
    }
    wc.write("NEW.TXT", "mine\n");
    let before = wc.disk();
    let out = wc.run(&["switch", "other"]);
    assert!(!out.status.success(), "{}", text(&out.stdout));
    assert_eq!(wc.disk(), before);
}
