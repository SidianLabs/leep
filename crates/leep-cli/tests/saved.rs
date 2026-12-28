//! `leep saved`, run as the binary on a working copy cloned from the mock:
//! the copies kept under `.leep/saved` (made here with the library, as a
//! command that discards work makes them) are listed, shown, written back
//! with their bytes, kind and mode, and deleted; a manifest from disk is
//! not trusted; nothing kept is ever sent (ADR 0146).

mod common;

use std::fs;
use std::io::{BufRead, BufReader, Write};
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Output, Stdio};

use common::Mock;
use leep_cli::saved::{self, Did, Keeping};
use leep_core::{FileKind, Hash};

struct Leep {
    home: tempfile::TempDir,
    _here: tempfile::TempDir,
    wc: PathBuf,
    mock: Mock,
}

impl Leep {
    fn new() -> Leep {
        Leep::seeded(false)
    }

    /// With `diverged`, `main` and `other` both changed `a.txt` since
    /// their base, so `leep merge other` stops on a conflict there.
    fn seeded(diverged: bool) -> Leep {
        let mock = Mock::start();
        let base = mock.seed(
            None,
            &[
                ("a.txt", "committed\n", FileKind::Regular),
                ("run.sh", "#!/bin/sh\n", FileKind::Executable),
                ("dir/b.txt", "b\n", FileKind::Regular),
            ],
            &[],
        );
        if diverged {
            mock.seed_on(
                "other",
                Some(base),
                &[("a.txt", "theirs\n", FileKind::Regular)],
                &[],
            );
            mock.seed(Some(base), &[("a.txt", "ours\n", FileKind::Regular)], &[]);
        }
        Leep::cloned(mock)
    }

    /// A working copy cloned from `mock`'s `main`.
    fn cloned(mock: Mock) -> Leep {
        let here = tempfile::tempdir().unwrap();
        let wc = here.path().join("wc");
        let l = Leep {
            home: tempfile::tempdir().unwrap(),
            _here: here,
            wc: wc.clone(),
            mock,
        };
        let url = l.mock.url.clone();
        l.ok(l._here.path(), &["clone", &url, "wc"]);
        l
    }

    fn run(&self, dir: &Path, args: &[&str]) -> Output {
        self.command(dir, args).output().unwrap()
    }

    fn command(&self, dir: &Path, args: &[&str]) -> Command {
        let mut c = Command::new(env!("CARGO_BIN_EXE_leep"));
        for (k, _) in std::env::vars() {
            if k.starts_with("LEEP_") {
                c.env_remove(k);
            }
        }
        let home = self.home.path();
        c.current_dir(dir)
            .env("HOME", home)
            .env("XDG_CONFIG_HOME", home.join("config"))
            .env("APPDATA", home.join("config"))
            .env("LEEP_CACHE_DIR", home.join("cache"))
            .env("LEEP_AUTHOR", "tester")
            .env("NO_COLOR", "1")
            .args(args);
        c
    }

    /// Start `args` with `env` set, and read its stderr until a line holds
    /// `until`: the command then waits at a test hook (ADR 0146 tests).
    fn start_until(&self, args: &[&str], env: (&str, &str), until: &str) -> Child {
        self.start_reading(args, env, until).0
    }

    /// As [`Leep::start_until`], with the rest of stderr from the thread.
    fn start_reading(
        &self,
        args: &[&str],
        env: (&str, &str),
        until: &str,
    ) -> (Child, std::thread::JoinHandle<String>) {
        let mut child = self
            .command(&self.wc, args)
            .env(env.0, env.1)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .unwrap();
        let mut err = BufReader::new(child.stderr.take().unwrap());
        let mut seen = String::new();
        loop {
            let mut line = String::new();
            assert!(err.read_line(&mut line).unwrap() > 0, "ended: {seen}");
            seen.push_str(&line);
            if line.contains(until) {
                break;
            }
        }
        // The rest of stderr is read so the command never blocks on it.
        let rest = std::thread::spawn(move || {
            let mut rest = String::new();
            let _ = std::io::Read::read_to_string(&mut err, &mut rest);
            rest
        });
        (child, rest)
    }

    fn ok(&self, dir: &Path, args: &[&str]) -> String {
        let out = self.run(dir, args);
        assert!(out.status.success(), "{args:?}: {}", text(&out.stderr));
        text(&out.stdout)
    }

    fn here(&self, args: &[&str]) -> Output {
        self.run(&self.wc, args)
    }

    fn json(&self, args: &[&str]) -> serde_json::Value {
        let mut all = vec!["--json"];
        all.extend_from_slice(args);
        serde_json::from_str(&self.ok(&self.wc, &all)).unwrap()
    }

    /// Keep `paths` as a discarding command would.
    fn keep(&self, paths: &[&str]) -> u64 {
        let k = Keeping {
            command: "restore",
            base: None,
            target: None,
            paths: paths.iter().map(|p| (*p, Did::Overwrote)).collect(),
            in_use: Vec::new(),
        };
        saved::keep(&self.wc, &k, saved::MAX_FILE)
            .unwrap()
            .entry
            .unwrap()
    }

    fn write(&self, path: &str, body: &str) {
        fs::write(self.wc.join(path), body).unwrap();
    }

    fn read(&self, path: &str) -> String {
        fs::read_to_string(self.wc.join(path)).unwrap()
    }
}

fn text(b: &[u8]) -> String {
    String::from_utf8_lossy(b).into_owned()
}

#[cfg(unix)]
fn mode(p: &Path) -> u32 {
    use std::os::unix::fs::PermissionsExt;
    fs::symlink_metadata(p).unwrap().permissions().mode() & 0o7777
}

#[test]
fn with_nothing_kept_the_list_says_so() {
    let l = Leep::new();
    assert_eq!(l.ok(&l.wc, &["saved"]), "no saved copies\n");
    let v = l.json(&["saved"]);
    assert_eq!(v["entries"], serde_json::json!([]), "{v}");
    assert_eq!(v["older"], serde_json::json!([]), "{v}");
}

