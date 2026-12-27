//! A reviewer who approves a branch's tip without `--ref` or a request
//! approves that changeset alone; against the real server, the squash of
//! a three-commit branch is then refused for review, and the refusal names
//! the branch's other changesets and `leep review approve TIP --ref main`,
//! which lets it land.

mod common;

use std::fs;
use std::path::Path;

use common::*;

fn gen_token(name: &str) -> (String, serde_json::Value) {
    let out = std::process::Command::new(bin("leep-server"))
        .args(["gen-token", "--name", name, "--role", "write"])
        .output()
        .unwrap();
    assert_ok(&out, "leep-server gen-token");
    let text = stdout(&out);
    let field = |key: &str| {
        text.lines()
            .find_map(|l| l.strip_prefix(key))
            .unwrap_or_else(|| panic!("no {key} in the output"))
            .trim()
            .to_string()
    };
    (
        field("token:"),
        serde_json::from_str(&field("entry:")).unwrap(),
    )
}

fn run(c: &Client, token: &str, cwd: &Path, args: &[&str]) -> std::process::Output {
    c.cmd(cwd)
        .env("LEEP_TOKEN", token)
        .args(args)
        .output()
        .unwrap_or_else(|e| panic!("spawn leep {args:?}: {e}"))
}

fn ok(c: &Client, token: &str, cwd: &Path, args: &[&str]) -> String {
    let out = run(c, token, cwd, args);
    assert_ok(&out, &format!("leep {args:?}"));
    stdout(&out)
}

#[test]
fn a_tip_approved_alone_leaves_the_squash_waiting_and_says_why() {
    let _g = serial();
    let tmp = tempfile::tempdir().unwrap();
    let root = tmp.path();
    let (a, ae) = gen_token("alice");
    let (b, be) = gen_token("bob");
    let tokens = root.join("tokens.json");
    fs::write(
        &tokens,
        serde_json::json!({ "tokens": [ae, be] }).to_string(),
    )
    .unwrap();
    let stores = Stores::sqlite(&root.join("data"));
    let server = Server::start_with(
        0,
        &stores,
        root,
        &[
            "--tokens-file",
            tokens.to_str().unwrap(),
            "--require-review",
            "main",
        ],
    );
    let c = Client::new(&server.url, &root.join("cache"));
    let (wc, other) = (root.join("wc"), root.join("other"));
    ok(&c, &a, root, &["init", wc.to_str().unwrap()]);
    write(&wc, "a.txt", "a\n");
    write(&wc, "docs/guide.md", "g0\n");
    let seed = ok(&c, &a, &wc, &["commit", "-m", "seed"]);
    ok(&c, &b, root, &["review", "approve", seed.trim()]);
    ok(&c, &a, &wc, &["land"]);
    ok(&c, &a, root, &["init", other.to_str().unwrap()]);

    // review/w: a rename, then two more commits.
    ok(&c, &a, &wc, &["switch", "-c", "review/w"]);
    fs::remove_file(wc.join("docs/guide.md")).unwrap();
    write(&wc, "docs/fuzz.md", "g0\n");
    ok(&c, &a, &wc, &["commit", "-m", "rename"]);
    for n in 2..=3 {
        write(&wc, "b.txt", &format!("{n}\n"));
        ok(&c, &a, &wc, &["commit", "-m", &format!("b {n}")]);
    }
    ok(&c, &a, &wc, &["land", "--create"]);
    let tip = ok(&c, &a, &wc, &["--json", "log", "-n", "1"]);
    let tip: serde_json::Value = serde_json::from_str(&tip).unwrap();
    let tip = tip["entries"][0]["id"].as_str().unwrap().to_string();
    let short = &tip[..12];

    // bob approves the tip alone, from outside a working copy.
    let said = ok(&c, &b, root, &["review", "approve", &tip]);
    assert!(
        said.contains(&format!(
            "{short} itself is now approved for main, not the changesets below it: 2 \
             changesets that a land onto main adds are not approved"
        )),
        "{said}"
    );

    // main moves on another file.
    write(&other, "c.txt", "c\n");
    let id = ok(&c, &a, &other, &["commit", "-m", "c"]);
    ok(&c, &b, root, &["review", "approve", id.trim()]);
    ok(&c, &a, &other, &["land"]);

    let squash = ["land", "--squash", "--ref", "main", "-m", "w: all of it"];
    let out = run(&c, &a, &wc, &squash);
    assert_eq!(out.status.code(), Some(1), "{}", stderr(&out));
    let err = stderr(&out);
    assert!(
        err.contains("needs review before it can land on main"),
        "{err}"
    );
    assert!(
        err.contains("2 changesets of review/w are not approved for main: "),
        "{err}"
    );
    assert!(
        err.contains(&format!("`leep review approve {short} --ref main`")),
        "{err}"
    );

    // With the branch approved, the squash lands on its reviews.
    ok(&c, &b, root, &["review", "approve", &tip, "--ref", "main"]);
    let out = run(&c, &a, &wc, &squash);
    assert_ok(&out, "the squash after the branch is approved");
}
