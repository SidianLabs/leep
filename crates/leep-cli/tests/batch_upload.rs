//! Commits send their new blobs in batches (`POST /v1/blobs/upload`, ADR
//! 0134) to a server that takes them, and one `PUT` each otherwise.

mod common;

use std::collections::HashSet;
use std::process::{Command, Output};
use std::time::Duration;

use common::Mock;
use leep_core::{FileKind, Hash};

struct Wc {
    mock: Mock,
    cache: tempfile::TempDir,
    dir: tempfile::TempDir,
}

const REFUSED: &str = "refused a batch of blobs";

impl Wc {
    /// A checkout of a one-file `main`, against a server that takes
    /// batches or not.
    fn new(batches: bool) -> Wc {
        let mock = Mock::start();
        mock.seed(None, &[("a.txt", "a\n", FileKind::Regular)], &[]);
        mock.data.lock().unwrap().upload_batch = batches;
        let wc = Wc {
            mock,
            cache: tempfile::tempdir().unwrap(),
            dir: tempfile::tempdir().unwrap(),
        };
        ok(&wc.run(&["init"], &[]));
        wc
    }

    fn run(&self, args: &[&str], env: &[(&str, &str)]) -> Output {
        let mut c = Command::new(env!("CARGO_BIN_EXE_leep"));
        for (k, _) in std::env::vars() {
            if k.starts_with("LEEP_") {
                c.env_remove(k);
            }
        }
        c.current_dir(self.dir.path())
            .env("LEEP_CACHE_DIR", self.cache.path())
            .envs(env.iter().copied())
            .arg("--server")
            .arg(&self.mock.url)
            .args(args)
            .output()
            .unwrap()
    }

    /// Write `n` small files with distinct contents; their hashes.
    fn write_small(&self, n: usize) -> HashSet<Hash> {
        std::fs::create_dir_all(self.dir.path().join("many")).unwrap();
        (0..n)
            .map(|i| {
                let body = format!("file {i}\n");
                std::fs::write(self.dir.path().join(format!("many/f{i}.txt")), &body).unwrap();
                Hash::of_blob(body.as_bytes())
            })
            .collect()
    }

    fn commit(&self) -> Output {
        self.run(&["commit", "-m", "x"], &[])
    }

    fn uploaded(&self) -> Vec<Hash> {
        let d = self.mock.data.lock().unwrap();
        d.uploads.iter().flatten().copied().collect()
    }
}

fn ok(out: &Output) -> String {
    assert!(
        out.status.success(),
        "exit {:?}\nstdout: {}\nstderr: {}",
        out.status.code(),
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    );
    String::from_utf8_lossy(&out.stderr).into_owned()
}

#[test]
fn a_commit_of_many_files_sends_them_in_batches() {
    let wc = Wc::new(true);
    let small = wc.write_small(50);
    // A blob over 1 MiB goes on its own, as a PUT.
    let big = vec![b'x'; (1 << 20) + 1];
    std::fs::write(wc.dir.path().join("big.bin"), &big).unwrap();
    let err = ok(&wc.commit());
    assert!(!err.contains(REFUSED), "{err}");
    let d = wc.mock.data.lock().unwrap();
    assert_eq!(d.uploads.len(), 1, "one batch for 50 small files");
    let sent: HashSet<Hash> = d.uploads[0].iter().copied().collect();
    assert_eq!(sent, small);
    assert_eq!(d.puts, vec![Hash::of_blob(&big)]);
    for h in &small {
        assert!(d.blobs.contains_key(h));
    }
}

#[test]
fn batches_split_at_the_record_cap_and_each_blob_goes_once() {
    let wc = Wc::new(true);
    let n = leep_core::api::MAX_BLOB_UPLOAD_BATCH + 10;
    let small = wc.write_small(n);
    ok(&wc.commit());
    let d = wc.mock.data.lock().unwrap();
    let mut sizes: Vec<usize> = d.uploads.iter().map(Vec::len).collect();
    sizes.sort();
    assert_eq!(sizes, [10, leep_core::api::MAX_BLOB_UPLOAD_BATCH]);
    drop(d);
    let sent = wc.uploaded();
    assert_eq!(sent.len(), n, "no blob twice");
    assert_eq!(sent.into_iter().collect::<HashSet<_>>(), small);
    assert!(wc.mock.data.lock().unwrap().puts.is_empty());
}

