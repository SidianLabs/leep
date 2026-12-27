//! `leep review request`, `inbox` and `cancel` against a small mock of
//! `/v1/review-requests` (ADR 0086).

use std::net::TcpListener;
use std::sync::{Arc, Mutex};

use axum::extract::{Path, Query, State};
use axum::http::StatusCode;
use axum::routing::{get, post};
use axum::{Json, Router};
use leep_cli::cache::Cache;
use leep_cli::client::Client;
use leep_cli::commands::review_request::{self, CancelArgs, InboxArgs, RequestArgs};
use leep_cli::commands::Remote;
use leep_cli::error::ErrorKind;
use leep_core::api::*;
use leep_core::{ChangesetId, Hash};

#[derive(Default)]
struct Data {
    requests: Vec<ReviewRequest>,
    /// Raw query strings of every listing.
    queries: Vec<Vec<(String, String)>>,
    /// Who has approved each request's changeset, by request id.
    approved: std::collections::HashMap<u64, Vec<String>>,
    /// Takes `requester=me` as the caller, `ada`, as a current server does,
    /// and lists the feature in `/v1/ready`.
    takes_me: bool,
    /// `GET /v1/whoami` calls.
    whoami: usize,
    /// Plays a ref that requires no review: rhea's verdict comes at this
    /// many review-status asks (`usize::MAX`: never). `None`: approved.
    verdict_at: Option<usize>,
    /// `GET .../review-status` calls.
    status_asks: usize,
}

type Shared = Arc<Mutex<Data>>;

/// The request's id on every answer, as leep-server sends it: what marks
/// an answer as the server's own rather than a gateway's.
async fn echo_request_id(
    req: axum::extract::Request,
    next: axum::middleware::Next,
) -> axum::response::Response {
    let id = req.headers().get("x-request-id").cloned();
    let mut resp = next.run(req).await;
    if let Some(id) = id {
        resp.headers_mut().entry("x-request-id").or_insert(id);
    }
    resp
}

/// Plays a server where the token is `ada`, and `rhea` owns everything.
fn start(with_endpoints: bool) -> (String, Shared) {
    let data: Shared = Arc::default();
    let mut app = Router::new()
        .route(
            "/v1/whoami",
            get(|State(d): State<Shared>| async move {
                d.lock().unwrap().whoami += 1;
                Json(WhoAmIResponse {
                    name: Some("ada".into()),
                    role: Some("write".into()),
                    author: None,
                    kind: None,
                    checks: vec![],
                    ..Default::default()
                })
            }),
        )
        .route(
            "/v1/ready",
            get(|State(d): State<Shared>| async move {
                let features: Vec<&str> = if d.lock().unwrap().takes_me {
                    vec![FEATURE_REVIEW_REQUESTS_ME]
                } else {
                    vec![]
                };
                Json(serde_json::json!({ "status": "ready", "features": features }))
            }),
        );
    if with_endpoints {
        app = app
            .route("/v1/review-requests", get(list).post(create))
            .route("/v1/review-requests/{id}/withdraw", post(withdraw))
            .route("/v1/changesets/{id}/review-status", get(approved));
    }
    let app = app
        .with_state(data.clone())
        .layer(axum::middleware::from_fn(echo_request_id));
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
    (format!("http://{addr}"), data)
}

fn entry(r: &ReviewRequest) -> ReviewRequestEntry {
    ReviewRequestEntry {
        request: r.clone(),
        created_by: Some(CreatedBy {
            principal: r.requester.clone(),
            timestamp: 1,
        }),
        title: Some("a change".into()),
        approved_by: Default::default(),
        rejected_by: Default::default(),
        paths: Default::default(),
        changed: 0,
        outcome: None,
        verdicts: Vec::new(),
        closed_reason: None,
        superseded_by: None,
    }
}

