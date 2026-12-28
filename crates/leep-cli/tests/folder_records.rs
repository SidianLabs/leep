//! What a working copy's `.leep` records is checked when it is read: a path
//! that leaves the working copy, or a link where leep keeps a file, is
//! refused before any command writes, and the file outside stays as it was.

mod common;

use std::fs;
use std::path::{Path, PathBuf};
use std::process::{Command, Output};

use common::Mock;
use leep_core::FileKind;
use serde_json::{json, Value};

fn leep(cache: &Path, dir: &Path, args: &[&str]) -> Command {
    let mut c = Command::new(env!("CARGO_BIN_EXE_leep"));
    for (k, _) in std::env::vars() {
        if k.starts_with("LEEP_") {
            c.env_remove(k);
        }
    }
    c.current_dir(dir)
        .env("LEEP_CACHE_DIR", cache)
        .env("LEEP_AUTHOR", "tester")
        .env("LEEP_LOCK_WAIT", "0")
        .env("NO_COLOR", "1")
        .args(args);
    c
}

fn text(b: &[u8]) -> String {
    String::from_utf8_lossy(b).into_owned()
}

fn ok(out: Output) -> String {
    assert!(
        out.status.success(),
        "exit {:?}\nstdout: {}\nstderr: {}",
        out.status.code(),
        text(&out.stdout),
        text(&out.stderr)
    );
    text(&out.stdout)
}

/// A working copy of `main` (a.txt, dir/b.txt) with a branch `side`, beside
/// a file and a folder outside it that no command may touch.
struct Folder {
    mock: Mock,
    cache: tempfile::TempDir,
    top: tempfile::TempDir,
    main: String,
}

impl Folder {
    fn new() -> Folder {
        let mock = Mock::start();
        let main = mock.seed(
            None,
            &[
                ("a.txt", "a\n", FileKind::Regular),
                ("dir/b.txt", "b\n", FileKind::Regular),
            ],
            &[],
        );
        mock.seed_on(
            "side",
            Some(main),
            &[("a.txt", "side\n", FileKind::Regular)],
            &[],
        );
        let f = Folder {
            mock,
            cache: tempfile::tempdir().unwrap(),
            top: tempfile::tempdir().unwrap(),
            main: main.to_string(),
        };
        fs::create_dir(f.wc()).unwrap();
        ok(f.run(&["--server", &f.mock.url.clone(), "init", "."]));
        fs::write(f.outside(), "keep\n").unwrap();
        fs::create_dir(f.top.path().join("outdir")).unwrap();
        fs::write(f.top.path().join("outdir/x"), "keep\n").unwrap();
        f
    }

    fn wc(&self) -> PathBuf {
        self.top.path().join("wc")
    }

    fn outside(&self) -> PathBuf {
        self.top.path().join("outside.txt")
    }

    fn run(&self, args: &[&str]) -> Output {
        leep(self.cache.path(), &self.wc(), args).output().unwrap()
    }

    fn state(&self) -> Value {
        serde_json::from_slice(&fs::read(self.wc().join(".leep/state.json")).unwrap()).unwrap()
    }

    fn set(&self, file: &str, v: &Value) {
        fs::write(
            self.wc().join(".leep").join(file),
            serde_json::to_vec(v).unwrap(),
        )
        .unwrap();
    }

    /// Change state.json as `f` says.
    fn prepare(&self, f: impl FnOnce(&mut Value)) {
        let mut st = self.state();
        f(&mut st);
        self.set("state.json", &st);
    }

    /// One recorded entry, to put under another name.
    fn entry(&self) -> Value {
        self.state()["files"]["a.txt"].clone()
    }

    /// Every file of the working copy and outside it, with its bytes.
    fn snapshot(&self) -> Vec<(PathBuf, Vec<u8>)> {
        let mut out = Vec::new();
        let mut todo = vec![self.top.path().to_path_buf()];
        while let Some(d) = todo.pop() {
            for e in fs::read_dir(&d).unwrap() {
                let p = e.unwrap().path();
                // The lock is taken, and its empty file made, before the
                // records are read; the notices poll keeps its own time.
                if p.file_name().is_some_and(|n| {
                    let n = n.to_string_lossy();
                    n.starts_with("lock") || n == "notices.json"
                }) {
                    continue;
                }
                let md = fs::symlink_metadata(&p).unwrap();
                if md.is_dir() {
                    todo.push(p);
                } else if md.is_file() {
                    out.push((p.clone(), fs::read(&p).unwrap()));
                } else {
                    out.push((p.clone(), Vec::new()));
                }
            }
        }
        out.sort();
        out
    }

