//! A branch stacked on a review ref that has since landed as one squash
//! (docs/CLI.md, "A branch stacked on a squashed branch"). Each case runs on
//! a store whose merges count what squashes hold (ADR 0129's marker set,
//! "marker") and on one where they do not ("plain"), for `leep merge main`
//! and for `leep land --squash`. Where plain mode is still wrong, the test
//! says what happens today.
//!
//! The setup, as in every case: `main` has `f.txt` (l1..l10). A, on
//! `review/a`, sets line 2 to a1 and adds `a.txt`. B starts on `review/a`
//! as `review/b`, sets lines 5 and 9 and adds `b.txt`. Then A lands on
//! `main` with `--squash`.
//!
//! `LEEP_E2E_STACKED_CASES` sets the number of random histories (default 16).
//! With `LEEP_TEST_POSTGRES_URL` set, every test runs on Postgres.
#![cfg(unix)]

mod common;

use std::collections::HashSet;
use std::fs;
use std::io::{BufRead, Read, Write};
use std::path::{Path, PathBuf};
use std::process::{Output, Stdio};

use common::*;

const LINES: usize = 10;

/// Small Postgres pools (SQLite ignores them): the tests run side by side,
/// one server each, and together must stay well under Postgres's default
/// 100 connections. At most 6 a server.
const POOL: &[&str] = &[
    "--meta-pool-size",
    "4",
    "--meta-land-pool-size",
    "1",
    "--meta-index-pool-size",
    "1",
];

/// A server and its stores. A test that makes another drops the one before
/// first, so its server and pool are gone: a shadowed one would live to the
/// end of the test.
struct World {
    _server: Server,
    _stores: Stores,
    leep: Client,
    root: PathBuf,
    /// Dropped after the server that runs in it.
    _tmp: tempfile::TempDir,
    /// Dropped last, after the server that uses it.
    _db: Option<PgDb>,
}

fn world(marker: bool) -> World {
    let tmp = tempfile::tempdir().unwrap();
    // On Postgres when `LEEP_TEST_POSTGRES_URL` is set, else on SQLite.
    let db = std::env::var_os("LEEP_TEST_POSTGRES_URL").and_then(|_| PgDb::create("leep_e2e"));
    let stores = match &db {
        Some(db) => Stores::with_meta(&tmp.path().join("data"), db.url.clone()),
        None => Stores::sqlite(tmp.path()),
    };
    let mut server = Server::start_with(0, &stores, tmp.path(), POOL);
    if marker {
        // The marker is set with the server stopped, as an operator would
        // after an upgrade, and read by the server it starts next.
        server.kill();
        let mut args = vec!["index-squash-holds"];
        args.extend_from_slice(POOL);
        let out = server_cmd(&stores, &args);
        assert_ok(&out, "index-squash-holds");
        server = Server::start_with(0, &stores, tmp.path(), POOL);
    }
    let leep = Client::new(&server.url, &tmp.path().join("cache"));
    World {
        root: tmp.path().to_path_buf(),
        _tmp: tmp,
        _server: server,
        _stores: stores,
        leep,
        _db: db,
    }
}

impl World {
    fn wc(&self, name: &str) -> PathBuf {
        let p = self.root.join(name);
        if !p.exists() {
            self.leep.ok(&self.root, &["init", p.to_str().unwrap()]);
        }
        p
    }

    fn ok(&self, wc: &Path, args: &[&str]) -> String {
        self.leep.ok(wc, args)
    }

    fn run(&self, wc: &Path, args: &[&str]) -> Output {
        self.leep.run(wc, args)
    }

    fn commit(&self, wc: &Path, msg: &str) -> String {
        self.ok(wc, &["commit", "-m", msg]);
        self.head(wc, "@")
    }

    fn cat(&self, wc: &Path, rev: &str, path: &str) -> Option<String> {
        let out = self.run(wc, &["cat", rev, path]);
        out.status.success().then(|| stdout(&out))
    }

    fn target(&self, wc: &Path) -> String {
        self.leep.json(wc, &["status"])["target_ref"]
            .as_str()
            .unwrap()
            .to_string()
    }

    fn head(&self, wc: &Path, rev: &str) -> String {
        self.leep.json(wc, &["log", "-n", "1", rev])["entries"][0]["id"]
            .as_str()
            .unwrap()
            .to_string()
    }
}

/// Set line `n` (1-based) of `f.txt` in `wc` to `text`.
fn set_line(wc: &Path, n: usize, text: &str) {
    let path = wc.join("f.txt");
    let body = fs::read_to_string(&path).unwrap();
    let mut lines: Vec<String> = body.lines().map(str::to_string).collect();
    lines[n - 1] = text.to_string();
    fs::write(&path, lines.join("\n") + "\n").unwrap();
}

fn lines(body: &str) -> Vec<&str> {
    body.lines().collect()
}

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum Case {
    /// A landed as B knew it.
    Same,
    /// A got one more commit after B started, on a line B does not change.
    MoreOnA,
    /// As `Same`, and review/a deleted after its squash.
    Deleted,
    /// B, after its first commit, undoes part of A (line 2, `a.txt`) and
    /// adds `c.txt`.
    Undoes,
}

/// The setup up to A's squash on `main`; returns the world and B's copy.
fn stacked(case: Case, marker: bool) -> (World, PathBuf) {
    stacked_as(case, marker, "review/b")
}

/// [`stacked`] with B's ref named `name`.
fn stacked_as(case: Case, marker: bool, name: &str) -> (World, PathBuf) {
    let w = world(marker);
    let a = w.wc("a");
    let body: String = (1..=LINES).map(|i| format!("l{i}\n")).collect();
    fs::write(a.join("f.txt"), body).unwrap();
    w.commit(&a, "base");
    w.ok(&a, &["land"]);
    w.ok(&a, &["switch", "-c", "review/a"]);
    set_line(&a, 2, "a1");
    fs::write(a.join("a.txt"), "a\n").unwrap();
    w.commit(&a, "A1");
    w.ok(&a, &["land", "--ref", "review/a"]);

    let b = w.wc("b");
    w.ok(&b, &["switch", "review/a"]);
    w.ok(&b, &["switch", "-c", name]);
    set_line(&b, 5, "b5");
    set_line(&b, 9, "b9");
    fs::write(b.join("b.txt"), "b\n").unwrap();
    w.commit(&b, "B1");
    if case == Case::Undoes {
        set_line(&b, 2, "l2");
        fs::remove_file(b.join("a.txt")).unwrap();
        w.commit(&b, "B2 undo part of A");
        fs::write(b.join("c.txt"), "c\n").unwrap();
        w.commit(&b, "B3");
    }
    w.ok(&b, &["land", "--ref", name]);
    if case == Case::MoreOnA {
        set_line(&a, 2, "a2");
        w.commit(&a, "A2");
        w.ok(&a, &["land", "--ref", "review/a"]);
    }
    w.ok(&a, &["land", "--squash", "--ref", "main", "-m", "A squash"]);
    if case == Case::Deleted {
        w.ok(&a, &["branch", "-D", "review/a"]);
    }
    (w, b)
}

/// What `f.txt` and the files of `rev` should be when B's work is kept:
/// line 2, lines 5 and 9, and whether `a.txt` and `c.txt` exist.
fn expect(w: &World, wc: &Path, rev: &str, line2: &str, a_txt: bool, c_txt: bool) {
    let f = w.cat(wc, rev, "f.txt").unwrap();
    let f = lines(&f);
    assert_eq!((f[1], f[4], f[8]), (line2, "b5", "b9"), "{rev}: {f:?}");
    assert_eq!(w.cat(wc, rev, "a.txt").is_some(), a_txt, "{rev}: a.txt");
    assert!(w.cat(wc, rev, "b.txt").is_some(), "{rev}: b.txt");
    assert_eq!(w.cat(wc, rev, "c.txt").is_some(), c_txt, "{rev}: c.txt");
}

/// `leep merge main` in B's copy.
fn merge(w: &World, b: &Path, extra: &[&str]) -> Output {
    let mut args = vec!["merge", "main"];
    args.extend_from_slice(extra);
    w.run(b, &args)
}

/// `leep merge REV` in B's copy.
fn merge_rev(w: &World, b: &Path, rev: &str) -> Output {
    w.run(b, &["merge", rev])
}

/// `leep land --squash` of B onto main, without merging main first.
fn squash(w: &World, b: &Path, extra: &[&str]) -> Output {
    let mut args = vec!["land", "--squash", "--ref", "main", "-m", "B squash"];
    args.extend_from_slice(extra);
    w.run(b, &args)
}

#[track_caller]
fn exits(out: &Output, code: i32, says: &str) -> String {
    let err = stderr(out);
    assert_eq!(out.status.code(), Some(code), "{}\n{err}", stdout(out));
    assert!(err.contains(says), "{err}");
    err
}

/// The printed commands of a refusal's hint, one per line, as a script.
fn way_out(err: &str) -> String {
    err.lines()
        .map(str::trim)
        .filter(|l| l.starts_with("leep "))
        .collect::<Vec<_>>()
        .join("\n")
        + "\n"
}

/// Run `script` with `sh -e` in `wc`, with `leep` on the PATH and the
/// client's own environment.
fn sh(w: &World, wc: &Path, script: &str) -> Output {
    let leep = w.leep.cmd(wc);
    let mut cmd = std::process::Command::new("sh");
    cmd.arg("-ec").arg(script).current_dir(wc);
    for (k, v) in leep.get_envs() {
        match v {
            Some(v) => cmd.env(k, v),
            None => cmd.env_remove(k),
        };
    }
    let dir = bin("leep").parent().unwrap().to_path_buf();
    let path = std::env::var_os("PATH").unwrap_or_default();
    let mut dirs = vec![dir];
    dirs.extend(std::env::split_paths(&path));
    cmd.env("PATH", std::env::join_paths(dirs).unwrap());
    cmd.output_locked().unwrap()
}

#[test]
fn a_branch_stacked_on_what_landed_as_it_was_merges_and_squashes() {
    for marker in [false, true] {
        for case in [Case::Same, Case::Deleted] {
            let (w, b) = stacked(case, marker);
            assert_ok(&merge(&w, &b, &[]), "merge main");
            expect(&w, &b, "@", "a1", true, false);

            drop(w);
            let (w, b) = stacked(case, marker);
            let found = w.leep.json(&b, &["merge-base", "main", "review/b"]);
            let (a_tip, main) = (w.head(&b, "review/b~1"), w.head(&b, "main"));
            assert_eq!(found["squashes_counted"], marker, "{found}");
            if marker {
                assert_eq!(found["bases"], serde_json::json!([a_tip]), "{found}");
                assert_eq!(found["squash"], serde_json::json!(main), "{found}");
            } else {
                assert_eq!(
                    found["bases"],
                    serde_json::json!([found["base"]]),
                    "{found}"
                );
                assert!(found.get("squash").is_none(), "{found}");
            }
            let out = squash(&w, &b, &[]);
            if marker {
                // Counting the squash, the branch's base is A's tip: a
                // squash from before it is refused, naming the squash.
                let err = exits(&out, 5, "main holds review/b up to");
                assert!(err.contains("as a squash ("), "{err}");
                assert!(
                    err.contains("leep restack --onto main --as review/b-2\n"),
                    "{err}"
                );
                assert!(err.contains("or `leep merge main`"), "{err}");
            } else {
                assert_ok(&out, "land --squash");
                expect(&w, &b, "main", "a1", true, false);
            }
        }
    }
}

