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
//! An entry that cannot be read is treated the same way.

use std::collections::{BTreeMap, BTreeSet};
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
/// Largest entry number leep gives or reads; a larger `last` is ignored.
const MAX_NUMBER: u64 = 999_999_999_999;
/// Where the copies live, inside `.leep`.
pub const DIR: &str = "saved";
/// Files synced at once when an entry is written.
const SYNC_JOBS: usize = 8;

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

impl Entry {
    /// The permission bits to write back: only `rwx` for each class, with
    /// the executable bits taken from the kind, not from the number.
    pub fn write_mode(&self) -> Option<u32> {
        let m = self.mode? & 0o777;
        Some(match self.kind {
            Kind::Executable => m | 0o100 | ((m & 0o044) >> 2),
            _ => m & !0o111,
        })
    }
}

/// A file the command discards without a copy, named before it writes.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct NotKept {
    pub path: String,
    pub size: u64,
    pub why: String,
}

/// What a command is about to discard: each path with what it does there.
/// A path with nothing on disk is fine: it is looked at again before the
/// write like the others.
pub struct Keeping<'a> {
    pub command: &'static str,
    pub base: Option<ChangesetId>,
    pub target: Option<ChangesetId>,
    pub paths: Vec<(&'a str, Did)>,
    /// Entries the command reads from while it keeps this one: never
    /// pushed out by the keep (`leep saved restore N --force`).
    pub in_use: Vec<u64>,
}

/// How a path looked when a command kept what it discards.
#[derive(Clone, Debug, PartialEq, Eq)]
enum Was {
    /// Nothing there.
    Absent,
    /// A folder: nothing of it is kept, and nothing is written there.
    Folder,
    /// Not a file or a link (a FIFO, a device): never read.
    Special,
    /// Kept: these bytes, at this size and time. `exec` is the file's
    /// executable bit, where the file system has one: a chmod changes
    /// neither size, time nor bytes.
    Copied {
        size: u64,
        mtime_ns: i64,
        hash: Hash,
        exec: Option<bool>,
    },
    /// Named as not kept.
    NotKept {
        size: u64,
        mtime_ns: i64,
        exec: Option<bool>,
    },
}

/// What [`Kept::look`] finds at a path just before the command writes it.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Look {
    /// As it was when copied: the copy holds it.
    Kept,
    /// As it was, and named as not kept: nothing holds it.
    NotKept,
    /// As it was, with nothing there to keep (no file, a folder).
    NothingToKeep,
    /// Changed since: writing would throw away what nothing holds.
    Changed,
    /// Not among the paths the command named.
    NotNamed,
}

/// What [`keep`] kept, and how each path looked then, so that a command
/// can stop if one changed before its write.
#[derive(Debug, Default)]
pub struct Kept {
    /// The entry's number; `None` when there was nothing to keep.
    pub entry: Option<u64>,
    pub files: Vec<KeptFile>,
    pub not_kept: Vec<NotKept>,
    /// Older entries the new one pushed out.
    pub aged_out: Vec<u64>,
    /// The folder the files were read from when it is not this working
    /// copy (a removed workspace): they come back with `--to`.
    pub folder: Option<String>,
    was: BTreeMap<String, Was>,
}

#[derive(Debug)]
pub struct KeptFile {
    pub path: String,
    pub size: u64,
    pub hash: Hash,
}

impl Kept {
    /// How `path` looks now against how it looked when it was kept.
    pub fn look(&self, root: &Path, path: &str) -> Look {
        let Some(was) = self.was.get(path) else {
            return Look::NotNamed;
        };
        let now = match look_at(root, path) {
            Ok(now) => now,
            Err(_) => return Look::Changed,
        };
        match (was, now) {
            // A folder holds no bytes of its own (its files are paths of
            // their own), and the command may empty and remove it first.
            (Was::Absent | Was::Folder, Now::Absent | Now::Folder) => Look::NothingToKeep,
            (Was::Special, Now::Special) => Look::NothingToKeep,
            (
                Was::Copied {
                    size,
                    mtime_ns,
                    hash,
                    ..
                },
                Now::Link(t),
            ) => match *size == t.len() as u64 && Hash::of_blob(&t) == *hash {
                true if *mtime_ns == t_mtime(root, path) => Look::Kept,
                _ => Look::Changed,
            },
            (
                Was::Copied {
                    size,
                    mtime_ns,
                    hash,
                    exec,
                },
                Now::File {
                    size: s,
                    mtime_ns: m,
                    exec: x,
                },
            ) => {
                let same = *size == s
                    && *mtime_ns == m
                    && *exec == x
                    && hash_file(&root.join(path), *size).is_ok_and(|h| h == *hash);
                match same {
                    true => Look::Kept,
                    false => Look::Changed,
                }
            }
            (
                Was::NotKept {
                    size,
                    mtime_ns,
                    exec,
                },
                Now::File {
                    size: s,
                    mtime_ns: m,
                    exec: x,
                },
            ) if *size == s && *mtime_ns == m && *exec == x => Look::NotKept,
            (Was::NotKept { size, mtime_ns, .. }, Now::Link(t))
                if *size == t.len() as u64 && *mtime_ns == t_mtime(root, path) =>
            {
                Look::NotKept
            }
            _ => Look::Changed,
        }
    }

    /// [`Kept::look`] as the error that stops a command before it writes
    /// over a path changed since it was kept. A path the command did not
    /// name passes: its own checks cover it.
    pub fn check(&self, root: &Path, path: &str) -> Result<()> {
        if self.look(root, path) != Look::Changed {
            return Ok(());
        }
        Err(CliError::user(format!(
            "{} changed after leep kept a copy of what it held; it was not written over",
            one_line(path)
        ))
        .with_hint(match self.entry {
            Some(n) => format!(
                "the copy is entry {n} (`leep saved show {n}`); run the command again to keep \
                 the file as it is now"
            ),
            None => "run the command again to keep the file as it is now".to_string(),
        }))
    }

    /// What a command ends with when it kept something: the entry, then
    /// the entries it pushed out, if any, on a line of their own.
    pub fn line(&self) -> Option<String> {
        let n = self.entry?;
        let count = self.files.len();
        let s = if count == 1 { "" } else { "s" };
        let kept = match &self.folder {
            Some(f) => format!(
                "kept a copy of {count} file{s} of {}: leep saved restore {n} --to DIR",
                one_line(f)
            ),
            None => format!("kept a copy of {count} discarded file{s}: leep saved restore {n}"),
        };
        Some(match aged_out_line(&self.aged_out) {
            Some(gone) => format!("{kept}\n{gone}"),
            None => kept,
        })
    }

