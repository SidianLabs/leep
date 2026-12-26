//! Copies of uncommitted work a command is about to discard, kept under
//! `.leep/saved/<N>/` so that `leep saved restore N` brings it back
//! (ADR 0146). Nothing here is sent anywhere: `.leep` is never walked by
//! status, so a kept file cannot be committed, uploaded or cached.
//!
//! An entry is `manifest.json` plus `files/0001`, `files/0002`, ...: the
//! copies are numbered, not named by path, so case folding, long paths and
//! names Windows reserves never matter. It is written in a `tmp-*` folder,
//! each file synced, the manifest last, then renamed into place; only then
//! does the command write. Older leeps (apply, overlay rollbacks) leave
//! `<seconds>-<pid>/` folders of files named by path: they are listed and
//! can be deleted, but never aged out, since they may be the only copy.

use std::collections::BTreeSet;
use std::fs::{self, File, OpenOptions};
use std::io::{Read, Write};
use std::path::{Path, PathBuf};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use leep_core::{ChangesetId, FileKind, Hash};
use serde::{Deserialize, Serialize};

use crate::error::{CliError, Result};
use crate::fmt::one_line;

/// The manifest format this leep writes and reads.
pub const VERSION: u32 = 1;
/// Most entries a working copy keeps; past it the oldest go.
pub const MAX_ENTRIES: usize = 50;
/// Most bytes all entries hold together; past it the oldest go.
pub const MAX_BYTES: u64 = 512 * 1024 * 1024;
/// Largest file kept; a larger one is named, before the first write, as
/// not kept.
pub const MAX_FILE: u64 = 64 * 1024 * 1024;
/// Entries older than this go whenever one is kept or listed.
pub const MAX_AGE: Duration = Duration::from_secs(30 * 24 * 3600);
/// Largest manifest read: one names at most a working copy's files.
const MAX_MANIFEST: u64 = 64 * 1024 * 1024;
/// Where the copies live, inside `.leep`.
pub const DIR: &str = "saved";

/// What the command did to a kept file.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Did {
    Overwrote,
    Deleted,
}

/// A kept file's kind, as the manifest spells it.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Kind {
    Regular,
    Executable,
    Symlink,
}

impl Kind {
    pub fn of(k: FileKind) -> Kind {
        match k {
            FileKind::Regular => Kind::Regular,
            FileKind::Executable => Kind::Executable,
            FileKind::Symlink => Kind::Symlink,
        }
    }

    pub fn file_kind(self) -> FileKind {
        match self {
            Kind::Regular => FileKind::Regular,
            Kind::Executable => FileKind::Executable,
            Kind::Symlink => FileKind::Symlink,
        }
    }
}

/// `.leep/saved/<N>/manifest.json`.
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct Manifest {
    pub version: u32,
    /// Unix seconds when it was kept.
    pub time: u64,
    /// The command's name only: its arguments could hold a message.
    pub command: String,
    pub base: Option<ChangesetId>,
    pub target: Option<ChangesetId>,
    /// The folder the files were in when it is not this working copy:
    /// `workspace remove` keeps a removed workspace's files here.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub folder: Option<String>,
    pub files: Vec<Entry>,
    #[serde(default)]
    pub not_kept: Vec<NotKept>,
}

/// One kept file, stored as `files/<n>` (four digits, from 1).
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct Entry {
    /// The repository path; for a name that is not UTF-8, its lossy form.
    pub path: String,
    /// The raw name as hex, for a name that is not UTF-8.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub raw: Option<String>,
    pub kind: Kind,
    /// The Unix permission bits, where the file system has them.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub mode: Option<u32>,
    pub size: u64,
    pub hash: Hash,
    pub did: Did,
}

/// A file the command discards without a copy, named before it writes.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct NotKept {
    pub path: String,
    pub size: u64,
    pub why: String,
}

/// What a command is about to discard: each path with what it does there.
pub struct Keeping<'a> {
    pub command: &'static str,
    pub base: Option<ChangesetId>,
    pub target: Option<ChangesetId>,
    pub paths: Vec<(&'a str, Did)>,
}

/// What [`keep`] kept, and how each file looked when it was copied, so a
/// command can stop if it changed before its write.
#[derive(Debug, Default)]
pub struct Kept {
    /// The entry's number; `None` when there was nothing to keep.
    pub entry: Option<u64>,
    pub files: Vec<KeptFile>,
    pub not_kept: Vec<NotKept>,
}

