//! `leep_merge` against a real in-process `leep-server` with memory stores.

mod common;

use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};

use common::{call, config, repo, serve, text};
use leep_core::{Changeset, ChangesetId, FileChange, RepoPath};
use leep_derive::Repo;
use leep_mcp::Server;
use serde_json::{json, Value};

const REVIEW: &str = "review/test-merge";

fn data(r: &Value) -> Value {
    assert_eq!(r["isError"], false, "{}", text(r));
    r["structuredContent"].clone()
}

/// A server whose repository the test can read, and its URL.
fn start() -> (Server, Repo, String) {
    let r = repo();
    let url = serve(leep_server::router(r.clone()));
    (Server::new(config(&url)), r, url)
}

fn block<T>(f: impl std::future::Future<Output = T>) -> T {
    tokio::runtime::Runtime::new().unwrap().block_on(f)
}

fn head(r: &Repo, name: &str) -> ChangesetId {
    block(r.meta().get_ref(name)).unwrap().unwrap()
}

fn parents(r: &Repo, id: ChangesetId) -> Vec<ChangesetId> {
    block(r.get_changeset(id)).unwrap().parents
}

fn id(v: &Value) -> ChangesetId {
    v.as_str().unwrap().parse().unwrap()
}

fn land(s: &Server, target: &str, base: Option<&Value>, changes: Value) -> Value {
    let mut args = json!({
        "message": "work", "changes": changes, "target_ref": target, "create_ref": true,
    });
    if let Some(b) = base {
        args["base"] = b.clone();
    }
    data(&call(s, "leep_commit_and_land", args))
}

fn read(s: &Server, rev: &str, path: &str) -> String {
    text(&call(
        s,
        "leep_read_file",
        json!({ "rev": rev, "path": path }),
    ))
}

/// main with a.txt and b.txt; the review ref forked from it with the
/// agent's edit of a.txt; main then edits `main_path`.
fn forked(s: &Server, main_path: &str, main_body: &str) -> Value {
    let base = land(
        s,
        "main",
        None,
        json!([
            { "path": "a.txt", "content": "one\ntwo\nthree\n" },
            { "path": "b.txt", "content": "bee\n" } ]),
    )["landed"]
        .clone();
    land(
        s,
        REVIEW,
        Some(&base),
        json!([{ "path": "a.txt", "content": "one\ntwo\nthree\nmine\n" }]),
    );
    land(
        s,
        "main",
        Some(&base),
        json!([{ "path": main_path, "content": main_body }]),
    );
    base
}

#[test]
fn a_clean_merge_lands_a_merge_of_both_heads() {
    let (s, r, _) = start();
    forked(&s, "b.txt", "bee two\n");
    let (ours, theirs) = (head(&r, REVIEW), head(&r, "main"));
    let v = data(&call(&s, "leep_merge", json!({ "ref": REVIEW })));
    assert_eq!(v["status"], "merged", "{v}");
    let landed = id(&v["landed"]);
    assert_eq!(head(&r, REVIEW), landed);
    assert_eq!(parents(&r, landed), [ours, theirs]);
    assert_eq!(read(&s, REVIEW, "a.txt"), "one\ntwo\nthree\nmine\n");
    assert_eq!(read(&s, REVIEW, "b.txt"), "bee two\n");
    // Merged already: nothing more to do.
    let again = data(&call(&s, "leep_merge", json!({ "ref": REVIEW })));
    assert_eq!(again["status"], "unchanged", "{again}");
    assert_eq!(head(&r, REVIEW), landed);
}

#[test]
fn a_ref_below_from_moves_up_to_it() {
    let (s, r, _) = start();
    let base = land(
        &s,
        "main",
        None,
        json!([{ "path": "a.txt", "content": "1\n" }]),
    );
    let base = id(&base["landed"]);
    assert!(block(r.meta().cas_ref(REVIEW, None, Some(base))).unwrap());
    land(
        &s,
        "main",
        None,
        json!([{ "path": "c.txt", "content": "c\n" }]),
    );
    let v = data(&call(&s, "leep_merge", json!({ "ref": REVIEW })));
    assert_eq!(v["status"], "fast_forward", "{v}");
    assert_eq!(head(&r, REVIEW), head(&r, "main"));
}

