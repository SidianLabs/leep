//! An MCP server started inside a private checkout (`leep private on`)
//! sends no write: its client checks each request. Its own process, since
//! the current directory is the process's.

mod common;

use common::{call, config, start_server, text};
use leep_mcp::Server;
use serde_json::json;

#[test]
fn a_write_tool_in_a_marked_directory_is_refused() {
    // Not a test server under cargo's rule: the guard applies in full.
    std::env::remove_var("CARGO_MANIFEST_DIR");
    let url = start_server();
    let s = Server::new(config(&url));
    let dir = tempfile::tempdir().unwrap();
    std::fs::create_dir(dir.path().join(".leep")).unwrap();
    std::env::set_current_dir(dir.path()).unwrap();
    // Marked after the server started.
    std::fs::write(dir.path().join(".leep/private.json"), "{\"since\": 1}").unwrap();
    let r = call(&s, "leep_session_start", json!({ "title": "t" }));
    assert_eq!(r["isError"], true, "{r}");
    assert!(text(&r).contains("this checkout is private"), "{r}");
    std::fs::remove_file(dir.path().join(".leep/private.json")).unwrap();
    let r = call(&s, "leep_session_start", json!({ "title": "t" }));
    assert_eq!(r["isError"], false, "{r}");
}
