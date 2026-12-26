//! `leep resolve --into TARGET PATH` (ADR 0147): the change to a file one
//! side moved or deleted and the other changed is merged into the file it
//! went to, and PATH goes. Against the mock server, which names moves as
//! similar here, so none is followed on its own.

mod common;

use std::fs;
use std::process::{Command, Output, Stdio};

use common::Mock;
use leep_core::{ChangesetId, FileKind};
use serde_json::Value;

const REG: FileKind = FileKind::Regular;
const TEXT: &str = "one\ntwo\nthree\nfour\nfive\nsix\n";
/// TEXT as main changed it: a line at the end.
const EDITED: &str = "one\ntwo\nthree\nfour\nfive\nsix\nseven\n";
/// TEXT as the move changed it: a line at the start.
const MOVED: &str = "zero\none\ntwo\nthree\nfour\nfive\nsix\n";

struct Wc {
    url: String,
    cache: tempfile::TempDir,
    dir: tempfile::TempDir,
}

impl Wc {
    fn new(mock: &Mock) -> Wc {
        let wc = Wc {
            url: mock.url.clone(),
            cache: tempfile::tempdir().unwrap(),
            dir: tempfile::tempdir().unwrap(),
        };
        ok(&wc.run(&["init"]));
        wc
    }

    fn command(&self, args: &[&str]) -> Command {
        let mut c = Command::new(env!("CARGO_BIN_EXE_leep"));
        for (k, _) in std::env::vars() {
            if k.starts_with("LEEP_") {
                c.env_remove(k);
            }
        }
        c.current_dir(self.dir.path())
            .env("LEEP_CACHE_DIR", self.cache.path())
            .env("LEEP_PAGER", "")
            .env("LEEP_AUTHOR", "tester")
            .arg("--server")
            .arg(&self.url)
            .args(args);
        c
    }

    fn run(&self, args: &[&str]) -> Output {
        self.command(args).output().unwrap()
    }

    fn json(&self, args: &[&str]) -> (Option<i32>, Value) {
        let mut all = vec!["--json"];
        all.extend(args);
        let out = self.run(&all);
        let v = serde_json::from_slice(&out.stdout).unwrap_or_else(|e| {
            panic!(
                "{args:?}: not JSON ({e}): {}{}",
                String::from_utf8_lossy(&out.stdout),
                String::from_utf8_lossy(&out.stderr)
            )
        });
        (out.status.code(), v)
    }

    fn path(&self, rel: &str) -> std::path::PathBuf {
        self.dir.path().join(rel)
    }

    fn read(&self, rel: &str) -> String {
        fs::read_to_string(self.path(rel)).unwrap()
    }

    fn has(&self, rel: &str) -> bool {
        self.path(rel).exists()
    }

    fn write(&self, rel: &str, body: &str) {
        fs::write(self.path(rel), body).unwrap();
    }

    fn mv(&self, from: &str, to: &str) {
        fs::rename(self.path(from), self.path(to)).unwrap();
    }

    fn commit(&self, msg: &str) {
        ok(&self.run(&["commit", "-m", msg]));
    }

