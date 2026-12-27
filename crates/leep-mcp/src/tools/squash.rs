//! `leep_land_squash`: land a review ref on its target as one changeset, as
//! `leep land --squash` does, with no working copy. Every check and the
//! squash's changes come from `leep_cli::commands::squash_plan`, the part of
//! the CLI's squash that reads only the server, so both make the same
//! squash and refuse the same branches.

use std::cell::RefCell;
use std::collections::BTreeMap;

use leep_cli::cache::Cache;
use leep_cli::commands::commit::with_trailers;
use leep_cli::commands::squash_plan::{self, Already, Plan, Want};
use leep_cli::commands::Remote;
use leep_cli::fmt::one_line;
use leep_core::api::LandResponse;
use leep_core::changeset::{EXTRA_AGENT_MODEL, EXTRA_AGENT_REQUEST_ID, EXTRA_AGENT_SESSION};
use leep_core::{Changeset, ChangesetId};
use serde::Deserialize;
use serde_json::{json, Value};

use super::commit::{non_empty, timeless};
use super::merge::refuse_private;
use super::{parse_args, short, ToolError, ToolOutput, ToolResult, DEFAULT_REF};
use crate::Server;

/// Conflicting paths a refused squash names; the rest are counted.
const MAX_PATHS_LISTED: usize = 50;

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Args {
    #[serde(rename = "ref")]
    branch: String,
    target_ref: Option<String>,
    message: Option<String>,
    #[serde(default)]
    exact: bool,
    request_id: Option<String>,
}

/// The request a squash without `request_id` is named by: the branch's
/// head and the target. A retry after a lost answer makes the squash again
/// (a new timestamp, so a new changeset) and the server answers its land
/// with the one the first try landed.
fn squash_request(tip: &ChangesetId, target: &str) -> String {
    format!("squash:{tip}:{target}")
}

impl Server {
    pub(super) fn land_squash(&self, args: Value) -> ToolResult {
        let a: Args = parse_args(args)?;
        let branch = a.branch.trim();
        if branch.is_empty() {
            return Err(ToolError::new(
                "give `ref`, the review ref to land as one changeset",
            ));
        }
        let target = non_empty(a.target_ref.as_deref()).unwrap_or(DEFAULT_REF);
        refuse_private("ref", branch)?;
        refuse_private("target_ref", target)?;
        if branch == target {
            return Err(ToolError::new(
                "`ref` and `target_ref` name the same ref; a squash lands a review ref on another",
            ));
        }
        let Some(given) = non_empty(a.message.as_deref()) else {
            return Err(ToolError::new(
                "give `message`, the squash's message: `area: what` and why",
            ));
        };
        let Some(tip) = self.client.get_ref(branch)?.target else {
            return Err(ToolError(format!(
                "nothing was landed: ref `{branch}` does not exist"
            )));
        };
        let scratch;
        let cache = match &self.cfg.cache {
            Some(c) => c,
            None => {
                scratch = Scratch::new();
                &scratch.cache
            }
        };
        let r = Remote {
            client: &self.client,
            cache,
            base: None,
            target_ref: target,
            json: true,
        };
        let said = RefCell::new(Vec::new());
        let say = |l: &str| said.borrow_mut().push(one_line(l));
        let want = Want {
            branch,
            tip,
            target,
            exact: a.exact,
            against_old_base: false,
        };
        let plan = match squash_plan::plan(&r, &say, &want) {
            Ok(Plan::Squash(p)) => *p,
            Ok(Plan::Already { head, why }) => {
                let (reason, landed_as) = match why {
                    Already::InHistory => ("in_history", None),
                    Already::HasFiles(id) => ("has_files", id),
                };
                return Ok(ToolOutput::json(json!({
                    "status": "nothing_to_land",
                    "reason": reason,
                    "landed_as": landed_as.map(|i| i.to_string()),
                    "ref": branch,
                    "head": tip.to_string(),
                    "target_ref": target,
                    "target_head": head.to_string(),
                    "note": match reason {
                        "in_history" => format!("{branch}'s head is already in {target}'s history; nothing was made or landed."),
                        _ => format!("{target} already has every file {branch} changes as its head has it; nothing was made or landed."),
                    },
                })));
            }
            Err(e) => {
                return Err(ToolError(format!(
                    "NOT LANDED: {}. Nothing was made or landed. With leep-mcp, leep_merge \
                     (ref \"{branch}\", from \"{target}\") brings {target} into {branch}; land \
                     that, run the checks, then call leep_land_squash again.{}",
                    super::describe(&e),
                    said_text(&said.borrow())
                )))
            }
        };
        let request = non_empty(a.request_id.as_deref())
            .map(str::to_string)
            .unwrap_or_else(|| squash_request(&tip, target));
        let trailers = squash_plan::co_authors(&r, &say, &plan.range)?;
        let cs = Changeset {
            parents: vec![plan.base],
            author: self.cfg.author.clone(),
            timestamp: (self.clock)(),
            message: with_trailers(given, &trailers),
            changes: plan.changes,
            extra: self.squash_extra(&request),
        };
        // A repeat of this call after a refusal for review lands the squash
        // that was refused, which an approval may now carry: a new one would
        // need its own.
        let key = timeless(&cs);
        let refused = self.awaiting_review.lock().unwrap().reusable(&key, target);
        let id = match refused {
            Some(id) => id,
            None => {
                let id = squash_plan::create_claiming(&r, &say, &cs, tip, branch, target)?;
                // The whole promise of the tool, so it is checked, not assumed.
                let left = self.client.diff(Some(&tip), &id, None)?.entries;
                if !left.is_empty() {
                    return Err(ToolError(format!(
                        "nothing was landed: the squash {id} differs from {branch} in {} files",
                        left.len()
                    )));
                }
                id
            }
        };
        let fixed = Some((request.as_str(), self.request_land_id(target, &request)));
        let landing = self.land_creating(id, target, false, fixed, Some(&key));
        let (sent, resp) = match landing {
            Ok(x) => x,
            Err(e)
                if self
                    .awaiting_review
                    .lock()
                    .unwrap()
                    .find(id, target)
                    .is_some() =>
            {
                return Err(review_text(e, id, branch, target));
            }
            Err(e) => return Err(e),
        };
        match resp {
            LandResponse::Landed {
                landed, rebased, ..
            } => {
                // The land id landed an earlier squash: it counts only when it
                // has the branch's head's files.
                if sent != id
                    && !self
                        .client
                        .diff(Some(&tip), &sent, None)?
                        .entries
                        .is_empty()
                {
                    return Err(ToolError(format!(
                        "nothing was landed now: request_id `{request}` was used for an earlier \
                         squash, {sent}, which landed on {target} and does not hold {branch} at \
                         {}. Use a new request_id for this squash.",
                        short(&tip)
                    )));
                }
                self.awaiting_review.lock().unwrap().forget(id);
                *self.position.lock().unwrap() = Some((landed, target.to_string()));
                let v = json!({
                    "status": "landed",
                    "landed": landed.to_string(),
                    "squash": sent.to_string(),
                    "ref": branch,
                    "head": tip.to_string(),
                    "target_ref": target,
                    "rebased": rebased,
                    "files_changed": cs.changes.len(),
                });
                let mut out = ToolOutput::json(v);
                if rebased {
                    out.text = format!(
                        "LANDED, REBASED: {target} had moved since {branch} left it, so the \
                         server rebased the squash onto it; {target} is now at {landed}. Its \
                         files are not the ones your checks ran on: run them on {landed}. \
                         `exact: true` refuses instead.\n{}",
                        out.text
                    );
                }
                if !said.borrow().is_empty() {
                    out.text = format!("{}{}", out.text, said_text(&said.borrow()));
                }
                Ok(out)
            }
            LandResponse::Conflicts {
                onto, conflicts, ..
            } => {
                let mut paths: Vec<String> = conflicts
                    .iter()
                    .map(|c| one_line(c.path.as_str()))
                    .collect();
                let n = paths.len();
                paths.truncate(MAX_PATHS_LISTED);
                let more = match n > MAX_PATHS_LISTED {
                    true => format!(" and {} more", n - MAX_PATHS_LISTED),
                    false => String::new(),
                };
                let mut out = ToolOutput::json(json!({
                    "status": "conflict",
                    "ref": branch,
                    "head": tip.to_string(),
                    "target_ref": target,
                    "onto": onto.to_string(),
                    "conflicts": paths,
                    "conflict_count": n,
                }));
                out.is_error = true;
                out.text = format!(
                    "NOT LANDED: {branch} conflicts with what landed on {target} (now {}) in \
                     {}{more}. Nothing was landed. Call leep_merge (ref \"{branch}\", from \
                     \"{target}\"), resolve its conflicts with leep_resolve_and_land, run the \
                     checks, then call leep_land_squash again.\n{}",
                    short(&onto),
                    paths.join(", "),
                    out.text
                );
                Ok(out)
            }
        }
    }

