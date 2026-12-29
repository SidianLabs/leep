//! `/v1/sessions` (ADR 0095): who is working on what, before it lands.
//!
//! The principal of a session is the token's name (`anonymous` without a
//! tokens file), never a body field. Declaring and ending need a write
//! token, listing a read token, like every other route (ADR 0007), and the
//! per-token limits of ADR 0020 apply as to any request. Everything here is
//! advisory: the hooks run after the answer they ride on is decided, in
//! tasks of their own with a timeout, and their failures are counted and
//! logged, never returned. The repository logic is in `leep_derive`
//! (`sessions.rs`, `notices.rs`).
//!
//! Overlap notices (ADR 0096) ride on the answers to session declarations
//! and listings, changeset creates, lands and `GET /v1/notices`, for the
//! caller's session named by `Leep-Session`; `Leep-Notices` picks the
//! lowest level wanted, or `off`. They are computed after the answer is
//! decided and within a bound, past which they are left out.

use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::Arc;
use std::time::Duration;

use axum::body::Bytes;
use axum::extract::{Path, Query, Request, State};
use axum::http::{HeaderMap, HeaderValue, StatusCode};
use axum::middleware::Next;
use axum::response::{IntoResponse, Response};
use axum::Json;
use leep_core::api::{
    error_code, DeclareSessionRequest, LandAnswer, LandResponse, Notice, NoticesResponse,
    OverlapsResponse, NOTICES_HEADER, NOTICE_STOPS_HEADER, SESSION_HEADER, TARGET_REF_HEADER,
};
use leep_core::coord::{NoticeLevel, SessionFilter, SessionState};
use leep_core::store::unix_now;
use leep_core::{ChangesetId, Error};
use leep_derive::addressed;
use leep_derive::notices::{ask_from_header, NoticeAsk};
use leep_derive::sessions::{SessionQuery, SessionSeed, ANONYMOUS};
use leep_derive::Repo;
use serde::Deserialize;

use crate::{auth, parse_json, ApiResult, S};

/// How long a hook may take before it is given up (and counted).
const HOOK_TIMEOUT: Duration = Duration::from_secs(10);

/// How long a changeset create waits for its session update. Dropping the
/// update past it rolls its transaction back: finishing it after the answer
/// could revive a session the creator's land has already ended.
const CREATE_HOOK_BOUND: Duration = Duration::from_millis(250);

/// [`CREATE_HOOK_BOUND`] unless a test server set its own, in milliseconds.
static CREATE_BOUND_MS: AtomicU64 = AtomicU64::new(CREATE_HOOK_BOUND.as_millis() as u64);

/// Testing only: let a create wait `bound` for its session update, so a
/// test on a loaded machine can read the session right after the create
/// (`--debug-session-create-bound`).
pub fn set_create_hook_bound(bound: Duration) {
    let ms = u64::try_from(bound.as_millis()).unwrap_or(u64::MAX);
    CREATE_BOUND_MS.store(ms, Ordering::Relaxed);
}

fn create_hook_bound() -> Duration {
    Duration::from_millis(CREATE_BOUND_MS.load(Ordering::Relaxed))
}

/// Hooks in flight at once; past it a hook is skipped and counted, so a
/// slow coordination store cannot pile up tasks behind changeset creates.
const MAX_HOOKS_IN_FLIGHT: usize = 256;

/// How often held heartbeats are written, and how often the sweep and the
/// active gauge run.
pub const FLUSH_EVERY: Duration = Duration::from_secs(5);
pub const SWEEP_EVERY: Duration = Duration::from_secs(60);

/// Most active sessions the `leep_sessions_active` gauge counts.
const GAUGE_CAP: usize = 100_000;

pub(crate) fn principal(who: &Option<auth::Principal>) -> String {
    who.as_ref()
        .map_or_else(|| ANONYMOUS.to_string(), |p| p.name.clone())
}

/// The notices a request asks for (`Leep-Notices`, ADR 0096), and with
/// `Leep-Notice-Stops: all` every one that stops a land of its files.
fn ask(headers: &HeaderMap) -> Option<NoticeAsk> {
    let stops = headers
        .get(NOTICE_STOPS_HEADER)
        .and_then(|v| v.to_str().ok())
        .is_some_and(|v| v.trim() == "all");
    ask_from_header(headers.get(NOTICES_HEADER).and_then(|v| v.to_str().ok()))
        .map(|a| NoticeAsk { stops, ..a })
}

