//! Open review refs that change the same files (ADR 0140), on the client:
//! `leep status` on a review ref lists them when the server said it can,
//! and asks nothing otherwise; a land prints their notices as a line of
//! their own.

mod common;

use std::path::Path;
use std::process::{Command, Output};

use common::Mock;
use leep_core::api::Notice;
use leep_core::{ChangesetId, FileKind};

const REG: FileKind = FileKind::Regular;

struct Leep {
    cache: tempfile::TempDir,
}

impl Leep {
    fn new() -> Leep {
        Leep {
            cache: tempfile::tempdir().unwrap(),
        }
    }

    fn run(&self, dir: &Path, args: &[&str]) -> Output {
        let mut c = Command::new(env!("CARGO_BIN_EXE_leep"));
        for (k, _) in std::env::vars() {
            if k.starts_with("LEEP_") {
                c.env_remove(k);
            }
        }
        c.current_dir(dir)
            .env("LEEP_CACHE_DIR", self.cache.path())
            .env("LEEP_AUTHOR", "tester")
            .env("NO_COLOR", "1")
            .args(args)
            .output()
            .unwrap()
    }

    fn ok(&self, dir: &Path, args: &[&str]) -> Output {
        let out = self.run(dir, args);
        assert!(
            out.status.success(),
            "{args:?}: {}",
            String::from_utf8_lossy(&out.stderr)
        );
        out
    }
}

fn overlap(other: &str, who: &str, paths: &[&str]) -> Notice {
    serde_json::from_value(serde_json::json!({
        "level": "review_ref",
        "principal": who,
        "untrusted": { "title": other, "path": paths[0], "paths": paths },
    }))
    .unwrap()
}

fn stdout(o: &Output) -> String {
    String::from_utf8_lossy(&o.stdout).into_owned()
}

fn stderr(o: &Output) -> String {
    String::from_utf8_lossy(&o.stderr).into_owned()
}

/// A working copy on `target` with one commit of its own on the mock's
/// `main`, which changes `a.txt`.
fn on(leep: &Leep, mock: &Mock, target: &str) -> tempfile::TempDir {
    on_changing(leep, mock, target, "a.txt")
}

/// [`on`], with the commit changing `file` instead.
fn on_changing(leep: &Leep, mock: &Mock, target: &str, file: &str) -> tempfile::TempDir {
    mock.seed(None, &[("a.txt", "a\n", REG), ("b.txt", "b\n", REG)], &[]);
    let wc = tempfile::tempdir().unwrap();
    leep.ok(wc.path(), &["--server", &mock.url, "init", "."]);
    if target != "main" {
        leep.ok(wc.path(), &["switch", "-c", target]);
    }
    std::fs::write(wc.path().join(file), "mine\n").unwrap();
    leep.ok(wc.path(), &["commit", "-m", "mine"]);
    wc
}

fn asked(mock: &Mock) -> usize {
    let d = mock.data.lock().unwrap();
    d.requests
        .iter()
        .filter(|r| r.ends_with("/overlaps"))
        .count()
}

#[test]
fn status_on_a_review_ref_lists_the_other_refs_on_its_files() {
    let leep = Leep::new();
    let mock = Mock::start();
    {
        let mut d = mock.data.lock().unwrap();
        d.feature_headers = true;
        d.review_overlaps = Some(vec![overlap("review/one", "bea", &["a.txt", "b.txt"])]);
    }
    let wc = on(&leep, &mock, "review/x");
    let out = stdout(&leep.ok(wc.path(), &["status"]));
    assert!(
        out.contains(
            "notice: [review_ref] \"review/one\", last moved by \"bea\", also changes your \
             \"a.txt\", \"b.txt\""
        ),
        "{out}"
    );
    let json: serde_json::Value =
        serde_json::from_slice(&leep.ok(wc.path(), &["--json", "status"]).stdout).unwrap();
    let listed = json["review_overlaps"].as_array().expect("listed");
    assert_eq!(listed.len(), 1);
    assert_eq!(listed[0]["untrusted"]["title"], "review/one");
    assert!(json.get("review_overlaps_pending").is_none(), "{json}");
}

/// While the server is still comparing, `--json` says so, so an empty list
/// does not read as "no overlaps"; the text output stays silent.
#[test]
fn status_says_when_the_server_is_still_comparing() {
    let leep = Leep::new();
    let mock = Mock::start();
    {
        let mut d = mock.data.lock().unwrap();
        d.feature_headers = true;
        d.review_overlaps = Some(vec![]);
        d.overlaps_pending = true;
    }
    let wc = on(&leep, &mock, "review/x");
    let json: serde_json::Value =
        serde_json::from_slice(&leep.ok(wc.path(), &["--json", "status"]).stdout).unwrap();
    assert_eq!(json["review_overlaps"], serde_json::json!([]), "{json}");
    assert_eq!(json["review_overlaps_pending"], true, "{json}");
    let out = stdout(&leep.ok(wc.path(), &["status"]));
    assert!(!out.contains("review_ref"), "{out}");
}

