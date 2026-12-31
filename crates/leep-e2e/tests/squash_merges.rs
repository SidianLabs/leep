//! `leep land --squash` with a merge of main that is only local, against
//! the real server: the server makes the same merge again with the same id,
//! so the squash lands it on the review ref first; a merge whose conflicts
//! were resolved is refused; a review ref the policy protects takes the
//! merge only by the server's own rules; and main's review is neither
//! dropped nor faked.

mod common;

use std::fs;
use std::path::Path;

use common::*;

struct User<'a> {
    client: &'a Client,
    token: String,
}

impl User<'_> {
    fn run(&self, cwd: &Path, args: &[&str]) -> std::process::Output {
        self.client
            .cmd(cwd)
            .env("LEEP_TOKEN", &self.token)
            .args(args)
            .output_locked()
            .unwrap_or_else(|e| panic!("spawn leep {args:?}: {e}"))
    }

    fn ok(&self, cwd: &Path, args: &[&str]) -> String {
        let out = self.run(cwd, args);
        assert_ok(&out, &format!("leep {args:?}"));
        stdout(&out)
    }

    fn json(&self, cwd: &Path, args: &[&str]) -> serde_json::Value {
        let mut full = vec!["--json"];
        full.extend_from_slice(args);
        let out = self.ok(cwd, &full);
        serde_json::from_str(&out).unwrap_or_else(|e| panic!("bad json from {args:?}: {e}\n{out}"))
    }

    /// The id of `rev`: a ref's head, or `@` for the working copy's base.
    fn id(&self, wc: &Path, rev: &str) -> String {
        let args = if rev == "@" {
            vec!["log", "-n", "1"]
        } else {
            vec!["log", "-n", "1", rev]
        };
        self.json(wc, &args)["entries"][0]["id"]
            .as_str()
            .unwrap()
            .to_string()
    }
}

