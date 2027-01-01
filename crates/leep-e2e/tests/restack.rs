//! `leep restack` with the real `leep` and `leep-server` (docs/CLI.md,
//! "Restacking a branch").
//!
//! The setup, unless a test says otherwise: `main` has `f.txt` (l1..l10). A,
//! on `review/a`, sets line 2 to a1 and adds `a.txt`. B starts on
//! `review/a` as `review/b`: B1 sets line 5 to b5, B2 puts line 2 back to l2
//! (it undoes part of A), B3 adds `b.txt`. Then A lands on `main` with
//! `--squash`. A merge of main into B would bring a1 back; the restack must
//! not.
//!
//! With `LEEP_TEST_POSTGRES_URL` set, every test runs on Postgres.
#![cfg(unix)]

mod common;

use std::collections::BTreeMap;
use std::fs;
use std::io::BufRead;
use std::net::SocketAddr;
use std::path::{Path, PathBuf};
use std::process::{Output, Stdio};

use common::*;

const LINES: usize = 10;

/// Small Postgres pools, as in `stacked_squash`: the tests run side by side.
const POOL: &[&str] = &[
    "--meta-pool-size",
    "4",
    "--meta-land-pool-size",
    "1",
    "--meta-index-pool-size",
    "1",
];

/// A server and its stores; `_tmp` and `_db` are dropped after the server.
struct World {
    server: Server,
    stores: Stores,
    leep: Client,
    root: PathBuf,
    _tmp: tempfile::TempDir,
    _db: Option<PgDb>,
}

fn world_with(marker: bool, extra: &[&str]) -> World {
    let tmp = tempfile::tempdir().unwrap();
    let db = std::env::var_os("LEEP_TEST_POSTGRES_URL").and_then(|_| PgDb::create("leep_e2e"));
    let stores = match &db {
        Some(db) => Stores::with_meta(&tmp.path().join("data"), db.url.clone()),
        None => Stores::sqlite(tmp.path()),
    };
    let mut args: Vec<&str> = POOL.to_vec();
    args.extend_from_slice(extra);
    let mut server = Server::start_with(0, &stores, tmp.path(), &args);
    if marker {
        server.kill();
        let mut cmd = vec!["index-squash-holds"];
        cmd.extend_from_slice(POOL);
        assert_ok(&server_cmd(&stores, &cmd), "index-squash-holds");
        server = Server::start_with(0, &stores, tmp.path(), &args);
    }
    let leep = Client::new(&server.url, &tmp.path().join("cache"));
    World {
        root: tmp.path().to_path_buf(),
        server,
        stores,
        leep,
        _tmp: tmp,
        _db: db,
    }
}

fn world() -> World {
    world_with(false, &[])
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

    fn head(&self, wc: &Path, rev: &str) -> String {
        self.leep.json(wc, &["log", "-n", "1", rev])["entries"][0]["id"]
            .as_str()
            .unwrap()
            .to_string()
    }

    /// Every ref and where it points.
    fn refs(&self, wc: &Path) -> String {
        self.ok(wc, &["refs"])
    }

    fn has_ref(&self, wc: &Path, name: &str) -> bool {
        self.refs(wc)
            .lines()
            .any(|l| l.split_whitespace().next() == Some(name))
    }

    fn target(&self, wc: &Path) -> String {
        self.leep.json(wc, &["status"])["target_ref"]
            .as_str()
            .unwrap()
            .to_string()
    }

    /// The subjects of `rev` and the commits below it, newest first.
    fn subjects(&self, wc: &Path, rev: &str, n: usize) -> Vec<String> {
        let log = self.leep.json(wc, &["log", "-n", &n.to_string(), rev]);
        log["entries"]
            .as_array()
            .unwrap()
            .iter()
            .map(|e| e["subject"].as_str().unwrap_or_default().to_string())
            .collect()
    }
}

fn set_line(wc: &Path, n: usize, text: &str) {
    let path = wc.join("f.txt");
    let body = fs::read_to_string(&path).unwrap();
    let mut lines: Vec<String> = body.lines().map(str::to_string).collect();
    lines[n - 1] = text.to_string();
    fs::write(&path, lines.join("\n") + "\n").unwrap();
}

/// Write `f.txt` whole: l1..l10, with `set` lines replaced. A resolution
/// writes the file without markers.
fn write_f(wc: &Path, set: &[(usize, &str)]) {
    let body: String = (1..=LINES)
        .map(|i| {
            let l = set
                .iter()
                .find(|(n, _)| *n == i)
                .map_or(format!("l{i}"), |(_, t)| t.to_string());
            l + "\n"
        })
        .collect();
    fs::write(wc.join("f.txt"), body).unwrap();
}

fn line(wc: &Path, n: usize) -> String {
    fs::read_to_string(wc.join("f.txt"))
        .unwrap()
        .lines()
        .nth(n - 1)
        .unwrap()
        .to_string()
}

/// Every file of the working copy but `.leep`, with its bytes.
fn files(wc: &Path) -> BTreeMap<String, Vec<u8>> {
    let mut out = BTreeMap::new();
    let mut todo = vec![wc.to_path_buf()];
    while let Some(dir) = todo.pop() {
        for e in fs::read_dir(&dir).unwrap().filter_map(|e| e.ok()) {
            let p = e.path();
            if p.file_name().is_some_and(|n| n == ".leep") {
                continue;
            }
            if p.is_dir() {
                todo.push(p);
            } else {
                let rel = p.strip_prefix(wc).unwrap().to_string_lossy().into_owned();
                out.insert(rel, fs::read(&p).unwrap());
            }
        }
    }
    out
}

#[track_caller]
fn exits(out: &Output, code: i32, says: &str) -> String {
    let all = format!("{}{}", stdout(out), stderr(out));
    assert_eq!(out.status.code(), Some(code), "{all}");
    assert!(all.contains(says), "wanted {says:?} in:\n{all}");
    all
}

/// The setup above. Returns A's and B's working copies.
fn stacked(w: &World) -> (PathBuf, PathBuf) {
    stacked_with(w, &[])
}

/// [`stacked`], with `b1` also written in B1.
fn stacked_with(w: &World, b1: &[(&str, &str)]) -> (PathBuf, PathBuf) {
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
    w.ok(&b, &["switch", "-c", "review/b"]);
    set_line(&b, 5, "b5");
    for (p, body) in b1 {
        if let Some(d) = b.join(p).parent() {
            fs::create_dir_all(d).unwrap();
        }
        fs::write(b.join(p), body).unwrap();
    }
    w.commit(&b, "B1 line 5");
    set_line(&b, 2, "l2");
    w.commit(&b, "B2 put line 2 back");
    fs::write(b.join("b.txt"), "b\n").unwrap();
    w.commit(&b, "B3 b.txt");
    w.ok(&b, &["land", "--ref", "review/b"]);
    w.ok(&a, &["land", "--squash", "--ref", "main", "-m", "A squash"]);
    (a, b)
}

/// B's files after a restack onto main as it is after the setup.
fn expect_b_on_main(b: &Path) {
    assert_eq!(line(b, 2), "l2", "B's undo of a1 is kept");
    assert_eq!(line(b, 5), "b5");
    assert!(b.join("a.txt").exists(), "A's file, from main");
    assert_eq!(fs::read_to_string(b.join("b.txt")).unwrap(), "b\n");
}

#[test]
fn a_restack_keeps_the_branchs_undo_and_leaves_the_branch_as_it_was() {
    let w = world();
    let (_, b) = stacked(&w);
    let tip = w.head(&b, "review/b");
    let main = w.head(&b, "main");
    let out = w.run(&b, &["restack"]);
    let all = exits(&out, 0, "Restacked review/b onto main as review/b-2");
    assert!(
        all.contains("Taking 1 commit of review/b as already on main, the newest"),
        "{all}"
    );
    assert!(
        all.contains("(\"A1\"), by its tree, equal to main's"),
        "{all}"
    );
    expect_b_on_main(&b);
    assert_eq!(w.target(&b), "review/b-2");
    // Recorded, so the old ref's overlap notice is left out on the new one.
    let state: serde_json::Value =
        serde_json::from_slice(&fs::read(b.join(".leep/state.json")).unwrap()).unwrap();
    assert_eq!(
        state["restacked_from"],
        serde_json::json!({"branch": "review/b-2", "from": "review/b", "tip": tip})
    );
    assert_eq!(w.head(&b, "review/b"), tip, "the old ref is unchanged");
    assert_eq!(w.head(&b, "review/b-2"), w.head(&b, "@"));
    assert_eq!(
        w.subjects(&b, "review/b-2", 4),
        ["B3 b.txt", "B2 put line 2 back", "B1 line 5", "A squash"]
    );
    assert_eq!(w.head(&b, "review/b-2~3"), main);
    // At most two short lines about reviews and pull requests.
    let printed = stdout(&out);
    let said: Vec<&str> = printed
        .lines()
        .filter(|l| l.contains("review") && (l.contains("Reviews") || l.contains("pull request")))
        .collect();
    assert_eq!(said.len(), 2, "{all}");
    assert!(said.iter().all(|l| l.len() <= 100), "{said:?}");
    assert!(w.ok(&b, &["status"]).contains("nothing to commit"));
}

