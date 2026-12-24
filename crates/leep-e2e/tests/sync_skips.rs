//! `leep sync` and `leep rebase` against a real server leave out a local
//! commit whose copy the target already holds, so the next land does not
//! add it a second time, and keep every commit whose change the target
//! lacks (ADR 0135).

mod common;

use std::path::{Path, PathBuf};

use common::*;

struct Setup {
    _tmp: tempfile::TempDir,
    server: Server,
    client: Client,
    /// The working copy whose commits are replayed.
    a: PathBuf,
    /// Another one, that moves `main` meanwhile.
    b: PathBuf,
}

fn setup() -> Setup {
    let tmp = tempfile::tempdir().unwrap();
    let stores = Stores::sqlite(tmp.path());
    let server = Server::start(&stores, tmp.path());
    let client = Client::new(&server.url, &tmp.path().join("cache"));
    let (a, b) = (tmp.path().join("a"), tmp.path().join("b"));
    for wc in [&a, &b] {
        std::fs::create_dir(wc).unwrap();
        client.ok(wc, &["init"]);
    }
    write(&a, "f.txt", "1\n2\n3\n");
    client.ok(&a, &["commit", "-m", "base"]);
    client.ok(&a, &["land", "--ref", "main"]);
    client.ok(&b, &["sync"]);
    Setup {
        _tmp: tmp,
        server,
        client,
        a,
        b,
    }
}

fn commit(s: &Setup, wc: &Path, file: &str, body: &str, msg: &str) -> String {
    write(wc, file, body);
    s.client.ok(wc, &["commit", "-m", msg]).trim().to_string()
}

/// Someone else lands on `main`.
fn move_main(s: &Setup, file: &str) {
    s.client.ok(&s.b, &["sync"]);
    commit(
        s,
        &s.b,
        file,
        &format!("{file}\n"),
        &format!("other: {file}"),
    );
    s.client.ok(&s.b, &["land", "--ref", "main"]);
}

