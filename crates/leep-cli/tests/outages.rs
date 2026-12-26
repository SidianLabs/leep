//! Downloads through a server that is down for a while, frozen, or slow,
//! run as the binary against the mock: a clone waits out an outage, gives
//! up on one that lasts with a way to go on, and never cuts off a slow
//! link that still sends. The limits are shortened with the debug build's
//! `LEEP_DEBUG_*` variables, so no test waits on a fixed sleep.

mod common;

use std::path::Path;
use std::process::{Command, Output};
use std::time::{Duration, Instant};

use common::{BlobFault, Mock};
use leep_core::{FileKind, Hash};

struct Leep {
    home: tempfile::TempDir,
}

impl Leep {
    fn new() -> Leep {
        Leep {
            home: tempfile::tempdir().unwrap(),
        }
    }

    fn run(&self, dir: &Path, args: &[&str], env: &[(&str, &str)]) -> Output {
        let mut c = Command::new(env!("CARGO_BIN_EXE_leep"));
        for (k, _) in std::env::vars() {
            if k.starts_with("LEEP_") {
                c.env_remove(k);
            }
        }
        let home = self.home.path();
        c.current_dir(dir)
            .env("HOME", home)
            .env("XDG_CONFIG_HOME", home.join("config"))
            .env("APPDATA", home.join("config"))
            .env("LEEP_CACHE_DIR", home.join("cache"))
            .env("LEEP_AUTHOR", "tester")
            .env("NO_COLOR", "1")
            .env("LEEP_DEBUG_DOWNLOAD_BACKOFF_MS", "10")
            .envs(env.iter().copied())
            .args(args);
        c.output().unwrap()
    }
}

fn text(b: &[u8]) -> String {
    String::from_utf8_lossy(b).into_owned()
}

const FILES: [(&str, &str); 3] = [
    (
        "README.md",
        "a readme that is long enough to come in many pieces\n",
    ),
    ("src/lib.rs", "fn f() {}\n"),
    ("docs/a.md", "a\n"),
];

fn seeded(batch: bool, fault: BlobFault) -> Mock {
    let mock = Mock::start();
    let files: Vec<_> = FILES
        .iter()
        .map(|(p, c)| (*p, *c, FileKind::Regular))
        .collect();
    mock.seed(None, &files, &[]);
    let mut d = mock.data.lock().unwrap();
    d.batch = batch;
    d.blob_fault = Some(fault);
    drop(d);
    mock
}

fn assert_cloned(wc: &Path) {
    for (p, c) in FILES {
        assert_eq!(std::fs::read_to_string(wc.join(p)).unwrap(), c, "{p}");
    }
}

#[test]
fn a_clone_waits_out_a_server_that_is_down_for_a_while() {
    for batch in [false, true] {
        let leep = Leep::new();
        let mock = seeded(batch, BlobFault::Down(8));
        let here = tempfile::tempdir().unwrap();
        let out = leep.run(here.path(), &["--json", "clone", &mock.url, "wc"], &[]);
        let err = text(&out.stderr);
        assert!(out.status.success(), "batch {batch}: {err}");
        assert_cloned(&here.path().join("wc"));
        // One line for the outage, whatever the number of downloads in it.
        assert_eq!(
            err.matches("the server is not answering").count(),
            1,
            "batch {batch}: {err}"
        );
        assert!(err.contains("502"), "{err}");
        // With --json, stdout stays one document.
        let v: serde_json::Value = serde_json::from_slice(&out.stdout).unwrap();
        assert!(v.is_object(), "{v}");
    }
}

#[test]
fn a_frozen_server_is_given_up_on_with_the_way_to_go_on() {
    let leep = Leep::new();
    let mock = seeded(true, BlobFault::Frozen);
    let here = tempfile::tempdir().unwrap();
    let started = Instant::now();
    let out = leep.run(
        here.path(),
        &["--json", "clone", &mock.url, "wc"],
        &[
            ("LEEP_DEBUG_DOWNLOAD_STALL_MS", "100"),
            ("LEEP_DEBUG_OUTAGE_MS", "600"),
        ],
    );
    assert!(!out.status.success());
    assert!(started.elapsed() < Duration::from_secs(20));
    let err = text(&out.stderr);
    assert_eq!(
        err.matches("the server is not answering").count(),
        1,
        "{err}"
    );
    let v: serde_json::Value = serde_json::from_slice(&out.stdout).unwrap();
    let all = v.to_string();
    assert!(all.contains("no answer from the server"), "{all}");
    assert!(all.contains("run the same command again"), "{all}");
    assert!(all.contains("0 of the 3 files"), "{all}");
}

