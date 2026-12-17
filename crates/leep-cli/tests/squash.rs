//! `leep land --squash`, by running the `leep` binary against the in-memory
//! mock server.

mod common;

use std::path::Path;
use std::process::{Command, Output};

use common::Mock;
use leep_core::api::{Undo, UndoesResponse, UndoneChange};
use leep_core::changeset::{EXTRA_AGENT_MODEL, EXTRA_REBASED_FROM};
use leep_core::{Changeset, ChangesetId, FileChange, FileKind, RepoPath};

struct Env {
    mock: Mock,
    cache: tempfile::TempDir,
    wc: tempfile::TempDir,
}

fn text(b: &[u8]) -> String {
    String::from_utf8_lossy(b).into_owned()
}

const REG: FileKind = FileKind::Regular;

impl Env {
    /// main has one changeset; the working copy is on `review/x` there.
    fn new() -> Env {
        let mock = Mock::start();
        mock.data.lock().unwrap().land_ids = true;
        let files = [
            ("a.txt", "a\n", REG),
            ("gone.txt", "g\n", REG),
            ("run.sh", "run\n", REG),
        ];
        mock.seed(None, &files, &[]);
        let env = Env {
            mock,
            cache: tempfile::tempdir().unwrap(),
            wc: tempfile::tempdir().unwrap(),
        };
        env.ok(&["--server", &env.mock.url, "init", "."]);
        env.ok(&["switch", "-c", "review/x"]);
        env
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
            .env("LEEP_AGENT_MODEL", "model-x")
            .env("NO_COLOR", "1")
            .args(args)
            .output()
            .unwrap()
    }

    fn run(&self, args: &[&str]) -> Output {
        self.run_in(self.wc.path(), args)
    }

    fn ok(&self, args: &[&str]) -> String {
        let out = self.run(args);
        assert!(out.status.success(), "{args:?}: {}", text(&out.stderr));
        text(&out.stdout)
    }

    fn write(&self, path: &str, body: &str) {
        std::fs::write(self.wc.path().join(path), body).unwrap();
    }

    /// Commit everything and land it on the branch.
    fn commit(&self, message: &str) -> ChangesetId {
        let id = self.ok(&["commit", "-m", message]);
        self.ok(&["land"]);
        id.trim().parse().unwrap()
    }

    fn head(&self, name: &str) -> ChangesetId {
        self.mock.data.lock().unwrap().refs[name]
    }

    fn changeset(&self, id: ChangesetId) -> Changeset {
        self.mock.data.lock().unwrap().changesets[&id].clone()
    }

    fn files(&self, id: ChangesetId) -> Vec<(String, leep_core::Hash, FileKind)> {
        self.mock.data.lock().unwrap().files[&id]
            .iter()
            .map(|(p, f)| (p.clone(), f.content, f.kind))
            .collect()
    }

    fn made(&self) -> usize {
        self.mock.data.lock().unwrap().changesets.len()
    }

    fn base(&self) -> String {
        let st: serde_json::Value = serde_json::from_str(&self.ok(&["--json", "status"])).unwrap();
        assert_eq!(st["changes"], serde_json::json!([]), "{st}");
        format!(
            "{} {}",
            st["target_ref"].as_str().unwrap(),
            st["base"].as_str().unwrap()
        )
    }
}

const SQUASH: [&str; 6] = ["land", "--squash", "--ref", "main", "-m", "x: all of it"];