    /// `args` is refused naming `.leep/{file}` and `field`, and nothing in
    /// the working copy or outside it changed.
    fn refused(&self, args: &[&str], file: &str, field: &str) {
        let before = self.snapshot();
        let out = self.run(args);
        let err = text(&out.stderr);
        assert!(!out.status.success(), "{args:?} went ahead: {err}");
        assert!(
            err.contains(&format!(".leep/{file}: {field} names ")),
            "{args:?}: {err}"
        );
        assert_eq!(fs::read_to_string(self.outside()).unwrap(), "keep\n");
        let after = self.snapshot();
        let changed: Vec<String> = after
            .iter()
            .filter(|e| !before.contains(e))
            .chain(before.iter().filter(|e| !after.contains(e)))
            .map(|(p, b)| format!("{}: {}", p.display(), text(b)))
            .collect();
        assert!(changed.is_empty(), "{args:?} changed: {changed:#?}");
    }
}

/// The paths a prepared state may name to reach the file outside.
fn escapes(f: &Folder) -> Vec<String> {
    vec![
        "../outside.txt".into(),
        "dir/../../outside.txt".into(),
        f.outside().to_string_lossy().into_owned(),
    ]
}

#[test]
fn status_refuses_a_conflict_recorded_outside() {
    let f = Folder::new();
    for p in escapes(&f) {
        f.prepare(|s| s["conflicts"] = json!([p]));
        f.refused(&["status"], "state.json", "conflicts");
    }
}

#[test]
fn resolve_refuses_a_side_recorded_outside() {
    let f = Folder::new();
    let side = json!({"label": "x", "file": {"content": f.entry()["content"], "kind": "regular", "size": 2}});
    for p in escapes(&f) {
        f.prepare(|s| {
            s["unresolved"] = json!([p]);
            s["sides"] = json!({ p.clone(): {"ours": side.clone(), "theirs": {"label": "y"}} });
        });
        f.refused(&["resolve", "--theirs", "."], "state.json", "unresolved");
    }
}

#[test]
fn restore_refuses_a_file_recorded_outside() {
    let f = Folder::new();
    let e = f.entry();
    for p in escapes(&f) {
        f.prepare(|s| s["files"][&p] = e.clone());
        f.refused(&["restore", "."], "state.json", "files");
    }
}

#[test]
fn the_aborts_refuse_a_path_recorded_outside() {
    let f = Folder::new();
    let base = f.state()["base"].clone();
    for p in escapes(&f) {
        f.prepare(|s| {
            s["merge_in_progress"] = json!({"other": base, "message": "m", "added": [p]})
        });
        f.refused(
            &["merge", "--abort"],
            "state.json",
            "merge_in_progress.added",
        );
        f.prepare(|s| {
            s["merge_in_progress"] = Value::Null;
            s["pick_in_progress"] =
                json!({"from": base, "message": "m", "wrote": { p.clone(): null }});
        });
        f.refused(
            &["cherry-pick", "--abort"],
            "state.json",
            "pick_in_progress.wrote",
        );
        f.prepare(|s| {
            s["pick_in_progress"] =
                json!({"from": base, "message": "m", "revert": true, "added": [p]});
        });
        f.refused(
            &["revert", "--abort"],
            "state.json",
            "pick_in_progress.added",
        );
        f.prepare(|s| {
            s["pick_in_progress"] = Value::Null;
            s["restack"] = json!({
                "branch": "side", "branch_tip": base, "target": "main",
                "target_head": base, "name": "side-2", "left": [], "copied": [],
                "onto": base, "stop_paths": { p.clone(): null },
            });
        });
        f.refused(&["restack", "--abort"], "state.json", "restack.stop_paths");
        f.prepare(|s| {
            s["restack"]["stop_paths"] = json!({});
            s["restack"]["aborting"] = json!({"kept": [], "discarded": [p], "made": false});
        });
        f.refused(
            &["restack", "--abort"],
            "state.json",
            "restack.aborting.discarded",
        );
        f.prepare(|s| s["restack"] = Value::Null);
    }
}

