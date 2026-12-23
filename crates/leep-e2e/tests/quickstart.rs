//! The flow of docs/QUICKSTART.md against a real `leep-server` started the
//! way its "Try it on your own machine" section starts one: default flags,
//! a tokens file of human tokens from `gen-token`, SQLite and blobs in
//! `./leep-data`. Each person logs in with `leep auth login --with-token`
//! into a home of their own, as a new user would. A default that breaks the
//! first hour (a land, a review, a note) fails here before anyone meets it.

mod common;

use std::io::Write;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Output, Stdio};
use std::time::{Duration, Instant};

use common::*;

/// `leep-server gen-token --kind human`: the token and its tokens-file entry.
fn human_token(dir: &Path, name: &str) -> (String, serde_json::Value) {
    let out = server_bin(dir)
        .args([
            "gen-token",
            "--name",
            name,
            "--role",
            "write",
            "--kind",
            "human",
        ])
        .output()
        .unwrap();
    assert_ok(&out, "leep-server gen-token");
    let text = stdout(&out);
    let field = |key: &str| {
        text.lines()
            .find_map(|l| l.strip_prefix(key))
            .unwrap_or_else(|| panic!("no {key} in {text}"))
            .trim()
            .to_string()
    };
    (
        field("token:"),
        serde_json::from_str(&field("entry:")).unwrap(),
    )
}

/// `leep-server` with none of the caller's `LEEP_` settings, so the test
/// gets the defaults a new operator gets.
fn server_bin(dir: &Path) -> Command {
    let mut c = Command::new(bin("leep-server"));
    c.current_dir(dir);
    for (k, _) in std::env::vars() {
        if k.starts_with("LEEP_") {
            c.env_remove(k);
        }
    }
    c
}

/// The server answers `/v1/health` (`http_get` panics on a refused
/// connection, so connect first).
fn healthy(addr: std::net::SocketAddr) -> bool {
    std::net::TcpStream::connect_timeout(&addr, Duration::from_millis(500)).is_ok()
        && http_get(addr, "/v1/health", None).0 == 200
}

/// The quickstart's server: only the tokens file and a free port differ
/// from `leep-server` with no arguments. Killed on drop.
struct QuickServer {
    child: Child,
    url: String,
    log: PathBuf,
}

impl QuickServer {
    fn start(dir: &Path, tokens: &Path) -> QuickServer {
        let port = free_port();
        let log = dir.join("server.log");
        let out = std::fs::File::create(&log).unwrap();
        let child = server_bin(dir)
            .env("LEEP_TOKENS_FILE", tokens)
            .env("LEEP_LISTEN", format!("127.0.0.1:{port}"))
            .env("RUST_LOG", "warn")
            .stdin(Stdio::null())
            .stdout(out.try_clone().unwrap())
            .stderr(out)
            .spawn()
            .expect("spawn leep-server");
        let mut s = QuickServer {
            child,
            url: format!("http://127.0.0.1:{port}"),
            log,
        };
        let addr = format!("127.0.0.1:{port}").parse().unwrap();
        let deadline = Instant::now() + Duration::from_secs(30);
        loop {
            if let Some(st) = s.child.try_wait().unwrap() {
                panic!("leep-server exited ({st}):\n{}", s.log_text());
            }
            if healthy(addr) {
                return s;
            }
            assert!(Instant::now() < deadline, "not healthy:\n{}", s.log_text());
            std::thread::sleep(Duration::from_millis(25));
        }
    }

    fn log_text(&self) -> String {
        std::fs::read_to_string(&self.log).unwrap_or_default()
    }
}

impl Drop for QuickServer {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

/// One person at their own machine: a home directory holding their login
/// and config, and nothing of the test runner's `LEEP_` settings.
struct Person {
    home: PathBuf,
}

impl Person {
    fn new(root: &Path, name: &str) -> Person {
        let home = root.join(format!("home-{name}"));
        std::fs::create_dir_all(&home).unwrap();
        Person { home }
    }