#[test]
fn a_server_without_batches_gets_one_put_per_blob() {
    let wc = Wc::new(false);
    let small = wc.write_small(20);
    ok(&wc.commit());
    let d = wc.mock.data.lock().unwrap();
    assert!(d.uploads.is_empty(), "the client never tried a batch");
    assert_eq!(d.puts.iter().copied().collect::<HashSet<_>>(), small);
}

#[test]
fn batches_can_be_turned_off() {
    let wc = Wc::new(true);
    let small = wc.write_small(20);
    ok(&wc.run(&["commit", "-m", "x"], &[("LEEP_BLOB_UPLOAD_BATCH", "0")]));
    let d = wc.mock.data.lock().unwrap();
    assert!(d.uploads.is_empty());
    assert_eq!(d.puts.iter().copied().collect::<HashSet<_>>(), small);
}

/// A refusal of the path or the size (a proxy's 413, or a 404, 405 or 411
/// that no Leep server wrote) is said once, the refused batch is not sent
/// again, and every blob still arrives, one PUT each.
#[test]
fn a_refused_batch_falls_back_to_single_puts() {
    for status in [413u16, 404, 405, 411] {
        let wc = Wc::new(true);
        wc.mock.data.lock().unwrap().upload_refuse = Some(status);
        let small = wc.write_small(leep_core::api::MAX_BLOB_UPLOAD_BATCH + 10);
        let err = ok(&wc.commit());
        assert_eq!(err.matches(REFUSED).count(), 1, "{status}: {err}");
        assert!(err.contains(&format!("HTTP {status}")), "{status}: {err}");
        let sent = wc.uploaded();
        let distinct: HashSet<Hash> = sent.iter().copied().collect();
        assert_eq!(sent.len(), distinct.len(), "{status}: a batch went twice");
        let d = wc.mock.data.lock().unwrap();
        assert_eq!(
            d.puts.iter().copied().collect::<HashSet<_>>(),
            small,
            "{status}"
        );
        assert_eq!(d.puts.len(), small.len(), "{status}: one PUT per blob");
    }
}

/// Any other failure of a batch is the commit's failure, as for a PUT.
#[test]
fn a_failed_batch_fails_the_commit() {
    let wc = Wc::new(true);
    wc.mock.data.lock().unwrap().upload_refuse = Some(500);
    wc.write_small(20);
    let out = wc.commit();
    assert!(!out.status.success());
    let err = String::from_utf8_lossy(&out.stderr);
    assert!(!err.contains(REFUSED), "{err}");
    assert!(wc.mock.data.lock().unwrap().puts.is_empty());
}

/// A batch waits for a slow server rather than giving up at a fixed short
/// timeout: the timeout grows with the body (`batch_timeout`).
#[test]
fn a_slow_server_still_takes_the_batch() {
    let wc = Wc::new(true);
    wc.mock.data.lock().unwrap().upload_delay = Some(Duration::from_secs(3));
    let small = wc.write_small(20);
    ok(&wc.commit());
    assert_eq!(wc.uploaded().into_iter().collect::<HashSet<_>>(), small);
}

/// Write `n` files of `size` bytes with distinct contents.
fn write_sized(wc: &Wc, n: usize, size: usize) {
    std::fs::create_dir_all(wc.dir.path().join("big")).unwrap();
    for i in 0..n {
        let mut body = format!("file {i}\n").into_bytes();
        body.resize(size, b'x');
        std::fs::write(wc.dir.path().join(format!("big/f{i}.txt")), body).unwrap();
    }
}

/// Batch timeouts divided by this, so a slow link takes seconds, not
/// minutes: a batch of 1,024 files of 200 bytes gets 0.74 s.
const SCALE: (&str, &str) = ("LEEP_UPLOAD_BATCH_TIMEOUT_SCALE", "50");

const TIMED_OUT: &str = "a batch of blobs timed out";

/// An uplink too slow for four batches at once but fast enough for one:
/// the batches that time out are sent again one at a time, and the commit
/// finishes with every blob stored once in a batch.
#[test]
fn a_slow_uplink_narrows_to_one_batch_and_finishes() {
    let wc = Wc::new(true);
    // About 241 KiB a batch, against a 0.74 s timeout each. A batch alone
    // takes 0.27 s, 2.8 times within it: a busy runner only makes that side
    // slower. Four at once cannot take under 1.07 s, 1.45 times over it,
    // since the mock paces the link they share however fast the runner.
    wc.mock.data.lock().unwrap().upload_link = Some(900 * 1024);
    write_sized(&wc, 4 * leep_core::api::MAX_BLOB_UPLOAD_BATCH, 200);
    let err = ok(&wc.run(&["commit", "-m", "x"], &[SCALE]));
    assert!(
        err.contains(&format!(
            "{TIMED_OUT} (a slow link?); sending one batch at a time"
        )),
        "{err}"
    );
    assert_eq!(err.matches(TIMED_OUT).count(), 1, "one step down: {err}");
    let d = wc.mock.data.lock().unwrap();
    assert!(d.puts.is_empty(), "{} PUTs", d.puts.len());
    let stored: HashSet<Hash> = d.blobs.keys().copied().collect();
    assert!(stored.len() >= 4 * leep_core::api::MAX_BLOB_UPLOAD_BATCH);
}

