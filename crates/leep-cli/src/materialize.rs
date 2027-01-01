//! Bring the working directory to a changeset: list files under the sparse
//! prefixes, fetch missing blobs through the cache (in parallel), write, and
//! prune.

use std::collections::{BTreeMap, HashMap, HashSet};
use std::fs;
use std::io::IsTerminal;
use std::path::Path;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::{Duration, Instant};

use leep_core::api::FileInfo;
use leep_core::{ChangesetId, FileKind, Hash};

use crate::cache::Cache;
use crate::client::{jittered, seconds, Client};
use crate::commands::{Ctx, Remote};
use crate::error::{naming_discarded, CliError, ErrorKind, Result, WriteTo};
use crate::fmt::short;
use crate::snapshot::{for_each_parallel_stoppable, jobs_from_env};
use crate::state::FileState;
use crate::status::{self, scan_file, Change};

#[derive(Debug, Default, PartialEq, Eq)]
pub struct Stats {
    pub written: usize,
    pub removed: usize,
    /// With `force`: the paths whose uncommitted content (an edit, a new
    /// file, an ignored file in the way) this run writes over or removes,
    /// sorted. Nothing else holds those bytes.
    pub discarded: Vec<String>,
    /// Files a checkout cut off part-way left, which a forced one removed
    /// (counted in `removed`), and those it kept as edits.
    pub left_removed: Vec<String>,
    pub left_kept: Vec<String>,
    /// With `force`: the copy kept of `discarded` (ADR 0146), as the
    /// command's `--json` gives it, and its line.
    pub saved: Option<serde_json::Value>,
    pub saved_line: Option<String>,
    /// The ref of a cut-off `leep switch` this run finished, for a command
    /// other than `switch` (`checkout ID`, `sync`, `land`): the working copy
    /// now targets it, as the switch would have left it.
    pub finished_switch: Option<String>,
    /// A switch: the uncommitted changes it left as they are, on paths it
    /// does not write.
    pub kept_edits: Vec<String>,
}

thread_local! {
    /// What the next checkout run is part of ([`run_for`]).
    static RUN_FOR: std::cell::RefCell<Option<crate::state::MaterializingFor>> =
        const { std::cell::RefCell::new(None) };
}

/// Name the command the next checkout run in this process is part of, and
/// for a switch its ref. Saved with the mark of a run under way, so a run
/// cut off is named and finished as the command it was part of. Taken by
/// that run whether it starts or not.
pub(crate) fn run_for(command: &str, target_ref: Option<&str>) {
    RUN_FOR.with(|f| {
        *f.borrow_mut() = Some(crate::state::MaterializingFor {
            command: command.to_string(),
            target_ref: target_ref.map(str::to_string),
        })
    });
}

/// Files of `id` under the configured prefixes, keyed by path.
pub fn list_files(ctx: &Ctx, id: &ChangesetId) -> Result<BTreeMap<String, FileInfo>> {
    let mut out = BTreeMap::new();
    for p in ctx.wc.prefixes() {
        for f in ctx.client.files(id, &p)?.files {
            out.insert(f.path.to_string(), f);
        }
    }
    Ok(out)
}

/// Files of `to`, as [`list_files`] gives them, built from the working
/// copy's record and the diff from its base where that is provably `to`'s
/// tree: one small diff instead of listing every file. Anything that
/// cannot be proven is listed, as before.
pub fn target_files(ctx: &Ctx, to: &ChangesetId) -> Result<BTreeMap<String, FileInfo>> {
    if let Some((base, record)) = recorded(ctx) {
        if let Some(files) = by_diff(ctx, &base, record, to) {
            return Ok(files);
        }
    }
    list_files(ctx, to)
}

/// Files of `to` from those of `from` (`from_files`, complete, as
/// [`list_files`] or [`target_files`] gave them) and the diff between the
/// two, proven as in [`target_files`]; else listed.
pub fn files_from(
    ctx: &Ctx,
    from: &ChangesetId,
    from_files: &BTreeMap<String, FileInfo>,
    to: &ChangesetId,
) -> Result<BTreeMap<String, FileInfo>> {
    if by_diff_allowed(ctx) {
        if let Some(files) = by_diff(ctx, from, from_files.clone(), to) {
            return Ok(files);
        }
    }
    list_files(ctx, to)
}

/// A full checkout, and not turned off with `LEEP_LIST_BY_DIFF=0`. A
/// sparse checkout's files are not a whole tree, so they cannot be proven.
fn by_diff_allowed(ctx: &Ctx) -> bool {
    std::env::var("LEEP_LIST_BY_DIFF").map_or(true, |v| v.trim() != "0")
        && ctx.wc.prefixes() == [String::new()]
}

/// The base and the record as a listing, for the diff to start from.
/// Skipped while a checkout or overlay was cut off or a merge or pick
/// waits for its commit, when the record is likely not the base's tree;
/// that saves the two requests only, as the proof would refuse it anyway.
fn recorded(ctx: &Ctx) -> Option<(ChangesetId, BTreeMap<String, FileInfo>)> {
    let st = &ctx.wc.state;
    if !by_diff_allowed(ctx)
        || st.materializing.is_some()
        || st.overlaying.is_some()
        || st.merge_in_progress.is_some()
        || st.pick_in_progress.is_some()
    {
        return None;
    }
    let base = st.base?;
    let mut record = BTreeMap::new();
    for (p, f) in &st.files {
        let info = FileInfo {
            path: leep_core::RepoPath::new(p.as_str()).ok()?,
            content: f.content,
            kind: f.kind,
            size: f.size,
        };
        record.insert(p.clone(), info);
    }
    Some((base, record))
}

/// How long the diff and the log entry together may take before the
/// listing is used instead. Both are small: in a 100,000-file tree the
/// diff of a few files answered in 14 ms locally and 67 ms at a 50 ms
/// round trip, while the listing it replaces took 1.6 s and 2.4 s. A full
/// page (10,000 entries, about 3 MB) still fits at about 300 KB/s. Past
/// it, the move pays this much more than the listing, never a retry
/// schedule or an index wait. `LEEP_LIST_BY_DIFF_LIMIT_MS` sets it, for
/// tests only.
fn proof_limit() -> Duration {
    std::env::var("LEEP_LIST_BY_DIFF_LIMIT_MS")
        .ok()
        .and_then(|v| v.trim().parse::<u64>().ok())
        .filter(|ms| *ms > 0)
        .map_or(Duration::from_secs(10), Duration::from_millis)
}

/// `files` (said to be `from`'s) with the diff to `to` applied, if the
/// result's root tree is `to`'s as the server states it. `None` sends the
/// caller to the listing, at once and silently: the diff or the log entry
/// failed, or took past [`proof_limit`] together (each is sent once, never
/// retried or waited for); the diff ran past one page; an entry's path or
/// old side is not what it should be; the map is not a tree; or its tree
/// differs from `to`'s. That last catches a record that drifted anywhere
/// and a diff answer missing or adding an entry.
fn by_diff(
    ctx: &Ctx,
    from: &ChangesetId,
    mut files: BTreeMap<String, FileInfo>,
    to: &ChangesetId,
) -> Option<BTreeMap<String, FileInfo>> {
    let deadline = Instant::now() + proof_limit();
    let left = || {
        deadline
            .checked_duration_since(Instant::now())
            .filter(|d| !d.is_zero())
    };
    let limit = leep_core::api::MAX_PATHS_LIMIT;
    let diff = ctx.client.diff_page_once(from, to, limit, left()?).ok()?;
    if diff.next.is_some() {
        return None;
    }
    for e in diff.entries {
        let path = e.path.to_string();
        // Each side names its own path; one that differs is not this entry.
        if [&e.old, &e.new]
            .into_iter()
            .flatten()
            .any(|f| f.path != e.path)
        {
            return None;
        }
        let held = files.get(&path).map(|f| (f.content, f.kind));
        if held != e.old.as_ref().map(|f| (f.content, f.kind)) {
            return None;
        }
        match e.new {
            Some(f) => files.insert(path, f),
            None => files.remove(&path),
        };
    }
    // From the server's own record of `to`, never from the diff's answer.
    let entry = ctx.client.log_head_once(to, left()?).ok()??;
    if entry.id != *to {
        return None;
    }
    // Not a tree at all (a file beside a folder of its name): not proven.
    let root = crate::tree_hash::root_of(
        files
            .values()
            .map(|f| (f.path.as_str(), f.content, f.kind, f.size)),
    )?;
    (root == entry.root_tree).then_some(files)
}

/// Make the working copy match `target` and record it as the base.
///
/// Only paths whose recorded content differs are touched. Untracked files in
/// the way are an error unless `force`; with `force`, locally modified tracked
/// files are overwritten too. Every blob is fetched and every check made
/// before the first write, so a failed download changes nothing. From the
/// first write until the base is set, `state.materializing` names `target`,
/// so a run cut off part-way is refused by later commands rather than read as
/// local edits; running it again with the same target finishes it. State is
/// saved even on failure so the files already moved are recorded.
pub fn materialize(ctx: &mut Ctx, target: ChangesetId, force: bool) -> Result<Stats> {
    materialize_from(ctx, target, force.then_some("checkout --force"), None)
}

/// [`materialize`] for a caller that changed the copy's prefixes from
/// `before` (`checkout --prefix`, `--profile`): that change is said as the
/// copy's own, and a profile is not followed again. The caller restores
/// the list when the run is refused before its first write.
/// `forced` names the forcing command (`checkout --force`, `reset
/// --hard`) for the copy it keeps of what it discards; `None` refuses to
/// write over uncommitted work.
pub fn materialize_from(
    ctx: &mut Ctx,
    target: ChangesetId,
    forced: Option<&'static str>,
    before: Option<Vec<String>>,
) -> Result<Stats> {
    let mine = before.is_some();
    let followed = match before {
        Some(b) if b != ctx.wc.config.prefixes => Some(crate::profiles::Followed::between(
            b,
            &ctx.wc.config.prefixes,
        )),
        Some(_) => None,
        // A profile copy takes its profile as the target has it.
        None => crate::profiles::follow(ctx, &target)?,
    };
    let listing = match target_files(ctx, &target) {
        Ok(listing) => listing,
        Err(e) => {
            if let Some(f) = followed.filter(|_| !mine) {
                ctx.wc.config.prefixes = f.before;
            }
            return Err(e);
        }
    };
    let notes = match &followed {
        // From or to the whole repository there is no path to name.
        Some(f) if !f.before.is_empty() && !ctx.wc.config.prefixes.is_empty() => {
            let who = match (&ctx.wc.config.profile, mine) {
                (Some(name), false) => format!("profile [{name}] at {}", short(target)),
                _ => "this checkout".to_string(),
            };
            let left = left_behind(ctx, &f.dropped);
            crate::profiles::announce_lines(&who, f, &listing, &left)
        }
        _ => Vec::new(),
    };
    let result = run(ctx, target, listing, forced, &notes);
    let saved = ctx.wc.save_state();
    if result.is_ok() && saved.is_ok() {
        test_hook::abort_at(AFTER_MOVE);
    }
    let mut config = Ok(());
    if let Some(f) = followed.filter(|_| !mine) {
        // As `checkout --prefix`: a run stopped part way needs the new
        // list to finish; one refused before writing keeps the old.
        if result.is_ok() || ctx.wc.state.materializing == Some(target) {
            config = ctx.wc.save_config();
        } else {
            ctx.wc.config.prefixes = f.before;
        }
    }
    // The run's own error first: it names what was thrown away.
    let stats = result?;
    naming_discarded(saved, &stats.discarded)?;
    naming_discarded(config, &stats.discarded)?;
    Ok(stats)
}

/// The untracked files under `dropped`, ignored ones too (build output is
/// what a drop most often leaves): a checkout removes only tracked files,
/// so these stay on disk outside the copy's prefixes. The walk stops at
/// [`LEFT_WALK_MAX`] files; the first few in path order are named.
fn left_behind(ctx: &Ctx, dropped: &[String]) -> Vec<String> {
    let (root, files) = (&ctx.wc.root, &ctx.wc.state.files);
    let mut found = Vec::new();
    let mut stack: Vec<String> = dropped
        .iter()
        .filter(|p| !crate::state::linked_parent(root, p))
        .cloned()
        .collect();
    while let Some(path) = stack.pop() {
        if found.len() >= LEFT_WALK_MAX {
            break;
        }
        let Ok(md) = fs::symlink_metadata(root.join(&path)) else {
            continue;
        };
        if !md.is_dir() {
            if !files.contains_key(&path) {
                found.push(path);
            }
            continue;
        }
        let Ok(rd) = fs::read_dir(root.join(&path)) else {
            continue;
        };
        for entry in rd.flatten() {
            let name = crate::fmt::os_name(&entry.file_name());
            stack.push(format!("{path}/{name}"));
        }
    }
    found.sort();
    found
}

/// The most files [`left_behind`] looks at.
const LEFT_WALK_MAX: usize = 10_000;

/// [`materialize`] with the target's files already listed by
/// [`list_files`], for a caller that needed them first: one listing
/// request fewer.
pub fn materialize_listed(
    ctx: &mut Ctx,
    target: ChangesetId,
    listing: BTreeMap<String, FileInfo>,
    force: bool,
) -> Result<Stats> {
    let result = run(
        ctx,
        target,
        listing,
        force.then_some("checkout --force"),
        &[],
    );
    let saved = ctx.wc.save_state();
    if result.is_ok() && saved.is_ok() {
        test_hook::abort_at(AFTER_MOVE);
    }
    let stats = result?;
    naming_discarded(saved, &stats.discarded)?;
    Ok(stats)
}

/// For the tests of a kill after a move saved its last state and before
/// the command that made it saves anything else.
pub const AFTER_MOVE: &str = "after-move";

/// For the tests of a kill after a move asked about the commits it left
/// behind and before it printed what it found.
pub const BEFORE_NOTES: &str = "before-notes";

/// For the tests of a kill after a switch saved its target ref and before
/// the state without the cut-off mark is saved.
pub const SWITCH_TARGET_SAVED: &str = "(switch: target saved)";