    fn cmd(&self, cwd: &Path, args: &[&str]) -> Command {
        let mut c = Command::new(bin("leep"));
        c.current_dir(cwd)
            .env("HOME", &self.home)
            .env("XDG_CONFIG_HOME", self.home.join(".config"))
            .env("XDG_CACHE_HOME", self.home.join(".cache"))
            .env("APPDATA", self.home.join("AppData"))
            .env("LOCALAPPDATA", self.home.join("AppData"))
            .env("GIT_CONFIG_GLOBAL", self.home.join(".gitconfig"))
            .env("GIT_CONFIG_NOSYSTEM", "1")
            .args(args);
        for (k, _) in std::env::vars() {
            if k.starts_with("LEEP_") {
                c.env_remove(k);
            }
        }
        c
    }

    fn run(&self, cwd: &Path, args: &[&str]) -> Output {
        let t = Instant::now();
        let out = self.cmd(cwd, args).output().unwrap();
        // Shown with a failure: which step of the first hour is slow.
        if t.elapsed() > Duration::from_secs(2) {
            eprintln!("slow: leep {args:?} took {:?}", t.elapsed());
        }
        out
    }

    /// Run `leep`, panicking unless it exits 0: its stdout, and everything
    /// it said (stdout, then stderr).
    fn ok(&self, cwd: &Path, args: &[&str]) -> (String, String) {
        let out = self.run(cwd, args);
        assert_ok(&out, &format!("leep {args:?}"));
        (stdout(&out), format!("{}{}", stdout(&out), stderr(&out)))
    }

