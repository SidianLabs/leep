//! A `sync` or `land` killed while it carries uncommitted changes onto a
//! new base is finished by running it again (or undone with `sync
//! --abort`), and no uncommitted change is lost on the way: each file it
//! listed holds what it held before or what it was writing, and one
//! changed since is kept with `leep saved` before it is written.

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

/// `src/fNN.txt` for `n` in `range`, holding `body` and the number.
fn files(range: std::ops::Range<usize>, body: &str) -> Vec<(String, String)> {
    range
        .map(|n| (format!("src/f{n:02}.txt"), format!("{body} {n}\n")))
        .collect()
}

fn seed(mock: &Mock, parent: Option<ChangesetId>, files: &[(String, String)]) -> ChangesetId {
    let f: Vec<(&str, &str, FileKind)> = files
        .iter()
        .map(|(p, b)| (p.as_str(), b.as_str(), R))
        .collect();
    mock.seed(parent, &f, &[])
}

/// `main` with 30 files in `src` and one outside; a copy with uncommitted
/// changes (one edited, one deleted, one added); then `main` moves on with
/// files 10 to 29 changed, so a sync writes those 20.
fn repo(prefix: Option<&str>) -> (Mock, Wc, ChangesetId) {
    let mock = Mock::start();
    let mut first = files(0..30, "one");
    first.push(("out/x.txt".into(), "x\n".into()));
    let base = seed(&mock, None, &first);
    let wc = Wc::new(&mock, prefix);
    edit(&wc);
    let head = seed(&mock, Some(base), &files(10..30, "two"));
    (mock, wc, head)
}

/// The uncommitted changes the sync carries.
fn edit(wc: &Wc) {
    wc.write("src/f03.txt", "mine 3\n");
    fs::remove_file(wc.path("src/f05.txt")).unwrap();
    wc.write("src/new.txt", "new\n");
}

/// What the same sync leaves when nothing cuts it off.
fn control(prefix: Option<&str>) -> (BTreeMap<String, String>, Vec<(String, String)>) {
    let (_mock, wc, _) = repo(prefix);
    wc.ok(&["sync"]);
    let (_, changes) = wc.status();
    (wc.disk(), changes)
}

#[test]
fn a_killed_sync_is_finished_by_running_it_again() {
    let (want, want_changes) = control(None);
    // The first file it writes, one in the middle, the last.
    for at in ["src/f10.txt", "src/f19.txt", "src/f29.txt"] {
        let (_mock, wc, head) = repo(None);
        wc.killed_at(&["sync"], at);
        // Every command but the rerun refuses, naming ten files at most.
        let out = wc.run(&["status"]);
        assert_eq!(out.status.code(), Some(1), "{at}");
        let err = text(&out.stderr);
        assert!(
            err.contains("a `leep sync` was cut off while writing"),
            "{at}: {err}"
        );
        assert!(err.contains("and 10 more"), "{at}: {err}");
        assert!(
            err.contains("`leep sync` run again finishes it"),
            "{at}: {err}"
        );
        assert!(err.contains("`leep sync --abort`"), "{at}: {err}");
        let (_, said) = wc.ok(&["sync"]);
        assert!(
            said.contains("Finished the sync that was cut off"),
            "{at}: {said}"
        );
        assert_eq!(wc.disk(), want, "{at}");
        let (base, changes) = wc.status();
        assert_eq!(base, head.to_string(), "{at}");
        assert_eq!(changes, want_changes, "{at}");
        // Nothing is left on record: a commit goes through.
        wc.ok(&["commit", "-m", "after"]);
    }
}