#[test]
fn a_conflict_is_resolved_into_a_merge_of_both_heads() {
    let (s, r, url) = start();
    forked(&s, "a.txt", "one\ntwo\nthree\nmain\n");
    let (ours, theirs) = (head(&r, REVIEW), head(&r, "main"));
    let c = call(&s, "leep_merge", json!({ "ref": REVIEW }));
    assert_eq!(c["isError"], true, "{}", text(&c));
    let v = &c["structuredContent"];
    assert_eq!(v["status"], "conflict", "{v}");
    assert!(text(&c).starts_with("NOT MERGED"), "{}", text(&c));
    assert_eq!(v["conflicts"][0]["path"], "a.txt", "{v}");
    assert_eq!(head(&r, REVIEW), ours, "nothing landed");
    // A restarted MCP server forgets it; the same call reports it again.
    let fresh = Server::new(config(&url));
    let gone = call(
        &fresh,
        "leep_resolve_and_land",
        json!({ "conflict_id": v["conflict_id"], "resolutions": [
            { "path": "a.txt", "content": "x\n" } ] }),
    );
    assert_eq!(gone["isError"], true, "{}", text(&gone));
    // Its id says leep_merge reported it: that is where to go again.
    assert!(
        v["conflict_id"].as_str().unwrap().starts_with("merge-"),
        "{v}"
    );
    assert!(
        text(&gone).contains("call leep_merge again"),
        "{}",
        text(&gone)
    );
    assert!(
        !text(&gone).contains("leep_commit_and_land"),
        "{}",
        text(&gone)
    );
    let again = call(&fresh, "leep_merge", json!({ "ref": REVIEW }));
    assert_eq!(again["structuredContent"]["conflict_id"], v["conflict_id"]);
    let done = data(&call(
        &fresh,
        "leep_resolve_and_land",
        json!({ "conflict_id": v["conflict_id"], "resolutions": [
            { "path": "a.txt", "content": "one\ntwo\nthree\nmine\nmain\n" } ] }),
    ));
    assert_eq!(done["status"], "merged", "{done}");
    let repeat = data(&call(
        &fresh,
        "leep_resolve_and_land",
        json!({ "conflict_id": v["conflict_id"], "resolutions": [
            { "path": "a.txt", "content": "one\ntwo\nthree\nmine\nmain\n" } ] }),
    ));
    assert_eq!(repeat["status"], "already_landed", "{repeat}");
    assert_eq!(repeat["landed"], done["landed"], "{repeat}");
    let landed = id(&done["landed"]);
    assert_eq!(head(&r, REVIEW), landed);
    assert_eq!(parents(&r, landed), [ours, theirs]);
    assert_eq!(read(&s, REVIEW, "a.txt"), "one\ntwo\nthree\nmine\nmain\n");
    // A merge, not a copy of main's work as the agent's own.
    let cs = block(r.get_changeset(landed)).unwrap();
    assert!(!cs.extra.contains_key("leep.rebased_from"), "{cs:?}");
}

/// A changeset on `REVIEW`'s head that deletes a.txt, to move the ref with.
fn intruder(r: &Repo) -> ChangesetId {
    let h = head(r, REVIEW);
    let cs = Changeset {
        parents: vec![h],
        author: "other".into(),
        timestamp: 1_700_000_000,
        message: "another land on the review ref".into(),
        changes: [(RepoPath::new("a.txt").unwrap(), FileChange::Delete)].into(),
        extra: Default::default(),
    };
    block(r.create_changeset(cs)).unwrap()
}

