//! Git-style revision suffixes (ADR 0064): the server walks `~N` and `^N`;
//! the CLI swaps `@` and short ids for full ids before sending the suffix.

mod common;

use std::path::Path;
use std::process::Command;

use common::Mock;
use leep_cli::cache::Cache;
use leep_cli::client::{Client, RevVia};
use leep_cli::commands::Remote;
use leep_cli::error::ErrorKind;
use leep_core::{ChangesetId, FileKind};

/// `main` = c3 -> c2 -> c1, each rewriting `a.txt`.
fn seed_chain(mock: &Mock) -> [ChangesetId; 3] {
    let c1 = mock.seed(None, &[("a.txt", "1\n", FileKind::Regular)], &[]);
    let c2 = mock.seed(Some(c1), &[("a.txt", "2\n", FileKind::Regular)], &[]);
    let c3 = mock.seed(Some(c2), &[("a.txt", "3\n", FileKind::Regular)], &[]);
    [c1, c2, c3]
}

#[test]
fn remote_resolve_takes_suffixes_on_refs_ids_short_ids_and_at() {
    let mock = Mock::start();
    let [c1, c2, c3] = seed_chain(&mock);
    let client = Client::new(&mock.url);
    let dir = tempfile::tempdir().unwrap();
    let cache = Cache::new(dir.path());
    let r = Remote {
        client: &client,
        cache: &cache,
        base: Some(c2),
        target_ref: "main",
        json: false,
    };

    assert_eq!(r.resolve("main~1").unwrap(), c2);
    assert_eq!(r.resolve("main~2").unwrap(), c1);
    assert_eq!(r.resolve("main^").unwrap(), c2);
    assert_eq!(r.resolve("main^0").unwrap(), c3);
    assert_eq!(r.resolve("main~^").unwrap(), c1);
    assert_eq!(r.resolve(&format!("{c3}~2")).unwrap(), c1);
    let short = &c3.to_string()[..12];
    assert_eq!(r.resolve(&format!("{short}~1")).unwrap(), c2);
    assert_eq!(
        client.resolve_rev(&format!("{short}^")).unwrap(),
        (c2, RevVia::Suffix)
    );
    assert_eq!(r.resolve("@").unwrap(), c2);
    assert_eq!(r.resolve("@~1").unwrap(), c1);
    assert_eq!(r.resolve("@^0").unwrap(), c2);

    for past_root in ["main~3", "@~2", "@^2"] {
        let e = r.resolve(past_root).unwrap_err();
        assert_eq!(e.kind(), ErrorKind::NotFound, "{past_root}: {e}");
    }
    // A short id whose walk fails is reported as such, not retried.
    let e = r.resolve(&format!("{short}~9")).unwrap_err();
    assert_eq!(e.kind(), ErrorKind::NotFound, "{e}");
    for bad in ["main~x", "@~x", "main@{1}"] {
        let e = r.resolve(bad).unwrap_err();
        assert_eq!(e.kind(), ErrorKind::User, "{bad}: {e}");
    }
}

fn leep(cache: &Path, dir: &Path, server: &str, args: &[&str]) -> std::process::Output {
    let mut c = Command::new(env!("CARGO_BIN_EXE_leep"));
    for (k, _) in std::env::vars() {
        if k.starts_with("LEEP_") {
            c.env_remove(k);
        }
    }
    c.current_dir(dir)
        .env("LEEP_CACHE_DIR", cache)
        .arg("--server")
        .arg(server)
        .args(args)
        .output()
        .unwrap()
}

