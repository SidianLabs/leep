//! Which credentials go to which server (ADR 0139), through the real
//! binary: a working copy's token, the agent token, `LEEP_TOKEN` and
//! `LEEP_EXTRA_HEADERS` reach only the server each belongs to, `--token`
//! goes wherever the command goes, and what is held back is said once.
//! Every token here is made up.

mod common;

use std::path::{Path, PathBuf};
use std::process::{Command, Output};

use common::{Mock, Tokens, GATE_HEADER};
use leep_core::FileKind;
use serde_json::Value;

const ENV_TOKEN: &str = "made-up-env-token";
const FOLDER_TOKEN: &str = "made-up-folder-token";
const AGENT_TOKEN: &str = "made-up-agent-token";
const FLAG_TOKEN: &str = "made-up-flag-token";
const HEADERS: &str = "x-made-up-gate: made-up-gate-value";
const SAVED_OURS: &str = "made-up-saved-ours";
const SAVED_OTHER: &str = "made-up-saved-other";
const LOGIN_TOKEN: &str = "made-up-login-token";

/// What reached a server: one entry per request.
#[derive(Debug, PartialEq, Eq)]
struct Seen {
    auth: Option<String>,
    gate: bool,
}

fn bearer(t: &str) -> Option<String> {
    Some(format!("Bearer {t}"))
}

fn text(b: &[u8]) -> String {
    String::from_utf8_lossy(b).into_owned()
}

/// A working copy of `ours`, and `other`, a server it does not come from.
struct Env {
    ours: Mock,
    other: Mock,
    home: tempfile::TempDir,
    top: tempfile::TempDir,
}

impl Env {
    fn new() -> Env {
        let ours = Mock::start();
        ours.seed(None, &[("a.txt", "one\n", FileKind::Regular)], &[]);
        let other = Mock::start();
        other.seed(None, &[("b.txt", "other\n", FileKind::Regular)], &[]);
        Env::with(ours, other)
    }

    fn with(ours: Mock, other: Mock) -> Env {
        let env = Env {
            ours,
            other,
            home: tempfile::tempdir().unwrap(),
            top: tempfile::tempdir().unwrap(),
        };
        std::fs::create_dir(env.repo()).unwrap();
        let url = env.ours.url.clone();
        env.ok(&env.repo(), &["--server", &url, "init"], &[]);
        env.forget();
        env
    }

    fn repo(&self) -> PathBuf {
        self.top.path().join("repo")
    }

    fn cmd(&self, dir: &Path, args: &[&str], vars: &[(&str, &str)]) -> Command {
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
            .envs(vars.iter().copied())
            .args(args);
        c
    }

    fn run(&self, dir: &Path, args: &[&str], vars: &[(&str, &str)]) -> Output {
        self.cmd(dir, args, vars).output().unwrap()
    }

    fn ok(&self, dir: &Path, args: &[&str], vars: &[(&str, &str)]) -> Output {
        let out = self.run(dir, args, vars);
        assert!(
            out.status.success(),
            "{args:?}: exit {:?}\n{}{}",
            out.status.code(),
            text(&out.stdout),
            text(&out.stderr)
        );
        out
    }

    fn forget(&self) {
        for m in [&self.ours, &self.other] {
            let mut d = m.data.lock().unwrap();
            d.requests.clear();
            d.authorizations.clear();
            d.gate_headers.clear();
        }
    }

    /// What each request to `m` carried.
    fn seen(&self, m: &Mock) -> Vec<Seen> {
        let d = m.data.lock().unwrap();
        d.authorizations
            .iter()
            .zip(&d.gate_headers)
            .map(|(a, g)| Seen {
                auth: a.clone(),
                gate: *g,
            })
            .collect()
    }

    /// Every request to `m` carried this.
    fn all(&self, m: &Mock, auth: Option<String>, gate: bool) {
        let seen = self.seen(m);
        assert!(!seen.is_empty(), "no request reached the server");
        for s in &seen {
            assert_eq!(
                s,
                &Seen {
                    auth: auth.clone(),
                    gate
                },
                "{seen:?}"
            );
        }
    }

    fn set_config_token(&self, token: &str) {
        let p = self.repo().join(".leep/config.json");
        let mut c: Value = serde_json::from_str(&std::fs::read_to_string(&p).unwrap()).unwrap();
        c["token"] = Value::from(token);
        std::fs::write(&p, serde_json::to_string_pretty(&c).unwrap()).unwrap();
    }