    /// The `agent.*` metadata of a squash this server makes.
    fn squash_extra(&self, request: &str) -> BTreeMap<String, String> {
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
}

/// A refusal for review of the squash `id`: it is the review ref that is
/// asked for, since an approval of every changeset of it carries to the
/// squash (ADR 0129), and the repeat lands this same squash. A rejection
/// keeps the land's own words: asking again would not help.
fn review_text(e: ToolError, id: ChangesetId, branch: &str, target: &str) -> ToolError {
    let Some((said, _)) = e.0.split_once(". Nothing was landed.") else {
        return e;
    };
    if e.0.contains("has a rejection that stands") {
        return e;
    }
    ToolError(format!(
        "{said}. Nothing was landed. Changeset {id} needs a review before it can land on \
         {target}; it is the squash of {branch}. Ask for a review of {branch} with \
         leep_review_request (rev \"{branch}\", ref \"{target}\"): the squash is approved for \
         {target} when every changeset of {branch} is, and `leep review approve` of that \
         request approves them all. Once it is approved, repeat this same call: it lands {id} \
         and makes no new squash."
    ))
}

/// What the plan said along the way, after the answer.
fn said_text(said: &[String]) -> String {
    match said.is_empty() {
        true => String::new(),
        false => format!("\nAlso: {}", said.join(" ")),
    }
}

/// A cache for one call when the server has none: the plan reads
/// changesets and blobs through one. Removed when the call ends.
struct Scratch {
    dir: std::path::PathBuf,
    cache: Cache,
}

impl Scratch {
    fn new() -> Self {
        let nanos = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map_or(0, |d| d.as_nanos());
        let dir =
            std::env::temp_dir().join(format!("leep-mcp-squash-{}-{nanos}", std::process::id()));
        Scratch {
            cache: Cache::new(&dir),
            dir,
        }
    }
}

impl Drop for Scratch {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.dir);
    }
}