#[test]
fn a_file_changed_after_the_kill_is_kept_before_it_is_written() {
    let (_mock, wc, head) = repo(None);
    wc.killed_at(&["sync"], "src/f20.txt");
    // f12 was written by the killed run, f25 not yet: both edited since.
    wc.write("src/f12.txt", "late 12\n");
    wc.write("src/f25.txt", "late 25\n");
    // Not listed by the killed run: left as the user's.
    wc.write("src/f01.txt", "late 1\n");
    wc.write("src/late.txt", "late new\n");
    let (_, said) = wc.ok(&["sync"]);
    assert!(
        said.contains("src/f12.txt, src/f25.txt changed since the cut"),
        "{said}"
    );
    assert!(said.contains("leep saved restore 1"), "{said}");
    assert_eq!(wc.read("src/f12.txt"), "two 12\n");
    assert_eq!(wc.read("src/f25.txt"), "two 25\n");
    assert_eq!(wc.read("src/f01.txt"), "late 1\n");
    assert_eq!(wc.read("src/late.txt"), "late new\n");
    assert_eq!(wc.read("src/f03.txt"), "mine 3\n");
    let (base, changes) = wc.status();
    assert_eq!(base, head.to_string());
    let changed: Vec<&str> = changes.iter().map(|(p, _)| p.as_str()).collect();
    assert_eq!(
        changed,
        [
            "src/f01.txt",
            "src/f03.txt",
            "src/f05.txt",
            "src/late.txt",
            "src/new.txt"
        ]
    );
    // The edits made after the cut come back from the copy.
    wc.ok(&["saved", "restore", "1", "--force"]);
    assert_eq!(wc.read("src/f12.txt"), "late 12\n");
    assert_eq!(wc.read("src/f25.txt"), "late 25\n");
}

#[test]
fn the_rerun_finishes_first_then_syncs_to_where_the_ref_is_now() {
    let (mock, wc, head) = repo(None);
    wc.killed_at(&["sync"], "src/f15.txt");
    let newer = mock.seed(Some(head), &[("src/g.txt", "g\n", R)], &[]);
    let (_, said) = wc.ok(&["sync"]);
    assert!(
        said.contains("Finished the sync that was cut off"),
        "{said}"
    );
    let (base, _) = wc.status();
    assert_eq!(base, newer.to_string());
    assert_eq!(wc.read("src/g.txt"), "g\n");
    assert_eq!(wc.read("src/f15.txt"), "two 15\n");
    assert_eq!(wc.read("src/f03.txt"), "mine 3\n");
    assert!(!wc.path("src/f05.txt").exists());
    assert_eq!(wc.read("src/new.txt"), "new\n");
}

#[test]
fn sync_abort_puts_back_the_base_and_the_changes() {
    let (_mock, wc, _) = repo(None);
    let before = wc.disk();
    let (old_base, old_changes) = wc.status();
    wc.killed_at(&["sync"], "src/f18.txt");
    // Written by the killed run, then edited: kept before it is put back.
    wc.write("src/f11.txt", "late 11\n");
    let (out, _) = wc.ok(&["sync", "--abort"]);
    assert!(out.contains("Put back"), "{out}");
    assert!(out.contains("src/f11.txt changed since the cut"), "{out}");
    assert_eq!(wc.disk(), before);
    assert_eq!(wc.status(), (old_base, old_changes));
    // Nothing on record: abort again says so, and a sync goes through.
    let out = wc.run(&["sync", "--abort"]);
    assert_eq!(out.status.code(), Some(1));
    assert!(text(&out.stderr).contains("nothing to abort"));
    wc.ok(&["sync"]);
    assert_eq!(wc.read("src/f18.txt"), "two 18\n");
}

#[test]
fn an_abort_that_is_killed_is_finished_either_way() {
    let (want, _) = control(None);
    let (_mock, wc, _) = repo(None);
    wc.killed_at(&["sync"], "src/f25.txt");
    wc.killed_at(&["sync", "--abort"], "src/f12.txt");
    wc.ok(&["sync"]);
    assert_eq!(wc.disk(), want);
}

