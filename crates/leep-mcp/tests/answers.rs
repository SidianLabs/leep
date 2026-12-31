//! What a land's answer says to do next: notices forced past once do not
//! stop again, a session keeps its title, a finished conflict says where it
//! landed, and a server that does not answer is not taken for a bad rev or
//! a land that may have applied.

mod common;

use common::{call, config, start_server, text};
use leep_mcp::Server;
use serde_json::{json, Value};

fn ticking(from: i64) -> impl Fn() -> i64 + Send + Sync + 'static {
    let now = std::sync::atomic::AtomicI64::new(from);
    move || now.fetch_add(1, std::sync::atomic::Ordering::Relaxed)
}

/// A client of the server at `url`, its own agent with its own session.
fn agent(url: &str, name: &str, clock: i64) -> Server {
    let mut c = config(url);
    c.author = name.into();
    c.agent_session = Some(format!("sess-{name}"));
    Server::new(c).with_clock(ticking(clock))
}

fn data(r: &Value) -> Value {
    assert_eq!(r["isError"], false, "{}", text(r));
    r["structuredContent"].clone()
}

fn land(s: &Server, message: &str, changes: Value, extra: Value) -> Value {
    let mut args = json!({ "message": message, "changes": changes });
    for (k, v) in extra.as_object().unwrap() {
        args[k] = v.clone();
    }
    call(s, "leep_commit_and_land", args)
}

fn status(r: &Value) -> String {
    r["structuredContent"]["status"]
        .as_str()
        .unwrap_or("none")
        .to_string()
}

fn start(s: &Server, args: Value) -> Value {
    call(s, "leep_session_start", args)
}

#[test]
fn a_notice_forced_past_stops_no_later_land_until_it_grows() {
    let url = start_server();
    let a = agent(&url, "alice", 1_700_000_000);
    let b = agent(&url, "bob", 1_800_000_000);
    let c = agent(&url, "carol", 1_900_000_000);
    let r = land(
        &a,
        "start",
        json!([
            { "path": "a.txt", "content": "a\n" },
            { "path": "b.txt", "content": "b\n" },
        ]),
        json!({ "force": true }),
    );
    assert_eq!(status(&r), "landed", "{}", text(&r));
    data(&start(
        &a,
        json!({ "title": "alice's work", "scope": ["a.txt", "b.txt"] }),
    ));
    data(&start(
        &b,
        json!({ "title": "bob's work", "claims": ["a.txt"] }),
    ));

    let one = json!([{ "path": "a.txt", "content": "a\n1\n" }]);
    let r = land(&a, "one", one.clone(), json!({}));
    assert_eq!(status(&r), "stopped", "{}", text(&r));
    let r = land(&a, "one", one, json!({ "force": true }));
    assert_eq!(status(&r), "landed", "{}", text(&r));

    // The same claim again: passed over, and said so in one line.
    let r = land(
        &a,
        "two",
        json!([{ "path": "a.txt", "content": "a\n1\n2\n" }]),
        json!({}),
    );
    assert_eq!(status(&r), "landed", "{}", text(&r));
    let passed = &r["structuredContent"]["passed_over"];
    assert_eq!(passed.as_array().map(Vec::len), Some(1), "{r}");
    assert!(
        passed[0]
            .as_str()
            .unwrap()
            .starts_with("[claimed] session #"),
        "{r}"
    );
    let line = (r["content"].as_array().unwrap().iter())
        .filter_map(|c| c["text"].as_str())
        .find(|t| t.starts_with("Not stopped for 1 notice"))
        .unwrap_or_else(|| panic!("{r}"));
    assert!(!line.contains("a.txt"), "paths stay in the fence: {line}");

    // It grew to another file: that one stops.
    data(&start(&b, json!({ "claims": ["a.txt", "b.txt"] })));
    let r = land(
        &a,
        "three",
        json!([{ "path": "b.txt", "content": "b\n3\n" }]),
        json!({}),
    );
    assert_eq!(status(&r), "stopped", "{}", text(&r));

    // Another session's claim on the same file stops too.
    data(&start(
        &c,
        json!({ "title": "carol's work", "claims": ["a.txt"] }),
    ));
    let r = land(
        &a,
        "four",
        json!([{ "path": "a.txt", "content": "a\n1\n2\n4\n" }]),
        json!({}),
    );
    assert_eq!(status(&r), "stopped", "{}", text(&r));
    assert_eq!(
        r["structuredContent"]["notices"].as_array().map(Vec::len),
        Some(1),
        "{r}"
    );
}

