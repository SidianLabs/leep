//! The twenty failures a new user meets most (docs/CLI.md, "When a command
//! fails") each say what happened and name the next command to run. Every
//! case runs the `leep` binary against the in-memory mock server and checks
//! that stderr carries a `leep: ` line and a command to run next, so a
//! rewording that drops the way out fails here.

mod common;

use std::path::Path;
use std::process::{Command, Output};

use common::{Mock, Tokens, EXPIRED_TOKEN};
use leep_core::FileKind;

const TOKENS: Tokens = Tokens {
    write: "w-token",
    read: "r-token",
};

/// Runs `leep` with a private cache and config home and none of the
/// caller's `LEEP_*` settings, so no stored login or agent environment of
/// the machine running the tests is seen.
struct Leep {
    home: tempfile::TempDir,
}

impl Leep {
    fn new() -> Leep {
        Leep {
            home: tempfile::tempdir().unwrap(),
        }
    }

    fn cmd(&self, dir: &Path, args: &[&str]) -> Command {
        let mut c = Command::new(env!("CARGO_BIN_EXE_leep"));
        for (k, _) in std::env::vars() {
            if k.starts_with("LEEP_") {
                c.env_remove(k);
            }
        }
        c.current_dir(dir)
            .env("HOME", self.home.path())
            .env("XDG_CONFIG_HOME", self.home.path().join("config"))
            .env("APPDATA", self.home.path().join("config"))
            .env("LEEP_CACHE_DIR", self.home.path().join("cache"))
            .env("LEEP_AUTHOR", "tester")
            .env("NO_COLOR", "1")
            .args(args);
        c
    }

    fn run(&self, dir: &Path, args: &[&str]) -> Output {
        self.cmd(dir, args).output().unwrap()
    }

    fn ok(&self, dir: &Path, args: &[&str]) -> String {
        let out = self.run(dir, args);
        assert!(out.status.success(), "{args:?}: {}", text(&out.stderr));
        text(&out.stdout)
    }
}

fn text(b: &[u8]) -> String {
    String::from_utf8_lossy(b).into_owned()
}

fn init(leep: &Leep, url: &str, token: Option<&str>) -> tempfile::TempDir {
    let wc = tempfile::tempdir().unwrap();
    let mut args = vec!["--server", url];
    if let Some(t) = token {
        args.extend(["--token", t]);
    }
    args.extend(["init", "."]);
    leep.ok(wc.path(), &args);
    wc
}

/// One failure: what it is, its output, the exit code, and the next step
/// its output must name.
struct Case {
    what: &'static str,
    out: Output,
    exit: i32,
    next: &'static str,
}

fn check(cases: Vec<Case>) {
    let mut failed = Vec::new();
    for c in &cases {
        let err = text(&c.out.stderr);
        // A land conflict is an outcome, reported on stdout; every other
        // failure is a `leep: ` line on stderr.
        let all = if c.exit == 5 && !err.contains("leep: ") {
            text(&c.out.stdout)
        } else {
            err.clone()
        };
        let said = err.lines().any(|l| l.starts_with("leep: ")) || all != err;
        // A command to run, in backticks, a flag to pass, or running the
        // same command again.
        let runnable = all.contains("`leep ")
            || all.contains("`chmod ")
            || all.contains("`curl ")
            || all.contains("--server")
            || all.contains("run the command again");
        if c.out.status.code() != Some(c.exit) || !said || !runnable || !all.contains(c.next) {
            failed.push(format!(
                "{}: exit {:?} (want {}), want {:?} in:\n{all}",
                c.what,
                c.out.status.code(),
                c.exit,
                c.next
            ));
        }
    }
    assert!(failed.is_empty(), "\n{}", failed.join("\n---\n"));
}

#[test]
fn auth_and_network_failures_name_the_next_command() {
    let leep = Leep::new();
    let mock = Mock::start_with_auth(TOKENS);
    mock.seed(None, &[("a.txt", "a\n", FileKind::Regular)], &[]);
    let dir = tempfile::tempdir().unwrap();
    let d = dir.path();
    let url = mock.url.as_str();
    let ro = init(&leep, url, Some(TOKENS.read));
    std::fs::write(ro.path().join("a.txt"), "edit\n").unwrap();
    check(vec![
        Case {
            what: "1 no token",
            out: leep.run(d, &["--server", url, "log"]),
            exit: 1,
            next: "leep auth login --server",
        },
        Case {
            what: "2 token refused",
            out: leep.run(d, &["--server", url, "--token", "wrong", "log"]),
            exit: 1,
            next: "leep whoami",
        },
        Case {
            what: "3 token expired",
            out: leep.run(d, &["--server", url, "--token", EXPIRED_TOKEN, "log"]),
            exit: 1,
            next: "leep auth login",
        },
        Case {
            what: "4 read-only token writes",
            out: leep.run(ro.path(), &["commit", "-m", "x"]),
            exit: 1,
            next: "leep whoami",
        },
        Case {
            what: "5 server unreachable",
            out: leep.run(d, &["--server", "http://127.0.0.1:1", "log"]),
            exit: 3,
            next: "leep whoami",
        },
        Case {
            what: "6 whoami without a token still says where it looked",
            out: leep.run(d, &["--server", url, "whoami"]),
            exit: 1,
            next: "token: none",
        },
    ]);
}

