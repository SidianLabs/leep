//! `leep status` counting the branch's own commits: the commits on the
//! base's first-parent chain that neither the target nor `main` holds,
//! from one small page of the base's log (two at most), sent once with a
//! short limit, and today's generation counts when that cannot say.

mod common;

use std::path::Path;
use std::process::{Command, Output};
use std::time::{Duration, Instant};

use common::Mock;
use leep_core::{Changeset, ChangesetId, FileKind};

struct Leep {
    cache: tempfile::TempDir,
}

impl Leep {
    fn new() -> Leep {
        Leep {
            cache: tempfile::tempdir().unwrap(),
        }
    }

    fn run(&self, dir: &Path, args: &[&str]) -> Output {
        let mut c = Command::new(env!("CARGO_BIN_EXE_leep"));
        for (k, _) in std::env::vars() {
            if k.starts_with("LEEP_") {
                c.env_remove(k);
            }
        }
        c.current_dir(dir)
            .env("LEEP_CACHE_DIR", self.cache.path())
            .env("LEEP_AUTHOR", "tester")
            .env("NO_COLOR", "1")
            .args(args)
            .output()
            .unwrap()
    }

    fn ok(&self, dir: &Path, args: &[&str]) -> String {
        let out = self.run(dir, args);
        assert!(
            out.status.success(),
            "{args:?}: {}",
            String::from_utf8_lossy(&out.stderr)
        );
        String::from_utf8_lossy(&out.stdout).into_owned()
    }

    fn json(&self, dir: &Path, args: &[&str]) -> serde_json::Value {
        let mut all = vec!["--json"];
        all.extend_from_slice(args);
        serde_json::from_str(&self.ok(dir, &all)).unwrap()
    }
}

/// A history built straight into the mock: commits with no changes of
/// their own, so any shape of parents is cheap.
struct Graph<'a> {
    mock: &'a Mock,
    n: u32,
}

impl Graph<'_> {
    fn new(mock: &Mock) -> Graph<'_> {
        mock.seed(None, &[("a.txt", "a\n", FileKind::Regular)], &[]);
        Graph { mock, n: 0 }
    }

    fn root(&self) -> ChangesetId {
        self.mock.data.lock().unwrap().refs["main"]
    }

    fn commit(&mut self, parents: &[ChangesetId]) -> ChangesetId {
        self.n += 1;
        self.mock.data.lock().unwrap().insert(Changeset {
            parents: parents.to_vec(),
            author: "t".into(),
            timestamp: self.n as i64,
            message: format!("c{}", self.n),
            changes: Default::default(),
            extra: Default::default(),
        })
    }

    /// `n` commits in a line on `from`; the last one.
    fn line(&mut self, from: ChangesetId, n: usize) -> ChangesetId {
        (0..n).fold(from, |at, _| self.commit(&[at]))
    }

    fn set(&self, name: &str, at: ChangesetId) {
        self.mock.data.lock().unwrap().refs.insert(name.into(), at);
    }
}

/// A working copy targeting `target` whose base is `at`.
fn at(leep: &Leep, mock: &Mock, target: &str, at: ChangesetId) -> tempfile::TempDir {
    let wc = tempfile::tempdir().unwrap();
    leep.ok(
        wc.path(),
        &["--server", &mock.url, "init", "--ref", target, "."],
    );
    leep.ok(wc.path(), &["checkout", &at.to_string()]);
    wc
}

fn logs(mock: &Mock) -> usize {
    let d = mock.data.lock().unwrap();
    d.queries.iter().filter(|(p, _)| p == "log").count()
}

/// The `limit` of the last log request.
fn last_limit(mock: &Mock) -> usize {
    let d = mock.data.lock().unwrap();
    let (_, q) = d.queries.iter().rfind(|(p, _)| p == "log").unwrap();
    let l = q
        .split('&')
        .find_map(|kv| kv.strip_prefix("limit="))
        .unwrap();
    l.parse().unwrap()
}