#[test]
fn a_commit_more_on_the_squashed_branch_conflicts_in_plain_mode() {
    let (w, b) = stacked(Case::MoreOnA, true);
    assert_ok(&merge(&w, &b, &[]), "merge main");
    expect(&w, &b, "@", "a2", true, false);
    drop(w);
    let (w, b) = stacked(Case::MoreOnA, true);
    exits(&squash(&w, &b, &[]), 5, "leep restack --onto main");

    // Today, without the marker, the merge takes the trunk from before A as
    // the base, and line 2 conflicts though B never touched it. No tree in
    // B's history equals the squash's, so the client cannot see it; a
    // conflict that is seen loses nothing.
    drop(w);
    let (w, b) = stacked(Case::MoreOnA, false);
    let out = merge(&w, &b, &[]);
    assert_eq!(out.status.code(), Some(5), "{}", stderr(&out));
    assert!(stdout(&out).contains("C f.txt"), "{}", stdout(&out));
    drop(w);
    let (w, b) = stacked(Case::MoreOnA, false);
    let err = exits(
        &squash(&w, &b, &[]),
        5,
        "conflicts with what landed on main",
    );
    // main shows no part of review/b (A got a commit more after B started
    // on it): the merge comes first, and the restack after A's last commit
    // is said for a branch started on a ref that has landed.
    assert!(err.contains("hint: `leep merge main`"), "{err}");
    assert!(
        err.contains("`leep restack --onto main --after ID` instead"),
        "{err}"
    );
    // ID: A1, the last commit of review/a that review/b holds.
    let a1 = w.head(&b, "review/a~1");
    let out = w.run(&b, &["restack", "--onto", "main", "--after", &a1]);
    assert_ok(&out, "the restack the refusal names");
    expect(&w, &b, "@", "a2", true, false);
}

#[test]
fn an_undo_of_the_squashed_branch_is_kept_or_stopped() {
    // With the marker the merge keeps B's undo.
    let (w, b) = stacked(Case::Undoes, true);
    assert_ok(&merge(&w, &b, &[]), "merge main");
    expect(&w, &b, "@", "l2", false, true);
    drop(w);
    let (w, b) = stacked(Case::Undoes, true);
    exits(&squash(&w, &b, &[]), 5, "leep restack --onto main");

    // Without it, both commands stop before anything changes, name the
    // paths and give the restack that copies B's own commits.
    drop(w);
    let (w, b) = stacked(Case::Undoes, false);
    let before = w.head(&b, "@");
    let err = exits(&merge(&w, &b, &[]), 5, "already holds review/b");
    assert!(err.contains("a.txt, f.txt"), "{err}");
    assert!(
        err.contains("leep restack --onto main --as review/b-2\n"),
        "{err}"
    );
    assert!(err.contains("review/b's 3 commits after"), "{err}");
    assert_eq!(w.head(&b, "@"), before);
    assert!(w.ok(&b, &["status"]).contains("nothing to commit"));
    // The way out it gives, run as printed, keeps the undo.
    assert_ok(&sh(&w, &b, &way_out(&err)), "the printed way out");
    w.ok(
        &b,
        &["land", "--squash", "--exact", "--ref", "main", "-m", "B"],
    );
    expect(&w, &b, "main", "l2", false, true);

    drop(w);
    let (w, b) = stacked(Case::Undoes, false);
    exits(&squash(&w, &b, &[]), 5, "already holds review/b");
    // Going on all the same does what it did before: A's line and file
    // come back, and B's undo is lost without a word.
    assert_ok(&squash(&w, &b, &["--against-old-base"]), "squash anyway");
    expect(&w, &b, "main", "a1", true, true);
    drop(w);
    let (w, b) = stacked(Case::Undoes, false);
    assert_ok(&merge(&w, &b, &["--against-old-base"]), "merge anyway");
    expect(&w, &b, "@", "a1", true, true);
}

#[test]
fn a_target_that_reverted_the_squash_holds_nothing_of_the_branch() {
    let (w, b) = stacked(Case::Undoes, false);
    // main reverts A's squash: its tree is the old trunk's again.
    let a = w.wc("a");
    w.ok(&a, &["switch", "main"]);
    let squash_id = w.head(&a, "main");
    w.ok(&a, &["revert", &squash_id]);
    w.ok(&a, &["land"]);
    assert_ok(&merge(&w, &b, &[]), "merge main");
    // B's own work on top of a trunk without A.
    let f = w.cat(&b, "@", "f.txt").unwrap();
    assert_eq!(lines(&f)[1], "l2", "{f}");
    assert!(w.cat(&b, "@", "a.txt").is_none());
}

#[test]
fn an_empty_commit_on_the_branch_is_the_one_held() {
    // B starts with an empty commit E on A's tip, as an import or an old
    // sync could leave: A's tree twice in B's history. The newer, E, is the
    // one main holds, and only B's commits after it are to be copied.
    let w = world(false);
    let a = w.wc("a");
    let body: String = (1..=LINES).map(|i| format!("l{i}\n")).collect();
    fs::write(a.join("f.txt"), body).unwrap();
    w.commit(&a, "base");
    w.ok(&a, &["land"]);
    w.ok(&a, &["switch", "-c", "review/a"]);
    set_line(&a, 2, "a1");
    let a1 = w.commit(&a, "A1");
    w.ok(&a, &["land", "--ref", "review/a"]);
    let made = serde_json::json!({
        "parents": [a1], "author": "e2e", "timestamp": 1, "message": "empty",
        "changes": {}, "extra": {}
    });
    let (code, made) = post_json(w._server.addr, "/v1/changesets", &made.to_string());
    assert_eq!(code, 200, "{made}");
    let made: serde_json::Value = serde_json::from_str(&made).unwrap();
    let empty = made["id"].as_str().unwrap().to_string();
    let cas = serde_json::json!({ "expected": null, "new": empty });
    let (code, moved) = post_json(w._server.addr, "/v1/refs/review/b", &cas.to_string());
    assert_eq!(code, 200, "{moved}");
    let b = w.wc("b");
    w.ok(&b, &["switch", "review/b"]);
    set_line(&b, 5, "b5");
    w.commit(&b, "B1");
    set_line(&b, 2, "l2");
    w.commit(&b, "B2 undo a1");
    w.ok(&b, &["land", "--ref", "review/b"]);
    w.ok(&a, &["land", "--squash", "--ref", "main", "-m", "A squash"]);
    let err = exits(&merge(&w, &b, &[]), 5, &format!("up to {}", &empty[..12]));
    assert!(err.contains(": f.txt."), "{err}");
    assert!(err.contains("review/b's 2 commits after"), "{err}");
}

#[test]
fn two_squashes_below_one_branch_take_the_newer() {
    let (w, b) = stacked(Case::Same, false);
    // A2 is stacked on review/a's tip as review/a2; B moves onto it.
    let a2 = w.wc("a2");
    w.ok(&a2, &["switch", "review/a"]);
    w.ok(&a2, &["switch", "-c", "review/a2"]);
    fs::write(a2.join("a2.txt"), "a2\n").unwrap();
    w.commit(&a2, "A2 file");
    w.ok(&a2, &["land", "--ref", "review/a2"]);
    w.ok(&b, &["merge", "review/a2"]);
    w.ok(&b, &["land", "--ref", "review/b"]);
    // review/a2 lands as a second squash, its tree equal to its tip's.
    w.ok(&a2, &["merge", "main", "--against-old-base"]);
    w.ok(&a2, &["land", "--ref", "review/a2"]);
    w.ok(
        &a2,
        &[
            "land",
            "--squash",
            "--exact",
            "--ref",
            "main",
            "-m",
            "A2 squash",
        ],
    );
    // B undoes A2's file.
    fs::remove_file(b.join("a2.txt")).unwrap();
    w.commit(&b, "B undo a2");
    let err = exits(&merge(&w, &b, &[]), 5, "already holds review/b");
    assert!(err.contains("a2.txt"), "{err}");
}

#[test]
fn equal_trees_with_no_newest_pair_are_not_guessed() {
    let w = world(false);
    let a = w.wc("a");
    fs::write(a.join("f.txt"), "l1\nl2\n").unwrap();
    w.commit(&a, "base");
    w.ok(&a, &["land"]);
    // The branch: C1 (x.txt), then C2 (also y.txt), then an undo of x.txt.
    let b = w.wc("b");
    w.ok(&b, &["switch", "-c", "review/b"]);
    fs::write(b.join("x.txt"), "x\n").unwrap();
    w.commit(&b, "C1");
    fs::write(b.join("y.txt"), "y\n").unwrap();
    w.commit(&b, "C2");
    // main gets C2's tree first, then C1's: the newest on main pairs with
    // the older commit of the branch.
    fs::write(a.join("x.txt"), "x\n").unwrap();
    fs::write(a.join("y.txt"), "y\n").unwrap();
    w.commit(&a, "M2 as C2");
    w.ok(&a, &["land"]);
    fs::remove_file(a.join("y.txt")).unwrap();
    w.commit(&a, "M1 as C1");
    w.ok(&a, &["land"]);
    fs::remove_file(b.join("x.txt")).unwrap();
    w.commit(&b, "undo x");
    w.ok(&b, &["land", "--ref", "review/b"]);
    let err = exits(&merge(&w, &b, &[]), 5, "cannot be told");
    // The restack that names the held commit comes first.
    assert!(
        err.contains("leep restack --onto main --as review/b-2 --after ID\n"),
        "{err}"
    );
}

#[test]
fn an_edit_of_the_squashed_line_conflicts_and_is_not_stopped() {
    // B edits A's own line further (a1 to a1-fixed). Against the old base
    // that conflicts, which is loud and loses nothing, so the check lets it
    // through to the conflict.
    let w = world(false);
    let a = w.wc("a");
    let body: String = (1..=LINES).map(|i| format!("l{i}\n")).collect();
    fs::write(a.join("f.txt"), body).unwrap();
    w.commit(&a, "base");
    w.ok(&a, &["land"]);
    w.ok(&a, &["switch", "-c", "review/a"]);
    set_line(&a, 2, "a1");
    w.commit(&a, "A1");
    w.ok(&a, &["land", "--ref", "review/a"]);
    let b = w.wc("b");
    w.ok(&b, &["switch", "review/a"]);
    w.ok(&b, &["switch", "-c", "review/b"]);
    set_line(&b, 2, "a1-fixed");
    w.commit(&b, "B1");
    w.ok(&b, &["land", "--ref", "review/b"]);
    w.ok(&a, &["land", "--squash", "--ref", "main", "-m", "A squash"]);
    let out = merge(&w, &b, &[]);
    assert_eq!(out.status.code(), Some(5), "{}", stderr(&out));
    assert!(stdout(&out).contains("C f.txt"), "{}", stdout(&out));
    assert!(!stderr(&out).contains("already holds"), "{}", stderr(&out));
}

#[test]
fn a_mode_put_back_is_stopped_like_a_line() {
    use std::os::unix::fs::PermissionsExt;
    let chmod =
        |p: &Path, mode: u32| fs::set_permissions(p, fs::Permissions::from_mode(mode)).unwrap();
    let w = world(false);
    let a = w.wc("a");
    fs::write(a.join("m.sh"), "a\n").unwrap();
    w.commit(&a, "base");
    w.ok(&a, &["land"]);
    w.ok(&a, &["switch", "-c", "review/a"]);
    chmod(&a.join("m.sh"), 0o755);
    w.commit(&a, "A: m.sh executable");
    w.ok(&a, &["land", "--ref", "review/a"]);
    let b = w.wc("b");
    w.ok(&b, &["switch", "review/a"]);
    w.ok(&b, &["switch", "-c", "review/b"]);
    fs::write(b.join("m.sh"), "b\n").unwrap();
    chmod(&b.join("m.sh"), 0o644);
    w.commit(&b, "B: m.sh back to 644, new text");
    w.ok(&b, &["land", "--ref", "review/b"]);
    w.ok(&a, &["land", "--squash", "--ref", "main", "-m", "A squash"]);
    let err = exits(&merge(&w, &b, &[]), 5, "already holds review/b");
    assert!(err.contains(": m.sh."), "{err}");
    // Going on: the text is B's, the mode the squash's, so B's undo of the
    // mode is lost.
    assert_ok(&merge(&w, &b, &["--against-old-base"]), "merge anyway");
    assert_eq!(fs::read_to_string(b.join("m.sh")).unwrap(), "b\n");
    let mode = fs::metadata(b.join("m.sh")).unwrap().permissions().mode();
    assert_ne!(mode & 0o111, 0, "{mode:o}");
}

