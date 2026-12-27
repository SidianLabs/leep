//! `leep_merge`: bring another ref into a review ref on the server, as
//! `leep merge FROM` followed by `leep land --ref REF` does, with no working
//! copy. A clean merge is stored by `POST /v1/merge` and landed on the ref;
//! a conflicted one is reported for `leep_resolve_and_land`, which makes the
//! two-parent changeset a `leep commit` after `leep merge` would make.

use std::collections::{BTreeMap, BTreeSet};

use leep_core::api::{Authorship, Conflict, LandResponse, MergeRequest, MergeResponse};
use leep_core::changeset::{EXTRA_AGENT_MODEL, EXTRA_AGENT_REQUEST_ID, EXTRA_AGENT_SESSION};
use leep_core::{ChangesetId, FileChange, RepoPath};
use serde::Deserialize;
use serde_json::{json, Value};

use super::commit::non_empty;
use super::{parse_args, short, ToolError, ToolOutput, ToolResult, DEFAULT_REF};
use crate::Server;

/// Times a clean merge is made again because the ref moved before it
/// landed. The land refuses a merge it would have to replay onto a moved
/// head (it never flattens one), so each try starts from the ref's new head.
const MAX_TRIES: usize = 3;

/// The name prefix of private review refs (ADR 0130). Their work must not
/// reach a ref others can read, nor theirs one, through a merge.
pub(super) const PRIVATE_PREFIX: &str = "private/";

/// Clean paths a merge's conflict report lists; the rest are counted. A
/// merge of the default ref brings in everyone's work.
const MAX_CLEAN_LISTED: usize = 200;

/// What a conflicted merge keeps for its resolution, beyond what every
/// remembered conflict keeps.
#[derive(Clone)]
pub(crate) struct MergeFrom {
    /// The ref or revision the agent named, for the texts.
    pub from: String,
    pub message: String,
    pub extra: BTreeMap<String, String>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Args {
    #[serde(rename = "ref")]
    target: String,
    from: Option<String>,
    message: Option<String>,
    request_id: Option<String>,
}

/// Refuse a private review ref by name, before anything is made.
pub(super) fn refuse_private(role: &str, name: &str) -> Result<(), ToolError> {
    if name.trim_start_matches("refs/").starts_with(PRIVATE_PREFIX) {
        return Err(ToolError(format!(
            "nothing was made or landed: {role} `{name}` is a private review ref, and this \
             tool does not work with private refs: their work must not reach a ref others \
             can read. Work on it with the leep CLI."
        )));
    }
    Ok(())
}

/// A stable name for a conflicted merge of `theirs` into `ours`.
pub(crate) fn merge_conflict_id(ours: &ChangesetId, theirs: &ChangesetId) -> String {
    let mut h = blake3::Hasher::new();
    h.update(b"leep-mcp-merge-conflict\0");
    h.update(ours.to_string().as_bytes());
    h.update(b"\0");
    h.update(theirs.to_string().as_bytes());
    h.finalize().as_bytes()[..8]
        .iter()
        .map(|x| format!("{x:02x}"))
        .collect()
}

/// The request a merge without `request_id` is named by: the same two heads
/// make the same merge, so a retry after a lost answer lands at most once.
fn merge_request(ours: &ChangesetId, theirs: &ChangesetId) -> String {
    format!("merge:{}", merge_conflict_id(ours, theirs))
}

impl Server {
    pub(super) fn merge_ref(&self, args: Value) -> ToolResult {
        let a: Args = parse_args(args)?;
        let target = a.target.trim();
        if target.is_empty() {
            return Err(ToolError::new("give `ref`, the review ref to merge into"));
        }
        let from = non_empty(a.from.as_deref()).unwrap_or(DEFAULT_REF);
        refuse_private("ref", target)?;
        refuse_private("from", from)?;
        if target == DEFAULT_REF {
            return Err(ToolError(format!(
                "nothing was merged: leep_merge brings work into a review ref; it does not move \
                 {DEFAULT_REF}. Work reaches {DEFAULT_REF} by a land."
            )));
        }
        if target == from {
            return Err(ToolError::new("`ref` and `from` name the same ref"));
        }
        let mut moved = Vec::new();
        for _ in 0..MAX_TRIES {
            let Some(ours) = self.client.get_ref(target)?.target else {
                return Err(ToolError(format!(
                    "nothing was merged: ref `{target}` does not exist"
                )));
            };
            let theirs = self.resolve_rev(Some(from))?;
            let request = non_empty(a.request_id.as_deref())
                .map(str::to_string)
                .unwrap_or_else(|| merge_request(&ours, &theirs));
            let base = self.client.merge_base(&ours, &theirs)?.base;
            if ours == theirs || base == Some(theirs) {
                return Ok(ToolOutput::json(json!({
                    "status": "unchanged",
                    "ref": target,
                    "from": from,
                    "head": ours.to_string(),
                    "note": format!("{target} already holds {from} ({}); nothing to merge.", short(&theirs)),
                })));
            }
            let (landed, how) = if base == Some(ours) {
                // The ref is below `from`: it moves up to it, as `leep merge`
                // fast-forwards.
                (
                    self.land_merge(theirs, ours, target, &request)?,
                    "fast_forward",
                )
            } else {
                let message = non_empty(a.message.as_deref())
                    .map(str::to_string)
                    .unwrap_or_else(|| format!("Merge {from} ({}) into {target}", short(&theirs)));
                let extra = self.merge_extra(&request);
                let req = MergeRequest {
                    parents: [ours, theirs],
                    message: message.clone(),
                    authorship: Authorship {
                        author: self.cfg.author.clone(),
                        timestamp: Some((self.clock)()),
                    },
                    extra: extra.clone(),
                };
                match self.client.merge(&req)? {
                    MergeResponse::Merged { id } => {
                        (self.land_merge(id, ours, target, &request)?, "merged")
                    }
                    MergeResponse::Conflicts { conflicts, clean } => {
                        let m = MergeFrom {
                            from: from.to_string(),
                            message,
                            extra,
                        };
                        return self.merge_conflict_report(
                            target, ours, theirs, &conflicts, &clean, &request, m,
                        );
                    }
                }
            };
            match landed {
                Some(landed) => {
                    *self.position.lock().unwrap() = Some((landed, target.to_string()));
                    let mut v = json!({
                        "status": how,
                        "ref": target,
                        "from": from,
                        "landed": landed.to_string(),
                        "ours": ours.to_string(),
                        "theirs": theirs.to_string(),
                    });
                    if !moved.is_empty() {
                        v["note"] = json!(format!(
                            "{target} moved while merging ({}); the merge was made again on its \
                             new head.",
                            moved.join(", ")
                        ));
                    }
                    return Ok(ToolOutput::json(v));
                }
                None => moved.push(short(&ours)),
            }
        }
        Err(ToolError(format!(
            "nothing was merged: {target} moved {MAX_TRIES} times while merging {from} into it \
             (heads {}); call leep_merge again.",
            moved.join(", ")
        )))
    }

