//! `leep cat REV:PATH` and `leep show --stat` against the real server:
//! the colon form reads what the two-argument form reads, and the stat of
//! a merge is against its first parent, as `show -p` diffs it.
#![cfg(unix)]

mod common;

use std::fs;

use common::*;

fn setup() -> (tempfile::TempDir, Server, Client) {
    let tmp = tempfile::tempdir().unwrap();
    let stores = Stores::sqlite(tmp.path());
    let server = Server::start(&stores, tmp.path());
    let client = Client::new(&server.url, &tmp.path().join("cache"));
    (tmp, server, client)
}

/// Without the request id, which differs per call.
fn said(out: &std::process::Output) -> String {
    stderr(out)
        .lines()
        .filter(|l| !l.starts_with("request id:"))
        .collect::<Vec<_>>()
        .join("\n")
}

#[test]
fn cat_reads_rev_colon_path_as_rev_and_path() {
    let (tmp, _server, client) = setup();
    let a = tmp.path().join("a");
    fs::create_dir(&a).unwrap();
    client.ok(&a, &["init"]);
    write(&a, "a.txt", "one\n");
    write(&a, "dir/a:b.txt", "colon\n");
    client.ok(&a, &["commit", "-m", "base"]);
    client.ok(&a, &["land"]);
    let id = client.json(&a, &["log", "-n", "1", "main"])["entries"][0]["id"]
        .as_str()
        .unwrap()
        .to_string();

    assert_eq!(client.ok(&a, &["cat", "main", "a.txt"]), "one\n");
    assert_eq!(client.ok(&a, &["cat", "main:a.txt"]), "one\n");
    assert_eq!(
        client.ok(&a, &["cat", &format!("{}:a.txt", &id[..8])]),
        "one\n"
    );
    assert_eq!(client.ok(&a, &["cat", "@:dir/a:b.txt"]), "colon\n");

    let two = client.run(&a, &["cat", "main", "nope.txt"]);
    let one = client.run(&a, &["cat", "main:nope.txt"]);
    assert_eq!(two.status.code(), Some(4), "{}", stderr(&two));
    assert_eq!(one.status.code(), Some(4), "{}", stderr(&one));
    assert_eq!(said(&one), said(&two));

    let out = client.run(&a, &["cat", "main:a.txt", "a.txt"]);
    assert_eq!(out.status.code(), Some(4), "{}", stderr(&out));
    assert!(
        stderr(&out).contains("REV:PATH is one argument"),
        "{}",
        stderr(&out)
    );
    let out = client.run(&a, &["cat", "main~1:a.txt", "a.txt"]);
    assert!(
        stderr(&out).contains("REV:PATH is one argument"),
        "{}",
        stderr(&out)
    );
}

/// Suffixes before the colon and `~`, `^` or `@{` in the path, which the
/// server refuses as a revision (400) before the split; a bad suffix and
/// `@` outside a working copy are the errors of REV alone.
#[test]
fn cat_splits_past_suffixes_and_revision_characters() {
    let (tmp, _server, client) = setup();
    let a = tmp.path().join("a");
    fs::create_dir(&a).unwrap();
    client.ok(&a, &["init"]);
    write(&a, "a.txt", "one\n");
    client.ok(&a, &["commit", "-m", "base"]);
    client.ok(&a, &["land"]);
    write(&a, "a.txt", "two\n");
    write(&a, "x~y.txt", "tilde\n");
    write(&a, "x^y.txt", "caret\n");
    write(&a, "x@{1}.txt", "reflog\n");
    client.ok(&a, &["commit", "-m", "next"]);
    client.ok(&a, &["land"]);

    for (arg, want) in [
        ("main~1:a.txt", "one\n"),
        ("main^:a.txt", "one\n"),
        ("@~1:a.txt", "one\n"),
        ("main:x~y.txt", "tilde\n"),
        ("main:x^y.txt", "caret\n"),
        ("main:x@{1}.txt", "reflog\n"),
        ("@:x^y.txt", "caret\n"),
    ] {
        assert_eq!(client.ok(&a, &["cat", arg]), want, "{arg}");
    }

    let out = client.run(&a, &["cat", "main~x:a.txt"]);
    let alone = client.run(&a, &["cat", "main~x", "a.txt"]);
    assert_eq!(out.status.code(), alone.status.code(), "{}", stderr(&out));
    assert!(!out.status.success());
    assert!(stderr(&out).contains("\"main~x\""), "{}", stderr(&out));
    assert!(!stderr(&out).contains("main~x:a.txt"), "{}", stderr(&out));

    let outside = tmp.path().join("outside");
    fs::create_dir(&outside).unwrap();
    let out = client.run(&outside, &["cat", "@~1:a.txt"]);
    let alone = client.run(&outside, &["cat", "@~1", "a.txt"]);
    assert!(!out.status.success(), "{}", stderr(&out));
    assert_eq!(out.status.code(), alone.status.code(), "{}", stderr(&out));
    assert_eq!(said(&out), said(&alone));
}

