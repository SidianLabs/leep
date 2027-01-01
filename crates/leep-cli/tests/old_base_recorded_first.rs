//! A move that leaves a local commit behind (`leep switch`, `leep checkout
//! ID`, `leep sync --no-rebase --discard`) records that commit before it
//! saves the new base: ended just after the move's last save, before the
//! command saved anything else, the copy still names the commit in `leep
//! branch --left`, and the next move says it was left behind.

#![cfg(all(unix, debug_assertions))]

mod common;

use std::os::unix::process::ExitStatusExt;
use std::process::{Command, Output};

use common::Mock;
use leep_core::{ChangesetId, FileKind};

const R: FileKind = FileKind::Regular;

fn text(b: &[u8]) -> String {
    String::from_utf8_lossy(b).into_owned()
}

struct Wc {
    mock: Mock,
    cache: tempfile::TempDir,
    dir: tempfile::TempDir,
}

impl Wc {
    /// `main` and `feature` on the server; the copy on `main` with one
    /// local commit no ref reaches.
    fn new() -> (Wc, ChangesetId, ChangesetId) {
        let mock = Mock::start();
        let base = mock.seed(None, &[("a.txt", "a\n", R)], &[]);
        let feat = mock.seed_on("feature", Some(base), &[("b.txt", "b\n", R)], &[]);
        let wc = Wc {
            mock,
            cache: tempfile::tempdir().unwrap(),
            dir: tempfile::tempdir().unwrap(),
        };
        wc.ok(&["--server", &wc.mock.url.clone(), "init", "."]);
        std::fs::write(wc.dir.path().join("a.txt"), "local\n").unwrap();
        let local = wc.ok(&["commit", "-m", "local"]).trim().parse().unwrap();
        (wc, local, feat)
    }

    fn cmd(&self) -> Command {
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
        c
    }

    fn run(&self, args: &[&str]) -> Output {
        self.cmd().args(args).output().unwrap()
    }

    fn ok(&self, args: &[&str]) -> String {
        let out = self.run(args);
        assert!(
            out.status.success(),
            "{args:?}: exit {:?}\n{}",
            out.status.code(),
            text(&out.stderr)
        );
        text(&out.stdout)
    }

    /// Run `args` and end it, as a kill would, just after the move's last
    /// save.
    fn ended_after_move(&self, args: &[&str]) {
        self.ended_at(args, "after-move")
    }

    /// Run `args` and end it at the debug point `at`, as a kill would.
    fn ended_at(&self, args: &[&str], at: &str) {
        let out = self
            .cmd()
            .env("LEEP_DEBUG_ABORT_AT", at)
            .args(args)
            .output()
            .unwrap();
        assert_eq!(
            out.status.signal(),
            Some(SIGABRT),
            "{args:?} was not ended: {:?}\n{}",
            out.status,
            text(&out.stderr)
        );
    }

    fn base(&self) -> String {
        let v: serde_json::Value = serde_json::from_str(&self.ok(&["--json", "status"])).unwrap();
        v["base"].as_str().unwrap().to_string()
    }

    fn state(&self) -> serde_json::Value {
        let p = self.dir.path().join(".leep").join("state.json");
        serde_json::from_slice(&std::fs::read(p).unwrap()).unwrap()
    }

    /// The ids in the saved list of commits left behind.
    fn recorded(&self) -> Vec<String> {
        self.state()["left_behind"]
            .as_array()
            .map(|a| {
                a.iter()
                    .map(|l| l["id"].as_str().unwrap().to_string())
                    .collect()
            })
            .unwrap_or_default()
    }
}

const SIGABRT: i32 = 6;

/// What every ended move must leave: the move made, and the commit on
/// disk in the list of commits left behind.
fn recorded_after(wc: &Wc, local: ChangesetId, moved_to: ChangesetId) {
    assert_eq!(wc.base(), moved_to.to_string(), "the move itself was made");
    assert!(
        wc.recorded().contains(&local.to_string()),
        "{:?}",
        wc.state()
    );
}

