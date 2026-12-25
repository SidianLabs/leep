//! `leep land REV --ref REF --expect-head ID|absent` / `--expect-parent`,
//! and `--squash` with them (ADR 0141), by running the `leep` binary
//! against the in-memory mock server.

mod common;

use std::path::Path;
use std::process::{Command, Output};

use common::Mock;
use leep_core::api::ExpectedHead;
use leep_core::{ChangesetId, FileKind};

const REG: FileKind = FileKind::Regular;

fn text(b: &[u8]) -> String {
    String::from_utf8_lossy(b).into_owned()
}

/// `main` at `base`; `mine` (on `review/x`) changes `a.txt` on it.
struct Env {
    mock: Mock,
    cache: tempfile::TempDir,
    /// Not a working copy: the REV form needs none.
    dir: tempfile::TempDir,
    base: ChangesetId,
    mine: ChangesetId,
}

impl Env {
    fn new() -> Env {
        let mock = Mock::start();
        {
            let mut d = mock.data.lock().unwrap();
            d.land_ids = true;
            d.land_check = true;
            d.land_expect = true;
        }
        let base = mock.seed(None, &[("a.txt", "a\n", REG), ("b.txt", "b\n", REG)], &[]);
        let mine = mock.seed_on("review/x", Some(base), &[("a.txt", "mine\n", REG)], &[]);
        Env {
            mock,
            cache: tempfile::tempdir().unwrap(),
            dir: tempfile::tempdir().unwrap(),
            base,
            mine,
        }
    }

    fn run_in(&self, dir: &Path, args: &[&str]) -> Output {
        let mut c = Command::new(env!("CARGO_BIN_EXE_leep"));
        for (k, _) in std::env::vars() {
            if k.starts_with("LEEP_") {
                c.env_remove(k);
            }
        }
        c.current_dir(dir)
            .env("LEEP_CACHE_DIR", self.cache.path())
            .env("LEEP_AUTHOR", "tester")
            .env("LEEP_SERVER", &self.mock.url)
            .env("NO_COLOR", "1")
            .args(args)
            .output()
            .unwrap()
    }

    fn run(&self, args: &[&str]) -> Output {
        self.run_in(self.dir.path(), args)
    }

    fn json(&self, args: &[&str]) -> (Option<i32>, serde_json::Value) {
        let out = self.run(&[&["--json"][..], args].concat());
        let v = serde_json::from_slice(&out.stdout)
            .unwrap_or_else(|e| panic!("{e}: {}{}", text(&out.stdout), text(&out.stderr)));
        (out.status.code(), v)
    }

    fn head(&self) -> Option<ChangesetId> {
        self.mock.data.lock().unwrap().refs.get("main").copied()
    }

    fn expect_lands(&self) -> usize {
        self.mock.data.lock().unwrap().expect_lands.len()
    }

    fn requests(&self) -> Vec<String> {
        self.mock.data.lock().unwrap().requests.clone()
    }
}

fn short(id: ChangesetId) -> String {
    id.to_string()[..12].to_string()
}

#[test]
fn a_revision_lands_on_the_head_it_expects_outside_a_working_copy() {
    let env = Env::new();
    let mine = env.mine.to_string();
    let base = short(env.base);
    let out = env.run(&["land", &mine, "--ref", "main", "--expect-head", &base]);
    assert_eq!(out.status.code(), Some(0), "{}", text(&out.stderr));
    let stdout = text(&out.stdout);
    assert!(
        stdout.starts_with(&format!("Landed {mine} on main")),
        "{stdout}"
    );
    assert!(stdout.contains(&format!("head was {base}")), "{stdout}");
    assert_eq!(env.head(), Some(env.mine));
    let d = env.mock.data.lock().unwrap();
    assert_eq!(d.expect_lands.len(), 1);
    assert_eq!(d.expect_lands[0].expect, Some(ExpectedHead::Head(env.base)));
    assert!(d.expect_lands[0].land_id.is_some());
    assert!(
        !d.requests.iter().any(|r| r == "POST /v1/land"),
        "{:?}",
        d.requests
    );
    drop(d);
    assert!(
        !env.dir.path().join(".leep").exists(),
        "no working copy made"
    );
}

