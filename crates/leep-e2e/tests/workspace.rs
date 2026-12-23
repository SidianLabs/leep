//! `leep workspace add` against a real server: two workspaces made from one
//! working copy edit, commit and land at the same time, each on its own
//! branch and then both on `main`, without seeing each other's files, each
//! under its own agent session.

mod common;

use std::path::Path;

use common::*;

const ROUNDS: usize = 5;

/// `n` edits of `file` in `ws`, each committed and landed on `branch`.
fn work(client: &Client, ws: &Path, file: &str, branch: &str) {
    for i in 0..ROUNDS {
        write(ws, file, &format!("{branch} edit {i}\n"));
        client.ok(ws, &["commit", "-m", &format!("{branch}: edit {i}")]);
        client.ok(ws, &["land", "--ref", branch]);
    }
}

#[test]
fn two_workspaces_commit_and_land_at_once_without_mixing() {
    let tmp = tempfile::tempdir().unwrap();
    let stores = Stores::sqlite(tmp.path());
    let server = Server::start(&stores, tmp.path());
    let client = Client::new(&server.url, &tmp.path().join("cache"));
    let repo = tmp.path().join("repo");
    std::fs::create_dir(&repo).unwrap();
    client.ok(&repo, &["init"]);
    write(&repo, "shared.txt", "shared\n");
    client.ok(&repo, &["commit", "-m", "start"]);
    client.ok(&repo, &["land", "--ref", "main"]);

    let a = client.json(&repo, &["workspace", "add", "-c", "agent/a"]);
    let b = client.json(&repo, &["workspace", "add", "-c", "agent/b"]);
    let (wa, wb) = (
        Path::new(a["path"].as_str().unwrap()).to_path_buf(),
        Path::new(b["path"].as_str().unwrap()).to_path_buf(),
    );
    let (ka, kb) = (
        a["session"].as_str().unwrap().to_string(),
        b["session"].as_str().unwrap().to_string(),
    );
    assert_ne!(ka, kb);
    assert_eq!(
        std::fs::read_to_string(wa.join("shared.txt")).unwrap(),
        "shared\n"
    );

    std::thread::scope(|s| {
        s.spawn(|| work(&client, &wa, "a.txt", "agent/a"));
        s.spawn(|| work(&client, &wb, "b.txt", "agent/b"));
    });

    // Each folder holds only its own work, and is clean.
    assert!(!wa.join("b.txt").exists() && !wb.join("a.txt").exists());
    for (ws, file, branch) in [(&wa, "a.txt", "agent/a"), (&wb, "b.txt", "agent/b")] {
        let st = client.json(ws, &["status"]);
        assert_eq!(st["changes"], serde_json::json!([]), "{st}");
        assert_eq!(st["target_ref"], branch, "{st}");
        assert_eq!(
            client.ok(ws, &["cat", branch, file]),
            format!("{branch} edit {}\n", ROUNDS - 1)
        );
    }
    // Every commit carries the session of the folder it was made in.
    for (branch, key) in [("agent/a", &ka), ("agent/b", &kb)] {
        let log = client.json(&repo, &["log", "-n", &ROUNDS.to_string(), branch]);
        let entries = log["entries"].as_array().unwrap();
        assert_eq!(entries.len(), ROUNDS, "{log}");
        for e in entries {
            assert_eq!(
                e["changeset"]["extra"]["agent.session"],
                key.as_str(),
                "{e}"
            );
        }
    }

    // Both land on main at once: the server takes both.
    std::thread::scope(|s| {
        s.spawn(|| client.ok(&wa, &["land", "--ref", "main"]));
        s.spawn(|| client.ok(&wb, &["land", "--ref", "main"]));
    });
    let last = format!("edit {}\n", ROUNDS - 1);
    assert_eq!(
        client.ok(&repo, &["cat", "main", "a.txt"]),
        format!("agent/a {last}")
    );
    assert_eq!(
        client.ok(&repo, &["cat", "main", "b.txt"]),
        format!("agent/b {last}")
    );

    // Landed, so both can go; the list is back to the origin alone.
    for ws in [&wa, &wb] {
        client.ok(&repo, &["workspace", "remove", ws.to_str().unwrap()]);
        assert!(!ws.exists());
    }
    let list = client.json(&repo, &["workspace", "list"]);
    assert_eq!(list["workspaces"].as_array().unwrap().len(), 1, "{list}");
}