#[test]
fn commands_that_move_the_working_copy_refuse_a_file_recorded_outside() {
    let f = Folder::new();
    let e = f.entry();
    let main = f.main.clone();
    let runs: [&[&str]; 7] = [
        &["sync"],
        &["land"],
        &["checkout", &main],
        &["checkout", "--force", &main],
        &["switch", "side"],
        &["reset", "--hard", &main],
        &["bisect", "start", "side", &main],
    ];
    for p in escapes(&f) {
        f.prepare(|s| s["files"][&p] = e.clone());
        for args in runs {
            f.refused(args, "state.json", "files");
        }
    }
}

#[test]
fn a_write_left_part_way_is_refused_where_it_names_a_path_outside() {
    let f = Folder::new();
    let base = f.state()["base"].clone();
    for p in escapes(&f) {
        f.prepare(|s| s["overlaying"] = json!({"base": base, "paths": [p]}));
        f.refused(&["sync"], "state.json", "overlaying.paths");
        f.refused(&["status"], "state.json", "overlaying.paths");
    }
}

/// The record of a clean merge cut off while it wrote names the paths its
/// abort puts back: one outside is refused too.
#[test]
fn a_cut_off_clean_merge_is_refused_where_it_names_a_path_outside() {
    let f = Folder::new();
    let base = f.state()["base"].clone();
    for p in escapes(&f) {
        f.prepare(|s| {
            s["overlaying"] = json!({"base": base, "paths": [], "clean_op": {
                "by": "merge", "wrote": {p.clone(): null}}})
        });
        f.refused(
            &["merge", "--abort"],
            "state.json",
            "overlaying.clean_op.wrote",
        );
        f.prepare(|s| {
            s["overlaying"] = json!({"base": base, "paths": [], "clean_op": {
                "by": "merge", "wrote": {}, "wrote_kinds": {p.clone(): "regular"}}})
        });
        f.refused(&["status"], "state.json", "overlaying.clean_op.wrote_kinds");
    }
}

#[test]
fn a_prefix_outside_the_working_copy_is_refused() {
    let f = Folder::new();
    let cfg: Value =
        serde_json::from_slice(&fs::read(f.wc().join(".leep/config.json")).unwrap()).unwrap();
    for p in ["..", "../outdir", "/", "/etc"] {
        let mut c = cfg.clone();
        c["prefixes"] = json!([p]);
        f.set("config.json", &c);
        f.refused(&["status"], "config.json", "prefixes");
        f.refused(&["diff"], "config.json", "prefixes");
    }
}

#[test]
fn workspace_list_refuses_folders_that_are_not_absolute() {
    let f = Folder::new();
    f.set(
        "workspaces.json",
        &json!({"workspaces": [{"root": "../outdir", "added": 0}]}),
    );
    f.refused(&["workspace", "list"], "workspaces.json", "workspaces.root");
    fs::remove_file(f.wc().join(".leep/workspaces.json")).unwrap();
    f.set(
        "workspace.json",
        &json!({"origin": "../outdir", "generated_session": null}),
    );
    f.refused(&["workspace", "list"], "workspace.json", "origin");
}

/// A listed workspace whose own records name a path outside is shown as
/// unreadable, and nothing there or outside it is touched.
#[test]
fn workspace_list_does_not_follow_a_listed_folders_bad_records() {
    let f = Folder::new();
    let other = f.top.path().join("other");
    fs::create_dir(&other).unwrap();
    ok(leep(
        f.cache.path(),
        &other,
        &["--server", &f.mock.url, "init", "."],
    )
    .output()
    .unwrap());
    let st_path = other.join(".leep/state.json");
    let mut st: Value = serde_json::from_slice(&fs::read(&st_path).unwrap()).unwrap();
    st["conflicts"] = json!(["../outside.txt"]);
    fs::write(&st_path, serde_json::to_vec(&st).unwrap()).unwrap();
    let root = fs::canonicalize(&other).unwrap();
    f.set(
        "workspaces.json",
        &json!({"workspaces": [{"root": root, "added": 0}]}),
    );
    let before = f.snapshot();
    let out = ok(f.run(&["--json", "workspace", "list"]));
    let v: Value = serde_json::from_str(&out).unwrap();
    assert_eq!(v["workspaces"][1]["status"], "unreadable", "{out}");
    assert_eq!(f.snapshot(), before);
}