#[test]
fn a_branch_holding_merges_gets_no_list_that_looks_complete() {
    let (w, b) = stacked(Case::Same, false);
    // A side commit from the trunk before A, older than A's tip, merged
    // into B, which then undoes A's line.
    let squash = w.head(&b, "main");
    let p = w.head(&b, &format!("{squash}~1"));
    let side = w.wc("side");
    w.ok(&side, &["switch", "-c", "review/side", &p]);
    fs::write(side.join("s.txt"), "s\n").unwrap();
    w.commit(&side, "side");
    w.ok(&side, &["land", "--ref", "review/side"]);
    assert_ok(&merge_rev(&w, &b, "review/side"), "merge the side commit");
    let merged = w.head(&b, "@");
    set_line(&b, 2, "l2");
    w.commit(&b, "B2 undo a1");
    w.ok(&b, &["land", "--ref", "review/b"]);
    let err = exits(&merge(&w, &b, &[]), 5, "already holds review/b");
    assert!(err.contains("restack leaves out its merges ("), "{err}");
    assert!(err.contains(&merged[..12]), "{err}");
    assert!(
        err.contains("leep restack --onto main --as review/b-2\n"),
        "{err}"
    );
}

#[test]
fn the_printed_way_out_runs_in_sh_for_an_id_and_an_odd_name() {
    // Merging main by id: the new ref starts at the id, not at a name that
    // `leep switch` would not take.
    let (w, b) = stacked(Case::Undoes, false);
    let head = w.head(&b, "main");
    let err = exits(&merge_rev(&w, &b, &head), 5, "already holds review/b");
    assert!(
        err.contains(&format!("leep restack --onto {head} --as review/b-2\n")),
        "{err}"
    );
    assert_ok(&sh(&w, &b, &way_out(&err)), "the way out from an id");
    expect(&w, &b, "@", "l2", false, true);

    // A name with characters the shell reads, and BRANCH-2 taken.
    let name = "review/b&c;$x(y)";
    drop(w);
    let (w, b) = stacked_as(Case::Undoes, false, name);
    let taken = w.wc("taken");
    w.ok(&taken, &["switch", "-c", &format!("{name}-2"), "main"]);
    w.ok(&taken, &["land", "--ref", &format!("{name}-2")]);
    let err = exits(&merge(&w, &b, &[]), 5, "already holds review/b&c;$x(y)");
    assert!(
        err.contains("leep restack --onto main --as 'review/b&c;$x(y)-3'\n"),
        "{err}"
    );
    assert_ok(&sh(&w, &b, &way_out(&err)), "the way out for an odd name");
    expect(&w, &b, "@", "l2", false, true);
    let at = w.leep.json(&b, &["status"]);
    assert_eq!(at["target_ref"], format!("{name}-3"), "{at}");
}

#[test]
fn many_shared_paths_that_only_add_pass() {
    // 65 files A and B both edit, B on other lines only: every one is
    // compared, and nothing stops the merge.
    let w = world(false);
    let a = w.wc("a");
    let body: String = (1..=LINES).map(|i| format!("l{i}\n")).collect();
    for n in 0..65 {
        fs::write(a.join(format!("f{n}.txt")), &body).unwrap();
    }
    w.commit(&a, "base");
    w.ok(&a, &["land"]);
    w.ok(&a, &["switch", "-c", "review/a"]);
    for n in 0..65 {
        fs::write(a.join(format!("f{n}.txt")), body.replace("l2\n", "a1\n")).unwrap();
    }
    w.commit(&a, "A1");
    w.ok(&a, &["land", "--ref", "review/a"]);
    let b = w.wc("b");
    w.ok(&b, &["switch", "review/a"]);
    w.ok(&b, &["switch", "-c", "review/b"]);
    for n in 0..65 {
        let f = b.join(format!("f{n}.txt"));
        let t = fs::read_to_string(&f).unwrap();
        fs::write(&f, t + "more\n").unwrap();
    }
    w.commit(&b, "B1");
    w.ok(&b, &["land", "--ref", "review/b"]);
    w.ok(&a, &["land", "--squash", "--ref", "main", "-m", "A squash"]);
    assert_ok(&merge(&w, &b, &[]), "merge main");
    for n in [0, 64] {
        let t = fs::read_to_string(b.join(format!("f{n}.txt"))).unwrap();
        assert!(t.contains("a1\n") && t.ends_with("more\n"), "{t}");
    }
}

/// A branch that is A's tip, with nothing of its own, while main holds A's
/// squash and then reverts `revert` of it (`a.txt`, `f.txt` or both), on a
/// server that does not count squashes.
fn held_whole(revert: &[&str]) -> (World, PathBuf) {
    held_whole_on(false, revert)
}

/// [`held_whole`] on a server that counts squashes when `marker`.
fn held_whole_on(marker: bool, revert: &[&str]) -> (World, PathBuf) {
    let w = world(marker);
    let a = w.wc("a");
    let body: String = (1..=LINES).map(|i| format!("l{i}\n")).collect();
    fs::write(a.join("f.txt"), body).unwrap();
    w.commit(&a, "base");
    w.ok(&a, &["land"]);
    w.ok(&a, &["switch", "-c", "review/a"]);
    set_line(&a, 2, "a1");
    fs::write(a.join("a.txt"), "a\n").unwrap();
    w.commit(&a, "A1");
    w.ok(&a, &["land", "--ref", "review/a"]);
    w.ok(&a, &["land", "--squash", "--ref", "main", "-m", "A squash"]);
    let m = w.wc("m");
    w.ok(&m, &["switch", "main"]);
    if !revert.is_empty() {
        if revert.contains(&"f.txt") {
            set_line(&m, 2, "l2");
        }
        if revert.contains(&"a.txt") {
            fs::remove_file(m.join("a.txt")).unwrap();
        }
        w.commit(&m, "revert part of A");
        w.ok(&m, &["land"]);
    }
    let b = w.wc("b");
    w.ok(&b, &["switch", "review/a"]);
    (w, b)
}

#[test]
fn a_branch_main_holds_whole_stops_a_merge_that_would_undo_a_revert() {
    for revert in [&["a.txt", "f.txt"][..], &["a.txt"][..]] {
        let (w, b) = held_whole(revert);
        let err = exits(&merge(&w, &b, &[]), 5, "main already holds all of review/a");
        assert!(err.contains("nothing needs merging"), "{err}");
        assert!(err.contains(&format!(": {}.", revert.join(", "))), "{err}");
        assert!(!err.contains("leep cherry-pick"), "{err}");
        assert!(err.contains("leep switch -c review/a-2 main\n"), "{err}");
        assert_ok(&sh(&w, &b, &way_out(&err)), "the way out");
        assert_eq!(
            w.cat(&b, "@", "a.txt").is_some(),
            !revert.contains(&"a.txt")
        );
        // Going on brings A's files back on purpose.
        drop(w);
        let (w, b) = held_whole(revert);
        assert_ok(&merge(&w, &b, &["--against-old-base"]), "merge anyway");
        assert!(w.cat(&b, "@", "a.txt").is_some());
        // A squash of it again lands its files again, as asked.
        drop(w);
        let (w, b) = held_whole(revert);
        assert_ok(&squash(&w, &b, &[]), "squash again");
        assert!(w.cat(&b, "main", "a.txt").is_some());
    }
    // Without a revert there is nothing to lose: the merge goes on.
    let (w, b) = held_whole(&[]);
    assert_ok(&merge(&w, &b, &[]), "merge main");
    expect_a(&w, &b);
}

#[test]
fn a_counting_server_lands_a_branch_it_holds_whole_again_only_against_the_old_base() {
    // Main counts A's squash as holding A's tip, so the squash's merge base
    // is the tip, not the old base: the squash would start from before it.
    for revert in [&["a.txt"][..], &[][..]] {
        let (w, b) = held_whole_on(true, revert);
        if revert.is_empty() {
            // Main still has all of A's files: that is said first.
            let out = squash(&w, &b, &[]);
            assert_ok(&out, "squash");
            assert!(
                stdout(&out).contains("main already has review/a's files"),
                "{}",
                stdout(&out)
            );
        } else {
            let err = exits(&squash(&w, &b, &[]), 5, "main holds all of review/a as");
            assert!(err.contains("`leep merge main` first"), "{err}");
        }
        // Merging main merges from the tip it holds, so main's revert
        // stays, and then nothing is left to land.
        let main = w.head(&b, "main");
        assert_ok(&merge(&w, &b, &[]), "merge main");
        assert_eq!(w.cat(&b, "@", "a.txt").is_some(), revert.is_empty());
        w.ok(&b, &["land", "--ref", "review/a"]);
        exits(&squash(&w, &b, &[]), 6, "nothing to land");
        assert_eq!(w.head(&b, "main"), main);
        // Landing it again on purpose goes from the old base.
        drop(w);
        let (w, b) = held_whole_on(true, revert);
        assert_ok(&squash(&w, &b, &["--against-old-base"]), "squash again");
        assert!(w.cat(&b, "main", "a.txt").is_some());
        assert_eq!(lines(&w.cat(&b, "main", "f.txt").unwrap())[1], "a1");
    }
}

fn expect_a(w: &World, b: &Path) {
    let f = w.cat(b, "@", "f.txt").unwrap();
    assert_eq!(lines(&f)[1], "a1", "{f}");
    assert!(w.cat(b, "@", "a.txt").is_some());
}

#[test]
fn a_file_on_one_side_and_a_folder_on_the_other_is_not_lost_in_silence() {
    // A adds the file `d`; B, on A's tip, turns it into a folder `d/x`.
    let w = world(false);
    let a = w.wc("a");
    fs::write(a.join("f.txt"), "f\n").unwrap();
    w.commit(&a, "base");
    w.ok(&a, &["land"]);
    w.ok(&a, &["switch", "-c", "review/a"]);
    fs::write(a.join("d"), "d\n").unwrap();
    w.commit(&a, "A: file d");
    w.ok(&a, &["land", "--ref", "review/a"]);
    let b = w.wc("b");
    w.ok(&b, &["switch", "review/a"]);
    w.ok(&b, &["switch", "-c", "review/b"]);
    fs::remove_file(b.join("d")).unwrap();
    fs::create_dir(b.join("d")).unwrap();
    fs::write(b.join("d/x"), "x\n").unwrap();
    w.commit(&b, "B: d is a folder");
    w.ok(&b, &["land", "--ref", "review/b"]);
    w.ok(&a, &["land", "--squash", "--ref", "main", "-m", "A squash"]);
    // Against the old base the file `d` would come back beside `d/x`: the
    // look sees B's removal of `d` lost and stops, naming it.
    let err = exits(&merge(&w, &b, &[]), 5, "already holds review/b");
    assert!(err.contains(": d."), "{err}");
    // Going on, the server does not merge a file and a folder of one name
    // in silence either.
    let out = merge(&w, &b, &["--against-old-base"]);
    assert_eq!(
        out.status.code(),
        Some(5),
        "{}\n{}",
        stdout(&out),
        stderr(&out)
    );
}

