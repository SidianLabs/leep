//! `leep checkout --force` after a checkout killed part-way: the files the
//! killed run wrote of its own target are not in the record, so they look
//! like the user's new files. The forced checkout gives what finishing the
//! killed one first would: those holding what its target has go, and are
//! named; those that differ are kept, and named.

#![cfg(debug_assertions)]

mod common;

use std::collections::BTreeMap;
use std::fs;
use std::path::Path;
use std::process::{Command, Output};

use common::Mock;
use leep_core::{ChangesetId, FileKind};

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
    mock: Mock,
    cache: tempfile::TempDir,
    dir: tempfile::TempDir,
}

impl Wc {
    fn run(&self, args: &[&str]) -> Output {
        leep(self.cache.path(), self.dir.path())
            .args(args)
            .output()
            .unwrap()
    }

    fn path(&self, rel: &str) -> std::path::PathBuf {
        self.dir.path().join(rel)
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
                    let rel = rel.to_string_lossy().replace('\\', "/");
                    out.insert(rel, fs::read_to_string(&p).unwrap());
                }
            }
        }
        out
    }

    /// Run `checkout rev` (and `more`) until it pauses just before writing
    /// `at`, and kill it there, as a power cut or `kill -9` would.
    fn killed_before_writing(&self, rev: &str, more: &[&str], at: &str) {
        use std::io::{BufRead, BufReader};
        let mut child = leep(self.cache.path(), self.dir.path())
            .env("LEEP_DEBUG_PAUSE_BEFORE_WRITE", at)
            .args(["checkout", rev])
            .args(more)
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
        assert!(paused, "the checkout never got to writing {at}: {seen:?}");
    }
}

const R: FileKind = FileKind::Regular;

/// `main` (the copy's base): two files in `src`, one outside it. `cut`, the
/// checkout that is killed: `src/both.txt` changed and four files in
/// `src/g` that `main` lacks. Backward, `cut` is `main`'s parent (whose
/// files `main` deleted); forward, a child of `main` on `other`.
fn repo(forward: bool, sparse: bool) -> (Wc, ChangesetId) {
    let mock = Mock::start();
    let g = [
        ("src/g/four.txt", "four\n", R),
        ("src/g/one.txt", "one\n", R),
        ("src/g/three.txt", "three\n", R),
        ("src/g/two.txt", "two\n", R),
    ];
    let main = [
        ("src/keep.txt", "keep\n", R),
        ("src/both.txt", "main\n", R),
        ("out/x.txt", "x\n", R),
    ];
    let cut = if forward {
        let head = mock.seed(None, &main, &[]);
        let mut files = g.to_vec();
        files.push(("src/both.txt", "cut\n", R));
        files.push(("out/g.txt", "outside\n", R));
        mock.seed_on("other", Some(head), &files, &[])
    } else {
        let mut files = g.to_vec();
        files.extend([
            ("src/keep.txt", "keep\n", R),
            ("src/both.txt", "cut\n", R),
            ("out/x.txt", "x\n", R),
            ("out/g.txt", "outside\n", R),
        ]);
        let old = mock.seed(None, &files, &[]);
        let gone: Vec<&str> = g.iter().map(|f| f.0).chain(["out/g.txt"]).collect();
        mock.seed(Some(old), &[("src/both.txt", "main\n", R)], &gone);
        old
    };
    let (cache, dir) = (tempfile::tempdir().unwrap(), tempfile::tempdir().unwrap());
    let url = mock.url.clone();
    let mut init = vec!["--server", url.as_str(), "init"];
    if sparse {
        init.extend(["--prefix", "src"]);
    }
    init.push(".");
    ok(leep(cache.path(), dir.path()).args(&init).output().unwrap());
    (Wc { mock, cache, dir }, cut)
}

/// The copy after `checkout main --force`: `main`'s files, and the user's.
fn main_tree(sparse: bool, also: &[(&str, &str)]) -> BTreeMap<String, String> {
    let want: BTreeMap<String, String> = [("src/keep.txt", "keep\n"), ("src/both.txt", "main\n")]
        .into_iter()
        .chain((!sparse).then_some(("out/x.txt", "x\n")))
        .chain(also.iter().copied())
        .map(|(p, b)| (p.to_string(), b.to_string()))
        .collect();
    want
}

#[test]
fn a_forced_checkout_takes_away_what_a_killed_checkout_wrote() {
    for (forward, sparse) in [(false, false), (true, false), (false, true), (true, true)] {
        let case = format!("forward {forward}, sparse {sparse}");
        let (wc, cut) = repo(forward, sparse);
        let cut = cut.to_string();
        // Written in path order: src/both.txt, then g/four and g/one; the
        // kill comes before g/three.
        wc.killed_before_writing(&cut, &[], "src/g/three.txt");
        assert_eq!(
            fs::read_to_string(wc.path("src/g/four.txt")).unwrap(),
            "four\n",
            "{case}"
        );
        fs::write(wc.path("src/notes.txt"), "mine\n").unwrap();
        let (_, err) = ok(wc.run(&["checkout", "main", "--force"]));
        assert_eq!(
            wc.disk(),
            main_tree(sparse, &[("src/notes.txt", "mine\n")]),
            "{case}"
        );
        // Outside the prefixes in a sparse copy, out/g.txt was not written.
        let gone = if sparse {
            "removing 2 files that the cut-off checkout of"
        } else {
            "removing 3 files that the cut-off checkout of"
        };
        let named = if sparse {
            "): src/g/four.txt, src/g/one.txt\n"
        } else {
            "): out/g.txt, src/g/four.txt, src/g/one.txt\n"
        };
        assert!(err.contains(gone) && err.contains(named), "{case}: {err}");
        let (out, _) = ok(wc.run(&["--json", "status"]));
        let st: serde_json::Value = serde_json::from_str(&out).unwrap();
        let changed: Vec<&str> = st["changes"]
            .as_array()
            .unwrap()
            .iter()
            .map(|c| c["path"].as_str().unwrap())
            .collect();
        assert_eq!(changed, ["src/notes.txt"], "{case}");
        drop(wc.mock);
    }
}

