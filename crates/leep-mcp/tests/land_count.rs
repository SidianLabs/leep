//! A landed call counts the files its changeset changes only when the
//! server answers at once: a server that stops answering after the land,
//! or a land of many files, gets the count of files sent, promptly.

mod common;

use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant};

use axum::extract::Request;
use axum::http::Method;
use axum::middleware::{self, Next};
use common::{call, config, repo, serve, text};
use leep_mcp::Server;
use serde_json::{json, Value};

/// What the server in front of the tested one does.
#[derive(Clone, Default)]
struct Front {
    /// After the next land is answered, nothing is answered for a minute.
    stop_after_land: Arc<AtomicBool>,
    stopped: Arc<AtomicBool>,
    diffs: Arc<AtomicUsize>,
}

fn start() -> (Server, Front) {
    let front = Front::default();
    let f = front.clone();
    let app =
        leep_server::router(repo()).layer(middleware::from_fn(move |req: Request, next: Next| {
            let f = f.clone();
            async move {
                if f.stopped.load(Ordering::SeqCst) {
                    tokio::time::sleep(Duration::from_secs(60)).await;
                }
                if req.uri().path() == "/v1/diff" {
                    f.diffs.fetch_add(1, Ordering::SeqCst);
                }
                let land = req.method() == Method::POST && req.uri().path() == "/v1/land";
                let resp = next.run(req).await;
                if land && f.stop_after_land.load(Ordering::SeqCst) {
                    f.stopped.store(true, Ordering::SeqCst);
                }
                resp
            }
        }));
    (Server::new(config(&serve(app))), front)
}

fn land(s: &Server, changes: Value) -> Value {
    let r = call(
        s,
        "leep_commit_and_land",
        json!({ "message": "work", "force": true, "create_ref": true, "changes": changes }),
    );
    assert_eq!(r["isError"], false, "{}", text(&r));
    r["structuredContent"].clone()
}

#[test]
fn a_server_that_stops_answering_after_the_land_gets_the_count_sent_at_once() {
    let (s, front) = start();
    // A root changeset is counted against the empty tree.
    let v = land(&s, json!([{ "path": "a.txt", "content": "one\n" }]));
    assert_eq!(v["files_changed"], 1, "{v}");
    front.stop_after_land.store(true, Ordering::SeqCst);
    let t = Instant::now();
    let v = land(
        &s,
        json!([{ "path": "a.txt", "content": "two\n" },
               { "path": "b.txt", "content": "b\n" }]),
    );
    let took = t.elapsed();
    assert_eq!(v["status"], "landed", "{v}");
    assert_eq!(v["files_changed"], 2, "{v}");
    assert!(v.get("nothing_changed").is_none(), "{v}");
    assert!(took < Duration::from_secs(5), "the answer took {took:?}");
}

#[test]
fn a_land_of_many_files_reports_the_count_sent_without_asking() {
    let (s, front) = start();
    let many: Vec<Value> = (0..1001)
        .map(|i| json!({ "path": format!("f/{i}.txt"), "content": "x\n" }))
        .collect();
    let v = land(&s, json!(many));
    assert_eq!(v["files_changed"], 1001, "{v}");
    assert_eq!(front.diffs.load(Ordering::SeqCst), 0, "no diff was asked");
    // At the limit, the server's count is asked for.
    let some: Vec<Value> = (0..1000)
        .map(|i| json!({ "path": format!("f/{i}.txt"), "content": "y\n" }))
        .collect();
    let v = land(&s, json!(some));
    assert_eq!(v["files_changed"], 1000, "{v}");
    assert!(front.diffs.load(Ordering::SeqCst) > 0, "a diff was asked");
}
