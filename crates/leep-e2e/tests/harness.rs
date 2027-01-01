//! The e2e harness itself: with `LEEP_E2E_BIN_DIR`, every binary the tests
//! run is checked for at the first use and all the missing ones are named,
//! so a run never stops part way for one nobody built.

mod common;

use std::path::Path;

use common::*;

#[test]
fn a_bin_dir_missing_binaries_names_them_all_and_the_build() {
    let d = tempfile::tempdir().unwrap();
    let exe = std::env::consts::EXE_SUFFIX;
    std::fs::write(d.path().join(format!("leep{exe}")), b"").unwrap();
    std::fs::write(d.path().join(format!("leep-server{exe}")), b"").unwrap();
    let e = check_bin_dir(d.path()).unwrap_err();
    for name in ["leep-git", "leep-mcp", "leep-soak"] {
        assert!(e.contains(name), "{e}");
    }
    assert!(
        e.contains("cargo build -p leep-cli -p leep-server -p leep-git -p leep-mcp -p leep-soak"),
        "{e}"
    );
    assert!(e.contains("lacks leep-git, leep-mcp, leep-soak:"), "{e}");
    for (b, _) in BINARIES {
        std::fs::write(d.path().join(format!("{b}{exe}")), b"").unwrap();
    }
    check_bin_dir(d.path()).unwrap();
}

/// Every `bin("NAME")` in the e2e tests names a binary in `BINARIES`, so
/// the check at the start covers what any test will run.
#[test]
fn every_binary_the_tests_run_is_in_the_list() {
    let dir = Path::new(env!("CARGO_MANIFEST_DIR")).join("tests");
    let mut todo = vec![dir];
    let mut seen = 0;
    while let Some(d) = todo.pop() {
        for e in std::fs::read_dir(&d).unwrap() {
            let p = e.unwrap().path();
            if p.is_dir() {
                todo.push(p);
                continue;
            }
            if p.extension().is_none_or(|x| x != "rs") {
                continue;
            }
            let text = std::fs::read_to_string(&p).unwrap();
            for part in text.split("bin(\"").skip(1) {
                let name = part.split('"').next().unwrap();
                if name == "NAME" {
                    continue;
                }
                seen += 1;
                assert!(
                    BINARIES.iter().any(|(b, _)| *b == name),
                    "{} runs `{name}`, which is not in common::BINARIES",
                    p.display()
                );
            }
        }
    }
    assert!(seen > 10, "found only {seen} uses");
}

/// Something that answers `GET /v1/health` with `200 ok` on `listener`
/// until the test ends, as a server another test started would.
fn foreign_health(listener: std::net::TcpListener) {
    use std::io::{Read, Write};
    std::thread::spawn(move || {
        for s in listener.incoming() {
            let Ok(mut s) = s else { continue };
            let mut buf = [0u8; 1024];
            let _ = s.read(&mut buf);
            let _ =
                s.write_all(b"HTTP/1.1 200 OK\r\nContent-Length: 2\r\nConnection: close\r\n\r\nok");
        }
    });
}

/// A server told to listen where something else already answers
/// `/v1/health` must not be taken for that answer: the start fails with
/// its own bind error. Before, the helper asked `/v1/health` on the port
/// it chose and took whatever answered there for the server it started.
#[test]
fn a_foreign_server_on_the_port_is_not_taken_for_the_child() {
    let d = tempfile::tempdir().unwrap();
    let stores = Stores::sqlite(&d.path().join("data"));
    let foreign = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let port = foreign.local_addr().unwrap().port();
    foreign_health(foreign);
    let started = std::panic::catch_unwind(|| Server::start_on(port, &stores, d.path()));
    let e = match started {
        Ok(s) => panic!("took what answers on {} for the server it started", s.addr),
        Err(e) => e
            .downcast_ref::<String>()
            .cloned()
            .or_else(|| e.downcast_ref::<&str>().map(|s| s.to_string()))
            .unwrap_or_default(),
    };
    assert!(e.contains(ADDR_IN_USE), "{e}");
    assert!(e.contains("exited first"), "{e}");
}

