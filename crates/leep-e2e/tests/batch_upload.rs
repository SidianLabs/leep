//! Batched blob uploads (ADR 0134) with the real `leep` and `leep-server`:
//! a commit of many files sends them in batches, a large file still goes as
//! a single PUT, a small change goes with its changeset in one request
//! (ADR 0150), and a fresh checkout reads back every byte. On SQLite and, when `LEEP_TEST_POSTGRES_URL` is set,
//! Postgres.
#![cfg_attr(not(unix), allow(dead_code))]

mod common;

use std::fs;
use std::net::SocketAddr;

use common::*;

/// Requests the server answered on `route` with `method`, any status.
fn answered(metrics: SocketAddr, method: &str, route: &str) -> u64 {
    let (_, _, body) = http_get(metrics, "/metrics", None);
    body.lines()
        .filter(|l| l.starts_with("leep_http_requests_total{"))
        .filter(|l| l.contains(&format!("method=\"{method}\"")))
        .filter(|l| l.contains(&format!("route=\"{route}\"")))
        .map(|l| {
            assert!(l.contains("status=\"2"), "not a success: {l}");
            l.rsplit(' ').next().unwrap().parse::<f64>().unwrap() as u64
        })
        .sum()
}

fn commits_in_batches(stores: &Stores, tmp: &std::path::Path) {
    let server = Server::start_with(0, stores, tmp, &["--metrics-listen", "127.0.0.1:0"]);
    let metrics = server.metrics_addr.unwrap();
    let wc = tmp.join("wc");
    let client = Client::new(&server.url, &tmp.join("cache"));
    client.ok(tmp, &["init", "--ref", "main", wc.to_str().unwrap()]);
    for i in 0..40 {
        write(&wc, &format!("src/f{i}.txt"), &format!("file {i}\n"));
    }
    let big: String = "0123456789abcdef".repeat(70_000);
    write(&wc, "big.txt", &big);
    let uploads = |m| answered(metrics, "POST", m);
    let puts = || answered(metrics, "PUT", "/v1/blobs/{hash}");

    client.ok(&wc, &["commit", "-m", "many files"]);
    client.ok(&wc, &["land", "--ref", "main"]);
    assert_eq!(uploads("/v1/blobs/upload"), 1, "{}", server.log_text());
    assert_eq!(puts(), 1, "only the file over 1 MiB went alone");

    // One changed file: it goes with its changeset, and alone without that.
    let creates = uploads("/v1/changesets");
    write(&wc, "src/f0.txt", "changing\n");
    client.ok(&wc, &["commit", "-m", "one file, one request"]);
    assert_eq!((uploads("/v1/submit"), puts()), (1, 1));
    assert_eq!(uploads("/v1/changesets"), creates);
    write(&wc, "src/f0.txt", "changed\n");
    let out = client
        .cmd(&wc)
        .env("LEEP_SUBMIT", "0")
        .args(["commit", "-m", "one file"])
        .output_locked()
        .unwrap();
    assert_ok(&out, "commit without a submit");
    assert_eq!((uploads("/v1/blobs/upload"), puts()), (1, 2));
    assert_eq!(uploads("/v1/changesets"), creates + 1);

    // Turned off: single PUTs only.
    write(&wc, "src/f1.txt", "changed 1\n");
    write(&wc, "src/f2.txt", "changed 2\n");
    let out = client
        .cmd(&wc)
        .env("LEEP_SUBMIT", "0")
        .env("LEEP_BLOB_UPLOAD_BATCH", "0")
        .args(["commit", "-m", "two files"])
        .output_locked()
        .unwrap();
    assert_ok(&out, "commit without batches");
    assert_eq!((uploads("/v1/blobs/upload"), puts()), (1, 4));
    assert_eq!(uploads("/v1/submit"), 1);
    client.ok(&wc, &["land", "--ref", "main"]);

    // A cold checkout elsewhere reads back every byte.
    let other = tmp.join("other");
    let fresh = Client::new(&server.url, &tmp.join("cache2"));
    fresh.ok(tmp, &["init", "--ref", "main", other.to_str().unwrap()]);
    assert_eq!(fs::read_to_string(other.join("big.txt")).unwrap(), big);
    for i in 3..40 {
        assert_eq!(
            fs::read_to_string(other.join(format!("src/f{i}.txt"))).unwrap(),
            format!("file {i}\n")
        );
    }
    assert_eq!(
        fs::read_to_string(other.join("src/f0.txt")).unwrap(),
        "changed\n"
    );
}

#[test]
fn a_commit_sends_many_files_in_batches_on_sqlite() {
    let _g = serial();
    let tmp = tempfile::tempdir().unwrap();
    let stores = Stores::sqlite(&tmp.path().join("data"));
    commits_in_batches(&stores, tmp.path());
}

#[test]
fn a_commit_sends_many_files_in_batches_on_postgres() {
    let _g = serial();
    let Some(db) = PgDb::create("leep_e2e") else {
        return;
    };
    let tmp = tempfile::tempdir().unwrap();
    let stores = Stores::with_meta(&tmp.path().join("data"), db.url.clone());
    commits_in_batches(&stores, tmp.path());
}
