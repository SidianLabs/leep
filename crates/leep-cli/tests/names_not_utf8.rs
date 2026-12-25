//! Files whose name is not UTF-8, which leep cannot store: `status`, `diff`
//! and `commit` name them (escaped) instead of passing over them in
//! silence, and a checkout never deletes one. Also a folder where the
//! target has a file, which a checkout replaces only when nothing but the
//! tracked files it removes is in it.

mod common;

use std::fs;
use std::path::Path;
use std::process::{Command, Output};

use common::Mock;
use leep_core::FileKind;

fn leep(cache: &Path, dir: &Path, args: &[&str]) -> Output {
    let mut c = Command::new(env!("CARGO_BIN_EXE_leep"));
    for (k, _) in std::env::vars() {
        if k.starts_with("LEEP_") {
            c.env_remove(k);
        }
    }
    c.current_dir(dir)
        .env("LEEP_CACHE_DIR", cache)
        .env("LEEP_AUTHOR", "tester")
        .env("NO_COLOR", "1")
        .args(args)
        .output()
        .unwrap()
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
        "should fail\nstdout: {}",
        text(&out.stdout)
    );
    text(&out.stderr)
}

struct Wc {
    mock: Mock,
    cache: tempfile::TempDir,
    dir: tempfile::TempDir,
}

impl Wc {
    fn new(files: &[(&str, &str, FileKind)]) -> Wc {
        let mock = Mock::start();
        mock.seed(None, files, &[]);
        let cache = tempfile::tempdir().unwrap();
        let dir = tempfile::tempdir().unwrap();
        ok(leep(
            cache.path(),
            dir.path(),
            &["--server", &mock.url, "init", "."],
        ));
        Wc { mock, cache, dir }
    }

    fn run(&self, args: &[&str]) -> Output {
        leep(self.cache.path(), self.dir.path(), args)
    }

    fn path(&self, rel: &str) -> std::path::PathBuf {
        self.dir.path().join(rel)
    }
}

/// A name that is not UTF-8 under `dir`, or `None` where the file system
/// takes only UTF-8 names.
#[cfg(unix)]
fn bad(dir: &Path, bytes: &[u8]) -> Option<std::path::PathBuf> {
    use std::os::unix::ffi::OsStrExt;
    let p = dir.join(std::ffi::OsStr::from_bytes(bytes));
    match fs::write(&p, "x\n") {
        Ok(()) => Some(p),
        Err(e) => {
            eprintln!("skipped: this file system takes only UTF-8 names ({e})");
            None
        }
    }
}

#[cfg(unix)]
#[test]
fn status_names_the_files_it_leaves_out_but_not_ignored_ones() {
    use std::os::unix::ffi::OsStrExt;
    let wc = Wc::new(&[
        ("keep.txt", "ok\n", FileKind::Regular),
        (".leepignore", "*.log\n", FileKind::Regular),
    ]);
    let Some(_) = bad(wc.dir.path(), b"bad\xff.txt") else {
        return;
    };
    let folder = wc.dir.path().join(std::ffi::OsStr::from_bytes(b"d\xfe"));
    fs::create_dir(&folder).unwrap();
    fs::write(folder.join("in.txt"), "x\n").unwrap();
    bad(wc.dir.path(), b"skip\xff.log").unwrap();

    let (out, err) = ok(wc.run(&["status"]));
    assert!(out.contains("nothing to commit"), "{out}");
    assert!(!out.contains("clean"), "not called clean: {out}");
    assert!(
        err.contains(
            "warning: status leaves out 2 files whose name is not UTF-8, which leep cannot \
             store: bad\\xff.txt, d\\xfe/"
        ),
        "{err}"
    );
    assert!(!err.contains("skip"), "an ignored file is not named: {err}");

    let (out, _) = ok(wc.run(&["--json", "status"]));
    let v: serde_json::Value = serde_json::from_str(&out).unwrap();
    assert_eq!(
        v["not_utf8"],
        serde_json::json!(["bad\\xff.txt", "d\\xfe/"])
    );
    assert_eq!(v["changes"], serde_json::json!([]));
}

