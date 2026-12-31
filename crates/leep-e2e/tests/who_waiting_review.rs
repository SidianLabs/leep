//! `leep who` lists work that landed on its own review ref and waits for a
//! reviewer, after the live sessions: that land keeps the session live
//! (ADR 0095, amendment of 2026-12-28), and it is listed in the waiting
//! group rather than among the live ones. It leaves the group once the
//! request is closed or the work lands on its target. With the real
//! binaries and a review policy on `main`.

mod common;

use std::path::Path;
use std::process::Output;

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

struct As<'a> {
    client: &'a Client,
    token: String,
    session: Option<&'a str>,
}

impl As<'_> {
    fn run(&self, cwd: &Path, args: &[&str]) -> Output {
        let mut c = self.client.cmd(cwd);
        c.env("LEEP_TOKEN", &self.token);
        if let Some(k) = self.session {
            c.env("LEEP_AGENT_SESSION", k);
        }
        c.args(args).output_locked().unwrap()
    }

    fn ok(&self, cwd: &Path, args: &[&str]) -> String {
        let out = self.run(cwd, args);
        assert_ok(&out, &format!("leep {args:?}"));
        stdout(&out)
    }
}

#[test]
fn who_lists_work_waiting_for_review_until_it_lands_or_the_request_closes() {
    let _g = serial();
    let tmp = tempfile::tempdir().unwrap();
    let root = tmp.path();
    let (agent_t, agent_e) = gen_token("agent");
    let (alice_t, alice_e) = gen_token("alice");
    let tokens = root.join("tokens.json");
    std::fs::write(
        &tokens,
        serde_json::json!({ "tokens": [agent_e, alice_e] }).to_string(),
    )
    .unwrap();
    let policy = root.join("review.json");
    std::fs::write(&policy, r#"{ "refs": ["main"] }"#).unwrap();
    let stores = Stores::sqlite(&root.join("data"));
    let server = Server::start_with(
        0,
        &stores,
        root,
        &[
            "--tokens-file",
            tokens.to_str().unwrap(),
            "--review-policy-file",
            policy.to_str().unwrap(),
        ],
    );
    let client = Client::new(&server.url, &root.join("cache"));
    let alice = As {
        client: &client,
        token: alice_t,
        session: None,
    };
    let one = As {
        client: &client,
        token: agent_t.clone(),
        session: Some("agent-one"),
    };
    let two = As {
        client: &client,
        token: agent_t,
        session: Some("agent-two"),
    };

    // main, seeded through a review.
    let seed = root.join("seed");
    let seeder = As {
        client: &client,
        token: two.token.clone(),
        session: None,
    };
    seeder.ok(root, &["init", seed.to_str().unwrap()]);
    std::fs::write(seed.join("a.txt"), "a\n").unwrap();
    seeder.ok(&seed, &["commit", "-m", "seed"]);
    seeder.ok(&seed, &["review", "request", "@", "-m", "seed"]);
    alice.ok(&seed, &["review", "approve", "@"]);
    seeder.ok(&seed, &["land"]);

    // Two agents, each on its own review ref, land there and ask for review.
    let work = |who: &As, name: &str, title: &str| {
        let wc = root.join(name);
        who.ok(root, &["init", wc.to_str().unwrap()]);
        who.ok(&wc, &["switch", "-c", &format!("review/{name}")]);
        who.ok(&wc, &["session", "start", "--title", title]);
        std::fs::write(wc.join(format!("{name}.txt")), "x\n").unwrap();
        who.ok(&wc, &["commit", "-m", name]);
        who.ok(&wc, &["land"]);
        let asked = who.ok(
            &wc,
            &["review", "request", "@", "--ref", "main", "-m", name],
        );
        let id: u64 = asked
            .split("(#")
            .nth(1)
            .and_then(|r| r.split(')').next())
            .and_then(|n| n.parse().ok())
            .unwrap_or_else(|| panic!("{asked}"));
        (wc, id)
    };
    let (wc_one, req_one) = work(&one, "one", "fix \"one\"");
    let (_wc_two, req_two) = work(&two, "two", "fix two");

    // Both wait: still live, and listed in their own group only.
    let who = alice.ok(root, &["who"]);
    assert!(who.contains("nobody is working there"), "{who}");
    assert!(
        who.contains("waiting for review (landed, and the review request is open): 2 sessions"),
        "{who}"
    );
    assert_eq!(who.matches(" (still live) (its ref: ").count(), 2, "{who}");
    for (key, name, id) in [("agent-one", "one", req_one), ("agent-two", "two", req_two)] {
        assert!(who.contains(&format!(" agent {key} [active]")), "{who}");
        // The ref named as the session's own; where it landed, by id.
        assert!(
            who.contains(&format!(
                "(its ref: \"review/{name}\"); waits for review #{id} on \"main\", asked of any reviewer"
            )),
            "{who}"
        );
    }
    // Another agent's title stays quoted and escaped.
    assert!(who.contains(r#"title: "fix \"one\"""#), "{who}");
    // --quiet lists live sessions that went quiet, and nothing else.
    let quiet = alice.ok(root, &["who", "--quiet"]);
    assert!(!quiet.contains("waiting for review"), "{quiet}");
    // Filtered like the list.
    let other = alice.ok(root, &["who", "--principal", "alice"]);
    assert!(!other.contains("waiting for review"), "{other}");
    let json = alice.ok(root, &["--json", "who"]);
    let v: serde_json::Value = serde_json::from_str(&json).unwrap();
    let w = v["waiting_review"].as_array().expect("waiting_review");
    assert_eq!(w.len(), 2, "{v}");
    assert!(
        w.iter()
            .any(|e| e["request"]["id"] == req_one && e["session"]["session"] == "agent-one"),
        "{v}"
    );

    // Approved, not landed yet: still waiting, and said so.
    alice.ok(root, &["review", "approve", "review/one"]);
    let who = alice.ok(root, &["who"]);
    assert!(
        who.contains("approved by \"alice\"; not landed on \"main\" yet"),
        "{who}"
    );

    // Landed on main: the request is closed, and it leaves the list. The
    // server ends the session and closes the request just after the land's
    // answer, so wait for both, for a while.
    one.ok(&wc_one, &["land", "--ref", "main"]);
    let left = |who: &str| {
        !who.contains("agent-one")
            && who
                .contains("waiting for review (landed, and the review request is open): 1 session")
    };
    let mut who = alice.ok(root, &["who"]);
    let until = std::time::Instant::now() + std::time::Duration::from_secs(20);
    while !left(&who) && std::time::Instant::now() < until {
        std::thread::sleep(std::time::Duration::from_millis(50));
        who = alice.ok(root, &["who"]);
    }
    assert!(left(&who), "{who}");

    // The request withdrawn: nothing waits any more, and the session,
    // still live, is listed as a live one.
    two.ok(root, &["review", "cancel", &req_two.to_string()]);
    let who = alice.ok(root, &["who"]);
    assert!(!who.contains("waiting for review"), "{who}");
    assert!(who.starts_with("#"), "{who}");
    assert!(who.contains(" agent agent-two [active]"), "{who}");
    assert!(!who.contains("landed at"), "{who}");
    let json = alice.ok(root, &["--json", "who"]);
    let v: serde_json::Value = serde_json::from_str(&json).unwrap();
    assert!(v.get("waiting_review").is_none(), "{v}");
}
