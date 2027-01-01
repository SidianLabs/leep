//! A write that fails (here past a file size limit, as on a full disk)
//! names the file it was writing, and the message says whether the
//! command had changed anything before it: "nothing was changed" only
//! where that is true.

#![cfg(unix)]

mod common;

use std::os::unix::process::CommandExt;
use std::process::{Command, Output};

use common::Mock;
use leep_core::FileKind;

const R: FileKind = FileKind::Regular;

fn text(b: &[u8]) -> String {
    String::from_utf8_lossy(b).into_owned()
}

struct Wc {
    _mock: Mock,
    cache: tempfile::TempDir,
    dir: tempfile::TempDir,
}

impl Wc {
    /// `main` with a small file; `feature` adds a big one.
    fn new() -> Wc {
        let mock = Mock::start();
        let base = mock.seed(None, &[("a.txt", "a\n", R)], &[]);
        let big = "x".repeat(200_000);
        mock.seed_on("feature", Some(base), &[("big.txt", big.as_str(), R)], &[]);
        let wc = Wc {
            cache: tempfile::tempdir().unwrap(),
            dir: tempfile::tempdir().unwrap(),
            _mock: mock,
        };
        let url = wc._mock.url.clone();
        let out = wc
            .cmd(None)
            .args(["--server", &url, "init", "."])
            .output()
            .unwrap();
        assert!(out.status.success(), "{}", text(&out.stderr));
        wc
    }

    /// `leep`, with every file it writes held to `limit` bytes when given.
    fn cmd(&self, limit: Option<u64>) -> Command {
        let mut c = Command::new(env!("CARGO_BIN_EXE_leep"));
        for (k, _) in std::env::vars() {
            if k.starts_with("LEEP_") {
                c.env_remove(k);
            }
        }
        c.current_dir(self.dir.path())
            .env("LEEP_CACHE_DIR", self.cache.path())
            .env("LEEP_AUTHOR", "tester")
            .env("NO_COLOR", "1");
        if let Some(limit) = limit {
            // SAFETY: only async-signal-safe calls between fork and exec.
            unsafe {
                c.pre_exec(move || {
                    let lim = libc::rlimit {
                        rlim_cur: limit as libc::rlim_t,
                        rlim_max: limit as libc::rlim_t,
                    };
                    if libc::setrlimit(libc::RLIMIT_FSIZE, &lim) != 0 {
                        return Err(std::io::Error::last_os_error());
                    }
                    libc::signal(libc::SIGXFSZ, libc::SIG_IGN);
                    Ok(())
                });
            }
        }
        c
    }

    fn run(&self, limit: Option<u64>, args: &[&str]) -> Output {
        self.cmd(limit).args(args).output().unwrap()
    }

    fn state(&self) -> Vec<u8> {
        std::fs::read(self.dir.path().join(".leep/state.json")).unwrap()
    }
}

fn refused(out: &Output) -> String {
    let err = text(&out.stderr);
    assert!(!out.status.success(), "{err}");
    err.lines()
        .find(|l| l.starts_with("leep: "))
        .unwrap_or_else(|| panic!("{err}"))
        .to_string()
}

/// No byte can be written: the first write fails, names its file, and
/// nothing was changed.
#[test]
fn a_first_write_that_fails_says_nothing_was_changed() {
    let wc = Wc::new();
    std::fs::write(wc.dir.path().join("a.txt"), "edited\n").unwrap();
    let before = wc.state();
    for args in [&["commit", "-m", "x"][..], &["switch", "feature"]] {
        let line = refused(&wc.run(Some(0), args));
        assert!(line.contains("File too large"), "{args:?}: {line}");
        assert!(line.contains(", writing "), "{args:?}: {line}");
        assert!(line.ends_with("; nothing was changed"), "{args:?}: {line}");
        assert_eq!(wc.state(), before, "{args:?}");
    }
}