    fn set_recorded(&self, server: &str) {
        let p = self.repo().join(".leep/config.json");
        let mut c: Value = serde_json::from_str(&std::fs::read_to_string(&p).unwrap()).unwrap();
        c["server"] = Value::from(server);
        std::fs::write(&p, serde_json::to_string_pretty(&c).unwrap()).unwrap();
    }

    /// Keep `AGENT_TOKEN` as the agent token of the working copy, with the
    /// server `leep env set` records, then `token_server` as given.
    fn set_agent_token(&self, token_server: Option<&str>) {
        use std::io::Write;
        let mut c = self.cmd(&self.repo(), &["env", "set", "--token-stdin"], &[]);
        c.stdin(std::process::Stdio::piped())
            .stdout(std::process::Stdio::piped())
            .stderr(std::process::Stdio::piped());
        let mut child = c.spawn().unwrap();
        child
            .stdin
            .take()
            .unwrap()
            .write_all(AGENT_TOKEN.as_bytes())
            .unwrap();
        let out = child.wait_with_output().unwrap();
        assert!(out.status.success(), "{}", text(&out.stderr));
        let p = self.repo().join(".leep/agent.json");
        let mut a: Value = serde_json::from_str(&std::fs::read_to_string(&p).unwrap()).unwrap();
        assert_eq!(
            a["token_server"],
            self.ours.url.as_str(),
            "env set records it"
        );
        match token_server {
            Some(s) => a["token_server"] = Value::from(s),
            None => {
                a.as_object_mut().unwrap().remove("token_server");
            }
        }
        std::fs::write(&p, serde_json::to_string_pretty(&a).unwrap()).unwrap();
    }

    /// Save a login for each of `ours` and `other`, as `leep auth login`
    /// keeps them (owner-only).
    fn save_logins(&self) {
        let dir = self.home.path().join("config").join("leep");
        std::fs::create_dir_all(&dir).unwrap();
        let hosts = serde_json::json!({"hosts": {
            self.ours.url.clone(): {"token": SAVED_OURS},
            self.other.url.clone(): {"token": SAVED_OTHER},
        }});
        let p = dir.join("hosts.json");
        std::fs::write(&p, serde_json::to_vec_pretty(&hosts).unwrap()).unwrap();
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            std::fs::set_permissions(&p, std::fs::Permissions::from_mode(0o600)).unwrap();
        }
    }

    /// Whether any request to `m` carried the gateway header.
    fn gate_seen(&self, m: &Mock) -> bool {
        self.seen(m).iter().any(|s| s.gate)
    }

    fn held_lines(out: &Output) -> Vec<String> {
        text(&out.stderr)
            .lines()
            .filter(|l| l.starts_with("leep: not sending"))
            .map(str::to_string)
            .collect()
    }
}

/// Every credential set: the folder's token, `LEEP_TOKEN`, the headers.
fn every(env: &Env) -> Vec<(&'static str, &'static str)> {
    env.set_config_token(FOLDER_TOKEN);
    vec![("LEEP_TOKEN", ENV_TOKEN), ("LEEP_EXTRA_HEADERS", HEADERS)]
}

#[test]
fn the_folders_own_server_gets_its_credentials_as_before() {
    let env = Env::new();
    let vars = every(&env);
    let out = env.ok(&env.repo(), &["refs"], &vars);
    assert!(Env::held_lines(&out).is_empty(), "{}", text(&out.stderr));
    env.all(&env.ours, bearer(ENV_TOKEN), true);
    // Without LEEP_TOKEN, the folder's token.
    env.forget();
    let out = env.ok(&env.repo(), &["refs"], &[("LEEP_EXTRA_HEADERS", HEADERS)]);
    assert!(Env::held_lines(&out).is_empty());
    env.all(&env.ours, bearer(FOLDER_TOKEN), true);
}

