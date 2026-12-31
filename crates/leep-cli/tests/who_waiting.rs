//! `leep who` and the sessions that wait for review, against a small mock:
//! an older server prints exactly what `who` printed before; an error or a
//! server that does not answer in time prints the same, says so on stderr
//! and adds `waiting_review_failed` to `--json`.

use std::net::TcpListener;
use std::process::{Command, Output};
use std::time::{Duration, Instant};

use axum::extract::Query;
use axum::http::StatusCode;
use axum::routing::get;
use axum::{Json, Router};
use leep_core::api::*;
use leep_core::{ChangesetId, Hash};

#[derive(Clone, Copy, PartialEq)]
enum Plays {
    /// Answers both reads: one session waits.
    Current,
    /// No `/v1/review-requests`, and ignores `state=landed`.
    Older,
    /// Fails the review-request read.
    Failing,
    /// Answers the review-request read after 5 s.
    Slow,
    /// As `Current`, with more landed sessions than one page.
    Full,
    /// As `Current`, with 12 sessions waiting.
    Many,
}

/// The landed sessions that wait, as `plays` has them.
fn waiters(plays: Plays) -> Vec<SessionEntry> {
    match plays {
        Plays::Many => (2..14)
            .map(|i| session(i, &format!("w{i:02}"), "landed"))
            .collect(),
        _ => vec![session(2, "waiter", "landed")],
    }
}

fn session(id: u64, key: &str, state: &str) -> SessionEntry {
    serde_json::from_value(serde_json::json!({
        "id": id,
        "principal": "ada",
        "session": key,
        "origin": "declared",
        "state": state,
        "created": 1,
        "last_seen": 1,
        "target_ref": "review/x",
        "ended": 1,
        "landed_as": landed(),
    }))
    .unwrap()
}

fn landed() -> ChangesetId {
    ChangesetId(Hash::of_blob(b"landed"))
}

fn start(plays: Plays) -> String {
    let mut app = Router::new().route(
        "/v1/sessions",
        get(move |Query(q): Query<Vec<(String, String)>>| async move {
            let has = |key: &str, value: &str| q.iter().any(|(k, v)| k == key && v == value);
            let landed_only = plays != Plays::Older && has("state", "landed");
            let sessions = if landed_only {
                waiters(plays)
            } else if has("all", "true") {
                let mut all = vec![session(1, "worker", "active")];
                all.extend(waiters(plays));
                all
            } else {
                vec![session(1, "worker", "active")]
            };
            Json(SessionsResponse {
                sessions,
                next: (landed_only && plays == Plays::Full).then_some(1),
                notices: vec![],
            })
        }),
    );
    if plays != Plays::Older {
        app = app.route(
            "/v1/review-requests",
            get(move || async move {
                match plays {
                    Plays::Failing => return Err(StatusCode::INTERNAL_SERVER_ERROR),
                    Plays::Slow => tokio::time::sleep(Duration::from_secs(5)).await,
                    _ => {}
                }
                Ok(Json(serde_json::json!({ "requests": [{
                    "id": 4,
                    "changeset": landed(),
                    "target_ref": "main",
                    "requester": "ada",
                    "created": 1,
                    "state": "open",
                }]})))
            }),
        );
    }
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    listener.set_nonblocking(true).unwrap();
    let addr = listener.local_addr().unwrap();
    std::thread::spawn(move || {
        tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap()
            .block_on(async {
                let l = tokio::net::TcpListener::from_std(listener).unwrap();
                axum::serve(l, app).await.unwrap();
            });
    });
    format!("http://{addr}")
}