/// `notes` are said once every check has passed, before the first write.
fn run(
    ctx: &mut Ctx,
    target: ChangesetId,
    listing: BTreeMap<String, FileInfo>,
    forced: Option<&'static str>,
    notes: &[String],
) -> Result<Stats> {
    let force = forced.is_some();
    // Only a forced checkout may clear a write that was cut off: anything
    // else would take the mix of before and after for edits.
    if !force {
        ctx.refuse_overlaying()?;
    }
    let dropped = match force {
        true => ctx
            .wc
            .state
            .overlaying
            .as_ref()
            .and_then(|o| o.resume.clone()),
        false => None,
    };
    let armed = RUN_FOR.with(|f| f.borrow_mut().take());
    clear_tmp(&ctx.wc.root);
    let resuming = ctx.wc.state.materializing == Some(target);
    // Finishing a run that was cut off: still the command it was part of.
    let running_for = match &ctx.wc.state.materializing_for {
        Some(f) if resuming => Some(f.clone()),
        _ => armed.clone(),
    };
    let stale: Vec<String> = ctx
        .wc
        .state
        .files
        .keys()
        .filter(|p| !listing.contains_key(*p))
        .cloned()
        .collect();
    // Old spellings whose file is now the target's under its new one, each
    // with that path.
    let gone = respelled(
        &ctx.wc.root,
        &stale,
        &listing,
        &ctx.wc.state.files,
        resuming,
    );
    // Their new spellings, which status may report gone: the file is found
    // under the old one.
    let respelled_as: HashSet<&str> = gone.values().map(String::as_str).collect();
    // What status saw at each path it reported, for the checks before
    // each write: the file as it is now, or `None` if it is gone.
    let mut seen_dirty: BTreeMap<String, Option<(Hash, FileKind)>> = BTreeMap::new();
    // Untracked folders status could not list (each ending in `/`).
    let mut unlistable: Vec<String> = Vec::new();
    // A switch goes on with uncommitted changes on paths it does not write,
    // as git does, and refuses one it would write over, naming them.
    let fresh_switch = !force && !resuming && armed.as_ref().is_some_and(|a| a.command == "switch");
    let mut kept_edits: Vec<String> = Vec::new();
    let dirty: HashSet<String> = if force || resuming || fresh_switch {
        let st = status::status(&ctx.wc)?;
        unlistable = st.unreadable_folders;
        let entries = st.entries;
        for e in &entries {
            seen_dirty.insert(e.path.clone(), e.now.as_ref().map(|n| (n.content, n.kind)));
        }
        // Edits since a cut-off run of files the move leaves as the base has
        // them: never written, so they stay as the user left them.
        // Only a path that is no file the move removes or writes: where the
        // disk folds case, `read.txt` is the `Read.txt` it removes.
        let mut kept: HashSet<String> = HashSet::new();
        if !force {
            let up_to_date = |p: &str, t: &FileInfo| {
                ctx.wc
                    .state
                    .files
                    .get(p)
                    .is_some_and(|f| f.content == t.content && f.kind == t.kind)
            };
            let touched = SameFile::new(
                stale.iter().map(String::as_str).chain(
                    listing
                        .iter()
                        .filter(|(p, t)| !up_to_date(p, t))
                        .map(|(p, _)| p.as_str()),
                ),
                status::folds_case(&ctx.wc.root),
            );
            kept = entries
                .iter()
                .filter(|e| {
                    listing.get(&e.path).is_some_and(|t| up_to_date(&e.path, t))
                        && !gone.contains_key(&e.path)
                        && !respelled_as.contains(e.path.as_str())
                        && !touched.touches(&e.path)
                })
                .map(|e| e.path.clone())
                .collect();
            // A run cut off part-way leaves each file as it was or as the
            // target has it; anything else was edited since.
            let edited: Vec<String> = entries
                .iter()
                .filter(|e| {
                    // Content and kind: a mode change, or a link in place of
                    // the file, is the user's too.
                    let differs = |want: Option<&FileInfo>| match (&e.now, want) {
                        (None, None) => false,
                        (Some(n), Some(w)) => n.content != w.content || !same_kind(n.kind, w.kind),
                        _ => true,
                    };
                    let now = e.now.as_ref().map(|n| n.content);
                    if e.change == Change::Deleted && respelled_as.contains(e.path.as_str()) {
                        // Found under its old spelling, holding what it
                        // should; its check before its write looks again.
                        return false;
                    }
                    if let Some(p) = gone.get(&e.path) {
                        // Its file is the target's `p`: gone under this
                        // name, or found under it holding what `p` should.
                        return now.is_some() && differs(listing.get(p));
                    }
                    let want = listing.get(&e.path).map(|f| f.content);
                    // An added file the target lacks is the user's own; not
                    // touched, unless it is, under another spelling, a file
                    // the move removes or writes.
                    let untouched =
                        e.change == Change::Added && want.is_none() && !touched.is_one_of(&e.path);
                    !kept.contains(&e.path) && !untouched && differs(listing.get(&e.path))
                })
                .map(|e| e.path.clone())
                .collect();
            if !edited.is_empty() && fresh_switch {
                return Err(switch_would_overwrite(&edited));
            }
            if !edited.is_empty() {
                return Err(CliError::user(format!(
                    "{} {} local changes that finishing the interrupted checkout of {} \
                     would overwrite; nothing was written",
                    list_paths(&edited),
                    if edited.len() == 1 { "has" } else { "have" },
                    short(target)
                ))
                .with_hint(part_way_hint(target, Some(&edited[..]))));
            }
            if fresh_switch {
                // Still changes after it: on a path it leaves as the base
                // has it, or a new file where the target has none.
                kept_edits = entries
                    .iter()
                    .filter(|e| {
                        kept.contains(&e.path)
                            || (e.change == Change::Added
                                && !listing.contains_key(&e.path)
                                && !touched.is_one_of(&e.path))
                    })
                    .map(|e| e.path.clone())
                    .collect();
            }
        }
        entries
            .into_iter()
            .map(|e| e.path)
            .filter(|p| !kept.contains(p))
            .collect()
    } else {
        HashSet::new()
    };
    let mut cut_off = if force {
        cut_off_writes(ctx, &listing, target)?
    } else {
        CutOff::default()
    };

    // A target's file the cut-off checkout spelled otherwise is written
    // again under its own spelling once that one goes.
    let rewrite: HashSet<&str> = cut_off.respelled.values().map(String::as_str).collect();
    let mut todo: Vec<(&String, &FileInfo)> = Vec::new();
    for (path, info) in &listing {
        let current = ctx.wc.state.files.get(path);
        let up_to_date = current.is_some_and(|c| c.content == info.content && c.kind == info.kind);
        if !up_to_date || dirty.contains(path) || rewrite.contains(path.as_str()) {
            todo.push((path, info));
        }
    }
    // A forced write into a folder that cannot be listed would replace
    // unseen whatever is there under the path (a file a cut-off checkout
    // left or the user's, or one spelled otherwise where case folds).
    if let Some((path, folder)) = into_unlistable(
        todo.iter().map(|(p, _)| p.as_str()),
        &unlistable,
        status::folds_case(&ctx.wc.root),
    ) {
        return Err(CliError::user(format!(
            "{} cannot be listed, and {} has {} in it, so leep cannot tell what writing it \
             would replace; nothing was written",
            crate::fmt::one_line(folder),
            short(target),
            crate::fmt::one_line(path),
        ))
        .with_hint(status::readable_hint(
            folder.trim_end_matches('/'),
            false,
            true,
        )));
    }

    // Everything that can fail without touching the disk happens first.
    // A link this checkout removes is gone before anything is written
    // below it.
    // What a cut-off checkout left goes first, before the mark moves.
    let removed = |a: &str| stale.iter().chain(cut_off.paths()).any(|s| s == a);
    for path in stale.iter().chain(cut_off.paths()) {
        ctx.wc.abs_for_write_past(path, &removed)?;
    }
    // A new spelling of a file removed here holds that file until then:
    // the removed path's own checks cover it.
    let renamed: HashSet<String> = case_renames(
        &ctx.wc.root,
        todo.iter()
            .map(|(p, _)| p.as_str())
            .filter(|p| !ctx.wc.state.files.contains_key(*p)),
        stale.iter().map(String::as_str),
    )
    .into_keys()
    .map(str::to_string)
    .collect();
    let going_set: HashSet<&str> = stale
        .iter()
        .chain(cut_off.paths())
        .map(String::as_str)
        .collect();
    let mut going = Going::new(&ctx.wc.root, &going_set);
    let mut folders = HashSet::new();
    for (path, info) in &todo {
        let abs = ctx.wc.abs_for_write_past(path, &removed)?;
        file_in_the_way(
            &ctx.wc.root,
            path,
            &mut going,
            &mut folders,
            target,
            resuming,
        )?;
        // Below a link removed first, nothing is there to be in the way.
        let past_link = crate::state::linked_parent(&ctx.wc.root, path);
        if past_link {
            continue;
        }
        if folder_in_the_way(&abs, path, &mut going, target, resuming)? {
            continue;
        }
        if !force && !ctx.wc.state.files.contains_key(*path) && !renamed.contains(*path) {
            // A first checkout (`init`, `clone`) has no working copy to
            // commit the file in yet.
            check_not_in_the_way(&abs, path, &info.content).map_err(|e| {
                if ctx.wc.state.base.is_none() {
                    e.with_hint("move it out of the way, then run the command again")
                } else {
                    e
                }
            })?;
        }
    }
    if !todo.is_empty() && status::folds_case(&ctx.wc.root) {
        let writing: HashSet<&str> = todo.iter().map(|(p, _)| p.as_str()).collect();
        let groups = case_collisions(listing.keys().map(String::as_str));
        for group in groups
            .iter()
            .filter(|g| g.iter().any(|p| writing.contains(p)))
        {
            eprintln!(
                "warning: {} differ only in case; this file system keeps one file for them, \
                 so `leep status` will show the others as changed",
                group.join(", ")
            );
        }
    }
    let mut seen = HashSet::new();
    let missing: Vec<(Hash, u64)> = todo
        .iter()
        .map(|(_, info)| (info.content, info.size))
        .filter(|(h, _)| seen.insert(*h) && !ctx.cache.has(h))
        .collect();
    let downloads = Progress::new(
        "downloading",
        missing.len(),
        std::io::stderr().is_terminal(),
    );
    // Many blobs to a request where the server can (ADR 0111); whatever
    // that leaves out is fetched one by one, in parallel, by `fetch_all`.
    // Both count towards the one progress line.
    ctx.cache
        .prefetch(&ctx.client, missing.iter().copied(), &|| downloads.bump());
    name_failed_file(
        fetch_all(ctx, missing, &|| downloads.bump()),
        todo.iter().map(|(p, info)| (p.as_str(), info.content)),
    )?;
    drop(downloads);
    // The checks above ran before the downloads, which can take minutes:
    // a file edited meanwhile would be overwritten. Look at every file
    // about to be written or removed again, and stop before the first
    // write if one changed. `--force` discards edits, so it does not look.
    let expect: HashMap<String, Expect> = if force {
        HashMap::new()
    } else {
        stale
            .iter()
            .map(|p| (p, None))
            .chain(todo.iter().map(|(p, i)| (*p, Some((i.content, i.kind)))))
            .map(|(p, want)| {
                let e = Expect::of(seen_dirty.get(p), ctx.wc.state.files.get(p), want);
                (p.clone(), e)
            })
            .collect()
    };
    let edited: Vec<&str> = expect
        .iter()
        .filter(|(p, e)| !renamed.contains(*p) && !gone.contains_key(*p) && !e.holds(&ctx.wc, p))
        .map(|(p, _)| p.as_str())
        .collect();
    if !edited.is_empty() {
        let mut edited = edited;
        edited.sort_unstable();
        if resuming {
            // Still part way from the run before: commit and stash refuse
            // there, so the way out is the one for a checkout stopped.
            let all = edits_at_stop(ctx, &listing, &expect, &OwnWrites::default());
            return Err(CliError::user(format!(
                "{} changed while leep was downloading the files to write; nothing more \
                 was written, and the checkout of {} is still part way",
                list_paths(&edited),
                short(target)
            ))
            .with_hint(part_way_hint(target, all.as_deref())));
        }
        return Err(edited_while_downloading(&edited));
    }
    // What a cut-off checkout left goes now, while the mark still names
    // it, so that a run killed among these finds them again; and before
    // the look below, which then sees what stayed.
    let cut_removed = cut_off.take_away(ctx, target)?;
    let going_set: HashSet<&str> = stale.iter().map(String::as_str).collect();
    let mut going = Going::new(&ctx.wc.root, &going_set);
    let removed = |a: &str| stale.iter().any(|s| s == a);
    // A folder may have been made, or filled, where a file goes while the
    // files downloaded: look again before the first write. One lstat a
    // path; the rest only for a folder.
    let mut folders = HashSet::new();
    for (path, _) in &todo {
        file_in_the_way(
            &ctx.wc.root,
            path,
            &mut going,
            &mut folders,
            target,
            resuming,
        )?;
        let folder =
            fs::symlink_metadata(ctx.wc.root.join(path.as_str())).is_ok_and(|m| m.is_dir());
        if folder && !crate::state::linked_parent(&ctx.wc.root, path) {
            let abs = ctx.wc.abs_for_write_past(path, &removed)?;
            folder_in_the_way(&abs, path, &mut going, target, resuming)?;
        }
    }
    // The files of a cut-off checkout that go are in a changeset: not
    // discarded work.
    let discarded = if force {
        let folds = status::folds_case(&ctx.wc.root);
        let mut d = discarded_by(
            &ctx.wc,
            &seen_dirty,
            &listing,
            &stale,
            &todo,
            &respelled_as,
            folds,
        );
        d.retain(|p| !cut_off.removed.contains(p));
        d
    } else {
        Vec::new()
    };
    // A copy of what goes, before the mark below and the first write
    // (ADR 0146). Forced: a file too large to keep is named and goes.
    let kept = match forced {
        Some(command) if !discarded.is_empty() => {
            let writes: HashSet<&str> = todo.iter().map(|(p, _)| p.as_str()).collect();
            let paths = discarded
                .iter()
                .map(|p| {
                    let did = match writes.contains(p.as_str()) {
                        true => crate::saved::Did::Overwrote,
                        false => crate::saved::Did::Deleted,
                    };
                    (p.as_str(), did)
                })
                .collect();
            let k = crate::saved::Keeping {
                command,
                base: ctx.wc.state.base,
                target: Some(target),
                paths,
                in_use: Vec::new(),
            };
            crate::saved::keep_first(&ctx.wc.root, &k, crate::saved::Unkept::GoOn, true)?
        }
        _ => crate::saved::Kept::default(),
    };
    for line in notes {
        eprintln!("{line}");
    }
    if !stale.is_empty() || !todo.is_empty() {
        // Unsaved, the mark is taken back: callers read it as "under way"
        // and would keep the new list for a run that never started.
        let was = ctx.wc.state.materializing.replace(target);
        let was_for = std::mem::replace(&mut ctx.wc.state.materializing_for, running_for.clone());
        if let Err(e) = ctx.wc.save_state() {
            ctx.wc.state.materializing = was;
            ctx.wc.state.materializing_for = was_for;
            return Err(e);
        }
        ctx.wc.save_sparse_config()?;
    }

    let mut stats = Stats {
        saved: (kept.entry.is_some() || !kept.not_kept.is_empty()).then(|| kept.json()),
        saved_line: kept.line(),
        discarded,
        removed: cut_removed,
        left_removed: cut_off.removed.clone(),
        left_kept: cut_off.edited.clone(),
        kept_edits,
        ..Stats::default()
    };
    let tmp = tmp_dir(&ctx.wc.root);
    let total = stale.len() + todo.len();
    let mut own = OwnWrites::new(&ctx.wc.root);
    let changed = |ctx: &Ctx, own: &OwnWrites, path: &str| {
        expect
            .get(path)
            .is_some_and(|e| !e.holds(&ctx.wc, path) && !own.explains(&ctx.wc, path))
    };
    // On a failure part way, what was already thrown away is named with
    // the error: the next run cannot see it.
    let mut thrown: Vec<String> = Vec::new();
    // A respelled path's old spelling, whose content the write of the new
    // one replaces where case folds.
    let old_spelling: HashMap<&str, &str> = gone
        .iter()
        .map(|(old, new)| (new.as_str(), old.as_str()))
        .collect();
    let wrote = (|| -> Result<()> {
        for path in stale {
            if gone.contains_key(&path) {
                ctx.wc.state.files.remove(&path);
                continue;
            }
            let abs = ctx.wc.abs_for_write(&path)?;
            if changed(ctx, &own, &path) {
                let edits = edits_at_stop(ctx, &listing, &expect, &own);
                return Err(edited_while_writing(&path, target, &stats, total, edits));
            }
            kept.check(&ctx.wc.root, &path)?;
            match fs::remove_file(&abs) {
                Ok(()) => {
                    stats.removed += 1;
                    crate::changes::changed();
                }
                Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
                Err(e) => return Err(e.into()),
            }
            prune_empty_dirs(&ctx.wc.root, &abs);
            ctx.wc.state.files.remove(&path);
            own.wrote(&path, None);
            if stats.discarded.contains(&path) {
                thrown.push(path.clone());
            }
        }

        let progress = Progress::new("checking out", todo.len(), std::io::stderr().is_terminal());
        for (path, info) in todo {
            let abs = ctx.wc.abs_for_write(path)?;
            let data = fetch_file(ctx, path, &info.content)?;
            test_hook::before_write(path);
            if changed(ctx, &own, path) {
                let edits = edits_at_stop(ctx, &listing, &expect, &own);
                return Err(edited_while_writing(path, target, &stats, total, edits));
            }
            kept.check(&ctx.wc.root, path)?;
            if let Some(old) = old_spelling.get(path.as_str()) {
                kept.check(&ctx.wc.root, old)?;
            }
            // A folder where the file goes was found empty but for what this
            // checkout removed ([`left_in_folder`]): it goes with the empty
            // folders below it, which removing those files may have left (a
            // folder already gone stops the pruning). Anything else in it stops
            // the checkout, part way, and is kept.
            if fs::symlink_metadata(&abs).is_ok_and(|m| m.is_dir()) {
                if let Err(e) = remove_empty_folders(&abs, path) {
                    let edits = edits_at_stop(ctx, &listing, &expect, &own);
                    return Err(CliError::user(format!(
                        "{} is a folder where {} has a file, and it could not be removed ({e}); \
                         what is in it is kept, and the checkout stopped after {} of {total} files, \
                         part way to {}",
                        crate::fmt::one_line(path),
                        short(target),
                        stats.written + stats.removed,
                        short(target),
                    ))
                    .with_hint(part_way_hint(target, edits.as_deref())));
                }
            }
            write_file(&tmp, &abs, &data, info.kind)?;
            // Not held while the scan reads the file back: a large file
            // would be in memory twice.
            drop(data);
            own.wrote(path, Some((info.content, info.kind)));
            for p in [
                Some(path.as_str()),
                old_spelling.get(path.as_str()).copied(),
            ]
            .into_iter()
            .flatten()
            {
                if stats.discarded.iter().any(|d| d == p) {
                    thrown.push(p.to_string());
                }
            }
            let md = fs::symlink_metadata(&abs)?;
            let fs_state = scan_file(&abs, &md, None)?;
            ctx.wc.state.files.insert(
                path.clone(),
                FileState {
                    content: info.content,
                    kind: info.kind,
                    size: info.size,
                    mtime_ns: fs_state.mtime_ns,
                },
            );
            stats.written += 1;
            progress.tick(stats.written);
        }
        drop(progress);
        Ok(())
    })();
    if let Err(e) = wrote {
        return Err(e.with_discarded(thrown));
    }

    // A switch, or a cut-off one finished by another command, ends on the
    // switch's ref, never on the old one with the new files. The target is
    // saved while the state still holds the mark: a kill between the two
    // saves leaves a switch that `leep switch REF` finishes.
    let by_switch = armed.as_ref().is_some_and(|a| a.command == "switch");
    if let Some(to) = running_for
        .filter(|f| f.command == "switch" && (resuming || by_switch))
        .and_then(|f| f.target_ref)
    {
        if ctx.wc.config.target_ref != to {
            let was = std::mem::replace(&mut ctx.wc.config.target_ref, to.clone());
            if let Err(e) = ctx.wc.save_config() {
                ctx.wc.config.target_ref = was;
                return Err(e);
            }
        }
        test_hook::before_write(SWITCH_TARGET_SAVED);
        if resuming && !by_switch {
            stats.finished_switch = Some(to);
        }
    }
    ctx.wc.state.conflicts.clear();
    ctx.wc.state.unresolved.clear();
    ctx.wc.state.merge_in_progress = None;
    ctx.wc.state.pick_in_progress = None;
    ctx.wc.state.resolving = None;
    ctx.wc.state.sparse_open = None;
    ctx.wc.state.materializing = None;
    ctx.wc.state.materializing_for = None;
    ctx.wc.state.overlaying = None;
    ctx.wc.state.base = Some(target);
    if let Some(r) = dropped {
        eprintln!(
            "note: dropped the record of the `leep {}` that was cut off; your uncommitted \
             changes as they were before it are on the server as snapshot {} while the \
             server keeps it (`leep restore --source {} PATH`)",
            r.by, r.snapshot, r.snapshot
        );
    }
    Ok(stats)
}

/// The first of `writes` inside one of the `unlistable` folders (each
/// ending in `/`), with that folder; compared folded where case folds.
fn into_unlistable<'a, 'b>(
    writes: impl IntoIterator<Item = &'a str>,
    unlistable: &'b [String],
    folds: bool,
) -> Option<(&'a str, &'b str)> {
    if unlistable.is_empty() {
        return None;
    }
    let key = |p: &str| {
        if folds {
            p.to_lowercase()
        } else {
            p.to_string()
        }
    };
    let folders: Vec<(String, &str)> = unlistable.iter().map(|f| (key(f), f.as_str())).collect();
    writes.into_iter().find_map(|p| {
        let k = key(p);
        folders
            .iter()
            .find(|(f, _)| k.starts_with(f.as_str()))
            .map(|(_, f)| (p, *f))
    })
}

/// Files a checkout cut off part-way wrote that a forced checkout of
/// another changeset takes away, and those it keeps as changed.
#[derive(Debug, Default)]
struct CutOff {
    of: Option<ChangesetId>,
    /// With what the cut-off target has there, to look again before each
    /// goes: the downloads between can take minutes.
    remove: Vec<(String, Hash, FileKind)>,
    /// Those of `remove` that are a new target's path spelled otherwise
    /// ([`Spelling::Respelled`]), with that path: written after, even if
    /// up to date, and one changed meanwhile stops the run.
    respelled: HashMap<String, String>,
    /// Those it removed.
    removed: Vec<String>,
    edited: Vec<String>,
}

impl CutOff {
    fn paths(&self) -> impl Iterator<Item = &String> {
        self.remove.iter().map(|(p, _, _)| p)
    }

    /// Remove each file that still holds what the cut-off target has; one
    /// changed since it was judged is kept, as an edit. Says what it did,
    /// also when a removal fails. How many went.
    fn take_away(&mut self, ctx: &Ctx, target: ChangesetId) -> Result<usize> {
        let done = self.remove_each(ctx, target);
        self.edited.sort();
        for line in self.lines() {
            eprintln!("{line}");
        }
        done.map(|()| self.removed.len())
    }

    fn remove_each(&mut self, ctx: &Ctx, target: ChangesetId) -> Result<()> {
        for (path, content, kind) in std::mem::take(&mut self.remove) {
            let abs = ctx.wc.abs_for_write(&path)?;
            test_hook::before_write(&path);
            let Ok(md) = fs::symlink_metadata(&abs) else {
                continue;
            };
            let same = status::is_recordable(&md)
                && scan_file(&abs, &md, None)
                    .is_ok_and(|f| f.content == content && same_kind(f.kind, kind));
            if !same {
                if let (Some(q), Some(of)) = (self.respelled.get(&path), self.of) {
                    return Err(respelled_kept(&path, q, of, target));
                }
                self.edited.push(path);
                continue;
            }
            match fs::remove_file(&abs) {
                Ok(()) => {
                    self.removed.push(path);
                    crate::changes::changed();
                }
                Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
                Err(e) => return Err(e.into()),
            }
            prune_empty_dirs(&ctx.wc.root, &abs);
        }
        Ok(())
    }

    fn lines(&self) -> Vec<String> {
        let Some(of) = self.of else {
            return Vec::new();
        };
        let mut out = Vec::new();
        if !self.removed.is_empty() {
            out.push(format!(
                "removed {} that the cut-off checkout of {of} left, as it has them \
                 (`leep cat {} PATH` reads one back): {}",
                count_files(self.removed.len()),
                short(of),
                list_paths_up_to(&self.removed, CUT_OFF_NAMED)
            ));
        }
        if !self.edited.is_empty() {
            out.push(format!(
                "kept {} that {} has with other content or kind, as edits: {}",
                count_files(self.edited.len()),
                short(of),
                list_paths_up_to(&self.edited, CUT_OFF_NAMED)
            ));
        }
        out
    }
}

/// How many left files each line names; `--json` has them all.
const CUT_OFF_NAMED: usize = 20;

fn count_files(n: usize) -> String {
    format!("{n} {}", if n == 1 { "file" } else { "files" })
}