/// The review ref moves after the merge was made and before it lands: the
/// land refuses to replay a merge, and the tool makes it again on the new
/// head, never flattening it.
#[test]
fn a_ref_that_moves_before_the_land_is_merged_again() {
    let r = repo();
    let armed: Arc<Mutex<Option<(ChangesetId, ChangesetId)>>> = Arc::default();
    let fired = Arc::new(AtomicBool::new(false));
    let (meta, arm, done) = (r.meta().clone(), armed.clone(), fired.clone());
    let app = leep_server::router(r.clone()).layer(axum::middleware::from_fn(
        move |req: axum::extract::Request, next: axum::middleware::Next| {
            let (meta, arm, done) = (meta.clone(), arm.clone(), done.clone());
            async move {
                let take = (req.uri().path() == "/v1/land")
                    .then(|| arm.lock().unwrap().take())
                    .flatten();
                if let Some((from, to)) = take {
                    assert!(meta.cas_ref(REVIEW, Some(from), Some(to)).await.unwrap());
                    done.store(true, Ordering::SeqCst);
                }
                next.run(req).await
            }
        },
    ));
    let s = Server::new(config(&serve(app)));
    // A clean merge, also after the intruder: main edits b.txt, the review
    // ref and the intruder only a.txt.
    forked(&s, "b.txt", "bee two\n");
    let x = intruder(&r);
    let ours = head(&r, REVIEW);
    *armed.lock().unwrap() = Some((ours, x));
    let c = call(&s, "leep_merge", json!({ "ref": REVIEW, "from": "main" }));
    assert!(fired.load(Ordering::SeqCst));
    let v = data(&c);
    assert_eq!(v["status"], "merged", "{v}");
    let landed = id(&v["landed"]);
    assert_eq!(parents(&r, landed), [x, head(&r, "main")], "{v}");
    assert!(v["note"].as_str().unwrap().contains("moved"), "{v}");
}

/// A resolution whose ref moved since the report is refused, not replayed.
#[test]
fn a_resolution_after_the_ref_moved_is_refused() {
    let (s, r, _) = start();
    forked(&s, "a.txt", "one\ntwo\nthree\nmain\n");
    let c = call(&s, "leep_merge", json!({ "ref": REVIEW }));
    let v = &c["structuredContent"];
    assert_eq!(v["status"], "conflict", "{}", text(&c));
    land(
        &s,
        REVIEW,
        None,
        json!([{ "path": "d.txt", "content": "d\n" }]),
    );
    let moved = head(&r, REVIEW);
    let out = call(
        &s,
        "leep_resolve_and_land",
        json!({ "conflict_id": v["conflict_id"], "resolutions": [
            { "path": "a.txt", "content": "one\ntwo\nthree\nmine\nmain\n" } ] }),
    );
    assert_eq!(out["isError"], true, "{}", text(&out));
    assert!(
        text(&out).contains("Call leep_merge again"),
        "{}",
        text(&out)
    );
    assert_eq!(head(&r, REVIEW), moved);
}

#[test]
fn main_and_private_refs_are_refused_by_name() {
    let (s, r, _) = start();
    forked(&s, "b.txt", "bee two\n");
    let before = block(r.meta().list_refs()).unwrap();
    for args in [
        json!({ "ref": "main", "from": REVIEW }),
        json!({ "ref": "private/secret-work" }),
        json!({ "ref": REVIEW, "from": "private/secret-work" }),
        json!({ "ref": REVIEW, "from": "refs/private/secret-work" }),
    ] {
        let out = call(&s, "leep_merge", args.clone());
        assert_eq!(out["isError"], true, "{args}: {}", text(&out));
        assert!(
            text(&out).starts_with("nothing was"),
            "{args}: {}",
            text(&out)
        );
    }
    assert_eq!(block(r.meta().list_refs()).unwrap(), before);
}

/// Two agents with tokens on one server: ana, whose review ref it is, and
/// ben, who says what he works on.
fn two_agents() -> (Server, Server) {
    use leep_server::auth::{self, Auth};
    let list: Vec<Value> = ["ana", "ben"]
        .iter()
        .map(|n| json!({ "name": n, "role": "write", "hash": auth::hash_token(&format!("{n}-t")) }))
        .collect();
    let app = leep_server::router_with_auth(
        repo(),
        leep_server::DEFAULT_MAX_BODY_BYTES,
        Some(Auth::parse(&json!({ "tokens": list }).to_string()).unwrap()),
    );
    let url = serve(app);
    let agent = |name: &str| {
        let mut c = config(&url);
        c.token = Some(format!("{name}-t"));
        c.agent_session = Some(format!("{name}-session"));
        Server::new(c)
    };
    (agent("ana"), agent("ben"))
}