fn who(url: &str, args: &[&str]) -> (Output, Duration) {
    let dir = tempfile::tempdir().unwrap();
    let mut c = Command::new(env!("CARGO_BIN_EXE_leep"));
    for (k, _) in std::env::vars() {
        if k.starts_with("LEEP_") {
            c.env_remove(k);
        }
    }
    c.current_dir(dir.path())
        .env("LEEP_SERVER", url)
        .env("LEEP_CACHE_DIR", dir.path().join("cache"))
        .env("NO_COLOR", "1")
        .args(args);
    let t = Instant::now();
    let out = c.output().unwrap();
    assert!(
        out.status.success(),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    (out, t.elapsed())
}

/// `text` with each age `ago` prints ("just now", "5m ago", "2h 14m ago",
/// "3d 4h ago") as `<age>`: two runs a moment apart may cross a minute or
/// an hour between them.
fn without_ages(text: &str) -> String {
    let unit = |w: &str| {
        w.len() > 1
            && w[..w.len() - 1].bytes().all(|b| b.is_ascii_digit())
            && matches!(w.as_bytes()[w.len() - 1], b'm' | b'h' | b'd')
    };
    let line = |l: &str| {
        let mut out: Vec<String> = Vec::new();
        for w in l.split(' ') {
            if let Some(rest) = w.strip_prefix("ago") {
                if out.last().is_some_and(|p| unit(p)) {
                    while out.last().is_some_and(|p| unit(p)) {
                        out.pop();
                    }
                    out.push(format!("<age>{rest}"));
                    continue;
                }
            }
            if let Some(rest) = w.strip_prefix("now") {
                if out.last().is_some_and(|p| p == "just") {
                    out.pop();
                    out.push(format!("<age>{rest}"));
                    continue;
                }
            }
            out.push(w.to_string());
        }
        out.join(" ")
    };
    text.split('\n').map(line).collect::<Vec<_>>().join("\n")
}

#[test]
fn ages_are_masked() {
    assert_eq!(
        without_ages("a (seen 3d 4h ago)\nb (seen 5m ago) c\nd (seen just now)\ne 2h 14m ago"),
        "a (seen <age>)\nb (seen <age>) c\nd (seen <age>)\ne <age>"
    );
    assert_eq!(without_ages("a chicago 3d"), "a chicago 3d");
}

#[test]
fn who_prints_as_before_when_the_review_lookup_is_missing_fails_or_is_slow() {
    let current = start(Plays::Current);
    let (out, _) = who(&current, &["who"]);
    let text = String::from_utf8(out.stdout).unwrap();
    assert!(text.contains("waiting for review"), "{text}");
    assert!(text.contains("waits for review #4 on \"main\""), "{text}");

    let older = start(Plays::Older);
    let (before, _) = who(&older, &["who"]);
    let before = String::from_utf8(before.stdout).unwrap();
    assert!(before.contains("worker"), "{before}");
    assert!(!before.contains("waiting for review"), "{before}");
    let (json_before, _) = who(&older, &["--json", "who"]);
    assert!(String::from_utf8_lossy(&json_before.stderr).is_empty());
    let json_before: serde_json::Value = serde_json::from_slice(&json_before.stdout).unwrap();
    assert!(json_before.get("waiting_review_failed").is_none());

    for (plays, why) in [
        (Plays::Failing, "500"),
        (Plays::Slow, "no answer within 2 s"),
    ] {
        let url = start(plays);
        let (out, took) = who(&url, &["who"]);
        assert_eq!(
            without_ages(&String::from_utf8(out.stdout).unwrap()),
            without_ages(&before)
        );
        let err = String::from_utf8(out.stderr).unwrap();
        assert!(
            err.contains("note: finished work waiting for review could not be looked up (")
                && err.contains(why),
            "{err}"
        );
        // Within the 2 s bound, not the server's 5 s.
        assert!(took < Duration::from_millis(4_500), "{took:?}");
        let (json, _) = who(&url, &["--json", "who"]);
        let mut json: serde_json::Value = serde_json::from_slice(&json.stdout).unwrap();
        let failed = json
            .as_object_mut()
            .unwrap()
            .remove("waiting_review_failed")
            .unwrap_or_else(|| panic!("no waiting_review_failed: {json}"));
        let failed = failed.as_str().unwrap();
        assert!(failed.contains(why) && !failed.contains('\n'), "{failed}");
        assert_eq!(json, json_before);
    }
}

/// With --all the landed session that waits is in the list the server
/// sent: the text shows it once, in its group; the JSON keeps `sessions`
/// as sent and adds `waiting_review`.
#[test]
fn who_all_shows_a_waiting_session_once_and_keeps_the_json_list_whole() {
    let url = start(Plays::Current);
    let (out, _) = who(&url, &["who", "--all"]);
    let text = String::from_utf8(out.stdout).unwrap();
    assert_eq!(text.matches("waiter").count(), 1, "{text}");
    assert!(text.contains("worker"), "{text}");
    assert!(text.contains("waiting for review"), "{text}");
    let (out, _) = who(&url, &["--json", "who", "--all"]);
    let v: serde_json::Value = serde_json::from_slice(&out.stdout).unwrap();
    let keys: Vec<&str> = v["sessions"]
        .as_array()
        .unwrap()
        .iter()
        .map(|s| s["session"].as_str().unwrap())
        .collect();
    assert_eq!(keys, ["worker", "waiter"], "{v}");
    assert_eq!(
        v["waiting_review"][0]["session"]["session"], "waiter",
        "{v}"
    );
    assert!(v.get("waiting_review_cut").is_none(), "{v}");
}

/// More landed sessions than were looked at: the count is a lower bound,
/// and both outputs say so.
#[test]
fn who_says_at_least_when_older_landed_sessions_were_not_looked_at() {
    let url = start(Plays::Full);
    let (out, _) = who(&url, &["who"]);
    let text = String::from_utf8(out.stdout).unwrap();
    assert!(
        text.contains("the review request is open): at least 1 session\n"),
        "{text}"
    );
    assert!(
        text.contains("(older landed sessions or open review requests were not looked at"),
        "{text}"
    );
    let (out, _) = who(&url, &["--json", "who"]);
    let v: serde_json::Value = serde_json::from_slice(&out.stdout).unwrap();
    assert_eq!(v["waiting_review_cut"], true, "{v}");
}

/// With --all and more waiting sessions than the group prints, each is
/// shown exactly once: the group's ten in the group, the rest in the list,
/// and the group's count line still counts them.
#[test]
fn who_all_shows_each_of_many_waiting_sessions_once() {
    let url = start(Plays::Many);
    let (out, _) = who(&url, &["who", "--all"]);
    let text = String::from_utf8(out.stdout).unwrap();
    for i in 2..14 {
        let key = format!(" w{i:02} [landed]");
        assert_eq!(text.matches(&key).count(), 1, "{key}: {text}");
    }
    assert!(
        text.contains("waiting for review (landed, and the review request is open): 12 sessions"),
        "{text}"
    );
    assert!(
        text.contains("(2 more waiting for review: `leep review inbox --open` lists the requests)"),
        "{text}"
    );
}
