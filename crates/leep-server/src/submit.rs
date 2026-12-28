//! `POST /v1/submit` (ADR 0150): a small change's files, changeset and land
//! in one request. It runs the handlers of the separate requests one after
//! the other, on their own bodies, so every check, hook, metric and order of
//! durability is theirs; this module only splits the body and joins the
//! answers.

use std::collections::HashSet;
use std::sync::Arc;

use axum::extract::{Query, State};
use axum::http::{header, HeaderMap};
use axum::response::{IntoResponse, Response};
use axum::{Extension, Json};
use bytes::Bytes;
use http_body_util::BodyExt;
use leep_core::api::{CreateChangesetResponse, SubmitLand, SubmitResponse, SubmitStored};
use leep_core::{Changeset, Error, FileChange, Hash, LandId};
use leep_derive::Repo;

use crate::{auth, coord, limits, parse_json, ApiResult, Cfg, S};

pub(crate) async fn submit(
    State(repo): S,
    Extension(config): Cfg,
    auth::MaybePrincipal(who): auth::MaybePrincipal,
    coordination: Option<Extension<Arc<coord::Coordination>>>,
    hold: Option<Extension<limits::BodyHold>>,
    headers: HeaderMap,
    body: Bytes,
) -> ApiResult<Response> {
    let parts = leep_core::submit::decode(&body)?;
    let changeset = body.slice_ref(parts.changeset);
    let files = body.slice_ref(parts.files);
    // Copied out: the land may wait in the queue, and the body must not be
    // kept in memory for it.
    let land_json = parts.land.map(Bytes::copy_from_slice);
    drop(body);

    // Everything that can be refused without the store, before it is asked.
    let land: Option<SubmitLand> = land_json.as_deref().map(parse_json).transpose()?;
    let mut cs: Changeset = crate::parse_large_json(changeset.clone()).await?;
    if let Some(l) = &land {
        let (back, id) = leep_derive::changeset_id(cs).await?;
        cs = back;
        if l.land.changeset != id {
            return Err(Error::Invalid(format!(
                "the land names changeset {}, but the changeset in the body is {id}",
                l.land.changeset
            ))
            .into());
        }
        if let Some(refused) = crate::land_ref_gate(who.as_ref(), &l.land.target_ref) {
            return Ok(refused);
        }
    }
    check_files_named(&cs, &files)?;
    let stop_paths: Option<Vec<String>> = land
        .as_ref()
        .filter(|l| l.stop_on_notices)
        .map(|_| cs.changes.keys().map(|p| p.to_string()).collect());
    drop(cs);
    let land_key = land.and_then(|l| Some((l.land.target_ref, l.land.land_id?)));

    let Json(uploaded) = crate::blob_upload(State(repo.clone()), files).await?;
    let mut stored = SubmitStored {
        files: uploaded.stored,
        ..Default::default()
    };
    let create_headers = match &stop_paths {
        Some(_) => crate::sessions::asking_for_stops(headers.clone()),
        None => headers.clone(),
    };
    let created = crate::create_changeset(
        State(repo.clone()),
        auth::MaybePrincipal(who.clone()),
        Query(Default::default()),
        create_headers,
        changeset,
    )
    .await;
    let CreateChangesetResponse { id, notices, .. } = match created {
        Ok(Json(r)) => r,
        Err(e) => return Ok(refused_after(e.into_response(), &stored).await),
    };
    stored.changeset = Some(id);
    stored.notices = notices;
    let stops = stop_paths.is_some_and(|p| stored.notices.iter().any(|n| n.stops_land(&p)));
    // Not a repeat whose land went through before: nothing is left to stop,
    // and the land is answered from its record.
    let stopped = stops && !landed_before(&repo, land_key).await;
    let Some(land_json) = land_json.filter(|_| !stopped) else {
        return Ok(Json(SubmitResponse {
            stored,
            stopped,
            land: None,
        })
        .into_response());
    };
    // The body is gone: a land waiting its turn holds none of the budget.
    if let Some(Extension(hold)) = hold {
        hold.release();
    }
    // Never `FromPeer`: a submit is not forwarded, only its land is, as the
    // land's own request (`coord::HttpForward`).
    let landed = crate::land(
        State(repo),
        Extension(config),
        auth::MaybePrincipal(who),
        coordination,
        None,
        headers,
        land_json,
    )
    .await;
    let resp = match landed {
        Ok(r) if r.status().is_success() => r,
        Ok(r) => return Ok(refused_after(r, &stored).await),
        Err(e) => return Ok(refused_after(e.into_response(), &stored).await),
    };
    // As JSON values, so fields of a newer leader's answer are kept. A
    // failure here is a 500: the land went through, and its id answers it.
    let unread = |e: String| Error::Other(format!("reading a submit's land answer: {e}"));
    let body = whole(resp.into_body()).await.map_err(unread)?;
    let answer = serde_json::from_slice(&body).map_err(|e| unread(e.to_string()))?;
    let mut out = serde_json::to_value(SubmitResponse {
        stored,
        stopped: false,
        land: None,
    })
    .map_err(|e| unread(e.to_string()))?;
    out["land"] = answer;
    Ok(Json(out).into_response())
}

/// Whether the ref has a land recorded under this land id. Unknown reads as
/// no: a stop is then about this request only, as it always is.
async fn landed_before(repo: &Repo, key: Option<(String, LandId)>) -> bool {
    let Some((target_ref, id)) = key else {
        return false;
    };
    let found = repo.meta().find_lands(&target_ref, &[id]).await;
    found.is_ok_and(|r| r.iter().any(Option::is_some))
}

/// Every file of the batch must be content the changeset names: a submit is
/// one change, not a way to store something beside it. The batch's framing is
/// checked here too, and its hashes by the upload.
fn check_files_named(cs: &Changeset, files: &[u8]) -> ApiResult<()> {
    let named: HashSet<Hash> = cs
        .changes
        .values()
        .filter_map(|c| match c {
            FileChange::Modify { content, .. } => Some(*content),
            FileChange::Delete => None,
        })
        .collect();
    let sent = leep_core::blob_batch::decode_upload(files, leep_core::api::MAX_BLOB_UPLOAD_BATCH)?;
    match sent.iter().find(|(h, _)| !named.contains(h)) {
        Some((h, _)) => Err(Error::Invalid(format!(
            "file {h} in the body is not named by its changeset; nothing was stored"
        ))
        .into()),
        None => Ok(()),
    }
}

/// `resp`, a refusal or failure after `stored` was stored, saying so as
/// `submitted` in its JSON body. Status, code and headers stay its own.
async fn refused_after(resp: Response, stored: &SubmitStored) -> Response {
    let (mut parts, body) = resp.into_parts();
    let body = whole(body).await.unwrap_or_default();
    let with = serde_json::from_slice::<serde_json::Value>(&body)
        .ok()
        .filter(|v| v.is_object())
        .and_then(|mut v| {
            v["submitted"] = serde_json::to_value(stored).ok()?;
            serde_json::to_vec(&v).ok()
        });
    parts.headers.remove(header::CONTENT_LENGTH);
    Response::from_parts(parts, with.map_or(body, Bytes::from).into())
}

async fn whole(body: axum::body::Body) -> Result<Bytes, String> {
    body.collect()
        .await
        .map(|b| b.to_bytes())
        .map_err(|e| e.to_string())
}