/// A server that takes the overlaps request and does not answer costs
/// `status` at most the 2 s it gives notes: it asks once, prints the rest,
/// and leaves the overlaps out as not known.
#[test]
fn a_slow_overlaps_answer_does_not_hold_up_status() {
    let leep = Leep::new();
    let mock = Mock::start();
    {
        let mut d = mock.data.lock().unwrap();
        d.feature_headers = true;
        d.review_overlaps = Some(vec![overlap("review/one", "bea", &["a.txt"])]);
    }
    let wc = on(&leep, &mock, "review/x");
    let quick = stdout(&leep.ok(wc.path(), &["status"]));
    mock.data.lock().unwrap().overlaps_delay = Some(std::time::Duration::from_secs(30));
    let asked_before = asked(&mock);

    let started = std::time::Instant::now();
    let out = stdout(&leep.ok(wc.path(), &["status"]));
    let took = started.elapsed();
    assert!(took < std::time::Duration::from_secs(15), "{took:?}");
    assert!(!out.contains("review_ref"), "{out}");
    let rest = |o: &str| {
        o.lines()
            .filter(|l| !l.contains("review_ref"))
            .map(str::to_string)
            .collect::<Vec<_>>()
    };
    assert_eq!(rest(&out), rest(&quick), "the rest is printed as before");
    assert_eq!(asked(&mock) - asked_before, 1, "asked once, not again");

    let json: serde_json::Value =
        serde_json::from_slice(&leep.ok(wc.path(), &["--json", "status"]).stdout).unwrap();
    assert!(json.get("review_overlaps").is_none(), "{json}");
    assert!(json.get("review_overlaps_pending").is_none(), "{json}");
}

/// Outside a review ref, against a server without the feature, and
/// offline, `status` sends no overlap request and prints what it always
/// did.
#[test]
fn status_asks_nothing_where_it_cannot_help() {
    // On main, with a server that could answer.
    let leep = Leep::new();
    let mock = Mock::start();
    {
        let mut d = mock.data.lock().unwrap();
        d.feature_headers = true;
        d.review_overlaps = Some(vec![overlap("review/one", "bea", &["a.txt"])]);
    }
    let wc = on(&leep, &mock, "main");
    let out = stdout(&leep.ok(wc.path(), &["status"]));
    assert!(!out.contains("review_ref"), "{out}");
    let json: serde_json::Value =
        serde_json::from_slice(&leep.ok(wc.path(), &["--json", "status"]).stdout).unwrap();
    assert!(json.get("review_overlaps").is_none(), "{json}");
    assert_eq!(asked(&mock), 0);

    // On a review ref, with a server that does not name the feature.
    let leep = Leep::new();
    let mock = Mock::start();
    mock.data.lock().unwrap().feature_headers = true;
    let wc = on(&leep, &mock, "review/x");
    let before = stdout(&leep.ok(wc.path(), &["status"]));
    assert!(!before.contains("review_ref"), "{before}");
    assert_eq!(asked(&mock), 0);

    // Offline: nothing listens, and status still answers, without the
    // field.
    let offline = leep.ok(wc.path(), &["--server", "http://127.0.0.1:9", "status"]);
    assert!(!stdout(&offline).contains("review_ref"));
    let offline = leep.ok(
        wc.path(),
        &["--server", "http://127.0.0.1:9", "--json", "status"],
    );
    let json: serde_json::Value = serde_json::from_slice(&offline.stdout).unwrap();
    assert!(json.get("review_overlaps").is_none(), "{json}");
}

/// A land's `review_ref` notices print as their own line, one per ref,
/// even when two refs share the first path; another agent's ref name is
/// escaped.
#[test]
fn a_land_prints_each_other_ref_on_its_own_line() {
    let leep = Leep::new();
    let mock = Mock::start();
    let wc = on(&leep, &mock, "review/x");
    let notices = vec![
        overlap("review/one", "bea", &["a.txt"]),
        overlap("review/t\u{1b}[31mwo", "cy", &["a.txt", "b.txt"]),
    ];
    mock.data.lock().unwrap().land_extra = Some(serde_json::json!({ "notices": notices }));
    let out = leep.ok(wc.path(), &["land"]);
    let err = stderr(&out);
    assert!(
        err.contains("notice: [review_ref] \"review/one\", last moved by \"bea\", also changes your \"a.txt\""),
        "{err}"
    );
    assert!(
        err.contains("\"review/t\\u{1b}[31mwo\", last moved by \"cy\", also changes your \"a.txt\", \"b.txt\""),
        "{err}"
    );
    assert!(!err.contains('\u{1b}'), "{err:?}");
}

