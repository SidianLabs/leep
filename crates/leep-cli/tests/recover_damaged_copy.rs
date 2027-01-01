//! A working copy whose records cannot be read (a bad or missing
//! state.json, a `.leep` that is a file) gets one hint from every command:
//! that no file was touched, and how to go on with the edits without
//! taking back what others landed since. No server is asked because the
//! damaged folder names it.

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

    fn requests(&self) -> usize {
        self.mock.data.lock().unwrap().requests.len()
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

    /// `status` fails in `repo`; its stderr.
    fn refused(&self, args: &[&str]) -> String {
        let out = self.run(&self.repo(), args);
        let err = text(&out.stderr);
        assert_eq!(out.status.code(), Some(1), "{args:?}: {err}");
        err
    }

    /// main's files, read through a new working copy.
    fn assert_main_holds(&self, files: &[(&str, &str)]) {
        let check = self.top.path().join("check");
        let url = self.mock.url.clone();
        self.ok(
            self.top.path(),
            &[
                "init",
                "--server",
                &url,
                "--ref",
                "main",
                check.to_str().unwrap(),
            ],
        );
        for (name, want) in files {
            assert_eq!(
                &std::fs::read_to_string(check.join(name)).unwrap(),
                want,
                "{name}"
            );
        }
    }

    fn fresh(&self) -> std::path::PathBuf {
        self.repo().with_file_name("repo-fresh")
    }
}

/// With a state.json cut off after its base, status, commit, log and note
/// add each give the hint that starts the fresh copy at that base.
#[test]
fn a_cut_off_state_names_its_base_in_every_commands_hint() {
    let env = Env::new();
    env.cut_after_base();
    let init = format!(
        "`leep init --server {} --ref main {}`",
        env.mock.url,
        env.fresh().display()
    );
    let reset = format!("`leep reset --hard {}`", env.base);
    for args in [
        &["status"][..],
        &["commit", "-m", "x"],
        &["log"],
        &["note", "add", "a.txt", "-t", "x"],
    ] {
        let err = env.refused(args);
        assert!(err.contains(".leep/state.json"), "{args:?}: {err}");
        assert!(
            err.contains("leep changed none of the files here"),
            "{args:?}: {err}"
        );
        assert!(err.contains(&init), "{args:?}: {err}");
        assert!(err.contains(&reset), "{args:?}: {err}");
        assert!(
            err.contains(&format!(
                "Shorter, when the server has that base and main's history holds it (a commit \
                 not landed yet is not): here, `leep init --keep-files --server {} --ref main {}`",
                env.mock.url,
                env.repo().display()
            )),
            "{args:?}: {err}"
        );
        assert!(
            err.contains("An unfinished merge or pick is not carried over"),
            "{args:?}: {err}"
        );
        assert!(!err.contains("commits not landed"), "{args:?}: {err}");
        // No `--keep-files` run was cut off here.
        assert!(!err.contains("was cut off before"), "{args:?}: {err}");
    }
    assert_eq!(
        std::fs::read_to_string(env.repo().join("a.txt")).unwrap(),
        "my edit\n"
    );
}

/// The hint followed after main moved: the fresh copy at the old base, the
/// folder's files copied over it, a commit and a sync keep the other
/// person's change as well as the edit.
#[test]
fn following_the_hint_after_the_ref_moved_keeps_their_change() {
    let env = Env::new();
    env.cut_after_base();
    env.others_land();
    let err = env.refused(&["status"]);
    assert!(err.contains("rsync -a --exclude=.leep"), "{err}");
    let fresh = env.fresh();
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
    env.ok(&fresh, &["reset", "--hard", &env.base.to_string()]);
    for name in ["a.txt", "b.txt"] {
        std::fs::copy(env.repo().join(name), fresh.join(name)).unwrap();
    }
    let (out, _) = env.ok(&fresh, &["status"]);
    assert!(out.contains("a.txt"), "{out}");
    assert!(!out.contains("b.txt"), "{out}");
    env.ok(&fresh, &["commit", "-m", "my edit"]);
    env.ok(&fresh, &["sync"]);
    env.ok(&fresh, &["land"]);
    env.assert_main_holds(&[("a.txt", "my edit\n"), ("b.txt", "theirs\n")]);
}

