//! Batched blob downloads (ADR 0111) with the real `leep` and
//! `leep-server`: a move that needs a few small blobs asks for them in one
//! request, and reads the server's features from the headers of the
//! answers it already had (ADR 0120), so it sends no `GET /v1/ready`.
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
        .filter_map(|l| l.rsplit(' ').next()?.parse::<f64>().ok())
        .sum::<f64>() as u64
}

#[cfg(unix)]
#[test]
fn a_move_fetches_a_few_small_blobs_in_one_request_without_ready() {
    let _g = serial();
    let tmp = tempfile::tempdir().unwrap();
    let tmp = tmp.path();
    let stores = Stores::sqlite(&tmp.join("data"));
    let metrics: SocketAddr = format!("127.0.0.1:{}", free_port()).parse().unwrap();
    let server = Server::start_with(
        free_port(),
        &stores,
        tmp,
        &["--metrics-listen", &metrics.to_string()],
    );
    let builder = tmp.join("builder");
    let client = Client::new(&server.url, &tmp.join("cache"));
    client.ok(tmp, &["init", "--ref", "main", builder.to_str().unwrap()]);
    write(&builder, "keep.txt", "k\n");
    client.ok(&builder, &["commit", "-m", "main"]);
    client.ok(&builder, &["land", "--ref", "main"]);

    // A copy of main, with its own cache, so every blob is fetched.
    let wc = tmp.join("wc");
    let fresh = Client::new(&server.url, &tmp.join("cache2"));
    fresh.ok(tmp, &["init", "--ref", "main", wc.to_str().unwrap()]);

    for i in 0..6 {
        write(&builder, &format!("f/{i}.txt"), &format!("file {i}\n"));
    }
    client.ok(&builder, &["commit", "-m", "six files"]);
    client.ok(&builder, &["land", "--create", "--ref", "other"]);

    let count = || {
        (
            answered(metrics, "POST", "/v1/blobs/batch"),
            answered(metrics, "GET", "/v1/blobs/{hash}"),
            answered(metrics, "GET", "/v1/ready"),
        )
    };
    let before = count();
    fresh.ok(&wc, &["switch", "other"]);
    let after = count();
    assert_eq!(
        (after.0 - before.0, after.1 - before.1, after.2 - before.2),
        (1, 0, 0),
        "batches, single gets, ready: {}",
        server.log_text()
    );
    for i in 0..6 {
        assert_eq!(
            fs::read_to_string(wc.join(format!("f/{i}.txt"))).unwrap(),
            format!("file {i}\n")
        );
    }
}