/// Random small histories: a squashed branch A, a branch B stacked on it
/// that edits and undoes, and sometimes more commits on A after B started.
/// When `leep merge` lets the merge through without a conflict, its files
/// must be those of B's own commits cherry-picked onto the target; a case
/// that loses a change without a conflict must have been stopped, except
/// where no tree of B equals the squash's (A moved on after B started),
/// which the client cannot see: those are counted and named.
#[test]
fn random_stacks_lose_nothing_the_check_could_see() {
    let cases: u64 = std::env::var("LEEP_E2E_STACKED_CASES")
        .ok()
        .and_then(|v| v.parse().ok())
        .unwrap_or(16);
    let w = world(false);
    let root = w.wc("root");
    let body: String = (1..=LINES).map(|i| format!("l{i}\n")).collect();
    fs::write(root.join("f.txt"), body).unwrap();
    w.commit(&root, "base");
    w.ok(&root, &["land"]);
    let (mut passed, mut stopped, mut conflicts, mut restacks) = (0, 0, 0, 0);
    let (mut unseen, mut unjudged) = (Vec::new(), Vec::new());
    let mut stops = StopStats::default();
    // `LEEP_E2E_STACKED_SEED` runs that one seed, to look at a failure.
    let seeds: Vec<u64> = match std::env::var("LEEP_E2E_STACKED_SEED") {
        Ok(v) => vec![v.parse().expect("a seed number")],
        Err(_) => (0..cases).collect(),
    };
    for seed in seeds {
        let mut rng = Rng(seed * 7919 + 17);
        let t = format!("t{seed}");
        let (a, b, check) = (
            w.wc(&format!("a{seed}")),
            w.wc(&format!("b{seed}")),
            w.wc(&format!("c{seed}")),
        );
        w.ok(&a, &["switch", "main"]);
        w.ok(&a, &["switch", "-c", &t]);
        w.ok(&a, &["land", "--ref", &t]);
        w.ok(&a, &["switch", "-c", &format!("ra{seed}")]);
        let ra = format!("ra{seed}");
        for k in 0..1 + rng.below(2) {
            edit(&a, &mut rng, &format!("a{k}"));
            w.commit(&a, &format!("A{k}"));
        }
        w.ok(&a, &["land", "--ref", &ra]);
        // The lower ref's commit B starts on: what `--after` names when
        // main shows nothing of it.
        let held = w.head(&a, "@");
        let rb = format!("rb{seed}");
        w.ok(&b, &["switch", &ra]);
        w.ok(&b, &["switch", "-c", &rb]);
        let mut own = Vec::new();
        for k in 0..1 + rng.below(3) {
            if rng.below(2) == 0 {
                undo(&b, &mut rng);
            } else {
                edit(&b, &mut rng, &format!("b{k}"));
            }
            let out = w.run(&b, &["commit", "-m", &format!("B{k}")]);
            if out.status.success() {
                own.push(w.head(&b, "@"));
            }
        }
        w.ok(&b, &["land", "--ref", &rb]);
        let moved_on = rng.below(3) == 0;
        if moved_on {
            edit(&a, &mut rng, "a9");
            w.commit(&a, "A more");
            w.ok(&a, &["land", "--ref", &ra]);
        }
        w.ok(&a, &["land", "--squash", "--ref", &t, "-m", "A squash"]);

        // What B's own commits make on the target.
        w.ok(&check, &["switch", &t]);
        w.ok(&check, &["switch", "-c", &format!("rc{seed}")]);
        let mut picked = true;
        for id in &own {
            if !w.run(&check, &["cherry-pick", id]).status.success() {
                picked = false;
                break;
            }
        }
        restacks += restack_matches_the_picks(
            &w, seed, &rb, &t, &held, moved_on, &own, picked, &check, &mut stops,
        );
        let out = w.run(&b, &["merge", &t]);
        let err = stderr(&out);
        match out.status.code() {
            Some(0) => {
                passed += 1;
                if picked && files(&b) != files(&check) {
                    assert!(
                        moved_on,
                        "seed {seed}: a merge lost a change and was not stopped\n{err}\n\
                         merged: {:?}\npicked: {:?}",
                        files(&b),
                        files(&check)
                    );
                    unseen.push(seed);
                }
            }
            Some(5) if err.contains("already holds") || err.contains("cannot be told") => {
                stopped += 1;
                if !picked {
                    // B's own commits do not apply cleanly either: nothing
                    // to hold the stop to.
                    unjudged.push(seed);
                    continue;
                }
                // A stop must be for something: going on loses a change,
                // or, where going on conflicts, a path the stop named comes
                // out clean and wrong.
                let anyway = w.run(&b, &["merge", &t, "--against-old-base"]);
                match anyway.status.code() {
                    Some(0) => assert_ne!(
                        files(&b),
                        files(&check),
                        "seed {seed}: stopped, but going on loses nothing\n{err}"
                    ),
                    Some(5) => {
                        let named = named_paths(&err);
                        if named.is_empty() {
                            unjudged.push(seed);
                            continue;
                        }
                        let read = |wc: &Path, p: &str| fs::read_to_string(wc.join(p)).ok();
                        assert!(
                            named.iter().any(|p| {
                                let got = read(&b, p);
                                !got.as_deref().is_some_and(|t| t.contains("<<<<<<<"))
                                    && got != read(&check, p)
                            }),
                            "seed {seed}: stopped, going on conflicts, and no named path \
                             is lost\n{err}"
                        );
                    }
                    other => panic!("seed {seed}: going on exited {other:?}"),
                }
            }
            Some(5) => conflicts += 1,
            other => panic!("seed {seed}: merge exited {other:?}\n{err}"),
        }
    }
    eprintln!(
        "random stacks: {cases} cases, {passed} merged, {stopped} stopped (each held to a \
         loss, except {} where B's own commits did not apply or no path was named: \
         {unjudged:?}), {conflicts} conflicted; lost without a conflict where no tree was \
         equal: {} {unseen:?}; restacked as the picks give: {restacks}; at the restack's \
         stops: {stops:?}",
        unjudged.len(),
        unseen.len()
    );
    assert!(
        passed > 0 && stopped > 0,
        "the seeds must give a merge and a stop"
    );
}

/// `leep restack` of `rb` onto `t`, in a copy of its own: it must make what
/// cherry-picking B's own commits makes (`check`), or stop on a conflict
/// where those picks conflict, and then `--abort` must put B back. Where
/// main shows nothing of the lower ref (`moved_on`), `--after` names the
/// commit B started on. 1 when it restacked.
#[allow(clippy::too_many_arguments)]
fn restack_matches_the_picks(
    w: &World,
    seed: u64,
    rb: &str,
    t: &str,
    held: &str,
    moved_on: bool,
    own: &[String],
    picked: bool,
    check: &Path,
    stats: &mut StopStats,
) -> u32 {
    let r = w.wc(&format!("r{seed}"));
    w.ok(&r, &["switch", rb]);
    let before = files(&r);
    let name = format!("rs{seed}");
    let mut args = vec!["restack", "--onto", t, "--as", &name];
    if moved_on {
        args.extend(["--after", held]);
    }
    let out = w.run(&r, &args);
    let err = stderr(&out);
    match out.status.code() {
        Some(0) => {
            assert!(
                picked,
                "seed {seed}: restacked where the picks conflict
{err}"
            );
            assert_eq!(
                files(&r),
                files(check),
                "seed {seed}: restack and picks differ
{err}"
            );
            assert_eq!(w.head(&r, rb), w.head(check, rb), "seed {seed}: {rb} moved");
            1
        }
        Some(5) => {
            assert!(
                !picked,
                "seed {seed}: a restack stopped where the picks apply
{err}"
            );
            stopped_restack_keeps_every_byte(w, seed, 0, &r, rb, &name, &before, stats);
            // Each stop again, in folders of its own, with other choices.
            for round in 1..STOP_ROUNDS {
                let r = w.wc(&format!("r{seed}-{round}"));
                w.ok(&r, &["switch", rb]);
                let name = format!("rs{seed}-{round}");
                let mut again = args.clone();
                again[4] = &name;
                let out = w.run(&r, &again);
                assert_eq!(out.status.code(), Some(5), "seed {seed}: {}", stderr(&out));
                stopped_restack_keeps_every_byte(w, seed, round, &r, rb, &name, &before, stats);
            }
            0
        }
        // B's commits cancel out (a tree of B equals the squash's after
        // them, or there are none): the picks change nothing either.
        Some(6) => {
            let diff = w.leep.json(check, &["diff", t, "@"]);
            assert!(
                own.is_empty() || diff["entries"].as_array().is_some_and(|e| e.is_empty()),
                "seed {seed}: nothing restacked, but the picks change {diff}\n{err}"
            );
            0
        }
        other => panic!("seed {seed}: restack exited {other:?}\n{err}"),
    }
}

/// What the user did at the random restacks' stops, for the summary.
#[derive(Debug, Default)]
struct StopStats {
    stops: u32,
    by_hand: u32,
    kills_tried: u32,
    kills: u32,
    abort_kills_tried: u32,
    abort_kills: u32,
    continues_refused: u32,
    aborts_refused: u32,
    aborted: u32,
    restacked: u32,
}

/// Where `--abort` is killed.
const ABORT_POINTS: &[&str] = &[
    "abort-saved",
    "abort-removed",
    "abort-materialize:f.txt",
    "abort-materialize:x.txt",
    "abort-materialized",
];

/// How many times each random stop is acted on, each in a folder of its own.
const STOP_ROUNDS: u64 = 10;

/// Where `--continue` is killed: every pause point, and each file's write.
const KILL_POINTS: &[&str] = &[
    "copying",
    "copied",
    "journal",
    "created",
    "stop-journal",
    "stop-moved",
    "stop-moving:f.txt",
    "stop-moving:x.txt",
    "stop-writing:f.txt",
    "stop-writing:x.txt",
];

/// A restack stopped in `r`. Act there as a user might, at random: new
/// files, lines added to `f.txt` and `x.txt` (which the copy's base may
/// lack while B has it), commits by hand; `--continue`, killed at a random
/// point a third of the time, or `--abort`. A refusal is answered as the
/// user would: resolve and commit by hand, or move the files out. At the
/// end every line the user wrote must be in the folder, in a commit the
/// output named (or the new ref holds), in a file the user moved out, or
/// in a file `--abort` said it discarded.
#[allow(clippy::too_many_arguments)]
fn stopped_restack_keeps_every_byte(
    w: &World,
    seed: u64,
    round: u64,
    r: &Path,
    rb: &str,
    name: &str,
    before: &[(String, String)],
    st: &mut StopStats,
) {
    st.stops += 1;
    let mut rng = Rng(seed * 104_729 + round * 7_727 + 3);
    let tip = w.head(r, rb);
    // Each line the user wrote and its file; the lines moved out; the
    // commits made, by hand or by --continue, with the lines they hold.
    let mut wrote: Vec<(String, String)> = Vec::new();
    let mut held: HashSet<String> = HashSet::new();
    let mut commits: Vec<(String, Vec<String>)> = Vec::new();
    let mut at_stop = true;
    // Killed inside --abort: the way on is --abort again.
    let mut must_abort = false;
    let mut step = 0;
    let end = loop {
        step += 1;
        assert!(step < 16, "seed {seed}: the restack never ended");
        if at_stop {
            for k in 0..rng.below(4) {
                let line = format!("user-{seed}-{round}-{step}-{k}");
                let file = match rng.below(4) {
                    0 => format!("u{step}{k}.txt"),
                    1 => "f.txt".to_string(),
                    2 => "x.txt".to_string(),
                    _ => {
                        if commit_by_hand(w, r, &wrote, &mut commits) {
                            st.by_hand += 1;
                        }
                        continue;
                    }
                };
                let mut f = fs::OpenOptions::new()
                    .create(true)
                    .append(true)
                    .open(r.join(&file))
                    .unwrap();
                writeln!(f, "{line}").unwrap();
                wrote.push((file, line));
            }
        }
        if must_abort || step >= 8 || rng.below(3) == 0 {
            let seen = files(r);
            // A third of the time killed at a point inside the abort.
            let point = (step < 8 && rng.below(3) == 0)
                .then(|| ABORT_POINTS[rng.below(ABORT_POINTS.len() as u64) as usize]);
            st.abort_kills_tried += u32::from(point.is_some());
            let (code, out, err) = run_killed_at(w, r, &["--json", "restack", "--abort"], point);
            if code.is_none() {
                st.abort_kills += 1;
                // Half way back: --continue refuses, and so does a commit.
                let out = w.run(r, &["restack", "--continue"]);
                assert_eq!(out.status.code(), Some(1), "seed {seed}: {}", stderr(&out));
                assert!(stderr(&out).contains("restack --abort"), "seed {seed}");
                at_stop = false;
                must_abort = true;
                continue;
            }
            match code {
                Some(0) => break Ok(serde_json::from_str::<serde_json::Value>(&out).unwrap()),
                Some(1) => {
                    st.aborts_refused += 1;
                    assert_eq!(files(r), seen, "seed {seed}: a refused --abort wrote");
                    move_out(w, r, &wrote, &mut held);
                    at_stop = false;
                    continue;
                }
                other => panic!("seed {seed}: --abort exited {other:?}\n{err}"),
            }
        }
        // Half the time a point every run reaches, as it ends or stops
        // again; else any point, which this run may never reach.
        let point = match rng.below(4) {
            0 | 1 => None,
            2 => Some(KILL_POINTS[1 + rng.below(5) as usize]),
            _ => Some(KILL_POINTS[rng.below(KILL_POINTS.len() as u64) as usize]),
        };
        if at_stop && rng.below(3) != 0 {
            resolve_all(w, r);
        }
        st.kills_tried += u32::from(point.is_some());
        let present = lines_in(r, &wrote);
        let (code, out, err) = run_killed_at(w, r, &["restack", "--continue"], point);
        let said = format!("{out}{err}");
        for l in said.lines() {
            if let Some(rest) = l.strip_prefix("committed ") {
                if rest.contains("(the resolution of ") {
                    let id = rest.split_whitespace().next().unwrap().to_string();
                    commits.push((id, present.clone()));
                }
            }
        }
        match code {
            None => {
                st.kills += 1;
                at_stop = false;
            }
            Some(0) => break Err(true),
            // Every commit came out empty: back on B, as after --abort.
            Some(6) => break Err(false),
            Some(5) => at_stop = true,
            Some(1) => {
                st.continues_refused += 1;
                at_stop = true;
                if rng.below(2) == 0 {
                    if commit_by_hand(w, r, &wrote, &mut commits) {
                        st.by_hand += 1;
                    }
                } else {
                    move_out(w, r, &wrote, &mut held);
                }
            }
            other => panic!("seed {seed}: --continue exited {other:?}\n{said}"),
        }
    };
    let now = files(r);
    let (named, discarded): (Vec<String>, Vec<String>) = match &end {
        Ok(doc) => {
            st.aborted += 1;
            let ids = |k: &str| -> Vec<String> {
                doc[k]
                    .as_array()
                    .map(|a| {
                        a.iter()
                            .filter_map(|v| v.as_str().map(String::from))
                            .collect()
                    })
                    .unwrap_or_default()
            };
            assert_eq!(w.head(r, "@"), tip, "seed {seed}: not back on B's tip");
            assert_eq!(w.target(r), rb);
            // B's files are back, but for the user's own lines in a file
            // going back left alone, which stay.
            let mine: HashSet<&str> = wrote.iter().map(|(_, l)| l.as_str()).collect();
            for (p, c) in before {
                let back = now.iter().find(|(q, _)| q == p).map(|(_, d)| {
                    d.lines()
                        .filter(|l| !mine.contains(l))
                        .map(|l| format!("{l}\n"))
                        .collect::<String>()
                });
                assert_eq!(
                    back.as_deref(),
                    Some(c.as_str()),
                    "seed {seed}: --abort did not put {p} back"
                );
            }
            let made = !doc["made"].is_null();
            assert_eq!(
                w.run(r, &["log", "-n", "1", name]).status.success(),
                made,
                "seed {seed}: {doc}"
            );
            (ids("kept"), ids("discarded_paths"))
        }
        Err(false) => {
            st.aborted += 1;
            assert_eq!(w.head(r, "@"), tip, "seed {seed}: not back on B's tip");
            assert_eq!(w.target(r), rb);
            (Vec::new(), Vec::new())
        }
        Err(true) => {
            st.restacked += 1;
            assert_eq!(w.target(r), name);
            assert_eq!(w.head(r, name), w.head(r, "@"));
            assert_eq!(w.head(r, rb), tip, "seed {seed}: {rb} moved");
            let log = w.leep.json(r, &["log", "-n", "1000", name]);
            let ids = log["entries"]
                .as_array()
                .unwrap()
                .iter()
                .map(|e| e["id"].as_str().unwrap().to_string())
                .collect();
            (ids, Vec::new())
        }
    };
    for (file, line) in &wrote {
        let kept = held.contains(line)
            || now.iter().any(|(_, c)| c.lines().any(|l| l == line))
            || discarded.contains(file)
            || commits.iter().any(|(id, lines)| {
                lines.contains(line) && named.iter().any(|n| n.starts_with(id.as_str()))
            });
        assert!(
            kept,
            "seed {seed}: the user's line {line} in {file} is lost: not in the folder, in a \
             commit named, moved out or discarded as said ({end:?})"
        );
    }
}