#[test]
fn a_dry_run_says_what_it_would_copy_and_writes_nothing() {
    let w = world();
    let (_, b) = stacked(&w);
    let (refs, before, status) = (w.refs(&b), files(&b), w.ok(&b, &["status"]));
    let out = w.run(&b, &["restack", "--dry-run"]);
    let all = exits(
        &out,
        0,
        "Would copy 3 commits of review/b onto main as review/b-2",
    );
    for s in ["B1 line 5", "B2 put line 2 back", "B3 b.txt"] {
        assert!(all.contains(s), "{all}");
    }
    assert!(all.contains("Nothing was copied (--dry-run)."), "{all}");
    assert_eq!(w.refs(&b), refs);
    assert_eq!(files(&b), before);
    assert_eq!(w.ok(&b, &["status"]), status);
}

#[test]
fn commits_main_already_has_are_left_out_and_named() {
    let w = world();
    let (a, b) = stacked(&w);
    // main makes B1's change itself after the squash, with a file of its
    // own, so no tree of B equals main's.
    w.ok(&a, &["switch", "main"]);
    set_line(&a, 5, "b5");
    fs::write(a.join("m.txt"), "m\n").unwrap();
    w.commit(&a, "main also sets line 5");
    w.ok(&a, &["land"]);
    let b1 = w.head(&b, "review/b~2");
    let out = w.run(&b, &["restack"]);
    let all = exits(&out, 0, "(2 commits copied)");
    assert!(
        all.contains(&format!(
            "{} left out: it changes nothing on main",
            &b1[..12]
        )),
        "{all}"
    );
    expect_b_on_main(&b);
}

#[test]
fn the_new_name_is_the_next_free_one_and_a_taken_as_refuses() {
    let w = world();
    let (a, b) = stacked(&w);
    w.ok(&a, &["switch", "main"]);
    w.ok(&a, &["switch", "-c", "review/b-2"]);
    w.ok(&a, &["land", "--ref", "review/b-2"]);
    let refs = w.refs(&b);
    exits(
        &w.run(&b, &["restack", "--as", "review/b-2"]),
        1,
        "ref review/b-2 already exists; nothing changed",
    );
    assert_eq!(w.refs(&b), refs);
    exits(&w.run(&b, &["restack"]), 0, "as review/b-3");
    expect_b_on_main(&b);
}

/// The same restack run again after it finished, as after a kill at its
/// very end, says it is done and where the copies are; once the target
/// has moved on, that is no longer certain and it is not said.
#[test]
fn the_same_restack_again_says_it_is_done() {
    let w = world();
    let (a, b) = stacked(&w);
    exits(
        &w.run(&b, &["restack", "--as", "review/b-2"]),
        0,
        "as review/b-2",
    );
    let (refs, disk) = (w.refs(&b), files(&b));
    let tip = w.head(&b, "review/b-2");
    let main = w.head(&b, "main");
    let all = exits(
        &w.run(&b, &["restack", "--as", "review/b-2"]),
        6,
        "review/b-2 is already the restack of review/b onto main",
    );
    assert!(
        all.contains(&format!("main's head {}", &main[..12])),
        "{all}"
    );
    assert!(
        all.contains(&format!("at {}; nothing changed", &tip[..12])),
        "{all}"
    );
    assert!(!all.contains("--after"), "{all}");
    assert_eq!((w.refs(&b), files(&b)), (refs, disk));

    // The source gets a commit since: its copies are not all there, so the
    // usual checks go on.
    let c = w.wc("c");
    w.ok(&c, &["switch", "review/b"]);
    fs::write(c.join("c.txt"), "c\n").unwrap();
    w.commit(&c, "B4 c.txt");
    w.ok(&c, &["land", "--ref", "review/b"]);
    let out = w.run(&b, &["restack", "--as", "review/b-2"]);
    let all = format!("{}{}", stdout(&out), stderr(&out));
    assert!(!all.contains("is already the restack"), "{all}");

    // main moves on: not certain any more.
    w.ok(&a, &["switch", "main"]);
    fs::write(a.join("m.txt"), "m\n").unwrap();
    w.commit(&a, "main moves");
    w.ok(&a, &["land"]);
    let refs = w.refs(&b);
    let out = w.run(&b, &["restack", "--as", "review/b-2"]);
    let all = format!("{}{}", stdout(&out), stderr(&out));
    assert!(!all.contains("is already the restack"), "{all}");
    assert_eq!(w.refs(&b), refs);
}

#[test]
fn uncommitted_files_refuse_it() {
    let w = world();
    let (_, b) = stacked(&w);
    fs::write(b.join("new.txt"), "n\n").unwrap();
    let refs = w.refs(&b);
    exits(&w.run(&b, &["restack"]), 1, "uncommitted changes");
    assert_eq!(w.refs(&b), refs);
}

/// The setup, but A gets A2 after B started on A1: no tree of B equals the
/// squash's.
fn moved_on(w: &World) -> (PathBuf, PathBuf, String) {
    let a = w.wc("a");
    let body: String = (1..=LINES).map(|i| format!("l{i}\n")).collect();
    fs::write(a.join("f.txt"), body).unwrap();
    w.commit(&a, "base");
    w.ok(&a, &["land"]);
    w.ok(&a, &["switch", "-c", "review/a"]);
    set_line(&a, 2, "a1");
    let a1 = w.commit(&a, "A1");
    w.ok(&a, &["land", "--ref", "review/a"]);
    let b = w.wc("b");
    w.ok(&b, &["switch", "review/a"]);
    w.ok(&b, &["switch", "-c", "review/b"]);
    set_line(&b, 5, "b5");
    w.commit(&b, "B1 line 5");
    set_line(&b, 2, "l2");
    w.commit(&b, "B2 put line 2 back");
    w.ok(&b, &["land", "--ref", "review/b"]);
    set_line(&a, 9, "a9");
    w.commit(&a, "A2");
    w.ok(&a, &["land", "--ref", "review/a"]);
    w.ok(&a, &["land", "--squash", "--ref", "main", "-m", "A squash"]);
    (a, b, a1)
}

#[test]
fn without_a_squash_to_see_it_stops_and_after_names_the_held_commit() {
    let w = world();
    let (_, b, a1) = moved_on(&w);
    let refs = w.refs(&b);
    let all = exits(
        &w.run(&b, &["restack"]),
        1,
        "cannot tell which commits of review/b main already holds",
    );
    assert!(all.contains("leep restack --after ID"), "{all}");
    assert_eq!(w.refs(&b), refs);
    let out = w.run(&b, &["restack", "--after", &a1]);
    let all = exits(&out, 0, "Restacked review/b onto main as review/b-2");
    assert!(
        all.contains(&format!(
            "Taking 1 commit of review/b as already on main, the newest {} (\"A1\"), by --after",
            &a1[..12]
        )),
        "{all}"
    );
    assert!(
        all.contains("note: nothing on main confirms --after"),
        "{all}"
    );
    assert_eq!(
        (line(&b, 2), line(&b, 5), line(&b, 9)),
        ("l2".into(), "b5".into(), "a9".into())
    );
}

#[test]
fn a_wrong_after_never_drops_a_commit_in_silence() {
    // Where main's squash shows the held commit, an --after elsewhere is
    // refused, naming both and how far apart they are.
    let w = world();
    let (_, b) = stacked(&w);
    let b1 = w.head(&b, "review/b~2");
    let a1 = w.head(&b, "review/b~3");
    let refs = w.refs(&b);
    let all = exits(
        &w.run(&b, &["restack", "--after", &b1]),
        1,
        "is not where main's squash ends",
    );
    assert!(all.contains(&b1[..12]) && all.contains(&a1[..12]), "{all}");
    assert!(
        all.contains("1 commit of review/b lie between the two"),
        "{all}"
    );
    assert!(all.contains("add --force"), "{all}");
    assert_eq!(w.refs(&b), refs);
    // --force takes it, and says what it takes.
    let all = exits(
        &w.run(&b, &["restack", "--after", &b1, "--force"]),
        0,
        "(2 commits copied)",
    );
    assert!(
        all.contains(&format!(
            "Taking 2 commits of review/b as already on main, the newest {} (\"B1 line 5\")",
            &b1[..12]
        )),
        "{all}"
    );
    assert_eq!(line(&b, 5), "l5", "B1 was left out, as said");

    // Where nothing on main shows it, a wrong --after goes on, but says
    // what it takes and that nothing confirmed it.
    drop(w);
    let w = world();
    let (_, b, _) = moved_on(&w);
    let b1 = w.head(&b, "review/b~1");
    let all = exits(
        &w.run(&b, &["restack", "--after", &b1]),
        0,
        "(1 commit copied)",
    );
    assert!(
        all.contains(&format!(
            "Taking 2 commits of review/b as already on main, the newest {} (\"B1 line 5\")",
            &b1[..12]
        )),
        "{all}"
    );
    assert!(
        all.contains("note: nothing on main confirms --after"),
        "{all}"
    );
}