#[derive(Debug)]
pub struct KeptFile {
    pub path: String,
    pub size: u64,
    pub mtime_ns: i64,
    pub hash: Hash,
}

impl Kept {
    /// Whether `path` still looks as it did when it was copied: same size,
    /// time and, where it was copied, content. Checked just before the
    /// command writes over it; a path not copied passes.
    pub fn still(&self, root: &Path, path: &str) -> bool {
        let Some(f) = self.files.iter().find(|f| f.path == path) else {
            return true;
        };
        let abs = root.join(path);
        match fs::symlink_metadata(&abs) {
            Ok(md) => {
                md.len() == f.size
                    && crate::status::mtime_ns(&md) == f.mtime_ns
                    && crate::status::read_content(&abs, &md)
                        .is_ok_and(|d| Hash::of_blob(&d) == f.hash)
            }
            Err(_) => false,
        }
    }

    /// The line a command ends with when it kept something.
    pub fn line(&self) -> Option<String> {
        let n = self.entry?;
        let count = self.files.len();
        Some(format!(
            "kept a copy of {count} discarded file{}: leep saved restore {n}",
            if count == 1 { "" } else { "s" }
        ))
    }

    /// The lines naming what is not kept, said before the first write.
    pub fn not_kept_lines(&self) -> Vec<String> {
        self.not_kept
            .iter()
            .map(|n| {
                format!(
                    "not kept: {} ({}, {})",
                    one_line(&n.path),
                    crate::cache_gc::human_bytes(n.size),
                    n.why
                )
            })
            .collect()
    }

    /// The `saved` field of a command's `--json`.
    pub fn json(&self) -> serde_json::Value {
        serde_json::json!({
            "entry": self.entry,
            "files": self.files.iter().map(|f| &f.path).collect::<Vec<_>>(),
            "not_kept": self.not_kept,
        })
    }
}

/// `.leep/saved` of the working copy at `root`.
pub fn dir(root: &Path) -> PathBuf {
    root.join(crate::state::DIR).join(DIR)
}

fn unix_now() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |d| d.as_secs())
}

/// `.leep/saved`, made 0700 if missing; never through a link.
fn open_dir(root: &Path) -> Result<PathBuf> {
    let d = dir(root);
    match fs::symlink_metadata(&d) {
        Ok(md) if md.is_dir() => {}
        Ok(_) => {
            return Err(CliError::user(format!(
                "{} is not a folder, and leep's folder of saved copies is always one; \
                 nothing was changed",
                d.display()
            )))
        }
        Err(_) => make_private_dir(&d)?,
    }
    Ok(d)
}

fn make_private_dir(d: &Path) -> std::io::Result<()> {
    #[cfg(unix)]
    {
        use std::os::unix::fs::DirBuilderExt;
        fs::DirBuilder::new().mode(0o700).create(d)
    }
    #[cfg(not(unix))]
    {
        fs::create_dir(d)
    }
}

fn create_private_file(p: &Path) -> std::io::Result<File> {
    let mut o = OpenOptions::new();
    o.write(true).create_new(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        o.mode(0o600);
    }
    o.open(p)
}

fn sync_dir(d: &Path) {
    // Not every platform can open a folder to sync it; the rename is still
    // atomic, only its durability across a power cut is weaker there.
    if let Ok(f) = File::open(d) {
        let _ = f.sync_all();
    }
}

/// `files/<n>` of an entry.
fn file_name(n: usize) -> String {
    format!("{n:04}")
}

/// A file as it is on disk, read through one open handle, so the size,
/// time and bytes kept belong together.
struct Read1 {
    data: Vec<u8>,
    kind: FileKind,
    mode: Option<u32>,
    size: u64,
    mtime_ns: i64,
}

