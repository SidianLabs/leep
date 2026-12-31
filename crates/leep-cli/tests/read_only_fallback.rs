//! Read-only commands go to the server's `main` only outside a working
//! copy. In one whose `.leep` cannot be read they fail with that error and
//! send nothing: answering for `main` would hide it, and `undo` would move
//! `main` in place of the working copy's ref.

mod common;

use std::path::{Path, PathBuf};
use std::process::{Command, Output};

use common::Mock;
use leep_core::FileKind;

struct Env {
    mock: Mock,
    home: tempfile::TempDir,
    top: tempfile::TempDir,
}

fn text(b: &[u8]) -> String {
    String::from_utf8_lossy(b).into_owned()
}

impl Env {
    fn new() -> Env {
        let mock = Mock::start();
        mock.seed(None, &[("a.txt", "one\n", FileKind::Regular)], &[]);
        let env = Env {
            mock,
            home: tempfile::tempdir().unwrap(),
            top: tempfile::tempdir().unwrap(),
        };
        std::fs::create_dir(env.repo()).unwrap();
        let url = env.mock.url.clone();
        let out = env.run(&env.repo(), &["--server", &url, "init"]);
        assert!(out.status.success(), "init: {}", text(&out.stderr));
        env
    }

    fn repo(&self) -> PathBuf {
        self.top.path().join("repo")
    }

    /// `leep ARGS` in `dir`, with `LEEP_SERVER` naming the mock, so a
    /// command that falls back has a server to go to.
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
            .env("LEEP_SERVER", &self.mock.url)
            .env("NO_COLOR", "1")
            .args(args);
        c.output().unwrap()
    }

    fn requests(&self) -> Vec<String> {
        self.mock.data.lock().unwrap().requests.clone()
    }

    fn forget_requests(&self) {
        self.mock.data.lock().unwrap().requests.clear();
    }

    /// Each command that depends on the working copy fails in it naming
    /// `file` with the hint to run it from outside, and reaches no server:
    /// the server-only ones (`--server` given too) and those that take the
    /// working copy's ref, base or session.
    fn refused(&self, file: &str, what: &str) {
        let url = self.mock.url.clone();
        let commands: [&[&str]; 8] = [
            &["log"],
            &["undo"],
            &["undo", "main"],
            &["--server", &url, "log"],
            &["note", "add", "a.txt", "-t", "x"],
            &["context"],
            &["session", "start", "-t", "x"],
            &["work", "start", "-t", "x"],
        ];
        for args in commands {
            self.forget_requests();
            let out = self.run(&self.repo(), args);
            let err = text(&out.stderr);
            assert_eq!(out.status.code(), Some(1), "{what}, {args:?}: {err}");
            assert!(err.contains(file), "{what}, {args:?}: {err}");
            assert!(err.contains("from outside the"), "{what}, {args:?}: {err}");
            assert_eq!(self.requests(), Vec::<String>::new(), "{what}, {args:?}");
        }
        // Those that take only extras from it still ask the server, and
        // say once that it cannot be read: under LEEP_SERVER the gate's
        // warning does, with --server this one.
        let unaffected: [&[&str]; 3] = [&["whoami"], &["who"], &["note", "list", "--ref", "main"]];
        for args in unaffected {
            for flag in [false, true] {
                let mut full: Vec<&str> = if flag { vec!["--server", &url] } else { vec![] };
                full.extend_from_slice(args);
                self.forget_requests();
                let out = self.run(&self.repo(), &full);
                let err = text(&out.stderr);
                assert!(!err.contains("from outside the"), "{what}, {full:?}: {err}");
                assert!(!self.requests().is_empty(), "{what}, {full:?}: {err}");
                let warnings: Vec<&str> = err
                    .lines()
                    .filter(|l| l.starts_with("leep: warning:"))
                    .collect();
                assert_eq!(warnings.len(), 1, "{what}, {full:?}: {err}");
                assert!(warnings[0].contains(file), "{what}, {full:?}: {err}");
                if flag {
                    assert!(
                        warnings[0].contains("going on without its ref, base and session"),
                        "{what}, {full:?}: {err}"
                    );
                }
            }
        }
    }
}

