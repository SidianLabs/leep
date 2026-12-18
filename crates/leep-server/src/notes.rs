//! `/v1/notes` (ADR 0098): shared memory between agents, anchored to a
//! path or a changeset.
//!
//! The writer is the token's name (`anonymous` without a tokens file), never
//! a body field, and its trust tier is the token's `kind`. Writing,
//! retracting and reporting need a write token, listing a read token, as
//! for every route (ADR 0007), and the per-token limits of ADR 0020 apply
//! on top of the note caps. Title, body and anchor are agent-written text:
//! they travel only under `untrusted`, and no error message here quotes
//! them. Nothing here is read by a land. The logic is in
//! `leep_derive::notes`.

use axum::body::Bytes;
use axum::extract::{Path, Query, State};
use axum::http::{header, HeaderMap, HeaderValue, StatusCode};
use axum::response::{IntoResponse, Response};
use axum::Json;
use leep_core::api::{error_code, AddNoteRequest, NoteEntry, NotesResponse};
use leep_core::coord::{
    NoteState, NOTES_PER_DAY_MARKER, NOTES_PER_HOUR_MARKER, REPORTS_PER_HOUR_MARKER,
};
use leep_core::Error;
use leep_derive::notes::{NoteActor, NoteQuery};
use serde::Deserialize;

use crate::sessions::{principal, session_key};
use crate::{auth, parse_json, ApiResult, S};

fn note_id(id: &str) -> ApiResult<u64> {
    id.parse()
        .map_err(|_| Error::Invalid(format!("bad note id {id:?}: expected a number")).into())
}

/// The token's trust tier: `human` only for a `"kind": "human"` token.
/// Without a tokens file every note is an agent's.
fn trust(who: &Option<auth::Principal>) -> leep_core::coord::NoteTrust {
    who.as_ref()
        .map_or(auth::TokenKind::Agent, |p| p.kind)
        .note_trust()
}

/// `POST /v1/notes`. Past the hourly limit the answer is 429 with
/// `Retry-After`; superseding another principal's note is 403.
pub(crate) async fn add(
    State(repo): S,
    auth::MaybePrincipal(who): auth::MaybePrincipal,
    headers: HeaderMap,
    body: Bytes,
) -> ApiResult<Response> {
    let req: AddNoteRequest = parse_json(&body)?;
    let key = session_key(&headers);
    match repo
        .add_note(&principal(&who), trust(&who), key.as_deref(), req)
        .await
    {
        Ok(e) => Ok((StatusCode::OK, Json(e)).into_response()),
        Err(Error::Invalid(m))
            if m.contains(NOTES_PER_HOUR_MARKER) || m.contains(NOTES_PER_DAY_MARKER) =>
        {
            Ok(rate_limited(&m))
        }
        Err(Error::Policy(m)) => Ok(auth::reject(
            StatusCode::FORBIDDEN,
            error_code::FORBIDDEN,
            &m,
        )),
        Err(e) => Err(e.into()),
    }
}

/// The parameters of `GET /v1/notes` but `path`, each given at most once.
struct ListQuery {
    changeset: Option<String>,
    principal: Option<String>,
    mine: Option<String>,
    state: Option<String>,
    all: Option<String>,
    before: Option<String>,
    limit: Option<String>,
    target_ref: Option<String>,
    anchor_ref: Option<String>,
    review: Option<String>,
}