    /// The lines naming what is not kept, said before the first write.
    pub fn not_kept_lines(&self) -> Vec<String> {
        self.not_kept.iter().map(not_kept_line).collect()
    }

    /// The `saved` field of a command's `--json`.
    pub fn json(&self) -> serde_json::Value {
        serde_json::json!({
            "entry": self.entry,
            "files": self.files.iter().map(|f| &f.path).collect::<Vec<_>>(),
            "not_kept": self.not_kept,
            "aged_out": self.aged_out,
            "folder": self.folder,
        })
    }
}

/// `aged out: N, M (...)` for entries [`prune`] removed; `None` for none.
pub fn aged_out_line(gone: &[u64]) -> Option<String> {
    if gone.is_empty() {
        return None;
    }
    let names: Vec<String> = gone.iter().map(u64::to_string).collect();
    Some(format!(
        "aged out: saved {} {} (older than 30 days, or past 50 copies or 512 MiB)",
        if gone.len() == 1 { "copy" } else { "copies" },
        names.join(", ")
    ))
}

/// What this run kept, for an error after the keep to name: the
/// [`Kept::json`] and [`Kept::line`] of the last entry written.
static KEPT_THIS_RUN: std::sync::Mutex<Option<(serde_json::Value, String)>> =
    std::sync::Mutex::new(None);

/// The entry this run kept, if any: a command that fails after its keep
/// names it with the error, wherever it fails ([`crate::error::CliError::with_saved`]).
pub fn kept_this_run() -> Option<(serde_json::Value, String)> {
    KEPT_THIS_RUN.lock().ok()?.clone()
}

/// `not kept: PATH (SIZE, why)`, escaped.
pub fn not_kept_line(n: &NotKept) -> String {
    format!(
        "not kept: {} ({}, {})",
        one_line(&n.path),
        crate::cache_gc::human_bytes(n.size),
        one_line(&n.why)
    )
}

/// What is at a path now, looked at without following a link.
enum Now {
    Absent,
    Folder,
    Special,
    Link(Vec<u8>),
    File {
        size: u64,
        mtime_ns: i64,
        exec: Option<bool>,
    },
}

fn look_at(root: &Path, path: &str) -> std::io::Result<Now> {
    // Through a linked folder nothing is read: the command refuses there.
    if crate::state::linked_parent(root, path) {
        return Ok(Now::Absent);
    }
    let abs = root.join(path);
    let md = match fs::symlink_metadata(&abs) {
        Ok(md) => md,
        Err(e) if crate::status::is_absent(&e) => return Ok(Now::Absent),
        Err(e) => return Err(e),
    };
    Ok(if md.is_dir() {
        Now::Folder
    } else if md.file_type().is_symlink() {
        Now::Link(link_bytes(&abs)?)
    } else if md.is_file() {
        Now::File {
            size: md.len(),
            mtime_ns: crate::status::mtime_ns(&md),
            exec: mode_of(&md).map(|m| m & 0o111 != 0),
        }
    } else {
        Now::Special
    })
}

fn t_mtime(root: &Path, path: &str) -> i64 {
    fs::symlink_metadata(root.join(path)).map_or(i64::MIN, |md| crate::status::mtime_ns(&md))
}

/// A link's target as bytes; on Unix the raw bytes.
fn link_bytes(abs: &Path) -> std::io::Result<Vec<u8>> {
    let t = fs::read_link(abs)?;
    #[cfg(unix)]
    {
        use std::os::unix::ffi::OsStringExt;
        Ok(t.into_os_string().into_vec())
    }
    #[cfg(not(unix))]
    {
        Ok(t.to_string_lossy().into_owned().into_bytes())
    }
}

/// The hash of the regular file at `abs`, read in pieces without following
/// a link; an error if it is not `size` bytes.
fn hash_file(abs: &Path, size: u64) -> std::io::Result<Hash> {
    let f = crate::records::open_nofollow(abs, OpenOptions::new().read(true))?;
    let mut h = Hash::blob_hasher();
    let n = copy_hashing(f, &mut std::io::sink(), &mut h, size)?;
    if n != size {
        return Err(std::io::Error::other("the file changed size"));
    }
    Ok(h.finish())
}