#[test]
fn setup_and_working_copy_failures_name_the_next_command() {
    let leep = Leep::new();
    let mock = Mock::start();
    let first = mock.seed(None, &[("a.txt", "a\n", FileKind::Regular)], &[]);
    let empty = tempfile::tempdir().unwrap();
    let e = empty.path();
    let wc = init(&leep, &mock.url, None);
    let w = wc.path();
    let clean = leep.run(w, &["commit", "-m", "nothing"]);
    let no_message = {
        std::fs::write(w.join("a.txt"), "edit\n").unwrap();
        leep.run(w, &["commit"])
    };
    let dirty_land = leep.run(w, &["land"]);
    leep.ok(w, &["commit", "-m", "edit a"]);
    let missing_ref = leep.run(w, &["land", "--ref", "nosuch"]);
    // A 500: sync with local changes needs a rebase, which fails.
    std::fs::write(w.join("a.txt"), "again\n").unwrap();
    mock.seed(Some(first), &[("b.txt", "b\n", FileKind::Regular)], &[]);
    mock.data.lock().unwrap().fail_rebase = true;
    let server_error = leep.run(w, &["sync"]);
    check(vec![
        Case {
            what: "7 not a working copy",
            out: leep.run(e, &["status"]),
            exit: 1,
            next: "leep init",
        },
        Case {
            what: "8 no server",
            out: leep.run(e, &["refs"]),
            exit: 1,
            next: "LEEP_SERVER",
        },
        Case {
            what: "9 nothing to commit",
            out: clean,
            exit: 6,
            next: "leep status",
        },
        Case {
            what: "10 no commit message",
            out: no_message,
            exit: 1,
            next: "leep commit -m",
        },
        Case {
            what: "11 land when the only changes are uncommitted",
            out: dirty_land,
            exit: 1,
            next: "leep commit -m",
        },
        Case {
            what: "12 land onto a ref that does not exist",
            out: missing_ref,
            exit: 4,
            next: "--create",
        },
        Case {
            what: "13 server error",
            out: server_error,
            exit: 3,
            next: "run the command again",
        },
    ]);
}

#[test]
fn not_found_conflict_and_session_failures_name_the_next_command() {
    let leep = Leep::new();
    let mock = Mock::start();
    mock.seed(None, &[("a.txt", "base\n", FileKind::Regular)], &[]);
    let (a, b) = (init(&leep, &mock.url, None), init(&leep, &mock.url, None));
    std::fs::write(a.path().join("a.txt"), "from a\n").unwrap();
    std::fs::write(b.path().join("a.txt"), "from b\n").unwrap();
    leep.ok(a.path(), &["commit", "-m", "a"]);
    leep.ok(b.path(), &["commit", "-m", "b"]);
    leep.ok(a.path(), &["land"]);
    let conflict = leep.run(b.path(), &["land"]);
    let unresolved = leep.run(b.path(), &["commit", "-m", "merged"]);
    let w = a.path();
    check(vec![
        Case {
            what: "14 unknown revision",
            out: leep.run(w, &["show", "nosuch"]),
            exit: 4,
            next: "leep refs",
        },
        Case {
            what: "15 unknown ref to check out",
            out: leep.run(w, &["switch", "nosuch"]),
            exit: 4,
            next: "leep ",
        },
        Case {
            what: "16 land conflict",
            out: conflict,
            exit: 5,
            next: "leep ",
        },
        Case {
            what: "17 commit with unresolved conflicts",
            out: unresolved,
            exit: 5,
            next: "leep resolve",
        },
        Case {
            what: "18 session update without a session",
            out: leep.run(w, &["session", "update", "--claim", "a.txt"]),
            exit: 1,
            next: "leep session start",
        },
    ]);
}

