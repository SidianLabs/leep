//! `leep restore`: discard uncommitted changes to chosen paths, or bring in
//! their content from another revision.
//!
//! Every file is replaced through a temp file and rename, so a path is either
//! untouched or fully restored. Only the paths printed are changed.

use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};
use std::fs;
use std::path::Path;

use clap::Args;
use leep_core::api::FileInfo;
use leep_core::{outln, FileKind, Hash};

use super::{print_json, Ctx};
use crate::error::{naming_discarded, CliError, Result};
use crate::fmt::plural;
use crate::materialize::{clear_tmp, remove_file, tmp_dir, write_file};
use crate::state::normalize_prefix;
use crate::status::{self, mtime_ns, Change, StatusEntry};

#[derive(Args, Debug)]
pub struct RestoreArgs {
    /// Files or directories to restore (relative to the current directory).
    #[arg(required = true)]
    pub paths: Vec<String>,
    /// Take the content from this revision instead of the base; the result
    /// stays an uncommitted change.
    #[arg(short, long)]
    pub source: Option<String>,
    /// Also delete new files (those not in the base) and overwrite them when
    /// `--source` has the path. Without it they are left alone.
    #[arg(long)]
    pub force: bool,
    /// Discard files too large to keep a copy of (over 64 MiB) without one;
    /// without it they stop the restore (ADR 0146).
    #[arg(long)]
    pub discard_unkept: bool,
}

/// Whether [`discard`] keeps a copy of what it throws away first (ADR
/// 0146). There is no default: a stash, which saved the work on the server
/// first, keeps none; every other caller must say.
#[derive(Clone, Copy, Debug)]
pub enum KeepFirst {
    No,
    Yes { discard_unkept: bool },
}

/// What a restore did, by path.
#[derive(Debug, Default, serde::Serialize)]
pub struct Discarded {
    pub restored: Vec<String>,
    pub removed: Vec<String>,
    /// New files left alone because `--force` was not given.
    pub kept: Vec<String>,
    /// The paths of `restored` and `removed` whose uncommitted content (an
    /// edit, a new file) went: nothing else holds it.
    pub discarded: Vec<String>,
    /// Conflicted paths this restore settled: what it wrote is now their
    /// resolution, so `leep resolve` has nothing left to do for them.
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub settled: Vec<String>,
    /// How many of `restored` had been deleted: only their committed
    /// content comes back, which the summary says.
    #[serde(skip)]
    pub were_deleted: usize,
    /// The copy kept of what went (ADR 0146): its entry and the files not
    /// kept. Left out when nothing was kept or named.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub saved: Option<serde_json::Value>,
    #[serde(skip)]
    pub saved_line: Option<String>,
}

impl Discarded {
    fn note_kept(&mut self, kept: &crate::saved::Kept) {
        if kept.entry.is_some() || !kept.not_kept.is_empty() {
            self.saved = Some(kept.json());
        }
        self.saved_line = kept.line();
    }
}

/// Keep a copy of `paths` before the first write of a restore, or nothing
/// with [`KeepFirst::No`].
pub(crate) fn keep_for(
    ctx: &Ctx,
    command: &'static str,
    paths: Vec<(&str, crate::saved::Did)>,
    keep: KeepFirst,
) -> Result<crate::saved::Kept> {
    let KeepFirst::Yes { discard_unkept } = keep else {
        return Ok(crate::saved::Kept::default());
    };
    let k = crate::saved::Keeping {
        command,
        base: ctx.wc.state.base,
        target: ctx.wc.state.base,
        paths,
        in_use: Vec::new(),
    };
    crate::saved::keep_first(
        &ctx.wc.root,
        &k,
        crate::saved::Unkept::Refuse("--discard-unkept"),
        discard_unkept,
    )
}

/// True if `path` is `spec` or below it; the empty spec is the whole tree.
pub fn within(path: &str, spec: &str) -> bool {
    spec.is_empty()
        || path == spec
        || path
            .strip_prefix(spec)
            .is_some_and(|rest| rest.starts_with('/'))
}

/// A user-supplied path as a repository path: relative to the current
/// directory when that is inside the working copy, else to its root.
pub fn repo_spec(ctx: &Ctx, raw: &str) -> Result<String> {
    let root = crate::paths::canonical(&ctx.wc.root).unwrap_or_else(|_| ctx.wc.root.clone());
    let cwd_rel = std::env::current_dir()
        .ok()
        .and_then(|c| crate::paths::canonical(&c).ok())
        .and_then(|c| {
            c.strip_prefix(&root)
                .ok()
                .map(|p| slashed(&p.to_string_lossy()))
        })
        .unwrap_or_default();
    let joined = match std::path::Path::new(raw).strip_prefix(&root) {
        Ok(rel) => slashed(&rel.to_string_lossy()),
        Err(_) if raw.starts_with('/') || std::path::Path::new(raw).is_absolute() => {
            return Err(CliError::user(format!("{raw} is outside the working copy")))
        }
        Err(_) if cwd_rel.is_empty() => slashed(raw),
        Err(_) => format!("{cwd_rel}/{}", slashed(raw)),
    };
    normalize_prefix(
        &join_parts(&joined)
            .ok_or_else(|| CliError::user(format!("{raw} is outside the working copy")))?,
    )
}