/// The pre-flight check of a merge's resolution looks at the paths the
/// agent resolved, not at what came in from `from`: another agent's work on
/// a file main changed does not stop it, while work on the resolved file
/// does.
#[test]
fn a_merge_resolution_is_checked_on_what_was_resolved() {
    for (ben_works_on, stops) in [("b.txt", false), ("a.txt", true)] {
        let (ana, ben) = two_agents();
        let base = land(
            &ana,
            "main",
            None,
            json!([
                { "path": "a.txt", "content": "one\ntwo\nthree\n" },
                { "path": "b.txt", "content": "bee\n" } ]),
        )["landed"]
            .clone();
        land(
            &ana,
            REVIEW,
            Some(&base),
            json!([{ "path": "a.txt", "content": "one\ntwo\nthree\nmine\n" }]),
        );
        land(
            &ana,
            "main",
            Some(&base),
            json!([
                { "path": "a.txt", "content": "one\ntwo\nthree\nmain\n" },
                { "path": "b.txt", "content": "bee two\n" } ]),
        );
        let mine = call(
            &ana,
            "leep_session_start",
            json!({ "title": "merge main in", "scope": ["a.txt"], "base": REVIEW }),
        );
        assert_eq!(mine["isError"], false, "{mine}");
        let started = call(
            &ben,
            "leep_session_start",
            json!({ "title": "ben's work", "claims": [ben_works_on], "base": REVIEW }),
        );
        assert_eq!(started["isError"], false, "{started}");
        let c = call(&ana, "leep_merge", json!({ "ref": REVIEW }));
        let v = &c["structuredContent"];
        assert_eq!(v["status"], "conflict", "{}", text(&c));
        assert!(
            v["clean_paths"].to_string().contains("b.txt"),
            "b.txt comes in from main: {v}"
        );
        let out = call(
            &ana,
            "leep_resolve_and_land",
            json!({ "conflict_id": v["conflict_id"], "resolutions": [
                { "path": "a.txt", "content": "one\ntwo\nthree\nmine\nmain\n" } ] }),
        );
        let status = &out["structuredContent"]["status"];
        if stops {
            assert_eq!(status, "stopped", "{ben_works_on}: {}", text(&out));
        } else {
            assert_eq!(status, "merged", "{ben_works_on}: {}", text(&out));
        }
    }
}

/// A server whose answers to the requests `hit` picks are replaced while
/// `armed`: the first such request reaches the server and its answer is
/// lost, the later ones are lost before they reach it. `before` runs first
/// on every picked request.
fn lossy(
    r: &Repo,
    hit: fn(&axum::extract::Request) -> bool,
    before: Arc<Mutex<Option<(ChangesetId, ChangesetId)>>>,
) -> (Server, Arc<AtomicBool>) {
    use std::sync::atomic::AtomicUsize;
    let armed = Arc::new(AtomicBool::new(false));
    let seen = Arc::new(AtomicUsize::new(0));
    let (meta, arm) = (r.meta().clone(), armed.clone());
    let app = leep_server::router(r.clone()).layer(axum::middleware::from_fn(
        move |req: axum::extract::Request, next: axum::middleware::Next| {
            let (meta, arm, seen, before) =
                (meta.clone(), arm.clone(), seen.clone(), before.clone());
            async move {
                use axum::response::IntoResponse;
                if !hit(&req) {
                    return next.run(req).await;
                }
                let moving = before.lock().unwrap().take();
                if let Some((from, to)) = moving {
                    assert!(meta.cas_ref(REVIEW, Some(from), Some(to)).await.unwrap());
                }
                if !arm.load(Ordering::SeqCst) {
                    return next.run(req).await;
                }
                if seen.fetch_add(1, Ordering::SeqCst) == 0 {
                    next.run(req).await;
                }
                axum::http::StatusCode::BAD_GATEWAY.into_response()
            }
        },
    ));
    (Server::new(config(&serve(app))), armed)
}

fn is_land(req: &axum::extract::Request) -> bool {
    req.uri().path() == "/v1/land"
}

fn is_ref_update(req: &axum::extract::Request) -> bool {
    req.method() == axum::http::Method::POST && req.uri().path().starts_with("/v1/refs/")
}