#[test]
fn another_server_named_with_server_gets_none_of_them_and_it_is_said_once() {
    let env = Env::new();
    let vars = every(&env);
    env.set_agent_token(None);
    let other = env.other.url.clone();
    let out = env.ok(&env.repo(), &["--server", &other, "refs"], &vars);
    env.all(&env.other, None, false);
    assert!(env.seen(&env.ours).is_empty());
    let lines = Env::held_lines(&out);
    assert_eq!(lines.len(), 1, "{}", text(&out.stderr));
    let l = &lines[0];
    for kind in [
        "LEEP_TOKEN",
        "the agent token",
        "this folder's token",
        "LEEP_EXTRA_HEADERS",
    ] {
        assert!(l.contains(kind), "{l}");
    }
    assert!(l.contains(&other) && l.contains(&env.ours.url), "{l}");
    for secret in [
        ENV_TOKEN,
        FOLDER_TOKEN,
        AGENT_TOKEN,
        "made-up-gate",
        GATE_HEADER,
    ] {
        assert!(!text(&out.stderr).contains(secret), "{}", text(&out.stderr));
        assert!(!text(&out.stdout).contains(secret));
    }
}

#[test]
fn a_typed_token_goes_to_the_server_named() {
    let env = Env::new();
    let vars = every(&env);
    let other = env.other.url.clone();
    let out = env.ok(
        &env.repo(),
        &["--server", &other, "--token", FLAG_TOKEN, "refs"],
        &vars,
    );
    env.all(&env.other, bearer(FLAG_TOKEN), false);
    // Only the headers, which went with any token before, are named.
    let lines = Env::held_lines(&out);
    assert_eq!(lines.len(), 1);
    assert!(
        lines[0].contains("not sending LEEP_EXTRA_HEADERS to"),
        "{}",
        lines[0]
    );
}

#[test]
fn leep_server_owns_the_token_and_headers_set_with_it() {
    let env = Env::new();
    let mut vars = every(&env);
    let other = env.other.url.clone();
    vars.push(("LEEP_SERVER", &other));
    // A read from LEEP_SERVER (warned about, ADR 0136): its own LEEP_TOKEN
    // and headers go, the folder's token does not.
    let out = env.ok(&env.repo(), &["refs"], &vars);
    env.all(&env.other, bearer(ENV_TOKEN), true);
    assert!(Env::held_lines(&out).is_empty(), "{}", text(&out.stderr));
    // The folder's own server, named with --server, gets the folder's token
    // but not what was set with LEEP_SERVER.
    env.forget();
    let ours = env.ours.url.clone();
    let out = env.ok(&env.repo(), &["--server", &ours, "refs"], &vars);
    env.all(&env.ours, bearer(FOLDER_TOKEN), false);
    let lines = Env::held_lines(&out);
    assert_eq!(lines.len(), 1);
    assert!(
        lines[0].contains("LEEP_TOKEN and LEEP_EXTRA_HEADERS are for")
            && lines[0].contains("(LEEP_SERVER)"),
        "{}",
        lines[0]
    );
}

#[test]
fn what_belongs_to_an_https_address_never_goes_over_http() {
    let env = Env::new();
    let vars = every(&env);
    env.set_agent_token(None);
    // The folder records the https form of the address; the server named
    // is the plain http one, where everything would go in the clear, on the
    // very first request.
    let http = env.ours.url.clone();
    env.set_recorded(&http.replacen("http://", "https://", 1));
    let out = env.ok(&env.repo(), &["--server", &http, "refs"], &vars);
    env.all(&env.ours, None, false);
    let lines = Env::held_lines(&out);
    assert_eq!(lines.len(), 1, "{}", text(&out.stderr));
    for kind in [
        "LEEP_TOKEN",
        "the agent token",
        "this folder's token",
        "LEEP_EXTRA_HEADERS",
    ] {
        assert!(lines[0].contains(kind), "{}", lines[0]);
    }
}

#[test]
fn an_agent_token_recorded_for_another_server_stays_home() {
    let env = Env::new();
    let other = env.other.url.clone();
    env.set_agent_token(Some(&other));
    // The folder's own server: the agent token is for another, so the
    // next source, none here, is used.
    let out = env.ok(&env.repo(), &["refs"], &[]);
    env.all(&env.ours, None, false);
    assert!(Env::held_lines(&out)[0].contains("the agent token is for"));
    // The server it records gets it.
    env.forget();
    env.ok(&env.repo(), &["--server", &other, "refs"], &[]);
    env.all(&env.other, bearer(AGENT_TOKEN), false);
}

