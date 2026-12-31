//! `leep init --keep-files`: a working copy made over the files of one
//! whose records were lost, writing none of them, from a base it can
//! trust, with the old `.leep` kept and put back if anything fails.

mod common;

use std::path::Path;
use std::process::{Command, Output};

use common::Mock;
use leep_core::{ChangesetId, FileKind};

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
    base: ChangesetId,
    home: tempfile::TempDir,
    top: tempfile::TempDir,
}

impl Env {
    /// A working copy `repo` of `main` (a.txt, b.txt) with a.txt edited.
    fn new() -> Env {
        let mock = Mock::start();
        let base = mock.seed(None, &[("a.txt", "a\n", REG), ("b.txt", "b\n", REG)], &[]);
        let env = Env {
            mock,
            base,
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

    fn state(&self) -> std::path::PathBuf {
        self.repo().join(".leep/state.json")
    }

    /// Cut state.json off just after its first field, the base.
    fn cut_after_base(&self) {
        let text = std::fs::read_to_string(self.state()).unwrap();
        let at = text.find(&self.base.to_string()).unwrap() + 65;
        std::fs::write(self.state(), &text[..at]).unwrap();
    }

    /// Someone else lands a change to b.txt on main.
    fn others_land(&self) {
        self.mock
            .seed(Some(self.base), &[("b.txt", "theirs\n", REG)], &[]);
    }
}

impl Env {
    fn keep(&self, extra: &[&str]) -> Output {
        let url = self.mock.url.clone();
        let mut args = vec!["--server", url.as_str(), "init", "--keep-files"];
        args.extend_from_slice(extra);
        args.push(".");
        let args: Vec<String> = args.iter().map(|s| s.to_string()).collect();
        let args: Vec<&str> = args.iter().map(String::as_str).collect();
        self.run(&self.repo(), &args)
    }

    fn replaced(&self) -> Vec<std::path::PathBuf> {
        std::fs::read_dir(self.repo().join(".leep"))
            .map(|d| {
                d.flatten()
                    .map(|e| e.path())
                    .filter(|p| {
                        p.file_name()
                            .unwrap()
                            .to_string_lossy()
                            .starts_with("replaced-")
                    })
                    .collect()
            })
            .unwrap_or_default()
    }

    fn parked(&self) -> usize {
        std::fs::read_dir(self.repo())
            .unwrap()
            .flatten()
            .filter(|e| e.file_name().to_string_lossy().starts_with(".leep."))
            .count()
    }
}

/// From a cut-off state.json after main moved: the base it names, the
/// edit as the one change, the other person's change not taken for one,
/// and the old `.leep` kept inside the new one.
#[test]
fn the_cut_off_base_is_kept_and_the_edit_shows() {
    let env = Env::new();
    env.cut_after_base();
    let old_state = std::fs::read(env.state()).unwrap();
    env.others_land();
    let out = env.keep(&[]);
    let (o, e) = (text(&out.stdout), text(&out.stderr));
    assert!(out.status.success(), "{o}{e}");
    assert!(
        o.contains(&format!("at {}", &env.base.to_string()[..12])),
        "{o}"
    );
    assert!(
        o.contains("keeping the files here: 1 changed, 0 new"),
        "{o}"
    );
    assert!(
        o.contains("Not carried over: anything the old state.json held"),
        "{o}"
    );
    let replaced = env.replaced();
    assert_eq!(replaced.len(), 1, "{o}");
    assert!(o.contains(&replaced[0].display().to_string()), "{o}");
    assert_eq!(
        std::fs::read(replaced[0].join("state.json")).unwrap(),
        old_state
    );
    assert_eq!(
        std::fs::read_to_string(env.repo().join("a.txt")).unwrap(),
        "my edit\n"
    );
    let (st, _) = env.ok(&env.repo(), &["status"]);
    assert!(st.contains("a.txt"), "{st}");
    assert!(!st.contains("b.txt"), "{st}");
    assert!(!st.contains("replaced-"), "{st}");
}

/// No base to trust: refused, nothing moved, and the head is not taken
/// in its place; `--at` then names it.
#[test]
fn without_a_base_it_refuses_and_at_names_one() {
    let env = Env::new();
    std::fs::write(env.state(), "{\"ba").unwrap();
    env.others_land();
    let out = env.keep(&[]);
    let err = text(&out.stderr);
    assert_eq!(out.status.code(), Some(1), "{err}");
    assert!(
        err.contains("no base for the files here can be trusted"),
        "{err}"
    );
    assert!(err.contains("--at REV"), "{err}");
    assert_eq!(std::fs::read(env.state()).unwrap(), b"{\"ba");
    assert_eq!(env.parked(), 0);
    let at = env.base.to_string();
    let out = env.keep(&["--at", &at]);
    assert!(out.status.success(), "{}", text(&out.stderr));
    let (st, _) = env.ok(&env.repo(), &["status"]);
    assert!(st.contains("a.txt") && !st.contains("b.txt"), "{st}");
}

/// A base the ref never had is refused, from the old state and from --at.
#[test]
fn a_base_outside_the_refs_history_is_refused() {
    let env = Env::new();
    let other = env
        .mock
        .seed_on("other", None, &[("a.txt", "x\n", REG)], &[]);
    let text_state = std::fs::read_to_string(env.state()).unwrap();
    std::fs::write(
        env.state(),
        &text_state.replacen(&env.base.to_string(), &other.to_string(), 1)[..80],
    )
    .unwrap();
    let out = env.keep(&[]);
    let err = text(&out.stderr);
    assert_eq!(out.status.code(), Some(1), "{err}");
    assert!(err.contains("it is not in the history of main"), "{err}");
    let out = env.keep(&["--at", &other.to_string()]);
    let err = text(&out.stderr);
    assert_eq!(out.status.code(), Some(1), "{err}");
    assert!(
        err.contains("cannot be the base: it is not in the history of main"),
        "{err}"
    );
    assert_eq!(env.parked(), 0);
}

/// A file of the base missing here is kept as deleted and counted; one
/// with conflict markers is named, and commit refuses it.
#[test]
fn missing_files_are_deleted_and_markers_named() {
    let env = Env::new();
    env.cut_after_base();
    std::fs::remove_file(env.repo().join("b.txt")).unwrap();
    std::fs::write(
        env.repo().join("a.txt"),
        "<<<<<<< yours\nmine\n=======\ntheirs\n>>>>>>> main\n",
    )
    .unwrap();
    let out = env.keep(&[]);
    let o = text(&out.stdout);
    assert!(out.status.success(), "{o}{}", text(&out.stderr));
    assert!(
        o.contains("1 file of the base missing here is kept as deleted"),
        "{o}"
    );
    assert!(o.contains("`leep restore PATH`"), "{o}");
    assert!(
        o.contains("Conflict markers, recorded as conflicts until they are gone: a.txt"),
        "{o}"
    );
    let (st, _) = env.ok(&env.repo(), &["status"]);
    assert!(st.contains("b.txt"), "{st}");
    let out = env.run(&env.repo(), &["commit", "-m", "x"]);
    assert_ne!(out.status.code(), Some(0), "{}", text(&out.stdout));
}

/// What the old state had open, when it can be read, is named as not
/// carried over.
#[test]
fn open_work_in_the_old_state_is_named() {
    let env = Env::new();
    let mut state: serde_json::Value =
        serde_json::from_slice(&std::fs::read(env.state()).unwrap()).unwrap();
    state["conflicts"] = serde_json::json!(["a.txt"]);
    std::fs::write(env.state(), serde_json::to_vec(&state).unwrap()).unwrap();
    std::fs::write(env.repo().join(".leep/config.json"), "{").unwrap();
    let out = env.keep(&[]);
    let o = text(&out.stdout);
    assert!(out.status.success(), "{o}{}", text(&out.stderr));
    assert!(o.contains("Not carried over: recorded conflicts"), "{o}");
}

/// A failure after the old `.leep` was moved puts it back as it was.
#[test]
fn a_failure_puts_the_old_leep_back() {
    let env = Env::new();
    env.cut_after_base();
    let old_state = std::fs::read(env.state()).unwrap();
    env.mock.data.lock().unwrap().fail_files = true;
    let out = env.keep(&[]);
    assert_ne!(out.status.code(), Some(0), "{}", text(&out.stdout));
    assert_eq!(std::fs::read(env.state()).unwrap(), old_state);
    assert!(env.replaced().is_empty());
    assert_eq!(env.parked(), 0);
}

/// A working copy that can be read is refused: it needs no keeping.
#[test]
fn a_readable_working_copy_is_refused() {
    let env = Env::new();
    let out = env.keep(&[]);
    let err = text(&out.stderr);
    assert_eq!(out.status.code(), Some(1), "{err}");
    assert!(err.contains("is a working copy that can be read"), "{err}");
}

/// Files in a folder with no `.leep` at all, with --at.
#[test]
fn a_plain_folder_with_at() {
    let env = Env::new();
    std::fs::remove_dir_all(env.repo().join(".leep")).unwrap();
    let out = env.keep(&["--at", &env.base.to_string()]);
    let o = text(&out.stdout);
    assert!(out.status.success(), "{o}{}", text(&out.stderr));
    assert!(!o.contains("The old .leep"), "{o}");
    assert!(!o.contains("Not carried over"), "{o}");
    let (st, _) = env.ok(&env.repo(), &["status"]);
    assert!(st.contains("a.txt") && !st.contains("b.txt"), "{st}");
}
