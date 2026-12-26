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
        let mut args = vec!["checkout", rev];
        args.extend(more);
        self.killed_at(&args, at);
    }

    /// Run `leep args` until it pauses just before writing or removing
    /// `at`, and kill it there.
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
            "removed 2 files that the cut-off checkout of"
        } else {
            "removed 3 files that the cut-off checkout of"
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
        // Without an exec bit (Windows), four.txt holds what the cut-off
        // target has, so it goes too.
        let gone = match (sparse, cfg!(unix)) {
            (true, true) => "): src/g/two.txt\n",
            (false, true) => "): out/g.txt, src/g/two.txt\n",
            (true, false) => "): src/g/four.txt, src/g/two.txt\n",
            (false, false) => "): out/g.txt, src/g/four.txt, src/g/two.txt\n",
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

/// On a disk that folds case, a file the killed checkout wrote under
/// another spelling of one of the new target's files (its name or its
/// folder's) goes like the rest it left, and the new target's file is
/// written under its own spelling, whatever it held; one edited since
/// stops the run before anything of the new target is written.
#[test]
fn a_spelling_of_the_new_targets_file_goes_where_case_folds() {
    let names = |dir: &std::path::Path| -> Vec<String> {
        let mut v: Vec<String> = fs::read_dir(dir)
            .unwrap()
            .map(|e| e.unwrap().file_name().to_string_lossy().into_owned())
            .filter(|n| n != ".leep")
            .collect();
        v.sort();
        v
    };
    // (the other target's spelling, what it holds there, edited after the kill)
    for (spelled, body, edit) in [
        ("src/Foo.txt", "same\n", false),
        ("src/Foo.txt", "other\n", false),
        ("Src/foo.txt", "same\n", false),
        ("src/Foo.txt", "same\n", true),
    ] {
        let case = format!("{spelled} holding {body:?}, edited {edit}");
        let mock = Mock::start();
        let main = mock.seed(None, &[("src/foo.txt", "same\n", R)], &[]);
        mock.seed_on(
            "other",
            Some(main),
            &[
                (spelled, body, R),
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
        let (top, name) = spelled.split_once('/').unwrap();
        assert!(names(wc.dir.path()).contains(&top.to_string()), "{case}");
        assert!(names(&wc.path(top)).contains(&name.to_string()), "{case}");
        if edit {
            fs::write(wc.path(spelled), "mine\n").unwrap();
            let out = wc.run(&["checkout", "main", "--force"]);
            assert!(!out.status.success(), "{case}");
            let err = String::from_utf8_lossy(&out.stderr);
            assert!(
                err.contains(&format!("{spelled} is, on this disk")),
                "{case}: {err}"
            );
            assert_eq!(
                fs::read_to_string(wc.path(spelled)).unwrap(),
                "mine\n",
                "{case}"
            );
            assert!(names(&wc.path(top)).contains(&name.to_string()), "{case}");
            continue;
        }
        let (_, err) = ok(wc.run(&["checkout", "main", "--force"]));
        assert!(
            err.contains(&format!("{spelled}, src/g/one.txt\n")),
            "{case}: {err}"
        );
        assert_eq!(names(wc.dir.path()), ["src"], "{case}");
        assert_eq!(names(&wc.path("src")), ["foo.txt"], "{case}");
        assert_eq!(
            fs::read_to_string(wc.path("src/foo.txt")).unwrap(),
            "same\n",
            "{case}"
        );
        let (out, _) = ok(wc.run(&["status"]));
        assert!(out.contains("working copy clean"), "{case}: {out}");
    }
}

/// A forced checkout that also narrows the copy looks only inside the
/// prefixes it leaves: a file the cut-off checkout wrote outside them stays
/// and is not named among those it took away.
#[test]
fn a_narrowing_forced_checkout_looks_only_inside_its_prefixes() {
    let (wc, cut) = repo(false, false);
    let cut = cut.to_string();
    wc.killed_before_writing(&cut, &[], "src/g/three.txt");
    assert_eq!(wc.disk()["out/g.txt"], "outside\n");
    let (_, err) = ok(wc.run(&["checkout", "main", "--force", "--prefix", "src"]));
    assert!(err.contains("): src/g/four.txt, src/g/one.txt\n"), "{err}");
    let named: Vec<&str> = err.lines().filter(|l| l.contains("cut-off")).collect();
    assert!(named.iter().all(|l| !l.contains("out/g.txt")), "{err}");
    assert_eq!(wc.disk()["out/g.txt"], "outside\n");
    assert!(!wc.disk().contains_key("src/g/four.txt"));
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

/// A forced checkout killed while it removes what the first cut-off one
/// left: the mark still names that one, so the next forced run finds the
/// rest and takes them away.
#[test]
fn a_forced_checkout_killed_among_the_removals_is_finished_by_the_next() {
    let (wc, cut) = repo(false, false);
    wc.killed_before_writing(&cut.to_string(), &[], "src/g/three.txt");
    // Removed in path order: out/g.txt, then src/g/four.txt.
    wc.killed_at(&["checkout", "main", "--force"], "src/g/four.txt");
    assert!(!wc.path("out/g.txt").exists());
    assert!(wc.path("src/g/four.txt").exists());
    let (_, err) = ok(wc.run(&["checkout", "main", "--force"]));
    assert_eq!(wc.disk(), main_tree(false, &[]));
    assert!(err.contains("): src/g/four.txt, src/g/one.txt\n"), "{err}");
}

/// When the cut-off target cannot be listed any more, the forced checkout
/// still runs, and warns that its files may be left.
#[test]
fn a_forced_checkout_goes_on_when_the_cut_off_target_is_gone() {
    let (wc, cut) = repo(true, false);
    wc.killed_before_writing(&cut.to_string(), &[], "src/g/three.txt");
    {
        let mut d = wc.mock.data.lock().unwrap();
        d.changesets.remove(&cut);
        d.files.remove(&cut);
    }
    let (_, err) = ok(wc.run(&["checkout", "main", "--force"]));
    assert!(
        err.contains("could not be listed") && err.contains("are still here"),
        "{err}"
    );
    let disk = wc.disk();
    assert_eq!(disk["src/both.txt"], "main\n");
    assert_eq!(disk["src/g/four.txt"], "four\n");
}

/// A file the cut-off checkout left where the new target needs a folder,
/// and the reverse: it goes first, so it is not in the way.
#[test]
fn a_left_file_or_folder_is_not_in_the_way() {
    for file_first in [true, false] {
        let mock = Mock::start();
        let (main_files, cut_files, gone): (Vec<_>, Vec<_>, &[&str]) = if file_first {
            // main has the folder src/a; the cut-off tree the file src/a.
            (
                vec![("src/a/b.txt", "b\n", R)],
                vec![("src/a", "a file\n", R), ("src/z.txt", "z\n", R)],
                &["src/a/b.txt"],
            )
        } else {
            (
                vec![("src/a", "a file\n", R)],
                vec![("src/a/b.txt", "b\n", R), ("src/z.txt", "z\n", R)],
                &["src/a"],
            )
        };
        let head = mock.seed(None, &main_files, &[]);
        mock.seed_on("other", Some(head), &cut_files, gone);
        let (cache, dir) = (tempfile::tempdir().unwrap(), tempfile::tempdir().unwrap());
        let url = mock.url.clone();
        ok(leep(cache.path(), dir.path())
            .args(["--server", url.as_str(), "init", "."])
            .output()
            .unwrap());
        let wc = Wc { mock, cache, dir };
        wc.killed_before_writing("other", &[], "src/z.txt");
        let (_, err) = ok(wc.run(&["checkout", "main", "--force"]));
        let want: BTreeMap<String, String> = main_files
            .iter()
            .map(|(p, b, _)| (p.to_string(), b.to_string()))
            .collect();
        assert_eq!(wc.disk(), want, "file first {file_first}: {err}");
    }
}

/// A left file changed after it was judged, as during the downloads, is
/// looked at again just before it goes: kept, and named.
#[test]
fn a_left_file_changed_before_it_goes_is_kept() {
    use leep_cli::cache::Cache;
    use leep_cli::commands::checkout::{checkout, CheckoutArgs};
    use leep_cli::commands::init::{self, InitArgs};
    use leep_cli::state::WorkCopy;
    let (wc, cut) = repo(false, false);
    wc.killed_before_writing(&cut.to_string(), &[], "src/g/three.txt");
    // A context for the same server, then the killed copy as its copy.
    let spare = tempfile::tempdir().unwrap();
    let args = InitArgs {
        profile: None,
        target_ref: "main".into(),
        prefixes: vec![],
        dir: Some(spare.path().to_path_buf()),
    };
    let (ctx, _) = init::run(
        &args,
        &wc.mock.url,
        None,
        false,
        Cache::new(wc.cache.path()),
        false,
    )
    .unwrap();
    let mut ctx = leep_cli::commands::Ctx {
        wc: WorkCopy::open(wc.dir.path()).unwrap(),
        ..ctx
    };
    let four = wc.path("src/g/four.txt");
    let _hook = leep_cli::materialize::test_hook::set(move |p| {
        if p == "src/g/four.txt" {
            fs::write(&four, "four, edited\n").unwrap();
        }
    });
    let rerun = CheckoutArgs {
        rev: "main".into(),
        prefixes: vec![],
        add_prefixes: vec![],
        profile: None,
        full: false,
        force: true,
    };
    checkout(&mut ctx, &rerun).unwrap();
    assert_eq!(
        wc.disk(),
        main_tree(false, &[("src/g/four.txt", "four, edited\n")])
    );
    assert_eq!(ctx.wc.state.materializing, None);
}

/// Twenty left files are named in the text, the rest counted; `--json`
/// lists every one, for checkout and for reset --hard.
#[test]
fn the_text_names_twenty_and_json_lists_every_left_file() {
    for reset in [false, true] {
        let mock = Mock::start();
        let head = mock.seed(None, &[("keep.txt", "k\n", R)], &[]);
        let names: Vec<String> = (0..25).map(|i| format!("g/f{i:02}.txt")).collect();
        let mut files: Vec<(&str, &str, FileKind)> =
            names.iter().map(|p| (p.as_str(), "g\n", R)).collect();
        files.push(("z.txt", "z\n", R));
        mock.seed_on("other", Some(head), &files, &[]);
        let (cache, dir) = (tempfile::tempdir().unwrap(), tempfile::tempdir().unwrap());
        let url = mock.url.clone();
        ok(leep(cache.path(), dir.path())
            .args(["--server", url.as_str(), "init", "."])
            .output()
            .unwrap());
        let wc = Wc { mock, cache, dir };
        wc.killed_before_writing("other", &[], "z.txt");
        fs::write(wc.path("g/f24.txt"), "edited\n").unwrap();
        let main = head.to_string();
        let args: Vec<&str> = if reset {
            vec!["reset", "--hard", "--force", &main]
        } else {
            vec!["checkout", "main", "--force"]
        };
        let (_, err) = ok(wc.run(&args));
        let shown = names[..20].join(", ");
        assert!(
            err.contains("removed 24 files that the cut-off checkout of")
                && err.contains(&format!("): {shown} and 4 more\n")),
            "reset {reset}: {err}"
        );
        // Again from the same state, for the JSON.
        fs::remove_file(wc.path("g/f24.txt")).unwrap();
        wc.killed_before_writing("other", &[], "z.txt");
        fs::write(wc.path("g/f24.txt"), "edited\n").unwrap();
        let mut json = vec!["--json"];
        json.extend(&args);
        let (out, _) = ok(wc.run(&json));
        let v: serde_json::Value = serde_json::from_str(&out).unwrap();
        let removed: Vec<&str> = v["cut_off_removed"]
            .as_array()
            .unwrap()
            .iter()
            .map(|p| p.as_str().unwrap())
            .collect();
        assert_eq!(removed, names[..24], "reset {reset}: {out}");
        assert_eq!(v["cut_off_kept"], serde_json::json!(["g/f24.txt"]), "{out}");
    }
}

/// A removal that fails stops the run, after naming what went before it.
#[cfg(unix)]
#[test]
fn a_failed_removal_names_what_went_before_it() {
    use std::os::unix::fs::PermissionsExt;
    let (wc, cut) = repo(false, false);
    wc.killed_before_writing(&cut.to_string(), &[], "src/g/three.txt");
    let g = wc.path("src/g");
    fs::set_permissions(&g, fs::Permissions::from_mode(0o555)).unwrap();
    if fs::write(g.join("probe"), "x").is_ok() {
        fs::remove_file(g.join("probe")).unwrap();
        fs::set_permissions(&g, fs::Permissions::from_mode(0o755)).unwrap();
        eprintln!("skipped: this user writes in a read-only folder");
        return;
    }
    let out = wc.run(&["checkout", "main", "--force"]);
    fs::set_permissions(&g, fs::Permissions::from_mode(0o755)).unwrap();
    assert!(!out.status.success());
    let err = text(&out.stderr);
    assert!(
        err.contains("removed 1 file that the cut-off checkout of")
            && err.contains("): out/g.txt\n"),
        "{err}"
    );
    assert!(!wc.path("out/g.txt").exists());
    // The mark still names the cut-off checkout: the next run finishes.
    let (_, err) = ok(wc.run(&["checkout", "main", "--force"]));
    assert!(err.contains("): src/g/four.txt, src/g/one.txt\n"), "{err}");
    assert_eq!(wc.disk(), main_tree(false, &[]));
}

/// A left file changed during the downloads stays, and where the target
/// needs a folder there, the run refuses before writing anything of the
/// target, with the mark still on the cut-off checkout.
#[test]
fn a_kept_left_file_in_the_way_stops_the_run_before_any_write() {
    use leep_cli::cache::Cache;
    use leep_cli::commands::checkout::{checkout, CheckoutArgs};
    use leep_cli::commands::init::{self, InitArgs};
    use leep_cli::state::WorkCopy;
    let mock = Mock::start();
    let head = mock.seed(None, &[("src/a/b.txt", "b\n", R)], &[]);
    let cut = mock.seed_on(
        "other",
        Some(head),
        &[("src/a", "a file\n", R), ("src/z.txt", "z\n", R)],
        &["src/a/b.txt"],
    );
    let (cache, dir) = (tempfile::tempdir().unwrap(), tempfile::tempdir().unwrap());
    let url = mock.url.clone();
    ok(leep(cache.path(), dir.path())
        .args(["--server", url.as_str(), "init", "."])
        .output()
        .unwrap());
    let wc = Wc { mock, cache, dir };
    wc.killed_before_writing("other", &[], "src/z.txt");
    let spare = tempfile::tempdir().unwrap();
    let args = InitArgs {
        profile: None,
        target_ref: "main".into(),
        prefixes: vec![],
        dir: Some(spare.path().to_path_buf()),
    };
    let (ctx, _) = init::run(
        &args,
        &wc.mock.url,
        None,
        false,
        Cache::new(wc.cache.path()),
        false,
    )
    .unwrap();
    let mut ctx = leep_cli::commands::Ctx {
        wc: WorkCopy::open(wc.dir.path()).unwrap(),
        ..ctx
    };
    let a = wc.path("src/a");
    let _hook = leep_cli::materialize::test_hook::set(move |p| {
        if p == "src/a" {
            fs::write(&a, "a file, edited\n").unwrap();
        }
    });
    let rerun = CheckoutArgs {
        rev: "main".into(),
        prefixes: vec![],
        add_prefixes: vec![],
        profile: None,
        full: false,
        force: true,
    };
    let e = checkout(&mut ctx, &rerun).unwrap_err().to_string();
    assert!(e.contains("src/a is a file here"), "{e}");
    assert_eq!(
        fs::read_to_string(wc.path("src/a")).unwrap(),
        "a file, edited\n"
    );
    assert!(!wc.path("src/a/b.txt").exists());
    let saved = WorkCopy::open(wc.dir.path()).unwrap().state;
    assert_eq!(saved.materializing, Some(cut));
}
