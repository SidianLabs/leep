//! `/v1/agents`: agent identities (ADR 0112, 0119). A principal with the
//! `spawn` grant creates children named `<caller>/<name>`. Since ADR 0119 a
//! child is a signed token (ADR 0117) whose claims carry its grants, so it
//! is valid on every server that lists the signing key and no server
//! stores it: `POST` is a thin wrapper over the delegation `POST
//! /v1/auth/agent` makes, kept for `leep agent spawn` and ADR 0112's wire
//! shape. Nothing is stored, so there is nothing to list, and revocation
//! is the operator's `signed.revoked` list; `GET` and `DELETE` say so.
//! Every spawn is still an `agent.spawned` event on the repository it was
//! asked of, with the parent as its principal.

use axum::extract::{Path, State};
use axum::http::StatusCode;
use axum::response::{IntoResponse, Response};
use axum::Json;
use bytes::Bytes;
use leep_core::agent::{self, SpawnAsk};
use leep_core::api::{error_code, AgentInfo, SpawnAgentRequest, SpawnAgentResponse};
use leep_core::coord::EventKind;

use crate::signed::DelegateRefusal;
use crate::{auth, parse_json, ApiResult, Cfg, S};

/// What a `GET` or `DELETE` of `/v1/agents` answers: identities are signed
/// tokens now, kept by nobody.
fn stateless(what: &str) -> Response {
    auth::reject(
        StatusCode::GONE,
        error_code::INVALID,
        &format!(
            "agent identities are signed tokens (ADR 0119), stored by no server, so there is \
             nothing to {what}: `leep whoami` shows a token's own grants; to revoke one, the \
             operator lists its name (which revokes everything under it) or `jti:<id>` in the \
             tokens file's signed.revoked and reloads; tokens are short-lived"
        ),
    )
}

/// `POST /v1/agents`: issue a signed child token with the grants asked for.
pub(crate) async fn spawn(
    State(repo): S,
    axum::Extension(config): Cfg,
    auth::MaybePrincipal(who): auth::MaybePrincipal,
    body: Bytes,
) -> ApiResult<Response> {
    let req: SpawnAgentRequest = parse_json(&body)?;
    if let Some(g) = &req.github {
        agent::check_github_login(g)?;
    }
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
    let (claims, token) =
        match crate::signed::delegate_for(&config, who.as_ref(), &req.name, &ask, req.github) {
            Ok(issued) => issued,
            Err(DelegateRefusal::Response(r)) => return Ok(*r),
            Err(DelegateRefusal::Error(e)) => return Err(e.into()),
        };
    let parent = who.map(|p| p.name).unwrap_or_default();
    repo.agent_event(EventKind::AgentSpawned, &parent, &claims.sub);
    Ok(answer(parent, claims, token))
}

fn answer(parent: String, claims: crate::signed::Claims, token: String) -> Response {
    let lineage = agent::lineage(&claims.sub);
    let grants = claims.grants();
    (
        StatusCode::CREATED,
        Json(SpawnAgentResponse {
            agent: AgentInfo {
                name: claims.sub.clone(),
                parent,
                state: "live".into(),
                grants,
                created: claims.iat,
                expires: claims.exp,
                revoked: None,
                revoked_by: None,
                github: claims.gh.clone(),
            },
            token,
            lineage,
        }),
    )
        .into_response()
}

/// `GET /v1/agents`: nothing is stored to list (ADR 0119).
pub(crate) async fn list() -> Response {
    stateless("list")
}

/// `DELETE /v1/agents/{name}`: revocation is the operator's list (ADR 0119).
pub(crate) async fn revoke(Path(_name): Path<String>) -> Response {
    stateless("revoke here")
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

/// The refusal when a changeset created under `who`'s root, among those
/// `tip` brings, changes a path outside `who`'s path scopes (ADR 0112): a
/// scope must hold for a root and everything it spawns (ADR 0125). Walks
/// back from `tip` through those changesets and stops at any other root's:
/// work already on the server, which this caller did not write. A path a
/// merge takes unchanged from one of its other parents was not written by
/// the merge. A copy the server made by rebasing is its original's
/// creator's work.
///
/// Copies, and work of the root by other than the caller and its
/// descendants, stop counting once a ref holds them: then they landed, and
/// were judged when they did. Otherwise a narrow child could not build on a
/// trunk its wider root lands on.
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
    let own = |p: &str| p == who.name || agent::is_descendant(p, &who.name);
    let root = |p: &str| p.split('/').next().unwrap_or_default().to_string();
    let callers_root = root(&who.name);
    let mut seen = std::collections::HashSet::new();
    let mut frontier = vec![tip];
    seen.insert(tip);
    while !frontier.is_empty() {
        if seen.len() > MAX_SCOPE_WALK {
            return Ok(Some(out_of_scope(format!(
                "{:?} has a path scope, and more than {MAX_SCOPE_WALK} changesets created \
                 under its root lead to {tip}: too many to check; land in smaller steps",
                who.name
            ))));
        }
        let keys: Vec<leep_core::Hash> = frontier.iter().map(|c| c.0).collect();
        let creators = repo.meta().get_derived_many(CREATED_BY_KIND, &keys).await?;
        let mut next = Vec::new();
        for (id, created) in frontier.iter().zip(creators) {
            let mut by = created.and_then(|b| CreatedBy::decode(&b).ok());
            let copy = by.is_none();
            if copy {
                by = copied_from(repo, *id).await?;
            }
            let Some(by) = by.filter(|c| root(&c.principal) == callers_root) else {
                continue;
            };
            if (copy || !own(&by.principal)) && on_a_ref(repo, *id).await? {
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

/// The creator of the changeset the copy `id` was rebased from, through as
/// many rebases as there were; `None` when `id` is no copy or nobody was
/// recorded.
async fn copied_from(
    repo: &leep_derive::Repo,
    id: leep_core::ChangesetId,
) -> ApiResult<Option<leep_core::review_request::CreatedBy>> {
    let mut at = id;
    let mut walked = 0;
    // `rebase_chain` answers a bounded stretch at a time.
    loop {
        if let Some(by) = repo.created_by_through_rebases(at).await? {
            return Ok(Some(by));
        }
        let chain = repo.rebase_chain(at).await?;
        let Some(&last) = chain.last() else {
            return Ok(None);
        };
        walked += chain.len();
        if walked > MAX_SCOPE_WALK {
            return Err(leep_core::Error::Invalid(format!(
                "{id} was rebased more than {MAX_SCOPE_WALK} times; commit the change again"
            ))
            .into());
        }
        at = last;
    }
}

/// Whether some ref's history holds `id`.
async fn on_a_ref(repo: &leep_derive::Repo, id: leep_core::ChangesetId) -> ApiResult<bool> {
    for head in repo.meta().list_refs().await?.into_values() {
        if repo.is_ancestor(id, head).await? {
            return Ok(true);
        }
    }
    Ok(false)
}
