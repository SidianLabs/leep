//! `leep resolve --into TARGET PATH` (ADR 0147): the change to a file one
//! side moved or deleted and the other changed is merged into the file it
//! went to, and PATH goes. Against the mock server, which names moves as
//! similar here, so none is followed on its own.

mod common;

use std::fs;
use std::process::{Command, Output, Stdio};

use common::{Gateway, GatewayPage, Mock};
use leep_core::{ChangesetId, FileKind};
use serde_json::Value;
#[cfg(unix)]
use std::os::unix::fs::PermissionsExt;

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

    /// The one file a saved copy holds.
    fn saved_one(&self, n: &str) -> String {
        self.read(&format!(".leep/saved/{n}/files/0001"))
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
    // Markers left to edit are a conflict: exit 5, counted as one.
    assert_eq!(code, Some(5), "{v}");
    assert_eq!(v["conflicted_count"], 1, "{v}");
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
    let out = wc.run(&["resolve", "--into", "b.txt", "a.txt"]);
    assert_eq!(out.status.code(), Some(5), "{}", text(&out));
    assert!(
        text(&out).contains("with conflict markers"),
        "{}",
        text(&out)
    );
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

/// A working copy that changed a.txt to `yours` (dir/a.txt with `dir`),
/// stopped in a merge of a main that moved it to b.txt holding `moved`:
/// the path is on disk with your change, b.txt is main's.
fn stopped_by_their_move(dir: &str, yours: &str, moved: &str) -> (Mock, Wc) {
    let a = format!("{dir}a.txt");
    let mock = Mock::start();
    {
        let mut d = mock.data.lock().unwrap();
        d.plain_delete_conflicts = true;
        d.renames_similar = true;
    }
    let base = mock.seed(None, &[(&a, TEXT, REG), ("m.txt", "m\n", REG)], &[]);
    let wc = Wc::new(&mock);
    ok(&wc.run(&["switch", "-c", "review/edit"]));
    wc.write(&a, yours);
    wc.commit("edit a");
    ok(&wc.run(&["land"]));
    mock.seed(Some(base), &[("b.txt", moved, REG)], &[&a]);
    let (code, v) = wc.json(&["merge", "main"]);
    assert_eq!(code, Some(5), "{v}");
    assert_eq!(wc.conflicted_paths(), [a.as_str()], "{v}");
    assert_eq!(wc.read(&a), yours);
    (mock, wc)
}

/// The file's kind merges three ways: a kind one side changed is kept, a
/// kind both changed alike too, and two different ones are refused.
#[cfg(unix)]
#[test]
fn the_kind_merges_three_ways() {
    let exec =
        |wc: &Wc, rel: &str| fs::metadata(wc.path(rel)).unwrap().permissions().mode() & 0o111 != 0;
    // The move made b.txt executable; main changed the text.
    let (_mock, wc) = stopped(MOVED, EDITED);
    fs::set_permissions(wc.path("b.txt"), fs::Permissions::from_mode(0o755)).unwrap();
    let (code, v) = wc.json(&["resolve", "--into", "b.txt", "a.txt"]);
    assert_eq!(code, Some(0), "{v}");
    assert!(exec(&wc, "b.txt"));
    assert_eq!(
        wc.read("b.txt"),
        "zero\none\ntwo\nthree\nfour\nfive\nsix\nseven\n"
    );

    // Main made it executable and changed the text; b.txt kept the kind.
    let (mock, base) = seeded();
    let wc = Wc::new(&mock);
    ok(&wc.run(&["switch", "-c", "review/mv"]));
    wc.mv("a.txt", "b.txt");
    wc.write("b.txt", MOVED);
    wc.commit("move a");
    ok(&wc.run(&["land"]));
    mock.seed(Some(base), &[("a.txt", EDITED, FileKind::Executable)], &[]);
    let (code, v) = wc.json(&["merge", "main"]);
    assert_eq!(code, Some(5), "{v}");
    let (code, v) = wc.json(&["resolve", "--into", "b.txt", "a.txt"]);
    assert_eq!(code, Some(0), "{v}");
    assert!(exec(&wc, "b.txt"), "{v}");

    // Main changed only the kind: b.txt holds the base, so it is taken.
    let (mock, base) = seeded();
    let wc = Wc::new(&mock);
    ok(&wc.run(&["switch", "-c", "review/mv"]));
    wc.mv("a.txt", "b.txt");
    wc.commit("move a");
    ok(&wc.run(&["land"]));
    mock.seed(Some(base), &[("a.txt", TEXT, FileKind::Executable)], &[]);
    let (code, v) = wc.json(&["merge", "main"]);
    assert_eq!(code, Some(5), "{v}");
    let (code, v) = wc.json(&["resolve", "--into", "b.txt", "a.txt"]);
    assert_eq!(code, Some(0), "{v}");
    assert_eq!(v["merged"], "taken", "{v}");
    assert!(exec(&wc, "b.txt"), "{v}");
    assert_eq!(wc.read("b.txt"), TEXT);

    // The move made b.txt executable, main made a.txt a link: refused.
    let (mock, base) = seeded();
    let wc = Wc::new(&mock);
    ok(&wc.run(&["switch", "-c", "review/mv"]));
    wc.mv("a.txt", "b.txt");
    fs::set_permissions(wc.path("b.txt"), fs::Permissions::from_mode(0o755)).unwrap();
    wc.commit("move a");
    ok(&wc.run(&["land"]));
    mock.seed(Some(base), &[("a.txt", "m.txt", FileKind::Symlink)], &[]);
    let (code, v) = wc.json(&["merge", "main"]);
    assert_eq!(code, Some(5), "{v}");
    let out = wc.run(&["resolve", "--into", "b.txt", "a.txt"]);
    assert_eq!(out.status.code(), Some(1), "{}", text(&out));
    assert!(
        text(&out).contains("each changed the file's kind"),
        "{}",
        text(&out)
    );
    assert_eq!(wc.read("b.txt"), TEXT);
    assert!(exec(&wc, "b.txt"));
    assert_eq!(wc.conflicted_paths(), ["a.txt"]);
    assert!(!wc.path(".leep/saved/1").exists());
}

/// TARGET changed between the read and the copy: the copy is not of what
/// was merged, so nothing is written.
#[cfg(unix)]
#[test]
fn a_target_changed_after_it_was_read_is_not_written_over() {
    use std::io::{BufRead, BufReader, Write};
    let (_mock, wc) = stopped(MOVED, EDITED);
    let mut child = wc
        .command(&["resolve", "--into", "b.txt", "a.txt"])
        .env("LEEP_DEBUG_WAIT_BEFORE_WRITE", "(resolve --into: read)")
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    let mut err = BufReader::new(child.stderr.take().unwrap());
    let mut line = String::new();
    while !line.contains("waiting before writing (resolve --into: read)") {
        line.clear();
        assert!(err.read_line(&mut line).unwrap() > 0, "ended");
    }
    wc.write("b.txt", "meanwhile\n");
    child.stdin.take().unwrap().write_all(b"\n").unwrap();
    let mut rest = String::new();
    std::io::Read::read_to_string(&mut err, &mut rest).unwrap();
    let out = child.wait_with_output().unwrap();
    assert_eq!(out.status.code(), Some(1), "{rest}");
    assert!(rest.contains("b.txt changed while leep read it"), "{rest}");
    assert!(rest.contains("nothing was written"), "{rest}");
    assert_eq!(wc.read("b.txt"), "meanwhile\n");
    assert_eq!(wc.conflicted_paths(), ["a.txt"]);
}

/// PATH that cannot be looked at stops the resolve before any write.
#[cfg(unix)]
#[test]
fn a_path_that_cannot_be_looked_at_stops_it() {
    let (_mock, wc) = stopped_by_their_move("dir/", EDITED, MOVED);
    fs::set_permissions(wc.path("dir"), fs::Permissions::from_mode(0o000)).unwrap();
    if fs::symlink_metadata(wc.path("dir/a.txt")).is_ok() {
        // Running as root: the folder's mode does not stop a look.
        fs::set_permissions(wc.path("dir"), fs::Permissions::from_mode(0o755)).unwrap();
        return;
    }
    let out = wc.run(&["resolve", "--into", "b.txt", "dir/a.txt"]);
    fs::set_permissions(wc.path("dir"), fs::Permissions::from_mode(0o755)).unwrap();
    assert_eq!(out.status.code(), Some(1), "{}", text(&out));
    assert!(
        text(&out).contains("cannot look at dir/a.txt"),
        "{}",
        text(&out)
    );
    assert_eq!(wc.read("b.txt"), MOVED);
    assert_eq!(wc.read("dir/a.txt"), EDITED);
    assert!(!wc.path(".leep/saved/1").exists());
}

/// PATH that cannot be removed after TARGET was written: the error says
/// TARGET holds the change and how to finish, and PATH is still the
/// conflict.
#[cfg(unix)]
#[test]
fn a_path_that_cannot_be_removed_says_what_was_done() {
    let (_mock, wc) = stopped_by_their_move("dir/", EDITED, MOVED);
    fs::set_permissions(wc.path("dir"), fs::Permissions::from_mode(0o555)).unwrap();
    if fs::write(wc.path("dir/probe"), "").is_ok() {
        // Running as root: the folder's mode does not stop a remove.
        fs::set_permissions(wc.path("dir"), fs::Permissions::from_mode(0o755)).unwrap();
        return;
    }
    let out = wc.run(&["resolve", "--into", "b.txt", "dir/a.txt"]);
    fs::set_permissions(wc.path("dir"), fs::Permissions::from_mode(0o755)).unwrap();
    let all = text(&out);
    assert_eq!(out.status.code(), Some(1), "{all}");
    assert!(
        all.contains("b.txt was written with your change, but dir/a.txt could not be removed"),
        "{all}"
    );
    assert!(
        all.contains("delete dir/a.txt, then run `leep resolve --theirs dir/a.txt`"),
        "{all}"
    );
    let merged = "zero\none\ntwo\nthree\nfour\nfive\nsix\nseven\n";
    assert_eq!(wc.read("b.txt"), merged);
    assert_eq!(wc.conflicted_paths(), ["dir/a.txt"]);
    fs::remove_file(wc.path("dir/a.txt")).unwrap();
    ok(&wc.run(&["resolve", "--theirs", "dir/a.txt"]));
    assert!(wc.conflicted_paths().is_empty());
    assert_eq!(wc.read("b.txt"), merged);
}

/// The stop names `--into` only where it can work: not for a conflict an
/// older leep recorded without the base.
#[test]
fn the_hint_names_into_only_where_it_works() {
    // An unedited move, which the mock names as one.
    let (_mock, wc) = stopped(TEXT, EDITED);
    let st = ok(&wc.run(&["status"]));
    assert!(
        st.contains("`leep resolve --into b.txt a.txt` merges it there"),
        "{st}"
    );
    let state = wc.path(".leep/state.json");
    let mut v: Value = serde_json::from_str(&fs::read_to_string(&state).unwrap()).unwrap();
    v["sides"]["a.txt"]["deleted"]
        .as_object_mut()
        .unwrap()
        .remove("base");
    fs::write(&state, v.to_string()).unwrap();
    let st = ok(&wc.run(&["status"]));
    assert!(st.contains("renamed to b.txt"), "{st}");
    assert!(!st.contains("--into"), "{st}");
}

/// An untracked file the ignore rules keep out is not merged into.
#[test]
fn an_ignored_target_is_refused() {
    let (_mock, wc) = stopped(MOVED, EDITED);
    wc.write(".leepignore", "c.txt\n");
    wc.write("c.txt", MOVED);
    let out = wc.run(&["resolve", "--into", "c.txt", "a.txt"]);
    assert_eq!(out.status.code(), Some(1), "{}", text(&out));
    assert!(
        text(&out).contains("the ignore rules keep it out"),
        "{}",
        text(&out)
    );
    assert_eq!(wc.read("c.txt"), MOVED);
    assert_eq!(wc.conflicted_paths(), ["a.txt"]);
}

/// `merge --abort` after `--into` where main moved the file, merged
/// cleanly or with markers: b.txt was the merge's, so it goes, and a.txt
/// comes back with your change; `leep saved` holds what b.txt held.
#[test]
fn an_abort_after_into_a_file_main_moved_puts_back_both() {
    for (yours, moved, markers) in [
        (EDITED, MOVED, false),
        (
            "one\ntwo\nthree\nfour\nfive\nSIX\n",
            "one\ntwo\nthree\nfour\nfive\nsix!\n",
            true,
        ),
    ] {
        let (_mock, wc) = stopped_by_their_move("", yours, moved);
        let (code, v) = wc.json(&["resolve", "--into", "b.txt", "a.txt"]);
        assert_eq!(code, Some(if markers { 5 } else { 0 }), "{v}");
        let resolved = wc.read("b.txt");
        let (code, v) = wc.json(&["merge", "--abort"]);
        assert_eq!(code, Some(0), "{v}");
        assert_eq!(wc.read("a.txt"), yours, "{v}");
        assert!(!wc.has("b.txt"), "{v}");
        assert!(ok(&wc.run(&["status"])).contains("nothing to commit"));
        let n = v["saved"]["entry"].as_u64().unwrap().to_string();
        assert_eq!(v["saved"]["files"], serde_json::json!(["b.txt"]), "{v}");
        assert_eq!(wc.saved_one(&n), resolved, "{v}");
    }
}

/// `merge --abort` after `--into` where your side moved the file. With
/// markers, b.txt was recorded as the merge's conflict, and the abort puts
/// your version back. Merged cleanly, it was not: the abort keeps b.txt as
/// an edit of yours, merge's change in it, and names it in `kept_paths`;
/// the copy `--into` kept holds your version.
#[test]
fn an_abort_after_into_a_file_you_moved() {
    let clash = "one\ntwo\nthree\nfour\nfive\nSIX\n";
    let (_mock, wc) = stopped(clash, "one\ntwo\nthree\nfour\nfive\nsix!\n");
    let (code, v) = wc.json(&["resolve", "--into", "b.txt", "a.txt"]);
    assert_eq!(code, Some(5), "{v}");
    let resolved = wc.read("b.txt");
    let (code, v) = wc.json(&["merge", "--abort"]);
    assert_eq!(code, Some(0), "{v}");
    assert_eq!(wc.read("b.txt"), clash, "{v}");
    assert!(!wc.has("a.txt"));
    assert!(ok(&wc.run(&["status"])).contains("nothing to commit"));
    let n = v["saved"]["entry"].as_u64().unwrap().to_string();
    assert_eq!(v["saved"]["files"], serde_json::json!(["b.txt"]), "{v}");
    assert_eq!(wc.saved_one(&n), resolved);

    let (_mock, wc) = stopped(MOVED, EDITED);
    let (code, v) = wc.json(&["resolve", "--into", "b.txt", "a.txt"]);
    assert_eq!(code, Some(0), "{v}");
    let into = v["saved"]["entry"].as_u64().unwrap().to_string();
    let resolved = wc.read("b.txt");
    let (code, v) = wc.json(&["merge", "--abort"]);
    assert_eq!(code, Some(0), "{v}");
    assert_eq!(v["kept_paths"], serde_json::json!(["b.txt"]), "{v}");
    assert_eq!(wc.read("b.txt"), resolved);
    assert!(!wc.has("a.txt"));
    assert_eq!(wc.saved_one(&into), MOVED);
}

/// The sides are downloaded as a checkout downloads them: a blob that
/// fails once is tried again and the merge goes through; one that always
/// fails stops it with a.txt named, nothing written and the conflict open.
#[test]
fn a_side_that_cannot_be_downloaded_writes_nothing() {
    for flaky in [false, true] {
        let (mock, wc) = stopped(MOVED, EDITED);
        let h = leep_core::Hash::of_blob(TEXT.as_bytes());
        {
            let mut d = mock.data.lock().unwrap();
            match flaky {
                true => {
                    d.flaky_blobs.insert(h, 1);
                }
                false => {
                    d.fail_blobs.insert(h);
                }
            }
        }
        let a_before = wc.has("a.txt").then(|| wc.read("a.txt"));
        let fresh = tempfile::tempdir().unwrap();
        let out = wc
            .command(&["resolve", "--into", "b.txt", "a.txt"])
            .env("LEEP_CACHE_DIR", fresh.path())
            .env("LEEP_DEBUG_DOWNLOAD_BACKOFF_MS", "1")
            .output()
            .unwrap();
        if flaky {
            ok(&out);
            assert_eq!(
                wc.read("b.txt"),
                "zero\none\ntwo\nthree\nfour\nfive\nsix\nseven\n"
            );
            assert!(!wc.has("a.txt"));
        } else {
            assert_eq!(out.status.code(), Some(3), "{}", text(&out));
            assert!(
                text(&out).contains(&format!("(downloading blob {h}, the content of a.txt)")),
                "{}",
                text(&out)
            );
            assert_eq!(wc.read("b.txt"), MOVED);
            assert_eq!(wc.has("a.txt").then(|| wc.read("a.txt")), a_before);
            assert_eq!(wc.conflicted_paths(), ["a.txt"]);
        }
    }
}

/// A clash at b.txt, which holds a local edit: a version no server has.
fn local_clash() -> (Mock, Wc) {
    let moved = "one\ntwo\nthree\nfour\nfive\nSIX\n";
    let main = "one\ntwo\nthree\nfour\nfive\nsix!\n";
    let (mock, wc) = stopped(moved, main);
    wc.write("b.txt", "one\ntwo\nthree\nfour\nfive\nSIX here\n");
    (mock, wc)
}

/// TARGET's version is not on the server: its markers are written and its
/// two sides are not recorded, without a note; `--theirs` then says what
/// the missing record can mean.
#[test]
fn a_target_version_the_server_lacks_records_no_sides() {
    let (_mock, wc) = local_clash();
    let (code, v) = wc.json(&["resolve", "--into", "b.txt", "a.txt"]);
    assert_eq!(code, Some(5), "{v}");
    assert_eq!(v["merged"], "markers", "{v}");
    assert_eq!(v["sides_recorded"], false, "{v}");
    assert!(v.get("note").is_none(), "{v}");
    assert!(wc.read("b.txt").contains("<<<<<<< yours"));
    let out = wc.run(&["resolve", "--theirs", "b.txt"]);
    assert_eq!(out.status.code(), Some(1), "{}", text(&out));
    assert!(
        text(&out).contains("never uploaded or the server could not be asked"),
        "{}",
        text(&out)
    );
}

/// The server cannot be asked whether it holds both versions, because it
/// is away or refuses: the markers are written all the same, without
/// waiting out an outage, the sides are not recorded, and a note says why,
/// on stderr or as `note` in the one JSON answer.
#[test]
fn a_server_that_cannot_be_asked_leaves_the_sides_out_and_says_why() {
    let away = GatewayPage::json(502, r#"{"message":"Bad Gateway"}"#);
    let refused = GatewayPage::json(
        403,
        r#"{"error":"token may not read blobs","code":"forbidden"}"#,
    )
    .echoing();
    for (what, page, json) in [("away", away, false), ("refused", refused, true)] {
        let (mock, wc) = local_clash();
        mock.data.lock().unwrap().gateway = Some(Gateway::MissingPage(page));
        let started = std::time::Instant::now();
        let note = if json {
            let (code, v) = wc.json(&["resolve", "--into", "b.txt", "a.txt"]);
            assert_eq!(code, Some(5), "{what}: {v}");
            assert_eq!(v["sides_recorded"], false, "{what}: {v}");
            v["note"].as_str().unwrap_or_default().to_string()
        } else {
            let out = wc.run(&["resolve", "--into", "b.txt", "a.txt"]);
            assert_eq!(out.status.code(), Some(5), "{what}: {}", text(&out));
            String::from_utf8_lossy(&out.stderr).into_owned()
        };
        assert!(
            started.elapsed() < std::time::Duration::from_secs(10),
            "{what}: no outage wait"
        );
        assert!(
            note.contains("could not be asked whether it holds both versions of b.txt"),
            "{what}: {note}"
        );
        // In the client's own words.
        let words = if json {
            "token may not read blobs"
        } else {
            "502"
        };
        assert!(note.contains(words), "{what}: {note}");
        assert!(wc.read("b.txt").contains("<<<<<<< yours"), "{what}");
        assert!(!wc.has("a.txt"), "{what}");
        assert_eq!(wc.conflicted_paths(), ["b.txt"], "{what}");
    }
}