/// A commit made here and not landed is the base state.json names, so the
/// hint followed keeps it: the ref then holds it, the later edit and the
/// other person's change.
#[test]
fn following_the_hint_keeps_a_commit_not_landed() {
    let env = Env::new();
    std::fs::write(env.repo().join("c.txt"), "committed\n").unwrap();
    env.ok(&env.repo(), &["commit", "-m", "not landed"]);
    std::fs::write(env.repo().join("a.txt"), "later edit\n").unwrap();
    let text_state = std::fs::read_to_string(env.state()).unwrap();
    let committed = text_state.split('"').nth(3).unwrap().to_string();
    assert_ne!(committed, env.base.to_string());
    std::fs::write(
        env.state(),
        &text_state[..text_state.find(&committed).unwrap() + 65],
    )
    .unwrap();
    env.others_land();
    let err = env.refused(&["status"]);
    assert!(
        err.contains(&format!("`leep reset --hard {committed}`")),
        "{err}"
    );
    let fresh = env.fresh();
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
    env.ok(&fresh, &["reset", "--hard", &committed]);
    for name in ["a.txt", "b.txt", "c.txt"] {
        std::fs::copy(env.repo().join(name), fresh.join(name)).unwrap();
    }
    env.ok(&fresh, &["commit", "-m", "later edit"]);
    env.ok(&fresh, &["sync"]);
    let (log, _) = env.ok(&fresh, &["log", "-n", "3"]);
    assert!(
        log.contains("not landed") && log.contains("later edit"),
        "{log}"
    );
    env.ok(&fresh, &["land"]);
    env.assert_main_holds(&[
        ("a.txt", "later edit\n"),
        ("b.txt", "theirs\n"),
        ("c.txt", "committed\n"),
    ]);
}

/// Without a base, where the other person changed the very file edited
/// here, the hint says to look at the diff before committing.
#[test]
fn without_a_base_the_hint_warns_of_a_file_both_changed() {
    let env = Env::new();
    env.mock
        .seed(Some(env.base), &[("a.txt", "a\ntheirs\n", REG)], &[]);
    std::fs::write(env.state(), "{").unwrap();
    let err = env.refused(&["status"]);
    assert!(
        err.contains("copy into it only the files you edited"),
        "{err}"
    );
    assert!(
        err.contains("before committing, look at `leep diff`: lines it takes out that you did not touch are someone else's change since; put your edits into their version by hand instead"),
        "{err}"
    );
    assert!(
        err.contains("4. commit, and `leep land` lands them"),
        "{err}"
    );
}

/// Without a readable base (state.json missing, or cut off before its
/// base ends), the hint says the base is not known and to copy only the
/// edited files, never the whole folder.
#[test]
fn without_a_base_the_hint_copies_only_the_edited_files() {
    let env = Env::new();
    env.others_land();
    let id = env.base.to_string();
    for damage in [None, Some(format!("{{\"base\": \"{}", &id[..40]))] {
        match &damage {
            Some(b) => std::fs::write(env.state(), b).unwrap(),
            None => {
                let _ = std::fs::remove_file(env.state());
            }
        }
        for args in [&["status"][..], &["commit", "-m", "x"]] {
            let err = env.refused(args);
            assert!(
                err.contains("The base these files were edited from is not known"),
                "{err}"
            );
            assert!(
                err.contains("copy into it only the files you edited"),
                "{err}"
            );
            assert!(!err.contains("rsync"), "{err}");
            assert!(!err.contains("reset --hard"), "{err}");
            assert!(!err.contains(&id[..40]), "{err}");
        }
    }
}

/// A `.leep` that is a file: status and commit say so, and with no
/// config.json to read the hint says URL and REF are to be filled in.
#[test]
fn a_leep_file_is_named_as_not_a_folder() {
    let env = Env::new();
    let leep = env.repo().join(".leep");
    std::fs::remove_dir_all(&leep).unwrap();
    std::fs::write(&leep, "x").unwrap();
    for args in [&["status"][..], &["commit", "-m", "x"]] {
        let err = env.refused(args);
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
        assert!(err.contains("fill in URL and REF"), "{args:?}: {err}");
    }
}