async fn create(
    State(d): State<Shared>,
    Json(req): Json<CreateReviewRequest>,
) -> Json<CreateReviewRequestResponse> {
    let mut d = d.lock().unwrap();
    let reviewers = if req.reviewers.is_empty() {
        vec!["rhea".to_string()]
    } else {
        req.reviewers
    };
    if let Some(r) = d
        .requests
        .iter()
        .find(|r| r.changeset == req.changeset && r.reviewers == reviewers)
    {
        return Json(CreateReviewRequestResponse {
            request: entry(r),
            existing: true,
        });
    }
    let r = ReviewRequest {
        id: d.requests.len() as u64 + 1,
        changeset: req.changeset,
        target_ref: req.target_ref,
        requester: "ada".into(),
        reviewers,
        message: req.message,
        // Now, as a server stamps it: `inbox --mine` lists the last day.
        created: std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_secs() as i64,
        state: ReviewRequestState::Open,
        closed: None,
        landed_as: None,
    };
    d.requests.push(r.clone());
    Json(CreateReviewRequestResponse {
        request: entry(&r),
        existing: false,
    })
}

async fn list(
    State(d): State<Shared>,
    Query(q): Query<Vec<(String, String)>>,
) -> Json<ReviewRequestsResponse> {
    let mut d = d.lock().unwrap();
    d.queries.push(q.clone());
    let mut me = None;
    let q: Vec<(String, String)> = q
        .into_iter()
        .map(|(k, v)| {
            if d.takes_me && v == "me" && (k == "requester" || k == "reviewer") {
                me = Some("ada".to_string());
                (k, "ada".to_string())
            } else {
                (k, v)
            }
        })
        .collect();
    let get = |k: &str| q.iter().find(|(n, _)| n == k).map(|(_, v)| v.clone());
    let limit: usize = get("limit").map_or(50, |l| l.parse().unwrap());
    let before: Option<u64> = get("before").map(|b| b.parse().unwrap());
    let mut requests: Vec<ReviewRequestEntry> = d
        .requests
        .iter()
        .rev()
        .filter(|r| before.is_none_or(|b| r.id < b))
        .filter(|r| get("reviewer").is_none_or(|x| r.reviewers.contains(&x)))
        .filter(|r| get("requester").is_none_or(|x| r.requester == x))
        .filter(|r| get("open").is_none() || r.state == ReviewRequestState::Open)
        .map(|r| ReviewRequestEntry {
            approved_by: d.approved.get(&r.id).cloned().unwrap_or_default(),
            ..entry(r)
        })
        .collect();
    // Paged as the server pages, newest first.
    let next = (requests.len() > limit).then(|| requests[limit - 1].request.id);
    requests.truncate(limit);
    Json(ReviewRequestsResponse { me, requests, next })
}

/// Every changeset is approved here, unless `verdict_at` plays a ref that
/// requires no review, where rhea answers late.
async fn approved(
    State(d): State<Shared>,
    Path(id): Path<ChangesetId>,
) -> Json<ReviewStatusResponse> {
    let mut d = d.lock().unwrap();
    d.status_asks += 1;
    let (approved, paths, review_required) = match d.verdict_at {
        None => (true, vec![], None),
        Some(at) => {
            let approved = d.status_asks >= at;
            let path = PathReview {
                path: leep_core::RepoPath::new("README.md").unwrap(),
                rule: if approved { "owner" } else { "pending" }.into(),
                owners: vec!["rhea".into()],
                approved_by: if approved {
                    vec!["rhea".into()]
                } else {
                    vec![]
                },
                rejected_by: vec![],
                carried_from: None,
                carried_rule: None,
                carry: None,
                owners_files: vec![],
                carry_source: None,
                unreadable_by: vec![],
                approvable: Some(true),
            };
            (approved, vec![path], Some(false))
        }
    };
    Json(ReviewStatusResponse {
        review_required,
        changeset: id,
        target_ref: "main".into(),
        approved,
        paths,
        on_refs: vec![],
        refused: None,
        origins: vec![],
    })
}

async fn withdraw(
    State(d): State<Shared>,
    Path(id): Path<u64>,
) -> Result<Json<ReviewRequestEntry>, (StatusCode, Json<ErrorResponse>)> {
    let mut d = d.lock().unwrap();
    let Some(r) = d.requests.iter_mut().find(|r| r.id == id) else {
        return Err((
            StatusCode::NOT_FOUND,
            Json(ErrorResponse::new("review request not found").with_code("not_found")),
        ));
    };
    if r.state == ReviewRequestState::Open {
        r.state = ReviewRequestState::Withdrawn;
        r.closed = Some(1_760_000_001);
    }
    Ok(Json(entry(r)))
}