/// `headers`, asking for every notice that stops a land of the request's
/// files, whatever they asked for: a submit's `stop_on_notices` is decided
/// by the server (ADR 0150), so it must not depend on them.
pub(crate) fn asking_for_stops(mut headers: HeaderMap) -> HeaderMap {
    let min = ask(&headers).map_or(NoticeLevel::SameFile, |a| a.min.min(NoticeLevel::SameFile));
    headers.insert(NOTICES_HEADER, HeaderValue::from_static(min.as_str()));
    headers.insert(NOTICE_STOPS_HEADER, HeaderValue::from_static("all"));
    headers
}

/// The caller's agent session key (`Leep-Session`), if any.
pub(crate) fn session_key(headers: &HeaderMap) -> Option<String> {
    headers
        .get(SESSION_HEADER)
        .and_then(|v| v.to_str().ok())
        .map(str::trim)
        .filter(|k| !k.is_empty())
        .map(str::to_string)
}

/// The notices for the caller's session named by `Leep-Session`.
async fn caller_notices(
    repo: &Repo,
    who: &Option<auth::Principal>,
    headers: &HeaderMap,
) -> Vec<Notice> {
    match (session_key(headers), ask(headers)) {
        (Some(key), Some(ask)) if repo.notices_on() => {
            repo.notices_for(&principal(who), &key, &ask).await
        }
        _ => Vec::new(),
    }
}

pub(crate) async fn declare(
    State(repo): S,
    auth::MaybePrincipal(who): auth::MaybePrincipal,
    headers: HeaderMap,
    body: Bytes,
) -> ApiResult<Json<leep_core::api::DeclareSessionResponse>> {
    let req: DeclareSessionRequest = parse_json(&body)?;
    let ask = ask(&headers);
    Ok(Json(
        repo.declare_session_with(&principal(&who), req, ask.as_ref())
            .await?,
    ))
}

/// How long each part of the notices addressed to the caller may take
/// before it is left out (and counted): the review requests (a listing,
/// which also closes landed and expired ones) and the notes.
pub const ADDRESSED_BOUND: Duration = Duration::from_millis(400);

#[derive(Debug, Default, Deserialize)]
pub(crate) struct NoticesQuery {
    /// Add the notices addressed to the caller
    /// ([`leep_core::api::ADDRESSED_PARAM`]).
    #[serde(default)]
    addressed: bool,
}

/// `GET /v1/notices`: the caller's overlap notices now, each said once;
/// with `addressed=true` also the notices addressed to the caller (ADR
/// 0096 amendment), which the server does not remember as said.
pub(crate) async fn notices(
    State(repo): S,
    axum::Extension(config): crate::Cfg,
    auth::MaybePrincipal(who): auth::MaybePrincipal,
    headers: HeaderMap,
    Query(q): Query<NoticesQuery>,
) -> ApiResult<Json<NoticesResponse>> {
    if repo.coord().is_none() {
        return Err(Error::NotFound("sessions: this server keeps none".into()).into());
    }
    let mut notices = caller_notices(&repo, &who, &headers).await;
    if q.addressed && ask(&headers).is_some() && repo.notices_on() {
        notices.extend(addressed_notices(&repo, &config, &who, &headers).await);
    }
    Ok(Json(NoticesResponse { notices }))
}