/// review/x forked from main, 3 commits pushed; main moved on by 20; then
/// two more local commits and a merge of main. The merge counts once and
/// brings nothing: 3 of its own. `ahead_not_on_main` keeps its generation
/// formula, which sees only the merge on top of main.
#[test]
fn a_merge_of_main_counts_once_with_the_commits_before_it() {
    let (leep, mock) = (Leep::new(), Mock::start());
    let mut g = Graph::new(&mock);
    let root = g.root();
    let pushed = g.line(root, 3);
    let main = g.line(root, 20);
    let local = g.line(pushed, 2);
    let merge = g.commit(&[local, main]);
    g.set("main", main);
    g.set("review/x", pushed);
    let wc = at(&leep, &mock, "review/x", merge);
    let before = logs(&mock);
    let st = leep.json(wc.path(), &["status"]);
    assert_eq!(st["ahead"], 18, "{st}");
    assert_eq!(st["ahead_not_on_main"], 1, "{st}");
    assert_eq!(st["ahead_own"], 3, "{st}");
    assert_eq!(logs(&mock) - before, 1, "one small page is enough");
    let out = leep.ok(wc.path(), &["status"]);
    assert!(
        out.contains("base is 18 commits ahead of review/x (3 of its own)\n"),
        "{out}"
    );
}

/// review/y stacked on review/x, which is not on main: the target already
/// holds x's commits, so only y's local ones are its own, and nothing is
/// added to the line.
#[test]
fn a_stacked_branch_counts_only_what_its_target_lacks() {
    let (leep, mock) = (Leep::new(), Mock::start());
    let mut g = Graph::new(&mock);
    let root = g.root();
    let main = g.line(root, 2);
    let x = g.line(main, 5);
    let local = g.line(x, 2);
    g.set("main", main);
    g.set("review/x", x);
    g.set("review/y", x);
    let wc = at(&leep, &mock, "review/y", local);
    let st = leep.json(wc.path(), &["status"]);
    assert_eq!(
        (st["ahead"].clone(), st["ahead_own"].clone()),
        (2.into(), 2.into()),
        "{st}"
    );
    let out = leep.ok(wc.path(), &["status"]);
    assert!(
        out.contains("base is 2 commits ahead of review/y\n"),
        "{out}"
    );
}

/// A merge of another unlanded review branch: its commits are not on main
/// and not this branch's own either. `ahead_not_on_main` (generations)
/// counts them; `ahead_own` does not.
#[test]
fn a_merge_of_another_review_branch_is_not_its_own() {
    let (leep, mock) = (Leep::new(), Mock::start());
    let mut g = Graph::new(&mock);
    let root = g.root();
    let main = g.line(root, 1);
    let z = g.line(root, 3);
    let mine = g.commit(&[main]);
    let merge = g.commit(&[mine, z]);
    g.set("main", main);
    g.set("review/z", z);
    g.set("review/x", main);
    let wc = at(&leep, &mock, "review/x", merge);
    let st = leep.json(wc.path(), &["status"]);
    assert_eq!(st["ahead"], 3, "{st}");
    assert_eq!(st["ahead_not_on_main"], 3, "{st}");
    assert_eq!(st["ahead_own"], 2, "{st}");
    let out = leep.ok(wc.path(), &["status"]);
    assert!(
        out.contains("base is 3 commits ahead of review/x (2 of its own)\n"),
        "{out}"
    );
}

/// After a land the base is main's head and the target lags: nothing is
/// its own, everything is on main, and the line still says so.
#[test]
fn a_landed_base_is_all_on_main() {
    let (leep, mock) = (Leep::new(), Mock::start());
    let mut g = Graph::new(&mock);
    let root = g.root();
    let old = g.line(root, 1);
    let main = g.line(old, 3);
    g.set("main", main);
    g.set("review/x", old);
    let wc = at(&leep, &mock, "review/x", main);
    let st = leep.json(wc.path(), &["status"]);
    assert_eq!(st["ahead_own"], 0, "{st}");
    let out = leep.ok(wc.path(), &["status"]);
    assert!(
        out.contains("base is 3 commits ahead of review/x (all on main)\n"),
        "{out}"
    );
}