fn id(n: u8) -> ChangesetId {
    ChangesetId(Hash::of_blob(&[n]))
}

struct Env {
    client: Client,
    cache: Cache,
    _dir: tempfile::TempDir,
}

impl Env {
    fn new(url: &str) -> Env {
        let dir = tempfile::tempdir().unwrap();
        Env {
            client: Client::with_token(url, Some("tok-ada")),
            cache: Cache::new(dir.path()),
            _dir: dir,
        }
    }

    fn remote(&self, json: bool) -> Remote<'_> {
        Remote {
            client: &self.client,
            cache: &self.cache,
            base: Some(id(9)),
            target_ref: "main",
            json,
        }
    }
}

fn ask(rev: &str, to: &[&str], msg: Option<&str>) -> RequestArgs {
    RequestArgs {
        rev: rev.into(),
        to: to.iter().map(|s| s.to_string()).collect(),
        message: msg.into_iter().map(Into::into).collect(),
        target_ref: None,
        wait: None,
    }
}

fn inbox(mine: bool, all: bool) -> InboxArgs {
    InboxArgs {
        mine,
        all,
        open: false,
        by: None,
        limit: None,
        since: None,
        wait: None,
    }
}

#[test]
fn request_inbox_and_cancel() {
    let (url, data) = start(true);
    let env = Env::new(&url);
    let r = env.remote(false);

    // `@` is the working copy's base; no `--to` asks the server's default.
    assert_eq!(
        review_request::request(&r, &ask("@", &[], Some("please"))).unwrap(),
        0
    );
    let full = id(1).to_string();
    assert_eq!(
        review_request::request(&r, &ask(&full, &["bo", "cy"], None)).unwrap(),
        0
    );
    // Asking again is answered with the same request.
    assert_eq!(
        review_request::request(&r, &ask("@", &[], None)).unwrap(),
        0
    );
    {
        let d = data.lock().unwrap();
        assert_eq!(d.requests.len(), 2);
        let first = &d.requests[0];
        assert_eq!(
            (
                first.changeset,
                first.target_ref.as_str(),
                first.message.as_str()
            ),
            (id(9), "main", "please")
        );
        assert_eq!(first.reviewers, ["rhea"]);
        assert_eq!(d.requests[1].reviewers, ["bo", "cy"]);
    }

    // The inbox asks for the caller's name; --mine for what it made.
    assert_eq!(review_request::inbox(&r, &inbox(false, false)).unwrap(), 0);
    assert_eq!(
        review_request::inbox(&env.remote(true), &inbox(true, true)).unwrap(),
        0
    );
    {
        let d = data.lock().unwrap();
        let pairs = |i: usize| -> Vec<(&str, &str)> {
            d.queries[i]
                .iter()
                .map(|(k, v)| (k.as_str(), v.as_str()))
                .collect()
        };
        // The inbox asks for its limit, so it knows when to read on past
        // requests the caller already answered.
        assert_eq!(
            pairs(0),
            [("reviewer", "ada"), ("open", "true"), ("limit", "50")]
        );
        assert_eq!(pairs(1), [("requester", "ada"), ("limit", "50")]);
    }

    assert_eq!(
        review_request::cancel(&r, &CancelArgs { id: 2 }).unwrap(),
        0
    );
    assert_eq!(
        data.lock().unwrap().requests[1].state,
        ReviewRequestState::Withdrawn
    );
    // Cancelling again reports what it is; an unknown number is not found.
    assert_eq!(
        review_request::cancel(&r, &CancelArgs { id: 2 }).unwrap(),
        0
    );
    let e = review_request::cancel(&r, &CancelArgs { id: 77 }).unwrap_err();
    assert_eq!(e.kind(), ErrorKind::NotFound, "{e}");
}