    fn with_stdin(&self, cwd: &Path, args: &[&str], input: &str) -> Output {
        let t = Instant::now();
        let mut child = self
            .cmd(cwd, args)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .unwrap();
        child
            .stdin
            .take()
            .unwrap()
            .write_all(input.as_bytes())
            .unwrap();
        let out = child.wait_with_output().unwrap();
        if t.elapsed() > Duration::from_secs(2) {
            eprintln!("slow: leep {args:?} took {:?}", t.elapsed());
        }
        out
    }
}

#[test]
fn the_quickstart_works_on_a_default_server() {
    let _g = serial();
    let tmp = tempfile::tempdir().unwrap();
    let root = tmp.path();

    // "Try it on your own machine": two human tokens, a tokens file, a
    // server with its defaults.
    let (alice_t, alice_e) = human_token(root, "alice");
    let (bob_t, bob_e) = human_token(root, "bob");
    let tokens = root.join("tokens.json");
    std::fs::write(
        &tokens,
        serde_json::json!({ "tokens": [alice_e, bob_e] }).to_string(),
    )
    .unwrap();
    let server = QuickServer::start(root, &tokens);
    assert!(
        root.join("leep-data").is_dir(),
        "the default stores live in ./leep-data"
    );
    let url = server.url.as_str();
    let alice = Person::new(root, "alice");
    let bob = Person::new(root, "bob");

    // 2. Log in.
    let out = alice.with_stdin(
        root,
        &["auth", "login", "--server", url, "--with-token"],
        &format!("{alice_t}\n"),
    );
    assert_ok(&out, "alice: leep auth login --with-token");
    let (who, _) = alice.ok(root, &["--server", url, "whoami"]);
    assert!(who.starts_with("alice\n"), "{who}");
    assert!(who.contains("kind: human"), "{who}");
    assert!(who.contains("role: write"), "{who}");
    alice.ok(
        root,
        &[
            "config",
            "--global",
            "author",
            "Alice Example <alice@example.com>",
        ],
    );

    // 3. Get a working copy of the empty repository, with the stored login.
    let wc = root.join("my-repo");
    let (_, err) = alice.ok(root, &["clone", url, "my-repo"]);
    assert!(err.contains("ref main does not exist yet"), "{err}");
    assert!(err.contains("History stays on the server"), "{err}");

    // 4. Edit, look, commit; 5. land (the first land creates main).
    write(&wc, "README.md", "# Demo\n\nHello.\n");
    write(&wc, "src/main.rs", "fn main() {}\n");
    let (st, _) = alice.ok(&wc, &["status"]);
    assert!(
        st.contains("A README.md") && st.contains("A src/main.rs"),
        "{st}"
    );
    alice.ok(&wc, &["commit", "-m", "demo: start"]);
    let (_, err) = alice.ok(&wc, &["land"]);
    assert!(err.contains("on main"), "{err}");
    let log = alice_json(&alice, &wc, &["log", "-n", "1", "main"]);
    assert_eq!(
        log["entries"][0]["changeset"]["author"],
        "Alice Example <alice@example.com>"
    );

    write(&wc, "README.md", "# Demo\n\nHello, reviewers.\n");
    let (diff, _) = alice.ok(&wc, &["diff"]);
    assert!(diff.contains("+Hello, reviewers."), "{diff}");
    alice.ok(&wc, &["commit", "-m", "readme: greet reviewers"]);

    // A ref of one's own first, with --create.
    let (_, err) = alice.ok(&wc, &["land", "--ref", "review/alice-try", "--create"]);
    assert!(err.contains("created ref review/alice-try"), "{err}");

    // 6. Ask for a review before landing on main.
    write(&wc, "README.md", "# Demo\n\nHello, reviewers and agents.\n");
    alice.ok(&wc, &["commit", "-m", "readme: greet agents"]);
    let (_, err) = alice.ok(
        &wc,
        &[
            "review",
            "request",
            "@",
            "--to",
            "bob",
            "-m",
            "first review, please",
        ],
    );
    assert!(err.contains("from bob (#1)"), "{err}");
    // Not approved yet: said, and exit 1 for a script.
    let out = alice.run(&wc, &["review", "status", "@"]);
    assert_eq!(out.status.code(), Some(1), "{}", stderr(&out));
    let status = stdout(&out);
    assert!(status.contains("not approved"), "{status}");
    assert!(status.contains("PENDING  README.md"), "{status}");

    // 7. Bob reviews, from his own machine.
    let out = bob.with_stdin(
        root,
        &["auth", "login", "--server", url, "--with-token"],
        &format!("{bob_t}\n"),
    );
    assert_ok(&out, "bob: leep auth login --with-token");
    let (inbox, _) = bob.ok(root, &["--server", url, "review", "inbox"]);
    assert!(inbox.contains("#1 open"), "{inbox}");
    assert!(inbox.contains("readme: greet agents"), "{inbox}");
    assert!(inbox.contains("README.md"), "{inbox}");
    let (show, _) = bob.ok(root, &["--server", url, "review", "show", "1"]);
    assert!(show.contains("README.md"), "{show}");
    let r1 = root.join("r1");
    bob.ok(
        root,
        &[
            "--server",
            url,
            "review",
            "show",
            "1",
            "--checkout",
            r1.to_str().unwrap(),
        ],
    );
    assert_eq!(
        std::fs::read_to_string(r1.join("README.md")).unwrap(),
        "# Demo\n\nHello, reviewers and agents.\n"
    );
    let (out, err) = bob.ok(
        root,
        &[
            "--server",
            url,
            "review",
            "approve",
            "1",
            "-m",
            "looks good",
        ],
    );
    let said = format!("{out}{err}");
    assert!(said.contains("Approved"), "{said}");

    // Back at Alice's: approved, and the land goes through.
    let (status, _) = alice.ok(&wc, &["review", "status", "@"]);
    assert!(
        status.contains("approved") && !status.contains("not approved"),
        "{status}"
    );
    alice.ok(&wc, &["land"]);
    let log = alice_json(&alice, &wc, &["log", "-n", "1", "main"]);
    assert_eq!(
        log["entries"][0]["subject"], "readme: greet agents",
        "{log}"
    );

    // 8. Notes.
    alice.ok(
        &wc,
        &[
            "note",
            "add",
            "README.md",
            "-t",
            "README is user-facing",
            "-b",
            "Keep it short.",
        ],
    );
    let (notes, _) = alice.ok(&wc, &["note", "list", "README.md"]);
    assert!(notes.contains("README is user-facing"), "{notes}");

    // 9. Tell others what you are working on.
    alice.ok(
        &wc,
        &[
            "session",
            "start",
            "-t",
            "split main",
            "--scope",
            "src",
            "--claim",
            "src/main.rs",
        ],
    );
    let (who, _) = bob.ok(root, &["--server", url, "who"]);
    assert!(who.contains("split main"), "{who}");

    // 10. Without a login, the error says how to log in.
    let nobody = Person::new(root, "nobody");
    let out = nobody.run(root, &["--server", url, "log"]);
    assert_ne!(out.status.code(), Some(0));
    let err = stderr(&out);
    assert!(err.contains("authentication required"), "{err}");
    assert!(err.contains("leep auth login --server"), "{err}");

    assert!(
        !server.log_text().contains("panicked"),
        "{}",
        server.log_text()
    );
}

fn alice_json(p: &Person, wc: &Path, args: &[&str]) -> serde_json::Value {
    let mut full = vec!["--json"];
    full.extend_from_slice(args);
    let (out, _) = p.ok(wc, &full);
    serde_json::from_str(&out).unwrap_or_else(|e| panic!("{e}: {out}"))
}

/// The deployment examples protect `main` (`LEEP_PROTECT_REFS=main`): the
/// first land still creates it and later lands move it, but `leep undo
/// main` and a delete are refused.
#[test]
fn a_protected_main_is_created_by_its_first_land_and_cannot_be_undone() {
    let _g = serial();
    let tmp = tempfile::tempdir().unwrap();
    let root = tmp.path();
    let (alice_t, alice_e) = human_token(root, "alice");
    let tokens = root.join("tokens.json");
    std::fs::write(
        &tokens,
        serde_json::json!({ "tokens": [alice_e] }).to_string(),
    )
    .unwrap();
    let port = free_port();
    let log = std::fs::File::create(root.join("server.log")).unwrap();
    let child = server_bin(root)
        .env("LEEP_TOKENS_FILE", &tokens)
        .env("LEEP_LISTEN", format!("127.0.0.1:{port}"))
        .env("LEEP_PROTECT_REFS", "main")
        .env("RUST_LOG", "warn")
        .stdin(Stdio::null())
        .stdout(log.try_clone().unwrap())
        .stderr(log)
        .spawn()
        .unwrap();
    let server = QuickServer {
        child,
        url: format!("http://127.0.0.1:{port}"),
        log: root.join("server.log"),
    };
    let addr = format!("127.0.0.1:{port}").parse().unwrap();
    let deadline = Instant::now() + Duration::from_secs(30);
    while !healthy(addr) {
        assert!(Instant::now() < deadline, "{}", server.log_text());
        std::thread::sleep(Duration::from_millis(25));
    }
    let url = server.url.as_str();
    let alice = Person::new(root, "alice");
    let out = alice.with_stdin(
        root,
        &["auth", "login", "--server", url, "--with-token"],
        &format!("{alice_t}\n"),
    );
    assert_ok(&out, "leep auth login");
    let wc = root.join("wc");
    std::fs::create_dir(&wc).unwrap();
    alice.ok(&wc, &["--server", url, "init", "."]);
    write(&wc, "a.txt", "one\n");
    alice.ok(&wc, &["commit", "-m", "a: one"]);
    alice.ok(&wc, &["land"]);
    write(&wc, "a.txt", "two\n");
    alice.ok(&wc, &["commit", "-m", "a: two"]);
    alice.ok(&wc, &["land"]);

    // The server refuses the rewind, and the CLI says to revert instead.
    let out = alice.run(&wc, &["undo", "main"]);
    assert_ne!(out.status.code(), Some(0), "{}", stderr(&out));
    let err = stderr(&out);
    assert!(
        err.contains("main is protected, so undo cannot move it back"),
        "{err}"
    );
    assert!(err.contains("leep revert"), "{err}");
    // From another ref, so the CLI's own check (the working copy's target)
    // does not stop it first: the server refuses the delete.
    alice.ok(&wc, &["switch", "-c", "side"]);
    let out = alice.run(&wc, &["branch", "-D", "main"]);
    assert_ne!(out.status.code(), Some(0), "{}", stderr(&out));
    let err = stderr(&out);
    assert!(err.contains("protected by a land policy"), "{err}");
    let log = alice_json(&alice, &wc, &["log", "-n", "1", "main"]);
    assert_eq!(log["entries"][0]["subject"], "a: two", "{log}");
}
