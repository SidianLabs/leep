//! `leep land --squash`, by running the `leep` binary against the in-memory
//! mock server.

mod common;

use std::path::Path;
use std::process::{Command, Output};

use common::Mock;
use leep_core::changeset::{EXTRA_AGENT_MODEL, EXTRA_REBASED_FROM};
use leep_core::{Changeset, ChangesetId, FileChange, FileKind};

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
    // A branch with no commits of its own is on main already.
    let out = env.run(&SQUASH);
    assert_eq!(out.status.code(), Some(0), "{}", text(&out.stderr));
    assert_eq!(
        text(&out.stdout).trim(),
        format!("nothing to land: review/x's head {main} is already in main's history")
    );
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
    // main's b.txt is in the landed files, not in the checked ones.
    let checked = format!(
        "Its files differ from those of {}, the head of ",
        short(tip)
    );
    assert!(err.contains(&checked), "{err}");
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

/// The same through a gateway: the squash is carried out, the gateway
/// answers 502 with its page and goes on doing so while the server is
/// stopped; run again once it is back, the same squash lands once.
#[test]
fn a_squash_whose_answer_a_gateway_lost_lands_once() {
    let env = Env::new();
    env.write("a.txt", "a2\n");
    env.commit("one");
    let root = env.head("main");
    env.mock.data.lock().unwrap().gateway =
        Some(common::Gateway::CutLand(common::GatewayPage::html(502)));
    let out = env.run(&SQUASH);
    let stderr = text(&out.stderr);
    assert_eq!(out.status.code(), Some(3), "{stderr}");
    assert!(!stderr.contains('<'), "{stderr}");
    assert!(stderr.contains("does not land twice"), "{stderr}");
    let landed = env.head("main");
    assert_ne!(landed, root, "it did land");

    let made = env.made();
    env.mock.data.lock().unwrap().gateway = None;
    let out = env.run(&SQUASH);
    assert!(out.status.success(), "{}", text(&out.stderr));
    assert_eq!((env.head("main"), env.made()), (landed, made));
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

/// The way out of a land refused for its origins: after a conflicted land
/// the commit names them, and so does one made again with `leep reset`, but
/// the squash names none.
#[test]
fn a_squash_names_no_origins_where_a_commit_made_again_does() {
    let env = Env::new();
    env.write("a.txt", "a2\n");
    env.ok(&["commit", "-m", "one"]);
    env.mock
        .seed(Some(env.head("main")), &[("a.txt", "theirs\n", REG)], &[]);
    assert_eq!(env.run(&["land", "--ref", "main"]).status.code(), Some(5));
    env.write("a.txt", "both\n");
    env.ok(&["resolve", "a.txt"]);
    env.ok(&["commit", "-m", "resolved"]);
    {
        let mut d = env.mock.data.lock().unwrap();
        d.require_review.insert("main".into());
        d.max_origins = Some(0);
    }
    let refused = |when: &str| {
        let out = env.run(&["land", "--ref", "main"]);
        let err = text(&out.stderr);
        assert_eq!(out.status.code(), Some(1), "{when}: {err}");
        assert!(err.contains("too many origins"), "{when}: {err}");
        assert!(!err.contains("review request"), "{when}: {err}");
    };
    refused("resolved");
    env.ok(&["reset"]);
    env.ok(&["sync"]);
    env.ok(&["switch", "-c", "review/y"]);
    env.ok(&["commit", "-m", "again"]);
    refused("reset, sync, switch -c, commit");

    env.ok(&["land", "--ref", "review/y"]);
    assert_eq!(env.run(&SQUASH).status.code(), Some(1));
    let squash = {
        let d = env.mock.data.lock().unwrap();
        let mut found = d.changesets.iter();
        *found.find(|(_, c)| c.message == "x: all of it").unwrap().0
    };
    assert_eq!(env.changeset(squash).extra.get(EXTRA_REBASED_FROM), None);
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

/// A squash that has landed already, run again: nothing is made or moved,
/// it exits 0 and names the squash, even after the target moved on.
#[test]
fn a_branch_squashed_onto_the_target_already_lands_nothing() {
    for json in [false, true] {
        let env = Env::new();
        env.write("a.txt", "a2\n");
        env.write("new.txt", "n\n");
        env.commit("one");
        env.write("new.txt", "n2\n");
        let tip = env.commit("two");
        env.ok(&SQUASH);
        let squash = env.head("main");
        // Someone else lands after it.
        let after = env
            .mock
            .seed(Some(squash), &[("theirs.txt", "t\n", REG)], &[]);
        env.ok(&["switch", "review/x"]);
        assert_eq!(env.head("review/x"), tip);

        let made = env.made();
        let args = if json {
            [&["--json"][..], &SQUASH[..]].concat()
        } else {
            SQUASH.to_vec()
        };
        let out = env.run(&args);
        assert_eq!(out.status.code(), Some(0), "{}", text(&out.stderr));
        assert_eq!(env.made(), made, "no changeset made");
        assert_eq!(env.head("main"), after, "main not moved");
        if json {
            let v: serde_json::Value = serde_json::from_slice(&out.stdout).unwrap();
            assert_eq!(v["nothing_to_land"]["landed_as"], serde_json::json!(squash));
            assert_eq!(v["nothing_to_land"]["reason"], "has_files");
            assert_eq!(v["squashed"]["changeset"], serde_json::Value::Null);
            assert_eq!(v["landed"], serde_json::json!(after));
            assert_eq!(v["target_ref"], "main");
        } else {
            assert_eq!(
                text(&out.stdout).trim(),
                format!("nothing to land: main already has review/x's files (landed as {squash})")
            );
        }
        // --exact says the same: the target moved by landing this branch.
        let out = env.run(&[&SQUASH[..], &["--exact"]].concat());
        assert_eq!(out.status.code(), Some(0), "{}", text(&out.stderr));
        assert_eq!(env.head("main"), after);
    }
}

/// A branch landed commit by commit: as itself (the target fast-forwarded)
/// or as copies (the target had moved, so the land rebased them).
#[test]
fn a_branch_landed_commit_by_commit_lands_nothing_more() {
    for moved in [false, true] {
        let env = Env::new();
        if moved {
            env.mock
                .seed(Some(env.head("main")), &[("theirs.txt", "t\n", REG)], &[]);
        }
        // Each commit lands on main as it is made.
        env.write("a.txt", "a2\n");
        env.commit("one");
        env.ok(&["land", "--ref", "main"]);
        env.ok(&["switch", "review/x"]);
        env.write("new.txt", "n\n");
        let tip = env.commit("two");
        env.ok(&["land", "--ref", "main"]);
        env.ok(&["switch", "review/x"]);
        let main = env.head("main");
        assert_eq!(env.head("review/x"), tip);
        assert_eq!(main == tip, !moved, "a copy only when main had moved");

        let made = env.made();
        let out = env.run(&SQUASH);
        assert_eq!(out.status.code(), Some(0), "{}", text(&out.stderr));
        assert_eq!(env.made(), made, "moved {moved}");
        assert_eq!(env.head("main"), main);
        // As itself, the head is in main's history; as copies, main has
        // its files, and the head's copy put the last one there.
        let want = if moved {
            format!("nothing to land: main already has review/x's files (landed as {main})")
        } else {
            format!("nothing to land: review/x's head {tip} is already in main's history")
        };
        assert_eq!(text(&out.stdout).trim(), want, "moved {moved}");
    }
}

/// Part of the branch is on the target already (the same change landed
/// another way): the rest still lands, as one changeset.
#[test]
fn a_branch_partly_on_the_target_lands_the_rest() {
    let env = Env::new();
    env.write("a.txt", "a2\n");
    env.commit("one");
    env.write("new.txt", "n\n");
    let tip = env.commit("two");
    let same = env
        .mock
        .seed(Some(env.head("main")), &[("a.txt", "a2\n", REG)], &[]);
    let out = env.run(&SQUASH);
    let err = text(&out.stderr);
    assert_eq!(out.status.code(), Some(0), "{err}");
    assert!(!text(&out.stdout).contains("nothing to land"));
    let landed = env.head("main");
    assert_ne!(landed, same);
    assert_eq!(env.changeset(landed).parents, vec![same]);
    assert_eq!(env.files(landed), env.files(tip));
    // The server rebased it, onto a change it holds: the checked files.
    let checked = format!(
        "Its files are the same as those of {}, the head of ",
        short(tip)
    );
    assert!(err.contains("the server rebased the squash"), "{err}");
    assert!(err.contains(&checked), "{err}");
    assert!(!err.contains("refuses instead"), "{err}");
}

/// A branch whose commits undo each other is not on the target, and still
/// changes no file: that stays a refusal (exit 6), with nothing made.
#[test]
fn a_branch_that_changes_no_file_is_still_refused() {
    let env = Env::new();
    env.write("a.txt", "a2\n");
    env.commit("one");
    env.write("a.txt", "a\n");
    env.commit("back");
    let (made, main) = (env.made(), env.head("main"));
    let out = env.run(&SQUASH);
    assert_eq!(out.status.code(), Some(6), "{}", text(&out.stderr));
    assert!(text(&out.stderr).contains("changes no file"));
    assert_eq!((env.made(), env.head("main")), (made, main));
}

/// The target reverted the branch's change after it landed. Landed as
/// itself, the head is in the target's history and the revert stands:
/// nothing to land. Landed as a squash, the target lacks the files, so the
/// squash lands again and the change comes back.
#[test]
fn a_revert_on_the_target_stands_or_is_undone_by_how_the_branch_landed() {
    for squashed in [false, true] {
        let env = Env::new();
        env.write("a.txt", "a2\n");
        let tip = env.commit("one");
        if squashed {
            env.ok(&SQUASH);
        } else {
            env.ok(&["land", "--ref", "main"]);
            assert_eq!(env.head("main"), tip);
        }
        let reverted = env
            .mock
            .seed(Some(env.head("main")), &[("a.txt", "a\n", REG)], &[]);
        env.ok(&["switch", "review/x"]);
        let made = env.made();
        let out = env.run(&SQUASH);
        assert_eq!(out.status.code(), Some(0), "{}", text(&out.stderr));
        if squashed {
            assert!(!text(&out.stdout).contains("nothing to land"));
            // The copy the land rebased the squash into, at least: the squash
            // itself may be the first one again (same parent, message and
            // second).
            assert!(env.made() > made);
            let landed = env.head("main");
            assert_eq!(env.changeset(landed).parents, vec![reverted]);
            assert_eq!(env.files(landed), env.files(tip), "the change is back");
        } else {
            assert_eq!(
                text(&out.stdout).trim(),
                format!("nothing to land: review/x's head {tip} is already in main's history")
            );
            assert_eq!((env.made(), env.head("main")), (made, reverted));
        }
    }
}

/// The file test compares absence and kind too: a deletion or a mode change
/// the target lacks still lands, though the target has the rest.
#[cfg(unix)]
#[test]
fn a_missing_deletion_or_mode_change_still_lands() {
    use std::os::unix::fs::PermissionsExt;
    for mode in [false, true] {
        let env = Env::new();
        env.write("a.txt", "a2\n");
        if mode {
            let run = env.wc.path().join("run.sh");
            std::fs::set_permissions(run, std::fs::Permissions::from_mode(0o755)).unwrap();
        } else {
            std::fs::remove_file(env.wc.path().join("gone.txt")).unwrap();
        }
        let tip = env.commit("one");
        // The target has the content change, not the other one.
        let same = env
            .mock
            .seed(Some(env.head("main")), &[("a.txt", "a2\n", REG)], &[]);
        let made = env.made();
        let out = env.run(&SQUASH);
        assert_eq!(out.status.code(), Some(0), "{}", text(&out.stderr));
        assert!(
            !text(&out.stdout).contains("nothing to land"),
            "mode {mode}"
        );
        assert_eq!(env.made(), made + 2, "squash and its copy, mode {mode}");
        let landed = env.head("main");
        assert_eq!(env.changeset(landed).parents, vec![same]);
        assert_eq!(env.files(landed), env.files(tip), "mode {mode}");
    }
}

/// What a squash holds (ADR 0129): the squash claims the branch's tip, and
/// whatever the server does with the claim, the branch lands; the user is
/// told when the claim was not kept, on stderr under `--json` too.
#[test]
fn a_squash_claims_its_tip_and_lands_whatever_the_server_does_with_it() {
    let cases = [
        (Some(true), None),
        (None, Some("the server does not record what a squash holds")),
        (
            Some(false),
            Some("the server did not record what the squash holds"),
        ),
    ];
    for ((server, note), json) in cases.into_iter().flat_map(|c| [(c, false), (c, true)]) {
        let env = Env::new();
        env.mock.data.lock().unwrap().squash_claims = server;
        env.write("new.txt", "n\n");
        let tip = env.commit("one");
        let args = if json {
            [&["--json"][..], &SQUASH[..]].concat()
        } else {
            SQUASH.to_vec()
        };
        let out = env.run(&args);
        let err = text(&out.stderr);
        assert!(out.status.success(), "{server:?} json {json}: {err}");
        if json {
            let v: serde_json::Value = serde_json::from_slice(&out.stdout).unwrap();
            assert_eq!(v["squashed"]["head"], serde_json::json!(tip));
        }
        let landed = env.head("main");
        assert_eq!(env.files(landed), env.files(tip), "{server:?}");
        let d = env.mock.data.lock().unwrap();
        // An old server never saw the claim; the others saw it once.
        let want = if server.is_some() { vec![tip] } else { vec![] };
        assert_eq!(d.claims, want, "{server:?}");
        match note {
            Some(n) => assert!(
                err.contains(n)
                    && err.contains(
                        "that merges main may lose, without a conflict, a commit of its own"
                    ),
                "{server:?}: {err}"
            ),
            None => assert!(!err.contains("note:"), "{server:?}: {err}"),
        }
    }
}

fn short(id: ChangesetId) -> String {
    id.to_string()[..12].to_string()
}

/// After a squash the copy is on the target; a plain land would send the
/// next work there unreviewed, so it is refused until the ref is named once.
#[test]
fn a_plain_land_after_a_squash_waits_for_the_ref_to_be_named() {
    let env = Env::new();
    env.write("a.txt", "a2\n");
    env.commit("one");
    let out = env.run(&[&["--json"][..], &SQUASH[..]].concat());
    let err = text(&out.stderr);
    assert!(out.status.success(), "{err}");
    assert!(err.contains("A plain `leep land` here is refused"), "{err}");
    let v: serde_json::Value = serde_json::from_slice(&out.stdout).unwrap();
    assert!(
        v.get("branch_moved").is_none(),
        "nothing moved the branch: {v}"
    );
    let landed = env.head("main");

    env.write("a.txt", "a3\n");
    env.ok(&["commit", "-m", "next"]);
    let made = env.made();
    let out = env.run(&["land"]);
    let err = text(&out.stderr);
    assert_eq!(out.status.code(), Some(1), "{err}");
    assert!(
        err.contains(
            "moved to main when review/x was squashed onto it, so this would land on main"
        ),
        "{err}"
    );
    assert!(err.contains("`leep land --ref main`"), "{err}");
    assert!(err.contains("`leep switch main`"), "{err}");
    assert_eq!((env.head("main"), env.made()), (landed, made));
    // Again, until it is settled.
    assert_eq!(env.run(&["land"]).status.code(), Some(1));

    // Naming it lands and settles it.
    env.ok(&["land", "--ref", "main"]);
    assert_ne!(env.head("main"), landed);
    env.write("a.txt", "a4\n");
    env.ok(&["commit", "-m", "after"]);
    env.ok(&["land"]);
}

#[test]
fn a_switch_settles_the_target_after_a_squash_and_require_ref_keeps_its_meaning() {
    let env = Env::new();
    env.write("a.txt", "a2\n");
    env.commit("one");
    env.ok(&SQUASH);
    // Naming another ref lands there but settles nothing.
    env.ok(&["switch", "-c", "review/y"]);
    env.ok(&["switch", "main"]);
    env.write("a.txt", "a3\n");
    env.ok(&["commit", "-m", "next"]);
    env.ok(&["land"]);

    // With land.require-ref on, its own refusal stands after a squash too.
    let env = Env::new();
    env.write("b.txt", "b\n");
    env.commit("two");
    env.ok(&["config", "land.require-ref", "true"]);
    env.ok(&SQUASH);
    env.ok(&["land", "--ref", "main"]);
    env.write("b.txt", "b2\n");
    env.ok(&["commit", "-m", "three"]);
    let out = env.run(&["land"]);
    let err = text(&out.stderr);
    assert_eq!(out.status.code(), Some(1), "{err}");
    assert!(err.contains("land.require-ref is on"), "{err}");
}

/// The merge of main that a review asks for, made here and not yet on the
/// branch: the squash lands it on the branch first, from the head it read.
#[test]
fn a_clean_local_merge_of_the_target_is_landed_on_the_branch_first() {
    let env = Env::new();
    env.write("new.txt", "n\n");
    let head = env.commit("one");
    let mut main = env
        .mock
        .seed(Some(env.head("main")), &[("theirs.txt", "t\n", REG)], &[]);
    env.ok(&["merge", "main"]);
    main = env.mock.seed(Some(main), &[("more.txt", "m\n", REG)], &[]);
    env.ok(&["merge", "main"]);
    let tip: ChangesetId = env.base().split(' ').nth(1).unwrap().parse().unwrap();

    let out = env.run(&[&["--json"][..], &SQUASH[..], &["--exact"]].concat());
    let err = text(&out.stderr);
    assert!(out.status.success(), "{err}");
    let said = format!(
        "landed {} on review/x (from {}): 2 clean merges of main, as the server makes them; \
         the merged result was not on review/x before, so no check that runs on review/x has \
         seen it",
        short(tip),
        short(head)
    );
    assert!(err.contains(&said), "{err}");
    assert_eq!(env.head("review/x"), tip);
    let v: serde_json::Value = serde_json::from_slice(&out.stdout).unwrap();
    assert_eq!(
        v["branch_moved"],
        serde_json::json!({ "ref": "review/x", "from": head, "to": tip })
    );
    let cs = env.changeset(env.head("main"));
    assert_eq!(cs.parents, [main]);
    let paths: Vec<&str> = cs.changes.keys().map(|p| p.as_str()).collect();
    assert_eq!(paths, ["new.txt"]);
}

/// A merge whose conflicts were resolved here, or a clean one edited
/// afterwards, holds lines nobody reviewed or tested: refused as before.
#[test]
fn a_resolved_or_edited_merge_is_not_landed_for_you() {
    for edit in [false, true] {
        let env = Env::new();
        env.write("a.txt", "ours\n");
        let head = env.commit("one");
        let file = if edit { "theirs.txt" } else { "a.txt" };
        let main = env
            .mock
            .seed(Some(env.head("main")), &[(file, "theirs\n", REG)], &[]);
        let merged = env.run(&["merge", "main"]);
        if edit {
            assert!(merged.status.success(), "{}", text(&merged.stderr));
            env.write("theirs.txt", "edited\n");
            // The amend restamps the merge; in a later second for certain,
            // so the merge the squash asks for again is a new one.
            next_second();
            env.ok(&["amend"]);
        } else {
            assert_eq!(merged.status.code(), Some(5), "{}", text(&merged.stderr));
            env.write("a.txt", "both\n");
            env.ok(&["resolve", "a.txt"]);
            env.ok(&["commit", "-m", "merge main"]);
        }
        let made = env.made();
        let out = env.run(&SQUASH);
        let err = text(&out.stderr);
        assert_eq!(out.status.code(), Some(1), "{edit}: {err}");
        assert!(
            err.contains("is not the clean merge the server makes"),
            "{err}"
        );
        assert!(err.contains("nothing landed"), "{err}");
        assert_eq!(env.head("review/x"), head);
        assert_eq!(env.head("main"), main);
        // The edited merge's metadata asks for one clean merge nobody had
        // made; a conflicted one makes none.
        assert_eq!(
            env.made(),
            made + usize::from(edit),
            "{edit}: nothing is made but the merge asked again"
        );
    }
}

/// Wait until the clock is in a later second than now, so a changeset
/// stamped next differs from one stamped before.
fn next_second() {
    let secs = || {
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_secs()
    };
    let start = secs();
    while secs() == start {
        std::thread::sleep(std::time::Duration::from_millis(20));
    }
}

/// The branch moved after the squash read it (here, while it asked for the
/// merge again): the swap loses and nothing lands, rather than the merge
/// being put over work nobody checked.
#[test]
fn a_branch_that_moves_meanwhile_lands_nothing() {
    let env = Env::new();
    env.write("new.txt", "n\n");
    env.commit("one");
    let main = env
        .mock
        .seed(Some(env.head("main")), &[("theirs.txt", "t\n", REG)], &[]);
    env.ok(&["merge", "main"]);
    fn race(d: &mut common::Data) {
        let head = d.refs["review/x"];
        let mut cs = d.changesets[&head].clone();
        cs.parents = vec![head];
        cs.message = "someone else".into();
        let id = d.insert(cs);
        d.refs.insert("review/x".into(), id);
    }
    env.mock.data.lock().unwrap().on_merge = Some(race);
    let out = env.run(&SQUASH);
    let err = text(&out.stderr);
    assert_eq!(out.status.code(), Some(1), "{err}");
    let raced = env.head("review/x");
    let said = format!("review/x moved to {} while this ran", short(raced));
    assert!(err.contains(&said), "{err}");
    assert_eq!(env.changeset(raced).message, "someone else");
    assert_eq!(env.head("main"), main);
}

/// The branch's swap or the squash's land loses its answer: either way a
/// second run finishes, and the squash lands once.
#[test]
fn a_lost_answer_between_the_two_lands_is_finished_by_running_again() {
    for lose_cas in [true, false] {
        let env = Env::new();
        env.write("new.txt", "n\n");
        env.commit("one");
        let main = env
            .mock
            .seed(Some(env.head("main")), &[("theirs.txt", "t\n", REG)], &[]);
        env.ok(&["merge", "main"]);
        let tip: ChangesetId = env.base().split(' ').nth(1).unwrap().parse().unwrap();
        {
            let mut d = env.mock.data.lock().unwrap();
            match lose_cas {
                true => d.lose_cas_answers = 1,
                // Enough to outlast the client's own resends.
                false => d.lose_land_answers = 4,
            }
        }
        let out = env.run(&SQUASH);
        let err = text(&out.stderr);
        assert!(!out.status.success(), "{err}");
        assert!(err.contains("running it again"), "{lose_cas}: {err}");
        assert_eq!(env.head("review/x"), tip, "{lose_cas}: the swap was made");
        if !lose_cas {
            assert!(err.contains("the squash did not finish here"), "{err}");
        }
        let after_first = env.head("main");
        assert_eq!(after_first == main, lose_cas);

        let out = env.run(&SQUASH);
        let err = text(&out.stderr);
        assert!(out.status.success(), "{lose_cas}: {err}");
        assert!(!err.contains("clean merge"), "{lose_cas}: {err}");
        let landed = env.head("main");
        if !lose_cas {
            assert_eq!(landed, after_first, "landed once");
        }
        let cs = env.changeset(landed);
        assert_eq!(cs.parents, [main]);
        assert_eq!(env.base(), format!("main {landed}"));
    }
}

/// A target that takes only signed or approved changesets still does, and a
/// branch that does is not moved by an unsigned or unapproved merge.
#[test]
fn signatures_and_reviews_are_neither_dropped_nor_faked() {
    let setup = || {
        let env = Env::new();
        env.write("new.txt", "n\n");
        let head = env.commit("one");
        env.mock
            .seed(Some(env.head("main")), &[("theirs.txt", "t\n", REG)], &[]);
        env.ok(&["merge", "main"]);
        let tip: ChangesetId = env.base().split(' ').nth(1).unwrap().parse().unwrap();
        (env, head, tip)
    };

    // The branch itself needs a signature or a review: the swap is refused.
    for review in [false, true] {
        let (env, head, _) = setup();
        let main = env.head("main");
        {
            let mut d = env.mock.data.lock().unwrap();
            match review {
                true => d.require_review.insert("review/x".into()),
                false => d.require_signed.insert("review/x".into()),
            };
        }
        let out = env.run(&SQUASH);
        let err = text(&out.stderr);
        assert!(!out.status.success(), "{review}: {err}");
        let why = if review { "needs review" } else { "not signed" };
        assert!(err.contains(why), "{review}: {err}");
        assert_eq!((env.head("review/x"), env.head("main")), (head, main));
    }

    // main needs approval: the merge lands on the branch, the squash waits,
    // and only the squash someone approved lands.
    let (env, _, tip) = setup();
    env.mock
        .data
        .lock()
        .unwrap()
        .require_review
        .insert("main".into());
    let main = env.head("main");
    let out = env.run(&SQUASH);
    let err = text(&out.stderr);
    assert_eq!(out.status.code(), Some(1), "{err}");
    assert!(err.contains("landed"), "{err}");
    assert_eq!((env.head("review/x"), env.head("main")), (tip, main));
    assert!(env.mock.data.lock().unwrap().reviews.is_empty());
    let squash = {
        let d = env.mock.data.lock().unwrap();
        *d.changesets
            .iter()
            .find(|(_, c)| c.message == "x: all of it")
            .unwrap()
            .0
    };
    env.ok(&["review", "approve", &squash.to_string()]);
    env.ok(&SQUASH);
    assert_eq!(env.head("main"), squash);
    let reviews = env.mock.data.lock().unwrap().reviews.clone();
    assert_eq!(reviews.len(), 1);
    assert_eq!(reviews[0].0, squash);

    // main needs a signature: the squash is signed; the merge on the branch
    // needs none there.
    let (env, _, tip) = setup();
    let keys = tempfile::tempdir().unwrap();
    let key = keys.path().join("key");
    let key = key.to_str().unwrap();
    env.ok(&["keygen", "--out", key]);
    env.mock
        .data
        .lock()
        .unwrap()
        .require_signed
        .insert("main".into());
    env.ok(&[&SQUASH[..], &["--sign", key]].concat());
    assert_eq!(env.head("review/x"), tip);
    let signed: Vec<ChangesetId> = env
        .mock
        .data
        .lock()
        .unwrap()
        .signatures
        .iter()
        .map(|s| s.0)
        .collect();
    assert_eq!(signed, [env.head("main")]);
}

/// A bisect run after a squash puts the copy back on the target, so the
/// mark stays.
#[test]
fn a_bisect_after_a_squash_keeps_the_guard() {
    let env = Env::new();
    let root = env.head("main");
    env.write("a.txt", "a2\n");
    env.commit("one");
    env.ok(&SQUASH);
    let mut at = env.head("main");
    for i in 0..3 {
        at = env
            .mock
            .seed(Some(at), &[(&format!("m{i}.txt"), "m\n", REG)], &[]);
    }
    env.ok(&["sync"]);
    env.ok(&["bisect", "start", "main", &root.to_string()]);
    env.ok(&["bisect", "reset"]);
    env.write("a.txt", "a3\n");
    env.ok(&["commit", "-m", "next"]);
    let out = env.run(&["land"]);
    let err = text(&out.stderr);
    assert_eq!(out.status.code(), Some(1), "{err}");
    assert!(err.contains("when review/x was squashed onto it"), "{err}");
    assert_eq!(env.head("main"), at);
}

/// What is above the branch's head is not a merge of the target into it:
/// a merge into an older head, a merge the other way round, and more
/// merges than the cap. Each is refused and nothing moves.
#[test]
fn merges_that_are_not_the_targets_into_the_branch_are_refused() {
    let check = |env: &Env, why: &str| {
        let (x, main, made) = (env.head("review/x"), env.head("main"), env.made());
        let out = env.run(&SQUASH);
        let err = text(&out.stderr);
        assert_eq!(out.status.code(), Some(1), "{err}");
        assert!(err.contains(why), "{why}: {err}");
        assert_eq!((env.head("review/x"), env.head("main")), (x, main), "{why}");
        // Refused before any merge is asked again, or asking only for
        // merges already made: nothing new.
        assert_eq!(env.made(), made, "{why}");
    };

    // Into an older head of the branch.
    let env = Env::new();
    env.write("new.txt", "n\n");
    let older = env.commit("one");
    env.write("new.txt", "n2\n");
    env.commit("two");
    env.mock
        .seed(Some(env.head("main")), &[("theirs.txt", "t\n", REG)], &[]);
    env.ok(&["reset", "--hard", "--force", &older.to_string()]);
    env.ok(&["merge", "main"]);
    check(&env, "would drop");

    // The target's side first: main with the branch merged into it.
    let env = Env::new();
    env.write("new.txt", "n\n");
    let head = env.commit("one");
    let main = env
        .mock
        .seed(Some(env.head("main")), &[("theirs.txt", "t\n", REG)], &[]);
    let reversed = {
        let mut d = env.mock.data.lock().unwrap();
        let mut cs = d.changesets[&main].clone();
        cs.parents = vec![main, head];
        cs.message = "main takes review/x".into();
        cs.changes = d.changesets[&head].changes.clone();
        d.insert(cs)
    };
    env.ok(&["reset", "--hard", "--force", &reversed.to_string()]);
    check(&env, "is not a merge of main into review/x");

    // More than the cap of 16.
    let env = Env::new();
    env.write("new.txt", "n\n");
    env.commit("one");
    let mut main = env.head("main");
    for i in 0..17 {
        main = env
            .mock
            .seed(Some(main), &[(&format!("t{i}.txt"), "t\n", REG)], &[]);
        env.ok(&["merge", "main"]);
    }
    check(&env, "more than 16");
}

/// `review approve` run outside any working copy, as a reviewer does: the
/// ref is the server's default, `main`, unless `--ref` names another.
fn approve_outside(env: &Env, args: &[&str]) -> Output {
    let dir = tempfile::tempdir().unwrap();
    let mut all = vec!["--server", env.mock.url.as_str(), "review", "approve"];
    all.extend_from_slice(args);
    env.run_in(dir.path(), &all)
}

/// `review/x` with `n` commits of its own, landed on it; its tip.
fn branch(env: &Env, n: usize) -> ChangesetId {
    *branch_ids(env, n).last().unwrap()
}

/// `review/x` with `n` commits of its own, landed on it, oldest first.
fn branch_ids(env: &Env, n: usize) -> Vec<ChangesetId> {
    (0..n)
        .map(|i| {
            env.write("a.txt", &format!("a{i}\n"));
            env.commit(&format!("x {i}"))
        })
        .collect()
}

/// A tip approved without `--ref` or a request is approved alone: the
/// approval says so, names what a land onto main adds below it, and the
/// command that approves those; `--json` has the same.
#[test]
fn approving_a_tip_alone_names_what_is_left_below_it() {
    for n in [1, 3] {
        let env = Env::new();
        let tip = branch(&env, n);
        let out = approve_outside(&env, &[&tip.to_string()]);
        assert!(out.status.success(), "{}", text(&out.stderr));
        let said = text(&out.stdout);
        if n == 1 {
            assert!(said.contains("now approved for main"), "{said}");
            assert!(!said.contains("below it"), "{said}");
            continue;
        }
        let short = &tip.to_string()[..12];
        assert!(
            said.contains(&format!(
                "{short} itself is now approved for main, not the changesets below it\n2 \
                 changesets below it that a land onto main adds are not approved: "
            )),
            "{said}"
        );
        assert!(!said.contains("now approved for main\n"), "{said}");
        assert!(
            said.contains(&format!("`leep review approve {short} --ref main`")),
            "{said}"
        );
        let out = approve_outside(&env, &["--json", &tip.to_string()]);
        let v: serde_json::Value = serde_json::from_slice(&out.stdout).unwrap();
        assert_eq!(v["unapproved_below"]["count"], 2, "{v}");
        assert_eq!(v["unapproved_below"]["ref"], "main", "{v}");
        assert_eq!(v["verdict"], "approve", "{v}");
    }
}

/// With `--ref`, or a request naming the ref, the approval covers what is
/// below and nothing is left to name; on a ref that requires no review,
/// nothing is said either.
#[test]
fn approving_with_a_ref_a_request_or_on_an_unprotected_ref_says_nothing_new() {
    use leep_core::api::ReviewRequestEntry;
    use leep_core::review_request::{ReviewRequest, ReviewRequestState};
    let env = Env::new();
    let tip = branch(&env, 3);
    let said = text(&approve_outside(&env, &[&tip.to_string(), "--ref", "main"]).stdout);
    assert!(
        said.contains("Also approved 2 changesets below it"),
        "{said}"
    );
    assert!(!said.contains("not approved"), "{said}");

    let env = Env::new();
    let tip = branch(&env, 3);
    env.mock
        .data
        .lock()
        .unwrap()
        .review_requests
        .push(ReviewRequestEntry {
            request: ReviewRequest {
                id: 3,
                changeset: tip,
                target_ref: "main".into(),
                requester: "ada".into(),
                reviewers: vec!["mock".into()],
                message: String::new(),
                created: 0,
                state: ReviewRequestState::Open,
                closed: None,
                landed_as: None,
            },
            created_by: None,
            title: None,
            approved_by: vec![],
            rejected_by: vec![],
            paths: vec![],
            changed: 0,
            outcome: None,
            verdicts: Vec::new(),
            closed_reason: None,
            superseded_by: None,
        });
    let said = text(&approve_outside(&env, &[&tip.to_string()]).stdout);
    assert!(
        said.contains("Also approved 2 changesets below it"),
        "{said}"
    );
    assert!(!said.contains("not approved"), "{said}");

    let env = Env::new();
    let tip = branch(&env, 3);
    env.mock.data.lock().unwrap().review_required = Some(false);
    let said = text(&approve_outside(&env, &[&tip.to_string()]).stdout);
    assert!(said.contains("now approved for main"), "{said}");
    assert!(!said.contains("below it"), "{said}");
}

/// A lookup that fails leaves the approval standing and says that the
/// rest was not checked.
#[test]
fn approving_a_tip_alone_when_the_lookup_fails_says_so() {
    let env = Env::new();
    let tip = branch(&env, 3);
    env.mock.data.lock().unwrap().fail_merge_base = true;
    let out = approve_outside(&env, &[&tip.to_string()]);
    assert!(out.status.success(), "{}", text(&out.stderr));
    let said = text(&out.stdout);
    assert!(said.contains("adds were not checked"), "{said}");
    let out = approve_outside(&env, &["--json", &tip.to_string()]);
    assert!(out.status.success());
    let v: serde_json::Value = serde_json::from_slice(&out.stdout).unwrap();
    assert!(v["unapproved_below"]["unchecked"].is_string(), "{v}");
}

/// The tip's own status decides what is said of the tip: approved only
/// when it is, and nothing when it cannot be read; what is below is said
/// either way.
#[test]
fn approving_a_tip_alone_says_it_is_approved_only_when_it_is() {
    // A path of the tip waits for a second owner.
    let env = Env::new();
    let tip = branch(&env, 3);
    let short = &tip.to_string()[..12];
    env.mock.data.lock().unwrap().review_pending.insert(tip);
    let out = approve_outside(&env, &[&tip.to_string()]);
    assert!(out.status.success(), "{}", text(&out.stderr));
    let said = text(&out.stdout);
    assert!(said.contains("not yet approved for main:"), "{said}");
    assert!(!said.contains("itself"), "{said}");
    assert!(
        said.contains(&format!(
            "2 changesets below {short} that a land onto main adds are not approved: "
        )),
        "{said}"
    );
    // And the look below fails: still nothing said of the tip but its status.
    env.mock.data.lock().unwrap().fail_merge_base = true;
    let said = text(&approve_outside(&env, &[&tip.to_string()]).stdout);
    assert!(said.contains("not yet approved for main:"), "{said}");
    assert!(!said.contains("itself"), "{said}");
    assert!(
        said.contains(&format!(
            "the changesets below {short} that a land onto main adds were not checked"
        )),
        "{said}"
    );

    // Review status itself fails: neither approved nor not.
    let env = Env::new();
    let tip = branch(&env, 3);
    env.mock.data.lock().unwrap().fail_review_status = true;
    let out = approve_outside(&env, &[&tip.to_string()]);
    assert!(out.status.success(), "{}", text(&out.stderr));
    let (said, err) = (text(&out.stdout), text(&out.stderr));
    assert!(
        err.contains("could not read the review status on main"),
        "{err}"
    );
    assert!(!said.contains("itself"), "{said}");
    assert!(!said.contains("approved for main"), "{said}");
    assert!(said.contains("were not checked"), "{said}");
}

/// A changeset another reviewer rejected, or that the ref refuses
/// whatever its reviews, is not one the approval clears: it is named on
/// a line of its own, and left out of "approves them too".
#[test]
fn approving_a_tip_alone_names_what_no_approval_clears() {
    let env = Env::new();
    let ids = branch_ids(&env, 4);
    let (tip, short) = (ids[3], ids[3].to_string()[..12].to_string());
    {
        let mut d = env.mock.data.lock().unwrap();
        d.review_rejected_by.insert(ids[0], "bob".into());
        d.review_refused
            .insert(ids[1], "more origins than a land reads".into());
    }
    let said = text(&approve_outside(&env, &[&tip.to_string()]).stdout);
    let s = |c: ChangesetId| c.to_string()[..12].to_string();
    assert!(
        said.contains(&format!(
            "1 changeset below it that a land onto main adds is not approved: {}\n",
            s(ids[2])
        )),
        "{said}"
    );
    assert!(
        said.contains(&format!(
            "`leep review approve {short} --ref main` approves them too"
        )),
        "{said}"
    );
    assert!(
        said.contains(&format!(
            "2 changesets below it that a land onto main adds stay blocked whatever is \
             approved: {} (refused: more origins than a land reads), {} (rejected by bob)",
            s(ids[1]),
            s(ids[0])
        )),
        "{said}"
    );
    let out = approve_outside(&env, &["--json", &tip.to_string()]);
    let v: serde_json::Value = serde_json::from_slice(&out.stdout).unwrap();
    let u = &v["unapproved_below"];
    assert_eq!(u["count"], 1, "{v}");
    assert_eq!(
        u["blocked"][0]["refused"], "more origins than a land reads",
        "{v}"
    );
    assert_eq!(u["blocked"][1]["rejected_by"][0], "bob", "{v}");

    // Only blocked ones: no approval is offered for them.
    env.mock
        .data
        .lock()
        .unwrap()
        .review_refused
        .insert(ids[2], "x".into());
    let said = text(&approve_outside(&env, &[&tip.to_string()]).stdout);
    assert!(!said.contains("approves them too"), "{said}");
    assert!(said.contains("3 changesets below it"), "{said}");
    assert!(said.contains("stay blocked"), "{said}");

    // A rejection by the approver is one their approval replaces.
    let env = Env::new();
    let ids = branch_ids(&env, 2);
    env.mock
        .data
        .lock()
        .unwrap()
        .reviews
        .push((ids[0], leep_core::review::Verdict::Reject));
    let said = text(&approve_outside(&env, &[&ids[1].to_string()]).stdout);
    assert!(said.contains("is not approved"), "{said}");
    assert!(!said.contains("blocked"), "{said}");
}

/// A slow server holds an approval up no longer than the look's bound:
/// the approval stands, and the rest is "not checked".
#[test]
fn a_slow_server_does_not_hold_up_an_approval() {
    let env = Env::new();
    let tip = branch(&env, 3);
    env.mock.data.lock().unwrap().review_status_delay = Some(std::time::Duration::from_secs(30));
    for json in [false, true] {
        let mut args = vec![];
        if json {
            args.push("--json");
        }
        let id = tip.to_string();
        args.push(&id);
        let started = std::time::Instant::now();
        let out = approve_outside(&env, &args);
        let took = started.elapsed();
        assert!(out.status.success(), "{}", text(&out.stderr));
        // The bound is 4s; the rest is the command's own start and stop.
        assert!(took < std::time::Duration::from_secs(12), "{took:?}");
        let said = text(&out.stdout);
        if json {
            let v: serde_json::Value = serde_json::from_str(&said).unwrap();
            assert!(v["unapproved_below"]["unchecked"].is_string(), "{v}");
        } else {
            assert!(
                said.contains("were not checked (no answer within 4s)"),
                "{said}"
            );
            assert!(!said.contains("itself"), "{said}");
        }
    }
}

/// The case found in a trial: three commits, the tip approved alone. The
/// squash's review refusal names the branch's changesets that are not
/// approved and the approval that covers them; once they are, or when
/// they cannot be read, it is today's text.
#[test]
fn a_squash_refused_for_review_names_the_branch_changesets_not_approved() {
    let env = Env::new();
    let tip = branch(&env, 3);
    let short = &tip.to_string()[..12];
    assert!(approve_outside(&env, &[&tip.to_string()]).status.success());
    env.mock
        .data
        .lock()
        .unwrap()
        .require_review
        .insert("main".into());
    let out = env.run(&SQUASH);
    assert_eq!(out.status.code(), Some(1));
    let err = text(&out.stderr);
    assert!(
        err.contains("needs review before it can land on main"),
        "{err}"
    );
    assert!(
        err.contains("2 changesets of review/x are not approved for main: "),
        "{err}"
    );
    assert!(
        err.contains(&format!(
            "a reviewer other than you approves them: ask with `leep review request {short} \
             --ref main`; the reviewer's `leep review approve {short} --ref main` approves the \
             branch"
        )),
        "{err}"
    );
    let mut json = vec!["--json"];
    json.extend_from_slice(&SQUASH);
    let out = env.run(&json);
    assert_eq!(out.status.code(), Some(1));
    let v: serde_json::Value = serde_json::from_slice(&out.stdout).unwrap();
    let b = &v["error"]["branch_unapproved"];
    assert_eq!(b["count"], 2, "{v}");
    assert_eq!(b["branch"], "review/x", "{v}");
    assert_eq!(b["tip"], tip.to_string(), "{v}");

    // A lookup that fails: today's text, which then has no status either.
    env.mock.data.lock().unwrap().fail_review_status = true;
    let out = env.run(&SQUASH);
    assert_eq!(out.status.code(), Some(1));
    let err = text(&out.stderr);
    assert!(err.contains("needs review"), "{err}");
    assert!(!err.contains("not approved for main"), "{err}");
    env.mock.data.lock().unwrap().fail_review_status = false;

    // Every changeset of the branch approved: today's text.
    assert!(approve_outside(&env, &[&tip.to_string(), "--ref", "main"])
        .status
        .success());
    let err = text(&env.run(&SQUASH).stderr);
    assert!(
        err.contains("needs review before it can land on main"),
        "{err}"
    );
    assert!(!err.contains("not approved for main"), "{err}");
}

/// A squash refused for review names apart the changesets of the branch
/// that no approval clears, and offers the approval only for the rest.
#[test]
fn a_squash_refused_for_review_names_what_no_approval_clears() {
    let env = Env::new();
    let ids = branch_ids(&env, 3);
    let s = |c: ChangesetId| c.to_string()[..12].to_string();
    assert!(approve_outside(&env, &[&ids[2].to_string()])
        .status
        .success());
    {
        let mut d = env.mock.data.lock().unwrap();
        d.require_review.insert("main".into());
        d.review_rejected_by.insert(ids[0], "bob".into());
    }
    let out = env.run(&SQUASH);
    assert_eq!(out.status.code(), Some(1));
    let err = text(&out.stderr);
    assert!(
        err.contains(&format!(
            "1 changeset of review/x is not approved for main: {}\n",
            s(ids[1])
        )),
        "{err}"
    );
    assert!(
        err.contains("a reviewer other than you approves it: "),
        "{err}"
    );
    // Not all of the branch: the approval clears what it names, no more.
    assert!(
        err.contains(
            "--ref main` clears those named, and the squash lands only once the blocked ones \
             below are cleared too"
        ),
        "{err}"
    );
    assert!(!err.contains("approves the branch"), "{err}");
    assert!(
        err.contains(&format!(
            "1 changeset of review/x stays blocked whatever is approved: {} (rejected by bob)",
            s(ids[0])
        )),
        "{err}"
    );
    let mut json = vec!["--json"];
    json.extend_from_slice(&SQUASH);
    let v: serde_json::Value = serde_json::from_slice(&env.run(&json).stdout).unwrap();
    let b = &v["error"]["branch_unapproved"];
    assert_eq!(b["count"], 1, "{v}");
    assert_eq!(b["blocked"][0]["rejected_by"][0], "bob", "{v}");
}

/// Ended just after the squash moved the copy onto what landed, before the
/// target was saved: the copy still refuses a plain land, which would send
/// the next work to the branch from the target's history.
#[cfg(all(unix, debug_assertions))]
#[test]
fn a_squash_ended_after_the_move_still_refuses_a_plain_land() {
    use std::os::unix::process::ExitStatusExt;
    let env = Env::new();
    env.write("a.txt", "a2\n");
    env.commit("one");
    let mut c = Command::new(env!("CARGO_BIN_EXE_leep"));
    for (k, _) in std::env::vars() {
        if k.starts_with("LEEP_") {
            c.env_remove(k);
        }
    }
    let out = c
        .current_dir(env.wc.path())
        .env("LEEP_CACHE_DIR", env.cache.path())
        .env("LEEP_AUTHOR", "tester")
        .env("LEEP_DEBUG_ABORT_AT", "after-move")
        .args(SQUASH)
        .output()
        .unwrap();
    assert_eq!(out.status.signal(), Some(6), "{}", text(&out.stderr));
    let landed = env.head("main");
    let branch = env.head("review/x");

    env.write("a.txt", "a3\n");
    env.ok(&["commit", "-m", "next"]);
    let made = env.made();
    let out = env.run(&["land"]);
    let err = text(&out.stderr);
    assert_eq!(out.status.code(), Some(1), "{err}");
    assert!(err.contains("was squashed onto it"), "{err}");
    assert_eq!(
        (env.head("main"), env.head("review/x"), env.made()),
        (landed, branch, made)
    );
    env.ok(&["land", "--ref", "main"]);
    assert_ne!(env.head("main"), landed);
}