/// Run leep, and SIGKILL it when it pauses at `point`: its exit code (none
/// when killed), and what it printed on stdout and on stderr.
fn run_killed_at(
    w: &World,
    wc: &Path,
    args: &[&str],
    point: Option<&str>,
) -> (Option<i32>, String, String) {
    let mut cmd = w.leep.cmd(wc);
    cmd.args(args).stdout(Stdio::piped()).stderr(Stdio::piped());
    if let Some(p) = point {
        cmd.env("LEEP_DEBUG_RESTACK_PAUSE", p);
    }
    let mut child = cmd.spawn_locked().unwrap();
    let mut out = child.stdout.take().unwrap();
    let reader = std::thread::spawn(move || {
        let mut s = String::new();
        out.read_to_string(&mut s).ok();
        s
    });
    let mut said = String::new();
    let mut killed = false;
    for l in std::io::BufReader::new(child.stderr.take().unwrap())
        .lines()
        .map_while(Result::ok)
    {
        if point.is_some_and(|p| l.contains(&format!("leep-restack: paused at {p}"))) {
            child.kill().unwrap();
            killed = true;
            break;
        }
        said.push_str(&l);
        said.push('\n');
    }
    let status = child.wait().unwrap();
    let out = reader.join().unwrap();
    ((!killed).then(|| status.code()).flatten(), out, said)
}

/// The user's lines in the folder now.
fn lines_in(r: &Path, wrote: &[(String, String)]) -> Vec<String> {
    let now = files(r);
    wrote
        .iter()
        .filter(|(_, l)| now.iter().any(|(_, c)| c.lines().any(|x| x == l)))
        .map(|(_, l)| l.clone())
        .collect()
}

/// Resolve every conflict by dropping the marker lines, and commit all.
fn commit_by_hand(
    w: &World,
    r: &Path,
    wrote: &[(String, String)],
    commits: &mut Vec<(String, Vec<String>)>,
) -> bool {
    resolve_all(w, r);
    let present = lines_in(r, wrote);
    if !w.run(r, &["commit", "-m", "by hand"]).status.success() {
        return false;
    }
    commits.push((w.head(r, "@"), present));
    true
}

/// Resolve every conflict by dropping the marker lines.
fn resolve_all(w: &World, r: &Path) {
    for (p, c) in files(r) {
        if c.contains("<<<<<<<") {
            let kept: String = c
                .lines()
                .filter(|l| {
                    !["<<<<<<<", "=======", ">>>>>>>", "|||||||"]
                        .iter()
                        .any(|m| l.starts_with(m))
                })
                .map(|l| format!("{l}\n"))
                .collect();
            fs::write(r.join(&p), kept).unwrap();
            let _ = w.run(r, &["resolve", &p]);
        }
    }
}

/// Take every file holding a line of the user's out of the folder, as the
/// user would to get past a refusal, and put back what the base has there.
fn move_out(w: &World, r: &Path, wrote: &[(String, String)], held: &mut HashSet<String>) {
    // From the state, as status refuses while an abort is part way.
    let state: serde_json::Value =
        serde_json::from_slice(&fs::read(r.join(".leep/state.json")).unwrap()).unwrap();
    let base = state["base"].as_str().map(String::from);
    for (p, c) in files(r) {
        let mine: Vec<&String> = wrote
            .iter()
            .map(|(_, l)| l)
            .filter(|l| c.lines().any(|x| x == l.as_str()))
            .collect();
        if mine.is_empty() {
            continue;
        }
        held.extend(mine.into_iter().cloned());
        let out = base
            .as_deref()
            .map(|b| w.run(r, &["cat", b, &p]))
            .filter(|o| o.status.success());
        match out {
            Some(o) => fs::write(r.join(&p), &o.stdout).unwrap(),
            None => fs::remove_file(r.join(&p)).unwrap(),
        }
    }
}

/// The paths a stop names as lost: after "changed since in N paths: ".
fn named_paths(err: &str) -> Vec<String> {
    let Some(at) = err.find("changed since in ") else {
        return Vec::new();
    };
    let rest = &err[at..];
    let Some(colon) = rest.find(": ") else {
        return Vec::new();
    };
    let list = &rest[colon + 2..];
    let end = list.find(['.', ';']).map_or(list.len(), |e| {
        // A path may hold a dot: the list ends at ". " or "; ".
        list.find(". ").or_else(|| list.find("; ")).unwrap_or(e)
    });
    list[..end]
        .split(" and ")
        .next()
        .unwrap_or_default()
        .split(", ")
        .map(str::to_string)
        .collect()
}

/// `f.txt` and every other file of the working copy, by name.
fn files(wc: &Path) -> Vec<(String, String)> {
    let mut out: Vec<(String, String)> = fs::read_dir(wc)
        .unwrap()
        .filter_map(|e| e.ok())
        .filter(|e| e.file_type().is_ok_and(|t| t.is_file()))
        .map(|e| {
            (
                e.file_name().to_string_lossy().into_owned(),
                fs::read_to_string(e.path()).unwrap_or_default(),
            )
        })
        .collect();
    out.sort();
    out
}

/// Change one line of `f.txt`, or add or change `x.txt`.
fn edit(wc: &Path, rng: &mut Rng, tag: &str) {
    if rng.below(4) == 0 {
        fs::write(wc.join("x.txt"), format!("{tag}\n")).unwrap();
    } else {
        let n = 1 + rng.below(LINES as u64) as usize;
        set_line(wc, n, &format!("{tag}-{n}"));
    }
}

/// Put one line of `f.txt` back as the trunk has it, or remove `x.txt`.
fn undo(wc: &Path, rng: &mut Rng) {
    if rng.below(4) == 0 && wc.join("x.txt").exists() {
        fs::remove_file(wc.join("x.txt")).unwrap();
    } else {
        let n = 1 + rng.below(LINES as u64) as usize;
        set_line(wc, n, &format!("l{n}"));
    }
}

struct Rng(u64);

impl Rng {
    fn below(&mut self, n: u64) -> u64 {
        self.0 ^= self.0 << 13;
        self.0 ^= self.0 >> 7;
        self.0 ^= self.0 << 17;
        self.0 % n
    }
}

/// `main` reverts A's squash with `leep revert`; returns the squash and the
/// revert.
fn revert_squash(w: &World) -> (String, String) {
    let m = w.wc("m");
    w.ok(&m, &["switch", "main"]);
    let squash_id = w.head(&m, "main");
    w.ok(&m, &["revert", &squash_id]);
    w.ok(&m, &["land"]);
    (squash_id, w.head(&m, "main"))
}

#[test]
fn a_merge_names_a_counted_squash_that_main_reverted() {
    let (w, b) = stacked(Case::Same, true);
    let (squash_id, revert) = revert_squash(&w);
    let out = merge(&w, &b, &[]);
    assert_ok(&out, "merge main");
    let err = stderr(&out);
    let short = |id: &str| id[..12].to_string();
    assert!(
        err.contains(&format!(
            "main reverted a squash this merge counted, {} (A squash), with {}",
            short(&squash_id),
            short(&revert)
        )),
        "{err}"
    );
    assert!(
        err.contains("so the merged files do not hold the changes that squash landed"),
        "{err}"
    );
    assert!(
        err.contains(&format!(
            "`leep revert {revert}` brings them back if they are wanted here"
        )),
        "{err}"
    );
    // The merged files lack A; the printed command puts it back.
    expect(&w, &b, "@", "l2", false, false);
    assert_ok(&w.run(&b, &["revert", &revert]), "revert the revert");
    expect(&w, &b, "@", "a1", true, false);

    drop(w);
    let (w, b) = stacked(Case::Same, true);
    let (squash_id, revert) = revert_squash(&w);
    let out = merge(&w, &b, &["--json"]);
    assert_ok(&out, "merge main --json");
    let v: serde_json::Value = serde_json::from_str(&stdout(&out)).unwrap();
    assert_eq!(
        v["reverted_squash"],
        serde_json::json!({ "squash": squash_id, "revert": revert }),
        "{v}"
    );

    // Without the marker no squash is counted, and none is named. The
    // client's equal-tree look stops this merge; past it, nothing is said.
    drop(w);
    let (w, b) = stacked(Case::Same, false);
    revert_squash(&w);
    let out = merge(&w, &b, &["--against-old-base"]);
    assert_ok(&out, "merge main, plain");
    assert!(
        !stderr(&out).contains("reverted a squash"),
        "{}",
        stderr(&out)
    );
}

