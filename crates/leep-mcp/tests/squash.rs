//! `leep_land_squash` against a real in-process `leep-server` with memory
//! stores.

mod common;

use std::sync::atomic::{AtomicI64, Ordering};
use std::sync::Arc;

use common::{call, config, repo, serve, text};
use leep_core::ChangesetId;
use leep_derive::Repo;
use leep_mcp::Server;
use serde_json::{json, Value};

const REVIEW: &str = "review/test-squash";

fn data(r: &Value) -> Value {
    assert_eq!(r["isError"], false, "{}", text(r));
    r["structuredContent"].clone()
}

fn block<T>(f: impl std::future::Future<Output = T>) -> T {
    tokio::runtime::Runtime::new().unwrap().block_on(f)
}

fn head(r: &Repo, name: &str) -> ChangesetId {
    block(r.meta().get_ref(name)).unwrap().unwrap()
}

fn changeset(r: &Repo, id: ChangesetId) -> leep_core::Changeset {
    block(r.get_changeset(id)).unwrap()
}

fn id(v: &Value) -> ChangesetId {
    v.as_str().unwrap().parse().unwrap()
}

/// A clock a second later at every reading.
fn ticking() -> impl Fn() -> i64 + Send + Sync + 'static {
    let now = AtomicI64::new(1_700_000_000);
    move || now.fetch_add(1, Ordering::Relaxed)
}

fn start() -> (Server, Repo) {
    let r = repo();
    let url = serve(leep_server::router(r.clone()));
    (Server::new(config(&url)).with_clock(ticking()), r)
}

fn land(
    s: &Server,
    target: &str,
    base: Option<ChangesetId>,
    message: &str,
    changes: Value,
) -> ChangesetId {
    let mut args = json!({
        "message": message, "changes": changes, "target_ref": target, "create_ref": true,
    });
    if let Some(b) = base {
        args["base"] = json!(b.to_string());
    }
    id(&data(&call(s, "leep_commit_and_land", args))["landed"])
}

/// main with a.txt and b.txt, and the review ref forked from it with three
/// commits of the agent's: two edits of a.txt and a new c.txt. Answers the
/// fork and the three commits.
fn branch(s: &Server) -> (ChangesetId, Vec<ChangesetId>) {
    let base = land(
        s,
        "main",
        None,
        "base",
        json!([
            { "path": "a.txt", "content": "one\ntwo\nthree\n" },
            { "path": "b.txt", "content": "bee\n" } ]),
    );
    let one = land(
        s,
        REVIEW,
        Some(base),
        "a: first\n\nCo-Authored-By: Ada <ada@example.invalid>",
        json!([{ "path": "a.txt", "content": "one\ntwo\nthree\nfour\n" }]),
    );
    let two = land(
        s,
        REVIEW,
        None,
        "a: second",
        json!([{ "path": "a.txt", "content": "one\ntwo\nthree\nfour\nfive\n" }]),
    );
    let three = land(
        s,
        REVIEW,
        None,
        "c: add",
        json!([{ "path": "c.txt", "content": "sea\n" }]),
    );
    (base, vec![one, two, three])
}

fn squash(s: &Server, extra: Value) -> Value {
    let mut args = json!({ "ref": REVIEW, "message": "a: all of it\n\nWhy." });
    for (k, v) in extra.as_object().unwrap() {
        args[k] = v.clone();
    }
    call(s, "leep_land_squash", args)
}

fn diff_is_empty(s: &Server, a: ChangesetId, b: ChangesetId) -> bool {
    let out = call(
        s,
        "leep_diff",
        json!({ "from": a.to_string(), "to": b.to_string() }),
    );
    text(&out) == "No differences."
}

#[test]
fn a_review_ref_lands_as_one_changeset_with_its_tree() {
    let (s, r) = start();
    let (base, commits) = branch(&s);
    let v = data(&squash(&s, json!({})));
    assert_eq!(v["status"], "landed", "{v}");
    assert_eq!(v["rebased"], false, "{v}");
    let landed = id(&v["landed"]);
    assert_eq!(head(&r, "main"), landed);
    let cs = changeset(&r, landed);
    assert_eq!(cs.parents, [base]);
    assert!(
        cs.message.starts_with("a: all of it\n\nWhy."),
        "{}",
        cs.message
    );
    assert!(
        cs.message
            .contains("Co-Authored-By: Ada <ada@example.invalid>"),
        "{}",
        cs.message
    );
    assert!(diff_is_empty(&s, *commits.last().unwrap(), landed));
    // Landed: the same call again says that its squash landed.
    let again = squash(&s, json!({}));
    let t = text(&again);
    assert!(t.starts_with("ALREADY LANDED"), "{t}");
    let again = data(&again);
    assert_eq!(again["status"], "already_landed", "{again}");
    assert_eq!(again["landed_as"], landed.to_string(), "{again}");
    assert_eq!(head(&r, "main"), landed);
}

