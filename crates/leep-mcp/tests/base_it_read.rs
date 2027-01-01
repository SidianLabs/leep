//! A land without `base` is checked against the versions of each file this
//! process read or landed, so that another agent's newer change is never
//! undone by a whole file read before it.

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

fn head(s: &Server) -> String {
    let r = call(s, "leep_resolve", json!({ "rev": "main" }));
    data(&r)["id"].as_str().unwrap().to_string()
}

fn read(s: &Server, path: &str) -> String {
    read_at(s, path, "main")
}

fn read_at(s: &Server, path: &str, rev: &str) -> String {
    let r = call(s, "leep_read_file", json!({ "path": path, "rev": rev }));
    assert_eq!(r["isError"], false, "{}", text(&r));
    text(&r)
}

/// Lands `changes` on main as `s`, with `extra` arguments; the result.
fn land(s: &Server, message: &str, changes: Value, extra: Value) -> Value {
    let mut args = json!({ "message": message, "changes": changes, "force": true });
    for (k, v) in extra.as_object().unwrap() {
        args[k] = v.clone();
    }
    call(s, "leep_commit_and_land", args)
}

fn landed(r: &Value) -> String {
    let d = data(r);
    assert_eq!(d["status"], "landed", "{}", text(r));
    d["landed"].as_str().unwrap().to_string()
}

/// A repository with `a.txt` and `b.txt` on main, and two agents.
fn setup() -> (Server, Server) {
    let url = start_server();
    let a = agent(&url, "alice", 1_700_000_000);
    let b = agent(&url, "bob", 1_800_000_000);
    landed(&land(
        &a,
        "start",
        json!([
            { "path": "a.txt", "content": "one\ntwo\nthree\nfour\nfive\nsix\nseven\n" },
            { "path": "b.txt", "content": "bee\n" },
        ]),
        json!({}),
    ));
    (a, b)
}

/// The refusal of a land: an error that stored nothing, naming each file.
fn refused(r: &Value, paths: &[&str]) -> String {
    let t = text(r);
    assert_eq!(r["isError"], true, "{t}");
    assert!(t.starts_with("nothing was stored or landed"), "{t}");
    for p in paths {
        assert!(t.contains(&format!("\n- {p}: ")), "{p}: {t}");
    }
    t
}

#[test]
fn a_file_changed_since_it_was_read_is_refused_with_or_without_force() {
    let (a, b) = setup();
    let read_at = head(&a);
    let mine = read(&a, "a.txt");
    landed(&land(
        &b,
        "bob changes two",
        json!([{ "path": "a.txt", "content": mine.replace("two", "TWO") }]),
        json!({}),
    ));
    let moved = head(&a);
    let edit = mine.replace("seven", "SEVEN");
    for force in [false, true] {
        let r = land(
            &a,
            "alice changes seven",
            json!([{ "path": "a.txt", "content": edit }]),
            json!({ "force": force }),
        );
        let t = refused(&r, &["a.txt"]);
        assert!(t.contains(&format!("a.txt: read at {read_at}")), "{t}");
        assert!(t.contains(&format!("rev \"{moved}\"")), "{t}");
        assert!(t.contains(&format!("base \"{read_at}\"")), "{t}");
        assert_eq!(head(&a), moved, "nothing landed");
    }
    // The way on it names: the revision read as base, and the server merges.
    landed(&land(
        &a,
        "alice changes seven",
        json!([{ "path": "a.txt", "content": edit }]),
        json!({ "base": read_at }),
    ));
    assert_eq!(
        read(&b, "a.txt"),
        "one\nTWO\nthree\nfour\nfive\nsix\nSEVEN\n"
    );
    // The server merged bob's line into the file alice sent: her own copy,
    // without it, is refused as the one she read was.
    let r = land(
        &a,
        "alice changes one",
        json!([{ "path": "a.txt", "content": edit.replace("one", "ONE") }]),
        json!({}),
    );
    let t = refused(&r, &["a.txt"]);
    assert!(t.contains("a.txt: landed by this client as"), "{t}");
}

#[test]
fn a_delete_of_a_file_changed_since_it_was_read_is_refused() {
    let (a, b) = setup();
    read(&a, "b.txt");
    landed(&land(
        &b,
        "bob changes b",
        json!([{ "path": "b.txt", "content": "bee\nbuzz\n" }]),
        json!({}),
    ));
    let moved = head(&a);
    let r = land(
        &a,
        "alice drops b",
        json!([{ "path": "b.txt", "delete": true }]),
        json!({}),
    );
    refused(&r, &["b.txt"]);
    assert_eq!(head(&a), moved);
    // A file deleted since it was read is a change too.
    read(&a, "a.txt");
    landed(&land(
        &b,
        "bob drops a",
        json!([{ "path": "a.txt", "delete": true }]),
        json!({}),
    ));
    let r = land(
        &a,
        "alice edits a",
        json!([{ "path": "a.txt", "content": "one\n" }]),
        json!({}),
    );
    refused(&r, &["a.txt"]);
}