#[test]
fn a_merge_that_counted_no_reverted_squash_says_nothing_of_one() {
    let (w, b) = stacked(Case::Same, true);
    let out = merge(&w, &b, &[]);
    assert_ok(&out, "merge main");
    let err = stderr(&out);
    assert!(!err.contains("note:"), "{err}");

    drop(w);
    let (w, b) = stacked(Case::Same, true);
    let out = w.run(&b, &["--json", "merge", "main"]);
    assert_ok(&out, "merge main --json");
    let v: serde_json::Value = serde_json::from_str(&stdout(&out)).unwrap();
    assert!(v.get("reverted_squash").is_none(), "{v}");
}

#[test]
fn a_conflicted_merge_says_when_the_server_counts_no_squash() {
    let (w, b) = stacked(Case::MoreOnA, false);
    let out = merge(&w, &b, &[]);
    assert_eq!(out.status.code(), Some(5), "{}", stderr(&out));
    let line = "merges do not count what squashes hold yet";
    assert!(stderr(&out).contains(line), "{}", stderr(&out));
    w.ok(&b, &["merge", "--abort"]);
    let out = w.run(&b, &["--json", "merge", "main"]);
    let v: serde_json::Value = serde_json::from_str(&stdout(&out)).unwrap();
    assert_eq!(v["squashes_counted"], false, "{v}");

    // A clean merge on such a server says nothing of it.
    drop(w);
    let (w, b) = stacked(Case::Same, false);
    let out = merge(&w, &b, &[]);
    assert_ok(&out, "merge main, plain");
    assert!(!stderr(&out).contains(line), "{}", stderr(&out));
}

/// After A's squash, A gets "A2 after", adding `a2.txt`, landed on
/// review/a. A file of its own, so merges of it never conflict with B.
fn more_on_a(w: &World) -> String {
    let a = w.wc("a");
    w.ok(&a, &["switch", "review/a"]);
    fs::write(
        a.join("a2.txt"),
        "a2
",
    )
    .unwrap();
    let id = w.commit(&a, "A2 after");
    w.ok(&a, &["land", "--ref", "review/a"]);
    id
}

/// The changesets `land --squash --json` names for `review/a`.
fn named_of_a(w: &World, wc: &Path) -> (serde_json::Value, String) {
    let out = w.run(
        wc,
        &[
            "--json", "land", "--squash", "--ref", "main", "-m", "squash",
        ],
    );
    assert_ok(&out, "land --squash --json");
    let v: serde_json::Value = serde_json::from_str(&stdout(&out)).unwrap();
    (v, stderr(&out))
}

#[test]
fn a_squash_names_what_the_lower_ref_got_after_it_landed() {
    for json in [false, true] {
        let (w, b) = stacked(Case::Same, true);
        let a1 = w.head(&b, "review/a");
        let a2 = more_on_a(&w);
        w.ok(&b, &["merge", "review/a"]);
        assert_ok(&merge(&w, &b, &[]), "merge main");
        w.ok(&b, &["land", "--ref", "review/b"]);
        if json {
            let (v, _) = named_of_a(&w, &b);
            assert_eq!(
                v["other_refs"],
                serde_json::json!([{ "ref": "review/a", "changesets": [a2] }]),
                "{v}"
            );
            assert!(v.get("other_refs_checked").is_none(), "{v}");
        } else {
            let out = squash(&w, &b, &[]);
            assert_ok(&out, "land --squash");
            let err = stderr(&out);
            assert!(
                err.contains(
                    "note: this squash lands 1 changeset of review/a that main does not hold:"
                ),
                "{err}"
            );
            assert!(err.contains(&format!("  {}  A2 after", &a2[..12])), "{err}");
            // A1 landed as A's squash: it is not named.
            assert!(!err.contains(&a1[..12]), "{err}");
        }
        expect(&w, &b, "main", "a1", true, false);
    }
}

#[test]
fn a_squash_names_the_part_of_the_lower_ref_that_did_not_land() {
    let (w, _b) = stacked(Case::Same, true);
    let a2 = more_on_a(&w);
    // C starts on review/a after only A1 landed.
    let c = w.wc("c");
    w.ok(&c, &["switch", "review/a"]);
    w.ok(&c, &["switch", "-c", "review/c"]);
    fs::write(c.join("c.txt"), "c\n").unwrap();
    w.commit(&c, "C1");
    w.ok(&c, &["land", "--ref", "review/c"]);
    assert_ok(&merge(&w, &c, &[]), "merge main");
    w.ok(&c, &["land", "--ref", "review/c"]);
    let (v, _) = named_of_a(&w, &c);
    assert_eq!(
        v["other_refs"],
        serde_json::json!([{ "ref": "review/a", "changesets": [a2] }]),
        "{v}"
    );
}

#[test]
fn a_squash_on_a_server_that_counts_no_squash_names_no_other_ref() {
    let (w, b) = stacked(Case::Same, false);
    more_on_a(&w);
    w.ok(&b, &["merge", "review/a"]);
    assert_ok(&merge(&w, &b, &[]), "merge main");
    w.ok(&b, &["land", "--ref", "review/b"]);
    let (v, err) = named_of_a(&w, &b);
    assert!(v.get("other_refs").is_none(), "{v}");
    assert!(v.get("other_refs_checked").is_none(), "{v}");
    assert!(!err.contains("note: this squash lands"), "{err}");
    assert!(!err.contains("other review refs"), "{err}");
}

#[test]
fn a_branch_that_undid_the_squashed_work_itself_is_told_only_what_its_files_lack() {
    let (w, b) = stacked(Case::Same, true);
    // B undoes A1 on its own before main reverts A's squash.
    let a1 = w.head(&b, "review/a");
    w.ok(&b, &["revert", &a1]);
    w.ok(&b, &["land", "--ref", "review/b"]);
    let (_, revert) = revert_squash(&w);
    let out = merge(&w, &b, &[]);
    assert_ok(&out, "merge main");
    let err = stderr(&out);
    // True whoever undid it: the merged files lack A's changes.
    assert!(
        err.contains("so the merged files do not hold the changes that squash landed"),
        "{err}"
    );
    assert!(!err.contains("took"), "{err}");
    assert!(err.contains(&format!("`leep revert {revert}`")), "{err}");
    expect(&w, &b, "@", "l2", false, false);
}

#[test]
fn a_conflicted_merge_says_the_revert_command_waits_for_the_commit() {
    let (w, b) = stacked(Case::Same, true);
    let (_, revert) = revert_squash(&w);
    // main also adds its own b.txt, which conflicts with B's.
    let m = w.wc("m");
    fs::write(m.join("b.txt"), "m\n").unwrap();
    w.commit(&m, "main's b.txt");
    w.ok(&m, &["land"]);
    let out = merge(&w, &b, &[]);
    assert_eq!(out.status.code(), Some(5), "{}", stderr(&out));
    let err = stderr(&out);
    assert!(
        err.contains("so the merge's result will not hold the changes that squash landed"),
        "{err}"
    );
    assert!(
        err.contains(&format!(
            "once `leep commit` has finished the merge, `leep revert {revert}` brings them back"
        )),
        "{err}"
    );
    // As said: the revert waits for the merge's commit, then works.
    assert!(!w.run(&b, &["revert", &revert]).status.success());
    w.ok(&b, &["resolve", "--ours", "b.txt"]);
    w.ok(&b, &["commit", "-m", "merge main"]);
    expect(&w, &b, "@", "l2", false, false);
    assert_ok(&w.run(&b, &["revert", &revert]), "revert after the commit");
    expect(&w, &b, "@", "a1", true, false);
}

/// Three levels on a counting server: C on B on A. A lands as a squash, B
/// is restacked onto it and lands as a squash of its copies, and C, which
/// deleted B's `b.txt`, merges main. The squash rows know A's squash, not
/// B's copies, so the server merges C against A's tip, and `b.txt` would
/// come back in silence; the equal tree of B's squash stops it.
#[test]
fn a_ref_on_a_restacked_ref_stops_a_merge_on_a_counting_server() {
    let three = || {
        let (w, b) = stacked(Case::Same, true);
        let c = w.wc("c");
        w.ok(&c, &["switch", "review/b"]);
        w.ok(&c, &["switch", "-c", "review/c"]);
        set_line(&c, 3, "c3");
        fs::remove_file(c.join("b.txt")).unwrap();
        fs::write(c.join("c.txt"), "c\n").unwrap();
        w.commit(&c, "C1 drop b.txt");
        w.ok(&c, &["land", "--ref", "review/c"]);
        w.ok(&b, &["restack"]);
        assert_eq!(w.target(&b), "review/b-2");
        w.ok(
            &b,
            &["land", "--squash", "--exact", "--ref", "main", "-m", "B"],
        );
        (w, c)
    };
    let (w, c) = three();
    let before = w.head(&c, "@");
    let err = exits(&merge(&w, &c, &[]), 5, "already holds review/c");
    assert!(err.contains("b.txt"), "{err}");
    assert!(
        err.contains("leep restack --onto main --as review/c-2\n"),
        "{err}"
    );
    assert_eq!(w.head(&c, "@"), before);
    assert!(w.ok(&c, &["status"]).contains("nothing to commit"));
    assert!(c.join("f.txt").exists() && !c.join("b.txt").exists());
    // The way out, as printed, keeps C's deletion.
    assert_ok(&sh(&w, &c, &way_out(&err)), "the printed way out");
    w.ok(
        &c,
        &["land", "--squash", "--exact", "--ref", "main", "-m", "C"],
    );
    assert!(w.cat(&c, "main", "b.txt").is_none());
    assert!(w.cat(&c, "main", "c.txt").is_some());
    assert_eq!(lines(&w.cat(&c, "main", "f.txt").unwrap())[2], "c3");

    // A squash of C stops too, and --against-old-base still gets past the
    // merge's look (and brings `b.txt` back, as asked).
    drop(w);
    let (w, c) = three();
    exits(&squash(&w, &c, &[]), 5, "");
    assert_ok(&merge(&w, &c, &["--against-old-base"]), "merge anyway");
    assert!(c.join("b.txt").exists());
}

/// A conflicting merge on a counting server: B deleted `a.txt`, which A
/// added, and main then changes a line B changed. The server merges
/// against A's tip and leaves `a.txt` out of its clean files, which is
/// right: the client must not take that for a server too old to send them.
#[test]
fn a_conflicting_merge_on_a_counted_base_keeps_the_branchs_deletion() {
    let (w, b) = stacked(Case::Undoes, true);
    let m = w.wc("m");
    set_line(&m, 5, "m5");
    w.commit(&m, "main changes line 5");
    w.ok(&m, &["land"]);
    let out = merge(&w, &b, &[]);
    assert_eq!(out.status.code(), Some(5), "{}", stderr(&out));
    assert!(stdout(&out).contains("C f.txt"), "{}", stdout(&out));
    assert!(
        !stderr(&out).contains("upgrade the server"),
        "{}",
        stderr(&out)
    );
    assert!(!b.join("a.txt").exists());
    assert!(b.join("b.txt").exists() && b.join("c.txt").exists());
    w.ok(&b, &["resolve", "--ours", "f.txt"]);
    w.commit(&b, "merge main");
    assert!(w.cat(&b, "@", "a.txt").is_none());
    assert_eq!(lines(&w.cat(&b, "@", "f.txt").unwrap())[1], "l2");
}