/// `abs` read for keeping: `Ok(None)` when there is nothing there to keep
/// (missing, or a folder); `Err(size)` when it is over `max`.
fn read_for_keeping(
    abs: &Path,
    max: u64,
) -> std::io::Result<Option<std::result::Result<Read1, u64>>> {
    let md = match fs::symlink_metadata(abs) {
        Ok(md) => md,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(e) => return Err(e),
    };
    if md.is_dir() {
        return Ok(None);
    }
    if md.file_type().is_symlink() {
        let data = fs::read_link(abs)?
            .to_string_lossy()
            .into_owned()
            .into_bytes();
        return Ok(Some(Ok(Read1 {
            size: data.len() as u64,
            data,
            kind: FileKind::Symlink,
            mode: None,
            mtime_ns: crate::status::mtime_ns(&md),
        })));
    }
    if !md.is_file() {
        // A FIFO or a device: never read, as status never reads one.
        return Ok(None);
    }
    let mut f = File::open(abs)?;
    let md = f.metadata()?;
    if md.len() > max {
        return Ok(Some(Err(md.len())));
    }
    let mut data = Vec::with_capacity(md.len() as usize);
    (&mut f).take(max + 1).read_to_end(&mut data)?;
    if data.len() as u64 > max {
        return Ok(Some(Err(data.len() as u64)));
    }
    Ok(Some(Ok(Read1 {
        size: data.len() as u64,
        kind: crate::status::local_kind(&md, None),
        mode: mode_of(&md),
        mtime_ns: crate::status::mtime_ns(&md),
        data,
    })))
}

#[cfg(unix)]
fn mode_of(md: &fs::Metadata) -> Option<u32> {
    use std::os::unix::fs::PermissionsExt;
    Some(md.permissions().mode() & 0o7777)
}

#[cfg(not(unix))]
fn mode_of(_md: &fs::Metadata) -> Option<u32> {
    None
}

/// Keep a copy of every file of `k` that is on disk, before the command
/// writes anything. Files over `max_file` are not kept and named in
/// [`Kept::not_kept`]; so are the largest files of an entry that alone
/// would pass [`MAX_BYTES`]. On any failure nothing is kept, nothing of
/// the working copy was touched, and the error says so; the command must
/// then stop. Older entries are pushed out only after the new one is in
/// place, never the new one itself.
pub fn keep(root: &Path, k: &Keeping, max_file: u64) -> Result<Kept> {
    keep_within(root, k, max_file, MAX_BYTES)
}

fn keep_within(root: &Path, k: &Keeping, max_file: u64, max_bytes: u64) -> Result<Kept> {
    let mut read = Vec::new();
    let mut not_kept = Vec::new();
    let mut seen = BTreeSet::new();
    for (path, did) in &k.paths {
        if !seen.insert(*path) {
            continue;
        }
        let abs = root.join(path);
        match read_for_keeping(&abs, max_file).map_err(|e| could_not(k, &e.to_string()))? {
            None => {}
            Some(Err(size)) => not_kept.push(NotKept {
                path: path.to_string(),
                size,
                why: format!("over {}", crate::cache_gc::human_bytes(max_file)),
            }),
            Some(Ok(r)) => read.push((path.to_string(), *did, r)),
        }
    }
    // An entry alone over the total: the largest files are left out.
    let mut total: u64 = read.iter().map(|(_, _, r)| r.size).sum();
    if total > max_bytes {
        read.sort_by_key(|(_, _, r)| std::cmp::Reverse(r.size));
        let mut i = 0;
        while total > max_bytes && i < read.len() {
            total -= read[i].2.size;
            not_kept.push(NotKept {
                path: read[i].0.clone(),
                size: read[i].2.size,
                why: format!(
                    "the copy would pass {}",
                    crate::cache_gc::human_bytes(max_bytes)
                ),
            });
            i += 1;
        }
        read.drain(..i);
        read.sort_by(|a, b| a.0.cmp(&b.0));
    }
    not_kept.sort_by(|a, b| a.path.cmp(&b.path));
    if read.is_empty() {
        return Ok(Kept {
            entry: None,
            files: Vec::new(),
            not_kept,
        });
    }
    let saved = open_dir(root).map_err(|e| could_not(k, e.message()))?;
    clear_tmp(&saved);
    let tmp = saved.join(format!(
        "tmp-{}-{}",
        std::process::id(),
        TMP_SEQ.fetch_add(1, std::sync::atomic::Ordering::Relaxed)
    ));
    let written = write_entry(&tmp, k, &read, &not_kept).and_then(|()| {
        let n = next_number(&saved);
        let to = saved.join(n.to_string());
        fs::rename(&tmp, &to)?;
        sync_dir(&saved);
        let _ = fs::write(saved.join("last"), n.to_string());
        Ok(n)
    });
    let n = match written {
        Ok(n) => n,
        Err(e) => {
            let _ = fs::remove_dir_all(&tmp);
            return Err(could_not(k, &e.to_string()));
        }
    };
    prune(&saved, Some(n));
    Ok(Kept {
        entry: Some(n),
        files: read
            .into_iter()
            .map(|(path, _, r)| KeptFile {
                hash: Hash::of_blob(&r.data),
                path,
                size: r.size,
                mtime_ns: r.mtime_ns,
            })
            .collect(),
        not_kept,
    })
}

