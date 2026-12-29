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

/// Batch timeouts divided by this, so a held batch costs seconds, not
/// minutes: a batch of 1,024 files of 200 bytes (241 KiB) gets 4.6 s. A
/// batch the mock answers does so at once, so that is all slack, however
/// slow the runner.
const SCALE: (&str, &str) = ("LEEP_UPLOAD_BATCH_TIMEOUT_SCALE", "8");

const TIMED_OUT: &str = "a batch of blobs timed out";

/// Four batches of 1,024 files: the four that go at once at first.
const FOUR_BATCHES: usize = 4 * leep_core::api::MAX_BLOB_UPLOAD_BATCH;

/// A link too slow for four batches at once but fast enough for one: the
/// four sent at once time out (the mock holds them), are sent again one at
/// a time and taken, and the commit finishes with every blob stored once
/// in a batch. The step down is said once, though all four timed out.
#[test]
fn a_slow_uplink_narrows_to_one_batch_and_finishes() {
    let wc = Wc::new(true);
    wc.mock.data.lock().unwrap().upload_hang = 4;
    write_sized(&wc, FOUR_BATCHES, 200);
    let err = ok(&wc.run(&["commit", "-m", "x"], &[SCALE]));
    assert!(
        err.contains(&format!(
            "{TIMED_OUT} (a slow link?); sending one batch at a time"
        )),
        "{err}"
    );
    assert_eq!(err.matches(TIMED_OUT).count(), 1, "one step down: {err}");
    let d = wc.mock.data.lock().unwrap();
    assert_eq!(d.uploads_hung, 4);
    assert!(d.puts.is_empty(), "{} PUTs", d.puts.len());
    let stored: HashSet<Hash> = d.blobs.keys().copied().collect();
    assert!(stored.len() >= FOUR_BATCHES);
}

