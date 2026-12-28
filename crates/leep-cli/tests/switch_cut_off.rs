//! A `leep switch` cut off while it writes files is finished by running
//! the same switch again, which leaves files, base and target ref as an
//! uninterrupted switch would; `leep checkout ID` finishes it to the same
//! end. The refusal of other commands names the switch and the one line
//! that finishes it, and `leep status` lists the changes below that note.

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

/// `main` with ten files in `src` and `keep.txt`; `other` and `third`
/// change all ten. A copy of `main`.
fn repo() -> (Mock, Wc, ChangesetId, ChangesetId) {
    let mock = Mock::start();
    let mut first = files(0..10, "main");
    first.push(("keep.txt".into(), "keep\n".into()));
    let f: Vec<(&str, &str, FileKind)> = first
        .iter()
        .map(|(p, b)| (p.as_str(), b.as_str(), R))
        .collect();
    let base = mock.seed(None, &f, &[]);
    let other = seed_on(&mock, "other", base, &files(0..10, "other"));
    let third = seed_on(&mock, "third", base, &files(0..10, "third"));
    let wc = Wc::new(&mock, None);
    (mock, wc, other, third)
}

fn json(out: &str) -> serde_json::Value {
    serde_json::from_str(out).unwrap()
}

/// The copy as an uninterrupted `leep switch other` leaves it.
fn assert_switched(wc: &Wc, other: ChangesetId) {
    let (out, _) = wc.ok(&["--json", "status"]);
    let v = json(&out);
    assert_eq!(v["base"], other.to_string(), "{v}");
    assert_eq!(v["target_ref"], "other", "{v}");
    assert_eq!(v["changes"], serde_json::json!([]), "{v}");
    assert!(v.get("cut_off").is_none(), "{v}");
    let mut want: BTreeMap<String, String> = files(0..10, "other").into_iter().collect();
    want.insert("keep.txt".into(), "keep\n".into());
    assert_eq!(wc.disk(), want);
}

/// Cut off before the first file, in the middle and before the last, `leep
/// switch other` again finishes it.
#[test]
fn a_cut_off_switch_is_finished_by_the_same_switch() {
    for at in ["src/f00.txt", "src/f05.txt", "src/f09.txt"] {
        let (_mock, wc, other, _) = repo();
        wc.killed_at(&["switch", "other"], at);

        // Other commands name the switch and the line that finishes it.
        let out = wc.run(&["commit", "-m", "x"]);
        assert!(!out.status.success());
        let err = text(&out.stderr);
        assert!(
            err.contains("a `leep switch other` was interrupted"),
            "{at}: {err}"
        );
        assert!(
            err.contains("hint: `leep switch other` finishes it"),
            "{at}: {err}"
        );

        let (out, err) = wc.ok(&["switch", "other"]);
        assert!(
            out.contains("Switched to branch other"),
            "{at}: {out} {err}"
        );
        assert_switched(&wc, other);
    }
}

/// `leep status` lists what is on disk below a note naming the switch, and
/// never says which change is leep's: it cannot tell.
#[test]
fn status_lists_the_changes_below_the_cut_off() {
    let (_mock, wc, _, _) = repo();
    wc.killed_at(&["switch", "other"], "src/f05.txt");
    let (out, _) = wc.ok(&["status"]);
    let note = out
        .find("note: a `leep switch other` was interrupted")
        .expect(&out);
    let first = out.find("M src/f00.txt").expect(&out);
    assert!(note < first, "{out}");
    assert!(
        out.contains("hint: `leep switch other` finishes it"),
        "{out}"
    );
    assert!(
        out.contains("status cannot tell those from your own edits"),
        "{out}"
    );
    // Written before the cut, so it differs from the base, as an edit would.
    assert!(
        out.contains("M src/f04.txt") && !out.contains("src/f05.txt"),
        "{out}"
    );

    let (out, _) = wc.ok(&["--json", "status"]);
    let v = json(&out);
    assert_eq!(v["target_ref"], "main", "{v}");
    assert!(
        v["cut_off"]["message"]
            .as_str()
            .unwrap()
            .contains("`leep switch other`"),
        "{v}"
    );
    assert!(
        v["cut_off"]["note"]
            .as_str()
            .unwrap()
            .contains("cannot tell"),
        "{v}"
    );
    assert_eq!(v["changes"].as_array().unwrap().len(), 5, "{v}");
}

