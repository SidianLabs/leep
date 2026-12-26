//! `leep who <path>` names the open review refs that change the path
//! (ADR 0140), with the real binaries: the working copy's own ref is
//! marked, a landed ref is not named, and `--json` carries them beside the
//! sessions.

mod common;

use std::path::Path;
use std::time::Duration;

use common::*;

/// `leep who <path>` in `wc` until its text names `want`, or panic.
fn who_until(client: &Client, wc: &Path, path: &str, want: &str) -> String {
    for _ in 0..200 {
        let text = client.ok(wc, &["who", path]);
        if text.contains(want) {
            return text;
        }
        // The server works refs out in the background after a miss.
        std::thread::sleep(Duration::from_millis(50));
    }
    panic!("`leep who {path}` never named {want:?}");
}

#[test]
fn who_names_the_review_refs_that_change_a_path() {
    let _g = serial();
    let tmp = tempfile::tempdir().unwrap();
    let root = tmp.path();
    let stores = Stores::sqlite(&root.join("data"));
    let mut server = Server::start(&stores, root);
    let client = Client::new(&server.url, &root.join("cache"));
    let seed = root.join("seed");
    client.ok(root, &["init", seed.to_str().unwrap()]);
    write(&seed, "src/a.rs", "0\n");
    write(&seed, "src/b.rs", "0\n");
    client.ok(&seed, &["commit", "-m", "seed"]);
    client.ok(&seed, &["land"]);

    let branch = |name: &str, file: &str| {
        let wc = root.join(name.replace('/', "-"));
        client.ok(root, &["init", wc.to_str().unwrap()]);
        client.ok(&wc, &["switch", "-c", name]);
        write(&wc, file, &format!("{name}\n"));
        client.ok(&wc, &["commit", "-m", name]);
        client.ok(&wc, &["land"]);
        wc
    };
    let one = branch("review/one", "src/a.rs");
    branch("review/two", "src/a.rs");
    branch("review/other", "src/b.rs");

    // Nobody has a session there, but two refs change the file; the
    // working copy's own ref is marked.
    let text = who_until(&client, &one, "src/a.rs", "review/two");
    assert!(
        text.contains("open review refs that change src/a.rs:"),
        "{text}"
    );
    assert!(!text.contains("nobody is working there"), "{text}");
    let line = |needle: &str| {
        text.lines()
            .find(|l| l.contains(needle))
            .unwrap_or_else(|| panic!("no {needle:?} in {text}"))
            .to_string()
    };
    assert!(line("review/one").ends_with("(this ref)"), "{text}");
    assert!(line("review/two").contains("moved"), "{text}");
    assert!(!text.contains("review/other"), "{text}");

    // A directory lists the files below it.
    let dir = who_until(&client, &seed, "src", "review/other");
    assert!(dir.contains("    src/b.rs"), "{dir}");

    // --json: the sessions answer as before, the refs beside it.
    let v = client.json(&seed, &["who", "src/a.rs"]);
    assert!(v["sessions"].is_array(), "{v}");
    let mut names: Vec<&str> = v["review_refs"]["refs"]
        .as_array()
        .unwrap()
        .iter()
        .map(|r| r["name"].as_str().unwrap())
        .collect();
    names.sort();
    assert_eq!(names, ["review/one", "review/two"], "{v}");

    // After a restart the server knows no ref yet: `who` names them after
    // asking again, or says they are still being worked out, never only
    // that nobody works there.
    let port = server.addr.port();
    server.kill();
    let _server = Server::start_on(port, &stores, root);
    let text = client.ok(&seed, &["who", "src/a.rs"]);
    assert!(
        text.contains("review/two") || text.contains("still working out some open review refs"),
        "{text}"
    );

    // review/one lands on main as itself: it is no longer named.
    client.ok(&one, &["land", "--ref", "main"]);
    for _ in 0..200 {
        let text = client.ok(&seed, &["who", "src/a.rs"]);
        if !text.contains("review/one") {
            assert!(text.contains("review/two"), "{text}");
            return;
        }
        std::thread::sleep(Duration::from_millis(50));
    }
    panic!("a landed ref is still named");
}

/// A path nobody works on prints what it always printed.
#[test]
fn who_on_a_quiet_path_prints_as_before() {
    let _g = serial();
    let tmp = tempfile::tempdir().unwrap();
    let root = tmp.path();
    let stores = Stores::sqlite(&root.join("data"));
    let server = Server::start(&stores, root);
    let client = Client::new(&server.url, &root.join("cache"));
    let seed = root.join("seed");
    client.ok(root, &["init", seed.to_str().unwrap()]);
    write(&seed, "a.txt", "0\n");
    client.ok(&seed, &["commit", "-m", "seed"]);
    client.ok(&seed, &["land"]);
    assert_eq!(
        client.ok(&seed, &["who", "a.txt"]),
        "nobody is working there\n"
    );
    let v = client.json(&seed, &["who", "a.txt"]);
    assert_eq!(v["review_refs"]["refs"], serde_json::json!([]), "{v}");
}
