//! The client guards itself: a request that writes, from a process whose
//! current directory is inside a marked checkout, is refused before it
//! connects, with nothing armed by the CLI. This is what stops `leep-mcp`
//! and `leep-git`, which build a `Client` directly. Under cargo, a write to
//! a server on loopback is let through, so tests run in a marked checkout.
//!
//! Each case runs in a child (this binary, [`client_helper`]), since the
//! current directory and `CARGO_MANIFEST_DIR` are the process's.

use std::collections::BTreeMap;
use std::net::TcpListener;
use std::path::Path;
use std::process::Command;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::Arc;

use leep_cli::client::{Client, Submitted};
use leep_core::api::{CasRefRequest, LandRequest, SubmitLand};
use leep_core::{Changeset, ChangesetId, Hash};

fn counting_server() -> (String, Arc<AtomicUsize>) {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let url = format!("http://{}", listener.local_addr().unwrap());
    let count = Arc::new(AtomicUsize::new(0));
    let seen = count.clone();
    std::thread::spawn(move || {
        for conn in listener.incoming() {
            seen.fetch_add(1, Ordering::SeqCst);
            drop(conn);
        }
    });
    (url, count)
}

fn cas() -> CasRefRequest {
    CasRefRequest {
        expected: None,
        new: Some(ChangesetId(Hash::of_blob(b"x"))),
        operation: None,
        message: None,
    }
}

fn submit(client: &Client) -> leep_cli::error::Result<Submitted> {
    let cs = Changeset {
        parents: vec![],
        author: "a".into(),
        timestamp: 1,
        message: "m".into(),
        changes: BTreeMap::new(),
        extra: BTreeMap::new(),
    };
    let land = SubmitLand {
        land: LandRequest {
            changeset: cs.id(),
            target_ref: "main".into(),
            create: None,
            land_id: None,
        },
        stop_on_notices: false,
    };
    client.submit(&cs, &BTreeMap::new(), None, Some(&land))
}

/// Not a test: with `PRIVATE_HELPER_URL` set, writes through a `Client` to
/// it (a ref, a blob, a change in one request), reads once, and prints what was refused.
#[test]
fn client_helper() {
    let Ok(url) = std::env::var("PRIVATE_HELPER_URL") else {
        return;
    };
    let client = Client::new(&url);
    let said = |r: Result<(), String>| match r {
        Err(e) if e.contains("this checkout is private") => "refused",
        _ => "sent",
    };
    let a = said(
        client
            .cas_ref("main", &cas())
            .map(|_| ())
            .map_err(|e| e.to_string()),
    );
    let b = said(
        client
            .put_blob(&Hash::of_blob(b"y"), b"y".to_vec())
            .map_err(|e| e.to_string()),
    );
    // The refusal itself, not a land that may have happened.
    let c = said(submit(&client).map(|_| ()).map_err(|e| e.to_string()));
    let _ = client.get_ref("main");
    println!("HELPER {a} {b} {c}");
}

/// Runs [`client_helper`] in `dir` against `url`, with or without cargo's
/// variable; returns its three answers.
fn helper(dir: &Path, url: &str, cargo: bool) -> String {
    let mut c = Command::new(std::env::current_exe().unwrap());
    c.args([
        "--exact",
        "client_helper",
        "--nocapture",
        "--test-threads",
        "1",
    ])
    .current_dir(dir)
    .env("PRIVATE_HELPER_URL", url);
    if !cargo {
        c.env_remove("CARGO_MANIFEST_DIR");
    }
    let out = c.output().unwrap();
    let text = String::from_utf8_lossy(&out.stdout);
    let line = text
        .lines()
        .find_map(|l| l.split_once("HELPER ").map(|(_, r)| r));
    line.unwrap_or_else(|| panic!("{text}{}", String::from_utf8_lossy(&out.stderr)))
        .to_string()
}

#[test]
fn a_client_in_a_marked_directory_sends_no_write() {
    let dir = tempfile::tempdir().unwrap();
    std::fs::create_dir(dir.path().join(".leep")).unwrap();
    let deep = dir.path().join("a/b");
    std::fs::create_dir_all(&deep).unwrap();
    // A base URL with a path of its own, as a server for one repository has.
    let (url, connections) = counting_server();
    let url = format!("{url}/repo");

    // Not marked: the writes are sent (and fail; the server only counts).
    assert_eq!(helper(&deep, &url, false), "sent sent sent");
    let before = connections.load(Ordering::SeqCst);
    assert!(before >= 3);

    std::fs::write(dir.path().join(".leep/private.json"), "{\"since\": 1}").unwrap();
    // Marked, not under cargo: refused, and only the read connects, three
    // times since the server drops it (a lost read is sent again twice).
    assert_eq!(helper(&deep, &url, false), "refused refused refused");
    assert_eq!(connections.load(Ordering::SeqCst), before + 3);
    // Under cargo, to a server on loopback: a test's own server, let through.
    assert_eq!(helper(&deep, &url, true), "sent sent sent");
    assert!(connections.load(Ordering::SeqCst) >= before + 4);
    // Under cargo, to a server elsewhere: refused before any lookup.
    assert_eq!(
        helper(&deep, "http://leep-test.invalid/repo", true),
        "refused refused refused"
    );
    let localhost = url.replace("127.0.0.1", "localhost");
    assert_eq!(helper(&deep, &localhost, true), "sent sent sent");
}

/// A `.leep` that cannot be searched may hold a mark: refused.
#[cfg(unix)]
#[test]
fn an_unsearchable_leep_counts_as_marked() {
    use std::os::unix::fs::PermissionsExt;
    let dir = tempfile::tempdir().unwrap();
    let leep = dir.path().join(".leep");
    std::fs::create_dir(&leep).unwrap();
    std::fs::set_permissions(&leep, std::fs::Permissions::from_mode(0o000)).unwrap();
    let blocked = std::fs::symlink_metadata(leep.join("private.json"))
        .is_err_and(|e| e.kind() == std::io::ErrorKind::PermissionDenied);
    let (url, _) = counting_server();
    let got = helper(dir.path(), &url, false);
    std::fs::set_permissions(&leep, std::fs::Permissions::from_mode(0o755)).unwrap();
    if blocked {
        assert_eq!(got, "refused refused refused");
    } // As root nothing is denied, and there is nothing to test.
}
