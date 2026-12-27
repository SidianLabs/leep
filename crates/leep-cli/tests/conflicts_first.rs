//! A land refused for review that would also conflict (ADR 0060, amendment
//! of 2026-12-27): `leep land`, `leep land --squash` and their `--check`
//! ask a server that lists `land-check-conflicts-first` once, within a
//! bound, and say both facts with exit 5, writing nothing; anything else
//! is said as before, with at most one line more.

mod common;

use std::collections::BTreeMap;
use std::path::Path;
use std::process::{Command, Output};
use std::time::{Duration, Instant};

use common::Mock;
use leep_core::{ChangesetId, FileKind};

struct Env {
    mock: Mock,
    cache: tempfile::TempDir,
    wc: tempfile::TempDir,
}

fn text(b: &[u8]) -> String {
    String::from_utf8_lossy(b).into_owned()
}

fn short(id: ChangesetId) -> String {
    id.to_string()[..12].to_string()
}

const REG: FileKind = FileKind::Regular;
const LAND: [&str; 3] = ["land", "--ref", "main"];
const SQUASH: [&str; 6] = ["land", "--squash", "--ref", "main", "-m", "x: all of it"];

impl Env {
    /// `main` requires review and has `a.txt`; the working copy is on
    /// `review/x` with `a.txt` changed and landed there; with `clash`,
    /// `main` then changed `a.txt` too. The server answers conflicts first
    /// when `first`.
    fn new(first: bool, clash: bool) -> Env {
        let mock = Mock::start();
        {
            let mut d = mock.data.lock().unwrap();
            d.land_ids = true;
            d.land_check = true;
            d.land_check_first = first;
        }
        mock.seed(None, &[("a.txt", "a\n", REG), ("b.txt", "b\n", REG)], &[]);
        let env = Env {
            mock,
            cache: tempfile::tempdir().unwrap(),
            wc: tempfile::tempdir().unwrap(),
        };
        env.ok(&["--server", &env.mock.url, "init", "."]);
        env.ok(&["switch", "-c", "review/x"]);
        std::fs::write(env.wc.path().join("a.txt"), "mine\n").unwrap();
        env.ok(&["commit", "-m", "one"]);
        env.ok(&["land"]);
        let root = env.head("main");
        let (path, body) = if clash {
            ("a.txt", "theirs\n")
        } else {
            ("b.txt", "b2\n")
        };
        env.mock.seed(Some(root), &[(path, body, REG)], &[]);
        env.mock
            .data
            .lock()
            .unwrap()
            .require_review
            .insert("main".into());
        env
    }

    fn run(&self, args: &[&str]) -> Output {
        let mut c = Command::new(env!("CARGO_BIN_EXE_leep"));
        for (k, _) in std::env::vars() {
            if k.starts_with("LEEP_") {
                c.env_remove(k);
            }
        }
        c.current_dir(self.wc.path())
            .env("LEEP_CACHE_DIR", self.cache.path())
            .env("LEEP_AUTHOR", "tester")
            .env("NO_COLOR", "1")
            .args(args)
            .output()
            .unwrap()
    }

    fn ok(&self, args: &[&str]) -> String {
        let out = self.run(args);
        assert!(out.status.success(), "{args:?}: {}", text(&out.stderr));
        text(&out.stdout)
    }

    fn json(&self, args: &[&str]) -> (Option<i32>, serde_json::Value) {
        let out = self.run(&[&["--json"][..], args].concat());
        let v = serde_json::from_slice(&out.stdout)
            .unwrap_or_else(|e| panic!("{e}: {}{}", text(&out.stdout), text(&out.stderr)));
        (out.status.code(), v)
    }

    fn head(&self, name: &str) -> ChangesetId {
        self.mock.data.lock().unwrap().refs[name]
    }

    /// The working copy's files, `.leep` included.
    fn files(&self) -> BTreeMap<String, Vec<u8>> {
        dir_files(self.wc.path())
    }

