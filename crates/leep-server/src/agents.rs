//! `/v1/agents`: delegated agent identities (ADR 0112). A principal with
//! the `spawn` grant creates children named `<caller>/<name>`, lists its
//! descendants and revokes any of them with theirs. Every spawn and revoke
//! is an `agent.spawned` / `agent.revoked` event with the actor as its
//! principal, and the row keeps who did it for good.

use axum::extract::{Path, Query, State};
use axum::http::StatusCode;
use axum::response::{IntoResponse, Response};
use axum::Json;
use bytes::Bytes;
use leep_core::agent::{self, Identity, NewIdentity, SpawnAsk};
use leep_core::api::{
    error_code, AgentInfo, ListAgentsResponse, RevokeAgentResponse, SpawnAgentRequest,
    SpawnAgentResponse,
};
use leep_core::coord::EventKind;
use leep_core::Error;
use serde::Deserialize;

use crate::{auth, parse_json, ApiResult, Cfg, S};

const NEEDS_AUTH: &str = "delegated identities need authentication: this server runs without a \
                          tokens file";

/// Most identities one `GET /v1/agents` page answers.
const MAX_PAGE: usize = 500;

fn no_store() -> Error {
    Error::Invalid(
        "this server's metadata store keeps no delegated identities (schema before migration \
         12, or a store without them)"
            .into(),
    )
}

pub(crate) fn info(i: Identity, now: i64) -> AgentInfo {
    let state = if i.revoked.is_some() {
        "revoked"
    } else if now >= i.expires {
        "expired"
    } else {
        "live"
    };
    AgentInfo {
        name: i.name,
        parent: i.parent,
        state: state.into(),
        grants: i.grants,
        created: i.created,
        expires: i.expires,
        revoked: i.revoked,
        revoked_by: i.revoked_by,
        github: i.github,
    }
}

/// A fresh random token, hex, like `leep-server gen-token` makes.
fn fresh_token() -> Result<String, Error> {
    let mut raw = [0u8; 32];
    getrandom::fill(&mut raw).map_err(|e| Error::Other(format!("no system randomness: {e}")))?;
    Ok(hex::encode(raw))
}

/// `POST /v1/agents`.
pub(crate) async fn spawn(
    State(repo): S,
    axum::Extension(config): Cfg,
    auth::MaybePrincipal(who): auth::MaybePrincipal,
    body: Bytes,
) -> ApiResult<Response> {
    let req: SpawnAgentRequest = parse_json(&body)?;
    let Some(who) = who else {
        return Err(Error::Invalid(NEEDS_AUTH.into()).into());
    };
    if !who.grants.spawn {
        return Ok(auth::reject(
            StatusCode::FORBIDDEN,
            error_code::FORBIDDEN,
            &format!(
                "{:?} may not spawn identities: its token has no \"spawn\" grant (a tokens-file \
                 entry with \"spawn\": true, or a parent that granted spawn)",
                who.name
            ),
        ));
    }
    let store = repo.meta().identity_store().ok_or_else(no_store)?;
    agent::check_segment(&req.name)?;
    if let Some(g) = &req.github {
        agent::check_github_login(g)?;
    }
    if who.lineage.len() > agent::MAX_DEPTH {
        return Err(Error::Policy(format!(
            "{:?} is {} levels below its root; identities nest at most {} deep",
            who.name,
            who.lineage.len() - 1,
            agent::MAX_DEPTH
        ))
        .into());
    }
    let name = format!("{}/{}", who.name, req.name);
    if config.auth.as_ref().is_some_and(|a| a.has_name(&name)) {
        return Err(agent::name_taken(&name).into());
    }
    let now = leep_core::store::unix_now();
    let ask = SpawnAsk {
        role: req.role,
        refs: req.refs,
        paths: req.paths,
        checks: req.checks,
        review: req.review,
        spawn: req.spawn,
        review_for: req.review_for,
        ttl: req.ttl,
    };
    let (grants, expires) = agent::narrow(&who.grants, who.expires, &ask, now)?;
    let token = fresh_token()?;
    let digest = *blake3::hash(token.as_bytes()).as_bytes();
    let root = who
        .lineage
        .first()
        .cloned()
        .unwrap_or_else(|| who.name.clone());
    let identity = store
        .create_identity(&NewIdentity {
            identity: Identity {
                name: name.clone(),
                parent: who.name.clone(),
                root,
                grants,
                author: who.author.clone(),
                github: req.github,
                created: now,
                expires,
                revoked: None,
                revoked_by: None,
            },
            digest,
        })
        .await?;
    repo.agent_event(EventKind::AgentSpawned, &who.name, &name);
    metrics::counter!("leep_delegated_identities_spawned_total").increment(1);
    tracing::info!(parent = %who.name, identity = %name, expires, "spawned delegated identity");
    let lineage = agent::lineage(&name);
    Ok((
        StatusCode::CREATED,
        Json(SpawnAgentResponse {
            agent: info(identity, now),
            token,
            lineage,
        }),
    )
        .into_response())
}