/// A checkout killed part-way saved nothing after its mark, so the record
/// still lists the tree it left, and the files it wrote of its own target
/// (`materializing`) look untracked: a forced checkout of another
/// changeset would keep them, and the next commit add them. One there that
/// the new target and the record lack goes if it holds what the cut-off
/// target has, content and kind: had that checkout finished, it would be
/// tracked and go just the same, and its bytes are in that changeset. One
/// that differs is kept. Each write goes through a temporary file and a
/// rename, so none is found half-written. On a disk that folds case, a path
/// one of the others' spells the same is that file, and is left to them,
/// unless it is the new target's path and the folders spell it as the
/// cut-off target does ([`Spelling::Respelled`]).
/// When the cut-off target cannot be listed (the server is gone, or no
/// longer has it), a warning says what may be left, and nothing goes.
fn cut_off_writes(
    ctx: &Ctx,
    listing: &BTreeMap<String, FileInfo>,
    target: ChangesetId,
) -> Result<CutOff> {
    let Some(of) = ctx.wc.state.materializing.filter(|m| *m != target) else {
        return Ok(CutOff::default());
    };
    let theirs = match list_files(ctx, &of) {
        Ok(files) => files,
        Err(e) => {
            eprintln!(
                "warning: the files of {}, whose checkout was cut off here, could not be \
                 listed ({}); any it wrote that {} lacks are still here, and `leep status` \
                 lists them as new",
                short(of),
                crate::fmt::one_line(&e.to_string()),
                short(target)
            );
            return Ok(CutOff::default());
        }
    };
    let root = &ctx.wc.root;
    let mut folded = status::folds_case(root).then(|| Folded {
        target: unique_folded(listing.keys()),
        records: ctx
            .wc
            .state
            .files
            .keys()
            .map(|p| p.to_lowercase())
            .collect(),
        listings: Listings::new(root),
    });
    let mut out = CutOff {
        of: Some(of),
        ..CutOff::default()
    };
    for (path, info) in theirs {
        if listing.contains_key(&path)
            || ctx.wc.state.files.contains_key(&path)
            || crate::state::linked_parent(root, &path)
        {
            continue;
        }
        let respelled = match folded.as_mut().map(|f| f.spelling(&path)) {
            Some(Spelling::Theirs) => continue,
            Some(Spelling::Respelled(q)) => Some(q.to_string()),
            Some(Spelling::Own) | None => None,
        };
        let abs = root.join(&path);
        let Ok(md) = fs::symlink_metadata(&abs) else {
            continue;
        };
        if !status::is_recordable(&md) {
            continue;
        }
        // One that cannot be read is kept, as one that differs.
        let same = scan_file(&abs, &md, None)
            .is_ok_and(|f| f.content == info.content && same_kind(f.kind, info.kind));
        match (same, respelled) {
            (true, q) => {
                if let Some(q) = q {
                    out.respelled.insert(path.clone(), q);
                }
                out.remove.push((path, info.content, info.kind));
            }
            (false, Some(q)) => return Err(respelled_kept(&path, &q, of, target)),
            (false, None) => out.edited.push(path),
        }
    }
    Ok(out)
}

/// A file the cut-off checkout of `of` wrote as `path`, which on this disk
/// is the file `target` has as `q`, and which holds something else than
/// `of` has there: writing `q` would overwrite it, and keeping it would
/// leave `q` under the wrong spelling.
fn respelled_kept(path: &str, q: &str, of: ChangesetId, target: ChangesetId) -> CliError {
    CliError::user(format!(
        "{} is, on this disk that does not tell case apart, the file {} has as {}, and it \
         holds other content or kind than the cut-off checkout of {} wrote there; nothing of \
         {} was written",
        crate::fmt::one_line(path),
        short(target),
        crate::fmt::one_line(q),
        short(of),
        short(target),
    ))
    .with_hint(format!(
        "move {} out of the working copy to keep it, then run the command again",
        crate::fmt::one_line(path)
    ))
}

/// Each folded name of `paths` with its one path (`None`: two share it).
fn unique_folded<'a>(paths: impl Iterator<Item = &'a String>) -> HashMap<String, Option<&'a str>> {
    let mut by_folded: HashMap<String, Option<&str>> = HashMap::new();
    for p in paths {
        by_folded
            .entry(p.to_lowercase())
            .and_modify(|v| *v = None)
            .or_insert(Some(p));
    }
    by_folded
}

/// What a path of a cut-off target is, on a disk that folds case, beside
/// the new target's paths and the record's.
#[derive(Debug, PartialEq, Eq)]
enum Spelling<'a> {
    /// No path of theirs is spelled the same: the path is the cut-off
    /// checkout's own.
    Own,
    /// The new target's path, which the folders spell otherwise: the
    /// cut-off checkout wrote it under its own spelling. It goes like the
    /// other files that checkout left, and the new target's file is
    /// written under its spelling.
    Respelled(&'a str),
    /// A file of theirs, which their own checks handle: a path of the
    /// record (removed or kept as tracked), a new target's path the folders
    /// spell as it has it, or a name two of the target's paths share.
    Theirs,
}

/// The new target's and the record's paths by folded name, and the folders
/// listed so far, for [`Folded::spelling`].
struct Folded<'a> {
    target: HashMap<String, Option<&'a str>>,
    records: HashSet<String>,
    listings: Listings,
}

impl<'a> Folded<'a> {
    fn spelling(&mut self, p: &str) -> Spelling<'a> {
        let key = p.to_lowercase();
        match self.target.get(&key) {
            Some(Some(q)) if *q != p && self.listings.spelled(p, q) => Spelling::Respelled(q),
            Some(_) => Spelling::Theirs,
            None if self.records.contains(&key) => Spelling::Theirs,
            None => Spelling::Own,
        }
    }
}

/// A switch's refusal of uncommitted changes on paths it writes.
fn switch_would_overwrite(edited: &[String]) -> CliError {
    CliError::user(format!(
        "{} {} uncommitted changes that this switch would overwrite; nothing was written",
        list_paths(edited),
        if edited.len() == 1 { "has" } else { "have" },
    ))
    .with_hint(
        "`leep commit -m MSG` records them, or `leep stash` sets them aside; changes to files \
         the switch does not write stay as they are",
    )
}

/// For `leep switch -c NAME REV`, before the branch is made: refuse an
/// uncommitted change on a path that differs between the base and `target`
/// (or is one of them under another spelling), as the switch itself
/// would, so a refused switch leaves no branch behind. The switch checks
/// again, and also what is in the way of its files.
pub(crate) fn refuse_overwrite(ctx: &Ctx, target: ChangesetId) -> Result<()> {
    let Some(base) = ctx.wc.state.base else {
        return Ok(());
    };
    let entries = status::status(&ctx.wc)?.entries;
    if entries.is_empty() {
        return Ok(());
    }
    let diff = ctx.client.diff(Some(&base), &target, None)?;
    let changed: HashMap<&str, Option<&FileInfo>> = diff
        .entries
        .iter()
        .map(|e| (e.path.as_str(), e.new.as_ref()))
        .collect();
    let touched = SameFile::new(changed.keys().copied(), status::folds_case(&ctx.wc.root));
    // As the switch itself: a change that already holds what the target
    // has there, content and kind, is not one it overwrites.
    let overwritten = |e: &status::StatusEntry| match changed.get(e.path.as_str()) {
        Some(want) => match (&e.now, want) {
            (None, None) => false,
            (Some(n), Some(w)) => n.content != w.content || !same_kind(n.kind, w.kind),
            _ => true,
        },
        None => touched.is_one_of(&e.path),
    };
    let edited: Vec<String> = entries
        .iter()
        .filter(|e| overwritten(e))
        .map(|e| e.path.clone())
        .collect();
    if edited.is_empty() {
        Ok(())
    } else {
        Err(switch_would_overwrite(&edited))
    }
}

/// The paths a move removes or writes, for telling whether another path
/// is, on this disk, one of their files: where the disk folds case, a
/// path spelled otherwise that folds the same, or one under a folder of
/// theirs spelled otherwise (`dir/b.txt` beside `Dir/a.txt`).
pub(crate) struct SameFile {
    folds: bool,
    /// Each folded path with its spellings.
    paths: HashMap<String, HashSet<String>>,
    /// Each folded folder with its spellings.
    folders: HashMap<String, HashSet<String>>,
}

impl SameFile {
    pub(crate) fn new<'a>(touched: impl Iterator<Item = &'a str>, folds: bool) -> SameFile {
        let mut out = SameFile {
            folds,
            paths: HashMap::new(),
            folders: HashMap::new(),
        };
        if !folds {
            return out;
        }
        for p in touched {
            out.paths
                .entry(p.to_lowercase())
                .or_default()
                .insert(p.to_string());
            for (i, _) in p.match_indices('/') {
                let f = &p[..i];
                out.folders
                    .entry(f.to_lowercase())
                    .or_default()
                    .insert(f.to_string());
            }
        }
        out
    }

    /// Whether `p` is a file the move touches under another spelling, or
    /// lies in a folder of one spelled otherwise.
    pub(crate) fn touches(&self, p: &str) -> bool {
        self.is_one_of(p)
            || (self.folds
                && (spelled_otherwise(&self.folders, p)
                    || p.match_indices('/').any(|(i, _)| {
                        let f = &p[..i];
                        spelled_otherwise(&self.folders, f) || spelled_otherwise(&self.paths, f)
                    })))
    }

    /// Whether `p` itself is a file the move touches under another
    /// spelling. An untracked file in a folder of theirs spelled otherwise
    /// is not one: the move writes beside it.
    pub(crate) fn is_one_of(&self, p: &str) -> bool {
        self.folds && spelled_otherwise(&self.paths, p)
    }
}

/// Whether `m` holds `q`'s folded name under another spelling.
fn spelled_otherwise(m: &HashMap<String, HashSet<String>>, q: &str) -> bool {
    m.get(&q.to_lowercase())
        .is_some_and(|s| s.iter().any(|x| x != q))
}

/// What a path held when a checkout made its checks, so the checkout can
/// tell, just before it writes or removes the path, whether someone
/// changed it since.
#[derive(Clone, Debug)]
pub(crate) enum Expect {
    /// A tracked file status saw unchanged: it is as recorded. With
    /// `removing`, the checkout deletes it, so finding it gone is fine.
    Recorded(FileState, bool),
    /// What is there (`None`: nothing) per status, or for an untracked
    /// path; either way the target's content and kind (`want`) are fine
    /// too, as the checks before allowed a file already holding them. The record, if
    /// tracked, gives the kind where the file system keeps no exec bit, as
    /// it did for status; never its size and time, so the file is hashed.
    Seen(
        Option<(Hash, FileKind)>,
        Option<(Hash, FileKind)>,
        Option<FileState>,
    ),
}

impl Expect {
    /// What a path about to be written or removed (or, with `want`, given
    /// the target's content and kind) should still hold: what status reported
    /// there (`seen`, if it reported the path), else its record.
    pub(crate) fn of(
        seen: Option<&Option<(Hash, FileKind)>>,
        rec: Option<&FileState>,
        want: Option<(Hash, FileKind)>,
    ) -> Expect {
        let unverified = || rec.map(|r| FileState::unverified(r.content, r.kind, r.size));
        match (seen, rec) {
            (Some(seen), _) => Expect::Seen(*seen, want, unverified()),
            (None, Some(rec)) => Expect::Recorded(rec.clone(), want.is_none()),
            (None, None) => Expect::Seen(None, want, None),
        }
    }

    /// Whether the path still holds what was expected. A file that cannot
    /// be read counts as changed, so nothing is written over it.
    pub(crate) fn holds(&self, wc: &crate::state::WorkCopy, path: &str) -> bool {
        let gone = || match self {
            Expect::Recorded(_, removing) => *removing,
            Expect::Seen(seen, _, _) => seen.is_none(),
        };
        // Below a link the path counts as not there, as on_disk has it; a
        // write there is still refused by abs_for_write.
        let Some(abs) = wc.abs_for_read(path) else {
            return gone();
        };
        let md = match fs::symlink_metadata(&abs) {
            // A directory holds no file: the command's own checks decide
            // whether one may stand where it writes (one it empties).
            Ok(md) if md.is_dir() => return gone(),
            Ok(md) => md,
            // Nothing there: also when a parent is a file, which the
            // command removes before it writes below it.
            Err(e)
                if matches!(
                    e.kind(),
                    std::io::ErrorKind::NotFound | std::io::ErrorKind::NotADirectory
                ) =>
            {
                return gone()
            }
            Err(_) => return false,
        };
        match self {
            Expect::Recorded(rec, _) => scan_file(&abs, &md, Some(rec))
                .is_ok_and(|now| now.content == rec.content && now.kind == rec.kind),
            Expect::Seen(seen, want, rec) => scan_file(&abs, &md, rec.as_ref()).is_ok_and(|now| {
                *seen == Some((now.content, now.kind))
                    || want.is_some_and(|(content, kind)| {
                        content == now.content && same_kind(now.kind, kind)
                    })
            }),
        }
    }
}

/// The error for files changed while a checkout downloaded: nothing was
/// written.
fn edited_while_downloading(paths: &[&str]) -> CliError {
    let shown: Vec<String> = paths
        .iter()
        .take(5)
        .map(|p| crate::fmt::one_line(p))
        .collect();
    let more = paths.len().saturating_sub(shown.len());
    let more = if more > 0 {
        format!(" and {more} more")
    } else {
        String::new()
    };
    CliError::user(format!("{}{more}{DOWNLOADING_SUFFIX}", shown.join(", ")))
        .with_hint(format!("{DOWNLOADING_HINT}, then run the command again"))
}

const DOWNLOADING_SUFFIX: &str = " changed while leep was downloading the files to write; \
                                  nothing was written, and your edits are kept";
const DOWNLOADING_HINT: &str =
    "the working copy is as it was before this command, with your edits: commit or stash them";

/// The error for a file changed after a checkout began writing: it is
/// kept, and the working copy is part way to `target`. `edits` are the
/// files holding edits that finishing with `--force` would overwrite.
fn edited_while_writing(
    path: &str,
    target: ChangesetId,
    done: &Stats,
    total: usize,
    mut edits: Option<Vec<String>>,
) -> CliError {
    if let Some(edits) = edits.as_mut().filter(|e| !e.iter().any(|p| p == path)) {
        edits.push(path.to_string());
        edits.sort_unstable();
    }
    CliError::user(format!(
        "{} changed while leep was writing files; it is kept as you left it, and the \
         checkout stopped after {} of {total} files, part way to {}",
        crate::fmt::one_line(path),
        done.written + done.removed,
        short(target),
    ))
    .with_hint(part_way_hint(target, edits.as_deref()))
}

/// How to finish a checkout stopped part way without losing `edits`
/// (`None`: they could not be listed): commands refuse until it is
/// finished, and `--force`, which finishes it, overwrites every file that
/// differs from the target.
fn part_way_hint(target: ChangesetId, edits: Option<&[String]>) -> String {
    let id = target.to_string();
    let Some(edits) = edits else {
        return format!(
            "until that checkout is finished, commands refuse, `leep commit` and `leep stash` \
             included. The files you edited could not be listed here. `leep checkout --force \
             {id}` finishes it and overwrites every file that differs from {}, your edits \
             included, so first copy elsewhere every file you changed",
            short(target)
        );
    };
    if edits.is_empty() {
        return format!(
            "until that checkout is finished, commands refuse; `leep checkout --force {id}` \
             finishes it"
        );
    }
    format!(
        "until that checkout is finished, commands refuse, `leep commit` and `leep stash` \
         included. `leep checkout --force {id}` finishes it and overwrites every file that \
         differs from {}, so first copy elsewhere the {} that {} your edits: {}; then run \
         it and put them back",
        short(target),
        if edits.len() == 1 { "file" } else { "files" },
        if edits.len() == 1 { "holds" } else { "hold" },
        edits
            .iter()
            .map(|p| crate::fmt::one_line(p))
            .collect::<Vec<_>>()
            .join(", ")
    )
}

/// `paths` for a message, up to five and a count of the rest.
fn list_paths<S: AsRef<str>>(paths: &[S]) -> String {
    list_paths_up_to(paths, 5)
}

/// `paths` for a message, up to `n` and a count of the rest.
pub(crate) fn list_paths_up_to<S: AsRef<str>>(paths: &[S], n: usize) -> String {
    let shown: Vec<String> = paths
        .iter()
        .take(n)
        .map(|p| crate::fmt::one_line(p.as_ref()))
        .collect();
    match paths.len().saturating_sub(shown.len()) {
        0 => shown.join(", "),
        n => format!("{} and {n} more", shown.join(", ")),
    }
}

/// The files a checkout stopped part way holds edits in: each differs
/// from what it held before the checkout and from what the checkout
/// writes, so `--force` would lose it. A new file of the user's at a path
/// the target lacks is not touched by `--force`, and is left out.
fn edits_at_stop(
    ctx: &Ctx,
    listing: &BTreeMap<String, FileInfo>,
    expect: &HashMap<String, Expect>,
    own: &OwnWrites,
) -> Option<Vec<String>> {
    let st = status::status(&ctx.wc).ok()?;
    let mut out = Vec::new();
    for e in st.entries {
        let now = e.now.as_ref().map(|n| n.content);
        let target = listing.get(&e.path).map(|f| f.content);
        let before = match expect.get(&e.path) {
            Some(Expect::Recorded(rec, _)) => Some(rec.content),
            Some(Expect::Seen(seen, _, _)) => seen.map(|(h, _)| h),
            None => ctx.wc.state.files.get(&e.path).map(|f| f.content),
        };
        let users_new = target.is_none() && before.is_none();
        if now == target || now == before || users_new || own.explains(&ctx.wc, &e.path) {
            continue;
        }
        out.push(e.path);
    }
    out.sort_unstable();
    Some(out)
}

/// The paths a command has written or removed so far, by name with case
/// folded, where the file system ignores case: there, writing `A.txt`
/// makes `a.txt` exist, and removing it makes `a.txt` go, which is the
/// command's own doing and not an edit to stop for. Elsewhere it holds
/// nothing and explains nothing. Only case is folded: two Unicode forms of
/// one name (NFC and NFD, which macOS also treats as one) are not, so a
/// tree holding both still stops at the second as edited.
#[derive(Default)]
pub(crate) struct OwnWrites {
    folds: bool,
    by_folded: HashMap<String, (String, Option<(Hash, FileKind)>)>,
}

impl OwnWrites {
    pub(crate) fn new(root: &Path) -> OwnWrites {
        OwnWrites {
            folds: status::folds_case(root),
            by_folded: HashMap::new(),
        }
    }

    /// `path` now holds `content` of a kind (`None`: removed) by this command.
    pub(crate) fn wrote(&mut self, path: &str, content: Option<(Hash, FileKind)>) {
        if self.folds {
            self.by_folded
                .insert(path.to_lowercase(), (path.to_string(), content));
        }
    }

    /// Whether `path` holds exactly what this command last wrote under
    /// another spelling of its name, or is gone as that removal left it. A
    /// file edited since holds something else, and is not explained.
    pub(crate) fn explains(&self, wc: &crate::state::WorkCopy, path: &str) -> bool {
        let Some((other, content)) = self.by_folded.get(&path.to_lowercase()) else {
            return false;
        };
        if other == path {
            return false;
        }
        // Below a link the path counts as not there.
        let Some(abs) = wc.abs_for_read(path) else {
            return content.is_none();
        };
        match (fs::symlink_metadata(&abs), content) {
            (Err(e), None) => e.kind() == std::io::ErrorKind::NotFound,
            (Ok(md), Some((h, kind))) if !md.is_dir() => scan_file(&abs, &md, None)
                .is_ok_and(|now| now.content == *h && same_kind(now.kind, *kind)),
            _ => false,
        }
    }
}

