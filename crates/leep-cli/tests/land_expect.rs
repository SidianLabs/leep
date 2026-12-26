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
        hint.contains(&format!(
            "`leep reflog main` shows `landed {mine}` if an earlier land of it went through"
        )),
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
    assert!(
        err.contains("if an earlier land of it went through"),
        "{err}"
    );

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
        // A land id is for a named revision only.
        vec![
            "land",
            "--ref",
            "main",
            "--land-id",
            "00112233445566778899aabbccddeeff",
        ],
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

impl Env {
    /// A working copy on `review/s`, one commit above `base` changing
    /// `a.txt`, landed on the review ref.
    fn branch(&self) -> tempfile::TempDir {
        let wc = tempfile::tempdir().unwrap();
        for args in [
            &["init", "."][..],
            &["switch", "-c", "review/s"],
            &["commit", "-m", "s: one"],
            &["land", "--ref", "review/s"],
        ] {
            if args[0] == "commit" {
                std::fs::write(wc.path().join("a.txt"), "squashed\n").unwrap();
            }
            let out = self.run_in(wc.path(), args);
            assert!(out.status.success(), "{args:?}: {}", text(&out.stderr));
        }
        wc
    }
}

const SQUASH: [&str; 6] = ["land", "--squash", "--ref", "main", "-m", "s: all"];

/// A squash whose land went through but whose answer was lost is sent
/// again under its kept land id by the same command, which reports it
/// landed: the target moved because of it, so the client compares nothing
/// first, and the server answers from its record. A check meanwhile does
/// not say that nothing landed.
#[test]
fn a_lost_answer_to_a_squash_with_expect_head_is_sent_again_and_reports_landed() {
    let env = Env::new();
    let wc = env.branch();
    let base = short(env.base);
    let cmd = [&SQUASH[..], &["--expect-head", &base]].concat();
    // Enough to outlast the client's own resends.
    env.mock.data.lock().unwrap().lose_land_answers = 4;
    let out = env.run_in(wc.path(), &cmd);
    assert_eq!(out.status.code(), Some(3), "{}", text(&out.stderr));
    let landed = env.head().unwrap();
    assert_ne!(landed, env.base, "it did land");

    let check = [&cmd[..], &["--check"]].concat();
    let out = env.run_in(wc.path(), &check);
    let err = text(&out.stderr);
    assert!(!err.contains("nothing was made or landed"), "{err}");
    assert!(err.contains("may have gone through"), "{err}");

    let sent = env.expect_lands();
    let out = env.run_in(wc.path(), &cmd);
    let err = text(&out.stderr);
    assert_eq!(out.status.code(), Some(0), "{err}");
    assert!(err.contains("got no answer; sending"), "{err}");
    assert!(!err.contains("without this check"), "{err}");
    assert!(text(&out.stdout).contains(&format!("Landed {landed} on main")));
    assert_eq!(env.head(), Some(landed), "landed once");
    let d = env.mock.data.lock().unwrap();
    assert_eq!(d.expect_lands.len(), sent + 1);
    assert_eq!(d.expect_lands[0].land_id, d.expect_lands[sent].land_id);
}

/// A plain squash whose answer was lost after it landed rebased, then the
/// same with `--expect-parent`: the kept land id is answered from the
/// record, a land that was never compared. The command says so and exits
/// 1, and sends no new land id.
#[test]
fn a_squash_landed_earlier_without_the_check_says_so() {
    let env = Env::new();
    let wc = env.branch();
    // The squash is built on `base`; `main` moves, so it lands rebased.
    let other = env.mock.seed(Some(env.base), &[("c.txt", "c\n", REG)], &[]);
    env.mock.data.lock().unwrap().lose_land_answers = 4;
    let out = env.run_in(wc.path(), &SQUASH);
    assert_eq!(out.status.code(), Some(3), "{}", text(&out.stderr));
    let landed = env.head().unwrap();
    let parent = env.mock.data.lock().unwrap().changesets[&landed].parents[0];
    assert_eq!(parent, other, "landed rebased");
    let first = env
        .requests()
        .iter()
        .filter(|r| *r == "POST /v1/land")
        .count();
    assert!(first > 0);

    let cmd = [&SQUASH[..], &["--json", "--expect-parent"]].concat();
    let out = env.run_in(wc.path(), &cmd);
    let err = text(&out.stderr);
    assert_eq!(out.status.code(), Some(1), "{err}");
    assert!(
        err.contains(&format!(
            "it landed earlier, without this check, as {landed}"
        )),
        "{err}"
    );
    let v: serde_json::Value = serde_json::from_slice(&out.stdout).unwrap();
    assert_eq!(v["expect_checked"], false, "{v}");
    assert_eq!(env.head(), Some(landed), "nothing more landed");
    let d = env.mock.data.lock().unwrap();
    let sent = d.expect_lands.last().unwrap();
    assert_eq!(sent.expect, Some(ExpectedHead::Head(env.base)));
    let key = serde_json::to_string(&("main", &sent.land_id)).unwrap();
    assert!(
        d.land_answers.contains_key(&key),
        "the kept id, not a new one"
    );
    assert_eq!(
        d.land_answers.len(),
        2,
        "the review ref's land and this one"
    );
}

