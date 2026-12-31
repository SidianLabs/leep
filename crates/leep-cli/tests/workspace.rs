//! `leep workspace add`, `list` and `remove` through the real binary against
//! the mock server.

mod common;

use std::path::{Path, PathBuf};
use std::process::{Command, Output};

use common::Mock;
use leep_core::{FileKind, Hash};
use serde_json::Value;

struct Env {
    mock: Mock,
    home: tempfile::TempDir,
    /// Holds the origin, `repo`, and the workspaces made beside it.
    top: tempfile::TempDir,
}

impl Env {
    fn new() -> Env {
        let mock = Mock::start();
        let root = mock.seed(
            None,
            &[
                ("a/one.txt", "one\n", FileKind::Regular),
                ("b/two.txt", "two\n", FileKind::Regular),
            ],
            &[],
        );
        mock.seed_on(
            "side",
            Some(root),
            &[("a/one.txt", "side\n", FileKind::Regular)],
            &[],
        );
        let env = Env {
            mock,
            home: tempfile::tempdir().unwrap(),
            top: tempfile::tempdir().unwrap(),
        };
        std::fs::create_dir(env.repo()).unwrap();
        env
    }

    fn repo(&self) -> PathBuf {
        self.top.path().join("repo")
    }

    fn at(&self, name: &str) -> PathBuf {
        self.top.path().join(name)
    }

    fn cmd(&self, dir: &Path, args: &[&str]) -> Command {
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
            .env("NO_COLOR", "1")
            .args(args);
        c
    }

    fn run(&self, dir: &Path, args: &[&str]) -> Output {
        self.cmd(dir, args).output().unwrap()
    }

    fn ok(&self, dir: &Path, args: &[&str]) -> String {
        let out = self.run(dir, args);
        assert!(
            out.status.success(),
            "{args:?}: exit {:?}\n{}{}",
            out.status.code(),
            text(&out.stdout),
            text(&out.stderr)
        );
        text(&out.stdout)
    }

    fn json(&self, dir: &Path, args: &[&str]) -> Value {
        let mut a = vec!["--json"];
        a.extend_from_slice(args);
        serde_json::from_str(&self.ok(dir, &a)).unwrap()
    }

    fn init(&self, extra: &[&str]) {
        let mut a = vec!["--server", self.mock.url.as_str(), "init"];
        a.extend_from_slice(extra);
        self.ok(&self.repo(), &a);
    }

    fn has_ref(&self, name: &str) -> bool {
        self.mock.data.lock().unwrap().refs.contains_key(name)
    }

    /// Entries of the folder holding the origin, but the origin.
    fn beside(&self) -> Vec<String> {
        let mut v: Vec<String> = std::fs::read_dir(self.top.path())
            .unwrap()
            .map(|e| e.unwrap().file_name().to_string_lossy().into_owned())
            .filter(|n| n != "repo")
            .collect();
        v.sort();
        v
    }
}

fn text(b: &[u8]) -> String {
    String::from_utf8_lossy(b).into_owned()
}

fn read(p: &Path) -> String {
    std::fs::read_to_string(p).unwrap()
}

/// Every file under `dir`, with its text.
fn all_text(dir: &Path) -> String {
    let mut out = String::new();
    let mut todo = vec![dir.to_path_buf()];
    while let Some(d) = todo.pop() {
        for e in std::fs::read_dir(&d).unwrap() {
            let p = e.unwrap().path();
            if p.is_dir() {
                todo.push(p);
            } else {
                out += &String::from_utf8_lossy(&std::fs::read(&p).unwrap());
            }
        }
    }
    out
}

