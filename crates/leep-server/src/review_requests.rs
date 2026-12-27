//! `/v1/review-requests` (ADR 0086): ask for a review, list what waits for
//! a reviewer, and close requests when their changesets land.
//!
//! Identities are token names, as for reviews: the requester is the
//! authenticated principal, and reviewers must be tokens that may review.
//! The repository logic is in `leep_derive` (`review_requests.rs`).

use std::collections::{BTreeSet, HashSet};
use std::time::Duration;

use axum::body::Bytes;
use axum::extract::{Path, Query, Request, State};
use axum::http::StatusCode;
use axum::response::{IntoResponse, Response};
use axum::{Extension, Json};
use leep_core::api::{
    error_code, CreateReviewRequest, CreateReviewRequestResponse, LandResponse, RequestVerdict,
    ReviewOutcome, ReviewRequestEntry, ReviewRequestsResponse,
};
use leep_core::review::Verdict;
use leep_core::review_request::{
    NewReviewRequest, ReviewRequestFilter, ReviewRequestState, TOO_MANY_REQUESTS_MARKER,
};
use leep_core::store::unix_now;
use leep_core::{ChangesetId, Error};
use leep_derive::addressed::MAX_ADDRESSED;
use leep_derive::Repo;
use serde::Deserialize;

use crate::{auth, parse_json, ApiResult, Cfg, S};

const NEEDS_AUTH: &str =
    "review requests need authentication (start the server with --tokens-file)";

/// Default and largest page of a listing.
const DEFAULT_LIMIT: usize = 50;
const MAX_LIMIT: usize = 500;

/// How long closing a land's requests may take before it is left to the
/// next listing.
const CLOSE_TIMEOUT: Duration = Duration::from_secs(10);

/// The route.
const PATH: &str = "/v1/review-requests";

/// How often a waiting listing lists again even when this process opened
/// no request: requests opened through another server, verdicts withdrawn
/// (which bring a request back) and expiries wake nothing here.
const WAIT_RECHECK: Duration = Duration::from_secs(5);

pub(crate) async fn create(
    State(repo): S,
    Extension(config): Cfg,
    auth::MaybePrincipal(who): auth::MaybePrincipal,
    body: Bytes,
) -> ApiResult<Response> {
    let req: CreateReviewRequest = parse_json(&body)?;
    // The policy the request arrived under decides which missing refs may
    // be asked about (a protected ref's first land).
    let repo = repo.with_land_policy_replaced(config.land_policy.clone());
    let (Some(who), Some(tokens)) = (who, config.auth.as_ref()) else {
        return Err(Error::Invalid(NEEDS_AUTH.into()).into());
    };
    let may_review: HashSet<String> = tokens.reviewers().into_iter().collect();
    for name in &req.reviewers {
        if name == &who.name {
            return Err(Error::Invalid(format!(
                "{name} cannot be asked to review its own request"
            ))
            .into());
        }
        // A delegated identity with the review grant (ADR 0112) reviews too.
        let delegated = match config.review.as_ref() {
            Some(s) if !may_review.contains(name) => s.may_review(&repo, name).await?,
            _ => false,
        };
        if !may_review.contains(name) && !delegated {
            return Err(Error::Invalid(format!(
                "{name:?} is not a reviewer on this server: reviewers are the names of write \
                 tokens that may review"
            ))
            .into());
        }
    }
    repo.get_changeset(req.changeset).await?;
    leep_core::refname::validate(&req.target_ref)?;
    // Up front, as a verdict would be refused (ADR 0113): asking the
    // author's own lineage gets a request nobody may answer.
    let author = repo
        .created_by_through_rebases(req.changeset)
        .await?
        .map(|c| c.principal);
    let siblings = crate::review_lineage::siblings(&config);
    if let Some(author) = &author {
        for name in &req.reviewers {
            if let Some(why) = crate::review_lineage::refusal_text(name, author, siblings) {
                return Ok(crate::review_lineage::forbidden(&why));
            }
        }
    }
    let mut reviewers = req.reviewers.clone();
    if reviewers.is_empty() {
        reviewers = default_reviewers(&repo, &config, &req, &who.name, &may_review).await?;
        // An owner of the author's lineage could never answer.
        if let Some(author) = &author {
            reviewers
                .retain(|r| crate::review_lineage::refusal_text(r, author, siblings).is_none());
        }
    }
    let rules = config.review.as_ref().map(|s| s.rules());
    let asked = repo
        .request_review(
            NewReviewRequest {
                changeset: req.changeset,
                target_ref: req.target_ref,
                requester: who.name.clone(),
                reviewers,
                message: req.message,
                created: unix_now(),
            },
            rules,
        )
        .await;
    let (request, existing) = match asked {
        Err(Error::Invalid(m)) if m.contains(TOO_MANY_REQUESTS_MARKER) => {
            return Ok(auth::reject(
                StatusCode::BAD_REQUEST,
                error_code::TOO_MANY_REVIEW_REQUESTS,
                &format!("invalid input: {m}"),
            ));
        }
        r => r?,
    };
    if !existing {
        metrics::counter!("leep_review_requests_created_total").increment(1);
    }
    Ok(Json(CreateReviewRequestResponse {
        request: entry(&repo, &config, request).await?,
        existing,
    })
    .into_response())
}