/// A pair inside the counted base's history must not make the look refuse.
/// main makes A1's edit on its own (S1, A1's tree), then takes review/a as
/// a squash (S, A2's tree), then reverts S (A1's tree again). The newest
/// match on main is A1 and on the branch A2: two pairs that disagree. The
/// server counted A2 and merges right, so the merge goes on, with the
/// revert's note.
#[test]
fn a_pair_the_counted_base_holds_does_not_stop_a_merge() {
    let w = world(true);
    let a = w.wc("a");
    let body: String = (1..=LINES).map(|i| format!("l{i}\n")).collect();
    fs::write(a.join("f.txt"), body).unwrap();
    w.commit(&a, "base");
    w.ok(&a, &["land"]);
    w.ok(&a, &["switch", "-c", "review/a"]);
    set_line(&a, 2, "a1");
    w.commit(&a, "A1");
    set_line(&a, 3, "a2");
    w.commit(&a, "A2");
    w.ok(&a, &["land", "--ref", "review/a"]);
    let b = w.wc("b");
    w.ok(&b, &["switch", "review/a"]);
    w.ok(&b, &["switch", "-c", "review/b"]);
    set_line(&b, 5, "b5");
    w.commit(&b, "B1");
    w.ok(&b, &["land", "--ref", "review/b"]);
    let m = w.wc("m");
    set_line(&m, 2, "a1");
    w.commit(&m, "S1 main's own a1");
    w.ok(&m, &["land"]);
    w.ok(&a, &["land", "--squash", "--ref", "main", "-m", "A squash"]);
    w.ok(&m, &["sync"]);
    let s = w.head(&m, "main");
    w.ok(&m, &["revert", &s]);
    w.ok(&m, &["land"]);
    let found = w.leep.json(&b, &["merge-base", "@", "main"]);
    assert_eq!(found["squashes_counted"], true, "{found}");

    let out = merge(&w, &b, &[]);
    let err = stderr(&out);
    assert_eq!(out.status.code(), Some(0), "{}\n{err}", stdout(&out));
    assert!(
        err.contains("main reverted a squash this merge counted"),
        "{err}"
    );
    // The server's merge against A2: B's line 5, main's revert of line 3.
    let f = w.cat(&b, "@", "f.txt").unwrap();
    let f = lines(&f);
    assert_eq!((f[1], f[2], f[4]), ("a1", "l3", "b5"), "{f:?}");
}

/// A counted base off the line of the equal tree's commit. review/b holds
/// A1 and A2 (review/a) and merged review/x (X1, `x.txt`). main takes
/// review/a as a squash (a row holding A2), reverts it, then gets X1's
/// tree in a commit of its own (no row). The merge's refusal holds both
/// X1 and A2, and the restack it prints takes the same: it copies B1 alone
/// and leaves the merge of review/x out.
#[test]
fn a_restack_holds_what_the_merges_refusal_holds() {
    let w = world(true);
    let a = w.wc("a");
    let body: String = (1..=LINES).map(|i| format!("l{i}\n")).collect();
    fs::write(a.join("f.txt"), body).unwrap();
    w.commit(&a, "base");
    w.ok(&a, &["land"]);
    let x = w.wc("x");
    w.ok(&x, &["switch", "-c", "review/x"]);
    fs::write(x.join("x.txt"), "x\n").unwrap();
    let x1 = w.commit(&x, "X1");
    w.ok(&x, &["land", "--ref", "review/x"]);
    w.ok(&a, &["switch", "-c", "review/a"]);
    set_line(&a, 2, "a1");
    w.commit(&a, "A1");
    set_line(&a, 3, "a2");
    w.commit(&a, "A2");
    w.ok(&a, &["land", "--ref", "review/a"]);
    let b = w.wc("b");
    w.ok(&b, &["switch", "review/a"]);
    w.ok(&b, &["switch", "-c", "review/b"]);
    w.ok(&b, &["merge", "review/x"]);
    let m = w.head(&b, "@");
    set_line(&b, 5, "b5");
    let b1 = w.commit(&b, "B1");
    w.ok(&b, &["land", "--ref", "review/b"]);
    w.ok(&a, &["land", "--squash", "--ref", "main", "-m", "A squash"]);
    let t = w.wc("t");
    let s = w.head(&t, "main");
    w.ok(&t, &["revert", &s]);
    let r = w.head(&t, "@");
    fs::write(t.join("x.txt"), "x\n").unwrap();
    w.commit(&t, "x.txt, as review/x has it");
    w.ok(&t, &["land"]);

    let err = exits(&merge(&w, &b, &[]), 5, "already holds review/b");
    assert!(err.contains(&format!("after {}", &x1[..12])), "{err}");
    assert!(err.contains(&format!("its merges ({})", &m[..12])), "{err}");
    let plan = w.leep.json(&b, &["restack", "--dry-run"]);
    assert_eq!(plan["held"], x1, "{plan}");
    assert_eq!(plan["copy"], serde_json::json!([b1]), "{plan}");
    // main reverted the squash that holds A's commits, which the copies
    // leave out: said as merge says it.
    assert_eq!(
        plan["reverted_squash"],
        serde_json::json!({ "squash": s, "revert": r }),
        "{plan}"
    );
    // --after M --force takes M's whole history, A1 and A2 included: the
    // copies leave out what the reverted squash holds, and say so.
    let forced = w
        .leep
        .json(&b, &["restack", "--dry-run", "--after", &m, "--force"]);
    assert_eq!(forced["copy"], serde_json::json!([b1]), "{forced}");
    assert_eq!(
        forced["reverted_squash"],
        serde_json::json!({ "squash": s, "revert": r }),
        "{forced}"
    );
    let out = sh(&w, &b, &way_out(&err));
    assert_ok(&out, "the printed way out");
    let said = stderr(&out);
    assert!(
        said.contains("note: main reverted a squash this restack takes as holding"),
        "{said}"
    );
    assert!(
        said.contains(&format!("`leep revert {r}` on review/b-2")),
        "{said}"
    );
    let f = w.cat(&b, "@", "f.txt").unwrap();
    let f = lines(&f);
    assert_eq!((f[1], f[2], f[4]), ("l2", "l3", "b5"), "{f:?}");
    assert!(w.cat(&b, "@", "x.txt").is_some());
}

/// The first command a refusal's hint prints: a line of its own (a
/// restack), or the first one in backquotes (a merge).
fn first_command(err: &str) -> String {
    let hint = &err[err.find("hint: ").expect("a hint")..];
    let line = hint.find("\n  leep ").map(|i| i + 3);
    let quoted = hint.find("`leep ").map(|i| i + 1);
    let start = match (line, quoted) {
        (Some(l), Some(q)) => l.min(q),
        (l, q) => l.or(q).expect("a command"),
    };
    let rest = &hint[start..];
    let end = rest.find(['`', '\n']).unwrap_or(rest.len());
    rest[..end].trim().to_string()
}

/// A `land --squash --exact` of `wc`'s ref after main moved by a commit of
/// its own: refused, and the first command it prints must then work.
#[track_caller]
fn exact_refusal_way_on(w: &World, wc: &Path, expected: &str) -> String {
    let m = w.wc("mover");
    fs::write(m.join("g.txt"), "g\n").unwrap();
    w.commit(&m, "main moves");
    w.ok(&m, &["land"]);
    let err = exits(&squash(w, wc, &["--exact"]), 5, "has moved to");
    let first = first_command(&err);
    assert!(first.starts_with(expected), "{first}\n{err}");
    let out = sh(w, wc, &first);
    assert_ok(&out, &first);
    err
}

/// `--exact` with main moved, on a ref made by `land --create`: nothing on
/// main holds part of it, so the merge comes first.
#[test]
fn an_exact_refusal_merges_first_for_a_ref_made_by_land_create() {
    let w = world(false);
    let m = w.wc("m");
    fs::write(m.join("f.txt"), "f\n").unwrap();
    w.commit(&m, "base");
    w.ok(&m, &["land"]);
    let p = w.wc("p");
    fs::write(p.join("p.txt"), "p\n").unwrap();
    w.commit(&p, "P1");
    w.ok(&p, &["land", "--create", "--ref", "review/p"]);
    w.ok(&p, &["switch", "review/p"]);
    let err = exact_refusal_way_on(&w, &p, "leep merge main");
    assert!(
        err.contains("`leep restack --onto main --after ID` instead"),
        "{err}"
    );
    assert!(!err.contains("--as"), "{err}");
}

/// A ref made by `leep restack` starts on main after the lower ref's
/// squash: main holds none of its own commits, so the merge comes first.
#[test]
fn an_exact_refusal_merges_first_for_a_ref_made_by_restack() {
    let (w, b) = stacked(Case::Same, false);
    let out = w.run(&b, &["restack", "--onto", "main", "--as", "review/b-2"]);
    assert_ok(&out, "restack");
    exact_refusal_way_on(&w, &b, "leep merge main");
    expect(&w, &b, "@", "a1", true, false);
}

/// A branch on a lower ref that has not landed: main holds none of it, so
/// the merge comes first.
#[test]
fn an_exact_refusal_merges_first_when_the_lower_ref_has_not_landed() {
    let w = world(false);
    let a = w.wc("a");
    fs::write(a.join("f.txt"), "f\n").unwrap();
    w.commit(&a, "base");
    w.ok(&a, &["land"]);
    w.ok(&a, &["switch", "-c", "review/a"]);
    fs::write(a.join("a.txt"), "a\n").unwrap();
    w.commit(&a, "A1");
    w.ok(&a, &["land", "--ref", "review/a"]);
    let b = w.wc("b");
    w.ok(&b, &["switch", "review/a"]);
    w.ok(&b, &["switch", "-c", "review/b"]);
    fs::write(b.join("b.txt"), "b\n").unwrap();
    w.commit(&b, "B1");
    w.ok(&b, &["land", "--ref", "review/b"]);
    exact_refusal_way_on(&w, &b, "leep merge main");
    assert!(w.cat(&b, "@", "g.txt").is_some());
}

/// A branch on a lower ref that has landed as a squash with the tree of
/// one of its commits: main shows that it holds part of the branch, so the
/// restack comes first, worded by that evidence, and it works.
#[test]
fn an_exact_refusal_restacks_first_when_main_shows_the_lower_ref() {
    let (w, b) = stacked(Case::Same, false);
    let a1 = w.head(&b, "review/a");
    let err = exact_refusal_way_on(&w, &b, "leep restack --onto main --as review/b-2");
    assert!(
        err.contains(&format!(
            "main holds review/b up to {} as a squash",
            &a1[..12]
        )),
        "{err}"
    );
    assert!(err.contains("has its tree"), "{err}");
    assert!(err.contains("or `leep merge main`"), "{err}");
    expect(&w, &b, "@", "a1", true, false);
    assert!(w.cat(&b, "@", "g.txt").is_some());
}

/// A lower ref squashed after main moved, on a server without the squash
/// rows: the squash has no tree of the branch's, so only the files show
/// that main holds the branch up to A1. The restack comes first, with
/// `--after` A1, and it works.
#[test]
fn an_exact_refusal_restacks_first_when_only_the_files_show_the_lower_ref() {
    let w = world(false);
    let a = w.wc("a");
    let body: String = (1..=LINES).map(|i| format!("l{i}\n")).collect();
    fs::write(a.join("f.txt"), body).unwrap();
    w.commit(&a, "base");
    w.ok(&a, &["land"]);
    w.ok(&a, &["switch", "-c", "review/a"]);
    set_line(&a, 2, "a1");
    fs::write(a.join("a.txt"), "a\n").unwrap();
    w.commit(&a, "A1");
    w.ok(&a, &["land", "--ref", "review/a"]);
    let a1 = w.head(&a, "review/a");
    let b = w.wc("b");
    w.ok(&b, &["switch", "review/a"]);
    w.ok(&b, &["switch", "-c", "review/b"]);
    set_line(&b, 5, "b5");
    set_line(&b, 9, "b9");
    fs::write(b.join("b.txt"), "b\n").unwrap();
    w.commit(&b, "B1");
    w.ok(&b, &["land", "--ref", "review/b"]);
    // Main moves before A lands: the server rebases A's squash.
    let m = w.wc("early");
    fs::write(m.join("e.txt"), "e\n").unwrap();
    w.commit(&m, "main moves first");
    w.ok(&m, &["land"]);
    w.ok(&a, &["land", "--squash", "--ref", "main", "-m", "A squash"]);

    let err = exact_refusal_way_on(&w, &b, "leep restack --onto main --as review/b-2");
    assert!(
        err.contains(&format!("main has review/b's files as of {}", &a1[..12])),
        "{err}"
    );
    assert!(err.contains(&format!("--after {}", &a1[..12])), "{err}");
    assert!(err.contains("or `leep merge main`"), "{err}");
    expect(&w, &b, "@", "a1", true, false);
    assert!(w.cat(&b, "@", "e.txt").is_some());
    assert!(w.cat(&b, "@", "g.txt").is_some());
}

