//! `leep status` asks the server its questions side by side (CLI.md): at
//! most four requests at once, the same output whatever order the answers
//! come in, one shared wait on a busy server, and a panic in one question
//! neither hangs status nor loses its message.

mod common;

use std::path::Path;
use std::process::{Command, Output};
use std::time::{Duration, Instant};

use common::Mock;
use leep_core::api::Notice;
use leep_core::FileKind;

const REG: FileKind = FileKind::Regular;

fn leep(home: &Path, dir: &Path, url: &str, env: &[(&str, &str)], args: &[&str]) -> Output {
    let mut c = Command::new(env!("CARGO_BIN_EXE_leep"));
    for (k, _) in std::env::vars() {
        if k.starts_with("LEEP_") {
            c.env_remove(k);
        }
    }
    c.current_dir(dir)
        .env("HOME", home)
        .env("XDG_CONFIG_HOME", home.join("config"))
        .env("APPDATA", home.join("config"))
        .env("LEEP_CACHE_DIR", home.join("cache"))
        .env("LEEP_AUTHOR", "tester")
        .env("NO_COLOR", "1")
        // Holds here are slower than the count's own cap; only order is
        // under test.
        .env("LEEP_DEBUG_STATUS_WITHIN_MS", "60000")
        .env("LEEP_DEBUG_BEHIND_WITHIN_MS", "60000")
        .envs(env.iter().copied())
        .args(["--server", url])
        .args(args)
        .output()
        .unwrap()
}

fn text(b: &[u8]) -> String {
    String::from_utf8_lossy(b).into_owned()
}

fn overlap(other: &str, who: &str, paths: &[&str]) -> Notice {
    serde_json::from_value(serde_json::json!({
        "level": "review_ref",
        "principal": who,
        "untrusted": { "title": other, "path": paths[0], "paths": paths },
    }))
    .unwrap()
}

/// A working copy on a review ref with a commit of its own, a note-worthy
/// rename whose old content is only on the server, and another review ref
/// on the same file: every question status asks has something to answer.
struct Setup {
    mock: Mock,
    home: tempfile::TempDir,
    wc: tempfile::TempDir,
}

fn setup() -> Setup {
    let old: String = (0..20).map(|i| format!("line {i}\n")).collect();
    let mock = Mock::start();
    let head = mock.seed(
        None,
        &[
            ("a.txt", "a\n", REG),
            ("b.txt", "b\n", REG),
            ("old.txt", &old, REG),
        ],
        &[],
    );
    {
        let mut d = mock.data.lock().unwrap();
        d.feature_headers = true;
        d.review_overlaps = Some(vec![overlap("review/other", "bob", &["a.txt"])]);
    }
    let home = tempfile::tempdir().unwrap();
    let wc = tempfile::tempdir().unwrap();
    let ok = |args: &[&str]| {
        let out = leep(home.path(), wc.path(), &mock.url, &[], args);
        assert!(out.status.success(), "{args:?}: {}", text(&out.stderr));
    };
    ok(&["init", "."]);
    ok(&["switch", "-c", "review/mine"]);
    std::fs::write(wc.path().join("a.txt"), "mine\n").unwrap();
    ok(&["commit", "-m", "mine"]);
    // Main moves on, so the review ref is behind as well as ahead.
    mock.seed(Some(head), &[("b.txt", "b, on main\n", REG)], &[]);
    let _ = std::fs::remove_dir_all(home.path().join("cache"));
    std::fs::remove_file(wc.path().join("old.txt")).unwrap();
    std::fs::write(wc.path().join("new.txt"), format!("{old}one more\n")).unwrap();
    std::fs::write(wc.path().join("c.txt"), "c\n").unwrap();
    Setup { mock, home, wc }
}

impl Setup {
    /// Status, with a session so that it asks for notices too, and the
    /// cache emptied so that it fetches the rename's old content.
    fn status(&self, env: &[(&str, &str)], json: bool) -> Output {
        let _ = std::fs::remove_dir_all(self.home.path().join("cache"));
        let args: &[&str] = if json {
            &["--json", "status"]
        } else {
            &["status"]
        };
        let mut env = env.to_vec();
        env.push(("LEEP_AGENT_SESSION", "s1"));
        leep(self.home.path(), self.wc.path(), &self.mock.url, &env, args)
    }