#[test]
fn merges_of_the_lower_ref_are_left_out_and_others_stop_it() {
    // B merges A twice while A is in review; A then lands as one squash.
    let w = world();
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
    set_line(&b, 5, "b5");
    w.commit(&b, "B1");
    for (n, k) in [(3, "A2"), (7, "A3")] {
        set_line(&a, n, &format!("a{n}"));
        w.commit(&a, k);
        w.ok(&a, &["land", "--ref", "review/a"]);
        w.ok(&b, &["merge", "review/a"]);
        set_line(&b, n + 1, &format!("b{}", n + 1));
        w.commit(&b, &format!("B after {k}"));
    }
    set_line(&b, 2, "l2");
    w.commit(&b, "B undo a1");
    w.ok(&b, &["land", "--ref", "review/b"]);
    w.ok(&a, &["land", "--squash", "--ref", "main", "-m", "A squash"]);
    let out = w.run(&b, &["restack"]);
    let all = exits(&out, 0, "(4 commits copied)");
    assert_eq!(
        all.matches("left out: a merge of the lower ref that main already holds")
            .count(),
        2,
        "{all}"
    );
    let got: Vec<String> = (1..=LINES).map(|n| line(&b, n)).collect();
    assert_eq!(
        got,
        ["l1", "l2", "a3", "b4", "b5", "l6", "a7", "b8", "l9", "l10"]
    );

    // A merge that resolved a conflict holds work of its own: it stops
    // before anything is copied.
    drop(w);
    let w = world();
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
    set_line(&b, 7, "b7");
    w.commit(&b, "B1");
    set_line(&a, 7, "a7");
    w.commit(&a, "A2");
    w.ok(&a, &["land", "--ref", "review/a"]);
    assert_eq!(w.run(&b, &["merge", "review/a"]).status.code(), Some(5));
    write_f(&b, &[(2, "a1"), (7, "a7b7")]);
    w.ok(&b, &["resolve", "f.txt"]);
    let merge = w.commit(&b, "merge A, by hand");
    w.ok(&b, &["land", "--ref", "review/b"]);
    w.ok(&a, &["land", "--squash", "--ref", "main", "-m", "A squash"]);
    let refs = w.refs(&b);
    let all = exits(
        &w.run(&b, &["restack"]),
        1,
        "is a merge that resolved conflicts",
    );
    assert!(all.contains(&merge[..12]), "{all}");
    assert_eq!(w.refs(&b), refs);
    assert!(w.ok(&b, &["status"]).contains("nothing to commit"));
}

/// The setup, then main changes line 5 and adds its own `b.txt`: B1 and B3
/// conflict.
fn conflicting(w: &World) -> (PathBuf, PathBuf) {
    conflicting_with(w, &[])
}

/// [`conflicting`], with `b1` also written in B1.
fn conflicting_with(w: &World, b1: &[(&str, &str)]) -> (PathBuf, PathBuf) {
    let (a, b) = stacked_with(w, b1);
    w.ok(&a, &["switch", "main"]);
    set_line(&a, 5, "m5");
    fs::write(a.join("b.txt"), "main's b\n").unwrap();
    w.commit(&a, "main: line 5 and b.txt");
    w.ok(&a, &["land"]);
    (a, b)
}

#[test]
fn conflicts_stop_it_and_continue_goes_on_after_a_commit_by_hand_too() {
    let w = world();
    let (_, b) = conflicting(&w);
    let tip = w.head(&b, "review/b");
    let out = w.run(&b, &["restack"]);
    let all = exits(&out, 5, "Restack of review/b stopped at");
    assert!(
        all.contains("(\"B1 line 5\"), 1 of 3: 1 file conflicting"),
        "{all}"
    );
    assert!(all.contains("leep restack --continue"), "{all}");
    assert!(!w.has_ref(&b, "review/b-2"), "no ref before the last copy");
    let st = w.ok(&b, &["status"]);
    assert!(
        st.contains("restacking review/b as review/b-2: 0 of 3 copied"),
        "{st}"
    );
    // Resolved, not committed: --continue commits it.
    write_f(&b, &[(2, "a1"), (5, "m5b5")]);
    w.ok(&b, &["resolve", "f.txt"]);
    let all = exits(
        &w.run(&b, &["restack", "--continue"]),
        5,
        "(\"B3 b.txt\"), 3 of 3",
    );
    assert!(!w.has_ref(&b, "review/b-2"));
    // Resolved and committed by hand: --continue takes that commit.
    fs::write(b.join("b.txt"), "main's b\nb\n").unwrap();
    w.ok(&b, &["resolve", "b.txt"]);
    w.ok(&b, &["commit"]);
    let all2 = exits(
        &w.run(&b, &["restack", "--continue"]),
        0,
        "(3 commits copied)",
    );
    assert_eq!(line(&b, 2), "l2", "{all}{all2}");
    assert_eq!(line(&b, 5), "m5b5");
    assert_eq!(
        fs::read_to_string(b.join("b.txt")).unwrap(),
        "main's b\nb\n"
    );
    assert_eq!(w.target(&b), "review/b-2");
    assert_eq!(w.head(&b, "review/b-2"), w.head(&b, "@"));
    assert_eq!(w.head(&b, "review/b"), tip);
    assert!(w.ok(&b, &["status"]).contains("nothing to commit"));
}

/// A commit of the stack changed a file main has moved since, with an
/// edit: the stop names the new path on the side restacked so far, and the
/// commit as the side that changed it (ADR 0147), the right way round for a
/// rebase. A move with an edit is named, not followed.
#[test]
fn a_stop_names_where_main_moved_the_file() {
    let w = world();
    let (a, b) = stacked(&w);
    w.ok(&a, &["switch", "main"]);
    fs::rename(a.join("f.txt"), a.join("g.txt")).unwrap();
    let mut moved = fs::read_to_string(a.join("g.txt")).unwrap();
    moved.push_str("added on main\n");
    fs::write(a.join("g.txt"), moved).unwrap();
    w.commit(&a, "main: move f.txt");
    w.ok(&a, &["land"]);
    let all = exits(&w.run(&b, &["restack"]), 5, "stopped at");
    let l = all
        .lines()
        .find(|l| l.trim_start().starts_with("C f.txt ("))
        .unwrap_or_else(|| panic!("{all}"));
    let (mover, rest) = l
        .split_once("renamed to g.txt on ")
        .and_then(|(_, r)| r.split_once("; "))
        .unwrap_or_else(|| panic!("{l}"));
    assert!(
        mover.contains(" so far, ") && mover.ends_with("% similar"),
        "{l}"
    );
    assert!(
        rest.contains("(review/b) changed it, and that change is not in g.txt"),
        "{l}"
    );
    assert!(!b.join("f.txt").exists(), "the delete is kept");
    let refused = exits(
        &w.run(&b, &["resolve", "f.txt"]),
        5,
        "nothing was marked resolved",
    );
    assert!(
        refused.contains("`leep resolve --theirs f.txt` writes the changed version here"),
        "{refused}"
    );
}

/// `main` after [`stacked`], with f.txt moved to g.txt unchanged.
fn moved_on_main(w: &World, a: &Path) {
    w.ok(a, &["switch", "main"]);
    fs::rename(a.join("f.txt"), a.join("g.txt")).unwrap();
    w.commit(a, "main: move f.txt");
    w.ok(a, &["land"]);
}

/// Main moved f.txt unchanged since the stack was made: each stop on a
/// commit that changed it is followed to g.txt, with nothing left to
/// resolve; a commit and `--continue` go on to the end, and the copy has
/// every change at g.txt and no f.txt (ADR 0147, step 2).
#[test]
fn stops_on_a_file_main_moved_unchanged_are_followed() {
    let w = world();
    let (a, b) = stacked(&w);
    moved_on_main(&w, &a);
    let tip = w.head(&b, "review/b");
    let mut out = w.run(&b, &["--json", "restack"]);
    assert_eq!(out.status.code(), Some(5), "{}", stderr(&out));
    let v: serde_json::Value = serde_json::from_slice(&out.stdout).unwrap();
    assert_eq!(v["followed"][0]["path"], "f.txt", "{v}");
    assert_eq!(v["followed"][0]["to"], "g.txt", "{v}");
    assert_eq!(v["conflicted_count"], 0, "{v}");
    let mut stops = 1;
    loop {
        assert!(!b.join("f.txt").exists());
        w.ok(&b, &["commit"]);
        out = w.run(&b, &["restack", "--continue"]);
        if out.status.code() != Some(5) {
            break;
        }
        let all = exits(&out, 5, "Restack of review/b stopped at");
        assert!(all.contains("F f.txt -> g.txt"), "{all}");
        assert!(
            all.contains(": no conflicts left, 1 file followed to where it was moved"),
            "{all}"
        );
        assert!(!all.contains("0 files conflicting"), "{all}");
        assert!(
            all.contains("Nothing is left to resolve: check g.txt, then `leep restack --continue`"),
            "{all}"
        );
        stops += 1;
        assert!(stops <= 3, "{all}");
    }
    exits(&out, 0, "commits copied");
    assert!(!b.join("f.txt").exists());
    // B1's line 5 and B2's line 2, both at the new path.
    let g = fs::read_to_string(b.join("g.txt")).unwrap();
    let lines: Vec<&str> = g.lines().collect();
    assert_eq!((lines[1], lines[4]), ("l2", "b5"), "{g}");
    assert_eq!(fs::read_to_string(b.join("b.txt")).unwrap(), "b\n");
    assert_eq!(w.target(&b), "review/b-2");
    assert_eq!(w.head(&b, "review/b-2"), w.head(&b, "@"));
    assert_eq!(w.head(&b, "review/b"), tip);
    assert!(w.ok(&b, &["status"]).contains("nothing to commit"));
}

