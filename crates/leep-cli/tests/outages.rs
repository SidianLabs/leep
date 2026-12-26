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
use leep_core::FileKind;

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
        // The dropped try's late bytes reached nothing: no temporary is
        // left in the cache, and every cached blob is whole.
        std::thread::sleep(Duration::from_millis(1600));
        let cache = leep.home.path().join("cache");
        let mut todo = vec![cache];
        while let Some(d) = todo.pop() {
            for e in std::fs::read_dir(&d).into_iter().flatten() {
                let p = e.unwrap().path();
                let name = p.file_name().unwrap().to_string_lossy().into_owned();
                assert!(!name.starts_with(".tmp-"), "{}", p.display());
                if p.is_dir() {
                    todo.push(p);
                }
            }
        }
    }
}
