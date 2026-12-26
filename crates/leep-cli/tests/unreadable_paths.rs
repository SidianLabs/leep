//! Paths leep cannot look at. Only "not found" means a file is gone: a
//! tracked file in a folder that cannot be listed, or one that cannot be
//! read, stops the command and is named, never counted as deleted. An
//! untracked folder that cannot be listed is warned about; an untracked
//! file that cannot be read is listed, and a commit refuses it.

#![cfg(unix)]

mod common;

use std::fs;
use std::os::unix::fs::PermissionsExt;
use std::path::Path;
use std::process::{Command, Output};

use common::Mock;
use leep_core::FileKind;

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

fn fails(out: Output) -> String {
    assert!(
        !out.status.success(),
        "succeeded\nstdout: {}\nstderr: {}",
        text(&out.stdout),
        text(&out.stderr)
    );
    text(&out.stderr)
}

struct Wc {
    mock: Mock,
    cache: tempfile::TempDir,
    dir: tempfile::TempDir,
}

impl Wc {
    /// A copy of `main` holding `files`, with `init_args` for `init`.
    fn new(files: &[(&str, &str, FileKind)], init_args: &[&str]) -> Wc {
        let mock = Mock::start();
        mock.seed(None, files, &[]);
        let (cache, dir) = (tempfile::tempdir().unwrap(), tempfile::tempdir().unwrap());
        let url = mock.url.clone();
        let mut args = vec!["--server", url.as_str(), "init"];
        args.extend(init_args);
        args.push(".");
        ok(leep(cache.path(), dir.path()).args(&args).output().unwrap());
        Wc { mock, cache, dir }
    }

    fn run(&self, args: &[&str]) -> Output {
        leep(self.cache.path(), self.dir.path())
            .args(args)
            .output()
            .unwrap()
    }

    fn path(&self, rel: &str) -> std::path::PathBuf {
        self.dir.path().join(rel)
    }

    fn main(&self) -> String {
        self.mock.data.lock().unwrap().refs["main"].to_string()
    }
}

/// Takes every permission from `p`; `false` (and the permissions back)
/// where that does not stop this process (as root), so the test is skipped
/// and says so.
fn lock(p: &Path) -> bool {
    fs::set_permissions(p, fs::Permissions::from_mode(0o000)).unwrap();
    let still = if p.is_dir() {
        fs::read_dir(p).is_ok()
    } else {
        fs::read(p).is_ok()
    };
    if still {
        unlock(p);
        eprintln!(
            "skipped: {} can still be read (running as root?)",
            p.display()
        );
        return false;
    }
    true
}

fn unlock(p: &Path) {
    let mode = if p.is_dir() { 0o755 } else { 0o644 };
    fs::set_permissions(p, fs::Permissions::from_mode(mode)).unwrap();
}

/// A tracked file in a folder that cannot be listed is not taken as
/// deleted: status, commit and land stop and name the folder, and nothing
/// is recorded or landed.
#[test]
fn a_folder_that_cannot_be_listed_is_not_taken_as_deleted() {
    let wc = Wc::new(&[("sub/f.txt", "f\n", R), ("a.txt", "a\n", R)], &[]);
    let main = wc.main();
    fs::write(wc.path("a.txt"), "a, edited\n").unwrap();
    if !lock(&wc.path("sub")) {
        return;
    }
    let err = fails(wc.run(&["status"]));
    assert!(
        err.contains("cannot look at 1 path that is or holds tracked files"),
        "{err}"
    );
    assert!(err.contains(": sub/ (Permission denied"), "{err}");
    assert!(err.contains("chmod u+rx FOLDER"), "{err}");
    if cfg!(target_os = "macos") {
        // macOS renames a folder only with write permission on it.
        assert!(!err.contains("rename"), "{err}");
        assert!(err.contains("Privacy & Security"), "{err}");
    } else {
        assert!(
            err.contains("`leep restore sub` to bring back the committed version"),
            "{err}"
        );
    }
    let err = fails(wc.run(&["commit", "-m", "edit a"]));
    assert!(err.contains("sub/"), "{err}");
    let err = fails(wc.run(&["land"]));
    assert!(err.contains("sub/"), "{err}");
    assert_eq!(wc.main(), main, "nothing landed");
    // The way out the hint gives works, and nothing was committed meanwhile.
    unlock(&wc.path("sub"));
    let (out, _) = ok(wc.run(&["status"]));
    assert!(out.contains("M a.txt"), "{out}");
    assert!(!out.contains("sub/f.txt"), "{out}");
}

