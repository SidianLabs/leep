//! Bring the working directory to a changeset: list files under the sparse
//! prefixes, fetch missing blobs through the cache (in parallel), write, and
//! prune.

use std::collections::{BTreeMap, HashSet};
use std::fs;
use std::path::Path;
use std::time::Duration;

use leep_core::api::FileInfo;
use leep_core::{ChangesetId, FileKind, Hash};

use crate::commands::Ctx;
use crate::error::{CliError, ErrorKind, Result};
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
    }

    ctx.wc.state.conflicts.clear();
    ctx.wc.state.unresolved.clear();
    ctx.wc.state.merge_in_progress = None;
    ctx.wc.state.pick_in_progress = None;
    ctx.wc.state.resolving = None;
    ctx.wc.state.materializing = None;
    ctx.wc.state.base = Some(target);
    Ok(stats)
}

/// Blob downloads in flight at once, unless `LEEP_DOWNLOAD_JOBS` says
/// otherwise. Each download is one small request, so a sequential checkout
/// of many files waits on round trips, not bandwidth.
const DOWNLOAD_JOBS: usize = 16;

/// Tries per blob before a transient failure fails the checkout. One lost
/// connection among thousands of downloads should not throw away the rest.
const DOWNLOAD_ATTEMPTS: u32 = 4;
/// Pause before the first retry of a blob; it doubles for each later one.
const DOWNLOAD_BACKOFF: Duration = Duration::from_millis(250);
/// Longest pause between tries, whatever `Retry-After` asks for.
const MAX_DOWNLOAD_BACKOFF: Duration = Duration::from_secs(10);

/// Bring every blob of `hashes` into the cache, verified, downloading the
/// missing ones up to `LEEP_DOWNLOAD_JOBS` at a time. A download that fails
/// transiently is tried again ([`fetch_retrying`]); any other failure, or
/// the last try's, fails the call (the earliest, in order), and no new
/// download starts after it.
fn fetch_all(ctx: &Ctx, hashes: impl IntoIterator<Item = Hash>) -> Result<()> {
    let mut seen = HashSet::new();
    let unique: Vec<Hash> = hashes.into_iter().filter(|h| seen.insert(*h)).collect();
    let (cache, client) = (&ctx.cache, &ctx.client);
    let jobs = jobs_from_env("LEEP_DOWNLOAD_JOBS", DOWNLOAD_JOBS);
    for_each_parallel(&unique, jobs, |h| {
        fetch_retrying(h, || cache.fetch(client, h).map(drop), std::thread::sleep)
    })
}

/// Run `fetch` for blob `h` up to [`DOWNLOAD_ATTEMPTS`] times while it
/// fails [`transient`]ly, sleeping [`backoff`] between tries. A blob is
/// content-addressed and only read, so asking again cannot do anything
/// twice; nothing is written to the working copy until every blob is in.
fn fetch_retrying(
    h: &Hash,
    mut fetch: impl FnMut() -> Result<()>,
    mut sleep: impl FnMut(Duration),
) -> Result<()> {
    let mut attempt = 1;
    loop {
        match fetch() {
            Err(e) if attempt < DOWNLOAD_ATTEMPTS && transient(&e) => {
                let wait = backoff(attempt, e.retry_after_ms());
                eprintln!(
                    "download of blob {} failed ({}); trying again in {:.1}s ({} of {})",
                    &h.to_hex()[..12],
                    e.message(),
                    wait.as_secs_f64(),
                    attempt + 1,
                    DOWNLOAD_ATTEMPTS
                );
                sleep(wait);
                attempt += 1;
            }
            r => return r,
        }
    }
}

/// A failure another try may not repeat: no answer, a timeout, a 5xx or a
/// 429. Never a 4xx (a missing blob or a refused token stays so) and never
/// bad content, which [`CliError::retryable`] marks as final.
fn transient(e: &CliError) -> bool {
    e.is_retryable()
        && matches!(
            e.kind(),
            ErrorKind::Unreachable
                | ErrorKind::Timeout
                | ErrorKind::Server
                | ErrorKind::RateLimited
        )
}

/// The pause before try `attempt + 1`: the server's `Retry-After` if it
/// gave one, else [`DOWNLOAD_BACKOFF`] doubled per try, plus up to half
/// again at random so parallel downloads that failed together do not all
/// come back together. Capped at [`MAX_DOWNLOAD_BACKOFF`].
fn backoff(attempt: u32, retry_after_ms: Option<u64>) -> Duration {
    let base = match retry_after_ms {
        Some(ms) => Duration::from_millis(ms),
        None => DOWNLOAD_BACKOFF.saturating_mul(1 << (attempt - 1).min(16)),
    };
    let mut b = [0u8; 4];
    let r = match getrandom::fill(&mut b) {
        Ok(()) => f64::from(u32::from_le_bytes(b)) / f64::from(u32::MAX),
        Err(_) => 0.5,
    };
    base.mul_f64(1.0 + r / 2.0).min(MAX_DOWNLOAD_BACKOFF)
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

    /// Run [`fetch_retrying`] over `answers`, one per try; returns the
    /// result, the tries made and the pauses taken.
    fn retried(answers: Vec<Result<()>>) -> (Result<()>, usize, Vec<Duration>) {
        let mut answers = answers.into_iter();
        let mut tries = 0;
        let mut pauses = Vec::new();
        let r = fetch_retrying(
            &Hash::of_blob(b"x"),
            || {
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
            ErrorKind::RateLimited,
        ] {
            let (r, tries, pauses) = retried(vec![err(kind), Ok(())]);
            assert!(r.is_ok(), "{kind:?}");
            assert_eq!((tries, pauses.len()), (2, 1), "{kind:?}");
        }
    }

    #[test]
    fn a_lasting_failure_gives_up_after_the_last_try() {
        let answers = (0..DOWNLOAD_ATTEMPTS).map(|_| err(ErrorKind::Unreachable));
        let (r, tries, pauses) = retried(answers.collect());
        assert_eq!(r.unwrap_err().kind(), ErrorKind::Unreachable);
        assert_eq!(tries, DOWNLOAD_ATTEMPTS as usize);
        assert_eq!(pauses.len(), DOWNLOAD_ATTEMPTS as usize - 1);
        assert!(pauses.windows(2).all(|w| w[0] < w[1]), "{pauses:?}");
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

    #[test]
    fn backoff_doubles_takes_retry_after_and_is_capped() {
        for attempt in 1..=3 {
            let base = DOWNLOAD_BACKOFF * (1 << (attempt - 1));
            let w = backoff(attempt, None);
            assert!(w >= base && w <= base.mul_f64(1.5), "{attempt}: {w:?}");
        }
        let w = backoff(1, Some(2000));
        assert!(w >= Duration::from_secs(2) && w <= Duration::from_secs(3));
        assert_eq!(backoff(1, Some(60_000)), MAX_DOWNLOAD_BACKOFF);
        assert_eq!(backoff(40, None), MAX_DOWNLOAD_BACKOFF);
    }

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