#[test]
fn files_read_at_different_revisions_are_each_named() {
    let (a, b) = setup();
    let first = head(&a);
    read(&a, "a.txt");
    landed(&land(
        &b,
        "bob adds c",
        json!([{ "path": "c.txt", "content": "sea\n" }]),
        json!({}),
    ));
    let second = head(&a);
    read(&a, "b.txt");
    landed(&land(
        &b,
        "bob changes both",
        json!([
            { "path": "a.txt", "content": "one\ntwo\nthree\nfour\n" },
            { "path": "b.txt", "content": "bee\nbuzz\n" },
        ]),
        json!({}),
    ));
    let r = land(
        &a,
        "alice changes both",
        json!([
            { "path": "a.txt", "content": "zero\none\ntwo\nthree\n" },
            { "path": "b.txt", "content": "honey\nbee\n" },
        ]),
        json!({}),
    );
    let t = refused(&r, &["a.txt", "b.txt"]);
    assert!(t.contains(&format!("a.txt: read at {first}")), "{t}");
    assert!(t.contains(&format!("b.txt: read at {second}")), "{t}");
    assert!(t.contains("separate calls"), "{t}");
}

#[test]
fn a_file_unchanged_since_it_was_read_lands() {
    let (a, b) = setup();
    let mine = read(&a, "a.txt");
    landed(&land(
        &b,
        "bob changes b",
        json!([{ "path": "b.txt", "content": "bee\nbuzz\n" }]),
        json!({}),
    ));
    let r = land(
        &a,
        "alice changes three",
        json!([{ "path": "a.txt", "content": mine.replace("three", "THREE") }]),
        json!({}),
    );
    landed(&r);
    assert!(data(&r).get("replaced_unread").is_none(), "{}", text(&r));
    assert_eq!(read(&b, "b.txt"), "bee\nbuzz\n");
}

#[test]
fn a_client_is_not_refused_for_its_own_change() {
    let (a, b) = setup();
    let mine = read(&a, "a.txt");
    let once = mine.replace("one", "ONE");
    landed(&land(
        &a,
        "alice changes one",
        json!([{ "path": "a.txt", "content": once }]),
        json!({}),
    ));
    // Another agent moves main on another file meanwhile.
    landed(&land(
        &b,
        "bob changes b",
        json!([{ "path": "b.txt", "content": "bee\nbuzz\n" }]),
        json!({}),
    ));
    landed(&land(
        &a,
        "alice changes two",
        json!([{ "path": "a.txt", "content": once.replace("two", "TWO") }]),
        json!({}),
    ));
    assert_eq!(
        read(&b, "a.txt"),
        "ONE\nTWO\nthree\nfour\nfive\nsix\nseven\n"
    );
    // Its own delete, then a file of that name made again.
    landed(&land(
        &a,
        "alice drops a",
        json!([{ "path": "a.txt", "delete": true }]),
        json!({}),
    ));
    landed(&land(
        &a,
        "alice makes a again",
        json!([{ "path": "a.txt", "content": "new\n" }]),
        json!({}),
    ));
}

#[test]
fn a_restarted_process_lands_as_before_and_names_what_it_had_not_read() {
    let url = start_server();
    let a = agent(&url, "alice", 1_700_000_000);
    let b = agent(&url, "bob", 1_800_000_000);
    landed(&land(
        &a,
        "start",
        json!([{ "path": "a.txt", "content": "one\n" }]),
        json!({}),
    ));
    read(&a, "a.txt");
    landed(&land(
        &b,
        "bob changes a",
        json!([{ "path": "a.txt", "content": "one\nbob\n" }]),
        json!({}),
    ));
    drop(a);
    let a = agent(&url, "alice", 1_900_000_000);
    let r = land(
        &a,
        "alice after a restart",
        json!([
            { "path": "a.txt", "content": "one\nalice\n" },
            { "path": "new.txt", "content": "fresh\n" },
        ]),
        json!({}),
    );
    landed(&r);
    assert_eq!(
        data(&r)["replaced_unread"],
        json!(["a.txt"]),
        "{}",
        text(&r)
    );
    let items = r["content"].as_array().unwrap();
    let note = (items.iter().skip(1))
        .filter_map(|c| c["text"].as_str())
        .find(|t| t.contains("had not read"))
        .unwrap_or_else(|| panic!("{r}"));
    assert!(note.contains("a.txt"), "{note}");
    assert!(!note.contains("new.txt"), "{note}");
}