/// The owners of the paths `req.changeset` still needs approved on its ref
/// (pending or rejected), as review status judges them now, who may review
/// and are not the requester. Empty, meaning any reviewer, when no such
/// path has an owner.
async fn default_reviewers(
    repo: &Repo,
    config: &crate::reload::RuntimeConfig,
    req: &CreateReviewRequest,
    requester: &str,
    may_review: &HashSet<String>,
) -> ApiResult<Vec<String>> {
    let Some(service) = config.review.as_ref() else {
        return Ok(Vec::new());
    };
    let status = service
        .status(repo, req.changeset, &req.target_ref, false, &[])
        .await?;
    let owners: BTreeSet<String> = status
        .paths
        .iter()
        .filter(|p| p.rule == "pending" || p.rule == "rejected")
        .flat_map(|p| p.owners.iter())
        .filter(|o| o.as_str() != requester && may_review.contains(*o))
        .cloned()
        .collect();
    Ok(owners.into_iter().collect())
}

async fn entry(
    repo: &Repo,
    config: &crate::reload::RuntimeConfig,
    r: leep_core::review_request::ReviewRequest,
) -> ApiResult<ReviewRequestEntry> {
    let mut v = entries(repo, config, vec![r]).await?;
    Ok(v.pop().expect("one entry per request"))
}

/// `reqs` as listed: with the changeset's creator and title, and who has
/// approved or rejected the changeset itself (ADR 0087), each read in one
/// batch for the page.
async fn entries(
    repo: &Repo,
    config: &crate::reload::RuntimeConfig,
    reqs: Vec<leep_core::review_request::ReviewRequest>,
) -> ApiResult<Vec<ReviewRequestEntry>> {
    let mut out = repo.review_request_entries(reqs).await?;
    let Some(service) = config.review.as_ref() else {
        return Ok(out);
    };
    let mut ids: Vec<ChangesetId> = out.iter().map(|e| e.request.changeset).collect();
    ids.sort();
    ids.dedup();
    let verdicts = service
        .reviews_of(repo, &ids, &mut Default::default())
        .await?;
    for e in &mut out {
        for r in verdicts.get(&e.request.changeset).into_iter().flatten() {
            match r.verdict {
                Verdict::Approve => e.approved_by.push(r.reviewer.clone()),
                Verdict::Reject => e.rejected_by.push(r.reviewer.clone()),
                Verdict::Withdrawn => continue,
            }
            let unreadable = crate::review::is_unreadable(r);
            let r = crate::review::listed(r.clone());
            e.verdicts.push(RequestVerdict {
                reviewer: r.reviewer,
                verdict: r.verdict,
                comment: r.comment,
                timestamp: r.timestamp,
                unreadable,
            });
        }
        e.approved_by.sort();
        e.rejected_by.sort();
        e.verdicts.sort_by(|a, b| a.reviewer.cmp(&b.reviewer));
        // Derived, not stored: a verdict does not close the request, which
        // stays open until it lands or is withdrawn (ADR 0121).
        e.outcome = Some(ReviewOutcome::of(
            &e.request.reviewers,
            &e.approved_by,
            &e.rejected_by,
        ));
    }
    Ok(out)
}

