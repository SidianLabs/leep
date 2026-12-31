//! `leep_commit_and_land` sends a small change as one `POST /v1/submit`
//! (ADR 0150), and when something keeps that from settling the change, the
//! separate requests finish it, landing it once.

mod common;

use std::sync::{Arc, Mutex};

use axum::extract::{Request, State};
use axum::http::StatusCode;
use axum::middleware::{from_fn_with_state, Next};
use axum::response::{IntoResponse, Response};
use axum::Json;
use common::{call, config, serve, text};
use leep_mcp::Server;
use serde_json::{json, Value};
use tokio::sync::Notify;

/// What happens to a submit on its way.
#[derive(Clone, Copy, Debug, PartialEq)]
enum Way {
    /// It gets there and so does its answer.
    Clear,
    /// Refused in front of the server, which never sees it.
    Refused(StatusCode),
    /// The server itself refuses its size, so it does none of it.
    TooLarge,
    /// As `AnswerLost`, and the gateway sends it on to a server older than
    /// the route, whose 404 comes back.
    LostToOlder,
    /// The server does all of it and the answer is lost at a gateway.
    AnswerLost,
    /// As `AnswerLost`, and the gateway answers with this status: the page
    /// for its own error is missing, say.
    LostBehind(StatusCode),
    /// As `AnswerLost`, and nothing gets through after it.
    LostWithAll,
    /// The gateway gives up at once, and the server gets it when
    /// [`Net::gate`] opens.
    Late,
    /// The server does all of it and says that the land failed after the
    /// changeset was stored, with this status and code.
    LandFailed(StatusCode, &'static str),
    /// The server does all of it and its answer comes without the land's,
    /// and without saying that a notice stopped it.
    LandDropped,
}

struct Net {
    way: Way,
    down: bool,
    /// Leep's answer to every land of its own request, which is not done.
    door: Option<StatusCode>,
    /// The ref's log cannot be read.
    no_log: bool,
    /// No request about files gets through.
    no_upload: bool,
    /// Reads of paths that start with this are refused as too many.
    busy: Option<&'static str>,
    /// Any request to exactly this path is refused as too many.
    shut: Option<&'static str>,
    /// Lands of their own request are done and answered by the gateway with
    /// this status.
    land_lost: Option<StatusCode>,
    /// The server is older than the feature that stores a conflict's merged
    /// files, and lacks every blob it is asked about.
    lacks_blobs: bool,
    /// Pages of the ref's log asked for.
    log_pages: usize,
    /// The file another agent claims in the answer to every create.
    claimed: Option<&'static str>,
    gate: Arc<Notify>,
    /// Late submits the server has answered since.
    late: usize,
    /// The writes and queries that reached this layer, without their ids.
    seen: Vec<String>,
    /// Submits let through to be done that the server refused.
    faults: Vec<String>,
}

type NetRef = Arc<Mutex<Net>>;

/// A test's hold on its [`Net`]. Dropped at the end of a test that did not
/// fail otherwise, it fails the test for any request the gateway let
/// through and the server did not do ([`settled`]): a panic in the server's
/// thread would only drop the connection, which the client takes for a
/// lost answer.
struct Shared(NetRef);

impl std::ops::Deref for Shared {
    type Target = NetRef;
    fn deref(&self) -> &NetRef {
        &self.0
    }
}

impl Drop for Shared {
    fn drop(&mut self) {
        if std::thread::panicking() {
            return;
        }
        let faults = std::mem::take(&mut self.0.lock().unwrap().faults);
        assert!(faults.is_empty(), "not done by the server: {faults:#?}");
    }
}

/// `done`, the server's answer to a submit the gateway lets through to
/// have it done whatever it then answers: anything but 200 is noted as a
/// fault of the test (see [`Shared`]).
async fn settled(net: &NetRef, done: Response) -> Response {
    if done.status() == StatusCode::OK {
        return done;
    }
    let (parts, body) = done.into_parts();
    let bytes = axum::body::to_bytes(body, 1 << 20)
        .await
        .unwrap_or_default();
    net.lock().unwrap().faults.push(format!(
        "{}: {}",
        parts.status,
        String::from_utf8_lossy(&bytes)
    ));
    Response::from_parts(parts, bytes.into())
}

fn gateway() -> Response {
    (StatusCode::BAD_GATEWAY, "<html>gateway</html>").into_response()
}

/// Leep's own refusal of a request it did not look at.
fn refused_at_the_door(status: StatusCode) -> Response {
    let mut r = (status, axum::Json(json!({ "error": "not now" }))).into_response();
    let h = r.headers_mut();
    let mut set = |k: &'static str, v: String| h.insert(k, v.parse().unwrap());
    set("leep-version", env!("CARGO_PKG_VERSION").into());
    set("leep-features", leep_core::version::features_header());
    if status == StatusCode::SERVICE_UNAVAILABLE {
        set("leep-refused", "admission".into());
        set("retry-after", "4".into());
    }
    if status == StatusCode::UNPROCESSABLE_ENTITY {
        let error = "changeset needs review: path a.txt needs approval from any reviewer";
        *r.body_mut() = json!({ "error": error, "code": "needs_review" })
            .to_string()
            .into();
        r.headers_mut().remove("content-length");
    }
    if status == StatusCode::CONFLICT {
        *r.body_mut() = json!({ "error": FORWARD_FAILED, "code": "forward_failed", "retry": true })
            .to_string()
            .into();
        r.headers_mut().remove("content-length");
    }
    r
}

/// What a server says that gave up on the one coordinating the ref (ADR
/// 0056), which may have had the land by then.
const FORWARD_FAILED: &str =
    "land onto \"main\" could not reach the server coordinating that ref; retry";

/// `resp` with its JSON body changed by `f`.
async fn changed(resp: Response, f: impl FnOnce(Value) -> Value) -> Response {
    let (mut parts, body) = resp.into_parts();
    let bytes = axum::body::to_bytes(body, 1 << 20).await.unwrap();
    let v = f(serde_json::from_slice(&bytes).unwrap());
    parts.headers.remove("content-length");
    Response::from_parts(parts, v.to_string().into())
}

async fn between(State(net): State<NetRef>, req: Request, next: Next) -> Response {
    let path = req.uri().path().to_string();
    let submit = path == "/v1/submit";
    let (door, busy, no_log, no_upload, claimed, gate) = {
        let n = net.lock().unwrap();
        (
            n.door,
            n.busy,
            n.no_log,
            n.no_upload,
            n.claimed,
            n.gate.clone(),
        )
    };
    let way = {
        let mut n = net.lock().unwrap();
        if n.down {
            return gateway();
        }
        if req.method() != axum::http::Method::GET {
            let short = path.split('/').take(4).collect::<Vec<_>>().join("/");
            n.seen.push(match req.method().as_str() {
                "PUT" => "PUT blob".into(),
                _ => short,
            });
        }
        n.log_pages += usize::from(path.starts_with("/v1/reflog"));
        if n.shut.is_some_and(|p| p == path) {
            return refused_at_the_door(StatusCode::SERVICE_UNAVAILABLE);
        }
        n.down = submit && n.way == Way::LostWithAll;
        n.way
    };
    if no_log && path.starts_with("/v1/reflog") || no_upload && path.starts_with("/v1/blobs") {
        return gateway();
    }
    let read = req.method() == axum::http::Method::GET;
    if busy.is_some_and(|p| read && path.starts_with(p)) {
        return refused_at_the_door(StatusCode::SERVICE_UNAVAILABLE);
    }
    if let Some(status) = door.filter(|_| path == "/v1/land") {
        return refused_at_the_door(status);
    }
    let land_lost = net.lock().unwrap().land_lost;
    if let Some(status) = land_lost.filter(|_| path == "/v1/land") {
        next.run(req).await;
        return (status, "<html>gateway</html>").into_response();
    }
    if net.lock().unwrap().lacks_blobs {
        if path == "/v1/ready" {
            return changed(next.run(req).await, |mut v| {
                v["features"] = json!([]);
                v
            })
            .await;
        }
        if path == "/v1/blobs/missing" {
            let body = axum::body::to_bytes(req.into_body(), 1 << 20).await;
            let asked: Value = serde_json::from_slice(&body.unwrap()).unwrap();
            return Json(json!({ "missing": asked["hashes"] })).into_response();
        }
    }
    if let Some(p) = claimed.filter(|_| path == "/v1/changesets") {
        return changed(next.run(req).await, |mut v| {
            v["notices"] = json!([{ "level": "claimed", "session": 99, "principal": "zed",
                "untrusted": { "title": "other work", "path": p, "other_path": p } }]);
            v
        })
        .await;
    }
    match way {
        Way::Late if submit => {
            tokio::spawn(async move {
                // Read now, as a server that has the request has.
                let (parts, body) = req.into_parts();
                let body = axum::body::to_bytes(body, 1 << 20).await.unwrap();
                gate.notified().await;
                next.run(Request::from_parts(parts, body.into())).await;
                net.lock().unwrap().late += 1;
            });
            gateway()
        }
        Way::LandFailed(status, code) if submit => {
            let done = settled(&net, next.run(req).await).await;
            let mut r = changed(done, |mut v| {
                v.as_object_mut().unwrap().remove("land");
                json!({ "error": "the land failed", "code": code, "retry": true, "submitted": v })
            })
            .await;
            *r.status_mut() = status;
            r
        }
        Way::LandDropped if submit => {
            let done = settled(&net, next.run(req).await).await;
            changed(done, |mut v| {
                v.as_object_mut().unwrap().remove("land");
                v
            })
            .await
        }
        Way::Refused(s) if submit => (s, "not here").into_response(),
        Way::TooLarge if submit => refused_at_the_door(StatusCode::PAYLOAD_TOO_LARGE),
        Way::LostToOlder if submit => {
            settled(&net, next.run(req).await).await;
            refused_at_the_door(StatusCode::NOT_FOUND)
        }
        Way::LostBehind(s) if submit => {
            settled(&net, next.run(req).await).await;
            (s, "not here").into_response()
        }
        Way::AnswerLost | Way::LostWithAll if submit => {
            settled(&net, next.run(req).await).await;
            gateway()
        }
        _ => next.run(req).await,
    }
}

/// A server with one file on `main`, behind a [`Net`], and its tools.
fn rig() -> (Server, Shared) {
    let (s, net, _) = rig_at();
    (s, net)
}

/// [`rig`], with the server's address.
fn rig_at() -> (Server, Shared, String) {
    rig_on(common::repo())
}

fn rig_on(repo: leep_derive::Repo) -> (Server, Shared, String) {
    let net = Arc::new(Mutex::new(Net {
        way: Way::Clear,
        down: false,
        door: None,
        no_log: false,
        no_upload: false,
        busy: None,
        shut: None,
        land_lost: None,
        lacks_blobs: false,
        log_pages: 0,
        claimed: None,
        gate: Arc::default(),
        late: 0,
        seen: vec![],
        faults: vec![],
    }));
    let app = leep_server::router(repo).layer(from_fn_with_state(net.clone(), between));
    let url = serve(app);
    let s = Server::new(config(&url));
    landed(&s, &commit(&s, "first", "a.txt", "one\n", json!({})));
    net.lock().unwrap().seen.clear();
    (s, Shared(net), url)
}

/// An answer that says nothing of a land sent before it, and does not
/// claim to.
#[track_caller]
fn unsure(r: &Value, what: &str) -> String {
    assert_eq!(r["isError"], true, "{what}: {r}");
    let t = text(r);
    assert!(t.contains("may have applied"), "{what}: {t}");
    for wrong in ["Nothing was", "same arguments", "othing was done"] {
        assert!(!t.contains(wrong), "{what}: {t}");
    }
    t
}

fn commit(s: &Server, message: &str, path: &str, content: &str, more: Value) -> Value {
    let mut args = json!({
        "message": message,
        "changes": [{ "path": path, "content": content }],
    });
    for (k, v) in more.as_object().unwrap() {
        args[k] = v.clone();
    }
    call(s, "leep_commit_and_land", args)
}

/// The answer of a call that landed, which is now the head of `main`.
#[track_caller]
fn landed(s: &Server, r: &Value) -> Value {
    assert_eq!(r["isError"], false, "{}", text(r));
    let v = r["structuredContent"].clone();
    assert_eq!(v["status"], "landed", "{v}");
    let refs = call(s, "leep_refs", json!({}));
    assert_eq!(refs["structuredContent"]["refs"]["main"], v["landed"]);
    v
}

#[track_caller]
fn wait_until(what: &str, done: impl Fn() -> bool) {
    let start = std::time::Instant::now();
    while !done() {
        assert!(start.elapsed().as_secs() < 60, "not yet: {what}");
        std::thread::sleep(std::time::Duration::from_millis(5));
    }
}

fn moves(s: &Server) -> usize {
    let r = call(s, "leep_reflog", json!({ "ref": "main" }));
    let v = &r["structuredContent"];
    v["entries"]
        .as_array()
        .unwrap_or_else(|| panic!("{r}"))
        .len()
}

/// The changeset a failed call says to finish.
#[track_caller]
fn named(t: &str) -> &str {
    t.split("with changeset: \"")
        .nth(1)
        .and_then(|t| t.split('"').next())
        .unwrap_or_else(|| panic!("{t}"))
}

const SEPARATE: [&str; 4] = [
    "/v1/blobs/missing",
    "PUT blob",
    "/v1/changesets",
    "/v1/land",
];

#[test]
fn a_small_change_is_one_write() {
    let (s, net) = rig();
    landed(&s, &commit(&s, "second", "b.txt", "two\n", json!({})));
    assert_eq!(net.lock().unwrap().seen, ["/v1/submit"]);
    assert_eq!(moves(&s), 2);

    // A large one goes the old way.
    net.lock().unwrap().seen.clear();
    let big = "x".repeat(300 * 1024);
    landed(&s, &commit(&s, "big", "big.txt", &big, json!({})));
    assert_eq!(net.lock().unwrap().seen, SEPARATE);
}

#[test]
fn a_conflict_reports_as_ever_and_a_missing_ref_lands_nothing() {
    let (s, net) = rig();
    let log = call(&s, "leep_log", json!({}));
    let base = log["structuredContent"]["entries"][0]["id"].clone();
    landed(
        &s,
        &commit(&s, "theirs", "a.txt", "two\n", json!({ "base": base })),
    );
    let r = commit(&s, "mine", "a.txt", "three\n", json!({ "base": base }));
    assert_eq!(r["structuredContent"]["status"], "conflict", "{r}");
    let r = commit(&s, "m", "b.txt", "b\n", json!({ "target_ref": "nope" }));
    assert_eq!(r["isError"], true);
    assert!(
        text(&r).contains("nothing was stored or landed: ref `nope` does not exist"),
        "{}",
        text(&r)
    );
    assert!(!net.lock().unwrap().seen.contains(&"/v1/changesets".into()));
    // Given a base, a missing ref still lands nothing, and stores nothing apart.
    let r = commit(
        &s,
        "m",
        "b.txt",
        "b\n",
        json!({ "target_ref": "nope", "base": "main" }),
    );
    assert_eq!(r["isError"], true);
    assert!(text(&r).contains("does not exist and nothing was landed"));
    assert!(!net.lock().unwrap().seen.contains(&"/v1/changesets".into()));
    // Asked to, it creates the ref.
    let more = json!({ "target_ref": "nope", "create_ref": true, "base": "main" });
    let r = commit(&s, "m", "b.txt", "b\n", more);
    assert_eq!(r["structuredContent"]["status"], "landed", "{r}");
}

#[test]
fn a_refused_path_falls_back_to_the_separate_requests() {
    for status in [404, 405, 413, 403, 502] {
        let (s, net) = rig();
        {
            let mut n = net.lock().unwrap();
            n.way = Way::Refused(StatusCode::from_u16(status).unwrap());
            n.seen.clear();
        }
        landed(&s, &commit(&s, "x", "f.txt", "f\n", json!({})));
        let seen = net.lock().unwrap().seen.clone();
        assert_eq!(seen[0], "/v1/submit", "{status}");
        assert_eq!(seen[1..], SEPARATE, "{status}");
        assert_eq!(moves(&s), 2, "{status}");
    }
}

/// A gateway can answer 404, 405 or 413 after the server had the submit, or
/// send it on to an older server that has no such route: the land is looked
/// for before a notice stops the call, and lands once.
#[test]
fn a_404_after_the_land_does_not_say_nothing_landed() {
    let behind = |status: u16| Way::LostBehind(StatusCode::from_u16(status).unwrap());
    for way in [behind(404), behind(405), behind(413), Way::LostToOlder] {
        let (s, net) = rig();
        {
            let mut n = net.lock().unwrap();
            (n.way, n.claimed) = (way, Some("c.txt"));
        }
        let r = commit(&s, "x", "c.txt", "c\n", json!({}));
        assert!(!text(&r).contains("Nothing was"), "{way:?}: {r}");
        landed(&s, &r);
        assert_eq!(moves(&s), 2, "{way:?}: landed once");
    }
}

/// While submit is left alone, the land of its own request can get the same
/// answer after it landed: it is not told as a land that did not happen, a
/// notice does not hide it, and the call that finishes it lands nothing more.
#[test]
fn a_gateways_answer_to_a_land_does_not_say_nothing_landed() {
    for status in [404, 405, 413, 403, 401] {
        let status = StatusCode::from_u16(status).unwrap();
        let (s, net) = rig();
        {
            let mut n = net.lock().unwrap();
            n.way = Way::Refused(StatusCode::NOT_FOUND);
            n.no_log = true;
        }
        landed(&s, &commit(&s, "x", "b.txt", "b\n", json!({})));
        net.lock().unwrap().land_lost = Some(status);
        let r = commit(&s, "x", "c.txt", "c\n", json!({}));
        let t = unsure(&r, status.as_str());
        assert!(t.contains(status.as_str()), "{t}");
        assert!(t.contains("something in front of"), "{status}: {t}");
        {
            let mut n = net.lock().unwrap();
            (n.land_lost, n.no_log) = (None, false);
        }
        assert_eq!(moves(&s), 3, "{status}: it did land");
        let finish = json!({ "changeset": named(&t) });
        landed(&s, &call(&s, "leep_commit_and_land", finish));
        assert_eq!(moves(&s), 3, "{status}: landed once");
    }
}

/// A path refused in front of the server, the way to turn submits off at a
/// balancer (ADR 0150), costs one call: the next ones do not try it, and
/// read no log for it.
#[test]
fn a_path_refused_in_front_is_not_tried_on_every_call() {
    for status in [404, 405] {
        let (s, net) = rig();
        net.lock().unwrap().way = Way::Refused(StatusCode::from_u16(status).unwrap());
        landed(&s, &commit(&s, "x", "b.txt", "b\n", json!({})));
        for i in 0..3 {
            {
                let mut n = net.lock().unwrap();
                n.seen.clear();
                n.log_pages = 0;
            }
            let path = format!("f{i}.txt");
            landed(&s, &commit(&s, "x", &path, &path, json!({})));
            let n = net.lock().unwrap();
            assert_eq!(n.seen, SEPARATE, "{status}");
            assert_eq!(n.log_pages, 0, "{status}");
        }
    }
}

/// The answer is lost after the land: the same land id finds it, whether
/// the call finishes it itself or a later one does.
#[test]
fn a_lost_answer_does_not_land_twice() {
    let (s, net) = rig();
    for (i, more) in [json!({}), json!({ "request_id": "r-1" })]
        .into_iter()
        .enumerate()
    {
        net.lock().unwrap().way = Way::AnswerLost;
        let path = format!("f{i}.txt");
        landed(&s, &commit(&s, "x", &path, "x\n", more));
        assert_eq!(moves(&s), i + 2);
    }

    net.lock().unwrap().way = Way::LostWithAll;
    let r = commit(&s, "y", "y.txt", "y\n", json!({}));
    assert_eq!(r["isError"], true);
    let t = text(&r);
    assert!(t.contains("may have applied"), "{t}");
    let id = named(&t);
    {
        let mut n = net.lock().unwrap();
        n.way = Way::Clear;
        n.down = false;
    }
    let r = call(&s, "leep_commit_and_land", json!({ "changeset": id }));
    landed(&s, &r);
    assert_eq!(moves(&s), 4, "landed once");
}

const DOOR: [StatusCode; 4] = [
    StatusCode::TOO_MANY_REQUESTS,
    StatusCode::UNAUTHORIZED,
    StatusCode::FORBIDDEN,
    StatusCode::SERVICE_UNAVAILABLE,
];

/// The submit landed, but its answer was lost, left the land out or said
/// that the land failed, and the land sent after it is refused before the server looks at it. The
/// ref's log answers the call when it can be read. When it cannot, the call
/// never says that nothing was done: that would have the agent make the
/// change again and land it twice.
#[test]
fn a_refused_land_after_a_lost_one_says_it_may_have_applied() {
    let failed = [
        (StatusCode::INTERNAL_SERVER_ERROR, "internal"),
        // A forward that was given up on may have arrived, and a lost race
        // speaks for its own attempt only.
        (StatusCode::CONFLICT, "forward_failed"),
        (StatusCode::CONFLICT, "cas_lost"),
    ];
    let ways = failed.map(|(status, code)| Way::LandFailed(status, code));
    for way in [Way::AnswerLost, Way::LandDropped].into_iter().chain(ways) {
        // The log's first page holds what one way lands.
        let (s, net) = rig();
        let mut lands = 1;
        for door in DOOR {
            let what = format!("{way:?} {door}");
            let set = |way, no_log, door| {
                let mut n = net.lock().unwrap();
                (n.way, n.no_log, n.door) = (way, no_log, door);
                n.seen.clear();
            };
            // Found in the log: answered for what it is, without a land.
            set(way, false, Some(door));
            let r = commit(&s, "x", &format!("{lands}.txt"), "x\n", json!({}));
            landed(&s, &r);
            lands += 1;
            assert_eq!(moves(&s), lands, "{what}");
            let seen = net.lock().unwrap().seen.clone();
            assert!(!seen.contains(&"/v1/land".into()), "{what}: {seen:?}");

            set(way, true, Some(door));
            let r = commit(&s, "x", &format!("{lands}.txt"), "x\n", json!({}));
            lands += 1;
            let t = unsure(&r, &what);
            if door == StatusCode::SERVICE_UNAVAILABLE {
                assert!(t.contains("retry_after: 4"), "{t}");
            }
            // Finished as it says, and refused again: still not known.
            let finish = json!({ "changeset": named(&t) });
            unsure(&call(&s, "leep_commit_and_land", finish), &what);
            // Finished as it says, it is on the ref once.
            set(Way::Clear, false, None);
            let r = call(
                &s,
                "leep_commit_and_land",
                json!({ "changeset": named(&t) }),
            );
            landed(&s, &r);
            assert_eq!(moves(&s), lands, "{what}: landed once");
        }
    }
    // With nothing sent before, a refusal is still only a refusal.
    let (s, net) = rig();
    {
        let mut n = net.lock().unwrap();
        (n.way, n.door) = (Way::TooLarge, Some(DOOR[3]));
    }
    let t = text(&commit(&s, "x", "last.txt", "x\n", json!({})));
    assert!(t.contains("Nothing was done"), "{t}");
}

/// A land of its own request that ends in `forward_failed` may have been
/// done by the server that never answered.
#[test]
fn a_forward_that_was_given_up_on_may_have_applied() {
    let (s, net) = rig();
    {
        let mut n = net.lock().unwrap();
        (n.way, n.door) = (Way::TooLarge, Some(StatusCode::CONFLICT));
    }
    let t = unsure(&commit(&s, "x", "b.txt", "b\n", json!({})), "409");
    // The next refusal says nothing of that one either.
    net.lock().unwrap().door = Some(StatusCode::SERVICE_UNAVAILABLE);
    let finish = json!({ "changeset": named(&t) });
    unsure(&call(&s, "leep_commit_and_land", finish.clone()), "503");
    // A server that wants a review first has not landed it so far.
    net.lock().unwrap().door = Some(StatusCode::UNPROCESSABLE_ENTITY);
    let r = call(&s, "leep_commit_and_land", finish.clone());
    let t = text(&r);
    assert!(t.contains("Nothing has landed yet, though"), "{t}");
    assert!(t.contains("needs a review before it can land"), "{t}");
    net.lock().unwrap().door = None;
    landed(&s, &call(&s, "leep_commit_and_land", finish));
    assert_eq!(moves(&s), 2);
}

/// The answer to a submit is lost and nothing can be stored after it. The
/// same request is made again and a new notice stops it: whether the server
/// has the first submit's changeset by then or not, the stop says that the
/// first may still land, and the work lands once.
#[test]
fn a_repeat_after_a_lost_submit_and_a_failed_upload_does_not_say_nothing_landed() {
    let more = json!({ "request_id": "r-9" });
    let calls = |s: &Server| commit(s, "x", "c.txt", "c\n", more.clone());

    // Still on its way: nothing is stored yet.
    let (s, net) = rig();
    let gate = net.lock().unwrap().gate.clone();
    {
        let mut n = net.lock().unwrap();
        (n.way, n.no_upload) = (Way::Late, true);
    }
    let t = unsure(&calls(&s), "no upload");
    assert!(!t.contains("nothing landed"), "{t}");
    assert!(t.contains("nothing has landed yet"), "{t}");
    let first = named(&t).to_string();
    {
        let mut n = net.lock().unwrap();
        (n.way, n.no_upload) = (Way::TooLarge, false);
        n.claimed = Some("c.txt");
    }
    let r = calls(&s);
    let v = &r["structuredContent"];
    assert_eq!(v["status"], "stopped", "{r}");
    assert_eq!(v["may_have_landed"], true, "{v}");
    let t = text(&r);
    assert!(!t.contains("NOT LANDED"), "{t}");
    assert!(t.contains(&first), "names the one that was sent: {t}");
    gate.notify_one();
    wait_until("the held submit lands", || moves(&s) == 2);
    let v = landed(&s, &calls(&s));
    assert_eq!(v["changeset"], first.as_str());
    assert_eq!(moves(&s), 2, "landed once");

    // Stored and landed: the repeat finds it.
    let (s, net) = rig();
    {
        let mut n = net.lock().unwrap();
        (n.way, n.no_upload) = (Way::AnswerLost, true);
    }
    let first = named(&unsure(&calls(&s), "no upload")).to_string();
    {
        let mut n = net.lock().unwrap();
        (n.way, n.no_upload) = (Way::TooLarge, false);
        n.claimed = Some("c.txt");
    }
    let v = landed(&s, &calls(&s));
    assert_eq!(v["changeset"], first.as_str(), "no second changeset");
    assert!(!net.lock().unwrap().seen[1..].contains(&"/v1/changesets".into()));
    assert_eq!(moves(&s), 2);
}

/// Told to finish a land by its changeset, the call goes on under the land
/// id of the request that made it, on the ref it was for.
#[test]
fn finishing_by_changeset_keeps_the_requests_land() {
    let (s, net) = rig();
    let more =
        json!({ "request_id": "r-3", "target_ref": "work", "create_ref": true, "base": "main" });
    {
        let mut n = net.lock().unwrap();
        (n.way, n.no_log) = (Way::AnswerLost, true);
        n.door = Some(StatusCode::TOO_MANY_REQUESTS);
    }
    let t = unsure(&commit(&s, "x", "b.txt", "b\n", more), "429");
    let finish = json!({ "changeset": named(&t) });
    let r = call(&s, "leep_commit_and_land", finish.clone());
    let t = unsure(&r, "429 again");
    assert!(t.contains("request_id if it gave one"), "it gave none: {t}");
    {
        let mut n = net.lock().unwrap();
        (n.way, n.no_log, n.door) = (Way::Clear, false, None);
    }
    let r = call(&s, "leep_commit_and_land", finish);
    assert_eq!(r["structuredContent"]["status"], "landed", "{r}");
    assert_eq!(r["structuredContent"]["target_ref"], "work", "{r}");
    assert_eq!(moves(&s), 1, "main is as it was");
}

/// A request whose land got no answer is sent again with other changes and
/// fails as well. The way on lands those, or says that the earlier ones
/// landed: it never names the earlier changeset as the one to finish.
#[test]
fn a_repeat_with_other_changes_is_not_told_to_finish_the_earlier_ones() {
    let more = json!({ "request_id": "r-8" });
    let calls = |s: &Server, body: &str| commit(s, "x", "a.txt", body, more.clone());
    for (busy, way) in [
        // The ref the change is made from cannot be read.
        (Some("/v1/refs"), Way::Clear),
        // The submit is lost on its way, and the upload after it fails.
        (None, Way::Late),
    ] {
        let (s, net) = rig();
        {
            let mut n = net.lock().unwrap();
            // Stored, and its land given up on: it is not done.
            n.way = Way::TooLarge;
            n.door = Some(StatusCode::CONFLICT);
        }
        let first = named(&unsure(&calls(&s, "v1\n"), "v1")).to_string();
        {
            let mut n = net.lock().unwrap();
            (n.door, n.way, n.busy) = (None, way, busy);
            n.no_upload = busy.is_none();
        }
        let t = unsure(&calls(&s, "v2\n"), "v2");
        assert!(!t.contains(&first), "{way:?}: names v1: {t}");
        assert!(t.contains("same request_id"), "{way:?}: {t}");
        assert!(t.contains("Repeat this same call"), "{way:?}: {t}");
        {
            let mut n = net.lock().unwrap();
            (n.way, n.busy, n.no_upload) = (Way::Clear, None, false);
        }
        landed(&s, &calls(&s, "v2\n"));
        let r = call(&s, "leep_read_file", json!({ "path": "a.txt" }));
        assert!(text(&r).contains("v2"), "{way:?}: {r}");
        assert_eq!(moves(&s), 2, "{way:?}");
    }

    // The earlier ones did land, and the land that asks for them is refused.
    let (s, net, url) = rig_at();
    let v1 = landed(&s, &calls(&s, "v1\n"));
    let first = v1["changeset"].as_str().unwrap();
    net.lock().unwrap().door = Some(StatusCode::SERVICE_UNAVAILABLE);
    let other = Server::new(config(&url));
    let t = unsure(&calls(&other, "v2\n"), "landed");
    assert!(!t.contains(&format!("changeset: \"{first}")), "{t}");
    assert!(t.contains("Repeat this same call"), "{t}");
    net.lock().unwrap().door = None;
    let r = calls(&other, "v2\n");
    let v = &r["structuredContent"];
    assert_eq!(v["status"], "already_landed", "{r}");
    assert_eq!(v["differing_paths"], json!(["a.txt"]), "{r}");
}

/// The advice names the ref too, so that it lands there from a process that
/// remembers nothing of the call.
#[test]
fn the_way_on_names_the_ref_and_outlives_a_restart() {
    for no_upload in [false, true] {
        let (s, net, url) = rig_at();
        let on_work = json!({ "target_ref": "work", "create_ref": true, "base": "main" });
        let r = commit(&s, "new ref", "w.txt", "w\n", on_work.clone());
        assert_eq!(r["structuredContent"]["status"], "landed", "{r}");
        {
            let mut n = net.lock().unwrap();
            (n.way, n.no_upload) = (Way::AnswerLost, no_upload);
            // The log would tell that it landed.
            (n.no_log, n.door) = (true, Some(StatusCode::TOO_MANY_REQUESTS));
        }
        let t = unsure(&commit(&s, "x", "b.txt", "b\n", on_work), "work");
        {
            let mut n = net.lock().unwrap();
            (n.way, n.no_upload) = (Way::Clear, false);
            (n.no_log, n.door) = (false, None);
        }
        let target = t.split("target_ref: \"").nth(1).unwrap_or_else(|| {
            panic!("names no ref: {t}");
        });
        let r = call(
            &Server::new(config(&url)),
            "leep_commit_and_land",
            json!({ "changeset": named(&t), "target_ref": target.split('"').next() }),
        );
        let v = &r["structuredContent"];
        assert_eq!(v["status"], "landed", "{r}");
        assert_eq!(v["target_ref"], "work", "{r}");
        assert_eq!(moves(&s), 1, "main is as it was");
        let r = call(&s, "leep_reflog", json!({ "ref": "work" }));
        let entries = r["structuredContent"]["entries"].as_array().unwrap();
        assert_eq!(entries.len(), 2, "landed once: {r}");
    }
}

/// The land of a resolution was given up on, and a notice stops the same
/// call made again: that land may still come.
#[test]
fn a_resolution_stopped_after_an_unanswered_land_says_it_may_still_land() {
    let (s, net) = rig();
    let log = call(&s, "leep_log", json!({}));
    let base = log["structuredContent"]["entries"][0]["id"].clone();
    let at = json!({ "base": base });
    landed(&s, &commit(&s, "theirs", "a.txt", "two\n", at.clone()));
    let r = commit(&s, "mine", "a.txt", "three\n", at);
    let args = json!({
        "conflict_id": r["structuredContent"]["conflict_id"],
        "resolutions": [{ "path": "a.txt", "content": "two\nthree\n" }],
    });
    let resolve = || call(&s, "leep_resolve_and_land", args.clone());
    net.lock().unwrap().door = Some(StatusCode::CONFLICT);
    unsure(&resolve(), "409");
    net.lock().unwrap().claimed = Some("a.txt");
    let r = resolve();
    let v = &r["structuredContent"];
    assert_eq!(v["status"], "stopped", "{r}");
    assert_eq!(v["may_have_landed"], true, "{v}");
    assert!(!text(&r).contains("othing was landed"), "{r}");
}

/// The same request again after its land got no answer, refused wherever the
/// call gets to: none of it says that nothing was done.
#[test]
fn a_repeat_refused_before_its_land_says_what_the_first_may_have_done() {
    let calls = |s: &Server| commit(s, "x", "a.txt", "b\n", json!({ "request_id": "r-7" }));
    // At a read of the first one's changeset, then of the ref and the file
    // the change is made from, once that changeset is not found.
    for busy in ["/v1/changesets", "/v1/refs", "/v1/files", "land"] {
        let (s, net) = rig();
        let gate = net.lock().unwrap().gate.clone();
        {
            let mut n = net.lock().unwrap();
            (n.way, n.no_upload) = (Way::Late, true);
        }
        unsure(&calls(&s), busy);
        {
            let mut n = net.lock().unwrap();
            n.no_upload = false;
            n.seen.clear();
            if busy == "land" {
                // The submit's own answer refuses the land.
                n.way = Way::LandFailed(StatusCode::FORBIDDEN, "forbidden");
            } else {
                (n.way, n.busy) = (Way::Clear, Some(busy));
            }
        }
        let t = unsure(&calls(&s), busy);
        assert!(
            t.contains("Repeat this same call with the same request_id if it gave one"),
            "{t}"
        );
        if busy != "land" {
            // Whether the first one's changes are these is not known yet.
            assert!(!t.contains("changeset: "), "{busy}: {t}");
            assert!(net.lock().unwrap().seen.is_empty(), "{busy}: refused first");
        }
        {
            let mut n = net.lock().unwrap();
            (n.way, n.busy) = (Way::Clear, None);
        }
        landed(&s, &calls(&s));
        // The first submit comes at last, and lands nothing more.
        gate.notify_one();
        wait_until("the held submit is answered", || {
            net.lock().unwrap().late == 1
        });
        assert_eq!(moves(&s), 2, "{busy}: landed once");
    }
}

/// The request landed from another process, and the changesets cannot be
/// read to compare them: it is said to have landed.
#[test]
fn an_earlier_land_that_cannot_be_compared_is_still_told() {
    let (s, net, url) = rig_at();
    let more = json!({ "request_id": "r-6" });
    let v = landed(&s, &commit(&s, "x", "b.txt", "b\n", more.clone()));
    net.lock().unwrap().busy = Some("/v1/changesets");
    let other = Server::new(config(&url));
    let r = commit(&other, "y", "b.txt", "b\n", more.clone());
    assert_eq!(r["isError"], true, "{r}");
    let t = text(&r);
    assert!(t.contains("had already landed changeset"), "{t}");
    assert!(t.contains(v["landed"].as_str().unwrap()), "{t}");
    assert!(!t.contains("Nothing was done"), "{t}");
    net.lock().unwrap().busy = None;
    landed(&other, &commit(&other, "y", "b.txt", "b\n", more));
    assert_eq!(moves(&s), 2);
}

/// Another process landed the request, the server says so, and the land
/// that asks for its result is refused: something did land.
#[test]
fn a_refusal_after_the_server_named_an_earlier_land_does_not_say_nothing_was_done() {
    let (s, net, url) = rig_at();
    let more = json!({ "request_id": "r-5" });
    landed(&s, &commit(&s, "x", "b.txt", "b\n", more.clone()));
    net.lock().unwrap().door = Some(StatusCode::SERVICE_UNAVAILABLE);
    let other = Server::new(config(&url));
    unsure(&commit(&other, "y", "b.txt", "other\n", more), "reused");
}

/// The gateway gave up on a submit the server still works on, and a notice
/// stops the call that goes on with it. The first land may still come, so
/// the stop does not say that nothing landed; once it has come, calling
/// again finds it and lands nothing more.
#[test]
fn a_stop_after_a_lost_submit_says_it_may_still_land() {
    let (s, net) = rig();
    let gate = net.lock().unwrap().gate.clone();
    for (i, id) in [None, Some("r-7")].into_iter().enumerate() {
        {
            let mut n = net.lock().unwrap();
            (n.way, n.claimed) = (Way::Late, Some("c.txt"));
        }
        let more = id.map_or(json!({}), |r| json!({ "request_id": r }));
        let text_of = format!("{i}\n");
        let r = commit(&s, "x", "c.txt", &text_of, more.clone());
        let v = &r["structuredContent"];
        assert_eq!(v["status"], "stopped", "{r}");
        assert_eq!(v["may_have_landed"], true, "{v}");
        assert_eq!(v["landed"], Value::Null, "{v}");
        let t = text(&r);
        assert!(t.contains("MAY STILL LAND"), "{t}");
        assert!(!t.contains("NOT LANDED"), "{t}");
        assert!(!t.contains("unchanged"), "{t}");
        // Asked again when the log cannot be read: it may be there by now.
        net.lock().unwrap().no_log = true;
        let t = text(&commit(&s, "x", "c.txt", &text_of, more.clone()));
        assert!(t.contains("could not be read"), "{t}");
        assert!(!t.contains("does not show it"), "{t}");
        net.lock().unwrap().no_log = false;
        // Asked again before it came: the same.
        let again = commit(&s, "x", "c.txt", &text_of, more.clone());
        assert!(text(&again).contains("MAY STILL LAND"), "{again}");

        gate.notify_one();
        wait_until("the held submit lands", || moves(&s) == i + 2);
        // Without `force`, by the request or by the changeset it named: the
        // notice cannot stop what has landed.
        let id = &again["structuredContent"]["changeset"];
        let r = match i {
            0 => call(&s, "leep_commit_and_land", json!({ "changeset": id })),
            _ => commit(&s, "x", "c.txt", &text_of, more),
        };
        let v = landed(&s, &r);
        assert_eq!(&v["changeset"], id);
        assert_eq!(moves(&s), i + 2, "landed once");
    }
}

/// After a restart the tools remember nothing, but a request's land id is
/// the same: a notice does not stop a repeat whose first try landed, and
/// the stop of another never says that it did not land unread.
#[test]
fn a_stop_after_a_restart_looks_for_the_request_in_the_log() {
    let (s, net, url) = rig_at();
    let r9 = json!({ "request_id": "r-9" });
    let first = landed(&s, &commit(&s, "x", "c.txt", "c\n", r9.clone()));
    let s = Server::new(config(&url));
    {
        let mut n = net.lock().unwrap();
        (n.way, n.claimed) = (Way::TooLarge, Some("c.txt"));
    }
    let v = landed(&s, &commit(&s, "x", "c.txt", "c\n", r9.clone()));
    assert_eq!(v["changeset"], first["changeset"], "{v}");
    // Other changes under it: that is told, not a stop.
    let s = Server::new(config(&url));
    let r = commit(&s, "x", "c.txt", "other\n", r9.clone());
    let v = &r["structuredContent"];
    assert_eq!(v["status"], "already_landed", "{r}");
    assert_eq!(v["differing_paths"], json!(["c.txt"]), "{r}");
    assert_eq!(moves(&s), 2, "landed once");

    // A request that did not land is stopped as ever.
    let r = commit(&s, "y", "c.txt", "y\n", json!({ "request_id": "r-10" }));
    assert_eq!(r["structuredContent"]["landed"], false, "{r}");
    assert!(text(&r).contains("Nothing was landed: main is unchanged"));
    // One whose log cannot be read: neither is said.
    net.lock().unwrap().no_log = true;
    let s = Server::new(config(&url));
    let r = commit(&s, "x", "c.txt", "c\n", r9);
    let v = &r["structuredContent"];
    assert_eq!(v["status"], "stopped", "{r}");
    assert_eq!(v["may_have_landed"], true, "{r}");
    let t = text(&r);
    assert!(t.contains("is not known"), "{t}");
    assert!(t.contains("leep_log, rev \"main\", fresh: true"), "{t}");
    for wrong in ["unchanged", "NOT LANDED", "The land of changeset"] {
        assert!(!t.contains(wrong), "{wrong}: {t}");
    }
}

/// Move `main` of `repo` back and forth `n` times, ending where it is.
fn churn(repo: &leep_derive::Repo, n: usize) {
    let rt = tokio::runtime::Runtime::new().unwrap();
    rt.block_on(async {
        let head = repo.meta().get_ref("main").await.unwrap();
        let below = repo.get_changeset(head.unwrap()).await.unwrap().parents[0];
        for i in 0..n {
            let (from, to) = match i % 2 {
                0 => (head, Some(below)),
                _ => (Some(below), head),
            };
            assert!(repo.meta().cas_ref("main", from, to).await.unwrap());
        }
    });
}

/// A land this process sent is looked for as far back as it was sent and no
/// further, however many moves that is.
#[test]
fn the_search_for_a_sent_land_goes_back_to_when_it_was_sent() {
    let repo = common::repo();
    let (s, net, url) = rig_on(repo.clone());
    let sent = |s: &Server, content: &str, request: &str| {
        {
            let mut n = net.lock().unwrap();
            (n.way, n.no_log) = (Way::AnswerLost, true);
            n.door = Some(StatusCode::TOO_MANY_REQUESTS);
        }
        unsure(
            &commit(s, "x", "c.txt", content, json!({ "request_id": request })),
            "sent",
        );
        net.lock().unwrap().no_log = false;
    };
    sent(&s, "c\n", "r-1");
    churn(&repo, 10_500);
    net.lock().unwrap().log_pages = 0;
    // No land is let through: only the log can say that it landed.
    let r = commit(&s, "x", "c.txt", "c\n", json!({ "request_id": "r-1" }));
    landed(&s, &r);
    assert_eq!(net.lock().unwrap().log_pages, 11, "all of it was read");

    // Sent now, by a clock past every move there is, and held on its way,
    // so it has not landed: one page tells. A request of its own: r-1
    // landed, and the server would refuse its land id for another changeset.
    let ahead = Server::new(config(&url)).with_clock(|| 1 << 40);
    {
        let mut n = net.lock().unwrap();
        (n.way, n.no_log) = (Way::Late, true);
    }
    let held = json!({ "request_id": "r-2" });
    unsure(
        &commit(&ahead, "x", "c.txt", "c\nahead\n", held.clone()),
        "held",
    );
    {
        let mut n = net.lock().unwrap();
        (n.no_log, n.log_pages) = (false, 0);
    }
    let r = commit(&ahead, "x", "c.txt", "c\nahead\n", held);
    unsure(&r, "not in the page");
    assert_eq!(net.lock().unwrap().log_pages, 1);
}

/// A conflict on `a.txt`, which main deleted: its `conflict_id`.
fn deleted_there(s: &Server) -> Value {
    let log = call(s, "leep_log", json!({}));
    let base = log["structuredContent"]["entries"][0]["id"].clone();
    let gone = call(
        s,
        "leep_commit_and_land",
        json!({ "message": "gone", "changes": [{ "path": "a.txt", "delete": true }] }),
    );
    landed(s, &gone);
    let r = commit(s, "mine", "a.txt", "mine\n", json!({ "base": base }));
    assert_eq!(r["structuredContent"]["status"], "conflict", "{r}");
    r["structuredContent"]["conflict_id"].clone()
}

/// A resolution that leaves everything as it is lands nothing, but one with
/// other content sent before it may have: neither "nothing was landed" nor
/// "your change is not in main" is said then, and the conflict stays until
/// the other's fate is known.
#[test]
fn a_resolution_that_changes_nothing_tells_of_an_earlier_one() {
    for lands in [false, true] {
        let (s, net) = rig();
        let conflict = deleted_there(&s);
        let resolve = |resolution: Value| {
            call(
                &s,
                "leep_resolve_and_land",
                json!({ "conflict_id": conflict, "resolutions": [resolution] }),
            )
        };
        let keep = json!({ "path": "a.txt", "content": "mine\n" });
        let drop = json!({ "path": "a.txt", "delete": true });
        {
            let mut n = net.lock().unwrap();
            n.land_lost = lands.then_some(StatusCode::BAD_GATEWAY);
            n.door = (!lands).then_some(StatusCode::CONFLICT);
        }
        unsure(&resolve(keep.clone()), "sent");
        if lands {
            let r = resolve(drop.clone());
            let v = &r["structuredContent"];
            assert_eq!(v["status"], "already_landed", "{r}");
            assert_eq!(r["isError"], true, "{r}");
            let refs = call(&s, "leep_refs", json!({}));
            assert_eq!(refs["structuredContent"]["refs"]["main"], v["landed"]);
        } else {
            let edits = [
                drop.clone(),
                json!({ "path": "z.txt", "content": "z\n" }),
                json!({ "path": "z.txt", "delete": true }),
            ];
            for resolution in edits {
                let r = resolve(resolution.clone());
                let t = text(&r);
                assert_eq!(r["isError"], true, "{t}");
                assert!(!t.contains("othing was landed"), "{resolution}: {t}");
                assert!(t.contains("was not answered"), "{resolution}: {t}");
            }
            let r = resolve(drop.clone());
            assert!(text(&r).contains("(changeset "), "{r}");
            assert!(text(&r).contains("does not show it yet"), "{r}");
            assert!(text(&r).contains("until 10 minutes after"), "{r}");
            // The log not read is no answer either.
            net.lock().unwrap().no_log = true;
            let r = resolve(drop.clone());
            assert_eq!(r["isError"], true);
            assert!(text(&r).contains("could not be read now"), "{r}");
            // Still remembered, so it can be finished as it was sent.
            {
                let mut n = net.lock().unwrap();
                (n.door, n.no_log) = (None, false);
            }
            landed(&s, &resolve(keep));
        }
        assert_eq!(moves(&s), 3, "landed once");
        // Finished here: a repeat is told where it landed.
        let r = resolve(drop);
        let t = text(&r);
        assert_eq!(r["structuredContent"]["status"], "already_landed", "{t}");
        assert!(t.contains("already resolved"), "{t}");
        assert!(!t.contains("Nothing was landed"), "{t}");
        let refs = call(&s, "leep_refs", json!({}));
        assert_eq!(
            refs["structuredContent"]["refs"]["main"],
            r["structuredContent"]["landed"]
        );
    }
    // With nothing sent before, it is as it was.
    let (s, _) = rig();
    let args = json!({
        "conflict_id": deleted_there(&s),
        "resolutions": [{ "path": "a.txt", "delete": true }],
    });
    let r = call(&s, "leep_resolve_and_land", args);
    assert_eq!(r["structuredContent"]["status"], "unchanged", "{r}");
}

/// A resolution landed and its answer was lost. Calls refused for their input
/// after that do not ask what became of it: they say so, and never that
/// nothing has landed. The right call again is told, and lands nothing more.
#[test]
fn a_bad_resolution_after_one_that_landed_does_not_say_nothing_has() {
    let (s, net) = rig();
    let conflict = deleted_there(&s);
    let resolve = |resolution: Value| {
        call(
            &s,
            "leep_resolve_and_land",
            json!({ "conflict_id": conflict, "resolutions": [resolution] }),
        )
    };
    let keep = json!({ "path": "a.txt", "content": "mine\n" });
    net.lock().unwrap().land_lost = Some(StatusCode::BAD_GATEWAY);
    unsure(&resolve(keep.clone()), "sent");
    assert_eq!(moves(&s), 3, "it landed");
    for bad in [
        json!({ "path": "z.txt", "content": "z\n" }),
        json!({ "path": "z.txt", "delete": true }),
    ] {
        let r = resolve(bad.clone());
        let t = text(&r);
        assert_eq!(r["isError"], true, "{t}");
        for wrong in ["has landed yet", "othing was landed"] {
            assert!(!t.contains(wrong), "{bad}: {t}");
        }
        assert!(t.contains("this call landed nothing"), "{bad}: {t}");
        assert!(t.contains("may have landed"), "{bad}: {t}");
    }
    net.lock().unwrap().land_lost = None;
    landed(&s, &resolve(keep));
    assert_eq!(moves(&s), 3, "landed once");
}

/// The same with a server that no longer has the merged files: the way on it
/// names keeps the ref and the land id, so following it lands nothing twice,
/// though the agent gave no `request_id`.
#[test]
fn a_change_made_again_after_a_lost_resolution_lands_once() {
    let (s, net) = rig();
    let there = json!({ "target_ref": "work", "create_ref": true, "base": "main" });
    let first = commit(&s, "first", "a.txt", "two\n", there.clone());
    let base = first["structuredContent"]["landed"].clone();
    commit(
        &s,
        "theirs",
        "a.txt",
        "theirs\n",
        json!({ "target_ref": "work" }),
    );
    let change = |a: &str, more: Value| {
        let mut args = json!({
            "message": "mine",
            "changes": [
                { "path": "a.txt", "content": a },
                { "path": "b.txt", "content": "b\n" },
            ],
        });
        args.as_object_mut()
            .unwrap()
            .extend(more.as_object().unwrap().clone());
        call(&s, "leep_commit_and_land", args)
    };
    let r = change("mine\n", json!({ "target_ref": "work", "base": base }));
    let conflict = &r["structuredContent"];
    assert_eq!(conflict["status"], "conflict", "{r}");
    let resolve = || {
        call(
            &s,
            "leep_resolve_and_land",
            json!({
                "conflict_id": conflict["conflict_id"],
                "resolutions": [{ "path": "a.txt", "content": "both\n" }],
            }),
        )
    };
    net.lock().unwrap().land_lost = Some(StatusCode::BAD_GATEWAY);
    unsure(&resolve(), "sent");
    {
        let mut n = net.lock().unwrap();
        (n.land_lost, n.lacks_blobs) = (None, true);
    }
    let r = resolve();
    let t = text(&r);
    assert!(t.contains("merged content of b.txt"), "{t}");
    assert!(t.contains("may have landed"), "{t}");
    assert!(t.contains("target_ref \"work\""), "{t}");
    let request = t
        .split("request_id \"")
        .nth(1)
        .unwrap_or_else(|| panic!("{t}"));
    let request = request.split('"').next().unwrap();
    net.lock().unwrap().lacks_blobs = false;
    let onto = &conflict["onto"];
    let again = json!({ "target_ref": "work", "request_id": request, "base": onto });
    let r = change("both\n", again);
    assert_eq!(r["structuredContent"]["status"], "landed", "{r}");
    assert_eq!(r["structuredContent"]["from_record"], true, "{r}");
    let r = call(&s, "leep_reflog", json!({ "ref": "work" }));
    let log = r["structuredContent"]["entries"].as_array().unwrap();
    assert_eq!(log.len(), 3, "landed once: {r}");
}

/// A resolution landed, its answer was lost and the tools restarted: they no
/// longer know the conflict. Where the error says to look, the change is.
#[test]
fn a_forgotten_conflict_says_where_its_landed_resolution_is_found() {
    let (s, net, url) = rig_at();
    let conflict = deleted_there(&s);
    let args = json!({
        "conflict_id": conflict,
        "resolutions": [{ "path": "a.txt", "content": "mine\n" }],
    });
    net.lock().unwrap().land_lost = Some(StatusCode::BAD_GATEWAY);
    unsure(&call(&s, "leep_resolve_and_land", args.clone()), "sent");
    let s = Server::new(config(&url));
    let r = call(&s, "leep_resolve_and_land", args);
    let t = text(&r);
    assert!(t.contains("not remembered"), "{t}");
    // Its message is in the history of the ref, not in the ref's log.
    let has = |tool: &str, args: Value| {
        let r = call(&s, tool, args);
        let entries = r["structuredContent"]["entries"].as_array().unwrap();
        entries.iter().any(|e| e["message"] == "mine")
    };
    assert!(!has("leep_reflog", json!({ "ref": "main" })));
    assert!(has("leep_log", json!({ "rev": "main", "fresh": true })));
    assert!(!t.contains("leep_reflog"), "{t}");
    assert!(t.contains("leep_log"), "{t}");
}

/// A merge whose land was given up on, called again and refused before its
/// land: the first may have merged.
#[test]
fn a_repeated_merge_refused_early_says_the_first_may_have_applied() {
    let (s, net) = rig();
    let there = json!({ "target_ref": "review/w", "create_ref": true, "base": "main" });
    let r = commit(&s, "ours", "w.txt", "w\n", there);
    assert_eq!(r["structuredContent"]["status"], "landed", "{r}");
    landed(&s, &commit(&s, "theirs", "m.txt", "m\n", json!({})));
    let merge = || call(&s, "leep_merge", json!({ "ref": "review/w" }));
    net.lock().unwrap().door = Some(StatusCode::CONFLICT);
    unsure(&merge(), "409");
    for shut in ["/v1/merge-base", "/v1/merge"] {
        net.lock().unwrap().shut = Some(shut);
        unsure(&merge(), shut);
    }
    let mut n = net.lock().unwrap();
    (n.shut, n.door) = (None, None);
    drop(n);
    let r = merge();
    assert_eq!(r["structuredContent"]["status"], "merged", "{r}");
}

/// Another client of the same server, with its own session.
fn other(url: &str) -> Server {
    let mut c = config(url);
    c.author = "bob".into();
    c.agent_session = Some("sess-bob".into());
    Server::new(c)
}

/// A call made again without request_id after its answer was lost is
/// checked as any land without base: when another client changed the file
/// since, it is refused, and the refusal says the first may have landed
/// instead of that nothing happened.
#[test]
fn a_repeat_after_a_lost_answer_is_checked_and_says_the_first_may_have_landed() {
    for between in [false, true] {
        let (s, net, url) = rig_at();
        net.lock().unwrap().way = Way::LostWithAll;
        unsure(
            &commit(&s, "mine", "a.txt", "one\nmine\n", json!({})),
            "lost",
        );
        {
            let mut n = net.lock().unwrap();
            n.way = Way::Clear;
            n.down = false;
        }
        if between {
            let b = other(&url);
            let r = commit(
                &b,
                "theirs",
                "a.txt",
                "one\nmine\ntheirs\n",
                json!({ "force": true }),
            );
            landed(&b, &r);
        }
        let r = commit(&s, "mine", "a.txt", "one\nmine\n", json!({}));
        let t = text(&r);
        if between {
            assert_eq!(r["isError"], true, "{t}");
            assert!(t.contains("may have landed"), "{t}");
            assert!(t.contains("\n- a.txt: landed by this client as"), "{t}");
            assert!(!t.contains("othing was stored"), "{t}");
            let main = call(
                &s,
                "leep_read_file",
                json!({ "path": "a.txt", "rev": "main" }),
            );
            assert_eq!(text(&main), "one\nmine\ntheirs\n");
        } else {
            // Its content is the head's: nothing of it is undone.
            assert!(!t.contains("replaces the whole file"), "{t}");
        }
    }
}

/// A land rebased by the server whose answer was lost: the repeat's answer
/// names the changeset this process made, `landed` for the same call and
/// `already_landed` for other changes under the same request, and what
/// landed counts as this client's, so an edit of it without base is not
/// refused.
#[test]
fn a_rebased_land_whose_answer_was_lost_counts_as_landed_by_its_repeat() {
    for (again, status) in [
        ("one\nmine\n", "landed"),
        ("one\nmine, again\n", "already_landed"),
    ] {
        let (s, net, url) = rig_at();
        let r = call(&s, "leep_resolve", json!({ "rev": "main" }));
        let base = r["structuredContent"]["id"].as_str().unwrap().to_string();
        let b = other(&url);
        landed(
            &b,
            &commit(&b, "bob", "b.txt", "bee\n", json!({ "force": true })),
        );
        let mine = json!({ "base": base, "request_id": "r-1" });
        net.lock().unwrap().way = Way::LostWithAll;
        unsure(
            &commit(&s, "mine", "a.txt", "one\nmine\n", mine.clone()),
            "lost",
        );
        {
            let mut n = net.lock().unwrap();
            n.way = Way::Clear;
            n.down = false;
        }
        let r = commit(&s, "mine", "a.txt", again, mine);
        let v = &r["structuredContent"];
        assert_eq!(v["status"], status, "{}", text(&r));
        assert_ne!(v["landed"], v["changeset"], "rebased: {v}");
        let r = commit(&s, "more", "a.txt", "one\nmine\nmore\n", json!({}));
        landed(&s, &r);
    }
}