/// Where case is ignored, the paths a command writes that open a file the
/// same command removes under another spelling (a rename that changes
/// only case, perhaps of a directory): each with the path removed. Such a
/// path holds that file until the removal, so the checks before the first
/// write look at the removed path's own expectation instead; the check
/// just before the write still looks at the path itself.
///
/// Only paths not tracked under their own spelling, and only when the
/// folders on disk spell the removed path and not the written one: a
/// folder that keeps case inside a root that ignores it can hold both as
/// separate files. A folder that cannot be listed keeps the checks.
pub(crate) fn case_renames<'a>(
    root: &Path,
    writes: impl IntoIterator<Item = &'a str>,
    removes: impl IntoIterator<Item = &'a str>,
) -> HashMap<&'a str, &'a str> {
    let removes: Vec<&str> = removes.into_iter().collect();
    if removes.is_empty() || !status::folds_case(root) {
        return HashMap::new();
    }
    pair_spellings(writes, removes, &mut Listings::new(root))
}

/// Where case is ignored, the stale paths whose file on disk is a path of
/// the target under another spelling, each with that path: a checkout
/// killed after it wrote `read.txt` and before it saved the state still
/// records `Read.txt`, which now opens `read.txt`. Such a path is only
/// dropped from the record: checking it would find the target's content,
/// and removing it would delete the target's file. Decided by the target's
/// files, which may be recorded already; a folded name two target or two
/// stale paths share, or a folder that cannot be listed, keeps the checks.
fn respelled(
    root: &Path,
    stale: &[String],
    target: &BTreeMap<String, FileInfo>,
    records: &BTreeMap<String, FileState>,
    resuming: bool,
) -> HashMap<String, String> {
    if stale.is_empty() || !status::folds_case(root) {
        return HashMap::new();
    }
    pair_respelled(stale, target, records, resuming, &mut Listings::new(root))
}

/// [`respelled`] after its check of the file system. A stale path pairs
/// with the target's path of its folded name when the folders spell the
/// target's path and not the stale one. While resuming, also when its own
/// folder kept the old spelling (an untracked file left in it, so the new
/// file was written there): then only if the file holds exactly what the
/// target's path should, and not what the stale path recorded, which only
/// the killed run's write explains.
fn pair_respelled(
    stale: &[String],
    target: &BTreeMap<String, FileInfo>,
    records: &BTreeMap<String, FileState>,
    resuming: bool,
    listings: &mut Listings,
) -> HashMap<String, String> {
    let targets = unique_folded(target.keys());
    let root = listings.root.clone();
    let mut out = HashMap::new();
    for (folded, q) in unique_folded(stale.iter()) {
        let (Some(q), Some(Some(p))) = (q, targets.get(&folded)) else {
            continue;
        };
        if *p == q {
            continue;
        }
        let holds_target = || {
            let (want, rec) = (&target[*p], records.get(q));
            let abs = root.join(q);
            let found = fs::symlink_metadata(&abs)
                .ok()
                .filter(|md| !md.is_dir())
                .and_then(|md| scan_file(&abs, &md, None).ok());
            found.is_some_and(|f| f.content == want.content && same_kind(f.kind, want.kind))
                && rec.is_some_and(|r| r.content != want.content)
        };
        if listings.spelled(p, q) || (resuming && holds_target()) {
            out.insert(q.to_string(), p.to_string());
        }
    }
    out
}

/// [`case_renames`] after its checks of the file system: each path of
/// `writes` paired with the one of `removes` it stands for, if any.
fn pair_spellings<'a>(
    writes: impl IntoIterator<Item = &'a str>,
    removes: Vec<&'a str>,
    listings: &mut Listings,
) -> HashMap<&'a str, &'a str> {
    // Two removed paths of one folded name: which one a path opens is not
    // known, so neither stands in for it.
    let mut by_folded: HashMap<String, Option<&str>> = HashMap::new();
    for q in removes {
        by_folded
            .entry(q.to_lowercase())
            .and_modify(|v| *v = None)
            .or_insert(Some(q));
    }
    let mut out = HashMap::new();
    for p in writes {
        if let Some(Some(q)) = by_folded.get(&p.to_lowercase()) {
            if *q != p && listings.spelled(q, p) {
                out.insert(p, *q);
            }
        }
    }
    out
}

/// The paths a command removes before it writes, which a file or folder
/// in the way may stand for. Where the disk folds case
/// ([`status::folds_case`]), a path also stands for one of them spelled
/// otherwise when the folders hold only one of the two spellings
/// ([`Listings::spelled`], either way round): the tracked file `Foo` a
/// checkout removes is what `foo/bar` finds as its parent. A disk that
/// tells case apart compares exactly, as `Foo` and `foo` are two files
/// there.
pub(crate) struct Going<'a> {
    set: &'a HashSet<&'a str>,
    /// Each folded name with its one path of the set (`None`: two share
    /// it, so neither stands for it), and the folders listed so far.
    folded: Option<(HashMap<String, Option<&'a str>>, Listings)>,
}

impl<'a> Going<'a> {
    pub(crate) fn new(root: &Path, set: &'a HashSet<&'a str>) -> Going<'a> {
        Going::folding(root, set, !set.is_empty() && status::folds_case(root))
    }

    fn folding(root: &Path, set: &'a HashSet<&'a str>, folds: bool) -> Going<'a> {
        let folded = folds.then(|| {
            let mut by_folded: HashMap<String, Option<&str>> = HashMap::new();
            for g in set {
                by_folded
                    .entry(g.to_lowercase())
                    .and_modify(|v| *v = None)
                    .or_insert(Some(g));
            }
            (by_folded, Listings::new(root))
        });
        Going { set, folded }
    }

    /// Whether `p` goes: a path of the set, or the same file on disk as one.
    pub(crate) fn holds(&mut self, p: &str) -> bool {
        if self.set.contains(p) {
            return true;
        }
        let Some((by_folded, listings)) = &mut self.folded else {
            return false;
        };
        match by_folded.get(&p.to_lowercase()) {
            Some(Some(g)) => listings.spelled(g, p) || listings.spelled(p, g),
            _ => false,
        }
    }

    /// Whether a path of the set lies below the folder `p`, folding case
    /// where the disk does.
    pub(crate) fn has_below(&self, p: &str) -> bool {
        let below = format!("{p}/");
        if self.set.iter().any(|g| g.starts_with(&below)) {
            return true;
        }
        let below = below.to_lowercase();
        self.folded.is_some()
            && self
                .set
                .iter()
                .any(|g| g.to_lowercase().starts_with(&below))
    }
}

/// The names in each folder of a working copy, each folder listed once:
/// a rename of many files in one folder lists it once, not once a file.
struct Listings {
    root: std::path::PathBuf,
    /// `None`: the folder could not be listed.
    dirs: HashMap<std::path::PathBuf, Option<HashSet<std::ffi::OsString>>>,
    /// How many folders were listed, for tests.
    read: usize,
}

impl Listings {
    fn new(root: &Path) -> Listings {
        Listings {
            root: root.to_path_buf(),
            dirs: HashMap::new(),
            read: 0,
        }
    }

    fn names(&mut self, dir: &Path) -> Option<&HashSet<std::ffi::OsString>> {
        if !self.dirs.contains_key(dir) {
            self.read += 1;
            let names = fs::read_dir(dir)
                .and_then(|rd| rd.map(|e| e.map(|e| e.file_name())).collect())
                .ok();
            self.dirs.insert(dir.to_path_buf(), names);
        }
        self.dirs.get(dir).and_then(Option::as_ref)
    }

    /// Whether, in each folder where `q` and `p` differ, the folder holds
    /// an entry spelled as `q` and none spelled as `p`.
    fn spelled(&mut self, q: &str, p: &str) -> bool {
        let (qs, ps): (Vec<&str>, Vec<&str>) = (q.split('/').collect(), p.split('/').collect());
        if qs.len() != ps.len() {
            return false;
        }
        let mut dir = self.root.clone();
        for (a, b) in qs.iter().zip(&ps) {
            if a != b {
                let Some(names) = self.names(&dir) else {
                    return false;
                };
                if !names.contains(std::ffi::OsStr::new(a))
                    || names.contains(std::ffi::OsStr::new(b))
                {
                    return false;
                }
            }
            dir.push(a);
        }
        true
    }
}

/// Whether a file found on disk as `found` still has kind `left`.
pub(crate) fn same_kind(found: FileKind, left: FileKind) -> bool {
    same_kind_where(found, left, cfg!(unix))
}

/// [`same_kind`] on a system that keeps file kinds or not. One that does
/// not (Windows) keeps no exec bit and writes a link as a plain file
/// holding its target, so a plain file found there matches any kind.
pub(crate) fn same_kind_where(found: FileKind, left: FileKind, keeps_kinds: bool) -> bool {
    found == left || (!keeps_kinds && found != FileKind::Symlink)
}

/// A test-only pause point before each file a checkout writes, so a test
/// can change the working copy between the checks and the writes.
#[doc(hidden)]
pub mod test_hook {
    use std::cell::RefCell;

    type Hook = Box<dyn FnMut(&str)>;

    thread_local! {
        static BEFORE_WRITE: RefCell<Option<Hook>> = const { RefCell::new(None) };
    }

    /// Call `f` with each path, on this thread, just before the checks a
    /// checkout makes before writing it; until the guard is dropped.
    pub fn set(f: impl FnMut(&str) + 'static) -> Guard {
        BEFORE_WRITE.with(|h| *h.borrow_mut() = Some(Box::new(f)));
        Guard(())
    }

    pub struct Guard(());

    impl Drop for Guard {
        fn drop(&mut self) {
            BEFORE_WRITE.with(|h| *h.borrow_mut() = None);
        }
    }

    /// For the tests, in debug builds only: wait for a line on stdin at
    /// `point` when `LEEP_DEBUG_WAIT_AT` names it.
    pub(crate) fn wait_at(point: &str) {
        if cfg!(debug_assertions)
            && std::env::var("LEEP_DEBUG_WAIT_AT").ok().as_deref() == Some(point)
        {
            eprintln!("leep: waiting at {point}");
            let mut line = String::new();
            let _ = std::io::stdin().read_line(&mut line);
        }
    }

    /// For the tests, in debug builds only: end the process at once, as a
    /// kill would, at `point` when `LEEP_DEBUG_ABORT_AT` names it.
    pub(crate) fn abort_at(point: &str) {
        if cfg!(debug_assertions)
            && std::env::var("LEEP_DEBUG_ABORT_AT").ok().as_deref() == Some(point)
        {
            std::process::abort();
        }
    }

    pub(crate) fn before_write(path: &str) {
        // For the crash tests, in debug builds only: wait to be killed
        // just before `LEEP_DEBUG_PAUSE_BEFORE_WRITE` is written.
        if cfg!(debug_assertions)
            && std::env::var("LEEP_DEBUG_PAUSE_BEFORE_WRITE")
                .ok()
                .as_deref()
                == Some(path)
        {
            eprintln!("leep: paused before writing {path}");
            loop {
                std::thread::sleep(std::time::Duration::from_secs(3600));
            }
        }
        // And to wait for a line on stdin there, so a test can edit the
        // file between the last look and the write.
        if cfg!(debug_assertions)
            && std::env::var("LEEP_DEBUG_WAIT_BEFORE_WRITE")
                .ok()
                .as_deref()
                == Some(path)
        {
            eprintln!("leep: waiting before writing {path}");
            let mut line = String::new();
            let _ = std::io::stdin().read_line(&mut line);
        }
        BEFORE_WRITE.with(|h| {
            if let Some(f) = h.borrow_mut().as_mut() {
                f(path)
            }
        });
    }
}

/// Groups of repository paths that differ only in case, which a file system
/// ignoring case stores as one file, each group and the list sorted.
pub(crate) fn case_collisions<'a>(paths: impl Iterator<Item = &'a str>) -> Vec<Vec<&'a str>> {
    let mut by_folded: BTreeMap<String, Vec<&'a str>> = BTreeMap::new();
    for p in paths {
        by_folded.entry(p.to_lowercase()).or_default().push(p);
    }
    let mut groups: Vec<Vec<&str>> = by_folded
        .into_values()
        .filter(|g| g.len() > 1)
        .map(|mut g| {
            g.sort_unstable();
            g
        })
        .collect();
    groups.sort_unstable();
    groups
}

/// A checkout downloading or writing more files than this shows its
/// progress.
const PROGRESS_MIN_FILES: usize = 200;

/// One `VERB N/M files` line on stderr (`downloading`, then `checking
/// out`), redrawn in place, for more than `PROGRESS_MIN_FILES` files when
/// stderr is a terminal (as `term` decides for stdout); otherwise silent, so
/// scripts and `--json` output stay clean. The line is cleared when
/// dropped, on success or error alike.
struct Progress {
    verb: &'static str,
    total: usize,
    step: usize,
    on: bool,
    done: AtomicUsize,
}

impl Progress {
    fn new(verb: &'static str, total: usize, stderr_is_tty: bool) -> Self {
        Self {
            verb,
            total,
            step: (total / 100).max(1),
            on: stderr_is_tty && total > PROGRESS_MIN_FILES,
            done: AtomicUsize::new(0),
        }
    }

    /// The redraw for `done` files, at most about a hundred per checkout.
    fn line(&self, done: usize) -> Option<String> {
        (self.on && (done.is_multiple_of(self.step) || done == self.total))
            .then(|| format!("\r\x1b[K{} {done}/{} files", self.verb, self.total))
    }

    fn tick(&self, done: usize) {
        if let Some(l) = self.line(done) {
            eprint!("{l}");
        }
    }

    /// One more file done, from any thread: the batch prefetch and the
    /// parallel per-blob downloads both count here.
    fn bump(&self) {
        self.tick(self.done.fetch_add(1, Ordering::Relaxed) + 1);
    }
}

impl Drop for Progress {
    fn drop(&mut self) {
        if self.on {
            eprint!("\r\x1b[K");
        }
    }
}

/// Blob downloads in flight at once, unless `LEEP_DOWNLOAD_JOBS` says
/// otherwise. Each download is one small request, so a sequential checkout
/// of many files waits on round trips, not bandwidth. 32 stays at or under a
/// typical per-token concurrency cap; see "Checkout from a remote sandbox" in
/// docs/PERFORMANCE.md.
pub(crate) const DOWNLOAD_JOBS: usize = 32;

/// Tries per blob before a server error that is not an outage
/// ([`CliError::is_outage`]) fails the checkout: a 500 is likely the blob's own,
/// and one among thousands should not throw away the rest.
const DOWNLOAD_ATTEMPTS: u32 = 4;
/// Pause before the first retry of a blob; it doubles for each later one.
const DOWNLOAD_BACKOFF: Duration = Duration::from_millis(500);
/// Longest pause between tries before jitter, so a download comes back
/// within seconds of the server.
const MAX_DOWNLOAD_BACKOFF: Duration = Duration::from_secs(4);
/// Longest `Retry-After` waited for. A server that asks for more wants
/// the caller gone for a while, so the download fails with that advice
/// instead of coming back early.
const MAX_RETRY_AFTER: Duration = Duration::from_secs(10);
/// How long downloads wait out a server that does not answer (no
/// connection, a timeout or stall, a 502, 503 or 504) before the command
/// gives up. Bytes coming in for any download start it again, so a restart
/// or a failover is ridden out, and a server that stays down is reported,
/// not left to hang: a frozen one in about two minutes (a minute for the
/// first try to fail, then this), three when a batch waited first.
const OUTAGE_LIMIT: Duration = Duration::from_secs(60);
/// How often a pause between tries checks whether the checkout has
/// already failed.
const NAP_SLICE: Duration = Duration::from_millis(50);

/// A debug build's override of a limit, in milliseconds, for tests that
/// must not wait seconds; a release build reads no such variable.
fn debug_ms(name: &str) -> Option<Duration> {
    cfg!(debug_assertions)
        .then(|| std::env::var(name).ok())
        .flatten()
        .and_then(|v| v.parse::<u64>().ok())
        .map(Duration::from_millis)
}

/// The one clock all the downloads of a command share for an outage: it
/// starts at the first failure that says the server is not answering and
/// stops when bytes come for any download. Past [`OUTAGE_LIMIT`] the
/// downloads give up.
pub(crate) struct Outage {
    /// When the clock started, and when the line on stderr was last said.
    clock: std::sync::Mutex<(Option<Instant>, Option<Instant>)>,
    limit: Duration,
    gave_up: std::sync::atomic::AtomicBool,
    /// How many times the line was said, for tests.
    said: AtomicUsize,
}

impl Outage {
    pub(crate) fn new() -> Self {
        Self {
            clock: std::sync::Mutex::new((None, None)),
            limit: debug_ms("LEEP_DEBUG_OUTAGE_MS").unwrap_or(OUTAGE_LIMIT),
            gave_up: Default::default(),
            said: AtomicUsize::new(0),
        }
    }

    fn ok(&self) {
        self.clock.lock().unwrap_or_else(|e| e.into_inner()).0 = None;
    }

    /// Note a failure that is an outage; `false` once the outage has
    /// lasted past the limit. A failure that starts the clock says so on
    /// stderr, whether or not it is a terminal (a command that waits a
    /// minute should say why), but at most once per limit: with one
    /// download streaming and the others failing, the clock starts again
    /// and again.
    fn failed(&self, e: &CliError) -> bool {
        let mut clock = self.clock.lock().unwrap_or_else(|e| e.into_inner());
        let (since, said) = &mut *clock;
        match *since {
            None => {
                let now = Instant::now();
                *since = Some(now);
                if said.is_none_or(|t| now.duration_since(t) >= self.limit) {
                    *said = Some(now);
                    self.said.fetch_add(1, Ordering::Relaxed);
                    eprintln!(
                        "the server is not answering ({}); downloads wait up to {} for it",
                        e.message(),
                        seconds(self.limit)
                    );
                }
                true
            }
            Some(t) if t.elapsed() < self.limit => true,
            Some(_) => {
                self.gave_up.store(true, Ordering::Relaxed);
                false
            }
        }
    }

    fn gave_up(&self) -> bool {
        self.gave_up.load(Ordering::Relaxed)
    }
}

/// Download every blob of `blobs` the cache lacks before anything is
/// written: in batches where the server can (ADR 0111), the rest one by one
/// in parallel, with the progress line a checkout shows. A failure leaves
/// the working copy untouched.
pub(crate) fn download(r: &Remote, blobs: impl IntoIterator<Item = (Hash, u64)>) -> Result<()> {
    let mut seen = HashSet::new();
    let missing: Vec<(Hash, u64)> = blobs
        .into_iter()
        .filter(|(h, _)| seen.insert(*h) && !r.cache.has(h))
        .collect();
    if missing.is_empty() {
        return Ok(());
    }
    let downloads = Progress::new(
        "downloading",
        missing.len(),
        std::io::stderr().is_terminal(),
    );
    r.cache
        .prefetch(r.client, missing.iter().copied(), &|| downloads.bump());
    fetch_into(r.cache, r.client, missing, &|| downloads.bump())
}

/// Bring every blob of `blobs` (hash and size) into the cache, verified,
/// downloading the missing ones up to `LEEP_DOWNLOAD_JOBS` at a time and
/// calling `downloaded` after each one it stores. A
/// download that fails transiently is tried again ([`fetch_retrying`]);
/// any other failure, or the last try's, fails the call, no new download
/// starts after it, and downloads waiting to try again give up. The error
/// is the earliest blob's among those that failed on their own, not one
/// cut short by another's failure.
pub(crate) fn fetch_all(
    ctx: &Ctx,
    blobs: impl IntoIterator<Item = (Hash, u64)>,
    downloaded: &(dyn Fn() + Sync),
) -> Result<()> {
    fetch_into(&ctx.cache, &ctx.client, blobs, downloaded)
}

