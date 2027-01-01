//! `leep init --keep-files`: a working copy made over the files of one
//! whose records were lost, writing none of them, from a base it can
//! trust, with the old records kept in `.leep` and put back if anything
//! fails, and a run cut off part-way finished by the next one.

mod common;

use std::path::Path;
use std::process::{Command, Output};

use common::Mock;
use leep_core::{ChangesetId, FileKind};

const REG: FileKind = FileKind::Regular;

fn leep(home: &Path, dir: &Path, args: &[&str]) -> Output {
    leep_env(home, dir, args, &[])
}

fn leep_env(home: &Path, dir: &Path, args: &[&str], envs: &[(&str, &str)]) -> Output {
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
        .envs(envs.iter().copied())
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
    fn keep_env(&self, extra: &[&str], envs: &[(&str, &str)]) -> Output {
        let url = self.mock.url.clone();
        let mut args = vec!["--server", url.as_str(), "init", "--keep-files"];
        args.extend_from_slice(extra);
        args.push(".");
        leep_env(self.home.path(), &self.repo(), &args, envs)
    }

    fn keep(&self, extra: &[&str]) -> Output {
        self.keep_env(extra, &[])
    }

    fn kept(&self, extra: &[&str]) -> String {
        let out = self.keep(extra);
        let o = text(&out.stdout);
        assert!(out.status.success(), "{o}{}", text(&out.stderr));
        o
    }

    fn refused(&self, out: Output) -> String {
        let err = text(&out.stderr);
        assert_eq!(out.status.code(), Some(1), "{}{err}", text(&out.stdout));
        err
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

    /// Anything left beside `.leep`, where a scan would see it.
    fn beside(&self) -> usize {
        std::fs::read_dir(self.repo())
            .unwrap()
            .flatten()
            .filter(|e| e.file_name().to_string_lossy().starts_with(".leep."))
            .count()
    }

    fn requests(&self) -> usize {
        self.mock.data.lock().unwrap().requests.len()
    }

    /// A commit made here and not landed, then a.txt edited again: the
    /// state names the commit.
    fn commit_not_landed(&self) -> String {
        std::fs::write(self.repo().join("c.txt"), "committed\n").unwrap();
        self.ok(&self.repo(), &["commit", "-m", "not landed"]);
        std::fs::write(self.repo().join("a.txt"), "later edit\n").unwrap();
        let t = std::fs::read_to_string(self.state()).unwrap();
        let id = t.split('"').nth(3).unwrap().to_string();
        assert_ne!(id, self.base.to_string());
        std::fs::write(self.state(), &t[..t.find(&id).unwrap() + 65]).unwrap();
        id
    }

    /// The old records at the top of `.leep`, as the test left them.
    fn snapshot(&self) -> (Vec<u8>, Vec<u8>) {
        let leep = self.repo().join(".leep");
        (
            std::fs::read(leep.join("state.json")).unwrap_or_default(),
            std::fs::read(leep.join("config.json")).unwrap(),
        )
    }
}

/// From a cut-off state.json after main moved: the base it names, said
/// to come from there; the edit as the one change; the other person's
/// change not taken for one; the old records kept inside `.leep`.
#[test]
fn the_cut_off_base_is_kept_and_the_edit_shows() {
    let env = Env::new();
    env.cut_after_base();
    let (old_state, old_config) = env.snapshot();
    env.others_land();
    let o = env.kept(&[]);
    assert!(
        o.contains(&format!(
            "at {} (from the old .leep/state.json)",
            &env.base.to_string()[..12]
        )),
        "{o}"
    );
    assert!(
        o.contains("keeping the files here: 1 changed, 0 new"),
        "{o}"
    );
    assert!(!o.contains("leep diff"), "{o}");
    assert!(
        o.contains("Not carried over: anything else the old state.json held"),
        "{o}"
    );
    let replaced = env.replaced();
    assert_eq!(replaced.len(), 1, "{o}");
    assert!(
        o.contains(&format!(
            "The old records are kept at {}.",
            replaced[0].display()
        )),
        "{o}"
    );
    assert_eq!(
        std::fs::read(replaced[0].join("state.json")).unwrap(),
        old_state
    );
    assert_eq!(
        std::fs::read(replaced[0].join("config.json")).unwrap(),
        old_config
    );
    assert!(!env.repo().join(".leep/keep-files.json").exists());
    assert_eq!(env.beside(), 0);
    assert_eq!(
        std::fs::read_to_string(env.repo().join("a.txt")).unwrap(),
        "my edit\n"
    );
    let (st, _) = env.ok(&env.repo(), &["status"]);
    assert!(st.contains("a.txt") && !st.contains("b.txt"), "{st}");
}

/// No base to trust: refused, nothing moved, the newest state not taken
/// in its place; `--at` with an id then names it; a ref name is refused.
#[test]
fn without_a_base_it_refuses_and_at_takes_only_an_id() {
    let env = Env::new();
    std::fs::write(env.state(), "{\"ba").unwrap();
    env.others_land();
    let err = env.refused(env.keep(&[]));
    assert!(
        err.contains("no base for the files here can be trusted"),
        "{err}"
    );
    assert!(err.contains("--at ID"), "{err}");
    assert_eq!(std::fs::read(env.state()).unwrap(), b"{\"ba");
    assert!(env.replaced().is_empty());
    let err = env.refused(env.keep(&["--at", "main"]));
    assert!(
        err.contains("give a changeset id or a unique prefix of one"),
        "{err}"
    );
    let o = env.kept(&["--at", &env.base.to_string()[..12]]);
    assert!(o.contains("(from --at)"), "{o}");
    let (st, _) = env.ok(&env.repo(), &["status"]);
    assert!(st.contains("a.txt") && !st.contains("b.txt"), "{st}");
}

/// --at naming the ref's head is taken, with the word to look at the
/// diff before committing.
#[test]
fn at_the_head_says_to_look_at_the_diff() {
    let env = Env::new();
    std::fs::write(env.state(), "{").unwrap();
    let o = env.kept(&["--at", &env.base.to_string()]);
    assert!(o.contains("Look at `leep diff` before committing"), "{o}");
}

/// A base the ref never had is refused, from the old state and from --at.
#[test]
fn a_base_outside_the_refs_history_is_refused() {
    let env = Env::new();
    let other = env
        .mock
        .seed_on("other", None, &[("a.txt", "x\n", REG)], &[]);
    let t = std::fs::read_to_string(env.state()).unwrap();
    std::fs::write(
        env.state(),
        &t.replacen(&env.base.to_string(), &other.to_string(), 1)[..80],
    )
    .unwrap();
    let err = env.refused(env.keep(&[]));
    assert!(
        err.contains("as the files' base, but it is not in the history of main"),
        "{err}"
    );
    assert!(err.contains("it shares no history with main"), "{err}");
    let err = env.refused(env.keep(&["--at", &other.to_string()]));
    assert!(
        err.contains("cannot be the base: it is not in the history of main"),
        "{err}"
    );
    assert!(env.replaced().is_empty());
}

/// A commit not landed is the base state.json names: refused, the
/// session not taken in its place, with the two ways that work.
#[test]
fn an_unlanded_base_is_refused_with_or_without_a_session() {
    let env = Env::new();
    let committed = env.commit_not_landed();
    let want = |err: &str| {
        assert!(
            err.contains(&format!("names {} as the files' base", &committed[..12])),
            "{err}"
        );
        assert!(err.contains("it may be a commit not landed yet"), "{err}");
        assert!(err.contains(&format!("moved to {committed}")), "{err}");
        assert!(
            err.contains(&format!("`leep init --keep-files --at {}`", env.base)),
            "{err}"
        );
        assert!(
            err.contains("the commit's changes then show as edits"),
            "{err}"
        );
    };
    want(&env.refused(env.keep(&[])));
    env.mock
        .data
        .lock()
        .unwrap()
        .session_bases
        .insert("s-1".into(), env.base);
    want(&env.refused(env.keep_env(&[], &[("LEEP_AGENT_SESSION", "s-1")])));
    assert!(env.replaced().is_empty());
}

/// Two usable bases that differ refuse and name both; a base from the
/// session alone is taken, said, with the word about the diff.
#[test]
fn the_session_differs_or_stands_alone() {
    let env = Env::new();
    env.cut_after_base();
    env.others_land();
    let head = env.mock.data.lock().unwrap().refs["main"];
    env.mock
        .data
        .lock()
        .unwrap()
        .session_bases
        .insert("s-1".into(), head);
    let s = [("LEEP_AGENT_SESSION", "s-1")];
    let err = env.refused(env.keep_env(&[], &s));
    assert!(err.contains("the files' base is not certain"), "{err}");
    assert!(
        err.contains(&env.base.to_string()) && err.contains(&head.to_string()),
        "{err}"
    );
    std::fs::write(env.state(), "{").unwrap();
    let out = env.keep_env(&[], &s);
    let o = text(&out.stdout);
    assert!(out.status.success(), "{o}{}", text(&out.stderr));
    assert!(o.contains("(from your session)"), "{o}");
    assert!(o.contains("Look at `leep diff` before committing"), "{o}");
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
    let o = env.kept(&[]);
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

/// What the old records had open, and what their config held, is named
/// as not carried over; a stored token is named, never shown, and not put
/// in the new config.json (the old one stays with the old records).
#[test]
fn what_is_not_carried_over_is_named() {
    let env = Env::new();
    let mut state: serde_json::Value =
        serde_json::from_slice(&std::fs::read(env.state()).unwrap()).unwrap();
    state["conflicts"] = serde_json::json!(["a.txt"]);
    std::fs::write(env.state(), serde_json::to_vec(&state).unwrap()).unwrap();
    // A config.json that cannot be read makes the copy one that cannot.
    std::fs::write(env.repo().join(".leep/config.json"), "{").unwrap();
    let o = env.kept(&[]);
    assert!(o.contains("Not carried over: recorded conflicts"), "{o}");

    let env = Env::new();
    std::fs::write(env.state(), "{").unwrap();
    let cfg = env.repo().join(".leep/config.json");
    let mut c: serde_json::Value = serde_json::from_slice(&std::fs::read(&cfg).unwrap()).unwrap();
    c["token"] = serde_json::json!("secret-token-value");
    c["author"] = serde_json::json!("Old Name <old@example.com>");
    std::fs::write(&cfg, serde_json::to_vec(&c).unwrap()).unwrap();
    let out = env.keep(&["--at", &env.base.to_string()]);
    let (o, e) = (text(&out.stdout), text(&out.stderr));
    assert!(out.status.success(), "{o}{e}");
    assert!(
        o.contains("the token stored in its config.json, its author"),
        "{o}"
    );
    assert!(
        !o.contains("secret-token-value") && !e.contains("secret-token-value"),
        "{o}{e}"
    );
    let new = std::fs::read_to_string(&cfg).unwrap();
    assert!(!new.contains("secret-token-value"), "{new}");
}

/// A failure at each step of the move, or of writing the new records,
/// puts the old records back as they were.
#[test]
fn a_failure_at_each_step_puts_the_old_records_back() {
    for step in [
        "move-0",
        "move-1",
        "before-config",
        "before-state",
        "after-state",
    ] {
        let env = Env::new();
        env.cut_after_base();
        let before = env.snapshot();
        let err = env.refused(env.keep_env(&[], &[("LEEP_TEST_KEEP_FILES_FAIL", step)]));
        assert!(
            err.contains(&format!("test fault at {step}")),
            "{step}: {err}"
        );
        assert_eq!(env.snapshot(), before, "{step}");
        assert!(env.replaced().is_empty(), "{step}: {err}");
        assert!(!env.repo().join(".leep/keep-files.json").exists(), "{step}");
        assert_eq!(env.beside(), 0, "{step}");
    }
    // A failed request moves nothing.
    let env = Env::new();
    env.cut_after_base();
    let before = env.snapshot();
    env.mock.data.lock().unwrap().fail_files = true;
    assert_ne!(env.keep(&[]).status.code(), Some(0));
    assert_eq!(env.snapshot(), before);
    assert!(env.replaced().is_empty());
}

/// When putting the old records back fails too, the error says where they
/// are, and the next run finishes from there, at each step.
#[test]
fn a_cut_off_run_is_finished_by_the_next() {
    for step in ["move-1", "before-config", "before-state", "after-state"] {
        let env = Env::new();
        env.cut_after_base();
        let (old_state, old_config) = env.snapshot();
        let faults = format!("{step},move-back");
        let err = env.refused(env.keep_env(&[], &[("LEEP_TEST_KEEP_FILES_FAIL", &faults)]));
        let replaced = env.replaced();
        assert_eq!(replaced.len(), 1, "{step}: {err}");
        assert!(
            err.contains("the old records were not all put back"),
            "{step}: {err}"
        );
        assert!(
            err.contains(&replaced[0].display().to_string()),
            "{step}: {err}"
        );
        assert!(env.repo().join(".leep/keep-files.json").exists(), "{step}");
        assert_eq!(env.beside(), 0, "{step}");
        let o = env.kept(&[]);
        assert!(o.contains("(from the old .leep/state.json)"), "{step}: {o}");
        assert_eq!(env.replaced(), replaced, "{step}");
        assert_eq!(
            std::fs::read(replaced[0].join("state.json")).unwrap(),
            old_state
        );
        assert_eq!(
            std::fs::read(replaced[0].join("config.json")).unwrap(),
            old_config
        );
        assert!(!env.repo().join(".leep/keep-files.json").exists(), "{step}");
        let (st, _) = env.ok(&env.repo(), &["status"]);
        assert!(
            st.contains("a.txt") && !st.contains("b.txt"),
            "{step}: {st}"
        );
    }
}

/// A prepared folder as a crash after the first file moved leaves it: the
/// marker, state.json in the records folder, config.json still at the top.
#[test]
fn a_crash_mid_move_is_finished_by_the_next_run() {
    let env = Env::new();
    env.cut_after_base();
    let leep = env.repo().join(".leep");
    std::fs::create_dir(leep.join("replaced-1")).unwrap();
    std::fs::rename(leep.join("state.json"), leep.join("replaced-1/state.json")).unwrap();
    std::fs::write(
        leep.join("keep-files.json"),
        r#"{"records":"replaced-1","writing":false}"#,
    )
    .unwrap();
    let o = env.kept(&[]);
    assert!(o.contains("(from the old .leep/state.json)"), "{o}");
    assert!(leep.join("replaced-1/config.json").exists());
    assert!(!leep.join("keep-files.json").exists());
}

/// The private mark stays in place, so the new copy is as private as the
/// old one was.
#[test]
fn a_private_copy_stays_private() {
    let env = Env::new();
    env.cut_after_base();
    let mark = env.repo().join(".leep/private.json");
    std::fs::write(&mark, r#"{"since":1,"note":"embargo"}"#).unwrap();
    env.kept(&[]);
    assert_eq!(
        std::fs::read_to_string(&mark).unwrap(),
        r#"{"since":1,"note":"embargo"}"#
    );
    let out = env.run(&env.repo(), &["commit", "-m", "x"]);
    assert_ne!(out.status.code(), Some(0), "{}", text(&out.stdout));
    assert!(
        text(&out.stderr).contains("private"),
        "{}",
        text(&out.stderr)
    );
}

/// Without --ref, the ref the old config names is kept, and said.
#[test]
fn the_old_ref_is_kept_without_ref() {
    let env = Env::new();
    let feature = env
        .mock
        .seed_on("feature", Some(env.base), &[("f.txt", "f\n", REG)], &[]);
    let url = env.mock.url.clone();
    let repo = env.top.path().join("feat");
    std::fs::create_dir(&repo).unwrap();
    env.ok(&repo, &["--server", &url, "init", "--ref", "feature", "."]);
    std::fs::write(repo.join("a.txt"), "edit\n").unwrap();
    let st = repo.join(".leep/state.json");
    let t = std::fs::read_to_string(&st).unwrap();
    std::fs::write(&st, &t[..t.find(&feature.to_string()).unwrap() + 65]).unwrap();
    let out = leep(
        env.home.path(),
        &repo,
        &["--server", &url, "init", "--keep-files", "."],
    );
    let (o, e) = (text(&out.stdout), text(&out.stderr));
    assert!(out.status.success(), "{o}{e}");
    assert!(
        e.contains("using the ref feature named in the old .leep/config.json"),
        "{e}"
    );
    let c: serde_json::Value =
        serde_json::from_slice(&std::fs::read(repo.join(".leep/config.json")).unwrap()).unwrap();
    assert_eq!(c["target_ref"], "feature");
}

/// Without --server or LEEP_SERVER, the server the old config names is
/// offered, never asked by itself.
#[test]
fn the_old_server_is_offered_not_asked() {
    let env = Env::new();
    env.cut_after_base();
    let before = env.requests();
    let out = env.run(&env.repo(), &["init", "--keep-files", "."]);
    let err = env.refused(out);
    assert!(
        err.contains(&format!("pass `--server {}`", env.mock.url)),
        "{err}"
    );
    assert_eq!(env.requests(), before);
    assert!(env.replaced().is_empty());
}

/// A working copy that can be read is refused: it needs no keeping.
#[test]
fn a_readable_working_copy_is_refused() {
    let env = Env::new();
    let err = env.refused(env.keep(&[]));
    assert!(err.contains("is a working copy that can be read"), "{err}");
}

/// Files in a folder with no `.leep` at all, with --at; and a `.leep` that
/// is a file, kept among the old records.
#[test]
fn a_plain_folder_and_a_stray_leep() {
    let env = Env::new();
    std::fs::remove_dir_all(env.repo().join(".leep")).unwrap();
    let o = env.kept(&["--at", &env.base.to_string()]);
    assert!(!o.contains("old records"), "{o}");
    assert!(!o.contains("Not carried over"), "{o}");
    let (st, _) = env.ok(&env.repo(), &["status"]);
    assert!(st.contains("a.txt") && !st.contains("b.txt"), "{st}");

    let env = Env::new();
    let leep = env.repo().join(".leep");
    std::fs::remove_dir_all(&leep).unwrap();
    std::fs::write(&leep, "stray").unwrap();
    let id = env.base.to_string();
    let err = env.refused(env.keep_env(
        &["--at", &id],
        &[("LEEP_TEST_KEEP_FILES_FAIL", "stray-parked")],
    ));
    assert!(err.contains("a file or a link, no records"), "{err}");
    env.kept(&["--at", &id]);
    let r = env.replaced();
    assert_eq!(
        std::fs::read_to_string(r[0].join("leep-was-not-a-folder")).unwrap(),
        "stray"
    );
    assert_eq!(env.beside(), 0);
}

/// An executable file and a symlink are left exactly as they are.
#[cfg(unix)]
#[test]
fn modes_and_links_are_left_as_they_are() {
    use std::os::unix::fs::PermissionsExt;
    let env = Env::new();
    let base = env.mock.seed(
        Some(env.base),
        &[
            ("run.sh", "#!/bin/sh\n", FileKind::Executable),
            ("link", "a.txt", FileKind::Symlink),
        ],
        &[],
    );
    let url = env.mock.url.clone();
    let repo = env.top.path().join("modes");
    std::fs::create_dir(&repo).unwrap();
    env.ok(&repo, &["--server", &url, "init", "."]);
    std::fs::write(repo.join(".leep/state.json"), "{").unwrap();
    let out = leep(
        env.home.path(),
        &repo,
        &[
            "--server",
            &url,
            "init",
            "--keep-files",
            "--at",
            &base.to_string(),
            ".",
        ],
    );
    assert!(out.status.success(), "{}", text(&out.stderr));
    let mode = std::fs::metadata(repo.join("run.sh"))
        .unwrap()
        .permissions()
        .mode();
    assert_ne!(mode & 0o111, 0);
    assert_eq!(
        std::fs::read_link(repo.join("link")).unwrap(),
        Path::new("a.txt")
    );
    let (st, _) = {
        let out = leep(env.home.path(), &repo, &["status"]);
        (text(&out.stdout), text(&out.stderr))
    };
    assert!(!st.contains("run.sh") && !st.contains("link"), "{st}");
}

/// A run ended at each step, as a kill would end it: until a second
/// `--keep-files` finishes, status and commit refuse (or, once state.json
/// is written, work); the second run keeps the edit and the old records.
#[test]
fn a_run_ended_at_each_step_is_finished_by_the_next() {
    for step in [
        "move-0",
        "move-1",
        "before-config",
        "before-state",
        "after-state",
    ] {
        let env = Env::new();
        env.cut_after_base();
        let (old_state, old_config) = env.snapshot();
        let out = env.keep_env(&[], &[("LEEP_TEST_KEEP_FILES_ABORT", step)]);
        assert!(!out.status.success(), "{step}");
        assert!(env.repo().join(".leep/keep-files.json").exists(), "{step}");
        let st = env.run(&env.repo(), &["status"]);
        let commit = env.run(&env.repo(), &["commit", "-m", "x"]);
        if step == "after-state" {
            // The new records are whole: the copy can be read, and a second
            // run refuses it and clears the marker.
            assert!(st.status.success(), "{step}: {}", text(&st.stderr));
            assert!(text(&st.stdout).contains("a.txt"), "{step}");
            assert!(commit.status.success(), "{step}: {}", text(&commit.stderr));
            let err = env.refused(env.keep(&[]));
            assert!(err.contains("is a working copy that can be read"), "{err}");
            assert!(!env.repo().join(".leep/keep-files.json").exists());
        } else {
            assert!(!st.status.success(), "{step}: {}", text(&st.stdout));
            assert!(!commit.status.success(), "{step}: {}", text(&commit.stdout));
            // Both name the run that finishes it, before the manual steps.
            for err in [text(&st.stderr), text(&commit.stderr)] {
                let said = err.find("was cut off before it finished; running it again finishes");
                let rerun = err.find("`leep init --keep-files ");
                let steps = err.find("1. make a working copy");
                assert!(
                    said.is_some() && said < rerun && rerun < steps,
                    "{step}: {err}"
                );
            }
            let o = env.kept(&[]);
            assert!(o.contains("(from the old .leep/state.json)"), "{step}: {o}");
            let (st, _) = env.ok(&env.repo(), &["status"]);
            assert!(
                st.contains("a.txt") && !st.contains("b.txt"),
                "{step}: {st}"
            );
            env.ok(&env.repo(), &["commit", "-m", "kept"]);
        }
        let replaced = env.replaced();
        assert_eq!(replaced.len(), 1, "{step}");
        assert_eq!(
            std::fs::read(replaced[0].join("state.json")).unwrap(),
            old_state,
            "{step}"
        );
        assert_eq!(
            std::fs::read(replaced[0].join("config.json")).unwrap(),
            old_config,
            "{step}"
        );
        assert!(!env.repo().join(".leep/keep-files.json").exists(), "{step}");
        assert_eq!(env.beside(), 0, "{step}");
    }

    // Ended just after a stray `.leep` was parked beside the folder.
    let env = Env::new();
    let leep = env.repo().join(".leep");
    std::fs::remove_dir_all(&leep).unwrap();
    std::fs::write(&leep, "stray").unwrap();
    let id = env.base.to_string();
    let out = env.keep_env(
        &["--at", &id],
        &[("LEEP_TEST_KEEP_FILES_ABORT", "stray-parked")],
    );
    assert!(!out.status.success());
    assert_eq!(env.beside(), 1);
    assert!(!env.run(&env.repo(), &["status"]).status.success());
    env.kept(&["--at", &id]);
    assert_eq!(env.beside(), 0);
    let r = env.replaced();
    assert_eq!(
        std::fs::read_to_string(r[0].join("leep-was-not-a-folder")).unwrap(),
        "stray"
    );
}

/// A marker left in a copy that can be read is removed, and the copy
/// refused.
#[test]
fn a_marker_in_a_readable_copy_is_removed() {
    let env = Env::new();
    let mark = env.repo().join(".leep/keep-files.json");
    std::fs::write(&mark, r#"{"records":"replaced-1","writing":false}"#).unwrap();
    let err = env.refused(env.keep(&[]));
    assert!(err.contains("is a working copy that can be read"), "{err}");
    assert!(!mark.exists());
    assert!(env.replaced().is_empty());
}

/// A marker naming a link, or (while writing) a folder that is not there,
/// is not trusted: the old records are taken from the top, and what the
/// link points at is left alone.
#[test]
fn a_marker_that_cannot_be_trusted_is_set_aside() {
    #[cfg(unix)]
    {
        let env = Env::new();
        env.cut_after_base();
        let outside = env.top.path().join("outside");
        std::fs::create_dir(&outside).unwrap();
        std::fs::write(outside.join("keep.txt"), "mine").unwrap();
        let leep = env.repo().join(".leep");
        std::os::unix::fs::symlink(&outside, leep.join("replaced-1")).unwrap();
        std::fs::write(
            leep.join("keep-files.json"),
            r#"{"records":"replaced-1","writing":true}"#,
        )
        .unwrap();
        let (old_state, _) = env.snapshot();
        let o = env.kept(&[]);
        assert!(o.contains("(from the old .leep/state.json)"), "{o}");
        let names: Vec<_> = std::fs::read_dir(&outside)
            .unwrap()
            .flatten()
            .map(|e| e.file_name())
            .collect();
        assert_eq!(names, ["keep.txt"]);
        assert_eq!(
            std::fs::read_to_string(outside.join("keep.txt")).unwrap(),
            "mine"
        );
        let real: Vec<_> = env
            .replaced()
            .into_iter()
            .filter(|p| !p.is_symlink())
            .collect();
        assert_eq!(real.len(), 1, "{o}");
        assert_eq!(
            std::fs::read(real[0].join("state.json")).unwrap(),
            old_state
        );
    }

    let env = Env::new();
    env.cut_after_base();
    let (old_state, old_config) = env.snapshot();
    std::fs::write(
        env.repo().join(".leep/keep-files.json"),
        r#"{"records":"replaced-1","writing":true}"#,
    )
    .unwrap();
    let o = env.kept(&[]);
    assert!(o.contains("(from the old .leep/state.json)"), "{o}");
    let r = env.replaced();
    assert_eq!(r.len(), 1, "{o}");
    assert_eq!(std::fs::read(r[0].join("state.json")).unwrap(), old_state);
    assert_eq!(std::fs::read(r[0].join("config.json")).unwrap(), old_config);
    assert!(!env.repo().join(".leep/keep-files.json").exists());
}

/// The agent's file and the workspace link stay where they are, byte for
/// byte.
#[test]
fn the_agent_and_workspace_files_stay() {
    let env = Env::new();
    env.cut_after_base();
    let leep = env.repo().join(".leep");
    let agent = br#"{"model":"test-model"}"#;
    let link = format!(
        r#"{{"origin":{}}}"#,
        serde_json::to_string(&env.top.path().join("origin")).unwrap()
    );
    std::fs::write(leep.join("agent.json"), agent).unwrap();
    std::fs::write(leep.join("workspace.json"), &link).unwrap();
    env.kept(&[]);
    assert_eq!(std::fs::read(leep.join("agent.json")).unwrap(), agent);
    assert_eq!(
        std::fs::read_to_string(leep.join("workspace.json")).unwrap(),
        link
    );
    assert!(!env.replaced()[0].join("agent.json").exists());
}

/// A session whose base cannot be one, beside a usable base from the old
/// state.json: that base is used, and a note says why the session was not.
#[test]
fn an_unusable_session_beside_the_state_base_is_noted() {
    let env = Env::new();
    env.cut_after_base();
    let other = env
        .mock
        .seed_on("other", None, &[("a.txt", "x\n", REG)], &[]);
    env.mock
        .data
        .lock()
        .unwrap()
        .session_bases
        .insert("s-1".into(), other);
    let out = env.keep_env(&[], &[("LEEP_AGENT_SESSION", "s-1")]);
    let (o, e) = (text(&out.stdout), text(&out.stderr));
    assert!(out.status.success(), "{o}{e}");
    assert!(o.contains("(from the old .leep/state.json)"), "{o}");
    assert!(
        e.contains(&format!(
            "leep: note: your session \"s-1\" has base {}",
            &other.to_string()[..12]
        )),
        "{e}"
    );
    assert!(
        e.contains("the base the old .leep/state.json names is used"),
        "{e}"
    );
}

/// A run that makes `.leep` while another found none: the other says so
/// and leaves what the first made, its lock too.
#[test]
fn a_leep_made_meanwhile_is_left_alone() {
    let env = Env::new();
    let leep = env.repo().join(".leep");
    std::fs::remove_dir_all(&leep).unwrap();
    let go = env.top.path().join("go");
    let reached = env.top.path().join("go.reached");
    let url = env.mock.url.clone();
    let id = env.base.to_string();
    let child = std::process::Command::new(env!("CARGO_BIN_EXE_leep"))
        .current_dir(env.repo())
        .env("HOME", env.home.path())
        .env_remove("LEEP_SERVER")
        .env_remove("LEEP_TOKEN")
        .env_remove("LEEP_AGENT_SESSION")
        .env(
            "LEEP_TEST_KEEP_FILES_PAUSE",
            format!("before-create:{}", go.display()),
        )
        .args(["--server", &url, "init", "--keep-files", "--at", &id, "."])
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::piped())
        .spawn()
        .unwrap();
    let until = std::time::Instant::now() + std::time::Duration::from_secs(60);
    while !reached.exists() {
        assert!(std::time::Instant::now() < until, "the run never paused");
        std::thread::sleep(std::time::Duration::from_millis(20));
    }
    std::fs::create_dir(&leep).unwrap();
    std::fs::write(leep.join("lock"), "").unwrap();
    std::fs::write(leep.join("lock.holder"), "the other run").unwrap();
    std::fs::write(&go, "").unwrap();
    let out = child.wait_with_output().unwrap();
    let err = env.refused(out);
    assert!(err.contains("another run made"), "{err}");
    assert!(leep.join("lock").exists());
    assert_eq!(
        std::fs::read_to_string(leep.join("lock.holder")).unwrap(),
        "the other run"
    );
}

/// After a failed write whose move back failed part-way, old entries are
/// at the top and the marker says writing: the next run takes the base
/// from a state.json that came back, and puts every old entry back with
/// the old records; none is lost and none stays at the top.
#[test]
fn a_move_back_that_failed_part_way_loses_nothing() {
    let env = Env::new();
    env.cut_after_base();
    let leep = env.repo().join(".leep");
    let old: Vec<(&str, &str)> = vec![
        ("abort-progress", "old abort"),
        ("bisect.json", "old bisect"),
        ("notices.json", "old notices"),
    ];
    for (n, t) in &old {
        std::fs::write(leep.join(n), t).unwrap();
    }
    std::fs::create_dir(leep.join("saved")).unwrap();
    std::fs::write(leep.join("saved/a.txt"), "saved copy").unwrap();
    let (old_state, old_config) = env.snapshot();
    let err = env.refused(env.keep_env(
        &[],
        &[("LEEP_TEST_KEEP_FILES_FAIL", "before-state,move-back-half")],
    ));
    assert!(
        err.contains("the old records were not all put back"),
        "{err}"
    );
    // Some came back, some did not: state.json is among those back.
    assert!(leep.join("state.json").exists(), "{err}");
    assert!(!leep.join("config.json").exists(), "{err}");
    let o = env.kept(&[]);
    assert!(o.contains("(from the old .leep/state.json)"), "{o}");
    assert!(
        o.contains("an abort in progress") && o.contains("a bisect"),
        "{o}"
    );
    let r = env.replaced();
    assert_eq!(r.len(), 1, "{o}");
    let r = &r[0];
    assert_eq!(std::fs::read(r.join("state.json")).unwrap(), old_state);
    assert_eq!(std::fs::read(r.join("config.json")).unwrap(), old_config);
    for (n, t) in &old {
        assert_eq!(std::fs::read_to_string(r.join(n)).unwrap(), *t, "{n}");
        let top = std::fs::read_to_string(leep.join(n)).unwrap_or_default();
        assert_ne!(top, *t, "{n} stayed at the top");
    }
    assert_eq!(
        std::fs::read_to_string(r.join("saved/a.txt")).unwrap(),
        "saved copy"
    );
    assert!(!leep.join("saved").exists());
    assert!(!leep.join("abort-progress").exists());
    assert!(!leep.join("bisect.json").exists());
    assert!(!leep.join("keep-files.json").exists());
    let (st, _) = env.ok(&env.repo(), &["status"]);
    assert!(st.contains("a.txt") && !st.contains("b.txt"), "{st}");
}
