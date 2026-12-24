//! What `merge`, `cherry-pick` and `revert` share: signing the result, saying
//! what is left to resolve, and aborting.
//!
//! All of them leave a conflicted result as uncommitted changes on top of the
//! unchanged base, with `State::merge_in_progress` or `pick_in_progress` set;
//! the next `leep commit` finishes the job (ADR 0019).

use std::collections::{BTreeMap, BTreeSet, HashSet};
use std::path::PathBuf;

use leep_core::api::AddSignatureResponse;
use leep_core::outln;
use leep_core::{ChangesetId, Hash};

use super::restore::{on_disk, DIR_ON_DISK};
use super::{print_json, Ctx};
use crate::error::{CliError, Result};
use crate::fmt::{plural, short};
use crate::markers::{explain, Labels};
use crate::overlay::Plan;
use crate::sign::AuthorKey;
use crate::state::Overlaying;
use crate::status::status;

/// Load `--sign` before any server call, so a bad key fails early.
pub fn load_key(path: &Option<PathBuf>) -> Result<Option<AuthorKey>> {
    path.as_deref()
        .filter(|p| !p.as_os_str().is_empty())
        .map(AuthorKey::load)
        .transpose()
}

/// Sign `id` if a key was given. Runs before the disk is touched: on failure
/// nothing local changed and a retry only makes another changeset.
pub fn sign(
    ctx: &Ctx,
    key: &Option<AuthorKey>,
    id: ChangesetId,
) -> Result<Option<AddSignatureResponse>> {
    key.as_ref()
        .map(|k| {
            ctx.client.add_signature(&id, &k.sign(&id)).map_err(|e| {
                CliError::user(format!(
                    "created {id} but could not sign it: {e}; nothing changed locally, retry"
                ))
            })
        })
        .transpose()
}

/// Paths the plan creates that its base lacks, for `--abort`.
pub fn added_paths(plan: &Plan) -> Vec<String> {
    plan.want
        .keys()
        .filter(|p| !plan.base_files.contains_key(*p))
        .cloned()
        .collect()
}

/// List the conflicts a plan wrote. `other` is the changeset whose side was
/// not kept, so `leep cat` can show it.
pub fn print_conflicts(plan: &Plan, other: ChangesetId, labels: &Labels) {
    use super::checkout::{conflict_line, path_arg};
    for p in &plan.conflicts {
        outln!("{}", conflict_line(p, "markers written"));
    }
    if !plan.conflicts.is_empty() {
        outln!("{}", explain(labels));
    }
    for p in &plan.unmerged {
        let (arg, where_) = path_arg(p);
        let note = format!(
            "no text merge: kept your version; `leep cat {other} {arg}` shows the other side, \
             `leep restore --source {other} {arg}` takes it{where_}"
        );
        outln!("{}", conflict_line(p, &note));
    }
}

/// The name the write hooks see once an abort has written every path,
/// before its final save.
pub const ABORT_WRITTEN: &str = "(abort: all written)";

