//! `leep restore`: discard uncommitted changes to chosen paths, or bring in
//! their content from another revision.
//!
//! Every file is replaced through a temp file and rename, so a path is either
//! untouched or fully restored. Only the paths printed are changed.

use std::collections::{BTreeMap, BTreeSet};
use std::fs;

use clap::Args;
use leep_core::api::FileInfo;
use leep_core::{outln, FileKind, Hash};

use super::{print_json, Ctx};
use crate::error::{CliError, Result};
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
}

/// What a restore did, by path.
#[derive(Debug, Default, serde::Serialize)]
pub struct Discarded {
    pub restored: Vec<String>,
    pub removed: Vec<String>,
    /// New files left alone because `--force` was not given.
    pub kept: Vec<String>,
    /// How many of `restored` had been deleted: only their committed
    /// content comes back, which the summary says.
    #[serde(skip)]
    pub were_deleted: usize,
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
            let mut done = discard(ctx, &picked, args.force)?;
            done.were_deleted = picked
                .iter()
                .filter(|e| e.change == Change::Deleted && done.restored.contains(&e.path))
                .count();
            done
        }
        Some(rev) => from_source(ctx, rev, &specs, &st.entries, args.force)?,
    };
    report(ctx, &done, args.source.as_deref())?;
    Ok(0)
}

/// Put the base content back for each entry. New files (not in the base) are
/// deleted only if `remove_new`. State is saved even when a write fails, so
/// finished work is not mistaken for local edits.
pub fn discard(ctx: &mut Ctx, entries: &[StatusEntry], remove_new: bool) -> Result<Discarded> {
    let mut done = Discarded::default();
    // Fetch first: a network failure must not leave a half-restored tree.
    for e in entries {
        if let Some(f) = ctx.wc.state.files.get(&e.path) {
            ctx.cache.fetch(&ctx.client, &f.content)?;
        }
    }
    let result = (|| -> Result<()> {
        for e in entries {
            let abs = ctx.wc.abs_for_write(&e.path)?;
            match ctx.wc.state.files.get(&e.path).cloned() {
                Some(f) => {
                    let data = ctx.cache.get(&f.content).ok_or_else(|| {
                        CliError::server(format!("blob {} vanished from the cache", f.content))
                    })?;
                    write_file(&tmp_dir(&ctx.wc.root), &abs, &data, f.kind)?;
                    let mtime = mtime_ns(&fs::symlink_metadata(&abs)?);
                    if let Some(s) = ctx.wc.state.files.get_mut(&e.path) {
                        s.mtime_ns = mtime;
                    }
                    ctx.wc.state.conflicts.retain(|c| c != &e.path);
                    ctx.wc.state.unresolved.retain(|c| c != &e.path);
                    done.restored.push(e.path.clone());
                }
                None if remove_new => {
                    remove_file(&ctx.wc.root, &abs)?;
                    ctx.wc.state.conflicts.retain(|c| c != &e.path);
                    ctx.wc.state.unresolved.retain(|c| c != &e.path);
                    done.removed.push(e.path.clone());
                }
                None => done.kept.push(e.path.clone()),
            }
        }
        Ok(())
    })();
    let saved = ctx.wc.save_state();
    result?;
    saved?;
    Ok(done)
}

/// What a path holds on disk: a file's content and kind.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct Seen {
    pub content: Hash,
    pub kind: FileKind,
}

impl Seen {
    /// What [`on_disk`] says for a directory: content no file has.
    pub(crate) const DIR: Seen = Seen {
        content: Hash([0xff; 32]),
        kind: FileKind::Regular,
    };
}

/// What is at `path` on disk: `None` when nothing is there, and
/// [`Seen::DIR`] for a directory.
pub(crate) fn on_disk(wc: &crate::state::WorkCopy, path: &str) -> Result<Option<Seen>> {
    let Some(abs) = wc.abs_for_read(path) else {
        return Ok(None);
    };
    let Ok(md) = fs::symlink_metadata(&abs) else {
        return Ok(None);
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

/// Put each path back as the base has it, or remove it where the base has
/// none, but only while the disk still holds what was seen there (`seen`,
/// as [`on_disk`] gives it): it is looked at again just before it is
/// written, so an edit made since it was looked at is never written over.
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
            ctx.cache.fetch(&ctx.client, &f.content)?;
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

    let mut plan: Vec<(String, Option<FileInfo>)> = Vec::new();
    let mut blocked = Vec::new();
    for p in candidates {
        let want = target.get(&p).cloned();
        let tracked = ctx.wc.state.files.get(&p);
        let entry = entry_of.get(p.as_str());
        let now = match entry {
            Some(e) if e.change == Change::Deleted => None,
            Some(e) => e.now.as_ref().or(tracked),
            None => tracked,
        };
        let same = match (&want, now) {
            (Some(w), Some(n)) => w.content == n.content && w.kind == n.kind,
            (None, None) => true,
            _ => false,
        };
        if same {
            continue;
        }
        // A new file that `--source` would replace is the user's only copy.
        if tracked.is_none() && now.is_some() {
            if want.is_none() {
                continue;
            }
            if !force {
                blocked.push(p.clone());
                continue;
            }
        }
        plan.push((p, want));
    }
    if !blocked.is_empty() {
        return Err(CliError::user(format!(
            "would overwrite new file{} ({}); nothing changed. Use --force to replace {}",
            if blocked.len() == 1 { "" } else { "s" },
            blocked.join(", "),
            if blocked.len() == 1 { "it" } else { "them" }
        )));
    }
    for (_, w) in &plan {
        if let Some(w) = w {
            ctx.cache.fetch(&ctx.client, &w.content)?;
        }
    }

    let mut done = Discarded::default();
    let result = (|| -> Result<()> {
        for (p, want) in &plan {
            let abs = ctx.wc.abs_for_write(p)?;
            match want {
                Some(w) => {
                    let data = ctx.cache.get(&w.content).ok_or_else(|| {
                        CliError::server(format!("blob {} vanished from the cache", w.content))
                    })?;
                    write_file(&tmp_dir(&ctx.wc.root), &abs, &data, w.kind)?;
                    done.restored.push(p.clone());
                }
                None => {
                    remove_file(&ctx.wc.root, &abs)?;
                    done.removed.push(p.clone());
                }
            }
            ctx.wc.state.conflicts.retain(|c| c != p);
            ctx.wc.state.unresolved.retain(|c| c != p);
        }
        Ok(())
    })();
    let saved = ctx.wc.save_state();
    result?;
    saved?;
    Ok(done)
}

fn report(ctx: &Ctx, d: &Discarded, source: Option<&str>) -> Result<()> {
    if ctx.json {
        return print_json(d);
    }
    for p in &d.restored {
        outln!("restored {}", crate::fmt::one_line(p));
    }
    for p in &d.removed {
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
    if let Some(line) = deleted_line(d.were_deleted) {
        outln!("{line}");
    }
    Ok(())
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