/// The review ref moves just before the fast-forward's ref update: the
/// update expects the old head, so nothing moves and main's changesets are
/// not copied onto the ref; the tool starts over and makes a merge.
#[test]
fn a_fast_forward_onto_a_moved_ref_starts_over() {
    let r = repo();
    let moving: Arc<Mutex<Option<(ChangesetId, ChangesetId)>>> = Arc::default();
    let (s, _) = lossy(&r, is_ref_update, moving.clone());
    let base = land(
        &s,
        "main",
        None,
        json!([{ "path": "a.txt", "content": "1\n" }]),
    );
    let base = id(&base["landed"]);
    assert!(block(r.meta().cas_ref(REVIEW, None, Some(base))).unwrap());
    land(
        &s,
        "main",
        None,
        json!([{ "path": "c.txt", "content": "c\n" }]),
    );
    let x = intruder(&r);
    *moving.lock().unwrap() = Some((base, x));
    let v = data(&call(&s, "leep_merge", json!({ "ref": REVIEW })));
    assert!(moving.lock().unwrap().is_none(), "the ref was not moved");
    assert_eq!(v["status"], "merged", "{v}");
    let landed = id(&v["landed"]);
    assert_eq!(head(&r, REVIEW), landed);
    assert_eq!(parents(&r, landed), [x, head(&r, "main")], "{v}");
    assert_eq!(parents(&r, x), [base]);
    assert!(v["note"].as_str().unwrap().contains("moved"), "{v}");
}

/// The answer to the land of a clean merge is lost, and so are the resends:
/// the merge is in the ref's history, so the tool says it merged.
#[test]
fn a_merge_whose_answer_was_lost_is_merged() {
    let r = repo();
    let (s, armed) = lossy(&r, is_land, Arc::default());
    forked(&s, "b.txt", "bee two\n");
    let (ours, theirs) = (head(&r, REVIEW), head(&r, "main"));
    armed.store(true, Ordering::SeqCst);
    let v = data(&call(&s, "leep_merge", json!({ "ref": REVIEW })));
    assert_eq!(v["status"], "merged", "{v}");
    let landed = id(&v["landed"]);
    assert_eq!(head(&r, REVIEW), landed);
    assert_eq!(parents(&r, landed), [ours, theirs]);
}

/// The same for a resolution: it merged, and the conflict is finished.
#[test]
fn a_resolution_whose_answer_was_lost_is_merged() {
    let r = repo();
    let (s, armed) = lossy(&r, is_land, Arc::default());
    forked(&s, "a.txt", "one\ntwo\nthree\nmain\n");
    let (ours, theirs) = (head(&r, REVIEW), head(&r, "main"));
    let c = call(&s, "leep_merge", json!({ "ref": REVIEW }));
    let v = c["structuredContent"].clone();
    assert_eq!(v["status"], "conflict", "{}", text(&c));
    armed.store(true, Ordering::SeqCst);
    let args = json!({ "conflict_id": v["conflict_id"], "resolutions": [
        { "path": "a.txt", "content": "one\ntwo\nthree\nmine\nmain\n" } ] });
    let out = data(&call(&s, "leep_resolve_and_land", args.clone()));
    assert_eq!(out["status"], "merged", "{out}");
    let landed = id(&out["landed"]);
    assert_eq!(head(&r, REVIEW), landed);
    assert_eq!(parents(&r, landed), [ours, theirs]);
    // Repeated in the same process: told where it landed.
    let again = data(&call(&s, "leep_resolve_and_land", args));
    assert_eq!(again["status"], "already_landed", "{again}");
    assert_eq!(again["landed"], out["landed"], "{again}");
}

/// A request_id that merged main once does not stand for a later merge of
/// a newer main: nothing is merged, and the tool says why.
#[test]
fn a_request_id_used_for_an_earlier_merge_merges_nothing() {
    let (s, r, _) = start();
    forked(&s, "b.txt", "bee two\n");
    let args = json!({ "ref": REVIEW, "request_id": "merge-main" });
    let first = data(&call(&s, "leep_merge", args.clone()));
    assert_eq!(first["status"], "merged", "{first}");
    land(
        &s,
        "main",
        None,
        json!([{ "path": "c.txt", "content": "c\n" }]),
    );
    let before = head(&r, REVIEW);
    let out = call(&s, "leep_merge", args);
    assert_eq!(out["isError"], true, "{}", text(&out));
    assert!(
        text(&out).contains("was used for an earlier merge"),
        "{}",
        text(&out)
    );
    assert_eq!(head(&r, REVIEW), before);
}