    /// The checks sent with `conflicts_first`.
    fn asked(&self) -> usize {
        let d = self.mock.data.lock().unwrap();
        d.land_checks.iter().filter(|c| c.conflicts_first).count()
    }
}

fn dir_files(dir: &Path) -> BTreeMap<String, Vec<u8>> {
    let mut out = BTreeMap::new();
    let mut todo = vec![dir.to_path_buf()];
    while let Some(d) = todo.pop() {
        for e in std::fs::read_dir(&d).unwrap() {
            let p = e.unwrap().path();
            if p.is_dir() {
                todo.push(p);
            } else if p.file_name().is_some_and(|n| n != "lock") {
                out.insert(p.display().to_string(), std::fs::read(&p).unwrap());
            }
        }
    }
    out
}

/// Refused for review and conflicting: both facts, the conflicts first,
/// exit 5, no request for review offered, nothing written; `--json` has
/// the conflicts answer with `refused`.
#[test]
fn a_refused_land_that_conflicts_says_both_and_writes_nothing() {
    let env = Env::new(true, true);
    let theirs = env.head("main");
    let mine = env.head("review/x");
    let before = env.files();
    let out = env.run(&LAND);
    assert_eq!(out.status.code(), Some(5), "{}", text(&out.stderr));
    let err = text(&out.stderr);
    assert!(
        err.contains(&format!(
            "leep: {} conflicts with what landed on main (now {}) in a.txt; nothing landed, \
             nothing written\nit also needs review: ",
            short(mine),
            short(theirs)
        )),
        "{err}"
    );
    assert!(
        err.contains("needs review before it can land on main"),
        "{err}"
    );
    assert!(
        err.contains("(that is the first thing that holds it back; more may follow)"),
        "{err}"
    );
    // On review/x, `leep sync` would bring in review/x: the hint merges
    // the ref the land went to.
    assert!(
        err.contains(
            "hint: fix the conflicts first, then ask for review: `leep merge main` writes them \
             in this working copy; resolve, commit, run the checks and `leep land --ref main` \
             again; a review asked for now would not cover the fix"
        ),
        "{err}"
    );
    assert!(!err.contains("leep sync"), "{err}");
    assert!(!err.contains("review request"), "{err}");
    assert_eq!(env.files(), before, "the check wrote something");
    assert_eq!(env.head("main"), theirs);
    assert_eq!(env.asked(), 1);

    let (code, v) = env.json(&LAND);
    assert_eq!(code, Some(5), "{v}");
    assert_eq!(v["status"], "conflicts", "{v}");
    assert_eq!(v["conflicts"][0]["path"], "a.txt", "{v}");
    assert_eq!(v["refused"]["code"], "needs_review", "{v}");
    assert!(
        v["refused"]["error"]
            .as_str()
            .unwrap()
            .contains("needs review"),
        "{v}"
    );
    assert_eq!(v["nothing_written"], true, "{v}");
    assert_eq!(v["conflicted_count"], 0, "{v}");
    assert_eq!(env.files(), before);

    // The hinted command brings the conflicts into the working copy.
    let out = env.run(&["merge", "main"]);
    let said = format!("{}{}", text(&out.stdout), text(&out.stderr));
    let a = std::fs::read_to_string(env.wc.path().join("a.txt")).unwrap();
    assert!(
        a.contains("mine") && a.contains("theirs") && a.contains("<<<<<<<"),
        "{said}\n{a}"
    );
    let (_, st) = env.json(&["status"]);
    assert_eq!(st["merging"], theirs.to_string(), "{st}");
    assert_eq!(
        st["changes"],
        serde_json::json!([{ "path": "a.txt", "status": "conflicted" }]),
        "{st}"
    );
}

