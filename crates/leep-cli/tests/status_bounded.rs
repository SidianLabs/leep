//! `status` works without the server (CLI.md), so all its server questions
//! share one limit: against a server that accepts connections and never
//! answers it prints what it knows, and a line that the server did not
//! answer in time, instead of waiting out each request's own timeout.

mod common;

use std::path::Path;
use std::process::{Command, Output};
use std::time::{Duration, Instant};

use common::Mock;
use leep_core::FileKind;

fn leep(home: &Path, dir: &Path, url: &str, args: &[&str]) -> Output {
    let mut c = Command::new(env!("CARGO_BIN_EXE_leep"));
    for (k, _) in std::env::vars() {
        if k.starts_with("LEEP_") {
            c.env_remove(k);
        }
    }
    c.current_dir(dir)
        .env("HOME", home)
        .env("XDG_CONFIG_HOME", home.join("config"))
        .env("APPDATA", home.join("config"))
        .env("LEEP_CACHE_DIR", home.join("cache"))
        .env("LEEP_AUTHOR", "tester")
        .env("NO_COLOR", "1")
        .args(["--server", url])
        .args(args)
        .output()
        .unwrap()
}

fn text(b: &[u8]) -> String {
    String::from_utf8_lossy(b).into_owned()
}

/// A server that accepts every connection and never answers.
fn silent() -> String {
    let l = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let url = format!("http://{}", l.local_addr().unwrap());
    std::thread::spawn(move || {
        let mut kept = Vec::new();
        for c in l.incoming() {
            kept.push(c);
        }
    });
    url
}

const LATE: &str = "the server did not answer in time";

#[test]
fn a_silent_server_holds_status_up_for_its_limit_only() {
    let mock = Mock::start();
    let head = mock.seed(
        None,
        &[
            ("a.txt", "a\n", FileKind::Regular),
            ("b.txt", "b\n", FileKind::Regular),
        ],
        &[],
    );
    let home = tempfile::tempdir().unwrap();
    let wc = tempfile::tempdir().unwrap();
    let out = leep(home.path(), wc.path(), &mock.url, &["init", "."]);
    assert!(out.status.success(), "{}", text(&out.stderr));
    std::fs::write(wc.path().join("c.txt"), "c\n").unwrap();
    std::fs::write(wc.path().join("a.txt"), "a, changed\n").unwrap();
    let base = format!("base {} (target main)", &head.to_string()[..12]);

    // A server that answers: nothing is cut off.
    let out = leep(home.path(), wc.path(), &mock.url, &["status"]);
    assert!(out.status.success(), "{}", text(&out.stderr));
    let said = text(&out.stdout);
    assert!(said.contains(&base) && !said.contains(LATE), "{said}");

    let silent = silent();
    let started = Instant::now();
    let out = leep(home.path(), wc.path(), &silent, &["status"]);
    let took = started.elapsed();
    assert!(out.status.success(), "{}", text(&out.stderr));
    let said = text(&out.stdout);
    // The limit is 5 s; a request's own timeout is 60 s.
    assert!(took < Duration::from_secs(15), "{took:?}");
    assert!(said.contains(&base), "{said}");
    assert!(said.contains("a.txt") && said.contains("c.txt"), "{said}");
    assert!(
        said.lines().last().unwrap().starts_with(LATE),
        "the late line comes last: {said}"
    );

    let out = leep(home.path(), wc.path(), &silent, &["--json", "status"]);
    assert!(out.status.success(), "{}", text(&out.stderr));
    let v: serde_json::Value = serde_json::from_slice(&out.stdout).unwrap();
    assert_eq!(v["server_late"], true, "{v}");
    assert_eq!(v["changes"].as_array().unwrap().len(), 2, "{v}");
    assert_eq!(v["base"], head.to_string());
}