/// A stray `.leep` file in a folder of a healthy working copy does not
/// hide it: status there reports the working copy above.
#[test]
fn a_stray_leep_file_below_a_working_copy_is_passed_by() {
    let env = Env::new();
    let sub = env.repo().join("docs");
    std::fs::create_dir(&sub).unwrap();
    std::fs::write(sub.join(".leep"), "x").unwrap();
    let (out, _) = env.ok(&sub, &["status"]);
    assert!(out.contains("a.txt"), "{out}");
}

/// `leep init` on a folder with a `.leep` in any form refuses before it
/// sends any request.
#[test]
fn init_over_a_leep_refuses_without_asking() {
    let env = Env::new();
    let url = env.mock.url.clone();
    let leep = env.repo().join(".leep");
    let check = |what: &str| {
        let before = env.requests();
        let out = env.run(&env.repo(), &["init", "--server", &url, "."]);
        let err = text(&out.stderr);
        assert_eq!(out.status.code(), Some(1), "{what}: {err}");
        assert!(
            err.contains("is already a leep working copy"),
            "{what}: {err}"
        );
        assert_eq!(env.requests(), before, "{what}: {err}");
        err
    };
    check("healthy");
    std::fs::write(env.state(), "{").unwrap();
    let err = check("bad state.json");
    assert!(err.contains("leep changed none of the files here"), "{err}");
    std::fs::remove_dir_all(&leep).unwrap();
    std::fs::write(&leep, "x").unwrap();
    check("a file");
}

/// Where only state.json is bad, whoami and who without --server refuse
/// as outside a working copy, ask nothing, and offer config.json's server
/// as the --server to pass.
#[test]
fn the_recorded_server_is_offered_not_asked() {
    let env = Env::new();
    std::fs::write(env.state(), "{").unwrap();
    for args in [&["whoami"][..], &["who"]] {
        let before = env.requests();
        let err = env.refused(args);
        assert!(err.contains("no server given"), "{args:?}: {err}");
        assert!(
            err.contains(&format!("pass `--server {}`", env.mock.url)),
            "{args:?}: {err}"
        );
        assert_eq!(env.requests(), before, "{args:?}: {err}");
    }
}

/// The paths a sparse copy held go into the fresh init.
#[test]
fn the_hint_names_the_prefixes_the_copy_held() {
    let mock = Mock::start();
    mock.seed(
        None,
        &[("docs/a.md", "a\n", REG), ("src/b.rs", "b\n", REG)],
        &[],
    );
    let home = tempfile::tempdir().unwrap();
    let top = tempfile::tempdir().unwrap();
    let repo = top.path().join("repo");
    std::fs::create_dir(&repo).unwrap();
    let out = leep(
        home.path(),
        &repo,
        &["--server", &mock.url, "init", "--prefix", "docs", "."],
    );
    assert!(out.status.success(), "{}", text(&out.stderr));
    std::fs::write(repo.join(".leep/state.json"), "{").unwrap();
    let out = leep(home.path(), &repo, &["status"]);
    let err = text(&out.stderr);
    assert!(err.contains(" --ref main --prefix docs "), "{err}");
}

/// A `.leep` that is a link keeps the advice made for it, and its
/// config.json is not read for the hint.
#[cfg(unix)]
#[test]
fn a_linked_leep_keeps_its_own_advice() {
    let env = Env::new();
    let leep = env.repo().join(".leep");
    let real = env.top.path().join("elsewhere");
    std::fs::rename(&leep, &real).unwrap();
    std::os::unix::fs::symlink(&real, &leep).unwrap();
    let err = env.refused(&["status"]);
    assert!(
        err.contains("make a new working copy with `leep clone`"),
        "{err}"
    );
    let out = env.run(
        &env.repo(),
        &["init", "--server", &env.mock.url.clone(), "."],
    );
    let err = text(&out.stderr);
    assert!(err.contains("`leep init --server URL --ref REF "), "{err}");
}