/// A tracked file that cannot be read, changed since it was recorded,
/// stops status and commit, named.
#[test]
fn a_tracked_file_that_cannot_be_read_stops_the_commit() {
    let wc = Wc::new(&[("a.txt", "a\n", R), ("b.txt", "b\n", R)], &[]);
    fs::write(wc.path("a.txt"), "a, edited and longer\n").unwrap();
    fs::write(wc.path("b.txt"), "b, edited\n").unwrap();
    if !lock(&wc.path("a.txt")) {
        return;
    }
    let err = fails(wc.run(&["status"]));
    assert!(err.contains(": a.txt ("), "{err}");
    assert!(err.contains("chmod u+r FILE"), "{err}");
    let err = fails(wc.run(&["commit", "-m", "edits"]));
    assert!(err.contains("a.txt"), "{err}");
    unlock(&wc.path("a.txt"));
    let (out, _) = ok(wc.run(&["status"]));
    assert!(out.contains("M a.txt") && out.contains("M b.txt"), "{out}");
}

/// An untracked folder that cannot be listed does not stop a command, but
/// is named once in a warning, since a commit misses new files in it; an
/// ignored one is not mentioned.
#[test]
fn an_untracked_folder_is_warned_about_and_an_ignored_one_is_not() {
    let wc = Wc::new(&[("a.txt", "a\n", R), (".leepignore", "build/\n", R)], &[]);
    fs::create_dir_all(wc.path("new")).unwrap();
    fs::write(wc.path("new/n.txt"), "n\n").unwrap();
    fs::create_dir_all(wc.path("build")).unwrap();
    fs::write(wc.path("build/o.bin"), "o\n").unwrap();
    if !lock(&wc.path("new")) || !lock(&wc.path("build")) {
        unlock(&wc.path("new"));
        return;
    }
    let (out, err) = ok(wc.run(&["status"]));
    assert!(
        out.contains("nothing to commit among the files leep could look at"),
        "{out}"
    );
    assert!(!out.contains("clean"), "{out}");
    assert_eq!(
        err.matches("warning: cannot list 1 folder").count(),
        1,
        "{err}"
    );
    assert!(
        err.contains("a commit leaves new ones out: new/\n"),
        "{err}"
    );
    assert!(!err.contains("build"), "{err}");
    let (out, _) = ok(wc.run(&["status", "--json"]));
    let v: serde_json::Value = serde_json::from_str(&out).unwrap();
    assert_eq!(
        v["unreadable_folders"],
        serde_json::json!(["new/"]),
        "{out}"
    );
    fs::write(wc.path("a.txt"), "a, edited\n").unwrap();
    let (_, err) = ok(wc.run(&["commit", "-m", "edit a"]));
    assert!(err.contains("new/"), "{err}");
    unlock(&wc.path("new"));
    unlock(&wc.path("build"));
}

/// An untracked file that cannot be read is listed by status, with a
/// warning, and refused by commit, named; ignoring it, as the hint says,
/// lets the commit go on.
#[test]
fn an_untracked_file_that_cannot_be_read_is_listed_and_refused() {
    let wc = Wc::new(&[("a.txt", "a\n", R)], &[]);
    fs::write(wc.path("n.txt"), "n\n").unwrap();
    fs::write(wc.path("a.txt"), "a, edited\n").unwrap();
    if !lock(&wc.path("n.txt")) {
        return;
    }
    let (out, err) = ok(wc.run(&["status"]));
    assert!(out.contains("? n.txt (cannot be read)"), "{out}");
    assert!(err.contains("1 untracked file cannot be read"), "{err}");
    let (out, _) = ok(wc.run(&["status", "--json"]));
    let v: serde_json::Value = serde_json::from_str(&out).unwrap();
    assert_eq!(v["unreadable_files"], serde_json::json!(["n.txt"]), "{out}");
    let err = fails(wc.run(&["commit", "-m", "edit a"]));
    assert!(
        err.contains("cannot read 1 untracked file, so the commit cannot take it in: n.txt"),
        "{err}"
    );
    assert!(err.contains(".leepignore"), "{err}");
    fs::write(wc.path(".leepignore"), "n.txt\n").unwrap();
    ok(wc.run(&["commit", "-m", "edit a"]));
    let (out, _) = ok(wc.run(&["status"]));
    assert!(!out.contains("n.txt"), "{out}");
    unlock(&wc.path("n.txt"));
}