    /// The requests made since the `from`th.
    fn asked_since(&self, from: usize) -> Vec<String> {
        self.mock.data.lock().unwrap().requests[from..].to_vec()
    }

    fn asked(&self) -> usize {
        self.mock.data.lock().unwrap().requests.len()
    }

    /// Status's text and JSON, each checked to have succeeded.
    fn both(&self) -> (String, String) {
        let t = self.status(&[], false);
        assert!(t.status.success(), "{}", text(&t.stderr));
        let j = self.status(&[], true);
        assert!(j.status.success(), "{}", text(&j.stderr));
        (text(&t.stdout), text(&j.stdout))
    }

    fn hold(&self, held: &[(&str, u64)]) {
        let mut d = self.mock.data.lock().unwrap();
        d.held = held
            .iter()
            .map(|(k, ms)| (k.to_string(), Duration::from_millis(*ms)))
            .collect();
        (d.in_flight, d.max_in_flight) = (0, 0);
    }
}

#[test]
fn status_asks_side_by_side_four_at_most() {
    let s = setup();
    let full = s.both();
    assert!(full.0.contains("review/other"), "{}", full.0);
    assert!(full.0.contains("old.txt -> new.txt"), "{}", full.0);
    assert!(full.0.contains("main has 1 new commit"), "{}", full.0);
    assert!(!full.0.contains("did not answer"), "{}", full.0);

    s.hold(&[("/v1/", 300)]);
    let t = s.status(&[], false);
    let most = s.mock.data.lock().unwrap().max_in_flight;
    assert_eq!(text(&t.stdout), full.0);
    assert!((2..=4).contains(&most), "{most} requests at once");
    let j = s.status(&[], true);
    let most = s.mock.data.lock().unwrap().max_in_flight;
    assert_eq!(text(&j.stdout), full.1);
    assert!(most <= 4, "{most} requests at once");
}

/// Whichever question answers last, the same output, byte for byte.
#[test]
fn the_output_does_not_depend_on_the_order_of_the_answers() {
    let s = setup();
    let full = s.both();
    for slow in [
        "/v1/refs/main",
        "/v1/refs/review",
        "/v1/merge-base",
        "/v1/log/",
        "/v1/notes",
        "/v1/notices",
        "/overlaps",
        "/v1/blobs/",
    ] {
        s.hold(&[(slow, 400)]);
        let from = s.asked();
        assert_eq!(s.both(), full, "with {slow} answering last");
        let asked = s.asked_since(from);
        assert!(asked.iter().any(|r| r.contains(slow)), "{slow}: {asked:#?}");
    }
}

/// A server that refuses connections: as quick as with one question at a
/// time, and each thing said once.
#[test]
fn a_down_server_is_said_once() {
    let s = setup();
    let down = {
        let l = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        format!("http://{}", l.local_addr().unwrap())
    };
    let started = Instant::now();
    let out = leep(s.home.path(), s.wc.path(), &down, &[], &["status"]);
    let took = started.elapsed();
    assert!(out.status.success(), "{}", text(&out.stderr));
    assert!(took < Duration::from_secs(5), "{took:?}");
    let said = text(&out.stdout);
    assert!(said.contains("c.txt"), "{said}");
    let err = text(&out.stderr);
    let mut lines: Vec<&str> = err.lines().filter(|l| !l.trim().is_empty()).collect();
    let all = lines.len();
    lines.sort_unstable();
    lines.dedup();
    assert_eq!(lines.len(), all, "a line said twice: {err}");
}