/// Copy `from` to `to` in pieces, hashing them, and stop with an error
/// past `max` bytes.
fn copy_hashing(
    mut from: impl Read,
    to: &mut impl Write,
    h: &mut leep_core::hash::BlobHasher,
    max: u64,
) -> std::io::Result<u64> {
    let mut buf = vec![0u8; 64 * 1024];
    let mut n: u64 = 0;
    loop {
        let got = match from.read(&mut buf) {
            Ok(0) => return Ok(n),
            Ok(got) => got,
            Err(e) if e.kind() == std::io::ErrorKind::Interrupted => continue,
            Err(e) => return Err(e),
        };
        n = n.saturating_add(got as u64);
        if n > max {
            return Err(std::io::Error::other(format!(
                "it grew past {}",
                crate::cache_gc::human_bytes(max)
            )));
        }
        h.update(&buf[..got]);
        to.write_all(&buf[..got])?;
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

fn not_a_folder(d: &Path) -> CliError {
    CliError::user(format!(
        "{} is not a folder, and leep's folder of saved copies is always one; nothing was \
         changed",
        d.display()
    ))
    .with_hint("move it out of .leep, then run the command again")
}

/// `.leep/saved` if it is there, refused when it is a link or not a
/// folder: every reader and writer opens it through here, so nothing is
/// listed, read or deleted through a link.
pub fn open_dir(root: &Path) -> Result<Option<PathBuf>> {
    let d = dir(root);
    match fs::symlink_metadata(&d) {
        Ok(md) if md.is_dir() => Ok(Some(d)),
        Ok(_) => Err(not_a_folder(&d)),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(None),
        Err(e) => Err(e.into()),
    }
}

/// [`open_dir`], made 0700 if missing.
fn open_or_make(root: &Path) -> Result<PathBuf> {
    match open_dir(root)? {
        Some(d) => Ok(d),
        None => {
            let d = dir(root);
            make_private_dir(&d)?;
            Ok(d)
        }
    }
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

#[cfg(unix)]
fn mode_of(md: &fs::Metadata) -> Option<u32> {
    use std::os::unix::fs::PermissionsExt;
    Some(md.permissions().mode() & 0o777)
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
/// place, never the new one itself nor one of `k.in_use`.
pub fn keep(root: &Path, k: &Keeping, max_file: u64) -> Result<Kept> {
    keep_within(root, k, max_file, MAX_BYTES)
}

fn keep_within(root: &Path, k: &Keeping, max_file: u64, max_bytes: u64) -> Result<Kept> {
    plan(root, k, max_file, max_bytes)?.write(root, root, k, None)
}

/// What a command does when files are too large to keep.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Unkept {
    /// Stop before anything is written, naming the flag that discards them
    /// without a copy: for commands that need no `--force` to discard.
    Refuse(&'static str),
    /// Name them and go on: the command was forced.
    GoOn,
}

/// Keep a copy of what `k` discards before the command's first write, as
/// [`keep`] does with the usual limits. Files too large to keep are named
/// on stderr before anything is written, or, with [`Unkept::Refuse`] and
/// `discard_unkept` unset, stop the command with nothing kept or changed.
/// A file that grows past the limit while it is copied stops the command
/// in either case: it was not named before.
pub fn keep_first(root: &Path, k: &Keeping, unkept: Unkept, discard_unkept: bool) -> Result<Kept> {
    let plan = plan(root, k, MAX_FILE, MAX_BYTES)?;
    if let (Unkept::Refuse(flag), false) = (unkept, discard_unkept) {
        if !plan.not_kept.is_empty() {
            return Err(too_large(&plan.not_kept, flag));
        }
    }
    for n in &plan.not_kept {
        eprintln!("{}", not_kept_line(n));
    }
    plan.write(root, root, k, None)
}

/// A copy of what is about to go with a whole folder (`workspace remove`):
/// the files of `k`, read below `from`, kept in the entries of the working
/// copy at `root` with `folder` recorded, so they come back with
/// `leep saved restore N --to DIR`. Files too large are named on stderr
/// and the command goes on (it was forced). `also` are files the caller
/// chose not to keep and names itself; the manifest records them too.
pub fn keep_folder(
    from: &Path,
    root: &Path,
    folder: String,
    k: &Keeping,
    also: Vec<NotKept>,
) -> Result<Kept> {
    let mut plan = plan(from, k, MAX_FILE, MAX_BYTES)?;
    for n in &plan.not_kept {
        eprintln!("{}", not_kept_line(n));
    }
    plan.not_kept.extend(also);
    plan.not_kept.sort_by(|a, b| a.path.cmp(&b.path));
    plan.write(from, root, k, Some(folder))
}

fn too_large(not_kept: &[NotKept], flag: &str) -> CliError {
    let n = not_kept.len();
    let names: Vec<String> = not_kept
        .iter()
        .take(5)
        .map(|f| {
            format!(
                "{} ({}, {})",
                one_line(&f.path),
                crate::cache_gc::human_bytes(f.size),
                one_line(&f.why)
            )
        })
        .collect();
    let more = if n > 5 {
        format!(" and {} more", n - 5)
    } else {
        String::new()
    };
    let (them, are) = match n {
        1 => ("it", "1 file this would discard is".to_string()),
        n => ("them", format!("{n} files this would discard are")),
    };
    CliError::user(format!(
        "{are} too large to keep a copy of: {}{more}; nothing was changed",
        names.join(", ")
    ))
    .with_hint(format!(
        "copy {them} elsewhere first, or pass {flag} to discard {them} without a copy"
    ))
}

/// One file to copy, as its lstat found it.
struct Planned {
    path: String,
    did: Did,
    /// A link's target bytes; `None` for a regular file.
    link: Option<Vec<u8>>,
    size: u64,
    mtime_ns: i64,
    exec: Option<bool>,
}

/// What [`plan`] decided from sizes alone, before anything is read.
struct Plan {
    copy: Vec<Planned>,
    /// A file that grows past this while it is copied fails the keep.
    max_file: u64,
    not_kept: Vec<NotKept>,
    was: BTreeMap<String, Was>,
}

/// Look at each path of `k` (lstat, never through a link) and decide by
/// size what is kept: nothing is read or written yet, so a refusal for
/// files too large costs nothing.
fn plan(root: &Path, k: &Keeping, max_file: u64, max_bytes: u64) -> Result<Plan> {
    let mut copy = Vec::new();
    let mut not_kept = Vec::new();
    let mut was = BTreeMap::new();
    let mut seen = BTreeSet::new();
    for (path, did) in &k.paths {
        if !seen.insert(*path) {
            continue;
        }
        let now = look_at(root, path).map_err(|e| could_not(k, &e.to_string(), false))?;
        let w = match now {
            Now::Absent => Was::Absent,
            Now::Folder => Was::Folder,
            Now::Special => Was::Special,
            Now::Link(t) => {
                let mtime_ns = t_mtime(root, path);
                let size = t.len() as u64;
                if std::str::from_utf8(&t).is_err() {
                    not_kept.push(NotKept {
                        path: path.to_string(),
                        size,
                        why: "a link whose target is not UTF-8".to_string(),
                    });
                    Was::NotKept {
                        size,
                        mtime_ns,
                        exec: None,
                    }
                } else {
                    copy.push(Planned {
                        path: path.to_string(),
                        did: *did,
                        size,
                        mtime_ns,
                        exec: None,
                        link: Some(t),
                    });
                    continue;
                }
            }
            Now::File {
                size,
                mtime_ns,
                exec,
            } if size > max_file => {
                not_kept.push(NotKept {
                    path: path.to_string(),
                    size,
                    why: format!("over {}", crate::cache_gc::human_bytes(max_file)),
                });
                Was::NotKept {
                    size,
                    mtime_ns,
                    exec,
                }
            }
            Now::File {
                size,
                mtime_ns,
                exec,
            } => {
                copy.push(Planned {
                    path: path.to_string(),
                    did: *did,
                    size,
                    mtime_ns,
                    exec,
                    link: None,
                });
                continue;
            }
        };
        was.insert(path.to_string(), w);
    }
    // An entry alone over the total: the largest files are left out.
    let mut total = copy.iter().fold(0u64, |t, p| t.saturating_add(p.size));
    if total > max_bytes {
        copy.sort_by_key(|p| std::cmp::Reverse(p.size));
        let mut i = 0;
        while total > max_bytes && i < copy.len() {
            total = total.saturating_sub(copy[i].size);
            not_kept.push(NotKept {
                path: copy[i].path.clone(),
                size: copy[i].size,
                why: format!(
                    "the copy would pass {}",
                    crate::cache_gc::human_bytes(max_bytes)
                ),
            });
            was.insert(
                copy[i].path.clone(),
                Was::NotKept {
                    size: copy[i].size,
                    mtime_ns: copy[i].mtime_ns,
                    exec: copy[i].exec,
                },
            );
            i += 1;
        }
        copy.drain(..i);
        copy.sort_by(|a, b| a.path.cmp(&b.path));
    }
    not_kept.sort_by(|a, b| a.path.cmp(&b.path));
    Ok(Plan {
        copy,
        max_file,
        not_kept,
        was,
    })
}

impl Plan {
    /// Copy the planned files into a new entry, then push out old ones;
    /// see [`keep`].
    fn write(self, from: &Path, root: &Path, k: &Keeping, folder: Option<String>) -> Result<Kept> {
        let Plan {
            copy,
            max_file,
            not_kept,
            mut was,
        } = self;
        if copy.is_empty() {
            return Ok(Kept {
                entry: None,
                files: Vec::new(),
                not_kept,
                aged_out: Vec::new(),
                folder,
                was,
            });
        }
        let saved = open_or_make(root).map_err(|e| could_not(k, e.message(), e.is_disk_full()))?;
        clear_tmp(&saved);
        let tmp = saved.join(format!(
            "tmp-{}-{}",
            std::process::id(),
            TMP_SEQ.fetch_add(1, std::sync::atomic::Ordering::Relaxed)
        ));
        let written = write_entry(from, &tmp, k, folder.as_deref(), &copy, max_file, &not_kept)
            .and_then(|entries| {
                let n = next_number(&saved)?;
                fs::rename(&tmp, saved.join(n.to_string()))?;
                sync_dir(&saved);
                write_last(&saved, n);
                Ok((n, entries))
            });
        let (n, entries) = match written {
            Ok(w) => w,
            Err(e) => {
                let _ = fs::remove_dir_all(&tmp);
                return Err(could_not(k, &e.to_string(), crate::error::disk_full(&e)));
            }
        };
        let mut in_use = k.in_use.clone();
        in_use.push(n);
        let aged_out = prune(&saved, &in_use);
        let mut files = Vec::with_capacity(entries.len());
        for (e, mtime_ns) in entries {
            was.insert(
                e.path.clone(),
                Was::Copied {
                    size: e.size,
                    mtime_ns,
                    hash: e.hash,
                    exec: e.mode.map(|m| m & 0o111 != 0),
                },
            );
            files.push(KeptFile {
                path: e.path,
                size: e.size,
                hash: e.hash,
            });
        }
        let kept = Kept {
            entry: Some(n),
            files,
            not_kept,
            aged_out,
            folder,
            was,
        };
        if let (Ok(mut last), Some(line)) = (KEPT_THIS_RUN.lock(), kept.line()) {
            *last = Some((kept.json(), line));
        }
        Ok(kept)
    }
}

static TMP_SEQ: std::sync::atomic::AtomicUsize = std::sync::atomic::AtomicUsize::new(0);

/// Write the entry's files and manifest into `tmp`; each file's entry
/// with the time it had when it was opened. A file that changed kind or
/// grew past [`MAX_FILE`] since it was looked at fails the whole entry.
fn write_entry(
    root: &Path,
    tmp: &Path,
    k: &Keeping,
    folder: Option<&str>,
    copy: &[Planned],
    max_file: u64,
    not_kept: &[NotKept],
) -> std::io::Result<Vec<(Entry, i64)>> {
    make_private_dir(tmp)?;
    let files = tmp.join("files");
    make_private_dir(&files)?;
    let mut entries = Vec::with_capacity(copy.len());
    let mut names = Vec::with_capacity(copy.len());
    for (i, p) in copy.iter().enumerate() {
        let name = files.join(file_name(i + 1));
        let mut out = create_private_file(&name)?;
        let (kind, mode, size, hash, mtime_ns) = match &p.link {
            Some(t) => {
                out.write_all(t)?;
                (Kind::Symlink, None, p.size, Hash::of_blob(t), p.mtime_ns)
            }
            None => {
                let abs = root.join(&p.path);
                let f = crate::records::open_nofollow(&abs, OpenOptions::new().read(true))?;
                let md = f.metadata()?;
                if !md.is_file() {
                    return Err(std::io::Error::other(format!(
                        "{} is no longer a file",
                        one_line(&p.path)
                    )));
                }
                let mut h = Hash::blob_hasher();
                let size = copy_hashing(&f, &mut out, &mut h, max_file).map_err(|e| {
                    std::io::Error::new(e.kind(), format!("{}: {e}", one_line(&p.path)))
                })?;
                let kind = Kind::of(crate::status::local_kind(&md, None));
                (
                    kind,
                    mode_of(&md),
                    size,
                    h.finish(),
                    crate::status::mtime_ns(&md),
                )
            }
        };
        drop(out);
        names.push(name);
        if i == 0 {
            // For the kill tests: during the copy, before the manifest.
            crate::materialize::test_hook::before_write(".leep/saved");
        }
        entries.push((
            Entry {
                path: p.path.clone(),
                raw: None,
                kind,
                mode,
                size,
                hash,
                did: p.did,
            },
            mtime_ns,
        ));
    }
    sync_files(&names)?;
    sync_dir(&files);
    let m = Manifest {
        version: VERSION,
        time: unix_now(),
        command: k.command.to_string(),
        base: k.base,
        target: k.target,
        folder: folder.map(str::to_string),
        files: entries.iter().map(|(e, _)| e.clone()).collect(),
        not_kept: not_kept.to_vec(),
    };
    let mut f = create_private_file(&tmp.join("manifest.json"))?;
    f.write_all(&serde_json::to_vec_pretty(&m).map_err(std::io::Error::other)?)?;
    f.sync_all()?;
    sync_dir(tmp);
    Ok(entries)
}

/// Sync the written copies, several at a time: one by one, a full flush
/// each (macOS), thousands of small files would take long.
fn sync_files(names: &[PathBuf]) -> std::io::Result<()> {
    crate::snapshot::for_each_parallel(names, SYNC_JOBS, |p| {
        let f = OpenOptions::new().write(true).open(p)?;
        f.sync_all()?;
        Ok(())
    })
    .map_err(|e| std::io::Error::other(e.message().to_string()))
}

fn could_not(k: &Keeping, why: &str, full: bool) -> CliError {
    let n = k.paths.len();
    let e = CliError::user(format!(
        "could not keep a copy of the {n} file{} this would discard ({why}); nothing was changed",
        if n == 1 { "" } else { "s" }
    ));
    // Deleting saved copies helps only when space is what ran out.
    if full {
        e.with_hint(
            "make room: delete saved copies with `leep saved delete N` (or `--all`), or copy \
             the files elsewhere, then run the command again",
        )
    } else {
        e.with_hint("copy the files elsewhere, then run the command again")
    }
}

/// The next entry number: past every entry there is and every one there
/// was (`last`), so a number printed once never names another entry. An
/// absurd `last` is ignored.
fn next_number(saved: &Path) -> std::io::Result<u64> {
    let last = fs::read_to_string(saved.join("last"))
        .ok()
        .and_then(|s| s.trim().parse::<u64>().ok())
        .filter(|n| *n <= MAX_NUMBER)
        .unwrap_or(0);
    let most = list_numbers(saved).into_iter().max().unwrap_or(0);
    last.max(most)
        .checked_add(1)
        .filter(|n| *n <= MAX_NUMBER)
        .ok_or_else(|| std::io::Error::other("no entry number is left"))
}

/// Record `n` as given, through a temporary file and a rename. Best
/// effort: the folders alone also keep numbers from being given twice
/// while their entries are there.
fn write_last(saved: &Path, n: u64) {
    let tmp = saved.join(format!("last.tmp-{}", std::process::id()));
    let ok = fs::write(&tmp, n.to_string()).and_then(|()| fs::rename(&tmp, saved.join("last")));
    if ok.is_err() {
        let _ = fs::remove_file(&tmp);
    }
}

fn list_numbers(saved: &Path) -> Vec<u64> {
    fs::read_dir(saved)
        .into_iter()
        .flatten()
        .filter_map(|e| e.ok())
        .filter(|e| e.file_type().is_ok_and(|t| t.is_dir()))
        .filter_map(|e| entry_number(&e.file_name().to_string_lossy()))
        .collect()
}

/// `N` for an entry folder: digits only, no leading zero, not absurd.
pub fn entry_number(name: &str) -> Option<u64> {
    (!name.is_empty() && name.bytes().all(|b| b.is_ascii_digit()) && !name.starts_with('0'))
        .then(|| name.parse().ok())
        .flatten()
        .filter(|n| *n <= MAX_NUMBER)
}

/// `<seconds>-<pid>`, a folder an older leep left.
pub fn is_older(name: &str) -> bool {
    let mut parts = name.split('-');
    let all_digits =
        |s: Option<&str>| s.is_some_and(|s| !s.is_empty() && s.bytes().all(|b| b.is_ascii_digit()));
    all_digits(parts.next()) && all_digits(parts.next()) && parts.next().is_none()
}

/// Take the folder `at` in `.leep/saved` out of the list, then delete it.
/// It is renamed to a `tmp-` name first, so an entry is whole or gone,
/// never half there: a delete that fails part way (a file it may not
/// remove) leaves a `tmp-` folder, which [`clear_tmp`] tries again at the
/// next keep. An error means the rename failed and the entry is untouched.
pub fn discard(at: &Path) -> std::io::Result<()> {
    let saved = at.parent().unwrap_or(Path::new("."));
    let tmp = saved.join(format!(
        "tmp-{}-{}",
        std::process::id(),
        TMP_SEQ.fetch_add(1, std::sync::atomic::Ordering::Relaxed)
    ));
    fs::rename(at, &tmp)?;
    let _ = fs::remove_dir_all(&tmp);
    Ok(())
}

/// Remove `tmp-*` folders and `last.tmp-*` files a killed command left,
/// in `saved` as [`open_dir`] gave it. Run under the working copy's
/// exclusive lock, so no other command is writing one.
pub fn clear_tmp(saved: &Path) {
    for e in fs::read_dir(saved).into_iter().flatten().flatten() {
        let name = e.file_name().to_string_lossy().into_owned();
        let Ok(t) = e.file_type() else { continue };
        if name.starts_with("tmp-") && t.is_dir() {
            let _ = fs::remove_dir_all(e.path());
        } else if name.starts_with("last.tmp-") && !t.is_dir() {
            let _ = fs::remove_file(e.path());
        }
    }
}

/// Age out and cap the numbered entries, in `saved` as [`open_dir`] gave
/// it: older than [`MAX_AGE`] first, then the oldest while more than
/// [`MAX_ENTRIES`] or [`MAX_BYTES`]. No entry of `keep` is removed, nor
/// is an entry that cannot be read ([`check_entry`]): it may be the only
/// copy, and only `leep saved delete` removes it. Sizes are taken from the
/// files on disk. Older leeps' folders are left alone. Entries go by
/// [`discard`], so none is ever left half removed.
pub fn prune(saved: &Path, keep: &[u64]) -> Vec<u64> {
    let now = unix_now();
    let mut all: Vec<(u64, u64, u64)> = list_numbers(saved)
        .into_iter()
        .filter_map(|n| {
            let m = check_entry(saved, n).ok()?;
            let bytes = m.files.iter().fold(0u64, |t, f| t.saturating_add(f.size));
            Some((n, m.time, bytes))
        })
        .collect();
    all.sort();
    let mut gone = Vec::new();
    // Only what went counts: an entry that could not be taken out of the
    // list still holds its bytes, so the limits are not met by it.
    let remove = |n: u64, gone: &mut Vec<u64>| -> bool {
        let went = discard(&saved.join(n.to_string())).is_ok();
        if went {
            gone.push(n);
        }
        went
    };
    all.retain(|&(n, time, _)| {
        let old = !keep.contains(&n) && now.saturating_sub(time) > MAX_AGE.as_secs();
        !(old && remove(n, &mut gone))
    });
    let mut bytes = all.iter().fold(0u64, |t, e| t.saturating_add(e.2));
    let mut count = all.len();
    for &(n, _, b) in &all {
        if count <= MAX_ENTRIES && bytes <= MAX_BYTES {
            break;
        }
        if keep.contains(&n) || !remove(n, &mut gone) {
            continue;
        }
        count -= 1;
        bytes = bytes.saturating_sub(b);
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
    check_no_nesting(&name, &m.files)?;
    Ok(m)
}

/// No kept path lies below another: a link kept as `x` and a file as
/// `x/y` would write the file through the link. Names are compared
/// exactly: a file `Build` beside a folder `build/` is an honest copy on a
/// disk that keeps case. Where the disk ignores case, `--to` makes links
/// after files, so such a link fails as already there, and a restore in
/// place never writes through a link.
fn check_no_nesting(name: &str, files: &[Entry]) -> Result<()> {
    let all: std::collections::HashSet<&str> = files.iter().map(|e| e.path.as_str()).collect();
    for e in files {
        for (i, _) in e.path.match_indices('/') {
            if all.contains(&e.path[..i]) {
                return Err(crate::records::refused(
                    name,
                    "files.path",
                    &format!(
                        "names {} below {}, another path of the same copy",
                        one_line(&format!("{:?}", e.path)),
                        one_line(&format!("{:?}", &e.path[..i]))
                    ),
                ));
            }
        }
    }
    Ok(())
}

/// [`read_manifest`], and each copy a plain file of the size the manifest
/// gives: an entry that fails is never pruned.
pub fn check_entry(saved: &Path, n: u64) -> Result<Manifest> {
    let m = read_manifest(saved, n)?;
    let files = saved.join(n.to_string()).join("files");
    for (i, e) in m.files.iter().enumerate() {
        let ok = fs::symlink_metadata(files.join(file_name(i + 1)))
            .is_ok_and(|md| md.is_file() && md.len() == e.size);
        if !ok {
            return Err(CliError::user(format!(
                "the copy of {} in entry {n} is missing or not the size its manifest gives",
                one_line(&e.path)
            )));
        }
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

fn copy_path(saved: &Path, n: u64, i: usize) -> PathBuf {
    saved
        .join(n.to_string())
        .join("files")
        .join(file_name(i + 1))
}

fn damaged(n: u64, e: &Entry) -> CliError {
    CliError::user(format!(
        "the copy of {} in entry {n} is damaged: it does not hash to what was kept",
        one_line(&e.path)
    ))
}

/// Check file `i` (from 0) of entry `n` against its hash, reading it in
/// pieces: nothing of it is held.
pub fn verify_file(saved: &Path, n: u64, i: usize, e: &Entry) -> Result<()> {
    match hash_file(&copy_path(saved, n, i), e.size) {
        Ok(h) if h == e.hash => Ok(()),
        Ok(_) => Err(damaged(n, e)),
        Err(err) => Err(CliError::user(format!(
            "the copy of {} in entry {n} cannot be read: {err}",
            one_line(&e.path)
        ))),
    }
}

/// The bytes of file `i` (from 0) of entry `n`, checked against its hash.
pub fn read_file(saved: &Path, n: u64, i: usize, e: &Entry) -> Result<Vec<u8>> {
    let data =
        crate::records::read_plain(&copy_path(saved, n, i), Some(e.size)).map_err(|err| {
            CliError::user(format!(
                "the copy of {} in entry {n} cannot be read: {err}",
                one_line(&e.path)
            ))
        })?;
    if Hash::of_blob(&data) != e.hash {
        return Err(damaged(n, e));
    }
    Ok(data)
}

/// What `.leep/saved` holds, for `leep saved`.
pub struct Listing {
    /// Numbered entries, newest first; one that cannot be read is `Err`.
    pub entries: Vec<(u64, Result<Manifest>)>,
    /// Older leeps' folders, newest first: name, time, files.
    pub older: Vec<(String, u64, usize)>,
}

pub fn list(root: &Path) -> Result<Listing> {
    let Some(saved) = open_dir(root)? else {
        return Ok(Listing {
            entries: Vec::new(),
            older: Vec::new(),
        });
    };
    let mut numbers = list_numbers(&saved);
    numbers.sort_unstable_by(|a, b| b.cmp(a));
    let entries = numbers
        .into_iter()
        .map(|n| (n, check_entry(&saved, n)))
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
    Ok(Listing { entries, older })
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
pub fn older_exists(root: &Path, name: &str) -> Result<bool> {
    let Some(saved) = open_dir(root)? else {
        return Ok(false);
    };
    Ok(is_older(name) && fs::symlink_metadata(saved.join(name)).is_ok_and(|m| m.is_dir()))
}

/// Delete entry `n`, or an older leep's folder, by [`discard`]: what a
/// failed delete leaves is no longer a copy, and the next keep removes it.
pub fn delete(root: &Path, which: &str) -> Result<()> {
    discard(&deletable(root, which)?)?;
    Ok(())
}

/// The folder of copy `which` (a number, or an older copy's name), checked
/// to be one, so a command naming several finds each before it deletes any.
pub fn deletable(root: &Path, which: &str) -> Result<PathBuf> {
    let missing = || {
        CliError::not_found(format!("no saved copy {}", one_line(which)))
            .with_hint("`leep saved` lists them")
    };
    let Some(saved) = open_dir(root)? else {
        return Err(missing());
    };
    let ok = entry_number(which).is_some() || is_older(which);
    let at = saved.join(which);
    if !ok || !fs::symlink_metadata(&at).is_ok_and(|m| m.is_dir()) {
        return Err(missing());
    }
    Ok(at)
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
            in_use: Vec::new(),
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
        assert_eq!(kept.look(root, "a.txt"), Look::Kept);
        fs::write(root.join("a.txt"), "changed again\n").unwrap();
        assert_eq!(
            kept.look(root, "a.txt"),
            Look::Changed,
            "a change after the copy shows"
        );
        assert!(kept.check(root, "a.txt").is_err());
        assert_eq!(kept.look(root, "not-named.txt"), Look::NotNamed);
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
        // Not a matter of space: deleting saved copies would not help.
        assert!(!e.hint().unwrap().contains("leep saved delete"), "{e:?}");
        let k = keeping(&["a.txt"]);
        let full = could_not(&k, "no space left on device", true);
        assert!(full.hint().unwrap().contains("leep saved delete N"));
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
        let l = list(root).unwrap();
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
        assert_eq!(prune(&saved, &[]), [4]);
        assert!(saved.join("1700000000-42").is_dir());
        // `keep` is never removed, even when it is the one too old.
        let mut m = read_manifest(&saved, 5).unwrap();
        m.time = 1;
        fs::write(
            saved.join("5/manifest.json"),
            serde_json::to_vec(&m).unwrap(),
        )
        .unwrap();
        assert!(prune(&saved, &[5]).is_empty());
    }

    /// An entry that will not go is not counted as gone: the next ones go
    /// in its place, so the limit holds.
    #[cfg(unix)]
    #[test]
    fn an_entry_whose_files_will_not_go_leaves_no_half_entry() {
        use std::os::unix::fs::PermissionsExt;
        let d = wc();
        let root = d.path();
        fs::write(root.join("a.txt"), "x").unwrap();
        for _ in 0..MAX_ENTRIES {
            keep(root, &keeping(&["a.txt"]), MAX_FILE).unwrap();
        }
        let saved = dir(root);
        let stuck = saved.join("1/files");
        fs::set_permissions(&stuck, fs::Permissions::from_mode(0o555)).unwrap();
        if fs::write(stuck.join("probe"), "").is_ok() {
            fs::set_permissions(&stuck, fs::Permissions::from_mode(0o755)).unwrap();
            eprintln!(
                "skipped: {} is still writable (running as root?)",
                stuck.display()
            );
            return;
        }
        let tmps = || -> Vec<PathBuf> {
            let mut t: Vec<PathBuf> = fs::read_dir(&saved)
                .unwrap()
                .flatten()
                .filter(|e| e.file_name().to_string_lossy().starts_with("tmp-"))
                .map(|e| e.path())
                .collect();
            t.sort();
            t
        };
        // Entry 1 leaves the list whole, though its files stay on disk in
        // a `tmp-` folder; the next keep tries again, and prunes entry 2.
        keep(root, &keeping(&["a.txt"]), MAX_FILE).unwrap();
        let left = list_numbers(&saved);
        let stuck_tmp = tmps();
        assert_eq!(left.len(), MAX_ENTRIES, "{left:?}");
        assert!(!left.contains(&1) && left.contains(&2), "{left:?}");
        assert_eq!(stuck_tmp.len(), 1, "{stuck_tmp:?}");
        keep(root, &keeping(&["a.txt"]), MAX_FILE).unwrap();
        let left = list_numbers(&saved);
        assert_eq!(left.len(), MAX_ENTRIES, "{left:?}");
        assert!(!left.contains(&2) && left.contains(&3), "{left:?}");
        assert_eq!(tmps(), stuck_tmp);
        // Once the files may go, the next keep removes what was left.
        fs::set_permissions(
            stuck_tmp[0].join("files"),
            fs::Permissions::from_mode(0o755),
        )
        .unwrap();
        keep(root, &keeping(&["a.txt"]), MAX_FILE).unwrap();
        assert_eq!(tmps(), Vec::<PathBuf>::new());
        assert_eq!(list_numbers(&saved).len(), MAX_ENTRIES);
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

    fn rewrite(saved: &Path, n: u64, f: impl FnOnce(&mut serde_json::Value)) {
        let at = saved.join(n.to_string()).join("manifest.json");
        let mut v: serde_json::Value = serde_json::from_slice(&fs::read(&at).unwrap()).unwrap();
        f(&mut v);
        fs::write(&at, serde_json::to_vec(&v).unwrap()).unwrap();
    }

    /// Review point 1: an entry that cannot be read (a manifest that does
    /// not parse, a newer version) is never aged out nor pushed out, nor
    /// counted against the limits.
    #[test]
    fn an_entry_that_cannot_be_read_is_never_pruned() {
        let d = wc();
        let root = d.path();
        fs::write(root.join("a.txt"), "x").unwrap();
        for _ in 0..3 {
            keep(root, &keeping(&["a.txt"]), MAX_FILE).unwrap();
        }
        let saved = dir(root);
        fs::write(saved.join("1/manifest.json"), "{ not json").unwrap();
        rewrite(&saved, 2, |v| {
            v["version"] = 99.into();
            v["time"] = 1.into();
        });
        assert!(read_manifest(&saved, 2).is_err());
        for _ in 0..MAX_ENTRIES {
            keep(root, &keeping(&["a.txt"]), MAX_FILE).unwrap();
        }
        assert!(saved.join("1").is_dir() && saved.join("2").is_dir());
        let l = list(root).unwrap();
        let readable = l.entries.iter().filter(|(_, m)| m.is_ok()).count();
        assert_eq!(readable, MAX_ENTRIES, "the two are not counted");
        assert!(l.entries.iter().any(|(n, m)| *n == 1 && m.is_err()));
        delete(root, "1").unwrap();
        assert!(!saved.join("1").exists());
    }

    /// Review point 2: sizes come from the files on disk. A manifest that
    /// claims more than its files hold is an entry that cannot be read: it
    /// pushes nothing out, and is never pruned.
    #[test]
    fn a_manifest_claiming_huge_sizes_pushes_nothing_out() {
        let d = wc();
        let root = d.path();
        fs::write(root.join("a.txt"), "x").unwrap();
        for _ in 0..5 {
            keep(root, &keeping(&["a.txt"]), MAX_FILE).unwrap();
        }
        let saved = dir(root);
        rewrite(&saved, 5, |v| v["files"][0]["size"] = (u64::MAX / 2).into());
        assert!(check_entry(&saved, 5).is_err());
        assert!(prune(&saved, &[]).is_empty());
        assert_eq!(list_numbers(&saved).len(), 5);
        // A copy replaced by a link is not counted through it either.
        #[cfg(unix)]
        {
            let f = saved.join("4/files/0001");
            fs::remove_file(&f).unwrap();
            std::os::unix::fs::symlink(root.join("a.txt"), &f).unwrap();
            assert!(check_entry(&saved, 4).is_err());
            assert!(prune(&saved, &[]).is_empty());
        }
    }

    /// Review point 5: what is kept is decided by sizes before anything is
    /// read, and a file that grows past the limit while it is copied fails
    /// the keep, leaving nothing.
    #[test]
    fn a_file_that_grows_past_the_limit_while_kept_fails_the_keep() {
        let d = wc();
        let root = d.path();
        fs::write(root.join("a.txt"), "small").unwrap();
        let k = keeping(&["a.txt"]);
        let plan = plan(root, &k, 10, MAX_BYTES).unwrap();
        assert_eq!(plan.copy.len(), 1);
        fs::write(root.join("a.txt"), "now well past ten bytes").unwrap();
        let err = plan.write(root, root, &k, None).unwrap_err();
        assert!(err.message().contains("grew past"), "{}", err.message());
        assert!(
            err.message().contains("nothing was changed"),
            "{}",
            err.message()
        );
        let saved = dir(root);
        assert!(list_numbers(&saved).is_empty());
        assert_eq!(fs::read_dir(&saved).unwrap().count(), 0, "no tmp left");
    }

    /// Review point 6: a linked `.leep/saved` is never listed, read, pruned
    /// or deleted through.
    #[cfg(unix)]
    #[test]
    fn a_linked_saved_folder_is_never_followed() {
        let d = wc();
        let root = d.path();
        let elsewhere = tempfile::tempdir().unwrap();
        fs::create_dir_all(elsewhere.path().join("1/files")).unwrap();
        fs::create_dir_all(elsewhere.path().join("tmp-1-1")).unwrap();
        fs::create_dir_all(elsewhere.path().join("1700000000-1")).unwrap();
        std::os::unix::fs::symlink(elsewhere.path(), dir(root)).unwrap();
        assert!(open_dir(root).is_err());
        assert!(list(root).is_err());
        assert!(older_exists(root, "1700000000-1").is_err());
        assert!(delete(root, "1").is_err());
        assert!(delete(root, "1700000000-1").is_err());
        fs::write(root.join("a.txt"), "x").unwrap();
        assert!(keep(root, &keeping(&["a.txt"]), MAX_FILE).is_err());
        for name in ["1", "tmp-1-1", "1700000000-1"] {
            assert!(elsewhere.path().join(name).is_dir(), "{name}");
        }
    }

    /// Review point 7: the mode written back is only `rwx`, its executable
    /// bits from the kind; a link whose target is not UTF-8 is named as not
    /// kept rather than kept changed.
    #[test]
    fn modes_are_masked_and_odd_link_targets_are_not_kept() {
        let e = |kind, mode| Entry {
            path: "a".into(),
            raw: None,
            kind,
            mode: Some(mode),
            size: 0,
            hash: Hash::of_blob(b""),
            did: Did::Overwrote,
        };
        assert_eq!(e(Kind::Regular, 0o104755).write_mode(), Some(0o644));
        assert_eq!(e(Kind::Regular, 0o6777).write_mode(), Some(0o666));
        assert_eq!(e(Kind::Executable, 0o600).write_mode(), Some(0o700));
        assert_eq!(e(Kind::Executable, 0o644).write_mode(), Some(0o755));
        #[cfg(unix)]
        {
            use std::os::unix::ffi::OsStrExt;
            let d = wc();
            let root = d.path();
            let target = std::ffi::OsStr::from_bytes(b"to-\xff");
            std::os::unix::fs::symlink(target, root.join("ln")).unwrap();
            let kept = keep(root, &keeping(&["ln"]), MAX_FILE).unwrap();
            assert_eq!(kept.entry, None);
            assert_eq!(kept.not_kept.len(), 1);
            assert!(kept.not_kept[0].why.contains("not UTF-8"));
            assert_eq!(kept.look(root, "ln"), Look::NotKept);
        }
    }

    /// A chmod changes neither size, time nor bytes: the executable bit
    /// is looked at too, for a kept file and for one not kept.
    #[cfg(unix)]
    #[test]
    fn a_chmod_after_the_copy_counts_as_a_change() {
        use std::os::unix::fs::PermissionsExt;
        let d = wc();
        let root = d.path();
        let set = |p: &str, m: u32| {
            let at = root.join(p);
            let mtime = fs::metadata(&at).unwrap().modified().unwrap();
            fs::set_permissions(&at, fs::Permissions::from_mode(m)).unwrap();
            // The time stays, as a chmod leaves it.
            fs::File::options()
                .write(true)
                .open(&at)
                .unwrap()
                .set_modified(mtime)
                .unwrap();
        };
        fs::write(root.join("a.txt"), "x").unwrap();
        fs::write(root.join("big"), "0123456789").unwrap();
        set("a.txt", 0o644);
        set("big", 0o644);
        let kept = keep(root, &keeping(&["a.txt", "big"]), 5).unwrap();
        assert_eq!(kept.look(root, "a.txt"), Look::Kept);
        assert_eq!(kept.look(root, "big"), Look::NotKept);
        set("a.txt", 0o755);
        set("big", 0o755);
        assert_eq!(kept.look(root, "a.txt"), Look::Changed);
        assert_eq!(kept.look(root, "big"), Look::Changed);
        set("a.txt", 0o600);
        assert_eq!(
            kept.look(root, "a.txt"),
            Look::Kept,
            "only the x bit counts"
        );
    }

    /// Review point 8: a damaged `last` never wraps a number around, and
    /// `last` is written through a temporary file.
    #[test]
    fn an_absurd_last_is_ignored() {
        let d = wc();
        let root = d.path();
        fs::write(root.join("a.txt"), "x").unwrap();
        fs::create_dir(dir(root)).unwrap();
        fs::write(dir(root).join("last"), u64::MAX.to_string()).unwrap();
        let kept = keep(root, &keeping(&["a.txt"]), MAX_FILE).unwrap();
        assert_eq!(kept.entry, Some(1));
        assert_eq!(fs::read_to_string(dir(root).join("last")).unwrap(), "1");
        let names: Vec<String> = fs::read_dir(dir(root))
            .unwrap()
            .map(|e| e.unwrap().file_name().to_string_lossy().into_owned())
            .collect();
        assert!(
            !names.iter().any(|n| n.starts_with("last.tmp")),
            "{names:?}"
        );
        assert_eq!(entry_number("1000000000000"), None);
    }
}