#[derive(Deserialize)]
pub(crate) struct ListQuery {
    reviewer: Option<String>,
    requester: Option<String>,
    changeset: Option<String>,
    #[serde(rename = "ref")]
    target_ref: Option<String>,
    state: Option<String>,
    open: Option<bool>,
    before: Option<u64>,
    limit: Option<usize>,
    /// With `reviewer`: leave out requests that reviewer already answered
    /// (approved or rejected), and requests open to any reviewer that
    /// someone answered.
    #[serde(default)]
    unanswered: bool,
    /// Seconds to wait, at most the events long-poll bound, for the page to
    /// list something; answered at once when it already does.
    wait: Option<f64>,
}

impl ListQuery {
    fn wait(&self) -> ApiResult<Duration> {
        match self.wait {
            None => Ok(Duration::ZERO),
            Some(w) if w.is_finite() && w >= 0.0 => Ok(Duration::from_secs_f64(w.min(3600.0))),
            Some(w) => Err(Error::Invalid(format!("bad wait {w}: expected seconds")).into()),
        }
    }
}

/// Whether `req` is a `GET /v1/review-requests` that waits (`wait` above
/// 0): it is admitted by the events waiter class instead of its token's
/// concurrency permit, as a waiting event read is.
pub fn is_waiter(req: &Request) -> bool {
    if req.method() != axum::http::Method::GET || req.uri().path() != PATH {
        return false;
    }
    Query::<ListQuery>::try_from_uri(req.uri())
        .ok()
        .and_then(|Query(q)| q.wait().ok())
        .is_some_and(|w| !w.is_zero())
}

/// Whether `reviewer` needs to do nothing more about `e`: it gave its own
/// verdict, or the request was open to anyone and someone gave one.
pub fn answered(e: &ReviewRequestEntry, reviewer: &str) -> bool {
    let mut by = e.approved_by.iter().chain(&e.rejected_by);
    if e.request.reviewers.is_empty() {
        by.next().is_some()
    } else {
        by.any(|n| n == reviewer)
    }
}

/// The open review requests that name `me` and that `me` has not
/// answered, newest first, at most [`MAX_ADDRESSED`]: what `review inbox`
/// lists first, for the notices addressed to `me` (ADR 0096 amendment).
/// Like a listing, it closes requests that landed or expired.
pub(crate) async fn waiting_for(
    repo: &Repo,
    config: &crate::reload::RuntimeConfig,
    me: &str,
) -> ApiResult<Vec<leep_core::review_request::ReviewRequest>> {
    let filter = ReviewRequestFilter {
        reviewer: Some(me.to_string()),
        states: vec![ReviewRequestState::Open],
        limit: 4 * MAX_ADDRESSED,
        ..Default::default()
    };
    let rules = config.review.as_ref().map(|s| s.rules());
    let (reqs, _) = repo.review_requests(&filter, rules).await?;
    let named: Vec<_> = reqs
        .into_iter()
        .filter(|r| r.state == ReviewRequestState::Open && r.reviewers.iter().any(|n| n == me))
        .collect();
    let mut waiting = entries(repo, config, named).await?;
    waiting.retain(|e| !answered(e, me));
    Ok(waiting
        .into_iter()
        .take(MAX_ADDRESSED)
        .map(|e| e.request)
        .collect())
}