    /// The `agent.*` metadata of a merge this server makes.
    fn merge_extra(&self, request: &str) -> BTreeMap<String, String> {
        let mut extra = BTreeMap::new();
        for (k, v) in [
            (EXTRA_AGENT_MODEL, self.cfg.agent_model.clone()),
            (EXTRA_AGENT_SESSION, self.agent_session()),
        ] {
            if let Some(v) = v.filter(|v| !v.is_empty()) {
                extra.insert(k.to_string(), v);
            }
        }
        extra.insert(EXTRA_AGENT_REQUEST_ID.to_string(), request.to_string());
        extra
    }

    /// Land `cs` (a merge whose first parent is `expected`, the ref's head
    /// it was made on, or a changeset above that head) on `target`. `None`
    /// when the ref is no longer at `expected`: the land refuses to replay a
    /// merge (it never flattens one), so the caller starts over from the new
    /// head. Any other failure is the error.
    pub(super) fn land_merge(
        &self,
        cs: ChangesetId,
        expected: ChangesetId,
        target: &str,
        request: &str,
    ) -> Result<Option<ChangesetId>, ToolError> {
        let id = self.request_land_id(target, request);
        let result = self.land_creating(cs, target, false, Some((request, id)), None);
        match result {
            Ok((_, LandResponse::Landed { landed, .. })) => Ok(Some(landed)),
            // Not for a merge (it is refused first), but a moved ref all the
            // same.
            Ok((_, LandResponse::Conflicts { .. })) => Ok(None),
            Err(e) => {
                // A moved ref is read, not guessed from the error's words.
                if self.client.get_ref(target)?.target != Some(expected) {
                    Ok(None)
                } else {
                    Err(e)
                }
            }
        }
    }

    #[allow(clippy::too_many_arguments)]
    fn merge_conflict_report(
        &self,
        target: &str,
        ours: ChangesetId,
        theirs: ChangesetId,
        conflicts: &[Conflict],
        clean: &BTreeMap<RepoPath, FileChange>,
        request: &str,
        m: MergeFrom,
    ) -> ToolResult {
        let from = m.from.clone();
        let id = self.remember_merge_conflict(target, ours, theirs, conflicts, clean, request, m);
        let (items, found, mut clean_paths) =
            self.conflict_items(conflicts, clean, ours, theirs)?;
        let clean_count = clean_paths.len();
        clean_paths.truncate(MAX_CLEAN_LISTED);
        let sides = format!(
            "`ours` (and `<<<<<<< ours`) is {target} as it is now, at {}; `theirs` (and \
             `>>>>>>> theirs`) is {from}, at {}; `base` (`||||||| original`) is the version \
             both started from. Neither side is only your work: {target} holds your change and \
             {from} holds others' work.",
            short(&ours),
            short(&theirs)
        );
        let mut guidance = format!(
            "Nothing was merged: {target} is unchanged. Decide the correct final content for \
             each conflicting path, keeping both sides' intent, then call leep_resolve_and_land \
             with conflict_id \"{id}\" and `resolutions` holding ONLY the conflicting paths (full \
             resolved content, or delete:true). The cleanly merged paths are kept for you. That \
             call makes the merge (parents {} and {}) and lands it on {target}. If it says the \
             conflict is not remembered (the MCP server restarted), call leep_merge again with \
             the same arguments: the same two heads give the same report.",
            short(&ours),
            short(&theirs)
        );
        let conflicted: BTreeSet<&RepoPath> = conflicts.iter().map(|c| &c.path).collect();
        if let Some(rules) = super::commit::rename_guidance(conflicts, &conflicted, true) {
            guidance = format!("{guidance} {rules}");
        }
        let mut v = json!({
            "status": "conflict",
            "conflict_id": id,
            "ref": target,
            "from": from,
            "onto": ours.to_string(),
            "theirs": theirs.to_string(),
            "conflicts": items,
            "clean_paths": clean_paths,
            "sides": sides,
            "guidance": guidance,
        });
        if clean_count > MAX_CLEAN_LISTED {
            v["clean_count"] = json!(clean_count);
        }
        let mut out = ToolOutput::json(v).with_item(super::hidden::notice(&found));
        if let (Some(s), false) = (out.structured.as_mut(), found.is_empty()) {
            s["hidden"] = json!(super::hidden::notice_lines(&found));
        }
        out.is_error = true;
        out.text = format!("NOT MERGED: conflicts with {from}. {sides}\n{}", out.text);
        Ok(out)
    }
}