/// A local relative path with `/` between components, as repository paths
/// have: on Windows `\` separates them too (`src\main.rs`), and no
/// file name there can hold one.
fn slashed(p: &str) -> String {
    if cfg!(windows) {
        p.replace('\\', "/")
    } else {
        p.to_string()
    }
}

/// `joined` without empty, `.` and `..` components, a `..` taking off the
/// one before it (`src/../docs` is `docs`); `None` if one climbs above the
/// root.
fn join_parts(joined: &str) -> Option<String> {
    let mut parts: Vec<&str> = Vec::new();
    for c in joined.split('/') {
        match c {
            "" | "." => {}
            ".." => {
                parts.pop()?;
            }
            c => parts.push(c),
        }
    }
    Some(parts.join("/"))
}

pub fn check_scope(ctx: &Ctx, spec: &str) -> Result<()> {
    if spec.is_empty() || ctx.wc.in_scope(spec) || ctx.wc.prefixes().iter().any(|p| within(p, spec))
    {
        Ok(())
    } else {
        Err(CliError::user(format!(
            "{spec} is outside this sparse checkout"
        )))
    }
}

pub fn run(ctx: &mut Ctx, args: &RestoreArgs) -> Result<i32> {
    // A write cut off part way leaves a mix: putting files back or taking
    // a side there could remove what is the user's (an ignored file at a
    // path the operation created); its `--abort` or a checkout settles it.
    ctx.refuse_overlaying()?;
    clear_tmp(&ctx.wc.root);
    let specs: Vec<String> = args
        .paths
        .iter()
        .map(|p| repo_spec(ctx, p))
        .collect::<Result<_>>()?;
    for s in &specs {
        check_scope(ctx, s)?;
    }
    let st = status::status(&ctx.wc)?;
    let done = match &args.source {
        None => {
            let picked: Vec<StatusEntry> = st
                .entries
                .iter()
                .filter(|e| specs.iter().any(|s| within(&e.path, s)))
                .cloned()
                .collect();
            if picked.is_empty() {
                for (raw, s) in args.paths.iter().zip(&specs) {
                    let known = ctx.wc.state.files.keys().any(|p| within(p, s))
                        || ctx
                            .wc
                            .abs_for_read(s)
                            .is_some_and(|a| fs::symlink_metadata(a).is_ok());
                    if !known {
                        return Err(CliError::not_found(format!(
                            "{raw} does not match any file"
                        )));
                    }
                }
            }
            let keep = KeepFirst::Yes {
                discard_unkept: args.discard_unkept,
            };
            let mut done = discard(ctx, &picked, args.force, AGAIN, keep)?;
            done.were_deleted = picked
                .iter()
                .filter(|e| e.change == Change::Deleted && done.restored.contains(&e.path))
                .count();
            done
        }
        Some(rev) => from_source(
            ctx,
            rev,
            &specs,
            &st.entries,
            args.force,
            args.discard_unkept,
        )?,
    };
    report(ctx, &done, args.source.as_deref())?;
    Ok(0)
}