/// A `review_ref` notice is about the whole ref, not the first file the
/// server put in `path`. A squash land narrows the command's notices to the
/// files of the changeset it makes; here the branch's own commit changes
/// only `b.txt`, the second shared file, and the notice is still printed,
/// not held, since the server says it only once.
#[test]
fn a_land_prints_an_overlap_named_by_its_second_file() {
    let leep = Leep::new();
    let mock = Mock::start();
    let wc = on_changing(&leep, &mock, "review/x-wip", "b.txt");
    leep.ok(wc.path(), &["land"]);
    {
        let mut d = mock.data.lock().unwrap();
        let main = d.refs["main"];
        d.refs.insert("review/x".into(), main);
        let notices = vec![overlap("review/one", "bea", &["a.txt", "b.txt"])];
        d.land_extra = Some(serde_json::json!({ "notices": notices }));
    }
    let out = leep.ok(
        wc.path(),
        &["land", "--squash", "--ref", "review/x", "-m", "x: b only"],
    );
    let err = stderr(&out);
    assert!(
        err.contains(
            "notice: [review_ref] \"review/one\", last moved by \"bea\", also changes your \
             \"a.txt\", \"b.txt\""
        ),
        "{err}"
    );
}

/// A ref sharing more files than the notice names: the line says how many,
/// from `count`, and "at least" from a server that sent five and no count.
#[test]
fn status_says_how_many_files_a_ref_shares_when_some_are_unnamed() {
    let leep = Leep::new();
    let mock = Mock::start();
    let five = ["a.txt", "b.txt", "c", "d", "e"];
    let mut counted = overlap("review/one", "bea", &five);
    counted.count = Some(7);
    let older = overlap("review/two", "cy", &five);
    {
        let mut d = mock.data.lock().unwrap();
        d.feature_headers = true;
        d.review_overlaps = Some(vec![counted, older]);
    }
    let wc = on(&leep, &mock, "review/x");
    let out = stdout(&leep.ok(wc.path(), &["status"]));
    let names = "\"a.txt\", \"b.txt\", \"c\", \"d\", \"e\"";
    assert!(
        out.contains(&format!(
            "\"review/one\", last moved by \"bea\", also changes 7 files of yours, 5 named: {names}"
        )),
        "{out}"
    );
    assert!(
        out.contains(&format!(
            "\"review/two\", last moved by \"cy\", also changes at least 5 files of yours: {names}"
        )),
        "{out}"
    );
}

/// Record in `wc` that a restack copied `from` at `tip` to `branch`.
fn restacked(wc: &Path, branch: &str, from: &str, tip: Option<ChangesetId>) {
    let path = wc.join(".leep/state.json");
    let mut state: serde_json::Value =
        serde_json::from_slice(&std::fs::read(&path).unwrap()).unwrap();
    let mut r = serde_json::json!({ "branch": branch, "from": from });
    if let Some(t) = tip {
        r["tip"] = serde_json::json!(t);
    }
    state["restacked_from"] = r;
    std::fs::write(&path, serde_json::to_vec(&state).unwrap()).unwrap();
}

fn restack_record(wc: &Path) -> serde_json::Value {
    let path = wc.join(".leep/state.json");
    let state: serde_json::Value = serde_json::from_slice(&std::fs::read(&path).unwrap()).unwrap();
    state["restacked_from"].clone()
}

/// Put `n` in `wc`'s notice memory as held for a later command.
fn hold(wc: &Path, n: &Notice) {
    let now = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap()
        .as_secs() as i64;
    let memory = serde_json::json!({ "held": [[now, n]] });
    std::fs::write(
        wc.join(".leep/notices.json"),
        serde_json::to_vec(&memory).unwrap(),
    )
    .unwrap();
}

/// A ref `review/b` on the mock, at main's head; its tip.
fn review_b(mock: &Mock) -> ChangesetId {
    let mut d = mock.data.lock().unwrap();
    let main = d.refs["main"];
    d.refs.insert("review/b".into(), main);
    main
}