#[test]
fn a_slow_link_that_still_sends_is_never_cut_off() {
    for batch in [false, true] {
        let leep = Leep::new();
        // Each blob takes far longer than the stall limit, a piece at a time.
        let every = Duration::from_millis(40);
        let mock = seeded(batch, BlobFault::Trickle { piece: 4, every });
        let here = tempfile::tempdir().unwrap();
        let out = leep.run(
            here.path(),
            &["clone", &mock.url, "wc"],
            &[("LEEP_DEBUG_DOWNLOAD_STALL_MS", "200")],
        );
        let err = text(&out.stderr);
        assert!(out.status.success(), "batch {batch}: {err}");
        assert!(!err.contains("not answering"), "batch {batch}: {err}");
        assert_cloned(&here.path().join("wc"));
    }
}

#[test]
fn a_download_that_stalls_is_dropped_and_asked_again_whole() {
    for batch in [false, true] {
        let leep = Leep::new();
        let mock = seeded(
            batch,
            BlobFault::StallOnce {
                pause: Duration::from_millis(1500),
            },
        );
        let here = tempfile::tempdir().unwrap();
        let out = leep.run(
            here.path(),
            &["clone", &mock.url, "wc"],
            &[("LEEP_DEBUG_DOWNLOAD_STALL_MS", "150")],
        );
        let err = text(&out.stderr);
        assert!(out.status.success(), "batch {batch}: {err}");
        // A batch's stall is only seen as the blobs it left out.
        if !batch {
            assert!(err.contains("no data from the server"), "{err}");
        }
        assert_cloned(&here.path().join("wc"));
        // Once the stalled answer went on, its late bytes had reached
        // nothing: no temporary is left in the cache, and every cached
        // blob hashes to its name.
        let ended = || mock.data.lock().unwrap().stalls_ended;
        let until = Instant::now() + Duration::from_secs(10);
        while ended() == 0 && Instant::now() < until {
            std::thread::sleep(Duration::from_millis(20));
        }
        assert_eq!(ended(), 1, "the stalled answer went on");
        let blobs = cached(&leep.home.path().join("cache"));
        assert!(blobs >= 1, "batch {batch}");
    }
}

/// Every blob in the cache at `dir`, checked to hash to its name, with no
/// temporary beside them; returns how many there are.
fn cached(dir: &Path) -> usize {
    let mut n = 0;
    let mut todo = vec![dir.to_path_buf()];
    while let Some(d) = todo.pop() {
        for e in std::fs::read_dir(&d).into_iter().flatten() {
            let p = e.unwrap().path();
            let name = p.file_name().unwrap().to_string_lossy().into_owned();
            assert!(!name.starts_with(".tmp-"), "{}", p.display());
            if p.is_dir() {
                todo.push(p);
                continue;
            }
            let shard = p.parent().unwrap().file_name().unwrap().to_string_lossy();
            if shard.len() != 2 || name.len() != 62 || p.parent().unwrap().parent() != Some(dir) {
                continue;
            }
            let data = std::fs::read(&p).unwrap();
            assert_eq!(Hash::of_blob(&data).to_hex(), format!("{shard}{name}"));
            n += 1;
        }
    }
    n
}

fn hash_of(path: &str) -> Hash {
    let (_, c) = FILES.iter().find(|(p, _)| *p == path).unwrap();
    Hash::of_blob(c.as_bytes())
}

/// Bytes coming in for one download stop the outage clock another
/// download started: a long download that still sends, with single
/// failures around it, is not given up on.
#[test]
fn a_long_download_that_still_sends_keeps_the_outage_clock_from_running_out() {
    let leep = Leep::new();
    let mock = seeded(false, BlobFault::Down(0));
    {
        let mut d = mock.data.lock().unwrap();
        d.blob_fault = None;
        // A 502 at once, then the retry takes ~1.5 s, a piece each 60 ms.
        d.blob_faults.insert(
            hash_of("README.md"),
            [
                BlobFault::Down(1),
                BlobFault::Trickle {
                    piece: 2,
                    every: Duration::from_millis(60),
                },
            ]
            .into(),
        );
        // Another 502 well past the outage limit since the first.
        d.blob_faults.insert(
            hash_of("src/lib.rs"),
            [BlobFault::LateDown(Duration::from_millis(800))].into(),
        );
    }
    let here = tempfile::tempdir().unwrap();
    let out = leep.run(
        here.path(),
        &["clone", &mock.url, "wc"],
        &[
            ("LEEP_DEBUG_DOWNLOAD_STALL_MS", "600"),
            ("LEEP_DEBUG_OUTAGE_MS", "400"),
        ],
    );
    let err = text(&out.stderr);
    assert!(out.status.success(), "{err}");
    assert_cloned(&here.path().join("wc"));
}