/// A made-up token and its tokens-file entry, from `leep-server gen-token`.
fn gen_token(name: &str) -> (String, serde_json::Value) {
    let out = std::process::Command::new(bin("leep-server"))
        .args(["gen-token", "--name", name, "--role", "write"])
        .output_locked()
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

#[test]
fn a_local_merge_of_main_is_landed_on_the_review_ref_only_when_clean() {
    let _g = serial();
    let tmp = tempfile::tempdir().unwrap();
    let root = tmp.path();
    let (alice_t, alice_e) = gen_token("alice");
    let (bob_t, bob_e) = gen_token("bob");
    let tokens = root.join("tokens.json");
    fs::write(
        &tokens,
        serde_json::json!({ "tokens": [alice_e, bob_e] }).to_string(),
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
            "--require-review",
            "review/guarded",
        ],
    );
    let client = Client::new(&server.url, &root.join("cache"));
    let alice = User {
        client: &client,
        token: alice_t,
    };
    let bob = User {
        client: &client,
        token: bob_t,
    };
    let squash = [
        "land",
        "--squash",
        "--exact",
        "--ref",
        "main",
        "-m",
        "x: all of it",
    ];

    // main, one approved changeset; a second copy moves it later.
    let wc = root.join("wc");
    let other = root.join("other");
    alice.ok(root, &["init", wc.to_str().unwrap()]);
    write(&wc, "a.txt", "a\n");
    let seed = alice.ok(&wc, &["commit", "-m", "seed"]);
    bob.ok(root, &["review", "approve", seed.trim()]);
    alice.ok(&wc, &["land"]);
    alice.ok(root, &["init", other.to_str().unwrap()]);
    let land_on_main = |path: &str| {
        write(&other, path, "main\n");
        alice.ok(&other, &["sync"]);
        let id = alice.ok(&other, &["commit", "-m", path]);
        bob.ok(root, &["review", "approve", id.trim()]);
        alice.ok(&other, &["land"]);
    };

    // review/x: one commit of its own, on the server.
    alice.ok(&wc, &["switch", "-c", "review/x"]);
    write(&wc, "x.txt", "x\n");
    alice.ok(&wc, &["commit", "-m", "x"]);
    alice.ok(&wc, &["land", "--create"]);
    let head = alice.id(&wc, "review/x");

    // A merge whose conflict was resolved here is refused; nothing moves.
    write(&wc, "a.txt", "ours\n");
    alice.ok(&wc, &["commit", "-m", "ours"]);
    alice.ok(&wc, &["land"]);
    let head_before_conflict = alice.id(&wc, "review/x");
    write(&other, "a.txt", "theirs\n");
    alice.ok(&other, &["sync"]);
    let id = alice.ok(&other, &["commit", "-m", "theirs"]);
    bob.ok(root, &["review", "approve", id.trim()]);
    alice.ok(&other, &["land"]);
    let out = alice.run(&wc, &["merge", "main"]);
    assert_eq!(out.status.code(), Some(5), "{}", stderr(&out));
    write(&wc, "a.txt", "both\n");
    alice.ok(&wc, &["resolve", "a.txt"]);
    alice.ok(&wc, &["commit", "-m", "merge main"]);
    let main = alice.id(&wc, "main");
    let out = alice.run(&wc, &squash);
    assert_eq!(out.status.code(), Some(1), "{}", stderr(&out));
    assert!(
        stderr(&out).contains("is not the clean merge the server makes"),
        "{}",
        stderr(&out)
    );
    assert_eq!(alice.id(&wc, "review/x"), head_before_conflict);
    assert_eq!(alice.id(&wc, "main"), main);
    // Landed by hand, as the refusal says; the checks would run here.
    alice.ok(&wc, &["land", "--ref", "review/x"]);
    assert_ne!(alice.id(&wc, "review/x"), head);

    // A clean merge of main, only local: the server makes it again with the
    // same id, so the squash lands it on review/x, then waits for review.
    land_on_main("m.txt");
    alice.ok(&wc, &["merge", "main"]);
    let tip = alice.id(&wc, "@");
    let reviewed_head = alice.id(&wc, "review/x");
    let out = alice.run(&wc, &squash);
    let err = stderr(&out);
    assert_eq!(out.status.code(), Some(1), "{err}");
    assert!(err.contains("1 clean merge of main"), "{err}");
    assert!(err.contains("needs review"), "{err}");
    assert_eq!(alice.id(&wc, "review/x"), tip);
    assert_ne!(tip, reviewed_head);
    let main = alice.id(&wc, "main");
    // Only the squash's own approval lets it land; the merge needed none on
    // review/x and gets none.
    let refused = alice.run(&wc, &squash);
    assert_eq!(refused.status.code(), Some(1));
    let made: String = stderr(&out)
        .lines()
        .find_map(|l| l.split_once(") into ").map(|(_, id)| id.trim().to_string()))
        .expect("the squash's id");
    let made = alice.id(&wc, &made);
    bob.ok(root, &["review", "approve", &made]);
    let out = alice.run(&wc, &squash);
    assert_ok(&out, "the approved squash");
    let landed = alice.id(&wc, "main");
    assert_eq!(landed, made);
    let shown = alice.json(&wc, &["show", &landed]);
    assert_eq!(shown["changeset"]["parents"][0].as_str().unwrap(), main);
    let reviews = alice.json(&wc, &["reviews", &tip]);
    assert_eq!(reviews["reviews"], serde_json::json!([]), "{reviews}");
    let diff = alice.json(&wc, &["diff", "review/x", "main"]);
    assert_eq!(diff["entries"], serde_json::json!([]), "{diff}");

    // A plain land from the copy the squash moved to main is refused.
    write(&wc, "next.txt", "n\n");
    alice.ok(&wc, &["commit", "-m", "next"]);
    let out = alice.run(&wc, &["land"]);
    assert_eq!(out.status.code(), Some(1), "{}", stderr(&out));
    assert!(
        stderr(&out).contains("`leep land --ref main`"),
        "{}",
        stderr(&out)
    );
    assert_eq!(alice.id(&wc, "main"), landed);

    // A review ref the policy protects takes the merge by the server's own
    // rules (a merge's change equal to the merged side is covered), and main
    // takes the squash by the approval of g.txt carried to it: nothing is
    // approved for either, and nobody wrote a review of them.
    let g = root.join("guarded");
    alice.ok(root, &["init", g.to_str().unwrap()]);
    alice.ok(&g, &["switch", "-c", "review/guarded"]);
    write(&g, "g.txt", "g\n");
    let gid = alice.ok(&g, &["commit", "-m", "g"]);
    bob.ok(root, &["review", "approve", gid.trim()]);
    alice.ok(&g, &["land", "--create"]);
    land_on_main("n.txt");
    alice.ok(&g, &["merge", "main"]);
    let merge = alice.id(&g, "@");
    let main = alice.id(&g, "main");
    let out = alice.run(&g, &squash);
    let err = stderr(&out);
    assert_ok(&out, "the guarded squash");
    assert!(err.contains("1 clean merge of main"), "{err}");
    assert_eq!(alice.id(&g, "review/guarded"), merge);
    let landed = alice.id(&g, "main");
    let shown = alice.json(&g, &["show", &landed]);
    assert_eq!(shown["changeset"]["parents"][0].as_str().unwrap(), main);
    for id in [&merge, &landed] {
        let reviews = alice.json(&g, &["reviews", id]);
        assert_eq!(reviews["reviews"], serde_json::json!([]), "{reviews}");
    }
}
