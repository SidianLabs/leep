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
/// `--metrics-listen 127.0.0.1:0`). Only the places named here keep it on
/// purpose; a new one fails this test.
#[test]
fn only_the_named_places_pick_a_port_with_free_port() {
    // (file under tests/, enclosing function): why it stays.
    const KEPT: &[(&str, &str)] = &[
        // A server that must refuse to start; a taken port fails the test
        // on a bind error, never passes it.
        (
            "e2e.rs",
            "land_coordination_checks_the_advertise_url_at_startup",
        ),
        // leep-git mirror's own listener: not a Leep server, and it does
        // not log the address it bound.
        ("mirror.rs", "start_env"),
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
            let rel = p
                .strip_prefix(&dir)
                .unwrap()
                .to_string_lossy()
                .replace('\\', "/");
            // The helper itself, and this file's tests of it.
            if p.extension().is_none_or(|x| x != "rs")
                || rel.starts_with("common/")
                || rel == "harness.rs"
            {
                continue;
            }
            let text = std::fs::read_to_string(&p).unwrap();
            let mut func = String::new();
            for (n, line) in text.lines().enumerate() {
                if let Some(rest) = line.trim_start().split("fn ").nth(1).filter(|_| {
                    let t = line.trim_start();
                    t.starts_with("fn ")
                        || t.starts_with("pub fn ")
                        || t.starts_with("pub(crate) fn ")
                }) {
                    func = rest.split(['(', '<']).next().unwrap_or("").to_string();
                }
                if line.contains("free_port()") {
                    found.push((rel.clone(), func.clone(), n + 1));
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
        "free_port() for a port something then binds: start on port 0 and read \
         the address the server logs (Server::start, metrics_addr), or name the \
         place in KEPT with why:\n{}",
        new.join("\n")
    );
    for (f, func) in KEPT {
        assert!(
            found.iter().any(|(g, h, _)| g == f && h == func),
            "KEPT names tests/{f} fn {func}, which no longer uses free_port()"
        );
    }
}