/// Each kind comes back with its bytes, kind and mode, where the path is
/// gone or clean; a path holding the copy already is left as it is.
#[test]
fn a_kept_copy_comes_back_with_its_bytes_kind_and_mode() {
    let l = Leep::new();
    l.write("a.txt", "my edit\n");
    l.write("new.txt", "a new file\n");
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        l.write("run.sh", "#!/bin/sh\necho mine\n");
        fs::set_permissions(l.wc.join("run.sh"), fs::Permissions::from_mode(0o751)).unwrap();
        std::os::unix::fs::symlink("dir/b.txt", l.wc.join("ln")).unwrap();
    }
    let n = l.keep(&["a.txt", "new.txt", "run.sh", "ln"]);
    let list = l.ok(&l.wc, &["saved"]);
    assert!(
        list.contains(&format!("{n:>4}  ")) && list.contains("restore"),
        "{list}"
    );
    let show = l.ok(&l.wc, &["saved", "show", &n.to_string()]);
    assert!(show.contains("a.txt") && show.contains("new.txt"), "{show}");
    // What the discarding command did: put back the committed files and
    // remove the new ones.
    l.write("a.txt", "committed\n");
    fs::remove_file(l.wc.join("new.txt")).unwrap();
    #[cfg(unix)]
    {
        l.write("run.sh", "#!/bin/sh\n");
        fs::remove_file(l.wc.join("ln")).unwrap();
    }
    let v = l.json(&["saved", "restore", &n.to_string()]);
    assert_eq!(v["entry"], n, "{v}");
    assert_eq!(l.read("a.txt"), "my edit\n");
    assert_eq!(l.read("new.txt"), "a new file\n");
    #[cfg(unix)]
    {
        assert_eq!(l.read("run.sh"), "#!/bin/sh\necho mine\n");
        assert_eq!(mode(&l.wc.join("run.sh")), 0o751);
        assert_eq!(
            fs::read_link(l.wc.join("ln")).unwrap(),
            PathBuf::from("dir/b.txt")
        );
    }
    // Again: everything already holds the copy.
    let out = l.ok(&l.wc, &["saved", "restore", &n.to_string()]);
    assert!(out.contains("a.txt already holds the saved copy"), "{out}");
}

#[test]
fn a_path_holding_other_work_is_refused_unless_forced_which_keeps_it_first() {
    let l = Leep::new();
    l.write("a.txt", "first edit\n");
    let n = l.keep(&["a.txt"]);
    l.write("a.txt", "second edit\n");
    let out = l.here(&["saved", "restore", &n.to_string()]);
    assert_eq!(out.status.code(), Some(1), "{}", text(&out.stderr));
    let err = text(&out.stderr);
    assert!(
        err.contains("other uncommitted work; nothing was restored"),
        "{err}"
    );
    assert!(err.contains("--force"), "{err}");
    assert_eq!(l.read("a.txt"), "second edit\n");
    let v = l.json(&["saved", "restore", &n.to_string(), "--force"]);
    assert_eq!(l.read("a.txt"), "first edit\n");
    let again = v["saved"]["entry"].as_u64().unwrap();
    assert!(again > n, "{v}");
    l.ok(&l.wc, &["saved", "restore", &again.to_string(), "--force"]);
    assert_eq!(l.read("a.txt"), "second edit\n");
}

#[test]
fn a_restore_can_be_limited_to_paths() {
    let l = Leep::new();
    l.write("a.txt", "mine a\n");
    l.write("dir/b.txt", "mine b\n");
    let n = l.keep(&["a.txt", "dir/b.txt"]);
    l.write("a.txt", "committed\n");
    l.write("dir/b.txt", "b\n");
    l.ok(&l.wc, &["saved", "restore", &n.to_string(), "dir"]);
    assert_eq!(l.read("a.txt"), "committed\n");
    assert_eq!(l.read("dir/b.txt"), "mine b\n");
    let out = l.here(&["saved", "restore", &n.to_string(), "nope.txt"]);
    assert_eq!(out.status.code(), Some(4), "{}", text(&out.stderr));
}

#[test]
fn copies_are_deleted_one_or_all_and_numbers_are_not_reused() {
    let l = Leep::new();
    l.write("a.txt", "x\n");
    let one = l.keep(&["a.txt"]);
    let two = l.keep(&["a.txt"]);
    let older = saved::dir(&l.wc).join("1700000000-7");
    fs::create_dir_all(&older).unwrap();
    fs::write(older.join("a.txt"), "from apply").unwrap();
    let list = l.ok(&l.wc, &["saved"]);
    assert!(list.contains("older copies, no manifest"), "{list}");
    assert!(list.contains("1700000000-7"), "{list}");
    let out = l.here(&["saved", "restore", "1700000000-7"]);
    assert_eq!(out.status.code(), Some(1));
    assert!(
        text(&out.stderr).contains("by hand"),
        "{}",
        text(&out.stderr)
    );
    l.ok(&l.wc, &["saved", "delete", &two.to_string()]);
    assert_eq!(l.keep(&["a.txt"]), two + 1);
    let three = two + 1;
    let four = l.keep(&["a.txt"]);
    // Several at once, each looked up first: one unknown deletes none.
    let out = l.here(&["saved", "delete", &three.to_string(), "99"]);
    assert_eq!(out.status.code(), Some(4), "{}", text(&out.stderr));
    assert!(saved::dir(&l.wc).join(three.to_string()).exists());
    let v = l.json(&[
        "saved",
        "delete",
        &three.to_string(),
        &four.to_string(),
        &three.to_string(),
    ]);
    assert_eq!(
        v["deleted"],
        serde_json::json!([three.to_string(), four.to_string()]),
        "{v}"
    );
    let v = l.json(&["saved", "delete", "--all"]);
    assert_eq!(v["deleted"].as_array().unwrap().len(), 2, "{v}");
    assert!(!older.exists());
    assert_eq!(l.ok(&l.wc, &["saved"]), "no saved copies\n");
    let out = l.here(&["saved", "delete", &one.to_string()]);
    assert_eq!(out.status.code(), Some(4));
}

/// A manifest from disk is not trusted: a path out of the working copy
/// or into `.leep` is refused before anything is written.
#[test]
fn a_manifest_naming_a_path_out_of_the_working_copy_is_refused() {
    let l = Leep::new();
    l.write("a.txt", "mine\n");
    let n = l.keep(&["a.txt"]);
    let at = saved::dir(&l.wc).join(n.to_string()).join("manifest.json");
    let good = fs::read_to_string(&at).unwrap();
    for bad in ["../outside.txt", ".leep/config.json"] {
        fs::write(&at, good.replace("\"a.txt\"", &format!("{bad:?}"))).unwrap();
        let out = l.here(&["saved", "restore", &n.to_string()]);
        assert_eq!(out.status.code(), Some(1), "{bad}: {}", text(&out.stderr));
        assert!(!l.wc.join("../outside.txt").exists());
    }
    assert!(text(&l.here(&["saved", "show", &n.to_string()]).stderr).contains("files.path"));
}

#[cfg(unix)]
#[test]
fn a_restore_never_writes_through_a_linked_folder() {
    let l = Leep::new();
    l.write("dir/b.txt", "mine\n");
    let n = l.keep(&["dir/b.txt"]);
    let elsewhere = tempfile::tempdir().unwrap();
    fs::remove_dir_all(l.wc.join("dir")).unwrap();
    std::os::unix::fs::symlink(elsewhere.path(), l.wc.join("dir")).unwrap();
    let out = l.here(&["saved", "restore", &n.to_string()]);
    let err = text(&out.stderr);
    assert_eq!(out.status.code(), Some(3), "{err}");
    assert!(
        err.contains("refusing to write dir/b.txt: dir is a symbolic link"),
        "{err}"
    );
    assert_eq!(fs::read_dir(elsewhere.path()).unwrap().count(), 0);
}

