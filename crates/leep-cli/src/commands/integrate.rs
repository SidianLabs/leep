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
use leep_core::{ChangesetId, FileKind, Hash};

use super::restore::{holds, on_disk, Seen};
use super::{print_json, Ctx};
use crate::error::{CliError, Result};
use crate::fmt::{plural, short};
use crate::markers::{explain, Labels};
use crate::overlay::Plan;
use crate::sign::{AuthorKey, Checked};
use crate::state::Overlaying;
use crate::status::status;

/// Load `--sign` before any server call, so a bad key fails early.
pub fn load_key(path: &Option<PathBuf>) -> Result<Option<AuthorKey>> {
    path.as_deref()
        .filter(|p| !p.as_os_str().is_empty())
        .map(AuthorKey::load)
        .transpose()
}

/// Sign `checked` if a key was given; it is checked whenever one was. Runs
/// before the disk is touched: on failure nothing local changed and a retry
/// only makes another changeset.
pub fn sign(
    ctx: &Ctx,
    key: &Option<AuthorKey>,
    checked: Option<Checked>,
) -> Result<Option<AddSignatureResponse>> {
    let Some(k) = key else {
        return Ok(None);
    };
    let c = checked.ok_or_else(|| {
        CliError::server("leep did not check what it was about to sign; nothing was signed")
    })?;
    let id = c.id();
    let signed = ctx.client.add_signature(&id, &k.sign(&c)).map_err(|e| {
        CliError::user(format!(
            "created {id} but could not sign it: {e}; nothing changed locally, retry"
        ))
    })?;
    Ok(Some(signed))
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
pub fn print_conflicts(
    wc: &crate::state::WorkCopy,
    plan: &Plan,
    other: ChangesetId,
    labels: &Labels,
) {
    use super::checkout::{conflict_line, followed_line, path_arg};
    for f in &plan.followed {
        outln!("{}", followed_line(f));
    }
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
        let can_into =
            super::checkout::into_works(wc, plan.sides.get(p), &[&plan.conflicts, &plan.unmerged]);
        let note = super::checkout::with_deleted_words(plan.sides.get(p), p, can_into, note);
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
pub fn abort(ctx: &mut Ctx, what: &'static str, discard_unkept: bool) -> Result<i32> {
    let base = ctx
        .wc
        .state
        .base
        .ok_or_else(|| CliError::user("the working copy has no base"))?;
    let state = &ctx.wc.state;
    let (wrote, kinds, added) = match (&state.merge_in_progress, &state.pick_in_progress) {
        (Some(m), _) => (m.wrote.clone(), m.wrote_kinds.clone(), m.added.clone()),
        (None, Some(p)) => (p.wrote.clone(), p.wrote_kinds.clone(), p.added.clone()),
        // A clean one cut off while it wrote: every path it creates is
        // among those it writes.
        (None, None) => match state.overlaying.as_ref().and_then(|o| o.clean_op.as_ref()) {
            Some(c) => (Some(c.wrote.clone()), c.wrote_kinds.clone(), Vec::new()),
            None => (None, BTreeMap::new(), Vec::new()),
        },
    };
    let cut = state.overlaying.is_some();
    let rerun = state.overlaying.as_ref().filter(|o| o.aborting);
    // The first run records `wrote` where an older leep left none, so a
    // rerun takes whether it is sure from what the first run saved.
    let sure = match rerun {
        Some(o) => !o.unsure,
        None => wrote.is_some(),
    };
    // Run again after a cut-off: the paths the earlier run meant to throw
    // away (saved before its first write), and those it did put back.
    let earlier: Vec<String> = rerun.map(|o| o.discarded.clone()).unwrap_or_default();
    let progress = Progress::of(&ctx.wc);
    let put_back_before: BTreeSet<String> = match rerun {
        Some(_) => progress.read()?,
        None => {
            // Best effort, as each append is.
            let _ = progress.clear();
            BTreeSet::new()
        }
    };
    let mut ours: BTreeSet<String> = added
        .into_iter()
        .chain(wrote.iter().flat_map(|w| w.keys().cloned()))
        .chain(state.conflicts.iter().cloned())
        .chain(state.unresolved.iter().cloned())
        .collect();
    if let Some(o) = &state.overlaying {
        ours.extend(o.paths.iter().cloned());
    }
    // Status lists a conflicted path whatever its disk holds. Here only a
    // difference from the base counts: a rerun after the last write must
    // not take a path it already put back as changed (it would be named
    // discarded, kept and not reached at once), nor a folder written where
    // a conflicted file was.
    let mut entries = Vec::new();
    for e in status(&ctx.wc)?.entries {
        if e.change == crate::status::Change::Conflicted {
            let base = ctx
                .wc
                .state
                .files
                .get(&e.path)
                .map(|f| (f.content, Some(f.kind)));
            // A folder there is no file: what it holds is listed apart.
            let disk = on_disk(&ctx.wc, &e.path)?.filter(|d| *d != Seen::DIR);
            if holds(disk, base) {
                continue;
            }
        }
        entries.push(e);
    }
    let dirty: HashSet<&str> = entries.iter().map(|e| e.path.as_str()).collect();
    let mut back: Vec<(String, Option<Seen>)> = Vec::new();
    let mut not_reached: Vec<String> = Vec::new();
    for p in ours {
        let disk = on_disk(&ctx.wc, &p)?;
        let tracked = ctx.wc.state.files.contains_key(&p);
        // A file it created that an ignore rule hides from status is still
        // its own; a folder is never one.
        let changed = dirty.contains(p.as_str()) || (!tracked && disk.is_some());
        if !changed || disk == Some(Seen::DIR) {
            continue;
        }
        let its_own = match (&wrote, cut) {
            // Content and kind: a mode change alone is a write too.
            (Some(w), true) => w
                .get(&p)
                .is_some_and(|h| holds(disk, h.map(|h| (h, kinds.get(&p).copied())))),
            _ => true,
        };
        if its_own {
            back.push((p, disk));
        } else {
            not_reached.push(p);
        }
    }
    // What the user wrote since the operation, of what goes: a path that
    // holds what the operation wrote there, content, kind and spelling, is
    // its own, put back without a word or a copy. A rerun takes the first
    // run's list, saved before its first write (`discarded`), as the paths
    // it put back hold the base now. Without a record (an older leep) every
    // path counts as the user's, and so does a file without a recorded kind,
    // whose mode may be the user's change.
    let folds = crate::status::folds_case(&ctx.wc.root);
    let users: BTreeSet<String> = back
        .iter()
        .filter(|(p, disk)| match (rerun, &wrote) {
            (Some(_), _) => earlier.contains(p),
            (None, None) => true,
            (None, Some(w)) => {
                let its_own = match w.get(p) {
                    Some(None) => disk.is_none(),
                    Some(Some(h)) => kinds
                        .get(p)
                        .is_some_and(|k| holds(*disk, Some((*h, Some(*k))))),
                    None => false,
                };
                !its_own || (folds && disk.is_some() && !spelled_as(&ctx.wc.root, p))
            }
        })
        .map(|(p, _)| p.clone())
        .collect();
    // An earlier path is the earlier run's to name once it was put back:
    // recorded as written, or (killed between the write and the record)
    // as the base has it now. One edited since keeps that edit, and both
    // facts are said.
    let this_run: BTreeSet<&str> = back.iter().map(|(p, _)| p.as_str()).collect();
    let mut replaced: Vec<String> = Vec::new();
    let mut gone: BTreeSet<String> = users.clone();
    let mut undone: BTreeSet<String> = this_run
        .iter()
        .filter(|p| !users.contains(**p))
        .map(|p| p.to_string())
        .collect();
    // A rerun: what the earlier run put back of the operation's own, now as
    // the base has it, is named with this run's.
    if let Some(o) = rerun {
        for p in o.paths.iter().filter(|p| !earlier.contains(p)) {
            let base = ctx.wc.state.files.get(p).map(|f| (f.content, Some(f.kind)));
            if !this_run.contains(p.as_str()) && holds(on_disk(&ctx.wc, p)?, base) {
                undone.insert(p.clone());
            }
        }
    }
    let undone: Vec<&str> = undone.iter().map(String::as_str).collect();
    for p in &earlier {
        if this_run.contains(p.as_str()) {
            continue;
        }
        let base = ctx.wc.state.files.get(p).map(|f| (f.content, Some(f.kind)));
        let as_base = holds(on_disk(&ctx.wc, p)?, base);
        if as_base {
            gone.insert(p.clone());
        } else if put_back_before.contains(p) {
            replaced.push(p.clone());
        }
    }
    // Said once: it was reached, by the earlier run.
    not_reached.retain(|p| !replaced.contains(p));
    let planned: Vec<String> = earlier
        .iter()
        .cloned()
        .chain(users.iter().cloned())
        .collect::<BTreeSet<_>>()
        .into_iter()
        .collect();
    // A copy of what goes, before anything is recorded or written (ADR
    // 0146). Each path is looked at again just before its write, so one
    // changed since the copy stops the abort there.
    let throws: Vec<(&str, crate::saved::Did)> = back
        .iter()
        .filter(|(p, seen)| seen.is_some() && users.contains(p))
        .map(|(p, _)| {
            let did = match ctx.wc.state.files.contains_key(p) {
                true => crate::saved::Did::Overwrote,
                false => crate::saved::Did::Deleted,
            };
            (p.as_str(), did)
        })
        .collect();
    let saved = crate::saved::keep_first(
        &ctx.wc.root,
        &crate::saved::Keeping {
            command: abort_name(what),
            base: Some(base),
            target: Some(base),
            paths: throws,
            in_use: Vec::new(),
        },
        crate::saved::Unkept::Refuse("--discard-unkept"),
        discard_unkept,
    )?;
    if !back.is_empty() {
        let left: BTreeMap<String, Option<Hash>> = back
            .iter()
            .map(|(p, s)| (p.clone(), s.map(|s| s.content)))
            .collect();
        let left_kinds: BTreeMap<String, FileKind> = back
            .iter()
            .filter_map(|(p, s)| s.map(|s| (p.clone(), s.kind)))
            .collect();
        let state = &mut ctx.wc.state;
        // A rerun after a cut-off tells a path this run put back from one
        // edited since by this record, as for a stopped operation below.
        let clean_op = state
            .overlaying
            .as_ref()
            .and_then(|o| o.clean_op.as_ref())
            .map(|c| crate::state::CleanOp {
                by: c.by.clone(),
                wrote: left.clone(),
                wrote_kinds: left_kinds.clone(),
            });
        state.overlaying = Some(Overlaying {
            base: state.base,
            paths: back.iter().map(|(p, _)| p.clone()).collect(),
            aborting: true,
            discarded: planned,
            unsure: !sure,
            sparse: None,
            resume: None,
            clean_op,
        });
        if let Some(m) = &mut state.merge_in_progress {
            m.wrote = Some(left.clone());
            m.wrote_kinds = left_kinds.clone();
        }
        if let Some(p) = &mut state.pick_in_progress {
            p.wrote = Some(left);
            p.wrote_kinds = left_kinds;
        }
        ctx.wc.save_state()?;
    }
    // The record serves only the wording of a rerun: failing to write it
    // must not stop the abort, which has already put the path back.
    super::restore::put_back_checked(ctx, &back, &format!("leep {what} --abort"), &mut |p| {
        let _ = progress.add(p);
        Ok(())
    })?;
    // For the tests of a kill after the last write, before the final save.
    crate::materialize::test_hook::before_write(ABORT_WRITTEN);
    let state = &mut ctx.wc.state;
    state.merge_in_progress = None;
    state.pick_in_progress = None;
    state.sparse_open = None;
    state.conflicts.clear();
    state.unresolved.clear();
    state.sides.clear();
    state.overlaying = None;
    ctx.wc.save_state()?;
    progress.remove();
    let discarded: Vec<&str> = gone.iter().map(String::as_str).collect();
    // Every path that still differs from the base: what status saw, but
    // what this run put back, the paths edited since an earlier run put
    // them back (an ignored one too), and those not reached.
    let kept: Vec<&str> = entries
        .iter()
        .map(|e| e.path.as_str())
        .filter(|p| !this_run.contains(p))
        .chain(replaced.iter().map(String::as_str))
        // Not reached is kept, an ignored file status does not list too.
        .chain(not_reached.iter().map(String::as_str))
        .collect::<BTreeSet<_>>()
        .into_iter()
        .collect();
    if ctx.json {
        let mut out = serde_json::json!({
            "status": "aborted", "operation": what, "base": base,
            "discarded": discarded.len(), "discarded_paths": discarded,
            "kept_paths": kept, "not_reached_paths": not_reached, "sure": sure,
            "replaced_paths": replaced, "undone_paths": undone,
        });
        if saved.entry.is_some() || !saved.not_kept.is_empty() {
            out["saved"] = saved.json();
        }
        print_json(&out)?;
        return Ok(0);
    }
    outln!(
        "Aborted the {what}; the working copy is back at {} ({})",
        short(base),
        if discarded.is_empty() {
            "nothing of yours discarded".to_string()
        } else {
            format!(
                "{} discarded: {}",
                plural(discarded.len(), "change"),
                discarded.join(", ")
            )
        }
    );
    if !undone.is_empty() {
        outln!(
            "Put back as the base has it, as it held only what the {what} wrote: {}",
            capped(&undone, 10)
        );
    }
    if !replaced.is_empty() {
        outln!(
            "An earlier run of this abort threw away the {what}'s change at {}; the edit made \
             there since is kept as it is",
            replaced.join(", ")
        );
    }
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
        .filter(|p| !not_reached.iter().any(|n| n == p) && !replaced.iter().any(|r| r == p))
        .collect();
    // A folder now where the base has a file: the file was not put back,
    // whatever the operation wrote there.
    let mut folders: Vec<&str> = Vec::new();
    for p in &other {
        if ctx.wc.state.files.contains_key(*p) && on_disk(&ctx.wc, p)? == Some(Seen::DIR) {
            folders.push(p);
        }
    }
    // The folder's own files are the user's; the folder line names them.
    let other: Vec<&str> = other
        .into_iter()
        .filter(|p| {
            !folders
                .iter()
                .any(|f| p == f || p.strip_prefix(*f).is_some_and(|r| r.starts_with('/')))
        })
        .collect();
    if !folders.is_empty() {
        outln!(
            "A folder is there now where the base has a file, so the file was not put back: \
             {}; move the folder away, then `leep restore PATH` puts the file back",
            folders.join(", ")
        );
    }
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
    if let Some(line) = saved.line() {
        outln!("{line}");
    }
    Ok(0)
}

/// Whether each folder and the file of `path` are found under exactly
/// this spelling: where the disk folds case, `F.txt` opens as `f.txt`,
/// and a rename only in case is the user's change. In doubt (a folder
/// that cannot be listed) it is taken as renamed.
fn spelled_as(root: &std::path::Path, path: &str) -> bool {
    let mut dir = root.to_path_buf();
    for name in path.split('/') {
        let Ok(entries) = std::fs::read_dir(&dir) else {
            return false;
        };
        if !entries.flatten().any(|e| e.file_name() == name) {
            return false;
        }
        dir.push(name);
    }
    true
}

/// The first `most` of `paths`, then how many more.
fn capped(paths: &[&str], most: usize) -> String {
    let shown = paths[..paths.len().min(most)].join(", ");
    match paths.len().saturating_sub(most) {
        0 => shown,
        n => format!("{shown} and {n} more"),
    }
}

/// The manifest's name of the abort of `what`.
fn abort_name(what: &str) -> &'static str {
    match what {
        "merge" => "merge --abort",
        "revert" => "revert --abort",
        _ => "cherry-pick --abort",
    }
}

/// The paths a cut-off abort has put back, one JSON string per line in
/// `.leep/abort-progress`, each added once it is written: a rerun names
/// as discarded only what was really put back. Appending keeps it cheap
/// where saving the state after each path would not be.
struct Progress(PathBuf);

impl Progress {
    fn of(wc: &crate::state::WorkCopy) -> Self {
        Progress(wc.root.join(".leep").join("abort-progress"))
    }

    fn read(&self) -> Result<BTreeSet<String>> {
        let bytes = crate::records::read_plain_if_there(&self.0, None).map_err(|e| {
            crate::error::CliError::user(format!("cannot read .leep/abort-progress: {e}"))
        })?;
        let paths: BTreeSet<String> = String::from_utf8_lossy(&bytes.unwrap_or_default())
            .lines()
            .filter_map(|l| serde_json::from_str::<String>(l).ok())
            .collect();
        crate::records::check_paths("abort-progress", "a line", &paths)?;
        Ok(paths)
    }

    fn clear(&self) -> std::io::Result<()> {
        match std::fs::remove_file(&self.0) {
            Err(e) if e.kind() != std::io::ErrorKind::NotFound => Err(e),
            _ => Ok(()),
        }
    }

    fn add(&self, path: &str) -> Result<()> {
        use std::io::{Read, Seek, SeekFrom, Write};
        let mut f = crate::records::open_nofollow(
            &self.0,
            std::fs::OpenOptions::new()
                .create(true)
                .read(true)
                .append(true),
        )?;
        // A line cut off by a kill must not swallow this one.
        let mut line = String::new();
        if f.metadata()?.len() > 0 {
            let mut last = [0u8; 1];
            f.seek(SeekFrom::End(-1))?;
            f.read_exact(&mut last)?;
            if last[0] != b'\n' {
                line.push('\n');
            }
        }
        line.push_str(&serde_json::to_string(path).unwrap_or_default());
        line.push('\n');
        f.write_all(line.as_bytes())?;
        Ok(())
    }

    fn remove(&self) {
        let _ = std::fs::remove_file(&self.0);
    }
}

#[cfg(test)]
mod tests {
    use super::Progress;

    /// A line cut off by a kill is left as it is, and the next path still
    /// reads back whole.
    #[test]
    fn a_path_added_after_a_cut_off_line_reads_back() {
        let d = tempfile::tempdir().unwrap();
        let p = Progress(d.path().join("abort-progress"));
        p.add("a.txt").unwrap();
        std::fs::write(&p.0, "\"a.txt\"\n\"b.t").unwrap();
        p.add("c\nd.txt").unwrap();
        let got: Vec<String> = p.read().unwrap().into_iter().collect();
        assert_eq!(got, ["a.txt", "c\nd.txt"]);
    }

    /// A line naming a path outside the working copy is refused.
    #[test]
    fn a_path_outside_is_refused() {
        let d = tempfile::tempdir().unwrap();
        let p = Progress(d.path().join("abort-progress"));
        p.add("a.txt").unwrap();
        p.add("../x").unwrap();
        let e = p.read().unwrap_err();
        assert!(
            e.to_string()
                .starts_with(".leep/abort-progress: a line names"),
            "{e}"
        );
    }
}