/// [`fetch_all`] for a command that may run outside a working copy.
pub(crate) fn fetch_into(
    cache: &Cache,
    client: &Client,
    blobs: impl IntoIterator<Item = (Hash, u64)>,
    downloaded: &(dyn Fn() + Sync),
) -> Result<()> {
    let mut seen = HashSet::new();
    let all: Vec<Hash> = blobs
        .into_iter()
        .map(|(h, _)| h)
        .filter(|h| seen.insert(*h))
        .collect();
    let unique: Vec<Hash> = all.iter().copied().filter(|h| !cache.has(h)).collect();
    let jobs = jobs_from_env("LEEP_DOWNLOAD_JOBS", DOWNLOAD_JOBS);
    let outage = Outage::new();
    let r = for_each_parallel_stoppable(&unique, jobs, |h, stop| {
        let stopped = || stop.load(Ordering::Relaxed);
        let r = fetch_retrying(
            h,
            &outage,
            &stopped,
            |heard| cache.download(client, h, heard),
            |d| nap(d, &stopped),
        );
        if r.is_ok() {
            downloaded();
        }
        match r {
            // Another blob failed and set the flag; its error is the one
            // to report, not this blob's last transient one.
            Err(_) if stopped() => Ok(()),
            r => r,
        }
    });
    r.map_err(|e| match outage.gave_up() {
        true => {
            let kept = all.iter().filter(|h| cache.has(h)).count();
            e.with_hint(format!(
                "the server did not answer for {}; run the same command again once it \
                 answers: {kept} of the {} files to download are in the cache and are not \
                 downloaded again",
                seconds(outage.limit),
                all.len()
            ))
        }
        false => e,
    })
}

/// The content of the file at `path` (blob `h`): from the cache, or
/// downloaded with the tries, outage clock and error of a checkout
/// ([`fetch_all`]), naming the file when it cannot be. For the commands
/// that read a file at a time (restore, resolve, restack and the
/// fallbacks of a checkout), which write nothing when it fails.
pub(crate) fn fetch_file(ctx: &Ctx, path: &str, h: &Hash) -> Result<Vec<u8>> {
    if let Some(d) = ctx.cache.get(h) {
        return Ok(d);
    }
    name_failed_file(fetch_all(ctx, [(*h, 0)], &|| {}), [(path, *h)])?;
    ctx.cache.fetch(&ctx.client, h)
}

/// Run `fetch` until it succeeds, sleeping [`backoff`] between tries,
/// while it fails [`transient`]ly: through an outage ([`CliError::is_outage`])
/// until the shared clock runs out, otherwise up to [`DOWNLOAD_ATTEMPTS`]
/// tries; and no more once `stopped` (the checkout has failed anyway). A
/// blob is content-addressed and only read, so asking again cannot do
/// anything twice; nothing is written to the working copy until every
/// blob is in.
fn fetch_retrying(
    h: &Hash,
    outage: &Outage,
    stopped: &impl Fn() -> bool,
    mut fetch: impl FnMut(&dyn Fn()) -> Result<()>,
    mut sleep: impl FnMut(Duration),
) -> Result<()> {
    let mut attempt = 1;
    let mut pauses = 1;
    // Whether every try of this blob was answered 500 by leep-server itself
    // (not a gateway): the server failing on this one object, which trying
    // again will not mend.
    let mut every_500 = true;
    loop {
        // Bytes of the blob coming in: the server answers, so the outage
        // clock stops, for every download.
        let came = std::cell::Cell::new(false);
        let heard = || {
            came.set(true);
            outage.ok();
        };
        let e = match fetch(&heard) {
            Ok(()) => {
                outage.ok();
                return Ok(());
            }
            Err(e) => e,
        };
        // A failure that is the blob's own (a 404, content that does not
        // match its hash) is marked where it is found, in `Cache::download`;
        // a refused token, a full cache disk and the like are not the blob's.
        if stopped() || !transient(&e) {
            return Err(e);
        }
        every_500 &= e.http_status() == Some(500) && e.from_leep();
        // A try that got some of the blob and then failed is the blob's
        // own failure, counted in its tries: a server that always sends a
        // little and then stalls must not keep the command going for ever.
        let down = e.is_outage() && !came.get();
        let more = match down {
            true => outage.failed(&e),
            false => attempt < DOWNLOAD_ATTEMPTS,
        };
        let Some(wait) = backoff(pauses, e.retry_after_ms()).filter(|_| more) else {
            return Err(match down {
                true => e,
                // The blob's own failure: say which blob.
                false => {
                    let e = e
                        .map_message(|m| format!("{m} (downloading blob {h})"))
                        .with_failed_blob(h);
                    match every_500 {
                        true => {
                            let hint = damaged_hint(e.request_id());
                            e.with_hint(hint)
                        }
                        false => e,
                    }
                }
            });
        };
        if !down {
            eprintln!(
                "download of blob {} failed ({}); trying again in {:.1}s ({} of {})",
                &h.to_hex()[..12],
                e.message(),
                wait.as_secs_f64(),
                attempt + 1,
                DOWNLOAD_ATTEMPTS
            );
        }
        sleep(wait);
        if stopped() {
            return Err(e);
        }
        attempt += u32::from(!down);
        pauses += 1;
    }
}

/// The hint for a blob the server failed on at every try: running the
/// command again will not help, the server's operator can find the damage.
fn damaged_hint(request_id: Option<&str>) -> String {
    let id = request_id.map_or(String::new(), |id| format!(" (request id {id})"));
    format!(
        "the server failed on this blob at every try, as it does when the object it stores \
         is damaged; its operator can find damaged objects with `leep-server verify \
         --rehash`, and its log has the details{id}"
    )
}

/// `r` with the file named whose content could not be downloaded: the
/// first of `files` with that content, and how many more share it.
pub(crate) fn name_failed_file<'a>(
    r: Result<()>,
    files: impl IntoIterator<Item = (&'a str, Hash)>,
) -> Result<()> {
    r.map_err(|e| {
        let Some(h) = e.failed_blob() else {
            return e;
        };
        let mut paths = files.into_iter().filter(|(_, c)| *c == h).map(|(p, _)| p);
        match paths.next() {
            Some(first) => e.with_failed_path(first, paths.count()),
            None => e,
        }
    })
}

/// A failure another try may not repeat: no answer, a timeout (including
/// a stalled download) or a 5xx. Never a 4xx (a missing
/// blob or a refused token stays so), never bad content, which
/// [`CliError::retryable`] marks as final, and never a 429 or a 503 with
/// `Leep-Refused`: `Client::send` has already retried those after the
/// server's `Retry-After`, and trying them again here would multiply the
/// tries against a server that is shedding load, by every download at once.
fn transient(e: &CliError) -> bool {
    e.is_retryable()
        && e.refused().is_none()
        && matches!(
            e.kind(),
            ErrorKind::Unreachable | ErrorKind::Timeout | ErrorKind::Server
        )
}

/// The pause after the `pause`th failure: [`DOWNLOAD_BACKOFF`] doubled
/// per pause and capped at [`MAX_DOWNLOAD_BACKOFF`], or the server's
/// `Retry-After` if that is longer, plus up to half again at random so
/// parallel downloads that failed together do not all come back together.
/// Never shorter than the server asked; `None` when it asked for more than
/// [`MAX_RETRY_AFTER`].
fn backoff(pause: u32, retry_after_ms: Option<u64>) -> Option<Duration> {
    let first = debug_ms("LEEP_DEBUG_DOWNLOAD_BACKOFF_MS").unwrap_or(DOWNLOAD_BACKOFF);
    let doubled = first
        .saturating_mul(1 << (pause - 1).min(16))
        .min(MAX_DOWNLOAD_BACKOFF);
    match retry_after_ms.map(Duration::from_millis) {
        Some(asked) if asked > MAX_RETRY_AFTER => None,
        Some(asked) => Some(jittered(asked.max(doubled))),
        None => Some(jittered(doubled)),
    }
}

/// Sleep for `d`, waking early once `stopped`.
fn nap(d: Duration, stopped: &impl Fn() -> bool) {
    let until = Instant::now() + d;
    while !stopped() {
        let left = until.saturating_duration_since(Instant::now());
        if left.is_zero() {
            return;
        }
        std::thread::sleep(left.min(NAP_SLICE));
    }
}

/// A folder where `target` has the file `path` is in the way of `--force`
/// too: it goes only once the files this checkout removes (`going`) empty
/// it, and is never deleted with anything else it holds. Refuses before the
/// first write when it holds more; `true` when it is a folder this checkout
/// empties, `false` when `abs` is no folder.
fn folder_in_the_way(
    abs: &Path,
    path: &str,
    going: &mut Going,
    target: ChangesetId,
    resuming: bool,
) -> Result<bool> {
    let Some(left) = left_in_folder(abs, path, going)? else {
        return Ok(false);
    };
    if left.is_empty() {
        return Ok(true);
    }
    let path = crate::fmt::one_line(path);
    let held = format!(
        "{path} is a folder here, where {} has a file, and it holds files this checkout does \
         not remove: {}",
        short(target),
        left.join(", ")
    );
    let move_them = format!("move them out of {path}, then run the command again");
    Err(if resuming {
        // Commit and stash refuse while it is part way: the way out is the
        // one for a checkout stopped.
        CliError::user(format!(
            "{held}; nothing more was written, and the checkout of {} is still part way",
            short(target)
        ))
        .with_hint(format!("{move_them}; {}", part_way_hint(target, None)))
    } else {
        CliError::user(format!("{held}; nothing was written")).with_hint(move_them)
    })
}

/// A file or link where `target` needs a folder above `path` is in the way
/// of `--force` too: only a tracked one this checkout removes (`going`) may
/// stand there, as it goes before the first write. Anything else, an
/// ignored file say, is never removed: refuses before the first write,
/// naming it. A link is not followed. `folders` holds the parents already
/// found to be folders, so a checkout looks at each one once.
fn file_in_the_way<'a>(
    root: &Path,
    path: &'a str,
    going: &mut Going,
    folders: &mut HashSet<&'a str>,
    target: ChangesetId,
    resuming: bool,
) -> Result<()> {
    let mut at = 0;
    while let Some(i) = path[at..].find('/') {
        let q = &path[..at + i];
        at += i + 1;
        if folders.contains(q) {
            continue;
        }
        let md = match fs::symlink_metadata(root.join(q)) {
            Ok(md) if md.is_dir() => {
                folders.insert(q);
                continue;
            }
            Ok(md) => md,
            // Nothing there: the write makes the folders from here down.
            Err(e) if status::is_absent(&e) => return Ok(()),
            Err(e) => return Err(crate::commands::restore::looking_at(q, e)),
        };
        if going.holds(q) {
            return Ok(());
        }
        let what = if md.file_type().is_symlink() {
            "a symbolic link"
        } else {
            "a file"
        };
        let q = crate::fmt::one_line(q);
        let held = format!(
            "{q} is {what} here, where {} needs a folder for {}, and this checkout does not \
             remove it",
            short(target),
            crate::fmt::one_line(path)
        );
        let move_it = format!("move {q} away, then run the command again");
        return Err(if resuming {
            CliError::user(format!(
                "{held}; nothing more was written, and the checkout of {} is still part way",
                short(target)
            ))
            .with_hint(format!("{move_it}; {}", part_way_hint(target, None)))
        } else {
            CliError::user(format!("{held}; nothing was written")).with_hint(move_it)
        });
    }
    Ok(())
}

/// Remove the folder `abs` (the working copy's `path`) and the empty
/// folders below it, deepest first,
/// with `remove_dir` only: a link is not followed, a file is not removed,
/// and anything but an empty folder (a file, a link, a mount point) stops
/// it with an error.
pub(crate) fn remove_empty_folders(abs: &Path, path: &str) -> std::io::Result<()> {
    // Each folder after the one holding it: removed in reverse order.
    let mut folders = vec![abs.to_path_buf()];
    let mut i = 0;
    while i < folders.len() {
        for e in fs::read_dir(&folders[i])? {
            let e = e?;
            if !e.file_type()?.is_dir() {
                let below = e.path();
                let below = below.strip_prefix(abs).unwrap_or(&below);
                let shown: Vec<String> = below
                    .components()
                    .map(|c| crate::fmt::os_name(c.as_os_str()))
                    .collect();
                return Err(std::io::Error::other(format!(
                    "it holds {}/{}",
                    crate::fmt::one_line(path),
                    shown.join("/")
                )));
            }
            folders.push(e.path());
        }
        i += 1;
    }
    for f in folders.iter().rev() {
        fs::remove_dir(f)?;
        crate::changes::changed();
    }
    Ok(())
}

/// How many of the files left in a folder in the way a refusal names.
const LEFT_NAMED: usize = 5;

/// When `abs` (the working copy's `path`) is a folder, what in it this
/// checkout leaves there: every file but the tracked ones in `going`, and
/// every empty folder but those removing a file of `going` prunes, escaped
/// as printed, at most [`LEFT_NAMED`] and then "more". `None` when it is no
/// folder; an empty list when the checkout empties and removes it.
fn left_in_folder(abs: &Path, path: &str, going: &mut Going) -> Result<Option<Vec<String>>> {
    match fs::symlink_metadata(abs) {
        Ok(md) if md.is_dir() => {}
        _ => return Ok(None),
    }
    let mut left = Vec::new();
    // Each folder to read, its path when that is UTF-8 (only those can be
    // tracked), and its path as printed.
    let mut todo = vec![(
        abs.to_path_buf(),
        Some(path.to_string()),
        crate::fmt::one_line(path),
    )];
    while let Some((dir, key, shown)) = todo.pop() {
        let mut empty = true;
        for e in fs::read_dir(&dir)? {
            let e = e?;
            empty = false;
            let name = e.file_name();
            let key = match (&key, name.to_str()) {
                (Some(k), Some(n)) => Some(format!("{k}/{n}")),
                _ => None,
            };
            let shown = format!("{shown}/{}", crate::fmt::os_name(&name));
            if e.file_type()?.is_dir() {
                todo.push((e.path(), key, shown));
            } else if !key.as_deref().is_some_and(|k| going.holds(k)) {
                left.push(shown);
            }
        }
        let pruned = key.as_deref().is_some_and(|k| going.has_below(k));
        if empty && dir != abs && !pruned {
            left.push(format!("{shown}/"));
        }
        if left.len() > LEFT_NAMED {
            left.truncate(LEFT_NAMED);
            left.push("more".into());
            break;
        }
    }
    if let Some(last) = left.pop() {
        if left.is_empty() || last != "more" {
            left.push(last);
        } else {
            let n = left.len();
            left[n - 1] = format!("{} and more", left[n - 1]);
        }
    }
    Ok(Some(left))
}

/// The paths of `todo` where a file found is not an untracked file of its
/// own: tracked ones, ones status saw, and, where case folds (`folds`), a
/// new spelling of a tracked file, which the look there finds. That is
/// either a file this run removes under its old spelling while the folder
/// still spells it so ([`case_renames`]), or one a cut-off run already
/// wrote under the new one (`respelled_as`). Where both spellings are in
/// the folder, as on a file system that keeps case, the file is its own.
fn not_untracked<'a>(
    wc: &crate::state::WorkCopy,
    seen_dirty: &BTreeMap<String, Option<(Hash, FileKind)>>,
    stale: &'a [String],
    todo: &[(&'a String, &FileInfo)],
    respelled_as: &HashSet<&str>,
    folds: bool,
) -> HashSet<&'a str> {
    let untracked = || {
        todo.iter()
            .map(|(p, _)| p.as_str())
            .filter(|p| !wc.state.files.contains_key(*p))
    };
    let mut out: HashSet<&str> = match folds {
        true => pair_spellings(
            untracked(),
            stale.iter().map(String::as_str).collect(),
            &mut Listings::new(&wc.root),
        )
        .into_keys()
        .collect(),
        false => HashSet::new(),
    };
    out.extend(todo.iter().map(|(p, _)| p.as_str()).filter(|p| {
        wc.state.files.contains_key(*p) || seen_dirty.contains_key(*p) || respelled_as.contains(p)
    }));
    out
}

/// What a forced run throws away: a path status saw changed that it writes
/// over with other content or removes, and a file status does not see (an
/// ignored one) where it writes a file the working copy did not track. A
/// new file the target lacks is left alone, so it is not listed.
fn discarded_by(
    wc: &crate::state::WorkCopy,
    seen_dirty: &BTreeMap<String, Option<(Hash, FileKind)>>,
    listing: &BTreeMap<String, FileInfo>,
    stale: &[String],
    todo: &[(&String, &FileInfo)],
    respelled_as: &HashSet<&str>,
    folds: bool,
) -> Vec<String> {
    let mut out: Vec<String> = Vec::new();
    for (path, now) in seen_dirty {
        let Some(now) = now else { continue };
        let lost = match listing.get(path) {
            Some(info) => info.content != now.0 || !same_kind(now.1, info.kind),
            None => stale.contains(path),
        };
        if lost {
            out.push(path.clone());
        }
    }
    // A new spelling of a tracked file: where case folds, the look there
    // finds that file, whose edit, if any, is named under its old spelling
    // above.
    let skip = not_untracked(wc, seen_dirty, stale, todo, respelled_as, folds);
    for (path, info) in todo {
        if skip.contains(path.as_str()) {
            continue;
        }
        let Some(abs) = wc.abs_for_read(path) else {
            continue;
        };
        // A folder there is handled by the checks for folders in the way.
        // The kind too, as the checkout compares it: an executable bit or a
        // link the write replaces is lost as well.
        let differs = match fs::symlink_metadata(&abs) {
            // Never read a FIFO or a device: the read could block.
            Ok(md) if md.is_file() || md.file_type().is_symlink() => scan_file(&abs, &md, None)
                .map_or(true, |s| {
                    s.content != info.content || !same_kind(s.kind, info.kind)
                }),
            Ok(md) => !md.is_dir(),
            Err(_) => false,
        };
        if differs {
            out.push((*path).clone());
        }
    }
    out.sort();
    out.dedup();
    out
}

pub(crate) fn check_not_in_the_way(abs: &Path, path: &str, content: &Hash) -> Result<()> {
    let md = match fs::symlink_metadata(abs) {
        Ok(md) => md,
        Err(e) if status::is_absent(&e) => return Ok(()),
        Err(e) => return Err(crate::commands::restore::looking_at(path, e)),
    };
    if md.is_file() && Hash::of_blob(&fs::read(abs)?) == *content {
        return Ok(());
    }
    Err(
        CliError::user(format!("{IN_THE_WAY_PREFIX}{path}{IN_THE_WAY_SUFFIX}"))
            .with_hint("move it out of the way, or commit it, then run the command again"),
    )
}

const IN_THE_WAY_PREFIX: &str = "untracked file ";
const IN_THE_WAY_SUFFIX: &str = " would be overwritten";

/// For a command that has `--force` (`checkout`, `reset --hard`): an
/// untracked file in the way, or files edited while it downloaded, say
/// that flag throws them away, for good.
pub(crate) fn in_the_way_or_force(e: CliError, forced: &str) -> CliError {
    let m = e.message();
    if m.ends_with(DOWNLOADING_SUFFIX) {
        return e.with_hint(format!(
            "{DOWNLOADING_HINT}, then run the command again; `{forced}` drops them for good"
        ));
    }
    if !(m.starts_with(IN_THE_WAY_PREFIX) && m.ends_with(IN_THE_WAY_SUFFIX)) {
        return e;
    }
    e.with_hint(format!(
        "move it out of the way, or commit it, then run the command again; \
         `{forced}` overwrites it for good"
    ))
}

pub(crate) fn prune_empty_dirs(root: &Path, file: &Path) {
    // Only below the root: a path that leaves it prunes nothing.
    if !below(root, file) {
        return;
    }
    let mut dir = file.parent();
    while let Some(d) = dir {
        if d == root || fs::remove_dir(d).is_err() {
            break;
        }
        crate::changes::changed();
        dir = d.parent();
    }
}

/// `fs::create_dir_all`, noting a change when a folder was made, even if
/// a deeper one then failed.
fn make_folders(dir: &Path) -> std::io::Result<()> {
    if dir.is_dir() {
        return Ok(());
    }
    let first = dir
        .ancestors()
        .take_while(|a| fs::symlink_metadata(a).is_err())
        .last();
    let made = fs::create_dir_all(dir);
    if first.is_some_and(|f| fs::symlink_metadata(f).is_ok()) {
        crate::changes::changed();
    }
    made
}