/// `leep checkout ID`, as an older leep advised, finishes the switch to its
/// ref, not to the old one with the new files.
#[test]
fn checkout_of_the_cut_off_changeset_finishes_the_switch() {
    let (_mock, wc, other, _) = repo();
    wc.killed_at(&["switch", "other"], "src/f05.txt");
    let (out, _) = wc.ok(&["checkout", &other.to_string()]);
    assert!(
        out.contains("That finished the `leep switch other` that was cut off"),
        "{out}"
    );
    assert_switched(&wc, other);
    let (out, _) = wc.ok(&["--json", "checkout", &other.to_string()]);
    assert!(
        json(&out).get("finished_switch").is_none(),
        "nothing left to finish: {out}"
    );
}

/// An edit made after the cut, to a file the switch does not write, stays;
/// one to a file it has still to write stops it, and is kept.
#[test]
fn an_edit_after_the_cut_is_kept() {
    let (_mock, wc, other, _) = repo();
    wc.killed_at(&["switch", "other"], "src/f05.txt");
    // keep.txt is tracked: in main's files and the state's, and `other`
    // has it unchanged, so the move does not write it.
    let state: serde_json::Value =
        serde_json::from_slice(&fs::read(wc.dir.path().join(".leep/state.json")).unwrap()).unwrap();
    assert!(state["files"].get("keep.txt").is_some(), "{state}");
    wc.write("keep.txt", "mine\n");
    let (out, err) = wc.ok(&["switch", "other"]);
    assert!(out.contains("Switched to branch other"), "{out} {err}");
    assert_eq!(wc.read("keep.txt"), "mine\n");
    let (base, changes) = wc.status();
    assert_eq!(base, other.to_string());
    assert_eq!(changes, [("keep.txt".to_string(), "modified".to_string())]);

    let (_mock, wc, _, _) = repo();
    wc.killed_at(&["switch", "other"], "src/f05.txt");
    wc.write("src/f07.txt", "mine\n");
    let out = wc.run(&["switch", "other"]);
    assert!(!out.status.success(), "{}", text(&out.stdout));
    assert!(
        text(&out.stderr).contains("src/f07.txt"),
        "{}",
        text(&out.stderr)
    );
    assert_eq!(wc.read("src/f07.txt"), "mine\n");
}

/// A switch to another ref while one is cut off is refused, names the
/// switch that finishes the first, and changes nothing; after it, the
/// other switch goes on.
#[test]
fn a_switch_elsewhere_waits_for_the_cut_off_one() {
    let (_mock, wc, other, third) = repo();
    wc.killed_at(&["switch", "other"], "src/f05.txt");
    let before = wc.disk();
    let out = wc.run(&["switch", "third"]);
    assert!(!out.status.success());
    let err = text(&out.stderr);
    assert!(err.contains("`leep switch other` finishes it"), "{err}");
    assert_eq!(wc.disk(), before);

    wc.ok(&["switch", "other"]);
    assert_switched(&wc, other);
    wc.ok(&["switch", "third"]);
    let (out, _) = wc.ok(&["--json", "status"]);
    let v = json(&out);
    assert_eq!(v["base"], third.to_string(), "{v}");
    assert_eq!(v["target_ref"], "third", "{v}");
}

/// `leep sync`, which finishes any cut-off checkout first, finishes a
/// cut-off switch to its ref too, and then syncs that ref.
#[test]
fn sync_finishes_a_cut_off_switch_to_its_ref() {
    let (_mock, wc, other, _) = repo();
    wc.killed_at(&["switch", "other"], "src/f05.txt");
    let (_, err) = wc.ok(&["sync"]);
    assert!(
        err.contains("That finished the `leep switch other` that was cut off"),
        "{err}"
    );
    assert_switched(&wc, other);
}

