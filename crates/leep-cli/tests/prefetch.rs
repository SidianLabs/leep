//! Batched downloads as a move makes them (ADR 0111): a few small blobs in
//! one request, more split over a few, and the server's features read from
//! the headers of answers the command already had (ADR 0120), so that no
//! `GET /v1/ready` is sent where they said enough. Each command runs as its
//! own process, since a client keeps the headers it saw for its process.

mod common;

use std::process::{Command, Output};

use common::Mock;
use leep_core::FileKind;

struct Wc {
    dir: tempfile::TempDir,
    cache: tempfile::TempDir,
    url: String,
}

impl Wc {
    fn new(mock: &Mock) -> Wc {
        Wc {
            dir: tempfile::tempdir().unwrap(),
            cache: tempfile::tempdir().unwrap(),
            url: mock.url.clone(),
        }
    }

    fn run(&self, args: &[&str]) -> Output {
        let mut c = Command::new(env!("CARGO_BIN_EXE_leep"));
        for (k, _) in std::env::vars() {
            if k.starts_with("LEEP_") {
                c.env_remove(k);
            }
        }
        c.current_dir(self.dir.path())
            .env("LEEP_CACHE_DIR", self.cache.path())
            .env("LEEP_NO_VERSION_CHECK", "1")
            .arg("--server")
            .arg(&self.url)
            .args(args)
            .output()
            .unwrap()
    }

    fn ok(&self, args: &[&str]) {
        let out = self.run(args);
        assert!(
            out.status.success(),
            "leep {args:?}: {}",
            String::from_utf8_lossy(&out.stderr)
        );
    }
}

/// `main` with one file, and `other` adding `n` files of `size` bytes.
fn seed(mock: &Mock, n: usize, size: usize) {
    let main = mock.seed_on("main", None, &[("keep.txt", "k\n", FileKind::Regular)], &[]);
    let bodies: Vec<(String, String)> = (0..n)
        .map(|i| {
            let mut body = format!("file {i}\n");
            body.extend(std::iter::repeat_n('x', size.saturating_sub(body.len())));
            (format!("f/{i:04}.txt"), body)
        })
        .collect();
    let files: Vec<(&str, &str, FileKind)> = bodies
        .iter()
        .map(|(p, b)| (p.as_str(), b.as_str(), FileKind::Regular))
        .collect();
    mock.seed_on("other", Some(main), &files, &[]);
}

/// What a switch to `other` asked: batch requests, single blob requests,
/// `GET /v1/ready` requests.
fn switch(mock: &Mock, wc: &Wc) -> (usize, usize, usize) {
    let before = {
        let d = mock.data.lock().unwrap();
        (d.batches.len(), d.blob_gets.len(), d.ready_calls)
    };
    wc.ok(&["switch", "other"]);
    let d = mock.data.lock().unwrap();
    (
        d.batches.len() - before.0,
        d.blob_gets.len() - before.1,
        d.ready_calls - before.2,
    )
}

fn start(batch: bool, headers: bool) -> Mock {
    let mock = Mock::start();
    {
        let mut d = mock.data.lock().unwrap();
        d.batch = batch;
        d.feature_headers = headers;
    }
    mock
}

/// A few small blobs come in one request, and the features named in the
/// headers spare the `GET /v1/ready`.
#[test]
fn a_few_small_blobs_come_in_one_request() {
    let mock = start(true, true);
    seed(&mock, 6, 100);
    let wc = Wc::new(&mock);
    wc.ok(&["init"]);
    assert_eq!(switch(&mock, &wc), (1, 0, 0));
    assert_eq!(mock.data.lock().unwrap().batches.last().unwrap().len(), 6);
}

/// Over 64 blobs, or over 1 MiB in all, they are split over a few
/// requests in flight together, as before.
#[test]
fn many_or_large_blobs_are_split() {
    for (n, size) in [(65, 10), (8, 200 * 1024)] {
        let mock = start(true, true);
        seed(&mock, n, size);
        let wc = Wc::new(&mock);
        wc.ok(&["init"]);
        let (batches, gets, ready) = switch(&mock, &wc);
        assert_eq!((gets, ready), (0, 0), "{n} of {size} bytes");
        assert_eq!(batches, 4, "{n} of {size} bytes");
    }
}

/// Exactly 1 MiB in all is past the limit: split.
#[test]
fn exactly_a_mebibyte_is_split() {
    let mock = start(true, true);
    seed(&mock, 64, 16 * 1024);
    let wc = Wc::new(&mock);
    wc.ok(&["init"]);
    assert_eq!(switch(&mock, &wc), (4, 0, 0));
}

/// Just under both limits: still one request.
#[test]
fn sixty_four_blobs_under_a_mebibyte_come_in_one_request() {
    let mock = start(true, true);
    seed(&mock, 64, 16 * 1024 - 100);
    let wc = Wc::new(&mock);
    wc.ok(&["init"]);
    assert_eq!(switch(&mock, &wc), (1, 0, 0));
}

/// Answers without the headers (something in between dropped them): the
/// features are asked for once, and the batch is used.
#[test]
fn without_the_headers_ready_is_asked_once() {
    let mock = start(true, false);
    seed(&mock, 6, 100);
    let wc = Wc::new(&mock);
    wc.ok(&["init"]);
    assert_eq!(switch(&mock, &wc), (1, 0, 1));
}

/// Answers with the version header alone (a proxy dropped the features
/// header): the features are asked for once, and the batch is used.
#[test]
fn with_the_version_header_alone_ready_is_asked_once() {
    let mock = start(true, true);
    mock.data.lock().unwrap().features_header_dropped = true;
    seed(&mock, 6, 100);
    let wc = Wc::new(&mock);
    wc.ok(&["init"]);
    assert_eq!(switch(&mock, &wc), (1, 0, 1));
}

/// A server whose headers do not name batches gets single requests, and
/// no `GET /v1/ready`.
#[test]
fn a_server_without_batches_gets_single_requests() {
    let mock = start(false, true);
    seed(&mock, 6, 100);
    let wc = Wc::new(&mock);
    wc.ok(&["init"]);
    assert_eq!(switch(&mock, &wc), (0, 6, 0));
}
