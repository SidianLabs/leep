//! What `leep cherry-pick --abort`, `leep revert --abort` and `leep merge
//! --abort` do with the user's own work at a stop: they share the forced
//! write-back that `leep restack --abort` used before it learnt to refuse.
//! These tests pin what they do now; they change nothing.
//!
//! - A file the operation did not write: its edits are thrown away, and the
//!   output counts them with the operation's own but does not name them. A
//!   new file of the user's is kept, though it is counted as discarded too. The base does not move, so no file of
//!   the user's can sit where the abort writes one the base has.
//! - A commit made at the stop finishes the operation, so `--abort` then
//!   finds none in progress and removes nothing.

mod common;

use std::fs;
use std::path::{Path, PathBuf};

use common::*;

struct Setup {
    _tmp: tempfile::TempDir,
    _server: Server,
    client: Client,
    wc: PathBuf,
}

/// `main` has `f.txt` and `g.txt`; `side` and `main` both change line 2 of
/// `f.txt`. Then `op` (cherry-pick, revert or merge) is run so that it
/// stops on a conflict in `f.txt`.
fn stopped(op: &str) -> Setup {
    let tmp = tempfile::tempdir().unwrap();
    let stores = Stores::sqlite(tmp.path());
    let server = Server::start(&stores, tmp.path());
    let client = Client::new(&server.url, &tmp.path().join("cache"));
    let wc = tmp.path().join("a");
    fs::create_dir(&wc).unwrap();
    client.ok(&wc, &["init"]);
    write(&wc, "f.txt", "1\n2\n3\n");
    write(&wc, "g.txt", "g\n");
    client.ok(&wc, &["commit", "-m", "base"]);
    client.ok(&wc, &["land"]);
    client.ok(&wc, &["switch", "-c", "side"]);
    write(&wc, "f.txt", "1\nside\n3\n");
    client.ok(&wc, &["commit", "-m", "side"]);
    client.ok(&wc, &["land", "--ref", "side"]);
    let side = head(&client, &wc, "side");
    client.ok(&wc, &["switch", "main"]);
    write(&wc, "f.txt", "1\nmain\n3\n");
    client.ok(&wc, &["commit", "-m", "main"]);
    client.ok(&wc, &["land"]);
    let main = head(&client, &wc, "main");
    let out = match op {
        "cherry-pick" => client.run(&wc, &["cherry-pick", &side]),
        "revert" => {
            write(&wc, "f.txt", "1\nmain2\n3\n");
            client.ok(&wc, &["commit", "-m", "main2"]);
            client.ok(&wc, &["land"]);
            client.run(&wc, &["revert", &main])
        }
        "merge" => client.run(&wc, &["merge", "side"]),
        _ => unreachable!(),
    };
    assert_eq!(out.status.code(), Some(5), "{op}: {}", stderr(&out));
    Setup {
        _tmp: tmp,
        _server: server,
        client,
        wc,
    }
}

fn head(client: &Client, wc: &Path, rev: &str) -> String {
    client.json(wc, &["log", "-n", "1", rev])["entries"][0]["id"]
        .as_str()
        .unwrap()
        .to_string()
}

#[test]
fn an_abort_throws_away_edits_of_files_it_did_not_write_and_names_none() {
    for op in ["cherry-pick", "revert", "merge"] {
        let s = stopped(op);
        write(&s.wc, "g.txt", "the user's g\n");
        write(&s.wc, "u.txt", "the user's u\n");
        let out = s.client.run(&s.wc, &[op, "--abort"]);
        let all = format!("{}{}", stdout(&out), stderr(&out));
        assert_eq!(out.status.code(), Some(0), "{op}: {all}");
        assert_eq!(
            fs::read_to_string(s.wc.join("g.txt")).unwrap(),
            "g\n",
            "{op}: the edit of g.txt, which the {op} did not write, is gone"
        );
        // f.txt, g.txt, and u.txt, which is kept all the same.
        assert!(all.contains("3 changes discarded"), "{op}: {all}");
        assert!(!all.contains("g.txt"), "{op}: g.txt is not named: {all}");
        assert_eq!(
            fs::read_to_string(s.wc.join("u.txt")).unwrap(),
            "the user's u\n",
            "{op}: a new file of the user's is kept"
        );
    }
}

#[test]
fn a_commit_at_the_stop_ends_it_so_an_abort_removes_nothing() {
    for op in ["cherry-pick", "revert", "merge"] {
        let s = stopped(op);
        write(&s.wc, "f.txt", "1\nresolved\n3\n");
        s.client.ok(&s.wc, &["resolve", "f.txt"]);
        write(&s.wc, "notes.txt", "my notes\n");
        s.client.ok(&s.wc, &["commit", "-m", "resolved, and notes"]);
        let mine = head(&s.client, &s.wc, "@");
        let out = s.client.run(&s.wc, &[op, "--abort"]);
        assert_eq!(out.status.code(), Some(1), "{op}: {}", stderr(&out));
        assert!(
            stderr(&out).contains("in progress"),
            "{op}: {}",
            stderr(&out)
        );
        assert_eq!(head(&s.client, &s.wc, "@"), mine, "{op}");
        assert_eq!(
            fs::read_to_string(s.wc.join("notes.txt")).unwrap(),
            "my notes\n"
        );
    }
}