#[test]
fn a_damaged_working_copy_is_named_not_replaced_by_main() {
    let env = Env::new();
    for file in ["state.json", "config.json"] {
        let path = env.repo().join(".leep").join(file);
        let good = std::fs::read(&path).unwrap();
        std::fs::write(&path, b"{ not json").unwrap();
        env.refused(&format!(".leep/{file}"), "damaged");
        std::fs::write(&path, b"").unwrap();
        env.refused(&format!(".leep/{file}"), "empty");
        std::fs::write(&path, &good).unwrap();
    }
    // Put back, it works again.
    let out = env.run(&env.repo(), &["log"]);
    assert!(out.status.success(), "{}", text(&out.stderr));
}

#[cfg(unix)]
#[test]
fn an_unreadable_working_copy_is_named_not_replaced_by_main() {
    use std::os::unix::fs::PermissionsExt;
    let env = Env::new();
    for file in ["state.json", "config.json"] {
        let path = env.repo().join(".leep").join(file);
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o000)).unwrap();
        // Root reads it anyway; then there is nothing to test.
        if std::fs::read(&path).is_ok() {
            std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o644)).unwrap();
            return;
        }
        env.refused(&format!(".leep/{file}"), "unreadable");
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o644)).unwrap();
    }
}

#[test]
fn outside_a_working_copy_a_read_still_goes_to_the_server() {
    let env = Env::new();
    let outside = env.top.path().join("elsewhere");
    std::fs::create_dir(&outside).unwrap();
    env.forget_requests();
    let out = env.run(&outside, &["log"]);
    assert!(out.status.success(), "{}", text(&out.stderr));
    assert!(!env.requests().is_empty());
}

/// A `.leep` that is a file or a dangling link is no working copy that can
/// be read, not a folder with none: refused as a damaged one.
#[test]
fn a_leep_that_is_no_folder_counts_as_damaged() {
    let env = Env::new();
    let stray = env.top.path().join("stray");
    std::fs::create_dir(&stray).unwrap();
    std::fs::write(stray.join(".leep"), b"").unwrap();
    for args in [&["log"][..], &["undo", "main"][..]] {
        env.forget_requests();
        let out = env.run(&stray, args);
        let err = text(&out.stderr);
        assert_eq!(out.status.code(), Some(1), "{args:?}: {err}");
        assert!(err.contains("is not a folder"), "{args:?}: {err}");
        assert!(err.contains("from outside the"), "{args:?}: {err}");
        assert_eq!(env.requests(), Vec::<String>::new(), "{args:?}");
    }
    // whoami goes on, saying why it has no working copy, once.
    let out = env.run(&stray, &["whoami"]);
    let err = text(&out.stderr);
    let warnings: Vec<&str> = err
        .lines()
        .filter(|l| l.starts_with("leep: warning:"))
        .collect();
    assert_eq!(warnings.len(), 1, "{err}");
    assert!(warnings[0].contains("is not a folder"), "{err}");
    assert!(warnings[0].contains("going on without"), "{err}");
    #[cfg(unix)]
    {
        std::fs::remove_file(stray.join(".leep")).unwrap();
        std::os::unix::fs::symlink(stray.join("gone"), stray.join(".leep")).unwrap();
        env.forget_requests();
        let out = env.run(&stray, &["log"]);
        let err = text(&out.stderr);
        assert_eq!(out.status.code(), Some(1), "{err}");
        assert!(err.contains("is not a folder"), "{err}");
        assert_eq!(env.requests(), Vec::<String>::new());
    }
}

/// Outside a working copy `undo` has no ref to default to: it must be
/// named, and nothing is sent until it is.
#[test]
fn outside_a_working_copy_undo_needs_a_ref() {
    let env = Env::new();
    let outside = env.top.path().join("elsewhere");
    std::fs::create_dir(&outside).unwrap();
    env.forget_requests();
    let out = env.run(&outside, &["undo"]);
    let err = text(&out.stderr);
    assert_eq!(out.status.code(), Some(1), "{err}");
    assert!(err.contains("leep undo main"), "{err}");
    assert_eq!(env.requests(), Vec::<String>::new());
}