#[test]
fn inside_a_folder_an_agent_token_that_records_no_server_still_goes_home() {
    let env = Env::new();
    env.set_agent_token(None);
    let out = env.ok(&env.repo(), &["refs"], &[]);
    env.all(&env.ours, bearer(AGENT_TOKEN), false);
    assert!(Env::held_lines(&out).is_empty());
}

#[test]
fn a_401_names_what_was_held_back() {
    let other = Mock::start_with_auth(Tokens {
        write: "made-up-write",
        read: "made-up-read",
    });
    let ours = Mock::start();
    ours.seed(None, &[("a.txt", "one\n", FileKind::Regular)], &[]);
    let env = Env::with(ours, other);
    let vars = every(&env);
    let url = env.other.url.clone();
    let out = env.run(&env.repo(), &["--json", "--server", &url, "refs"], &vars);
    assert!(!out.status.success());
    let doc: Value = serde_json::from_slice(&out.stdout).unwrap();
    assert_eq!(
        doc["error"]["held_back"],
        serde_json::json!(["env_token", "folder_token", "extra_headers"]),
        "{doc}"
    );
    let hint = doc["error"]["hint"].as_str().unwrap();
    assert!(
        hint.contains("LEEP_TOKEN, this folder's token and LEEP_EXTRA_HEADERS were held back"),
        "{hint}"
    );
    assert_eq!(Env::held_lines(&out).len(), 1);
}

#[test]
fn clone_sends_leep_token_to_the_address_typed_unless_leep_server_names_another() {
    let env = Env::new();
    let url = env.ours.url.clone();
    let dir = env.top.path();
    let vars = [("LEEP_TOKEN", ENV_TOKEN), ("LEEP_EXTRA_HEADERS", HEADERS)];
    let out = env.ok(dir, &["clone", &url, "c1"], &vars);
    env.all(&env.ours, bearer(ENV_TOKEN), true);
    assert!(Env::held_lines(&out).is_empty());
    env.forget();
    let other = env.other.url.clone();
    let mut vars = vars.to_vec();
    vars.push(("LEEP_SERVER", &other));
    let out = env.ok(dir, &["clone", &url, "c2"], &vars);
    env.all(&env.ours, None, false);
    let lines = Env::held_lines(&out);
    assert_eq!(lines.len(), 1);
    assert!(lines[0].contains("(LEEP_SERVER)"), "{}", lines[0]);
}

#[test]
fn init_and_clone_hold_back_an_agent_token_that_records_no_server() {
    let env = Env::new();
    env.set_agent_token(None);
    let agent_file = env.repo().join(".leep/agent.json");
    let url = env.ours.url.clone();
    let vars = [("LEEP_AGENT_ENV", agent_file.to_str().unwrap())];
    let dir = env.top.path();
    let out = env.ok(dir, &["clone", &url, "c1"], &vars);
    env.all(&env.ours, None, false);
    let lines = Env::held_lines(&out);
    assert_eq!(lines.len(), 1);
    assert!(
        lines[0].contains("the agent token records no server"),
        "{}",
        lines[0]
    );
    // Recorded for this server, it goes.
    env.set_agent_token(Some(&url));
    env.forget();
    let new = dir.join("i1");
    std::fs::create_dir(&new).unwrap();
    env.ok(&new, &["--server", &url, "init"], &vars);
    env.all(&env.ours, bearer(AGENT_TOKEN), false);
}

