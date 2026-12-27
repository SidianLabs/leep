//! `leep who` and the sessions that wait for review, against a small mock:
//! an older server, an error or a server that does not answer in time
//! prints exactly what `who` printed before.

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
                vec![session(2, "waiter", "landed")]
            } else if has("all", "true") {
                vec![
                    session(1, "worker", "active"),
                    session(2, "waiter", "landed"),
                ]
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

    for plays in [Plays::Failing, Plays::Slow] {
        let url = start(plays);
        let (out, took) = who(&url, &["who"]);
        assert_eq!(String::from_utf8(out.stdout).unwrap(), before);
        // Within the 2 s bound, not the server's 5 s.
        assert!(took < Duration::from_millis(4_500), "{took:?}");
        let (json, _) = who(&url, &["--json", "who"]);
        assert_eq!(json.stdout, json_before.stdout);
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
        text.contains("the request is open): at least 1 session\n"),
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