/// The folder in `.leep` that holds files being written into the working
/// copy until they are renamed into place. The scan never looks inside
/// `.leep`, so a write cut off by a kill leaves nothing `status` lists or a
/// commit records; [`clear_tmp`] empties it.
pub fn tmp_dir(root: &Path) -> std::path::PathBuf {
    root.join(crate::state::DIR).join("tmp")
}

/// Names temp files apart within one process.
static TMP_SEQ: AtomicUsize = AtomicUsize::new(0);

/// Prefix of a record in [`tmp_dir`] naming a temp file written beside its
/// target (see [`write_file`]).
const BESIDE: &str = "beside-";

/// Write one file with the right type and mode. The bytes go to a temp file
/// in `tmp` ([`tmp_dir`]) that is renamed into place, so a crash or full
/// disk never leaves a half-written file where the user's content was, and
/// a kill leaves the temp file inside `.leep`, not among the user's files.
///
/// Where the target's folder is on another file system than `.leep` (a
/// mount inside the working copy), the rename cannot cross; the temp file
/// is then written beside the target as `.NAME.leep-tmp-PID-N`, but only
/// after a record naming it is written to `tmp`, so [`clear_tmp`] removes
/// exactly the temp files leep made and never a user's file of that shape.
pub fn write_file(tmp: &Path, abs: &Path, data: &[u8], kind: FileKind) -> Result<()> {
    write_file_with(tmp, abs, data, kind, &|a, b| fs::rename(a, b))
        .map_err(|e| e.writing(abs, WriteTo::WorkingCopy))?;
    crate::changes::changed();
    Ok(())
}

type Rename<'a> = &'a dyn Fn(&Path, &Path) -> std::io::Result<()>;

fn write_file_with(
    tmp: &Path,
    abs: &Path,
    data: &[u8],
    kind: FileKind,
    rename: Rename,
) -> Result<()> {
    if let Some(parent) = abs.parent() {
        make_folders(parent)?;
    }
    fs::create_dir_all(tmp)?;
    if fs::symlink_metadata(tmp)?.file_type().is_symlink() {
        return Err(CliError::user(format!(
            "{} is a link, and leep's temp folder is never one; nothing was written",
            tmp.display()
        )));
    }
    let n = TMP_SEQ.fetch_add(1, Ordering::Relaxed);
    let staged = tmp.join(format!("{}-{n}", std::process::id()));
    stage(&staged, data, kind)?;
    match rename(&staged, abs) {
        Ok(()) => Ok(()),
        Err(e) if e.kind() == std::io::ErrorKind::CrossesDevices => {
            let _ = fs::remove_file(&staged);
            write_beside(tmp, abs, data, kind, n, rename)
        }
        Err(e) => {
            let _ = fs::remove_file(&staged);
            Err(e.into())
        }
    }
}

/// [`write_file`] for a target on another file system than `.leep`.
fn write_beside(
    tmp: &Path,
    abs: &Path,
    data: &[u8],
    kind: FileKind,
    n: usize,
    rename: Rename,
) -> Result<()> {
    let name = abs
        .file_name()
        .map(|n| n.to_string_lossy().into_owned())
        .unwrap_or_default();
    let pid = std::process::id();
    let beside = abs.with_file_name(format!(".{name}.leep-tmp-{pid}-{n}"));
    // Recorded before the temp file exists, and removed after it is gone.
    let record = tmp.join(format!("{BESIDE}{pid}-{n}"));
    {
        use std::io::Write;
        crate::records::open_nofollow(
            &record,
            fs::OpenOptions::new().write(true).create_new(true),
        )?
        .write_all(beside.to_string_lossy().as_bytes())?;
    }
    let result = stage(&beside, data, kind).and_then(|()| {
        rename(&beside, abs).map_err(|e| {
            let _ = fs::remove_file(&beside);
            e.into()
        })
    });
    let _ = fs::remove_file(&record);
    result
}

/// Write `data` as a new file (or symlink) of `kind` at `path`, which must
/// not exist: an existing file there is never written through or removed.
/// A failed write removes what it made.
pub(crate) fn stage(path: &Path, data: &[u8], kind: FileKind) -> Result<()> {
    if kind == FileKind::Symlink {
        // Fails on an existing entry, having made nothing.
        return make_symlink(data, path);
    }
    use std::io::Write;
    let mut f = fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .open(path)?;
    // From here the file is this call's own, so a failure removes it.
    f.write_all(data)
        .map_err(Into::into)
        .and_then(|()| set_exec(path, kind == FileKind::Executable))
        .inspect_err(|_| {
            let _ = fs::remove_file(path);
        })
}

/// Remove what writes cut off by a kill left in [`tmp_dir`]: its temp
/// files, and each temp file beside a target that a record there names
/// (only those: a file of the same shape without a record is a user's).
/// Called by commands holding the working copy lock, so no other leep is
/// writing there. Failures are ignored; the next call tries again.
pub fn clear_tmp(root: &Path) {
    let tmp = tmp_dir(root);
    // Never a link: what it points at is not leep's to clear.
    if !fs::symlink_metadata(&tmp).is_ok_and(|md| md.is_dir()) {
        return;
    }
    let Ok(entries) = fs::read_dir(&tmp) else {
        return;
    };
    for e in entries.flatten() {
        let path = e.path();
        let is_record = e.file_name().to_string_lossy().starts_with(BESIDE);
        if is_record {
            if let Ok(named) = crate::records::read_plain(&path, Some(64 * 1024))
                .map(|b| String::from_utf8_lossy(&b).into_owned())
            {
                let named = Path::new(&named);
                if beside_temp_file(root, named) {
                    let _ = fs::remove_file(named);
                }
            }
        }
        let _ = fs::remove_file(&path);
    }
}

/// Whether a record's path names a temp file leep writes beside its target:
/// inside `root` by plain names only (no `..`), through real folders (a
/// folder replaced by a link since could lead out of the working copy),
/// with a temp file's name.
fn beside_temp_file(root: &Path, named: &Path) -> bool {
    use std::path::Component;
    let Ok(rel) = named.strip_prefix(root) else {
        return false;
    };
    let parts: Vec<Component> = rel.components().collect();
    if parts.is_empty() || parts.iter().any(|c| !matches!(c, Component::Normal(_))) {
        return false;
    }
    let temp_name = named
        .file_name()
        .is_some_and(|n| n.to_string_lossy().contains(".leep-tmp-"));
    let mut dir = root.to_path_buf();
    temp_name
        && parts[..parts.len() - 1].iter().all(|c| {
            dir.push(c);
            fs::symlink_metadata(&dir).is_ok_and(|md| md.is_dir())
        })
}

/// Whether `p` is `root` joined with plain names only.
fn below(root: &Path, p: &Path) -> bool {
    p.strip_prefix(root).is_ok_and(|rest| {
        rest.components()
            .all(|c| matches!(c, std::path::Component::Normal(_)))
    })
}

/// Remove a file (a missing one is fine) and any directories it leaves empty.
pub fn remove_file(root: &Path, abs: &Path) -> Result<bool> {
    if !below(root, abs) {
        return Err(CliError::user(format!(
            "refusing to remove {}: it is not inside the working copy",
            abs.display()
        )));
    }
    let removed = match fs::remove_file(abs) {
        Ok(()) => true,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => false,
        Err(e) => return Err(CliError::from(e).writing(abs, WriteTo::WorkingCopy)),
    };
    if removed {
        crate::changes::changed();
    }
    prune_empty_dirs(root, abs);
    Ok(removed)
}

/// The target's bytes as they are, the inverse of
/// [`crate::status::link_bytes`].
#[cfg(unix)]
fn make_symlink(target: &[u8], abs: &Path) -> Result<()> {
    use std::os::unix::ffi::OsStrExt;
    std::os::unix::fs::symlink(std::ffi::OsStr::from_bytes(target), abs)?;
    Ok(())
}

#[cfg(not(unix))]
fn make_symlink(target: &[u8], abs: &Path) -> Result<()> {
    use std::io::Write;
    fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .open(abs)?
        .write_all(target)?;
    Ok(())
}

#[cfg(unix)]
fn set_exec(abs: &Path, exec: bool) -> Result<()> {
    use std::os::unix::fs::PermissionsExt;
    fs::set_permissions(
        abs,
        fs::Permissions::from_mode(if exec { 0o755 } else { 0o644 }),
    )?;
    Ok(())
}

#[cfg(not(unix))]
fn set_exec(_: &Path, _: bool) -> Result<()> {
    Ok(())
}

#[cfg(test)]
mod tests {
    /// A stored link target that is not UTF-8 is written as its bytes, and
    /// reads back the same.
    #[cfg(unix)]
    #[test]
    fn a_link_target_that_is_not_utf8_is_written_as_its_bytes() {
        let d = tempfile::tempdir().unwrap();
        let link = d.path().join("link");
        super::stage(&link, b"t\xff/x", leep_core::FileKind::Symlink).unwrap();
        let md = std::fs::symlink_metadata(&link).unwrap();
        assert_eq!(crate::status::read_content(&link, &md).unwrap(), b"t\xff/x");
    }

    /// Removing and pruning stay below the root, whatever path they get.
    #[test]
    fn removing_and_pruning_stay_below_the_root() {
        let top = tempfile::tempdir().unwrap();
        let root = top.path().join("wc");
        fs::create_dir_all(root.join("d")).unwrap();
        fs::create_dir(top.path().join("empty")).unwrap();
        fs::write(top.path().join("keep"), "k").unwrap();
        assert!(remove_file(&root, &root.join("../keep")).is_err());
        assert!(remove_file(&root, &top.path().join("keep")).is_err());
        assert!(top.path().join("keep").exists());
        prune_empty_dirs(&root, &root.join("../empty/x"));
        assert!(top.path().join("empty").is_dir());
        assert!(!remove_file(&root, &root.join("d/none")).unwrap());
        assert!(!root.join("d").exists(), "an empty folder below is pruned");
    }

    use super::*;

    /// A write into a new folder that fails past the size limit counts the
    /// folder it made as a change. Run in a child process of its own: the
    /// limit and what `changes` heard of are the whole process's.
    #[cfg(unix)]
    #[test]
    fn a_folder_made_for_a_write_that_fails_is_a_change() {
        const CHILD: &str = "LEEP_TEST_FOLDER_WRITE_CHILD";
        if let Some(root) = std::env::var_os(CHILD) {
            let root = std::path::PathBuf::from(root);
            crate::changes::claims();
            let lim = libc::rlimit {
                rlim_cur: 10,
                rlim_max: 10,
            };
            // SAFETY: plain calls on this process's own limit and signal.
            unsafe {
                assert_eq!(libc::setrlimit(libc::RLIMIT_FSIZE, &lim), 0);
                libc::signal(libc::SIGXFSZ, libc::SIG_IGN);
            }
            let abs = root.join("new/deep/f.txt");
            let e = write_file(&tmp_dir(&root), &abs, &[b'x'; 100], FileKind::Regular);
            let e = e.unwrap_err().with_what_changed();
            // Stdout is a pipe: the size limit does not hold it.
            let made = root.join("new").is_dir();
            std::io::Write::write_all(
                &mut std::io::stdout(),
                format!("CHILD {made} :: {e}\n").as_bytes(),
            )
            .unwrap();
            return;
        }
        let d = tempfile::tempdir().unwrap();
        fs::create_dir_all(tmp_dir(d.path())).unwrap();
        let name = "materialize::tests::a_folder_made_for_a_write_that_fails_is_a_change";
        let out = std::process::Command::new(std::env::current_exe().unwrap())
            .args(["--exact", name, "--nocapture", "--test-threads=1"])
            .env(CHILD, d.path())
            .output()
            .unwrap();
        let said = String::from_utf8_lossy(&out.stdout);
        let at = said.find("CHILD ").expect(&said);
        let line = said[at..].lines().next().unwrap();
        assert!(line.starts_with("CHILD true :: "), "{line}");
        assert!(line.contains("File too large"), "{line}");
        assert!(!line.contains("nothing was changed"), "{line}");
        assert!(
            line.contains("leep had already changed something"),
            "{line}"
        );
    }

    /// Files edited while a checkout downloaded: only a command that has
    /// `--force` names it, as for a file in the way.
    #[test]
    fn edits_while_downloading_name_force_only_where_the_command_has_it() {
        let e = edited_while_downloading(&["a.txt"]);
        let plain = e.hint().unwrap_or_default().to_string();
        assert!(
            plain.ends_with("commit or stash them, then run the command again"),
            "{plain}"
        );
        assert!(!plain.contains("--force"), "{plain}");
        let forced = in_the_way_or_force(e, "leep checkout --force REV");
        let hint = forced.hint().unwrap_or_default();
        assert!(
            hint.contains("`leep checkout --force REV` drops them for good"),
            "{hint}"
        );
        assert!(forced
            .message()
            .starts_with("a.txt changed while leep was downloading"));
    }

    /// Where case folds, a path goes when the disk holds a going path's
    /// spelling and not its own (or the other way round), or it is one;
    /// where case does not fold, only exact paths go. Runs on any disk: the
    /// folding is chosen, and the listings read the folders as spelled.
    #[test]
    fn a_path_goes_as_another_spelling_only_where_case_folds() {
        let d = tempfile::tempdir().unwrap();
        let root = d.path();
        fs::write(root.join("Foo"), "tracked").unwrap();
        fs::create_dir_all(root.join("bar/sub")).unwrap();
        fs::write(root.join("bar/sub/a"), "tracked").unwrap();
        let set: HashSet<&str> = ["Foo", "bar/Sub/a"].into_iter().collect();
        let mut folds = Going::folding(root, &set, true);
        assert!(folds.holds("Foo"));
        assert!(folds.holds("foo"), "the disk spells it Foo");
        assert!(folds.holds("bar/sub/a"), "the disk spells it sub");
        assert!(!folds.holds("other"));
        assert!(folds.has_below("bar/sub"));
        let mut exact = Going::folding(root, &set, false);
        assert!(exact.holds("Foo"));
        assert!(!exact.holds("foo"));
        assert!(!exact.holds("bar/sub/a"));
        assert!(!exact.has_below("bar/sub"));
        assert!(exact.has_below("bar/Sub"));
        // Two going paths of one folded name: neither stands for a third.
        let two: HashSet<&str> = ["Foo", "FOO"].into_iter().collect();
        assert!(!Going::folding(root, &two, true).holds("foo"));
        // Both spellings on disk (a folder that keeps case): two files.
        fs::write(root.join("foo"), "untracked").unwrap();
        if fs::read(root.join("Foo")).unwrap() == b"tracked" {
            assert!(!Going::folding(root, &set, true).holds("foo"));
        }
    }

    /// A new spelling stands for the removed file only when the folder
    /// spells the removed name and not the new one, in each folder where
    /// they differ; a folder that keeps case can hold both as two files.
    #[test]
    fn a_new_spelling_is_the_removed_file_only_as_the_folder_spells_it() {
        let d = tempfile::tempdir().unwrap();
        let root = d.path();
        let spelled = |q: &str, p: &str| Listings::new(root).spelled(q, p);
        fs::create_dir_all(root.join("Dir")).unwrap();
        fs::write(root.join("Dir/a.txt"), "one").unwrap();
        fs::write(root.join("Read.txt"), "one").unwrap();
        assert!(spelled("Read.txt", "read.txt"));
        assert!(spelled("Dir/a.txt", "dir/a.txt"));
        assert!(!spelled("Gone.txt", "gone.txt"));
        assert!(!Listings::new(&root.join("missing")).spelled("Read.txt", "read.txt"));
        assert!(!spelled("Read.txt", "read/txt"));
        // Both spellings, where the folder keeps case.
        fs::write(root.join("read.txt"), "theirs").unwrap();
        fs::create_dir_all(root.join("dir")).unwrap();
        if fs::read(root.join("Read.txt")).unwrap() == b"one" {
            assert!(!spelled("Read.txt", "read.txt"));
            assert!(!spelled("Dir/a.txt", "dir/a.txt"));
        }
    }

    #[test]
    fn a_write_into_an_unlistable_folder_is_found_folded_where_case_folds() {
        let folders = vec!["src/a/".to_string()];
        let w = ["src/b.txt", "Src/A/c.txt", "src/a/d.txt"];
        assert_eq!(
            into_unlistable(w, &folders, false),
            Some(("src/a/d.txt", "src/a/"))
        );
        assert_eq!(
            into_unlistable(w, &folders, true),
            Some(("Src/A/c.txt", "src/a/"))
        );
        assert_eq!(into_unlistable(["src/ab.txt"], &folders, true), None);
        assert_eq!(into_unlistable(w, &[], true), None);
    }

    /// What a path of a cut-off target is beside the new target's and the
    /// record's, decided as on a disk that folds case (here folders keep
    /// case; only the file system differs).
    #[test]
    fn a_cut_off_path_is_the_new_targets_only_as_the_folders_spell_it() {
        let d = tempfile::tempdir().unwrap();
        let root = d.path();
        // The cut-off checkout wrote src/Foo.txt and Src2/foo.txt; the new
        // target has src/foo.txt, src2/foo.txt and kept.txt (on disk as
        // it spells it), and two paths of one folded name.
        fs::create_dir_all(root.join("src")).unwrap();
        fs::create_dir_all(root.join("Src2")).unwrap();
        fs::write(root.join("src/Foo.txt"), "x").unwrap();
        fs::write(root.join("Src2/foo.txt"), "x").unwrap();
        fs::write(root.join("kept.txt"), "x").unwrap();
        let target: Vec<String> = ["src/foo.txt", "src2/foo.txt", "kept.txt", "Twice", "twice"]
            .iter()
            .map(|p| p.to_string())
            .collect();
        let mut f = Folded {
            target: unique_folded(target.iter()),
            records: ["old/Gone.txt".to_string().to_lowercase()]
                .into_iter()
                .collect(),
            listings: Listings::new(root),
        };
        assert_eq!(
            f.spelling("src/Foo.txt"),
            Spelling::Respelled("src/foo.txt")
        );
        assert_eq!(
            f.spelling("Src2/foo.txt"),
            Spelling::Respelled("src2/foo.txt")
        );
        // On disk as the new target spells it: that file, not left over.
        assert_eq!(f.spelling("KEPT.txt"), Spelling::Theirs);
        assert_eq!(f.spelling("TWICE"), Spelling::Theirs);
        assert_eq!(f.spelling("old/gone.txt"), Spelling::Theirs);
        assert_eq!(f.spelling("new.txt"), Spelling::Own);
        // Not on disk under either spelling: nothing says it is theirs.
        assert_eq!(f.spelling("src/Bar.txt"), Spelling::Own);
    }

    fn info(path: &str, body: &[u8]) -> FileInfo {
        FileInfo {
            path: leep_core::RepoPath::new(path).unwrap(),
            content: Hash::of_blob(body),
            kind: FileKind::Regular,
            size: body.len() as u64,
        }
    }

    fn rec(body: &[u8]) -> FileState {
        FileState::unverified(Hash::of_blob(body), FileKind::Regular, body.len() as u64)
    }

