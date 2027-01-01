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
        planned: false,
        changeset: Some(changeset.into()),
        on_ref: None,
        review: None,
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

fn on_path(path: &str, planned: bool) -> NoteCmd {
    let NoteCmd::Add(mut a) = add("x", path) else {
        unreachable!()
    };
    a.path = Some(path.into());
    a.changeset = None;
    a.planned = planned;
    NoteCmd::Add(a)
}

/// ADR 0115: a path note from a working copy names its ref, then its base,
/// so it anchors where the working copy is (wave 8: after a land on a
/// review ref the note went to the default ref, or was refused); `--planned`,
/// `--on-ref` and `--review` send their anchor kinds; a listing judges
/// staleness at the working copy's base (wave 8: at main, so a fresh note
/// on a review-ref file was STALE at once), and falls back to the
/// server's default on a server that judges only at refs.
#[test]
fn notes_anchor_and_judge_where_the_working_copy_is() {
    let mock = Mock::start();
    let [_, c2] = seed(&mock);
    let client = Client::new(&mock.url);
    let dir = tempfile::tempdir().unwrap();
    let cache = Cache::new(dir.path());
    let r = Remote {
        client: &client,
        cache: &cache,
        base: Some(c2),
        target_ref: "review/wave8-integration",
        json: true,
    };
    assert_eq!(note::run(&r, &on_path("src/new.rs", false)).unwrap(), 0);
    assert_eq!(note::run(&r, &on_path("src/later.rs", true)).unwrap(), 0);
    let NoteCmd::Add(mut a) = add("x", "on a ref") else {
        unreachable!()
    };
    a.changeset = None;
    a.on_ref = Some("review/x".into());
    assert_eq!(note::run(&r, &NoteCmd::Add(a)).unwrap(), 0);
    let NoteCmd::Add(mut a) = add("x", "on a review") else {
        unreachable!()
    };
    a.changeset = None;
    a.review = Some(7);
    assert_eq!(note::run(&r, &NoteCmd::Add(a)).unwrap(), 0);
    let sent: Vec<_> = mock
        .data
        .lock()
        .unwrap()
        .notes
        .iter()
        .map(|n| {
            (
                n.anchor.kind.clone(),
                n.anchor.value.clone(),
                n.at_candidates.clone(),
            )
        })
        .collect();
    let wc = vec!["review/wave8-integration".to_string(), c2.to_string()];
    assert_eq!(
        sent,
        [
            ("path".into(), "src/new.rs".into(), wc.clone()),
            ("planned".into(), "src/later.rs".into(), wc.clone()),
            ("ref".into(), "review/x".into(), wc.clone()),
            ("review".into(), "7".into(), wc),
        ]
    );

    // Listing judges at the base unless told; `--ref @` is the base too.
    let list = |a: ListArgs| note::run(&r, &NoteCmd::List(a)).unwrap();
    list(ListArgs {
        path: Some("src/new.rs".into()),
        ..Default::default()
    });
    list(ListArgs {
        on_ref: Some("review/x".into()),
        target_ref: Some("main".into()),
        ..Default::default()
    });
    list(ListArgs {
        review: Some(7),
        target_ref: Some("@".into()),
        ..Default::default()
    });
    let qs = std::mem::take(&mut mock.data.lock().unwrap().note_queries);
    let get = |i: usize, k: &str| qs[i].get(k).cloned();
    assert_eq!(get(0, "ref"), Some(c2.to_string()));
    assert_eq!(get(0, "path").as_deref(), Some("src/new.rs"));
    assert_eq!(get(1, "ref").as_deref(), Some("main"));
    assert_eq!(get(1, "anchor_ref").as_deref(), Some("review/x"));
    assert_eq!(get(2, "ref"), Some(c2.to_string()));
    assert_eq!(get(2, "review").as_deref(), Some("7"));

    // An older server: the base is refused as a `ref`, and the listing is
    // asked again without it.
    mock.data.lock().unwrap().notes_refs_only = true;
    list(ListArgs::default());
    let qs = std::mem::take(&mut mock.data.lock().unwrap().note_queries);
    assert_eq!(qs.len(), 2);
    assert_eq!(qs[0].get("ref"), Some(&c2.to_string()));
    assert_eq!(qs[1].get("ref"), None);

    // Outside a working copy nothing is sent: the server's defaults.
    let outside = Remote { base: None, ..r };
    note::run(&outside, &on_path("src/x.rs", false)).unwrap();
    assert!(mock
        .data
        .lock()
        .unwrap()
        .notes
        .last()
        .unwrap()
        .at_candidates
        .is_empty());
    note::run(&outside, &NoteCmd::List(ListArgs::default())).unwrap();
    let q = mock.data.lock().unwrap().note_queries.pop().unwrap();
    assert_eq!(q.get("ref"), None);
}

