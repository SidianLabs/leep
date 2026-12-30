//! A blob cache that cannot be written (read-only, a full disk) does not
//! fail a tool that reads: the content arrived. It is still checked against
//! its hash.

mod common;

use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;

use axum::extract::Request;
use axum::middleware::{self, Next};
use axum::response::IntoResponse;
use common::{call, config, repo, serve, text};
use leep_cli::cache::Cache;
use leep_mcp::Server;
use serde_json::json;

#[test]
fn reads_go_on_without_a_cache_that_cannot_be_written() {
    let wrong = Arc::new(AtomicBool::new(false));
    let w = wrong.clone();
    let app =
        leep_server::router(repo()).layer(middleware::from_fn(move |req: Request, next: Next| {
            let w = w.clone();
            async move {
                if w.load(Ordering::SeqCst) && req.uri().path().starts_with("/v1/blobs/") {
                    return "other\n".into_response();
                }
                next.run(req).await
            }
        }));
    let mut c = config(&serve(app));
    // Its parent is a file, so nothing can be written there.
    let dir = tempfile::tempdir().unwrap();
    std::fs::write(dir.path().join("file"), "").unwrap();
    c.cache = Some(Cache::new(dir.path().join("file").join("cache")));
    let s = Server::new(c);

    let r = call(
        &s,
        "leep_commit_and_land",
        json!({ "message": "one", "changes": [{ "path": "a.txt", "content": "one\n" }] }),
    );
    assert_eq!(r["isError"], false, "{}", text(&r));
    // The tool that reads files through the cache.
    let read = || call(&s, "leep_diff", json!({ "to": "main" }));
    for _ in 0..2 {
        let r = read();
        assert_eq!(r["isError"], false, "{}", text(&r));
        assert!(text(&r).contains("+one"), "{}", text(&r));
    }
    wrong.store(true, Ordering::SeqCst);
    let r = read();
    assert_eq!(r["isError"], true, "{}", text(&r));
    assert!(text(&r).contains("does not match hash"), "{}", text(&r));
}