/// A lower ref `review/a` with a commit for each of `a` (each changes the
/// copy as it likes), `review/b` on it with `b` commits of its own, and
/// main moved before A's squash, on a server without the squash rows:
/// only the files can show what main holds. Gives B's copy and A's
/// commits.
fn squashed_after_main_moved(a: &[&dyn Fn(&Path)], b: usize) -> (World, PathBuf, Vec<String>) {
    let w = world(false);
    let wa = w.wc("a");
    let body: String = (1..=LINES).map(|i| format!("l{i}\n")).collect();
    fs::write(wa.join("f.txt"), body).unwrap();
    fs::write(wa.join("d.txt"), "d\n").unwrap();
    w.commit(&wa, "base");
    w.ok(&wa, &["land"]);
    w.ok(&wa, &["switch", "-c", "review/a"]);
    let mut ids = Vec::new();
    for (i, f) in a.iter().enumerate() {
        f(&wa);
        w.commit(&wa, &format!("A{}", i + 1));
        w.ok(&wa, &["land", "--ref", "review/a"]);
        ids.push(w.head(&wa, "review/a"));
    }
    let wb = w.wc("b");
    w.ok(&wb, &["switch", "review/a"]);
    w.ok(&wb, &["switch", "-c", "review/b"]);
    for i in 1..=b {
        fs::write(wb.join(format!("b{i}.txt")), "b\n").unwrap();
        w.commit(&wb, &format!("B{i}"));
    }
    w.ok(&wb, &["land", "--ref", "review/b"]);
    let m = w.wc("early");
    fs::write(m.join("e.txt"), "e\n").unwrap();
    w.commit(&m, "main moves first");
    w.ok(&m, &["land"]);
    w.ok(
        &wa,
        &["land", "--squash", "--ref", "main", "-m", "A squash"],
    );
    (w, wb, ids)
}

/// The restack is named first with `--after` `id`, and works.
#[track_caller]
fn restacks_after(w: &World, b: &Path, id: &str) {
    let err = exact_refusal_way_on(w, b, "leep restack --onto main --as review/b-2");
    assert!(err.contains(&format!("files as of {}", &id[..12])), "{err}");
    assert!(err.contains(&format!("--after {}", &id[..12])), "{err}");
}

/// A line the lower ref changed twice: main has A2's, so A1 is not held,
/// and A2 is named, the commits around it looked at each by itself.
#[test]
fn the_files_look_passes_over_a_line_changed_again_later() {
    let (w, b, a) = squashed_after_main_moved(
        &[&|p: &Path| set_line(p, 2, "a1"), &|p: &Path| {
            set_line(p, 2, "a2")
        }],
        1,
    );
    restacks_after(&w, &b, &a[1]);
    let f = w.cat(&b, "@", "f.txt").unwrap();
    assert_eq!(lines(&f)[1], "a2", "{f}");
}

/// A pair that cancels out: A3 undoes A2, so A2 is not held and A3, whose
/// net change is A1's, is.
#[test]
fn the_files_look_passes_over_a_change_undone_later() {
    let (w, b, a) = squashed_after_main_moved(
        &[
            &|p: &Path| fs::write(p.join("a.txt"), "a\n").unwrap(),
            &|p: &Path| set_line(p, 3, "x"),
            &|p: &Path| set_line(p, 3, "l3"),
        ],
        1,
    );
    restacks_after(&w, &b, &a[2]);
}

/// A deletion the squash made too is held.
#[test]
fn the_files_look_sees_a_deletion() {
    let (w, b, a) =
        squashed_after_main_moved(&[&|p: &Path| fs::remove_file(p.join("d.txt")).unwrap()], 1);
    restacks_after(&w, &b, &a[0]);
    assert!(w.cat(&b, "@", "d.txt").is_none());
}

/// Nine commits of B's own: the eight oldest of the line are looked at,
/// A1 among them.
#[test]
fn the_files_look_takes_the_eight_oldest_of_a_long_branch() {
    let (w, b, a) = squashed_after_main_moved(&[&|p: &Path| set_line(p, 2, "a1")], 9);
    restacks_after(&w, &b, &a[0]);
}

/// A merge among the branch's own commits: the look finds nothing, and
/// the merge comes first as before.
#[test]
fn the_files_look_finds_nothing_past_a_merge() {
    let (w, b, _) = squashed_after_main_moved(&[&|p: &Path| set_line(p, 2, "a1")], 1);
    // A commit on a side ref of B's, merged back: B's line has a merge.
    let s = w.wc("side");
    w.ok(&s, &["switch", "review/b"]);
    w.ok(&s, &["switch", "-c", "review/side"]);
    fs::write(s.join("s.txt"), "s\n").unwrap();
    w.commit(&s, "S1");
    w.ok(&s, &["land", "--ref", "review/side"]);
    fs::write(b.join("b9.txt"), "b9\n").unwrap();
    w.commit(&b, "B2");
    let out = w.run(&b, &["merge", "review/side", "-m", "merge side"]);
    assert!(out.status.success(), "{}", stderr(&out));
    w.ok(&b, &["land", "--ref", "review/b"]);
    let err = exact_refusal_way_on(&w, &b, "leep merge main");
    assert!(!err.contains("files as of"), "{err}");
}

/// The server's conflict refusal names the restack first too when main
/// shows that it holds part of the branch, by what the look read already.
#[test]
fn a_conflict_refusal_restacks_first_when_main_shows_the_lower_ref() {
    let (w, b) = stacked(Case::Same, false);
    let m = w.wc("mover");
    fs::write(m.join("b.txt"), "main's b\n").unwrap();
    w.commit(&m, "main adds b.txt");
    w.ok(&m, &["land"]);
    let err = exits(
        &squash(&w, &b, &[]),
        5,
        "conflicts with what landed on main",
    );
    // Seen before the land, at the head the land met: said as now.
    assert!(err.contains("main holds review/b up to"), "{err}");
    assert!(err.contains("as a squash ("), "{err}");
    assert!(err.contains("has its tree"), "{err}");
    assert_eq!(
        first_command(&err),
        "leep restack --onto main --as review/b-2",
        "{err}"
    );
}

/// A's squash on main, found by its tree (`marker` false) or by the rows,
/// then reverted there; B on A. Returns the world, B's copy, the squash
/// and the revert.
fn reverted_on_main(marker: bool) -> (World, PathBuf, String, String) {
    let (w, b) = stacked(Case::Same, marker);
    let t = w.wc("t");
    let s = w.head(&t, "main");
    w.ok(&t, &["revert", &s]);
    w.ok(&t, &["land"]);
    let r = w.head(&t, "main");
    (w, b, s, r)
}

/// A refusal on evidence of a squash main has reverted since does not say
/// main holds it: it names the revert and what each way does.
#[test]
fn a_refusal_names_the_revert_of_a_squash_found_by_its_tree() {
    let (w, b, s, r) = reverted_on_main(false);
    // Without the revert this would be the refusal of the paths a squash
    // from the old base brings back, naming what main holds.
    let err = exits(
        &squash(&w, &b, &["--exact"]),
        5,
        "would start from before main's squash of it",
    );
    assert!(!err.contains("main holds review/b"), "{err}");
    assert!(
        err.contains(&format!("reverted it since ({}", &r[..12])),
        "{err}"
    );
    assert!(err.contains(&s[..12]), "{err}");
    assert!(err.contains("the copies leave out"), "{err}");
    assert!(err.contains("land them again"), "{err}");
}

/// The same with the server's rows: the refusal of a squash from before
/// the counted squash.
#[test]
fn a_refusal_names_the_revert_of_a_counted_squash() {
    let (w, b, s, r) = reverted_on_main(true);
    let err = exits(
        &squash(&w, &b, &[]),
        5,
        "would start from before main's squash of it",
    );
    assert!(!err.contains("main holds review/b"), "{err}");
    assert!(
        err.contains(&format!("reverted it since ({}", &r[..12])),
        "{err}"
    );
    assert!(err.contains(&s[..12]), "{err}");
}

/// Restack notes a reverted squash found by its tree, as one the rows name.
#[test]
fn a_restack_notes_a_reverted_squash_found_by_its_tree() {
    let (w, b, s, r) = reverted_on_main(false);
    let plan = w.leep.json(&b, &["restack", "--dry-run"]);
    assert_eq!(
        plan["reverted_squash"],
        serde_json::json!({ "squash": s, "revert": r }),
        "{plan}"
    );
}

/// `--after X --force` on a commit of a merged ref, outside the lower ref:
/// the copies take A's commits again, so the revert of A's squash leaves
/// them nothing short, and no note is shown.
#[test]
fn a_forced_restack_that_takes_none_of_the_squash_has_no_note() {
    let w = world(true);
    let a = w.wc("a");
    let body: String = (1..=LINES).map(|i| format!("l{i}\n")).collect();
    fs::write(a.join("f.txt"), body).unwrap();
    w.commit(&a, "base");
    w.ok(&a, &["land"]);
    let x = w.wc("x");
    w.ok(&x, &["switch", "-c", "review/x"]);
    fs::write(x.join("x.txt"), "x\n").unwrap();
    let x1 = w.commit(&x, "X1");
    w.ok(&x, &["land", "--ref", "review/x"]);
    w.ok(&a, &["switch", "-c", "review/a"]);
    set_line(&a, 2, "a1");
    let a1 = w.commit(&a, "A1");
    set_line(&a, 3, "a2");
    let a2 = w.commit(&a, "A2");
    w.ok(&a, &["land", "--ref", "review/a"]);
    let b = w.wc("b");
    w.ok(&b, &["switch", "review/a"]);
    w.ok(&b, &["switch", "-c", "review/b"]);
    w.ok(&b, &["merge", "review/x"]);
    set_line(&b, 5, "b5");
    let b1 = w.commit(&b, "B1");
    w.ok(&b, &["land", "--ref", "review/b"]);
    w.ok(&a, &["land", "--squash", "--ref", "main", "-m", "A squash"]);
    let t = w.wc("t");
    let s = w.head(&t, "main");
    w.ok(&t, &["revert", &s]);
    w.ok(&t, &["land"]);

    // Unforced, the rows' commit (A2) is taken, and the merge of review/x
    // stops it: X1 is neither on main nor below A2.
    exits(
        &w.run(&b, &["restack", "--dry-run"]),
        1,
        "restack cannot copy around it",
    );
    let forced = w
        .leep
        .json(&b, &["restack", "--dry-run", "--after", &x1, "--force"]);
    assert_eq!(forced["copy"], serde_json::json!([a1, a2, b1]), "{forced}");
    assert!(forced.get("reverted_squash").is_none(), "{forced}");
}

/// Equal trees that pair up in more than one way above the commit the
/// squash rows name: merge refuses, and so does restack, rather than take
/// the rows' commit and copy what main may hold.
#[test]
fn ambiguous_trees_above_the_squash_rows_stop_merge_and_restack() {
    let (w, b) = stacked(Case::Same, true);
    // B goes on: C1 (x.txt), C2 (also y.txt), then an undo of x.txt.
    fs::write(b.join("x.txt"), "x\n").unwrap();
    w.commit(&b, "C1");
    fs::write(b.join("y.txt"), "y\n").unwrap();
    w.commit(&b, "C2");
    // main, after A's squash, gets C2's tree first, then C1's.
    let m = w.wc("m");
    for f in ["b.txt", "x.txt", "y.txt"] {
        fs::copy(b.join(f), m.join(f)).unwrap();
    }
    fs::copy(b.join("f.txt"), m.join("f.txt")).unwrap();
    w.commit(&m, "M2 as C2");
    w.ok(&m, &["land"]);
    fs::remove_file(m.join("y.txt")).unwrap();
    w.commit(&m, "M1 as C1");
    w.ok(&m, &["land"]);
    fs::remove_file(b.join("x.txt")).unwrap();
    w.commit(&b, "undo x");
    w.ok(&b, &["land", "--ref", "review/b"]);
    let found = w.leep.json(&b, &["merge-base", "@", "main"]);
    assert_eq!(found["bases"].as_array().map(Vec::len), Some(1), "{found}");
    assert_ne!(found["bases"][0], found["base"], "{found}");

    let before = w.head(&b, "@");
    exits(&merge(&w, &b, &[]), 5, "cannot be told");
    let err = exits(&w.run(&b, &["restack"]), 1, "cannot tell which commits");
    assert!(err.contains("main's squash"), "{err}");
    assert!(err.contains("more than one of its commits"), "{err}");
    assert_eq!(w.head(&b, "@"), before);
    assert_eq!(w.target(&b), "review/b");
}