#[test]
fn a_file_from_another_ref_counts_only_as_an_older_state_of_the_head() {
    let (a, b) = setup();
    landed(&land(
        &b,
        "bob adds d",
        json!([{ "path": "d.txt", "content": "dee\n" }]),
        json!({}),
    ));
    let main = head(&a);
    // Alice works on a review ref: she lands c.txt there and reads d.txt.
    landed(&land(
        &a,
        "alice starts",
        json!([{ "path": "c.txt", "content": "alice's sea\n" }]),
        json!({ "target_ref": "review/alice", "create_ref": true, "base": main }),
    ));
    let at = data(&call(&a, "leep_resolve", json!({ "rev": "review/alice" })))["id"]
        .as_str()
        .unwrap()
        .to_string();
    let r = call(
        &a,
        "leep_read_file",
        json!({ "path": "d.txt", "rev": "review/alice" }),
    );
    assert_eq!(r["isError"], false, "{}", text(&r));
    // Main moves on both files meanwhile, by bob.
    landed(&land(
        &b,
        "bob on main",
        json!([
            { "path": "c.txt", "content": "bob's sea\n" },
            { "path": "d.txt", "content": "dee\nbob\n" },
        ]),
        json!({}),
    ));
    // Main's line never had alice's c.txt: as a file she never read.
    let r = land(
        &a,
        "alice's c on main",
        json!([{ "path": "c.txt", "content": "alice's sea, on main\n" }]),
        json!({}),
    );
    landed(&r);
    assert_eq!(data(&r)["replaced_unread"], json!(["c.txt"]));
    // The d.txt she read on her ref is main's, before bob changed it.
    let r = land(
        &a,
        "alice's d on main",
        json!([{ "path": "d.txt", "content": "dee\nalice\n" }]),
        json!({}),
    );
    let t = refused(&r, &["d.txt"]);
    assert!(t.contains(&format!("d.txt: read at {at}")), "{t}");
}

#[test]
fn a_file_put_back_since_it_was_read_is_refused() {
    let (a, b) = setup();
    let old = read(&a, "a.txt");
    landed(&land(
        &b,
        "bob changes two",
        json!([{ "path": "a.txt", "content": old.replace("two", "TWO") }]),
        json!({}),
    ));
    let read_at_new = head(&a);
    let new = read(&a, "a.txt");
    landed(&land(
        &b,
        "bob takes it back",
        json!([{ "path": "a.txt", "content": old }]),
        json!({}),
    ));
    // The head has the version alice read first: her copy of the newer one
    // would undo bob's revert.
    let r = land(
        &a,
        "alice changes seven",
        json!([{ "path": "a.txt", "content": new.replace("seven", "SEVEN") }]),
        json!({}),
    );
    let t = refused(&r, &["a.txt"]);
    assert!(t.contains(&format!("a.txt: read at {read_at_new}")), "{t}");
    assert!(t.contains("put back to an older version"), "{t}");
    // Read again, it lands.
    let now = read(&a, "a.txt");
    landed(&land(
        &a,
        "alice changes seven",
        json!([{ "path": "a.txt", "content": now.replace("seven", "SEVEN") }]),
        json!({}),
    ));
}

#[test]
fn a_look_at_an_old_revision_refuses_nothing() {
    let (a, b) = setup();
    let first = head(&a);
    landed(&land(
        &b,
        "bob changes two",
        json!([{ "path": "a.txt", "content": "one\nTWO\n" }]),
        json!({}),
    ));
    // Alice reads the head, then the old revision to compare.
    let now = read(&a, "a.txt");
    assert_eq!(
        read_at(&a, "a.txt", &first),
        "one\ntwo\nthree\nfour\nfive\nsix\nseven\n"
    );
    let r = land(
        &a,
        "alice adds three",
        json!([{ "path": "a.txt", "content": format!("{now}three\n") }]),
        json!({}),
    );
    landed(&r);
    assert!(data(&r).get("replaced_unread").is_none(), "{}", text(&r));
    // In the other order too: the old one first, then the head.
    read(&b, "a.txt");
    let r = land(
        &b,
        "bob adds four",
        json!([{ "path": "a.txt", "content": "one\nTWO\nthree\nfour\n" }]),
        json!({}),
    );
    let second = landed(&r);
    read(&a, "a.txt");
    read_at(&a, "a.txt", &first);
    read_at(&a, "a.txt", &second);
    landed(&land(
        &a,
        "alice adds five",
        json!([{ "path": "a.txt", "content": "one\nTWO\nthree\nfour\nfive\n" }]),
        json!({}),
    ));
}

