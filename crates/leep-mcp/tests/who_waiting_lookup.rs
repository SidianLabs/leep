//! When `leep_who` cannot tell what work waits for review, it says so, and
//! says nothing for a server that keeps no review requests. A page of
//! landed sessions cut short is said even when it held none that waits.

mod common;

use std::sync::Arc;

use axum::extract::Request;
use axum::http::StatusCode;
use axum::middleware::{self, Next};
use axum::response::IntoResponse;
use common::{call, config, serve, text};
use leep_core::api::{SessionEntry, SessionText, SessionsResponse};
use leep_core::{ChangesetId, Hash};
use leep_mcp::Server;
use serde_json::{json, Value};
use tokio::sync::Semaphore;

#[derive(Clone, Copy)]
enum Mode {
    /// Review requests refused (429).
    Refused,
    /// Review requests answered only once the test lets them.
    Slow,
    /// No review requests at all: the server's 404 for a route it lacks,
    /// as an older server answers.
    Older,
    /// No landed session in a page cut short.
    Cut,
}

fn landed() -> SessionEntry {
    SessionEntry {
        id: 7,
        principal: "bo".into(),
        session: "s-bo".into(),
        agent_model: None,
        untrusted: SessionText {
            title: "finished".into(),
            approach: String::new(),
        },
        task_key: None,
        target_ref: Some("review/bo".into()),
        base: None,
        head: None,
        origin: "declared".into(),
        state: "landed".into(),
        stale: false,
        created: 1,
        last_seen: 1,
        expires: None,
        ended: Some(1),
        landed_as: Some(ChangesetId(Hash::of_blob(b"landed"))),
        scope: vec![],
        claims: vec![],
        touched: vec![],
    }
}

/// A server whose answers about landed sessions and review requests are
/// set by `mode`; the rest are a real server's. `gate` holds a slow answer.
fn server(mode: Mode, gate: Arc<Semaphore>) -> Server {
    // Around the whole server, so a rewritten path is routed anew.
    let app = axum::Router::new()
        .fallback_service(leep_server::router(common::repo()))
        .layer(middleware::from_fn(move |mut req: Request, next: Next| {
            let gate = gate.clone();
            async move {
                let path = req.uri().path().to_string();
                let landed_page = req.uri().query().unwrap_or("").contains("state=landed");
                if path == "/v1/sessions" && landed_page {
                    let page = match mode {
                        Mode::Cut => SessionsResponse {
                            sessions: vec![],
                            next: Some(3),
                            notices: vec![],
                        },
                        _ => SessionsResponse {
                            sessions: vec![landed()],
                            next: None,
                            notices: vec![],
                        },
                    };
                    return axum::Json(page).into_response();
                }
                if path == "/v1/review-requests" {
                    match mode {
                        Mode::Refused => {
                            return (StatusCode::TOO_MANY_REQUESTS, "busy").into_response()
                        }
                        Mode::Older => {
                            // The server's own answer for a route it lacks.
                            *req.uri_mut() = "/v1/no-such-route".parse().unwrap();
                        }
                        Mode::Slow => {
                            let _held = gate.acquire().await;
                        }
                        Mode::Cut => {}
                    }
                }
                next.run(req).await
            }
        }));
    Server::new(config(&serve(app)))
}

fn who(mode: Mode) -> Value {
    let gate = Arc::new(Semaphore::new(0));
    let s = server(mode, gate.clone());
    let r = call(&s, "leep_who", json!({}));
    gate.add_permits(1);
    assert_eq!(r["isError"], false, "{}", text(&r));
    r
}

const FAILED: &str = "finished work waiting for review could not be looked up";

#[test]
fn a_refused_lookup_is_said() {
    let r = who(Mode::Refused);
    let t = text(&r);
    assert!(t.contains(FAILED), "{t}");
    let why = r["structuredContent"]["waiting_review_failed"].as_str();
    assert!(why.is_some_and(|w| !w.is_empty()), "{r}");
}

#[test]
fn a_slow_lookup_is_said() {
    let r = who(Mode::Slow);
    let t = text(&r);
    assert!(
        t.contains(&format!("{FAILED} (no answer within 2 s)")),
        "{t}"
    );
    assert_eq!(
        r["structuredContent"]["waiting_review_failed"],
        "no answer within 2 s"
    );
}

#[test]
fn an_older_server_without_review_requests_says_nothing() {
    let r = who(Mode::Older);
    let t = text(&r);
    assert!(
        !t.contains("waiting for review") && !t.contains(FAILED),
        "{t}"
    );
    assert!(t.starts_with("No session works there."), "{t}");
    let v = &r["structuredContent"];
    assert!(v.get("waiting_review_failed").is_none(), "{v}");
    assert!(v.get("waiting_review_cut").is_none(), "{v}");
}

#[test]
fn a_cut_page_with_none_waiting_is_said() {
    let r = who(Mode::Cut);
    let t = text(&r);
    assert!(
        t.contains("(none found waiting for review, but older landed sessions or open review requests were not looked at)"),
        "{t}"
    );
    let v = &r["structuredContent"];
    assert_eq!(v["waiting_review_cut"], true, "{v}");
    assert!(v.get("waiting_review").is_none(), "{v}");
}