#[test]
fn add_carries_server_paths_and_settings_but_never_a_token() {
    let env = Env::new();
    let secret = "tok-NEVER-COPY-4242";
    env.init(&["--token", secret, "--prefix", "a"]);
    env.ok(&env.repo(), &["config", "author", "Ann <ann@example.com>"]);
    assert!(read(&env.repo().join(".leep/config.json")).contains(secret));

    let v = env.json(&env.repo(), &["workspace", "add", "-c", "feat/x"]);
    let path = env.at("repo-feat-x");
    assert_eq!(
        PathBuf::from(v["path"].as_str().unwrap()),
        leep_cli::paths::canonical(&path).unwrap(),
        "{v}"
    );
    assert_eq!(v["target_ref"], "feat/x");
    assert_eq!(v["created_branch"], true);
    assert_eq!(v["config_token_not_copied"], true);
    assert_eq!(v["prefixes"], serde_json::json!(["a"]));
    assert!(env.has_ref("feat/x"), "the branch was created");

    let config: Value = serde_json::from_str(&read(&path.join(".leep/config.json"))).unwrap();
    assert_eq!(config["server"], env.mock.url.as_str());
    assert_eq!(config["target_ref"], "feat/x");
    assert_eq!(config["prefixes"], serde_json::json!(["a"]));
    assert_eq!(config["author"], "Ann <ann@example.com>");
    assert!(config.get("token").is_none(), "{config}");
    assert!(
        !all_text(&path.join(".leep")).contains(secret),
        "no token on disk"
    );
    assert_eq!(read(&path.join("a/one.txt")), "one\n");
    assert!(!path.join("b").exists(), "sparse like its origin");

    // Its own fresh session, kept where every command there finds it.
    let agent: Value = serde_json::from_str(&read(&path.join(".leep/agent.json"))).unwrap();
    assert_eq!(agent["session"], v["session"]);
    assert!(v["session"].as_str().unwrap().starts_with("leep-"), "{v}");
    let again = env.json(&env.repo(), &["workspace", "add", "-b", "side", "--full"]);
    assert_ne!(
        again["session"], v["session"],
        "each folder its own session"
    );
    assert_eq!(read(&env.at("repo-side").join("a/one.txt")), "side\n");
    assert!(env.at("repo-side").join("b/two.txt").exists(), "--full");

    let list = env.json(&path, &["workspace", "list"]);
    let rows = list["workspaces"].as_array().unwrap();
    assert_eq!(rows.len(), 3, "{list}");
    assert_eq!(rows[0]["origin"], true);
    assert!(rows
        .iter()
        .any(|r| r["current"] == true && r["target_ref"] == "feat/x"));
    assert!(rows.iter().all(|r| r["changes"] == false), "{list}");
}

#[test]
fn add_without_a_branch_works_on_the_same_ref_and_says_which() {
    let env = Env::new();
    env.init(&[]);
    let out = env.run(
        &env.repo(),
        &["workspace", "add", "--session", "leep-given-key"],
    );
    let stdout = text(&out.stdout);
    assert!(out.status.success(), "{}", text(&out.stderr));
    assert!(stdout.contains("on branch main"), "{stdout}");
    assert!(stdout.contains("leep-given-key"), "{stdout}");
    let agent = read(&env.at("repo-main").join(".leep/agent.json"));
    assert!(agent.contains("leep-given-key"), "{agent}");
}

#[test]
fn a_private_checkout_makes_private_workspaces_and_creates_no_branch() {
    let env = Env::new();
    env.init(&[]);
    env.ok(&env.repo(), &["private", "on", "--note", "embargoed"]);

    let out = env.run(&env.repo(), &["workspace", "add", "-c", "leak"]);
    assert_eq!(out.status.code(), Some(1), "{}", text(&out.stderr));
    assert!(!env.has_ref("leak"), "nothing reached the server");
    assert!(env.beside().is_empty(), "{:?}", env.beside());

    env.ok(&env.repo(), &["workspace", "add", "-b", "side"]);
    let ws = env.at("repo-side");
    assert!(ws.join(".leep/private.json").exists());
    std::fs::write(ws.join("a/one.txt"), "secret work\n").unwrap();
    let out = env.run(&ws, &["commit", "-m", "x"]);
    assert_eq!(out.status.code(), Some(1));
    assert!(
        text(&out.stderr).contains("private"),
        "{}",
        text(&out.stderr)
    );
}

#[test]
fn a_failed_add_leaves_no_folder_and_no_link_but_keeps_a_created_branch() {
    let env = Env::new();
    env.init(&[]);
    // A fresh cache, and a server that fails a blob the checkout needs.
    let bad = Hash::of_blob(b"two\n");
    env.mock.data.lock().unwrap().fail_blobs.insert(bad);
    let out = env
        .cmd(&env.repo(), &["workspace", "add", "-c", "doomed"])
        .env("LEEP_CACHE_DIR", env.home.path().join("empty-cache"))
        .output()
        .unwrap();
    assert_ne!(out.status.code(), Some(0));
    let err = text(&out.stderr);
    assert!(
        err.contains("branch doomed was created on the server"),
        "{err}"
    );
    assert!(env.has_ref("doomed"));
    assert!(
        env.beside().is_empty(),
        "no folder, no stage: {:?}",
        env.beside()
    );
    let list = env.json(&env.repo(), &["workspace", "list"]);
    assert_eq!(list["workspaces"].as_array().unwrap().len(), 1, "{list}");
}

#[test]
fn a_server_url_with_a_credential_is_refused_without_printing_it() {
    let env = Env::new();
    env.init(&[]);
    let cfg = env.repo().join(".leep/config.json");
    let with = read(&cfg).replace("http://", "http://user:pw-SECRET@");
    std::fs::write(&cfg, with).unwrap();
    let out = env.run(&env.repo(), &["workspace", "add", "-b", "side"]);
    assert_eq!(out.status.code(), Some(1));
    let all = text(&out.stdout) + &text(&out.stderr);
    assert!(all.contains("user name or password"), "{all}");
    assert!(!all.contains("pw-SECRET"), "{all}");
    assert!(env.beside().is_empty());
}