/// Land `id` on `main` without the working copy that made it following,
/// as a land whose working copy could not move to its copy leaves it.
fn land_behind(s: &Setup, id: &str) {
    let (code, body) = post_json(
        s.server.addr,
        "/v1/land",
        &format!(r#"{{"changeset":"{id}","target_ref":"main"}}"#),
    );
    assert_eq!(code, 200, "{body}");
    assert!(body.contains(r#""rebased":true"#), "{body}");
}

/// How many of `main`'s changesets have `message`.
fn on_main(s: &Setup, message: &str) -> usize {
    let log = s.client.json(&s.a, &["log", "-n", "100", "main"]);
    log["entries"]
        .as_array()
        .unwrap()
        .iter()
        .filter(|e| e["changeset"]["message"] == message)
        .count()
}

/// `sync --json`'s `skipped`; none from a `leep` without it.
fn skipped(v: &serde_json::Value) -> Vec<(String, String)> {
    v["skipped"]
        .as_array()
        .map_or(&[][..], |a| &a[..])
        .iter()
        .map(|s| {
            (
                s["commit"].as_str().unwrap().to_string(),
                s["why"].as_str().unwrap().to_string(),
            )
        })
        .collect()
}

/// A commit that landed while the working copy stayed on it: `sync` leaves
/// it out, and the next land adds only the new commit.
#[test]
fn sync_leaves_out_a_commit_that_landed_behind_the_working_copy() {
    let s = setup();
    let a = commit(&s, &s.a, "a.txt", "a\n", "A");
    move_main(&s, "o.txt");
    land_behind(&s, &a);
    let v = s.client.json(&s.a, &["sync"]);
    let head = s.client.json(&s.a, &["log", "-n", "1", "main"]);
    let synced_to_head = v["base"] == head["entries"][0]["id"];
    commit(&s, &s.a, "b.txt", "b\n", "B");
    s.client.ok(&s.a, &["land", "--ref", "main"]);
    assert_eq!(on_main(&s, "A"), 1, "A landed twice");
    assert_eq!(on_main(&s, "B"), 1);
    assert_eq!(skipped(&v), [(a.clone(), "landed".to_string())], "{v}");
    assert_eq!(v["rebased_commits"], 0, "{v}");
    assert!(synced_to_head, "{v}");
}

/// The same through `leep rebase`, which prints what it left out.
#[test]
fn rebase_leaves_out_a_commit_that_landed_behind_the_working_copy() {
    let s = setup();
    let a = commit(&s, &s.a, "a.txt", "a\n", "A");
    move_main(&s, "o.txt");
    land_behind(&s, &a);
    let text = s.client.ok(&s.a, &["rebase"]);
    commit(&s, &s.a, "b.txt", "b\n", "B");
    s.client.ok(&s.a, &["land", "--ref", "main"]);
    assert_eq!(on_main(&s, "A"), 1, "A landed twice");
    assert!(
        text.contains(&format!("Skipped {}: it landed on", &a[..12])),
        "{text}"
    );
}

/// Uncommitted edits are carried over onto the target, as before.
#[test]
fn sync_with_uncommitted_edits_leaves_out_a_landed_commit_and_keeps_them() {
    let s = setup();
    let a = commit(&s, &s.a, "a.txt", "a\n", "A");
    move_main(&s, "o.txt");
    land_behind(&s, &a);
    write(&s.a, "f.txt", "1\n2\nmine\n");
    write(&s.a, "new.txt", "new\n");
    let v = s.client.json(&s.a, &["sync"]);
    assert_eq!(
        std::fs::read_to_string(s.a.join("f.txt")).unwrap(),
        "1\n2\nmine\n"
    );
    assert_eq!(
        std::fs::read_to_string(s.a.join("new.txt")).unwrap(),
        "new\n"
    );
    assert_eq!(
        std::fs::read_to_string(s.a.join("o.txt")).unwrap(),
        "o.txt\n"
    );
    let st = s.client.json(&s.a, &["status"]);
    assert_eq!(st["changes"].as_array().unwrap().len(), 2, "{st}");
    s.client.ok(&s.a, &["commit", "-m", "mine"]);
    s.client.ok(&s.a, &["land", "--ref", "main"]);
    assert_eq!(on_main(&s, "A"), 1, "A landed twice");
    assert_eq!(skipped(&v), [(a, "landed".to_string())], "{v}");
}

/// Only the middle commit of three is on `main` (another agent picked and
/// landed it): the other two are replayed, in order, and it is left out.
#[test]
fn sync_leaves_out_only_the_middle_commit_that_landed() {
    let s = setup();
    commit(&s, &s.a, "one.txt", "1\n", "one");
    let two = commit(&s, &s.a, "two.txt", "2\n", "two");
    commit(&s, &s.a, "three.txt", "3\n", "three");
    s.client.ok(&s.b, &["sync"]);
    s.client.ok(&s.b, &["cherry-pick", &two]);
    s.client.ok(&s.b, &["land", "--ref", "main"]);
    move_main(&s, "o.txt");
    let v = s.client.json(&s.a, &["sync"]);
    s.client.ok(&s.a, &["land", "--ref", "main"]);
    for m in ["one", "two", "three"] {
        assert_eq!(on_main(&s, m), 1, "{m}");
    }
    // Left out as `empty`: the pick's copy sits below `two`'s generation,
    // where the server's landed-copy scan does not look, so its replay is
    // what shows `main` has it.
    assert_eq!(skipped(&v), [(two, "empty".to_string())], "{v}");
    assert_eq!(v["rebased_commits"], 2, "{v}");
    for (f, body) in [("one.txt", "1\n"), ("two.txt", "2\n"), ("three.txt", "3\n")] {
        assert_eq!(s.client.ok(&s.a, &["cat", "main", f]), body);
    }
}

/// `A` landed and was reverted; a pick of it made on an older base brings
/// it back. Its copy is not on `main`, and its replay changes files, so
/// `sync` keeps it and the land brings the change back.
#[test]
fn sync_keeps_a_pick_of_a_reverted_commit() {
    let s = setup();
    let base = s.client.json(&s.a, &["log", "-n", "1", "main"])["entries"][0]["id"]
        .as_str()
        .unwrap()
        .to_string();
    let a = commit(&s, &s.a, "f.txt", "A\n2\n3\n", "A");
    s.client.ok(&s.a, &["land", "--ref", "main"]);
    s.client.ok(&s.a, &["revert", &a]);
    s.client.ok(&s.a, &["land", "--ref", "main"]);
    s.client.ok(&s.a, &["checkout", &base]);
    commit(&s, &s.a, "x.txt", "x\n", "x");
    s.client.ok(&s.a, &["cherry-pick", &a]);
    move_main(&s, "o.txt");
    let v = s.client.json(&s.a, &["sync"]);
    assert_eq!(skipped(&v), Vec::<(String, String)>::new(), "{v}");
    assert_eq!(v["rebased_commits"], 2, "{v}");
    assert_eq!(
        std::fs::read_to_string(s.a.join("f.txt")).unwrap(),
        "A\n2\n3\n"
    );
    s.client.ok(&s.a, &["land", "--ref", "main"]);
    assert_eq!(s.client.ok(&s.a, &["cat", "main", "f.txt"]), "A\n2\n3\n");
}

/// `A` landed as `A2` while the working copy stayed on it, and `main`
/// reverted `A2` since. `sync` leaves `A` out as `landed` (replaying it
/// would undo the revert, as a land would decide too) and says so without
/// claiming the change is on `main`, naming the revert and the command
/// that brings the change back, which does. With `edits`, uncommitted
/// edits to the same file are carried over.
fn reverted_after_landing(edits: bool) {
    let s = setup();
    let a = commit(&s, &s.a, "f.txt", "A\n2\n3\n", "A");
    move_main(&s, "o.txt");
    land_behind(&s, &a);
    // Another agent reverts A's copy on main.
    s.client.ok(&s.b, &["sync"]);
    let log = s.client.json(&s.b, &["log", "-n", "1", "main"]);
    let a2 = log["entries"][0]["id"].as_str().unwrap().to_string();
    assert_eq!(log["entries"][0]["changeset"]["message"], "A");
    s.client.ok(&s.b, &["revert", &a2]);
    s.client.ok(&s.b, &["land", "--ref", "main"]);
    let r = s.client.json(&s.b, &["log", "-n", "1", "main"])["entries"][0]["id"]
        .as_str()
        .unwrap()
        .to_string();
    if edits {
        write(&s.a, "f.txt", "A\n2\nmine\n");
    }
    let v = s.client.json(&s.a, &["sync"]);
    assert_eq!(skipped(&v), [(a.clone(), "landed".to_string())], "{v}");
    assert_eq!(v["skipped"][0]["landed_as"], a2.as_str(), "{v}");
    assert_eq!(v["skipped"][0]["reverted_by"], r.as_str(), "{v}");
    let want = if edits { "1\n2\nmine\n" } else { "1\n2\n3\n" };
    assert_eq!(std::fs::read_to_string(s.a.join("f.txt")).unwrap(), want);
    assert_eq!(s.client.ok(&s.a, &["cat", "main", "f.txt"]), "1\n2\n3\n");
    if edits {
        // Kept as an uncommitted change, not lost.
        let st = s.client.json(&s.a, &["status"]);
        assert_eq!(st["changes"].as_array().unwrap().len(), 1, "{st}");
        return;
    }
    // The words: true, and the command they name.
    s.client.ok(&s.a, &["reset", "--hard", &a]);
    let text = s.client.ok(&s.a, &["sync"]);
    let line = format!(
        "Skipped {}: it landed on main as {}, which {} reverted since; `leep revert {r}` brings its change back",
        &a[..12],
        &a2[..12],
        &r[..12]
    );
    assert!(text.contains(&line), "{text}");
    assert!(!text.contains("already on main"), "{text}");
    s.client.ok(&s.a, &["revert", &r]);
    s.client.ok(&s.a, &["land", "--ref", "main"]);
    assert_eq!(s.client.ok(&s.a, &["cat", "main", "f.txt"]), "A\n2\n3\n");
}

#[test]
fn sync_leaves_out_a_landed_commit_main_reverted_and_names_the_way_back() {
    reverted_after_landing(false);
}

#[test]
fn sync_keeps_edits_to_a_file_whose_landed_change_main_reverted() {
    reverted_after_landing(true);
}

/// The working copy's base.
fn wc_head(s: &Setup) -> String {
    s.client.json(&s.a, &["log", "-n", "1"])["entries"][0]["id"]
        .as_str()
        .unwrap()
        .to_string()
}

/// `A`, its revert `R` and a revert `RR` of `R` landed together as copies
/// while the working copy stayed on `RR`: `R2` names `A`, and `RR2` names
/// `R`, not `R2`, and has brought the change back. `sync` leaves all three
/// out and names no revert as the way back for `A`.
#[test]
fn sync_does_not_name_a_revert_reverted_in_the_same_land() {
    let s = setup();
    let a = commit(&s, &s.a, "g.txt", "g\n", "A");
    s.client.ok(&s.a, &["revert", &a]);
    let r = wc_head(&s);
    s.client.ok(&s.a, &["revert", &r]);
    let rr = wc_head(&s);
    move_main(&s, "o.txt");
    land_behind(&s, &rr);
    assert_eq!(s.client.ok(&s.a, &["cat", "main", "g.txt"]), "g\n");
    let v = s.client.json(&s.a, &["sync"]);
    let got = skipped(&v);
    assert_eq!(got.len(), 3, "{v}");
    let of_a = v["skipped"]
        .as_array()
        .unwrap()
        .iter()
        .find(|x| x["commit"] == a.as_str())
        .unwrap();
    assert!(of_a.get("reverted_by").is_none(), "{v}");
    s.client.ok(&s.a, &["reset", "--hard", &rr]);
    let text = s.client.ok(&s.a, &["sync"]);
    let line = text
        .lines()
        .find(|l| l.starts_with(&format!("Skipped {}:", &a[..12])))
        .unwrap_or_else(|| panic!("{text}"));
    assert!(
        line.contains("its reverts on main were reverted or repeated, so no one revert is named"),
        "{line}"
    );
    assert!(!line.contains("leep revert"), "{line}");
}