static TMP_SEQ: std::sync::atomic::AtomicUsize = std::sync::atomic::AtomicUsize::new(0);

fn write_entry(
    tmp: &Path,
    k: &Keeping,
    read: &[(String, Did, Read1)],
    not_kept: &[NotKept],
) -> std::io::Result<()> {
    make_private_dir(tmp)?;
    let files = tmp.join("files");
    make_private_dir(&files)?;
    let mut entries = Vec::with_capacity(read.len());
    for (i, (path, did, r)) in read.iter().enumerate() {
        let mut f = create_private_file(&files.join(file_name(i + 1)))?;
        f.write_all(&r.data)?;
        f.sync_all()?;
        entries.push(Entry {
            path: path.clone(),
            raw: None,
            kind: Kind::of(r.kind),
            mode: r.mode,
            size: r.size,
            hash: Hash::of_blob(&r.data),
            did: *did,
        });
    }
    sync_dir(&files);
    let m = Manifest {
        version: VERSION,
        time: unix_now(),
        command: k.command.to_string(),
        base: k.base,
        target: k.target,
        folder: None,
        files: entries,
        not_kept: not_kept.to_vec(),
    };
    let mut f = create_private_file(&tmp.join("manifest.json"))?;
    f.write_all(&serde_json::to_vec_pretty(&m).map_err(std::io::Error::other)?)?;
    f.sync_all()?;
    sync_dir(tmp);
    Ok(())
}

fn could_not(k: &Keeping, why: &str) -> CliError {
    let n = k.paths.len();
    CliError::user(format!(
        "could not keep a copy of the {n} file{} this would discard ({why}); nothing was changed",
        if n == 1 { "" } else { "s" }
    ))
    .with_hint(
        "make room in .leep/saved with `leep saved delete N` (or `--all`), or copy the files \
         elsewhere, then run the command again",
    )
}

/// The next entry number: past every entry there is and every one there
/// was (`last`), so a number printed once never names another entry.
fn next_number(saved: &Path) -> u64 {
    let last = fs::read_to_string(saved.join("last"))
        .ok()
        .and_then(|s| s.trim().parse::<u64>().ok())
        .unwrap_or(0);
    let most = list_numbers(saved).into_iter().max().unwrap_or(0);
    last.max(most) + 1
}

fn list_numbers(saved: &Path) -> Vec<u64> {
    fs::read_dir(saved)
        .into_iter()
        .flatten()
        .filter_map(|e| e.ok())
        .filter_map(|e| entry_number(&e.file_name().to_string_lossy()))
        .collect()
}

/// `N` for an entry folder: digits only, no leading zero.
pub fn entry_number(name: &str) -> Option<u64> {
    (!name.is_empty() && name.bytes().all(|b| b.is_ascii_digit()) && !name.starts_with('0'))
        .then(|| name.parse().ok())
        .flatten()
}

/// `<seconds>-<pid>`, a folder an older leep left.
pub fn is_older(name: &str) -> bool {
    let mut parts = name.split('-');
    let all_digits =
        |s: Option<&str>| s.is_some_and(|s| !s.is_empty() && s.bytes().all(|b| b.is_ascii_digit()));
    all_digits(parts.next()) && all_digits(parts.next()) && parts.next().is_none()
}

/// Remove `tmp-*` folders a killed command left. Run under the working
/// copy's exclusive lock, so no other command is writing one.
pub fn clear_tmp(saved: &Path) {
    for e in fs::read_dir(saved).into_iter().flatten().flatten() {
        if e.file_name().to_string_lossy().starts_with("tmp-") {
            let _ = fs::remove_dir_all(e.path());
        }
    }
}

