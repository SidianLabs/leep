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
        // Every command but the rerun refuses, naming ten files at most;
        // status says so above the changes it lists.
        let (listed, _) = wc.ok(&["status"]);
        assert!(
            listed.contains("note: a `leep sync` was cut off"),
            "{at}: {listed}"
        );
        let out = wc.run(&["commit", "-m", "x"]);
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
        // Status lists the changes, with the refusal as a note above them.
        let listing = args == ["status"];
        assert_eq!(
            out.status.code(),
            Some(if listing { 0 } else { 1 }),
            "{args:?}"
        );
        let err = text(if listing { &out.stdout } else { &out.stderr });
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

/// The rerun decides what to keep from one look at the disk, and writes
/// against that same look: a file edited between the two is not written
/// over, and the next rerun keeps it.
#[test]
fn an_edit_after_the_rerun_looked_is_not_written_over() {
    use std::io::{BufRead, BufReader, Write};
    let (_mock, wc, _) = repo(None);
    wc.killed_at(&["sync"], "src/f20.txt");
    let mut child = leep(wc.cache.path(), wc.dir.path())
        .env("LEEP_DEBUG_WAIT_AT", "finish-checked")
        .arg("sync")
        .stdin(std::process::Stdio::piped())
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::piped())
        .spawn()
        .unwrap();
    let mut err = BufReader::new(child.stderr.take().unwrap());
    let mut seen = Vec::new();
    loop {
        let mut l = String::new();
        assert!(err.read_line(&mut l).unwrap() > 0, "never waited: {seen:?}");
        let at = l.contains("waiting at finish-checked");
        seen.push(l);
        if at {
            break;
        }
    }
    // Written by the killed run, so it looked like the sync's own.
    wc.write("src/f12.txt", "late 12\n");
    child.stdin.take().unwrap().write_all(b"\n").unwrap();
    let mut rest = String::new();
    std::io::Read::read_to_string(&mut err, &mut rest).unwrap();
    let status = child.wait().unwrap();
    assert_eq!(status.code(), Some(1), "{seen:?} {rest}");
    assert!(rest.contains("src/f12.txt"), "{rest}");
    assert_eq!(wc.read("src/f12.txt"), "late 12\n");
    let (_, said) = wc.ok(&["sync"]);
    assert!(said.contains("src/f12.txt changed since the cut"), "{said}");
    assert_eq!(wc.read("src/f12.txt"), "two 12\n");
    wc.ok(&["saved", "restore", "1", "--force"]);
    assert_eq!(wc.read("src/f12.txt"), "late 12\n");
}

/// A rerun killed in turn is finished by the next, and what the first
/// rerun kept stays kept.
#[test]
fn a_rerun_that_is_killed_is_finished_by_the_next() {
    let (want, want_changes) = control(None);
    let (_mock, wc, _) = repo(None);
    wc.killed_at(&["sync"], "src/f15.txt");
    wc.write("src/f12.txt", "late 12\n");
    wc.killed_at(&["sync"], "src/f25.txt");
    let (_, said) = wc.ok(&["sync"]);
    assert!(
        said.contains("Finished the sync that was cut off"),
        "{said}"
    );
    assert_eq!(wc.disk(), want);
    assert_eq!(wc.status().1, want_changes);
    wc.ok(&["saved", "restore", "1", "--force"]);
    assert_eq!(wc.read("src/f12.txt"), "late 12\n");
}

#[test]
fn an_exec_bit_changed_after_the_kill_is_kept() {
    use std::os::unix::fs::PermissionsExt;
    let (_mock, wc, _) = repo(None);
    wc.killed_at(&["sync"], "src/f20.txt");
    let p = wc.path("src/f12.txt");
    fs::set_permissions(&p, fs::Permissions::from_mode(0o755)).unwrap();
    let (_, said) = wc.ok(&["sync"]);
    assert!(said.contains("src/f12.txt changed since the cut"), "{said}");
    let exec = |p: &Path| fs::metadata(p).unwrap().permissions().mode() & 0o111 != 0;
    assert!(!exec(&p));
    wc.ok(&["saved", "restore", "1", "--force"]);
    assert!(exec(&p));
    assert_eq!(wc.read("src/f12.txt"), "two 12\n");
}

