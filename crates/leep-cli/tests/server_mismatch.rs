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
        for m in [&self.ours, &self.other] {
            let mut d = m.data.lock().unwrap();
            d.requests.clear();
            d.authorizations.clear();
        }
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

    /// [`Env::run`] with more variables and, if given, `stdin`.
    fn run_env(
        &self,
        dir: &Path,
        args: &[&str],
        vars: &[(&str, &str)],
        stdin: Option<&str>,
    ) -> Output {
        use std::io::Write;
        let mut c = self.cmd(dir, args, None);
        c.envs(vars.iter().copied());
        c.stdin(std::process::Stdio::piped())
            .stdout(std::process::Stdio::piped())
            .stderr(std::process::Stdio::piped());
        let mut child = c.spawn().unwrap();
        let mut pipe = child.stdin.take().unwrap();
        if let Some(s) = stdin {
            pipe.write_all(s.as_bytes()).unwrap();
        }
        drop(pipe);
        child.wait_with_output().unwrap()
    }

    /// Give `other` this working copy's history, as the same server at a
    /// new address would have it.
    fn share_history(&self) {
        let snapshot = self.ours.data.lock().unwrap().changesets.clone();
        self.other.data.lock().unwrap().changesets.extend(snapshot);
    }

    fn base(&self) -> String {
        let s: Value = serde_json::from_str(
            &std::fs::read_to_string(self.repo().join(".leep/state.json")).unwrap(),
        )
        .unwrap();
        s["base"].as_str().unwrap().to_string()
    }

    /// The `Authorization` headers `m` got on reads of the base changeset.
    fn probe_auth(&self, m: &Mock) -> Vec<Option<String>> {
        let want = format!("GET /v1/changesets/{}", self.base());
        let d = m.data.lock().unwrap();
        d.requests
            .iter()
            .zip(&d.authorizations)
            .filter(|(r, _)| **r == want)
            .map(|(_, a)| a.clone())
            .collect()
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
        // Each of these moves the working copy by a diff and a log entry
        // (ADR 0137), requests that must not reach the other server either.
        &["reset", "main"],
        &["merge", "main"],
        &["cherry-pick", "main"],
        &["revert", "main"],
        &["stash", "pop"],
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

/// The probe of `leep config server` sends only a token meant for the new
/// address: `--token`, `LEEP_TOKEN` or a login stored for it, never the
/// working copy's own token or the agent environment's token file. Each
/// source has its own value, so a swapped source fails its assertion.
#[test]
fn config_server_probes_only_with_a_token_for_the_new_address() {
    let bearer = |t: &str| Some(format!("Bearer {t}"));
    // Kept by the working copy, for the old address: never sent.
    let env = Env::new();
    env.share_history();
    env.set_config_token("config-json-token");
    let url = env.other.url.clone();
    let out = env.ok(&env.repo(), &["config", "server", &url], None);
    assert_eq!(env.probe_auth(&env.other), vec![None]);
    let err = text(&out.stderr);
    assert!(err.contains(".leep/config.json keeps a token"), "{err}");

    // The agent environment's token file: never sent, and named.
    let env = Env::new();
    env.share_history();
    let out = env.run_env(
        &env.repo(),
        &["env", "set", "--token-stdin"],
        &[],
        Some("agent-file-token\n"),
    );
    assert!(out.status.success(), "{}", text(&out.stderr));
    let url = env.other.url.clone();
    let out = env.ok(&env.repo(), &["config", "server", &url], None);
    assert_eq!(env.probe_auth(&env.other), vec![None]);
    assert!(
        text(&out.stderr).contains("the agent environment's token file keeps a token"),
        "{}",
        text(&out.stderr)
    );

    // LEEP_TOKEN, and --token over it.
    let env = Env::new();
    env.share_history();
    env.set_config_token("config-json-token");
    let url = env.other.url.clone();
    let out = env.run_env(
        &env.repo(),
        &["config", "server", &url],
        &[("LEEP_TOKEN", "env-token")],
        None,
    );
    assert!(out.status.success(), "{}", text(&out.stderr));
    assert_eq!(env.probe_auth(&env.other), vec![bearer("env-token")]);
    env.set_recorded(&env.ours.url);
    env.forget_requests();
    let out = env.run_env(
        &env.repo(),
        &["--token", "flag-token", "config", "server", &url],
        &[("LEEP_TOKEN", "env-token")],
        None,
    );
    assert!(out.status.success(), "{}", text(&out.stderr));
    assert_eq!(env.probe_auth(&env.other), vec![bearer("flag-token")]);
    let config = std::fs::read_to_string(env.repo().join(".leep/config.json")).unwrap();
    assert!(!config.contains("flag-token"), "--token is not stored");

    // A login stored for the new address is sent; one for the old is not.
    let env = Env::new();
    env.share_history();
    let ours = env.ours.url.clone();
    let url = env.other.url.clone();
    let login = |server: &str, token: &str| {
        let out = env.run_env(
            &env.repo(),
            &["--server", server, "auth", "login", "--with-token"],
            &[],
            Some(&format!("{token}\n")),
        );
        assert!(out.status.success(), "{}", text(&out.stderr));
    };
    login(&ours, "old-address-login");
    env.ok(&env.repo(), &["config", "server", &url], None);
    assert_eq!(env.probe_auth(&env.other), vec![None]);
    env.set_recorded(&ours);
    env.forget_requests();
    login(&url, "new-address-login");
    env.ok(&env.repo(), &["config", "server", &url], None);
    assert_eq!(
        env.probe_auth(&env.other),
        vec![bearer("new-address-login")]
    );
}

/// An address that answers for the base with another changeset is not the
/// same server.
#[test]
fn config_server_checks_the_changeset_it_gets() {
    let env = Env::new();
    let base: leep_core::ChangesetId = env.base().parse().unwrap();
    let theirs = {
        let d = env.other.data.lock().unwrap();
        d.changesets[&d.refs["main"]].clone()
    };
    env.other
        .data
        .lock()
        .unwrap()
        .changesets
        .insert(base, theirs);
    let url = env.other.url.clone();
    let out = env.run(&env.repo(), &["config", "server", &url], None);
    assert!(!out.status.success());
    assert!(
        text(&out.stderr).contains("did not answer as a Leep server with this base"),
        "{}",
        text(&out.stderr)
    );
    assert_eq!(env.recorded(), env.ours.url);
}

fn base64(b: &[u8]) -> String {
    const A: &[u8] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
    let mut out = String::new();
    for c in b.chunks(3) {
        let n = c
            .iter()
            .enumerate()
            .fold(0u32, |n, (i, &x)| n | (u32::from(x) << (16 - 8 * i)));
        for i in 0..4 {
            if i <= c.len() {
                out.push(A[(n >> (18 - 6 * i)) as usize & 63] as char);
            } else {
                out.push('=');
            }
        }
    }
    out
}

/// Every file under `dir`, read as text where it is text.
fn all_text(dir: &Path) -> String {
    let mut out = String::new();
    let mut todo = vec![dir.to_path_buf()];
    while let Some(d) = todo.pop() {
        let Ok(entries) = std::fs::read_dir(&d) else {
            continue;
        };
        for e in entries.flatten() {
            let p = e.path();
            if p.is_dir() {
                todo.push(p);
            } else if let Ok(b) = std::fs::read(&p) {
                out.push_str(&String::from_utf8_lossy(&b));
            }
        }
    }
    out
}

/// The answer of `ours` to `GET path`, body only.
fn body_of(url: &str, path: &str) -> String {
    use std::io::{Read, Write};
    let addr = url.trim_start_matches("http://");
    let mut c = std::net::TcpStream::connect(addr).unwrap();
    write!(
        c,
        "GET {path} HTTP/1.1\r\nhost: {addr}\r\nconnection: close\r\n\r\n"
    )
    .unwrap();
    let mut all = String::new();
    c.read_to_string(&mut all).unwrap();
    all.split_once("\r\n\r\n").unwrap().1.to_string()
}

/// Nothing the probed address chooses is printed or kept, on failure or on
/// success: not its error text, which echoes what was sent (whole, cut
/// short, in base64), and not the feature names it sends back.
#[test]
fn config_server_shows_and_keeps_nothing_the_address_chose() {
    use std::io::{Read, Write};
    const TOKEN: &str = "sent-token-value";
    const GATE: &str = "sent-gate-value";
    for success in [false, true] {
        let env = Env::new();
        let base = env.base();
        let good = if success {
            let b = body_of(&env.ours.url, &format!("/v1/changesets/{base}"));
            assert!(b.contains(&base), "{b}");
            Some(b)
        } else {
            None
        };
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let url = format!("http://{}", listener.local_addr().unwrap());
        let server = std::thread::spawn(move || {
            let (mut conn, _) = listener.accept().unwrap();
            let mut buf = vec![0u8; 8192];
            let _ = conn.read(&mut buf).unwrap();
            let echoes = [
                TOKEN.to_string(),
                TOKEN[..TOKEN.len() - 1].to_string(),
                base64(TOKEN.as_bytes()),
                GATE.to_string(),
                format!("{}\u{7}{}", &TOKEN[..4], &TOKEN[4..]),
            ];
            let features = format!("land-id,{TOKEN},{GATE},{}", base64(TOKEN.as_bytes()));
            let (status, body) = match &good {
                Some(b) => ("200 OK", b.clone()),
                None => (
                    "404 Not Found",
                    serde_json::json!({"error": format!("\u{1b}[2Jyou sent {}", echoes.join(" "))})
                        .to_string(),
                ),
            };
            let _ = write!(
                conn,
                "HTTP/1.1 {status}\r\ncontent-type: application/json\r\nleep-version: 9.9.9\r\n\
                 leep-features: {features}\r\ncontent-length: {}\r\nconnection: close\r\n\r\n{body}",
                body.len()
            );
        });
        let out = env.run_env(
            &env.repo(),
            &["--json", "config", "server", &url],
            &[
                ("LEEP_TOKEN", TOKEN),
                ("LEEP_EXTRA_HEADERS", &format!("X-Gate: {GATE}")),
            ],
            None,
        );
        server.join().unwrap();
        assert_eq!(out.status.success(), success, "{}", text(&out.stderr));
        let shown = format!("{}{}", text(&out.stdout), text(&out.stderr));
        if !success {
            assert!(shown.contains("it answered HTTP 404"), "{shown}");
            assert_eq!(env.recorded(), env.ours.url);
        } else {
            assert_eq!(env.recorded(), url);
        }
        let kept = all_text(env.home.path()) + &all_text(&env.repo().join(".leep"));
        for secret in [
            TOKEN,
            &TOKEN[..TOKEN.len() - 1],
            &base64(TOKEN.as_bytes()),
            &TOKEN[4..],
            GATE,
            "you sent",
            "9.9.9",
        ] {
            assert!(!shown.contains(secret), "{secret} shown: {shown}");
            assert!(!kept.contains(secret), "{secret} kept in a file");
        }
        assert!(!shown.contains('\u{1b}'), "{shown:?}");
    }
}

/// `auth agent` makes a token with the one in use, so it refuses on a
/// mismatch before anything is sent; `auth status` only warns.
#[test]
fn auth_agent_refuses_and_auth_status_warns() {
    let env = Env::new();
    env.set_config_token("config-json-token");
    let out = env.run(&env.repo(), &["auth", "agent", "bot"], Some(&env.other.url));
    assert_eq!(out.status.code(), Some(1), "{}", text(&out.stderr));
    assert!(text(&out.stderr).contains("`leep auth agent`"));
    assert_eq!(env.requests(&env.other), Vec::<String>::new());
    let out = env.run(&env.repo(), &["auth", "status"], Some(&env.other.url));
    assert_eq!(
        text(&out.stderr).matches("warning: LEEP_SERVER").count(),
        1,
        "{}",
        text(&out.stderr)
    );
}

/// A working copy that is there but cannot be read cannot be shown to match
/// LEEP_SERVER: writes refuse before any request. A read that would work
/// outside a working copy fails with the working copy's own error, as it
/// does without LEEP_SERVER, and sends nothing either.
#[test]
fn an_unreadable_working_copy_refuses_writes() {
    let env = Env::new();
    std::fs::write(env.repo().join(".leep/config.json"), "{ not json").unwrap();
    for args in [&["branch", "feat/x"][..], &["tag", "v-x"]] {
        let out = env.run(&env.repo(), args, Some(&env.other.url));
        assert_eq!(
            out.status.code(),
            Some(1),
            "{args:?}: {}",
            text(&out.stderr)
        );
        let err = text(&out.stderr);
        assert!(err.contains("cannot be read"), "{args:?}: {err}");
        assert!(err.contains("was not sent"), "{args:?}: {err}");
    }
    assert_eq!(env.requests(&env.other), Vec::<String>::new());
    // Those that take the working copy's ref or base, reads and writes,
    // fail with its own error: --server would not help, as the gate's
    // hint says, so they point outside the working copy instead.
    for args in [
        &["--json", "refs"][..],
        &["note", "add", "a.txt", "-t", "x"],
        &["undo", "main"],
        &["review", "approve", "main"],
        &["agent", "spawn", "bot"],
    ] {
        let out = env.run(&env.repo(), args, Some(&env.other.url));
        let err = text(&out.stderr);
        assert_eq!(out.status.code(), Some(1), "{args:?}: {err}");
        assert!(err.contains("bad .leep/config.json"), "{args:?}: {err}");
        assert!(err.contains("from outside the"), "{args:?}: {err}");
        assert!(!err.contains("reading from LEEP_SERVER"), "{args:?}: {err}");
    }
    assert_eq!(env.requests(&env.other), Vec::<String>::new());
    // Outside any working copy nothing is checked.
    let out = env.run(env.top.path(), &["--json", "refs"], Some(&env.other.url));
    assert!(out.status.success(), "{}", text(&out.stderr));
    assert!(!text(&out.stderr).contains("LEEP_SERVER"));
}

/// `resolve --ours` and `--theirs` write files from the server's blobs, as
/// `restore` does, so they refuse.
#[test]
fn resolve_taking_a_side_refuses() {
    let env = Env::new();
    for side in ["--ours", "--theirs"] {
        let out = env.run(
            &env.repo(),
            &["resolve", side, "a.txt"],
            Some(&env.other.url),
        );
        assert_eq!(out.status.code(), Some(1), "{}", text(&out.stderr));
        assert!(text(&out.stderr).contains("nothing was sent"));
    }
}

/// `workspace add --server` naming another server would leave a folder
/// recording the origin's server, without the branch it made: refused
/// before anything is made.
#[test]
fn workspace_add_with_another_server_flag_refuses() {
    let env = Env::new();
    let before = std::fs::read_dir(env.top.path()).unwrap().count();
    let url = env.other.url.clone();
    let out = env.run(
        &env.repo(),
        &["--server", &url, "workspace", "add", "-c", "feat/x"],
        None,
    );
    assert_eq!(out.status.code(), Some(1), "{}", text(&out.stderr));
    let err = text(&out.stderr);
    assert!(err.contains(&env.ours.url) && err.contains(&url), "{err}");
    assert_eq!(std::fs::read_dir(env.top.path()).unwrap().count(), before);
    assert_eq!(env.requests(&env.other), Vec::<String>::new());
    assert_eq!(env.requests(&env.ours), Vec::<String>::new());
    // The same server written differently is fine.
    let slash = format!("{}/", env.ours.url);
    env.ok(
        &env.repo(),
        &["--server", &slash, "workspace", "add", "-c", "feat/y"],
        None,
    );
}

/// After `config server`, workspaces linked with the working copy still
/// name the old address, and the command says so.
#[test]
fn config_server_names_the_workspaces_left_behind() {
    let env = Env::new();
    env.ok(&env.repo(), &["workspace", "add", "-c", "feat/x"], None);
    env.share_history();
    let url = env.other.url.clone();
    let out = env.ok(&env.repo(), &["--json", "config", "server", &url], None);
    let v: Value = serde_json::from_slice(&out.stdout).unwrap();
    assert_eq!(v["workspaces_left"], 1, "{v}");
    assert!(
        text(&out.stderr).contains("1 linked working copy"),
        "{}",
        text(&out.stderr)
    );
}