/// Age out and cap the numbered entries: older than [`MAX_AGE`] first,
/// then the oldest while more than [`MAX_ENTRIES`] or [`MAX_BYTES`].
/// `keep` is never removed. Older leeps' folders are left alone.
pub fn prune(saved: &Path, keep: Option<u64>) -> Vec<u64> {
    let now = unix_now();
    let mut all: Vec<(u64, u64, u64)> = list_numbers(saved)
        .into_iter()
        .map(|n| {
            let m = read_manifest(saved, n).ok();
            let time = m.as_ref().map_or(0, |m| m.time);
            let bytes = m
                .as_ref()
                .map_or(0, |m| m.files.iter().map(|f| f.size).sum());
            (n, time, bytes)
        })
        .collect();
    all.sort();
    let mut gone = Vec::new();
    let remove = |n: u64, gone: &mut Vec<u64>| {
        if fs::remove_dir_all(saved.join(n.to_string())).is_ok() {
            gone.push(n);
        }
    };
    all.retain(|&(n, time, _)| {
        let old = Some(n) != keep && now.saturating_sub(time) > MAX_AGE.as_secs();
        if old {
            remove(n, &mut gone);
        }
        !old
    });
    let mut bytes: u64 = all.iter().map(|e| e.2).sum();
    let mut count = all.len();
    for &(n, _, b) in &all {
        if count <= MAX_ENTRIES && bytes <= MAX_BYTES {
            break;
        }
        if Some(n) == keep {
            continue;
        }
        remove(n, &mut gone);
        count -= 1;
        bytes -= b;
    }
    gone
}

/// The manifest of entry `n`, checked: a manifest on disk is not trusted.
pub fn read_manifest(saved: &Path, n: u64) -> Result<Manifest> {
    let at = saved.join(n.to_string()).join("manifest.json");
    let name = format!("saved/{n}/manifest.json");
    let data = crate::records::read_plain(&at, Some(MAX_MANIFEST))
        .map_err(|e| CliError::user(format!(".leep/{name} cannot be read: {e}")))?;
    let m: Manifest = serde_json::from_slice(&data).map_err(|e| {
        crate::records::refused(&name, "the file", &format!("does not parse ({e})"))
    })?;
    if m.version != VERSION {
        return Err(CliError::user(format!(
            ".leep/{name} is version {}, and this leep reads version {VERSION}",
            m.version
        ))
        .with_hint("a newer leep kept it: use that leep to bring it back"));
    }
    for e in &m.files {
        check_kept_path(&name, &e.path)?;
    }
    Ok(m)
}

/// A kept path names a file of the working copy: relative, no `..`, and
/// never in `.leep` or `.git`.
fn check_kept_path(name: &str, path: &str) -> Result<()> {
    crate::records::check_path(name, "files.path", path)?;
    let first = path
        .split('/')
        .next()
        .unwrap_or_default()
        .to_ascii_lowercase();
    if first == crate::state::DIR || first == ".git" {
        return Err(crate::records::refused(
            name,
            "files.path",
            &format!(
                "names {}, which is inside {first}",
                one_line(&format!("{path:?}"))
            ),
        ));
    }
    Ok(())
}

/// The bytes of file `i` (from 0) of entry `n`, checked against its hash.
pub fn read_file(saved: &Path, n: u64, i: usize, e: &Entry) -> Result<Vec<u8>> {
    let at = saved
        .join(n.to_string())
        .join("files")
        .join(file_name(i + 1));
    let data = crate::records::read_plain(&at, Some(e.size)).map_err(|err| {
        CliError::user(format!(
            "the copy of {} in entry {n} cannot be read: {err}",
            one_line(&e.path)
        ))
    })?;
    if Hash::of_blob(&data) != e.hash {
        return Err(CliError::user(format!(
            "the copy of {} in entry {n} is damaged: it does not hash to what was kept",
            one_line(&e.path)
        )));
    }
    Ok(data)
}

/// What `.leep/saved` holds, for `leep saved`.
pub struct Listing {
    /// Numbered entries, newest first; an unreadable manifest is `Err`.
    pub entries: Vec<(u64, Result<Manifest>)>,
    /// Older leeps' folders, newest first: name, time, files.
    pub older: Vec<(String, u64, usize)>,
}

