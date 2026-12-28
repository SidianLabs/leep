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
    leep_within(home, dir, url, None, args)
}

/// [`leep`] with status's limit set to `within` ms, else the default.
fn leep_within(home: &Path, dir: &Path, url: &str, within: Option<u64>, args: &[&str]) -> Output {
    let mut c = Command::new(env!("CARGO_BIN_EXE_leep"));
    for (k, _) in std::env::vars() {
        if k.starts_with("LEEP_") {
            c.env_remove(k);
        }
    }
    if let Some(ms) = within {
        c.env("LEEP_DEBUG_STATUS_WITHIN_MS", ms.to_string());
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

    // A server that answers: nothing is cut off, however slow this machine.
    let out = leep_within(home.path(), wc.path(), &mock.url, Some(60_000), &["status"]);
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
    assert!(took < Duration::from_secs(45), "{took:?}");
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

/// The renames in `leep --json status`'s answer, as `from -> to`.
fn renames(v: &serde_json::Value) -> Vec<String> {
    let none = Vec::new();
    v["renames"]
        .as_array()
        .unwrap_or(&none)
        .iter()
        .map(|r| {
            format!(
                "{} -> {}",
                r["from"].as_str().unwrap(),
                r["to"].as_str().unwrap()
            )
        })
        .collect()
}

/// When the limit cuts the content of one deleted file, another deleted
/// file whose content came is not paired with the added file a full answer
/// gives to the first: status shows the exact renames only, and is late. So
/// too, without a late line, when the server is down and only one of the
/// contents is in the cache.
#[test]
fn a_cut_content_gives_the_exact_renames_only() {
    let a: String = (0..20)
        .map(|i| format!("line {i} of the old file\n"))
        .collect();
    let mut x = a.clone();
    x.push_str("one more line\n");
    // `b` shares most of `a`'s lines and is fetched first (by its hash), so
    // with `a`'s content missing it would pair with `x`.
    let shared: String = (0..14)
        .map(|i| format!("line {i} of the old file\n"))
        .collect();
    let b = (0..)
        .map(|n| format!("{shared}other {n}\n"))
        .find(|b| {
            leep_core::Hash::of_blob(b.as_bytes()).as_bytes()
                < leep_core::Hash::of_blob(a.as_bytes()).as_bytes()
        })
        .unwrap();
    let mock = Mock::start();
    mock.seed(
        None,
        &[
            ("a.txt", &a, FileKind::Regular),
            ("b.txt", &b, FileKind::Regular),
            ("e.txt", "exact\n", FileKind::Regular),
        ],
        &[],
    );
    let home = tempfile::tempdir().unwrap();
    let wc = tempfile::tempdir().unwrap();
    let out = leep(home.path(), wc.path(), &mock.url, &["init", "."]);
    assert!(out.status.success(), "{}", text(&out.stderr));
    // The deleted files' contents come from the server, not the cache.
    let _ = std::fs::remove_dir_all(home.path().join("cache"));
    std::fs::remove_file(wc.path().join("a.txt")).unwrap();
    std::fs::remove_file(wc.path().join("b.txt")).unwrap();
    std::fs::write(wc.path().join("x.txt"), &x).unwrap();
    std::fs::rename(wc.path().join("e.txt"), wc.path().join("f.txt")).unwrap();
    let a_hash = leep_core::Hash::of_blob(a.as_bytes());
    let cut = || {
        let mut d = mock.data.lock().unwrap();
        d.blob_faults
            .insert(a_hash, [common::BlobFault::Frozen].into_iter().collect());
    };

    cut();
    let out = leep_within(
        home.path(),
        wc.path(),
        &mock.url,
        Some(3_000),
        &["--json", "status"],
    );
    assert!(out.status.success(), "{}", text(&out.stderr));
    let v: serde_json::Value = serde_json::from_slice(&out.stdout).unwrap();
    assert_eq!(renames(&v), ["e.txt -> f.txt"], "{v}");
    assert_eq!(v["server_late"], true, "{v}");
    cut();
    let out = leep_within(home.path(), wc.path(), &mock.url, Some(3_000), &["status"]);
    let said = text(&out.stdout);
    assert!(
        !said.contains("-> x.txt") && said.contains("e.txt -> f.txt"),
        "{said}"
    );
    assert!(said.lines().last().unwrap().starts_with(LATE), "{said}");

    // `b.txt`'s content is in the cache now and `a.txt`'s is not. With the
    // server down, the exact renames alone again, and nothing said about
    // the server: an offline status stays as it was.
    let down = {
        let l = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        format!("http://{}", l.local_addr().unwrap())
    };
    let out = leep_within(
        home.path(),
        wc.path(),
        &down,
        Some(60_000),
        &["--json", "status"],
    );
    assert!(out.status.success(), "{}", text(&out.stderr));
    let v: serde_json::Value = serde_json::from_slice(&out.stdout).unwrap();
    assert_eq!(renames(&v), ["e.txt -> f.txt"], "{v}");
    assert!(v.get("server_late").is_none(), "{v}");

    // With every content: the full answer. A fault the cut runs left
    // unused (a slow machine that ran out its time before asking) goes.
    mock.data.lock().unwrap().blob_faults.clear();
    let out = leep_within(
        home.path(),
        wc.path(),
        &mock.url,
        Some(60_000),
        &["--json", "status"],
    );
    let v: serde_json::Value = serde_json::from_slice(&out.stdout).unwrap();
    assert_eq!(renames(&v), ["e.txt -> f.txt", "a.txt -> x.txt"], "{v}");
    assert!(v.get("server_late").is_none(), "{v}");
}

/// A server too busy to answer (429) does not drop what status would add
/// without a word: it is asked again when `Retry-After` fits in the time
/// left, and otherwise status says that it was not answered.
#[test]
fn a_busy_server_is_asked_again_or_said_to_be_late() {
    let mock = Mock::start();
    let head = mock.seed(None, &[("a.txt", "a\n", FileKind::Regular)], &[]);
    let home = tempfile::tempdir().unwrap();
    let wc = tempfile::tempdir().unwrap();
    let out = leep(home.path(), wc.path(), &mock.url, &["init", "."]);
    assert!(out.status.success(), "{}", text(&out.stderr));
    std::fs::write(wc.path().join("a.txt"), "a, changed\n").unwrap();
    let base = format!("base {} (target main)", &head.to_string()[..12]);
    let status = || {
        let out = leep_within(home.path(), wc.path(), &mock.url, Some(60_000), &["status"]);
        assert!(out.status.success(), "{}", text(&out.stderr));
        text(&out.stdout)
    };
    let full = status();
    assert!(full.contains(&base) && !full.contains(LATE), "{full}");

    // Busy once, and asked again after the second it asks for.
    {
        let mut d = mock.data.lock().unwrap();
        (d.busy_reads, d.busy_retry_after) = (1, Some(1));
    }
    assert_eq!(status(), full);
    assert_eq!(mock.data.lock().unwrap().busy_reads, 0, "it was busy once");

    // Busy for longer than status's limit: said, without waiting it out.
    {
        let mut d = mock.data.lock().unwrap();
        (d.busy_reads, d.busy_retry_after) = (1000, Some(3600));
    }
    let started = Instant::now();
    let said = status();
    assert!(
        started.elapsed() < Duration::from_secs(45),
        "{:?}",
        started.elapsed()
    );
    assert!(said.contains("a.txt"), "{said}");
    assert!(said.lines().last().unwrap().starts_with(LATE), "{said}");

    // `Retry-After: 0` is waited out a little all the same: within a limit
    // of 1 s, a few reads, not as many as the server can answer.
    {
        let mut d = mock.data.lock().unwrap();
        (d.busy_reads, d.busy_retry_after) = (100_000, Some(0));
    }
    let out = leep_within(home.path(), wc.path(), &mock.url, Some(1_000), &["status"]);
    assert!(out.status.success(), "{}", text(&out.stderr));
    let said = text(&out.stdout);
    assert!(said.lines().last().unwrap().starts_with(LATE), "{said}");
    let reads = 100_000 - mock.data.lock().unwrap().busy_reads;
    assert!((1..=20).contains(&reads), "{reads} reads in 1 s");
}