/// `--mine` lists open requests of the last day: an older one, and every
/// one after it in the newest-first listing, is left out and said to be.
#[test]
fn mine_lists_recent_requests() {
    let (url, data) = start(true);
    let env = Env::new(&url);
    let r = env.remote(false);
    let full = id(1).to_string();
    review_request::request(&r, &ask("@", &[], None)).unwrap();
    review_request::request(&r, &ask(&full, &["bo"], None)).unwrap();
    let now = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap()
        .as_secs() as i64;
    // The newer request was made just now, the first long ago.
    data.lock().unwrap().requests[0].created = 1_760_000_000;
    let day = Some(now - 86_400);
    let (resp, _, older) = review_request::recent_requests(
        &env.client,
        &mut review_request::Me::Named("ada".into()),
        true,
        false,
        50,
        day,
    )
    .unwrap();
    let ids: Vec<u64> = resp.requests.iter().map(|e| e.request.id).collect();
    assert_eq!(ids, [2]);
    assert!(older);
    assert_eq!(resp.next, None);
    let (resp, _, older) = review_request::recent_requests(
        &env.client,
        &mut review_request::Me::Named("ada".into()),
        true,
        false,
        50,
        None,
    )
    .unwrap();
    assert_eq!(resp.requests.len(), 2);
    assert!(!older);
    // The command itself, with its default window.
    assert_eq!(review_request::inbox(&r, &inbox(true, false)).unwrap(), 0);
}

/// A server from before ADR 0086 has no such endpoint: the CLI says so
/// instead of a bare 404.
#[test]
fn an_older_server_is_named_as_such() {
    let (url, _) = start(false);
    let env = Env::new(&url);
    let r = env.remote(false);
    for e in [
        review_request::request(&r, &ask("@", &[], None)).unwrap_err(),
        review_request::inbox(&r, &inbox(false, false)).unwrap_err(),
    ] {
        assert!(
            e.to_string().contains("does not take review requests"),
            "{e}"
        );
        assert_eq!(e.exit_code(), 1);
    }
}

fn leep(url: &str, args: &[&str]) -> std::process::Output {
    let dir = tempfile::tempdir().unwrap();
    let mut c = std::process::Command::new(env!("CARGO_BIN_EXE_leep"));
    for (k, _) in std::env::vars() {
        if k.starts_with("LEEP_") {
            c.env_remove(k);
        }
    }
    c.current_dir(dir.path())
        .env("LEEP_CACHE_DIR", dir.path().join("cache"))
        .env("LEEP_TOKEN", "tok-ada")
        .env("NO_COLOR", "1")
        .args(["--server", url])
        .args(args)
        .output()
        .unwrap()
}

/// The inbox is what still waits for you: a request you approved leaves it
/// (until you withdraw), `--all` brings it back marked, and the requester's
/// view names who approved.
#[test]
fn the_inbox_hides_what_you_already_answered() {
    let (url, data) = start(true);
    let env = Env::new(&url);
    let r = env.remote(false);
    let one = id(1).to_string();
    let two = id(2).to_string();
    review_request::request(&r, &ask(&one, &["ada"], None)).unwrap();
    review_request::request(&r, &ask(&two, &["ada"], None)).unwrap();
    data.lock()
        .unwrap()
        .approved
        .insert(1, vec!["ada".into(), "rhea".into()]);

    let text = |o: std::process::Output| {
        assert!(o.status.success(), "{}", String::from_utf8_lossy(&o.stderr));
        String::from_utf8(o.stdout).unwrap()
    };
    let inbox = text(leep(&url, &["review", "inbox"]));
    assert!(inbox.starts_with("#2 open"), "{inbox}");
    assert!(!inbox.contains("#1 "), "{inbox}");
    assert!(
        inbox.ends_with(
            "(1 request you already answered not shown; `leep review inbox --all` shows them)\n"
        ),
        "{inbox}"
    );
    let json: ReviewRequestsResponse =
        serde_json::from_str(&text(leep(&url, &["--json", "review", "inbox"]))).unwrap();
    assert_eq!(json.requests.len(), 1);

    let all = text(leep(&url, &["review", "inbox", "--all"]));
    assert!(
        all.contains("#1 approved") && all.contains("approved by you, rhea"),
        "{all}"
    );
    let mine = text(leep(&url, &["review", "inbox", "--mine"]));
    // The requester sees the same answers; here she is a reviewer too.
    assert!(mine.contains("approved by you, rhea"), "{mine}");
    assert!(mine.contains("#2 open"), "{mine}");

    // Everything answered: the empty inbox still says how to see them.
    data.lock().unwrap().approved.insert(2, vec!["ada".into()]);
    let inbox = text(leep(&url, &["review", "inbox"]));
    assert!(
        inbox.starts_with("No review requests are waiting for you.\n(2 requests you already"),
        "{inbox}"
    );
}