/// A try that failed after some of its blob came counts against the
/// blob, not the clock: a server that always sends a little and then
/// stalls is given up on after the blob's four tries.
#[test]
fn a_server_that_always_stalls_after_a_few_bytes_is_given_up_on() {
    let leep = Leep::new();
    let mock = seeded(false, BlobFault::StallAfter(3));
    let here = tempfile::tempdir().unwrap();
    let started = Instant::now();
    let out = leep.run(
        here.path(),
        &["clone", &mock.url, "wc"],
        &[("LEEP_DEBUG_DOWNLOAD_STALL_MS", "150")],
    );
    let err = text(&out.stderr);
    assert!(!out.status.success(), "{err}");
    assert!(started.elapsed() < Duration::from_secs(20));
    assert!(err.contains("(downloading blob "), "{err}");
    assert!(!err.contains("not answering"), "{err}");
    let gets = mock.data.lock().unwrap().blob_gets.clone();
    let most = FILES
        .iter()
        .map(|(p, _)| gets.iter().filter(|h| **h == hash_of(p)).count())
        .max()
        .unwrap();
    assert_eq!(most, 4, "{gets:?}");
}

/// Batches the server does not answer start no further batches: the rest
/// go one by one, on the shared clock, which reports.
#[test]
fn a_frozen_server_is_asked_for_no_more_than_the_first_batches() {
    let leep = Leep::new();
    let mock = Mock::start();
    let names: Vec<(String, String)> = (0..5000)
        .map(|i| (format!("f/{i}.txt"), format!("{i}\n")))
        .collect();
    let files: Vec<_> = names
        .iter()
        .map(|(p, c)| (p.as_str(), c.as_str(), FileKind::Regular))
        .collect();
    mock.seed(None, &files, &[]);
    {
        let mut d = mock.data.lock().unwrap();
        d.batch = true;
        d.blob_fault = Some(BlobFault::Frozen);
    }
    let here = tempfile::tempdir().unwrap();
    let out = leep.run(
        here.path(),
        &["clone", &mock.url, "wc"],
        &[
            ("LEEP_DEBUG_DOWNLOAD_STALL_MS", "100"),
            ("LEEP_DEBUG_OUTAGE_MS", "300"),
        ],
    );
    let err = text(&out.stderr);
    assert!(!out.status.success(), "{err}");
    assert_eq!(
        err.matches("the server is not answering").count(),
        1,
        "{err}"
    );
    let batches = mock
        .data
        .lock()
        .unwrap()
        .requests
        .iter()
        .filter(|r| *r == "POST /v1/blobs/batch")
        .count();
    // 5000 blobs are 5 batches of 1024; four go at once, the fifth never.
    assert!((1..=4).contains(&batches), "{batches} batches");
}

/// A blob whose bytes do not hash to its name is refused, and nothing of
/// it is cached, not even a temporary.
#[test]
fn a_blob_that_does_not_match_its_hash_is_refused_and_not_cached() {
    let leep = Leep::new();
    let mock = seeded(false, BlobFault::Down(0));
    {
        let mut d = mock.data.lock().unwrap();
        d.blob_fault = None;
        d.corrupt.insert(hash_of("README.md"));
    }
    let here = tempfile::tempdir().unwrap();
    let out = leep.run(here.path(), &["clone", &mock.url, "wc"], &[]);
    let err = text(&out.stderr);
    assert!(!out.status.success(), "{err}");
    assert!(err.contains("does not match"), "{err}");
    let cache = leep.home.path().join("cache");
    let hex = hash_of("README.md").to_hex();
    assert!(!cache.join(&hex[..2]).join(&hex[2..]).exists());
    cached(&cache);
}