/// Put the base content back for each entry. New files (not in the base) are
/// deleted only if `remove_new`. State is saved even when a write fails, so
/// finished work is not mistaken for local edits.
/// `again` ends the hint of a refusal: what to run once the path is clear.
pub fn discard(
    ctx: &mut Ctx,
    entries: &[StatusEntry],
    remove_new: bool,
    again: &str,
    keep: KeepFirst,
) -> Result<Discarded> {
    let mut done = Discarded::default();
    // Fetch first: a network failure must not leave a half-restored tree.
    for e in entries {
        if let Some(f) = ctx.wc.state.files.get(&e.path) {
            crate::materialize::fetch_file(ctx, &e.path, &f.content)?;
        }
    }
    // With `remove_new`, the new files among `entries` go first: the user
    // named them (or stash saved them), so one may stand where a folder is
    // needed, or fill a folder where a file goes. Anything else in the way
    // (an ignored file, a new file the paths do not cover) refuses. The set
    // is what status saw; there is no second look before a removal, so a
    // new file changed since is removed as it is then, as before this
    // check.
    let going: HashSet<&str> = entries
        .iter()
        .filter(|e| remove_new && !ctx.wc.state.files.contains_key(&e.path))
        .map(|e| e.path.as_str())
        .collect();
    let writes: Vec<&str> = entries
        .iter()
        .filter(|e| ctx.wc.state.files.contains_key(&e.path))
        .map(|e| e.path.as_str())
        .collect();
    in_the_way(&ctx.wc, &writes, &going, again)?;
    // What this throws away, kept before the first write; a deleted file,
    // with nothing to keep, is looked at again before its write too.
    // Paths holding only their committed content lose nothing: no copy.
    let mut committed: HashSet<&str> = HashSet::new();
    for e in entries {
        if committed_only(&ctx.wc, e, ctx.wc.state.files.get(&e.path))? {
            committed.insert(e.path.as_str());
        }
    }
    let throws: Vec<(&str, crate::saved::Did)> = entries
        .iter()
        .filter_map(|e| {
            let tracked = ctx.wc.state.files.get(&e.path);
            if committed.contains(e.path.as_str()) {
                None
            } else if tracked.is_some() {
                Some((e.path.as_str(), crate::saved::Did::Overwrote))
            } else {
                remove_new.then_some((e.path.as_str(), crate::saved::Did::Deleted))
            }
        })
        .collect();
    let kept = keep_for(ctx, "restore", throws, keep)?;
    done.note_kept(&kept);
    // Removals first, so a folder they empty is gone before a file is
    // written where it stood.
    let mut order: Vec<&StatusEntry> = entries.iter().collect();
    order.sort_by_key(|e| ctx.wc.state.files.contains_key(&e.path));
    let result = (|| -> Result<()> {
        for e in order {
            let abs = ctx.wc.abs_for_write(&e.path)?;
            crate::materialize::test_hook::before_write(&e.path);
            kept.check(&ctx.wc.root, &e.path)?;
            match ctx.wc.state.files.get(&e.path).cloned() {
                Some(f) => {
                    // No copy was kept of it, so it must still be as seen.
                    if committed.contains(e.path.as_str())
                        && !still(on_disk(&ctx.wc, &e.path)?, Some(Seen::of(&f)))
                    {
                        return Err(CliError::user(format!(
                            "{} changed since it was looked at; it was not written over",
                            crate::fmt::one_line(&e.path)
                        ))
                        .with_hint("run the restore again, which looks at it anew"));
                    }
                    clear_folder(&abs, &e.path)?;
                    let data = ctx.cache.get(&f.content).ok_or_else(|| {
                        CliError::server(format!("blob {} vanished from the cache", f.content))
                    })?;
                    write_file(&tmp_dir(&ctx.wc.root), &abs, &data, f.kind)?;
                    let mtime = mtime_ns(&fs::symlink_metadata(&abs)?);
                    if let Some(s) = ctx.wc.state.files.get_mut(&e.path) {
                        s.mtime_ns = mtime;
                    }
                    settle(ctx, &e.path, &mut done);
                    if e.change != Change::Deleted && !committed.contains(e.path.as_str()) {
                        done.discarded.push(e.path.clone());
                    }
                    done.restored.push(e.path.clone());
                }
                None if remove_new => {
                    remove_file(&ctx.wc.root, &abs)?;
                    settle(ctx, &e.path, &mut done);
                    done.discarded.push(e.path.clone());
                    done.removed.push(e.path.clone());
                }
                None => done.kept.push(e.path.clone()),
            }
        }
        Ok(())
    })();
    let saved = ctx.wc.save_state();
    // Named with the error: the next run cannot see what already went. A
    // stash, which saved it first, says so instead.
    result.map_err(|e| e.with_discarded(done.discarded.clone()))?;
    naming_discarded(saved, &done.discarded)?;
    done.discarded.sort();
    Ok(done)
}

/// What a path holds on disk: a file's content and kind.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct Seen {
    pub content: Hash,
    pub kind: FileKind,
}

impl Seen {
    fn of(f: &crate::state::FileState) -> Seen {
        Seen {
            content: f.content,
            kind: f.kind,
        }
    }

    /// What [`on_disk`] says for a directory: content no file has.
    pub(crate) const DIR: Seen = Seen {
        content: Hash([0xff; 32]),
        kind: FileKind::Regular,
    };
}

/// The error for a path whose look-up failed for another reason than
/// "not found": leep cannot tell what is there, so it does not act as if
/// nothing were.
pub(crate) fn looking_at(path: &str, e: std::io::Error) -> CliError {
    CliError::user(format!(
        "cannot look at {}: {e}",
        crate::fmt::one_line(path)
    ))
    .with_hint("make it and the folders above it readable by you, then run the command again")
}

/// What is at `path` on disk: `None` when nothing is there, and
/// [`Seen::DIR`] for a directory.
pub(crate) fn on_disk(wc: &crate::state::WorkCopy, path: &str) -> Result<Option<Seen>> {
    let Some(abs) = wc.abs_for_read(path) else {
        return Ok(None);
    };
    let md = match fs::symlink_metadata(&abs) {
        Ok(md) => md,
        Err(e) if status::is_absent(&e) => return Ok(None),
        // Not known to be gone: taking it so could write over it.
        Err(e) => return Err(looking_at(path, e)),
    };
    if md.is_dir() {
        return Ok(Some(Seen::DIR));
    }
    let f = status::scan_file(&abs, &md, None)?;
    Ok(Some(Seen {
        content: f.content,
        kind: f.kind,
    }))
}