#[test]
fn a_branch_lands_as_one_changeset_with_its_heads_tree() {
    let env = Env::new();
    let main = env.head("main");
    env.write("a.txt", "a2\n");
    env.write("new.txt", "n\n");
    env.commit("one\n\nCo-Authored-By: Ada <a@x>");
    std::fs::remove_file(env.wc.path().join("gone.txt")).unwrap();
    env.write("new.txt", "n2\n");
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let run = env.wc.path().join("run.sh");
        std::fs::set_permissions(run, std::fs::Permissions::from_mode(0o755)).unwrap();
        std::os::unix::fs::symlink("a.txt", env.wc.path().join("link")).unwrap();
    }
    let tip = env.commit("two\n\nCo-Authored-By: Bo <b@x>\nCo-Authored-By: Ada <a@x>");

    let out = env.run(&[&SQUASH[..], &["-m", "Why.", "--trailer", "Refs=#1"]].concat());
    assert!(out.status.success(), "{}", text(&out.stderr));
    let landed = env.head("main");
    assert!(text(&out.stdout).contains(&format!("Landed {landed} on main")));
    let cs = env.changeset(landed);
    assert_eq!(cs.parents, [main]);
    assert_eq!(
        cs.message,
        "x: all of it\n\nWhy.\n\nCo-Authored-By: Ada <a@x>\nCo-Authored-By: Bo <b@x>\nRefs: #1"
    );
    assert_eq!(cs.author, "tester");
    assert_eq!(cs.extra[EXTRA_AGENT_MODEL], "model-x");
    assert!(!cs.extra.contains_key(EXTRA_REBASED_FROM));
    assert_eq!(env.files(landed), env.files(tip));
    let gone = leep_core::RepoPath::new("gone.txt").unwrap();
    assert_eq!(cs.changes[&gone], FileChange::Delete);
    // The branch stays; the working copy is on what landed.
    assert_eq!(env.head("review/x"), tip);
    assert_eq!(env.base(), format!("main {landed}"));
}

#[test]
fn a_branch_that_merged_main_lands_only_its_own_changes() {
    let env = Env::new();
    env.write("new.txt", "n\n");
    env.commit("one");
    let main = env
        .mock
        .seed(Some(env.head("main")), &[("theirs.txt", "t\n", REG)], &[]);
    env.ok(&["merge", "main"]);
    env.ok(&["land"]);
    env.ok(&SQUASH);
    let cs = env.changeset(env.head("main"));
    assert_eq!(cs.parents, [main]);
    let paths: Vec<&str> = cs.changes.keys().map(|p| p.as_str()).collect();
    assert_eq!(paths, ["new.txt"]);
}

#[test]
fn every_refusal_comes_before_anything_is_made() {
    let env = Env::new();
    let main = env.head("main");
    let refuse = |args: &[&str], code: i32, why: &str| {
        let before = env.made();
        let out = env.run(args);
        let err = text(&out.stderr);
        assert_eq!(out.status.code(), Some(code), "{args:?}: {err}");
        assert!(err.contains(why), "{args:?}: {err}");
        assert_eq!(env.made(), before, "{args:?}");
        assert_eq!(env.head("main"), main);
    };
    refuse(&SQUASH, 6, "nothing to land");
    env.write("a.txt", "a2\n");
    refuse(&SQUASH, 1, "uncommitted changes");
    env.ok(&["commit", "-m", "local"]);
    refuse(&SQUASH, 1, "not on review/x yet");
    env.ok(&["land"]);
    refuse(&["land", "--squash", "--ref", "main"], 1, "needs a message");
    refuse(&["land", "--squash", "-m", "x"], 1, "must name the ref");
    refuse(
        &["land", "--squash", "--ref", "review/x", "-m", "x"],
        1,
        "is on review/x itself",
    );
    refuse(
        &["land", "--squash", "--ref", "nope", "-m", "x"],
        4,
        "does not exist",
    );
    refuse(&["land", "-m", "x"], 2, "--squash");

    // Someone else landed on the branch: their work would be dropped.
    let tip = env.head("review/x");
    env.mock
        .seed_on("review/x", Some(tip), &[("b.txt", "b\n", REG)], &[]);
    refuse(&SQUASH, 1, "would drop");
}

#[test]
fn a_target_that_moved_on_keeps_its_changes() {
    let env = Env::new();
    let root = env.head("main");
    env.write("a.txt", "a2\n");
    let tip = env.commit("one");
    let main = env.mock.seed(Some(root), &[("b.txt", "b\n", REG)], &[]);

    // `--exact` lands only the tree that was checked.
    let before = env.made();
    let out = env.run(&[&SQUASH[..], &["--exact"]].concat());
    assert_eq!(out.status.code(), Some(5));
    assert!(text(&out.stderr).contains("`leep merge main`"));
    assert_eq!((env.head("main"), env.made()), (main, before));
    assert_eq!(env.base(), format!("review/x {tip}"));

    let out = env.run(&SQUASH);
    let err = text(&out.stderr);
    assert!(out.status.success(), "{err}");
    let landed = env.head("main");
    let short = |id: ChangesetId| id.to_string()[..12].to_string();
    let said = format!("from {} onto {}, as {landed}", short(root), short(main));
    assert!(err.contains(&said), "{err}");
    assert_eq!(env.changeset(landed).parents, [main]);
    let paths: Vec<String> = env.files(landed).into_iter().map(|f| f.0).collect();
    assert_eq!(paths, ["a.txt", "b.txt", "gone.txt", "run.sh"]);
    assert_eq!(env.base(), format!("main {landed}"));
}