/// `--abort` at a stop that followed a move puts both paths back.
#[test]
fn abort_after_a_follow_puts_back_both_paths() {
    let w = world();
    let (a, b) = stacked(&w);
    moved_on_main(&w, &a);
    let (before, tip, refs) = (files(&b), w.head(&b, "@"), w.refs(&b));
    let all = exits(&w.run(&b, &["restack"]), 5, "stopped at");
    assert!(all.contains("F f.txt -> g.txt"), "{all}");
    exits(
        &w.run(&b, &["restack", "--abort"]),
        0,
        "Gave up the restack of review/b",
    );
    assert_eq!(files(&b), before);
    assert_eq!(w.head(&b, "@"), tip);
    assert_eq!(w.target(&b), "review/b");
    assert_eq!(w.refs(&b), refs);
}

#[test]
fn abort_puts_back_every_file_and_keeps_the_users_own() {
    let w = world();
    let (_, b) = conflicting(&w);
    let (before, tip, refs) = (files(&b), w.head(&b, "@"), w.refs(&b));
    exits(&w.run(&b, &["restack"]), 5, "stopped at");
    // While stopped: an edit of a tracked file, and a file of the user's.
    set_line(&b, 1, "edited");
    fs::write(b.join("notes.txt"), b"mine\x00\xff\n").unwrap();
    let all = exits(
        &w.run(&b, &["restack", "--abort"]),
        0,
        "Gave up the restack of review/b",
    );
    assert!(all.contains("No ref was made."), "{all}");
    let mut want = before;
    want.insert("notes.txt".into(), b"mine\x00\xff\n".to_vec());
    assert_eq!(files(&b), want, "byte for byte, the user's file kept");
    assert_eq!(w.head(&b, "@"), tip);
    assert_eq!(w.target(&b), "review/b");
    assert_eq!(w.refs(&b), refs);
    let st = w.leep.json(&b, &["status"]);
    assert!(
        st.get("restacking").is_none() && st.get("picking").is_none(),
        "{st}"
    );
}

#[test]
fn other_commands_refuse_while_it_is_stopped() {
    let w = world();
    let (_, b) = conflicting(&w);
    exits(&w.run(&b, &["restack"]), 5, "stopped at");
    let refs = w.refs(&b);
    let b1 = w.head(&b, "review/b~2");
    for args in [
        &["land"][..],
        &["land", "--ref", "review/b"],
        &["land", "--ref", "main"],
        &["land", "--squash", "--ref", "main", "-m", "x"],
        &["switch", "review/b"],
        &["switch", "-c", "other"],
        &["merge", "main"],
        &["rebase"],
        &["sync"],
        &["reset"],
        &["reset", "--hard", "--force", "@"],
        &["checkout", "main"],
        &["checkout", "--force", "main"],
        &["cherry-pick", &b1],
        &["cherry-pick", "--abort"],
        &["amend", "-m", "x"],
        &["stash"],
    ] {
        let out = w.run(&b, args);
        let all = exits(
            &out,
            5,
            "a restack of review/b as review/b-2 is stopped here",
        );
        assert!(all.contains("leep restack --continue"), "{args:?}: {all}");
        assert!(all.contains("leep restack --abort"), "{args:?}: {all}");
    }
    assert_eq!(w.refs(&b), refs, "nothing moved");
    // Status says so, and --continue still works after all of that.
    write_f(&b, &[(2, "a1"), (5, "m5b5")]);
    w.ok(&b, &["resolve", "f.txt"]);
    exits(&w.run(&b, &["restack", "--continue"]), 5, "3 of 3");
    w.ok(&b, &["restack", "--abort"]);
}

#[test]
fn a_folder_whose_journal_an_older_leep_dropped_lands_nowhere() {
    let w = world();
    let (_, b) = conflicting(&w);
    exits(&w.run(&b, &["restack"]), 5, "stopped at");
    let refs = w.refs(&b);
    // An older leep rewrites state.json without the field it does not know.
    let path = b.join(".leep/state.json");
    let mut state: serde_json::Value = serde_json::from_slice(&fs::read(&path).unwrap()).unwrap();
    assert!(state.as_object_mut().unwrap().remove("restack").is_some());
    fs::write(&path, serde_json::to_vec(&state).unwrap()).unwrap();
    // It looks like a cherry-pick; its commit goes through, and a plain land
    // or sync from there is refused by the server: the target is no ref.
    write_f(&b, &[(2, "a1"), (5, "m5b5")]);
    w.ok(&b, &["resolve", "f.txt"]);
    w.ok(&b, &["commit"]);
    for args in [&["land"][..], &["sync"]] {
        let out = w.run(&b, args);
        assert_ne!(out.status.code(), Some(0), "{args:?}");
        assert!(
            stderr(&out).contains("restack:review/b-2"),
            "{}",
            stderr(&out)
        );
    }
    assert_eq!(w.refs(&b), refs, "no ref moved");
    // `leep switch review/b` is the way back.
    w.ok(&b, &["switch", "review/b"]);
    assert_eq!(w.target(&b), "review/b");
}

#[test]
fn a_copy_gc_took_is_never_published() {
    let w = world();
    let (_, b) = conflicting(&w);
    // B1 conflicts: resolve it, so B2 is copied and B3 stops it, with two
    // copies made that no ref holds.
    exits(&w.run(&b, &["restack"]), 5, "1 of 3");
    write_f(&b, &[(2, "a1"), (5, "m5b5")]);
    w.ok(&b, &["resolve", "f.txt"]);
    exits(&w.run(&b, &["restack", "--continue"]), 5, "3 of 3");
    // Changeset gc with no grace takes them.
    let gc = server_cmd(
        &w.stores,
        &[
            "gc",
            "--unreachable",
            "--fence",
            "0s",
            "--unsafe-no-fence",
            "--changeset-grace",
            "0",
            "--index-fence",
            "0s",
        ],
    );
    assert_ok(&gc, "gc --unreachable");
    let copy = w.leep.json(&b, &["status"])["base"]
        .as_str()
        .unwrap()
        .to_string();
    assert!(
        !w.run(&b, &["log", "-n", "1", &copy]).status.success(),
        "gc took the copy {copy}"
    );
    fs::write(b.join("b.txt"), "main's b\nb\n").unwrap();
    w.ok(&b, &["resolve", "b.txt"]);
    let all = exits(
        &w.run(&b, &["restack", "--continue"]),
        5,
        "is gone from the server",
    );
    assert!(all.contains("nothing was published"), "{all}");
    assert!(
        !w.has_ref(&b, "review/b-2"),
        "no ref with a hole in its history"
    );
    w.ok(&b, &["restack", "--abort"]);
    assert_eq!(w.target(&b), "review/b");
}

#[test]
fn a_counting_server_finds_where_the_squash_ends_after_the_lower_ref_moved_on() {
    let w = world_with(true, &[]);
    let (_, b, a1) = moved_on(&w);
    let out = w.run(&b, &["restack"]);
    let all = exits(&out, 0, "Restacked review/b onto main as review/b-2");
    assert!(
        all.contains(&format!(
            "the newest {} (\"A1\"), by main's squash",
            &a1[..12]
        )),
        "{all}"
    );
    assert_eq!(
        (line(&b, 2), line(&b, 5), line(&b, 9)),
        ("l2".into(), "b5".into(), "a9".into())
    );
}

/// Run `leep restack ARGS` until it says it paused at `point`, and SIGKILL
/// it there.
fn kill_at(w: &World, wc: &Path, args: &[&str], point: &str) {
    let mut child = w
        .leep
        .cmd(wc)
        .args(args)
        .env("LEEP_DEBUG_RESTACK_PAUSE", point)
        .stdout(Stdio::null())
        .stderr(Stdio::piped())
        .spawn_locked()
        .unwrap();
    let err = std::io::BufReader::new(child.stderr.take().unwrap());
    let mut seen = Vec::new();
    for l in err.lines().map_while(|l| l.ok()) {
        if l.contains(&format!("leep-restack: paused at {point}")) {
            child.kill().unwrap();
            child.wait().unwrap();
            return;
        }
        seen.push(l);
    }
    let status = child.wait().unwrap();
    panic!("never paused at {point} ({status}):\n{}", seen.join("\n"));
}