/// A root changeset's stat, and one with an exact rename and a binary
/// file, are what `diff REV --stat` prints, in text and in `--json`.
#[test]
fn show_stat_of_a_root_a_rename_and_a_binary_file() {
    let (tmp, _server, client) = setup();
    let a = tmp.path().join("a");
    fs::create_dir(&a).unwrap();
    client.ok(&a, &["init"]);
    write(&a, "old.txt", "one\ntwo\nthree\nfour\n");
    client.ok(&a, &["commit", "-m", "root"]);
    client.ok(&a, &["land"]);
    let root = client.json(&a, &["log", "-n", "1", "main"])["entries"][0]["id"]
        .as_str()
        .unwrap()
        .to_string();
    fs::rename(a.join("old.txt"), a.join("new.txt")).unwrap();
    fs::write(a.join("b.bin"), [0u8, 1, 2, 255, 0, 7]).unwrap();
    client.ok(&a, &["commit", "-m", "rename and binary"]);
    client.ok(&a, &["land"]);

    for rev in [root.as_str(), "main"] {
        let shown = client.ok(&a, &["show", "--stat", rev]);
        let header = client.ok(&a, &["show", rev]);
        let stat = client.ok(&a, &["diff", rev, "--stat"]);
        assert_eq!(shown, format!("{header}\n{stat}"), "{rev}");
        let v = client.json(&a, &["show", "--stat", rev]);
        assert_eq!(
            v["stat"],
            client.json(&a, &["diff", rev, "--stat"]),
            "{rev}: {v}"
        );
    }
    let stat = client.ok(&a, &["diff", "main", "--stat"]);
    assert!(stat.contains("old.txt => new.txt"), "{stat}");
    assert!(stat.contains("b.bin") && stat.contains("Bin"), "{stat}");
    let rootstat = client.ok(&a, &["diff", &root, "--stat"]);
    assert!(
        rootstat.contains("1 file changed, 4 insertions(+)"),
        "{rootstat}"
    );
}

#[test]
fn show_stat_of_a_merge_is_against_its_first_parent() {
    let (tmp, _server, client) = setup();
    let a = tmp.path().join("a");
    let b = tmp.path().join("b");
    fs::create_dir(&a).unwrap();
    client.ok(&a, &["init"]);
    write(&a, "a.txt", "one\n");
    write(&a, "m.txt", "m\n");
    client.ok(&a, &["commit", "-m", "base"]);
    client.ok(&a, &["land"]);

    client.ok(&a, &["switch", "-c", "review/x"]);
    write(&a, "a.txt", "one\ntwo\n");
    client.ok(&a, &["commit", "-m", "mine"]);
    client.ok(&a, &["land"]);

    fs::create_dir(&b).unwrap();
    client.ok(&b, &["init"]);
    write(&b, "m.txt", "m\nmain 1\nmain 2\n");
    client.ok(&b, &["commit", "-m", "theirs"]);
    client.ok(&b, &["land"]);

    client.ok(&a, &["merge", "main"]);
    client.ok(&a, &["land"]);

    let shown = client.ok(&a, &["show", "--stat", "review/x"]);
    let header = client.ok(&a, &["show", "review/x"]);
    let stat = client.ok(&a, &["diff", "review/x", "--stat"]);
    assert_eq!(shown, format!("{header}\n{stat}"));
    assert!(stat.contains("m.txt") && !stat.contains("a.txt"), "{stat}");
    assert!(stat.contains("1 file changed, 2 insertions(+)"), "{stat}");

    let v = client.json(&a, &["show", "--stat", "review/x"]);
    assert_eq!(
        v["changeset"]["parents"].as_array().unwrap().len(),
        2,
        "{v}"
    );
    assert_eq!(
        v["stat"],
        client.json(&a, &["diff", "review/x", "--stat"]),
        "{v}"
    );
    assert_eq!(v["stat"]["files_changed"], 1, "{v}");
}