/// Whether the disk (`disk`, as [`on_disk`] gives it) holds `want`: nothing,
/// or a file with this content and, where the kind is known, this kind. A
/// file system that keeps no modes matches any kind but a link
/// ([`same_kind`](crate::materialize::same_kind)).
pub(crate) fn holds(disk: Option<Seen>, want: Option<(Hash, Option<FileKind>)>) -> bool {
    match (disk, want) {
        (None, None) => true,
        (Some(d), Some((content, kind))) => {
            d.content == content && kind.is_none_or(|k| crate::materialize::same_kind(d.kind, k))
        }
        _ => false,
    }
}

/// Whether a file read from disk as `disk` holds `want`, on a system that
/// keeps file kinds or not ([`crate::materialize::same_kind_where`]).
fn holds_where(disk: Seen, want: &FileInfo, keeps_kinds: bool) -> bool {
    disk.content == want.content
        && crate::materialize::same_kind_where(disk.kind, want.kind, keeps_kinds)
}

/// Whether `q`, a tracked path, is among a `--source` restore's paths:
/// in the revision's files, or tracked within `specs`.
fn candidates_has(
    target: &BTreeMap<String, FileInfo>,
    tracked: &BTreeMap<String, crate::state::FileState>,
    specs: &[String],
    q: &str,
) -> bool {
    target.contains_key(q) || (tracked.contains_key(q) && specs.iter().any(|s| within(q, s)))
}

/// Whether the disk (`now`, as [`on_disk`] gives it) still holds what a
/// plan saw there (`seen`): a folder where nothing was seen passes, as
/// `in_the_way` vetted it and only an empty one is removed.
fn still(now: Option<Seen>, seen: Option<Seen>) -> bool {
    match (now, seen) {
        (Some(Seen::DIR), None) => true,
        (now, Some(s)) if s != Seen::DIR => holds(now, Some((s.content, Some(s.kind)))),
        (now, seen) => now == seen,
    }
}

/// Put each path back as the base has it, or remove it where the base has
/// none, but only while the disk still holds what was seen there (`seen`,
/// as [`on_disk`] gives it): it is looked at again just before it is
/// written, so an edit saved before that last look stops the command there
/// and is kept. One saved between that look and the write of the same
/// path, a window as long as writing one file, is replaced: no look from
/// outside the file system closes it.
/// Every blob is fetched before the first write. `again` is the command
/// that looks anew; `done` is told each path once it is written.
pub(crate) fn put_back_checked(
    ctx: &mut Ctx,
    paths: &[(String, Option<Seen>)],
    again: &str,
    done: &mut dyn FnMut(&str) -> Result<()>,
) -> Result<()> {
    for (p, _) in paths {
        if let Some(f) = ctx.wc.state.files.get(p) {
            crate::materialize::fetch_file(ctx, p, &f.content)?;
        }
    }
    let tmp = tmp_dir(&ctx.wc.root);
    let result = (|| -> Result<()> {
        for (p, seen) in paths {
            let abs = ctx.wc.abs_for_write(p)?;
            crate::materialize::test_hook::before_write(p);
            if on_disk(&ctx.wc, p)? != *seen {
                return Err(CliError::user(format!(
                    "{p} changed since it was looked at; it was not written over"
                ))
                .with_hint(format!("`{again}` looks at it anew and keeps it")));
            }
            match ctx.wc.state.files.get(p).cloned() {
                Some(f) => {
                    let data = ctx.cache.get(&f.content).ok_or_else(|| {
                        CliError::server(format!("blob {} vanished from the cache", f.content))
                    })?;
                    write_file(&tmp, &abs, &data, f.kind)?;
                    let mtime = mtime_ns(&fs::symlink_metadata(&abs)?);
                    if let Some(s) = ctx.wc.state.files.get_mut(p) {
                        s.mtime_ns = mtime;
                    }
                }
                None => {
                    remove_file(&ctx.wc.root, &abs)?;
                }
            }
            done(p)?;
        }
        Ok(())
    })();
    let saved = ctx.wc.save_state();
    result?;
    saved
}