    fn conflicted_paths(&self) -> Vec<String> {
        let (_, st) = self.json(&["status"]);
        st["changes"]
            .as_array()
            .unwrap()
            .iter()
            .filter(|e| e["status"] == "conflicted")
            .map(|e| e["path"].as_str().unwrap().to_string())
            .collect()
    }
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

fn text(out: &Output) -> String {
    format!(
        "{}{}",
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    )
}

fn seeded() -> (Mock, ChangesetId) {
    let mock = Mock::start();
    {
        let mut d = mock.data.lock().unwrap();
        d.plain_delete_conflicts = true;
        d.renames_similar = true;
    }
    let base = mock.seed(None, &[("a.txt", TEXT, REG), ("m.txt", "m\n", REG)], &[]);
    (mock, base)
}

/// A working copy on a branch that moved a.txt to b.txt (b.txt holding
/// `moved`), stopped in a merge of a main that changed a.txt to `main`.
fn stopped(moved: &str, main: &str) -> (Mock, Wc) {
    let (mock, base) = seeded();
    let wc = Wc::new(&mock);
    ok(&wc.run(&["switch", "-c", "review/mv"]));
    wc.mv("a.txt", "b.txt");
    wc.write("b.txt", moved);
    wc.commit("move a");
    ok(&wc.run(&["land"]));
    mock.seed(Some(base), &[("a.txt", main, REG)], &[]);
    let (code, v) = wc.json(&["merge", "main"]);
    assert_eq!(code, Some(5), "{v}");
    assert_eq!(wc.conflicted_paths(), ["a.txt"], "{v}");
    (mock, wc)
}

/// The change and the move's own edit merge cleanly into b.txt; a.txt goes,
/// nothing is left to resolve, and the merge commits.
#[test]
fn a_change_merges_cleanly_into_the_moved_file() {
    let (_mock, wc) = stopped(MOVED, EDITED);
    let (code, v) = wc.json(&["resolve", "--into", "b.txt", "a.txt"]);
    assert_eq!(code, Some(0), "{v}");
    assert_eq!(v["merged"], "clean", "{v}");
    assert_eq!(v["into"], "b.txt", "{v}");
    assert_eq!(v["resolved"], serde_json::json!(["a.txt"]), "{v}");
    assert_eq!(
        wc.read("b.txt"),
        "zero\none\ntwo\nthree\nfour\nfive\nsix\nseven\n"
    );
    assert!(!wc.has("a.txt"));
    assert!(wc.conflicted_paths().is_empty());
    // What b.txt held went into a saved copy (ADR 0146).
    assert_eq!(v["saved"]["files"], serde_json::json!(["b.txt"]), "{v}");
    wc.commit("merge main");
    assert!(ok(&wc.run(&["status"])).contains("nothing to commit"));
}

/// Where the move left the file as it was, the change is taken whole.
#[test]
fn a_target_that_holds_the_base_takes_the_change() {
    let (_mock, wc) = stopped(TEXT, EDITED);
    let out = wc.run(&["resolve", "--into", "b.txt", "a.txt"]);
    let all = ok(&out);
    assert!(
        all.contains("written to b.txt, which held the file both sides"),
        "{all}"
    );
    assert_eq!(wc.read("b.txt"), EDITED);
    assert!(!wc.has("a.txt"));
}

/// Both changed one line: b.txt gets markers and becomes a conflict of its
/// own, which a plain resolve takes once they are gone, and `--theirs`
/// can take whole.
#[test]
fn a_clash_leaves_markers_in_the_target() {
    let moved = "one\ntwo\nthree\nfour\nfive\nSIX\n";
    let main = "one\ntwo\nthree\nfour\nfive\nsix!\n";
    let (_mock, wc) = stopped(moved, main);
    let (code, v) = wc.json(&["resolve", "--into", "b.txt", "a.txt"]);
    assert_eq!(code, Some(0), "{v}");
    assert_eq!(v["merged"], "markers", "{v}");
    let b = wc.read("b.txt");
    assert!(
        b.contains("<<<<<<< yours") && b.contains("SIX") && b.contains("six!"),
        "{b}"
    );
    assert!(!wc.has("a.txt"));
    assert_eq!(wc.conflicted_paths(), ["b.txt"]);
    let out = wc.run(&["resolve", "b.txt"]);
    assert_eq!(out.status.code(), Some(5), "{}", text(&out));
    // Both sides of b.txt were recorded: `--theirs` takes main's change.
    ok(&wc.run(&["resolve", "--theirs", "b.txt"]));
    assert_eq!(wc.read("b.txt"), main);
    assert!(wc.conflicted_paths().is_empty());
}

/// Markers removed by hand, then a plain resolve.
#[test]
fn markers_in_the_target_are_resolved_as_any() {
    let (_mock, wc) = stopped(
        "one\ntwo\nthree\nfour\nfive\nSIX\n",
        "one\ntwo\nthree\nfour\nfive\nsix!\n",
    );
    ok(&wc.run(&["resolve", "--into", "b.txt", "a.txt"]));
    wc.write("b.txt", "one\ntwo\nthree\nfour\nfive\nSIX!\n");
    ok(&wc.run(&["resolve", "b.txt"]));
    assert!(wc.conflicted_paths().is_empty());
    wc.commit("merge main");
}

/// A file that is not text is not merged by line: refused, nothing
/// written, the conflict still there.
#[test]
fn a_target_that_is_not_text_is_refused() {
    let (_mock, wc) = stopped(MOVED, EDITED);
    fs::write(wc.path("b.txt"), [0xff, 0xfe, 0x00, b'\n']).unwrap();
    let out = wc.run(&["resolve", "--into", "b.txt", "a.txt"]);
    assert_eq!(out.status.code(), Some(1), "{}", text(&out));
    assert!(text(&out).contains("is not text"), "{}", text(&out));
    assert_eq!(
        fs::read(wc.path("b.txt")).unwrap(),
        [0xff, 0xfe, 0x00, b'\n']
    );
    assert_eq!(wc.conflicted_paths(), ["a.txt"]);
    assert!(!wc.path(".leep/saved/1").exists());
}

/// A conflict recorded before `base` was kept cannot be merged: refused,
/// with the hand way named.
#[test]
fn a_conflict_an_older_leep_recorded_is_refused() {
    let (_mock, wc) = stopped(MOVED, EDITED);
    let state = wc.path(".leep/state.json");
    let mut v: Value = serde_json::from_str(&fs::read_to_string(&state).unwrap()).unwrap();
    let d = v["sides"]["a.txt"]["deleted"].as_object_mut().unwrap();
    assert!(d.remove("base").is_some(), "{v}");
    fs::write(&state, v.to_string()).unwrap();
    let out = wc.run(&["resolve", "--into", "b.txt", "a.txt"]);
    assert_eq!(out.status.code(), Some(1), "{}", text(&out));
    assert!(
        text(&out).contains("recorded by an older leep"),
        "{}",
        text(&out)
    );
    assert_eq!(wc.read("b.txt"), MOVED);
    assert_eq!(wc.conflicted_paths(), ["a.txt"]);
}

/// TARGET must be another existing file, and `--into` goes with no side.
#[test]
fn targets_that_are_no_other_file_are_refused() {
    let (_mock, wc) = stopped(MOVED, EDITED);
    for (args, says) in [
        (&["a.txt", "a.txt"][..], "the conflicted file itself"),
        (&["nope.txt", "a.txt"], "is not a file in the working copy"),
    ] {
        let mut all = vec!["resolve", "--into"];
        all.extend(args);
        let out = wc.run(&all);
        assert_eq!(out.status.code(), Some(1), "{args:?}: {}", text(&out));
        assert!(text(&out).contains(says), "{args:?}: {}", text(&out));
    }
    let out = wc.run(&["resolve", "--into", "b.txt", "--ours", "a.txt"]);
    assert_eq!(out.status.code(), Some(2), "{}", text(&out));
    assert_eq!(wc.read("b.txt"), MOVED);
    assert_eq!(wc.conflicted_paths(), ["a.txt"]);
}

/// The plain resolve's refusal names `--into`.
#[test]
fn the_refusal_of_a_plain_resolve_names_into() {
    let (_mock, wc) = stopped(MOVED, EDITED);
    let out = wc.run(&["resolve", "a.txt"]);
    assert_eq!(out.status.code(), Some(5), "{}", text(&out));
    assert!(
        text(&out).contains("leep resolve --into TARGET PATH"),
        "{}",
        text(&out)
    );
}

/// An edit of TARGET made after the stop is merged in, and a copy of it is
/// kept first; `leep saved restore` brings it back.
#[test]
fn an_edit_of_the_target_is_merged_and_kept() {
    let (_mock, wc) = stopped(MOVED, EDITED);
    wc.write("b.txt", "zero\none\ntwo\nTHREE\nfour\nfive\nsix\n");
    let (code, v) = wc.json(&["resolve", "--into", "b.txt", "a.txt"]);
    assert_eq!(code, Some(0), "{v}");
    assert_eq!(
        wc.read("b.txt"),
        "zero\none\ntwo\nTHREE\nfour\nfive\nsix\nseven\n"
    );
    let n = v["saved"]["entry"].as_u64().unwrap().to_string();
    ok(&wc.run(&["saved", "restore", &n, "--force"]));
    assert_eq!(wc.read("b.txt"), "zero\none\ntwo\nTHREE\nfour\nfive\nsix\n");
}

/// TARGET changed after its copy was kept: not written over, and a.txt is
/// still the conflict.
#[cfg(unix)]
#[test]
fn a_target_changed_after_its_copy_is_not_written_over() {
    use std::io::{BufRead, BufReader, Write};
    let (_mock, wc) = stopped(MOVED, EDITED);
    let mut child = wc
        .command(&["resolve", "--into", "b.txt", "a.txt"])
        .env("LEEP_DEBUG_WAIT_BEFORE_WRITE", "b.txt")
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    let mut err = BufReader::new(child.stderr.take().unwrap());
    let mut line = String::new();
    while !line.contains("waiting before writing b.txt") {
        line.clear();
        assert!(err.read_line(&mut line).unwrap() > 0, "ended");
    }
    wc.write("b.txt", "meanwhile\n");
    child.stdin.take().unwrap().write_all(b"\n").unwrap();
    let mut rest = String::new();
    std::io::Read::read_to_string(&mut err, &mut rest).unwrap();
    let out = child.wait_with_output().unwrap();
    assert_eq!(out.status.code(), Some(1), "{rest}");
    assert!(rest.contains("changed after leep kept a copy"), "{rest}");
    assert_eq!(wc.read("b.txt"), "meanwhile\n");
    assert_eq!(wc.conflicted_paths(), ["a.txt"]);
}

/// On a disk that ignores case, `A.txt` is a.txt itself: refused as such.
/// Elsewhere it is a file that does not exist, refused too.
#[test]
fn the_conflicted_file_spelled_otherwise_is_refused() {
    let (_mock, wc) = stopped(MOVED, EDITED);
    // a.txt is gone from disk here (your side deleted it); make it be.
    wc.write("a.txt", EDITED);
    let folds = wc.path(".LEEP").exists();
    let out = wc.run(&["resolve", "--into", "A.txt", "a.txt"]);
    assert_eq!(out.status.code(), Some(1), "{}", text(&out));
    let says = if folds {
        "on this disk, which ignores case in names"
    } else {
        "is not a file in the working copy"
    };
    assert!(text(&out).contains(says), "{}", text(&out));
    assert_eq!(wc.read("a.txt"), EDITED);
}