#[derive(Deserialize)]
pub(crate) struct ListQuery {
    after: Option<String>,
    limit: Option<usize>,
}

/// `GET /v1/agents`: the caller's descendants.
pub(crate) async fn list(
    State(repo): S,
    auth::MaybePrincipal(who): auth::MaybePrincipal,
    Query(q): Query<ListQuery>,
) -> ApiResult<Json<ListAgentsResponse>> {
    let Some(who) = who else {
        return Err(Error::Invalid(NEEDS_AUTH.into()).into());
    };
    let Some(store) = repo.meta().identity_store() else {
        return Ok(Json(ListAgentsResponse::default()));
    };
    let limit = q.limit.unwrap_or(MAX_PAGE).clamp(1, MAX_PAGE);
    let mut rows = store
        .list_descendants(&who.name, q.after.as_deref(), limit + 1)
        .await?;
    let next = (rows.len() > limit).then(|| {
        rows.truncate(limit);
        rows.last().map(|i| i.name.clone()).unwrap_or_default()
    });
    let now = leep_core::store::unix_now();
    Ok(Json(ListAgentsResponse {
        agents: rows.into_iter().map(|i| info(i, now)).collect(),
        next,
    }))
}

/// `name` as the caller meant it: in full when it starts with
/// `<caller>/`, else relative to the caller.
fn resolve(caller: &str, name: &str) -> String {
    let name = name.trim_matches('/');
    if agent::is_descendant(name, caller) {
        name.to_string()
    } else {
        format!("{caller}/{name}")
    }
}

/// `DELETE /v1/agents/{name}`: revoke a descendant and all of its own.
pub(crate) async fn revoke(
    State(repo): S,
    auth::MaybePrincipal(who): auth::MaybePrincipal,
    Path(name): Path<String>,
) -> ApiResult<Json<RevokeAgentResponse>> {
    let Some(who) = who else {
        return Err(Error::Invalid(NEEDS_AUTH.into()).into());
    };
    let store = repo.meta().identity_store().ok_or_else(no_store)?;
    let full = resolve(&who.name, &name);
    // Only below the caller, and the same answer for "not yours" as for
    // "none": a caller learns nothing of other lineages.
    let found = if agent::is_descendant(&full, &who.name) {
        store.get_identity(&full).await?
    } else {
        None
    };
    if found.is_none() {
        return Err(Error::NotFound(format!(
            "no identity {full:?} below {:?} (GET /v1/agents lists them)",
            who.name
        ))
        .into());
    }
    let now = leep_core::store::unix_now();
    let revoked = store.revoke_identity(&full, &who.name, now).await?;
    if !revoked.is_empty() {
        repo.agent_event(EventKind::AgentRevoked, &who.name, &full);
        metrics::counter!("leep_delegated_identities_revoked_total")
            .increment(revoked.len() as u64);
        tracing::info!(by = %who.name, identity = %full, count = revoked.len(), "revoked delegated identities");
    }
    Ok(Json(RevokeAgentResponse { revoked }))
}

/// Most changesets one path-scope check walks before it gives up.
const MAX_SCOPE_WALK: usize = 10_000;