#[test]
fn killed_at_any_point_it_goes_on_or_gives_up_cleanly() {
    // Clean restacks: killed while copying, after the copies, after the
    // journal, after the ref is made.
    for point in ["copying", "copied", "journal", "created"] {
        for end in ["--continue", "--abort"] {
            let w = world();
            let (_, b) = stacked(&w);
            let (before, tip) = (files(&b), w.head(&b, "@"));
            kill_at(&w, &b, &["restack"], point);
            let journal = w.leep.json(&b, &["status"]).get("restacking").cloned();
            match (point, journal) {
                ("copying" | "copied", None) => {
                    // Nothing local was written: as before, and it runs again.
                    assert_eq!(files(&b), before, "{point}");
                    assert_eq!(w.target(&b), "review/b");
                    assert!(!w.has_ref(&b, "review/b-2"));
                    exits(
                        &w.run(&b, &["restack", end]),
                        1,
                        "no restack is in progress",
                    );
                    exits(&w.run(&b, &["restack"]), 0, "as review/b-2");
                    expect_b_on_main(&b);
                }
                ("journal" | "created", Some(_)) => {
                    // Stopped making the ref: no conflict is named, and
                    // `--continue` is.
                    let all = exits(&w.run(&b, &["land"]), 5, "is stopped here");
                    assert!(all.contains("every copy is made"), "{point}: {all}");
                    assert!(
                        all.contains("`leep restack --continue` finishes it"),
                        "{all}"
                    );
                    assert!(!all.contains("conflict"), "{point}: {all}");
                    let out = w.run(&b, &["status"]);
                    let said = format!("{}{}", stdout(&out), stderr(&out));
                    assert!(said.contains("every copy made"), "{point}: {said}");
                    assert!(!said.contains("conflict"), "{point}: {said}");
                    let made = w.has_ref(&b, "review/b-2");
                    assert_eq!(made, point == "created", "{point}");
                    if end == "--continue" {
                        exits(&w.run(&b, &["restack", end]), 0, "Restacked review/b");
                        expect_b_on_main(&b);
                        assert_eq!(w.head(&b, "review/b-2"), w.head(&b, "@"));
                    } else {
                        let all = exits(&w.run(&b, &["restack", end]), 0, "Gave up");
                        assert_eq!(files(&b), before, "{point}");
                        assert_eq!(w.head(&b, "@"), tip);
                        assert_eq!(w.target(&b), "review/b");
                        // A ref made just before the kill is complete and stays.
                        assert_eq!(all.contains("was already made"), made, "{all}");
                        assert_eq!(w.has_ref(&b, "review/b-2"), made);
                    }
                }
                (p, j) => panic!("{p}: journal {j:?}"),
            }
            assert_eq!(w.head(&b, "review/b"), tip, "the old ref never moves");
        }
    }
    // Stops: killed after the journal and the target are saved, and after
    // the files moved to the copy, before the conflict was written.
    for point in ["stop-journal", "stop-moved"] {
        for end in ["--continue", "--abort"] {
            let w = world();
            let (_, b) = conflicting(&w);
            let (before, tip) = (files(&b), w.head(&b, "@"));
            kill_at(&w, &b, &["restack"], point);
            assert!(w.target(&b).starts_with("restack:"), "{point}");
            let all = exits(&w.run(&b, &["land"]), 5, "is stopped here");
            assert!(all.contains("resolve any conflicts"), "{point}: {all}");
            if end == "--continue" {
                // The commit is copied again and stops again, properly.
                exits(&w.run(&b, &["restack", end]), 5, "1 of 3");
                write_f(&b, &[(2, "a1"), (5, "m5b5")]);
                w.ok(&b, &["resolve", "f.txt"]);
                exits(&w.run(&b, &["restack", end]), 5, "3 of 3");
            }
            w.ok(&b, &["restack", "--abort"]);
            assert_eq!(files(&b), before, "{point} {end}");
            assert_eq!(w.head(&b, "@"), tip);
            assert_eq!(w.target(&b), "review/b");
            assert!(!w.has_ref(&b, "review/b-2"));
        }
    }
}

/// Requests the server answered, any route.
fn answered(metrics: SocketAddr) -> u64 {
    let (_, _, body) = http_get(metrics, "/metrics", None);
    body.lines()
        .filter(|l| l.starts_with("leep_http_requests_total{"))
        .filter_map(|l| l.rsplit(' ').next()?.parse::<f64>().ok())
        .sum::<f64>() as u64
}

#[test]
fn requests_grow_by_two_a_commit() {
    let mut said = Vec::new();
    for n in [1usize, 20, 200] {
        let w = world_with(false, &["--metrics-listen", "127.0.0.1:0"]);
        let metrics = w.server.metrics_addr.unwrap();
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
        for k in 0..n {
            fs::write(b.join(format!("b{}.txt", k % 7)), format!("{k}\n")).unwrap();
            w.commit(&b, &format!("B{k}"));
        }
        w.ok(&b, &["land", "--ref", "review/b"]);
        w.ok(&a, &["land", "--squash", "--ref", "main", "-m", "A squash"]);
        let before = answered(metrics);
        exits(
            &w.run(&b, &["restack"]),
            0,
            &format!(
                "({} copied)",
                if n == 1 {
                    "1 commit".to_string()
                } else {
                    format!("{n} commits")
                }
            ),
        );
        let used = answered(metrics) - before;
        said.push(format!("{n} commits: {used} requests"));
        assert!(
            used <= 20 + 2 * n as u64,
            "{n} commits took {used} requests"
        );
    }
    eprintln!("restack requests: {}", said.join(", "));
}

/// Every JSON document `out` printed on stdout.
fn documents(out: &Output) -> Vec<serde_json::Value> {
    serde_json::Deserializer::from_slice(&out.stdout)
        .into_iter::<serde_json::Value>()
        .map(|d| d.unwrap())
        .collect()
}

/// The one JSON document `out` printed.
#[track_caller]
fn one_document(out: &Output) -> serde_json::Value {
    let docs = documents(out);
    assert_eq!(docs.len(), 1, "{}{}", stdout(out), stderr(out));
    docs.into_iter().next().unwrap()
}

/// [`conflicting`], and main deletes `a.txt`, which B still has: the stop's
/// folder has no `a.txt`.
fn conflicting_without_a(w: &World) -> (PathBuf, PathBuf) {
    let (a, b) = conflicting(w);
    fs::remove_file(a.join("a.txt")).unwrap();
    w.commit(&a, "main: no a.txt");
    w.ok(&a, &["land"]);
    (a, b)
}

#[test]
fn abort_refuses_to_write_over_what_the_restack_did_not_write() {
    let w = world();
    let (_, b) = conflicting_without_a(&w);
    let (before, tip) = (files(&b), w.head(&b, "@"));
    exits(&w.run(&b, &["restack"]), 5, "1 of 3");
    assert!(!b.join("a.txt").exists(), "the copy's base has no a.txt");
    // A file of the user's where B has one, and an edit of a file the stop
    // did not write.
    fs::write(b.join("a.txt"), b"the user's a\x00\n").unwrap();
    fs::write(b.join("b.txt"), b"the user's b\n").unwrap();
    let stopped = files(&b);
    let all = exits(&w.run(&b, &["restack", "--abort"]), 1, "nothing changed");
    assert!(all.contains("a.txt") && all.contains("b.txt"), "{all}");
    assert!(!all.contains("f.txt"), "f.txt is the stop's own: {all}");
    assert_eq!(files(&b), stopped, "not a byte changed");
    assert!(w.leep.json(&b, &["status"]).get("restacking").is_some());
    // Moved out of the way, the abort goes through.
    fs::remove_file(b.join("a.txt")).unwrap();
    w.ok(&b, &["restore", "b.txt"]);
    exits(&w.run(&b, &["restack", "--abort"]), 0, "Gave up");
    assert_eq!(files(&b), before);
    assert_eq!(w.head(&b, "@"), tip);
}

#[test]
fn abort_names_the_commits_made_while_it_was_stopped() {
    let w = world();
    let (_, b) = conflicting(&w);
    let (before, tip) = (files(&b), w.head(&b, "@"));
    // A commit by hand of the resolution and a file of the user's.
    exits(&w.run(&b, &["restack"]), 5, "1 of 3");
    write_f(&b, &[(2, "a1"), (5, "m5b5")]);
    w.ok(&b, &["resolve", "f.txt"]);
    fs::write(b.join("notes.txt"), "my notes\n").unwrap();
    let mine = w.commit(&b, "resolution and notes");
    // Killed once it has saved the entry for `leep branch --left`: the id
    // is there, and --abort finishes.
    kill_at(&w, &b, &["restack", "--abort"], "abort-saved");
    let state: serde_json::Value =
        serde_json::from_slice(&fs::read(b.join(".leep/state.json")).unwrap()).unwrap();
    assert!(state.get("restack").is_some(), "{state}");
    assert_eq!(state["left_behind"][0]["id"], mine.as_str(), "{state}");
    let all = exits(&w.run(&b, &["restack", "--abort"]), 0, "Gave up");
    assert!(all.contains(&mine[..12]), "{all}");
    assert!(all.contains("leep branch --left"), "{all}");
    assert_eq!(files(&b), before);
    assert_eq!(w.head(&b, "@"), tip);
    let left = w.ok(&b, &["branch", "--left"]);
    assert!(left.contains(&mine[..12]), "{left}");
    // A resolution --continue committed, given up at a later stop: named in
    // the JSON too.
    exits(&w.run(&b, &["restack"]), 5, "1 of 3");
    write_f(&b, &[(2, "a1"), (5, "m5b5")]);
    w.ok(&b, &["resolve", "f.txt"]);
    exits(&w.run(&b, &["restack", "--continue"]), 5, "3 of 3");
    let resolution = w.head(&b, "@~1");
    let doc = one_document(&w.run(&b, &["--json", "restack", "--abort"]));
    let kept: Vec<&str> = doc["kept"]
        .as_array()
        .unwrap_or_else(|| panic!("{doc}"))
        .iter()
        .map(|v| v.as_str().unwrap())
        .collect();
    assert_eq!(kept, [resolution.as_str()], "{doc}");
    assert_eq!(files(&b), before);
}

