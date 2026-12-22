//! `leep config` and where the author of a new changeset comes from, checked
//! by running the binary with a private home, user config and git config,
//! so the real user's settings never leak in.

mod common;

use std::path::{Path, PathBuf};
use std::process::{Command, Output};

use common::Mock;
use leep_core::FileKind;

struct Home {
    dir: tempfile::TempDir,
}

impl Home {
    fn new() -> Home {
        let h = Home {
            dir: tempfile::tempdir().unwrap(),
        };
        for d in ["home", "xdg", "appdata", "cache"] {
            std::fs::create_dir_all(h.dir.path().join(d)).unwrap();
        }
        h
    }

    fn path(&self, p: &str) -> PathBuf {
        self.dir.path().join(p)
    }

    fn user_config(&self) -> PathBuf {
        self.path("xdg").join("leep").join("config.json")
    }

    /// Point a command at this home and nothing of the caller's: no `LEEP_*`
    /// settings, no global or system git config, login name `login`.
    fn isolate(&self, c: &mut Command) {
        for (k, _) in std::env::vars() {
            if k.starts_with("LEEP_") || k.starts_with("GIT_") {
                c.env_remove(k);
            }
        }
        c.env("HOME", self.path("home"))
            .env("XDG_CONFIG_HOME", self.path("xdg"))
            .env("APPDATA", self.path("appdata"))
            .env("GIT_CONFIG_GLOBAL", self.path("home").join("no-gitconfig"))
            .env("GIT_CONFIG_NOSYSTEM", "1")
            .env("LEEP_CACHE_DIR", self.path("cache"))
            .env("USER", "login")
            .env("LOGNAME", "login")
            .env("USERNAME", "login")
            .env("NO_COLOR", "1");
    }

    fn run_env(&self, dir: &Path, env: &[(&str, &str)], args: &[&str]) -> Output {
        let mut c = Command::new(env!("CARGO_BIN_EXE_leep"));
        self.isolate(&mut c);
        c.current_dir(dir).envs(env.iter().copied()).args(args);
        c.output().unwrap()
    }

    fn ok_env(&self, dir: &Path, env: &[(&str, &str)], args: &[&str]) -> String {
        let out = self.run_env(dir, env, args);
        assert!(
            out.status.success(),
            "{args:?}: {}",
            String::from_utf8_lossy(&out.stderr)
        );
        String::from_utf8_lossy(&out.stdout).into_owned()
    }

    fn ok(&self, dir: &Path, args: &[&str]) -> String {
        self.ok_env(dir, &[], args)
    }

    /// `leep --json config author` as (author, source).
    fn effective(&self, dir: &Path, env: &[(&str, &str)]) -> (String, String) {
        let v: serde_json::Value =
            serde_json::from_str(&self.ok_env(dir, env, &["--json", "config", "author"])).unwrap();
        (
            v["author"].as_str().unwrap_or_default().to_string(),
            v["source"].as_str().unwrap().to_string(),
        )
    }

    fn git(&self, dir: &Path, args: &[&str]) -> bool {
        let mut c = Command::new("git");
        self.isolate(&mut c);
        c.current_dir(dir)
            .args(args)
            .output()
            .is_ok_and(|o| o.status.success())
    }

    /// A working copy with one file, against `mock`.
    fn init(&self, mock: &Mock) -> tempfile::TempDir {
        let wc = tempfile::tempdir().unwrap();
        self.ok(wc.path(), &["--server", &mock.url, "init", "."]);
        wc
    }

    /// Commit a change and return the author it recorded.
    fn commit_author(&self, wc: &Path, n: usize) -> String {
        self.commit_author_env(wc, n, &[])
    }

    fn commit_author_env(&self, wc: &Path, n: usize, env: &[(&str, &str)]) -> String {
        std::fs::write(wc.join("a.txt"), format!("change {n}\n")).unwrap();
        self.ok_env(wc, env, &["commit", "-m", &format!("change {n}")]);
        let v: serde_json::Value =
            serde_json::from_str(&self.ok(wc, &["--json", "show", "@"])).unwrap();
        v["changeset"]["author"].as_str().unwrap().to_string()
    }
}

fn pair(a: &str, s: &str) -> (String, String) {
    (a.to_string(), s.to_string())
}