pub(crate) fn out_of_scope(msg: String) -> Response {
    metrics::counter!("leep_scope_refusals_total").increment(1);
    auth::reject(StatusCode::FORBIDDEN, error_code::OUT_OF_SCOPE, &msg)
}

/// The refusal when `who` may not `verb` ref `name` (ADR 0112): its ref
/// patterns, from its tokens-file entry or its spawn, do not match it.
pub(crate) fn ref_scope(who: Option<&auth::Principal>, name: &str, verb: &str) -> Option<Response> {
    let who = who?;
    if who.grants.ref_allowed(name) {
        return None;
    }
    Some(out_of_scope(format!(
        "{:?} may not {verb} ref {name:?}: its ref scope (\"refs\") is {:?}; use a ref it \
         covers, or ask an identity whose scope covers {name:?}",
        who.name, who.grants.refs
    )))
}

/// The refusal when a changeset `who` (or one of its descendants) created,
/// among those `tip` brings, changes a path outside `who`'s path scopes
/// (ADR 0112). Walks back from `tip` through the changesets the caller's
/// lineage created and stops at any other creator's: work already on the
/// server, which this caller did not write. A path a merge takes unchanged
/// from one of its other parents was not written by the merge.
pub(crate) async fn path_scope(
    repo: &leep_derive::Repo,
    who: Option<&auth::Principal>,
    tip: leep_core::ChangesetId,
) -> ApiResult<Option<Response>> {
    use leep_core::review_request::{CreatedBy, CREATED_BY_KIND};
    let Some(who) = who else {
        return Ok(None);
    };
    if who.grants.paths.is_empty() {
        return Ok(None);
    }
    let mine = |p: &str| p == who.name || agent::is_descendant(p, &who.name);
    let mut seen = std::collections::HashSet::new();
    let mut frontier = vec![tip];
    seen.insert(tip);
    while !frontier.is_empty() {
        if seen.len() > MAX_SCOPE_WALK {
            return Ok(Some(out_of_scope(format!(
                "{:?} has a path scope, and more than {MAX_SCOPE_WALK} changesets it created \
                 lead to {tip}: too many to check; land in smaller steps",
                who.name
            ))));
        }
        let keys: Vec<leep_core::Hash> = frontier.iter().map(|c| c.0).collect();
        let creators = repo.meta().get_derived_many(CREATED_BY_KIND, &keys).await?;
        let mut next = Vec::new();
        for (id, created) in frontier.iter().zip(creators) {
            let by = created.and_then(|b| CreatedBy::decode(&b).ok());
            if !by.is_some_and(|c| mine(&c.principal)) {
                continue;
            }
            let cs = repo.get_changeset(*id).await?;
            for (path, change) in &cs.changes {
                if who.grants.path_allowed(path.as_str()) {
                    continue;
                }
                let mut taken = false;
                for other in cs.parents.iter().skip(1) {
                    let there = repo.lookup_file(*other, path).await?;
                    taken = match (change, there) {
                        (leep_core::FileChange::Delete, None) => true,
                        (leep_core::FileChange::Modify { content, kind, .. }, Some(f)) => {
                            f.content == *content && f.kind == *kind
                        }
                        _ => false,
                    };
                    if taken {
                        break;
                    }
                }
                if !taken {
                    return Ok(Some(out_of_scope(format!(
                        "{:?} may not change {:?}: changeset {id} changes it, and its path \
                         scope (\"paths\") is {:?}; leave that file to an identity whose scope \
                         covers it",
                        who.name,
                        path.as_str(),
                        who.grants.paths
                    ))));
                }
            }
            for p in cs.parents {
                if seen.insert(p) {
                    next.push(p);
                }
            }
        }
        frontier = next;
    }
    Ok(None)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn names_resolve_in_full_or_relative() {
        assert_eq!(resolve("a", "a/b/c"), "a/b/c");
        assert_eq!(resolve("a", "b"), "a/b");
        assert_eq!(resolve("a/b", "c/"), "a/b/c");
        // Not the caller's prefix: read as relative, so never another lineage.
        assert_eq!(resolve("a", "x/y"), "a/x/y");
        assert_eq!(resolve("a", "ab/c"), "a/ab/c");
    }
}