#[cfg(unix)]
#[test]
fn a_clean_status_has_no_new_field() {
    let wc = Wc::new(&[("keep.txt", "ok\n", FileKind::Regular)]);
    let (out, err) = ok(wc.run(&["--json", "status"]));
    let v: serde_json::Value = serde_json::from_str(&out).unwrap();
    assert!(v.get("not_utf8").is_none(), "{out}");
    assert_eq!(err, "");
}

#[cfg(unix)]
#[test]
fn commit_names_them_and_records_the_rest() {
    let wc = Wc::new(&[("keep.txt", "ok\n", FileKind::Regular)]);
    let Some(b) = bad(wc.dir.path(), b"bad\xff.txt") else {
        return;
    };
    // Only such files: nothing to commit, and it says why.
    let err = fails(wc.run(&["commit", "-m", "x"]));
    assert!(err.contains("bad\\xff.txt"), "{err}");
    assert!(
        err.contains("the files left are only ones whose names leep cannot store"),
        "{err}"
    );
    assert!(err.contains("rename them to UTF-8 names"), "{err}");

    // With a change beside them: the commit goes on, with the warning.
    fs::write(wc.path("keep.txt"), "changed\n").unwrap();
    let (_, err) = ok(wc.run(&["commit", "-m", "x"]));
    assert!(
        err.contains("warning: the commit leaves out 1 file whose name is not UTF-8"),
        "{err}"
    );
    assert!(b.exists(), "the file is still there");
    let (out, _) = ok(wc.run(&["--json", "show", "@"]));
    assert!(
        out.contains("keep.txt") && out.matches(".txt").count() == 1,
        "{out}"
    );
    let (out, _) = ok(wc.run(&["--json", "status"]));
    let v: serde_json::Value = serde_json::from_str(&out).unwrap();
    assert_eq!(v["changes"], serde_json::json!([]));
    assert_eq!(v["not_utf8"], serde_json::json!(["bad\\xff.txt"]));
}

#[cfg(unix)]
#[test]
fn diff_names_them() {
    let wc = Wc::new(&[("keep.txt", "ok\n", FileKind::Regular)]);
    if bad(wc.dir.path(), b"bad\xff.txt").is_none() {
        return;
    }
    fs::write(wc.path("keep.txt"), "changed\n").unwrap();
    let (out, err) = ok(wc.run(&["diff"]));
    assert!(out.contains("+changed"), "{out}");
    assert!(
        err.contains("warning: the diff leaves out 1 file whose name is not UTF-8")
            && err.contains("bad\\xff.txt"),
        "{err}"
    );
    let (out, _) = ok(wc.run(&["--json", "diff"]));
    let v: serde_json::Value = serde_json::from_str(&out).unwrap();
    assert_eq!(v["not_utf8"], serde_json::json!(["bad\\xff.txt"]));
    // A path filter that leaves it out leaves out the warning too.
    let (_, err) = ok(wc.run(&["diff", "keep.txt"]));
    assert!(!err.contains("UTF-8"), "{err}");
}

/// The tracked folder `d` becomes a file: the checkout removes the folder
/// once its tracked files are gone, as `--force` always did.
#[test]
fn a_tracked_folder_becomes_a_file() {
    let wc = Wc::new(&[
        ("keep.txt", "ok\n", FileKind::Regular),
        ("d/t.txt", "t\n", FileKind::Regular),
    ]);
    let main = wc.mock.data.lock().unwrap().refs["main"];
    wc.mock.seed_on(
        "other",
        Some(main),
        &[("d", "a file\n", FileKind::Regular)],
        &["d/t.txt"],
    );
    let (out, _) = ok(wc.run(&["checkout", "other"]));
    assert!(out.contains("Checked out"), "{out}");
    assert_eq!(fs::read_to_string(wc.path("d")).unwrap(), "a file\n");
    let (out, _) = ok(wc.run(&["status"]));
    assert!(out.contains("working copy clean"), "{out}");
}