#[test]
fn config_set_get_unset_round_trip_and_precedence() {
    let home = Home::new();
    let mock = Mock::start();
    mock.seed(None, &[("a.txt", "base\n", FileKind::Regular)], &[]);
    let wc = home.init(&mock);
    let wc = wc.path();

    assert_eq!(home.effective(wc, &[]), pair("login", "login"));

    home.ok(
        wc,
        &["config", "--global", "author", "User <u@example.com>"],
    );
    assert_eq!(
        home.effective(wc, &[]),
        pair("User <u@example.com>", "user")
    );
    let file: serde_json::Value =
        serde_json::from_slice(&std::fs::read(home.user_config()).unwrap()).unwrap();
    assert_eq!(file["author"], "User <u@example.com>");

    home.ok(wc, &["config", "author", "  Repo <r@example.com> "]);
    assert_eq!(
        home.effective(wc, &[]),
        pair("Repo <r@example.com>", "repo")
    );
    let cfg: serde_json::Value =
        serde_json::from_slice(&std::fs::read(wc.join(".leep/config.json")).unwrap()).unwrap();
    assert_eq!(cfg["author"], "Repo <r@example.com>");
    assert_eq!(
        home.ok(wc, &["config", "author"]).trim(),
        "Repo <r@example.com>"
    );
    assert_eq!(
        home.ok(wc, &["config", "--global", "author"]).trim(),
        "User <u@example.com>"
    );
    assert_eq!(home.commit_author(wc, 1), "Repo <r@example.com>");

    let env = [("LEEP_AUTHOR", "Env")];
    assert_eq!(home.effective(wc, &env), pair("Env", "env"));
    assert_eq!(home.commit_author_env(wc, 2, &env), "Env");
    std::fs::write(wc.join("a.txt"), "flag\n").unwrap();
    home.ok_env(wc, &env, &["commit", "-m", "flag", "--author", "Flag"]);
    let v: serde_json::Value =
        serde_json::from_str(&home.ok(wc, &["--json", "show", "@"])).unwrap();
    assert_eq!(v["changeset"]["author"], "Flag");

    home.ok(wc, &["config", "--unset", "author"]);
    assert_eq!(
        home.effective(wc, &[]),
        pair("User <u@example.com>", "user")
    );
    let cfg = std::fs::read_to_string(wc.join(".leep/config.json")).unwrap();
    assert!(!cfg.contains("author"), "{cfg}");
    home.ok(wc, &["config", "--unset", "--global", "author"]);
    assert_eq!(home.effective(wc, &[]), pair("login", "login"));
    // Unsetting again, or with no user config file at all, is fine.
    std::fs::remove_file(home.user_config()).unwrap();
    home.ok(wc, &["config", "--unset", "--global", "author"]);
    assert!(!home.user_config().exists());

    let v: serde_json::Value =
        serde_json::from_str(&home.ok(wc, &["--json", "config", "--global", "author"])).unwrap();
    assert_eq!(v, serde_json::json!({"author": null, "source": null}));
}

#[test]
fn config_rejects_unknown_keys_and_bad_values() {
    let home = Home::new();
    let dir = home.path("home");
    let out = home.run_env(&dir, &[], &["config", "editor", "vi"]);
    assert_eq!(out.status.code(), Some(2));
    let err = String::from_utf8_lossy(&out.stderr);
    assert!(err.contains("editor") && err.contains("author"), "{err}");

    for bad in ["", "  ", "two\nlines"] {
        let out = home.run_env(&dir, &[], &["config", "--global", "author", bad]);
        assert_eq!(out.status.code(), Some(1), "{bad:?}");
    }
    let out = home.run_env(&dir, &[], &["config", "--unset", "author", "x"]);
    assert_eq!(out.status.code(), Some(2));
    // Setting the working copy's author needs a working copy.
    let out = home.run_env(&dir, &[], &["config", "author", "x"]);
    assert_eq!(out.status.code(), Some(1));
    assert!(String::from_utf8_lossy(&out.stderr).contains("not a leep working copy"));
    assert!(!home.user_config().exists());
}

#[test]
fn author_falls_back_to_git_below_the_leep_settings() {
    let home = Home::new();
    let mock = Mock::start();
    mock.seed(None, &[("a.txt", "base\n", FileKind::Regular)], &[]);
    let wc = home.init(&mock);
    let wc = wc.path();
    if !home.git(wc, &["init", "-q"]) {
        let installed = Command::new("git")
            .arg("--version")
            .output()
            .is_ok_and(|o| o.status.success());
        assert!(!installed, "`git init -q` failed, with git installed");
        // On the real stderr: `eprintln!` is captured and the test reads `ok`.
        use std::io::Write;
        let _ = writeln!(
            std::io::stderr().lock(),
            "SKIPPED: git (install git) in author_falls_back_to_git_below_the_leep_settings"
        );
        return;
    }
    assert!(home.git(wc, &["config", "user.name", "Git Name"]));
    assert!(home.git(wc, &["config", "user.email", "git@example.com"]));

    assert_eq!(
        home.effective(wc, &[]),
        pair("Git Name <git@example.com>", "git")
    );
    assert_eq!(home.commit_author(wc, 1), "Git Name <git@example.com>");
    // The `.git` directory itself is never recorded.
    let files = home.ok(wc, &["--json", "status"]);
    assert!(!files.contains(".git/"), "{files}");

    assert!(home.git(wc, &["config", "--unset", "user.email"]));
    assert_eq!(home.effective(wc, &[]), pair("Git Name", "git"));

    // The user config wins over git, the working copy's over both.
    home.ok(wc, &["config", "--global", "author", "User"]);
    assert_eq!(home.effective(wc, &[]), pair("User", "user"));
    home.ok(wc, &["config", "author", "Repo"]);
    assert_eq!(home.effective(wc, &[]), pair("Repo", "repo"));
    assert_eq!(
        home.effective(wc, &[("LEEP_AUTHOR", "Env")]),
        pair("Env", "env")
    );

    // No name in git: the login name, as before.
    home.ok(wc, &["config", "--unset", "author"]);
    home.ok(wc, &["config", "--global", "--unset", "author"]);
    assert!(home.git(wc, &["config", "--unset", "user.name"]));
    assert_eq!(home.effective(wc, &[]), pair("login", "login"));
}

