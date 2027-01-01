//! A ref write whose answer is lost is never sent again: the ref is read
//! once. A create goes on only when the ref stands at the id asked for and
//! was seen absent just before the write; a delete goes on when the ref is
//! gone, and says only that. Otherwise the command says what is known.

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
    let out = wc.run(&["branch", "-D", "delme"]);
    let err = text(&out.stderr);
    assert!(out.status.success(), "{err}");
    assert!(
        err.contains("branch delme is gone now, so this goes on"),
        "{err}"
    );
    assert!(
        text(&out.stdout).contains("Branch delme is gone (was "),
        "{err}"
    );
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
        // The look before the write and the one after it.
        d.busy_on.push(("/v1/refs/topic".into(), 2, 3600));
    }
    let out = wc.run(&["switch", "-c", "topic"]);
    let err = text(&out.stderr);
    assert!(!out.status.success(), "{err}");
    assert!(
        err.contains("making branch topic may or may not have been done"),
        "{err}"
    );
    assert!(
        err.contains("the answer was lost; `leep refs` shows whether topic is there"),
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

/// A branch someone made earlier at the very id this would make it at:
/// seen before the write, refused with nothing sent.
#[test]
fn a_branch_made_earlier_at_the_same_id_is_refused_before_the_write() {
    let wc = Wc::new();
    wc.mock
        .data
        .lock()
        .unwrap()
        .refs
        .insert("topic".into(), wc.base);
    for args in [&["branch", "topic"][..], &["switch", "-c", "topic"]] {
        let out = wc.run(args);
        let err = text(&out.stderr);
        assert_eq!(out.status.code(), Some(1), "{args:?}: {err}");
        assert!(
            err.contains("where this would have made it"),
            "{args:?}: {err}"
        );
        assert!(!err.contains("-D"), "{args:?}: {err}");
    }
    assert_eq!(wc.posts_to("topic"), 0, "a write was sent");
}

/// The same, with the look before the write failing and the refusal lost:
/// the ref stands where this would have made it, but leep cannot tell who
/// made it, so it gives the answer a run again gives, says the answer was
/// lost, names no command that deletes it, and stays where it was.
#[test]
fn a_branch_made_earlier_whose_refusal_was_lost_is_not_taken() {
    for (args, switching) in [
        (&["branch", "topic"][..], false),
        (&["switch", "-c", "topic"], true),
    ] {
        let wc = Wc::new();
        {
            let mut d = wc.mock.data.lock().unwrap();
            d.refs.insert("topic".into(), wc.base);
            d.lose_cas_refusals = 1;
            d.busy_on.push(("/v1/refs/topic".into(), 1, 3600));
        }
        let out = wc.run(args);
        let err = text(&out.stderr);
        assert_eq!(out.status.code(), Some(1), "{args:?}: {err}");
        assert!(
            err.contains("where this would have made it"),
            "{args:?}: {err}"
        );
        assert!(
            err.contains("the answer to this run's write was lost"),
            "{args:?}: {err}"
        );
        assert_eq!(
            err.contains("`leep switch topic` goes there"),
            switching,
            "{err}"
        );
        assert!(!err.contains("Created branch"), "{args:?}: {err}");
        assert!(!err.contains("-D"), "{args:?}: {err}");
        assert!(!err.contains(NOTE), "{args:?}: {err}");
        assert_eq!(wc.posts_to("topic"), 1, "{args:?}");
        let out = wc.run(&["--json", "status"]);
        let v: serde_json::Value = serde_json::from_slice(&out.stdout).unwrap();
        assert_eq!(v["target_ref"], "main", "{args:?}: {v}");
    }
}

/// A refusal given before any work (a 429 of leep-server's own) is not a
/// lost answer: it is said as it is, and nothing was made.
#[test]
fn a_refusal_before_any_work_is_said_as_it_is() {
    let wc = Wc::new();
    wc.mock.data.lock().unwrap().busy_cas = 1;
    let out = wc.run(&["branch", "topic"]);
    let err = text(&out.stderr);
    assert!(!out.status.success(), "{err}");
    assert!(!err.contains("may or may not"), "{err}");
    assert!(!err.contains("was lost"), "{err}");
    assert_eq!(wc.ref_at("topic"), None);
}

/// A 500 of leep-server's own: not lost, so it says the server reported an
/// error and that the write may or may not have been done.
#[test]
fn a_server_error_says_the_server_reported_it() {
    let wc = Wc::new();
    {
        let mut d = wc.mock.data.lock().unwrap();
        d.fail_cas_leep = 1;
        // The look after the write cannot tell either.
        d.busy_on.push(("/v1/refs/topic".into(), 2, 3600));
    }
    let out = wc.run(&["branch", "topic"]);
    let err = text(&out.stderr);
    assert!(!out.status.success(), "{err}");
    assert!(
        err.contains("making branch topic may or may not have been done"),
        "{err}"
    );
    assert!(err.contains("the server reported an error"), "{err}");
    assert!(!err.contains("was lost"), "{err}");
}

/// A tag deleted though the answer was lost is named as a tag.
#[test]
fn a_tag_deleted_though_its_answer_was_lost_is_named_as_a_tag() {
    let wc = Wc::new();
    wc.ok(&["tag", "v1"]);
    wc.lose_next_answer();
    let out = wc.run(&["tag", "-d", "v1"]);
    let err = text(&out.stderr);
    assert!(out.status.success(), "{err}");
    assert!(
        err.contains("the answer to deleting tag v1 was lost; tag v1 is gone now"),
        "{err}"
    );
    assert!(!err.contains("refs/tags"), "{err}");
    assert!(text(&out.stdout).contains("Tag v1 is gone (was "), "{err}");
}

/// A 408 of leep-server's own: the server stops a request at its time
/// limit wherever it is, so the write may or may not have been done.
#[test]
fn a_timed_out_write_may_have_been_done() {
    let wc = Wc::new();
    {
        let mut d = wc.mock.data.lock().unwrap();
        d.time_out_cas_leep = 1;
        d.busy_on.push(("/v1/refs/topic".into(), 2, 3600));
    }
    let out = wc.run(&["branch", "topic"]);
    let err = text(&out.stderr);
    assert!(!out.status.success(), "{err}");
    assert!(
        err.contains("making branch topic may or may not have been done"),
        "{err}"
    );
    assert!(
        err.contains("the request was stopped at a time limit (the server's, or that of"),
        "{err}"
    );
    assert!(!err.contains("was lost"), "{err}");
}

/// A gateway's 403 did not pass the write on: it is said as it is.
#[test]
fn a_gateway_refusal_is_said_as_it_is() {
    let wc = Wc::new();
    wc.mock.data.lock().unwrap().gateway =
        Some(common::Gateway::WritePage(common::GatewayPage::html(403)));
    let out = wc.run(&["branch", "topic"]);
    let err = text(&out.stderr);
    assert!(!out.status.success(), "{err}");
    assert!(!err.contains("may or may not"), "{err}");
    assert!(!err.contains("was lost"), "{err}");
    assert_eq!(wc.ref_at("topic"), None);
}