#[test]
fn continue_refuses_files_neither_the_commit_nor_the_restack_touched() {
    let w = world();
    let (_, b) = conflicting(&w);
    exits(&w.run(&b, &["restack"]), 5, "1 of 3");
    write_f(&b, &[(2, "a1"), (5, "m5b5")]);
    w.ok(&b, &["resolve", "f.txt"]);
    fs::write(b.join("scratch.txt"), "not for the copy\n").unwrap();
    let base = w.head(&b, "@");
    let all = exits(&w.run(&b, &["restack", "--continue"]), 1, "scratch.txt");
    assert!(!all.contains("f.txt"), "{all}");
    assert_eq!(w.head(&b, "@"), base, "nothing committed");
    assert!(b.join("scratch.txt").exists());
    // Gone, --continue goes on, and the copy never holds it.
    fs::remove_file(b.join("scratch.txt")).unwrap();
    exits(&w.run(&b, &["restack", "--continue"]), 5, "3 of 3");
    fs::write(b.join("b.txt"), "main's b\nb\n").unwrap();
    w.ok(&b, &["resolve", "b.txt"]);
    exits(&w.run(&b, &["restack", "--continue"]), 0, "Restacked");
    let cat = w.run(&b, &["cat", "review/b-2", "scratch.txt"]);
    assert!(!cat.status.success(), "{}", stdout(&cat));
}

#[test]
fn killed_while_a_stop_writes_its_files_abort_cleans_up() {
    for (point, end) in [
        ("stop-moving:f.txt", "--continue"),
        ("stop-moving:f.txt", "--abort"),
        ("stop-writing:f.txt", "--continue"),
        ("stop-writing:f.txt", "--abort"),
    ] {
        let w = world();
        let (a, b) = conflicting(&w);
        // A file B lacks, written by the move to the copy's base.
        fs::write(a.join("c.txt"), "main's c\n").unwrap();
        w.commit(&a, "main: c.txt");
        w.ok(&a, &["land"]);
        let (before, tip) = (files(&b), w.head(&b, "@"));
        kill_at(&w, &b, &["restack"], point);
        if end == "--continue" {
            let all = exits(&w.run(&b, &["restack", end]), 1, "leep restack --abort");
            assert!(!all.contains("checkout --force"), "{point}: {all}");
        }
        exits(&w.run(&b, &["restack", "--abort"]), 0, "Gave up");
        assert_eq!(files(&b), before, "{point} {end}");
        assert_eq!(w.head(&b, "@"), tip);
        assert_eq!(w.target(&b), "review/b");
        assert!(!w.has_ref(&b, "review/b-2"));
    }
}

#[test]
fn commands_that_move_refs_refuse_while_it_is_stopped() {
    let w = world();
    let (_, b) = conflicting(&w);
    exits(&w.run(&b, &["restack"]), 5, "stopped at");
    let refs = w.refs(&b);
    let ws = w.root.join("ws");
    for args in [
        &["branch", "-D", "review/b"][..],
        &["branch", "-d", "review/b"],
        &["branch", "other"],
        &["tag", "t1"],
        &["undo"],
        &["undo", "review/b"],
        &["workspace", "add", "-c", "other", ws.to_str().unwrap()],
        &["workspace", "add", ws.to_str().unwrap()],
    ] {
        let out = w.run(&b, args);
        let all = exits(
            &out,
            5,
            "a restack of review/b as review/b-2 is stopped here",
        );
        assert!(all.contains("leep restack --abort"), "{args:?}: {all}");
    }
    assert_eq!(w.refs(&b), refs, "nothing moved");
    assert!(!ws.exists());
}

#[test]
fn abort_goes_back_to_the_old_tip_when_the_branch_was_deleted_or_moved() {
    for moved in [false, true] {
        let w = world();
        let (a, b) = conflicting(&w);
        let (before, tip) = (files(&b), w.head(&b, "@"));
        exits(&w.run(&b, &["restack"]), 5, "stopped at");
        let says = if moved {
            w.ok(&a, &["switch", "review/b"]);
            fs::write(a.join("late.txt"), "late\n").unwrap();
            w.commit(&a, "B4 late");
            w.ok(&a, &["land", "--ref", "review/b"]);
            format!(
                "review/b moved meanwhile to {}",
                &w.head(&a, "review/b")[..12]
            )
        } else {
            w.ok(&a, &["branch", "-D", "review/b"]);
            "review/b was deleted meanwhile".to_string()
        };
        let all = exits(&w.run(&b, &["restack", "--abort"]), 0, &says);
        assert!(all.contains(&tip[..12]), "{all}");
        assert_eq!(files(&b), before, "moved: {moved}");
        assert_eq!(w.head(&b, "@"), tip);
        assert_eq!(w.target(&b), "review/b");
    }
}

#[test]
fn json_gives_one_document_a_run_saying_what_it_took() {
    let w = world();
    let (_, b) = conflicting(&w);
    let a1 = w.head(&b, "review/b~3");
    let doc = one_document(&w.run(&b, &["--json", "restack"]));
    assert_eq!(doc["status"], "conflicts", "{doc}");
    assert_eq!(doc["held"], a1.as_str(), "{doc}");
    assert_eq!(doc["taken"], 1, "{doc}");
    assert_eq!(doc["confirmed"], true, "{doc}");
    assert!(doc["how"].as_str().unwrap().contains("its tree"), "{doc}");
    write_f(&b, &[(2, "a1"), (5, "m5b5")]);
    w.ok(&b, &["resolve", "f.txt"]);
    let doc = one_document(&w.run(&b, &["--json", "restack", "--continue"]));
    assert_eq!(doc["status"], "conflicts", "{doc}");
    fs::write(b.join("b.txt"), "main's b\nb\n").unwrap();
    w.ok(&b, &["resolve", "b.txt"]);
    let doc = one_document(&w.run(&b, &["--json", "restack", "--continue"]));
    assert_eq!(doc["status"], "restacked", "{doc}");
    assert_eq!(doc["held"], a1.as_str(), "{doc}");
    assert_eq!(doc["taken"], 1, "{doc}");
    assert_eq!(doc["confirmed"], true, "{doc}");
    assert!(doc.get("taken_ids").is_none(), "{doc}");

    // Unconfirmed --after and --force: the ids taken are listed, and the
    // note goes to stderr.
    drop(w);
    let w = world();
    let (_, b, a1) = moved_on(&w);
    let b1 = w.head(&b, "review/b~1");
    let out = w.run(&b, &["--json", "restack", "--after", &b1]);
    let doc = one_document(&out);
    assert_eq!(doc["confirmed"], false, "{doc}");
    let ids: Vec<&str> = doc["taken_ids"]
        .as_array()
        .unwrap_or_else(|| panic!("{doc}"))
        .iter()
        .map(|v| v.as_str().unwrap())
        .collect();
    assert_eq!(ids, [b1.as_str(), a1.as_str()], "{doc}");
    assert!(
        stderr(&out).contains("note: nothing on main confirms --after"),
        "{}",
        stderr(&out)
    );
    drop(w);
    let w = world();
    let (_, b) = stacked(&w);
    let b1 = w.head(&b, "review/b~2");
    let out = w.run(&b, &["--json", "restack", "--after", &b1, "--force"]);
    let doc = one_document(&out);
    assert_eq!(doc["forced"], true, "{doc}");
    assert_eq!(doc["taken_ids"].as_array().map(Vec::len), Some(2), "{doc}");
    assert!(stderr(&out).contains("--force"), "{}", stderr(&out));
}

#[test]
fn many_commits_by_hand_are_no_copy_gone() {
    let w = world();
    let (_, b) = conflicting(&w);
    exits(&w.run(&b, &["restack"]), 5, "1 of 3");
    write_f(&b, &[(2, "a1"), (5, "m5b5")]);
    w.ok(&b, &["resolve", "f.txt"]);
    w.commit(&b, "resolution");
    for k in 0..200 {
        fs::write(b.join("hand.txt"), format!("{k}\n")).unwrap();
        w.commit(&b, &format!("hand {k}"));
    }
    exits(&w.run(&b, &["restack", "--continue"]), 5, "3 of 3");
    fs::write(b.join("b.txt"), "main's b\nb\n").unwrap();
    w.ok(&b, &["resolve", "b.txt"]);
    exits(&w.run(&b, &["restack", "--continue"]), 0, "Restacked");
    assert_eq!(fs::read_to_string(b.join("hand.txt")).unwrap(), "199\n");
}

/// Where `--abort` is killed in the tests.
const ABORT_POINTS: &[&str] = &[
    "abort-saved",
    "abort-removed",
    "abort-materialize:f.txt",
    "abort-materialized",
];

#[test]
fn a_killed_abort_never_lets_continue_drop_a_commit() {
    for point in ABORT_POINTS {
        // B1 adds n.txt too: its stop writes a new file.
        let w = world();
        let (_, b) = conflicting_with(&w, &[("n.txt", "n\n")]);
        let (before, tip) = (files(&b), w.head(&b, "@"));
        exits(&w.run(&b, &["restack"]), 5, "1 of 3");
        assert!(b.join("n.txt").exists());
        write_f(&b, &[(2, "a1"), (5, "m5b5")]);
        w.ok(&b, &["resolve", "f.txt"]);
        kill_at(&w, &b, &["restack", "--abort"], point);
        let base = w.head(&b, "@");
        let all = exits(
            &w.run(&b, &["restack", "--continue"]),
            1,
            "leep restack --abort",
        );
        assert!(all.contains("--abort"), "{point}: {all}");
        assert_eq!(w.head(&b, "@"), base, "{point}: nothing committed");
        exits(&w.run(&b, &["restack", "--abort"]), 0, "Gave up");
        assert_eq!(files(&b), before, "{point}");
        assert_eq!(w.head(&b, "@"), tip);
        assert_eq!(w.target(&b), "review/b");
        assert!(!w.has_ref(&b, "review/b-2"));
    }
}