/// `.leep` is never walked: a commit after a keep sends nothing of it.
#[test]
fn a_commit_after_a_keep_sends_nothing_kept() {
    let l = Leep::new();
    l.write("a.txt", "a secret only kept\n");
    l.keep(&["a.txt"]);
    l.write("a.txt", "what is committed\n");
    l.ok(&l.wc, &["commit", "-m", "x"]);
    let d = l.mock.data.lock().unwrap();
    let secret = Hash::of_blob(b"a secret only kept\n");
    assert!(!d.puts.contains(&secret), "{:?}", d.puts);
    assert!(!d.uploads.iter().flatten().any(|h| *h == secret));
    assert!(!d.blobs.contains_key(&secret));
}

fn entries(l: &Leep) -> Vec<u64> {
    let v = l.json(&["saved"]);
    v["entries"]
        .as_array()
        .unwrap()
        .iter()
        .map(|e| e["entry"].as_u64().unwrap())
        .collect()
}

/// Review point 3: `saved restore --force` keeps the work it writes over
/// first, and a file too large to keep stops it unless `--discard-unkept`.
#[test]
fn a_forced_saved_restore_stops_at_work_too_large_to_keep() {
    let l = Leep::new();
    l.write("a.txt", "kept edit\n");
    let n = l.keep(&["a.txt"]);
    let f = fs::OpenOptions::new()
        .write(true)
        .open(l.wc.join("a.txt"))
        .unwrap();
    f.set_len(saved::MAX_FILE + 1).unwrap();
    drop(f);
    let out = l.here(&["saved", "restore", &n.to_string(), "--force"]);
    assert_eq!(out.status.code(), Some(1), "{}", text(&out.stderr));
    let err = text(&out.stderr);
    assert!(err.contains("too large to keep a copy of: a.txt"), "{err}");
    assert!(err.contains("--discard-unkept"), "{err}");
    assert_eq!(
        fs::metadata(l.wc.join("a.txt")).unwrap().len(),
        saved::MAX_FILE + 1
    );
    assert_eq!(entries(&l), [n]);
    let v = l.json(&[
        "saved",
        "restore",
        &n.to_string(),
        "--force",
        "--discard-unkept",
    ]);
    assert_eq!(l.read("a.txt"), "kept edit\n");
    assert_eq!(v["saved"]["not_kept"][0]["path"], "a.txt", "{v}");
}

/// Review point 4: every path is looked at again just before its write,
/// one that was missing included: a file made there since is kept as it
/// is, and the error names what was already written.
#[test]
fn a_saved_restore_stops_at_a_path_changed_since_it_looked() {
    let l = Leep::new();
    l.write("dir/b.txt", "kept b\n");
    l.write("new.txt", "kept new\n");
    let n = l.keep(&["dir/b.txt", "new.txt"]);
    l.write("dir/b.txt", "b\n");
    fs::remove_file(l.wc.join("new.txt")).unwrap();
    let mut child = l.start_until(
        &["saved", "restore", &n.to_string()],
        ("LEEP_DEBUG_WAIT_BEFORE_WRITE", "new.txt"),
        "waiting before writing new.txt",
    );
    l.write("new.txt", "made meanwhile\n");
    child.stdin.take().unwrap().write_all(b"\n").unwrap();
    let out = child.wait_with_output().unwrap();
    assert_eq!(out.status.code(), Some(1));
    assert_eq!(l.read("new.txt"), "made meanwhile\n");
    assert_eq!(l.read("dir/b.txt"), "kept b\n", "written before it");
}

/// Review point 6: a linked `.leep/saved` is refused, and nothing in the
/// folder it names is listed or deleted.
#[cfg(unix)]
#[test]
fn a_linked_saved_folder_is_refused() {
    let l = Leep::new();
    let elsewhere = tempfile::tempdir().unwrap();
    fs::create_dir_all(elsewhere.path().join("1/files")).unwrap();
    std::os::unix::fs::symlink(elsewhere.path(), saved::dir(&l.wc)).unwrap();
    for args in [
        &["saved"][..],
        &["saved", "delete", "--all"],
        &["saved", "delete", "1"],
    ] {
        let out = l.here(args);
        assert_eq!(out.status.code(), Some(1), "{args:?}");
        let err = text(&out.stderr);
        assert!(err.contains(".leep/saved is a link"), "{args:?}: {err}");
    }
    assert!(elsewhere.path().join("1").is_dir());
    l.write("a.txt", "edit\n");
    let out = l.here(&["restore", "a.txt"]);
    assert_eq!(out.status.code(), Some(1));
    assert!(text(&out.stderr).contains(".leep/saved is a link"));
    assert_eq!(l.read("a.txt"), "edit\n", "nothing was changed");
}

/// `restore PATH` keeps what it throws away, says so, and the copy comes
/// back; its `--json` names the entry.
#[test]
fn restore_keeps_a_copy_that_comes_back() {
    let l = Leep::new();
    l.write("a.txt", "my edit\n");
    l.write("new.txt", "a new file\n");
    let out = l.ok(&l.wc, &["restore", "a.txt"]);
    assert!(
        out.contains("kept a copy of 1 discarded file: leep saved restore 1"),
        "{out}"
    );
    assert_eq!(l.read("a.txt"), "committed\n");
    let v = l.json(&["restore", "--force", "new.txt"]);
    assert_eq!(v["saved"]["entry"], 2, "{v}");
    assert!(!l.wc.join("new.txt").exists());
    l.ok(&l.wc, &["saved", "restore", "1"]);
    l.ok(&l.wc, &["saved", "restore", "2"]);
    assert_eq!(l.read("a.txt"), "my edit\n");
    assert_eq!(l.read("new.txt"), "a new file\n");
    // A clean restore keeps nothing.
    l.ok(&l.wc, &["restore", "dir"]);
    assert_eq!(entries(&l), [2, 1]);
}