/// Room for leep's records but not for the big file: the switch saved its
/// records first, so the message says something was changed and where to
/// look, and the hint names the limit.
#[test]
fn a_write_that_fails_after_a_change_says_so() {
    let wc = Wc::new();
    let out = wc.run(Some(100_000), &["switch", "feature"]);
    let line = refused(&out);
    let err = text(&out.stderr);
    // The big file, on its way through the cache or into the copy.
    assert!(line.contains(", writing "), "{line}");
    assert!(
        line.contains("in the cache") || line.contains("big.txt in the working copy"),
        "{line}"
    );
    assert!(
        line.ends_with("; leep had already changed something before that; `leep status` shows where this working copy stands"),
        "{line}"
    );
    assert!(err.contains("ulimit -f"), "{err}");
    // And the switch then finishes with room.
    let out = wc.run(None, &["switch", "feature"]);
    assert!(out.status.success(), "{}", text(&out.stderr));
}

/// `leep` with a durable write of `name` failing once the command got to
/// `after` (debug builds; see `changes::fail_write`).
fn failing(wc: &Wc, name: &str, after: &str, args: &[&str]) -> Output {
    wc.cmd(None)
        .env("LEEP_DEBUG_FAIL_WRITE", name)
        .env("LEEP_DEBUG_FAIL_WRITES_AFTER", after)
        .args(args)
        .output()
        .unwrap()
}

const ALREADY: &str = "; leep had already changed something before that; `leep status` shows where this working copy stands";

/// A land whose answers are all lost may have moved the ref. It stops
/// there, before any local write, and says neither that nothing was
/// changed nor that something was.
#[test]
fn a_land_whose_answers_are_all_lost_claims_nothing() {
    let wc = Wc::new();
    wc._mock.data.lock().unwrap().land_ids = true;
    let out = wc.run(None, &["switch", "-c", "review/x"]);
    assert!(out.status.success(), "{}", text(&out.stderr));
    std::fs::write(wc.dir.path().join("a.txt"), "edited\n").unwrap();
    let out = wc.run(None, &["commit", "-m", "x"]);
    assert!(out.status.success(), "{}", text(&out.stderr));
    let out = wc.run(None, &["land", "--ref", "review/x"]);
    assert!(out.status.success(), "{}", text(&out.stderr));
    wc._mock.data.lock().unwrap().lose_land_answers = 4;
    let out = failing(
        &wc,
        "state.json",
        "/v1/land",
        &["land", "--squash", "--ref", "main", "-m", "x: y"],
    );
    let err = text(&out.stderr);
    assert!(!out.status.success(), "{err}");
    assert!(err.contains("may have been carried out"), "{err}");
    assert!(!err.contains("nothing was changed"), "{err}");
    assert!(!err.contains("already changed"), "{err}");
}

/// One lost answer, then a good one: the ref moved, so a local write that
/// fails afterwards says something was changed.
#[test]
fn a_write_failing_after_a_resent_land_says_something_changed() {
    let wc = Wc::new();
    std::fs::write(wc.dir.path().join("a.txt"), "edited\n").unwrap();
    let out = wc.run(None, &["commit", "-m", "x"]);
    assert!(out.status.success(), "{}", text(&out.stderr));
    wc._mock.data.lock().unwrap().lose_land_answers = 1;
    let out = failing(&wc, "state.json", "/v1/land", &["land", "--ref", "main"]);
    let line = refused(&out);
    assert!(line.contains(", writing "), "{line}");
    assert!(line.ends_with(ALREADY), "{line}");
}

/// A copy kept in `.leep/saved` lasts: a save that fails after it says
/// something was changed.
#[test]
fn a_write_failing_after_a_kept_copy_says_something_changed() {
    let wc = Wc::new();
    std::fs::write(wc.dir.path().join("a.txt"), "edited\n").unwrap();
    let out = failing(
        &wc,
        "state.json",
        "saved",
        &["reset", "--hard", "--force", "main"],
    );
    let line = refused(&out);
    assert!(line.contains(", writing "), "{line}");
    assert!(line.ends_with(ALREADY), "{line}");
    let saved = std::fs::read_dir(wc.dir.path().join(".leep/saved")).unwrap();
    assert!(saved.count() > 0, "no copy was kept");
}

/// A command outside the checked list says neither, however its write
/// failed.
#[test]
fn a_command_outside_the_list_claims_nothing() {
    let wc = Wc::new();
    std::fs::remove_file(wc.dir.path().join("a.txt")).unwrap();
    let out = wc.run(Some(0), &["restore", "a.txt"]);
    let line = refused(&out);
    assert!(line.contains(", writing "), "{line}");
    assert!(!line.contains("nothing was changed"), "{line}");
    assert!(!line.contains("already changed"), "{line}");
}