/// `GET /v1/review-requests`. With `wait`, a page that lists nothing is
/// asked again whenever this process opens or closes a request (and every
/// [`WAIT_RECHECK`]) until it lists something or the wait is over: `leep
/// review inbox --wait` blocks here instead of polling.
pub(crate) async fn list(
    State(repo): S,
    Extension(config): Cfg,
    auth::MaybePrincipal(who): auth::MaybePrincipal,
    Query(mut q): Query<ListQuery>,
) -> ApiResult<Json<ReviewRequestsResponse>> {
    let me = resolve_me(&mut q, who.as_ref())?;
    let wait = q.wait()?;
    if wait.is_zero() {
        let mut page = list_once(&repo, &config, &q).await?;
        page.me = me;
        return Ok(Json(page));
    }
    let _waiter = repo
        .event_waiter(&crate::sessions::principal(&who))
        .map_err(crate::events::refused)?;
    let deadline = tokio::time::Instant::now() + wait.min(repo.events_max_wait());
    let mut changed = repo.review_requests_changed();
    loop {
        changed.borrow_and_update();
        let mut page = list_once(&repo, &config, &q).await?;
        page.me = me.clone();
        let now = tokio::time::Instant::now();
        // A page `unanswered` emptied may have work on the next one: the
        // client reads on rather than wait.
        if !page.requests.is_empty() || page.next.is_some() || now >= deadline {
            return Ok(Json(page));
        }
        let until = deadline.min(now + WAIT_RECHECK);
        tokio::select! {
            r = changed.changed() => {
                if r.is_err() {
                    tokio::time::sleep_until(until).await;
                }
            }
            _ = tokio::time::sleep_until(until) => {}
        }
    }
}

/// `requester=me` and `reviewer=me` name the caller ([`FEATURE_REVIEW_REQUESTS_ME`]):
/// always, so a token really named `me` is found this way only by itself.
/// Answers the name put in, if any; 400 without authentication.
///
/// [`FEATURE_REVIEW_REQUESTS_ME`]: leep_core::api::FEATURE_REVIEW_REQUESTS_ME
fn resolve_me(q: &mut ListQuery, who: Option<&auth::Principal>) -> ApiResult<Option<String>> {
    let mut me = None;
    for field in [&mut q.requester, &mut q.reviewer] {
        if field.as_deref() == Some(ME) {
            let Some(who) = who else {
                return Err(Error::Invalid(NEEDS_AUTH.into()).into());
            };
            *field = Some(who.name.clone());
            me = Some(who.name.clone());
        }
    }
    Ok(me)
}

/// The word `requester` and `reviewer` take for the caller.
const ME: &str = "me";

async fn list_once(
    repo: &Repo,
    config: &crate::reload::RuntimeConfig,
    q: &ListQuery,
) -> ApiResult<ReviewRequestsResponse> {
    let limit = q.limit.unwrap_or(DEFAULT_LIMIT);
    if limit == 0 {
        return Err(Error::Invalid("limit must be at least 1".into()).into());
    }
    let states = match (q.state.as_deref(), q.open) {
        (Some(_), Some(_)) => {
            return Err(Error::Invalid("give state or open, not both".into()).into())
        }
        (Some(s), None) => vec![ReviewRequestState::parse(s)?],
        (None, Some(true)) => vec![ReviewRequestState::Open],
        (None, Some(false)) => vec![ReviewRequestState::Landed, ReviewRequestState::Withdrawn],
        (None, None) => Vec::new(),
    };
    let nonempty = |v: Option<String>, what: &str| -> ApiResult<Option<String>> {
        match v {
            Some(s) if s.trim().is_empty() => {
                Err(Error::Invalid(format!("{what} must not be empty")).into())
            }
            v => Ok(v),
        }
    };
    let filter = ReviewRequestFilter {
        reviewer: nonempty(q.reviewer.clone(), "reviewer")?,
        requester: nonempty(q.requester.clone(), "requester")?,
        changeset: q.changeset.as_deref().map(crate::cid).transpose()?,
        target_ref: nonempty(q.target_ref.clone(), "ref")?,
        states,
        before: q.before,
        limit: limit.min(MAX_LIMIT),
    };
    if q.unanswered && filter.reviewer.is_none() {
        return Err(Error::Invalid("unanswered needs reviewer".into()).into());
    }
    let rules = config.review.as_ref().map(|s| s.rules());
    let (reqs, next) = repo.review_requests(&filter, rules).await?;
    let mut requests = entries(repo, config, reqs).await?;
    if let (true, Some(me)) = (q.unanswered, filter.reviewer.as_deref()) {
        requests.retain(|e| !answered(e, me));
    }
    Ok(ReviewRequestsResponse {
        requests,
        next,
        me: None,
    })
}

