//! A change made to a file that the other side moved unchanged follows the
//! move, against the real server's rename detection (ADR 0147, step 2):
//! the commit that ends the merge or the land records the change at the new
//! path and nothing at the old one. A move with an edit is named, and
//! `leep resolve --into` puts the change there.
#![cfg(unix)]

mod common;

use std::fs;
use std::path::{Path, PathBuf};

use common::*;

const BODY: &str = "one\ntwo\nthree\nfour\nfive\nsix\nseven\neight\n";
const EDITED: &str = "one\ntwo\nthree\nfour\nfive\nsix\nseven\neight\nnine\n";

struct Setup {
    _tmp: tempfile::TempDir,
    _server: Server,
    client: Client,
    root: PathBuf,
}

impl Setup {
    fn new() -> Setup {
        let tmp = tempfile::tempdir().unwrap();
        let stores = Stores::sqlite(tmp.path());
        let server = Server::start(&stores, tmp.path());
        let client = Client::new(&server.url, &tmp.path().join("cache"));
        let root = tmp.path().to_path_buf();
        let s = Setup {
            _tmp: tmp,
            _server: server,
            client,
            root,
        };
        let a = s.wc("a");
        write(&a, "f.txt", BODY);
        write(&a, "other.txt", "other\n");
        s.client.ok(&a, &["commit", "-m", "base"]);
        s.client.ok(&a, &["land"]);
        s
    }

    fn wc(&self, name: &str) -> PathBuf {
        let wc = self.root.join(name);
        if !wc.exists() {
            fs::create_dir(&wc).unwrap();
            self.client.ok(&wc, &["init"]);
        }
        wc
    }

    /// The file at `path` in `rev`, or `None` where it has none.
    fn cat(&self, wc: &Path, rev: &str, path: &str) -> Option<String> {
        let out = self.client.run(wc, &["cat", rev, path]);
        match out.status.code() {
            Some(0) => Some(String::from_utf8(out.stdout).unwrap()),
            Some(4) => None,
            c => panic!("cat {rev} {path}: exit {c:?}: {}", stderr(&out)),
        }
    }
}

fn followed(v: &serde_json::Value) -> Vec<(String, String)> {
    v["followed"]
        .as_array()
        .unwrap_or_else(|| panic!("no followed: {v}"))
        .iter()
        .map(|f| {
            (
                f["path"].as_str().unwrap().to_string(),
                f["to"].as_str().unwrap().to_string(),
            )
        })
        .collect()
}

#[test]
fn a_merge_records_the_change_at_the_new_path() {
    let s = Setup::new();
    let a = s.wc("a");
    s.client.ok(&a, &["switch", "-c", "side"]);
    fs::rename(a.join("f.txt"), a.join("g.txt")).unwrap();
    s.client.ok(&a, &["commit", "-m", "move f"]);
    s.client.ok(&a, &["land", "--ref", "side"]);
    let b = s.wc("b");
    write(&b, "f.txt", EDITED);
    s.client.ok(&b, &["commit", "-m", "edit f"]);
    s.client.ok(&b, &["land"]);

    let out = s.client.run(&a, &["--json", "merge", "main"]);
    assert_eq!(out.status.code(), Some(5), "{}", stderr(&out));
    let v: serde_json::Value = serde_json::from_slice(&out.stdout).unwrap();
    assert_eq!(followed(&v), [("f.txt".into(), "g.txt".into())], "{v}");
    assert_eq!(v["conflicted_count"], 0, "{v}");
    assert_eq!(fs::read_to_string(a.join("g.txt")).unwrap(), EDITED);
    assert!(!a.join("f.txt").exists());
    s.client.ok(&a, &["commit", "-m", "merge main"]);
    assert_eq!(s.cat(&a, "@", "g.txt").as_deref(), Some(EDITED));
    assert_eq!(s.cat(&a, "@", "f.txt"), None);
    let changed = s.client.json(&a, &["diff", "@~1", "@"]);
    let paths: Vec<&str> = changed["entries"]
        .as_array()
        .unwrap()
        .iter()
        .map(|e| e["path"].as_str().unwrap())
        .collect();
    assert_eq!(paths, ["g.txt"], "{changed}");
}

#[test]
fn a_land_records_the_change_at_the_new_path() {
    let s = Setup::new();
    let a = s.wc("a");
    fs::rename(a.join("f.txt"), a.join("g.txt")).unwrap();
    s.client.ok(&a, &["commit", "-m", "move f"]);
    let b = s.wc("b");
    write(&b, "f.txt", EDITED);
    s.client.ok(&b, &["commit", "-m", "edit f"]);
    s.client.ok(&b, &["land"]);

    let out = s.client.run(&a, &["--json", "land"]);
    assert_eq!(out.status.code(), Some(5), "{}", stderr(&out));
    let v: serde_json::Value = serde_json::from_slice(&out.stdout).unwrap();
    assert_eq!(followed(&v), [("f.txt".into(), "g.txt".into())], "{v}");
    assert_eq!(v["conflicts"], serde_json::json!([]), "{v}");
    s.client.ok(&a, &["commit", "-m", "move f"]);
    s.client.ok(&a, &["land"]);
    assert_eq!(s.cat(&a, "main", "g.txt").as_deref(), Some(EDITED));
    assert_eq!(s.cat(&a, "main", "f.txt"), None);
    assert_eq!(s.cat(&a, "main", "other.txt").as_deref(), Some("other\n"));
}

/// A move with an edit of its own is named (similar), not followed; the
/// line names `leep resolve --into`, which merges both edits at the new
/// path, and the land records them there.
#[test]
fn a_move_with_an_edit_is_resolved_into_the_new_path() {
    let s = Setup::new();
    let a = s.wc("a");
    fs::rename(a.join("f.txt"), a.join("g.txt")).unwrap();
    write(&a, "g.txt", &format!("zero\n{BODY}"));
    s.client.ok(&a, &["commit", "-m", "move and edit f"]);
    let b = s.wc("b");
    write(&b, "f.txt", EDITED);
    s.client.ok(&b, &["commit", "-m", "edit f"]);
    s.client.ok(&b, &["land"]);

    let out = s.client.run(&a, &["land"]);
    assert_eq!(out.status.code(), Some(5), "{}", stderr(&out));
    let all = format!("{}{}", String::from_utf8_lossy(&out.stdout), stderr(&out));
    assert!(
        all.contains("(`leep resolve --into g.txt f.txt` merges it there)"),
        "{all}"
    );
    let v = s.client.json(&a, &["resolve", "--into", "g.txt", "f.txt"]);
    assert_eq!(v["merged"], "clean", "{v}");
    let both = format!("zero\n{EDITED}");
    assert_eq!(fs::read_to_string(a.join("g.txt")).unwrap(), both);
    assert!(!a.join("f.txt").exists());
    s.client.ok(&a, &["commit", "-m", "move and edit f"]);
    s.client.ok(&a, &["land"]);
    assert_eq!(s.cat(&a, "main", "g.txt").as_deref(), Some(both.as_str()));
    assert_eq!(s.cat(&a, "main", "f.txt"), None);
}