/// `review request --wait` asks, then waits as `review status --wait`.
#[test]
fn request_wait_delegates_to_status_wait() {
    let (url, _data) = start(true);
    let one = id(1).to_string();
    for args in [
        vec!["review", "request", one.as_str(), "--wait=1"],
        vec!["review", "request", one.as_str(), "--wait", "1"],
        vec!["review", "request", "--wait", "1", one.as_str()],
        // A bare `--wait` before the revision leaves it the revision.
        vec!["review", "request", "--wait", one.as_str()],
    ] {
        let out = leep(&url, &args);
        assert_eq!(out.status.code(), Some(0), "{args:?}: {out:?}");
        let stdout = String::from_utf8_lossy(&out.stdout);
        assert!(stdout.contains("review of"), "{stdout}");
        assert!(!stdout.contains("waits for the verdict"), "{stdout}");
        assert!(stdout.contains(": approved\n"), "{stdout}");
    }
}

/// `review inbox --wait` answers as soon as something waits (exit 0), and
/// exits 7 (nothing yet, not an error) when the time runs out with nothing.
/// `--wait SECS` with a space works as `--wait=SECS`.
#[test]
fn inbox_wait_returns_once_something_waits_or_times_out() {
    let (url, _data) = start(true);
    let started = std::time::Instant::now();
    let out = leep(&url, &["review", "inbox", "--wait", "1"]);
    assert_eq!(out.status.code(), Some(7), "{out:?}");
    assert!(started.elapsed() >= std::time::Duration::from_secs(1));
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(stderr.contains("timed out after"), "{stderr}");
    let stdout = String::from_utf8_lossy(&out.stdout);
    assert!(
        stdout.starts_with("No review requests are waiting for you."),
        "{stdout}"
    );

    let env = Env::new(&url);
    review_request::request(&env.remote(false), &ask(&id(3).to_string(), &["ada"], None)).unwrap();
    let out = leep(&url, &["review", "inbox", "--wait=30"]);
    assert_eq!(out.status.code(), Some(0), "{out:?}");
    assert!(String::from_utf8_lossy(&out.stdout).starts_with("#1 open"));
    let out = leep(&url, &["review", "inbox", "--wait", "30s"]);
    assert_eq!(out.status.code(), Some(0), "{out:?}");
}

/// `inbox --wait` asks the server to hold the listing until a request
/// arrives (`wait`, at most 30 s an ask) and to leave out what the caller
/// answered (`unanswered`); a plain inbox asks for neither. This mock, like
/// an older server, ignores both, and the CLI filters as before.
#[test]
fn inbox_wait_long_polls_the_server() {
    let (url, data) = start(true);
    let env = Env::new(&url);
    review_request::request(&env.remote(false), &ask(&id(3).to_string(), &["ada"], None)).unwrap();
    let out = leep(&url, &["review", "inbox", "--wait=600"]);
    assert_eq!(out.status.code(), Some(0), "{out:?}");
    let has = |q: &[(String, String)], k: &str, v: &str| q.iter().any(|(a, b)| a == k && b == v);
    let q = data.lock().unwrap().queries.last().cloned().unwrap();
    assert!(
        has(&q, "wait", "30") && has(&q, "unanswered", "true"),
        "{q:?}"
    );
    assert!(has(&q, "reviewer", "ada"), "{q:?}");
    let out = leep(&url, &["review", "inbox", "--wait=5"]);
    assert_eq!(out.status.code(), Some(0), "{out:?}");
    let q = data.lock().unwrap().queries.last().cloned().unwrap();
    assert!(has(&q, "wait", "5"), "{q:?}");
    let _ = leep(&url, &["review", "inbox", "--mine", "--wait=5"]);
    let q = data.lock().unwrap().queries.last().cloned().unwrap();
    assert!(
        has(&q, "wait", "5") && !q.iter().any(|(k, _)| k == "unanswered"),
        "{q:?}"
    );
    let _ = leep(&url, &["review", "inbox"]);
    let q = data.lock().unwrap().queries.last().cloned().unwrap();
    assert!(
        !q.iter().any(|(k, _)| k == "wait" || k == "unanswered"),
        "{q:?}"
    );
}