/// Throw away an unfinished merge, cherry-pick or revert: the paths it wrote
/// go back to the base, with any edits made to them since, and the files it
/// created are removed. Every other change stays as it is: the base did not
/// move, so nothing else needs writing. It works from any point. After a
/// write that was cut off (`overlaying`), a path goes back only where the
/// disk holds what the operation wrote there, so a file it had not reached
/// keeps the user's edits. The paths are recorded (`overlaying.aborting`)
/// before the first write, so a cut-off abort is refused by other commands
/// and runs again to the end. Each path is looked at again just before it is
/// written. A stop recorded by a leep that did not record every path it
/// wrote (`wrote` absent) keeps the changes it cannot tell are the
/// operation's, and says so.
pub fn abort(ctx: &mut Ctx, what: &str) -> Result<i32> {
    let base = ctx
        .wc
        .state
        .base
        .ok_or_else(|| CliError::user("the working copy has no base"))?;
    let state = &ctx.wc.state;
    let (wrote, added) = match (&state.merge_in_progress, &state.pick_in_progress) {
        (Some(m), _) => (m.wrote.clone(), m.added.clone()),
        (None, Some(p)) => (p.wrote.clone(), p.added.clone()),
        (None, None) => (None, Vec::new()),
    };
    let sure = wrote.is_some();
    let cut = state.overlaying.is_some();
    // Run again after a cut-off: what the earlier run threw away, saved
    // before its first write, is named with what this run throws away.
    let earlier: Vec<String> = state
        .overlaying
        .as_ref()
        .filter(|o| o.aborting)
        .map(|o| o.discarded.clone())
        .unwrap_or_default();
    let mut ours: BTreeSet<String> = added
        .into_iter()
        .chain(wrote.iter().flat_map(|w| w.keys().cloned()))
        .chain(state.conflicts.iter().cloned())
        .chain(state.unresolved.iter().cloned())
        .collect();
    if let Some(o) = &state.overlaying {
        ours.extend(o.paths.iter().cloned());
    }
    let entries = status(&ctx.wc)?.entries;
    let dirty: HashSet<&str> = entries.iter().map(|e| e.path.as_str()).collect();
    let mut back: Vec<(String, Option<Hash>)> = Vec::new();
    let mut not_reached: Vec<String> = Vec::new();
    for p in ours {
        let disk = on_disk(&ctx.wc, &p)?;
        let tracked = ctx.wc.state.files.contains_key(&p);
        // A file it created that an ignore rule hides from status is still
        // its own; a folder is never one.
        let changed = dirty.contains(p.as_str()) || (!tracked && disk.is_some());
        if !changed || disk == Some(DIR_ON_DISK) {
            continue;
        }
        let its_own = match (&wrote, cut) {
            (Some(w), true) => w.get(&p) == Some(&disk),
            _ => true,
        };
        if its_own {
            back.push((p, disk));
        } else {
            not_reached.push(p);
        }
    }
    let all_gone: Vec<String> = earlier
        .iter()
        .cloned()
        .chain(back.iter().map(|(p, _)| p.clone()))
        .collect::<BTreeSet<_>>()
        .into_iter()
        .collect();
    if !back.is_empty() {
        let state = &mut ctx.wc.state;
        state.overlaying = Some(Overlaying {
            base: state.base,
            paths: back.iter().map(|(p, _)| p.clone()).collect(),
            aborting: true,
            discarded: all_gone.clone(),
        });
        let left: BTreeMap<String, Option<Hash>> = back.iter().cloned().collect();
        if let Some(m) = &mut state.merge_in_progress {
            m.wrote = Some(left.clone());
        }
        if let Some(p) = &mut state.pick_in_progress {
            p.wrote = Some(left);
        }
        ctx.wc.save_state()?;
    }
    super::restore::put_back_checked(ctx, &back, &format!("leep {what} --abort"))?;
    // For the tests of a kill after the last write, before the final save.
    crate::materialize::test_hook::before_write(ABORT_WRITTEN);
    let state = &mut ctx.wc.state;
    state.merge_in_progress = None;
    state.pick_in_progress = None;
    state.conflicts.clear();
    state.unresolved.clear();
    state.sides.clear();
    state.overlaying = None;
    ctx.wc.save_state()?;
    let gone: HashSet<&str> = all_gone.iter().map(String::as_str).collect();
    let discarded: Vec<&str> = all_gone.iter().map(String::as_str).collect();
    let kept: Vec<&str> = entries
        .iter()
        .map(|e| e.path.as_str())
        .filter(|p| !gone.contains(p))
        .collect();
    if ctx.json {
        print_json(&serde_json::json!({
            "status": "aborted", "operation": what, "base": base,
            "discarded": discarded.len(), "discarded_paths": discarded,
            "kept_paths": kept, "not_reached_paths": not_reached, "sure": sure,
        }))?;
        return Ok(0);
    }
    outln!(
        "Aborted the {what}; the working copy is back at {} ({} discarded{})",
        short(base),
        plural(discarded.len(), "change"),
        if discarded.is_empty() {
            String::new()
        } else {
            format!(": {}", discarded.join(", "))
        }
    );
    if !not_reached.is_empty() {
        outln!(
            "Kept as they are, as the {what} was cut off before it wrote them or they were \
             edited since: {}; `leep restore PATH` puts one back as the base has it",
            not_reached.join(", ")
        );
    }
    let other: Vec<&str> = kept
        .iter()
        .copied()
        .filter(|p| !not_reached.iter().any(|n| n == p))
        .collect();
    if !other.is_empty() {
        if sure {
            outln!(
                "Kept as they are, as the {what} did not write them: {}",
                other.join(", ")
            );
        } else {
            outln!(
                "Kept as they are: {}. This {what} was started by an older leep, which did not \
                 record every path it wrote, so any of them may hold the {what}'s own change; \
                 `leep restore PATH` puts one back as the base has it",
                other.join(", ")
            );
        }
    }
    Ok(0)
}