/// A link put in a listed file's place is kept before it is written over.
#[test]
fn a_file_replaced_by_a_symlink_is_kept() {
    let (_mock, wc, _) = repo(None);
    wc.killed_at(&["sync"], "src/f20.txt");
    fs::remove_file(wc.path("src/f25.txt")).unwrap();
    std::os::unix::fs::symlink("elsewhere", wc.path("src/f25.txt")).unwrap();
    let (_, said) = wc.ok(&["sync"]);
    assert!(said.contains("src/f25.txt changed since the cut"), "{said}");
    assert_eq!(wc.read("src/f25.txt"), "two 25\n");
    wc.ok(&["saved", "restore", "1", "--force"]);
    let link = fs::read_link(wc.path("src/f25.txt")).unwrap();
    assert_eq!(link, Path::new("elsewhere"));
}

/// A folder put in a listed file's place stops the rerun before it writes
/// anything, naming the file; moved away, the rerun finishes.
#[test]
fn a_file_replaced_by_a_folder_stops_the_rerun() {
    let (want, _) = control(None);
    let (_mock, wc, _) = repo(None);
    wc.killed_at(&["sync"], "src/f20.txt");
    fs::remove_file(wc.path("src/f25.txt")).unwrap();
    wc.write("src/f25.txt/inner.txt", "inner\n");
    let before = wc.disk();
    let out = wc.run(&["sync"]);
    assert_eq!(out.status.code(), Some(1));
    let err = text(&out.stderr);
    assert!(err.contains("src/f25.txt"), "{err}");
    assert_eq!(wc.disk(), before);
    fs::rename(wc.path("src/f25.txt"), wc.path("moved")).unwrap();
    wc.ok(&["sync"]);
    let mut now = wc.disk();
    assert_eq!(now.remove("moved/inner.txt").as_deref(), Some("inner\n"));
    assert_eq!(now, want);
}

#[test]
fn a_file_deleted_after_the_kill_is_named_and_back() {
    let (want, _) = control(None);
    let (_mock, wc, _) = repo(None);
    wc.killed_at(&["sync"], "src/f20.txt");
    fs::remove_file(wc.path("src/f12.txt")).unwrap();
    fs::remove_file(wc.path("src/f25.txt")).unwrap();
    let (_, said) = wc.ok(&["sync"]);
    assert!(
        said.contains("src/f12.txt, src/f25.txt were deleted since the cut and are back"),
        "{said}"
    );
    assert_eq!(wc.disk(), want);
}

/// With `--json` the one answer says what finishing the cut-off run did.
#[test]
fn the_json_answer_says_what_the_finish_kept() {
    let (_mock, wc, head) = repo(None);
    wc.killed_at(&["sync"], "src/f20.txt");
    wc.write("src/f12.txt", "late 12\n");
    fs::remove_file(wc.path("src/f25.txt")).unwrap();
    let (out, _) = wc.ok(&["--json", "sync"]);
    let v: serde_json::Value = serde_json::from_str(&out).unwrap();
    assert_eq!(v["base"], head.to_string(), "{v}");
    let c = &v["cut_off"];
    assert_eq!(c["finished"], "sync", "{v}");
    assert_eq!(c["kept_edited"], serde_json::json!(["src/f12.txt"]), "{v}");
    assert_eq!(c["saved"]["entry"], 1, "{v}");
    assert_eq!(
        c["deleted_and_back"],
        serde_json::json!(["src/f25.txt"]),
        "{v}"
    );
}

/// The snapshot is held by no ref, so the server may collect it. The
/// rerun and the abort then say so and write nothing, and `checkout
/// --force` keeps a copy of every file, each holding the user's edits.
#[test]
fn a_snapshot_the_server_no_longer_has() {
    let (mock, wc, _) = repo(None);
    let (old_base, _) = wc.status();
    wc.killed_at(&["sync"], "src/f20.txt");
    let state: serde_json::Value =
        serde_json::from_slice(&fs::read(wc.path(".leep/state.json")).unwrap()).unwrap();
    let snapshot = state["overlaying"]["resume"]["snapshot"]
        .as_str()
        .unwrap()
        .to_string();
    let err = text(&wc.run(&["status"]).stdout);
    assert!(err.contains(&format!("snapshot {snapshot}")), "{err}");
    let id: ChangesetId = snapshot.parse().unwrap();
    {
        let mut d = mock.data.lock().unwrap();
        d.changesets.remove(&id);
        d.files.remove(&id);
    }
    let before = wc.disk();
    for args in [&["sync"][..], &["sync", "--abort"]] {
        let out = wc.run(args);
        assert_eq!(out.status.code(), Some(1), "{args:?}");
        let err = text(&out.stderr);
        assert!(
            err.contains("no longer has its snapshot"),
            "{args:?}: {err}"
        );
        assert!(err.contains("nothing was written"), "{args:?}: {err}");
        assert!(
            err.contains(&format!("leep checkout --force {old_base}")),
            "{args:?}: {err}"
        );
        assert_eq!(wc.disk(), before, "{args:?}");
    }
    let out = wc.run(&["checkout", "--force", &old_base]);
    let (said, err) = ok(out);
    assert!(err.contains(&format!("snapshot {snapshot}")), "{err}");
    assert!(said.contains("leep saved restore 1"), "{said}");
    wc.ok(&["saved", "restore", "1", "--force"]);
    // Written by the cut-off run: the edits merged onto the new base.
    assert_eq!(wc.read("src/f12.txt"), "two 12\n");
    // Not written yet, and the user's own: as before the sync.
    assert_eq!(wc.read("src/f03.txt"), "mine 3\n");
    assert_eq!(wc.read("src/new.txt"), "new\n");
}