fn ok(out: &std::process::Output) -> String {
    assert!(
        out.status.success(),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    String::from_utf8_lossy(&out.stdout).into_owned()
}

#[test]
fn the_cli_takes_suffixes_in_diff_show_and_checkout() {
    let mock = Mock::start();
    let [c1, c2, _] = seed_chain(&mock);
    let (cache, dir) = (tempfile::tempdir().unwrap(), tempfile::tempdir().unwrap());
    let run = |args: &[&str]| leep(cache.path(), dir.path(), &mock.url, args);

    ok(&run(&["init"]));
    let diff = ok(&run(&["diff", "main~1", "main"]));
    assert!(diff.contains("-2") && diff.contains("+3"), "{diff}");

    let v: serde_json::Value =
        serde_json::from_str(&ok(&run(&["--json", "show", "main~2"]))).expect("show --json");
    assert_eq!(v["id"], c1.to_string());

    ok(&run(&["checkout", "main~1"]));
    assert_eq!(
        std::fs::read_to_string(dir.path().join("a.txt")).unwrap(),
        "2\n"
    );
    let v: serde_json::Value =
        serde_json::from_str(&ok(&run(&["--json", "show", "@~1"]))).expect("show --json");
    assert_eq!(v["id"], c1.to_string());
    let v: serde_json::Value =
        serde_json::from_str(&ok(&run(&["--json", "show", "@"]))).expect("show --json");
    assert_eq!(v["id"], c2.to_string());

    let out = run(&["show", "@~5"]);
    assert_eq!(out.status.code(), Some(4));
    let out = run(&["show", "main~x"]);
    assert_eq!(out.status.code(), Some(1));
}

/// A log or show of a revision is one request (ADR 0082): the server
/// resolves it. A server that takes only ids answers 400, and the CLI
/// resolves it first as before. A changeset shown before comes from the
/// cache.
#[test]
fn log_and_show_of_a_revision_are_one_request() {
    for ids_only in [false, true] {
        let mock = Mock::start();
        mock.data.lock().unwrap().ids_only = ids_only;
        let [c1, c2, c3] = seed_chain(&mock);
        let (cache, dir) = (tempfile::tempdir().unwrap(), tempfile::tempdir().unwrap());
        let run = |args: &[&str]| leep(cache.path(), dir.path(), &mock.url, args);
        let counts = || {
            let d = mock.data.lock().unwrap();
            let logs = d.queries.iter().filter(|(p, _)| p == "log").count();
            (d.resolves, logs, d.changeset_reads.len())
        };
        let resolves = |n: usize| if ids_only { n } else { 0 };

        let out = ok(&run(&["log", "--oneline", "main~1"]));
        assert_eq!(out.lines().count(), 2, "{out}");
        assert!(out.starts_with(&c2.to_string()[..8]), "{out}");
        assert_eq!(counts(), (resolves(1), 1, 0), "ids only: {ids_only}");

        let v: serde_json::Value =
            serde_json::from_str(&ok(&run(&["--json", "log", "-n", "1", "main"]))).unwrap();
        assert_eq!(v["entries"][0]["id"], c3.to_string());
        assert_eq!(counts(), (resolves(2), 2, 0));

        let v: serde_json::Value =
            serde_json::from_str(&ok(&run(&["--json", "show", "main~2"]))).unwrap();
        assert_eq!(v["id"], c1.to_string());
        let reads = if ids_only { 2 } else { 1 };
        assert_eq!(counts(), (resolves(3), 2, reads));
        // By id, again: from the cache.
        let id = c1.to_string();
        let v: serde_json::Value =
            serde_json::from_str(&ok(&run(&["--json", "show", &id]))).unwrap();
        assert_eq!(v["id"], id);
        assert_eq!(counts(), (resolves(3), 2, reads));

        // Unknown names and short ids still resolve as before, with hints.
        let out = run(&["log", "nope"]);
        assert_eq!(out.status.code(), Some(4));
        assert!(String::from_utf8_lossy(&out.stderr).contains("leep refs"));
        let short = &c2.to_string()[..10];
        let out = ok(&run(&["log", "--oneline", short]));
        assert_eq!(out.lines().count(), 2, "{out}");
    }
}

/// Later pages of a revision's log are asked for by the id the first page
/// named, which the cursors belong to.
#[test]
fn later_log_pages_use_the_resolved_id() {
    let mock = Mock::start();
    let [_, _, c3] = seed_chain(&mock);
    mock.data.lock().unwrap().page_cap = Some(1);
    let client = Client::new(&mock.url);
    let q = leep_cli::client::LogQuery::default();
    let (log, id) = client.log_all_at("main", &q, 3).unwrap();
    assert_eq!(log.entries.len(), 3);
    assert_eq!(id, Some(c3));
    let c3 = c3.to_string();
    assert_eq!(mock.data.lock().unwrap().log_heads, ["main", &c3, &c3]);
}

#[test]
fn merge_base_prints_the_newest_common_changeset() {
    let mock = Mock::start();
    let [c1, c2, c3] = seed_chain(&mock);
    let apart = mock.seed(Some(c2), &[("b.txt", "b\n", FileKind::Regular)], &[]);
    let alone = mock.seed(None, &[("z.txt", "z\n", FileKind::Regular)], &[]);
    {
        let mut d = mock.data.lock().unwrap();
        d.refs.insert("main".into(), c3);
        d.refs.insert("review/x".into(), apart);
        d.refs.insert("orphan".into(), alone);
    }
    let (cache, dir) = (tempfile::tempdir().unwrap(), tempfile::tempdir().unwrap());
    // Also outside a working copy, as the other history queries.
    let run = |args: &[&str]| leep(cache.path(), dir.path(), &mock.url, args);

    let c2 = c2.to_string();
    for (a, b) in [
        ("main", "review/x"),
        ("review/x", "main"),
        ("main~1", "main"),
    ] {
        assert_eq!(
            ok(&run(&["merge-base", a, b])),
            format!("{c2}\n"),
            "{a} {b}"
        );
    }
    assert_eq!(ok(&run(&["merge-base", "main", "main"])), format!("{c3}\n"));
    // `merge-base` asks with `squashes=1`; the mock ignores it, as a server
    // from before the squash fields does, and the answer is the plain base.
    let v: serde_json::Value =
        serde_json::from_str(&ok(&run(&["--json", "merge-base", "main", "review/x"]))).unwrap();
    assert_eq!(v, serde_json::json!({ "base": c2 }));

    for args in [["main", "orphan"], ["main", "gone"]] {
        let out = run(&["merge-base", args[0], args[1]]);
        assert_eq!(out.status.code(), Some(4), "{args:?}");
        assert!(out.stdout.is_empty());
    }

    ok(&run(&["init"]));
    ok(&run(&["checkout", "main~2"]));
    assert_eq!(ok(&run(&["merge-base", "@", "main"])), format!("{c1}\n"));
}

/// `leep diff A...B` shows what B changed since it forked from A: from
/// their merge base, so what A took since is left out. An empty side is
/// `@`, and a second revision after the range is refused.
#[test]
fn diff_with_three_dots_shows_what_a_ref_changed_since_it_forked() {
    let mock = Mock::start();
    let base = mock.seed(
        None,
        &[
            ("a.txt", "a\n", FileKind::Regular),
            ("b.txt", "b\n", FileKind::Regular),
        ],
        &[],
    );
    mock.seed_on(
        "feature",
        Some(base),
        &[("a.txt", "feature\n", FileKind::Regular)],
        &[],
    );
    mock.seed(Some(base), &[("b.txt", "trunk\n", FileKind::Regular)], &[]);
    let (cache, dir) = (tempfile::tempdir().unwrap(), tempfile::tempdir().unwrap());
    let run = |args: &[&str]| leep(cache.path(), dir.path(), &mock.url, args);
    ok(&run(&["init"]));

    let out = run(&["diff", "main...feature"]);
    let diff = ok(&out);
    assert!(diff.contains("+feature"), "{diff}");
    assert!(
        !diff.contains("b.txt"),
        "main's own change is left out: {diff}"
    );
    let note = String::from_utf8_lossy(&out.stderr);
    assert!(
        note.contains("since it forked from main") && note.contains(&base.to_string()[..12]),
        "{note}"
    );
    // Two revisions compare the trees, main's change included.
    assert!(ok(&run(&["diff", "main", "feature"])).contains("b.txt"));

    let v: serde_json::Value =
        serde_json::from_str(&ok(&run(&["--json", "diff", "main...feature"]))).unwrap();
    let paths: Vec<&str> = v["entries"]
        .as_array()
        .unwrap()
        .iter()
        .map(|e| e["path"].as_str().unwrap())
        .collect();
    assert_eq!(paths, ["a.txt"]);

    // The working copy's base is main's head: `feature...` is what main
    // did since feature forked.
    let back = ok(&run(&["diff", "feature..."]));
    assert!(back.contains("+trunk") && !back.contains("a.txt"), "{back}");
    let stat = ok(&run(&["diff", "--stat", "main...feature"]));
    assert!(stat.contains("a.txt") && !stat.contains("b.txt"), "{stat}");

    let out = run(&["diff", "main...feature", "main"]);
    assert!(!out.status.success());
    let out = run(&["diff", "main", "main...feature"]);
    assert!(!out.status.success());
    let err = String::from_utf8_lossy(&out.stderr);
    assert!(err.contains("must be the only revision"), "{err}");
}

/// Histories that share nothing have no fork point.
#[test]
fn diff_with_three_dots_refuses_unrelated_histories() {
    let mock = Mock::start();
    mock.seed(None, &[("a.txt", "a\n", FileKind::Regular)], &[]);
    mock.seed_on("other", None, &[("o.txt", "o\n", FileKind::Regular)], &[]);
    let (cache, dir) = (tempfile::tempdir().unwrap(), tempfile::tempdir().unwrap());
    let run = |args: &[&str]| leep(cache.path(), dir.path(), &mock.url, args);
    ok(&run(&["init"]));
    let out = run(&["diff", "main...other"]);
    assert!(!out.status.success());
    let err = String::from_utf8_lossy(&out.stderr);
    assert!(err.contains("share no history"), "{err}");
}

/// A git-style `HEAD` is not a Leep revision: the miss says to use `@`,
/// keeping the suffix the user typed.
#[test]
fn head_is_answered_with_a_hint_to_use_at() {
    let mock = Mock::start();
    let [_, c2, _] = seed_chain(&mock);
    let client = Client::new(&mock.url);
    let dir = tempfile::tempdir().unwrap();
    let cache = Cache::new(dir.path());
    let r = Remote {
        client: &client,
        cache: &cache,
        base: Some(c2),
        target_ref: "main",
        json: false,
    };
    for (rev, example) in [
        ("HEAD", "`@~1`"),
        ("HEAD~1", "`@~1`"),
        ("HEAD^", "`@^`"),
        ("HEAD~3", "use `@~3`"),
    ] {
        let e = r.resolve(rev).unwrap_err();
        assert_eq!(e.kind(), ErrorKind::NotFound, "{rev}: {e}");
        let hint = e.hint().unwrap_or_default();
        assert!(hint.contains("Leep has no HEAD"), "{rev}: {hint}");
        assert!(hint.contains(example), "{rev}: {hint}");
    }
}