/// A server started on port 0 reports the port it got, and its own
/// listener answers there; one whose arguments name its port is retried
/// on another port when the first is taken.
#[test]
fn servers_listen_where_their_own_log_says() {
    let d = tempfile::tempdir().unwrap();
    let stores = Stores::sqlite(&d.path().join("data"));
    let s = Server::start_with(0, &stores, d.path(), &["--metrics-listen", "127.0.0.1:0"]);
    assert_ne!(s.addr.port(), 0);
    let metrics = s.metrics_addr.expect("metrics address");
    assert_ne!(metrics.port(), 0);
    assert_eq!(http_get(s.addr, "/v1/health", None).0, 200);
    assert_eq!(http_get(metrics, "/metrics", None).0, 200);
    assert!(
        s.log_path().ends_with(format!(
            "server-{}-{}.log",
            s.addr.port(),
            std::process::id()
        )),
        "{}",
        s.log_path().display()
    );
    drop(s);

    // The first port it is given is taken; the next is not.
    let foreign = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let taken = foreign.local_addr().unwrap().port();
    foreign_health(foreign);
    // The taken port first, then free ones: one of those can be taken
    // meanwhile too, and is then skipped like the first.
    let mut offered = 0;
    let s = Server::start_advertised_from(
        &stores,
        d.path(),
        || {
            offered += 1;
            if offered == 1 {
                taken
            } else {
                free_port()
            }
        },
        |port| vec!["--advertise-url".into(), format!("http://127.0.0.1:{port}")],
    );
    assert!(offered >= 2, "the taken port was not skipped");
    assert_ne!(s.addr.port(), taken);
}

/// A listening line is read only once its line break is written: the
/// start of `addr=127.0.0.1:12345` must not be taken for port 12.
#[test]
fn a_listening_line_counts_only_when_whole() {
    let line = "2026-12-23T10:00:00Z  INFO leep_server::listening: leep-server listening addr=127.0.0.1:12345";
    let cut = &line[..line.len() - 3];
    assert_eq!(listening_addr(cut.as_bytes(), LISTENING), None);
    assert_eq!(listening_addr(line.as_bytes(), LISTENING), None);
    assert_eq!(
        listening_addr(format!("{line}\n").as_bytes(), LISTENING),
        Some("127.0.0.1:12345".parse().unwrap())
    );
    let other = "x WARN leep_server: something else\n";
    assert_eq!(
        listening_addr(format!("{other}{line}\n{cut}").as_bytes(), LISTENING),
        Some("127.0.0.1:12345".parse().unwrap())
    );
}

/// A port from `free_port` can be taken before what it is meant for binds
/// it, so a server is started on port 0 instead ([`Server::start`],
/// `--metrics-listen 127.0.0.1:0`). Only the places named here use it, by
/// any name or as a value (`Server::start_advertised` passes it on); a new
/// one fails this test, in common/ and in this file too.
#[test]
fn only_the_named_places_pick_a_port_with_free_port() {
    // (file under tests/, enclosing function): why it stays.
    const KEPT: &[(&str, &str)] = &[
        // Its definition.
        ("common/mod.rs", "free_port"),
        // Servers whose arguments name their own port: tries again on a
        // bind error, and takes the address from the server's log.
        ("common/mod.rs", "start_advertised"),
        // A server that must refuse to start; a taken port fails the test
        // on a bind error, never passes it.
        (
            "e2e.rs",
            "land_coordination_checks_the_advertise_url_at_startup",
        ),
        // leep-git mirror's own listener: not a Leep server, and it does
        // not log the address it bound.
        ("mirror.rs", "start_url"),
        // The port of a server started only after the mirror, which must
        // find nothing there first; a taken port fails the test on the
        // server's bind error, never passes it.
        (
            "mirror.rs",
            "a_mirror_started_before_its_server_waits_for_it",
        ),
        // The helper's own tests: a port to offer `start_advertised_from`.
        ("harness.rs", "servers_listen_where_their_own_log_says"),
    ];
    let dir = Path::new(env!("CARGO_MANIFEST_DIR")).join("tests");
    let mut todo = vec![dir.clone()];
    let mut found = Vec::new();
    while let Some(d) = todo.pop() {
        for e in std::fs::read_dir(&d).unwrap() {
            let p = e.unwrap().path();
            if p.is_dir() {
                todo.push(p);
                continue;
            }
            if p.extension().is_none_or(|x| x != "rs") {
                continue;
            }
            let rel = p
                .strip_prefix(&dir)
                .unwrap()
                .to_string_lossy()
                .replace('\\', "/");
            let text = std::fs::read_to_string(&p).unwrap();
            for (n, func) in uses_of(&text, "free_port") {
                // This test names it in its messages.
                if !(rel == "harness.rs"
                    && func == "only_the_named_places_pick_a_port_with_free_port")
                {
                    found.push((rel.clone(), func, n));
                }
            }
        }
    }
    let new: Vec<String> = found
        .iter()
        .filter(|(f, func, _)| !KEPT.contains(&(f.as_str(), func.as_str())))
        .map(|(f, func, n)| format!("tests/{f}:{n} (in fn {func})"))
        .collect();
    assert!(
        new.is_empty(),
        "free_port for a port something then binds: start on port 0 and read \
         the address the server logs (Server::start, metrics_addr), or name the \
         place in KEPT with why:\n{}",
        new.join("\n")
    );
    for (f, func) in KEPT {
        assert!(
            found.iter().any(|(g, h, _)| g == f && h == func),
            "KEPT names tests/{f} fn {func}, which no longer uses free_port"
        );
    }
}