#[test]
fn an_origin_with_its_own_agent_token_says_the_new_folder_does_not_share_it() {
    let env = Env::new();
    env.init(&[]);
    let token = env.home.path().join("agent-token");
    std::fs::write(&token, "agent-secret\n").unwrap();
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(&token, std::fs::Permissions::from_mode(0o600)).unwrap();
    }
    std::fs::write(
        env.repo().join(".leep/agent.json"),
        serde_json::to_vec(&serde_json::json!({ "token_file": token })).unwrap(),
    )
    .unwrap();
    let v = env.json(&env.repo(), &["workspace", "add", "-b", "side"]);
    assert_eq!(v["agent_token_not_copied"], true, "{v}");
    assert_eq!(v["token_source"], "none", "{v}");
    let w = v["warnings"].to_string();
    assert!(
        w.contains("own agent token") && w.contains("no token at all"),
        "{w}"
    );
    let agent = read(&env.at("repo-side").join(".leep/agent.json"));
    assert!(!agent.contains("token_file"), "{agent}");
}

#[test]
fn remove_refuses_while_work_exists_only_there() {
    let env = Env::new();
    env.init(&[]);
    env.ok(&env.repo(), &["workspace", "add", "-c", "work"]);
    let ws = env.at("repo-work");
    let refused = |what: &str| {
        let out = env.run(&env.repo(), &["workspace", "remove", ws.to_str().unwrap()]);
        assert_eq!(out.status.code(), Some(1), "{what}");
        let err = text(&out.stderr);
        assert!(ws.exists(), "{what}: still there");
        err
    };

    // An uncommitted change.
    std::fs::write(ws.join("a/one.txt"), "changed\n").unwrap();
    let err = refused("change");
    assert!(err.contains("uncommitted changes: a/one.txt"), "{err}");
    std::fs::write(ws.join("a/one.txt"), "one\n").unwrap();

    // Ignored files, which may exist nowhere else.
    std::fs::write(ws.join(".gitignore"), ".env\nlogs/\n").unwrap();
    env.ok(&ws, &["commit", "-m", "ignore", ".gitignore"]);
    env.ok(&ws, &["land", "--ref", "work"]);
    std::fs::write(ws.join(".env"), "KEY=1\n").unwrap();
    std::fs::create_dir(ws.join("logs")).unwrap();
    std::fs::write(ws.join("logs/x.log"), "x\n").unwrap();
    let err = refused("ignored");
    assert!(
        err.contains("does not track") && err.contains(".env"),
        "{err}"
    );
    assert!(err.contains("logs/x.log"), "{err}");
    std::fs::remove_file(ws.join(".env")).unwrap();
    std::fs::remove_dir_all(ws.join("logs")).unwrap();

    // A commit that has not landed.
    std::fs::write(ws.join("a/one.txt"), "committed\n").unwrap();
    env.ok(&ws, &["commit", "-m", "not landed"]);
    let err = refused("unlanded");
    assert!(err.contains("has not landed on work"), "{err}");
    env.ok(&ws, &["land", "--ref", "work"]);

    // Its branch deleted on the server.
    let head = env.mock.data.lock().unwrap().refs.remove("work").unwrap();
    let err = refused("ref gone");
    assert!(err.contains("no longer exists"), "{err}");
    env.mock
        .data
        .lock()
        .unwrap()
        .refs
        .insert("work".into(), head);

    // Clean and landed: removed, and unlisted.
    let v = env.json(&env.repo(), &["workspace", "remove", ws.to_str().unwrap()]);
    assert!(v["removed"].is_string(), "{v}");
    assert!(!ws.exists());
    assert!(env.beside().is_empty(), "{:?}", env.beside());
    let list = env.json(&env.repo(), &["workspace", "list"]);
    assert_eq!(list["workspaces"].as_array().unwrap().len(), 1, "{list}");
}

#[test]
fn remove_names_untracked_files_outside_a_sparse_copys_prefixes() {
    let env = Env::new();
    env.init(&[]);
    env.ok(
        &env.repo(),
        &["workspace", "add", "-c", "work", "--prefix", "a"],
    );
    let ws = env.at("repo-work");
    std::fs::create_dir_all(ws.join("notes")).unwrap();
    std::fs::write(ws.join("notes/plan.md"), "plan\n").unwrap();
    let out = env.run(&env.repo(), &["workspace", "remove", ws.to_str().unwrap()]);
    assert_eq!(out.status.code(), Some(1));
    let err = text(&out.stderr);
    assert!(
        err.contains("untracked files outside its prefixes, which no commit there could record: notes/plan.md"),
        "{err}"
    );
    assert!(!err.contains("does not track"), "{err}");
    // `leep status` there lists the same file.
    let v = env.json(&ws, &["status"]);
    assert_eq!(
        v["untracked_outside"]["paths"],
        serde_json::json!(["notes/"]),
        "{v}"
    );
}