/// An uplink too slow even for one batch: after one batch at a time also
/// times out, the rest go with a PUT each (whose time is not scaled), and
/// the commit still finishes.
#[test]
fn an_uplink_too_slow_for_one_batch_falls_back_to_single_puts() {
    let wc = Wc::new(true);
    // A batch alone takes 1.6 s against 0.74 s.
    wc.mock.data.lock().unwrap().upload_link = Some(150 * 1024);
    write_sized(&wc, 4 * leep_core::api::MAX_BLOB_UPLOAD_BATCH, 200);
    let err = ok(&wc.run(&["commit", "-m", "x"], &[SCALE]));
    assert!(err.contains("sending one batch at a time"), "{err}");
    assert!(
        err.contains(&format!(
            "{TIMED_OUT} (a slow link?); sending the rest one at a time"
        )),
        "{err}"
    );
    assert!(
        !err.contains("smaller batches"),
        "a 241 KiB batch skips that step: {err}"
    );
    let d = wc.mock.data.lock().unwrap();
    assert!(!d.puts.is_empty());
    assert!(d.blobs.len() >= 4 * leep_core::api::MAX_BLOB_UPLOAD_BATCH);
}

/// A server that answers a batch with fewer blobs stored than were sent
/// fails the commit rather than leaving it to the create to find out.
#[test]
fn a_short_stored_count_fails_the_commit() {
    let wc = Wc::new(true);
    wc.mock.data.lock().unwrap().upload_short = true;
    wc.write_small(20);
    let out = wc.commit();
    assert!(!out.status.success());
    let err = String::from_utf8_lossy(&out.stderr);
    assert!(
        err.contains("the server stored 19 of the 20 blobs of a batch"),
        "{err}"
    );
}

/// A one-file commit sends what it did before: one PUT, and no extra
/// request to learn the server's features.
#[test]
fn a_one_file_commit_sends_one_put_and_nothing_more() {
    let wc = Wc::new(true);
    let before = wc.mock.data.lock().unwrap().ready_calls;
    wc.write_small(1);
    ok(&wc.commit());
    let d = wc.mock.data.lock().unwrap();
    assert!(d.uploads.is_empty());
    assert_eq!(d.puts.len(), 1);
    assert_eq!(d.ready_calls, before);
}

/// A private checkout sends no batch, whatever the server takes.
#[test]
fn a_private_checkout_sends_no_batch() {
    let wc = Wc::new(true);
    ok(&wc.run(&["private", "on"], &[]));
    wc.write_small(50);
    let out = wc.commit();
    assert!(!out.status.success());
    let err = String::from_utf8_lossy(&out.stderr);
    assert!(err.contains("this checkout is private"), "{err}");
    let d = wc.mock.data.lock().unwrap();
    assert!(d.uploads.is_empty());
    assert!(d.puts.is_empty());
}

/// A batch that fails for good stops the others at their next request: one
/// refused batch sending its 1,024 blobs one by one gives up once the other
/// batch's answer fails the commit, instead of sending them all first.
#[test]
fn a_failed_batch_stops_the_single_puts_of_another() {
    let wc = Wc::new(true);
    {
        let mut d = wc.mock.data.lock().unwrap();
        d.upload_refuse_next = 1;
        d.upload_short = true;
        d.upload_delay = Some(std::time::Duration::from_millis(300));
        d.put_delay = Some(std::time::Duration::from_millis(5));
    }
    wc.write_small(2 * 1024);
    let out = wc.commit();
    assert!(!out.status.success());
    let err = String::from_utf8_lossy(&out.stderr);
    assert!(err.contains("refused a batch of blobs"), "{err}");
    assert!(
        err.contains("the server stored 1023 of the 1024 blobs of a batch"),
        "{err}"
    );
    let d = wc.mock.data.lock().unwrap();
    assert_eq!(d.uploads.len(), 2);
    assert!(
        d.puts.len() < 512,
        "{} single PUTs after the failure",
        d.puts.len()
    );
}