/// A head that moved and a conflict both exit 5; `--json` tells them
/// apart by `server_code`, and the refusal's hint covers a land that went
/// through before its process died.
#[test]
fn a_moved_head_and_a_conflict_are_told_apart_by_server_code() {
    let env = Env::new();
    let other = env.mock.seed(Some(env.base), &[("c.txt", "c\n", REG)], &[]);
    let mine = env.mine.to_string();
    let (code, v) = env.json(&[
        "land",
        &mine,
        "--ref",
        "main",
        "--expect-head",
        &short(env.base),
    ]);
    assert_eq!(code, Some(5), "{v}");
    assert_eq!(v["error"]["server_code"], "head_moved", "{v}");
    assert_eq!(v["error"]["code"], "conflict", "{v}");
    assert_eq!(v["error"]["retryable"], false, "{v}");
    let hint = v["error"]["hint"].as_str().unwrap();
    assert!(hint.contains("`leep log -n 1 main`"), "{hint}");
    assert!(
        hint.contains(&format!("if that is {mine}, an earlier land went through")),
        "{hint}"
    );
    assert_eq!(env.head(), Some(other), "nothing moved");

    // The text form says the same on stderr.
    let out = env.run(&[
        "land",
        &mine,
        "--ref",
        "main",
        "--expect-head",
        &short(env.base),
    ]);
    assert_eq!(out.status.code(), Some(5));
    let err = text(&out.stderr);
    assert!(err.contains("where the land expected it"), "{err}");
    assert!(err.contains("an earlier land went through"), "{err}");

    // A conflict on the expected head: also 5, no server_code.
    let clash = env.mock.seed_on(
        "review/y",
        Some(env.base),
        &[("c.txt", "clash\n", REG)],
        &[],
    );
    let (code, v) = env.json(&[
        "land",
        &clash.to_string(),
        "--ref",
        "main",
        "--expect-head",
        &other.to_string(),
    ]);
    assert_eq!(code, Some(5), "{v}");
    assert_eq!(v["status"], "conflicts", "{v}");
    assert!(v.get("error").is_none(), "{v}");
    assert_eq!(v["expect"], serde_json::json!({ "head": other }), "{v}");
    assert_eq!(env.head(), Some(other));
}

/// `--expect-head` takes digits only, and the id resolved must start with
/// them: a ref named like an id never stands in for one.
#[test]
fn the_expected_head_is_an_id_never_a_name() {
    let env = Env::new();
    env.mock
        .data
        .lock()
        .unwrap()
        .set_ref("abcdef12", Some(env.base), "create", None);
    let mine = env.mine.to_string();
    for (head, code) in [("main", 1), ("abcdef12", 4), ("abc", 1), ("absent", 1)] {
        let out = env.run(&["land", &mine, "--ref", "main", "--expect-head", head]);
        assert_eq!(
            out.status.code(),
            Some(code),
            "{head}: {}",
            text(&out.stderr)
        );
    }
    assert_eq!(env.expect_lands(), 0, "nothing sent");
    assert_eq!(env.head(), Some(env.base));
}

#[test]
fn absent_needs_create_and_lands_only_on_a_missing_ref() {
    let env = Env::new();
    let mine = env.mine.to_string();
    let out = env.run(&[
        "land",
        &mine,
        "--ref",
        "new",
        "--expect-head",
        "absent",
        "--create",
    ]);
    assert_eq!(out.status.code(), Some(0), "{}", text(&out.stderr));
    assert!(
        text(&out.stdout).contains("created"),
        "{}",
        text(&out.stdout)
    );
    let (code, v) = env.json(&[
        "land",
        &mine,
        "--ref",
        "main",
        "--expect-head",
        "absent",
        "--create",
    ]);
    assert_eq!(code, Some(5), "{v}");
    assert_eq!(v["error"]["server_code"], "head_moved", "{v}");
}

