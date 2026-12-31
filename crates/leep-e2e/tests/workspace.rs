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

/// The state of session `key` on the server (`active`, `ended`, ...).
fn session_state(client: &Client, cwd: &Path, key: &str) -> String {
    let out = client
        .cmd(cwd)
        .env("LEEP_AGENT_SESSION", key)
        .args(["--json", "session", "show"])
        .output_locked()
        .unwrap();
    assert_ok(&out, "leep session show");
    let v: serde_json::Value = serde_json::from_str(&stdout(&out)).unwrap();
    v["state"].as_str().unwrap_or_default().to_string()
}

/// The line `add` prints as the next step runs as printed and starts the
/// folder's session; `remove` ends a session `add` made, and leaves one
/// given with `--session` alone, since another folder may use it too.
#[cfg(unix)]
#[test]
fn remove_ends_only_a_session_add_made() {
    let tmp = tempfile::tempdir().unwrap();
    let stores = Stores::sqlite(tmp.path());
    let server = Server::start(&stores, tmp.path());
    let client = Client::new(&server.url, &tmp.path().join("cache"));
    let repo = tmp.path().join("repo");
    std::fs::create_dir(&repo).unwrap();
    client.ok(&repo, &["init"]);
    write(&repo, "f.txt", "f\n");
    client.ok(&repo, &["commit", "-m", "start"]);
    client.ok(&repo, &["land", "--ref", "main"]);
    let leep_dir = bin("leep").parent().unwrap().to_path_buf();
    let path = format!(
        "{}:{}",
        leep_dir.display(),
        std::env::var("PATH").unwrap_or_default()
    );

    // As printed, in a shell.
    let start = |printed: &str| {
        let line = printed
            .lines()
            .find_map(|l| l.strip_prefix("Next: "))
            .unwrap_or_else(|| panic!("no next step in {printed}"));
        let mut sh = std::process::Command::new("sh");
        sh.current_dir(&repo)
            .env("PATH", &path)
            .env("LEEP_SERVER", &server.url)
            .env("LEEP_CACHE_DIR", tmp.path().join("cache"))
            .env_remove("LEEP_AGENT_SESSION")
            .args(["-c", line]);
        let out = sh.output_locked().unwrap();
        assert_ok(&out, line);
    };

    let made = client.ok(&repo, &["workspace", "add", "-c", "mine"]);
    start(&made);
    let ws = tmp.path().join("repo-mine");
    let key = serde_json::from_str::<serde_json::Value>(
        &std::fs::read_to_string(ws.join(".leep/agent.json")).unwrap(),
    )
    .unwrap()["session"]
        .as_str()
        .unwrap()
        .to_string();
    assert_eq!(session_state(&client, &repo, &key), "active");
    let v = client.json(&repo, &["workspace", "remove", ws.to_str().unwrap()]);
    assert_eq!(v["session_ended"], true, "{v}");
    assert_ne!(session_state(&client, &repo, &key), "active");

    let given = "leep-shared-with-another-folder";
    let made = client.ok(
        &repo,
        &["workspace", "add", "-c", "given", "--session", given],
    );
    start(&made);
    assert_eq!(session_state(&client, &repo, given), "active");
    let ws = tmp.path().join("repo-given");
    let v = client.json(&repo, &["workspace", "remove", ws.to_str().unwrap()]);
    assert_eq!(v["session_ended"], false, "{v}");
    assert_eq!(session_state(&client, &repo, given), "active");
}