/// States as leep writes them keep working: the oldest shape (a base and
/// files only), and names that are unusual but inside the working copy.
#[test]
fn honest_records_keep_working() {
    let mock = Mock::start();
    let names = [
        "with space/ünïcode ✓.txt",
        "a..b",
        "...x",
        "-dash",
        ".gitignore",
        "dir.leep/f",
        "x.git",
        "deep/er/still/file",
    ];
    let files: Vec<(&str, &str, FileKind)> = names
        .iter()
        .map(|n| (*n, "x\n", FileKind::Regular))
        .collect();
    let main = mock.seed(None, &files, &[]);
    let cache = tempfile::tempdir().unwrap();
    let top = tempfile::tempdir().unwrap();
    let wc = top.path().join("wc");
    fs::create_dir(&wc).unwrap();
    ok(
        leep(cache.path(), &wc, &["--server", &mock.url, "init", "."])
            .output()
            .unwrap(),
    );
    let st_path = wc.join(".leep/state.json");
    let full: Value = serde_json::from_slice(&fs::read(&st_path).unwrap()).unwrap();
    // The fields the first leep wrote.
    let oldest = json!({"base": full["base"], "files": full["files"]});
    fs::write(&st_path, serde_json::to_vec(&oldest).unwrap()).unwrap();
    let out = ok(leep(cache.path(), &wc, &["--json", "status"])
        .output()
        .unwrap());
    let v: Value = serde_json::from_str(&out).unwrap();
    assert_eq!(v["changes"], json!([]), "{out}");
    fs::write(wc.join("a..b"), "edited\n").unwrap();
    ok(leep(cache.path(), &wc, &["restore", "."]).output().unwrap());
    assert_eq!(fs::read_to_string(wc.join("a..b")).unwrap(), "x\n");
    ok(leep(cache.path(), &wc, &["checkout", &main.to_string()])
        .output()
        .unwrap());
    ok(leep(cache.path(), &wc, &["sync"]).output().unwrap());
    for n in names {
        assert_eq!(fs::read_to_string(wc.join(n)).unwrap(), "x\n", "{n}");
    }
}

/// A link at `at` to the folder `target`: a symlink on Unix, and on Windows
/// a junction, which needs no special right and which leep must treat as a
/// link as well.
fn link_dir(target: &Path, at: &Path) {
    #[cfg(unix)]
    std::os::unix::fs::symlink(target, at).unwrap();
    #[cfg(windows)]
    {
        // cmd takes a `/` in a path for the start of a switch.
        let native = |p: &Path| p.components().collect::<PathBuf>();
        let out = Command::new("cmd")
            .arg("/c")
            .arg("mklink")
            .arg("/J")
            .arg(native(at))
            .arg(native(target))
            .output()
            .unwrap();
        assert!(out.status.success(), "mklink /J: {}", text(&out.stderr));
        assert!(fs::symlink_metadata(at).unwrap().file_type().is_symlink());
    }
}

/// A temp folder that is a link to another folder is refused, and the
/// files there stay.
#[test]
fn a_temp_folder_that_is_a_link_is_refused() {
    let f = Folder::new();
    let tmp = f.wc().join(".leep/tmp");
    let _ = fs::remove_dir_all(&tmp);
    link_dir(&f.top.path().join("outdir"), &tmp);
    let main = f.main.clone();
    for args in [
        &["sync"][..],
        &["checkout", "side"],
        &["restore", "."],
        &["checkout", &main],
    ] {
        let out = f.run(args);
        assert!(!out.status.success(), "{args:?}");
        assert!(
            text(&out.stderr)
                .replace('\\', "/")
                .contains(".leep/tmp is a link"),
            "{}",
            text(&out.stderr)
        );
        assert_eq!(
            fs::read_to_string(f.top.path().join("outdir/x")).unwrap(),
            "keep\n"
        );
    }
}

const SECRET: &str = "a secret outside the working copy\n";

/// A folder outside holding a secret, and a link in the working copy to
/// it: what is behind the link must never be read or sent.
fn secret_behind_link(f: &Folder) {
    let secret = f.top.path().join("secret");
    fs::create_dir_all(secret.join("sub")).unwrap();
    fs::write(secret.join("s.txt"), SECRET).unwrap();
    fs::write(secret.join("sub/s.txt"), SECRET).unwrap();
    link_dir(&secret, &f.wc().join("link"));
}

/// status, diff and commit run; none shows the secret's file and the
/// server never receives its content.
fn never_sent(f: &Folder, args_sets: &[&[&str]]) {
    for args in args_sets {
        let out = f.run(args);
        let all = format!("{}{}", text(&out.stdout), text(&out.stderr));
        assert!(!all.contains("s.txt"), "{args:?}: {all}");
        assert!(!all.contains(SECRET.trim()), "{args:?}: {all}");
    }
    let d = f.mock.data.lock().unwrap();
    assert!(
        !d.blobs.values().any(|b| b == SECRET.as_bytes()),
        "the server received the secret"
    );
}

