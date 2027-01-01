//! `leep session start` keeps a key it makes before it asks the server, so
//! running it again after a lost answer goes on with the same session
//! instead of starting a second one. A refusal takes the key back out, and
//! `leep session end` forgets a kept key that names no session.

mod common;

use std::path::PathBuf;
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
        // Leep's own answers, so a refusal is known to be the server's.
        mock.data.lock().unwrap().feature_headers = true;
        mock.seed(None, &[("a.txt", "one\n", FileKind::Regular)], &[]);
        let env = Env {
            mock,
            home: tempfile::tempdir().unwrap(),
            top: tempfile::tempdir().unwrap(),
        };
        std::fs::create_dir(env.repo()).unwrap();
        let url = env.mock.url.clone();
        let out = env.run(&["--server", &url, "init"]);
        assert!(out.status.success(), "init: {}", text(&out.stderr));
        env
    }

    fn repo(&self) -> PathBuf {
        self.top.path().join("repo")
    }

    /// `leep ARGS` in the working copy.
    fn run(&self, args: &[&str]) -> Output {
        let mut c = Command::new(env!("CARGO_BIN_EXE_leep"));
        for (k, _) in std::env::vars() {
            if k.starts_with("LEEP_") {
                c.env_remove(k);
            }
        }
        let home = self.home.path();
        c.current_dir(self.repo())
            .env("HOME", home)
            .env("XDG_CONFIG_HOME", home.join("config"))
            .env("APPDATA", home.join("config"))
            .env("LEEP_CACHE_DIR", home.join("cache"))
            .env("NO_COLOR", "1")
            .args(args);
        c.output().unwrap()
    }

    /// The session key the working copy keeps.
    fn kept(&self) -> Option<String> {
        let state = std::fs::read(self.repo().join(".leep").join("state.json")).unwrap();
        let v: serde_json::Value = serde_json::from_slice(&state).unwrap();
        v["session"].as_str().map(str::to_string)
    }

    fn declared(&self) -> Vec<String> {
        self.mock.data.lock().unwrap().declared.clone()
    }
}

#[test]
fn a_start_that_may_have_been_made_goes_on_with_its_key() {
    let env = Env::new();
    env.mock.data.lock().unwrap().lose_session_answers = 1;
    let out = env.run(&["session", "start", "-t", "work"]);
    let err = text(&out.stderr);
    assert_eq!(out.status.code(), Some(3), "{err}");
    let key = env.kept().expect("the key made is kept");
    assert!(err.contains(&format!("its key {key} is kept")), "{err}");
    let out = env.run(&["session", "start", "-t", "work"]);
    let said = text(&out.stdout);
    assert!(out.status.success(), "{}", text(&out.stderr));
    assert!(
        said.contains(&format!("already active, with key {key}")),
        "{said}"
    );
    assert_eq!(env.declared(), vec![key.clone(), key.clone()]);
    assert_eq!(env.kept(), Some(key));
}

#[test]
fn a_refused_start_keeps_no_key() {
    let env = Env::new();
    env.mock.data.lock().unwrap().refuse_sessions = Some(403);
    let out = env.run(&["session", "start", "-t", "work"]);
    let err = text(&out.stderr);
    assert!(!out.status.success(), "{err}");
    assert!(!err.contains("is kept"), "{err}");
    assert_eq!(env.kept(), None);
    assert_eq!(env.declared().len(), 1);
}

#[test]
fn ending_a_kept_key_with_no_session_forgets_it() {
    let env = Env::new();
    // A 5xx may come after the session was written, so the key stays.
    env.mock.data.lock().unwrap().refuse_sessions = Some(500);
    let out = env.run(&["session", "start", "-t", "work"]);
    assert_eq!(out.status.code(), Some(3), "{}", text(&out.stderr));
    let key = env.kept().expect("kept after a 5xx");
    let out = env.run(&["session", "end"]);
    let err = text(&out.stderr);
    assert_eq!(out.status.code(), Some(4), "{err}");
    assert!(err.contains(&format!("no session with key {key}")), "{err}");
    assert!(err.contains("no longer keeps the key"), "{err}");
    assert_eq!(env.kept(), None);
    env.mock.data.lock().unwrap().refuse_sessions = None;
    let out = env.run(&["session", "start", "-t", "work"]);
    assert!(out.status.success(), "{}", text(&out.stderr));
    assert_ne!(env.kept().as_deref(), Some(key.as_str()));
}

/// A 500, or a 503 without `Leep-Refused`, may follow a session written
/// (its database's answer to the COMMIT lost, say), so the key stays and
/// the hint says the server reported an error; a 503 with the header did
/// nothing, so the key goes.
#[test]
fn a_server_error_keeps_the_key_and_a_refusal_does_not() {
    for (code, header, kept) in [
        (500, None, true),
        (503, None, true),
        (503, Some("admission"), false),
    ] {
        let env = Env::new();
        {
            let mut d = env.mock.data.lock().unwrap();
            d.refuse_sessions = Some(code);
            d.refused_header = header;
        }
        let out = env.run(&["session", "start", "-t", "work"]);
        let err = text(&out.stderr);
        assert!(!out.status.success(), "{code} {header:?}: {err}");
        assert_eq!(env.kept().is_some(), kept, "{code} {header:?}: {err}");
        assert_eq!(
            err.contains(
                "the server reported an error, and the session may or may not have been started"
            ),
            kept,
            "{code} {header:?}: {err}"
        );
        assert!(!err.contains("answer was lost"), "{code} {header:?}: {err}");
    }
}
