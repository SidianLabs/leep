//! `leep_land_squash`: land a review ref on its target as one changeset, as
//! `leep land --squash` does, with no working copy. Every check and the
//! squash's changes come from `leep_cli::commands::squash_plan`, the part of
//! the CLI's squash that reads only the server, so both make the same
//! squash and refuse the same branches.

use std::cell::RefCell;
use std::collections::BTreeMap;

use leep_cli::cache::Cache;
use leep_cli::commands::commit::with_trailers;
use leep_cli::commands::squash_plan::{self, Already, Plan, Refusal, Refused, Want};
use leep_cli::commands::Remote;
use leep_cli::error::CliError;
use leep_cli::fmt::{one_line, plural};
use leep_core::api::LandResponse;
use leep_core::changeset::{EXTRA_AGENT_MODEL, EXTRA_AGENT_REQUEST_ID, EXTRA_AGENT_SESSION};
use leep_core::{Changeset, ChangesetId};
use serde::Deserialize;
use serde_json::{json, Value};

use super::commit::{
    land_error, land_failure, landed_yet, non_empty, timeless, wait_first, LandFailed, LandFailure,
};
use super::conflicts_first::WayOn;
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

/// How a squash on the target is known to be this call's.
enum Made {
    /// It records the `request_id` this call gave.
    ThisRequest,
    /// It records the id made from the review ref's head, which every call
    /// without a `request_id` for that head makes.
    ThisHead,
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
                scratch = Scratch::new()?;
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
        let request = non_empty(a.request_id.as_deref())
            .map(str::to_string)
            .unwrap_or_else(|| squash_request(&tip, target));
        let plan = match squash_plan::plan_why(&r, &say, &want) {
            Ok(Plan::Squash(p)) => *p,
            Ok(Plan::Already { head, why }) => {
                let (reason, landed_as) = match why {
                    Already::InHistory => ("in_history", None),
                    Already::HasFiles(id) => ("has_files", id),
                };
                // The target got the files from a squash of this head: a
                // repeat after an answer that was lost.
                let given = non_empty(a.request_id.as_deref());
                let made =
                    landed_as.and_then(|id| Some((id, self.made_by(&id, given, &tip, target)?)));
                if let Some((id, made)) = made {
                    let mut out = ToolOutput::json(json!({
                        "status": "already_landed",
                        "landed_as": id.to_string(),
                        "ref": branch,
                        "head": tip.to_string(),
                        "target_ref": target,
                        "target_head": head.to_string(),
                        "request_id": request,
                    }));
                    // Without a request_id given, the squash's id is the one
                    // any call for this head makes: who sent it is not known.
                    let by = match made {
                        Made::ThisRequest => format!(
                            ", made by this request (request_id `{request}`), which an earlier \
                             call sent"
                        ),
                        Made::ThisHead => String::new(),
                    };
                    out.text = format!(
                        "ALREADY LANDED: {branch} at {} landed on {target} earlier as the squash \
                         {id}{by}. This call made and landed nothing more; {target} is at {}.\n{}",
                        short(&tip),
                        short(&head),
                        out.text
                    );
                    return Ok(out);
                }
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
            Err(f) => {
                let Refusal { why, error } = *f;
                let also = said_text(&said.borrow());
                return plan_refused(why, &error, branch, tip, target, &also);
            }
        };
        // An earlier call of this request may have sent a land that was not
        // answered.
        let told = |e: CliError| match self.unanswered_request(target, &request) {
            Some(sent) => may_have_applied(&e, sent, target),
            None => e.into(),
        };
        let trailers = squash_plan::co_authors(&r, &say, &plan.range).map_err(told)?;
        let cs = Changeset {
            parents: vec![plan.base],
            author: self.cfg.author.clone(),
            timestamp: (self.clock)(),
            message: with_trailers(given, &trailers),
            changes: plan.changes,
            extra: self.squash_extra(&request),
        };
        let files = cs.changes.len();
        // A repeat of this call after a refusal for review lands the squash
        // that was refused, which an approval may now carry: a new one would
        // need its own.
        let key = timeless(&cs);
        let refused = self.awaiting_review.lock().unwrap().reusable(&key, target);
        let id = match refused {
            Some(id) => id,
            None => {
                let id = squash_plan::create_claiming(&r, &say, &cs, tip, branch, target)
                    .map_err(told)?;
                // The whole promise of the tool, so it is checked, not assumed.
                let left = self
                    .client
                    .diff(Some(&tip), &id, None)
                    .map_err(told)?
                    .entries;
                if !left.is_empty() {
                    return Err(ToolError(format!(
                        "nothing was landed: the squash {id} differs from {branch} in {} files",
                        left.len()
                    )));
                }
                id
            }
        };
        let landing =
            self.land_creating_failing(id, target, false, Some(&request), Some(&key), None);
        let (sent, resp) = match landing {
            Ok(x) => x,
            Err(LandFailed::Said(e)) => return Err(e),
            Err(LandFailed::Land {
                sent,
                error,
                sent_before,
            }) => {
                // Where the target holds part of the branch as a squash,
                // the way on keeps that warning.
                let held = plan
                    .shown
                    .as_ref()
                    .map(|s| held_in_part(branch, target, Some(s.held()), s.squash()));
                return Err(self.land_failed(*error, sent, branch, target, held, sent_before));
            }
        };
        match resp {
            LandResponse::Landed {
                landed, rebased, ..
            } => {
                // What could not be checked after the land: the squash landed
                // all the same, so it is said beside the answer, not instead.
                let mut unchecked: Vec<String> = Vec::new();
                // The land id landed an earlier squash: it counts only when it
                // has the branch's head's files.
                let other = match sent != id {
                    true => match self.client.diff(Some(&tip), &sent, None) {
                        Ok(d) => !d.entries.is_empty(),
                        Err(e) => {
                            unchecked.push(format!(
                                "the squash {sent} landed under this request, and its files \
                                 could not be compared with {branch}: {}",
                                super::describe(&e)
                            ));
                            false
                        }
                    },
                    false => false,
                };
                if other {
                    return Err(ToolError(format!(
                        "nothing was landed now: request_id `{request}` was used for an earlier \
                         squash, {sent}, which landed on {target} and does not hold {branch} at \
                         {}. Use a new request_id for this squash.",
                        short(&tip)
                    )));
                }
                // The land id's record answered: an earlier call's land,
                // which the target's head the plan read already holds. The
                // plan found that head without the branch's files, so the
                // target has changed or undone them since.
                let earlier = match contains(&self.client, plan.head, landed) {
                    Ok(held) => held,
                    Err(e) => {
                        unchecked.push(format!(
                            "it could not be checked whether an earlier call landed it: {}",
                            e.0
                        ));
                        false
                    }
                };
                if earlier {
                    self.awaiting_review.lock().unwrap().forget(id);
                    let v = json!({
                        "status": "landed_earlier",
                        "landed": landed.to_string(),
                        "squash": sent.to_string(),
                        "ref": branch,
                        "head": tip.to_string(),
                        "target_ref": target,
                        "target_head": plan.head.to_string(),
                        "request_id": request,
                    });
                    let mut out = ToolOutput::json(v);
                    out.is_error = true;
                    out.text = format!(
                        "NOT LANDED NOW: this call landed nothing. Its request (request_id \
                         `{request}`) landed the squash {sent} on {target} earlier, as {landed}, \
                         and {target} did not have {branch}'s files when this call looked (at \
                         {}): it has changed or undone them since. To land {branch} again, call \
                         leep_land_squash with a new request_id.\n{}",
                        short(&plan.head),
                        out.text
                    );
                    return Ok(out);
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
                    "files_changed": files,
                });
                let mut v = v;
                if !unchecked.is_empty() {
                    v["unchecked"] = json!(unchecked);
                }
                // A rebase onto changes the squash already holds (a stack's
                // lower ref, landed since) lands the files that were checked.
                let same_files = rebased.then(|| self.same_files(landed, tip)).flatten();
                if rebased {
                    v["same_files"] = json!(same_files);
                }
                let files = match same_files {
                    Some(true) => format!(
                        "Its files are the same as those of {tip}, the head of {branch} that was \
                         squashed"
                    ),
                    Some(false) => format!(
                        "Its files differ from those of {tip}, the head of {branch} that was \
                         squashed, so checks made on {tip} do not cover them: run them on {landed}"
                    ),
                    None => format!(
                        "Leep could not read whether its files are the same as those of {tip}, \
                         the head of {branch} that was squashed: compare {tip} with {landed}, or \
                         run the checks on {landed}"
                    ),
                };
                let mut out = ToolOutput::json(v);
                if rebased && a.exact {
                    out.text = format!(
                        "LANDED, REBASED although exact: {target} moved during this call, after \
                         the check `exact: true` makes and before the land, and exact could not \
                         stop the server's rebase; {target} is now at {landed}. {files}.\n{}",
                        out.text
                    );
                } else if rebased {
                    let exact = match same_files {
                        Some(true) => "",
                        _ => " `exact: true` refuses instead.",
                    };
                    out.text = format!(
                        "LANDED, REBASED: {target} had moved since {branch} left it, so the \
                         server rebased the squash onto it; {target} is now at {landed}. \
                         {files}.{exact}\n{}",
                        out.text
                    );
                }
                for u in &unchecked {
                    out.text = format!("{}\nLanded, but {u}.", out.text);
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
                // The paths are names others chose: only their count stands
                // in the words that tell the agent what to do.
                let way = match &plan.shown {
                    Some(s) => held_in_part(branch, target, Some(s.held()), s.squash()),
                    None => format!(
                        "Call leep_merge (ref \"{branch}\", from \"{target}\"), resolve its \
                         conflicts with leep_resolve_and_land, run the checks, then call \
                         leep_land_squash again."
                    ),
                };
                out.text = format!(
                    "NOT LANDED: {branch} conflicts with what landed on {target} (now {}) in {}, \
                     listed in `conflicts`. Nothing was landed. {way}\n{}",
                    short(&onto),
                    plural(n, "path"),
                    out.text
                );
                Ok(out)
            }
        }
    }