/// A land onto the working copy's own target: `leep sync` is the way to
/// bring the conflicts in, and the hint says so.
#[test]
fn a_refused_land_onto_its_own_target_is_told_to_sync() {
    let mock = Mock::start();
    {
        let mut d = mock.data.lock().unwrap();
        d.land_ids = true;
        d.land_check = true;
        d.land_check_first = true;
    }
    let root = mock.seed(None, &[("a.txt", "a\n", REG)], &[]);
    let env = Env {
        mock,
        cache: tempfile::tempdir().unwrap(),
        wc: tempfile::tempdir().unwrap(),
    };
    env.ok(&["--server", &env.mock.url, "init", "."]);
    std::fs::write(env.wc.path().join("a.txt"), "mine\n").unwrap();
    env.ok(&["commit", "-m", "one"]);
    env.mock
        .seed(Some(root), &[("a.txt", "theirs\n", REG)], &[]);
    env.mock
        .data
        .lock()
        .unwrap()
        .require_review
        .insert("main".into());
    let out = env.run(&["land"]);
    assert_eq!(out.status.code(), Some(5), "{}", text(&out.stderr));
    let err = text(&out.stderr);
    assert!(
        err.contains(
            "hint: fix the conflicts first, then ask for review: `leep sync` writes them in \
             this working copy to resolve, commit and land"
        ),
        "{err}"
    );
    assert!(!err.contains("leep merge"), "{err}");
}

/// Only one of the two facts, or a server that does not list the
/// feature: today's refusal, and no check asked of the latter.
#[test]
fn with_one_fact_or_an_older_server_the_refusal_is_as_before() {
    for (first, clash, asked) in [(true, false, 1), (false, true, 0)] {
        let env = Env::new(first, clash);
        let out = env.run(&LAND);
        assert_eq!(out.status.code(), Some(1), "{}", text(&out.stderr));
        let err = text(&out.stderr);
        assert!(
            err.contains("needs review before it can land on main"),
            "{err}"
        );
        assert!(!err.contains("conflicts with"), "{err}");
        assert!(!err.contains("not checked"), "{err}");
        assert_eq!(env.asked(), asked, "first {first}");
        assert!(env
            .mock
            .data
            .lock()
            .unwrap()
            .land_checks
            .iter()
            .all(|c| c.conflicts_first || !first));
    }
}

/// A check that fails, or does not answer within the bound: the refusal
/// as before and one line, without waiting past the bound.
#[test]
fn a_failed_or_slow_check_adds_one_line() {
    use axum::http::StatusCode;
    for status in [
        StatusCode::INTERNAL_SERVER_ERROR,
        StatusCode::REQUEST_TIMEOUT,
        StatusCode::TOO_MANY_REQUESTS,
    ] {
        let env = Env::new(true, true);
        env.mock.data.lock().unwrap().land_check_fail = Some(status);
        let out = env.run(&LAND);
        assert_eq!(out.status.code(), Some(1), "{status}");
        let err = text(&out.stderr);
        assert!(
            err.contains("needs review before it can land on main"),
            "{status}: {err}"
        );
        assert!(
            err.contains("(whether it would also conflict was not checked: "),
            "{status}: {err}"
        );
        assert!(!err.contains("conflicts with"), "{status}: {err}");
    }
    // Any other 4xx is the refusal again: nothing more is said.
    let env = Env::new(true, true);
    env.mock.data.lock().unwrap().land_check_fail = Some(StatusCode::FORBIDDEN);
    let out = env.run(&LAND);
    assert_eq!(out.status.code(), Some(1));
    let err = text(&out.stderr);
    assert!(!err.contains("not checked"), "{err}");

    // A feature lookup that uses up the bound: the server may not know the
    // question, so nothing is said, within the bound.
    let env = Env::new(true, true);
    env.mock.data.lock().unwrap().ready_delay = Some(Duration::from_secs(60));
    let started = Instant::now();
    let out = env.run(&LAND);
    let took = started.elapsed();
    assert_eq!(out.status.code(), Some(1));
    assert!(took < Duration::from_secs(20), "{took:?}");
    let err = text(&out.stderr);
    assert!(
        err.contains("needs review before it can land on main"),
        "{err}"
    );
    assert!(!err.contains("not checked"), "{err}");
    assert_eq!(env.asked(), 0);

    let env = Env::new(true, true);
    env.mock.data.lock().unwrap().land_check_delay = Some(Duration::from_secs(60));
    let started = Instant::now();
    let out = env.run(&LAND);
    let took = started.elapsed();
    assert_eq!(out.status.code(), Some(1));
    // The bound is 8s; the rest is the command's own start and land.
    assert!(took < Duration::from_secs(20), "{took:?}");
    let err = text(&out.stderr);
    assert!(
        err.contains("(whether it would also conflict was not checked: no answer within 8s)"),
        "{err}"
    );
}