#[test]
fn abort_never_writes_over_an_ignored_file() {
    let w = world();
    let (a, b) = conflicting_without_a(&w);
    // main ignores a.txt, which B still has.
    fs::write(a.join(".gitignore"), "a.txt\n").unwrap();
    w.commit(&a, "main: ignore a.txt");
    w.ok(&a, &["land"]);
    exits(&w.run(&b, &["restack"]), 5, "1 of 3");
    assert!(!b.join("a.txt").exists());
    fs::write(b.join("a.txt"), "the user's ignored a\n").unwrap();
    let stopped = files(&b);
    let all = exits(&w.run(&b, &["restack", "--abort"]), 1, "nothing changed");
    assert!(all.contains("a.txt"), "{all}");
    assert_eq!(files(&b), stopped);
    fs::remove_file(b.join("a.txt")).unwrap();
    exits(&w.run(&b, &["restack", "--abort"]), 0, "Gave up");
}

#[test]
fn abort_keeps_a_file_the_stop_never_wrote() {
    // Killed before the stop wrote anything: n.txt, which it was going to
    // write, is the user's when they make it.
    let w = world();
    let (_, b) = conflicting_with(&w, &[("n.txt", "n\n")]);
    kill_at(&w, &b, &["restack"], "stop-writing:f.txt");
    assert!(!b.join("n.txt").exists());
    fs::write(b.join("n.txt"), "the user's n\n").unwrap();
    let all = exits(&w.run(&b, &["restack", "--abort"]), 1, "nothing changed");
    assert!(all.contains("n.txt"), "{all}");
    assert_eq!(
        fs::read_to_string(b.join("n.txt")).unwrap(),
        "the user's n\n"
    );
    fs::remove_file(b.join("n.txt")).unwrap();
    exits(&w.run(&b, &["restack", "--abort"]), 0, "Gave up");
}

/// Run `restack --abort` in `b`, and call `meanwhile` once it has looked
/// at the disk, before it writes. Returns its exit code and stderr.
fn abort_with(w: &World, b: &Path, meanwhile: impl FnOnce()) -> (Option<i32>, String) {
    let mut child = w
        .leep
        .cmd(b)
        .args(["restack", "--abort"])
        .env("LEEP_DEBUG_RESTACK_WAIT", "abort-checked")
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn_locked()
        .unwrap();
    let mut err = std::io::BufReader::new(child.stderr.take().unwrap());
    let mut seen = String::new();
    loop {
        let mut l = String::new();
        assert!(err.read_line(&mut l).unwrap() > 0, "never waited: {seen}");
        seen.push_str(&l);
        if l.contains("leep-restack: waiting at abort-checked") {
            break;
        }
    }
    meanwhile();
    use std::io::{Read, Write};
    child.stdin.take().unwrap().write_all(b"\n").unwrap();
    err.read_to_string(&mut seen).unwrap();
    (child.wait().unwrap().code(), seen)
}

#[test]
fn an_edit_made_between_the_check_and_the_write_stops_the_abort() {
    let w = world();
    let (_, b) = conflicting(&w);
    exits(&w.run(&b, &["restack"]), 5, "1 of 3");
    // b.txt is main's, which the stop did not write: edited now.
    let (code, seen) = abort_with(&w, &b, || {
        fs::write(b.join("b.txt"), "edited meanwhile\n").unwrap();
    });
    assert_ne!(code, Some(0), "{seen}");
    assert_eq!(
        fs::read_to_string(b.join("b.txt")).unwrap(),
        "edited meanwhile\n",
        "{seen}"
    );
    w.ok(&b, &["restore", "b.txt"]);
    exits(&w.run(&b, &["restack", "--abort"]), 0, "Gave up");
}

#[test]
fn a_file_put_in_the_way_after_the_check_is_named_with_a_way_past_it() {
    let w = world();
    let (_, b) = conflicting_without_a(&w);
    exits(&w.run(&b, &["restack"]), 5, "1 of 3");
    let (code, seen) = abort_with(&w, &b, || {
        fs::write(b.join("a.txt"), "the user's a\n").unwrap();
    });
    assert_eq!(code, Some(1), "{seen}");
    assert!(
        seen.contains("untracked file a.txt would be overwritten") && !seen.contains("--force"),
        "{seen}"
    );
    assert!(seen.contains("move it out"), "{seen}");
    assert_eq!(
        fs::read_to_string(b.join("a.txt")).unwrap(),
        "the user's a\n"
    );
    fs::rename(b.join("a.txt"), b.join("../a-moved.txt")).unwrap();
    exits(&w.run(&b, &["restack", "--abort"]), 0, "Gave up");
}

#[test]
fn a_folder_put_where_the_abort_takes_the_branchs_file_stops_it_before_any_write() {
    let w = world();
    let (_, b) = conflicting_with(&w, &[("a.txt", "b's a\n")]);
    exits(&w.run(&b, &["restack"]), 5, "1 of 3");
    let f = fs::read_to_string(b.join("f.txt")).unwrap();
    let (code, seen) = abort_with(&w, &b, || {
        fs::remove_file(b.join("a.txt")).unwrap();
        fs::create_dir(b.join("a.txt")).unwrap();
        fs::write(b.join("a.txt/x"), "the user's x\n").unwrap();
    });
    assert_eq!(code, Some(1), "{seen}");
    assert!(
        seen.contains("a.txt is a folder where the branch has a file")
            && seen.contains("nothing was written"),
        "{seen}"
    );
    assert_eq!(fs::read_to_string(b.join("f.txt")).unwrap(), f, "{seen}");
    assert_eq!(
        fs::read_to_string(b.join("a.txt/x")).unwrap(),
        "the user's x\n"
    );
    fs::rename(b.join("a.txt"), b.join("../a-moved")).unwrap();
    exits(&w.run(&b, &["restack", "--abort"]), 0, "Gave up");
}

#[test]
fn a_ref_on_a_copy_is_refused_however_the_copy_is_named() {
    let w = world();
    let (_, b) = conflicting(&w);
    exits(&w.run(&b, &["restack"]), 5, "1 of 3");
    write_f(&b, &[(2, "a1"), (5, "m5b5")]);
    w.ok(&b, &["resolve", "f.txt"]);
    exits(&w.run(&b, &["restack", "--continue"]), 5, "3 of 3");
    let first = w.head(&b, "@~1");
    let refs = w.refs(&b);
    let ws = w.root.join("ws");
    for args in [
        &["branch", "x", "@"][..],
        &["branch", "x", &first],
        &["tag", "t", "@"],
        &[
            "workspace",
            "add",
            "-c",
            "y",
            "--at",
            "@",
            ws.to_str().unwrap(),
        ],
    ] {
        exits(
            &w.run(&b, args),
            5,
            "a restack of review/b as review/b-2 is stopped here",
        );
    }
    assert_eq!(w.refs(&b), refs, "nothing made");
    assert!(!ws.exists());
    // Another revision is fine.
    w.ok(&b, &["branch", "other", "main"]);
    assert!(w.has_ref(&b, "other"));
}

#[test]
fn each_way_past_a_refused_abort_works() {
    // An edit of a tracked file the stop did not write: restored, or moved
    // out, which leaves it deleted.
    for way in ["restore", "move out"] {
        let w = world();
        let (_, b) = conflicting(&w);
        let before = files(&b);
        exits(&w.run(&b, &["restack"]), 5, "1 of 3");
        fs::write(b.join("b.txt"), "the user's b\n").unwrap();
        let all = exits(&w.run(&b, &["restack", "--abort"]), 1, "b.txt");
        assert!(all.contains("leep restore b.txt"), "{all}");
        if way == "restore" {
            w.ok(&b, &["restore", "b.txt"]);
        } else {
            fs::remove_file(b.join("b.txt")).unwrap();
        }
        exits(&w.run(&b, &["restack", "--abort"]), 0, "Gave up");
        assert_eq!(files(&b), before, "{way}");
    }
    // A file of the user's where B has one: moved out.
    let w = world();
    let (_, b) = conflicting_without_a(&w);
    exits(&w.run(&b, &["restack"]), 5, "1 of 3");
    fs::write(b.join("a.txt"), "the user's a\n").unwrap();
    let all = exits(&w.run(&b, &["restack", "--abort"]), 1, "a.txt");
    assert!(all.contains("move a.txt out"), "{all}");
    fs::remove_file(b.join("a.txt")).unwrap();
    exits(&w.run(&b, &["restack", "--abort"]), 0, "Gave up");
    // A change committed by hand to a file the stop did not write: no
    // refusal, and the commit is named.
    let w = world();
    let (_, b) = conflicting(&w);
    let before = files(&b);
    exits(&w.run(&b, &["restack"]), 5, "1 of 3");
    write_f(&b, &[(2, "a1"), (5, "m5b5")]);
    w.ok(&b, &["resolve", "f.txt"]);
    fs::write(b.join("b.txt"), "the user's b\n").unwrap();
    let mine = w.commit(&b, "resolution and b");
    let all = exits(&w.run(&b, &["restack", "--abort"]), 0, "Gave up");
    assert!(all.contains(&mine[..12]), "{all}");
    assert_eq!(files(&b), before);
}