/// The same where the disk ignores case and the prefix's folder is spelled
/// otherwise: its tracked files are not named as outside, and remove still
/// refuses for the one that is. Does its work only where the disk folds
/// case (macOS, Windows).
#[test]
fn remove_on_a_disk_that_folds_case_names_only_what_is_outside() {
    let env = Env::new();
    env.init(&[]);
    env.ok(
        &env.repo(),
        &["workspace", "add", "-c", "work", "--prefix", "a"],
    );
    let ws = env.at("repo-work");
    if !leep_cli::status::folds_case(&ws) {
        return;
    }
    std::fs::rename(ws.join("a"), ws.join("A-tmp")).unwrap();
    std::fs::rename(ws.join("A-tmp"), ws.join("A")).unwrap();
    std::fs::create_dir_all(ws.join("notes")).unwrap();
    std::fs::write(ws.join("notes/plan.md"), "plan\n").unwrap();
    let out = env.run(&env.repo(), &["workspace", "remove", ws.to_str().unwrap()]);
    assert_eq!(out.status.code(), Some(1));
    let err = text(&out.stderr);
    assert!(
        err.contains("outside its prefixes, which no commit there could record: notes/plan.md"),
        "{err}"
    );
    assert!(!err.to_lowercase().contains("a/one.txt"), "{err}");
}

#[test]
fn remove_with_force_drops_work_but_never_touches_an_unlinked_folder() {
    let env = Env::new();
    env.init(&[]);
    env.ok(&env.repo(), &["workspace", "add", "-c", "w"]);
    let ws = env.at("repo-w");
    std::fs::write(ws.join("a/one.txt"), "changed\n").unwrap();

    // Not linked: the origin, a plain working copy, and one whose link the
    // origin does not confirm. Refused even with --force.
    let plain = env.at("plain");
    std::fs::create_dir(&plain).unwrap();
    env.ok(&plain, &["--server", env.mock.url.as_str(), "init"]);
    let forged = env.at("forged");
    std::fs::create_dir(&forged).unwrap();
    env.ok(&forged, &["--server", env.mock.url.as_str(), "init"]);
    std::fs::write(
        forged.join(".leep/workspace.json"),
        serde_json::to_vec(&serde_json::json!({ "origin": env.repo() })).unwrap(),
    )
    .unwrap();
    for target in [env.repo(), plain.clone(), forged.clone()] {
        let out = env.run(
            &ws,
            &["workspace", "remove", "--force", target.to_str().unwrap()],
        );
        assert_eq!(out.status.code(), Some(1), "{target:?}");
        assert!(
            text(&out.stderr).contains("is not a workspace `leep workspace add` made"),
            "{}",
            text(&out.stderr)
        );
        assert!(target.join(".leep").exists(), "{target:?} untouched");
    }
    // Through a symbolic link to an unlinked folder: resolved, and refused.
    #[cfg(unix)]
    {
        let link = env.at("sneaky");
        std::os::unix::fs::symlink(&forged, &link).unwrap();
        let out = env.run(
            &env.repo(),
            &["workspace", "remove", "--force", link.to_str().unwrap()],
        );
        assert_eq!(out.status.code(), Some(1));
        assert!(forged.join(".leep").exists());
    }
    // Not the folder you are in.
    let out = env.run(&ws, &["workspace", "remove", "--force", "."]);
    assert_eq!(out.status.code(), Some(1));
    assert!(
        text(&out.stderr).contains("cd out of it"),
        "{}",
        text(&out.stderr)
    );

    env.ok(
        &env.repo(),
        &["workspace", "remove", "--force", ws.to_str().unwrap()],
    );
    assert!(!ws.exists());
}

#[test]
fn add_warns_when_the_shell_would_override_the_new_folders_session() {
    let env = Env::new();
    env.init(&[]);
    let out = env
        .cmd(&env.repo(), &["--json", "workspace", "add", "-b", "side"])
        .env("LEEP_AGENT_SESSION", "leep-the-callers-own")
        .env("LEEP_AGENT_ENV", env.home.path().join("other-agent.json"))
        .output()
        .unwrap();
    assert!(out.status.success(), "{}", text(&out.stderr));
    let v: Value = serde_json::from_slice(&out.stdout).unwrap();
    let w = v["warnings"].to_string();
    assert!(w.contains("unset LEEP_AGENT_SESSION"), "{w}");
    assert!(w.contains("LEEP_AGENT_ENV is set"), "{w}");
    assert_ne!(
        v["session"], "leep-the-callers-own",
        "a new key all the same"
    );
}

fn listed(env: &Env) -> usize {
    let list: Value =
        serde_json::from_str(&read(&env.repo().join(".leep/workspaces.json"))).unwrap();
    list["workspaces"].as_array().unwrap().len()
}