#[test]
fn a_squash_that_conflicts_lands_nothing_and_writes_nothing() {
    let env = Env::new();
    env.write("a.txt", "a2\n");
    let tip = env.commit("one");
    let main = env
        .mock
        .seed(Some(env.head("main")), &[("a.txt", "theirs\n", REG)], &[]);
    let out = env.run(&SQUASH);
    let err = text(&out.stderr);
    assert_eq!(out.status.code(), Some(5), "{err}");
    assert!(err.contains("in a.txt; nothing landed"), "{err}");
    assert!(err.contains("`leep merge main`"), "{err}");
    assert_eq!(env.head("main"), main);
    assert_eq!(env.base(), format!("review/x {tip}"));
}

/// Each side merged the other: from one of the two newest common changesets
/// the branch's diff has main's change in it.
#[test]
fn a_branch_and_target_that_merged_each_other_are_refused() {
    let env = Env::new();
    let root = env.head("main");
    env.write("a.txt", "a2\n");
    let old_tip = env.commit("one");
    let on_main = env.mock.seed(Some(root), &[("m.txt", "m\n", REG)], &[]);
    env.ok(&["merge", "main"]);
    env.ok(&["land"]);
    env.write("a.txt", "a3\n");
    env.commit("two");
    let merge = {
        let mut d = env.mock.data.lock().unwrap();
        let mut cs = d.changesets[&old_tip].clone();
        cs.parents = vec![on_main, old_tip];
        cs.message = "main takes the old tip".into();
        let id = d.insert(cs);
        d.refs.insert("main".into(), id);
        id
    };
    let before = env.made();
    let out = env.run(&SQUASH);
    let err = text(&out.stderr);
    assert_eq!(out.status.code(), Some(5), "{err}");
    assert!(err.contains("have each merged the other"), "{err}");
    assert_eq!((env.head("main"), env.made()), (merge, before));

    // The way out it names.
    env.ok(&["merge", "main"]);
    env.ok(&["land"]);
    env.ok(&SQUASH);
    let cs = env.changeset(env.head("main"));
    assert_eq!(cs.parents, [merge]);
    let paths: Vec<&str> = cs.changes.keys().map(|p| p.as_str()).collect();
    assert_eq!(paths, ["a.txt"]);
}

#[test]
fn running_again_after_a_lost_answer_lands_once() {
    let env = Env::new();
    env.write("a.txt", "a2\n");
    env.commit("one");
    let root = env.head("main");
    // Enough to outlast the client's own resends.
    env.mock.data.lock().unwrap().lose_land_answers = 4;
    let out = env.run(&SQUASH);
    assert_eq!(out.status.code(), Some(3), "{}", text(&out.stderr));
    let landed = env.head("main");
    assert_ne!(landed, root, "it did land");

    let made = env.made();
    let out = env.run(&SQUASH);
    assert!(out.status.success(), "{}", text(&out.stderr));
    assert!(text(&out.stderr).contains("got no answer"));
    assert_eq!((env.head("main"), env.made()), (landed, made));
    assert_eq!(env.base(), format!("main {landed}"));
}

#[test]
fn a_squash_refused_for_review_is_the_one_that_lands_once_approved() {
    let env = Env::new();
    env.write("a.txt", "a2\n");
    env.commit("one");
    env.mock
        .data
        .lock()
        .unwrap()
        .require_review
        .insert("main".into());
    assert_eq!(env.run(&SQUASH).status.code(), Some(1));
    let made = env.made();
    assert_eq!(env.run(&SQUASH).status.code(), Some(1));
    assert_eq!(env.made(), made, "the same changeset again");
    let squash = {
        let d = env.mock.data.lock().unwrap();
        let found = d
            .changesets
            .iter()
            .find(|(_, c)| c.message == "x: all of it");
        *found.unwrap().0
    };
    env.ok(&["review", "approve", &squash.to_string()]);
    env.ok(&SQUASH);
    assert_eq!(env.head("main"), squash);
}