/// A squash's kept land id whose resend meets a server without the route:
/// the first land may have gone through, so the outcome is unknown and the
/// id stays; once the route is back, the same command reports it landed.
#[test]
fn a_kept_land_that_meets_a_server_without_the_route_is_unknown() {
    let env = Env::new();
    let wc = env.branch();
    let base = short(env.base);
    let cmd = [&SQUASH[..], &["--expect-head", &base]].concat();
    env.mock.data.lock().unwrap().lose_land_answers = 4;
    let out = env.run_in(wc.path(), &cmd);
    assert_eq!(out.status.code(), Some(3), "{}", text(&out.stderr));
    let landed = env.head().unwrap();

    env.mock.data.lock().unwrap().land_expect = false;
    let out = env.run_in(wc.path(), &cmd);
    let err = text(&out.stderr);
    assert_ne!(out.status.code(), Some(0), "{err}");
    assert!(err.contains("whether it landed is unknown"), "{err}");
    assert!(err.contains("shows `landed "), "{err}");
    assert!(!err.contains("; nothing landed"), "{err}");

    env.mock.data.lock().unwrap().land_expect = true;
    let out = env.run_in(wc.path(), &cmd);
    assert_eq!(out.status.code(), Some(0), "{}", text(&out.stderr));
    assert_eq!(env.head(), Some(landed), "landed once");
}

/// `--expect-head absent` cannot be met by a squash, which needs an
/// existing ref; the refusal says so instead of suggesting --create.
#[test]
fn a_squash_cannot_expect_an_absent_ref() {
    let env = Env::new();
    let wc = env.branch();
    let out = env.run_in(
        wc.path(),
        &[&SQUASH[..], &["--expect-head", "absent"]].concat(),
    );
    let err = text(&out.stderr);
    assert_eq!(out.status.code(), Some(1), "{err}");
    assert!(
        err.contains("a squash lands only on a ref that exists"),
        "{err}"
    );
    assert!(!err.contains("add --create"), "{err}");
}

/// The land id this working copy keeps for a land whose answer was lost.
fn kept_land_id(wc: &Path) -> Option<String> {
    let state = std::fs::read_to_string(wc.join(".leep/state.json")).unwrap();
    let v: serde_json::Value = serde_json::from_str(&state).unwrap();
    v["pending_land"]["land_id"].as_str().map(str::to_string)
}

/// A lost answer, then a resend that a redirect off the route stops: this
/// try landed nothing, the first is unknown, and the kept id stays for the
/// same command, which lands it once when the redirect is gone.
#[test]
fn a_kept_land_redirected_off_its_route_stays_unknown() {
    let env = Env::new();
    let wc = env.branch();
    let base = short(env.base);
    let cmd = [&SQUASH[..], &["--expect-head", &base]].concat();
    env.mock.data.lock().unwrap().lose_land_answers = 4;
    let out = env.run_in(wc.path(), &cmd);
    assert_eq!(out.status.code(), Some(3), "{}", text(&out.stderr));
    let landed = env.head().unwrap();
    let kept = kept_land_id(wc.path()).expect("kept");

    let plain = |env: &Env| {
        env.requests()
            .iter()
            .filter(|r| *r == "POST /v1/land")
            .count()
    };
    let before = plain(&env);
    env.mock.data.lock().unwrap().redirect_expect_to = Some("/v1/land".into());
    let out = env.run_in(wc.path(), &cmd);
    let err = text(&out.stderr);
    assert_ne!(out.status.code(), Some(0), "{err}");
    assert!(
        err.contains("redirected a land with an expected head"),
        "{err}"
    );
    assert!(err.contains("whether it landed is unknown"), "{err}");
    assert!(!err.contains("nothing landed\n"), "{err}");
    assert!(err.contains("rewrites the path"), "{err}");
    assert!(
        err.contains("The land id stays in this working copy"),
        "{err}"
    );
    assert_eq!(kept_land_id(wc.path()), Some(kept.clone()), "the id stays");
    assert_eq!(plain(&env), before, "never sent to POST /v1/land");

    env.mock.data.lock().unwrap().redirect_expect_to = None;
    let out = env.run_in(wc.path(), &cmd);
    assert_eq!(out.status.code(), Some(0), "{}", text(&out.stderr));
    assert_eq!(env.head(), Some(landed), "landed once");
    let d = env.mock.data.lock().unwrap();
    assert_eq!(
        d.expect_lands
            .last()
            .unwrap()
            .land_id
            .as_ref()
            .map(|i| i.to_string()),
        Some(kept)
    );
}