fn from_source(
    ctx: &mut Ctx,
    rev: &str,
    specs: &[String],
    entries: &[StatusEntry],
    force: bool,
    discard_unkept: bool,
) -> Result<Discarded> {
    let id = ctx.remote().resolve(rev)?;
    let mut target: BTreeMap<String, FileInfo> = BTreeMap::new();
    for s in specs {
        let roots = if s.is_empty() {
            ctx.wc.prefixes()
        } else {
            vec![s.clone()]
        };
        for r in roots {
            for f in ctx.client.files(&id, &r)?.files {
                if ctx.wc.in_scope(f.path.as_str()) {
                    target.insert(f.path.to_string(), f);
                }
            }
        }
    }
    let entry_of: BTreeMap<&str, &StatusEntry> =
        entries.iter().map(|e| (e.path.as_str(), e)).collect();
    let candidates: BTreeSet<String> = target
        .keys()
        .cloned()
        .chain(
            ctx.wc
                .state
                .files
                .keys()
                .filter(|p| specs.iter().any(|s| within(p, s)))
                .cloned(),
        )
        .collect();

    // Where the disk ignores case, a tracked file by its folded name: a
    // path found on disk under another spelling of a tracked file is that
    // file, not an ignored one.
    let folded: HashMap<String, &str> = if crate::status::folds_case(&ctx.wc.root) {
        ctx.wc
            .state
            .files
            .keys()
            .map(|q| (q.to_lowercase(), q.as_str()))
            .collect()
    } else {
        HashMap::new()
    };
    // Each path with what the plan saw on disk, looked at again just
    // before its write, and whether that holds work nothing else has.
    let mut plan: Vec<(String, Option<FileInfo>, Option<Seen>, bool)> = Vec::new();
    let mut blocked = Vec::new();
    // A folder there is checked by `in_the_way` below.
    let look =
        |p: &str| -> Result<Option<Seen>> { Ok(on_disk(&ctx.wc, p)?.filter(|d| *d != Seen::DIR)) };
    for p in candidates {
        let want = target.get(&p).cloned();
        let tracked = ctx.wc.state.files.get(&p);
        let entry = entry_of.get(p.as_str());
        let other_spelling = folded
            .get(&p.to_lowercase())
            .copied()
            .filter(|q| *q != p && tracked.is_none() && entry.is_none());
        // What is there; whether writing over it loses work; whether that
        // work is a new file (the user's only copy, refused without
        // `--force`); and whether it was read from disk, not from status.
        let (now, lost, new, from_disk) = match (entry, tracked, other_spelling) {
            (Some(e), _, _) if e.change == Change::Deleted => (None, false, false, false),
            // A conflicted path with nothing on disk: status has no `now`.
            // A conflicted path holding its committed content (a link
            // the merge left as it was) holds nothing uncommitted.
            (Some(e), _, _) if e.now.is_none() => {
                let d = look(&p)?;
                let lost = d.is_some() && d != tracked.map(Seen::of);
                (d, lost, d.is_some() && tracked.is_none(), true)
            }
            (Some(e), _, _) => (
                e.now.as_ref().map(Seen::of),
                !committed_only(&ctx.wc, e, tracked)?,
                tracked.is_none(),
                false,
            ),
            (None, Some(t), _) => (Some(Seen::of(t)), false, false, false),
            // That tracked file goes first in this restore, so nothing is
            // there once it is gone.
            (None, None, Some(q)) if candidates_has(&target, &ctx.wc.state.files, specs, q) => {
                (None, false, false, false)
            }
            // Otherwise this write goes over that file, as status saw it.
            (None, None, Some(q)) => match entry_of.get(q) {
                Some(e) if e.change == Change::Deleted => {
                    let d = look(&p)?;
                    (d, d.is_some(), d.is_some(), true)
                }
                Some(e) => match &e.now {
                    Some(n) => (Some(Seen::of(n)), true, false, false),
                    None => {
                        let d = look(&p)?;
                        (d, d.is_some(), false, true)
                    }
                },
                None => (ctx.wc.state.files.get(q).map(Seen::of), false, false, false),
            },
            // Neither tracked nor listed: an ignored file, if anything.
            (None, None, None) => {
                let d = look(&p)?;
                (d, d.is_some(), d.is_some(), true)
            }
        };
        let same = match (&want, now) {
            (Some(w), Some(n)) if from_disk => holds_where(n, w, cfg!(unix)),
            (Some(w), Some(n)) => w.content == n.content && w.kind == n.kind,
            (None, None) => true,
            _ => false,
        };
        // A conflicted path is still planned, so the restore settles it.
        let conflicted =
            ctx.wc.state.conflicts.contains(&p) || ctx.wc.state.unresolved.contains(&p);
        if same && !conflicted {
            continue;
        }
        if new {
            if want.is_none() {
                continue;
            }
            if !force {
                blocked.push(p.clone());
                continue;
            }
        }
        plan.push((p, want, now, lost));
    }
    if !blocked.is_empty() {
        return Err(CliError::user(format!(
            "would overwrite new file{} ({}); nothing changed. Use --force to replace {}",
            if blocked.len() == 1 { "" } else { "s" },
            blocked.join(", "),
            if blocked.len() == 1 { "it" } else { "them" }
        )));
    }
    // What a folder or file in the way may hold and still go: tracked
    // files this restore removes, unchanged since the base.
    let going: HashSet<&str> = plan
        .iter()
        .filter(|(p, w, _, _)| {
            w.is_none() && ctx.wc.state.files.contains_key(p) && !entry_of.contains_key(p.as_str())
        })
        .map(|(p, _, _, _)| p.as_str())
        .collect();
    let writes: Vec<&str> = plan
        .iter()
        .filter(|(_, w, _, _)| w.is_some())
        .map(|(p, _, _, _)| p.as_str())
        .collect();
    in_the_way(&ctx.wc, &writes, &going, AGAIN)?;
    for (p, w, _, _) in &plan {
        if let Some(w) = w {
            crate::materialize::fetch_file(ctx, p, &w.content)?;
        }
    }
    // Removals first, so a folder they empty is gone before a file is
    // written where it stood.
    plan.sort_by_key(|(_, w, _, _)| w.is_some());

    let mut done = Discarded::default();
    // A path status saw changed, whose content is on disk, holds work this
    // write or removal throws away.
    let throws: Vec<(&str, crate::saved::Did)> = plan
        .iter()
        .filter(|(_, _, _, lost)| *lost)
        .map(|(p, w, _, _)| {
            let did = match w {
                Some(_) => crate::saved::Did::Overwrote,
                None => crate::saved::Did::Deleted,
            };
            (p.as_str(), did)
        })
        .collect();
    let kept = keep_for(ctx, "restore", throws, KeepFirst::Yes { discard_unkept })?;
    done.note_kept(&kept);
    let result = (|| -> Result<()> {
        for (p, want, seen, lost) in &plan {
            let abs = ctx.wc.abs_for_write(p)?;
            crate::materialize::test_hook::before_write(p);
            kept.check(&ctx.wc.root, p)?;
            if !still(on_disk(&ctx.wc, p)?, *seen) {
                return Err(CliError::user(format!(
                    "{} changed since it was looked at; it was not written over",
                    crate::fmt::one_line(p)
                ))
                .with_hint("run the restore again, which looks at it anew"));
            }
            match want {
                Some(w) => {
                    let data = ctx.cache.get(&w.content).ok_or_else(|| {
                        CliError::server(format!("blob {} vanished from the cache", w.content))
                    })?;
                    clear_folder(&abs, p)?;
                    write_file(&tmp_dir(&ctx.wc.root), &abs, &data, w.kind)?;
                    done.restored.push(p.clone());
                }
                None => {
                    remove_file(&ctx.wc.root, &abs)?;
                    done.removed.push(p.clone());
                }
            }
            if *lost {
                done.discarded.push(p.clone());
            }
            settle(ctx, p, &mut done);
        }
        Ok(())
    })();
    let saved = ctx.wc.save_state();
    result.map_err(|e| e.with_discarded(done.discarded.clone()))?;
    naming_discarded(saved, &done.discarded)?;
    done.discarded.sort();
    Ok(done)
}