pub fn list(root: &Path) -> Listing {
    let saved = dir(root);
    let mut numbers = list_numbers(&saved);
    numbers.sort_unstable_by(|a, b| b.cmp(a));
    let entries = numbers
        .into_iter()
        .map(|n| (n, read_manifest(&saved, n)))
        .collect();
    let mut older: Vec<(String, u64, usize)> = fs::read_dir(&saved)
        .into_iter()
        .flatten()
        .flatten()
        .filter_map(|e| {
            let name = e.file_name().to_string_lossy().into_owned();
            if !is_older(&name) || !e.file_type().is_ok_and(|t| t.is_dir()) {
                return None;
            }
            let secs = name.split('-').next()?.parse().ok()?;
            Some((name.clone(), secs, older_files(&saved.join(&name)).len()))
        })
        .collect();
    older.sort_by(|a, b| b.1.cmp(&a.1).then(b.0.cmp(&a.0)));
    Listing { entries, older }
}

/// The files of an older leep's folder, relative, never through a link.
pub fn older_files(d: &Path) -> Vec<String> {
    let mut out = Vec::new();
    let mut todo = vec![(d.to_path_buf(), String::new())];
    while let Some((at, rel)) = todo.pop() {
        for e in fs::read_dir(&at).into_iter().flatten().flatten() {
            let name = e.file_name().to_string_lossy().into_owned();
            let path = if rel.is_empty() {
                name
            } else {
                format!("{rel}/{name}")
            };
            match e.file_type() {
                Ok(t) if t.is_dir() => todo.push((e.path(), path)),
                Ok(_) => out.push(path),
                Err(_) => {}
            }
        }
    }
    out.sort();
    out
}

/// Whether `name` is an older leep's folder in `.leep/saved`.
pub fn older_exists(root: &Path, name: &str) -> bool {
    is_older(name) && fs::symlink_metadata(dir(root).join(name)).is_ok_and(|m| m.is_dir())
}

