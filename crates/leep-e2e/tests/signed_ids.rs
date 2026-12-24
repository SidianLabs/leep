//! Honest signatures are never refused. Against the real server, a signed
//! commit, amend, merge, cherry-pick, revert and squash each pass the
//! checks leep makes before it signs, and land on a ref that takes only
//! trusted signatures. The messages end in blank lines or hold non-ASCII
//! letters, so the server must store them as sent for the ids to agree.

mod common;

use std::fs;
use std::path::Path;

use common::*;

const TRAILING: &str = "cli: a message that ends in blank lines\n\nIts body.\n\n\n";
const NON_ASCII: &str = "docs: Grüße, añadir, ŝanĝo, 日本語\n\nÜber die Änderung.\n";

#[test]
fn honest_signatures_are_never_refused() {
    let _g = serial();
    let tmp = tempfile::tempdir().unwrap();
    let root = tmp.path();
    let offline = Client::new("http://127.0.0.1:1", &root.join("cache"));
    let keyfile = root.join("alice.key");
    let key = keyfile.to_str().unwrap();
    let out = offline.ok(root, &["keygen", "--out", key, "--name", "alice"]);
    let entry: serde_json::Value = serde_json::from_str(out.trim()).unwrap();
    let keys = root.join("keys.json");
    fs::write(&keys, serde_json::json!({ "keys": [entry] }).to_string()).unwrap();
    for (name, body) in [("trailing.txt", TRAILING), ("non_ascii.txt", NON_ASCII)] {
        fs::write(root.join(name), body).unwrap();
    }
    let trailing = root.join("trailing.txt");
    let trailing = trailing.to_str().unwrap();
    let non_ascii = root.join("non_ascii.txt");
    let non_ascii = non_ascii.to_str().unwrap();

    let stores = Stores::sqlite(&root.join("data"));
    let server = Server::start_with(
        0,
        &stores,
        root,
        &[
            "--signing-keys-file",
            keys.to_str().unwrap(),
            "--require-signatures",
            "main",
        ],
    );
    let client = Client::new(&server.url, &root.join("cache"));
    let wc = root.join("wc");
    client.ok(root, &["init", wc.to_str().unwrap()]);

    // Each signing command says it signed; each land on main needs it.
    let signed = |args: &[&str]| {
        let mut all = args.to_vec();
        all.extend(["--sign", key]);
        let out = client.run(&wc, &all);
        assert_ok(&out, &format!("{args:?}"));
        assert!(
            stderr(&out).contains("signed as alice") || stdout(&out).contains("signed as alice"),
            "{args:?}: {}",
            stderr(&out)
        );
    };
    let land = |wc: &Path| {
        let out = client.ok(wc, &["land"]);
        assert!(out.contains("Landed"), "{out}");
    };

    write(&wc, "t.txt", "t\n");
    signed(&["commit", "-F", trailing]);
    land(&wc);
    let first = head(&client, &wc, "main");

    write(&wc, "u.txt", "u\n");
    signed(&["commit", "-m", "u"]);
    write(&wc, "u.txt", "u2\n");
    signed(&["amend", "-F", non_ascii]);
    land(&wc);

    client.ok(&wc, &["switch", "-c", "side"]);
    write(&wc, "s.txt", "s\n");
    signed(&["commit", "-F", non_ascii]);
    land(&wc);
    client.ok(&wc, &["switch", "main"]);
    write(&wc, "m.txt", "m\n");
    signed(&["commit", "-F", trailing]);
    signed(&["merge", "side", "-m", "Zusammenführung: señal"]);
    land(&wc);

    client.ok(&wc, &["switch", "-c", "other"]);
    write(&wc, "o.txt", "o\n");
    signed(&["commit", "-F", trailing]);
    land(&wc);
    let other = head(&client, &wc, "other");
    client.ok(&wc, &["switch", "main"]);
    write(&wc, "d.txt", "d\n");
    signed(&["commit", "-F", non_ascii]);
    signed(&["cherry-pick", &other]);
    land(&wc);

    signed(&["revert", &first]);
    land(&wc);
    // The server's copy of the inverse: its metadata names what it copies.
    let copy = head(&client, &wc, "main");

    client.ok(&wc, &["switch", "-c", "feat"]);
    write(&wc, "f.txt", "f\n");
    signed(&["commit", "-m", "f1"]);
    write(&wc, "f.txt", "f2\n");
    signed(&["commit", "-F", trailing]);
    land(&wc);
    signed(&["land", "--squash", "--ref", "main", "-F", non_ascii]);

    let shown = client.ok(&wc, &["show", "main"]);
    assert!(shown.contains("Signed-by: alice (key "), "{shown}");
    assert!(shown.contains("Grüße"), "{shown}");

    // A pick of a changeset that is itself a copy: the new copy names it
    // in place of what it copied.
    let named = client.json(&wc, &["show", &copy]);
    assert!(named.to_string().contains("leep.rebased_from"), "{named}");
    client.ok(&wc, &["switch", "side"]);
    signed(&["cherry-pick", &copy]);
    land(&wc);
}

/// The id of `name`'s head.
fn head(client: &Client, wc: &Path, name: &str) -> String {
    client.json(wc, &["log", "-n", "1", name])["entries"][0]["id"]
        .as_str()
        .unwrap()
        .to_string()
}