/// A writer whose working copy is behind its ref anchors a note at the
/// ref's head (ADR 0115), so the listing, judged at the base, used to call
/// the writer's own fresh note STALE. When a path note is stale at the
/// base, the listing asks again at the ref: a note current there is shown
/// NEWER (the working copy is behind), not STALE. Nothing stale at the
/// base, or an explicit `--ref`, asks once.
#[test]
fn a_note_newer_than_the_base_is_not_stale() {
    let mock = Mock::start();
    let [c1, _] = seed(&mock);
    let client = Client::new(&mock.url);
    let dir = tempfile::tempdir().unwrap();
    let cache = Cache::new(dir.path());
    let r = Remote {
        client: &client,
        cache: &cache,
        base: Some(c1),
        target_ref: "main",
        json: false,
    };
    assert_eq!(note::run(&r, &on_path("a.txt", false)).unwrap(), 0);
    assert_eq!(note::run(&r, &on_path("a.txt", false)).unwrap(), 0);
    let list = |a: ListArgs| note::run(&r, &NoteCmd::List(a)).unwrap();
    let path = || ListArgs {
        path: Some("a.txt".into()),
        ..Default::default()
    };

    // Nothing stale at the base: one query.
    mock.data
        .lock()
        .unwrap()
        .notes_stale_at
        .insert(c1.to_string(), vec![]);
    list(path());
    assert_eq!(
        std::mem::take(&mut mock.data.lock().unwrap().note_queries).len(),
        1
    );

    // Both stale at the base; note 1 current at main: asked again at main,
    // with the same filters.
    {
        let mut d = mock.data.lock().unwrap();
        d.notes_stale_at.insert(c1.to_string(), vec![1, 2]);
        d.notes_stale_at.insert("main".into(), vec![2]);
    }
    list(path());
    let qs = std::mem::take(&mut mock.data.lock().unwrap().note_queries);
    assert_eq!(qs.len(), 2, "{qs:?}");
    assert_eq!(qs[0].get("ref"), Some(&c1.to_string()));
    assert_eq!(qs[1].get("ref").map(String::as_str), Some("main"));
    assert_eq!(qs[1].get("path").map(String::as_str), Some("a.txt"));

    // `--ref` given: judged there only.
    list(ListArgs {
        target_ref: Some("@".into()),
        ..path()
    });
    assert_eq!(
        std::mem::take(&mut mock.data.lock().unwrap().note_queries).len(),
        1
    );
}

/// A note the server answers as a repeat of one written moments before is
/// told as that note, not as a second one.
#[test]
fn a_repeated_note_is_told_as_the_first() {
    let mock = Mock::start();
    mock.data.lock().unwrap().repeat_notes = true;
    let dir = tempfile::tempdir().unwrap();
    let id = "a".repeat(64);
    let run = || {
        let out = Command::new(env!("CARGO_BIN_EXE_leep"))
            .current_dir(dir.path())
            .env("LEEP_SERVER", &mock.url)
            .env_remove("LEEP_TOKEN")
            .args(["note", "add", "--changeset", &id, "-t", "x"])
            .output()
            .unwrap();
        assert!(
            out.status.success(),
            "{}",
            String::from_utf8_lossy(&out.stderr)
        );
        String::from_utf8_lossy(&out.stdout).into_owned()
    };
    let first = run();
    assert!(first.starts_with("note 1 written"), "{first}");
    let again = run();
    assert!(
        again.starts_with("note 1 was already written moments ago"),
        "{again}"
    );
    assert!(
        again.trim_end().ends_with("no second one was made"),
        "{again}"
    );
    assert_eq!(mock.data.lock().unwrap().notes.len(), 1);
}