pub(crate) async fn get_one(
    State(repo): S,
    Extension(config): Cfg,
    Path(id): Path<String>,
) -> ApiResult<Json<ReviewRequestEntry>> {
    let r = repo.review_request(request_id(&id)?).await?;
    Ok(Json(entry(&repo, &config, r).await?))
}

pub(crate) async fn withdraw(
    State(repo): S,
    Extension(config): Cfg,
    auth::MaybePrincipal(who): auth::MaybePrincipal,
    Path(id): Path<String>,
) -> ApiResult<Response> {
    let id = request_id(&id)?;
    let who = who.ok_or_else(|| Error::Invalid(NEEDS_AUTH.into()))?;
    let r = repo.review_request(id).await?;
    if r.requester != who.name {
        return Ok(auth::reject(
            StatusCode::FORBIDDEN,
            error_code::FORBIDDEN,
            &format!(
                "only {} may withdraw review request {id}, which it made",
                r.requester
            ),
        ));
    }
    let r = repo.withdraw_review_request(id).await?;
    Ok(Json(entry(&repo, &config, r).await?).into_response())
}

fn request_id(s: &str) -> ApiResult<u64> {
    s.parse()
        .map_err(|_| Error::Invalid(format!("bad review request id {s:?}")).into())
}

/// After a land answered `resp`, close the requests it satisfied, in a task
/// of its own: the land has happened, and nothing here may delay or fail
/// its answer. What this misses (an error, a timeout) a listing closes
/// later where it can see it. `actor` ran the land: its own requests close
/// when the land names their changesets (ADR 0087).
pub(crate) fn after_land(
    repo: Repo,
    config: &crate::reload::RuntimeConfig,
    target_ref: String,
    submitted: ChangesetId,
    actor: Option<&str>,
    resp: &LandResponse,
    before: Option<Option<ChangesetId>>,
) {
    let LandResponse::Landed { landed, .. } = resp else {
        return;
    };
    if !repo.meta().supports_review_requests() {
        return;
    }
    let landed = *landed;
    let actor = actor.map(str::to_string);
    let rules = config.review.as_ref().map(|s| s.rules().clone());
    tokio::spawn(async move {
        let closing = repo.close_landed_review_requests_with(
            &target_ref,
            submitted,
            landed,
            actor.as_deref(),
            rules.as_ref(),
            before,
        );
        match tokio::time::timeout(CLOSE_TIMEOUT, closing).await {
            Ok(Ok(_)) => {}
            Ok(Err(e)) => {
                metrics::counter!("leep_review_request_close_errors_total").increment(1);
                tracing::warn!(%target_ref, %landed, error = %e, "closing review requests after a land failed");
            }
            Err(_) => {
                metrics::counter!("leep_review_request_close_errors_total").increment(1);
                tracing::warn!(%target_ref, %landed, "closing review requests after a land timed out");
            }
        }
    });
}

#[cfg(test)]
mod tests {
    use super::*;

    fn get(uri: &str) -> Request {
        Request::builder()
            .method(axum::http::Method::GET)
            .uri(uri)
            .body(axum::body::Body::empty())
            .unwrap()
    }

    #[test]
    fn only_a_waiting_listing_is_a_waiter() {
        assert!(is_waiter(&get("/v1/review-requests?reviewer=a&wait=5")));
        assert!(is_waiter(&get("/v1/review-requests?wait=0.5")));
        assert!(!is_waiter(&get("/v1/review-requests?reviewer=a")));
        assert!(!is_waiter(&get("/v1/review-requests?wait=0")));
        assert!(!is_waiter(&get("/v1/review-requests?wait=-1")));
        assert!(!is_waiter(&get("/v1/review-requests?wait=x")));
        assert!(!is_waiter(&get("/v1/review-requests/3?wait=5")));
    }
}
