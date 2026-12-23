//! `LEEP_SERVER` against the server a working copy recorded (ADR 0136):
//! commands that would write refuse before any request, reads warn once on
//! stderr, and `leep config server` moves a working copy on purpose.

mod common;

use std::path::{Path, PathBuf};
use std::process::{Command, Output};

use common::Mock;
use leep_core::FileKind;
use serde_json::Value;

/// The working copy's own server, `ours`, and another, `other`.
struct Env {
    ours: Mock,
    other: Mock,
    home: tempfile::TempDir,
    top: tempfile::TempDir,
}

fn text(b: &[u8]) -> String {
    String::from_utf8_lossy(b).into_owned()
}

impl Env {
    fn new() -> Env {
        let ours = Mock::start();
        ours.seed(None, &[("a.txt", "one\n", FileKind::Regular)], &[]);
        let other = Mock::start();
        other.seed(None, &[("b.txt", "other\n", FileKind::Regular)], &[]);
        let env = Env {
            ours,
            other,
            home: tempfile::tempdir().unwrap(),
            top: tempfile::tempdir().unwrap(),
        };
        std::fs::create_dir(env.repo()).unwrap();
        let url = env.ours.url.clone();
        env.ok(&env.repo(), &["--server", &url, "init"], None);
        env.forget_requests();
        env
    }

    fn repo(&self) -> PathBuf {
        self.top.path().join("repo")
    }

    fn cmd(&self, dir: &Path, args: &[&str], server_env: Option<&str>) -> Command {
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
        if let Some(s) = server_env {
            c.env("LEEP_SERVER", s);
        }
        c
    }

    fn run(&self, dir: &Path, args: &[&str], server_env: Option<&str>) -> Output {
        self.cmd(dir, args, server_env).output().unwrap()
    }

    fn ok(&self, dir: &Path, args: &[&str], server_env: Option<&str>) -> Output {
        let out = self.run(dir, args, server_env);
        assert!(
            out.status.success(),
            "{args:?}: exit {:?}\n{}{}",
            out.status.code(),
            text(&out.stdout),
            text(&out.stderr)
        );
        out
    }

    fn requests(&self, m: &Mock) -> Vec<String> {
        m.data.lock().unwrap().requests.clone()
    }

    fn forget_requests(&self) {
        self.ours.data.lock().unwrap().requests.clear();
        self.other.data.lock().unwrap().requests.clear();
    }

    fn edit(&self) {
        std::fs::write(self.repo().join("a.txt"), "two\n").unwrap();
    }

    fn recorded(&self) -> String {
        let c: Value = serde_json::from_str(
            &std::fs::read_to_string(self.repo().join(".leep/config.json")).unwrap(),
        )
        .unwrap();
        c["server"].as_str().unwrap().to_string()
    }

    fn set_recorded(&self, server: &str) {
        let p = self.repo().join(".leep/config.json");
        let mut c: Value = serde_json::from_str(&std::fs::read_to_string(&p).unwrap()).unwrap();
        c["server"] = Value::from(server);
        std::fs::write(&p, serde_json::to_string_pretty(&c).unwrap()).unwrap();
    }
}

/// The `--json` error object of a failed command.
fn json_error(out: &Output) -> Value {
    let v: Value = serde_json::from_slice(&out.stdout)
        .or_else(|_| serde_json::from_slice(&out.stderr))
        .unwrap_or_else(|_| {
            panic!(
                "no JSON error in\n{}{}",
                text(&out.stdout),
                text(&out.stderr)
            )
        });
    v.get("error").cloned().unwrap_or(v)
}

#[test]
fn a_commit_under_another_leep_server_sends_nothing_anywhere() {
    let env = Env::new();
    env.edit();
    let out = env.run(&env.repo(), &["commit", "-m", "x"], Some(&env.other.url));
    assert_eq!(out.status.code(), Some(1), "{}", text(&out.stderr));
    let err = text(&out.stderr);
    assert!(err.contains(&env.other.url), "{err}");
    assert!(err.contains(&env.ours.url), "{err}");
    assert!(err.contains("--server"), "{err}");
    assert_eq!(env.requests(&env.ours), Vec::<String>::new());
    assert_eq!(env.requests(&env.other), Vec::<String>::new());

    let out = env.run(
        &env.repo(),
        &["--json", "commit", "-m", "x"],
        Some(&env.other.url),
    );
    assert_eq!(json_error(&out)["code"], "server_mismatch");
    assert_eq!(env.requests(&env.other), Vec::<String>::new());
}