/// In a sparse copy, a folder inside a prefix that cannot be listed stops
/// status like one in a full copy; one outside the prefixes is not looked
/// at.
#[test]
fn a_folder_in_the_middle_of_a_sparse_copy_stops_status() {
    let wc = Wc::new(
        &[
            ("src/a/b/c.txt", "c\n", R),
            ("src/d.txt", "d\n", R),
            ("docs/e.md", "e\n", R),
        ],
        &["--prefix", "src"],
    );
    if !lock(&wc.path("src/a")) {
        return;
    }
    let err = fails(wc.run(&["status"]));
    assert!(err.contains(": src/a/ (Permission denied"), "{err}");
    let err = fails(wc.run(&["commit", "-m", "x"]));
    assert!(err.contains("src/a/"), "{err}");
    unlock(&wc.path("src/a"));
    let (out, _) = ok(wc.run(&["status"]));
    assert!(out.contains("working copy clean"), "{out}");
}

/// Twenty paths are named at most, then how many more.
#[test]
fn at_most_twenty_unreadable_paths_are_named() {
    let names: Vec<String> = (0..25).map(|i| format!("d{i:02}/f.txt")).collect();
    let files: Vec<(&str, &str, FileKind)> = names.iter().map(|n| (n.as_str(), "f\n", R)).collect();
    let wc = Wc::new(&files, &[]);
    for i in 0..25 {
        if !lock(&wc.path(&format!("d{i:02}"))) {
            for j in 0..i {
                unlock(&wc.path(&format!("d{j:02}")));
            }
            return;
        }
    }
    let err = fails(wc.run(&["status"]));
    assert!(err.contains("cannot look at 25 paths"), "{err}");
    assert!(err.contains("d19/, and 5 more"), "{err}");
    assert!(!err.contains("d20/"), "{err}");
    for i in 0..25 {
        unlock(&wc.path(&format!("d{i:02}")));
    }
}

/// The other way out the hint gives, where chmod does not help: rename the
/// folder aside (in its own parent: moving a folder to another one needs
/// write permission on it, and macOS needs it for any rename, so the hint
/// offers none there), and `leep restore` brings back the committed
/// version; the renamed folder only gets a warning, and a forced checkout
/// works after it.
#[test]
#[cfg(not(target_os = "macos"))]
fn moving_an_unreadable_folder_out_and_restoring_it_works() {
    let wc = Wc::new(&[("sub/f.txt", "f\n", R), ("a.txt", "a\n", R)], &[]);
    if !lock(&wc.path("sub")) {
        return;
    }
    fs::rename(wc.path("sub"), wc.path("sub.unreadable")).unwrap();
    ok(wc.run(&["restore", "sub"]));
    assert_eq!(fs::read_to_string(wc.path("sub/f.txt")).unwrap(), "f\n");
    let (out, err) = ok(wc.run(&["status"]));
    assert!(out.contains("nothing to commit among the files"), "{out}");
    assert!(err.contains("sub.unreadable/"), "{err}");
    let main = wc.main();
    ok(wc.run(&["checkout", &main, "--force"]));
    assert_eq!(fs::read_to_string(wc.path("sub/f.txt")).unwrap(), "f\n");
    unlock(&wc.path("sub.unreadable"));
    let (out, _) = ok(wc.run(&["status"]));
    assert!(
        out.contains("? sub.unreadable/f.txt") || out.contains("A sub.unreadable/f.txt"),
        "{out}"
    );
}

/// A tracked file that cannot be read, renamed aside as the hint says (on
/// every unix: a file needs no permission of its own to be renamed), and
/// brought back by `leep restore`.
#[test]
fn renaming_an_unreadable_file_aside_and_restoring_it_works() {
    let wc = Wc::new(&[("a.txt", "a\n", R), ("b.txt", "b\n", R)], &[]);
    fs::write(wc.path("a.txt"), "a, edited\n").unwrap();
    if !lock(&wc.path("a.txt")) {
        return;
    }
    let err = fails(wc.run(&["status"]));
    assert!(
        err.contains("rename it aside and run `leep restore a.txt`"),
        "{err}"
    );
    fs::rename(wc.path("a.txt"), wc.path("a.txt.unreadable")).unwrap();
    ok(wc.run(&["restore", "a.txt"]));
    assert_eq!(fs::read_to_string(wc.path("a.txt")).unwrap(), "a\n");
    let (out, _) = ok(wc.run(&["status"]));
    assert!(out.contains("? a.txt.unreadable (cannot be read)"), "{out}");
    assert!(
        !out.contains("D a.txt") && !out.contains("M a.txt"),
        "{out}"
    );
    unlock(&wc.path("a.txt.unreadable"));
}

