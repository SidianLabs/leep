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
use leep_core::review_request::{CreatedBy, CREATED_BY_KIND};
use leep_core::ChangesetId;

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

/// Merges one path-scope check compares with Leep's own, each of which costs
/// about what making it did. A branch that merges the trunk every working
/// day stays below this for a year. Merges found clean before are not
/// counted, so a longer one gets further each time it is sent.
const MAX_MERGE_CHECKS: usize = 256;

/// The refusal when a changeset created under `who`'s root, among those
/// `tip` would bring to `target_ref`, writes a path outside `who`'s path
/// scopes (ADR 0112): a scope must hold for a root and everything it spawns
/// (ADR 0126).
///
/// Walks everything `tip` would bring, whoever made it, down to what
/// `target_ref` already holds, which landed and was judged then. Unless a
/// land policy guards `target_ref`, what the trunk holds ends the walk too:
/// a branch is brought up to date with that. Another root's changesets are
/// walked through but not checked. A copy the server made by rebasing is its
/// original's creator's work, or the caller's if nobody was recorded.
pub(crate) async fn path_scope(
    repo: &leep_derive::Repo,
    who: Option<&auth::Principal>,
    target_ref: &str,
    tip: ChangesetId,
) -> ApiResult<Option<Response>> {
    let Some(who) = who else {
        return Ok(None);
    };
    let grants = &who.grants;
    if grants.paths.is_empty() {
        return Ok(None);
    }
    let root = |p: &str| p.split('/').next().unwrap_or_default().to_string();
    let callers_root = root(&who.name);
    let refuse = |id: &ChangesetId, path: &leep_core::RepoPath, how: &str| {
        Ok(Some(out_of_scope(format!(
            "{:?} may not change {:?}: changeset {id} {how}, and its path scope (\"paths\") \
             is {:?}; leave that file to an identity whose scope covers it",
            who.name,
            path.as_str(),
            grants.paths
        ))))
    };
    let guarded = repo.land_policy().is_some_and(|p| p.applies_to(target_ref));
    let mut heads = Vec::new();
    for name in [Some(target_ref), (!guarded).then(|| repo.default_ref())] {
        let Some(name) = name else { continue };
        if let Some(h) = repo.meta().get_ref(name).await? {
            if !heads.contains(&h) {
                heads.push(h);
            }
        }
    }
    let mut seen = std::collections::HashSet::from([tip]);
    let mut frontier = vec![tip];
    let mut merge_checks = 0;
    while !frontier.is_empty() {
        if seen.len() > MAX_SCOPE_WALK {
            return Ok(Some(out_of_scope(format!(
                "{:?} has a path scope, and more than {MAX_SCOPE_WALK} changesets lead to \
                 {tip} that {target_ref:?} does not hold: too many to check; land in smaller \
                 steps",
                who.name
            ))));
        }
        let mut new = Vec::new();
        for id in std::mem::take(&mut frontier) {
            if !on_any(repo, id, &heads).await? {
                new.push(id);
            }
        }
        let keys: Vec<leep_core::Hash> = new.iter().map(|c| c.0).collect();
        let creators = repo.meta().get_derived_many(CREATED_BY_KIND, &keys).await?;
        for (id, created) in new.iter().zip(creators) {
            let ours = match created.and_then(|b| CreatedBy::decode(&b).ok()) {
                Some(by) => root(&by.principal) == callers_root,
                None => match copied_from(repo, *id).await? {
                    Copied::From(by) => root(&by.principal) == callers_root,
                    Copied::FromUnrecorded => true,
                    Copied::No => false,
                },
            };
            let cs = repo.get_changeset(*id).await?;
            if ours && cs.parents.len() > 1 {
                if !repo.merge_known_clean(*id, grants) {
                    merge_checks += 1;
                    if merge_checks > MAX_MERGE_CHECKS {
                        return Ok(Some(out_of_scope(format!(
                            "{:?} has a path scope, and more than {MAX_MERGE_CHECKS} merges \
                             lead to {tip} that {target_ref:?} does not hold: too many to \
                             check at once; land in smaller steps, or send this again to \
                             check the next ones",
                            who.name
                        ))));
                    }
                }
                if let Some(p) = repo.merge_writes_outside(*id, grants).await? {
                    return refuse(id, &p, "does not hold it as a clean merge would");
                }
            } else if ours {
                let outside = |p: &&leep_core::RepoPath| !grants.path_allowed(p.as_str());
                if let Some(p) = cs.changes.keys().find(outside) {
                    return refuse(id, p, "changes it");
                }
            }
            frontier.extend(cs.parents.into_iter().filter(|p| seen.insert(*p)));
        }
    }
    Ok(None)
}

/// Whose work a changeset with no creator of its own is.
enum Copied {
    /// Not a copy the server made by rebasing.
    No,
    /// A copy, through as many rebases as there were, of this one's work.
    From(CreatedBy),
    /// A copy of a changeset whose creator was never recorded.
    FromUnrecorded,
}

async fn copied_from(repo: &leep_derive::Repo, id: ChangesetId) -> ApiResult<Copied> {
    let mut at = id;
    let mut walked = 0;
    // `rebase_chain` answers a bounded stretch at a time.
    loop {
        let chain = repo.rebase_chain(at).await?;
        let Some(&last) = chain.last() else {
            return Ok(if at == id {
                Copied::No
            } else {
                Copied::FromUnrecorded
            });
        };
        if let Some(by) = repo.created_by_through_rebases(at).await? {
            return Ok(Copied::From(by));
        }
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

/// Whether the history of one of `heads` holds `id`.
async fn on_any(
    repo: &leep_derive::Repo,
    id: ChangesetId,
    heads: &[ChangesetId],
) -> ApiResult<bool> {
    for &head in heads {
        if id == head || repo.is_ancestor(id, head).await? {
            return Ok(true);
        }
    }
    Ok(false)
}