/// 1: an edit saved while `remove` waits on the server is not deleted: the
/// folder is checked again once moved out of sight, and put back.
#[test]
fn an_edit_made_while_remove_checks_puts_the_folder_back() {
    let env = Env::new();
    env.init(&[]);
    env.ok(&env.repo(), &["workspace", "add", "-c", "w"]);
    let ws = env.at("repo-w");
    env.mock.data.lock().unwrap().ref_delay = Some(std::time::Duration::from_millis(1500));
    let child = env
        .cmd(&env.repo(), &["workspace", "remove", ws.to_str().unwrap()])
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::piped())
        .spawn()
        .unwrap();
    std::thread::sleep(std::time::Duration::from_millis(700));
    std::fs::write(ws.join("a/one.txt"), "saved late\n").unwrap();
    let out = child.wait_with_output().unwrap();
    env.mock.data.lock().unwrap().ref_delay = None;
    assert_eq!(out.status.code(), Some(1), "{}", text(&out.stderr));
    let err = text(&out.stderr);
    assert!(
        err.contains("files changed while it was being checked: a/one.txt"),
        "{err}"
    );
    assert!(err.contains("it is as it was"), "{err}");
    assert_eq!(read(&ws.join("a/one.txt")), "saved late\n");
    assert_eq!(env.beside(), ["repo-w"], "nothing hidden left beside it");
    assert_eq!(listed(&env), 1);
}

/// 2: a folder that cannot be moved out of sight is never deleted in place.
#[cfg(unix)]
#[test]
fn a_folder_that_cannot_be_moved_is_left_as_it_was() {
    use std::os::unix::fs::PermissionsExt;
    let env = Env::new();
    env.init(&[]);
    env.ok(&env.repo(), &["workspace", "add", "-c", "w"]);
    let ws = env.at("repo-w");
    let top = env.top.path();
    std::fs::set_permissions(top, std::fs::Permissions::from_mode(0o555)).unwrap();
    let out = env.run(
        &env.repo(),
        &["workspace", "remove", "--force", ws.to_str().unwrap()],
    );
    std::fs::set_permissions(top, std::fs::Permissions::from_mode(0o755)).unwrap();
    assert_eq!(out.status.code(), Some(1), "{}", text(&out.stderr));
    let err = text(&out.stderr);
    assert!(err.contains("could not be moved out of sight"), "{err}");
    assert!(err.contains("it is as it was"), "{err}");
    assert_eq!(read(&ws.join("a/one.txt")), "one\n");
    assert!(ws.join(".leep/state.json").exists());
    assert_eq!(listed(&env), 1);
}

/// 3: a working copy inside a workspace is never deleted with it.
#[test]
fn a_nested_working_copy_is_refused_even_with_force() {
    let env = Env::new();
    env.init(&[]);
    env.ok(&env.repo(), &["workspace", "add", "-c", "w"]);
    let ws = env.at("repo-w");
    std::fs::create_dir_all(ws.join("vendor/other/.leep")).unwrap();
    let out = env.run(
        &env.repo(),
        &["workspace", "remove", "--force", ws.to_str().unwrap()],
    );
    assert_eq!(out.status.code(), Some(1));
    let err = text(&out.stderr);
    assert!(
        err.contains("holds another working copy, in vendor/other"),
        "{err}"
    );
    assert!(ws.join("vendor/other/.leep").exists());
    assert_eq!(listed(&env), 1);
}

/// 4: the origin's list changes before anything is deleted, so a busy
/// origin leaves the workspace whole, and a retry then works.
#[test]
fn a_busy_origin_leaves_the_workspace_whole() {
    let env = Env::new();
    env.init(&[]);
    env.ok(&env.repo(), &["workspace", "add", "-c", "w"]);
    let ws = env.at("repo-w");
    let held = std::fs::File::options()
        .read(true)
        .write(true)
        .create(true)
        .truncate(false)
        .open(env.repo().join(".leep/lock"))
        .unwrap();
    held.lock().unwrap();
    let out = env
        .cmd(&env.repo(), &["workspace", "remove", ws.to_str().unwrap()])
        .env("LEEP_LOCK_WAIT", "0")
        .output()
        .unwrap();
    assert_eq!(out.status.code(), Some(1), "{}", text(&out.stderr));
    let err = text(&out.stderr);
    assert!(
        err.contains("its origin's list could not be changed"),
        "{err}"
    );
    assert!(ws.join("a/one.txt").exists());
    assert_eq!(env.beside(), ["repo-w"]);
    assert_eq!(listed(&env), 1);
    drop(held);
    env.ok(&env.repo(), &["workspace", "remove", ws.to_str().unwrap()]);
    assert!(!ws.exists());
    assert_eq!(listed(&env), 0);
}