#[test]
fn a_prefix_below_a_link_is_not_walked() {
    let f = Folder::new();
    secret_behind_link(&f);
    let mut c: Value =
        serde_json::from_slice(&fs::read(f.wc().join(".leep/config.json")).unwrap()).unwrap();
    c["prefixes"] = json!(["link/sub", "a.txt"]);
    f.set("config.json", &c);
    never_sent(
        &f,
        &[
            &["status"],
            &["--json", "status"],
            &["diff"],
            &["commit", "-m", "x"],
        ],
    );
}

#[cfg(unix)]
mod links {
    use super::*;
    use std::os::unix::fs::symlink;

    /// A link where leep keeps one of its files is refused before the
    /// command reads or writes through it.
    #[test]
    fn a_link_among_the_files_leep_keeps_is_refused() {
        let f = Folder::new();
        let target = f.top.path().join("outside.txt");
        for name in [
            "clock",
            "lock",
            "lock.holder",
            "abort-progress",
            "notices.json",
        ] {
            let at = f.wc().join(".leep").join(name);
            let _ = fs::remove_file(&at);
            symlink(&target, &at).unwrap();
            for args in [&["status"][..], &["sync"], &["commit", "-m", "x"]] {
                let before = f.snapshot();
                let out = f.run(args);
                let err = text(&out.stderr);
                assert!(!out.status.success(), "{name} {args:?}: {err}");
                assert!(err.contains(&format!(".leep/{name} is a link")), "{err}");
                assert_eq!(f.snapshot(), before, "{name} {args:?}");
            }
            fs::remove_file(&at).unwrap();
        }
    }

    /// A `.leep` that is a link, even to records that pass, is refused.
    #[test]
    fn a_linked_records_folder_is_refused() {
        let f = Folder::new();
        let moved = f.top.path().join("records");
        fs::rename(f.wc().join(".leep"), &moved).unwrap();
        symlink(&moved, f.wc().join(".leep")).unwrap();
        for args in [&["status"][..], &["sync"]] {
            let out = f.run(args);
            assert!(!out.status.success(), "{args:?}");
            assert!(
                text(&out.stderr).contains(".leep is a link"),
                "{}",
                text(&out.stderr)
            );
        }
    }

    #[test]
    fn a_path_a_merge_added_below_a_link_is_not_read() {
        let f = Folder::new();
        secret_behind_link(&f);
        let base = f.state()["base"].clone();
        f.prepare(|s| {
            s["merge_in_progress"] = json!({"other": base, "message": "m", "added": ["link/s.txt"]})
        });
        never_sent(
            &f,
            &[
                &["status"],
                &["--json", "status"],
                &["diff"],
                &["commit", "-m", "x"],
            ],
        );
    }

    /// The folder of saved copies that is a link to another folder is
    /// refused, and nothing is written there.
    #[test]
    fn a_saved_copies_folder_that_is_a_link_is_refused() {
        let f = Folder::new();
        let saved = f.wc().join(".leep/saved");
        let _ = fs::remove_dir_all(&saved);
        symlink(f.top.path().join("outdir"), &saved).unwrap();
        fs::write(f.wc().join("a.txt"), "edited\n").unwrap();
        for args in [&["merge", "side"][..], &["restore", "."], &["sync"]] {
            let out = f.run(args);
            assert!(!out.status.success(), "{args:?}");
            assert!(
                text(&out.stderr).contains(".leep/saved is a link"),
                "{}",
                text(&out.stderr)
            );
            let names: Vec<_> = fs::read_dir(f.top.path().join("outdir"))
                .unwrap()
                .map(|e| e.unwrap().file_name())
                .collect();
            assert_eq!(names, ["x"], "{args:?}");
        }
    }