/// A conflicted land of `a.txt` by alice, who read both files at the start,
/// after bob changed both: the conflict's answer.
fn conflicted(a: &Server, b: &Server) -> (Value, String) {
    let start = head(a);
    let mine = read(a, "a.txt");
    read(a, "b.txt");
    landed(&land(
        b,
        "bob changes one and b",
        json!([
            { "path": "a.txt", "content": mine.replace("one", "ONE-bob") },
            { "path": "b.txt", "content": "bee\nbob\n" },
        ]),
        json!({}),
    ));
    let r = land(
        a,
        "alice changes one",
        json!([{ "path": "a.txt", "content": mine.replace("one", "ONE-alice") }]),
        json!({ "base": start }),
    );
    let v = r["structuredContent"].clone();
    assert_eq!(v["status"], "conflict", "{}", text(&r));
    (v, start)
}

#[test]
fn a_resolution_is_checked_for_the_files_it_adds() {
    let (a, b) = setup();
    let (v, start) = conflicted(&a, &b);
    let id = v["conflict_id"].as_str().unwrap();
    let onto = v["onto"].as_str().unwrap();
    let resolved = "ONE\ntwo\nthree\nfour\nfive\nsix\nseven\n";
    let r = call(
        &a,
        "leep_resolve_and_land",
        json!({ "conflict_id": id, "force": true, "resolutions": [
            { "path": "a.txt", "content": resolved },
            { "path": "b.txt", "content": "bee\nalice\n" },
        ] }),
    );
    let t = refused(&r, &["b.txt"]);
    assert!(!t.contains("\n- a.txt"), "the conflict is not checked: {t}");
    assert!(t.contains(&format!("b.txt: read at {start}")), "{t}");
    assert!(t.contains(&format!("`onto`, {onto}")), "{t}");
    assert!(t.contains(&format!("conflict_id, \"{id}\"")), "{t}");
    assert_eq!(head(&a), onto, "nothing landed");
    // Read again at `onto`, it lands with the same conflict_id.
    let theirs = read_at(&a, "b.txt", onto);
    let r = call(
        &a,
        "leep_resolve_and_land",
        json!({ "conflict_id": id, "force": true, "resolutions": [
            { "path": "a.txt", "content": resolved },
            { "path": "b.txt", "content": format!("{theirs}alice\n") },
        ] }),
    );
    landed(&r);
    // What it landed is known: an edit of it without base lands.
    landed(&land(
        &a,
        "alice again",
        json!([{ "path": "b.txt", "content": "bee\nbob\nalice\nmore\n" }]),
        json!({}),
    ));
}

#[test]
fn a_side_a_conflict_report_showed_counts_as_read_there() {
    let (a, b) = setup();
    let (v, _) = conflicted(&a, &b);
    let ours = v["conflicts"][0]["ours"]["text"].as_str().unwrap();
    // Alice gives up the resolution and edits main's a.txt as the report
    // showed it.
    let r = land(
        &a,
        "alice on bob's a",
        json!([{ "path": "a.txt", "content": format!("{ours}alice\n") }]),
        json!({}),
    );
    landed(&r);
    assert!(data(&r).get("replaced_unread").is_none(), "{}", text(&r));
}

#[test]
fn reads_on_other_refs_do_not_push_out_the_read_at_the_head() {
    let (a, b) = setup();
    let main = head(&a);
    let mine = read(&a, "a.txt");
    // Alice compares with five review refs of bob's, each with its own a.txt.
    for i in 0..5 {
        let r = format!("review/bob-{i}");
        landed(&land(
            &b,
            "bob's own a",
            json!([{ "path": "a.txt", "content": format!("bob {i}\n") }]),
            json!({ "target_ref": r, "create_ref": true, "base": main }),
        ));
        read_at(&a, "a.txt", &r);
    }
    landed(&land(
        &b,
        "bob changes two",
        json!([{ "path": "a.txt", "content": mine.replace("two", "TWO") }]),
        json!({}),
    ));
    let r = land(
        &a,
        "alice changes seven",
        json!([{ "path": "a.txt", "content": mine.replace("seven", "SEVEN") }]),
        json!({}),
    );
    let t = refused(&r, &["a.txt"]);
    assert!(t.contains(&format!("a.txt: read at {main}")), "{t}");
}