/// The notices addressed to the caller: open review requests naming it
/// that it has not answered, then new notes by others on the paths of its
/// session named by `Leep-Session`. Each part within [`ADDRESSED_BOUND`];
/// one that fails or runs out of time is left out and counted, never an
/// error. Nothing for an anonymous caller: requests name tokens.
async fn addressed_notices(
    repo: &Repo,
    config: &crate::reload::RuntimeConfig,
    who: &Option<auth::Principal>,
    headers: &HeaderMap,
) -> Vec<Notice> {
    let me = principal(who);
    if who.is_none() || me == ANONYMOUS {
        return Vec::new();
    }
    let requests = async {
        let work = crate::review_requests::waiting_for(repo, config, &me);
        match tokio::time::timeout(ADDRESSED_BOUND, work).await {
            Ok(Ok(v)) => v.iter().map(addressed::request_notice).collect(),
            Ok(Err(_)) => omitted("error"),
            Err(_) => omitted("timeout"),
        }
    };
    let notes = async {
        let (Some(key), Some(coord)) = (session_key(headers), repo.coord()) else {
            return Vec::new();
        };
        let work = async {
            let filter = SessionFilter {
                principal: Some(me.clone()),
                agent_session: Some(key),
                states: vec![SessionState::Active],
                limit: 1,
                ..Default::default()
            };
            match coord.list_sessions(&filter).await?.pop() {
                Some(s) => repo.note_notices(&s, unix_now()).await,
                None => Ok(Vec::new()),
            }
        };
        match tokio::time::timeout(ADDRESSED_BOUND, work).await {
            Ok(Ok(v)) => v,
            Ok(Err(_)) => omitted("error"),
            Err(_) => omitted("timeout"),
        }
    };
    let (mut out, notes) = tokio::join!(requests, notes);
    out.extend(notes);
    out
}

/// Count a part of the addressed notices left out, and leave it out.
fn omitted(reason: &'static str) -> Vec<Notice> {
    metrics::counter!("leep_notices_omitted_total", "reason" => reason).increment(1);
    Vec::new()
}

/// `GET /v1/sessions/{id}/overlaps`: everything overlapping it now.
pub(crate) async fn overlaps(
    State(repo): S,
    Path(id): Path<String>,
) -> ApiResult<Json<OverlapsResponse>> {
    Ok(Json(repo.session_overlaps(session_id(&id)?).await?))
}

#[derive(Deserialize)]
pub(crate) struct ListQuery {
    path: Option<String>,
    task: Option<String>,
    principal: Option<String>,
    session: Option<String>,
    state: Option<String>,
    all: Option<String>,
    mine: Option<String>,
    before: Option<String>,
    limit: Option<String>,
}

fn flag(name: &str, v: Option<&str>) -> ApiResult<bool> {
    match v {
        None | Some("false") => Ok(false),
        Some("true") => Ok(true),
        Some(v) => Err(Error::Invalid(format!("bad {name} {v:?}: expected true or false")).into()),
    }
}

fn number<T: std::str::FromStr>(name: &str, v: Option<&str>) -> ApiResult<Option<T>> {
    v.map(|v| {
        v.parse()
            .map_err(|_| Error::Invalid(format!("bad {name} {v:?}: expected a number")).into())
    })
    .transpose()
}

pub(crate) async fn list(
    State(repo): S,
    auth::MaybePrincipal(who): auth::MaybePrincipal,
    headers: HeaderMap,
    Query(q): Query<ListQuery>,
) -> ApiResult<Json<leep_core::api::SessionsResponse>> {
    let mine = flag("mine", q.mine.as_deref())?;
    let limit: Option<usize> = number("limit", q.limit.as_deref())?;
    if limit == Some(0) {
        return Err(Error::Invalid("bad limit 0: expected a number from 1 to 500".into()).into());
    }
    let query = SessionQuery {
        path: q.path.filter(|p| !p.is_empty()),
        task_key: q.task.filter(|t| !t.is_empty()),
        principal: if mine {
            Some(principal(&who))
        } else {
            q.principal.filter(|p| !p.is_empty())
        },
        session: q.session.filter(|s| !s.is_empty()),
        state: q
            .state
            .as_deref()
            .filter(|s| !s.is_empty())
            .map(SessionState::parse)
            .transpose()?,
        all: flag("all", q.all.as_deref())?,
        before: number("before", q.before.as_deref())?,
        limit,
    };
    let mut resp = repo.sessions(&query).await?;
    resp.notices = caller_notices(&repo, &who, &headers).await;
    Ok(Json(resp))
}

fn session_id(id: &str) -> ApiResult<u64> {
    id.parse()
        .map_err(|_| Error::Invalid(format!("bad session id {id:?}: expected a number")).into())
}

pub(crate) async fn get_one(
    State(repo): S,
    Path(id): Path<String>,
) -> ApiResult<Json<leep_core::api::SessionEntry>> {
    Ok(Json(repo.session(session_id(&id)?).await?))
}