/// A state written before `resume` existed (or by an older leep that
/// rewrote it) is refused as before: only `checkout --force` goes past.
#[test]
fn a_record_without_resume_is_refused_as_before() {
    let (_mock, wc, _) = repo(None);
    wc.killed_at(&["sync"], "src/f15.txt");
    let state = wc.path(".leep/state.json");
    let mut v: serde_json::Value = serde_json::from_slice(&fs::read(&state).unwrap()).unwrap();
    assert!(v["overlaying"]["resume"].is_object(), "{v}");
    v["overlaying"].as_object_mut().unwrap().remove("resume");
    fs::write(&state, serde_json::to_vec(&v).unwrap()).unwrap();
    for args in [&["status"][..], &["sync"], &["land"]] {
        let out = wc.run(args);
        assert_eq!(out.status.code(), Some(1), "{args:?}");
        let err = text(&out.stderr);
        assert!(err.contains("was cut off while writing"), "{args:?}: {err}");
        assert!(err.contains("and 10 more"), "{args:?}: {err}");
        assert!(err.contains("`leep checkout --force"), "{args:?}: {err}");
        assert!(err.contains("leep saved"), "{args:?}: {err}");
    }
    let out = wc.run(&["sync", "--abort"]);
    assert_eq!(out.status.code(), Some(1));
}

#[test]
fn a_killed_sync_of_a_sparse_copy_is_finished() {
    let (want, want_changes) = control(Some("src"));
    let (_mock, wc, _) = repo(Some("src"));
    wc.killed_at(&["sync"], "src/f22.txt");
    wc.ok(&["sync"]);
    assert_eq!(wc.disk(), want);
    assert!(!wc.path("out/x.txt").exists());
    assert_eq!(wc.status().1, want_changes);
}

/// A sync of a clean copy is a checkout: run again, it finishes that.
#[test]
fn a_killed_sync_of_a_clean_copy_is_finished() {
    let mock = Mock::start();
    let base = seed(&mock, None, &files(0..30, "one"));
    let wc = Wc::new(&mock, None);
    let head = seed(&mock, Some(base), &files(10..30, "two"));
    wc.killed_at(&["sync"], "src/f20.txt");
    let (_, said) = wc.ok(&["sync"]);
    assert!(said.contains("Finished the checkout"), "{said}");
    assert_eq!(wc.status(), (head.to_string(), Vec::new()));
    assert_eq!(wc.read("src/f29.txt"), "two 29\n");
}

/// A land whose move of the working copy is cut off: the rerun finishes
/// the move and sends nothing, so the change lands once.
#[test]
fn a_killed_land_finishes_its_move_without_landing_again() {
    let (mock, wc, head) = repo(None);
    // A local commit, landed onto the moved main: the copy is carried
    // onto the server's rebased copy of it.
    wc.write("src/f02.txt", "landing 2\n");
    wc.ok(&["commit", "-m", "two", "src/f02.txt"]);
    let lands = |m: &Mock| {
        m.data
            .lock()
            .unwrap()
            .reflog
            .iter()
            .filter(|e| e.operation == "land")
            .count()
    };
    let before = lands(&mock);
    wc.killed_at(&["land"], "src/f16.txt");
    assert_eq!(lands(&mock), before + 1);
    let (out, said) = wc.ok(&["land"]);
    assert!(
        said.contains("Finished the land that was cut off"),
        "{said}"
    );
    assert!(out.contains("Nothing was sent"), "{out}");
    assert_eq!(lands(&mock), before + 1);
    let (base, changes) = wc.status();
    let landed: ChangesetId = base.parse().unwrap();
    assert_eq!(
        mock.data.lock().unwrap().changesets[&landed].parents,
        [head]
    );
    let changed: Vec<&str> = changes.iter().map(|(p, _)| p.as_str()).collect();
    assert_eq!(changed, ["src/f03.txt", "src/f05.txt", "src/new.txt"]);
    assert_eq!(wc.read("src/f02.txt"), "landing 2\n");
    assert_eq!(wc.read("src/f16.txt"), "two 16\n");
}