#[test]
fn expect_parent_expects_the_revisions_first_parent() {
    let env = Env::new();
    let mine = env.mine.to_string();
    let (code, v) = env.json(&["land", &mine, "--ref", "main", "--check", "--expect-parent"]);
    assert_eq!(code, Some(0), "{v}");
    assert_eq!(v["expect_checked"], true, "{v}");
    assert_eq!(env.head(), Some(env.base), "a check moves nothing");
    let other = env.mock.seed(Some(env.base), &[("c.txt", "c\n", REG)], &[]);
    let (code, v) = env.json(&["land", &mine, "--ref", "main", "--expect-parent"]);
    assert_eq!(code, Some(5), "{v}");
    assert_eq!(v["error"]["server_code"], "head_moved", "{v}");
    assert_eq!(env.head(), Some(other));
}

/// A server without the route is exit 1 and is never sent the land on
/// `POST /v1/land` instead; a check it answers without `expect_checked`
/// is exit 1 too.
#[test]
fn a_server_without_the_route_lands_nothing() {
    let env = Env::new();
    env.mock.data.lock().unwrap().land_expect = false;
    let mine = env.mine.to_string();
    let base = short(env.base);
    let out = env.run(&["land", &mine, "--ref", "main", "--expect-head", &base]);
    assert_eq!(out.status.code(), Some(1), "{}", text(&out.stderr));
    assert!(text(&out.stderr).contains("does not check expected heads"));
    assert_eq!(env.expect_lands(), 1, "sent once");
    assert!(!env.requests().iter().any(|r| r == "POST /v1/land"));
    let out = env.run(&[
        "land",
        &mine,
        "--ref",
        "main",
        "--expect-head",
        &base,
        "--check",
    ]);
    assert_eq!(out.status.code(), Some(1), "{}", text(&out.stderr));
    assert!(
        text(&out.stderr).contains("without comparing the head"),
        "{}",
        text(&out.stderr)
    );
    assert_eq!(env.head(), Some(env.base));
}

/// The 503 of a follower whose leader is older is sent again under the
/// same land id, and lands once that passes.
#[test]
fn a_land_refused_for_an_older_leader_is_resent_under_its_id() {
    let env = Env::new();
    env.mock.data.lock().unwrap().expect_refusals = 1;
    let mine = env.mine.to_string();
    let out = env.run(&[
        "land",
        &mine,
        "--ref",
        "main",
        "--expect-head",
        &short(env.base),
    ]);
    assert_eq!(out.status.code(), Some(0), "{}", text(&out.stderr));
    let d = env.mock.data.lock().unwrap();
    assert_eq!(d.expect_lands.len(), 2);
    assert_eq!(d.expect_lands[0].land_id, d.expect_lands[1].land_id);
}

/// Inside a working copy the REV form changes nothing there; a plain land
/// refuses the flags.
#[test]
fn a_working_copy_is_left_alone() {
    let env = Env::new();
    let wc = tempfile::tempdir().unwrap();
    let init = env.run_in(wc.path(), &["init", "."]);
    assert!(init.status.success(), "{}", text(&init.stderr));
    let state = std::fs::read(wc.path().join(".leep/state.json")).unwrap();
    let a = std::fs::read(wc.path().join("a.txt")).unwrap();
    let mine = env.mine.to_string();
    let out = env.run_in(
        wc.path(),
        &[
            "land",
            &mine,
            "--ref",
            "main",
            "--expect-head",
            &short(env.base),
        ],
    );
    assert_eq!(out.status.code(), Some(0), "{}", text(&out.stderr));
    assert_eq!(env.head(), Some(env.mine));
    assert_eq!(
        std::fs::read(wc.path().join(".leep/state.json")).unwrap(),
        state
    );
    assert_eq!(std::fs::read(wc.path().join("a.txt")).unwrap(), a);

    let out = env.run_in(wc.path(), &["land", "--expect-head", &short(env.mine)]);
    assert_eq!(out.status.code(), Some(1), "{}", text(&out.stderr));
    assert!(
        text(&out.stderr).contains("need a revision to land"),
        "{}",
        text(&out.stderr)
    );
}