/// The same with more in `d` than its tracked files: refused, `--force`
/// too, before anything is written; what is in `d` is named and kept.
#[test]
fn a_folder_holding_other_files_is_never_replaced() {
    let wc = Wc::new(&[
        ("keep.txt", "ok\n", FileKind::Regular),
        ("d/t.txt", "t\n", FileKind::Regular),
    ]);
    let main = wc.mock.data.lock().unwrap().refs["main"];
    wc.mock.seed_on(
        "other",
        Some(main),
        &[("d", "a file\n", FileKind::Regular)],
        &["d/t.txt"],
    );
    fs::create_dir(wc.path("d/empty")).unwrap();
    #[cfg(unix)]
    let odd = bad(&wc.path("d"), b"bad\xff.txt");
    // Nothing in `d` status lists: only this check stops the checkout.
    let err = fails(wc.run(&["checkout", "other"]));
    assert!(err.contains("d is a folder here"), "{err}");
    assert!(!err.contains("--force"), "--force does not help: {err}");
    // A new file too: without --force the uncommitted change stops it
    // first; with it, this check still does.
    fs::write(wc.path("d/mine.txt"), "mine\n").unwrap();
    assert!(fails(wc.run(&["checkout", "other"])).contains("uncommitted changes"));
    for args in [
        &["checkout", "other"][..],
        &["checkout", "--force", "other"],
    ] {
        let err = fails(wc.run(args));
        if args.len() == 3 {
            assert!(
                err.contains("d is a folder here") && err.contains("nothing was written"),
                "{err}"
            );
            assert!(
                err.contains("d/mine.txt") && err.contains("d/empty/"),
                "{err}"
            );
            assert!(!err.contains("--force"), "--force does not help: {err}");
        }
        #[cfg(unix)]
        if odd.is_some() && args.len() == 3 {
            assert!(err.contains("d/bad\\xff.txt"), "{err}");
        }
        assert_eq!(fs::read_to_string(wc.path("d/t.txt")).unwrap(), "t\n");
        assert_eq!(fs::read_to_string(wc.path("d/mine.txt")).unwrap(), "mine\n");
        #[cfg(unix)]
        if let Some(p) = &odd {
            assert!(p.exists());
        }
        // Not left part-way: status reads as before.
        ok(wc.run(&["status"]));
    }
}

/// main has `d/...` from `files`, `other` has the file `d` instead.
fn folder_then_file(files: &[(&str, &str, FileKind)], gone: &[&str]) -> Wc {
    let wc = Wc::new(files);
    let main = wc.mock.data.lock().unwrap().refs["main"];
    wc.mock.seed_on(
        "other",
        Some(main),
        &[("d", "a file\n", FileKind::Regular)],
        gone,
    );
    wc
}

fn is_the_file(wc: &Wc) {
    assert_eq!(fs::read_to_string(wc.path("d")).unwrap(), "a file\n");
    let (out, _) = ok(wc.run(&["status"]));
    assert!(out.contains("working copy clean"), "{out}");
}

/// An empty folder of the user's where the target adds a file: it goes,
/// as an empty folder holds nothing to lose; with --force or without.
#[test]
fn an_empty_folder_where_a_file_goes_is_replaced() {
    for force in [false, true] {
        let wc = folder_then_file(&[("keep.txt", "ok\n", FileKind::Regular)], &[]);
        fs::create_dir(wc.path("d")).unwrap();
        let mut args = vec!["checkout", "other"];
        if force {
            args.push("--force");
        }
        ok(wc.run(&args));
        is_the_file(&wc);
    }
}