    /// A failed land of the squash `sent`, with this tool's way on. `held`
    /// is the warning for a target that holds part of the branch as a
    /// squash.
    fn land_failed(
        &self,
        e: CliError,
        sent: ChangesetId,
        branch: &str,
        target: &str,
        held: Option<String>,
        sent_before: bool,
    ) -> ToolError {
        match land_failure(&e, sent) {
            LandFailure::Review {
                id,
                rejected: false,
            } => {
                let kept = self
                    .awaiting_review
                    .lock()
                    .unwrap()
                    .find(id, target)
                    .is_some();
                // A review asked for now would not cover the fix of a
                // conflict: first the conflicts (ADR 0060, amendment of
                // 2026-12-27).
                let found = leep_cli::conflicts_first::check(&self.client, id, target);
                let way = held.unwrap_or_else(|| {
                    format!(
                        "First call leep_merge (ref \"{branch}\", from \"{target}\"), which \
                         lands the merge on {branch}, resolving its conflicts with \
                         leep_resolve_and_land, run the checks, then call leep_land_squash \
                         again."
                    )
                });
                super::conflicts_first::land_error(
                    review_text(&e, id, kept, branch, target, sent_before),
                    Some(found),
                    id,
                    target,
                    WayOn::Squash {
                        branch: branch.to_string(),
                        way,
                    },
                    sent_before,
                )
            }
            LandFailure::MayHaveApplied => may_have_applied(&e, sent, target),
            // A rejection keeps the land's own words: asking again would not
            // help.
            _ => land_error(e, sent, target, sent_before, None, true),
        }
    }