/// The lines (1-based) of `text` that name the identifier `name` outside
/// comments, each with the function it is in ("" at the top level): any
/// `fn NAME` opens one, whatever stands before `fn` (`pub(super)`,
/// `const`, `async`, `unsafe`, `extern "C"`).
fn uses_of(text: &str, name: &str) -> Vec<(usize, String)> {
    let ident = |c: char| c.is_alphanumeric() || c == '_';
    let mut out = Vec::new();
    for ((n, line), func) in text.lines().enumerate().zip(functions(text)) {
        let code = code_of(line);
        let mut from = 0;
        while let Some(at) = code[from..].find(name) {
            let start = from + at;
            let end = start + name.len();
            let before = code[..start].chars().next_back();
            let after = code[end..].chars().next();
            if before.is_none_or(|c| !ident(c)) && after.is_none_or(|c| !ident(c)) {
                out.push((n + 1, func));
                break;
            }
            from = end;
        }
    }
    out
}

/// The function each line of `text` is in ("" at the top level), as
/// [`uses_of`] counts them.
fn functions(text: &str) -> Vec<String> {
    let ident = |c: char| c.is_alphanumeric() || c == '_';
    let mut func = String::new();
    let mut out = Vec::new();
    for line in text.lines() {
        let mut rest = code_of(line);
        while let Some(at) = rest.find("fn ") {
            let before = rest[..at].chars().next_back();
            let id: String = rest[at + 3..]
                .trim_start()
                .chars()
                .take_while(|c| ident(*c))
                .collect();
            if before.is_none_or(|c| !ident(c)) && !id.is_empty() {
                func = id;
            }
            rest = &rest[at + 3..];
        }
        out.push(func.clone());
    }
    out
}

/// `line` up to a `//` comment; one inside a string (`"http://..."`) is
/// not one, and a quote in a char literal (`'"'`) opens no string. Block
/// comments and raw strings are not followed, nor is a function nested in
/// another (a use after it counts as the inner one's): the tests do not
/// use them where it would matter.
fn code_of(line: &str) -> &str {
    let b = line.as_bytes();
    let (mut i, mut in_str) = (0, false);
    while i < b.len() {
        match b[i] {
            b'\\' if in_str => i += 1,
            b'"' => in_str = !in_str,
            b'\'' if !in_str => {
                if let Some(n) = char_literal_len(&line[i..]) {
                    i += n;
                    continue;
                }
            }
            b'/' if !in_str && b.get(i + 1) == Some(&b'/') => return &line[..i],
            _ => {}
        }
        i += 1;
    }
    line
}

/// The bytes of the char literal `s` starts with (`'x'`, `'\''`,
/// `'\u{e9}'`), or `None` for a lifetime (`'a`).
fn char_literal_len(s: &str) -> Option<usize> {
    let rest = &s[1..];
    if rest.starts_with('\\') {
        // Every escape's second character is ASCII, and may be the quote.
        return Some(1 + 2 + rest.get(2..)?.find('\'')? + 1);
    }
    let c = rest.chars().next()?;
    rest[c.len_utf8()..]
        .starts_with('\'')
        .then(|| 1 + c.len_utf8() + 1)
}

/// What the guard catches, shown on a stand-in name (the real one here
/// would be a use): a call, a value, an alias, and any `fn` prefix; not
/// comments or longer names.
#[test]
fn the_guard_finds_a_name_by_any_use() {
    let text = r#"
use common::pick_port as pick;
pub(super) fn a() { let p = pick_port(); }
const fn b() -> u16 { 0 }
async fn c() { start_advertised_from(x, y, pick_port, z); }
unsafe fn d() { let f: fn() -> u16 = common::pick_port; }
pub(in crate::x) fn e() {}
// pick_port() in a comment
fn g() { let my_pick_port = 1; let pick_ports = 2; } // pick_port
fn h() { let u = format!("http://127.0.0.1:{}", pick_port()); }
fn i() { let s = "a \" quote"; let p = pick_port(); }
fn j() { let q = '"'; let u = "http://x"; let p = pick_port(); }
fn k<'a>(x: &'a str) { let c = '\''; let e = '\u{e9}'; let u = "http://y"; pick_port(); }
"#;
    let got = uses_of(text, "pick_port");
    assert_eq!(
        got,
        vec![
            (2, String::new()),
            (3, "a".to_string()),
            (5, "c".to_string()),
            (6, "d".to_string()),
            (10, "h".to_string()),
            (11, "i".to_string()),
            (12, "j".to_string()),
            (13, "k".to_string()),
        ]
    );
}