/// Whether the file system under `dir` folds case.
fn folds_case(dir: &Path) -> bool {
    let p = dir.join("case-probe");
    fs::write(&p, "").unwrap();
    let folds = dir.join("CASE-PROBE").exists();
    fs::remove_file(p).unwrap();
    folds
}

#[test]
fn where_case_folds_a_users_file_spelled_otherwise_is_kept() {
    let w = world();
    if !folds_case(&w.root) {
        eprintln!("skipped: this file system keeps case apart");
        return;
    }
    let (_, b) = conflicting_without_a(&w);
    exits(&w.run(&b, &["restack"]), 5, "1 of 3");
    // B's a.txt would be written over A.TXT, which is the same file here.
    fs::write(b.join("A.TXT"), "the user's A\n").unwrap();
    let all = exits(&w.run(&b, &["restack", "--abort"]), 1, "nothing changed");
    assert!(all.to_lowercase().contains("a.txt"), "{all}");
    assert_eq!(
        fs::read_to_string(b.join("A.TXT")).unwrap(),
        "the user's A\n"
    );
    fs::remove_file(b.join("A.TXT")).unwrap();
    exits(&w.run(&b, &["restack", "--abort"]), 0, "Gave up");
}

#[test]
fn abort_finishes_where_the_stop_wrote_what_the_branch_has() {
    // B1 changes a.txt and line 5 of f.txt; only f.txt conflicts, and
    // nothing later on B touches a.txt: the stop writes B's a.txt.
    let w = world();
    let (_, b) = conflicting_with(&w, &[("a.txt", "b's a\n")]);
    let (before, tip) = (files(&b), w.head(&b, "@"));
    exits(&w.run(&b, &["restack"]), 5, "1 of 3");
    assert_eq!(fs::read_to_string(b.join("a.txt")).unwrap(), "b's a\n");
    let all = exits(&w.run(&b, &["restack", "--abort"]), 0, "Gave up");
    assert!(all.contains("(1 change discarded: f.txt)"), "{all}");
    assert_eq!(files(&b), before);
    assert_eq!(w.head(&b, "@"), tip);
    assert!(w.ok(&b, &["status"]).contains("nothing to commit"));
}

#[test]
fn an_abort_run_again_names_an_edit_it_throws_away_since_the_first_run() {
    // n.txt is the stop's, as B has it, so the first run has nothing to
    // throw away there; the user edits it before the second run.
    let w = world();
    let (_, b) = conflicting_with(&w, &[("n.txt", "n\n")]);
    exits(&w.run(&b, &["restack"]), 5, "1 of 3");
    kill_at(&w, &b, &["restack", "--abort"], "abort-saved");
    fs::write(b.join("n.txt"), "the user's n\n").unwrap();
    let all = exits(&w.run(&b, &["restack", "--abort"]), 0, "Gave up");
    assert!(all.contains("(2 changes discarded: f.txt, n.txt)"), "{all}");
    assert_eq!(fs::read_to_string(b.join("n.txt")).unwrap(), "n\n");
}

#[test]
fn continue_names_a_file_the_copy_added_where_an_ignore_rule_matches() {
    // B1 adds n.txt, which main ignores: the copy still takes it in, as B1
    // has it, and says so.
    let w = world();
    let (a, b) = conflicting_with(&w, &[("n.txt", "n\n")]);
    fs::write(a.join(".gitignore"), "n.txt\n").unwrap();
    w.commit(&a, "main: ignore n.txt");
    w.ok(&a, &["land"]);
    exits(&w.run(&b, &["restack"]), 5, "1 of 3");
    write_f(&b, &[(2, "a1"), (5, "m5b5")]);
    w.ok(&b, &["resolve", "f.txt"]);
    let out = w.run(&b, &["--json", "restack", "--continue"]);
    let all = exits(&out, 5, "\"conflicts\"");
    let err = stderr(&out);
    let note: Vec<&str> = err.lines().filter(|l| l.contains("ignore rule")).collect();
    assert_eq!(
        note,
        ["note: this commit takes in n.txt, which an ignore rule matches: the restack added it"],
        "{all}"
    );
    let doc: serde_json::Value = serde_json::from_str(&stdout(&out)).unwrap();
    assert_eq!(doc["ignored_paths"], serde_json::json!(["n.txt"]), "{doc}");
    // The next run commits nothing of the kind, and names nothing.
    fs::write(b.join("b.txt"), "main's b\nb\n").unwrap();
    w.ok(&b, &["resolve", "b.txt"]);
    let out = w.run(&b, &["--json", "restack", "--continue"]);
    let all = exits(&out, 0, "");
    assert!(!all.contains("ignore rule"), "{all}");
    let doc: serde_json::Value = serde_json::from_str(&stdout(&out)).unwrap();
    assert!(doc.get("ignored_paths").is_none(), "{doc}");
    assert_eq!(w.ok(&b, &["cat", "review/b-2", "n.txt"]), "n\n");
}

/// Whether `p` is executable.
fn is_exec(p: &Path) -> bool {
    use std::os::unix::fs::PermissionsExt;
    fs::metadata(p).unwrap().permissions().mode() & 0o111 != 0
}

fn set_exec(p: &Path, on: bool) {
    use std::os::unix::fs::PermissionsExt;
    let mode = if on { 0o755 } else { 0o644 };
    fs::set_permissions(p, fs::Permissions::from_mode(mode)).unwrap();
}

#[test]
fn abort_takes_a_mode_change_of_what_the_stop_wrote_as_an_edit() {
    // The stop wrote B's a.txt; made executable since, it holds B's content
    // but not B's file, so it is thrown away with the stop and named,
    // not taken as B's.
    let w = world();
    let (_, b) = conflicting_with(&w, &[("a.txt", "b's a\n")]);
    let before = files(&b);
    exits(&w.run(&b, &["restack"]), 5, "1 of 3");
    set_exec(&b.join("a.txt"), true);
    let all = exits(&w.run(&b, &["restack", "--abort"]), 0, "Gave up");
    assert!(all.contains("(2 changes discarded: a.txt, f.txt)"), "{all}");
    assert_eq!(files(&b), before);
    assert!(!is_exec(&b.join("a.txt")));
    assert!(w.ok(&b, &["status"]).contains("nothing to commit"));
}

#[test]
fn abort_refuses_to_take_a_mode_change_after_a_cut_off_stop_as_the_branchs() {
    // Killed before the stop wrote f.txt: a.txt holds B's content, written
    // by it, but the user made it executable, which is not what it wrote.
    let w = world();
    let (_, b) = conflicting_with(&w, &[("a.txt", "b's a\n")]);
    kill_at(&w, &b, &["restack"], "stop-writing:f.txt");
    assert_eq!(fs::read_to_string(b.join("a.txt")).unwrap(), "b's a\n");
    set_exec(&b.join("a.txt"), true);
    let all = exits(&w.run(&b, &["restack", "--abort"]), 1, "nothing changed");
    assert!(all.contains("a.txt"), "{all}");
    assert!(is_exec(&b.join("a.txt")), "kept as the user left it");
    set_exec(&b.join("a.txt"), false);
    exits(&w.run(&b, &["restack", "--abort"]), 0, "Gave up");
    assert!(w.ok(&b, &["status"]).contains("nothing to commit"));
}

/// Three levels on a counting server: C on B on A. A lands as a squash,
/// then B is restacked and its copies land as a squash. The squash rows
/// know only A's squash; main's tree equal to B's tip is above it in C's
/// own history, so C's restack takes B's tip and says why. A guess below
/// that still needs --force.
#[test]
fn a_third_level_takes_the_equal_tree_above_where_the_squash_rows_end() {
    let w = world_with(true, &[]);
    let (a, b) = stacked(&w);
    let a1 = w.head(&a, "review/a");
    let c = w.wc("c");
    w.ok(&c, &["switch", "review/b"]);
    let b_tip = w.head(&c, "@");
    w.ok(&c, &["switch", "-c", "review/c"]);
    set_line(&c, 9, "c9");
    fs::remove_file(c.join("b.txt")).unwrap();
    w.commit(&c, "C1 drop b.txt");
    w.ok(&c, &["land", "--ref", "review/c"]);
    w.ok(&b, &["restack"]);
    w.ok(
        &b,
        &[
            "land", "--squash", "--exact", "--ref", "main", "-m", "B squash",
        ],
    );

    exits(&w.run(&c, &["restack", "--after", &a1]), 1, "is not where");
    let out = w.run(&c, &["restack"]);
    let all = exits(&out, 0, "Restacked review/c onto main as review/c-2");
    assert!(
        all.contains(&format!(
            "the newest {} (\"B3 b.txt\"), by its tree, equal to main's",
            &b_tip[..12]
        )),
        "{all}"
    );
    assert!(all.contains("above where by main's squash"), "{all}");
    assert!(all.contains(&format!("it ends ({})", &a1[..12])), "{all}");
    assert!(!c.join("b.txt").exists());
    assert_eq!((line(&c, 2), line(&c, 9)), ("l2".into(), "c9".into()));
}