#[test]
fn every_writing_command_refuses() {
    let env = Env::new();
    for args in [
        &["land"][..],
        &["switch", "main"],
        &["switch", "-c", "feat/x"],
        &["branch", "feat/y"],
        &["sync"],
        &["checkout", "main"],
        &["restore", "a.txt"],
        &["undo"],
    ] {
        let out = env.run(&env.repo(), args, Some(&env.other.url));
        assert_eq!(
            out.status.code(),
            Some(1),
            "{args:?}: {}",
            text(&out.stderr)
        );
        assert!(
            text(&out.stderr).contains("nothing was sent"),
            "{args:?}: {}",
            text(&out.stderr)
        );
    }
    assert_eq!(env.requests(&env.ours), Vec::<String>::new());
    assert_eq!(env.requests(&env.other), Vec::<String>::new());
}

#[test]
fn an_explicit_server_flag_is_meant() {
    let env = Env::new();
    env.edit();
    // --server wins over LEEP_SERVER and is not second-guessed.
    env.ok(
        &env.repo(),
        &["--server", &env.ours.url, "commit", "-m", "x"],
        Some(&env.other.url),
    );
    assert!(!env.requests(&env.ours).is_empty());
    assert_eq!(env.requests(&env.other), Vec::<String>::new());
}

#[test]
fn the_same_server_written_differently_is_not_a_mismatch() {
    let env = Env::new();
    env.edit();
    let slash = format!("{}/", env.ours.url);
    let out = env.ok(&env.repo(), &["commit", "-m", "x"], Some(&slash));
    assert!(
        !text(&out.stderr).contains("warning: LEEP_SERVER"),
        "{}",
        text(&out.stderr)
    );
    assert!(!env.requests(&env.ours).is_empty());
}

#[test]
fn a_read_warns_once_and_changes_nothing_else() {
    let env = Env::new();
    for json in [false, true] {
        let args: &[&str] = if json {
            &["--json", "status"]
        } else {
            &["status"]
        };
        // What the same read printed before: it reads from LEEP_SERVER.
        let mut meant = vec!["--server", env.other.url.as_str()];
        meant.extend_from_slice(args);
        let before = env.ok(&env.repo(), &meant, None);
        assert!(!text(&before.stderr).contains("warning: LEEP_SERVER"));
        let mismatched = env.run(&env.repo(), args, Some(&env.other.url));
        assert_eq!(before.status.code(), mismatched.status.code());
        assert_eq!(text(&before.stdout), text(&mismatched.stdout));
        let plain = env.run(&env.repo(), args, None);
        let err = text(&mismatched.stderr);
        assert_eq!(err.matches("warning: LEEP_SERVER").count(), 1, "{err}");
        assert!(
            err.contains(&env.ours.url) && err.contains(&env.other.url),
            "{err}"
        );
        assert!(!text(&plain.stderr).contains("warning: LEEP_SERVER"));
        if json {
            let _: Value = serde_json::from_slice(&mismatched.stdout).unwrap();
        }
    }
    // A read that asks the server reads from LEEP_SERVER, as before.
    env.forget_requests();
    let out = env.run(&env.repo(), &["--json", "refs"], Some(&env.other.url));
    assert!(out.status.success(), "{}", text(&out.stderr));
    let refs: Value = serde_json::from_slice(&out.stdout).unwrap();
    let theirs = env.other.data.lock().unwrap().refs["main"].to_string();
    assert_eq!(refs["refs"]["main"], theirs.as_str(), "{refs}");
    assert_eq!(text(&out.stderr).matches("warning: LEEP_SERVER").count(), 1);
    assert_eq!(env.requests(&env.ours), Vec::<String>::new());
    assert!(!env.requests(&env.other).is_empty());
}

#[test]
fn https_for_a_recorded_http_matches_but_not_the_reverse() {
    let env = Env::new();
    // The upgraded address is the same server: no refusal, no warning (the
    // mock speaks no TLS, so the request itself fails).
    let https = env.ours.url.replacen("http://", "https://", 1);
    env.edit();
    let out = env.run(&env.repo(), &["commit", "-m", "x"], Some(&https));
    let err = text(&out.stderr);
    assert!(!err.contains("warning: LEEP_SERVER"), "{err}");
    assert!(!err.contains("nothing was sent"), "{err}");
    assert!(err.contains(&format!("cannot reach {https}")), "{err}");

    // Recorded https, LEEP_SERVER http: that would go out in the clear.
    env.set_recorded(&https);
    env.forget_requests();
    let out = env.run(&env.repo(), &["commit", "-m", "x"], Some(&env.ours.url));
    assert_eq!(out.status.code(), Some(1), "{}", text(&out.stderr));
    assert!(text(&out.stderr).contains("nothing was sent"));
    assert_eq!(env.requests(&env.ours), Vec::<String>::new());
}