#[test]
fn a_session_declared_again_without_title_keeps_it() {
    let url = start_server();
    let a = agent(&url, "alice", 1_700_000_000);
    let r = start(&a, json!({ "task_key": "T-1" }));
    assert_eq!(r["isError"], true, "{r}");
    assert!(
        text(&r).contains("title is required to start a session"),
        "{}",
        text(&r)
    );
    let v = data(&start(
        &a,
        json!({ "title": "fix the parser", "task_key": "T-1" }),
    ));
    assert_eq!(v["session"]["untrusted"]["title"], "fix the parser", "{v}");
    let v = data(&start(&a, json!({ "task_key": "T-2" })));
    assert_eq!(v["session"]["untrusted"]["title"], "fix the parser", "{v}");
    assert_eq!(v["session"]["task_key"], "T-2", "{v}");
}

#[test]
fn a_resolution_repeated_after_it_landed_says_where() {
    let url = start_server();
    let a = agent(&url, "alice", 1_700_000_000);
    let b = agent(&url, "bob", 1_800_000_000);
    let r = land(
        &a,
        "start",
        json!([{ "path": "a.txt", "content": "one\n" }]),
        json!({}),
    );
    assert_eq!(status(&r), "landed", "{}", text(&r));
    let base = r["structuredContent"]["landed"].clone();
    let r = land(
        &b,
        "bob",
        json!([{ "path": "a.txt", "content": "bob\n" }]),
        json!({ "base": base, "force": true }),
    );
    assert_eq!(status(&r), "landed", "{}", text(&r));
    let r = land(
        &a,
        "alice",
        json!([{ "path": "a.txt", "content": "alice\n" }]),
        json!({ "base": base, "force": true }),
    );
    assert_eq!(status(&r), "conflict", "{}", text(&r));
    let id = r["structuredContent"]["conflict_id"].clone();
    let args = json!({ "conflict_id": id, "force": true, "resolutions": [
        { "path": "a.txt", "content": "bob\nalice\n" } ] });
    let done = data(&call(&a, "leep_resolve_and_land", args.clone()));
    assert_eq!(done["status"], "landed", "{done}");
    let again = call(&a, "leep_resolve_and_land", args);
    let v = data(&again);
    assert_eq!(v["status"], "already_landed", "{v}");
    assert_eq!(v["landed"], done["landed"], "{v}");
    assert!(
        text(&again).contains("already resolved"),
        "{}",
        text(&again)
    );
}

#[test]
fn a_server_that_does_not_answer_is_not_a_bad_rev_nor_a_land() {
    // Nothing listens there.
    let down = Server::new(config("http://127.0.0.1:9"));
    let r = call(&down, "leep_resolve", json!({ "rev": "main" }));
    assert_eq!(r["isError"], true, "{r}");
    assert!(!text(&r).contains("Use a ref name"), "{}", text(&r));
    assert!(text(&r).contains("did not answer"), "{}", text(&r));
    let r = land(
        &down,
        "x",
        json!([{ "path": "a.txt", "content": "a\n" }]),
        json!({ "base": "0123abcd" }),
    );
    assert_eq!(r["isError"], true, "{r}");
    assert!(!text(&r).contains("may have applied"), "{}", text(&r));
    let r = land(
        &down,
        "x",
        json!([{ "path": "a.txt", "content": "a\n" }]),
        json!({}),
    );
    assert_eq!(r["isError"], true, "{r}");
    assert!(!text(&r).contains("may have applied"), "{}", text(&r));

    // A rev the server does not know still gets the advice.
    let url = start_server();
    let s = Server::new(config(&url));
    let r = call(&s, "leep_resolve", json!({ "rev": "no-such-ref" }));
    assert_eq!(r["isError"], true, "{r}");
    assert!(text(&r).contains("Use a ref name"), "{}", text(&r));
}