#[cfg(unix)]
#[test]
fn token_files_others_can_read_name_the_fix() {
    use std::os::unix::fs::PermissionsExt;
    let leep = Leep::new();
    let mock = Mock::start();
    mock.seed(None, &[("a.txt", "a\n", FileKind::Regular)], &[]);
    let wc = init(&leep, &mock.url, None);
    let hosts = leep.home.path().join("config").join("leep");
    std::fs::create_dir_all(&hosts).unwrap();
    let hosts = hosts.join("hosts.json");
    std::fs::write(&hosts, r#"{"hosts":{}}"#).unwrap();
    std::fs::set_permissions(&hosts, std::fs::Permissions::from_mode(0o644)).unwrap();
    let tok = leep.home.path().join("w1.token");
    std::fs::write(&tok, "secret\n").unwrap();
    std::fs::set_permissions(&tok, std::fs::Permissions::from_mode(0o644)).unwrap();
    check(vec![
        Case {
            what: "19 stored logins readable by others",
            out: leep.run(wc.path(), &["auth", "status"]),
            exit: 1,
            next: "chmod 600",
        },
        Case {
            what: "20 agent token file readable by others",
            out: leep.run(
                wc.path(),
                &["env", "set", "--token-file", tok.to_str().unwrap()],
            ),
            exit: 1,
            next: "chmod 600",
        },
    ]);
}

/// `leep env` keeps the session key, model and token file for every later
/// command in the working copy; flags and variables still win; the token
/// itself never lands in the working copy.
#[test]
fn the_agent_environment_persists_between_commands() {
    let leep = Leep::new();
    let mock = Mock::start_with_auth(TOKENS);
    mock.seed(None, &[("a.txt", "a\n", FileKind::Regular)], &[]);
    let wc = init(&leep, &mock.url, Some(TOKENS.write));
    let w = wc.path();
    // Drop the token init stored, so only the agent environment has one.
    let cfg = w.join(".leep").join("config.json");
    let mut v: serde_json::Value = serde_json::from_slice(&std::fs::read(&cfg).unwrap()).unwrap();
    v.as_object_mut().unwrap().remove("token");
    std::fs::write(&cfg, serde_json::to_vec(&v).unwrap()).unwrap();
    let denied = leep.run(w, &["log"]);
    assert_eq!(denied.status.code(), Some(1), "{}", text(&denied.stderr));

    let mut set = leep.cmd(
        w,
        &[
            "env",
            "set",
            "--session",
            "leep-s1",
            "--model",
            "m-1",
            "--token-stdin",
        ],
    );
    set.stdin(std::process::Stdio::piped())
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::piped());
    let mut child = set.spawn().unwrap();
    {
        use std::io::Write;
        let mut stdin = child.stdin.take().unwrap();
        writeln!(stdin, "{}", TOKENS.write).unwrap();
    }
    let out = child.wait_with_output().unwrap();
    assert!(out.status.success(), "{}", text(&out.stderr));
    let stored = std::fs::read_to_string(w.join(".leep").join("agent.json")).unwrap();
    assert!(!stored.contains(TOKENS.write), "{stored}");
    assert!(
        stored.contains("leep-s1") && stored.contains("m-1"),
        "{stored}"
    );

    // A later command, in a fresh process with no LEEP_* set, uses them.
    leep.ok(w, &["log"]);
    let who = leep.ok(w, &["whoami"]);
    assert!(who.starts_with("mock\n"), "{who}");
    assert!(
        who.contains("token: from the agent environment's token file"),
        "{who}"
    );
    assert!(
        who.contains("session key: leep-s1 (from the agent environment"),
        "{who}"
    );
    assert!(
        who.contains("model: m-1 (from the agent environment"),
        "{who}"
    );
    assert!(
        who.contains(&format!("server: {} (from this working copy", mock.url)),
        "{who}"
    );
    assert!(who.contains(", ref main"), "{who}");
    // Variables win over the file.
    let out = leep
        .cmd(w, &["whoami"])
        .env("LEEP_AGENT_SESSION", "leep-env")
        .output()
        .unwrap();
    assert!(
        text(&out.stdout).contains("session key: leep-env (from LEEP_AGENT_SESSION)"),
        "{}",
        text(&out.stdout)
    );
    let exported = leep.ok(w, &["env", "export"]);
    assert!(
        exported.contains("export LEEP_AGENT_SESSION='leep-s1'"),
        "{exported}"
    );
    assert!(!exported.contains(TOKENS.write), "{exported}");
    // Unset removes the file and the token file it made.
    leep.ok(w, &["env", "unset"]);
    assert!(!w.join(".leep").join("agent.json").exists());
    let tokens = leep
        .home
        .path()
        .join("config")
        .join("leep")
        .join("agent-tokens");
    assert_eq!(std::fs::read_dir(tokens).unwrap().count(), 0);
}

#[test]
fn a_login_over_plain_http_warns_before_it_sends_anything() {
    let leep = Leep::new();
    let dir = tempfile::tempdir().unwrap();
    let stderr = |server: &str| {
        let args = ["--server", server, "auth", "login"];
        let out = leep.cmd(dir.path(), &args).output().unwrap();
        String::from_utf8(out.stderr).unwrap()
    };
    // `.invalid` never resolves, so neither login gets past its first request.
    let warned = stderr("http://leep.invalid");
    let (warning, rest) = warned.split_once('\n').unwrap();
    assert!(
        warning.contains("http://leep.invalid is not https"),
        "{warned}"
    );
    assert!(rest.contains("cannot reach"), "{warned}");
    let quiet = stderr("https://leep.invalid");
    assert!(!quiet.contains("warning"), "{quiet}");
}