    /// Whether `landed` has the tree of `tip`; `None` when either cannot
    /// be read.
    fn same_files(&self, landed: ChangesetId, tip: ChangesetId) -> Option<bool> {
        let tree = |id: &ChangesetId| self.client.get_changeset(id).ok().map(|i| i.root_tree);
        Some(tree(&landed)? == tree(&tip)?)
    }

    /// Whether `id` is a squash of `tip` made under a request: the
    /// `request_id` given, or the id any call without one makes for `tip`.
    /// `None` for another squash, or one that cannot be read.
    fn made_by(
        &self,
        id: &ChangesetId,
        given: Option<&str>,
        tip: &ChangesetId,
        target: &str,
    ) -> Option<Made> {
        let info = self.client.get_changeset(id).ok()?;
        let made = info.changeset.extra.get(EXTRA_AGENT_REQUEST_ID)?;
        if given == Some(made.as_str()) {
            Some(Made::ThisRequest)
        } else if *made == squash_request(tip, target) {
            Some(Made::ThisHead)
        } else {
            None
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

/// `e`, when the land of the squash `sent` may have happened: in this call,
/// or in an earlier one of its request.
fn may_have_applied(e: &CliError, sent: ChangesetId, target: &str) -> ToolError {
    ToolError(format!(
        "{}. The land of the squash {sent} on {target} may have applied. Repeat this same \
         leep_land_squash call to finish it: it lands at most once, and says so when {target} \
         has the squash already.{}",
        super::describe(e),
        wait_first(e)
    ))
}

/// A refusal for review of the squash `id`: it is the review ref that is
/// asked for, since an approval of every changeset of it carries to the
/// squash (ADR 0129). `kept` when this server remembers the squash, so the
/// repeat lands it rather than a new one.
fn review_text(
    e: &CliError,
    id: ChangesetId,
    kept: bool,
    branch: &str,
    target: &str,
    sent_before: bool,
) -> ToolError {
    let landed = landed_yet(sent_before);
    let repeat = match kept {
        true => format!(
            " While this leep-mcp runs, the repeat lands {id} itself and makes no new squash; \
             after a restart it makes a new one, which the same approvals carry."
        ),
        false => String::new(),
    };
    ToolError(format!(
        "{}. Nothing {landed}. Changeset {id} needs a review before it can land on {target}; \
         it is the squash of {branch}. Ask for a review of {branch} with leep_review_request \
         (rev \"{branch}\", ref \"{target}\"): the squash is approved for {target} when every \
         changeset of {branch} is, and `leep review approve` of that request approves them all. \
         Once it is approved, repeat this same call.{repeat}",
        super::describe(e)
    ))
}

/// A plan's refusal, with this tool's way on: an agent here has no working
/// copy for the CLI's commands.
fn plan_refused(
    why: Refused,
    e: &CliError,
    branch: &str,
    tip: ChangesetId,
    target: &str,
    also: &str,
) -> ToolResult {
    let said = super::describe(e);
    let way = match why {
        Refused::HeldWhole { squash } => {
            let v = json!({
                "status": "landed_earlier",
                "landed": squash.map(|s| s.to_string()),
                "ref": branch,
                "head": tip.to_string(),
                "target_ref": target,
            });
            let mut out = ToolOutput::json(v);
            out.is_error = true;
            let landed_as = squash.map(|s| format!(" as {s}")).unwrap_or_default();
            out.text = format!(
                "NOT LANDED NOW: {branch} at {} landed on {target} earlier{landed_as}, and \
                 {target} has changed or undone some of its files since. This call made and \
                 landed nothing, and nothing needs merging. A new request_id is refused the same \
                 way. To bring the files back, commit them again on {target}'s head with \
                 leep_commit_and_land on a review ref.\n{}{also}",
                short(&tip),
                out.text,
            );
            return Ok(out);
        }
        Refused::HeldInPart { held, squash } => held_in_part(branch, target, held, squash),
        Refused::MergeFirst => format!(
            "leep_merge (ref \"{branch}\", from \"{target}\") brings {target} into {branch}; \
             land that, run the checks, then call leep_land_squash again."
        ),
        Refused::Other => {
            return Err(ToolError(format!(
                "NOT LANDED: {said}. Nothing was landed.{also}"
            )))
        }
    };
    Err(ToolError(format!(
        "NOT LANDED: {said}. Nothing was made or landed. {way}{also}"
    )))
}

/// The way on when the target holds part of the branch as a squash: a
/// merge of the target is the way an agent here has, and what it risks.
fn held_in_part(
    branch: &str,
    target: &str,
    held: Option<ChangesetId>,
    squash: Option<ChangesetId>,
) -> String {
    let (said, after) = match (held, squash) {
        (Some(h), Some(s)) => (
            format!(
                "{target} holds {branch} up to {} as a squash ({})",
                short(&h),
                short(&s)
            ),
            format!(" after {}", short(&h)),
        ),
        // Only the files show it: no squash is known to hold them.
        (Some(h), None) => (
            format!("{target} has {branch}'s files as of {}", short(&h)),
            format!(" after {}", short(&h)),
        ),
        // The trees alone could not tell which changeset it holds, nor
        // that it holds one.
        (None, _) => (
            format!("{target} may hold part of {branch} as a squash"),
            String::new(),
        ),
    };
    format!(
        "{said}. leep_merge (ref \"{branch}\", from \"{target}\") merges against the older \
         base, so it can bring back what {branch}'s commits{after} undid of that part, and the \
         squash would then land it again. If you merge (resolving any conflicts with \
         leep_resolve_and_land), check after it that every file {branch}'s commits{after} undid \
         is still as they left it, run the checks, then call leep_land_squash again."
    )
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
    fn new() -> Result<Self, ToolError> {
        let dir = leep_core::scratch::create_scratch_dir(&std::env::temp_dir(), "leep-mcp-squash")
            .map_err(|e| ToolError(format!("nothing was landed: no scratch cache: {e}")))?;
        Ok(Scratch {
            cache: Cache::new(&dir),
            dir,
        })
    }
}

impl Drop for Scratch {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.dir);
    }
}

/// Whether `a` has `b` in its history (or is `b`).
fn contains(
    client: &leep_cli::client::Client,
    a: ChangesetId,
    b: ChangesetId,
) -> Result<bool, ToolError> {
    Ok(a == b || client.merge_base(&b, &a)?.base == Some(b))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn id(n: u8) -> ChangesetId {
        ChangesetId(leep_core::Hash::of_blob(&[n]))
    }

    /// Two calls at once each read and write a cache folder of their own,
    /// which goes with the call.
    #[test]
    fn calls_at_once_have_scratch_caches_of_their_own() {
        let (a, b) = (Scratch::new().unwrap(), Scratch::new().unwrap());
        assert_ne!(a.dir, b.dir);
        assert!(a.dir.is_dir() && b.dir.is_dir());
        let dir = a.dir.clone();
        drop(a);
        assert!(!dir.exists());
        assert!(b.dir.is_dir());
    }

    /// Without the changeset it holds, the check knows only that it may.
    #[test]
    fn held_in_part_says_may_when_nothing_is_known() {
        let t = held_in_part("review/x", "main", None, None);
        assert!(
            t.starts_with("main may hold part of review/x as a squash."),
            "{t}"
        );
        let t = held_in_part("review/x", "main", Some(id(1)), Some(id(2)));
        let (held, squash) = (short(&id(1)), short(&id(2)));
        assert!(
            t.starts_with(&format!(
                "main holds review/x up to {held} as a squash ({squash})."
            )),
            "{t}"
        );
        // Shown by the files alone: no squash is named, the merge stays.
        let t = held_in_part("review/x", "main", Some(id(1)), None);
        assert!(
            t.starts_with(&format!(
                "main has review/x's files as of {held}. leep_merge"
            )),
            "{t}"
        );
        assert!(!t.contains("as a squash"), "{t}");
        assert!(t.contains(&format!("commits after {held} undid")), "{t}");
    }
}
