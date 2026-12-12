//! Bring the working directory to a changeset: list files under the sparse
//! prefixes, fetch missing blobs through the cache (in parallel), write, and
//! prune.

use std::collections::{BTreeMap, HashSet};
use std::fs;
use std::io::IsTerminal;
use std::path::Path;

use leep_core::api::FileInfo;
use leep_core::{ChangesetId, FileKind, Hash};

use crate::commands::Ctx;
use crate::error::{CliError, Result};
use crate::snapshot::{for_each_parallel, jobs_from_env};
use crate::state::FileState;
use crate::status::{self, scan_file, Change};

#[derive(Debug, Default, PartialEq, Eq)]
pub struct Stats {
    pub written: usize,
    pub removed: usize,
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
    let result = run(ctx, target, force);
    let saved = ctx.wc.save_state();
    let stats = result?;
    saved?;
    Ok(stats)
}

fn run(ctx: &mut Ctx, target: ChangesetId, force: bool) -> Result<Stats> {
    let listing = list_files(ctx, &target)?;
    let resuming = ctx.wc.state.materializing == Some(target);
    let dirty: HashSet<String> = if force || resuming {
        let entries = status::status(&ctx.wc)?.entries;
        if !force {
            // A run cut off part-way leaves each file as it was or as the
            // target has it; anything else was edited since.
            for e in &entries {
                let want = listing.get(&e.path).map(|f| f.content);
                if e.change == Change::Added && want.is_none() {
                    continue; // the user's own new file; not touched
                }
                if e.now.as_ref().map(|n| n.content) != want {
                    return Err(CliError::user(format!(
                        "{} has local changes that finishing the interrupted checkout \
                         would overwrite (use --force)",
                        e.path
                    )));
                }
            }
        }
        entries.into_iter().map(|e| e.path).collect()
    } else {
        HashSet::new()
    };

    let stale: Vec<String> = ctx
        .wc
        .state
        .files
        .keys()
        .filter(|p| !listing.contains_key(*p))
        .cloned()
        .collect();
    let mut todo: Vec<(&String, &FileInfo)> = Vec::new();
    for (path, info) in &listing {
        let current = ctx.wc.state.files.get(path);
        let up_to_date = current.is_some_and(|c| c.content == info.content && c.kind == info.kind);
        if !up_to_date || dirty.contains(path) {
            todo.push((path, info));
        }
    }

    // Everything that can fail without touching the disk happens first.
    for path in &stale {
        ctx.wc.abs_for_write(path)?;
    }
    for (path, info) in &todo {
        let abs = ctx.wc.abs_for_write(path)?;
        if !force && !ctx.wc.state.files.contains_key(*path) {
            check_not_in_the_way(&abs, path, &info.content)?;
        }
    }
    fetch_all(ctx, todo.iter().map(|(_, info)| info.content))?;
    if !stale.is_empty() || !todo.is_empty() {
        ctx.wc.state.materializing = Some(target);
        ctx.wc.save_state()?;
    }

    let mut stats = Stats::default();
    for path in stale {
        let abs = ctx.wc.abs_for_write(&path)?;
        match fs::remove_file(&abs) {
            Ok(()) => stats.removed += 1,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
            Err(e) => return Err(e.into()),
        }
        prune_empty_dirs(&ctx.wc.root, &abs);
        ctx.wc.state.files.remove(&path);
    }

    let progress = Progress::new(todo.len(), std::io::stderr().is_terminal());
    for (path, info) in todo {
        let abs = ctx.wc.abs_for_write(path)?;
        let data = ctx.cache.fetch(&ctx.client, &info.content)?;
        write_file(&abs, &data, info.kind)?;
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

    ctx.wc.state.conflicts.clear();
    ctx.wc.state.unresolved.clear();
    ctx.wc.state.merge_in_progress = None;
    ctx.wc.state.pick_in_progress = None;
    ctx.wc.state.resolving = None;
    ctx.wc.state.materializing = None;
    ctx.wc.state.base = Some(target);
    Ok(stats)
}

/// A checkout writing more files than this shows its progress.
const PROGRESS_MIN_FILES: usize = 200;

/// One `checking out N/M files` line on stderr, redrawn in place, for a
/// checkout of more than `PROGRESS_MIN_FILES` files when stderr is a
/// terminal (as `term` decides for stdout); otherwise silent, so scripts and
/// `--json` output stay clean. The line is cleared when dropped, on success
/// or error alike.
struct Progress {
    total: usize,
    step: usize,
    on: bool,
}

impl Progress {
    fn new(total: usize, stderr_is_tty: bool) -> Self {
        Self {
            total,
            step: (total / 100).max(1),
            on: stderr_is_tty && total > PROGRESS_MIN_FILES,
        }
    }

    /// The redraw for `done` files, at most about a hundred per checkout.
    fn line(&self, done: usize) -> Option<String> {
        (self.on && (done.is_multiple_of(self.step) || done == self.total))
            .then(|| format!("\r\x1b[Kchecking out {done}/{} files", self.total))
    }

    fn tick(&self, done: usize) {
        if let Some(l) = self.line(done) {
            eprint!("{l}");
        }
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
/// of many files waits on round trips, not bandwidth.
const DOWNLOAD_JOBS: usize = 16;

/// Bring every blob of `hashes` into the cache, verified, downloading the
/// missing ones up to `LEEP_DOWNLOAD_JOBS` at a time. Any failed download
/// fails the call (the earliest, in order), and no new one starts after it.
fn fetch_all(ctx: &Ctx, hashes: impl IntoIterator<Item = Hash>) -> Result<()> {
    let mut seen = HashSet::new();
    let unique: Vec<Hash> = hashes.into_iter().filter(|h| seen.insert(*h)).collect();
    let (cache, client) = (&ctx.cache, &ctx.client);
    let jobs = jobs_from_env("LEEP_DOWNLOAD_JOBS", DOWNLOAD_JOBS);
    for_each_parallel(&unique, jobs, |h| cache.fetch(client, h).map(drop))
}

pub(crate) fn check_not_in_the_way(abs: &Path, path: &str, content: &Hash) -> Result<()> {
    let Ok(md) = fs::symlink_metadata(abs) else {
        return Ok(());
    };
    if md.is_file() && Hash::of_blob(&fs::read(abs)?) == *content {
        return Ok(());
    }
    Err(CliError::user(format!(
        "untracked file {path} would be overwritten (use --force)"
    )))
}

pub(crate) fn prune_empty_dirs(root: &Path, file: &Path) {
    let mut dir = file.parent();
    while let Some(d) = dir {
        if d == root || fs::remove_dir(d).is_err() {
            break;
        }
        dir = d.parent();
    }
}

/// Write one file with the right type and mode. The bytes go to a sibling
/// temp file that is renamed into place, so a crash or full disk never leaves
/// a half-written file where the user's content was.
pub fn write_file(abs: &Path, data: &[u8], kind: FileKind) -> Result<()> {
    if let Some(parent) = abs.parent() {
        fs::create_dir_all(parent)?;
    }
    let name = abs
        .file_name()
        .map(|n| n.to_string_lossy().into_owned())
        .unwrap_or_default();
    let tmp = abs.with_file_name(format!(".{name}.leep-tmp-{}", std::process::id()));
    let _ = fs::remove_file(&tmp);
    let staged = match kind {
        FileKind::Symlink => make_symlink(data, &tmp),
        FileKind::Regular | FileKind::Executable => fs::write(&tmp, data)
            .map_err(Into::into)
            .and_then(|()| set_exec(&tmp, kind == FileKind::Executable)),
    };
    staged
        .and_then(|()| fs::rename(&tmp, abs).map_err(Into::into))
        .inspect_err(|_| {
            let _ = fs::remove_file(&tmp);
        })
}

/// Remove a file (a missing one is fine) and any directories it leaves empty.
pub fn remove_file(root: &Path, abs: &Path) -> Result<bool> {
    let removed = match fs::remove_file(abs) {
        Ok(()) => true,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => false,
        Err(e) => return Err(e.into()),
    };
    prune_empty_dirs(root, abs);
    Ok(removed)
}

#[cfg(unix)]
fn make_symlink(target: &[u8], abs: &Path) -> Result<()> {
    let t = String::from_utf8_lossy(target).into_owned();
    std::os::unix::fs::symlink(t, abs)?;
    Ok(())
}

#[cfg(not(unix))]
fn make_symlink(target: &[u8], abs: &Path) -> Result<()> {
    fs::write(abs, target)?;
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
    use super::*;

    #[test]
    fn write_file_replaces_atomically_and_leaves_no_temp() {
        let d = tempfile::tempdir().unwrap();
        let f = d.path().join("sub/f.txt");
        write_file(&f, b"one", FileKind::Regular).unwrap();
        write_file(&f, b"two", FileKind::Executable).unwrap();
        assert_eq!(fs::read(&f).unwrap(), b"two");
        let names: Vec<_> = fs::read_dir(d.path().join("sub"))
            .unwrap()
            .map(|e| e.unwrap().file_name())
            .collect();
        assert_eq!(names, ["f.txt"], "no temp file left behind");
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
            write_file(&link, b"new", FileKind::Regular).unwrap();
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
        assert!(write_file(&f, b"x", FileKind::Regular).is_err());
        assert!(f.is_dir());
        assert_eq!(fs::read_dir(d.path()).unwrap().count(), 1, "temp removed");
    }

    #[test]
    fn progress_shows_only_for_big_checkouts_on_a_terminal() {
        assert_eq!(Progress::new(868, false).line(868), None, "not a terminal");
        assert_eq!(Progress::new(200, true).line(200), None, "small checkout");
        let p = Progress::new(868, true);
        assert_eq!(
            p.line(344).as_deref(),
            Some("\r\x1b[Kchecking out 344/868 files")
        );
        assert_eq!(p.line(345), None, "throttled between steps");
        assert!(p.line(868).unwrap().ends_with("868/868 files"));
        std::mem::forget(p); // no clear-line escape in test output
    }

    #[test]
    fn remove_file_prunes_empty_directories_only() {
        let d = tempfile::tempdir().unwrap();
        let a = d.path().join("x/y/a.txt");
        let b = d.path().join("x/b.txt");
        write_file(&a, b"a", FileKind::Regular).unwrap();
        write_file(&b, b"b", FileKind::Regular).unwrap();
        assert!(remove_file(d.path(), &a).unwrap());
        assert!(!d.path().join("x/y").exists());
        assert!(b.exists());
        assert!(!remove_file(d.path(), &a).unwrap(), "already gone");
    }
}