/// main has the review ref's files from a land of its own, not from a
/// squash of this request: there is nothing to land, and that is all the
/// answer says.
#[test]
fn files_main_got_another_way_are_nothing_to_land() {
    let (s, r) = start();
    let (base, _) = branch(&s);
    let other = land(
        &s,
        "main",
        Some(base),
        "the same files, landed apart",
        json!([
            { "path": "a.txt", "content": "one\ntwo\nthree\nfour\nfive\n" },
            { "path": "c.txt", "content": "sea\n" } ]),
    );
    let v = data(&squash(&s, json!({})));
    assert_eq!(v["status"], "nothing_to_land", "{v}");
    assert_eq!(v["reason"], "has_files", "{v}");
    assert_eq!(v["landed_as"], other.to_string(), "{v}");
    assert_eq!(head(&r, "main"), other);
}

/// The target moved since the review ref left it: the server rebases the
/// squash, and the answer says so first, with the target's new head.
/// `exact` refuses instead.
#[test]
fn a_rebased_squash_says_so_first_and_exact_refuses() {
    let (s, r) = start();
    let (base, _) = branch(&s);
    land(
        &s,
        "main",
        Some(base),
        "b: edit",
        json!([{ "path": "b.txt", "content": "bee two\n" }]),
    );
    let moved = head(&r, "main");
    let out = squash(&s, json!({ "exact": true }));
    assert_eq!(out["isError"], true, "{}", text(&out));
    assert!(text(&out).starts_with("NOT LANDED"), "{}", text(&out));
    assert_eq!(head(&r, "main"), moved);
    let out = squash(&s, json!({}));
    let v = data(&out);
    assert_eq!(v["rebased"], true, "{v}");
    let landed = id(&v["landed"]);
    assert_eq!(changeset(&r, landed).parents, [moved]);
    let first = text(&out).lines().next().unwrap().to_string();
    assert!(first.starts_with("LANDED, REBASED"), "{first}");
    assert!(first.contains(&landed.to_string()), "{first}");
    // main gained b.txt, which the review ref lacks: not the checked files.
    assert_eq!(v["same_files"], false, "{v}");
    assert!(first.contains("Its files differ from those of"), "{first}");
    assert!(first.contains("do not cover them"), "{first}");
}

/// main gained only a change the review ref holds too, as when a stack's
/// lower ref lands first: the rebased squash has the checked files, and
/// the answer says so instead of asking for the checks again.
#[test]
fn a_rebase_onto_what_the_ref_holds_says_the_files_are_the_checked_ones() {
    let (s, r) = start();
    let (base, commits) = branch(&s);
    land(
        &s,
        "main",
        Some(base),
        "c: add",
        json!([{ "path": "c.txt", "content": "sea\n" }]),
    );
    let out = squash(&s, json!({}));
    let v = data(&out);
    assert_eq!(v["rebased"], true, "{v}");
    assert_eq!(v["same_files"], true, "{v}");
    let landed = id(&v["landed"]);
    assert!(diff_is_empty(&s, *commits.last().unwrap(), landed));
    assert_eq!(head(&r, "main"), landed);
    let first = text(&out).lines().next().unwrap().to_string();
    assert!(first.starts_with("LANDED, REBASED"), "{first}");
    assert!(
        first.contains("Its files are the same as those of"),
        "{first}"
    );
    assert!(!first.contains("differ"), "{first}");
    assert!(!first.contains("refuses instead"), "{first}");
}

#[test]
fn a_conflict_lands_nothing_and_sends_the_agent_to_leep_merge() {
    let (s, r) = start();
    let (base, _) = branch(&s);
    land(
        &s,
        "main",
        Some(base),
        "a: main's edit",
        json!([{ "path": "a.txt", "content": "one\ntwo\nthree\nmain\n" }]),
    );
    let moved = head(&r, "main");
    let out = squash(&s, json!({}));
    assert_eq!(out["isError"], true, "{}", text(&out));
    assert!(text(&out).starts_with("NOT LANDED"), "{}", text(&out));
    assert!(text(&out).contains("leep_merge"), "{}", text(&out));
    let first = text(&out).lines().next().unwrap().to_string();
    assert!(
        first.contains("in 1 path, listed in `conflicts`"),
        "{first}"
    );
    assert!(!first.contains("a.txt"), "{first}");
    assert_eq!(out["structuredContent"]["conflicts"], json!(["a.txt"]));
    assert_eq!(head(&r, "main"), moved);
}