/// A file too large to keep stops `restore` before anything is written,
/// unless `--discard-unkept`; a forced checkout names it and goes on.
#[test]
fn a_file_too_large_to_keep_stops_a_restore_but_not_a_forced_checkout() {
    let l = Leep::new();
    let big = |l: &Leep| {
        let f = fs::OpenOptions::new()
            .write(true)
            .open(l.wc.join("a.txt"))
            .unwrap();
        f.set_len(saved::MAX_FILE + 1).unwrap();
    };
    big(&l);
    l.write("dir/b.txt", "small edit\n");
    let out = l.here(&["restore", "a.txt", "dir/b.txt"]);
    assert_eq!(out.status.code(), Some(1), "{}", text(&out.stderr));
    assert!(text(&out.stderr).contains("--discard-unkept"));
    assert_eq!(l.read("dir/b.txt"), "small edit\n", "nothing was written");
    assert!(entries(&l).is_empty(), "nothing was kept");
    let out = l.run(
        &l.wc,
        &["restore", "--discard-unkept", "a.txt", "dir/b.txt"],
    );
    assert!(out.status.success(), "{}", text(&out.stderr));
    assert!(
        text(&out.stderr).contains("not kept: a.txt (64.0 MiB"),
        "{}",
        text(&out.stderr)
    );
    assert_eq!(l.read("a.txt"), "committed\n");
    assert_eq!(entries(&l), [1]);
    // checkout --force goes on, naming it first.
    big(&l);
    let head = l.json(&["status"])["base"].as_str().unwrap().to_string();
    let out = l.run(&l.wc, &["checkout", "--force", &head]);
    assert!(out.status.success(), "{}", text(&out.stderr));
    assert!(
        text(&out.stderr).contains("not kept: a.txt"),
        "{}",
        text(&out.stderr)
    );
    assert_eq!(l.read("a.txt"), "committed\n");
}

/// The forced checkout, `reset --hard --force`, the aborts and `resolve`
/// each keep what they throw away, and `--json` names the entry.
#[test]
fn checkout_reset_resolve_and_merge_abort_keep_a_copy() {
    let l = Leep::seeded(true);
    let head = l.json(&["status"])["base"].as_str().unwrap().to_string();
    l.write("a.txt", "edit before checkout\n");
    let v = l.json(&["checkout", "--force", &head]);
    assert_eq!(v["saved"]["entry"], 1, "{v}");
    l.write("a.txt", "edit before reset\n");
    let v = l.json(&["reset", "--hard", "--force", &head]);
    assert_eq!(v["saved"]["entry"], 2, "{v}");
    // A merge that stops on a conflict, then a hand resolution.
    let out = l.run(&l.wc, &["merge", "other"]);
    assert_ne!(out.status.code(), Some(0), "{}", text(&out.stdout));
    l.write("a.txt", "hand resolution\n");
    let out = l.ok(&l.wc, &["merge", "--abort"]);
    assert!(out.contains("leep saved restore 3"), "{out}");
    assert_eq!(l.read("a.txt"), "ours\n");
    let out = l.run(&l.wc, &["merge", "other"]);
    assert_ne!(out.status.code(), Some(0));
    l.write("a.txt", "another hand resolution\n");
    let v = l.json(&["resolve", "--theirs", "a.txt"]);
    assert_eq!(v["saved"]["entry"], 4, "{v}");
    assert_eq!(l.read("a.txt"), "theirs\n");
    for (n, want) in [
        (1, "edit before checkout\n"),
        (2, "edit before reset\n"),
        (3, "hand resolution\n"),
        (4, "another hand resolution\n"),
    ] {
        let v = l.json(&["saved", "show", &n.to_string()]);
        let m = &v["manifest"];
        assert_eq!(m["files"][0]["path"], "a.txt", "{v}");
        assert_eq!(
            m["files"][0]["hash"],
            serde_json::json!(Hash::of_blob(want.as_bytes())),
            "{n}: {v}"
        );
    }
    let commands: Vec<String> = (1..=4)
        .map(|n| {
            l.json(&["saved", "show", &n.to_string()])["manifest"]["command"]
                .as_str()
                .unwrap()
                .to_string()
        })
        .collect();
    assert_eq!(
        commands,
        [
            "checkout --force",
            "reset --hard",
            "merge --abort",
            "resolve"
        ]
    );
}

/// `merge --abort` names and keeps only what the user wrote after the merge:
/// the merge's own markers and new file are put back without a copy, and
/// are not called discarded.
#[test]
fn a_merge_abort_names_and_keeps_only_what_the_user_wrote() {
    let mock = Mock::start();
    let base = mock.seed(
        None,
        &[
            ("a.txt", "committed\n", FileKind::Regular),
            ("b.txt", "b\n", FileKind::Regular),
        ],
        &[],
    );
    mock.seed_on(
        "other",
        Some(base),
        &[
            ("a.txt", "theirs\n", FileKind::Regular),
            ("c.txt", "new on other\n", FileKind::Regular),
        ],
        &[],
    );
    mock.seed(Some(base), &[("a.txt", "ours\n", FileKind::Regular)], &[]);
    let l = Leep::cloned(mock);
    let merge = |l: &Leep| {
        let out = l.run(&l.wc, &["merge", "other"]);
        assert_ne!(out.status.code(), Some(0), "{}", text(&out.stdout));
        assert!(l.read("a.txt").contains("<<<<<<<"));
        assert_eq!(l.read("c.txt"), "new on other\n");
    };

    // Nothing of the user's: nothing discarded, nothing kept.
    merge(&l);
    let out = l.ok(&l.wc, &["merge", "--abort"]);
    assert!(out.contains("(nothing of yours discarded)"), "{out}");
    assert!(
        out.contains("as it held only what the merge wrote: a.txt, c.txt"),
        "{out}"
    );
    assert!(!out.contains("leep saved"), "{out}");
    assert!(entries(&l).is_empty());
    assert_eq!(l.read("a.txt"), "ours\n");
    assert!(!l.wc.join("c.txt").exists());
    merge(&l);
    let v = l.json(&["merge", "--abort"]);
    assert_eq!(v["discarded"], 0, "{v}");
    assert_eq!(v["discarded_paths"], serde_json::json!([]), "{v}");
    assert_eq!(
        v["undone_paths"],
        serde_json::json!(["a.txt", "c.txt"]),
        "{v}"
    );
    assert!(v.get("saved").is_none(), "{v}");

    // A hand resolution and an edit of the merge's new file are the user's.
    merge(&l);
    l.write("a.txt", "hand resolution\n");
    l.write("c.txt", "edited after the merge\n");
    l.write("b.txt", "an edit the merge never touched\n");
    let v = l.json(&["merge", "--abort"]);
    assert_eq!(
        v["discarded_paths"],
        serde_json::json!(["a.txt", "c.txt"]),
        "{v}"
    );
    assert_eq!(v["undone_paths"], serde_json::json!([]), "{v}");
    assert_eq!(v["kept_paths"], serde_json::json!(["b.txt"]), "{v}");
    assert_eq!(v["saved"]["entry"], 1, "{v}");
    let kept = l.json(&["saved", "show", "1"]);
    let paths: Vec<&str> = kept["manifest"]["files"]
        .as_array()
        .unwrap()
        .iter()
        .map(|f| f["path"].as_str().unwrap())
        .collect();
    assert_eq!(paths, ["a.txt", "c.txt"], "{kept}");
    assert_eq!(l.read("a.txt"), "ours\n");
    assert_eq!(l.read("b.txt"), "an edit the merge never touched\n");
}