#[test]
fn credentials_in_either_address_are_never_shown() {
    let env = Env::new();
    let with = |u: &str| u.replacen("http://", "http://alice:hunter2@", 1);
    env.set_recorded(&with(&env.ours.url));
    env.edit();
    for args in [
        &["commit", "-m", "x"][..],
        &["status"],
        &["--json", "commit", "-m", "x"],
    ] {
        let out = env.run(&env.repo(), args, Some(&with(&env.other.url)));
        let all = format!("{}{}", text(&out.stdout), text(&out.stderr));
        assert!(all.contains("LEEP_SERVER"), "{args:?}: {all}");
        assert!(!all.contains("hunter2"), "{args:?}: {all}");
    }
}

#[test]
fn workspace_add_and_remove_refuse() {
    let env = Env::new();
    let before: Vec<_> = std::fs::read_dir(env.top.path()).unwrap().collect();
    let out = env.run(
        &env.repo(),
        &["workspace", "add", "-c", "feat/x"],
        Some(&env.other.url),
    );
    assert_eq!(out.status.code(), Some(1), "{}", text(&out.stderr));
    assert_eq!(
        std::fs::read_dir(env.top.path()).unwrap().count(),
        before.len()
    );

    // A workspace made under the right server records it, and its removal
    // under the wrong one refuses.
    let out = env.ok(
        &env.repo(),
        &["--json", "workspace", "add", "-c", "feat/y"],
        None,
    );
    let v: Value = serde_json::from_slice(&out.stdout).unwrap();
    let path = v["path"].as_str().unwrap().to_string();
    let ws: Value = serde_json::from_str(
        &std::fs::read_to_string(Path::new(&path).join(".leep/config.json")).unwrap(),
    )
    .unwrap();
    assert_eq!(ws["server"], env.ours.url.as_str());
    let out = env.run(
        &env.repo(),
        &["workspace", "remove", &path],
        Some(&env.other.url),
    );
    assert_eq!(out.status.code(), Some(1), "{}", text(&out.stderr));
    assert!(Path::new(&path).exists());
    assert_eq!(env.requests(&env.other), Vec::<String>::new());
}

#[test]
fn config_server_moves_a_working_copy_that_the_new_address_knows() {
    let env = Env::new();
    // The new address has nothing of this working copy: refused, unchanged.
    let out = env.run(&env.repo(), &["config", "server", &env.other.url], None);
    assert!(!out.status.success(), "{}", text(&out.stdout));
    assert!(text(&out.stderr).contains("base"), "{}", text(&out.stderr));
    assert_eq!(env.recorded(), env.ours.url);

    // The same server at a new address: confirmed by the base changeset.
    let snapshot = env.ours.data.lock().unwrap().changesets.clone();
    env.other.data.lock().unwrap().changesets.extend(snapshot);
    let out = env.ok(
        &env.repo(),
        &["--json", "config", "server", &env.other.url],
        None,
    );
    let v: Value = serde_json::from_slice(&out.stdout).unwrap();
    assert_eq!(v["server"], env.other.url.as_str());
    assert_eq!(v["previous"], env.ours.url.as_str());
    assert!(v["confirmed_base"].is_string());
    assert_eq!(env.recorded(), env.other.url);

    // Now LEEP_SERVER naming it is no mismatch.
    env.forget_requests();
    let out = env.ok(&env.repo(), &["status"], Some(&env.other.url));
    assert!(!text(&out.stderr).contains("warning: LEEP_SERVER"));

    // Shown without a value, and refused as a global setting.
    let out = env.ok(&env.repo(), &["config", "server"], None);
    assert!(text(&out.stdout).contains(&env.other.url));
    let out = env.run(
        &env.repo(),
        &["config", "--global", "server", &env.ours.url],
        None,
    );
    assert!(!out.status.success());
}

#[test]
fn config_server_refuses_without_a_base() {
    let empty = Mock::start();
    let env = Env::new();
    let dir = env.top.path().join("fresh");
    std::fs::create_dir(&dir).unwrap();
    env.ok(&dir, &["--server", &empty.url, "init"], None);
    let out = env.run(&dir, &["config", "server", &env.other.url], None);
    assert!(!out.status.success(), "{}", text(&out.stdout));
    assert!(text(&out.stderr).contains("base"), "{}", text(&out.stderr));
}

#[test]
fn whoami_says_when_leep_server_is_not_the_working_copys() {
    let env = Env::new();
    let out = env.ok(&env.repo(), &["--json", "whoami"], Some(&env.other.url));
    let v: Value = serde_json::from_slice(&out.stdout).unwrap();
    assert_eq!(v["local"]["server_mismatch"], true, "{v}");
    assert_eq!(v["local"]["recorded_server"], env.ours.url.as_str());
    let out = env.ok(&env.repo(), &["--json", "whoami"], None);
    let v: Value = serde_json::from_slice(&out.stdout).unwrap();
    assert_eq!(v["local"]["server_mismatch"], false, "{v}");
}