#[test]
fn the_command_line_needs_ref_and_refuses_squash_with_a_revision() {
    let env = Env::new();
    let mine = env.mine.to_string();
    let base = short(env.base);
    for args in [
        vec!["land", &mine, "--expect-head", &base],
        vec!["land", &mine, "--ref", "main"],
        vec![
            "land",
            &mine,
            "--ref",
            "main",
            "--squash",
            "--expect-head",
            &base,
        ],
        vec![
            "land",
            &mine,
            "--ref",
            "main",
            "--expect-head",
            &base,
            "--expect-parent",
        ],
    ] {
        let out = env.run(&args);
        assert_eq!(
            out.status.code(),
            Some(2),
            "{args:?}: {}",
            text(&out.stderr)
        );
    }
    assert_eq!(env.expect_lands(), 0);
}

/// `--squash --expect-head` refuses before it makes anything when the
/// target is not at that head; `--squash --expect-parent` lands expecting
/// the squash's own parent.
#[test]
fn a_squash_expects_the_head_too() {
    let env = Env::new();
    let wc = tempfile::tempdir().unwrap();
    let ok = |args: &[&str]| {
        let out = env.run_in(wc.path(), args);
        assert!(out.status.success(), "{args:?}: {}", text(&out.stderr));
    };
    ok(&["init", "."]);
    ok(&["switch", "-c", "review/s"]);
    std::fs::write(wc.path().join("a.txt"), "squashed\n").unwrap();
    ok(&["commit", "-m", "s: one"]);
    ok(&["land", "--ref", "review/s"]);
    let other = env.mock.seed(Some(env.base), &[("c.txt", "c\n", REG)], &[]);
    let before = env.mock.data.lock().unwrap().changesets.len();
    let out = env.run_in(
        wc.path(),
        &[
            "--json",
            "land",
            "--squash",
            "--ref",
            "main",
            "-m",
            "s: all",
            "--expect-head",
            &short(env.base),
        ],
    );
    assert_eq!(out.status.code(), Some(5), "{}", text(&out.stderr));
    assert_eq!(
        env.mock.data.lock().unwrap().changesets.len(),
        before,
        "nothing made"
    );
    assert_eq!(env.head(), Some(other));

    let out = env.run_in(
        wc.path(),
        &[
            "land",
            "--squash",
            "--ref",
            "main",
            "-m",
            "s: all",
            "--expect-head",
            &short(other),
        ],
    );
    assert_eq!(out.status.code(), Some(0), "{}", text(&out.stderr));
    let d = env.mock.data.lock().unwrap();
    let sent = d.expect_lands.last().unwrap();
    assert_eq!(sent.expect, Some(ExpectedHead::Head(other)));
    // Built on the fork, replayed onto exactly the head expected.
    assert_eq!(d.changesets[&d.refs["main"]].parents, vec![other]);
}

#[test]
fn a_squash_with_expect_parent_expects_the_squashs_parent() {
    let env = Env::new();
    let wc = tempfile::tempdir().unwrap();
    let ok = |args: &[&str]| {
        let out = env.run_in(wc.path(), args);
        assert!(out.status.success(), "{args:?}: {}", text(&out.stderr));
    };
    ok(&["init", "."]);
    ok(&["switch", "-c", "review/s"]);
    std::fs::write(wc.path().join("a.txt"), "squashed\n").unwrap();
    ok(&["commit", "-m", "s: one"]);
    ok(&["land", "--ref", "review/s"]);
    ok(&[
        "land",
        "--squash",
        "--ref",
        "main",
        "-m",
        "s: all",
        "--expect-parent",
    ]);
    let d = env.mock.data.lock().unwrap();
    let sent = d.expect_lands.last().unwrap();
    let parent = d.changesets[&sent.changeset].parents[0];
    assert_eq!(parent, env.base);
    assert_eq!(sent.expect, Some(ExpectedHead::Head(parent)));
}
