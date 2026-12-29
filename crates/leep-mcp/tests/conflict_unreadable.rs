//! A conflict whose sides cannot all be read is still reported, with its
//! `conflict_id` and which side is missing, against a real in-process
//! `leep-server` that fails chosen blob reads.

mod common;

use std::collections::HashSet;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use axum::extract::Request;
use axum::http::StatusCode;
use axum::middleware::{self, Next};
use axum::response::IntoResponse;
use common::{call, config, repo, serve, text};
use leep_core::Hash;
use leep_mcp::tools::ReportLimits;
use leep_mcp::Server;
use serde_json::{json, Value};

const BASE: &str = "one\ntwo\n";
const OURS: &str = "one\nours\n";
const THEIRS: &str = "one\ntheirs\n";

/// Blob reads that fail, and how many blob reads came.
#[derive(Clone, Default)]
struct Faults {
    /// Answered 500: these objects are damaged.
    damaged: Arc<Mutex<HashSet<String>>>,
    /// Every blob read is answered 503, as by a proxy with no server.
    away: Arc<AtomicBool>,
    /// Every blob read is answered 429 with this `Retry-After`, if not 0.
    limited: Arc<AtomicUsize>,
    /// Every blob read is answered 500 after this many seconds, if not 0.
    slow: Arc<AtomicUsize>,
    /// Every blob read is answered rightly, this many milliseconds late.
    late: Arc<AtomicUsize>,
    /// A question for a merge base is not answered for a minute.
    base_hangs: Arc<AtomicBool>,
    reads: Arc<AtomicUsize>,
}

impl Faults {
    fn damage(&self, content: &str) {
        let h = Hash::of_blob(content.as_bytes()).to_string();
        self.damaged.lock().unwrap().insert(h);
    }
    fn mend(&self) {
        self.damaged.lock().unwrap().clear();
        self.away.store(false, Ordering::SeqCst);
        self.limited.store(0, Ordering::SeqCst);
        self.slow.store(0, Ordering::SeqCst);
        self.late.store(0, Ordering::SeqCst);
        self.base_hangs.store(false, Ordering::SeqCst);
    }
}

fn start() -> (Server, Faults) {
    let faults = Faults::default();
    let f = faults.clone();
    let app =
        leep_server::router(repo()).layer(middleware::from_fn(move |req: Request, next: Next| {
            let f = f.clone();
            async move {
                if let Some(h) = req.uri().path().strip_prefix("/v1/blobs/") {
                    f.reads.fetch_add(1, Ordering::SeqCst);
                    if f.away.load(Ordering::SeqCst) {
                        return StatusCode::SERVICE_UNAVAILABLE.into_response();
                    }
                    let wait = f.limited.load(Ordering::SeqCst);
                    if wait > 0 {
                        let after = [("retry-after", wait.to_string())];
                        return (StatusCode::TOO_MANY_REQUESTS, after).into_response();
                    }
                    let slow = f.slow.load(Ordering::SeqCst) as u64;
                    if slow > 0 {
                        tokio::time::sleep(Duration::from_secs(slow)).await;
                        return StatusCode::INTERNAL_SERVER_ERROR.into_response();
                    }
                    if f.damaged.lock().unwrap().contains(h) {
                        return StatusCode::INTERNAL_SERVER_ERROR.into_response();
                    }
                    let late = f.late.load(Ordering::SeqCst) as u64;
                    tokio::time::sleep(Duration::from_millis(late)).await;
                }
                if req.uri().path() == "/v1/merge-base" && f.base_hangs.load(Ordering::SeqCst) {
                    tokio::time::sleep(Duration::from_secs(60)).await;
                }
                next.run(req).await
            }
        }));
    (Server::new(config(&serve(app))), faults)
}

fn data(r: &Value) -> Value {
    assert_eq!(r["isError"], false, "{}", text(r));
    r["structuredContent"].clone()
}

fn land(s: &Server, target: &str, base: Option<&str>, content: &str) -> Value {
    let mut args = json!({
        "message": "work", "target_ref": target, "create_ref": true,
        "changes": [{ "path": "a.txt", "content": content }],
    });
    if let Some(b) = base {
        args["base"] = json!(b);
    }
    call(s, "leep_commit_and_land", args)
}

