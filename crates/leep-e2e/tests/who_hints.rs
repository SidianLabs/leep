//! `leep who` coordination hints with the real binaries: `who --overlaps`
//! without a live session says how to start one (exit 4), another session
//! of the caller's own principal is marked with how to end it, and `who`
//! says how long ago each session was seen.

mod common;

use std::path::Path;

use common::*;

/// A real token and its tokens-file entry, from `leep-server gen-token`.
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
            .unwrap_or_else(|| panic!("no {key} in {text}"))
            .trim()
            .to_string()
    };
    (
        field("token:"),
        serde_json::from_str(&field("entry:")).unwrap(),
    )
}

#[test]
fn who_hints_at_starting_and_ending_sessions() {
    let _g = serial();
    let tmp = tempfile::tempdir().unwrap();
    let root = tmp.path();
    let stores = Stores::sqlite(&root.join("data"));
    let (zed_t, zed_e) = gen_token("zed");
    let (bo_t, bo_e) = gen_token("bo");
    let tokens = root.join("tokens.json");
    std::fs::write(
        &tokens,
        serde_json::json!({ "tokens": [zed_e, bo_e] }).to_string(),
    )
    .unwrap();
    let server = Server::start_with(
        0,
        &stores,
        root,
        &["--tokens-file", tokens.to_str().unwrap()],
    );
    let client = Client::new(&server.url, &root.join("cache"));
    let wc = root.join("wc");
    let run = |token: &str, key: Option<&str>, args: &[&str]| {
        let mut c = client.cmd(&wc);
        c.env("LEEP_TOKEN", token);
        if let Some(k) = key {
            c.env("LEEP_AGENT_SESSION", k);
        }
        c.args(args).output_locked().unwrap()
    };
    let ok = |token: &str, key: Option<&str>, args: &[&str]| {
        let out = run(token, key, args);
        assert_ok(&out, &format!("leep {args:?} as {key:?}"));
        stdout(&out)
    };
    let init = client
        .cmd(Path::new(root))
        .env("LEEP_TOKEN", &zed_t)
        .args(["init", wc.to_str().unwrap()])
        .output_locked()
        .unwrap();
    assert_ok(&init, "leep init");

    // No session at all: not found, with the command that starts one.
    let out = run(&zed_t, None, &["who", "--overlaps"]);
    assert_eq!(out.status.code(), Some(4), "{}", stderr(&out));
    let err = stderr(&out);
    assert!(err.contains("you have no session"), "{err}");
    assert!(err.contains("hint: start one: leep session start"), "{err}");
    // A key with no session behind it: the same.
    let out = run(&zed_t, Some("zed-new"), &["who", "--overlaps"]);
    assert_eq!(out.status.code(), Some(4), "{}", stderr(&out));
    assert!(stderr(&out).contains("leep session start"));

    let start = |token: &str, key: &str, title: &str| {
        ok(
            token,
            Some(key),
            &["session", "start", "-t", title, "--scope", "src/a.rs"],
        )
    };
    start(&zed_t, "zed-old", "an earlier run");
    start(&bo_t, "bo-1", "bo's work");
    start(&zed_t, "zed-new", "this run");
    let old_id = client
        .cmd(&wc)
        .env("LEEP_TOKEN", &zed_t)
        .env("LEEP_AGENT_SESSION", "zed-old")
        .args(["--json", "session", "show"])
        .output_locked()
        .unwrap();
    let old_id = serde_json::from_str::<serde_json::Value>(&stdout(&old_id)).unwrap()["id"]
        .as_u64()
        .unwrap();

    // zed's other session is marked with its principal and key; it may be
    // another agent on zed's token, so it is never offered for ending
    // (ADR 0112, 0113). bo's is not marked.
    let text = ok(&zed_t, Some("zed-new"), &["who", "--overlaps"]);
    let line = |needle: &str| {
        text.lines()
            .find(|l| l.contains(needle))
            .unwrap_or_else(|| panic!("no {needle:?} in {text}"))
            .to_string()
    };
    assert!(
        line("\"an earlier run\"").ends_with(
            "(same principal \"zed\", key \"zed-old\": likely another agent sharing your \
             token; do not end it, coordinate)"
        ),
        "{text}"
    );
    assert!(!text.contains(&format!("session end {old_id}")), "{text}");
    assert!(!line("\"bo's work\"").contains("yours"), "{text}");
    assert!(!text.contains("hidden:"), "{text}");

    // `who` says when each was seen, and marks zed's other session.
    let who = ok(&zed_t, Some("zed-new"), &["who", "src"]);
    let header = |key: &str| {
        who.lines()
            .find(|l| l.starts_with('#') && l.contains(key))
            .unwrap_or_else(|| panic!("no {key} in {who}"))
            .to_string()
    };
    assert!(
        header("zed-old").contains("(same principal \"zed\", key \"zed-old\": likely"),
        "{who}"
    );
    assert!(header("zed-new").ends_with("(this session)"), "{who}");
    assert!(header("bo-1").contains("(seen just now)"), "{who}");
    // Nobody has been quiet for 10 minutes yet.
    let quiet = ok(&zed_t, Some("zed-new"), &["who", "--quiet"]);
    assert!(quiet.contains("nobody went quiet"), "{quiet}");
    let quiet = client
        .cmd(&wc)
        .env("LEEP_TOKEN", &zed_t)
        .args(["--json", "who", "--quiet"])
        .output_locked()
        .unwrap();
    assert_ok(&quiet, "who --quiet --json");
    let quiet: serde_json::Value = serde_json::from_str(&stdout(&quiet)).unwrap();
    assert_eq!(quiet["sessions"], serde_json::json!([]), "{quiet}");

    // Ending the earlier session, as the hint says, takes it out of the
    // overlaps; asking for overlaps as it now says it is over.
    ok(&zed_t, None, &["session", "end", &old_id.to_string()]);
    let text = ok(&zed_t, Some("zed-new"), &["who", "--overlaps"]);
    assert!(!text.contains("an earlier run"), "{text}");
    let out = run(&zed_t, Some("zed-old"), &["who", "--overlaps"]);
    assert_eq!(out.status.code(), Some(4), "{}", stderr(&out));
    let err = stderr(&out);
    assert!(err.contains("is abandoned"), "{err}");
    assert!(err.contains("leep session start"), "{err}");
    drop(server);
}