/// The changeset comes from the server, so files a sparse copy does not
/// have are in it too.
#[test]
fn a_sparse_working_copy_squashes_the_whole_branch() {
    let env = Env::new();
    env.mock.seed_on(
        "review/y",
        Some(env.head("main")),
        &[("in/a.txt", "a\n", REG), ("out/b.txt", "b\n", REG)],
        &[],
    );
    let dir = tempfile::tempdir().unwrap();
    let url = env.mock.url.clone();
    let init = [
        "--server", &url, "init", "--ref", "review/y", "--prefix", "in", ".",
    ];
    assert!(env.run_in(dir.path(), &init).status.success());
    let out = env.run_in(dir.path(), &SQUASH);
    assert!(out.status.success(), "{}", text(&out.stderr));
    assert_eq!(env.files(env.head("main")), env.files(env.head("review/y")));
    assert!(dir.path().join("in/a.txt").exists());
    assert!(!dir.path().join("out").exists());
}

#[test]
fn a_squash_can_be_signed() {
    let env = Env::new();
    env.write("a.txt", "a2\n");
    env.commit("one");
    let keys = tempfile::tempdir().unwrap();
    let key = keys.path().join("key");
    let key = key.to_str().unwrap();
    env.ok(&["keygen", "--out", key]);
    {
        let mut d = env.mock.data.lock().unwrap();
        d.require_signed.insert("main".into());
    }
    assert_eq!(env.run(&SQUASH).status.code(), Some(1));
    env.ok(&[&SQUASH[..], &["--sign", key]].concat());
    let signed = env.mock.data.lock().unwrap().signatures[0].0;
    assert_eq!(env.head("main"), signed);
}

/// Plain and squash lands both warn of what they undo, and land anyway.
#[test]
fn a_land_that_undoes_landed_work_warns_and_lands() {
    let env = Env::new();
    let main = env.head("main");
    let change = |title: &str| UndoneChange {
        changeset: main,
        title: title.into(),
    };
    env.mock.data.lock().unwrap().undoes = Some(UndoesResponse {
        undoes: vec![Undo {
            path: RepoPath::new("a.txt").unwrap(),
            exact: true,
            changes: vec![change("newer"), change("older")],
        }],
        truncated: false,
    });
    let older = format!(
        "a.txt: exactly as it was before {} \"older\" (and 1 since)",
        &main.to_string()[..12]
    );

    env.write("a.txt", "old copy\n");
    let id = env.ok(&["commit", "-m", "one"]);
    let out = env.run(&["land", "--ref", "review/x"]);
    assert!(out.status.success());
    assert!(text(&out.stderr).contains(&older), "{}", text(&out.stderr));
    assert_eq!(env.head("review/x").to_string(), id.trim());

    let out = env.run(&[&["--json"], &SQUASH[..]].concat());
    assert!(out.status.success(), "{}", text(&out.stderr));
    assert!(text(&out.stderr).contains(&older), "{}", text(&out.stderr));
    let v: serde_json::Value = serde_json::from_slice(&out.stdout).unwrap();
    assert_eq!(v["undoes"][0]["path"], "a.txt", "{v}");
    assert_eq!(v["undoes"][0]["changes"][1]["title"], "older", "{v}");
    let asked = env.mock.data.lock().unwrap().undoes_asked.clone();
    let refs: Vec<&str> = asked.iter().map(|(_, r)| r.as_str()).collect();
    assert_eq!(refs, ["review/x", "main"]);
    assert_eq!(asked[1].0, env.head("main").to_string());
}

/// A server that cannot say (older, busy) changes nothing about a land.
#[test]
fn a_land_says_nothing_when_the_server_cannot_tell() {
    let env = Env::new();
    env.write("a.txt", "b\n");
    env.ok(&["commit", "-m", "one"]);
    let out = env.run(&["--json", "land", "--ref", "review/x"]);
    assert!(out.status.success());
    assert!(
        !text(&out.stderr).contains("takes back"),
        "{}",
        text(&out.stderr)
    );
    let v: serde_json::Value = serde_json::from_slice(&out.stdout).unwrap();
    assert!(v.get("undoes").is_none(), "{v}");
    assert_eq!(env.mock.data.lock().unwrap().undoes_asked.len(), 1);
}