/// Listing as the caller (`requester=me`): a server that takes it names the
/// caller and is asked once; one that read `me` as a name (no `me` in the
/// answer) is asked who this is, and the listing is made again by name.
#[test]
fn me_is_named_by_the_server_or_by_whoami() {
    for takes_me in [true, false] {
        let (url, data) = start(true);
        data.lock().unwrap().takes_me = takes_me;
        let env = Env::new(&url);
        let r = env.remote(false);
        review_request::request(&r, &ask("@", &[], None)).unwrap();
        data.lock().unwrap().queries.clear();
        let mut me = review_request::Me::Caller;
        let (resp, _, _) =
            review_request::recent_requests(&env.client, &mut me, true, false, 50, None).unwrap();
        assert_eq!(resp.requests.len(), 1, "takes_me {takes_me}");
        assert_eq!(me, review_request::Me::Named("ada".into()));
        let asked: Vec<String> = data
            .lock()
            .unwrap()
            .queries
            .iter()
            .map(|q| {
                q.iter()
                    .find(|(k, _)| k == "requester")
                    .map(|(_, v)| v.clone())
                    .unwrap()
            })
            .collect();
        let want: &[&str] = if takes_me { &["me"] } else { &["me", "ada"] };
        assert_eq!(asked, want, "takes_me {takes_me}");
    }
}

/// `Me::of` asks for the caller by `me` only where the server lists the
/// feature, without `whoami`; elsewhere it asks `whoami` for the name.
#[test]
fn me_of_follows_the_servers_features() {
    for takes_me in [true, false] {
        let (url, data) = start(true);
        data.lock().unwrap().takes_me = takes_me;
        let env = Env::new(&url);
        let r = env.remote(false);
        review_request::request(&r, &ask("@", &[], None)).unwrap();
        {
            let mut d = data.lock().unwrap();
            d.queries.clear();
            d.whoami = 0;
        }
        let mut me = review_request::Me::of(&env.client).unwrap().unwrap();
        let want = if takes_me {
            review_request::Me::Caller
        } else {
            review_request::Me::Named("ada".into())
        };
        assert_eq!(me, want, "takes_me {takes_me}");
        let (resp, _, _) =
            review_request::recent_requests(&env.client, &mut me, true, false, 50, None).unwrap();
        assert_eq!(resp.requests.len(), 1);
        let d = data.lock().unwrap();
        assert_eq!(d.whoami, usize::from(!takes_me), "takes_me {takes_me}");
        let asked: Vec<&str> = d
            .queries
            .iter()
            .filter_map(|q| q.iter().find(|(k, _)| k == "requester"))
            .map(|(_, v)| v.as_str())
            .collect();
        let want: &[&str] = if takes_me { &["me"] } else { &["ada"] };
        assert_eq!(asked, want, "takes_me {takes_me}");
    }
}

/// On a ref that requires no review, `review request --wait` still waits
/// for the reviewers' verdict: a script reads its exit 0 as approved.
#[test]
fn request_wait_on_a_ref_that_requires_no_review_waits_for_the_verdict() {
    let (url, data) = start(true);
    let env = Env::new(&url);
    let r = env.remote(true);
    let waiting = |secs| RequestArgs {
        wait: Some(secs),
        ..ask("@", &[], None)
    };

    // No verdict: it does not end before the limit, and says nothing yet.
    data.lock().unwrap().verdict_at = Some(usize::MAX);
    let start = std::time::Instant::now();
    assert_eq!(
        review_request::request(&r, &waiting(3)).unwrap(),
        leep_cli::error::exit::NOTHING_YET
    );
    assert!(start.elapsed() >= std::time::Duration::from_secs(3));
    assert!(data.lock().unwrap().status_asks >= 2);

    // The verdict comes at the second ask: it waits for it, and ends with it.
    {
        let mut d = data.lock().unwrap();
        d.status_asks = 0;
        d.verdict_at = Some(2);
    }
    assert_eq!(review_request::request(&r, &waiting(60)).unwrap(), 0);
    assert_eq!(data.lock().unwrap().status_asks, 2);
}