/// A copy that cannot be written stops the command before it writes.
#[test]
fn a_copy_that_cannot_be_written_stops_the_command() {
    let l = Leep::new();
    fs::write(saved::dir(&l.wc), "a file where the folder goes").unwrap();
    l.write("a.txt", "edit\n");
    for args in [&["restore", "a.txt"][..], &["checkout", "--force", "main"]] {
        let out = l.here(args);
        assert_eq!(
            out.status.code(),
            Some(1),
            "{args:?}: {}",
            text(&out.stderr)
        );
        let err = text(&out.stderr);
        assert!(err.contains("could not keep a copy of the 1 file"), "{err}");
        assert!(err.contains("nothing was changed"), "{err}");
        // Not a matter of space: deleting copies is not offered.
        assert!(!err.contains("leep saved delete"), "{err}");
        assert!(err.contains("copy the files elsewhere"), "{err}");
        assert_eq!(l.read("a.txt"), "edit\n");
    }
}

/// Killed between the copy and the write: the work is in an entry and
/// on disk, untouched; the next run keeps it again.
#[cfg(unix)]
#[test]
fn killed_between_the_copy_and_the_write() {
    let l = Leep::new();
    l.write("a.txt", "my edit\n");
    let mut child = l.start_until(
        &["restore", "a.txt"],
        ("LEEP_DEBUG_PAUSE_BEFORE_WRITE", "a.txt"),
        "paused before writing a.txt",
    );
    child.kill().unwrap();
    child.wait().unwrap();
    assert_eq!(l.read("a.txt"), "my edit\n");
    assert_eq!(entries(&l), [1]);
    let out = l.ok(&l.wc, &["saved", "restore", "1"]);
    assert!(out.contains("a.txt already holds the saved copy"), "{out}");
    l.ok(&l.wc, &["restore", "a.txt"]);
    assert_eq!(l.read("a.txt"), "committed\n");
    l.ok(&l.wc, &["saved", "restore", "2"]);
    assert_eq!(l.read("a.txt"), "my edit\n");
}

/// Killed during the copy: a temporary folder is left, the working copy
/// is untouched, and the next command clears it.
#[cfg(unix)]
#[test]
fn killed_during_the_copy() {
    let l = Leep::new();
    l.write("a.txt", "my edit\n");
    l.write("dir/b.txt", "my b\n");
    let mut child = l.start_until(
        &["restore", "a.txt", "dir/b.txt"],
        ("LEEP_DEBUG_PAUSE_BEFORE_WRITE", ".leep/saved"),
        "paused before writing .leep/saved",
    );
    child.kill().unwrap();
    child.wait().unwrap();
    assert_eq!(l.read("a.txt"), "my edit\n");
    assert_eq!(l.read("dir/b.txt"), "my b\n");
    let tmp = || {
        fs::read_dir(saved::dir(&l.wc))
            .unwrap()
            .filter(|e| {
                e.as_ref()
                    .unwrap()
                    .file_name()
                    .to_string_lossy()
                    .starts_with("tmp-")
            })
            .count()
    };
    assert_eq!(tmp(), 1);
    assert!(entries(&l).is_empty());
    assert_eq!(tmp(), 0, "listing cleared it");
}

/// Changed between the copy and the write: the command stops there and
/// the change stays.
#[cfg(unix)]
#[test]
fn a_file_changed_after_its_copy_is_not_written_over() {
    let l = Leep::new();
    l.write("a.txt", "my edit\n");
    let mut child = l.start_until(
        &["restore", "a.txt"],
        ("LEEP_DEBUG_WAIT_BEFORE_WRITE", "a.txt"),
        "waiting before writing a.txt",
    );
    l.write("a.txt", "edited meanwhile\n");
    child.stdin.take().unwrap().write_all(b"\n").unwrap();
    let out = child.wait_with_output().unwrap();
    assert_eq!(out.status.code(), Some(1));
    assert_eq!(l.read("a.txt"), "edited meanwhile\n");
}

/// A command that fails after its copy names the copy with the error, on
/// stderr and as `saved` in `--json`, wherever it fails: here a restore,
/// and a forced `saved restore`, each stopped at a file changed meanwhile.
#[cfg(unix)]
#[test]
fn a_command_that_fails_after_its_copy_names_the_copy() {
    let l = Leep::new();
    let stopped = |args: &[&str], path: &str, meanwhile: &str| {
        let (mut child, rest) = l.start_reading(
            args,
            ("LEEP_DEBUG_WAIT_BEFORE_WRITE", path),
            &format!("waiting before writing {path}"),
        );
        l.write(path, meanwhile);
        child.stdin.take().unwrap().write_all(b"\n").unwrap();
        let out = child.wait_with_output().unwrap();
        let err = rest.join().unwrap();
        assert_eq!(out.status.code(), Some(1), "{err}");
        let v: serde_json::Value = serde_json::from_slice(&out.stdout).unwrap();
        (v["error"].clone(), err)
    };
    l.write("a.txt", "my edit\n");
    let (e, err) = stopped(&["--json", "restore", "a.txt"], "a.txt", "meanwhile\n");
    assert_eq!(e["saved"]["entry"], 1, "{e}");
    assert_eq!(e["saved"]["files"], serde_json::json!(["a.txt"]), "{e}");
    assert!(
        err.contains("kept a copy of 1 discarded file: leep saved restore 1"),
        "{err}"
    );
    let (e, err) = stopped(
        &["--json", "saved", "restore", "1", "--force"],
        "a.txt",
        "again\n",
    );
    assert_eq!(e["saved"]["entry"], 2, "{e}");
    assert!(err.contains("leep saved restore 2"), "{err}");
    assert_eq!(l.read("a.txt"), "again\n");
    l.ok(&l.wc, &["saved", "restore", "2", "--force"]);
    assert_eq!(l.read("a.txt"), "meanwhile\n");
}

/// `saved restore N --force` keeps the work it writes over, which ages
/// entries out: never N, which it is about to read.
#[test]
fn a_forced_restore_never_ages_out_the_entry_it_restores() {
    let l = Leep::new();
    l.write("a.txt", "first edit\n");
    let n = l.keep(&["a.txt"]);
    for i in 1..saved::MAX_ENTRIES {
        l.write("dir/b.txt", &format!("edit {i}\n"));
        l.keep(&["dir/b.txt"]);
    }
    l.write("a.txt", "second edit\n");
    let v = l.json(&["saved", "restore", &n.to_string(), "--force"]);
    assert_eq!(l.read("a.txt"), "first edit\n", "{v}");
    assert!(l.wc.join(".leep/saved").join(n.to_string()).is_dir());
    // The entry it pushed out instead is named.
    assert_eq!(v["saved"]["aged_out"], serde_json::json!([2]), "{v}");
    l.write("a.txt", "third edit\n");
    let out = l.ok(&l.wc, &["saved", "restore", &n.to_string(), "--force"]);
    assert!(out.contains("aged out: saved copy 3 ("), "{out}");
}