/// 6: the links are checked again once the lock is held: one undone while
/// `remove` waited for it saves the folder.
#[test]
fn links_are_checked_again_after_the_lock() {
    let env = Env::new();
    env.init(&[]);
    env.ok(&env.repo(), &["workspace", "add", "-c", "w"]);
    let ws = env.at("repo-w");
    let held = std::fs::File::options()
        .read(true)
        .write(true)
        .create(true)
        .truncate(false)
        .open(ws.join(".leep/lock"))
        .unwrap();
    held.lock().unwrap();
    let child = env
        .cmd(
            &env.repo(),
            &["workspace", "remove", "--force", ws.to_str().unwrap()],
        )
        .env("LEEP_LOCK_WAIT", "30")
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::piped())
        .spawn()
        .unwrap();
    std::thread::sleep(std::time::Duration::from_millis(500));
    std::fs::write(
        env.repo().join(".leep/workspaces.json"),
        r#"{"workspaces":[]}"#,
    )
    .unwrap();
    drop(held);
    let out = child.wait_with_output().unwrap();
    assert_eq!(out.status.code(), Some(1), "{}", text(&out.stderr));
    assert!(
        text(&out.stderr).contains("its origin does not list it"),
        "{}",
        text(&out.stderr)
    );
    assert!(ws.join("a/one.txt").exists());
}

/// `workspace remove --force` keeps a copy of the work that exists only
/// there, in the working copy it runs in, before anything goes: edits, new
/// files and small ignored files. What it leaves out is named first. The
/// copy comes back with `leep saved restore N --to DIR`.
#[test]
fn a_forced_remove_keeps_a_copy_that_comes_back_with_to() {
    let env = Env::new();
    env.init(&[]);
    env.ok(&env.repo(), &["workspace", "add", "-c", "w"]);
    let ws = env.at("repo-w");
    std::fs::write(ws.join(".gitignore"), ".env\nlogs/\n").unwrap();
    env.ok(&ws, &["commit", "-m", "ignore", ".gitignore"]);
    env.ok(&ws, &["land", "--ref", "w"]);
    std::fs::write(ws.join("a/one.txt"), "changed\n").unwrap();
    std::fs::write(ws.join("new.txt"), "new\n").unwrap();
    std::fs::write(ws.join(".env"), "KEY=1\n").unwrap();
    std::fs::create_dir(ws.join("logs")).unwrap();
    std::fs::write(ws.join("logs/big.log"), vec![b'x'; 70 * 1024]).unwrap();
    // A name that is not UTF-8, where the file system takes one (APFS
    // refuses it).
    #[cfg(unix)]
    let odd = {
        use std::os::unix::ffi::OsStrExt;
        let odd = std::ffi::OsStr::from_bytes(b"odd-\xff.txt");
        std::fs::write(ws.join(odd), "odd\n").is_ok()
    };
    let out = env.run(
        &env.repo(),
        &[
            "--json",
            "workspace",
            "remove",
            "--force",
            ws.to_str().unwrap(),
        ],
    );
    assert!(out.status.success(), "{}", text(&out.stderr));
    assert!(!ws.exists());
    let err = text(&out.stderr);
    assert!(err.contains("not kept: logs/big.log"), "{err}");
    #[cfg(unix)]
    if odd {
        assert!(err.contains("not UTF-8"), "{err}");
    }
    let v: Value = serde_json::from_slice(&out.stdout).unwrap();
    let n = v["saved"]["entry"].as_u64().unwrap();
    let mut files: Vec<&str> = v["saved"]["files"]
        .as_array()
        .unwrap()
        .iter()
        .map(|f| f.as_str().unwrap())
        .collect();
    files.sort();
    assert_eq!(files, [".env", "a/one.txt", "new.txt"], "{v}");
    assert!(v["saved"]["folder"].is_string(), "{v}");
    assert_eq!(v["own_saved"], 0, "{v}");

    // Not into the working copy: the files belong to another folder.
    let n = n.to_string();
    let out = env.run(&env.repo(), &["saved", "restore", &n]);
    assert_eq!(out.status.code(), Some(1));
    assert!(
        text(&out.stderr).contains("--to DIR"),
        "{}",
        text(&out.stderr)
    );
    // Not into .leep, a folder that is not empty, or one with no parent.
    for (to, says) in [
        (".leep/back", "inside .leep"),
        ("a", "not empty"),
        ("no/such/dir", "does not exist"),
    ] {
        let out = env.run(&env.repo(), &["saved", "restore", &n, "--to", to]);
        assert_eq!(out.status.code(), Some(1), "{to}");
        assert!(
            text(&out.stderr).contains(says),
            "{to}: {}",
            text(&out.stderr)
        );
    }
    let back = env.at("back");
    let v = env.json(
        &env.repo(),
        &["saved", "restore", &n, "--to", back.to_str().unwrap()],
    );
    assert_eq!(v["restored"].as_array().unwrap().len(), 3, "{v}");
    assert_eq!(read(&back.join("a/one.txt")), "changed\n");
    assert_eq!(read(&back.join("new.txt")), "new\n");
    assert_eq!(read(&back.join(".env")), "KEY=1\n");
    // Only some paths, into a new folder.
    let some = env.at("some");
    env.ok(
        &env.repo(),
        &["saved", "restore", &n, "a", "--to", some.to_str().unwrap()],
    );
    assert_eq!(read(&some.join("a/one.txt")), "changed\n");
    assert!(!some.join("new.txt").exists());
}