/// A link too slow even for one batch: after the first batch sent alone
/// also times out, its blobs go with a PUT each (whose time is not scaled),
/// and the commit still finishes.
#[test]
fn an_uplink_too_slow_for_one_batch_falls_back_to_single_puts() {
    let wc = Wc::new(true);
    wc.mock.data.lock().unwrap().upload_hang = 5;
    write_sized(&wc, FOUR_BATCHES, 200);
    let err = ok(&wc.run(&["commit", "-m", "x"], &[SCALE]));
    assert!(err.contains("sending one batch at a time"), "{err}");
    assert!(
        err.contains(&format!(
            "{TIMED_OUT} (a slow link?); sending the rest one at a time"
        )),
        "{err}"
    );
    assert_eq!(err.matches(TIMED_OUT).count(), 2, "two steps down: {err}");
    assert!(
        !err.contains("smaller batches"),
        "a 241 KiB batch skips that step: {err}"
    );
    let d = wc.mock.data.lock().unwrap();
    assert_eq!(d.uploads_hung, 5);
    assert!(!d.puts.is_empty());
    assert!(d.blobs.len() >= FOUR_BATCHES);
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

/// A checkout against a server that takes a small change whole (ADR 0150).
fn whole() -> Wc {
    let wc = Wc::new(true);
    let mut d = wc.mock.data.lock().unwrap();
    (d.submit, d.feature_headers) = (true, true);
    drop(d);
    wc
}

/// A small change goes with its changeset; a 429 is waited out, as the
/// uploads it replaces waited it out.
#[test]
fn a_small_commit_goes_whole_and_waits_out_a_429() {
    let wc = whole();
    let small = wc.write_small(3);
    wc.mock.data.lock().unwrap().submit_limited = 2;
    ok(&wc.commit());
    let d = wc.mock.data.lock().unwrap();
    assert_eq!(d.submits, 3, "refused twice, then stored");
    assert!(small.iter().all(|h| d.blobs.contains_key(h)));
    assert!(d.uploads.is_empty() && d.puts.is_empty());
    let creates = |l: &&String| l.as_str() == "POST /v1/changesets";
    assert_eq!(d.requests.iter().filter(creates).count(), 0);
}

/// A proxy that does not let the path through: the parts go separately, in
/// a batch or alone, and a 429 there is waited out too.
#[test]
fn a_refused_submit_goes_as_separate_requests() {
    for (status, files) in [(404, 1), (405, 3), (413, 1), (502, 3)] {
        let wc = whole();
        let small = wc.write_small(files);
        {
            let mut d = wc.mock.data.lock().unwrap();
            d.submit_refuse = Some(status);
            d.puts_limited = 1;
        }
        ok(&wc.commit());
        let d = wc.mock.data.lock().unwrap();
        assert_eq!(d.submits, 1, "{status}");
        assert!(small.iter().all(|h| d.blobs.contains_key(h)), "{status}");
        let sent = (d.uploads.len(), d.puts.len(), d.puts_limited);
        let want = if files == 1 { (0, 1, 0) } else { (1, 0, 1) };
        assert_eq!(sent, want, "{status}");
        let creates = |l: &&String| l.as_str() == "POST /v1/changesets";
        assert_eq!(d.requests.iter().filter(creates).count(), 1, "{status}");
    }
}

/// A cache on a full disk does not stop a commit: the blobs go one by one
/// from the working copy, since a batch reads from the cache, and a warning
/// says so.
#[test]
fn a_commit_with_a_full_cache_sends_from_the_working_copy() {
    let wc = Wc::new(true);
    let small = wc.write_small(20);
    let err = ok(&wc.run(&["commit", "-m", "x"], &[("LEEP_DEBUG_CACHE_FULL", "1")]));
    assert!(err.contains("the disk is full"), "{err}");
    assert!(err.contains("no copy of 20 files ("), "{err}");
    let d = wc.mock.data.lock().unwrap();
    assert!(d.uploads.is_empty(), "nothing batched");
    assert_eq!(d.puts.iter().copied().collect::<HashSet<_>>(), small);
    assert!(small.iter().all(|h| d.blobs.contains_key(h)));
}

/// A small change that would go whole is held in memory, not read from the
/// cache, so a full cache changes nothing for it but the warning.
#[test]
fn a_whole_commit_with_a_full_cache_still_goes_whole() {
    let wc = whole();
    let small = wc.write_small(3);
    let err = ok(&wc.run(&["commit", "-m", "x"], &[("LEEP_DEBUG_CACHE_FULL", "1")]));
    assert!(err.contains("no copy of 3 files"), "{err}");
    let d = wc.mock.data.lock().unwrap();
    assert_eq!(d.submits, 1);
    assert!(small.iter().all(|h| d.blobs.contains_key(h)));
}

/// A blob the cache has no copy of is read again from its file when a 429
/// sends it a second time.
#[test]
fn a_429_with_a_full_cache_sends_the_file_again() {
    let wc = Wc::new(true);
    let small = wc.write_small(4);
    wc.mock.data.lock().unwrap().puts_limited = 2;
    ok(&wc.run(&["commit", "-m", "x"], &[("LEEP_DEBUG_CACHE_FULL", "1")]));
    let d = wc.mock.data.lock().unwrap();
    assert_eq!(d.puts_limited, 0, "both 429s were answered");
    assert!(small.iter().all(|h| d.blobs.contains_key(h)));
}

/// The same for a server whose body budget is spent, which may refuse a
/// file more often than a 429 is waited out: each try reads the file again,
/// so one changed after several refusals still stops the commit.
#[test]
fn a_busy_server_with_a_full_cache_gets_the_file_again_each_time() {
    let wc = Wc::new(true);
    let small = wc.write_small(1);
    wc.mock.data.lock().unwrap().puts_no_room = 12;
    ok(&commit_with_full_cache(&wc).wait_with_output().unwrap());
    {
        let mut d = wc.mock.data.lock().unwrap();
        assert_eq!((d.puts_no_room, d.puts.len()), (0, 1));
        assert!(small.iter().all(|h| d.blobs.contains_key(h)));
        d.puts_no_room = usize::MAX;
    }

    let file = wc.dir.path().join("one.txt");
    std::fs::write(&file, "first\n").unwrap();
    let child = commit_with_full_cache(&wc);
    let start = std::time::Instant::now();
    while wc.mock.data.lock().unwrap().puts_no_room > usize::MAX - 3 {
        assert!(start.elapsed() < Duration::from_secs(60), "no PUT came");
        std::thread::sleep(Duration::from_millis(5));
    }
    std::fs::write(&file, "second, longer\n").unwrap();
    let out = child.wait_with_output().unwrap();
    let err = String::from_utf8_lossy(&out.stderr);
    assert!(!out.status.success(), "{err}");
    assert!(
        err.contains("one.txt changed while committing; retry"),
        "{err}"
    );
    assert_eq!(wc.mock.data.lock().unwrap().puts.len(), 1);
}

/// The warning counts the files the cache keeps no copy of, and says
/// nothing of sending: the server may have some of them already.
#[test]
fn a_full_cache_warns_of_files_the_server_already_has_without_sending_them() {
    let wc = Wc::new(true);
    let known: Vec<Vec<u8>> = (0..3)
        .map(|i| format!("known {i}\n").into_bytes())
        .collect();
    {
        let mut d = wc.mock.data.lock().unwrap();
        for b in &known {
            d.blobs.insert(Hash::of_blob(b), b.clone());
        }
    }
    for (i, b) in known.iter().enumerate() {
        std::fs::write(wc.dir.path().join(format!("k{i}.txt")), b).unwrap();
    }
    let new = wc.write_small(2);
    let err = ok(&wc.run(&["commit", "-m", "x"], &[("LEEP_DEBUG_CACHE_FULL", "1")]));
    assert!(err.contains("no copy of 5 files ("), "{err}");
    assert!(!err.contains("sent"), "{err}");
    let d = wc.mock.data.lock().unwrap();
    assert_eq!(d.puts.iter().copied().collect::<HashSet<_>>(), new);
}

/// A commit started with the cache on a full disk.
fn commit_with_full_cache(wc: &Wc) -> std::process::Child {
    let mut c = Command::new(env!("CARGO_BIN_EXE_leep"));
    for (k, _) in std::env::vars() {
        if k.starts_with("LEEP_") {
            c.env_remove(k);
        }
    }
    c.current_dir(wc.dir.path())
        .env("LEEP_CACHE_DIR", wc.cache.path())
        .env("LEEP_DEBUG_CACHE_FULL", "1")
        .args(["--server", &wc.mock.url, "commit", "-m", "x"])
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::piped())
        .spawn()
        .unwrap()
}