/// A root ignore file that is there but cannot be read stops status and
/// commit, named: without its rules the `.env` it keeps out would be
/// committed. A line that is not a pattern is only warned about.
#[test]
fn an_ignore_file_that_cannot_be_read_stops_the_commit() {
    let wc = Wc::new(&[("a.txt", "a\n", R), (".gitignore", ".env\n", R)], &[]);
    fs::write(wc.path(".env"), "SECRET=1\n").unwrap();
    fs::write(wc.path("a.txt"), "a, edited\n").unwrap();
    let main = wc.main();
    if !lock(&wc.path(".gitignore")) {
        return;
    }
    let err = fails(wc.run(&["status"]));
    assert!(err.contains("cannot read .gitignore ("), "{err}");
    assert!(
        err.contains("cannot tell which files it keeps out"),
        "{err}"
    );
    assert!(err.contains("`leep restore .gitignore`"), "{err}");
    let err = fails(wc.run(&["commit", "-m", "edit a"]));
    assert!(err.contains(".gitignore"), "{err}");
    let err = fails(wc.run(&["land"]));
    assert!(err.contains(".gitignore"), "{err}");
    assert_eq!(wc.main(), main, "nothing landed");
    unlock(&wc.path(".gitignore"));
    // One never committed: restore has nothing to bring back.
    fs::write(wc.path(".leepignore"), "build/\n").unwrap();
    assert!(lock(&wc.path(".leepignore")));
    let err = fails(wc.run(&["status"]));
    assert!(err.contains("cannot read .leepignore ("), "{err}");
    assert!(
        err.contains("rename it aside; then run the command again"),
        "{err}"
    );
    assert!(!err.contains("leep restore"), "{err}");
    unlock(&wc.path(".leepignore"));
    // A bad line beside the good one: the warning, and .env stays out.
    fs::write(wc.path(".leepignore"), "[z-a]\n").unwrap();
    let (out, err) = ok(wc.run(&["status"]));
    assert!(!out.contains(".env"), "{out}");
    assert!(
        err.contains("warning: .leepignore has lines that are not patterns"),
        "{err}"
    );
    let (_, _) = ok(wc.run(&["commit", "-m", "edit a"]));
    let (out, _) = ok(wc.run(&["status"]));
    assert!(!out.contains(".env"), "{out}");
}

/// Where case folds, a tracked file whose folder is on disk spelled
/// otherwise and cannot be listed is not taken as deleted.
#[test]
fn a_folder_spelled_otherwise_that_cannot_be_listed_stops_status_where_case_folds() {
    let wc = Wc::new(&[("sub/f.txt", "f\n", R), ("a.txt", "a\n", R)], &[]);
    if !wc.path(".LEEP").exists() {
        eprintln!("skipped: this file system keeps case apart");
        return;
    }
    fs::rename(wc.path("sub"), wc.path("Sub-tmp")).unwrap();
    fs::rename(wc.path("Sub-tmp"), wc.path("Sub")).unwrap();
    if !lock(&wc.path("Sub")) {
        return;
    }
    let err = fails(wc.run(&["status"]));
    assert!(err.contains("sub/f.txt") || err.contains("Sub/"), "{err}");
    let err = fails(wc.run(&["commit", "-m", "x"]));
    assert!(err.contains("cannot look at"), "{err}");
    unlock(&wc.path("Sub"));
}

/// An ignore file is read whole: a line that is not UTF-8 (a Latin-1
/// comment) is taken as it is and the rules below it hold, and a line that
/// is not a pattern beside a good one only warns.
#[test]
fn every_rule_of_an_ignore_file_counts_whatever_its_other_lines() {
    let wc = Wc::new(&[("a.txt", "a\n", R)], &[]);
    fs::write(wc.path(".gitignore"), b"# caf\xe9\n.env\n").unwrap();
    fs::write(wc.path(".leepignore"), "[z-a]\nbuild/\n").unwrap();
    fs::write(wc.path(".env"), "SECRET=1\n").unwrap();
    fs::create_dir_all(wc.path("build")).unwrap();
    fs::write(wc.path("build/out.bin"), "o\n").unwrap();
    fs::write(wc.path("a.txt"), "a, edited\n").unwrap();
    let (out, err) = ok(wc.run(&["status"]));
    assert!(!out.contains(".env") && !out.contains("build/"), "{out}");
    assert!(
        err.contains("warning: .leepignore has lines that are not patterns")
            && err.contains("line 1:"),
        "{err}"
    );
    assert!(!err.contains(".gitignore"), "{err}");
    ok(wc.run(&["commit", "-m", "edit a"]));
    let (out, _) = ok(wc.run(&["status"]));
    assert!(!out.contains(".env") && !out.contains("build/"), "{out}");
}