/// `--no-keep` removes without a copy, and goes only with `--force`; the
/// copies a workspace kept of its own work are counted as they go.
#[test]
fn no_keep_keeps_nothing_and_a_workspaces_own_copies_are_counted() {
    let env = Env::new();
    env.init(&[]);
    let out = env.run(&env.repo(), &["workspace", "remove", "--no-keep", "x"]);
    assert_eq!(out.status.code(), Some(2), "{}", text(&out.stderr));

    env.ok(&env.repo(), &["workspace", "add", "-c", "w"]);
    let ws = env.at("repo-w");
    std::fs::write(ws.join("a/one.txt"), "changed\n").unwrap();
    let v = env.json(
        &env.repo(),
        &[
            "workspace",
            "remove",
            "--force",
            "--no-keep",
            ws.to_str().unwrap(),
        ],
    );
    assert!(v.get("saved").is_none(), "{v}");
    assert!(!env.repo().join(".leep/saved").exists());

    env.ok(&env.repo(), &["workspace", "add", "-c", "v"]);
    let ws = env.at("repo-v");
    std::fs::write(ws.join("a/one.txt"), "changed\n").unwrap();
    // The restore keeps a copy in the workspace itself.
    env.ok(&ws, &["restore", "a/one.txt"]);
    let out = env.run(&env.repo(), &["workspace", "remove", ws.to_str().unwrap()]);
    assert!(out.status.success(), "{}", text(&out.stderr));
    let err = text(&out.stderr);
    assert!(
        err.contains("1 saved copy of its own work, in its .leep/saved, goes with it")
            && err.contains("`leep saved restore N --to DIR` inside it first"),
        "{err}"
    );
}

/// A copy that cannot be written stops the remove before anything goes,
/// and the hint names `--no-keep`.
#[test]
fn a_copy_that_cannot_be_written_stops_the_remove() {
    let env = Env::new();
    env.init(&[]);
    env.ok(&env.repo(), &["workspace", "add", "-c", "w"]);
    let ws = env.at("repo-w");
    std::fs::write(ws.join("a/one.txt"), "changed\n").unwrap();
    std::fs::write(env.repo().join(".leep/saved"), "in the way").unwrap();
    let out = env.run(
        &env.repo(),
        &["workspace", "remove", "--force", ws.to_str().unwrap()],
    );
    assert_eq!(out.status.code(), Some(1));
    let err = text(&out.stderr);
    assert!(err.contains("could not keep a copy"), "{err}");
    assert!(err.contains("--no-keep"), "{err}");
    assert_eq!(read(&ws.join("a/one.txt")), "changed\n");
}

/// A file changed after a forced remove kept its copy, before the folder
/// moved out of sight: the folder is put back, and the error names the
/// file and the copy already kept.
#[cfg(unix)]
#[test]
fn a_file_changed_after_the_copy_puts_the_folder_back() {
    use std::io::{BufRead, BufReader, Write};
    let env = Env::new();
    env.init(&[]);
    env.ok(&env.repo(), &["workspace", "add", "-c", "w"]);
    let ws = env.at("repo-w");
    std::fs::write(ws.join("a/one.txt"), "changed\n").unwrap();
    let mut child = env
        .cmd(
            &env.repo(),
            &["workspace", "remove", "--force", ws.to_str().unwrap()],
        )
        .env("LEEP_DEBUG_WAIT_BEFORE_WRITE", "workspace remove")
        .stdin(std::process::Stdio::piped())
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::piped())
        .spawn()
        .unwrap();
    let mut err = BufReader::new(child.stderr.take().unwrap());
    let mut seen = String::new();
    loop {
        let mut line = String::new();
        assert!(err.read_line(&mut line).unwrap() > 0, "ended: {seen}");
        seen.push_str(&line);
        if line.contains("waiting before writing workspace remove") {
            break;
        }
    }
    std::fs::write(ws.join("a/one.txt"), "changed again, longer\n").unwrap();
    child.stdin.take().unwrap().write_all(b"\n").unwrap();
    let mut rest = String::new();
    std::io::Read::read_to_string(&mut err, &mut rest).unwrap();
    let out = child.wait_with_output().unwrap();
    assert_eq!(out.status.code(), Some(1), "{rest}");
    assert!(
        rest.contains("files changed after leep kept a copy: a/one.txt"),
        "{rest}"
    );
    assert!(rest.contains("Saved copy 1 holds what they were"), "{rest}");
    assert!(rest.contains("run the command again"), "{rest}");
    assert_eq!(read(&ws.join("a/one.txt")), "changed again, longer\n");
    // Run again: kept as it is now, and removed.
    let v = env.json(
        &env.repo(),
        &["workspace", "remove", "--force", ws.to_str().unwrap()],
    );
    assert_eq!(v["saved"]["entry"], 2, "{v}");
    assert!(!ws.exists());
}