/// A file changed between its first send and the resend a 429 asks for
/// is read again, its hash no longer matches, and the commit stops.
#[test]
fn a_file_changed_before_a_resend_from_the_working_copy_stops_the_commit() {
    let wc = Wc::new(true);
    let file = wc.dir.path().join("one.txt");
    std::fs::write(&file, "first\n").unwrap();
    wc.mock.data.lock().unwrap().puts_limited = 1;
    let child = commit_with_full_cache(&wc);
    // The 429 is answered; the client pauses at least a second before the
    // resend.
    let start = std::time::Instant::now();
    while wc.mock.data.lock().unwrap().puts_limited > 0 {
        assert!(start.elapsed() < Duration::from_secs(60), "no PUT came");
        std::thread::sleep(Duration::from_millis(5));
    }
    std::fs::write(&file, "second, longer\n").unwrap();
    let out = child.wait_with_output().unwrap();
    let err = String::from_utf8_lossy(&out.stderr);
    assert!(!out.status.success(), "{err}");
    assert!(
        err.contains("one.txt changed while committing; retry"),
        "{err}"
    );
    assert!(wc.mock.data.lock().unwrap().puts.is_empty());
}

/// A changeset made on the server that `.leep` cannot record says so, and
/// the commit run again commits the same changes.
#[test]
fn a_commit_that_cannot_be_recorded_names_the_changeset_and_can_run_again() {
    let wc = Wc::new(true);
    wc.write_small(2);
    let out = wc.run(&["commit", "-m", "x"], &[("LEEP_DEBUG_STATE_FULL", "1")]);
    let err = String::from_utf8_lossy(&out.stderr);
    assert!(!out.status.success(), "{err}");
    assert!(
        err.contains("on the server, but could not record it here"),
        "{err}"
    );
    assert!(err.contains("nothing was committed locally"), "{err}");
    assert!(err.contains("state.json"), "{err}");
    let st = wc.run(&["--json", "status"], &[]);
    let v: serde_json::Value = serde_json::from_slice(&st.stdout).unwrap();
    assert_eq!(v["changes"].as_array().unwrap().len(), 2, "{v}");
    ok(&wc.commit());
    let st = wc.run(&["--json", "status"], &[]);
    let v: serde_json::Value = serde_json::from_slice(&st.stdout).unwrap();
    assert_eq!(v["changes"], serde_json::json!([]), "{v}");

    // An amend goes through the same words.
    std::fs::write(wc.dir.path().join("many/f0.txt"), "again\n").unwrap();
    let out = wc.run(&["amend", "-m", "y"], &[("LEEP_DEBUG_STATE_FULL", "1")]);
    let err = String::from_utf8_lossy(&out.stderr);
    assert!(!out.status.success(), "{err}");
    assert!(err.contains("nothing was amended locally"), "{err}");
}