/// `leep land REV` keeps no land id: after a lost answer and a refused
/// redirect, its hint points only to the ref log.
#[test]
fn a_revision_whose_resend_is_redirected_points_to_the_ref_log() {
    let env = Env::new();
    {
        let mut d = env.mock.data.lock().unwrap();
        d.lose_land_answers = 1;
        d.redirect_after_loss = Some("/v1/land".into());
    }
    let mine = env.mine.to_string();
    let out = env.run(&[
        "land",
        &mine,
        "--ref",
        "main",
        "--expect-head",
        &short(env.base),
    ]);
    let err = text(&out.stderr);
    assert_ne!(out.status.code(), Some(0), "{err}");
    assert!(err.contains("whether it landed is unknown"), "{err}");
    assert!(
        err.contains(&format!("`leep reflog main` shows `landed {mine}`")),
        "{err}"
    );
    assert!(!err.contains("land id stays"), "{err}");
    assert_eq!(env.head(), Some(env.mine), "the first attempt landed");
}

/// After the land, the read that tells a compared land from an earlier
/// uncompared one fails: the command still finishes as landed, moves the
/// working copy, says it could not tell and how to look, and exits 1.
#[test]
fn a_failed_read_after_a_resent_land_still_finishes_as_landed() {
    let env = Env::new();
    let wc = env.branch();
    let base = short(env.base);
    let cmd = [&SQUASH[..], &["--expect-head", &base]].concat();
    env.mock.data.lock().unwrap().lose_land_answers = 4;
    let out = env.run_in(wc.path(), &cmd);
    assert_eq!(out.status.code(), Some(3), "{}", text(&out.stderr));
    let landed = env.head().unwrap();

    env.mock
        .data
        .lock()
        .unwrap()
        .fail_changeset_reads
        .insert(landed);
    let json = [&cmd[..], &["--json"]].concat();
    let out = env.run_in(wc.path(), &json);
    let err = text(&out.stderr);
    assert_eq!(out.status.code(), Some(1), "{err}");
    assert!(err.contains("could not be read"), "{err}");
    assert!(err.contains(&format!("`leep log -n 2 {landed}`")), "{err}");
    let v: serde_json::Value = serde_json::from_slice(&out.stdout).unwrap();
    assert_eq!(v["status"], "landed", "{v}");
    assert!(v["expect_checked"].is_null(), "{v}");
    assert_eq!(kept_land_id(wc.path()), None, "settled");
    env.mock.data.lock().unwrap().fail_changeset_reads.clear();
    let out = env.run_in(wc.path(), &["status"]);
    let status = text(&out.stdout);
    assert!(
        status.contains(&short(landed)),
        "the working copy followed: {status}"
    );
}

/// A resent squash answered "landed" with `moved: false`, naming a
/// changeset the head already holds (the server found nothing to move, as
/// it answers when the changeset is in the head's history), was compared
/// now: it is not taken for an earlier uncompared land, though that
/// changeset's first parent is not the head.
#[test]
fn a_resent_land_that_moved_nothing_is_not_called_unchecked() {
    let env = Env::new();
    let wc = env.branch();
    let base = short(env.base);
    let cmd = [&SQUASH[..], &["--expect-head", &base]].concat();
    env.mock.data.lock().unwrap().lose_land_answers = 4;
    let out = env.run_in(wc.path(), &cmd);
    assert_eq!(out.status.code(), Some(3), "{}", text(&out.stderr));

    // The ref put back at a head that holds the content, as if the first
    // try had never landed and another land had brought the same files.
    let head = env
        .mock
        .seed(Some(env.base), &[("a.txt", "squashed\n", REG)], &[]);
    let other = env.mock.seed(Some(head), &[("d.txt", "d\n", REG)], &[]);
    env.mock.data.lock().unwrap().land_fixed = Some(serde_json::json!({
        "status": "landed", "landed": head, "rebased": false, "attempts": 1, "moved": false
    }));
    let at = short(other);
    let cmd = [&SQUASH[..], &["--expect-head", &at]].concat();
    let out = env.run_in(wc.path(), &cmd);
    let err = text(&out.stderr);
    assert_eq!(out.status.code(), Some(0), "{err}");
    assert!(!err.contains("without this check"), "{err}");
}