/// A target ref the server does not have yet: no ahead or behind, but the
/// commits of its own, counted against main alone.
#[test]
fn a_target_not_on_the_server_yet_counts_against_main() {
    let (leep, mock) = (Leep::new(), Mock::start());
    let mut g = Graph::new(&mock);
    let root = g.root();
    let main = g.line(root, 2);
    let mine = g.line(main, 2);
    g.set("main", main);
    g.set("review/new", main);
    let wc = at(&leep, &mock, "review/new", mine);
    mock.data.lock().unwrap().refs.remove("review/new");
    let st = leep.json(wc.path(), &["status"]);
    assert!(st["ahead"].is_null(), "{st}");
    assert_eq!(st["ahead_own"], 2, "{st}");
    let out = leep.ok(wc.path(), &["status"]);
    assert!(
        out.contains("review/new is not on the server yet; base has 2 commits of its own\n"),
        "{out}"
    );
}

/// A walk past the first page reads exactly one more page, sized from the
/// generations down to the merge base with the target. When even that
/// cannot reach it, no page is asked for: the own count is left out and
/// the line falls back to the generations.
#[test]
fn a_long_walk_reads_one_more_page_and_then_falls_back() {
    let (leep, mock) = (Leep::new(), Mock::start());
    let mut g = Graph::new(&mock);
    let root = g.root();
    let pushed = g.line(root, 1);
    let main = g.line(root, 150);
    let local = g.commit(&[pushed]);
    let merge = g.commit(&[local, main]);
    g.set("main", main);
    g.set("review/x", pushed);
    let wc = at(&leep, &mock, "review/x", merge);
    let before = logs(&mock);
    let st = leep.json(wc.path(), &["status"]);
    assert_eq!(st["ahead_own"], 2, "{st}");
    assert_eq!(logs(&mock) - before, 2, "one more page, no more");
    // From generation 121 (the first page's last) down to 2 (the pushed
    // commit): 120 generations, a quarter and 32 more. The mock gives no
    // cursor, so the page starts again and adds the first page's 32.
    assert_eq!(last_limit(&mock), 32 + 120 + 30 + 32);

    let main = g.line(main, 1100);
    let merge = g.commit(&[merge, main]);
    g.set("main", main);
    leep.ok(wc.path(), &["checkout", &merge.to_string()]);
    let before = logs(&mock);
    let st = leep.json(wc.path(), &["status"]);
    assert!(st.get("ahead_own").is_none(), "{st}");
    assert_eq!(st["ahead_not_on_main"], 1, "{st}");
    assert_eq!(
        logs(&mock) - before,
        1,
        "a page that cannot reach is not sent"
    );
    let out = leep.ok(wc.path(), &["status"]);
    assert!(out.contains("(1 not on main)"), "{out}");
}

/// The log is asked once, within 2 s: a server that holds it costs status
/// no more, and the counts fall back to the generations.
#[test]
fn a_slow_log_falls_back_within_two_seconds() {
    let (leep, mock) = (Leep::new(), Mock::start());
    let mut g = Graph::new(&mock);
    let root = g.root();
    let old = g.line(root, 1);
    let main = g.line(root, 3);
    let rebased = g.commit(&[main]);
    g.set("main", main);
    g.set("review/x", old);
    let wc = at(&leep, &mock, "review/x", rebased);
    mock.data.lock().unwrap().log_delay = Some(Duration::from_secs(30));
    let started = Instant::now();
    let out = leep.ok(wc.path(), &["status"]);
    assert!(
        started.elapsed() < Duration::from_secs(15),
        "{:?}",
        started.elapsed()
    );
    assert!(
        out.contains("base is 4 commits ahead (1 not on main), 1 commit behind review/x"),
        "{out}"
    );
    let st = leep.json(wc.path(), &["status"]);
    assert!(st.get("ahead_own").is_none(), "{st}");
    assert_eq!(st["ahead_not_on_main"], 1, "{st}");
}