/// Whether `e` holds exactly its committed content, `tracked`: nothing
/// uncommitted goes when it is written over. A conflict the merge could
/// not mark (a link, a binary file) is left like that, and status lists
/// it with no `now`, so the file is read here.
fn committed_only(
    wc: &crate::state::WorkCopy,
    e: &StatusEntry,
    tracked: Option<&crate::state::FileState>,
) -> Result<bool> {
    let Some(t) = tracked else {
        return Ok(false);
    };
    Ok(match &e.now {
        Some(n) => Seen::of(n) == Seen::of(t),
        None if e.change == Change::Conflicted => on_disk(wc, &e.path)? == Some(Seen::of(t)),
        None => false,
    })
}

/// Take `path` off the conflict lists, noting it when it was on one.
fn settle(ctx: &mut Ctx, path: &str, done: &mut Discarded) {
    let before = ctx.wc.state.conflicts.len() + ctx.wc.state.unresolved.len();
    ctx.wc.state.conflicts.retain(|c| c != path);
    ctx.wc.state.unresolved.retain(|c| c != path);
    if ctx.wc.state.conflicts.len() + ctx.wc.state.unresolved.len() < before {
        done.settled.push(path.to_string());
    }
}

/// The end of a restore's refusal hint.
const AGAIN: &str = "then run the restore again";

/// How many of the files in the way a refusal names.
const NAMED: usize = 5;

