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
    // Landed: the same call has nothing to land.
    let again = data(&squash(&s, json!({})));
    assert_eq!(again["status"], "nothing_to_land", "{again}");
    assert_eq!(head(&r, "main"), landed);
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
    let r = repo();
    let guarded = r
        .clone()
        .with_land_policy(Arc::new(RequireReview::new(service.clone(), policy.refs)));
    let url = serve(leep_server::router_with_review(
        guarded,
        leep_server::DEFAULT_MAX_BODY_BYTES,
        Some(auth),
        None,
        Some(service),
    ));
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
    (r, url, approve)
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