#[test]
fn auth_status_sends_the_headers_only_to_the_server_they_belong_to() {
    // `other` sits behind a gateway that refuses its saved token.
    let other = Mock::start_with_auth(Tokens {
        write: "made-up-write",
        read: "made-up-read",
    });
    let ours = Mock::start();
    ours.seed(None, &[("a.txt", "one\n", FileKind::Regular)], &[]);
    let env = Env::with(ours, other);
    env.save_logins();
    let (a, b) = (env.ours.url.clone(), env.other.url.clone());
    let outside = env.top.path().to_path_buf();
    let headers = ("LEEP_EXTRA_HEADERS", HEADERS);
    let status = |dir: &Path, args: &[&str], vars: &[(&str, &str)]| {
        env.forget();
        let out = env.run(dir, args, vars);
        let lines = Env::held_lines(&out);
        assert!(lines.len() <= 1, "said more than once: {lines:?}");
        (out, lines)
    };
    // Outside a folder, nothing named: neither gets them, said once for both.
    let (out, lines) = status(&outside, &["auth", "status"], &[headers]);
    assert!(!env.gate_seen(&env.ours) && !env.gate_seen(&env.other));
    assert!(!env.seen(&env.ours).is_empty() && !env.seen(&env.other).is_empty());
    assert_eq!(lines.len(), 1, "{}", text(&out.stderr));
    assert!(
        lines[0].contains(&a) && lines[0].contains(&b) && lines[0].contains("for no server named"),
        "{}",
        lines[0]
    );
    // The login refused there says the headers were not sent.
    let refused = |out: &std::process::Output| {
        let shown = text(&out.stdout);
        let line = shown.lines().find(|l| l.contains(&b)).unwrap_or_default();
        line.split_once("LEEP_EXTRA_HEADERS was not sent here: ")
            .map(|(_, why)| why.to_string())
            .unwrap_or_else(|| panic!("{shown}"))
    };
    assert_eq!(
        refused(&out),
        "they are for no server named here (set LEEP_SERVER to the server they are for)"
    );
    // --server names one: only that one gets them.
    let (out, lines) = status(&outside, &["--server", &a, "auth", "status"], &[headers]);
    assert!(env.gate_seen(&env.ours) && !env.gate_seen(&env.other));
    assert!(lines[0].contains("(the server named)"), "{lines:?}");
    assert_eq!(
        refused(&out),
        format!("they are for {a} (the server named)")
    );
    // LEEP_SERVER names one: the same.
    let (_, lines) = status(
        &outside,
        &["auth", "status"],
        &[headers, ("LEEP_SERVER", &b)],
    );
    assert!(!env.gate_seen(&env.ours) && env.gate_seen(&env.other));
    assert!(lines[0].contains("(LEEP_SERVER)"), "{lines:?}");
    let (out, _) = status(
        &outside,
        &["auth", "status"],
        &[headers, ("LEEP_SERVER", &a)],
    );
    assert_eq!(refused(&out), format!("they are for {a} (LEEP_SERVER)"));
    // Inside a folder of `ours`: they are its.
    let (out, lines) = status(&env.repo(), &["auth", "status"], &[headers]);
    assert!(env.gate_seen(&env.ours) && !env.gate_seen(&env.other));
    assert!(lines[0].contains("(this folder's server)"), "{lines:?}");
    assert_eq!(
        refused(&out),
        format!("they are for {a} (this folder's server)")
    );
    // Each saved login's own token goes to its own server only.
    for s in env.seen(&env.ours) {
        assert_ne!(s.auth, bearer(SAVED_OTHER));
    }
    for s in env.seen(&env.other) {
        assert_ne!(s.auth, bearer(SAVED_OURS));
    }
}

#[test]
fn auth_login_to_another_server_holds_back_the_folders_headers_and_says_so() {
    let env = Env::new();
    let b = env.other.url.clone();
    let vars = [("LEEP_EXTRA_HEADERS", HEADERS)];
    let mut c = env.cmd(
        &env.repo(),
        &["--server", &b, "auth", "login", "--with-token"],
        &vars,
    );
    c.stdin(std::process::Stdio::piped())
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::piped());
    let mut child = c.spawn().unwrap();
    {
        use std::io::Write;
        let mut pipe = child.stdin.take().unwrap();
        pipe.write_all(LOGIN_TOKEN.as_bytes()).unwrap();
    }
    let out = child.wait_with_output().unwrap();
    assert!(out.status.success(), "{}", text(&out.stderr));
    env.all(&env.other, bearer(LOGIN_TOKEN), false);
    let lines = Env::held_lines(&out);
    assert_eq!(lines.len(), 1, "{}", text(&out.stderr));
    assert!(
        lines[0].contains("not sending LEEP_EXTRA_HEADERS to")
            && lines[0].contains("(this folder's server)"),
        "{}",
        lines[0]
    );
    assert!(!text(&out.stderr).contains("made-up"));
}