/// A file of the killed checkout's target that holds its content and kind
/// goes, even one that stood there before (as a forced checkout allows):
/// finished, that checkout would have tracked it. One edited since, or
/// given another executable bit, is kept and named.
#[test]
fn a_forced_checkout_decides_by_content_and_kind() {
    for (forward, sparse) in [(false, false), (true, true)] {
        let case = format!("forward {forward}, sparse {sparse}");
        let (wc, cut) = repo(forward, sparse);
        let cut = cut.to_string();
        fs::create_dir_all(wc.path("src/g")).unwrap();
        fs::write(wc.path("src/g/two.txt"), "two\n").unwrap();
        // Only a forced checkout starts with an untracked file there.
        wc.killed_before_writing(&cut, &["--force"], "src/g/three.txt");
        fs::write(wc.path("src/g/one.txt"), "one, edited\n").unwrap();
        let mut also = vec![("src/g/one.txt", "one, edited\n")];
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let p = wc.path("src/g/four.txt");
            fs::set_permissions(&p, fs::Permissions::from_mode(0o755)).unwrap();
            also.push(("src/g/four.txt", "four\n"));
        }
        let (_, err) = ok(wc.run(&["checkout", "main", "--force"]));
        assert_eq!(wc.disk(), main_tree(sparse, &also), "{case}");
        let gone = if sparse {
            "): src/g/two.txt\n"
        } else {
            "): out/g.txt, src/g/two.txt\n"
        };
        assert!(
            err.contains(&format!("the cut-off checkout of {cut} left")) && err.contains(gone),
            "{case}: {err}"
        );
        let kept = if cfg!(unix) {
            "with other content or kind, as edits: src/g/four.txt, src/g/one.txt\n"
        } else {
            "with other content or kind, as edits: src/g/one.txt\n"
        };
        assert!(err.contains(kept), "{case}: {err}");
    }
}

/// On a disk that folds case, a file of the killed checkout's target
/// spelled as one of the new target's is that file: it stays.
#[test]
fn a_spelling_of_the_new_targets_file_stays_where_case_folds() {
    let mock = Mock::start();
    let main = mock.seed(None, &[("src/foo.txt", "same\n", R)], &[]);
    mock.seed_on(
        "other",
        Some(main),
        &[
            ("src/Foo.txt", "same\n", R),
            ("src/g/one.txt", "one\n", R),
            ("src/g/two.txt", "two\n", R),
        ],
        &["src/foo.txt"],
    );
    let (cache, dir) = (tempfile::tempdir().unwrap(), tempfile::tempdir().unwrap());
    let url = mock.url.clone();
    ok(leep(cache.path(), dir.path())
        .args(["--server", url.as_str(), "init", "."])
        .output()
        .unwrap());
    let wc = Wc { mock, cache, dir };
    if !wc.path(".LEEP").exists() {
        eprintln!("skipped: this file system keeps case apart");
        return;
    }
    wc.killed_before_writing("other", &[], "src/g/two.txt");
    let (_, err) = ok(wc.run(&["checkout", "main", "--force"]));
    assert_eq!(
        fs::read_to_string(wc.path("src/foo.txt")).unwrap(),
        "same\n"
    );
    assert!(!err.contains("src/Foo.txt"), "{err}");
    let (out, _) = ok(wc.run(&["status"]));
    assert!(out.contains("working copy clean"), "{out}");
}

/// Finishing the killed checkout, forced or not, is as before: its target's
/// tree, and nothing said about files cut off.
#[test]
fn finishing_the_killed_checkout_says_nothing_of_it() {
    for force in [false, true] {
        let (wc, cut) = repo(false, false);
        let cut = cut.to_string();
        wc.killed_before_writing(&cut, &[], "src/g/three.txt");
        let mut args = vec!["checkout", cut.as_str()];
        if force {
            args.push("--force");
        }
        let (_, err) = ok(wc.run(&args));
        assert!(!err.contains("cut-off"), "{err}");
        assert_eq!(wc.disk()["src/g/three.txt"], "three\n");
        assert_eq!(wc.disk()["out/g.txt"], "outside\n");
    }
}

/// `reset --hard --force` moves the files as a forced checkout does, and
/// does not list the files it removed among those it kept.
#[test]
fn a_hard_reset_after_a_killed_checkout_takes_them_away_too() {
    let (wc, cut) = repo(false, false);
    wc.killed_before_writing(&cut.to_string(), &[], "src/g/three.txt");
    fs::write(wc.path("src/notes.txt"), "mine\n").unwrap();
    let main = wc.mock.data.lock().unwrap().refs["main"].to_string();
    let out = wc.run(&["reset", "--hard", "--force", &main]);
    let (stdout, err) = ok(out);
    assert_eq!(wc.disk(), main_tree(false, &[("src/notes.txt", "mine\n")]));
    assert!(
        err.contains("): out/g.txt, src/g/four.txt, src/g/one.txt\n"),
        "{err}"
    );
    let all = format!("{stdout}{err}");
    let kept: Vec<&str> = all.lines().filter(|l| l.contains("kept")).collect();
    assert!(kept.iter().all(|l| !l.contains("src/g/")), "{all}");
}