/// A 404 that is not Leep's own (a proxy that routes only some paths) says
/// nothing about the snapshot: the error is said as it is, and the record
/// stays, to be finished once the server answers again.
#[test]
fn a_404_from_a_proxy_keeps_the_record() {
    use common::{Gateway, GatewayPage};
    let (want, _) = control(None);
    let (mock, wc, _) = repo(None);
    wc.killed_at(&["sync"], "src/f20.txt");
    let before = wc.disk();
    mock.data.lock().unwrap().gateway = Some(Gateway::RebasePage(GatewayPage::html(404)));
    for args in [&["sync"][..], &["sync", "--abort"]] {
        // With a token, a proxy's 404 reads as not found, not as a login.
        let out = leep(wc.cache.path(), wc.dir.path())
            .env("LEEP_TOKEN", "t")
            .args(args)
            .output()
            .unwrap();
        assert_ne!(out.status.code(), Some(0), "{args:?}");
        let err = text(&out.stderr);
        assert!(err.contains("without a Leep error"), "{args:?}: {err}");
        assert!(
            !err.contains("no longer has its snapshot"),
            "{args:?}: {err}"
        );
        assert!(!err.contains("checkout --force"), "{args:?}: {err}");
        assert_eq!(wc.disk(), before, "{args:?}");
        let state: serde_json::Value =
            serde_json::from_slice(&fs::read(wc.path(".leep/state.json")).unwrap()).unwrap();
        assert!(
            state["overlaying"]["resume"].is_object(),
            "{args:?}: {state}"
        );
    }
    mock.data.lock().unwrap().gateway = None;
    wc.ok(&["sync"]);
    assert_eq!(wc.disk(), want);
}

/// `sync --abort` after a listed file was deleted and another edited:
/// the edit is kept, the deleted file is back as before the sync, and
/// both are named, in text and in `--json`.
#[test]
fn an_abort_names_what_was_kept_and_what_came_back() {
    for json in [false, true] {
        let (_mock, wc, _) = repo(None);
        let before = wc.disk();
        wc.killed_at(&["sync"], "src/f20.txt");
        wc.write("src/f11.txt", "late 11\n");
        fs::remove_file(wc.path("src/f12.txt")).unwrap();
        let args: &[&str] = match json {
            true => &["--json", "sync", "--abort"],
            false => &["sync", "--abort"],
        };
        let (out, _) = wc.ok(args);
        if json {
            let v: serde_json::Value = serde_json::from_str(&out).unwrap();
            assert_eq!(v["aborted"], "sync", "{v}");
            assert!(v.get("finished").is_none(), "{v}");
            assert_eq!(v["kept_edited"], serde_json::json!(["src/f11.txt"]), "{v}");
            assert_eq!(v["saved"]["entry"], 1, "{v}");
            assert_eq!(
                v["deleted_and_back"],
                serde_json::json!(["src/f12.txt"]),
                "{v}"
            );
        } else {
            assert!(out.contains("Put back"), "{out}");
            assert!(
                out.contains("src/f11.txt changed since the cut; kept a copy of 1"),
                "{out}"
            );
            assert!(
                out.contains("src/f12.txt was deleted since the cut and is back"),
                "{out}"
            );
        }
        assert_eq!(wc.disk(), before);
        wc.ok(&["saved", "restore", "1", "--force"]);
        assert_eq!(wc.read("src/f11.txt"), "late 11\n");
    }
}