#[test]
fn a_forced_restore_never_ages_out_an_old_entry_it_restores() {
    let l = Leep::new();
    l.write("a.txt", "first edit\n");
    let n = l.keep(&["a.txt"]);
    let at = l.wc.join(format!(".leep/saved/{n}/manifest.json"));
    let mut m: serde_json::Value = serde_json::from_slice(&fs::read(&at).unwrap()).unwrap();
    let old = m["time"].as_u64().unwrap() - saved::MAX_AGE.as_secs() - 3600;
    m["time"] = old.into();
    fs::write(&at, serde_json::to_vec(&m).unwrap()).unwrap();
    l.write("a.txt", "second edit\n");
    let v = l.json(&["saved", "restore", &n.to_string(), "--force"]);
    assert_eq!(l.read("a.txt"), "first edit\n", "{v}");
    let again = v["saved"]["entry"].as_u64().unwrap();
    assert!(again > n, "{v}");
    l.ok(&l.wc, &["saved", "restore", &again.to_string(), "--force"]);
    assert_eq!(l.read("a.txt"), "second edit\n");
}

/// `--discard-unkept` goes with what discards: a resolve without a side
/// discards nothing, so it is refused there.
#[test]
fn discard_unkept_without_a_side_or_abort_is_refused() {
    let l = Leep::new();
    for args in [
        &["resolve", "--discard-unkept", "a.txt"][..],
        &["merge", "--discard-unkept", "main"][..],
        &["cherry-pick", "--discard-unkept", "main"][..],
        &["restack", "--discard-unkept"][..],
        &["saved", "restore", "1", "--discard-unkept"][..],
    ] {
        let out = l.here(args);
        assert_eq!(
            out.status.code(),
            Some(2),
            "{args:?}: {}",
            text(&out.stderr)
        );
    }
}

/// `restore --source REV PATH` over an ignored file: status does not list
/// it, but it is the user's only copy. Refused without `--force`; with it,
/// kept first and named as discarded; nothing to do when it already holds
/// what would be written.
#[test]
fn restore_from_a_revision_never_silently_replaces_an_ignored_file() {
    let l = Leep::new();
    l.mock.seed_on(
        "other",
        None,
        &[(".env", "from rev\n", FileKind::Regular)],
        &[],
    );
    l.write(".gitignore", ".env\n");
    l.write(".env", "local values\n");
    let out = l.here(&["restore", "--source", "other", ".env"]);
    assert_eq!(out.status.code(), Some(1), "{}", text(&out.stderr));
    assert!(
        text(&out.stderr).contains("--force"),
        "{}",
        text(&out.stderr)
    );
    assert_eq!(l.read(".env"), "local values\n");
    assert!(!saved::dir(&l.wc).exists(), "nothing kept");

    let v = l.json(&["restore", "--source", "other", "--force", ".env"]);
    assert_eq!(l.read(".env"), "from rev\n");
    assert_eq!(v["discarded"], serde_json::json!([".env"]), "{v}");
    assert_eq!(v["saved"]["files"], serde_json::json!([".env"]), "{v}");
    let n = v["saved"]["entry"].as_u64().unwrap();
    l.ok(&l.wc, &["saved", "restore", &n.to_string(), "--force"]);
    assert_eq!(l.read(".env"), "local values\n");

    l.write(".env", "from rev\n");
    let v = l.json(&["restore", "--source", "other", ".env"]);
    assert_eq!(v["discarded"], serde_json::json!([]), "{v}");
    assert!(v.get("saved").is_none(), "{v}");
    assert_eq!(l.read(".env"), "from rev\n");
}

/// A file status saw clean is looked at again just before a restore from
/// a revision writes over it: an edit made meanwhile stops the restore.
#[cfg(unix)]
#[test]
fn restore_from_a_revision_stops_at_a_clean_file_changed_meanwhile() {
    let l = Leep::new();
    l.mock.seed_on(
        "other",
        None,
        &[("a.txt", "from rev\n", FileKind::Regular)],
        &[],
    );
    let mut child = l.start_until(
        &["restore", "--source", "other", "a.txt"],
        ("LEEP_DEBUG_WAIT_BEFORE_WRITE", "a.txt"),
        "waiting before writing a.txt",
    );
    l.write("a.txt", "edited meanwhile\n");
    child.stdin.take().unwrap().write_all(b"\n").unwrap();
    let out = child.wait_with_output().unwrap();
    assert_eq!(out.status.code(), Some(1));
    assert_eq!(l.read("a.txt"), "edited meanwhile\n");
}

/// A conflicted path whose file is gone (removed by hand, or a merge that
/// kept the deletion): status has nothing on disk for it, and a restore
/// from a revision writes it without stopping on a change it imagined.
#[test]
fn restore_from_a_revision_writes_a_conflicted_path_with_nothing_on_disk() {
    let l = Leep::seeded(true);
    let out = l.here(&["merge", "other"]);
    assert_ne!(out.status.code(), Some(0), "{}", text(&out.stderr));
    fs::remove_file(l.wc.join("a.txt")).unwrap();
    l.ok(&l.wc, &["restore", "--source", "other", "a.txt"]);
    assert_eq!(l.read("a.txt"), "theirs\n");

    // A path left unresolved with the deletion kept, as a sync or land
    // that kept one side leaves it: tracked, listed unresolved, and gone.
    let l = Leep::new();
    fs::remove_file(l.wc.join("a.txt")).unwrap();
    let at = l.wc.join(".leep/state.json");
    let mut st: serde_json::Value = serde_json::from_slice(&fs::read(&at).unwrap()).unwrap();
    st["unresolved"] = serde_json::json!(["a.txt"]);
    fs::write(&at, serde_json::to_vec(&st).unwrap()).unwrap();
    let v = l.json(&["status"]);
    assert!(
        v["changes"]
            .as_array()
            .unwrap()
            .iter()
            .any(|c| c["path"] == "a.txt" && c["status"] == "conflicted"),
        "{v}"
    );
    let v = l.json(&["restore", "--source", "main", "a.txt"]);
    assert_eq!(l.read("a.txt"), "committed\n");
    assert_eq!(v["discarded"], serde_json::json!([]), "{v}");
}