/// By `onto`, a resolution finds only a commit's conflict: a merge's is
/// resolved by its conflict_id, so a commit's resolution never lands as a
/// merge with the same head.
#[test]
fn a_merge_conflict_is_not_found_by_onto() {
    let (s, r, _) = start();
    forked(&s, "a.txt", "one\ntwo\nthree\nmain\n");
    let c = call(&s, "leep_merge", json!({ "ref": REVIEW }));
    let v = c["structuredContent"].clone();
    assert_eq!(v["status"], "conflict", "{}", text(&c));
    let before = head(&r, REVIEW);
    let out = call(
        &s,
        "leep_resolve_and_land",
        json!({ "onto": v["onto"], "resolutions": [
            { "path": "a.txt", "content": "one\ntwo\nthree\nmine\nmain\n" } ] }),
    );
    assert_eq!(out["isError"], true, "{}", text(&out));
    assert!(text(&out).contains("not remembered"), "{}", text(&out));
    assert_eq!(head(&r, REVIEW), before);
}

/// A server that leaves `clean` out of a merge's conflicts (one older than
/// the field) is refused: resolving only the conflicts would drop main's
/// clean changes and still record main as merged.
#[test]
fn a_conflict_without_its_clean_changes_is_refused() {
    let r = repo();
    let app = leep_server::router(r.clone()).layer(axum::middleware::from_fn(
        |req: axum::extract::Request, next: axum::middleware::Next| async move {
            use axum::response::IntoResponse;
            let merge = req.uri().path() == "/v1/merge";
            let resp = next.run(req).await;
            if !merge {
                return resp;
            }
            let (parts, body) = resp.into_parts();
            let bytes = axum::body::to_bytes(body, usize::MAX).await.unwrap();
            let mut v: Value = serde_json::from_slice(&bytes).unwrap();
            if let Some(o) = v.as_object_mut() {
                o.remove("clean");
            }
            let mut out = axum::Json(v).into_response();
            *out.status_mut() = parts.status;
            out
        },
    ));
    let s = Server::new(config(&serve(app)));
    forked(&s, "a.txt", "one\ntwo\nthree\nmain\n");
    land(
        &s,
        "main",
        None,
        json!([{ "path": "b.txt", "content": "bee two\n" }]),
    );
    let before = head(&r, REVIEW);
    let out = call(&s, "leep_merge", json!({ "ref": REVIEW }));
    assert_eq!(out["isError"], true, "{}", text(&out));
    assert!(
        text(&out).starts_with("nothing was merged")
            && text(&out).contains("did not report the cleanly merged files"),
        "{}",
        text(&out)
    );
    assert_eq!(head(&r, REVIEW), before);
}

/// The changeset a refusal for review names (`Changeset ID needs a review`).
fn refused_for_review(r: &Value) -> String {
    let t = text(r);
    assert_eq!(r["isError"], true, "{t}");
    assert!(t.contains("needs a review"), "{t}");
    t.split("Changeset ")
        .nth(1)
        .unwrap_or_else(|| panic!("{t}"))
        .split(' ')
        .next()
        .unwrap()
        .to_string()
}