/// A folder that leaves the ref it was made for says so in the list, and
/// going onto a ref another folder of the clone is on names that folder;
/// on `main`, where every change starts, only `--json` says it.
#[test]
fn list_names_a_moved_folders_ref_and_switch_names_who_shares_it() {
    let env = Env::new();
    env.init(&[]);
    let repo = leep_cli::paths::canonical(&env.repo()).unwrap();
    let out = env.run(&env.repo(), &["workspace", "add", "-b", "side"]);
    assert!(out.status.success(), "{}", text(&out.stderr));
    assert!(
        !text(&out.stderr).contains("too, so lands"),
        "{}",
        text(&out.stderr)
    );
    let side = leep_cli::paths::canonical(&env.at("repo-side")).unwrap();

    // Onto main beside the origin: no note, but the JSON names it.
    let out = env.run(&side, &["switch", "main"]);
    let err = text(&out.stderr);
    assert!(out.status.success(), "{err}");
    assert!(!err.contains("too, so lands"), "{err}");
    let v = env.json(&side, &["switch", "side"]);
    assert!(v.get("others_on_ref").is_none(), "{v}");
    let v = env.json(&side, &["switch", "main"]);
    assert_eq!(v["others_on_ref"], serde_json::json!([repo]), "{v}");

    let listing = env.ok(&env.repo(), &["workspace", "list"]);
    let row = listing.lines().find(|l| l.contains("repo-side")).unwrap();
    assert!(
        row.contains("main") && row.ends_with("(made for side)"),
        "{listing}"
    );
    let origin_row = listing.lines().find(|l| l.contains("(origin)")).unwrap();
    assert!(!origin_row.contains("made for"), "{listing}");
    let v = env.json(&env.repo(), &["workspace", "list"]);
    assert_eq!(v["workspaces"][1]["made_for"], "side", "{v}");
    assert_eq!(v["workspaces"][0]["made_for"], Value::Null, "{v}");

    // Onto another branch: the note names the folder already there.
    env.ok(&side, &["switch", "side"]);
    let out = env.run(&env.repo(), &["switch", "side"]);
    let err = text(&out.stderr);
    assert!(out.status.success(), "{err}");
    let want = format!("note: workspace {} is on side too", side.display());
    assert!(err.contains(&want), "{err}");

    // Two others on side: the origin and the first folder.
    let out = env.run(
        &env.repo(),
        &["workspace", "add", "../third", "--session", "k2"],
    );
    let err = text(&out.stderr);
    assert!(out.status.success(), "{err}");
    assert!(err.contains("and 1 other are on side too"), "{err}");
}

/// A listed folder whose link names another origin (its path used again
/// by another clone) is not one of this clone's.
#[test]
fn a_listed_folder_of_another_clone_is_not_named() {
    let env = Env::new();
    env.init(&[]);
    env.ok(&env.repo(), &["workspace", "add", "-b", "side"]);
    let side = env.at("repo-side");
    let elsewhere = leep_cli::paths::canonical(env.home.path()).unwrap();
    let link = side.join(".leep/workspace.json");
    let mut v: Value = serde_json::from_str(&read(&link)).unwrap();
    v["origin"] = serde_json::json!(elsewhere);
    std::fs::write(&link, v.to_string()).unwrap();
    let out = env.run(&env.repo(), &["switch", "side"]);
    let err = text(&out.stderr);
    assert!(out.status.success(), "{err}");
    assert!(!err.contains("too, so lands"), "{err}");
    let v = env.json(&env.repo(), &["switch", "main"]);
    assert!(v.get("others_on_ref").is_none(), "{v}");
    let v = env.json(&env.repo(), &["switch", "side"]);
    assert!(v.get("others_on_ref").is_none(), "{v}");
}

/// `-c` from a working copy on a ref other than `main` starts the branch
/// on that ref's work; the output says it is stacked there and how to
/// start from `main` instead. From `main`, or with `--at`, nothing.
#[test]
fn a_branch_made_off_another_ref_says_it_is_stacked() {
    let env = Env::new();
    env.init(&["--ref", "side"]);
    let out = env.run(&env.repo(), &["workspace", "add", "-c", "review/b"]);
    assert!(out.status.success(), "{}", text(&out.stderr));
    let err = text(&out.stderr);
    assert!(
        err.contains(
            "note: review/b starts at this working copy's base, on side, so it is stacked on \
             side; to start from main instead: `leep workspace remove "
        ),
        "{err}"
    );
    assert!(
        err.contains("`leep branch -d review/b`, then `leep workspace add -c review/b --at main`"),
        "{err}"
    );
    let v = env.json(&env.repo(), &["workspace", "add", "-c", "review/c"]);
    assert_eq!(v["stacked_on"], "side", "{v}");
    let v = env.json(
        &env.repo(),
        &["workspace", "add", "-c", "review/d", "--at", "main"],
    );
    assert!(v.get("stacked_on").is_none(), "{v}");
}