/// Busy with `Retry-After: 0`: the questions wait it out together, so
/// side by side they read about as often as one at a time.
#[test]
fn a_busy_server_is_waited_out_once_for_all() {
    let s = setup();
    {
        let mut d = s.mock.data.lock().unwrap();
        (d.busy_reads, d.busy_retry_after) = (100_000, Some(0));
    }
    let from = s.asked();
    let out = s.status(&[("LEEP_DEBUG_STATUS_WITHIN_MS", "1000")], false);
    assert!(out.status.success(), "{}", text(&out.stderr));
    let said = text(&out.stdout);
    assert!(said.contains("did not answer in time"), "{said}");
    let reads = 100_000 - s.mock.data.lock().unwrap().busy_reads;
    let asked = s.asked_since(from);
    assert!(
        asked.iter().any(|r| r.contains("/v1/notices")),
        "{asked:#?}"
    );
    assert!(
        (1..=20).contains(&reads),
        "{reads} reads in 1 s: {asked:#?}"
    );
}

/// A panic in one question ends status at once with its message, said once.
#[test]
fn a_panic_in_a_question_is_not_lost() {
    if !cfg!(debug_assertions) {
        return;
    }
    let s = setup();
    s.hold(&[("/v1/", 200)]);
    let started = Instant::now();
    let out = s.status(&[("LEEP_DEBUG_STATUS_PANIC", "notes")], false);
    assert!(
        started.elapsed() < Duration::from_secs(30),
        "{:?}",
        started.elapsed()
    );
    assert!(!out.status.success());
    let err = text(&out.stderr);
    assert_eq!(
        err.matches("status: a debug panic in the notes question")
            .count(),
        1,
        "{err}"
    );
}

const LATE: &str = "the server did not answer in time";

/// A busy answer whose wait goes past the limit holds up its own question
/// only: the others are answered, and status ends without waiting.
#[test]
fn a_wait_past_the_limit_holds_up_only_its_question() {
    let s = setup();
    let from = s.asked();
    let (full, _) = s.both();
    assert!(s.asked_since(from).iter().any(|r| r.contains("/v1/notes")));
    s.mock.data.lock().unwrap().busy_on = vec![("/v1/notes".into(), 1000, 3600)];
    let started = Instant::now();
    let out = s.status(&[("LEEP_DEBUG_STATUS_WITHIN_MS", "20000")], false);
    let took = started.elapsed();
    assert!(out.status.success(), "{}", text(&out.stderr));
    let said = text(&out.stdout);
    let (rest, last) = said.trim_end().rsplit_once('\n').unwrap();
    assert!(last.starts_with(LATE), "{said}");
    assert_eq!(format!("{rest}\n"), full);
    assert!(took < Duration::from_secs(15), "{took:?}");
}

/// An answer to a request sent before a busy answer does not end the wait
/// that answer asked for: the busy question is asked again after it.
#[test]
fn an_answer_sent_before_a_busy_one_does_not_end_its_wait() {
    let s = setup();
    let (full, _) = s.both();
    {
        let mut d = s.mock.data.lock().unwrap();
        d.busy_on = vec![("/v1/refs/main".into(), 1, 1)];
        d.request_times.clear();
    }
    // `refs/main` is answered busy after 1 s; notes, sent before that, is
    // answered after 1.5 s, inside the 1 s wait.
    s.hold(&[("/v1/refs/main", 1000), ("/v1/notes", 1500)]);
    let out = s.status(&[], false);
    assert!(out.status.success(), "{}", text(&out.stderr));
    assert_eq!(text(&out.stdout), full);
    let times = s.mock.data.lock().unwrap().request_times.clone();
    let at = |part: &str| -> Vec<Instant> {
        times
            .iter()
            .filter(|(u, _)| u.contains(part))
            .map(|(_, t)| *t)
            .collect()
    };
    let (main, notes) = (at("/v1/refs/main"), at("/v1/notes"));
    assert!(main.len() >= 2 && !notes.is_empty(), "{times:#?}");
    let busy_at = main[0] + Duration::from_millis(1000);
    assert!(notes[0] < busy_at, "{times:#?}");
    let again = main[1] - busy_at;
    assert!(
        again >= Duration::from_secs(1),
        "asked again after {again:?}"
    );
}