/// A plain server to set the refs up with, the same repository behind one
/// where `REVIEW` needs review, an agent on that one, and alice, who may
/// approve.
fn reviewed_review_ref() -> (
    Server,
    Server,
    Repo,
    impl Fn(&str),
    Arc<std::sync::atomic::AtomicUsize>,
) {
    use leep_cli::client::Client;
    use leep_core::api::AddReviewRequest;
    use leep_core::review::Verdict;
    use leep_server::auth::{self, Auth};
    use leep_server::review::{RequireReview, ReviewPolicy, ReviewService};

    let tokens = json!({ "tokens": [
        { "name": "agent", "role": "write", "hash": auth::hash_token("agent-t") },
        { "name": "alice", "role": "write", "hash": auth::hash_token("alice-t") } ] });
    let auth = Auth::parse(&tokens.to_string()).unwrap();
    let policy = ReviewPolicy::parse(&json!({ "refs": [REVIEW] }).to_string()).unwrap();
    let service = Arc::new(ReviewService::new(auth.reviewers(), policy.rules));
    let r = repo();
    let plain = Server::new(config(&serve(leep_server::router(r.clone()))));
    let guarded = r
        .clone()
        .with_land_policy(Arc::new(RequireReview::new(service.clone(), policy.refs)));
    let merges = Arc::new(std::sync::atomic::AtomicUsize::new(0));
    let counted = merges.clone();
    let url = serve(
        leep_server::router_with_review(
            guarded,
            leep_server::DEFAULT_MAX_BODY_BYTES,
            Some(auth),
            None,
            Some(service),
        )
        .layer(axum::middleware::from_fn(
            move |req: axum::extract::Request, next: axum::middleware::Next| {
                if req.uri().path() == "/v1/merge" {
                    counted.fetch_add(1, Ordering::SeqCst);
                }
                next.run(req)
            },
        )),
    );
    let mut c = config(&url);
    c.token = Some("agent-t".to_string());
    let tick = std::sync::atomic::AtomicI64::new(1_700_000_000);
    let agent = Server::new(c).with_clock(move || tick.fetch_add(1, Ordering::Relaxed));
    let alice = Client::with_token(&url, Some("alice-t"));
    let approve = move |id: &str| {
        alice
            .add_review(
                &id.parse().unwrap(),
                &AddReviewRequest {
                    verdict: Verdict::Approve,
                    comment: String::new(),
                    reviewer: None,
                    source: None,
                },
            )
            .unwrap();
    };
    (plain, agent, r, approve, merges)
}

/// On a review ref that needs review, a merge refused for review is the
/// one that lands once approved: the same call does not make another. A
/// clean merge is refused for main's change, which nobody approved yet; a
/// resolution for its own.
#[test]
fn an_approved_merge_lands_when_the_call_is_repeated() {
    for conflicted in [false, true] {
        let (plain, agent, r, approve, merges) = reviewed_review_ref();
        let (path, body) = match conflicted {
            true => ("a.txt", "one\ntwo\nthree\nmain\n"),
            false => ("b.txt", "bee two\n"),
        };
        forked(&plain, path, body);
        let (ours, theirs) = (head(&r, REVIEW), head(&r, "main"));
        let (tool, args) = if conflicted {
            // Main's own work was reviewed where it landed; here, by alice.
            approve(&theirs.to_string());
            let c = call(&agent, "leep_merge", json!({ "ref": REVIEW }));
            let v = &c["structuredContent"];
            assert_eq!(v["status"], "conflict", "{}", text(&c));
            let args = json!({ "conflict_id": v["conflict_id"], "resolutions": [
                { "path": "a.txt", "content": "one\ntwo\nthree\nmine\nmain\n" } ] });
            ("leep_resolve_and_land", args)
        } else {
            ("leep_merge", json!({ "ref": REVIEW }))
        };
        let refused = refused_for_review(&call(&agent, tool, args.clone()));
        let waits_for = if conflicted {
            parents(&r, refused.parse().unwrap())
        } else {
            vec![refused.parse().unwrap()]
        };
        assert_eq!(
            waits_for,
            [ours, theirs][usize::from(!conflicted)..],
            "{conflicted}"
        );
        // Not approved yet: refused again, for the same changeset.
        assert_eq!(
            refused_for_review(&call(&agent, tool, args.clone())),
            refused,
            "{conflicted}"
        );
        approve(&refused);
        let v = data(&call(&agent, tool, args));
        assert_eq!(v["status"], "merged", "{conflicted}: {v}");
        let landed = id(&v["landed"]);
        assert_eq!(parents(&r, landed), [ours, theirs]);
        if conflicted {
            assert_eq!(landed.to_string(), refused);
        }
        // One merge was made, and it is the one that landed.
        assert_eq!(merges.load(Ordering::SeqCst), 1, "{conflicted}");
    }
}