/// A conflicted path gone from disk and not in the revision: the restore
/// settles it, as it did before it looked at the disk.
#[test]
fn restore_from_a_revision_without_a_conflicted_gone_path_settles_it() {
    let l = Leep::seeded(true);
    l.mock
        .seed_on("bare", None, &[("b.txt", "b\n", FileKind::Regular)], &[]);
    let out = l.here(&["merge", "other"]);
    assert_ne!(out.status.code(), Some(0), "{}", text(&out.stderr));
    fs::remove_file(l.wc.join("a.txt")).unwrap();
    let conflicts = || {
        let st: serde_json::Value =
            serde_json::from_slice(&fs::read(l.wc.join(".leep/state.json")).unwrap()).unwrap();
        st["conflicts"].clone()
    };
    assert_eq!(conflicts(), serde_json::json!(["a.txt"]));
    l.ok(&l.wc, &["restore", "--source", "bare", "a.txt"]);
    assert!(!l.wc.join("a.txt").exists());
    assert_eq!(conflicts(), serde_json::json!([]));
}

/// `saved delete` takes a copy out of the list whole, even when some of its
/// files will not go: they wait in a `tmp-` folder, which is never a copy,
/// and `leep saved` removes them once it may. A copy is never left half
/// deleted.
#[cfg(unix)]
#[test]
fn a_copy_whose_files_will_not_go_is_still_deleted_whole() {
    use std::os::unix::fs::PermissionsExt;
    let l = Leep::new();
    l.write("a.txt", "x\n");
    let (one, two, three) = (l.keep(&["a.txt"]), l.keep(&["a.txt"]), l.keep(&["a.txt"]));
    let dir = saved::dir(&l.wc);
    let stuck = dir.join(two.to_string()).join("files");
    fs::set_permissions(&stuck, fs::Permissions::from_mode(0o555)).unwrap();
    if fs::write(stuck.join("probe"), "").is_ok() {
        fs::set_permissions(&stuck, fs::Permissions::from_mode(0o755)).unwrap();
        eprintln!(
            "skipped: {} is still writable (running as root?)",
            stuck.display()
        );
        return;
    }
    let tmps = || -> Vec<std::path::PathBuf> {
        fs::read_dir(&dir)
            .unwrap()
            .flatten()
            .filter(|e| e.file_name().to_string_lossy().starts_with("tmp-"))
            .map(|e| e.path())
            .collect()
    };
    let v = l.json(&[
        "saved",
        "delete",
        &one.to_string(),
        &two.to_string(),
        &three.to_string(),
    ]);
    assert_eq!(
        v["deleted"],
        serde_json::json!([one.to_string(), two.to_string(), three.to_string()]),
        "{v}"
    );
    for n in [one, two, three] {
        assert!(!dir.join(n.to_string()).exists(), "{n}");
    }
    let left = tmps();
    assert_eq!(left.len(), 1, "{left:?}");
    let v = l.json(&["saved"]);
    assert_eq!(v["entries"], serde_json::json!([]), "{v}");
    assert_eq!(tmps(), left, "still stuck");
    fs::set_permissions(left[0].join("files"), fs::Permissions::from_mode(0o755)).unwrap();
    l.json(&["saved"]);
    assert_eq!(tmps(), Vec::<std::path::PathBuf>::new());
}

/// A manifest naming a file below another path of the same copy (a link
/// `x` and a file `x/y`) is refused before the first write, by `--to` and
/// by a plain restore alike: the file would go through the link.
#[cfg(unix)]
#[test]
fn a_manifest_with_a_path_below_another_is_refused() {
    let l = Leep::new();
    let outside = tempfile::tempdir().unwrap();
    std::os::unix::fs::symlink(outside.path(), l.wc.join("x")).unwrap();
    l.write("y", "through the link\n");
    let n = l.keep(&["x", "y"]);
    let at = saved::dir(&l.wc).join(n.to_string()).join("manifest.json");
    let mut m: serde_json::Value = serde_json::from_slice(&fs::read(&at).unwrap()).unwrap();
    for below in ["x/y"] {
        for f in m["files"].as_array_mut().unwrap() {
            if f["kind"] != "symlink" {
                f["path"] = below.into();
            }
        }
        fs::write(&at, serde_json::to_vec(&m).unwrap()).unwrap();
        let back = l._here.path().join("back");
        for args in [
            vec![
                "saved",
                "restore",
                &n.to_string(),
                "--to",
                back.to_str().unwrap(),
            ],
            vec!["saved", "restore", &n.to_string(), "--force"],
        ] {
            let args: Vec<&str> = args.iter().map(|s| s.as_ref()).collect();
            let out = l.here(&args);
            assert_eq!(out.status.code(), Some(1), "{below} {args:?}");
            let err = text(&out.stderr);
            assert!(err.contains("another path of the same copy"), "{err}");
        }
        assert!(!back.exists());
        assert!(fs::read_dir(outside.path()).unwrap().next().is_none());
    }
}

/// Names that differ only in case are an honest copy where the disk keeps
/// case: a file `Build` beside a folder `build/` is kept, listed as
/// readable, and comes back with `--to` and in place.
#[test]
fn a_file_and_a_folder_named_alike_but_for_case_come_back() {
    let l = Leep::new();
    if leep_cli::status::folds_case(&l.wc) {
        return;
    }
    fs::create_dir(l.wc.join("build")).unwrap();
    l.write("Build", "script\n");
    l.write("build/x", "output\n");
    let n = l.keep(&["Build", "build/x"]).to_string();
    let v = l.json(&["saved"]);
    assert_eq!(v["entries"][0]["files"], 2, "{v}");
    let back = l._here.path().join("back");
    l.ok(
        &l.wc,
        &["saved", "restore", &n, "--to", back.to_str().unwrap()],
    );
    assert_eq!(fs::read_to_string(back.join("Build")).unwrap(), "script\n");
    assert_eq!(
        fs::read_to_string(back.join("build/x")).unwrap(),
        "output\n"
    );
    fs::remove_file(l.wc.join("Build")).unwrap();
    fs::remove_dir_all(l.wc.join("build")).unwrap();
    l.ok(&l.wc, &["saved", "restore", &n]);
    assert_eq!(l.read("Build"), "script\n");
    assert_eq!(l.read("build/x"), "output\n");
}

/// Where the disk ignores case, a link `X` and a file `x/y` of one copy:
/// `--to` writes the file first, then the link fails as already there, so
/// nothing is written outside DIR.
#[cfg(unix)]
#[test]
fn a_link_named_like_a_folder_but_for_case_never_leads_out_of_dir() {
    let l = Leep::new();
    if !leep_cli::status::folds_case(&l.wc) {
        return;
    }
    let outside = tempfile::tempdir().unwrap();
    std::os::unix::fs::symlink(outside.path(), l.wc.join("X")).unwrap();
    l.write("y", "inside\n");
    let n = l.keep(&["X", "y"]);
    let at = saved::dir(&l.wc).join(n.to_string()).join("manifest.json");
    let mut m: serde_json::Value = serde_json::from_slice(&fs::read(&at).unwrap()).unwrap();
    for f in m["files"].as_array_mut().unwrap() {
        if f["kind"] != "symlink" {
            f["path"] = "x/y".into();
        }
    }
    fs::write(&at, serde_json::to_vec(&m).unwrap()).unwrap();
    let back = l._here.path().join("back");
    let out = l.here(&[
        "saved",
        "restore",
        &n.to_string(),
        "--to",
        back.to_str().unwrap(),
    ]);
    assert_eq!(out.status.code(), Some(1), "{}", text(&out.stderr));
    assert_eq!(fs::read_to_string(back.join("x/y")).unwrap(), "inside\n");
    assert!(fs::read_dir(outside.path()).unwrap().next().is_none());
}