/// What a report of a command that did not end says of its process:
/// running, exited with its output still open (a zombie no one reaped),
/// or gone.
#[cfg(unix)]
#[test]
fn process_state_tells_running_exited_and_gone() {
    if let Err(e) = std::process::Command::new("ps")
        .args(["-o", "stat=", "-p", "1"])
        .output_locked()
    {
        println!("skipped: ps does not run here: {e}");
        return;
    }
    let mut child = std::process::Command::new("sleep")
        .arg("30")
        .spawn_locked()
        .unwrap();
    let pid = child.id();
    let running = process_state(pid);
    assert!(running.contains("still running"), "{running}");
    child.kill().unwrap();
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(10);
    let mut exited = process_state(pid);
    while !exited.contains("not reaped") && std::time::Instant::now() < deadline {
        std::thread::sleep(std::time::Duration::from_millis(20));
        exited = process_state(pid);
    }
    assert!(exited.contains("exited, not reaped"), "{exited}");
    child.wait().unwrap();
    let gone = process_state(pid);
    assert!(gone.contains("gone"), "{gone}");
}

/// Every process start in these tests goes through `StartLocked`
/// (`common::start_lock` says why); a start that bypasses it fails here.
#[test]
fn every_process_start_takes_the_start_lock() {
    let dir = Path::new(env!("CARGO_MANIFEST_DIR")).join("tests");
    let mut todo = vec![dir.clone()];
    let mut found = Vec::new();
    while let Some(d) = todo.pop() {
        for e in std::fs::read_dir(&d).unwrap() {
            let p = e.unwrap().path();
            if p.is_dir() {
                todo.push(p);
                continue;
            }
            if p.extension().is_none_or(|x| x != "rs") {
                continue;
            }
            let rel = p
                .strip_prefix(&dir)
                .unwrap()
                .to_string_lossy()
                .replace('\\', "/");
            let text = std::fs::read_to_string(&p).unwrap();
            for (n, func) in unlocked_starts(&text) {
                // The lock's own start.
                if !(rel == "common/mod.rs" && func == "spawn_locked") {
                    found.push(format!("tests/{rel}:{n} (in fn {func})"));
                }
            }
        }
    }
    assert!(
        found.is_empty(),
        "start processes with spawn_locked, output_locked or status_locked \
         (common::StartLocked), not spawn, output or status:\n{}",
        found.join("\n")
    );
}

/// The lines (1-based) of `text` with a start that bypasses the lock, each
/// with its function: any `.spawn()` or `.output()`, and a `.status()`
/// called on an expression (the end of a builder chain). One called on a
/// name is not counted, so the mirror helper's `m.status()` passes, and so
/// would a `cmd.status()`.
fn unlocked_starts(text: &str) -> Vec<(usize, String)> {
    // Built, so that this file does not hold the patterns it looks for.
    let any = [concat!(".", "spawn", "()"), concat!(".", "output", "()")];
    let chained = concat!(".", "status", "()");
    let ident = |c: char| c.is_alphanumeric() || c == '_';
    let mut out = Vec::new();
    for ((n, line), func) in text.lines().enumerate().zip(functions(text)) {
        let code = code_of(line);
        let mut hit = any.iter().any(|p| code.contains(p));
        let mut from = 0;
        while let Some(at) = code[from..].find(chained) {
            let start = from + at;
            if code[..start].chars().next_back().is_none_or(|c| !ident(c)) {
                hit = true;
            }
            from = start + chained.len();
        }
        if hit {
            out.push((n + 1, func));
        }
    }
    out
}

/// What the start guard catches, on stand-in text.
#[test]
fn the_start_guard_finds_unlocked_starts() {
    let text = [
        "fn a() { Command::new(\"x\").arg(\"y\")",
        concat!("    .", "output", "().unwrap(); }"),
        concat!("fn b() { let c = cmd.", "spawn", "(); }"),
        concat!("fn c() { let s = Command::new(\"k\").", "status", "(); }"),
        concat!("fn d() { let (code, _) = m.", "status", "(); }"),
        "fn e() { cmd.spawn_locked(); cmd.output_locked(); }",
        concat!("fn f() { // a comment naming .", "spawn", "()"),
        "}",
    ]
    .join("\n");
    assert_eq!(
        unlocked_starts(&text),
        vec![
            (2, "a".to_string()),
            (3, "b".to_string()),
            (4, "c".to_string())
        ]
    );
}