#[test]
fn land_require_ref_levels_and_refusal() {
    let home = Home::new();
    let mock = Mock::start();
    mock.seed(None, &[("a.txt", "base\n", FileKind::Regular)], &[]);
    let dir = home.init(&mock);
    let wc = dir.path();
    let key = "land.require-ref";
    let on = [("LEEP_LAND_REQUIRE_REF", "1")];
    let off = [("LEEP_LAND_REQUIRE_REF", "0")];
    let effective = |env: &[(&str, &str)]| {
        let v: serde_json::Value =
            serde_json::from_str(&home.ok_env(wc, env, &["--json", "config", key])).unwrap();
        v["require_ref"].as_bool().unwrap()
    };
    let refused = |env: &[(&str, &str)]| {
        let out = home.run_env(wc, env, &["land"]);
        let err = String::from_utf8_lossy(&out.stderr).into_owned();
        assert_eq!(out.status.code(), Some(1), "{err}");
        assert!(err.contains("does not name its ref"), "{err}");
        assert!(err.contains("`leep land --ref main`"), "{err}");
        err
    };
    home.commit_author(wc, 1);

    // Off by default; each level wins over the ones below.
    assert!(!effective(&[]) && effective(&on));
    assert!(refused(&on).contains("LEEP_LAND_REQUIRE_REF"));
    home.ok(wc, &["config", "--global", key, "true"]);
    assert!(effective(&[]) && !effective(&off));
    refused(&[]);
    home.ok(wc, &["config", key, "false"]);
    assert!(!effective(&[]) && effective(&on));
    home.ok(wc, &["config", key, "true"]);
    home.ok(wc, &["config", "--global", "--unset", key]);
    assert!(refused(&[]).contains(".leep/config.json"));

    // Not on or off is an error, never off.
    for (env, args) in [
        (&[("LEEP_LAND_REQUIRE_REF", "ture")][..], &["land"][..]),
        (&[][..], &["config", key, "ture"][..]),
    ] {
        assert_eq!(home.run_env(wc, env, args).status.code(), Some(1));
    }

    // With the ref named it lands, and says where in both outputs.
    let out = home.run_env(wc, &on, &["land", "--ref", "main"]);
    assert!(out.status.success());
    let err = String::from_utf8_lossy(&out.stderr);
    assert!(
        err.lines()
            .any(|l| l.starts_with("landing ") && l.ends_with(" on main")),
        "{err}"
    );
    home.commit_author(wc, 2);
    let v: serde_json::Value =
        serde_json::from_str(&home.ok(wc, &["--json", "land", "--ref", "main"])).unwrap();
    assert_eq!(v["target_ref"], "main");
    assert_eq!(v["status"], "landed");
}

#[test]
fn commit_warns_after_a_failed_switch() {
    let home = Home::new();
    let mock = Mock::start();
    mock.seed(None, &[("a.txt", "base\n", FileKind::Regular)], &[]);
    let dir = home.init(&mock);
    let wc = dir.path();
    let commit = |n: &str| {
        std::fs::write(wc.join("a.txt"), n).unwrap();
        let out = home.run_env(wc, &[], &["commit", "-m", "m"]);
        assert!(out.status.success());
        String::from_utf8_lossy(&out.stderr).into_owned()
    };
    let warning = "warning: the last switch, to review/x, failed; committing on main";
    assert!(!commit("1\n").contains("warning"));
    home.ok(wc, &["land"]);
    assert_eq!(
        home.run_env(wc, &[], &["switch", "review/x"]).status.code(),
        Some(4)
    );
    assert_eq!(commit("2\n").lines().filter(|l| *l == warning).count(), 1);
    home.ok(wc, &["land", "--ref", "main"]);
    assert!(!commit("3\n").contains("warning"));
}

/// A token names who is working; the login name is only the machine's
/// account, which every agent sharing it would otherwise commit as. With
/// nothing set on purpose a commit takes the token's name from the server
/// (the mock's is `mock`), and `leep config author`, which asks no server,
/// says the login name gives way to it. Anything set on purpose still wins.
#[test]
fn a_commit_takes_the_tokens_name_before_the_login_name() {
    let home = Home::new();
    let mock = Mock::start();
    mock.seed(None, &[("a.txt", "base\n", FileKind::Regular)], &[]);
    let dir = home.init(&mock);
    let wc = dir.path();
    assert_eq!(home.effective(wc, &[]), pair("login", "login"));
    let out = home.run_env(wc, &[], &["config", "author"]);
    let err = String::from_utf8_lossy(&out.stderr);
    assert!(err.contains("the token's author or name"), "{err}");
    assert_eq!(home.commit_author(wc, 1), "mock");
    assert_eq!(
        home.commit_author_env(wc, 2, &[("LEEP_AUTHOR", "Env")]),
        "Env"
    );
}