/// End a session as abandoned: only its principal may.
pub(crate) async fn end(
    State(repo): S,
    auth::MaybePrincipal(who): auth::MaybePrincipal,
    Path(id): Path<String>,
) -> ApiResult<Response> {
    let id = session_id(&id)?;
    let me = principal(&who);
    let s = repo.session(id).await?;
    if s.principal != me {
        return Ok(auth::reject(
            StatusCode::FORBIDDEN,
            error_code::FORBIDDEN,
            &format!(
                "session {id} is {}'s; only its principal may end it",
                s.principal
            ),
        ));
    }
    Ok(Json(repo.abandon_session(id, &me).await?).into_response())
}

/// Middleware: a request carrying `Leep-Session` is a heartbeat of the
/// caller's session of that key. Memory only; never refuses anything.
pub(crate) async fn heartbeat(State(repo): State<Arc<Repo>>, req: Request, next: Next) -> Response {
    if let Some(key) = req
        .headers()
        .get(SESSION_HEADER)
        .and_then(|v| v.to_str().ok())
    {
        let who = req
            .extensions()
            .get::<auth::Principal>()
            .map_or(ANONYMOUS, |p| p.name.as_str());
        repo.heartbeat(who, key.trim());
    }
    next.run(req).await
}

static IN_FLIGHT: tokio::sync::Semaphore = tokio::sync::Semaphore::const_new(MAX_HOOKS_IN_FLIGHT);