/// Delete entry `n`, or an older leep's folder.
pub fn delete(root: &Path, which: &str) -> Result<()> {
    let saved = dir(root);
    let ok = entry_number(which).is_some() || is_older(which);
    let at = saved.join(which);
    if !ok || !fs::symlink_metadata(&at).is_ok_and(|m| m.is_dir()) {
        return Err(
            CliError::not_found(format!("no saved copy {}", one_line(which)))
                .with_hint("`leep saved` lists them"),
        );
    }
    fs::remove_dir_all(&at)?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn keeping<'a>(paths: &[&'a str]) -> Keeping<'a> {
        Keeping {
            command: "restore",
            base: None,
            target: None,
            paths: paths.iter().map(|p| (*p, Did::Overwrote)).collect(),
        }
    }

    fn wc() -> tempfile::TempDir {
        let d = tempfile::tempdir().unwrap();
        fs::create_dir(d.path().join(crate::state::DIR)).unwrap();
        d
    }

    #[cfg(unix)]
    fn mode(p: &Path) -> u32 {
        use std::os::unix::fs::PermissionsExt;
        fs::symlink_metadata(p).unwrap().permissions().mode() & 0o7777
    }

    #[test]
    fn a_kept_entry_holds_each_file_with_its_kind_and_reads_back() {
        let d = wc();
        let root = d.path();
        fs::write(root.join("a.txt"), "edited\n").unwrap();
        fs::create_dir(root.join("sub")).unwrap();
        fs::write(root.join("sub/run.sh"), "#!/bin/sh\n").unwrap();
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            fs::set_permissions(root.join("sub/run.sh"), fs::Permissions::from_mode(0o750))
                .unwrap();
            std::os::unix::fs::symlink("a.txt", root.join("link")).unwrap();
        }
        let paths = ["a.txt", "sub/run.sh", "link", "gone.txt", "sub"];
        let kept = keep(root, &keeping(&paths), MAX_FILE).unwrap();
        assert_eq!(kept.entry, Some(1));
        let saved = dir(root);
        let m = read_manifest(&saved, 1).unwrap();
        assert_eq!(m.command, "restore");
        // Missing paths and folders have nothing to keep.
        let names: Vec<&str> = m.files.iter().map(|f| f.path.as_str()).collect();
        #[cfg(unix)]
        assert_eq!(names, ["a.txt", "sub/run.sh", "link"]);
        #[cfg(not(unix))]
        assert_eq!(names, ["a.txt", "sub/run.sh"]);
        for (i, e) in m.files.iter().enumerate() {
            let data = read_file(&saved, 1, i, e).unwrap();
            let want = match e.path.as_str() {
                "a.txt" => b"edited\n".to_vec(),
                "sub/run.sh" => b"#!/bin/sh\n".to_vec(),
                _ => b"a.txt".to_vec(),
            };
            assert_eq!(data, want, "{}", e.path);
        }
        #[cfg(unix)]
        {
            assert_eq!(m.files[1].kind, Kind::Executable);
            assert_eq!(m.files[1].mode, Some(0o750));
            assert_eq!(m.files[2].kind, Kind::Symlink);
            // Readable by the owner only.
            assert_eq!(mode(&saved), 0o700);
            assert_eq!(mode(&saved.join("1")), 0o700);
            assert_eq!(mode(&saved.join("1/manifest.json")), 0o600);
            assert_eq!(mode(&saved.join("1/files/0002")), 0o600);
        }
        assert!(kept.still(root, "a.txt"));
        fs::write(root.join("a.txt"), "changed again\n").unwrap();
        assert!(!kept.still(root, "a.txt"), "a change after the copy shows");
        assert!(kept.still(root, "not-kept.txt"));
        assert_eq!(
            kept.line().unwrap(),
            format!(
                "kept a copy of {} discarded files: leep saved restore 1",
                names.len()
            )
        );
    }

    #[test]
    fn a_file_over_the_limit_is_named_and_not_kept() {
        let d = wc();
        let root = d.path();
        fs::write(root.join("big.bin"), vec![7u8; 100]).unwrap();
        fs::write(root.join("small.txt"), "s").unwrap();
        let kept = keep(root, &keeping(&["big.bin", "small.txt"]), 10).unwrap();
        assert_eq!(kept.not_kept.len(), 1);
        assert_eq!(kept.not_kept[0].path, "big.bin");
        assert_eq!(
            kept.not_kept_lines(),
            ["not kept: big.bin (100 B, over 10 B)"]
        );
        assert_eq!(kept.files.len(), 1);
        let m = read_manifest(&dir(root), kept.entry.unwrap()).unwrap();
        assert_eq!(m.not_kept, kept.not_kept);
        // Nothing small enough: no entry at all, only the names.
        let kept = keep(root, &keeping(&["big.bin"]), 10).unwrap();
        assert_eq!((kept.entry, kept.not_kept.len()), (None, 1));
    }

    #[test]
    fn an_entry_over_the_total_leaves_out_its_largest_files() {
        let d = wc();
        let root = d.path();
        for (name, n) in [("a", 50), ("b", 30), ("c", 20)] {
            fs::write(root.join(name), vec![1u8; n]).unwrap();
        }
        let kept = keep_within(root, &keeping(&["a", "b", "c"]), MAX_FILE, 60).unwrap();
        let names: Vec<&str> = kept.files.iter().map(|f| f.path.as_str()).collect();
        assert_eq!(names, ["b", "c"]);
        assert_eq!(kept.not_kept[0].path, "a");
        assert!(
            kept.not_kept[0].why.contains("would pass"),
            "{:?}",
            kept.not_kept
        );
    }

    #[test]
    fn a_copy_that_cannot_be_written_keeps_nothing_and_says_nothing_changed() {
        let d = wc();
        let root = d.path();
        fs::write(root.join("a.txt"), "x").unwrap();
        // Where the folder should be, a file.
        fs::write(dir(root), "in the way").unwrap();
        let e = keep(root, &keeping(&["a.txt"]), MAX_FILE).unwrap_err();
        assert!(
            e.message().contains("could not keep a copy of the 1 file"),
            "{e}"
        );
        assert!(e.message().ends_with("nothing was changed"), "{e}");
        assert!(e.hint().unwrap().contains("leep saved delete"));
        fs::remove_file(dir(root)).unwrap();
        // A tmp folder a failed or killed keep left goes at the next keep.
        fs::create_dir_all(dir(root).join("tmp-1-1/files")).unwrap();
        keep(root, &keeping(&["a.txt"]), MAX_FILE).unwrap();
        assert!(!dir(root).join("tmp-1-1").exists());
    }

    #[cfg(unix)]
    #[test]
    fn a_link_where_the_folder_goes_is_refused() {
        let d = wc();
        let root = d.path();
        let elsewhere = tempfile::tempdir().unwrap();
        std::os::unix::fs::symlink(elsewhere.path(), dir(root)).unwrap();
        fs::write(root.join("a.txt"), "x").unwrap();
        assert!(keep(root, &keeping(&["a.txt"]), MAX_FILE).is_err());
        assert_eq!(fs::read_dir(elsewhere.path()).unwrap().count(), 0);
    }

    /// Point 5: the new entry is never pushed out, the old go only after
    /// it is in place, and older leeps' folders are never aged out.
    #[test]
    fn the_oldest_entries_go_past_the_limits_but_never_the_new_one() {
        let d = wc();
        let root = d.path();
        fs::write(root.join("a.txt"), "x").unwrap();
        fs::create_dir_all(dir(root).join("1700000000-42/src")).unwrap();
        fs::write(dir(root).join("1700000000-42/src/a.rs"), "old").unwrap();
        for _ in 0..MAX_ENTRIES + 3 {
            keep(root, &keeping(&["a.txt"]), MAX_FILE).unwrap();
        }
        let l = list(root);
        assert_eq!(l.entries.len(), MAX_ENTRIES);
        assert_eq!(l.entries[0].0, MAX_ENTRIES as u64 + 3, "newest first");
        assert_eq!(l.entries.last().unwrap().0, 4);
        assert_eq!(l.older.len(), 1);
        assert_eq!(l.older[0].2, 1);
        // Aged: an entry older than the limit goes, the older folder stays.
        let saved = dir(root);
        let mut m = read_manifest(&saved, 4).unwrap();
        m.time = 1;
        fs::write(
            saved.join("4/manifest.json"),
            serde_json::to_vec(&m).unwrap(),
        )
        .unwrap();
        assert_eq!(prune(&saved, None), [4]);
        assert!(saved.join("1700000000-42").is_dir());
        // `keep` is never removed, even when it is the one too old.
        let mut m = read_manifest(&saved, 5).unwrap();
        m.time = 1;
        fs::write(
            saved.join("5/manifest.json"),
            serde_json::to_vec(&m).unwrap(),
        )
        .unwrap();
        assert!(prune(&saved, Some(5)).is_empty());
    }

    #[test]
    fn a_number_once_given_never_names_another_entry() {
        let d = wc();
        let root = d.path();
        fs::write(root.join("a.txt"), "x").unwrap();
        assert_eq!(
            keep(root, &keeping(&["a.txt"]), MAX_FILE).unwrap().entry,
            Some(1)
        );
        assert_eq!(
            keep(root, &keeping(&["a.txt"]), MAX_FILE).unwrap().entry,
            Some(2)
        );
        delete(root, "2").unwrap();
        assert_eq!(
            keep(root, &keeping(&["a.txt"]), MAX_FILE).unwrap().entry,
            Some(3)
        );
        assert!(delete(root, "2").is_err());
        assert!(delete(root, "../x").is_err());
        assert!(delete(root, "tmp-1-1").is_err());
    }

    /// A manifest from disk is not trusted.
    #[test]
    fn a_manifest_naming_a_path_outside_the_files_is_refused() {
        let d = wc();
        let root = d.path();
        fs::write(root.join("a.txt"), "x").unwrap();
        keep(root, &keeping(&["a.txt"]), MAX_FILE).unwrap();
        let saved = dir(root);
        let good = read_manifest(&saved, 1).unwrap();
        for bad in [
            "../x",
            "/etc/passwd",
            ".leep/state.json",
            ".LEEP/config.json",
            ".git/config",
            "a/../../b",
            "",
        ] {
            let mut m = good.clone();
            m.files[0].path = bad.to_string();
            fs::write(
                saved.join("1/manifest.json"),
                serde_json::to_vec(&m).unwrap(),
            )
            .unwrap();
            assert!(read_manifest(&saved, 1).is_err(), "{bad:?}");
        }
        let mut m = good.clone();
        m.version = VERSION + 1;
        fs::write(
            saved.join("1/manifest.json"),
            serde_json::to_vec(&m).unwrap(),
        )
        .unwrap();
        let e = read_manifest(&saved, 1).unwrap_err();
        assert!(e.hint().unwrap().contains("newer leep"), "{e}");
        // A copy that no longer hashes to what was kept is refused.
        fs::write(
            saved.join("1/manifest.json"),
            serde_json::to_vec(&good).unwrap(),
        )
        .unwrap();
        fs::write(saved.join("1/files/0001"), "y").unwrap();
        let e = read_file(&saved, 1, 0, &good.files[0]).unwrap_err();
        assert!(e.message().contains("damaged"), "{e}");
    }
}