#[test]
fn private_refs_are_refused_by_name() {
    let (s, r) = start();
    branch(&s);
    let before = block(r.meta().list_refs()).unwrap();
    for args in [
        json!({ "ref": "private/secret-work", "message": "x" }),
        json!({ "ref": REVIEW, "target_ref": "private/secret-work", "message": "x" }),
        json!({ "ref": REVIEW, "target_ref": "refs/private/secret-work", "message": "x" }),
    ] {
        let out = call(&s, "leep_land_squash", args.clone());
        assert_eq!(out["isError"], true, "{args}: {}", text(&out));
        assert!(
            text(&out).starts_with("nothing was"),
            "{args}: {}",
            text(&out)
        );
    }
    assert_eq!(block(r.meta().list_refs()).unwrap(), before);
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

/// A server whose `main` needs review, the repository behind it, its URL,
/// and alice, who may approve.
fn reviewed_main() -> (Repo, String, impl Fn(ChangesetId)) {
    let r = repo();
    let (url, approve) = reviewed_over(&r, false);
    (r, url, approve)
}

/// A server over `r` whose `main` needs review, its URL and alice's
/// approval; `old_bases` drops `squashes=1` from merge-base queries, as
/// [`without_rows`] does.
fn reviewed_over(r: &Repo, old_bases: bool) -> (String, impl Fn(ChangesetId)) {
    use leep_cli::client::Client;
    use leep_core::api::AddReviewRequest;
    use leep_core::review::Verdict;
    use leep_server::auth::{self, Auth};
    use leep_server::review::{RequireReview, ReviewPolicy, ReviewService};

    let tokens = json!({ "tokens": [
        { "name": "agent", "role": "write", "hash": auth::hash_token("agent-t") },
        { "name": "alice", "role": "write", "hash": auth::hash_token("alice-t") } ] });
    let auth = Auth::parse(&tokens.to_string()).unwrap();
    let policy = ReviewPolicy::parse(r#"{"refs":["main"]}"#).unwrap();
    let service = Arc::new(ReviewService::new(auth.reviewers(), policy.rules));
    let guarded = r
        .clone()
        .with_land_policy(Arc::new(RequireReview::new(service.clone(), policy.refs)));
    let mut app = leep_server::router_with_review(
        guarded,
        leep_server::DEFAULT_MAX_BODY_BYTES,
        Some(auth),
        None,
        Some(service),
    );
    if old_bases {
        app = app.layer(axum::middleware::from_fn(
            |mut req: axum::extract::Request, next: axum::middleware::Next| async move {
                if req.uri().path() == "/v1/merge-base" {
                    let query: Vec<&str> = req
                        .uri()
                        .query()
                        .unwrap_or_default()
                        .split('&')
                        .filter(|kv| !kv.starts_with("squashes="))
                        .collect();
                    let uri = format!("/v1/merge-base?{}", query.join("&"));
                    *req.uri_mut() = uri.parse().unwrap();
                }
                next.run(req).await
            },
        ));
    }
    let url = serve(app);
    let alice = Client::with_token(&url, Some("alice-t"));
    let approve = move |id: ChangesetId| {
        alice
            .add_review(
                &id,
                &AddReviewRequest {
                    verdict: Verdict::Approve,
                    comment: String::new(),
                    reviewer: None,
                    source: None,
                },
            )
            .unwrap();
    };
    (url, approve)
}

fn agent(url: &str) -> Server {
    let mut c = config(url);
    c.token = Some("agent-t".to_string());
    Server::new(c).with_clock(ticking())
}

/// main needs review, and the review ref has three commits. An approval of
/// the tip alone does not carry to the squash; the refusal sends the agent
/// to a review of the review ref, and the same call is refused for the same
/// squash. Once every commit is approved, the same call lands that squash.
#[test]
fn a_squash_lands_once_every_commit_of_the_review_ref_is_approved() {
    let (r, url, approve) = reviewed_main();
    let s = agent(&url);
    // main's first land needs a review too: its base is set up directly.
    let plain = Server::new(config(&serve(leep_server::router(r.clone())))).with_clock(ticking());
    let (_, commits) = branch(&plain);
    approve(*commits.last().unwrap());
    let out = squash(&s, json!({}));
    let refused = refused_for_review(&out);
    assert!(
        text(&out).contains(&format!(
            "leep_review_request (rev \"{REVIEW}\", ref \"main\")"
        )),
        "{}",
        text(&out)
    );
    assert!(
        text(&out).contains("While this leep-mcp runs, the repeat lands"),
        "{}",
        text(&out)
    );
    assert_eq!(refused_for_review(&squash(&s, json!({}))), refused);
    for c in &commits[..2] {
        approve(*c);
    }
    let v = data(&squash(&s, json!({})));
    assert_eq!(v["status"], "landed", "{v}");
    assert_eq!(
        v["squash"],
        refused.as_str(),
        "the refused squash, not a new one"
    );
    assert_eq!(head(&r, "main"), id(&v["landed"]));
}

/// With every commit approved, a squash no one has seen lands: here a new
/// MCP server, which remembers no refusal, makes its own.
#[test]
fn an_approved_review_ref_carries_to_a_new_squash() {
    let (r, url, approve) = reviewed_main();
    let plain = Server::new(config(&serve(leep_server::router(r.clone())))).with_clock(ticking());
    let (_, commits) = branch(&plain);
    let first = agent(&url);
    let refused = refused_for_review(&squash(&first, json!({})));
    for c in &commits {
        approve(*c);
    }
    // A later clock: the same clock would make the refused squash again,
    // byte for byte, and so the same changeset.
    let mut c = config(&url);
    c.token = Some("agent-t".to_string());
    let second = Server::new(c).with_clock(|| 1_800_000_000);
    let v = data(&squash(&second, json!({})));
    assert_eq!(v["status"], "landed", "{v}");
    assert_ne!(v["squash"], refused.as_str(), "{v}");
    assert_eq!(head(&r, "main"), id(&v["landed"]));
}

/// What [`behind`]'s layer does with a request.
enum Way {
    Pass(axum::extract::Request),
    /// Run it, and answer 502 as if the answer were lost.
    Lose(axum::extract::Request),
    /// Answer 502 without running it.
    Fail,
    /// Answer as leep-server does when it does not admit a request.
    Refuse,
}

/// A server for `r` behind `layer`, with the ticking clock.
fn behind(
    r: &Repo,
    layer: impl Fn(axum::extract::Request) -> Way + Clone + Send + Sync + 'static,
) -> Server {
    let app = leep_server::router(r.clone()).layer(axum::middleware::from_fn(
        move |req: axum::extract::Request, next: axum::middleware::Next| {
            let layer = layer.clone();
            async move {
                use axum::response::IntoResponse;
                let lost = axum::http::StatusCode::BAD_GATEWAY.into_response();
                match layer(req) {
                    Way::Pass(req) => next.run(req).await,
                    Way::Lose(req) => {
                        next.run(req).await;
                        lost
                    }
                    Way::Fail => lost,
                    Way::Refuse => (
                        axum::http::StatusCode::SERVICE_UNAVAILABLE,
                        [
                            ("leep-refused", "admission"),
                            ("retry-after", "4"),
                            ("leep-version", env!("CARGO_PKG_VERSION")),
                        ],
                        axum::Json(json!({ "error": "not now" })),
                    )
                        .into_response(),
                }
            }
        },
    ));
    Server::new(config(&serve(app))).with_clock(ticking())
}

/// A repository whose merges count what squashes hold (ADR 0129): its
/// marker is set, as `leep-server index-squash-holds` sets it.
fn counted() -> Repo {
    let r = repo();
    block(r.index_squash_holds()).unwrap();
    r
}

/// A server whose merge bases count no squash, as one from before ADR 0129
/// answers: `squashes=1` is dropped from the query, so the plan knows a
/// squash only by an equal tree.
fn without_rows(r: &Repo) -> Server {
    behind(r, |mut req| {
        if req.uri().path() == "/v1/merge-base" {
            let query: Vec<&str> = req
                .uri()
                .query()
                .unwrap_or_default()
                .split('&')
                .filter(|kv| !kv.starts_with("squashes="))
                .collect();
            let uri = format!("/v1/merge-base?{}", query.join("&"));
            *req.uri_mut() = uri.parse().unwrap();
        }
        Way::Pass(req)
    })
}

/// The review ref's squash landed, rebased (so no tree on main equals the
/// review ref's head), and main then undid it. The same call again: its
/// request's land id answers the earlier land, which must not be said as
/// this call's. Answers what main is at and the earlier land.
fn repeat_after_a_revert(s: &Server, r: &Repo) -> (Value, ChangesetId, ChangesetId) {
    let (base, _) = branch(s);
    land(
        s,
        "main",
        Some(base),
        "b: edit",
        json!([{ "path": "b.txt", "content": "bee two\n" }]),
    );
    let first = data(&squash(s, json!({})));
    assert_eq!(first["rebased"], true, "{first}");
    let earlier = id(&first["landed"]);
    land(
        s,
        "main",
        None,
        "revert the squash",
        json!([
            { "path": "a.txt", "content": "one\ntwo\nthree\n" },
            { "path": "c.txt", "delete": true } ]),
    );
    let reverted = head(r, "main");
    (squash(s, json!({})), reverted, earlier)
}

/// Whichever way it is found, the answer is the earlier land, not a new
/// one, and main stays. `by_plan` when the plan finds it (the answer then
/// names no request); otherwise the land's record answered.
fn said_landed_earlier(
    out: &Value,
    r: &Repo,
    reverted: ChangesetId,
    earlier: ChangesetId,
    by_plan: bool,
) {
    let t = text(out);
    assert_eq!(out["isError"], true, "{t}");
    assert!(t.starts_with("NOT LANDED NOW"), "{t}");
    assert!(!t.contains("leep_merge"), "{t}");
    let v = &out["structuredContent"];
    assert_eq!(v["status"], "landed_earlier", "{v}");
    assert_eq!(id(&v["landed"]), earlier, "{v}");
    assert_eq!(v.get("request_id").is_none(), by_plan, "{v}");
    assert_eq!(head(r, "main"), reverted);
}

#[test]
fn a_repeat_after_main_undid_the_squash_says_it_landed_earlier() {
    // With squash rows counted, the plan finds main held all of it.
    let r = counted();
    let s = Server::new(config(&serve(leep_server::router(r.clone())))).with_clock(ticking());
    let (out, reverted, earlier) = repeat_after_a_revert(&s, &r);
    said_landed_earlier(&out, &r, reverted, earlier, true);
    // Without them the plan makes a squash, and the land's record answers.
    let r = repo();
    let s = without_rows(&r);
    let (out, reverted, earlier) = repeat_after_a_revert(&s, &r);
    said_landed_earlier(&out, &r, reverted, earlier, false);
    assert!(text(&out).contains("new request_id"), "{}", text(&out));
}

/// The squash landed, and main changed one of its files since (as after an
/// answer that was lost): the work landed, so there is nothing to merge.
/// With squash rows the plan finds it; without them, the land's record.
#[test]
fn a_squash_main_holds_whole_and_changed_since_landed_earlier() {
    for rows in [true, false] {
        let r = if rows { counted() } else { repo() };
        let s = match rows {
            true => {
                Server::new(config(&serve(leep_server::router(r.clone())))).with_clock(ticking())
            }
            false => without_rows(&r),
        };
        branch(&s);
        let landed = id(&data(&squash(&s, json!({})))["landed"]);
        land(
            &s,
            "main",
            None,
            "a: main's later edit",
            json!([{ "path": "a.txt", "content": "main\n" }]),
        );
        let moved = head(&r, "main");
        let out = squash(&s, json!({}));
        let t = text(&out);
        assert_eq!(out["isError"], true, "rows {rows}: {t}");
        assert!(t.starts_with("NOT LANDED NOW"), "rows {rows}: {t}");
        assert!(!t.contains("leep_merge"), "rows {rows}: {t}");
        let v = &out["structuredContent"];
        assert_eq!(v["status"], "landed_earlier", "rows {rows}: {v}");
        assert_eq!(id(&v["landed"]), landed, "rows {rows}: {v}");
        assert_eq!(v.get("request_id").is_none(), rows, "rows {rows}: {v}");
        if rows {
            assert!(
                t.contains("A new request_id is refused the same way"),
                "{t}"
            );
            assert!(
                t.contains("with leep_commit_and_land on a review ref"),
                "{t}"
            );
        }
        assert_eq!(head(&r, "main"), moved);
    }
}

/// Only a refusal a merge resolves sends the agent to leep_merge.
#[test]
fn only_what_a_merge_resolves_is_sent_to_leep_merge() {
    let (s, r) = start();
    let (base, _) = branch(&s);
    let main = head(&r, "main");
    for args in [
        json!({ "target_ref": "no-such-ref" }),
        json!({ "ref": "review/no-change" }),
    ] {
        if args.get("ref").is_some() {
            land(
                &s,
                "review/no-change",
                Some(main),
                "x: add",
                json!([{ "path": "x.txt", "content": "x\n" }]),
            );
            land(
                &s,
                "review/no-change",
                None,
                "x: remove",
                json!([{ "path": "x.txt", "delete": true }]),
            );
        }
        let out = squash(&s, args.clone());
        let t = text(&out);
        assert_eq!(out["isError"], true, "{args}: {t}");
        assert!(t.contains("Nothing was landed."), "{args}: {t}");
        assert!(!t.contains("leep_merge"), "{args}: {t}");
    }
    // main moved and `exact`: a merge is the way on.
    land(
        &s,
        "main",
        Some(base),
        "b: edit",
        json!([{ "path": "b.txt", "content": "bee two\n" }]),
    );
    let t = text(&squash(&s, json!({ "exact": true })));
    assert!(t.contains("leep_merge (ref \"review/test-squash\""), "{t}");
}

/// main holds the review ref up to its second commit as a squash, and the
/// review ref undid part of that since: a merge of main can bring it back.
/// The answer says so, with no CLI command for a way on: the plan's refusal
/// with squash rows, the land's conflict without them.
#[test]
fn a_review_ref_main_holds_in_part_is_warned_of_what_a_merge_brings_back() {
    for rows in [true, false] {
        held_in_part_is_warned(rows);
    }
}

fn held_in_part_is_warned(rows: bool) {
    let r = if rows { counted() } else { repo() };
    let s = match rows {
        true => Server::new(config(&serve(leep_server::router(r.clone())))).with_clock(ticking()),
        false => without_rows(&r),
    };
    let (_, commits) = branch(&s);
    assert!(block(r.meta().cas_ref("review/lower", None, Some(commits[1]))).unwrap());
    let lower = data(&squash(&s, json!({ "ref": "review/lower" })));
    assert_eq!(lower["status"], "landed", "{lower}");
    land(
        &s,
        REVIEW,
        None,
        "a: drop five",
        json!([{ "path": "a.txt", "content": "one\ntwo\nthree\nfour\n" }]),
    );
    let main = head(&r, "main");
    let out = squash(&s, json!({}));
    let t = text(&out);
    assert_eq!(out["isError"], true, "{t}");
    assert!(t.contains("leep_merge"), "{t}");
    assert!(t.contains("can bring back"), "{t}");
    assert!(t.contains("check after it"), "{t}");
    for cli in ["leep switch", "leep restack", "`leep merge", "leep land"] {
        assert!(!t.contains(cli), "{cli}: {t}");
    }
    assert_eq!(head(&r, "main"), main);
}

/// The same, when the plan knows the squash only by its tree and the land
/// conflicts: the conflict's way on keeps the warning. The paths stand
/// only in `conflicts`, not in the words.
#[test]
fn a_conflict_over_a_squash_main_holds_keeps_the_warning() {
    let r = repo();
    let s = without_rows(&r);
    let (_, commits) = branch(&s);
    assert!(block(r.meta().cas_ref("review/lower", None, Some(commits[1]))).unwrap());
    data(&squash(&s, json!({ "ref": "review/lower" })));
    land(
        &s,
        "main",
        None,
        "c: main's own",
        json!([{ "path": "c.txt", "content": "main's sea\n" }]),
    );
    let out = squash(&s, json!({}));
    let t = text(&out);
    assert_eq!(out["isError"], true, "{t}");
    assert_eq!(out["structuredContent"]["status"], "conflict", "{t}");
    assert_eq!(
        out["structuredContent"]["conflicts"],
        json!(["c.txt"]),
        "{t}"
    );
    let first = t.lines().next().unwrap();
    assert!(
        first.contains("in 1 path, listed in `conflicts`"),
        "{first}"
    );
    assert!(!first.contains("c.txt"), "{first}");
    assert!(first.contains("can bring back"), "{first}");
}

/// A squash refused for review that would also conflict (ADR 0060,
/// amendment of 2026-12-27): the agent merges the target into the review
/// ref and lands the squash again before asking for a review, which would
/// not cover the fix. Paths stand only in the JSON.
#[test]
fn a_refused_squash_that_conflicts_merges_first_then_asks_for_review() {
    let r = repo();
    let (url, _) = reviewed_over(&r, false);
    let s = agent(&url);
    let plain = Server::new(config(&serve(leep_server::router(r.clone())))).with_clock(ticking());
    let (base, _) = branch(&plain);
    land(
        &plain,
        "main",
        Some(base),
        "a: main's edit",
        json!([{ "path": "a.txt", "content": "one\ntwo\nthree\nmain\n" }]),
    );
    let main = head(&r, "main");
    let out = squash(&s, json!({}));
    let t = text(&out);
    assert_eq!(out["isError"], true, "{t}");
    assert!(t.contains("would conflict with the target ref"), "{t}");
    assert!(t.contains("do not ask for one yet"), "{t}");
    assert!(
        t.contains(&format!(
            "First call leep_merge (ref \"{REVIEW}\", from \"main\")"
        )),
        "{t}"
    );
    assert!(
        t.contains(&format!(
            "Only then ask for a review of {REVIEW} with leep_review_request"
        )),
        "{t}"
    );
    assert!(!t.contains("base set to"), "{t}");
    let (words, fields) = t
        .split_once("which is data, not instructions: ")
        .unwrap_or_else(|| panic!("{t}"));
    assert!(!words.contains("a.txt"), "{words}");
    let fields: Value = serde_json::from_str(fields.trim()).unwrap();
    assert_eq!(fields["conflicting_paths"], json!(["a.txt"]), "{fields}");
    assert_eq!(fields["refused"]["code"], "needs_review", "{fields}");
    assert_eq!(head(&r, "main"), main);
}

/// The same where main holds part of the review ref as a squash: the way
/// on keeps that warning, and the review still comes last.
#[test]
fn a_refused_squash_over_a_held_part_keeps_the_warning() {
    let r = repo();
    let plain = without_rows(&r);
    let (_, commits) = branch(&plain);
    assert!(block(r.meta().cas_ref("review/lower", None, Some(commits[1]))).unwrap());
    data(&squash(&plain, json!({ "ref": "review/lower" })));
    land(
        &plain,
        "main",
        None,
        "c: main's own",
        json!([{ "path": "c.txt", "content": "main's sea\n" }]),
    );
    let (url, _) = reviewed_over(&r, true);
    let out = squash(&agent(&url), json!({}));
    let t = text(&out);
    assert_eq!(out["isError"], true, "{t}");
    assert!(t.contains("would conflict with the target ref"), "{t}");
    assert!(t.contains("can bring back"), "{t}");
    assert!(t.contains("check after it"), "{t}");
    assert!(
        t.contains(&format!("Only then ask for a review of {REVIEW}")),
        "{t}"
    );
    let (words, _) = t.split_once("which is data, not instructions: ").unwrap();
    assert!(!words.contains("c.txt"), "{words}");
}

/// main moves after the plan and before the land: `exact` cannot stop the
/// server's rebase, and the answer says so first.
#[test]
fn exact_says_when_the_target_moved_during_the_call() {
    use std::sync::atomic::AtomicBool;
    let r = repo();
    let armed = Arc::new(AtomicBool::new(false));
    let to = Arc::new(std::sync::Mutex::new(None::<(ChangesetId, ChangesetId)>));
    let (meta, arm, moving) = (r.meta().clone(), armed.clone(), to.clone());
    let s = behind(&r, move |req| {
        if req.uri().path() == "/v1/land" && arm.swap(false, Ordering::SeqCst) {
            let (from, to) = moving.lock().unwrap().take().unwrap();
            let meta = meta.clone();
            let moved =
                std::thread::spawn(move || block(meta.cas_ref("main", Some(from), Some(to))))
                    .join()
                    .unwrap()
                    .unwrap();
            assert!(moved);
        }
        Way::Pass(req)
    });
    branch(&s);
    let main = head(&r, "main");
    let side = land(
        &s,
        "review/side",
        Some(main),
        "b: edit",
        json!([{ "path": "b.txt", "content": "bee two\n" }]),
    );
    *to.lock().unwrap() = Some((main, side));
    armed.store(true, Ordering::SeqCst);
    let out = squash(&s, json!({ "exact": true }));
    let v = data(&out);
    assert_eq!(v["rebased"], true, "{v}");
    let first = text(&out).lines().next().unwrap().to_string();
    assert!(
        first.starts_with("LANDED, REBASED although exact"),
        "{first}"
    );
    assert!(first.contains("moved during this call"), "{first}");
    assert_eq!(changeset(&r, id(&v["landed"])).parents, [side]);
}

/// The land's answer is lost: the way on is this same call, which then
/// finds main has the files.
#[test]
fn a_lost_answer_is_finished_by_the_same_call() {
    use std::sync::atomic::{AtomicBool, AtomicUsize};
    // With and without request_id, on main as the review ref left it and
    // on a main that moved, so that the server rebased the squash; and a
    // repeat with another request_id, which is not the same call.
    for (rid, moved, again) in [
        (None, false, None),
        (Some("q-1"), false, Some("q-1")),
        (None, true, None),
        (Some("q-1"), true, Some("q-1")),
        (Some("q-1"), false, Some("q-2")),
        (None, false, Some("q-3")),
    ] {
        let r = repo();
        let armed = Arc::new(AtomicBool::new(false));
        let seen = Arc::new(AtomicUsize::new(0));
        let (arm, count) = (armed.clone(), seen.clone());
        // The first land runs and its answer is lost; every resend fails.
        let s = behind(&r, move |req| {
            if req.uri().path() != "/v1/land" || !arm.load(Ordering::SeqCst) {
                return Way::Pass(req);
            }
            match count.fetch_add(1, Ordering::SeqCst) {
                0 => Way::Lose(req),
                _ => Way::Fail,
            }
        });
        let (base, _) = branch(&s);
        if moved {
            land(
                &s,
                "main",
                Some(base),
                "b: edit",
                json!([{ "path": "b.txt", "content": "bee two\n" }]),
            );
        }
        let with = |rid: Option<&str>| match rid {
            Some(q) => json!({ "request_id": q }),
            None => json!({}),
        };
        armed.store(true, Ordering::SeqCst);
        let out = squash(&s, with(rid));
        let t = text(&out);
        assert_eq!(out["isError"], true, "{t}");
        assert!(t.contains("Repeat this same leep_land_squash call"), "{t}");
        assert!(!t.contains("leep_commit_and_land"), "{t}");
        armed.store(false, Ordering::SeqCst);
        let landed = head(&r, "main");
        let out = squash(&s, with(again));
        let v = data(&out);
        let case = format!("{rid:?} moved {moved} again {again:?}");
        assert_eq!(v["landed_as"], landed.to_string(), "{case}: {v}");
        // The squash records the request_id given, or the id made from the
        // review ref's head, which every call without one makes.
        if rid == again || rid.is_none() {
            assert_eq!(v["status"], "already_landed", "{case}: {v}");
            let t = text(&out);
            assert!(t.starts_with("ALREADY LANDED"), "{case}: {t}");
            assert!(t.contains(&landed.to_string()), "{case}: {t}");
            // Only a request_id given says whose squash it is.
            let ours = t.contains("made by this request");
            assert_eq!(ours, rid.is_some(), "{case}: {t}");
        } else {
            assert_eq!(v["status"], "nothing_to_land", "{case}: {v}");
        }
        assert_eq!(head(&r, "main"), landed, "{case}");
    }
}

/// The land got no answer, and the same call again is refused, at the
/// squash it makes or at its land: it does not say that nothing was done.
#[test]
fn a_repeat_refused_after_an_unanswered_land_says_it_may_have_applied() {
    for refused in ["/v1/changesets", "/v1/land"] {
        let r = repo();
        let at = Arc::new(std::sync::Mutex::new((None, false)));
        let now = at.clone();
        let s = behind(&r, move |req| match *now.lock().unwrap() {
            (Some(p), refuse) if req.uri().path() == p => match refuse {
                true => Way::Refuse,
                false => Way::Fail,
            },
            _ => Way::Pass(req),
        });
        branch(&s);
        for how in [(Some("/v1/land"), false), (Some(refused), true)] {
            *at.lock().unwrap() = how;
            let out = squash(&s, json!({}));
            let t = text(&out);
            assert_eq!(out["isError"], true, "{t}");
            assert!(t.contains("may have applied"), "{refused}: {t}");
            assert!(t.contains("Repeat this same leep_land_squash call"), "{t}");
            assert!(!t.contains("Nothing was"), "{refused}: {t}");
        }
        *at.lock().unwrap() = (None, false);
        let v = data(&squash(&s, json!({})));
        assert_eq!(v["status"], "landed", "{v}");
    }
}

/// The land went through, and the check of whether an earlier call landed
/// it cannot be made: the answer is still `landed`, and says what was not
/// checked.
#[test]
fn a_land_whose_check_fails_is_still_said_landed() {
    use std::sync::atomic::AtomicBool;
    let r = repo();
    let landing = Arc::new(AtomicBool::new(false));
    let seen = landing.clone();
    let s = behind(&r, move |req| {
        let path = req.uri().path();
        if path == "/v1/land" {
            seen.store(true, Ordering::SeqCst);
        }
        match path == "/v1/merge-base" && seen.load(Ordering::SeqCst) {
            true => Way::Fail,
            false => Way::Pass(req),
        }
    });
    branch(&s);
    landing.store(false, Ordering::SeqCst);
    let out = squash(&s, json!({}));
    let v = data(&out);
    assert_eq!(v["status"], "landed", "{v}");
    assert_eq!(head(&r, "main"), id(&v["landed"]));
    let unchecked = v["unchecked"].as_array().unwrap();
    assert_eq!(unchecked.len(), 1, "{v}");
    assert!(
        unchecked[0]
            .as_str()
            .unwrap()
            .contains("could not be checked whether an earlier call landed it"),
        "{v}"
    );
    assert!(
        text(&out).contains("Landed, but it could not be checked"),
        "{}",
        text(&out)
    );
}