/// Run `hook` in a task of its own, bounded in time and in number. `what`
/// names it in metrics and logs.
fn spawn_hook<F>(what: &'static str, hook: F)
where
    F: std::future::Future<Output = leep_core::Result<bool>> + Send + 'static,
{
    let Ok(permit) = IN_FLIGHT.try_acquire() else {
        metrics::counter!("leep_session_hook_errors_total", "hook" => what, "reason" => "busy")
            .increment(1);
        return;
    };
    tokio::spawn(async move {
        let _permit = permit;
        match tokio::time::timeout(HOOK_TIMEOUT, hook).await {
            Ok(Ok(_)) => {}
            Ok(Err(e)) => {
                metrics::counter!("leep_session_hook_errors_total", "hook" => what, "reason" => "error")
                    .increment(1);
                tracing::warn!(hook = what, error = %e, "session hook failed");
            }
            Err(_) => {
                metrics::counter!("leep_session_hook_errors_total", "hook" => what, "reason" => "timeout")
                    .increment(1);
                tracing::warn!(hook = what, "session hook timed out");
            }
        }
    });
}

/// After `POST /v1/changesets` stored the changeset of `seed` as `id`: infer the creator's
/// session from it (design D.2). Awaited, for at most [`CREATE_HOOK_BOUND`]
/// or the bound [`set_create_hook_bound`] set, so the session holds the
/// changeset before its creator can land it: the land's own hook then finds
/// it. The answer is the same either way; a slow
/// or failing store only costs the session this update. Answers the
/// session's notices (ADR 0096), within their own bound, with the
/// changeset's paths probed first.
pub(crate) async fn after_create(
    repo: &Repo,
    mut seed: SessionSeed,
    id: ChangesetId,
    who: &Option<auth::Principal>,
    headers: &HeaderMap,
) -> Vec<Notice> {
    let principal = principal(who);
    // Where the work is meant to land, when the client says: an inferred
    // session needs it to hear of lands (`Leep-Target-Ref`). A bad name is
    // ignored, as a bad `Leep-Session` is.
    seed.target_ref = headers
        .get(TARGET_REF_HEADER)
        .and_then(|v| v.to_str().ok())
        .map(str::trim)
        .filter(|r| leep_core::refname::validate(r).is_ok())
        .map(str::to_string);
    let focus = seed.touch.clone();
    let noted = tokio::time::timeout(
        create_hook_bound(),
        repo.note_created_session(seed, id, &principal),
    )
    .await;
    let session = match noted {
        Ok(Ok(s)) => s,
        Ok(Err(e)) => {
            metrics::counter!("leep_session_hook_errors_total", "hook" => "created", "reason" => "error")
                .increment(1);
            tracing::warn!(error = %e, "inferring a session failed");
            None
        }
        Err(_) => {
            metrics::counter!("leep_session_hook_errors_total", "hook" => "created", "reason" => "timeout")
                .increment(1);
            tracing::warn!("inferring a session timed out");
            None
        }
    };
    match (session, ask(headers)) {
        (Some(s), Some(ask)) => {
            let ask = NoticeAsk {
                focus,
                changeset: Some(id),
                ..ask
            };
            repo.notices_for_session(&s, &ask).await
        }
        _ => Vec::new(),
    }
}

/// A land's answer with the notices of the land's session beside it (ADR
/// 0096): the caller's `Leep-Session`, else the submitted changeset's
/// `agent.session`. Computed after the answer is decided and within the
/// notice bound; the answer itself is never touched.
pub(crate) async fn land_answer(
    repo: &Repo,
    submitted: ChangesetId,
    actor: Option<&str>,
    headers: &HeaderMap,
    answer: LandResponse,
    facts: &leep_derive::LandFacts,
) -> LandAnswer {
    let Some(ask) = ask(headers).filter(|_| repo.notices_on()) else {
        return LandAnswer {
            answer,
            notices: Vec::new(),
            moved: None,
            skipped: None,
            refused: None,
            session_ended: None,
        };
    };
    let principal = actor.unwrap_or(ANONYMOUS).to_string();
    let work = async {
        let key = match session_key(headers) {
            Some(k) => Some(k),
            // The land read the changeset already, unless its answer came
            // from a land id's record.
            None => match &facts.session {
                Some(key) => key.clone(),
                None => repo.get_changeset(submitted).await.ok().and_then(|cs| {
                    cs.extra
                        .get(leep_core::changeset::EXTRA_AGENT_SESSION)
                        .cloned()
                }),
            },
        };
        match key {
            Some(k) => repo.notices_for(&principal, &k, &ask).await,
            None => Vec::new(),
        }
    };
    let notices = tokio::time::timeout(leep_derive::notices::NOTICE_BOUND, work)
        .await
        .unwrap_or_else(|_| {
            metrics::counter!("leep_notices_omitted_total", "reason" => "timeout").increment(1);
            Vec::new()
        });
    LandAnswer {
        answer,
        notices,
        moved: None,
        skipped: None,
        refused: None,
        session_ended: None,
    }
}

/// After a land of `submitted` onto `target_ref` answered `resp`: end the
/// session whose head it was as landed, unless `target_ref` is a review
/// ref (ADR 0095, amendment of 2026-12-28), and send the land's
/// `ref.landed` event (ADR 0099), whatever its changesets carry. Answers
/// the land answer's `session_ended`: `Some(false)` when the rule keeps
/// the session, `None` when the hook decides after the answer.
pub(crate) fn after_land(
    repo: &Repo,
    submitted: ChangesetId,
    target_ref: &str,
    actor: Option<&str>,
    resp: &LandResponse,
    facts: leep_derive::LandFacts,
) -> Option<bool> {
    let LandResponse::Landed { landed, .. } = resp else {
        return None;
    };
    repo.coord()?;
    let keeps = repo.land_keeps_session(target_ref);
    let (r, landed) = (repo.clone(), *landed);
    let actor = actor.map(str::to_string);
    let who = actor.clone();
    let facts = Arc::new(facts);
    // A changeset the land read that names no session ends none, so no task
    // (and no hook permit) is taken to find that out.
    if facts.session != Some(None) {
        let read = facts.clone();
        let onto = target_ref.to_string();
        spawn_hook("landed", async move {
            r.note_landed_with(
                submitted,
                landed,
                who.as_deref(),
                read.session.clone(),
                Some(&onto),
            )
            .await
        });
    }
    let (r, target) = (repo.clone(), target_ref.to_string());
    spawn_hook("land_event", async move {
        r.note_land_event_with(&target, landed, actor.as_deref(), &facts)
            .await
    });
    keeps.then_some(false)
}

/// One bounded step of the note sweep (ADR 0098), at most [`HOOK_TIMEOUT`]:
/// it shares a loop with heartbeat writes, which a slow store must not stop.
async fn sweep_notes(repo: &Repo) {
    let reason = match tokio::time::timeout(HOOK_TIMEOUT, repo.sweep_notes(16)).await {
        Ok(Ok(_)) => return,
        Ok(Err(e)) => {
            tracing::warn!(error = %e, "sweeping notes failed");
            "error"
        }
        Err(_) => {
            tracing::warn!("sweeping notes timed out");
            "timeout"
        }
    };
    metrics::counter!("leep_session_hook_errors_total", "hook" => "notes_sweep", "reason" => reason)
        .increment(1);
}

/// How long one minute's event sweep may run: at 1,000 rows a step it
/// keeps up with far more than a fleet appends.
const EVENT_SWEEP_BUDGET: Duration = Duration::from_secs(5);

/// The event sweep (ADR 0099), within [`EVENT_SWEEP_BUDGET`].
async fn sweep_events(repo: &Repo) {
    let sweep = repo.sweep_events(EVENT_SWEEP_BUDGET, 600);
    let reason = match tokio::time::timeout(HOOK_TIMEOUT, sweep).await {
        Ok(Ok(_)) => return,
        Ok(Err(e)) => {
            tracing::warn!(error = %e, "sweeping events failed");
            "error"
        }
        Err(_) => {
            tracing::warn!("sweeping events timed out");
            "timeout"
        }
    };
    metrics::counter!("leep_session_hook_errors_total", "hook" => "events_sweep", "reason" => reason)
        .increment(1);
}

/// At shutdown: wake every events waiter (long-polls answer, streams end)
/// and append the events still held, within [`HOOK_TIMEOUT`].
pub async fn stop_events(repo: &Repo) {
    repo.events_shutdown();
    match tokio::time::timeout(HOOK_TIMEOUT, repo.flush_events()).await {
        Ok(Ok(_)) => {}
        Ok(Err(e)) => tracing::warn!(error = %e, "appending events at shutdown failed"),
        Err(_) => tracing::warn!("appending events at shutdown timed out"),
    }
}

/// Write held heartbeats every [`FLUSH_EVERY`], and sweep expired and
/// long-ended sessions, expired and long-closed notes (ADR 0098), events
/// past their retention (ADR 0099), and
/// refresh `leep_sessions_active` every [`SWEEP_EVERY`], until the process
/// ends. Every server runs it; the
/// statements are conditional, so several servers sweeping at once agree.
pub fn spawn_session_tasks(repo: Repo) {
    if repo.coord().is_none() {
        return;
    }
    tokio::spawn(async move {
        let mut flush = tokio::time::interval(FLUSH_EVERY);
        flush.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
        let mut last_sweep: Option<tokio::time::Instant> = None;
        loop {
            flush.tick().await;
            if let Err(e) = repo.flush_beats().await {
                metrics::counter!("leep_session_hook_errors_total", "hook" => "beats", "reason" => "error")
                    .increment(1);
                tracing::warn!(error = %e, "writing session heartbeats failed");
            }
            if last_sweep.is_some_and(|t| t.elapsed() < SWEEP_EVERY) {
                continue;
            }
            last_sweep = Some(tokio::time::Instant::now());
            if let Err(e) = repo.sweep_sessions(16).await {
                metrics::counter!("leep_session_hook_errors_total", "hook" => "sweep", "reason" => "error")
                    .increment(1);
                tracing::warn!(error = %e, "sweeping sessions failed");
            }
            sweep_notes(&repo).await;
            sweep_events(&repo).await;
            match repo.count_active_sessions(GAUGE_CAP).await {
                Ok(n) => metrics::gauge!("leep_sessions_active").set(n as f64),
                Err(e) => tracing::debug!(error = %e, "counting active sessions failed"),
            }
        }
    });
}

#[cfg(test)]
mod tests {
    use std::collections::BTreeMap;

    use async_trait::async_trait;
    use leep_core::coord::*;
    use leep_core::memory::{MemoryBlobStore, MemoryMetaStore};
    use leep_core::{Changeset, FileChange, FileKind, Hash, RepoPath, Result};

    use super::*;

    /// A coordination store that never answers.
    struct Hanging;

    macro_rules! hang {
        ($($name:ident($($arg:ty),*) -> $ret:ty;)*) => {
            #[async_trait]
            impl CoordStore for Hanging {
                $(async fn $name(&self, $(_: $arg),*) -> Result<$ret> {
                    std::future::pending().await
                })*
            }
        };
    }
    hang! {
        upsert_session(&SessionUpdate) -> (Session, bool);
        get_session(u64) -> Option<Session>;
        list_sessions(&SessionFilter) -> Vec<Session>;
        end_session(u64, &SessionEnd) -> bool;
        move_session_head(u64, ChangesetId, ChangesetId) -> bool;
        beat_sessions(&[Beat]) -> u64;
        sweep_sessions(i64, usize) -> SweepReport;
        count_sessions(SessionState, usize) -> u64;
        near_paths(&NearQuery) -> Vec<NearRow>;
        add_note(&NewNote) -> Note;
        get_note(u64) -> Option<Note>;
        list_notes(&NoteFilter) -> Vec<Note>;
        notes_at(&[String], usize) -> Vec<Note>;
        change_note(u64, &NoteChange, i64) -> bool;
        revoke_notes(&str, i64) -> u64;
        unreport_notes(Option<u64>, Option<&str>) -> u64;
        sweep_notes(i64, usize) -> NoteSweep;
    }

    /// A create waits for its session update exactly [`CREATE_HOOK_BOUND`]
    /// when the store hangs, and answers no notices: on a paused clock, so
    /// no machine's speed decides it.
    #[tokio::test(start_paused = true)]
    async fn a_hanging_store_costs_a_create_exactly_its_bound() {
        let repo = Repo::new(
            Arc::new(MemoryBlobStore::new()),
            Arc::new(MemoryMetaStore::new()),
        )
        .with_coord(Some(Arc::new(Hanging)));
        let mut changes = BTreeMap::new();
        changes.insert(
            RepoPath::new("src/a.rs").unwrap(),
            FileChange::Modify {
                content: Hash::of_blob(b"a"),
                kind: FileKind::Regular,
                size: 1,
            },
        );
        let cs = Changeset {
            parents: vec![],
            author: "ada".into(),
            timestamp: 1,
            message: "m".into(),
            changes,
            extra: [(
                leep_core::changeset::EXTRA_AGENT_SESSION.to_string(),
                "s-1".to_string(),
            )]
            .into(),
        };
        let seed = SessionSeed::of(&cs).unwrap();
        // No unit test sets the bound: it is process-wide.
        assert_eq!(create_hook_bound(), CREATE_HOOK_BOUND);
        let started = tokio::time::Instant::now();
        let notices = after_create(&repo, seed, cs.id(), &None, &HeaderMap::new()).await;
        assert_eq!(started.elapsed(), CREATE_HOOK_BOUND);
        assert!(notices.is_empty());
    }

    /// A note sweep against a store that never answers gives up after
    /// [`HOOK_TIMEOUT`], so the heartbeat loop it shares goes on.
    #[tokio::test(start_paused = true)]
    async fn a_hanging_store_costs_the_note_sweep_its_bound() {
        let repo = Repo::new(
            Arc::new(MemoryBlobStore::new()),
            Arc::new(MemoryMetaStore::new()),
        )
        .with_coord(Some(Arc::new(Hanging)));
        let started = tokio::time::Instant::now();
        sweep_notes(&repo).await;
        assert_eq!(started.elapsed(), HOOK_TIMEOUT);
    }

    /// A land of a changeset the land read, with no `agent.session`, spawns
    /// its event hook only; one that names a session, or one whose
    /// changeset is not known, spawns the session hook too.
    #[tokio::test]
    async fn a_land_without_a_session_spawns_no_session_hook() {
        let repo = Repo::new(
            Arc::new(MemoryBlobStore::new()),
            Arc::new(MemoryMetaStore::new()),
        )
        .with_coord(Some(Arc::new(Hanging)));
        let plain = Changeset {
            parents: vec![],
            author: "ada".into(),
            timestamp: 1,
            message: "m".into(),
            changes: BTreeMap::new(),
            extra: BTreeMap::new(),
        };
        let id = plain.id();
        let resp = LandResponse::Landed {
            landed: id,
            rebased: false,
            attempts: 1,
        };
        let tasks = tokio::runtime::Handle::current().metrics();
        for (session, hooks) in [(Some(None), 1), (Some(Some("s-1".into())), 2), (None, 2)] {
            let facts = leep_derive::LandFacts {
                session,
                ..Default::default()
            };
            // This runtime has one thread, so the hooks cannot end before
            // they are counted.
            let before = tasks.num_alive_tasks();
            after_land(&repo, id, "main", None, &resp, facts);
            assert_eq!(tasks.num_alive_tasks() - before, hooks);
        }
    }
}
