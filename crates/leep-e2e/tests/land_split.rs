//! A land that leaves out a pick of a change `main` reverted, and stops on
//! a conflict, hands back an answer without that change; a path it cannot
//! split from the left-out change stops `leep commit` until resolved
//! (ADR 0135).

mod common;

use common::*;

#[test]
fn a_conflict_answer_leaves_out_a_skipped_pick_and_blocks_its_paths() {
    let tmp = tempfile::tempdir().unwrap();
    let stores = Stores::sqlite(tmp.path());
    let server = Server::start(&stores, tmp.path());
    let c = Client::new(&server.url, &tmp.path().join("cache"));
    let a = tmp.path().join("a");
    std::fs::create_dir(&a).unwrap();
    c.ok(&a, &["init"]);
    write(&a, "g.txt", "1\n");
    c.ok(&a, &["commit", "-m", "base"]);
    c.ok(&a, &["land", "--ref", "main"]);
    let base = c.json(&a, &["log", "-n", "1", "main"])["entries"][0]["id"]
        .as_str()
        .unwrap()
        .to_string();
    write(&a, "y.txt", "y\n");
    c.ok(&a, &["commit", "-m", "y"]);
    c.ok(&a, &["land", "--ref", "main"]);
    write(&a, "n.txt", "n\n");
    let o = c.ok(&a, &["commit", "-m", "adds n"]).trim().to_string();
    c.ok(&a, &["land", "--ref", "main"]);
    c.ok(&a, &["revert", &o]);
    c.ok(&a, &["land", "--ref", "main"]);
    write(&a, "g.txt", "H\n");
    c.ok(&a, &["commit", "-m", "h"]);
    c.ok(&a, &["land", "--ref", "main"]);

    // A stack on the old base: a pick of the reverted change, an edit of
    // its file, and a clash on g.txt.
    c.ok(&a, &["checkout", &base]);
    c.ok(&a, &["cherry-pick", &o]);
    write(&a, "n.txt", "n2\n");
    c.ok(&a, &["commit", "-m", "edits n"]);
    write(&a, "g.txt", "M\n");
    c.ok(&a, &["commit", "-m", "clash"]);
    let out = c.run(&a, &["land", "--ref", "main"]);
    assert_eq!(out.status.code(), Some(5), "{out:?}");

    let st = c.json(&a, &["status"]);
    let n = st["changes"]
        .as_array()
        .unwrap()
        .iter()
        .find(|e| e["path"] == "n.txt")
        .unwrap_or_else(|| panic!("{st}"));
    assert_eq!(n["status"], "conflicted", "{st}");
    let refused = c.run(&a, &["commit", "-m", "resolved"]);
    assert!(!refused.status.success());
    let err = String::from_utf8_lossy(&refused.stderr);
    assert!(
        err.contains("n.txt") && err.contains("leep resolve"),
        "{err}"
    );
    assert!(std::fs::read_to_string(a.join("g.txt"))
        .unwrap()
        .contains("<<<<<<<"));
}
