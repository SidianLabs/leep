//! `leep saved`, run as the binary on a working copy cloned from the mock:
//! the copies kept under `.leep/saved` (made here with the library, as a
//! command that discards work makes them) are listed, shown, written back
//! with their bytes, kind and mode, and deleted; a manifest from disk is
//! not trusted; nothing kept is ever sent (ADR 0146).

mod common;

use std::fs;
use std::path::{Path, PathBuf};
use std::process::{Command, Output};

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
        let mock = Mock::start();
        mock.seed(
            None,
            &[
                ("a.txt", "committed\n", FileKind::Regular),
                ("run.sh", "#!/bin/sh\n", FileKind::Executable),
                ("dir/b.txt", "b\n", FileKind::Regular),
            ],
            &[],
        );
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
        c.output().unwrap()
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
    let v = l.json(&["saved", "delete", "--all"]);
    assert_eq!(v["deleted"].as_array().unwrap().len(), 3, "{v}");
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
    assert_ne!(out.status.code(), Some(0), "{}", text(&out.stderr));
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
