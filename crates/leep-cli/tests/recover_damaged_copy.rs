//! A working copy whose records cannot be read (a bad or missing
//! state.json, a `.leep` that is a file) gets one hint from every command,
//! saying that no file was touched and how to go on with the edits; the
//! commands that go on without it, and `leep init` there, ask the server
//! its config.json still names.

mod common;

use std::path::Path;
use std::process::{Command, Output};

use common::Mock;
use leep_core::FileKind;

const REG: FileKind = FileKind::Regular;

fn leep(home: &Path, dir: &Path, args: &[&str]) -> Output {
    let mut c = Command::new(env!("CARGO_BIN_EXE_leep"));
    for (k, _) in std::env::vars() {
        if k.starts_with("LEEP_") {
            c.env_remove(k);
        }
    }
    c.current_dir(dir)
        .env("HOME", home)
        .env("XDG_CONFIG_HOME", home.join("config"))
        .env("APPDATA", home.join("config"))
        .env("LEEP_CACHE_DIR", home.join("cache"))
        .env("LEEP_AUTHOR", "tester")
        .env("NO_COLOR", "1")
        .args(args)
        .output()
        .unwrap()
}

fn text(b: &[u8]) -> String {
    String::from_utf8_lossy(b).into_owned()
}

struct Env {
    mock: Mock,
    home: tempfile::TempDir,
    top: tempfile::TempDir,
}

impl Env {
    /// A working copy `repo` of `main` (a.txt, b.txt) with a.txt edited.
    fn new() -> Env {
        let mock = Mock::start();
        mock.seed(None, &[("a.txt", "a\n", REG), ("b.txt", "b\n", REG)], &[]);
        let env = Env {
            mock,
            home: tempfile::tempdir().unwrap(),
            top: tempfile::tempdir().unwrap(),
        };
        std::fs::create_dir(env.repo()).unwrap();
        let url = env.mock.url.clone();
        env.ok(&env.repo(), &["--server", &url, "init", "."]);
        std::fs::write(env.repo().join("a.txt"), "my edit\n").unwrap();
        env
    }

    fn repo(&self) -> std::path::PathBuf {
        leep_cli::paths::canonical(&self.top.path().join("repo"))
            .unwrap_or_else(|_| self.top.path().join("repo"))
    }

    fn run(&self, dir: &Path, args: &[&str]) -> Output {
        leep(self.home.path(), dir, args)
    }

    fn ok(&self, dir: &Path, args: &[&str]) -> (String, String) {
        let out = self.run(dir, args);
        assert!(
            out.status.success(),
            "{args:?}: {}{}",
            text(&out.stdout),
            text(&out.stderr)
        );
        (text(&out.stdout), text(&out.stderr))
    }

    fn requests(&self) -> usize {
        self.mock.data.lock().unwrap().requests.len()
    }

    /// The hint every command gives here, as far as the test pins it.
    fn hint(&self) -> String {
        let repo = self.repo();
        let fresh = repo.with_file_name("repo-fresh");
        format!(
            "leep changed none of the files here. To go on with your edits, make a working \
             copy in a new folder, `leep init --server {} --ref main {}`",
            self.mock.url,
            fresh.display()
        )
    }
}

/// A bad state.json, and a missing one: status, commit, log and note add
/// all give the one hint, naming the server and ref from config.json.
#[test]
fn every_command_gives_the_one_hint() {
    let env = Env::new();
    let state = env.repo().join(".leep/state.json");
    for (what, damage) in [("bad", Some("{ trunc")), ("missing", None)] {
        match damage {
            Some(b) => std::fs::write(&state, b).unwrap(),
            None => {
                let _ = std::fs::remove_file(&state);
            }
        }
        for args in [
            &["status"][..],
            &["commit", "-m", "x"],
            &["log"],
            &["note", "add", "a.txt", "-t", "x"],
        ] {
            let out = env.run(&env.repo(), args);
            let err = text(&out.stderr);
            assert_eq!(out.status.code(), Some(1), "{what} {args:?}: {err}");
            assert!(err.contains(".leep/state.json"), "{what} {args:?}: {err}");
            assert!(err.contains(&env.hint()), "{what} {args:?}: {err}");
        }
        assert_eq!(
            std::fs::read_to_string(env.repo().join("a.txt")).unwrap(),
            "my edit\n"
        );
    }
}

/// A `.leep` that is a file: status and commit say so, with the hint (no
/// config.json to read, so URL and REF stand in).
#[test]
fn a_leep_file_is_named_as_not_a_folder() {
    let env = Env::new();
    let leep = env.repo().join(".leep");
    std::fs::remove_dir_all(&leep).unwrap();
    std::fs::write(&leep, "x").unwrap();
    for args in [&["status"][..], &["commit", "-m", "x"]] {
        let out = env.run(&env.repo(), args);
        let err = text(&out.stderr);
        assert_eq!(out.status.code(), Some(1), "{args:?}: {err}");
        assert!(
            err.contains(&format!(
                "{} is not a folder, so this is no working copy that can be read",
                leep.display()
            )),
            "{args:?}: {err}"
        );
        assert!(
            err.contains("`leep init --server URL --ref REF "),
            "{args:?}: {err}"
        );
    }
}

/// Where only state.json is bad, whoami and who still ask the server
/// config.json names, and the warning says so; init there asks it too,
/// says so, and refuses with the hint.
#[test]
fn the_recorded_server_is_still_asked() {
    let env = Env::new();
    std::fs::write(env.repo().join(".leep/state.json"), "{").unwrap();
    for args in [&["whoami"][..], &["who"]] {
        let before = env.requests();
        let out = env.run(&env.repo(), args);
        let err = text(&out.stderr);
        assert!(!err.contains("no server given"), "{args:?}: {err}");
        assert!(env.requests() > before, "{args:?}: {err}");
        assert!(
            err.contains("going on without its ref, base and session (its server, from .leep/config.json, is still asked)"),
            "{args:?}: {err}"
        );
    }
    let before = env.requests();
    let out = env.run(&env.repo(), &["init", "--ref", "main", "."]);
    let err = text(&out.stderr);
    assert_eq!(out.status.code(), Some(1), "{err}");
    assert!(env.requests() > before, "{err}");
    assert!(
        err.contains(&format!("leep: using the server {} named in", env.mock.url)),
        "{err}"
    );
    assert!(err.contains("is already a leep working copy"), "{err}");
    assert!(err.contains(&env.hint()), "{err}");
}

/// The hint's steps, followed: a fresh working copy with the folder's
/// files copied over it shows the edit as a change.
#[test]
fn following_the_hint_keeps_the_edit() {
    let env = Env::new();
    std::fs::write(env.repo().join(".leep/state.json"), "{").unwrap();
    let fresh = env.repo().with_file_name("repo-fresh");
    let url = env.mock.url.clone();
    env.ok(
        env.top.path(),
        &[
            "init",
            "--server",
            &url,
            "--ref",
            "main",
            fresh.to_str().unwrap(),
        ],
    );
    for name in ["a.txt", "b.txt"] {
        std::fs::copy(env.repo().join(name), fresh.join(name)).unwrap();
    }
    let (out, _) = env.ok(&fresh, &["status"]);
    assert!(out.contains("a.txt"), "{out}");
    assert!(!out.contains("b.txt"), "{out}");
}
