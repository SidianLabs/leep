//! `leep land --check` and `leep land --squash --check` against the real
//! server (ADR 0060 section 3): each answers what the land then does, and
//! nothing moves or is stored meanwhile.
#![cfg_attr(not(unix), allow(dead_code))]

mod common;

use std::path::Path;

use common::*;

fn head(c: &Client, wc: &Path, name: &str) -> String {
    c.json(wc, &["log", "-n", "1", name])["entries"][0]["id"]
        .as_str()
        .unwrap()
        .to_string()
}

fn check(c: &Client, wc: &Path, args: &[&str]) -> (Option<i32>, serde_json::Value) {
    let out = c.run(wc, &[&["--json"][..], args].concat());
    let v = serde_json::from_str(&stdout(&out))
        .unwrap_or_else(|e| panic!("{e}: {}{}", stdout(&out), stderr(&out)));
    (out.status.code(), v)
}

#[test]
fn a_check_answers_what_the_land_then_does() {
    let _g = serial();
    let tmp = tempfile::tempdir().unwrap();
    let stores = Stores::sqlite(tmp.path());
    let server = Server::start(&stores, tmp.path());
    let c = Client::new(&server.url, &tmp.path().join("cache"));
    let (a, b) = (tmp.path().join("a"), tmp.path().join("b"));
    for wc in [&a, &b] {
        std::fs::create_dir(wc).unwrap();
        c.ok(wc, &["init"]);
    }
    write(&a, "f.txt", "1\n");
    write(&a, "g.txt", "1\n");
    c.ok(&a, &["commit", "-m", "base"]);
    c.ok(&a, &["land", "--ref", "main"]);
    c.ok(&b, &["sync"]);
    c.ok(&b, &["switch", "-c", "review/x"]);

    // A plain land, moved by another land meanwhile.
    write(&b, "f.txt", "mine\n");
    c.ok(&b, &["commit", "-m", "mine"]);
    write(&a, "h.txt", "theirs\n");
    c.ok(&a, &["commit", "-m", "theirs"]);
    c.ok(&a, &["land", "--ref", "main"]);
    let main = head(&c, &a, "main");
    let (code, v) = check(&c, &b, &["land", "--check", "--ref", "main"]);
    assert_eq!(code, Some(0), "{v}");
    assert_eq!(
        (v["would"].as_str(), v["rebased"].as_bool()),
        (Some("land"), Some(true))
    );
    assert_eq!(v["attempts"], 0);
    assert_eq!(head(&c, &a, "main"), main, "the check moved main");
    let named = v["landed"].as_str().unwrap().to_string();
    let shown = c.run(&a, &["show", &named]);
    assert!(!shown.status.success(), "the check stored the copy");
    c.ok(&b, &["land", "--ref", "main"]);
    assert_eq!(head(&c, &a, "main"), named);

    // A squash of the review ref, made here and not stored.
    c.ok(&b, &["sync"]);
    write(&b, "g.txt", "two\n");
    c.ok(&b, &["commit", "-m", "two"]);
    c.ok(&b, &["land", "--ref", "review/x", "--create"]);
    c.ok(&b, &["switch", "review/x"]);
    let squash = [
        "land", "--squash", "--check", "--ref", "main", "-m", "x: two",
    ];
    let (code, v) = check(&c, &b, &squash);
    assert_eq!(code, Some(0), "{v}");
    assert_eq!(v["would"], "land");
    assert_eq!(v["squashed"]["stored"], false);
    let id = v["squashed"]["changeset"].as_str().unwrap().to_string();
    assert!(
        !c.run(&a, &["show", &id]).status.success(),
        "the squash was stored"
    );

    // A conflict: no markers, nothing moved.
    c.ok(&a, &["sync"]);
    write(&a, "g.txt", "theirs\n");
    c.ok(&a, &["commit", "-m", "g"]);
    c.ok(&a, &["land", "--ref", "main"]);
    let main = head(&c, &a, "main");
    let (code, v) = check(&c, &b, &squash);
    assert_eq!(code, Some(5), "{v}");
    assert_eq!(v["would"], "conflict");
    assert_eq!(std::fs::read_to_string(b.join("g.txt")).unwrap(), "two\n");
    assert_eq!(head(&c, &a, "main"), main);
    let out = c.run(&b, &["land", "--squash", "--ref", "main", "-m", "x: two"]);
    assert_eq!(out.status.code(), Some(5), "{}", stderr(&out));
}