/// `leep whoami` names the server without the password a URL may carry, in
/// text (masked) and in JSON (userinfo removed).
#[test]
fn whoami_never_prints_a_password_in_the_server_url() {
    let server = Mock::start();
    let leep = Leep::new();
    let dir = tempfile::tempdir().unwrap();
    let with_pw = server.url.replacen("http://", "http://leep:SENTINEL@", 1);
    let text = leep
        .cmd(dir.path(), &["whoami"])
        .env("LEEP_SERVER", &with_pw)
        .output()
        .unwrap();
    let all = format!(
        "{}{}",
        String::from_utf8_lossy(&text.stdout),
        String::from_utf8_lossy(&text.stderr)
    );
    assert!(!all.contains("SENTINEL"), "{all}");
    assert!(all.contains("http://***@"), "{all}");
    let json = leep
        .cmd(dir.path(), &["--json", "whoami"])
        .env("LEEP_SERVER", &with_pw)
        .output()
        .unwrap();
    let out = String::from_utf8_lossy(&json.stdout);
    assert!(!out.contains("SENTINEL"), "{out}");
    let v: serde_json::Value = serde_json::from_slice(&json.stdout).unwrap();
    assert_eq!(v["local"]["server"], server.url.as_str(), "{out}");
}

/// A blob the server fails on at every try names the file it is the content
/// of, how many more share it, and the operator's command to find the
/// damage, in the text and in `--json`; the exit code stays 3.
#[test]
fn a_blob_the_server_always_fails_on_names_the_file() {
    let leep = Leep::new();
    let mock = Mock::start();
    mock.seed(
        None,
        &[
            ("docs/a.md", "same\n", FileKind::Regular),
            ("docs/b.md", "same\n", FileKind::Regular),
            ("src/c.rs", "other\n", FileKind::Regular),
        ],
        &[],
    );
    let bad = leep_core::Hash::of_blob(b"same\n");
    mock.data.lock().unwrap().fail_blobs.insert(bad);
    let dir = tempfile::tempdir().unwrap();
    let out = leep
        .cmd(dir.path(), &["--json", "clone", mock.url.as_str(), "wc"])
        .env("LEEP_DEBUG_DOWNLOAD_BACKOFF_MS", "1")
        .output()
        .unwrap();
    let err = text(&out.stderr);
    assert_eq!(out.status.code(), Some(3), "{err}");
    assert!(
        err.contains(&format!(
            "(downloading blob {bad}, the content of docs/a.md and 1 more file with the \
             same content)"
        )),
        "{err}"
    );
    assert!(err.contains("leep-server verify --rehash"), "{err}");
    assert!(!err.contains("run the command again"), "{err}");
    let j: serde_json::Value = serde_json::from_str(text(&out.stdout).trim()).unwrap();
    let e = &j["error"];
    assert_eq!(e["code"], "server");
    assert_eq!(e["blob"], bad.to_string());
    assert_eq!(e["path"], "docs/a.md");
    assert_eq!(e["more_paths"], 1);
    let id = e["request_id"].as_str().unwrap();
    assert!(e["hint"].as_str().unwrap().contains(id), "{e}");
    assert!(!dir.path().join("wc/src/c.rs").exists());

    // A sync that brings a new file the server fails on names it too.
    let mock = Mock::start();
    let first = [("a.txt", "a\n", FileKind::Regular)];
    let m1 = mock.seed(None, &first, &[]);
    let wc = init(&leep, mock.url.as_str(), None);
    let next = [
        ("a.txt", "a\n", FileKind::Regular),
        ("lib/new.rs", "new\n", FileKind::Regular),
    ];
    mock.seed(Some(m1), &next, &[]);
    let bad = leep_core::Hash::of_blob(b"new\n");
    mock.data.lock().unwrap().fail_blobs.insert(bad);
    let out = leep
        .cmd(wc.path(), &["--json", "sync"])
        .env("LEEP_DEBUG_DOWNLOAD_BACKOFF_MS", "1")
        .output()
        .unwrap();
    let err = text(&out.stderr);
    assert_eq!(out.status.code(), Some(3), "{err}");
    assert!(err.contains("the content of lib/new.rs)"), "{err}");
    let j: serde_json::Value = serde_json::from_str(text(&out.stdout).trim()).unwrap();
    assert_eq!(j["error"]["path"], "lib/new.rs", "{j}");
    assert_eq!(j["error"]["more_paths"], 0, "{j}");
    assert!(!wc.path().join("lib/new.rs").exists());
}