#[test]
fn a_refused_login_names_the_headers_it_held_back() {
    let other = Mock::start_with_auth(Tokens {
        write: "made-up-write",
        read: "made-up-read",
    });
    let ours = Mock::start();
    ours.seed(None, &[("a.txt", "one\n", FileKind::Regular)], &[]);
    let env = Env::with(ours, other);
    let b = env.other.url.clone();
    let vars = [("LEEP_EXTRA_HEADERS", HEADERS)];
    let mut c = env.cmd(
        &env.repo(),
        &["--json", "--server", &b, "auth", "login", "--with-token"],
        &vars,
    );
    c.stdin(std::process::Stdio::piped())
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::piped());
    let mut child = c.spawn().unwrap();
    {
        use std::io::Write;
        let mut pipe = child.stdin.take().unwrap();
        pipe.write_all(LOGIN_TOKEN.as_bytes()).unwrap();
    }
    let out = child.wait_with_output().unwrap();
    assert!(!out.status.success());
    let doc: Value = serde_json::from_slice(&out.stdout).unwrap();
    assert_eq!(
        doc["error"]["held_back"],
        serde_json::json!(["extra_headers"]),
        "{doc}"
    );
    let hint = doc["error"]["hint"].as_str().unwrap();
    assert!(
        hint.contains("LEEP_EXTRA_HEADERS was held back")
            && hint.contains("set LEEP_SERVER to this server"),
        "{hint}"
    );
}

#[test]
fn env_set_outside_a_folder_says_the_token_records_no_server() {
    let env = Env::new();
    let file = env.top.path().join("agent-env.json");
    let mut c = env.cmd(
        env.top.path(),
        &["env", "set", "--token-stdin"],
        &[("LEEP_AGENT_ENV", file.to_str().unwrap())],
    );
    c.stdin(std::process::Stdio::piped())
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::piped());
    let mut child = c.spawn().unwrap();
    {
        use std::io::Write;
        let mut pipe = child.stdin.take().unwrap();
        pipe.write_all(AGENT_TOKEN.as_bytes()).unwrap();
    }
    let out = child.wait_with_output().unwrap();
    assert!(out.status.success(), "{}", text(&out.stderr));
    assert!(
        text(&out.stdout).contains("sent to: whatever server a command names"),
        "{}",
        text(&out.stdout)
    );
}

#[test]
fn config_server_says_what_leep_server_kept_from_the_new_address() {
    // The new address is behind a gate; LEEP_SERVER still names the old one,
    // so LEEP_TOKEN and the headers set with it are not sent there.
    let other = Mock::start_with_auth(Tokens {
        write: ENV_TOKEN,
        read: "made-up-read",
    });
    let ours = Mock::start();
    ours.seed(None, &[("a.txt", "one\n", FileKind::Regular)], &[]);
    let env = Env::with(ours, other);
    let snapshot = env.ours.data.lock().unwrap().changesets.clone();
    env.other.data.lock().unwrap().changesets.extend(snapshot);
    let (old, new) = (env.ours.url.clone(), env.other.url.clone());
    let vars = [
        ("LEEP_SERVER", old.as_str()),
        ("LEEP_TOKEN", ENV_TOKEN),
        ("LEEP_EXTRA_HEADERS", HEADERS),
    ];
    let out = env.run(&env.repo(), &["--json", "config", "server", &new], &vars);
    assert!(!out.status.success(), "{}", text(&out.stderr));
    env.all(&env.other, None, false);
    let lines = Env::held_lines(&out);
    assert_eq!(lines.len(), 1, "{}", text(&out.stderr));
    assert!(lines[0].contains("(LEEP_SERVER)"), "{}", lines[0]);
    let doc: Value = serde_json::from_slice(&out.stdout).unwrap();
    let hint = doc["error"]["hint"].as_str().unwrap();
    assert!(
        hint.contains(
            "LEEP_TOKEN and LEEP_EXTRA_HEADERS are set but not sent, as LEEP_SERVER names"
        ) && hint.contains(&old)
            && !hint.contains("set LEEP_TOKEN"),
        "{hint}"
    );
    assert_eq!(
        doc["error"]["held_back"],
        serde_json::json!(["env_token", "extra_headers"])
    );
    // With LEEP_SERVER pointing at the new address, they go, and it moves.
    env.forget();
    let vars = [
        ("LEEP_SERVER", new.as_str()),
        ("LEEP_TOKEN", ENV_TOKEN),
        ("LEEP_EXTRA_HEADERS", HEADERS),
    ];
    let out = env.ok(&env.repo(), &["config", "server", &new], &vars);
    env.all(&env.other, bearer(ENV_TOKEN), true);
    assert!(Env::held_lines(&out).is_empty());
}
