//! `leep branch -d` on a branch that landed with `leep land --squash`: the
//! target holds it only as the squash (ADR 0129). It deletes when a squash
//! in the target holds the branch's tip and nothing reverted that squash
//! since, and keeps the branch, saying why, whenever that is not certain.
#![cfg(unix)]

mod common;

use std::fs;
use std::path::{Path, PathBuf};
use std::process::Output;

use common::*;

struct World {
    _server: Server,
    _stores: Stores,
    leep: Client,
    root: PathBuf,
    _tmp: tempfile::TempDir,
}

/// A server on a new SQLite store; with `marker`, its merges count what
/// squashes hold (`index-squash-holds`, run with the server stopped).
fn world(marker: bool) -> World {
    let tmp = tempfile::tempdir().unwrap();
    let stores = Stores::sqlite(tmp.path());
    let mut server = Server::start_with(0, &stores, tmp.path(), &[UNMARKED]);
    if marker {
        server.kill();
        assert_ok(
            &server_cmd(&stores, &["index-squash-holds"]),
            "index-squash-holds",
        );
        server = Server::start_with(0, &stores, tmp.path(), &[]);
    }
    let leep = Client::new(&server.url, &tmp.path().join("cache"));
    World {
        root: tmp.path().to_path_buf(),
        _tmp: tmp,
        _server: server,
        _stores: stores,
        leep,
    }
}

impl World {
    fn wc(&self) -> PathBuf {
        let p = self.root.join("wc");
        self.leep.ok(&self.root, &["init", p.to_str().unwrap()]);
        fs::write(p.join("f.txt"), "one\n").unwrap();
        self.ok(&p, &["commit", "-m", "seed"]);
        self.ok(&p, &["land"]);
        p
    }

    fn ok(&self, wc: &Path, args: &[&str]) -> String {
        self.leep.ok(wc, args)
    }

    fn run(&self, wc: &Path, args: &[&str]) -> Output {
        self.leep.run(wc, args)
    }

    /// `branch` from main with one file of its own, landed on it in two
    /// commits, then on main with `--squash`; the copy is back on main.
    fn squashed(&self, wc: &Path, branch: &str, file: &str) -> String {
        self.ok(wc, &["switch", "-c", branch]);
        fs::write(wc.join(file), "a\n").unwrap();
        self.ok(wc, &["commit", "-m", "first"]);
        self.ok(wc, &["land"]);
        fs::write(wc.join(file), "a\nb\n").unwrap();
        self.ok(wc, &["commit", "-m", "second"]);
        self.ok(wc, &["land"]);
        self.ok(
            wc,
            &[
                "land",
                "--squash",
                "--ref",
                "main",
                "-m",
                &format!("{branch} squashed"),
            ],
        );
        self.ok(wc, &["switch", "main"]);
        self.head(wc, "main")
    }

    fn head(&self, wc: &Path, rev: &str) -> String {
        self.leep.json(wc, &["log", "-n", "1", rev])["entries"][0]["id"]
            .as_str()
            .unwrap()
            .to_string()
    }

    fn exists(&self, wc: &Path, branch: &str) -> bool {
        self.leep.json(wc, &["branch"])["refs"]
            .as_object()
            .unwrap()
            .contains_key(branch)
    }
}

fn refused(out: &Output, says: &[&str]) {
    assert!(!out.status.success(), "{}", stdout(out));
    let e = stderr(out);
    for s in says {
        assert!(e.contains(s), "{s:?} not in: {e}");
    }
}

#[test]
fn a_squashed_branch_is_deleted_only_while_its_squash_stands() {
    let _g = serial();
    let w = world(true);
    let wc = w.wc();

    // Landed as a squash that holds its tip: deleted, naming the squash.
    let s = w.squashed(&wc, "review/a", "a.txt");
    let out = w.ok(&wc, &["branch", "-d", "review/a"]);
    assert!(
        out.starts_with("Deleted branch review/a (was ")
            && out
                .trim_end()
                .ends_with(&format!("; main holds it as squash {}", &s[..12])),
        "{out}"
    );
    assert!(!w.exists(&wc, "review/a"));
    let v = {
        w.squashed(&wc, "review/j", "j.txt");
        w.leep.json(&wc, &["branch", "-d", "review/j"])
    };
    assert_eq!(v["name"], "review/j");
    assert_eq!(v["squash"], w.head(&wc, "main"));

    // A commit on the branch after the squash: main holds only part of it.
    w.squashed(&wc, "review/b", "b.txt");
    w.ok(&wc, &["switch", "review/b"]);
    fs::write(wc.join("b.txt"), "a\nb\nc\n").unwrap();
    w.ok(&wc, &["commit", "-m", "third"]);
    w.ok(&wc, &["land"]);
    w.ok(&wc, &["switch", "main"]);
    refused(
        &w.run(&wc, &["branch", "-d", "review/b"]),
        &[
            "branch review/b is not fully merged into main: main holds it only up to ",
            "the commits after that are not in main",
            "`leep branch -D review/b`",
        ],
    );
    assert!(w.exists(&wc, "review/b"));

    // The squash reverted on main since: kept, naming both.
    let s = w.squashed(&wc, "review/c", "c.txt");
    w.ok(&wc, &["revert", &s]);
    w.ok(&wc, &["land"]);
    let r = w.head(&wc, "main");
    refused(
        &w.run(&wc, &["branch", "-d", "review/c"]),
        &[&format!(
            "it landed on main as squash {}, but {} reverted that since",
            &s[..12],
            &r[..12]
        )],
    );
    assert!(w.exists(&wc, "review/c"));
    // -D still deletes it.
    w.ok(&wc, &["branch", "-D", "review/c"]);
    assert!(!w.exists(&wc, "review/c"));
}

#[test]
fn a_server_that_does_not_count_squashes_keeps_the_branch() {
    let _g = serial();
    let w = world(false);
    let wc = w.wc();
    w.squashed(&wc, "review/a", "a.txt");
    refused(
        &w.run(&wc, &["branch", "-d", "review/a"]),
        &[
            "branch review/a is not fully merged into main, and this server cannot say \
             whether main holds it as a squash",
            "`leep branch -D review/a`",
        ],
    );
    assert!(w.exists(&wc, "review/a"));
}