    /// Which stale paths a resume takes as another spelling of a target
    /// path, here where folders keep case (the rule is the same where they
    /// do not; only the file system differs).
    #[test]
    fn a_stale_path_pairs_only_with_one_target_spelling() {
        let d = tempfile::tempdir().unwrap();
        let root = d.path();
        let pair = |stale: &[&str], target: &[(&str, &[u8])], resuming: bool| {
            let stale: Vec<String> = stale.iter().map(|s| s.to_string()).collect();
            let target: BTreeMap<String, FileInfo> = target
                .iter()
                .map(|(p, b)| (p.to_string(), info(p, b)))
                .collect();
            let records: BTreeMap<String, FileState> =
                stale.iter().map(|q| (q.clone(), rec(b"one"))).collect();
            let mut v: Vec<(String, String)> = pair_respelled(
                &stale,
                &target,
                &records,
                resuming,
                &mut Listings::new(root),
            )
            .into_iter()
            .collect();
            v.sort();
            v
        };
        let one = |q: &str, p: &str| vec![(q.to_string(), p.to_string())];

        // The folder spells the target's path and not the stale one.
        fs::write(root.join("read.txt"), "two").unwrap();
        if fs::symlink_metadata(root.join("READ.txt")).is_ok() {
            return; // this folder ignores case
        }
        assert_eq!(
            pair(&["Read.txt"], &[("read.txt", b"two")], false),
            one("Read.txt", "read.txt")
        );
        // Two stale paths, or two target paths, of one folded name.
        assert!(pair(&["Read.txt", "READ.txt"], &[("read.txt", b"two")], false).is_empty());
        assert!(pair(
            &["Read.txt"],
            &[("read.txt", b"two"), ("rEAD.txt", b"two")],
            false
        )
        .is_empty());
        // A folder that cannot be listed.
        let missing = |resuming| {
            let stale = vec!["Gone/a.txt".to_string()];
            let target: BTreeMap<String, FileInfo> =
                [("gone/a.txt".to_string(), info("gone/a.txt", b"two"))].into();
            let records = [("Gone/a.txt".to_string(), rec(b"one"))].into();
            pair_respelled(
                &stale,
                &target,
                &records,
                resuming,
                &mut Listings::new(root),
            )
        };
        assert!(missing(false).is_empty() && missing(true).is_empty());

        // The old folder kept its spelling, and the file under the stale
        // path: paired only while resuming, and only if it holds exactly
        // the target's content, not the stale path's own record.
        fs::create_dir_all(root.join("Dir")).unwrap();
        fs::write(root.join("Dir/a.txt"), "two").unwrap();
        let kept = |resuming| pair(&["Dir/a.txt"], &[("dir/a.txt", b"two")], resuming);
        assert!(kept(false).is_empty());
        assert_eq!(kept(true), one("Dir/a.txt", "dir/a.txt"));
        // Other content: an edit (or a hand rename with changes) is not
        // taken for the killed run's write.
        fs::write(root.join("Dir/a.txt"), "mine").unwrap();
        assert!(kept(true).is_empty());
        // The record's own content (a rename that keeps the content, not
        // yet written): nothing tells the write apart, so no pair.
        fs::write(root.join("Dir/a.txt"), "one").unwrap();
        assert!(pair(&["Dir/a.txt"], &[("dir/a.txt", b"one")], true).is_empty());
    }

    /// Renaming many files in one folder lists that folder once, and a
    /// folder that cannot be listed is tried once and pairs nothing.
    #[test]
    fn pairing_spellings_lists_each_folder_once() {
        let d = tempfile::tempdir().unwrap();
        let root = d.path();
        fs::create_dir_all(root.join("Sub")).unwrap();
        let n = 200;
        let old: Vec<String> = (0..n).map(|i| format!("Sub/F{i}.txt")).collect();
        let new: Vec<String> = (0..n).map(|i| format!("Sub/f{i}.txt")).collect();
        for p in &old {
            fs::write(root.join(p), "x").unwrap();
        }
        if fs::symlink_metadata(root.join(&new[0])).is_ok() {
            return; // this folder ignores case: the new names are taken
        }
        let mut listings = Listings::new(root);
        let pairs = pair_spellings(
            new.iter().map(String::as_str),
            old.iter().map(String::as_str).collect(),
            &mut listings,
        );
        assert_eq!(pairs.len(), n);
        assert_eq!(pairs["Sub/f7.txt"], "Sub/F7.txt");
        assert_eq!(
            listings.read, 1,
            "the root is not listed: Sub is spelled the same"
        );

        let gone: Vec<String> = (0..n).map(|i| format!("Gone/F{i}.txt")).collect();
        let made: Vec<String> = (0..n).map(|i| format!("gone/f{i}.txt")).collect();
        let mut listings = Listings::new(&root.join("missing"));
        let pairs = pair_spellings(
            made.iter().map(String::as_str),
            gone.iter().map(String::as_str).collect(),
            &mut listings,
        );
        assert!(pairs.is_empty());
        assert_eq!(listings.read, 1, "the failed listing is kept, not retried");
    }

    /// Where kinds are kept, only the same kind matches. Where they are
    /// not, a link is written as a plain file and no exec bit is kept, so
    /// a plain file found there matches every kind; a link found there is
    /// still only a link.
    #[test]
    fn a_plain_file_matches_any_kind_where_kinds_are_not_kept() {
        use FileKind::{Executable, Regular, Symlink};
        let all = [Regular, Executable, Symlink];
        for found in all {
            for left in all {
                assert_eq!(same_kind_where(found, left, true), found == left);
                let plain = found != Symlink;
                assert_eq!(
                    same_kind_where(found, left, false),
                    plain || left == Symlink,
                    "{found:?} found, {left:?} left"
                );
            }
        }
        assert!(same_kind_where(Regular, Symlink, false));
        assert!(!same_kind_where(Symlink, Regular, false));
    }

    #[test]
    fn paths_differing_only_in_case_are_grouped() {
        let paths = [
            "Makefile",
            "README.md",
            "docs/a.md",
            "makefile",
            "readme.md",
            "src/x.rs",
        ];
        assert_eq!(
            case_collisions(paths.into_iter()),
            vec![vec!["Makefile", "makefile"], vec!["README.md", "readme.md"]]
        );
        assert!(case_collisions(["a", "b/a", "B"].into_iter()).is_empty());
    }

    /// Run [`fetch_retrying`] over `answers`, one per try; returns the
    /// result, the tries made and the pauses taken.
    fn retried(answers: Vec<Result<()>>) -> (Result<()>, usize, Vec<Duration>) {
        let mut answers = answers.into_iter();
        let mut tries = 0;
        let mut pauses = Vec::new();
        let r = fetch_retrying(
            &Hash::of_blob(b"x"),
            &Outage::new(),
            &|| false,
            |_| {
                tries += 1;
                answers.next().expect("no more tries than answers")
            },
            |d| pauses.push(d),
        );
        (r, tries, pauses)
    }

    fn err(kind: ErrorKind) -> Result<()> {
        Err(CliError::new(kind, "boom"))
    }

    #[test]
    fn a_transient_failure_is_tried_again() {
        for kind in [
            ErrorKind::Unreachable,
            ErrorKind::Timeout,
            ErrorKind::Server,
        ] {
            let (r, tries, pauses) = retried(vec![err(kind), Ok(())]);
            assert!(r.is_ok(), "{kind:?}");
            assert_eq!((tries, pauses.len()), (2, 1), "{kind:?}");
        }
    }

    #[test]
    fn a_lasting_failure_gives_up_after_the_last_try() {
        let answers = (0..DOWNLOAD_ATTEMPTS).map(|_| err(ErrorKind::Server));
        let (r, tries, pauses) = retried(answers.collect());
        let e = r.unwrap_err();
        assert_eq!(e.kind(), ErrorKind::Server);
        assert!(e.message().contains("downloading blob "), "{e}");
        assert_eq!(tries, DOWNLOAD_ATTEMPTS as usize);
        assert_eq!(pauses.len(), DOWNLOAD_ATTEMPTS as usize - 1);
        assert!(pauses.windows(2).all(|w| w[0] < w[1]), "{pauses:?}");
    }

    /// A failure that is not the blob's own, such as a token refused, is
    /// given back unmarked: no file is blamed for it.
    #[test]
    fn a_refusal_is_not_the_blobs_failure() {
        let refused =
            CliError::new(ErrorKind::Auth, "token may not read this").with_http_status(403);
        let (r, tries, _) = retried(vec![Err(refused)]);
        assert_eq!(tries, 1);
        assert_eq!(r.unwrap_err().failed_blob(), None);
    }

    /// A 500 at every try points at the stored object, not at trying
    /// again; anything else at one of the tries keeps the general hint.
    #[test]
    fn a_500_at_every_try_names_the_blob_and_the_operators_check() {
        let five_hundred = || {
            Err(CliError::server("blob store failed")
                .with_http_status(500)
                .with_leep_answer(true)
                .with_request_id(Some("rid-1".into())))
        };
        let (r, _, _) = retried((0..DOWNLOAD_ATTEMPTS).map(|_| five_hundred()).collect());
        let e = r.unwrap_err();
        assert_eq!(e.failed_blob(), Some(Hash::of_blob(b"x")));
        let hint = e.hint().unwrap();
        assert!(hint.contains("leep-server verify --rehash"), "{hint}");
        assert!(hint.contains("rid-1"), "{hint}");

        let mut answers = vec![err(ErrorKind::Server)];
        answers.extend((1..DOWNLOAD_ATTEMPTS).map(|_| five_hundred()));
        let e = retried(answers).0.unwrap_err();
        assert_eq!(e.failed_blob(), Some(Hash::of_blob(b"x")));
        assert_eq!(e.hint(), None);

        // A gateway's 500 at every try keeps its own hint: leep-server may
        // be stopped, and no object is known to be damaged.
        let gateway = || {
            Err(CliError::server("HTTP 500 from something in front")
                .with_http_status(500)
                .with_hint("leep-server may be stopped or restarting"))
        };
        let e = retried((0..DOWNLOAD_ATTEMPTS).map(|_| gateway()).collect())
            .0
            .unwrap_err();
        assert_eq!(e.hint(), Some("leep-server may be stopped or restarting"));
    }

    #[test]
    fn the_failed_file_is_named_with_how_many_share_its_content() {
        let (h, other) = (Hash::of_blob(b"x"), Hash::of_blob(b"y"));
        let files = [("a.txt", other), ("b.txt", h), ("c.txt", h), ("d.txt", h)];
        let e = || CliError::server("boom (downloading blob ".to_string() + &h.to_string() + ")");
        let named = name_failed_file(Err(e().with_failed_blob(&h)), files).unwrap_err();
        assert_eq!(
            named.message(),
            format!("boom (downloading blob {h}, the content of b.txt and 2 more files with the same content)")
        );
        let j = named.to_json();
        assert_eq!(j["error"]["blob"], h.to_string());
        assert_eq!(j["error"]["path"], "b.txt");
        assert_eq!(j["error"]["more_paths"], 2);

        // A refusal that names no blob in its message gets the file added.
        let gone = CliError::not_found("no such blob").with_failed_blob(&other);
        let named = name_failed_file(Err(gone), files).unwrap_err();
        assert_eq!(
            named.message(),
            format!("no such blob (downloading blob {other}, the content of a.txt)")
        );
        // A path that could drive the terminal is escaped in the message
        // and kept as it is in `--json`.
        let odd = "a\nb\u{1b}[31m.txt";
        let named = name_failed_file(Err(e().with_failed_blob(&h)), [(odd, h)]).unwrap_err();
        assert!(
            named
                .message()
                .contains(r"the content of a\nb\u{1b}[31m.txt)"),
            "{}",
            named.message()
        );
        assert!(!named.message().contains('\n') && !named.message().contains('\u{1b}'));
        assert_eq!(named.to_json()["error"]["path"], odd);

        // An error that is not a blob's, or a blob no file has, is left as it is.
        assert_eq!(
            name_failed_file(Err(e()), files).unwrap_err().message(),
            e().message()
        );
        let stray = e().with_failed_blob(&Hash::of_blob(b"z"));
        assert!(
            name_failed_file(Err(stray), files).unwrap_err().to_json()["error"]["path"].is_null()
        );
    }

    #[test]
    fn an_outage_is_waited_out_past_the_tries_of_a_failing_blob() {
        let mut answers: Vec<Result<()>> = (0..3 * DOWNLOAD_ATTEMPTS)
            .map(|i| match i % 3 {
                0 => err(ErrorKind::Unreachable),
                1 => err(ErrorKind::Timeout),
                _ => Err(CliError::server("bad gateway").with_http_status(502)),
            })
            .collect();
        answers.push(Ok(()));
        let (r, tries, _) = retried(answers);
        assert!(r.is_ok());
        assert_eq!(tries, 3 * DOWNLOAD_ATTEMPTS as usize + 1);
    }

    /// Point 1 of the review: bytes coming in stop the clock, and a try
    /// that failed after some came counts against its blob, not the clock.
    #[test]
    fn a_try_that_got_bytes_is_the_blobs_own_failure_and_stops_the_clock() {
        let o = Outage {
            limit: Duration::ZERO,
            ..Outage::new()
        };
        let mut tries = 0;
        let r = fetch_retrying(
            &Hash::of_blob(b"x"),
            &o,
            &|| false,
            |heard| {
                tries += 1;
                heard();
                Err(CliError::new(ErrorKind::Timeout, "no data for 30s"))
            },
            |_| {},
        );
        let e = r.unwrap_err();
        assert_eq!(
            tries, DOWNLOAD_ATTEMPTS as usize,
            "its own tries, not the clock"
        );
        assert!(e.message().contains("downloading blob"), "{e}");
        assert!(!o.gave_up());

        // Another download's bytes stop an outage another one started.
        let e = CliError::new(ErrorKind::Unreachable, "down");
        assert!(o.failed(&e));
        let mut other = 0;
        let r = fetch_retrying(
            &Hash::of_blob(b"y"),
            &o,
            &|| false,
            |heard| {
                other += 1;
                heard();
                // Not finished: bytes alone stop the clock.
                Err(CliError::new(ErrorKind::NotFound, "gone"))
            },
            |_| {},
        );
        assert!(r.is_err() && other == 1);
        assert!(o.failed(&e), "a fresh clock, not past the limit");
    }

    /// The clock starts again after each piece any download gets, so the
    /// line is said at most once per limit, not each time it starts.
    #[test]
    fn the_outage_line_is_said_at_most_once_per_limit() {
        let e = CliError::new(ErrorKind::Unreachable, "down");
        let o = Outage {
            limit: Duration::from_secs(3600),
            ..Outage::new()
        };
        for _ in 0..5 {
            assert!(o.failed(&e));
            o.ok();
        }
        assert!(o.failed(&e));
        assert_eq!(o.said.load(Ordering::Relaxed), 1);
        // Past the limit since it was said, a new outage says it again.
        let o = Outage {
            limit: Duration::ZERO,
            ..Outage::new()
        };
        assert!(o.failed(&e));
        o.ok();
        assert!(o.failed(&e));
        assert_eq!(o.said.load(Ordering::Relaxed), 2);
    }

    #[test]
    fn only_no_answer_and_502_to_504_are_an_outage() {
        let status = |s| CliError::server("x").with_http_status(s);
        for s in [502, 503, 504] {
            assert!(status(s).is_outage(), "{s}");
        }
        for s in [500, 501, 505] {
            assert!(!status(s).is_outage(), "{s}");
        }
        assert!(CliError::new(ErrorKind::Unreachable, "x").is_outage());
        assert!(CliError::new(ErrorKind::Timeout, "x").is_outage());
        assert!(!CliError::new(ErrorKind::NotFound, "x").is_outage());
    }

    #[test]
    fn an_outage_past_the_limit_gives_up_and_a_success_starts_the_clock_again() {
        let e = CliError::new(ErrorKind::Unreachable, "down");
        let o = Outage {
            limit: Duration::ZERO,
            ..Outage::new()
        };
        assert!(o.failed(&e), "the first failure starts the clock");
        o.ok();
        assert!(o.failed(&e), "a success stopped it");
        assert!(!o.gave_up());
        assert!(!o.failed(&e), "past the limit");
        assert!(o.gave_up());

        let o = Outage {
            limit: Duration::ZERO,
            ..Outage::new()
        };
        let mut tries = 0;
        let r = fetch_retrying(
            &Hash::of_blob(b"x"),
            &o,
            &|| false,
            |_| {
                tries += 1;
                Err(CliError::new(ErrorKind::Unreachable, "down"))
            },
            |_| {},
        );
        assert_eq!(r.unwrap_err().kind(), ErrorKind::Unreachable);
        assert_eq!(tries, 2);
        assert!(o.gave_up());
    }

    #[test]
    fn a_client_error_or_bad_content_is_not_tried_again() {
        for kind in [
            ErrorKind::NotFound,
            ErrorKind::Auth,
            ErrorKind::User,
            ErrorKind::Conflict,
        ] {
            let (r, tries, _) = retried(vec![err(kind)]);
            assert_eq!(r.unwrap_err().kind(), kind);
            assert_eq!(tries, 1, "{kind:?}");
        }
        let bad = Err(CliError::server("blob content does not match").retryable(false));
        let (r, tries, _) = retried(vec![bad]);
        assert!(r.is_err());
        assert_eq!(tries, 1);
    }

    /// `Client::send` retries a 429 and a refused 503 itself; trying again
    /// here too would multiply the tries against a shedding server.
    #[test]
    fn a_rate_limit_or_a_refusal_is_retried_in_the_client_only() {
        let limited = CliError::new(ErrorKind::RateLimited, "slow down").with_retry_after_ms(1000);
        let refused = CliError::server("busy")
            .with_refused(Some("read-class".into()))
            .with_retry_after_ms(1000);
        for e in [limited, refused] {
            let (r, tries, _) = retried(vec![Err(e)]);
            assert!(r.is_err());
            assert_eq!(tries, 1);
        }
    }

    #[test]
    fn a_stated_retry_after_is_waited_and_a_long_one_is_reported() {
        let e = CliError::server("bad gateway").with_retry_after_ms(3000);
        let (r, tries, pauses) = retried(vec![Err(e), Ok(())]);
        assert!(r.is_ok());
        assert_eq!(tries, 2);
        assert!(pauses[0] >= Duration::from_secs(3), "{pauses:?}");
        let e = CliError::server("go away").with_retry_after_ms(60_000);
        let (r, tries, pauses) = retried(vec![Err(e)]);
        assert_eq!(r.unwrap_err().retry_after_ms(), Some(60_000));
        assert_eq!((tries, pauses.len()), (1, 0));
    }

    #[test]
    fn no_retry_once_the_checkout_has_failed() {
        // Stopped before the first retry: the error comes back at once.
        let mut tries = 0;
        let r = fetch_retrying(
            &Hash::of_blob(b"x"),
            &Outage::new(),
            &|| true,
            |_| {
                tries += 1;
                err(ErrorKind::Unreachable)
            },
            |_| panic!("no pause once stopped"),
        );
        assert_eq!(r.unwrap_err().kind(), ErrorKind::Unreachable);
        assert_eq!(tries, 1);

        // Stopped during the pause: no further try.
        let stop = std::cell::Cell::new(false);
        let mut tries = 0;
        let r = fetch_retrying(
            &Hash::of_blob(b"x"),
            &Outage::new(),
            &|| stop.get(),
            |_| {
                tries += 1;
                err(ErrorKind::Timeout)
            },
            |_| stop.set(true),
        );
        assert_eq!(r.unwrap_err().kind(), ErrorKind::Timeout);
        assert_eq!(tries, 1);
    }

    #[test]
    fn a_pause_wakes_early_once_stopped() {
        let start = Instant::now();
        nap(Duration::from_secs(30), &|| {
            start.elapsed() > Duration::from_millis(100)
        });
        assert!(
            start.elapsed() < Duration::from_secs(5),
            "{:?}",
            start.elapsed()
        );
        let start = Instant::now();
        nap(Duration::from_millis(120), &|| false);
        assert!(start.elapsed() >= Duration::from_millis(120));
    }

    #[test]
    fn backoff_doubles_with_jitter_and_respects_retry_after() {
        for attempt in 1..=3 {
            let base = DOWNLOAD_BACKOFF * (1 << (attempt - 1));
            let w = backoff(attempt, None).unwrap();
            assert!(w >= base && w <= base.mul_f64(1.5), "{attempt}: {w:?}");
        }
        // Never sooner than asked, jittered above it.
        let w = backoff(1, Some(2000)).unwrap();
        assert!(
            w >= Duration::from_secs(2) && w <= Duration::from_secs(3),
            "{w:?}"
        );
        // A short Retry-After does not undercut the doubling.
        let w = backoff(3, Some(10)).unwrap();
        assert!(w >= DOWNLOAD_BACKOFF * 4, "{w:?}");
        // Longer than the cap: the server wants us gone; do not come back.
        assert_eq!(backoff(1, Some(60_000)), None);
        let w = backoff(40, None).unwrap();
        assert!(w >= MAX_DOWNLOAD_BACKOFF && w <= MAX_DOWNLOAD_BACKOFF.mul_f64(1.5));
        // Downloads that failed together spread out.
        let waits: HashSet<Duration> = (0..50).map(|_| backoff(1, None).unwrap()).collect();
        assert!(waits.len() > 1, "the pauses vary");
    }