impl ListQuery {
    /// Unknown parameters are ignored, as before `path` could repeat.
    fn from_pairs(pairs: &[(String, String)]) -> ApiResult<ListQuery> {
        let one = |name: &str| -> ApiResult<Option<String>> {
            let mut given = pairs.iter().filter(|(k, _)| k == name).map(|(_, v)| v);
            let v = given.next().cloned();
            if given.next().is_some() {
                return Err(Error::Invalid(format!("{name} given more than once")).into());
            }
            Ok(v)
        };
        Ok(ListQuery {
            changeset: one("changeset")?,
            principal: one("principal")?,
            mine: one("mine")?,
            state: one("state")?,
            all: one("all")?,
            before: one("before")?,
            limit: one("limit")?,
            target_ref: one("ref")?,
            anchor_ref: one("anchor_ref")?,
            review: one("review")?,
        })
    }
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

/// `GET /v1/notes`. `path` may be given up to
/// [`leep_core::coord::MAX_NOTE_FILTER_PATHS`] times, matching notes on any
/// of them; the other parameters once each.
pub(crate) async fn list(
    State(repo): S,
    auth::MaybePrincipal(who): auth::MaybePrincipal,
    Query(pairs): Query<Vec<(String, String)>>,
) -> ApiResult<Json<NotesResponse>> {
    let (paths, rest): (Vec<_>, Vec<_>) = pairs.into_iter().partition(|(k, _)| k == "path");
    let paths: Vec<String> = paths
        .into_iter()
        .map(|(_, v)| v)
        .filter(|p| !p.is_empty())
        .collect();
    if paths.len() > leep_core::coord::MAX_NOTE_FILTER_PATHS {
        return Err(Error::Invalid(format!(
            "too many paths: at most {} per request",
            leep_core::coord::MAX_NOTE_FILTER_PATHS
        ))
        .into());
    }
    let q = ListQuery::from_pairs(&rest)?;
    let limit: Option<usize> = number("limit", q.limit.as_deref())?;
    if limit == Some(0) {
        return Err(Error::Invalid("bad limit 0: expected a number from 1 to 100".into()).into());
    }
    let mine = flag("mine", q.mine.as_deref())?;
    let query = NoteQuery {
        paths,
        changeset: q.changeset.filter(|c| !c.is_empty()),
        anchor_ref: q.anchor_ref.filter(|r| !r.is_empty()),
        review: number("review", q.review.as_deref().filter(|r| !r.is_empty()))?,
        principal: if mine {
            Some(principal(&who))
        } else {
            q.principal.filter(|p| !p.is_empty())
        },
        state: q
            .state
            .as_deref()
            .filter(|s| !s.is_empty())
            .map(NoteState::parse)
            .transpose()?,
        all: flag("all", q.all.as_deref())?,
        before: number("before", q.before.as_deref())?,
        limit,
        target_ref: q.target_ref.filter(|r| !r.is_empty()),
    };
    Ok(Json(repo.notes(&query).await?))
}

#[derive(Deserialize)]
pub(crate) struct OneQuery {
    #[serde(rename = "ref")]
    target_ref: Option<String>,
}

/// `GET /v1/notes/{id}?ref=`: staleness judged at `ref`'s head, or at the
/// revision it names (default the default ref's head).
pub(crate) async fn get_one(
    State(repo): S,
    Path(id): Path<String>,
    Query(q): Query<OneQuery>,
) -> ApiResult<Json<NoteEntry>> {
    let r = q.target_ref.as_deref().filter(|r| !r.is_empty());
    Ok(Json(repo.note_at(note_id(&id)?, r).await?))
}

/// `DELETE /v1/notes/{id}`: retract it; only its principal may.
pub(crate) async fn retract(
    State(repo): S,
    auth::MaybePrincipal(who): auth::MaybePrincipal,
    Path(id): Path<String>,
) -> ApiResult<Response> {
    match repo.retract_note(note_id(&id)?, &principal(&who)).await {
        Ok(n) => Ok(Json(n).into_response()),
        Err(Error::Policy(m)) => Ok(auth::reject(
            StatusCode::FORBIDDEN,
            error_code::FORBIDDEN,
            &m,
        )),
        Err(e) => Err(e.into()),
    }
}

/// `POST /v1/notes/{id}/report`. Past the reporter's hourly cap the
/// answer is 429 with `Retry-After`.
pub(crate) async fn report(
    State(repo): S,
    auth::MaybePrincipal(who): auth::MaybePrincipal,
    Path(id): Path<String>,
) -> ApiResult<Response> {
    let name = principal(&who);
    match repo.report_note(note_id(&id)?, &actor(&who, &name)).await {
        Ok(r) => Ok(Json(r).into_response()),
        Err(Error::Invalid(m)) if m.contains(REPORTS_PER_HOUR_MARKER) => Ok(rate_limited(&m)),
        Err(e) => Err(e.into()),
    }
}

/// The caller as an endorser or reporter: a person's token only when the
/// tokens file says `"kind": "human"`; without a tokens file nobody is.
fn actor<'a>(who: &Option<auth::Principal>, name: &'a str) -> NoteActor<'a> {
    NoteActor {
        name,
        human: who
            .as_ref()
            .is_some_and(|p| p.kind == auth::TokenKind::Human),
        may_review: who.as_ref().is_some_and(|p| p.review),
    }
}

/// `POST /v1/notes/{id}/endorse`: a human owner vouches for a note. Not
/// a person's token, not an owner, or the note's writer: 403; a closed or
/// stale note: 409.
pub(crate) async fn endorse(
    State(repo): S,
    auth::MaybePrincipal(who): auth::MaybePrincipal,
    Path(id): Path<String>,
) -> ApiResult<Response> {
    let name = principal(&who);
    match repo.endorse_note(note_id(&id)?, &actor(&who, &name)).await {
        Ok(n) => Ok(Json(n).into_response()),
        Err(Error::Policy(m)) => Ok(auth::reject(
            StatusCode::FORBIDDEN,
            error_code::FORBIDDEN,
            &m,
        )),
        Err(e) => Err(e.into()),
    }
}

/// A 429 for an hourly cap: the window slides, so a minute on the oldest
/// write in it may have left.
fn rate_limited(m: &str) -> Response {
    let mut resp = auth::reject(StatusCode::TOO_MANY_REQUESTS, error_code::RATE_LIMITED, m);
    resp.headers_mut()
        .insert(header::RETRY_AFTER, HeaderValue::from_static("60"));
    resp
}

#[cfg(test)]
mod tests {
    use axum::extract::Query;
    use serde::Deserialize;

    /// How a server from before repeated paths answers them: its query
    /// extractor refuses a field given twice, so `leep status` sees a 400
    /// and shows nothing rather than the notes on one path. One path it
    /// answers as ever.
    #[test]
    fn a_server_before_repeated_paths_refuses_them() {
        #[derive(Deserialize)]
        #[allow(dead_code)]
        struct Before {
            path: Option<String>,
            state: Option<String>,
        }
        let uri: axum::http::Uri = "/v1/notes?path=a&path=b".parse().unwrap();
        assert!(Query::<Before>::try_from_uri(&uri).is_err());
        let uri: axum::http::Uri = "/v1/notes?path=a&state=open".parse().unwrap();
        assert!(Query::<Before>::try_from_uri(&uri).is_ok());
    }
}