/// A squash refused for review that conflicts: both facts and the way
/// through a merge of the target; without a conflict, today's text.
#[test]
fn a_refused_squash_that_conflicts_says_both() {
    let env = Env::new(true, true);
    let before = env.files();
    let out = env.run(&SQUASH);
    assert_eq!(out.status.code(), Some(5), "{}", text(&out.stderr));
    let err = text(&out.stderr);
    assert!(
        err.contains(&format!(
            "leep: review/x conflicts with what landed on main (now {}) in a.txt; nothing \
             landed, nothing written\nit also needs review: ",
            short(env.head("main"))
        )),
        "{err}"
    );
    assert!(
        err.contains(
            "hint: fix the conflicts first, then ask for review: `leep merge main`, resolve, \
             `leep land --ref review/x`, then `leep land --squash --ref main` again"
        ),
        "{err}"
    );
    assert!(!err.contains("approves the branch"), "{err}");
    let after = env.files();
    // The squash's own record of what it made, as before; no file else.
    let changed: Vec<&String> = after
        .keys()
        .filter(|k| before.get(*k) != after.get(*k))
        .collect();
    assert!(changed.iter().all(|k| k.contains(".leep")), "{changed:?}");
    assert_eq!(
        std::fs::read_to_string(env.wc.path().join("a.txt")).unwrap(),
        "mine\n"
    );

    let env = Env::new(true, false);
    let out = env.run(&SQUASH);
    assert_eq!(out.status.code(), Some(1));
    let err = text(&out.stderr);
    assert!(
        err.contains("needs review before it can land on main"),
        "{err}"
    );
    assert!(!err.contains("conflicts with"), "{err}");
}

/// `land --check` and `land --squash --check` ask for the conflicts first
/// on a server that lists it, and say the refusal beside them.
#[test]
fn a_check_says_the_refusal_beside_the_conflicts() {
    let env = Env::new(true, true);
    let out = env.run(&["land", "--check", "--ref", "main"]);
    assert_eq!(out.status.code(), Some(5), "{}", text(&out.stderr));
    let said = text(&out.stdout);
    assert!(said.contains("would conflict with main"), "{said}");
    assert!(
        said.contains("the land would also be refused: ") && said.contains("needs review"),
        "{said}"
    );
    assert!(
        said.contains("fix the conflicts first, then ask for review"),
        "{said}"
    );
    let (code, v) = env.json(&["land", "--check", "--ref", "main"]);
    assert_eq!(code, Some(5));
    assert_eq!(v["refused"]["code"], "needs_review", "{v}");
    let mut squash = SQUASH.to_vec();
    squash.push("--check");
    let out = env.run(&squash);
    assert_eq!(out.status.code(), Some(5), "{}", text(&out.stderr));
    assert!(text(&out.stdout).contains("the land would also be refused: "));
    assert!(env
        .mock
        .data
        .lock()
        .unwrap()
        .land_checks
        .iter()
        .all(|c| c.conflicts_first));

    // A server that does not list it is not asked.
    let env = Env::new(false, true);
    let out = env.run(&["land", "--check", "--ref", "main"]);
    assert_eq!(out.status.code(), Some(1), "{}", text(&out.stderr));
    assert_eq!(env.asked(), 0);
}