/// After a restack, while the ref it copied from is still at the tip that
/// was copied, it holds the same work as the one the copy is on: its
/// notice is left out while the copy is there, and only its. On another
/// ref it is said again.
#[test]
fn a_restacked_copy_hears_nothing_about_the_ref_it_was_copied_from() {
    let leep = Leep::new();
    let mock = Mock::start();
    let wc = on(&leep, &mock, "review/b-2");
    let tip = review_b(&mock);
    restacked(wc.path(), "review/b-2", "review/b", Some(tip));
    let notices = vec![
        overlap("review/b", "ada", &["a.txt"]),
        overlap("review/c", "bo", &["a.txt"]),
    ];
    mock.data.lock().unwrap().land_extra = Some(serde_json::json!({ "notices": notices }));
    let err = stderr(&leep.ok(wc.path(), &["land"]));
    assert!(err.contains("[review_ref] \"review/c\""), "{err}");
    assert!(!err.contains("\"review/b\""), "{err}");
    // On another ref, the old one's notice is about other work again.
    leep.ok(wc.path(), &["switch", "-c", "review/d"]);
    std::fs::write(wc.path().join("a.txt"), "more\n").unwrap();
    leep.ok(wc.path(), &["commit", "-m", "more"]);
    let err = stderr(&leep.ok(wc.path(), &["land"]));
    assert!(err.contains("[review_ref] \"review/b\""), "{err}");
}

/// The notice is said when the ref copied from has moved since (a
/// teammate landed more on it), when the server does not say where it is
/// in time, and when the restack did not record the tip it copied.
#[test]
fn a_restacked_copy_hears_about_the_old_ref_unless_it_is_known_unmoved() {
    let leep = Leep::new();
    let mock = Mock::start();
    let wc = on(&leep, &mock, "review/b-2");
    let tip = review_b(&mock);
    let about_b = overlap("review/b", "ada", &["a.txt"]);
    let said = |wc: &Path| {
        // Held, so that each run is judged afresh and nothing is seen.
        hold(wc, &about_b);
        let err = stderr(&leep.ok(wc, &["status"]));
        err.contains("[review_ref] \"review/b\"")
    };
    restacked(wc.path(), "review/b-2", "review/b", Some(tip));
    assert!(!said(wc.path()));
    // Moved: the two refs no longer hold the same work.
    mock.seed_on("review/b", Some(tip), &[("c.txt", "theirs\n", REG)], &[]);
    assert!(said(wc.path()));
    mock.data
        .lock()
        .unwrap()
        .refs
        .insert("review/b".into(), tip);
    assert!(!said(wc.path()));
    // No answer within the brief limit.
    mock.data.lock().unwrap().ref_delay = Some(std::time::Duration::from_secs(5));
    assert!(said(wc.path()));
    mock.data.lock().unwrap().ref_delay = None;
    // No tip recorded.
    restacked(wc.path(), "review/b-2", "review/b", None);
    assert!(said(wc.path()));
}

/// A held notice about the ref copied from is left out, not forgotten: a
/// command on another ref says it.
#[test]
fn a_held_notice_about_the_old_ref_waits_for_another_ref() {
    let leep = Leep::new();
    let mock = Mock::start();
    let wc = on(&leep, &mock, "review/b-2");
    let tip = review_b(&mock);
    restacked(wc.path(), "review/b-2", "review/b", Some(tip));
    hold(wc.path(), &overlap("review/b", "ada", &["a.txt"]));
    let err = stderr(&leep.ok(wc.path(), &["status"]));
    assert!(!err.contains("\"review/b\""), "{err}");
    let err = stderr(&leep.ok(wc.path(), &["switch", "-c", "review/d"]));
    assert!(err.contains("[review_ref] \"review/b\""), "{err}");
}

/// The record goes when either ref is deleted or a branch of either name
/// is made: the name then stands for other work.
#[test]
fn the_restack_record_goes_with_either_ref() {
    let leep = Leep::new();
    let mock = Mock::start();
    let wc = on(&leep, &mock, "review/b-2");
    let tip = review_b(&mock);
    restacked(wc.path(), "review/b-2", "review/b", Some(tip));
    leep.ok(wc.path(), &["switch", "-c", "review/d"]);
    assert_ne!(restack_record(wc.path()), serde_json::Value::Null);
    leep.ok(wc.path(), &["branch", "-D", "review/b-2"]);
    assert_eq!(restack_record(wc.path()), serde_json::Value::Null);
    restacked(wc.path(), "review/b-2", "review/b", Some(tip));
    leep.ok(wc.path(), &["branch", "-D", "review/b"]);
    assert_eq!(restack_record(wc.path()), serde_json::Value::Null);
    restacked(wc.path(), "review/b-2", "review/b", Some(tip));
    leep.ok(wc.path(), &["branch", "review/b-2"]);
    assert_eq!(restack_record(wc.path()), serde_json::Value::Null);
    restacked(wc.path(), "review/e", "review/b", Some(tip));
    leep.ok(wc.path(), &["switch", "-c", "review/e"]);
    assert_eq!(restack_record(wc.path()), serde_json::Value::Null);
    // Another name keeps it.
    restacked(wc.path(), "review/b-2", "review/b", Some(tip));
    leep.ok(wc.path(), &["branch", "review/f"]);
    assert_ne!(restack_record(wc.path()), serde_json::Value::Null);
}