/// `leep status` names the commit.
fn status_names(wc: &Wc, local: ChangesetId) {
    let out = wc.run(&["status"]);
    let all = text(&out.stdout) + &text(&out.stderr);
    assert!(out.status.success(), "{all}");
    assert!(all.contains(&local.to_string()[..12]), "{all}");
}

/// The next move names the commit, once, and settles the record; `leep
/// branch --left` still lists it.
fn next_move_names(wc: &Wc, args: &[&str], local: ChangesetId) {
    let out = wc.run(args);
    let err = text(&out.stderr);
    assert!(out.status.success(), "{args:?}: {err}");
    assert!(
        err.contains(&format!("leep checkout {local}")) && err.contains("on no branch"),
        "{args:?}: {err}"
    );
    let st = wc.state();
    let entry = st["left_behind"]
        .as_array()
        .unwrap()
        .iter()
        .find(|l| l["id"] == local.to_string())
        .cloned()
        .unwrap_or_else(|| panic!("{st}"));
    assert_ne!(entry["unsettled"], true, "{entry}");
    // Said once: a later move names it no more.
    let again = text(&wc.run(args).stderr);
    assert!(!again.contains("on no branch"), "{again}");
    let left = wc.ok(&["branch", "--left"]);
    assert!(left.contains(&format!("leep checkout {local}")), "{left}");
}

#[test]
fn a_switch_ended_after_the_move_names_the_commit_it_left() {
    let (wc, local, feat) = Wc::new();
    wc.ended_after_move(&["switch", "feature"]);
    recorded_after(&wc, local, feat);
    status_names(&wc, local);
    next_move_names(&wc, &["switch", "feature"], local);
    assert_eq!(wc.state()["materializing"], serde_json::Value::Null);
}

#[test]
fn a_checkout_ended_after_the_move_names_the_commit_it_left() {
    let (wc, local, feat) = Wc::new();
    wc.ended_after_move(&["checkout", &feat.to_string()]);
    recorded_after(&wc, local, feat);
    next_move_names(&wc, &["checkout", &feat.to_string()], local);
}

#[test]
fn a_discarding_sync_ended_after_the_move_names_the_commit_it_left() {
    let (wc, local, _) = Wc::new();
    let main = wc.mock.data.lock().unwrap().refs["main"];
    let moved = wc
        .mock
        .seed_on("main", Some(main), &[("c.txt", "c\n", R)], &[]);
    wc.ended_after_move(&["sync", "--no-rebase", "--discard"]);
    recorded_after(&wc, local, moved);
    next_move_names(&wc, &["switch", "main"], local);
}

/// Ended after the server was asked about the commit and before the note
/// was printed: the entry is still unsettled on disk, so status and the
/// next move name it.
#[test]
fn a_move_ended_before_its_note_leaves_the_commit_to_be_named() {
    for checkout in [false, true] {
        let (wc, local, feat) = Wc::new();
        let id = feat.to_string();
        let args: &[&str] = if checkout {
            &["checkout", &id]
        } else {
            &["switch", "feature"]
        };
        wc.ended_at(args, "before-notes");
        recorded_after(&wc, local, feat);
        status_names(&wc, local);
        next_move_names(&wc, args, local);
    }
}

/// A move refused before it wrote anything leaves the list as it was.
#[test]
fn a_refused_move_records_nothing() {
    let (wc, _, _) = Wc::new();
    let before = wc.state()["left_behind"].clone();
    // An uncommitted edit the move would write over.
    std::fs::write(wc.dir.path().join("b.txt"), "mine\n").unwrap();
    let out = wc.run(&["switch", "feature"]);
    assert!(!out.status.success(), "{}", text(&out.stderr));
    assert_eq!(wc.state()["left_behind"], before);
}