/// A 500, a 503 without `Leep-Refused` or a 408 may follow a note written,
/// and says so; a 503 with the header did nothing, and says nothing of it.
#[test]
fn a_server_error_on_a_note_says_it_may_have_been_written() {
    const ERROR: &str =
        "the server reported an error, and the note may or may not have been written";
    const TIMED_OUT: &str = "the request was stopped at a time limit (the server's, or that of \
         something in front of it), and the note may or may not have been written";
    for (code, header, said) in [
        (500, None, Some(ERROR)),
        (503, None, Some(ERROR)),
        (408, None, Some(TIMED_OUT)),
        (503, Some("admission"), None),
    ] {
        let mock = Mock::start();
        {
            let mut d = mock.data.lock().unwrap();
            d.feature_headers = true;
            d.refuse_notes = Some(code);
            d.refused_header = header;
        }
        let dir = tempfile::tempdir().unwrap();
        let out = Command::new(env!("CARGO_BIN_EXE_leep"))
            .current_dir(dir.path())
            .env("LEEP_SERVER", &mock.url)
            .env_remove("LEEP_TOKEN")
            .args(["note", "add", "--changeset", &"a".repeat(64), "-t", "x"])
            .output()
            .unwrap();
        let err = String::from_utf8_lossy(&out.stderr);
        assert!(!out.status.success(), "{code} {header:?}: {err}");
        if let Some(said) = said {
            assert!(err.contains(said), "{code} {header:?}: {err}");
            assert!(
                err.contains("The same command again within 10 minutes is answered with that note"),
                "{code} {header:?}: {err}"
            );
        }
        assert_eq!(
            err.contains("may or may not"),
            said.is_some(),
            "{code} {header:?}: {err}"
        );
        assert!(!err.contains("answer was lost"), "{code} {header:?}: {err}");
    }
}

/// A note that supersedes another is never answered as a repeat, so after
/// an error that may follow its write the hint says what the same command
/// again would get if it was written: a refusal, as the old note is closed.
#[test]
fn a_superseding_note_that_may_have_been_written_says_a_second_try_is_refused() {
    let mock = Mock::start();
    {
        let mut d = mock.data.lock().unwrap();
        d.feature_headers = true;
        d.refuse_notes = Some(500);
    }
    let dir = tempfile::tempdir().unwrap();
    let out = Command::new(env!("CARGO_BIN_EXE_leep"))
        .current_dir(dir.path())
        .env("LEEP_SERVER", &mock.url)
        .env_remove("LEEP_TOKEN")
        .args([
            "note",
            "add",
            "--changeset",
            &"a".repeat(64),
            "-t",
            "x",
            "--supersedes",
            "7",
        ])
        .output()
        .unwrap();
    let err = String::from_utf8_lossy(&out.stderr);
    assert!(!out.status.success(), "{err}");
    assert!(err.contains("may or may not have been written"), "{err}");
    assert!(
        err.contains("`leep note list --mine` shows your notes"),
        "{err}"
    );
    assert!(
        err.contains(
            "The same command again is refused if it was written, as note 7 is then no longer \
             open: that refusal means the first write most likely worked"
        ),
        "{err}"
    );
    assert!(!err.contains("answered with that note"), "{err}");
}

/// A mistake in `note add` shows a usage line with the anchor choices and
/// the title as the only other thing needed: `--at` and the rest are
/// optional and say so.
#[test]
fn note_add_usage_names_the_anchor_choices() {
    let mock = Mock::start();
    let dir = tempfile::tempdir().unwrap();
    for args in [&["note", "add", "-t", "x"][..], &["note", "add", "a.txt"]] {
        let out = Command::new(env!("CARGO_BIN_EXE_leep"))
            .current_dir(dir.path())
            .env("LEEP_SERVER", &mock.url)
            .env_remove("LEEP_TOKEN")
            .args(args)
            .output()
            .unwrap();
        assert!(!out.status.success(), "{args:?}");
        let err = String::from_utf8_lossy(&out.stderr);
        assert!(
            err.contains("leep note add PATH [--planned] -t TITLE")
                && err.contains("leep note add (--changeset REV | --on-ref REF | --review ID)"),
            "{args:?}: {err}"
        );
        assert!(!err.contains("--at"), "{args:?}: {err}");
    }
    let help = leep(&mock, &["note", "add", "--help"]);
    assert!(
        help.contains("Usage: leep note add PATH [--planned]"),
        "{help}"
    );
}

/// `--planned` needs a PATH, and the anchors exclude each other.
#[test]
fn note_add_anchor_flags_conflict() {
    let mock = Mock::start();
    seed(&mock);
    let dir = tempfile::tempdir().unwrap();
    for args in [
        &["note", "add", "--planned", "--on-ref", "main", "-t", "x"][..],
        &["note", "add", "a.txt", "--review", "3", "-t", "x"],
        &[
            "note", "add", "--on-ref", "main", "--review", "3", "-t", "x",
        ],
        &["note", "add", "-t", "x"],
    ] {
        let out = Command::new(env!("CARGO_BIN_EXE_leep"))
            .current_dir(dir.path())
            .env("LEEP_SERVER", &mock.url)
            .env_remove("LEEP_TOKEN")
            .args(args)
            .output()
            .unwrap();
        assert!(!out.status.success(), "{args:?}");
    }
    assert!(mock.data.lock().unwrap().notes.is_empty());
}