/// The repo of [`a_merge_abort_names_and_keeps_only_what_the_user_wrote`]:
/// `merge other` conflicts in a.txt and creates c.txt.
fn merge_repo() -> Leep {
    let mock = Mock::start();
    let base = mock.seed(
        None,
        &[
            ("a.txt", "committed\n", FileKind::Regular),
            ("b.txt", "b\n", FileKind::Regular),
        ],
        &[],
    );
    mock.seed_on(
        "other",
        Some(base),
        &[
            ("a.txt", "theirs\n", FileKind::Regular),
            ("c.txt", "new on other\n", FileKind::Regular),
        ],
        &[],
    );
    mock.seed(Some(base), &[("a.txt", "ours\n", FileKind::Regular)], &[]);
    Leep::cloned(mock)
}

fn start_merge(l: &Leep) {
    let out = l.run(&l.wc, &["merge", "other"]);
    assert_ne!(out.status.code(), Some(0), "{}", text(&out.stdout));
    assert_eq!(l.read("c.txt"), "new on other\n");
}

/// The same bytes under another mode, or a link in place of the file, are
/// the user's change: named as discarded, with a copy.
#[cfg(unix)]
#[test]
fn a_mode_change_or_a_link_in_place_of_the_merges_file_is_the_users() {
    use std::os::unix::fs::PermissionsExt;
    let l = merge_repo();
    start_merge(&l);
    fs::set_permissions(l.wc.join("c.txt"), fs::Permissions::from_mode(0o755)).unwrap();
    let v = l.json(&["merge", "--abort"]);
    assert_eq!(v["discarded_paths"], serde_json::json!(["c.txt"]), "{v}");
    assert_eq!(v["undone_paths"], serde_json::json!(["a.txt"]), "{v}");
    assert_eq!(v["saved"]["entry"], 1, "{v}");
    assert!(!l.wc.join("c.txt").exists());

    start_merge(&l);
    fs::remove_file(l.wc.join("c.txt")).unwrap();
    std::os::unix::fs::symlink("new on other\n", l.wc.join("c.txt")).unwrap();
    let v = l.json(&["merge", "--abort"]);
    assert_eq!(v["discarded_paths"], serde_json::json!(["c.txt"]), "{v}");
    assert_eq!(v["saved"]["entry"], 2, "{v}");
    assert!(fs::symlink_metadata(l.wc.join("c.txt")).is_err());
    assert_eq!(l.read("a.txt"), "ours\n");
}

/// A file the merge wrote that the user deleted is named as discarded,
/// and no copy is promised: there is nothing to copy.
#[test]
fn a_merges_file_the_user_deleted_is_named_without_a_copy() {
    let l = merge_repo();
    start_merge(&l);
    fs::remove_file(l.wc.join("a.txt")).unwrap();
    let out = l.ok(&l.wc, &["merge", "--abort"]);
    assert!(out.contains("(1 change discarded: a.txt)"), "{out}");
    assert!(
        out.contains("as it held only what the merge wrote: c.txt"),
        "{out}"
    );
    assert!(!out.contains("leep saved"), "{out}");
    assert!(entries(&l).is_empty());
    assert_eq!(l.read("a.txt"), "ours\n");
}

/// A stop recorded by a leep that kept `wrote` without `wrote_kinds`: a
/// path's mode cannot be told apart, so every path counts as the user's.
#[test]
fn an_older_state_without_kinds_counts_each_path_as_the_users() {
    let l = merge_repo();
    start_merge(&l);
    let at = l.wc.join(".leep").join("state.json");
    let mut state: serde_json::Value = serde_json::from_slice(&fs::read(&at).unwrap()).unwrap();
    let m = state["merge_in_progress"].as_object_mut().unwrap();
    assert!(m.contains_key("wrote"), "{state}");
    m.remove("wrote_kinds");
    fs::write(&at, serde_json::to_vec(&state).unwrap()).unwrap();
    let v = l.json(&["merge", "--abort"]);
    assert_eq!(
        v["discarded_paths"],
        serde_json::json!(["a.txt", "c.txt"]),
        "{v}"
    );
    assert_eq!(v["undone_paths"], serde_json::json!([]), "{v}");
    assert_eq!(v["saved"]["entry"], 1, "{v}");
}

/// An abort killed after it put a.txt back, then an edit of c.txt, which it
/// had not reached: the rerun keeps the edit and puts nothing over it.
#[test]
fn a_killed_abort_keeps_an_edit_of_a_path_it_had_not_reached() {
    let l = merge_repo();
    start_merge(&l);
    let mut child = l.start_until(
        &["merge", "--abort"],
        ("LEEP_DEBUG_PAUSE_BEFORE_WRITE", "c.txt"),
        "paused before writing c.txt",
    );
    child.kill().unwrap();
    child.wait().unwrap();
    assert_eq!(l.read("a.txt"), "ours\n");
    l.write("c.txt", "mine, after the kill\n");
    let v = l.json(&["merge", "--abort"]);
    assert_eq!(l.read("c.txt"), "mine, after the kill\n");
    assert_eq!(v["discarded_paths"], serde_json::json!([]), "{v}");
    assert_eq!(v["not_reached_paths"], serde_json::json!(["c.txt"]), "{v}");
    assert_eq!(v["kept_paths"], serde_json::json!(["c.txt"]), "{v}");
    assert_eq!(v["undone_paths"], serde_json::json!(["a.txt"]), "{v}");
    assert!(entries(&l).is_empty());
}

/// Where the disk ignores case, the merge's file renamed only in case, with
/// the same bytes, is the user's change: named, with a copy. Elsewhere the
/// two spellings are two files, and the test has nothing to show.
#[test]
fn a_rename_only_in_case_of_the_merges_file_is_the_users() {
    let l = merge_repo();
    if !leep_cli::status::folds_case(&l.wc) {
        return;
    }
    start_merge(&l);
    fs::rename(l.wc.join("c.txt"), l.wc.join("C.txt")).unwrap();
    let v = l.json(&["merge", "--abort"]);
    assert_eq!(v["discarded_paths"], serde_json::json!(["c.txt"]), "{v}");
    assert_eq!(v["saved"]["entry"], 1, "{v}");
}
