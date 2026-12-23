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
    let mut ports = vec![free_port(), taken];
    let s = Server::start_advertised_from(
        &stores,
        d.path(),
        || ports.pop().unwrap(),
        |port| vec!["--advertise-url".into(), format!("http://127.0.0.1:{port}")],
    );
    assert!(ports.is_empty(), "the taken port was not tried");
    assert_ne!(s.addr.port(), taken);
}