    /// Every name in `dir` but `.leep`.
    fn names(dir: &Path) -> Vec<std::ffi::OsString> {
        let mut out: Vec<_> = fs::read_dir(dir)
            .unwrap()
            .map(|e| e.unwrap().file_name())
            .filter(|n| n != crate::state::DIR)
            .collect();
        out.sort();
        out
    }

    #[test]
    fn write_file_replaces_atomically_and_leaves_no_temp() {
        let d = tempfile::tempdir().unwrap();
        let f = d.path().join("sub/f.txt");
        write_file(&tmp_dir(d.path()), &f, b"one", FileKind::Regular).unwrap();
        write_file(&tmp_dir(d.path()), &f, b"two", FileKind::Executable).unwrap();
        assert_eq!(fs::read(&f).unwrap(), b"two");
        assert_eq!(
            names(&d.path().join("sub")),
            ["f.txt"],
            "no temp file left behind"
        );
        assert_eq!(
            fs::read_dir(tmp_dir(d.path())).unwrap().count(),
            0,
            "nor in .leep/tmp"
        );
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            assert_eq!(
                fs::metadata(&f).unwrap().permissions().mode() & 0o777,
                0o755
            );
            // A symlink is replaced, not written through.
            let target = d.path().join("target.txt");
            fs::write(&target, "keep").unwrap();
            let link = d.path().join("link");
            std::os::unix::fs::symlink(&target, &link).unwrap();
            write_file(&tmp_dir(d.path()), &link, b"new", FileKind::Regular).unwrap();
            assert_eq!(fs::read(&target).unwrap(), b"keep");
            assert_eq!(fs::read(&link).unwrap(), b"new");
            assert!(!fs::symlink_metadata(&link)
                .unwrap()
                .file_type()
                .is_symlink());
        }
    }

    #[test]
    fn write_file_failure_leaves_the_old_content() {
        let d = tempfile::tempdir().unwrap();
        // A directory where the file should go: the rename fails.
        let f = d.path().join("f");
        fs::create_dir(&f).unwrap();
        assert!(write_file(&tmp_dir(d.path()), &f, b"x", FileKind::Regular).is_err());
        assert!(f.is_dir());
        assert_eq!(names(d.path()), ["f"]);
        assert_eq!(
            fs::read_dir(tmp_dir(d.path())).unwrap().count(),
            0,
            "temp removed"
        );
    }

    /// Where `.leep` and the target are on different file systems, the temp
    /// file goes beside the target, named in a record first. A kill there
    /// leaves the record, and `clear_tmp` removes the file it names; a
    /// user's file of the same shape, with no record, is never touched.
    #[test]
    fn a_write_across_file_systems_goes_beside_the_target_and_is_recorded() {
        let d = tempfile::tempdir().unwrap();
        let tmp = tmp_dir(d.path());
        let f = d.path().join("mnt/f.txt");
        let cross = |a: &Path, b: &Path| {
            if a.starts_with(tmp_dir(d.path())) {
                Err(std::io::Error::from(std::io::ErrorKind::CrossesDevices))
            } else {
                fs::rename(a, b)
            }
        };
        write_file_with(&tmp, &f, b"one", FileKind::Regular, &cross).unwrap();
        assert_eq!(fs::read(&f).unwrap(), b"one");
        assert_eq!(names(&d.path().join("mnt")), ["f.txt"]);
        assert_eq!(fs::read_dir(&tmp).unwrap().count(), 0, "record removed");

        // A kill between the record and the rename: both are left.
        let left = d.path().join("mnt/.f.txt.leep-tmp-1-7");
        fs::write(&left, "half").unwrap();
        fs::write(tmp.join("beside-1-7"), left.to_string_lossy().as_bytes()).unwrap();
        let mine = d.path().join("mnt/.g.txt.leep-tmp-2-9");
        fs::write(&mine, "the user's").unwrap();
        fs::write(tmp.join("1-8"), "half").unwrap();
        clear_tmp(d.path());
        assert!(!left.exists(), "the recorded temp file is removed");
        assert_eq!(fs::read(&mine).unwrap(), b"the user's");
        assert_eq!(fs::read_dir(&tmp).unwrap().count(), 0);
        // A record naming a path outside the working copy is not followed.
        let outside = tempfile::tempdir().unwrap();
        let theirs = outside.path().join(".x.leep-tmp-1-1");
        fs::write(&theirs, "x").unwrap();
        fs::write(tmp.join("beside-1-1"), theirs.to_string_lossy().as_bytes()).unwrap();
        clear_tmp(d.path());
        assert!(theirs.exists());
    }

    /// A file already at a temp file's name is never written through or
    /// removed: staging there fails instead.
    #[test]
    fn a_temp_name_that_is_taken_is_left_alone() {
        let d = tempfile::tempdir().unwrap();
        let taken = d.path().join(".f.txt.leep-tmp-1-1");
        fs::write(&taken, "keep").unwrap();
        for kind in [FileKind::Regular, FileKind::Executable, FileKind::Symlink] {
            assert!(stage(&taken, b"x", kind).is_err(), "{kind:?}");
            assert_eq!(fs::read(&taken).unwrap(), b"keep");
        }
    }

    /// Where case folds, the target's `read.txt` is the tracked `Read.txt`
    /// respelled, and the look at `read.txt` finds that file: it is no
    /// untracked file of its own, whether the folder still spells it
    /// `Read.txt` (a plain checkout) or a cut-off run already wrote
    /// `read.txt`. Where the folder holds both, it is. The sets come from
    /// the code the checkout runs; only the fold itself is given, as a file
    /// system that keeps case cannot show it. An edit to the file is named
    /// once, under the old spelling, and an unedited one is not named.
    #[test]
    fn a_respelled_file_is_named_once_under_its_old_spelling_and_only_if_edited() {
        let d = tempfile::tempdir().unwrap();
        let mut wc = crate::state::WorkCopy::init(
            d.path(),
            serde_json::from_str(r#"{"server":"http://127.0.0.1:1"}"#).unwrap(),
        )
        .unwrap();
        wc.state.files.insert(
            "Read.txt".into(),
            FileState {
                content: Hash::of_blob(b"one\n"),
                kind: FileKind::Regular,
                size: 4,
                mtime_ns: 1,
            },
        );
        let info = FileInfo {
            path: leep_core::RepoPath::new("read.txt").unwrap(),
            content: Hash::of_blob(b"two\n"),
            kind: FileKind::Regular,
            size: 4,
        };
        let listing: BTreeMap<String, FileInfo> = [("read.txt".to_string(), info.clone())].into();
        let stale = vec!["Read.txt".to_string()];
        let read = "read.txt".to_string();
        let todo = vec![(&read, &info)];
        let (old, new) = (d.path().join("Read.txt"), d.path().join("read.txt"));
        // The checkout's own sets, as it computes them where case folds.
        let sets = |wc: &crate::state::WorkCopy, resuming: bool| {
            let gone = pair_respelled(
                &stale,
                &listing,
                &wc.state.files,
                resuming,
                &mut Listings::new(d.path()),
            );
            let respelled_as: HashSet<String> = gone.into_values().collect();
            let as_refs: HashSet<&str> = respelled_as.iter().map(String::as_str).collect();
            let none = BTreeMap::new();
            not_untracked(wc, &none, &stale, &todo, &as_refs, true).contains("read.txt")
        };

        // A plain checkout: the folder still says `Read.txt`.
        fs::write(&old, "one\n").unwrap();
        assert!(sets(&wc, false), "the old spelling is removed and found");
        for (body, edited) in [("mine\n", true), ("one\n", false)] {
            fs::write(&old, body).unwrap();
            let seen: BTreeMap<String, Option<(Hash, FileKind)>> = match edited {
                true => [(
                    "Read.txt".to_string(),
                    Some((Hash::of_blob(body.as_bytes()), FileKind::Regular)),
                )]
                .into(),
                false => BTreeMap::new(),
            };
            let named = discarded_by(&wc, &seen, &listing, &stale, &todo, &HashSet::new(), true);
            let want: Vec<String> = match edited {
                true => vec!["Read.txt".into()],
                false => Vec::new(),
            };
            assert_eq!(named, want, "edited: {edited}");
        }

        // A cut-off run wrote `read.txt` with what the target has.
        fs::remove_file(&old).unwrap();
        fs::write(&new, "two\n").unwrap();
        assert!(sets(&wc, true), "the new spelling was already written");

        // Both spellings in the folder, which only a disk that keeps case
        // can hold: `read.txt` is a file of its own, and the forced write
        // over it is named.
        if !status::folds_case(d.path()) {
            fs::write(&old, "one\n").unwrap();
            fs::write(&new, "mine\n").unwrap();
            assert!(!sets(&wc, false), "both spellings: its own file");
            let named = discarded_by(
                &wc,
                &BTreeMap::new(),
                &listing,
                &stale,
                &todo,
                &HashSet::new(),
                true,
            );
            assert_eq!(named, vec!["read.txt".to_string()]);
        }
    }

    /// An executable file status saw edited is still "as seen" when nothing
    /// touched it since: where the file system keeps no exec bit (Windows)
    /// the kind comes from the record, as it did for status.
    #[test]
    fn an_edited_executable_seen_by_status_still_holds() {
        let d = tempfile::tempdir().unwrap();
        let wc = crate::state::WorkCopy::init(
            d.path(),
            serde_json::from_str(r#"{"server":"http://127.0.0.1:1"}"#).unwrap(),
        )
        .unwrap();
        let abs = d.path().join("run.sh");
        fs::write(&abs, "edited\n").unwrap();
        #[cfg(unix)]
        set_exec(&abs, true).unwrap();
        let rec = FileState {
            content: Hash::of_blob(b"recorded\n"),
            kind: FileKind::Executable,
            size: 9,
            mtime_ns: 1,
        };
        let seen = Some((Hash::of_blob(b"edited\n"), FileKind::Executable));
        let want = (Hash::of_blob(b"target\n"), FileKind::Executable);
        let e = Expect::of(Some(&seen), Some(&rec), Some(want));
        assert!(e.holds(&wc, "run.sh"), "{e:?}");
        fs::write(&abs, "edited again\n").unwrap();
        assert!(!e.holds(&wc, "run.sh"), "a real edit is still seen");
    }

    /// A file changed since status to the target's content still holds
    /// only with the target's kind: a mode change made meanwhile is an
    /// edit the write would lose.
    #[cfg(unix)]
    #[test]
    fn the_targets_content_with_another_kind_does_not_hold() {
        let d = tempfile::tempdir().unwrap();
        let wc = crate::state::WorkCopy::init(
            d.path(),
            serde_json::from_str(r#"{"server":"http://127.0.0.1:1"}"#).unwrap(),
        )
        .unwrap();
        let abs = d.path().join("f.txt");
        let seen = Some((Hash::of_blob(b"edited\n"), FileKind::Regular));
        let want = (Hash::of_blob(b"target\n"), FileKind::Regular);
        let e = Expect::of(Some(&seen), None, Some(want));
        fs::write(&abs, "target\n").unwrap();
        assert!(e.holds(&wc, "f.txt"), "the target as it is: {e:?}");
        set_exec(&abs, true).unwrap();
        assert!(!e.holds(&wc, "f.txt"), "the target made executable");
    }

    /// A record naming a path through `..`, or through a folder that is
    /// now a link, is not followed: only the record goes.
    #[cfg(unix)]
    #[test]
    fn a_record_leading_out_of_the_working_copy_is_not_followed() {
        let outside = tempfile::tempdir().unwrap();
        let d = tempfile::tempdir().unwrap();
        let root = d.path().join("wc");
        let tmp = tmp_dir(&root);
        fs::create_dir_all(&tmp).unwrap();
        let victim = outside.path().join(".f.txt.leep-tmp-1-1");
        fs::write(&victim, "keep").unwrap();
        // `wc/../` is `d`; put a temp-named file there too.
        let up = d.path().join(".g.txt.leep-tmp-1-2");
        fs::write(&up, "keep").unwrap();
        std::os::unix::fs::symlink(outside.path(), root.join("link")).unwrap();
        let records = [
            root.join("..").join(".g.txt.leep-tmp-1-2"),
            root.join("link").join(".f.txt.leep-tmp-1-1"),
        ];
        for (i, r) in records.iter().enumerate() {
            fs::write(
                tmp.join(format!("{BESIDE}1-{i}")),
                r.to_string_lossy().as_bytes(),
            )
            .unwrap();
        }
        // A good record next to them is still followed.
        let mine = root.join(".h.txt.leep-tmp-1-3");
        fs::write(&mine, "temp").unwrap();
        fs::write(
            tmp.join(format!("{BESIDE}1-9")),
            mine.to_string_lossy().as_bytes(),
        )
        .unwrap();
        clear_tmp(&root);
        assert_eq!(fs::read(&victim).unwrap(), b"keep");
        assert_eq!(fs::read(&up).unwrap(), b"keep");
        assert!(!mine.exists());
        assert_eq!(fs::read_dir(&tmp).unwrap().count(), 0, "the records go");
    }

    /// The cost of the checks a checkout makes before writing, against a
    /// `status` of the same tree: `LEEP_BENCH_FILES` files (100,000).
    /// `cargo test --release -p leep-cli --lib checks_cost -- --ignored --nocapture`
    #[test]
    #[ignore]
    fn checks_cost() {
        let n: usize = std::env::var("LEEP_BENCH_FILES")
            .ok()
            .and_then(|v| v.parse().ok())
            .unwrap_or(100_000);
        let d = tempfile::tempdir().unwrap();
        let mut wc = crate::state::WorkCopy::init(
            d.path(),
            crate::state::Config {
                server: "http://127.0.0.1:1".into(),
                target_ref: "main".into(),
                prefixes: Vec::new(),
                token: None,
                author: None,
                commit: Default::default(),
                land: Default::default(),
                profile: None,
                extra: Vec::new(),
            },
        )
        .unwrap();
        for i in 0..n {
            let path = format!("d{:03}/f{i:06}.txt", i % 500);
            let abs = d.path().join(&path);
            fs::create_dir_all(abs.parent().unwrap()).unwrap();
            fs::write(&abs, format!("{i}\n")).unwrap();
            let md = fs::symlink_metadata(&abs).unwrap();
            let st = scan_file(&abs, &md, None).unwrap();
            wc.state.files.insert(path, st);
        }
        let _pin = crate::state::pin_fs_clock(&[i64::MAX]);
        wc.save_state().unwrap();
        let expect: Vec<(String, Expect)> = wc
            .state
            .files
            .iter()
            .map(|(p, f)| (p.clone(), Expect::Recorded(f.clone(), false)))
            .collect();
        for round in 0..3 {
            let t = Instant::now();
            let st = status::status(&wc).unwrap();
            let status_time = t.elapsed();
            assert!(st.entries.is_empty());
            let t = Instant::now();
            assert!(expect.iter().all(|(p, e)| e.holds(&wc, p)));
            let check_time = t.elapsed();
            eprintln!(
                "round {round}: {n} files: status {status_time:?}, one check pass {check_time:?}"
            );
        }
    }

    #[test]
    fn progress_shows_only_for_big_checkouts_on_a_terminal() {
        let new = |total, tty| Progress::new("checking out", total, tty);
        assert_eq!(new(868, false).line(868), None, "not a terminal");
        assert_eq!(new(200, true).line(200), None, "small checkout");
        let p = new(868, true);
        assert_eq!(
            p.line(344).as_deref(),
            Some("\r\x1b[Kchecking out 344/868 files")
        );
        assert_eq!(p.line(345), None, "throttled between steps");
        assert!(p.line(868).unwrap().ends_with("868/868 files"));
        std::mem::forget(p); // no clear-line escape in test output
    }

    #[test]
    fn progress_counts_downloads_from_every_thread() {
        let p = Progress::new("downloading", 868, false);
        std::thread::scope(|s| {
            for _ in 0..4 {
                s.spawn(|| (0..217).for_each(|_| p.bump()));
            }
        });
        assert_eq!(p.done.load(Ordering::Relaxed), 868);
        let p = Progress::new("downloading", 868, true);
        assert_eq!(
            p.line(868).as_deref(),
            Some("\r\x1b[Kdownloading 868/868 files")
        );
        std::mem::forget(p);
    }

    #[test]
    fn remove_file_prunes_empty_directories_only() {
        let d = tempfile::tempdir().unwrap();
        let a = d.path().join("x/y/a.txt");
        let b = d.path().join("x/b.txt");
        write_file(&tmp_dir(d.path()), &a, b"a", FileKind::Regular).unwrap();
        write_file(&tmp_dir(d.path()), &b, b"b", FileKind::Regular).unwrap();
        assert!(remove_file(d.path(), &a).unwrap());
        assert!(!d.path().join("x/y").exists());
        assert!(b.exists());
        assert!(!remove_file(d.path(), &a).unwrap(), "already gone");
    }

    /// The temp folder is refused when it is a link, also when nothing
    /// before has checked it, and nothing is written behind it.
    #[test]
    fn writing_through_a_linked_temp_folder_is_refused() {
        let d = tempfile::tempdir().unwrap();
        let other = d.path().join("other");
        fs::create_dir(&other).unwrap();
        let tmp = d.path().join("tmp");
        #[cfg(unix)]
        std::os::unix::fs::symlink(&other, &tmp).unwrap();
        #[cfg(windows)]
        assert!(std::process::Command::new("cmd")
            .arg("/c")
            .arg("mklink")
            .arg("/J")
            // cmd takes a `/` in a path for the start of a switch.
            .arg(tmp.components().collect::<std::path::PathBuf>())
            .arg(other.components().collect::<std::path::PathBuf>())
            .status()
            .unwrap()
            .success());
        let abs = d.path().join("wc/a.txt");
        let e = write_file(&tmp, &abs, b"a", FileKind::Regular).unwrap_err();
        assert!(e.to_string().contains("is a link"), "{e}");
        assert!(!abs.exists());
        assert_eq!(fs::read_dir(&other).unwrap().count(), 0);
    }

    /// Where the disk folds case, a path is one the move touches when it
    /// or a folder of it folds as a removed or written path spelled
    /// otherwise; elsewhere spellings are files apart. Runs on any disk:
    /// the folding is given, not looked up.
    #[test]
    fn a_path_spelled_otherwise_is_the_file_the_move_touches() {
        let touched = ["Read.txt", "Dir/a.txt", "src/x.rs"];
        let folding = SameFile::new(touched.into_iter(), true);
        for p in [
            "read.txt",
            "READ.TXT",
            "dir/a.txt",
            "dir/b.txt",
            "DIR/sub/c.txt",
            "Src/y.rs",
        ] {
            assert!(folding.touches(p), "{p}");
        }
        for p in [
            "Read.txt",
            "Dir/a.txt",
            "Dir/b.txt",
            "src/y.rs",
            "other.txt",
            "dirt/a.txt",
        ] {
            assert!(!folding.touches(p), "{p}");
        }
        // An untracked file is one only under its own path folded.
        assert!(folding.is_one_of("READ.txt"));
        assert!(!folding.is_one_of("dir/b.txt"));
        assert!(!folding.is_one_of("Read.txt"));
        let apart = SameFile::new(touched.into_iter(), false);
        assert!(!apart.is_one_of("read.txt"));
        assert!(!apart.touches("read.txt"));
        assert!(!apart.touches("dir/b.txt"));
    }
}
