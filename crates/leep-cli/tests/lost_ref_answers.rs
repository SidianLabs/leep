//! A ref write whose answer is lost is never sent again: the ref is read
//! once, and the command goes on only when the ref is certainly where the
//! write asked; otherwise it says the write may or may not have been done.

mod common;

use std::process::{Command, Output};

use common::Mock;
use leep_core::{ChangesetId, FileKind};

const R: FileKind = FileKind::Regular;

fn text(b: &[u8]) -> String {
    String::from_utf8_lossy(b).into_owned()
}

struct Wc {
    mock: Mock,
    base: ChangesetId,
    cache: tempfile::TempDir,
    dir: tempfile::TempDir,
}

impl Wc {
    fn new() -> Wc {
        let mock = Mock::start();
        let base = mock.seed(None, &[("a.txt", "a\n", R)], &[]);
        let wc = Wc {
            mock,
            base,
            cache: tempfile::tempdir().unwrap(),
            dir: tempfile::tempdir().unwrap(),
        };
        let url = wc.mock.url.clone();
        wc.ok(&["--server", &url, "init", "."]);
        wc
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
            .env("LEEP_AUTHOR", "tester")
            .env("NO_COLOR", "1")
            .args(args)
            .output()
            .unwrap()
    }

    fn ok(&self, args: &[&str]) -> String {
        let out = self.run(args);
        let err = text(&out.stderr);
        assert!(out.status.success(), "{args:?}: {err}");
        err
    }

    fn lose_next_answer(&self) {
        self.mock.data.lock().unwrap().lose_cas_answers = 1;
    }

    fn ref_at(&self, name: &str) -> Option<ChangesetId> {
        self.mock.data.lock().unwrap().refs.get(name).copied()
    }

    fn posts_to(&self, name: &str) -> usize {
        let want = format!("POST /v1/refs/{name}");
        let d = self.mock.data.lock().unwrap();
        d.requests.iter().filter(|r| **r == want).count()
    }
}

const NOTE: &str = "was lost; it ";

#[test]
fn a_branch_made_though_its_answer_was_lost_is_done() {
    let wc = Wc::new();
    wc.lose_next_answer();
    let err = wc.ok(&["branch", "topic2"]);
    assert!(err.contains(NOTE), "{err}");
    assert_eq!(wc.ref_at("topic2"), Some(wc.base));
    assert_eq!(wc.posts_to("topic2"), 1, "the write was sent again");
}

#[test]
fn a_branch_deleted_though_its_answer_was_lost_is_done() {
    let wc = Wc::new();
    wc.ok(&["branch", "delme"]);
    wc.lose_next_answer();
    let err = wc.ok(&["branch", "-D", "delme"]);
    assert!(err.contains("it is gone, as asked"), "{err}");
    assert_eq!(wc.ref_at("delme"), None);
}

#[test]
fn switch_c_whose_answer_was_lost_switches() {
    let wc = Wc::new();
    wc.lose_next_answer();
    let err = wc.ok(&["switch", "-c", "topic"]);
    assert!(err.contains(NOTE), "{err}");
    assert_eq!(wc.ref_at("topic"), Some(wc.base));
    let out = wc.run(&["--json", "status"]);
    let v: serde_json::Value = serde_json::from_slice(&out.stdout).unwrap();
    assert_eq!(v["target_ref"], "topic", "{v}");
}

/// The ref cannot be read after the lost answer: not certain, so it says
/// the write may or may not have been done and how to see, and the working
/// copy stays where it was.
#[test]
fn a_lost_answer_the_ref_cannot_be_checked_after_says_so() {
    let wc = Wc::new();
    {
        let mut d = wc.mock.data.lock().unwrap();
        d.lose_cas_answers = 1;
        d.busy_on.push(("/v1/refs/topic".into(), 1, 3600));
    }
    let out = wc.run(&["switch", "-c", "topic"]);
    let err = text(&out.stderr);
    assert!(!out.status.success(), "{err}");
    assert!(
        err.contains("making branch topic may or may not have been done"),
        "{err}"
    );
    assert!(
        err.contains("`leep refs` shows whether topic is there"),
        "{err}"
    );
    assert!(!err.contains(NOTE), "{err}");
    assert_eq!(wc.posts_to("topic"), 1, "the write was sent again");
    let out = wc.run(&["--json", "status"]);
    let v: serde_json::Value = serde_json::from_slice(&out.stdout).unwrap();
    assert_eq!(v["target_ref"], "main", "{v}");
    // Run again, the branch stands where it would have been made: the
    // answer says so and names the switch, and takes nothing over.
    let out = wc.run(&["switch", "-c", "topic"]);
    let err = text(&out.stderr);
    assert!(!out.status.success(), "{err}");
    assert!(err.contains("where this would have made it"), "{err}");
    assert!(err.contains("`leep switch topic` goes there"), "{err}");
}

/// Found somewhere else than asked (here: the write was not carried out,
/// and someone else made the ref elsewhere), it does not go on.
#[test]
fn a_ref_found_elsewhere_after_a_lost_answer_is_not_taken() {
    let wc = Wc::new();
    let other = wc
        .mock
        .seed_on("elsewhere", Some(wc.base), &[("b.txt", "b\n", R)], &[]);
    {
        let mut d = wc.mock.data.lock().unwrap();
        d.refs.insert("topic".into(), other);
        d.lose_cas_answers = 1;
    }
    let out = wc.run(&["branch", "topic"]);
    let err = text(&out.stderr);
    assert!(!out.status.success(), "{err}");
    assert!(!err.contains(NOTE), "{err}");
    assert_eq!(wc.ref_at("topic"), Some(other));
}