/// A criss-cross: the target and the base each merged the other's side.
/// A server that counts squashes names both merge bases, and nothing
/// either holds is the branch's own; an older one names one, and the
/// commits held only through the other count (the limit CLI.md states).
#[test]
fn both_merge_bases_of_a_criss_cross_hold_commits() {
    let (leep, mock) = (Leep::new(), Mock::start());
    let mut g = Graph::new(&mock);
    let root = g.root();
    let a = g.commit(&[root]);
    let b = g.commit(&[root]);
    let target = g.commit(&[a, b]);
    let x = g.commit(&[b]);
    let merge = g.commit(&[x, a]);
    let tip = g.commit(&[merge]);
    g.set("main", root);
    g.set("review/t", target);
    let wc = at(&leep, &mock, "review/t", tip);
    // The plain merge base is `a`, so `b` looks like the branch's.
    let st = leep.json(wc.path(), &["status"]);
    assert_eq!(st["ahead_own"], 4, "{st}");
    mock.data.lock().unwrap().count_squashes = true;
    let st = leep.json(wc.path(), &["status"]);
    assert_eq!(st["ahead_own"], 3, "tip, merge and x: {st}");
}

/// The branch's first two commits were squash-landed on main; a third
/// came after. Main holds the two through the squash (ADR 0129), so only
/// the third is the branch's own.
#[test]
fn commits_main_holds_through_a_squash_are_not_own() {
    let (leep, mock) = (Leep::new(), Mock::start());
    let mut g = Graph::new(&mock);
    let root = g.root();
    let m = g.line(root, 2);
    let pushed = g.line(root, 2);
    let squash = g.commit(&[m]);
    let tip = g.commit(&[pushed]);
    g.set("main", squash);
    mock.data
        .lock()
        .unwrap()
        .squash_holds
        .push((squash, pushed));
    let wc = at(&leep, &mock, "main", tip);
    let st = leep.json(wc.path(), &["status"]);
    assert_eq!(st["ahead_own"], 3, "an older server: {st}");
    mock.data.lock().unwrap().count_squashes = true;
    let st = leep.json(wc.path(), &["status"]);
    assert_eq!(st["ahead"], 3, "{st}");
    assert_eq!(st["ahead_own"], 1, "{st}");
    let out = leep.ok(wc.path(), &["status"]);
    assert!(out.contains("(1 of its own)"), "{out}");
}

/// While a merge of main's head is in progress, status does not advise to
/// merge main: that merge brings its commits in. While another merge is
/// open, it says the merge of main waits for that merge's commit. `--json`
/// still counts `main_ahead`.
#[test]
fn a_merge_of_main_in_progress_is_not_told_to_merge_main() {
    let (leep, mock) = (Leep::new(), Mock::start());
    let mut g = Graph::new(&mock);
    let root = g.root();
    let mine = g.line(root, 2);
    let main = g.line(root, 4);
    let other = g.line(root, 1);
    g.set("main", main);
    g.set("review/x", mine);
    let wc = at(&leep, &mock, "review/x", mine);
    let merging = |id: ChangesetId| {
        let path = wc.path().join(".leep/state.json");
        let mut v: serde_json::Value =
            serde_json::from_slice(&std::fs::read(&path).unwrap()).unwrap();
        v["merge_in_progress"] = serde_json::json!({ "other": id, "message": "merge" });
        std::fs::write(&path, serde_json::to_vec(&v).unwrap()).unwrap();
    };
    merging(main);
    let out = leep.ok(wc.path(), &["status"]);
    assert!(
        out.contains(&format!("merging {}", &main.to_string()[..12])),
        "{out}"
    );
    assert!(!out.contains("`leep merge main`"), "{out}");
    let st = leep.json(wc.path(), &["status"]);
    assert_eq!(st["main_ahead"], 4, "{st}");

    merging(other);
    let out = leep.ok(wc.path(), &["status"]);
    let line = "main has 4 new commits this base lacks; `leep merge main` brings them in after \
                `leep commit` ends the merge in progress\n";
    assert!(out.contains(line), "{out}");
}