/// Refuse before the first write when something stands in the way of
/// `writes`: a file or a link where one needs a folder, or a folder where
/// one goes. Each may stand there only when it holds nothing but files in
/// `going`, which this restore removes first: tracked, unchanged files, or
/// the new files a forced restore or a stash removes. A link is never
/// followed. One lstat a path and a parent, and a walk of a folder in the
/// way.
fn in_the_way(
    wc: &crate::state::WorkCopy,
    writes: &[&str],
    going: &HashSet<&str>,
    again: &str,
) -> Result<()> {
    let mut gone = crate::materialize::Going::new(&wc.root, going);
    for p in writes {
        // A parent that goes first leaves nothing below it to be in the
        // way, and a link there must not be looked through.
        let mut parent_going = false;
        let mut at = 0;
        while let Some(i) = p[at..].find('/') {
            let q = &p[..at + i];
            at += i + 1;
            match fs::symlink_metadata(wc.root.join(q)) {
                Ok(md) if md.is_dir() => {}
                Ok(_) if gone.holds(q) => {
                    parent_going = true;
                    break;
                }
                Ok(md) => {
                    let what = if md.file_type().is_symlink() {
                        "a symbolic link"
                    } else {
                        "a file"
                    };
                    let q = crate::fmt::one_line(q);
                    return Err(CliError::user(format!(
                        "{q} is {what} where {} needs a folder, and it is not tracked as it \
                         stands, so it is not removed; nothing was written or removed",
                        crate::fmt::one_line(p)
                    ))
                    .with_hint(format!("move {q} away, {again}")));
                }
                Err(e) if status::is_absent(&e) => break,
                Err(e) => return Err(looking_at(q, e)),
            }
        }
        wc.abs_for_write_past(p, &|q| going.contains(q))?;
        if parent_going {
            continue;
        }
        let left = left_in_folder(&wc.root.join(p), p, &mut gone)?;
        if !left.is_empty() {
            let p = crate::fmt::one_line(p);
            return Err(CliError::user(format!(
                "{p} is a folder where a file goes, and it holds files that are not tracked \
                 or have changes: {}; nothing was written or removed",
                left.join(", ")
            ))
            .with_hint(format!("move them out of {p}, {again}")));
        }
    }
    Ok(())
}

/// What a folder at `abs` (the working copy's `path`) holds besides the
/// tracked files in `going` and empty folders, as printed: at most
/// [`NAMED`], then "more". Nothing when `abs` is no folder (a link to one
/// is not followed).
fn left_in_folder(
    abs: &Path,
    path: &str,
    going: &mut crate::materialize::Going,
) -> Result<Vec<String>> {
    if !fs::symlink_metadata(abs).is_ok_and(|m| m.is_dir()) {
        return Ok(Vec::new());
    }
    let mut left = Vec::new();
    let mut todo = vec![(
        abs.to_path_buf(),
        Some(path.to_string()),
        crate::fmt::one_line(path),
    )];
    while let Some((dir, key, shown)) = todo.pop() {
        for e in fs::read_dir(&dir)? {
            let e = e?;
            let name = e.file_name();
            let key = match (&key, name.to_str()) {
                (Some(k), Some(n)) => Some(format!("{k}/{n}")),
                _ => None,
            };
            let shown = format!("{shown}/{}", crate::fmt::os_name(&name));
            if e.file_type()?.is_dir() {
                todo.push((e.path(), key, shown));
            } else if !key.as_deref().is_some_and(|k| going.holds(k)) {
                if left.len() == NAMED {
                    left.push("more".to_string());
                    return Ok(left);
                }
                left.push(shown);
            }
        }
    }
    Ok(left)
}

/// Before a file is written at `abs`: a folder there, which [`in_the_way`]
/// found holding only what the removals took, goes with the empty folders
/// below it, deepest first. Only real folders are entered and only
/// `remove_dir` is used, so anything put there since, a link to a folder
/// included, stops it and is kept.
fn clear_folder(abs: &Path, path: &str) -> Result<()> {
    if !fs::symlink_metadata(abs).is_ok_and(|m| m.is_dir()) {
        return Ok(());
    }
    crate::materialize::remove_empty_folders(abs, path).map_err(|e| {
        CliError::user(format!(
            "{} is a folder where a file goes, and it could not be removed ({e}); what is in \
             it is kept",
            crate::fmt::one_line(path)
        ))
    })
}

fn report(ctx: &Ctx, d: &Discarded, source: Option<&str>) -> Result<()> {
    if ctx.json {
        return print_json(d);
    }
    for line in crate::fmt::discarded_lines(&d.discarded) {
        outln!("{line}");
    }
    let said_set: HashSet<&String> = d.discarded.iter().collect();
    let said = |p: &&String| said_set.contains(*p);
    for p in d.restored.iter().filter(|p| !said(p)) {
        outln!("restored {}", crate::fmt::one_line(p));
    }
    for p in d.removed.iter().filter(|p| !said(p)) {
        outln!("removed {}", crate::fmt::one_line(p));
    }
    for p in &d.kept {
        outln!(
            "kept new file {} (use --force to delete it)",
            crate::fmt::one_line(p)
        );
    }
    let from = source.map(|s| format!(" from {s}")).unwrap_or_default();
    if d.restored.is_empty() && d.removed.is_empty() {
        outln!("Nothing to restore{from}");
    } else {
        outln!(
            "Restored {}{from}, removed {}",
            plural(d.restored.len(), "file"),
            plural(d.removed.len(), "file")
        );
    }
    if let Some(line) = settled_line(&d.settled, source) {
        outln!("{line}");
    }
    if let Some(line) = deleted_line(d.were_deleted) {
        outln!("{line}");
    }
    if let Some(line) = &d.saved_line {
        outln!("{line}");
    }
    Ok(())
}