/// A forced checkout that would write into an untracked folder that cannot
/// be listed stops before its first write, naming the folder: what the
/// write would replace there cannot be seen.
#[test]
fn a_forced_checkout_stops_at_an_unlistable_folder_it_writes_into() {
    let mock = Mock::start();
    let main = mock.seed(None, &[("a.txt", "a\n", R)], &[]);
    let other = mock.seed_on(
        "other",
        Some(main),
        &[("a.txt", "a, other\n", R), ("new/x.txt", "x\n", R)],
        &[],
    );
    let (cache, dir) = (tempfile::tempdir().unwrap(), tempfile::tempdir().unwrap());
    let url = mock.url.clone();
    ok(leep(cache.path(), dir.path())
        .args(["--server", url.as_str(), "init", "."])
        .output()
        .unwrap());
    let wc = Wc { mock, cache, dir };
    fs::create_dir_all(wc.path("new")).unwrap();
    fs::write(wc.path("new/x.txt"), "mine\n").unwrap();
    if !lock(&wc.path("new")) {
        return;
    }
    let other = other.to_string();
    let err = fails(wc.run(&["checkout", &other, "--force"]));
    assert!(err.contains("new/ cannot be listed, and"), "{err}");
    assert!(err.contains("has new/x.txt in it"), "{err}");
    assert!(err.contains("nothing was written"), "{err}");
    // new/ is not tracked: restore has nothing to bring back there.
    if cfg!(target_os = "macos") {
        assert!(!err.contains("rename"), "{err}");
    } else {
        assert!(
            err.contains("rename it aside; then run the command again"),
            "{err}"
        );
    }
    assert!(!err.contains("leep restore"), "{err}");
    assert_eq!(fs::read_to_string(wc.path("a.txt")).unwrap(), "a\n");
    unlock(&wc.path("new"));
    assert_eq!(fs::read_to_string(wc.path("new/x.txt")).unwrap(), "mine\n");
}

/// While some folder cannot be listed, a tracked file whose path now holds
/// what cannot be recorded (a folder, a FIFO) is deleted, as is one that is
/// gone: only a file or link there may be in the folder not listed.
#[test]
fn a_tracked_file_replaced_by_a_folder_or_fifo_is_deleted_beside_an_unlistable_folder() {
    let wc = Wc::new(
        &[
            ("notes", "n\n", R),
            ("pipe", "p\n", R),
            ("gone.txt", "g\n", R),
            ("a.txt", "a\n", R),
        ],
        &[],
    );
    fs::remove_file(wc.path("notes")).unwrap();
    fs::create_dir(wc.path("notes")).unwrap();
    fs::write(wc.path("notes/a"), "a\n").unwrap();
    fs::remove_file(wc.path("pipe")).unwrap();
    let made = Command::new("mkfifo").arg(wc.path("pipe")).status();
    assert!(made.is_ok_and(|s| s.success()), "mkfifo");
    fs::remove_file(wc.path("gone.txt")).unwrap();
    fs::create_dir(wc.path("locked")).unwrap();
    fs::write(wc.path("locked/l.txt"), "l\n").unwrap();
    if !lock(&wc.path("locked")) {
        return;
    }
    let (out, err) = ok(wc.run(&["status"]));
    for line in ["D notes", "D pipe", "D gone.txt", "notes/a"] {
        assert!(out.contains(line), "{line}: {out}");
    }
    assert!(err.contains("locked/"), "{err}");
    ok(wc.run(&["commit", "-m", "replace notes"]));
    let (out, _) = ok(wc.run(&["status"]));
    for path in ["notes", "pipe", "gone.txt"] {
        assert!(!out.contains(&format!("D {path}")), "{path}: {out}");
    }
    unlock(&wc.path("locked"));
}
