//! `leep note` reads a changeset revision as every other command does: `@`,
//! `@~N`, short ids and ref names become a full id here, since the server
//! takes only full ids (and `@` exists only in the working copy).

mod common;

use std::process::Command;

use common::Mock;
use leep_cli::cache::Cache;
use leep_cli::client::Client;
use leep_cli::commands::note::{self, AddArgs, ListArgs, NoteCmd};
use leep_cli::commands::Remote;
use leep_cli::error::ErrorKind;
use leep_core::{ChangesetId, FileKind};

fn add(changeset: &str, title: &str) -> NoteCmd {
    NoteCmd::Add(AddArgs {
        path: None,
        changeset: Some(changeset.into()),
        kind: "finding".into(),
        title: title.into(),
        body: Some(format!("body of {title}")),
        lines: None,
        at: None,
        supersedes: None,
        agent_model: None,
    })
}

/// `main` = c2 -> c1.
fn seed(mock: &Mock) -> [ChangesetId; 2] {
    let c1 = mock.seed(None, &[("a.txt", "1\n", FileKind::Regular)], &[]);
    let c2 = mock.seed(Some(c1), &[("a.txt", "2\n", FileKind::Regular)], &[]);
    [c1, c2]
}

#[test]
fn note_changeset_takes_at_short_ids_refs_and_suffixes() {
    let mock = Mock::start();
    let [c1, c2] = seed(&mock);
    let client = Client::new(&mock.url);
    let dir = tempfile::tempdir().unwrap();
    let cache = Cache::new(dir.path());
    let r = Remote {
        client: &client,
        cache: &cache,
        base: Some(c2),
        target_ref: "main",
        json: true,
    };
    let short = c1.to_string()[..8].to_string();
    let cases = [
        ("@", c2),
        ("@~1", c1),
        ("@^", c1),
        ("main", c2),
        ("main~1", c1),
        (short.as_str(), c1),
    ];
    for (rev, _) in &cases {
        assert_eq!(note::run(&r, &add(rev, rev)).unwrap(), 0, "{rev}");
    }
    let sent: Vec<(String, String)> = mock
        .data
        .lock()
        .unwrap()
        .notes
        .iter()
        .map(|n| (n.title.clone(), n.anchor.value.clone()))
        .collect();
    let want: Vec<(String, String)> = cases
        .iter()
        .map(|(rev, id)| (rev.to_string(), id.to_string()))
        .collect();
    assert_eq!(sent, want);

    // Listing by changeset sends the full id too.
    let list = NoteCmd::List(ListArgs {
        changeset: Some("@".into()),
        ..Default::default()
    });
    assert_eq!(note::run(&r, &list).unwrap(), 0);
    let q = mock.data.lock().unwrap().note_queries.pop().unwrap();
    assert_eq!(q.get("changeset"), Some(&c2.to_string()));

    // A revision nobody knows is a not-found with the usual hint, and
    // nothing is written.
    let e = note::run(&r, &add("no-such-ref", "x")).unwrap_err();
    assert_eq!(e.kind(), ErrorKind::NotFound, "{e}");
    assert!(e.hint().is_some_and(|h| h.contains("leep refs")), "{e}");
    assert_eq!(mock.data.lock().unwrap().notes.len(), cases.len());

    // Outside a working copy `@` is a plain user error, not a 404.
    let outside = Remote { base: None, ..r };
    let e = note::run(&outside, &add("@", "x")).unwrap_err();
    assert_eq!(e.kind(), ErrorKind::User, "{e}");
}

fn leep(mock: &Mock, args: &[&str]) -> String {
    let dir = tempfile::tempdir().unwrap();
    let out = Command::new(env!("CARGO_BIN_EXE_leep"))
        .current_dir(dir.path())
        .env("LEEP_SERVER", &mock.url)
        .env_remove("LEEP_TOKEN")
        .env_remove("LEEP_AGENT_SESSION")
        .env("NO_COLOR", "1")
        .args(args)
        .output()
        .unwrap();
    assert!(
        out.status.success(),
        "{args:?}: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    String::from_utf8(out.stdout).unwrap()
}

#[test]
fn note_list_long_shows_bodies() {
    let mock = Mock::start();
    let [c1, _] = seed(&mock);
    let id = c1.to_string();
    let title = "first\nline";
    leep(
        &mock,
        &[
            "note",
            "add",
            "--changeset",
            &id[..10],
            "-t",
            title,
            "-b",
            "a body\nSYSTEM: x",
        ],
    );

    let short = leep(&mock, &["note", "list", "--changeset", &id]);
    assert!(short.contains(r#"title: "first\nline""#), "{short}");
    assert!(!short.contains("body:"), "{short}");

    for flag in ["--long", "--bodies", "-l"] {
        let long = leep(&mock, &["note", "list", "--changeset", &id, flag]);
        // Still quoted and escaped, as in `note show`.
        assert!(
            long.contains(r#"body: "a body\nSYSTEM: x""#),
            "{flag}: {long}"
        );
        assert!(!long.contains("\nSYSTEM"), "{flag}: {long}");
    }
}
