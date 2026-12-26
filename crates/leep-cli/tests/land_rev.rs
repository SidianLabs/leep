//! `leep land REV --ref REF` without `--expect-*` (ADR 0141, "The CLI"):
//! a revision the server has, landed with no working copy, by running the
//! `leep` binary against the in-memory mock server.

mod common;

use std::collections::BTreeMap;
use std::path::Path;
use std::process::{Command, Output};

use common::{Mock, Tokens};
use leep_core::{Changeset, ChangesetId, FileKind};

const REG: FileKind = FileKind::Regular;

fn text(b: &[u8]) -> String {
    String::from_utf8_lossy(b).into_owned()
}

fn short(id: ChangesetId) -> String {
    id.to_string()[..12].to_string()
}

/// `main` at `base`; `mine` (on `review/x`) changes `a.txt` on it.
struct Env {
    mock: Mock,
    cache: tempfile::TempDir,
    /// Not a working copy: the REV form needs none.
    dir: tempfile::TempDir,
    token: Option<&'static str>,
    base: ChangesetId,
    mine: ChangesetId,
}

impl Env {
    fn new() -> Env {
        Env::on(Mock::start(), None)
    }

    fn on(mock: Mock, token: Option<&'static str>) -> Env {
        {
            let mut d = mock.data.lock().unwrap();
            d.land_ids = true;
            d.land_check = true;
            d.land_expect = true;
            d.codes = true;
        }
        let base = mock.seed(None, &[("a.txt", "a\n", REG), ("b.txt", "b\n", REG)], &[]);
        let mine = mock.seed_as(
            "review/x",
            "x: mine",
            Some(base),
            &[("a.txt", "mine\n", REG)],
            &[],
        );
        Env {
            mock,
            cache: tempfile::tempdir().unwrap(),
            dir: tempfile::tempdir().unwrap(),
            token,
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
        if let Some(t) = self.token {
            c.env("LEEP_TOKEN", t);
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

    fn head(&self, name: &str) -> Option<ChangesetId> {
        self.mock.data.lock().unwrap().refs.get(name).copied()
    }

    /// The lands sent, to either route.
    fn lands(&self) -> usize {
        let d = self.mock.data.lock().unwrap();
        d.requests
            .iter()
            .filter(|r| r.as_str() == "POST /v1/land" || r.as_str() == "POST /v1/land/expect")
            .count()
    }

    fn requests(&self) -> Vec<String> {
        self.mock.data.lock().unwrap().requests.clone()
    }

    /// A changeset on `parent` that changes `path`, put on no ref.
    fn commit(&self, parent: ChangesetId, path: &str, body: &str, message: &str) -> ChangesetId {
        let name = format!("tmp/{message}");
        let id = self
            .mock
            .seed_as(&name, message, Some(parent), &[(path, body, REG)], &[]);
        self.mock.data.lock().unwrap().refs.remove(&name);
        id
    }
}

#[test]
fn a_revision_lands_by_id_outside_a_working_copy_through_the_plain_route() {
    let env = Env::new();
    let mine = env.mine.to_string();
    let out = env.run(&["land", &mine, "--ref", "main"]);
    assert_eq!(out.status.code(), Some(0), "{}", text(&out.stderr));
    let stdout = text(&out.stdout);
    assert!(
        stdout.starts_with(&format!("Landed {mine} on main (1 attempt)")),
        "{stdout}"
    );
    assert!(
        text(&out.stderr).contains(&format!("landing {} on main", short(env.mine))),
        "{}",
        text(&out.stderr)
    );
    assert_eq!(env.head("main"), Some(env.mine));
    let reqs = env.requests();
    assert!(reqs.iter().any(|r| r == "POST /v1/land"), "{reqs:?}");
    assert!(
        !reqs.iter().any(|r| r == "POST /v1/land/expect"),
        "{reqs:?}"
    );
    assert!(
        !env.dir.path().join(".leep").exists(),
        "no working copy is made"
    );
}

#[test]
fn a_prefix_or_a_name_is_resolved_once_and_the_id_said() {
    let env = Env::new();
    let out = env.run(&["land", &short(env.mine), "--ref", "main"]);
    assert_eq!(out.status.code(), Some(0), "{}", text(&out.stderr));
    assert_eq!(env.head("main"), Some(env.mine));

    let env = Env::new();
    let out = env.run(&["land", "review/x", "--ref", "main"]);
    assert_eq!(out.status.code(), Some(0), "{}", text(&out.stderr));
    let err = text(&out.stderr);
    assert!(
        err.contains(&format!("landing {} (review/x) on main", short(env.mine))),
        "{err}"
    );
    assert_eq!(env.head("main"), Some(env.mine));
}

#[test]
fn a_moved_target_gets_a_rebased_copy() {
    let env = Env::new();
    let other = env.mock.seed(Some(env.base), &[("c.txt", "c\n", REG)], &[]);
    let (code, v) = env.json(&["land", &env.mine.to_string(), "--ref", "main"]);
    assert_eq!(code, Some(0), "{v}");
    assert_eq!(v["rebased"], true, "{v}");
    let head = env.head("main").unwrap();
    assert_ne!(head, env.mine);
    assert_ne!(head, other);
    let out = env.run(&["land", "review/x", "--ref", "main"]);
    assert_eq!(out.status.code(), Some(0), "{}", text(&out.stderr));
}

#[test]
fn a_conflict_lands_nothing_and_writes_nothing() {
    let env = Env::new();
    let theirs = env
        .mock
        .seed(Some(env.base), &[("a.txt", "theirs\n", REG)], &[]);
    let out = env.run(&["land", &env.mine.to_string(), "--ref", "main"]);
    assert_eq!(out.status.code(), Some(5), "{}", text(&out.stderr));
    let stdout = text(&out.stdout);
    assert!(stdout.contains("conflicts with main"), "{stdout}");
    assert!(stdout.contains("a.txt"), "{stdout}");
    assert!(
        text(&out.stderr).contains("resolve it in a working copy"),
        "{}",
        text(&out.stderr)
    );
    assert_eq!(env.head("main"), Some(theirs));
    assert_eq!(std::fs::read_dir(env.dir.path()).unwrap().count(), 0);
}

#[test]
fn a_missing_ref_needs_create_and_nothing_is_sent_without_it() {
    let env = Env::new();
    let mine = env.mine.to_string();
    let out = env.run(&["land", &mine, "--ref", "release"]);
    assert_eq!(out.status.code(), Some(4), "{}", text(&out.stderr));
    assert!(
        text(&out.stderr).contains("--create"),
        "{}",
        text(&out.stderr)
    );
    assert_eq!(env.lands(), 0);
    let out = env.run(&["land", &mine, "--ref", "release", "--create"]);
    assert_eq!(out.status.code(), Some(0), "{}", text(&out.stderr));
    assert_eq!(env.head("release"), Some(env.mine));
}

#[test]
fn json_names_the_land_id_and_the_stack_on_success() {
    let env = Env::new();
    let (code, v) = env.json(&["land", &env.mine.to_string(), "--ref", "main"]);
    assert_eq!(code, Some(0), "{v}");
    let id = v["land_id"].as_str().unwrap();
    assert_eq!(id.len(), 32, "{v}");
    assert!(id
        .bytes()
        .all(|b| b.is_ascii_hexdigit() && !b.is_ascii_uppercase()));
    assert_eq!(v["stack"], serde_json::json!([env.mine.to_string()]), "{v}");
}

#[test]
fn a_given_land_id_gets_the_recorded_answer_and_never_lands_twice() {
    let env = Env::new();
    let mine = env.mine.to_string();
    let id = "00112233445566778899aabbccddeeff";
    let (code, v) = env.json(&["land", &mine, "--ref", "main", "--land-id", id]);
    assert_eq!(code, Some(0), "{v}");
    assert_eq!(v["land_id"], id);
    // main moves on; the same land sent again is answered from the record.
    let later = env.mock.seed(Some(env.mine), &[("c.txt", "c\n", REG)], &[]);
    let (code, v) = env.json(&["land", &mine, "--ref", "main", "--land-id", id]);
    assert_eq!(code, Some(0), "{v}");
    assert_eq!(v["landed"], mine, "{v}");
    assert_eq!(env.head("main"), Some(later), "nothing moved");
    // The id is for that land only.
    let other = env.commit(env.base, "d.txt", "d\n", "other");
    let (code, v) = env.json(&["land", &other.to_string(), "--ref", "main", "--land-id", id]);
    assert_eq!(code, Some(1), "{v}");
    assert_eq!(v["error"]["server_code"], "land_id_reused", "{v}");
    assert_eq!(env.head("main"), Some(later));
}

#[test]
fn a_land_id_in_upper_case_or_of_the_wrong_length_is_refused_before_a_request() {
    let env = Env::new();
    let mine = env.mine.to_string();
    for bad in [
        "00112233445566778899AABBCCDDEEFF",
        "00112233445566778899aabbccddee",
        "00112233445566778899aabbccddeef",
        &"ab".repeat(33),
        "not-hex-at-all-not-hex-at-all-xx",
    ] {
        let out = env.run(&["land", &mine, "--ref", "main", "--land-id", bad]);
        assert_eq!(out.status.code(), Some(1), "{bad}: {}", text(&out.stderr));
        assert!(
            text(&out.stderr).contains("--land-id takes 32 to 64 lowercase hex digits"),
            "{}",
            text(&out.stderr)
        );
    }
    // Only the notices every command asks for at its end.
    let sent: Vec<String> = env
        .requests()
        .into_iter()
        .filter(|r| r != "GET /v1/notices")
        .collect();
    assert!(sent.is_empty(), "{sent:?}");
}

#[test]
fn a_lost_answer_names_the_land_id_and_sending_it_again_lands_once() {
    let env = Env::new();
    let mine = env.mine.to_string();
    // Every try of the run lands, or has landed, but no answer comes back.
    env.mock.data.lock().unwrap().lose_land_answers = 10;
    let (code, v) = env.json(&["land", &mine, "--ref", "main"]);
    assert_eq!(code, Some(3), "{v}");
    let id = v["error"]["land_id"].as_str().unwrap().to_string();
    let hint = v["error"]["hint"].as_str().unwrap();
    assert!(hint.contains(&format!("--land-id {id}")), "{hint}");
    assert_eq!(env.head("main"), Some(env.mine), "it did land");
    env.mock.data.lock().unwrap().lose_land_answers = 0;
    let later = env.mock.seed(Some(env.mine), &[("c.txt", "c\n", REG)], &[]);
    let out = env.run(&["land", &mine, "--ref", "main", "--land-id", &id]);
    assert_eq!(out.status.code(), Some(0), "{}", text(&out.stderr));
    assert!(text(&out.stdout).starts_with(&format!("Landed {mine} on main")));
    assert_eq!(env.head("main"), Some(later), "landed once");
}

#[test]
fn inside_a_working_copy_the_copy_is_left_alone() {
    let env = Env::new();
    let wc = tempfile::tempdir().unwrap();
    let out = env.run_in(wc.path(), &["init", "."]);
    assert!(out.status.success(), "{}", text(&out.stderr));
    std::fs::write(wc.path().join("b.txt"), "edited\n").unwrap();
    let read = |p: &str| std::fs::read(wc.path().join(p)).unwrap();
    let before = (
        read(".leep/state.json"),
        read(".leep/config.json"),
        read("a.txt"),
        read("b.txt"),
    );
    let out = env.run_in(wc.path(), &["land", &env.mine.to_string(), "--ref", "main"]);
    assert_eq!(out.status.code(), Some(0), "{}", text(&out.stderr));
    assert_eq!(env.head("main"), Some(env.mine));
    let after = (
        read(".leep/state.json"),
        read(".leep/config.json"),
        read("a.txt"),
        read("b.txt"),
    );
    assert!(before == after, "the working copy changed");
}

#[test]
fn check_answers_without_landing() {
    let env = Env::new();
    let mine = env.mine.to_string();
    let out = env.run(&["land", &mine, "--ref", "main", "--check"]);
    assert_eq!(out.status.code(), Some(0), "{}", text(&out.stderr));
    assert!(
        text(&out.stdout).contains("would land"),
        "{}",
        text(&out.stdout)
    );
    assert_eq!(env.head("main"), Some(env.base));

    let theirs = env
        .mock
        .seed(Some(env.base), &[("a.txt", "theirs\n", REG)], &[]);
    let out = env.run(&["land", &mine, "--ref", "main", "--check"]);
    assert_eq!(out.status.code(), Some(5), "{}", text(&out.stderr));
    assert_eq!(env.head("main"), Some(theirs));

    let env = Env::new();
    env.mock
        .data
        .lock()
        .unwrap()
        .require_review
        .insert("main".into());
    let out = env.run(&["land", &env.mine.to_string(), "--ref", "main", "--check"]);
    assert_eq!(out.status.code(), Some(1), "{}", text(&out.stderr));
    assert!(
        text(&out.stderr).contains("would be refused"),
        "{}",
        text(&out.stderr)
    );
    assert_eq!(env.lands(), 0);
}

#[test]
fn a_land_the_policy_refuses_says_how_to_get_it_reviewed() {
    let env = Env::new();
    env.mock
        .data
        .lock()
        .unwrap()
        .require_review
        .insert("main".into());
    let out = env.run(&["land", &env.mine.to_string(), "--ref", "main"]);
    assert_eq!(out.status.code(), Some(1), "{}", text(&out.stderr));
    assert!(
        text(&out.stderr).contains("leep review approve"),
        "{}",
        text(&out.stderr)
    );
    assert_eq!(env.head("main"), Some(env.base));
}

#[test]
fn a_read_token_is_refused_and_nothing_lands() {
    let mock = Mock::start_with_auth(Tokens {
        write: "w-token",
        read: "r-token",
    });
    let env = Env::on(mock, Some("r-token"));
    let out = env.run(&["land", &env.mine.to_string(), "--ref", "main"]);
    assert_eq!(out.status.code(), Some(1), "{}", text(&out.stderr));
    assert!(
        text(&out.stderr).contains("write access"),
        "{}",
        text(&out.stderr)
    );
    assert_eq!(env.head("main"), Some(env.base));
}

#[test]
fn the_stack_below_the_revision_is_named_before_anything_is_sent() {
    let env = Env::new();
    let one = env.commit(env.mine, "c.txt", "c\n", "x: one");
    let two = env.commit(one, "d.txt", "d\n", "x: two");
    for check in [true, false] {
        let mut args = vec![
            "land".to_string(),
            two.to_string(),
            "--ref".into(),
            "main".into(),
        ];
        if check {
            args.push("--check".into());
        }
        let args: Vec<&str> = args.iter().map(String::as_str).collect();
        let out = env.run(&args);
        assert_eq!(out.status.code(), Some(0), "{}", text(&out.stderr));
        let err = text(&out.stderr);
        assert!(
            err.contains("3 changesets are not in main's history; this lands them, newest first,"),
            "{err}"
        );
        for (id, subject) in [(two, "x: two"), (one, "x: one"), (env.mine, "x: mine")] {
            assert!(
                err.contains(&format!("  {} seed: {subject}\n", short(id))),
                "{err}"
            );
        }
    }
    assert_ne!(env.head("main"), Some(env.base), "it landed");
}

#[test]
fn a_long_stack_names_twenty_then_counts_the_rest() {
    let env = Env::new();
    let mut top = env.mine;
    for i in 0..24 {
        top = env.commit(top, &format!("f{i}.txt"), "f\n", &format!("x: {i}"));
    }
    let out = env.run(&["--json", "land", &top.to_string(), "--ref", "main"]);
    assert_eq!(out.status.code(), Some(0), "{}", text(&out.stderr));
    let err = text(&out.stderr);
    assert!(
        err.contains("25 changesets are not in main's history"),
        "{err}"
    );
    assert!(err.contains("  and 5 more\n"), "{err}");
    assert_eq!(err.matches(" seed: x: ").count(), 20, "{err}");
    let v: serde_json::Value = serde_json::from_slice(&out.stdout).unwrap();
    assert_eq!(v["stack"].as_array().unwrap().len(), 25, "{v}");
}

#[test]
fn a_branch_that_merged_the_target_counts_only_its_own_chain() {
    let env = Env::new();
    // main: base - m1 - m2; the branch: mine - merge(mine, m1).
    let m1 = env.mock.seed(Some(env.base), &[("m.txt", "1\n", REG)], &[]);
    let merged = {
        let mut d = env.mock.data.lock().unwrap();
        let mut changes = BTreeMap::new();
        changes.extend(d.changesets[&m1].changes.clone());
        d.insert(Changeset {
            parents: vec![env.mine, m1],
            author: "seed".into(),
            timestamp: 2,
            message: "x: merge main".into(),
            changes,
            extra: BTreeMap::new(),
        })
    };
    env.mock.seed(Some(m1), &[("n.txt", "2\n", REG)], &[]);
    let (code, v) = env.json(&["land", &merged.to_string(), "--ref", "main", "--check"]);
    assert_eq!(code, Some(0), "{v}");
    assert_eq!(
        v["stack"],
        serde_json::json!([merged.to_string(), env.mine.to_string()]),
        "{v}"
    );
}

/// The merge hint is for a head that moved past what the branch merged;
/// a branch that merged the present head and is refused for another
/// reason gets that reason's hint only.
#[test]
fn a_branch_that_merged_the_present_head_and_is_refused_gets_no_merge_hint() {
    let env = Env::new();
    let head = env.head("main").unwrap();
    let merged = {
        let mut d = env.mock.data.lock().unwrap();
        d.insert(Changeset {
            parents: vec![env.mine, head],
            author: "seed".into(),
            timestamp: 2,
            message: "x: merge main".into(),
            changes: BTreeMap::new(),
            extra: BTreeMap::new(),
        })
    };
    let rev = merged.to_string();
    let land = ["land", rev.as_str(), "--ref", "main"];
    // A review policy refuses it: its hint, not the merge one.
    env.mock
        .data
        .lock()
        .unwrap()
        .require_review
        .insert("main".into());
    let out = env.run(&land);
    let err = text(&out.stderr);
    assert_ne!(out.status.code(), Some(0), "{err}");
    assert!(err.contains("review"), "{err}");
    assert!(!err.contains("in the list above is a merge"), "{err}");
    // Refused as invalid for another reason, on a head that did not move.
    {
        let mut d = env.mock.data.lock().unwrap();
        d.require_review.clear();
        d.gateway = Some(common::Gateway::LandPage(common::GatewayPage::json(
            400,
            r#"{"error":"invalid input: refused for some other reason"}"#,
        )));
    }
    let out = env.run(&land);
    let err = text(&out.stderr);
    assert_eq!(out.status.code(), Some(1), "{err}");
    assert!(err.contains("some other reason"), "{err}");
    assert!(!err.contains("in the list above is a merge"), "{err}");
    assert_eq!(env.head("main"), Some(head));
}

#[test]
fn a_revision_from_an_unrelated_history_is_refused() {
    let env = Env::new();
    let stranger = env
        .mock
        .seed_on("elsewhere", None, &[("z.txt", "z\n", REG)], &[]);
    let out = env.run(&["land", &stranger.to_string(), "--ref", "main"]);
    assert_eq!(out.status.code(), Some(1), "{}", text(&out.stderr));
    assert!(
        text(&out.stderr).contains("shares no history with main"),
        "{}",
        text(&out.stderr)
    );
    assert_eq!(env.lands(), 0);
    assert_eq!(env.head("main"), Some(env.base));
}

#[test]
fn a_stack_that_cannot_be_read_stops_the_land() {
    let env = Env::new();
    env.mock.data.lock().unwrap().log_status = Some(500);
    let out = env.run(&["land", &env.mine.to_string(), "--ref", "main"]);
    assert_ne!(out.status.code(), Some(0), "{}", text(&out.stderr));
    assert!(
        text(&out.stderr).contains("could not read what a land of"),
        "{}",
        text(&out.stderr)
    );
    assert_eq!(env.lands(), 0);
    assert_eq!(env.head("main"), Some(env.base));
}

#[test]
fn a_revision_the_ref_already_holds_is_said_so() {
    let env = Env::new();
    env.mock.data.lock().unwrap().land_extra = Some(serde_json::json!({"moved": false}));
    let out = env.run(&["land", &env.base.to_string(), "--ref", "main"]);
    assert_eq!(out.status.code(), Some(0), "{}", text(&out.stderr));
    assert!(
        text(&out.stderr).contains(&format!("main already holds {}", short(env.base))),
        "{}",
        text(&out.stderr)
    );
    assert!(
        !text(&out.stderr).contains("are not in main's history"),
        "{}",
        text(&out.stderr)
    );
}