/// `main` at [`OURS`], and the id of its parent, at [`BASE`].
fn main_moved(s: &Server) -> String {
    let base = data(&land(s, "main", None, BASE))["landed"]
        .as_str()
        .unwrap()
        .to_string();
    data(&land(s, "main", Some(&base), OURS));
    base
}

/// `r` is a conflict report that names its unreadable sides, and resolving
/// by its id lands.
fn resolved_by_its_id(s: &Server, r: &Value, unread: &[&str], target: &str, done_as: &str) {
    assert_eq!(r["isError"], true, "{}", text(r));
    let v = &r["structuredContent"];
    assert_eq!(v["status"], "conflict", "{}", text(r));
    let c = &v["conflicts"][0];
    assert_eq!(c["path"], "a.txt");
    for side in ["base", "ours", "theirs"] {
        let is = unread.contains(&side);
        assert_eq!(c[side]["unreadable"].is_string(), is, "{side}: {c}");
        assert_eq!(c[side]["text"].is_string(), !is, "{side}: {c}");
        assert!(c[side]["size"].is_u64(), "{side}: {c}");
    }
    let said = match unread.len() {
        1 => "The text of 1 side could not be read just now: it has".to_string(),
        n => format!("The text of {n} sides could not be read just now: each has"),
    };
    assert!(text(r).contains(&said), "{}", text(r));
    assert_eq!(v["read_sides"]["tool"], "leep_read_file", "{v}");
    let id = v["conflict_id"].as_str().expect("the conflict's id");
    assert!(text(r).contains(id));
    let done = data(&call(
        s,
        "leep_resolve_and_land",
        json!({ "conflict_id": id,
                "resolutions": [{ "path": "a.txt", "content": "one\nboth\n" }] }),
    ));
    assert_eq!(done["status"], done_as, "{done}");
    let read = json!({ "path": "a.txt", "rev": target });
    assert_eq!(text(&call(s, "leep_read_file", read)), "one\nboth\n");
}

#[test]
fn a_conflict_with_a_side_that_cannot_be_read_still_names_its_id() {
    let (s, faults) = start();
    let base = main_moved(&s);
    faults.damage(OURS);
    let r = land(&s, "main", Some(&base), THEIRS);
    // The side is read where the report says.
    let v = &r["structuredContent"];
    let at = v["read_sides"]["ours"].clone();
    let read = |rev: &Value| call(&s, "leep_read_file", json!({ "path": "a.txt", "rev": rev }));
    faults.mend();
    assert_eq!(text(&read(&at)), OURS);
    resolved_by_its_id(&s, &r, &["ours"], "main", "landed");
}

#[test]
fn a_merge_conflict_with_a_side_that_cannot_be_read_still_names_its_id() {
    let (s, faults) = start();
    let base = main_moved(&s);
    data(&land(&s, "review/work", Some(&base), THEIRS));
    faults.damage(BASE);
    let r = call(&s, "leep_merge", json!({ "ref": "review/work" }));
    faults.mend();
    resolved_by_its_id(&s, &r, &["base"], "review/work", "merged");
}

/// Once the server does not answer, the other sides are not asked for:
/// each would wait as long again before the agent has its answer.
#[test]
fn a_server_that_went_away_is_asked_for_one_side_only() {
    let (s, faults) = start();
    let base = main_moved(&s);
    faults.away.store(true, Ordering::SeqCst);
    let before = faults.reads.load(Ordering::SeqCst);
    let r = land(&s, "main", Some(&base), THEIRS);
    let asked = faults.reads.load(Ordering::SeqCst) - before;
    // What one read of an answer like that sends: a diff stops at its first.
    let before = faults.reads.load(Ordering::SeqCst);
    let diff = json!({ "from": base, "to": "main" });
    assert_eq!(call(&s, "leep_diff", diff)["isError"], true);
    let one = faults.reads.load(Ordering::SeqCst) - before;
    faults.mend();
    assert!(
        asked > 0 && asked <= one,
        "{asked} reads, one side sends {one}"
    );
    resolved_by_its_id(&s, &r, &["base", "ours", "theirs"], "main", "landed");
}