/// That the restore settled conflicts: what it wrote is their resolution,
/// so `leep resolve` would find nothing left.
fn settled_line(paths: &[String], source: Option<&str>) -> Option<String> {
    if paths.is_empty() {
        return None;
    }
    let names: Vec<String> = paths.iter().map(|p| crate::fmt::one_line(p)).collect();
    let (them, it) = match paths.len() {
        1 => (format!("the conflict in {}", names[0]), "it"),
        n => (format!("the {n} conflicts in {}", names.join(", ")), "them"),
    };
    let with = source.map_or("the base version".to_string(), |s| {
        format!("the version in {s}")
    });
    Some(format!(
        "This settles {them}, with {with}; `leep resolve` is not needed for {it}, and the next \
         commit records the resolution."
    ))
}

/// What a restore of deleted files cannot give back. Leep keeps only what
/// was committed: edits made to a file before it was deleted, and new
/// files in a folder removed with it, were never sent anywhere.
fn deleted_line(n: usize) -> Option<String> {
    (n > 0).then(|| {
        let (files, them) = match n {
            1 => ("the deleted file".to_string(), "it"),
            n => (format!("the {n} deleted files"), "them"),
        };
        format!(
            "note: {files} came back as last committed; uncommitted edits to {them}, and new \
             files deleted along with {them}, cannot be recovered"
        )
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    /// An ignored file holding what `--source` would write is left alone
    /// where the system keeps no executable bit, though the revision has
    /// the file executable; where it keeps one, the bit is a difference.
    /// A link found on disk matches only a link.
    #[test]
    fn a_file_read_from_disk_matches_by_content_and_same_kind() {
        let h = Hash::of_blob(b"x\n");
        let want = |kind| FileInfo {
            path: leep_core::RepoPath::new("a").unwrap(),
            content: h,
            kind,
            size: 2,
        };
        let seen = |kind| Seen { content: h, kind };
        assert!(holds_where(
            seen(FileKind::Regular),
            &want(FileKind::Executable),
            false
        ));
        assert!(!holds_where(
            seen(FileKind::Regular),
            &want(FileKind::Executable),
            true
        ));
        // A link found there is a link; a plain file may hold a link's
        // target where links are written as files.
        assert!(!holds_where(
            seen(FileKind::Symlink),
            &want(FileKind::Regular),
            false
        ));
        assert!(holds_where(
            seen(FileKind::Executable),
            &want(FileKind::Executable),
            true
        ));
        let other = Seen {
            content: Hash::of_blob(b"y\n"),
            kind: FileKind::Regular,
        };
        assert!(!holds_where(other, &want(FileKind::Regular), false));
    }

    /// A link to a folder found in a folder being cleared is not entered:
    /// clearing stops, and the link and what it points at are kept.
    #[cfg(unix)]
    #[test]
    fn clearing_a_folder_never_enters_a_link() {
        let d = tempfile::tempdir().unwrap();
        let outside = tempfile::tempdir().unwrap();
        fs::create_dir_all(outside.path().join("deep")).unwrap();
        let abs = d.path().join("a.txt");
        fs::create_dir_all(abs.join("empty")).unwrap();
        std::os::unix::fs::symlink(outside.path(), abs.join("empty/link")).unwrap();
        let e = clear_folder(&abs, "a.txt").unwrap_err();
        assert!(e.to_string().contains("could not be removed"), "{e}");
        assert!(fs::symlink_metadata(abs.join("empty/link")).is_ok());
        assert!(outside.path().join("deep").is_dir());
    }

    #[test]
    fn restoring_deleted_files_says_what_does_not_come_back() {
        assert_eq!(deleted_line(0), None);
        assert_eq!(
            deleted_line(1).unwrap(),
            "note: the deleted file came back as last committed; uncommitted edits to it, and \
             new files deleted along with it, cannot be recovered"
        );
        assert_eq!(
            deleted_line(2).unwrap(),
            "note: the 2 deleted files came back as last committed; uncommitted edits to them, \
             and new files deleted along with them, cannot be recovered"
        );
    }

    #[test]
    fn within_matches_whole_components() {
        assert!(within("a/b.txt", ""));
        assert!(within("a/b.txt", "a"));
        assert!(within("a/b.txt", "a/b.txt"));
        assert!(!within("ab/c.txt", "a"));
        assert!(!within("a", "a/b"));
    }

    #[test]
    fn dot_dot_climbs_but_never_above_the_root() {
        assert_eq!(
            join_parts("crates/cli/../core/./x").as_deref(),
            Some("crates/core/x")
        );
        assert_eq!(join_parts("a/..").as_deref(), Some(""));
        assert_eq!(join_parts("a/../../etc"), None);
    }
}