/// On a branch whose base `main` moved on from, status and sync say so and
/// name `leep merge main`, as sync follows the branch, not `main`. Nothing
/// is said once the base holds `main`, or on `main` itself.
#[test]
fn main_moving_on_is_named_with_the_merge_that_brings_it() {
    let (leep, mock) = (Leep::new(), Mock::start());
    let mut g = Graph::new(&mock);
    let root = g.root();
    let mine = g.line(root, 2);
    let main = g.line(root, 4);
    g.set("main", main);
    g.set("review/x", mine);
    let wc = at(&leep, &mock, "review/x", mine);
    let line = "main has 4 new commits this base lacks; `leep merge main` brings them in\n";
    let st = leep.json(wc.path(), &["status"]);
    assert_eq!(st["main_ahead"], 4, "{st}");
    let out = leep.ok(wc.path(), &["status"]);
    assert!(out.contains(line), "{out}");
    let out = leep.ok(wc.path(), &["sync"]);
    assert!(out.contains("Already at") && out.contains(line), "{out}");
    // Merged: the base holds main.
    let merged = g.commit(&[mine, main]);
    g.set("review/x", merged);
    leep.ok(wc.path(), &["sync"]);
    let st = leep.json(wc.path(), &["status"]);
    assert!(st.get("main_ahead").is_none(), "{st}");
    assert!(!leep.ok(wc.path(), &["status"]).contains("brings them in"));
    // Landed plainly: main holds the base, and moved on since. A merge
    // only moves the branch forward, so the line stays true.
    let later = g.line(merged, 2);
    g.set("main", later);
    let st = leep.json(wc.path(), &["status"]);
    assert_eq!(st["main_ahead"], 2, "{st}");
    // On main itself.
    let wc = at(&leep, &mock, "main", root);
    let st = leep.json(wc.path(), &["status"]);
    assert!(st.get("main_ahead").is_none(), "{st}");
}

/// A new branch with no commits of its own, whose `main` moved on: the
/// line is said, and `leep merge main` moves the branch forward to it.
#[test]
fn a_new_branch_behind_main_is_told_and_merge_moves_it_forward() {
    let (leep, mock) = (Leep::new(), Mock::start());
    let mut g = Graph::new(&mock);
    let root = g.root();
    let start = g.line(root, 1);
    g.set("review/new", start);
    let main = g.line(start, 3);
    g.set("main", main);
    let wc = at(&leep, &mock, "review/new", start);
    let st = leep.json(wc.path(), &["status"]);
    assert_eq!(st["main_ahead"], 3, "{st}");
    let out = leep.ok(wc.path(), &["sync"]);
    assert!(out.contains("main has 3 new commits"), "{out}");
    let out = leep.ok(wc.path(), &["merge", "main"]);
    assert!(out.contains("Fast-forwarded"), "{out}");
    let st = leep.json(wc.path(), &["status"]);
    assert_eq!(st["base"], main.to_string(), "{st}");
    assert!(st.get("main_ahead").is_none(), "{st}");
}

/// Main holds the branch through a squash and moved on: nothing is said,
/// as the branch's work is on main already.
#[test]
fn a_branch_main_holds_by_a_squash_is_not_told() {
    let (leep, mock) = (Leep::new(), Mock::start());
    let mut g = Graph::new(&mock);
    let root = g.root();
    let m = g.line(root, 2);
    let pushed = g.line(root, 2);
    let squash = g.commit(&[m]);
    let later = g.line(squash, 2);
    g.set("main", later);
    g.set("review/s", pushed);
    {
        let mut d = mock.data.lock().unwrap();
        d.squash_holds.push((squash, pushed));
        d.count_squashes = true;
    }
    let wc = at(&leep, &mock, "review/s", pushed);
    let st = leep.json(wc.path(), &["status"]);
    assert!(st.get("main_ahead").is_none(), "{st}");
}