/// Conflicts at `n` paths whose sides' reads go as `fail` sets it: the
/// report, how long it took and how many blob reads it sent. Its conflict
/// is resolved by its id afterwards.
fn many(s: &Server, faults: &Faults, n: usize, fail: impl Fn()) -> (Value, Duration, usize) {
    let files = |v: &str| -> Vec<Value> {
        (0..n)
            .map(|i| json!({ "path": format!("f{i}"), "content": format!("{v} {i}\n") }))
            .collect()
    };
    let land = |base: Option<&str>, v: &str| {
        let mut args = json!({
            "message": "work", "target_ref": "main", "create_ref": true, "changes": files(v),
        });
        if let Some(b) = base {
            args["base"] = json!(b);
        }
        call(s, "leep_commit_and_land", args)
    };
    let first = data(&land(None, "base"));
    let base = first["landed"].as_str().unwrap();
    data(&land(Some(base), "ours"));
    fail();
    let before = faults.reads.load(Ordering::SeqCst);
    let started = Instant::now();
    let r = land(Some(base), "theirs");
    let took = started.elapsed();
    let asked = faults.reads.load(Ordering::SeqCst) - before;
    faults.mend();
    let v = r["structuredContent"].clone();
    assert_eq!(v["status"], "conflict", "{}", text(&r));
    assert_eq!(v["conflicts"].as_array().unwrap().len(), n, "{v}");
    let unread = reasons(&v).iter().filter(|w| !w.is_empty()).count();
    let said = format!("The text of {unread} side");
    assert_eq!(text(&r).contains(&said), unread > 0, "{}", text(&r));
    let done = data(&call(
        s,
        "leep_resolve_and_land",
        json!({ "conflict_id": v["conflict_id"], "resolutions": files("both") }),
    ));
    assert_eq!(done["status"], "landed", "{done}");
    (v, took, asked)
}

/// The sides of `v` in the order they are read, as `unreadable` has them;
/// empty for one with its text.
fn reasons(v: &Value) -> Vec<String> {
    let side = |s: &Value| match s["unreadable"].as_str() {
        Some(why) => why.to_string(),
        None => {
            assert!(s["text"].is_string(), "{s}");
            String::new()
        }
    };
    let conflicts = v["conflicts"].as_array().unwrap().iter();
    conflicts
        .flat_map(|c| ["base", "ours", "theirs"].map(|s| side(&c[s])))
        .collect()
}

const TIME_UP: &str = "the time for reading this report's sides ran out";

/// A rate limit that outlasts the retries of one side ends the reading: the
/// other sides would each wait as long.
#[test]
fn a_rate_limited_report_asks_for_one_side_only() {
    let (s, faults) = start();
    let (v, took, asked) = many(&s, &faults, 3, || faults.limited.store(1, Ordering::SeqCst));
    // The client's own tries for one read; nine sides would be 36.
    assert_eq!(asked, 4);
    assert!(took < Duration::from_secs(20), "{took:?}");
    let why = reasons(&v);
    assert!(why[0].contains("429"), "{why:?}");
    for w in &why[1..] {
        assert!(w.starts_with("not asked for: "), "{why:?}");
    }
}

/// The sides share one time limit, which also cuts off a read in flight,
/// so a slow server does not hold the report up once per side.
#[test]
fn a_report_from_a_slow_server_comes_after_its_time_limit() {
    let (s, faults) = start();
    let s = s.with_report_limits(ReportLimits {
        failing: Duration::from_secs(4),
        ..ReportLimits::default()
    });
    let (v, took, asked) = many(&s, &faults, 3, || faults.slow.store(3, Ordering::SeqCst));
    // One answered after 3 s, one cut off; nine would take 27 s.
    assert!((1..=2).contains(&asked), "{asked} reads");
    assert!(took < Duration::from_secs(15), "{took:?}");
    let why = reasons(&v);
    for w in &why[2..] {
        assert_eq!(*w, format!("not asked for: {TIME_UP}"));
    }
}

/// A read still open when the time is up is cut off, and its side says
/// that, not that the server cannot be reached.
#[test]
fn a_read_that_never_ends_is_cut_off_at_the_time_limit() {
    let (s, faults) = start();
    let s = s.with_report_limits(ReportLimits {
        failing: Duration::from_secs(2),
        ..ReportLimits::default()
    });
    let (v, took, asked) = many(&s, &faults, 1, || faults.slow.store(60, Ordering::SeqCst));
    assert_eq!(asked, 1);
    assert!(took < Duration::from_secs(20), "{took:?}");
    let unasked = format!("not asked for: {TIME_UP}");
    assert_eq!(reasons(&v), [TIME_UP, &unasked, &unasked]);
}

