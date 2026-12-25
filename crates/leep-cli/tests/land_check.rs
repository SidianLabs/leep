//! `leep land --check` and `leep land --squash --check` (ADR 0060 section
//! 3), by running the `leep` binary against the in-memory mock server:
//! the land's answer, with nothing landed, stored, moved or saved.

mod common;

use std::collections::BTreeMap;
use std::path::Path;
use std::process::{Command, Output};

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
const SQUASH: [&str; 6] = ["land", "--squash", "--ref", "main", "-m", "x: all of it"];

impl Env {
    /// A server that checks lands; `main` has one changeset and the working
    /// copy is on `review/x` there.
    fn new() -> Env {
        let mock = Mock::start();
        {
            let mut d = mock.data.lock().unwrap();
            d.land_ids = true;
            d.land_check = true;
        }
        mock.seed(None, &[("a.txt", "a\n", REG), ("b.txt", "b\n", REG)], &[]);
        let env = Env {
            mock,
            cache: tempfile::tempdir().unwrap(),
            wc: tempfile::tempdir().unwrap(),
        };
        env.ok(&["--server", &env.mock.url, "init", "."]);
        env.ok(&["switch", "-c", "review/x"]);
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

    fn write(&self, path: &str, body: &str) {
        std::fs::write(self.wc.path().join(path), body).unwrap();
    }

    /// Commit everything, landing it on the branch when `land`.
    fn commit(&self, message: &str, land: bool) -> ChangesetId {
        let id = self.ok(&["commit", "-m", message]);
        if land {
            self.ok(&["land"]);
        }
        id.trim().parse().unwrap()
    }

    fn head(&self, name: &str) -> ChangesetId {
        self.mock.data.lock().unwrap().refs[name]
    }

    /// What a check must leave as it found: the refs, the changesets the
    /// server holds, the requests that write, and every file in `.leep`.
    /// `POST /v1/merge` is left out: a squash check asks the server to make
    /// each local merge again, as the land does, and a clean one is the
    /// changeset already stored, which the list of changesets shows.
    fn snapshot(&self) -> String {
        let d = self.mock.data.lock().unwrap();
        let writes: Vec<&String> = d
            .requests
            .iter()
            .filter(|r| !r.starts_with("GET ") && !r.contains("/v1/land/check"))
            .filter(|r| !r.contains("/v1/blobs/missing") && !r.contains("/v1/merge-base"))
            .filter(|r| *r != "POST /v1/merge")
            .collect();
        let mut out = format!(
            "refs {:?}\nchangesets {:?}\nwrites {}\n",
            d.refs,
            d.changesets.keys().collect::<Vec<_>>(),
            writes.len()
        );
        drop(d);
        out += &format!("{:?}", dir_files(&self.wc.path().join(".leep")));
        out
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

/// A fast-forward and a move: each check says what the land then does,
/// names the copy the land makes, and changes nothing anywhere.
#[test]
fn a_check_says_what_the_land_does_and_changes_nothing() {
    let env = Env::new();
    env.write("a.txt", "a2\n");
    let mine = env.commit("one", false);

    let before = env.snapshot();
    let out = env.run(&["land", "--check", "--ref", "main"]);
    assert!(out.status.success(), "{}", text(&out.stderr));
    let said = format!("would land {} on main; nothing landed", short(mine));
    assert!(text(&out.stdout).contains(&said), "{}", text(&out.stdout));
    assert_eq!(env.snapshot(), before, "the check changed something");
    let sent = env.mock.data.lock().unwrap().land_checks.clone();
    assert_eq!(sent.len(), 1);
    assert_eq!(sent[0].land.changeset, mine);
    assert_eq!(sent[0].land.land_id, None, "a check makes no land id");
    assert!(sent[0].squash.is_none());

    // main moves: the check names the copy the land then makes.
    let root = env.head("main");
    let theirs = env.mock.seed(Some(root), &[("b.txt", "b2\n", REG)], &[]);
    let (code, v) = env.json(&["land", "--check", "--ref", "main"]);
    assert_eq!(code, Some(0), "{v}");
    assert_eq!(
        (v["check"].clone(), v["would"].clone()),
        (true.into(), "land".into())
    );
    assert_eq!(v["rebased"], true);
    assert_eq!(v["attempts"], 0);
    assert_eq!(v["target_ref"], "main");
    let named: ChangesetId = v["landed"].as_str().unwrap().parse().unwrap();
    assert_eq!(env.head("main"), theirs);
    let out = env.run(&["land", "--check", "--ref", "main"]);
    let said = format!(
        "would land {} on main, rebased onto {}, the head now; nothing landed",
        short(mine),
        short(theirs)
    );
    assert!(text(&out.stdout).contains(&said), "{}", text(&out.stdout));

    env.ok(&["land", "--ref", "main"]);
    assert_eq!(env.head("main"), named);
}

/// A conflict exits 5 as the land would, and writes no markers.
#[test]
fn a_check_that_would_conflict_writes_nothing() {
    let env = Env::new();
    env.write("a.txt", "mine\n");
    env.commit("one", false);
    let root = env.head("main");
    let theirs = env
        .mock
        .seed(Some(root), &[("a.txt", "theirs\n", REG)], &[]);
    let before = env.snapshot();
    let out = env.run(&["land", "--check", "--ref", "main"]);
    assert_eq!(out.status.code(), Some(5), "{}", text(&out.stderr));
    let said = format!(
        "would conflict with main (now {}) in 1 file: a.txt; nothing landed, no markers written",
        short(theirs)
    );
    assert!(text(&out.stdout).contains(&said), "{}", text(&out.stdout));
    assert_eq!(
        std::fs::read_to_string(env.wc.path().join("a.txt")).unwrap(),
        "mine\n"
    );
    assert_eq!(env.snapshot(), before);
    let (code, v) = env.json(&["land", "--check", "--ref", "main"]);
    assert_eq!(code, Some(5));
    assert_eq!(
        (v["status"].clone(), v["would"].clone()),
        ("conflicts".into(), "conflict".into())
    );
}

/// A refusal is the land's, said as what would happen; a server that cannot
/// check is never sent the land instead.
#[test]
fn a_refusal_is_the_lands_and_an_older_server_gets_nothing() {
    let env = Env::new();
    env.write("a.txt", "a2\n");
    env.commit("one", false);
    env.mock
        .data
        .lock()
        .unwrap()
        .require_review
        .insert("main".into());
    let before = env.snapshot();
    let out = env.run(&["land", "--check", "--ref", "main"]);
    assert_eq!(out.status.code(), Some(1));
    let err = text(&out.stderr);
    assert!(err.contains("would be refused:"), "{err}");
    assert!(err.contains("needs review"), "{err}");
    assert_eq!(env.snapshot(), before);
    let (code, v) = env.json(&["land", "--check", "--ref", "main"]);
    assert_eq!(code, Some(1));
    assert_eq!(v["error"]["server_code"], "needs_review", "{v}");

    let checks = |d: &common::Data| {
        d.requests
            .iter()
            .filter(|r| *r == "POST /v1/land/check")
            .count()
    };
    let sent = checks(&env.mock.data.lock().unwrap());
    env.mock.data.lock().unwrap().land_check = false;
    let out = env.run(&["land", "--check", "--ref", "main"]);
    assert_eq!(out.status.code(), Some(1));
    let err = text(&out.stderr);
    assert!(
        err.contains("this server cannot check a land without landing it; nothing was sent"),
        "{err}"
    );
    let d = env.mock.data.lock().unwrap();
    assert!(
        !d.requests.iter().any(|r| r == "POST /v1/land"),
        "a land was sent"
    );
    assert_eq!(checks(&d), sent, "a check was sent to the older server");
}

/// A land that got no answer is checked under its id: the check answers
/// what resending it would, and keeps the id for the land.
#[test]
fn a_check_after_a_lost_answer_asks_under_its_id() {
    let env = Env::new();
    env.write("a.txt", "a2\n");
    let mine = env.commit("one", false);
    env.mock.data.lock().unwrap().lose_land_answers = 4;
    assert!(!env.run(&["land", "--ref", "main"]).status.success());
    let landed = env.head("main");
    assert_eq!(landed, mine, "the land went through");
    let before = env.snapshot();
    let (code, v) = env.json(&["land", "--check", "--ref", "main"]);
    assert_eq!(code, Some(0), "{v}");
    assert_eq!(v["landed"], mine.to_string());
    assert_eq!(env.snapshot(), before, "the pending land id must stay");
    let sent = env.mock.data.lock().unwrap().land_checks.clone();
    assert!(sent.last().unwrap().land.land_id.is_some());
}

/// The squash is made here and sent, not stored. Refused for review, it
/// says that no review of it can exist yet, not that the branch lacks one.
#[test]
fn a_squash_check_sends_the_squash_and_stores_nothing() {
    let env = Env::new();
    env.write("a.txt", "a2\n");
    env.commit("one", true);
    env.write("new.txt", "n\n");
    let tip = env.commit("two", true);
    let root = env.head("main");
    env.mock.seed(Some(root), &[("b.txt", "b2\n", REG)], &[]);

    let before = env.snapshot();
    let (code, v) = env.json(&[&SQUASH[..], &["--check"]].concat());
    assert_eq!(code, Some(0), "{v}");
    assert_eq!(v["would"], "land");
    assert_eq!(v["squashed"]["stored"], false);
    assert_eq!(v["squashed"]["head"], tip.to_string());
    assert_eq!(env.snapshot(), before, "the check stored or saved");
    let sent = env.mock.data.lock().unwrap().land_checks.clone();
    let body = sent.last().unwrap();
    let squash = body.squash.as_ref().expect("the squash in the body");
    assert_eq!(squash.tip, tip);
    assert_eq!(squash.changeset.id(), body.land.changeset);
    assert_eq!(squash.changeset.parents, [root]);
    let paths: Vec<&str> = squash
        .changeset
        .changes
        .keys()
        .map(|p| p.as_str())
        .collect();
    assert_eq!(paths, ["a.txt", "new.txt"]);

    env.mock
        .data
        .lock()
        .unwrap()
        .require_review
        .insert("main".into());
    let out = env.run(&[&SQUASH[..], &["--check"]].concat());
    assert_eq!(out.status.code(), Some(1));
    let err = text(&out.stderr);
    assert!(
        err.contains("it is not stored yet, so no review of it can exist"),
        "{err}"
    );
    assert!(
        err.contains("The land would store it first, then wait for its review"),
        "{err}"
    );
    assert!(!err.contains("review approve"), "{err}");
    assert_eq!(env.snapshot(), before);
}

/// Clean local merges of the target are not landed on the branch by a
/// check; it says the land would, and checks the squash of the local tip.
#[test]
fn a_squash_check_moves_no_branch() {
    let env = Env::new();
    env.write("new.txt", "n\n");
    let head = env.commit("one", true);
    env.mock
        .seed(Some(env.head("main")), &[("theirs.txt", "t\n", REG)], &[]);
    env.ok(&["merge", "main"]);
    let st: serde_json::Value = serde_json::from_str(&env.ok(&["--json", "status"])).unwrap();
    let tip: ChangesetId = st["base"].as_str().unwrap().parse().unwrap();

    let before = env.snapshot();
    let out = env.run(&[&SQUASH[..], &["--check"]].concat());
    let err = text(&out.stderr);
    assert!(out.status.success(), "{err}");
    let said = format!(
        "the land would first put 1 clean merge of main on review/x (moving it from {} to {})",
        short(head),
        short(tip)
    );
    assert!(err.contains(&said), "{err}");
    assert_eq!(env.head("review/x"), head);
    let (code, v) = env.json(&[&SQUASH[..], &["--check"]].concat());
    assert_eq!(code, Some(0), "{v}");
    assert_eq!(
        v["would_move_branch"],
        serde_json::json!({ "ref": "review/x", "from": head, "to": tip })
    );
    assert!(v.get("branch_moved").is_none());
    assert_eq!(env.snapshot(), before);
}

/// Nothing to land exits 0, as the land does, with `would: "nothing"`.
#[test]
fn a_squash_check_with_nothing_to_land_exits_0() {
    let env = Env::new();
    env.write("a.txt", "a2\n");
    env.commit("one", true);
    env.ok(&SQUASH);
    env.ok(&["switch", "review/x"]);
    let (code, v) = env.json(&[&SQUASH[..], &["--check"]].concat());
    assert_eq!(code, Some(0), "{v}");
    assert_eq!(
        (v["check"].clone(), v["would"].clone()),
        (true.into(), "nothing".into())
    );
    assert!(v["nothing_to_land"].is_object(), "{v}");
}

/// `--sign`: a key the land would refuse is refused by the check too; with
/// a good one, a refusal for a missing signature says the check cannot tell.
#[test]
fn a_squash_check_loads_the_key_and_cannot_judge_a_signature() {
    let env = Env::new();
    env.write("a.txt", "a2\n");
    env.commit("one", true);
    let keys = tempfile::tempdir().unwrap();
    let missing = keys.path().join("missing");
    let missing = missing.to_str().unwrap();
    for check in [true, false] {
        let mut args = [&SQUASH[..], &["--sign", missing]].concat();
        if check {
            args.push("--check");
        }
        let out = env.run(&args);
        assert_eq!(out.status.code(), Some(1), "check {check}");
    }
    assert!(env.mock.data.lock().unwrap().land_checks.is_empty());

    let key = keys.path().join("key");
    let key = key.to_str().unwrap();
    env.ok(&["keygen", "--out", key]);
    {
        let mut d = env.mock.data.lock().unwrap();
        d.require_signed.insert("main".into());
        d.codes = true;
    }
    let before = env.snapshot();
    let out = env.run(&[&SQUASH[..], &["--sign", key, "--check"]].concat());
    assert_eq!(out.status.code(), Some(1));
    let err = text(&out.stderr);
    assert!(
        err.contains("this check cannot tell whether the land would be refused"),
        "{err}"
    );
    assert!(!err.contains("leep: would be refused"), "{err}");
    assert!(env.mock.data.lock().unwrap().signatures.is_empty());
    assert_eq!(env.snapshot(), before);
}

/// A server that will not record the claim: the land stores the squash
/// without it and goes on, so the check says it cannot tell the rest.
#[test]
fn a_squash_check_whose_claim_is_refused_cannot_tell() {
    let env = Env::new();
    env.write("a.txt", "a2\n");
    env.commit("one", true);
    env.mock.data.lock().unwrap().squash_claims = Some(false);
    let out = env.run(&[&SQUASH[..], &["--check"]].concat());
    assert_eq!(out.status.code(), Some(1));
    let err = text(&out.stderr);
    assert!(
        err.contains("this check cannot tell what the land would answer"),
        "{err}"
    );
    assert!(
        err.contains("the land would store the squash without that record and go on"),
        "{err}"
    );
    assert!(!err.contains("leep: would be refused"), "{err}");
    // And the land does go on.
    env.ok(&SQUASH);
}

/// Uncommitted files: the land leaves them and names them in
/// `uncommitted`; the check's `--json` does the same.
#[test]
fn a_check_names_the_uncommitted_files_as_the_land_does() {
    let env = Env::new();
    env.write("a.txt", "a2\n");
    env.commit("one", false);
    env.write("b.txt", "dirty\n");
    let (code, v) = env.json(&["land", "--check", "--ref", "main"]);
    assert_eq!(code, Some(0), "{v}");
    assert_eq!(
        v["uncommitted"]["paths"],
        serde_json::json!(["b.txt"]),
        "{v}"
    );
}