/// A tracked file the user replaced with an empty folder: --force puts the
/// file back; without it the deleted file is a change, and it refuses.
#[test]
fn a_tracked_file_replaced_by_an_empty_folder() {
    let wc = Wc::new(&[("f", "one\n", FileKind::Regular)]);
    let main = wc.mock.data.lock().unwrap().refs["main"];
    wc.mock.seed_on(
        "other",
        Some(main),
        &[("f", "two\n", FileKind::Regular)],
        &[],
    );
    fs::remove_file(wc.path("f")).unwrap();
    fs::create_dir(wc.path("f")).unwrap();
    fails(wc.run(&["checkout", "other"]));
    assert!(wc.path("f").is_dir());
    ok(wc.run(&["checkout", "--force", "other"]));
    assert_eq!(fs::read_to_string(wc.path("f")).unwrap(), "two\n");
}

/// An empty folder inside `d` that removing a tracked file prunes anyway
/// is not in the way.
#[test]
fn an_empty_folder_the_checkout_prunes_is_not_in_the_way() {
    let wc = folder_then_file(
        &[("d/sub/t.txt", "t\n", FileKind::Regular)],
        &["d/sub/t.txt"],
    );
    fs::remove_file(wc.path("d/sub/t.txt")).unwrap();
    ok(wc.run(&["checkout", "--force", "other"]));
    is_the_file(&wc);
}

/// Run `checkout other` until it pauses just before writing `d`, and kill
/// it there: the tracked files below `d` are removed, the file not written.
#[cfg(debug_assertions)]
fn killed_before_writing_d(wc: &Wc) {
    use std::io::{BufRead, BufReader};
    let mut c = Command::new(env!("CARGO_BIN_EXE_leep"));
    for (k, _) in std::env::vars() {
        if k.starts_with("LEEP_") {
            c.env_remove(k);
        }
    }
    let mut child = c
        .current_dir(wc.dir.path())
        .env("LEEP_CACHE_DIR", wc.cache.path())
        .env("LEEP_AUTHOR", "tester")
        .env("LEEP_DEBUG_PAUSE_BEFORE_WRITE", "d")
        .args(["checkout", "other"])
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::piped())
        .spawn()
        .unwrap();
    let mut lines = BufReader::new(child.stderr.take().unwrap()).lines();
    let paused = lines.any(|l| l.unwrap().contains("paused before writing d"));
    child.kill().unwrap();
    child.wait().unwrap();
    assert!(paused, "the checkout never got to writing d");
}

/// A checkout killed after it emptied `d`, with `d` made again (empty) as
/// a kill before the pruning leaves it: run again, it finishes.
#[cfg(debug_assertions)]
#[test]
fn a_checkout_killed_before_the_folder_went_finishes() {
    let wc = folder_then_file(&[("d/t.txt", "t\n", FileKind::Regular)], &["d/t.txt"]);
    killed_before_writing_d(&wc);
    fs::create_dir_all(wc.path("d")).unwrap();
    ok(wc.run(&["checkout", "other"]));
    is_the_file(&wc);
}

/// The same with a file of the user's put in `d` before running it again:
/// refused, and the message says the checkout is still part way.
#[cfg(debug_assertions)]
#[test]
fn a_resumed_checkout_refused_says_it_is_still_part_way() {
    let wc = folder_then_file(&[("d/t.txt", "t\n", FileKind::Regular)], &["d/t.txt"]);
    killed_before_writing_d(&wc);
    fs::create_dir_all(wc.path("d")).unwrap();
    fs::write(wc.path("d/mine.txt"), "mine\n").unwrap();
    let err = fails(wc.run(&["checkout", "other"]));
    assert!(err.contains("d is a folder here"), "{err}");
    assert!(
        err.contains("nothing more was written") && err.contains("still part way"),
        "{err}"
    );
    assert!(!err.contains("; nothing was written"), "{err}");
    assert_eq!(fs::read_to_string(wc.path("d/mine.txt")).unwrap(), "mine\n");
}