/// Killed after the switch saved its target ref and before it saved the
/// state without the mark: the copy targets REF and the mark says the
/// switch is not finished, so `leep switch REF` finishes it.
#[test]
fn a_kill_between_the_target_and_the_state_is_finished_by_the_switch() {
    let (_mock, wc, other, _) = repo();
    wc.killed_at(&["switch", "other"], "(switch: target saved)");
    let (out, _) = wc.ok(&["--json", "status"]);
    let v = json(&out);
    assert_eq!(v["target_ref"], "other", "{v}");
    assert!(
        v["cut_off"]["message"]
            .as_str()
            .unwrap()
            .contains("`leep switch other`"),
        "{v}"
    );
    wc.ok(&["switch", "other"]);
    assert_switched(&wc, other);
}

/// REF moved between the cut and the rerun: the rerun ends where the switch
/// was going, and says where REF is now and that `leep sync` goes there.
/// `leep checkout ID` finishing it says the same.
#[test]
fn a_ref_moved_since_the_cut_is_named() {
    for finish in ["switch", "checkout"] {
        let (mock, wc, other, _) = repo();
        wc.killed_at(&["switch", "other"], "src/f05.txt");
        let moved = seed_on(&mock, "other", other, &files(0..1, "later"));
        let id = other.to_string();
        let args: Vec<&str> = match finish {
            "switch" => vec!["switch", "other"],
            _ => vec!["checkout", &id],
        };
        let (out, err) = wc.ok(&args);
        let said = format!("{out}{err}");
        let short = &moved.to_string()[..12];
        assert!(
            said.contains(&format!(
                "other has moved to {short} since the switch was cut off"
            )),
            "{finish}: {said}"
        );
        assert!(
            said.contains("`leep sync` brings it to other's head"),
            "{finish}: {said}"
        );
        assert_switched(&wc, other);
        let (out, _) = wc.ok(&["sync"]);
        assert!(out.contains(short), "{out}");
    }
    let (mock, wc, other, _) = repo();
    wc.killed_at(&["switch", "other"], "src/f05.txt");
    let moved = seed_on(&mock, "other", other, &files(0..1, "later"));
    let (out, _) = wc.ok(&["--json", "switch", "other"]);
    assert_eq!(json(&out)["ref_head_now"], moved.to_string(), "{out}");
}

/// REF was deleted between the cut and the rerun: the rerun ends where the
/// switch was going and says REF is gone; a sync then refuses, naming it,
/// and changes nothing.
#[test]
fn a_ref_deleted_since_the_cut_is_named() {
    let (mock, wc, other, _) = repo();
    wc.killed_at(&["switch", "other"], "src/f05.txt");
    mock.data.lock().unwrap().refs.remove("other");
    let (out, err) = wc.ok(&["switch", "other"]);
    assert!(
        out.contains("other no longer exists on the server"),
        "{out} {err}"
    );
    assert!(out.contains("`leep switch -c other`"), "{out}");
    let (base, changes) = wc.status();
    assert_eq!(base, other.to_string());
    assert!(changes.is_empty(), "{changes:?}");
    let before = wc.disk();
    let out = wc.run(&["sync"]);
    assert!(!out.status.success());
    assert!(
        text(&out.stderr).contains("ref other does not exist"),
        "{}",
        text(&out.stderr)
    );
    assert_eq!(wc.disk(), before);
    assert_eq!(wc.status().0, other.to_string());

    // A sync that finishes it: the files and the target are the switch's,
    // and then it refuses, as the ref is gone.
    let (mock, wc, other, _) = repo();
    wc.killed_at(&["switch", "other"], "src/f05.txt");
    mock.data.lock().unwrap().refs.remove("other");
    let out = wc.run(&["sync"]);
    let err = text(&out.stderr);
    assert!(!out.status.success(), "{err}");
    assert!(err.contains("Finished the checkout of"), "{err}");
    assert!(err.contains("ref other does not exist"), "{err}");
    assert_switched(&wc, other);
}

/// An edit after the cut of a file the move writes stops the rerun;
/// `leep restore` of that file then lets it finish with the right files.
#[test]
fn restore_of_a_file_in_the_way_lets_the_switch_finish() {
    let (_mock, wc, other, _) = repo();
    wc.killed_at(&["switch", "other"], "src/f05.txt");
    wc.write("src/f07.txt", "mine\n");
    assert!(!wc.run(&["switch", "other"]).status.success());
    // One the switch wrote already, and the one in the way.
    wc.ok(&["restore", "src/f02.txt", "src/f07.txt"]);
    wc.ok(&["switch", "other"]);
    assert_switched(&wc, other);
}