/// `--open` lists every open request, whoever made it; `--by NAME` those
/// NAME and its agents made, and not those of a name that only starts the
/// same (`adam`). Both ask the server for open requests by no name.
#[test]
fn open_and_by_list_the_teams_requests() {
    let (url, data) = start(true);
    let env = Env::new(&url);
    let r = env.remote(false);
    let who = ["ada", "ada/w1", "ada/w1/w2", "adam", "bo", "ada/w3"];
    for n in 1..=who.len() as u8 {
        review_request::request(&r, &ask(&id(n).to_string(), &["cy"], None)).unwrap();
    }
    {
        let mut d = data.lock().unwrap();
        for (req, name) in d.requests.iter_mut().zip(who) {
            req.requester = name.into();
        }
        // Closed: left out unless --all.
        d.requests[5].state = ReviewRequestState::Withdrawn;
        d.queries.clear();
    }
    let requesters = |args: &[&str]| -> Vec<String> {
        let mut all = vec!["--json", "review", "inbox"];
        all.extend(args);
        let out = leep(&url, &all);
        assert!(
            out.status.success(),
            "{}",
            String::from_utf8_lossy(&out.stderr)
        );
        let v: serde_json::Value = serde_json::from_slice(&out.stdout).unwrap();
        v["requests"]
            .as_array()
            .unwrap()
            .iter()
            .map(|e| e["requester"].as_str().unwrap().to_string())
            .collect()
    };
    assert_eq!(
        requesters(&["--open"]),
        ["bo", "adam", "ada/w1/w2", "ada/w1", "ada"]
    );
    assert_eq!(requesters(&["--by", "ada"]), ["ada/w1/w2", "ada/w1", "ada"]);
    assert_eq!(requesters(&["--by", "ada/w1"]), ["ada/w1/w2", "ada/w1"]);
    assert_eq!(
        requesters(&["--by", "ada", "--all"]),
        ["ada/w3", "ada/w1/w2", "ada/w1", "ada"]
    );
    assert_eq!(requesters(&["--open", "-n", "2"]), ["bo", "adam"]);
    for q in &data.lock().unwrap().queries {
        assert!(
            !q.iter().any(|(k, _)| k == "requester" || k == "reviewer"),
            "{q:?}"
        );
    }
    let out = leep(&url, &["review", "inbox", "--by", "cy"]);
    assert!(String::from_utf8_lossy(&out.stdout)
        .contains("No open review requests by cy or its agents."));
    let out = leep(&url, &["review", "inbox", "--open", "--mine"]);
    assert_eq!(out.status.code(), Some(2));
}

/// `--by` reads ten pages at most: finding none there, it says how many it
/// read, not that there are none.
#[test]
fn by_that_stops_at_its_page_limit_says_what_it_read() {
    let (url, data) = start(true);
    let env = Env::new(&url);
    let r = env.remote(false);
    review_request::request(&r, &ask(&id(1).to_string(), &["cy"], None)).unwrap();
    {
        let mut d = data.lock().unwrap();
        d.requests[0].requester = "ada".into();
        let first = d.requests[0].clone();
        for n in 2..=520u64 {
            let mut r = first.clone();
            r.id = n;
            r.requester = "bo".into();
            d.requests.push(r);
        }
    }
    let out = leep(&url, &["review", "inbox", "--by", "ada"]);
    let text = String::from_utf8_lossy(&out.stdout);
    assert!(
        text.contains("No open review requests by ada or its agents among the newest 500 read."),
        "{text}"
    );
    assert!(text.contains("a larger -n reads larger pages"), "{text}");
    let out = leep(&url, &["review", "inbox", "--by", "ada", "-n", "60"]);
    let text = String::from_utf8_lossy(&out.stdout);
    assert!(text.contains("ada"), "{text}");
    assert!(!text.contains("No open"), "{text}");
    let out = leep(&url, &["review", "inbox", "--by", "ada", "-n", "500"]);
    let text = String::from_utf8_lossy(&out.stdout);
    assert!(!text.contains("No open"), "{text}");
}