/// A file made in `d` while the files download: the look again before the
/// first write refuses, and nothing was written.
#[test]
fn a_file_put_in_the_folder_during_the_download_stops_it_before_any_write() {
    for force in [false, true] {
        let wc = folder_then_file(
            &[
                ("keep.txt", "ok\n", FileKind::Regular),
                ("d/t.txt", "t\n", FileKind::Regular),
            ],
            &["d/t.txt"],
        );
        let late = wc.path("d/late.txt");
        wc.mock.data.lock().unwrap().on_first_blob = Some(Box::new(move || {
            fs::write(&late, "late\n").unwrap();
        }));
        let mut args = vec!["checkout", "other"];
        if force {
            args.push("--force");
        }
        let err = fails(wc.run(&args));
        assert!(
            wc.mock.data.lock().unwrap().on_first_blob.take().is_none(),
            "nothing was downloaded"
        );
        assert!(
            err.contains("d is a folder here")
                && err.contains("d/late.txt")
                && err.contains("nothing was written"),
            "{err}"
        );
        assert_eq!(fs::read_to_string(wc.path("d/t.txt")).unwrap(), "t\n");
        assert_eq!(fs::read_to_string(wc.path("d/late.txt")).unwrap(), "late\n");
        // Not part way: status reads.
        ok(wc.run(&["status"]));
    }
}

/// `d/sub/deep/t.txt` tracked, the user removed `d/sub/deep` whole: the
/// pruning stops at the missing folder, and the checkout removes the empty
/// `d/sub` with `d` itself.
#[test]
fn empty_folders_the_pruning_cannot_reach_go_with_the_folder() {
    let wc = folder_then_file(
        &[("d/sub/deep/t.txt", "t\n", FileKind::Regular)],
        &["d/sub/deep/t.txt"],
    );
    fs::remove_dir_all(wc.path("d/sub/deep")).unwrap();
    ok(wc.run(&["checkout", "--force", "other"]));
    is_the_file(&wc);
}

/// A file put in `d` after the checkout began writing (here, just before
/// it writes `d`): kept, and the checkout stops part way, saying so.
#[cfg(debug_assertions)]
#[test]
fn a_file_put_in_the_folder_while_writing_is_kept_and_stops_it_part_way() {
    use std::io::{BufRead, BufReader, Write};
    let wc = folder_then_file(
        &[
            ("a.txt", "a\n", FileKind::Regular),
            ("d/t.txt", "t\n", FileKind::Regular),
        ],
        &["d/t.txt"],
    );
    let mut c = Command::new(env!("CARGO_BIN_EXE_leep"));
    for (k, _) in std::env::vars() {
        if k.starts_with("LEEP_") {
            c.env_remove(k);
        }
    }
    let mut child = c
        .current_dir(wc.dir.path())
        .env("LEEP_CACHE_DIR", wc.cache.path())
        .env("LEEP_AUTHOR", "tester")
        .env("LEEP_DEBUG_WAIT_BEFORE_WRITE", "d")
        .args(["checkout", "--force", "other"])
        .stdin(std::process::Stdio::piped())
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::piped())
        .spawn()
        .unwrap();
    let mut err = BufReader::new(child.stderr.take().unwrap());
    let mut line = String::new();
    while !line.contains("waiting before writing d") {
        line.clear();
        assert!(err.read_line(&mut line).unwrap() > 0, "it never got to d");
    }
    fs::create_dir_all(wc.path("d")).unwrap();
    fs::write(wc.path("d/late.txt"), "late\n").unwrap();
    writeln!(child.stdin.take().unwrap()).unwrap();
    let mut rest = String::new();
    std::io::Read::read_to_string(&mut err, &mut rest).unwrap();
    assert!(!child.wait().unwrap().success());
    assert!(
        rest.contains("it holds d/late.txt")
            && rest.contains("what is in it is kept")
            && rest.contains("part way to"),
        "{rest}"
    );
    assert!(
        rest.contains("leep checkout --force"),
        "the part-way hint: {rest}"
    );
    assert_eq!(fs::read_to_string(wc.path("d/late.txt")).unwrap(), "late\n");
}
