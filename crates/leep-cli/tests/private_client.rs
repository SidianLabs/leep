//! The client guards itself: a request that writes, from a process whose
//! current directory is inside a marked checkout, is refused before it
//! connects, with nothing armed by the CLI. This is what stops `leep-mcp`
//! and `leep-git`, which build a `Client` directly. One test: the current
//! directory is the process's.

use std::net::TcpListener;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::Arc;

use leep_cli::client::Client;
use leep_core::api::CasRefRequest;
use leep_core::Hash;

fn counting_server() -> (String, Arc<AtomicUsize>) {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let url = format!("http://{}", listener.local_addr().unwrap());
    let count = Arc::new(AtomicUsize::new(0));
    let seen = count.clone();
    std::thread::spawn(move || {
        for conn in listener.incoming() {
            seen.fetch_add(1, Ordering::SeqCst);
            drop(conn);
        }
    });
    (url, count)
}

#[test]
fn a_client_in_a_marked_directory_sends_no_write() {
    let dir = tempfile::tempdir().unwrap();
    std::fs::create_dir(dir.path().join(".leep")).unwrap();
    let deep = dir.path().join("a/b");
    std::fs::create_dir_all(&deep).unwrap();
    std::env::set_current_dir(&deep).unwrap();
    let (url, connections) = counting_server();
    // A base URL with a path of its own, as a server for one repository has.
    let client = Client::new(&format!("{url}/repo"));
    let id = leep_core::ChangesetId(Hash::of_blob(b"x"));
    let cas = CasRefRequest {
        expected: None,
        new: Some(id),
        operation: None,
        message: None,
    };

    // Not marked: the write is sent (and fails, the server only counts).
    assert!(client.cas_ref("main", &cas).is_err());
    let sent = connections.load(Ordering::SeqCst);
    assert!(sent > 0);

    // Marked after the client was made: looked up per request.
    std::fs::write(dir.path().join(".leep/private.json"), "{\"since\": 1}").unwrap();
    let e = client.cas_ref("main", &cas).unwrap_err().to_string();
    assert!(e.contains("this checkout is private"), "{e}");
    let e = client
        .put_blob(&Hash::of_blob(b"y"), b"y".to_vec())
        .unwrap_err()
        .to_string();
    assert!(e.contains("this checkout is private"), "{e}");
    assert_eq!(connections.load(Ordering::SeqCst), sent);
    // A read still goes out.
    let _ = client.get_ref("main");
    assert!(connections.load(Ordering::SeqCst) > sent);
}