/// Reads that succeed do not use up the time for those that fail: a distant
/// server's report is whole.
#[test]
fn a_distant_server_that_answers_is_read_to_the_end() {
    let (s, faults) = start();
    let s = s.with_report_limits(ReportLimits {
        failing: Duration::from_secs(2),
        ..ReportLimits::default()
    });
    let (v, took, asked) = many(&s, &faults, 5, || faults.late.store(200, Ordering::SeqCst));
    assert_eq!(asked, 15);
    assert!(took >= Duration::from_secs(3), "{took:?}");
    assert_eq!(reasons(&v), vec![""; 15]);
}

/// Reads that succeed have a limit too.
#[test]
fn a_report_of_many_late_sides_ends_at_its_time_limit() {
    let (s, faults) = start();
    let s = s.with_report_limits(ReportLimits {
        reading: Duration::from_secs(2),
        ..ReportLimits::default()
    });
    let (v, _, asked) = many(&s, &faults, 4, || faults.late.store(500, Ordering::SeqCst));
    assert!(asked <= 4, "{asked} reads");
    assert_eq!(reasons(&v)[11], format!("not asked for: {TIME_UP}"));
}

/// The merge base named beside a side that was not read is asked for in
/// what is left of the time.
#[test]
fn a_merge_base_that_does_not_come_does_not_hold_the_report_up() {
    let (s, faults) = start();
    let s = s.with_report_limits(ReportLimits {
        failing: Duration::from_secs(2),
        ..ReportLimits::default()
    });
    let base = main_moved(&s);
    faults.damage(OURS);
    faults.base_hangs.store(true, Ordering::SeqCst);
    let started = Instant::now();
    let r = land(&s, "main", Some(&base), THEIRS);
    let took = started.elapsed();
    faults.mend();
    assert!(took < Duration::from_secs(20), "{took:?}");
    let read = &r["structuredContent"]["read_sides"];
    assert!(read["base"].is_null() && read["ours"].is_string(), "{read}");
    resolved_by_its_id(&s, &r, &["ours"], "main", "landed");
}

/// A read refused for longer than the limit has left is not sent again.
#[test]
fn a_retry_past_the_time_limit_is_not_waited_for() {
    let (s, faults) = start();
    let s = s.with_report_limits(ReportLimits {
        failing: Duration::from_secs(5),
        ..ReportLimits::default()
    });
    let (v, _, asked) = many(&s, &faults, 1, || faults.limited.store(9, Ordering::SeqCst));
    assert_eq!(asked, 1);
    let why = reasons(&v);
    // The server's own refusal, not a time that ran out.
    assert!(why[0].contains("429"), "{why:?}");
}

/// A conflict left out after its sides were read counts as left out, not
/// also as unreadable.
#[test]
fn a_conflict_left_out_is_not_counted_as_unreadable() {
    let (s, faults) = start();
    let s = s.with_report_limits(ReportLimits {
        text: 2_000,
        ..ReportLimits::default()
    });
    let quotes = "\"".repeat(600);
    let files = |a: &str, b: &str| json!([{ "path": "a.txt", "content": a }, { "path": "b.txt", "content": b }]);
    let land = |base: Option<&str>, changes: Value| {
        let mut args = json!({
            "message": "work", "target_ref": "main", "create_ref": true, "changes": changes,
        });
        if let Some(b) = base {
            args["base"] = json!(b);
        }
        call(&s, "leep_commit_and_land", args)
    };
    let first = data(&land(None, files("a\n", "b\n")));
    let base = first["landed"].as_str().unwrap();
    data(&land(Some(base), files("a ours\n", "b ours\n")));
    faults.damage("b ours\n");
    // The second fits by its sizes, but not once its quotes are escaped, so
    // its sides are read first.
    let before = faults.reads.load(Ordering::SeqCst);
    let r = land(Some(base), files("a theirs\n", &quotes));
    assert_eq!(faults.reads.load(Ordering::SeqCst) - before, 6);
    let v = &r["structuredContent"];
    assert_eq!(v["conflicts"][1]["text_left_out"], true, "{v}");
    assert!(v["conflicts"][1]["ours"].get("unreadable").is_none(), "{v}");
    assert!(text(&r).contains("the text of 1 conflicting paths was left out"));
    assert!(!text(&r).contains("could not be read"), "{}", text(&r));
}