    /// A checkout from a version where d is a link to a sibling folder that
    /// also holds an x, to one where d/x is a file, and back: the sibling's
    /// x is never written or removed. Going back replaces the folder once
    /// its tracked x is gone, as for any folder that becomes a file, and is
    /// refused, `--force` too, while it holds a file of the user's.
    #[test]
    fn a_checkout_between_a_linked_folder_and_a_real_one_works_both_ways() {
        let mock = Mock::start();
        let linked = mock.seed(
            None,
            &[
                ("d", "sib", FileKind::Symlink),
                ("sib/x", "sibling\n", FileKind::Regular),
            ],
            &[],
        );
        let real = mock.seed_on(
            "real",
            None,
            &[
                ("d/x", "real\n", FileKind::Regular),
                ("sib/x", "sibling\n", FileKind::Regular),
            ],
            &[],
        );
        let cache = tempfile::tempdir().unwrap();
        let top = tempfile::tempdir().unwrap();
        let wc = top.path().join("wc");
        fs::create_dir(&wc).unwrap();
        let run = |args: &[&str]| leep(cache.path(), &wc, args).output().unwrap();
        ok(run(&["--server", &mock.url, "init", "."]));
        let is_link = |p: &Path| fs::symlink_metadata(p).unwrap().file_type().is_symlink();
        let sibling = || fs::read_to_string(wc.join("sib/x")).unwrap();
        let clean = || {
            let st: Value = serde_json::from_str(&ok(run(&["--json", "status"]))).unwrap();
            assert_eq!(st["changes"], json!([]), "{st}");
        };
        assert!(is_link(&wc.join("d")));
        for _ in 0..2 {
            ok(run(&["checkout", &real.to_string()]));
            assert!(!is_link(&wc.join("d")));
            assert_eq!(fs::read_to_string(wc.join("d/x")).unwrap(), "real\n");
            assert_eq!(sibling(), "sibling\n");
            clean();

            fs::write(wc.join("d/mine"), "mine\n").unwrap();
            let out = run(&["checkout", "--force", &linked.to_string()]);
            assert!(!out.status.success());
            let err = text(&out.stderr);
            assert!(
                err.contains("d is a folder here") && err.contains("d/mine"),
                "{err}"
            );
            assert_eq!(fs::read_to_string(wc.join("d/x")).unwrap(), "real\n");
            fs::remove_file(wc.join("d/mine")).unwrap();

            ok(run(&["checkout", &linked.to_string()]));
            assert!(is_link(&wc.join("d")));
            assert_eq!(fs::read_link(wc.join("d")).unwrap(), Path::new("sib"));
            assert_eq!(sibling(), "sibling\n");
            clean();
        }
    }

    /// The user replaced folder d with a link to a sibling folder that also
    /// holds an x; a checkout of a version without d/x must not remove the
    /// sibling's x through the link.
    #[test]
    fn a_checkout_never_removes_through_a_folder_the_user_linked() {
        let mock = Mock::start();
        let real = mock.seed(
            None,
            &[
                ("d/x", "real\n", FileKind::Regular),
                ("sib/x", "sibling\n", FileKind::Regular),
            ],
            &[],
        );
        let without = mock.seed(Some(real), &[], &["d/x"]);
        let cache = tempfile::tempdir().unwrap();
        let top = tempfile::tempdir().unwrap();
        let wc = top.path().join("wc");
        fs::create_dir(&wc).unwrap();
        let run = |args: &[&str]| leep(cache.path(), &wc, args).output().unwrap();
        ok(run(&["--server", &mock.url, "init", "."]));
        ok(run(&["checkout", &real.to_string()]));
        fs::remove_dir_all(wc.join("d")).unwrap();
        symlink("sib", wc.join("d")).unwrap();
        for args in [
            &["checkout", &without.to_string()][..],
            &["checkout", "--force", &without.to_string()],
        ] {
            let _ = run(args);
            assert_eq!(
                fs::read_to_string(wc.join("sib/x")).unwrap(),
                "sibling\n",
                "{args:?}"
            );
        }
    }

    /// A recorded path whose file is a FIFO is not read: status ends.
    #[test]
    fn a_fifo_at_a_recorded_path_does_not_hang_status() {
        let f = Folder::new();
        let at = f.wc().join("dir/b.txt");
        fs::remove_file(&at).unwrap();
        let c = std::ffi::CString::new(at.to_str().unwrap()).unwrap();
        assert_eq!(unsafe { libc::mkfifo(c.as_ptr(), 0o600) }, 0);
        f.prepare(|s| s["conflicts"] = json!(["dir/b.txt"]));
        let mut child = leep(f.cache.path(), &f.wc(), &["status"])
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::null())
            .spawn()
            .unwrap();
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(20);
        loop {
            if child.try_wait().unwrap().is_some() {
                break;
            }
            if std::time::Instant::now() > deadline {
                let _ = child.kill();
                panic!("status hung on a FIFO");
            }
            std::thread::sleep(std::time::Duration::from_millis(50));
        }
    }
}
