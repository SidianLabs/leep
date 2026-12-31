//! Working-copy scanning: walk files under the sparse prefixes, honour
//! `.gitignore` and `.leepignore`, and compare against the materialized state.

use std::collections::{BTreeMap, HashSet};
use std::fs::{self, Metadata};
use std::path::Path;
use std::time::UNIX_EPOCH;

use ignore::gitignore::{Gitignore, GitignoreBuilder};
use leep_core::api::FileInfo;
use leep_core::rename::{Detected, RenameDetector, RenameOptions};
use leep_core::{FileKind, Hash, RepoPath};
use serde::Serialize;

use crate::error::Result;
use crate::state::{FileState, WorkCopy, DIR};

/// Marker line `leep land` writes into conflicted files.
pub const CONFLICT_MARKER: &str = "<<<<<<< ";

/// Whether a line of a conflicted file is a leftover marker: the start, a
/// base section or the end of a conflict. Not `=======`, which is also how
/// Markdown and reStructuredText underline headings.
pub fn is_marker_line(line: &str) -> bool {
    is_marker_bytes(line.as_bytes())
}

/// [`is_marker_line`] for a line that may not be UTF-8.
fn is_marker_bytes(line: &[u8]) -> bool {
    [CONFLICT_MARKER, "||||||| ", ">>>>>>> "]
        .iter()
        .any(|m| line.starts_with(m.as_bytes()))
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum Change {
    Added,
    Modified,
    Deleted,
    Conflicted,
}

impl Change {
    pub fn letter(self) -> char {
        match self {
            Change::Added => 'A',
            Change::Modified => 'M',
            Change::Deleted => 'D',
            Change::Conflicted => 'C',
        }
    }
}

#[derive(Clone, Debug)]
pub struct StatusEntry {
    pub path: String,
    pub change: Change,
    /// Current on-disk state; `None` for deletions.
    pub now: Option<FileState>,
}

#[derive(Debug, Default)]
pub struct Status {
    pub entries: Vec<StatusEntry>,
    /// Paths among `entries` that an ignore rule matches, listed because
    /// the merge or pick in progress created them: a commit takes them in.
    pub ignored: Vec<String>,
    /// Files (and folders, with a trailing `/`) left out because their
    /// name is not UTF-8, which a repository path must be: printed with
    /// [`crate::fmt::os_name`], so each can be named but none stored.
    /// Ignored ones are not listed.
    pub not_utf8: Vec<String>,
    /// Untracked files that could not be read, so their content is not
    /// known: a commit cannot take them in.
    pub unreadable_files: Vec<String>,
    /// Untracked folders, not ignored, that could not be listed (with a
    /// trailing `/`): new files in them are not seen.
    pub unreadable_folders: Vec<String>,
}

/// Paths a walk could not look at. Only "not found" (or a parent that is
/// no longer a folder) means a file is gone; any other error says nothing
/// about what is there.
#[derive(Debug, Default)]
pub struct Unreadable {
    /// Tracked files, and folders (with a trailing `/`) holding some, each
    /// with the error: their files would otherwise count as deleted, so
    /// they stop the command.
    pub tracked: Vec<(String, String)>,
    /// See [`Status::unreadable_files`].
    pub files: Vec<String>,
    /// See [`Status::unreadable_folders`].
    pub folders: Vec<String>,
    /// Some folder, ignored ones included, could not be listed: a tracked
    /// file not found may be in it under a spelling the comparison missed
    /// (where case folds), so each is looked at before it counts as gone.
    pub hidden: bool,
}

/// Whether an error looking at a path means nothing is there.
pub(crate) fn is_absent(e: &std::io::Error) -> bool {
    matches!(
        e.kind(),
        std::io::ErrorKind::NotFound | std::io::ErrorKind::NotADirectory
    )
}

/// How many paths an error or a warning about unreadable paths names.
pub const UNREADABLE_NAMED: usize = 20;

/// `paths`, at most [`UNREADABLE_NAMED`], then how many more.
fn name_some<'a>(paths: impl ExactSizeIterator<Item = &'a str>) -> String {
    let n = paths.len();
    let mut out: Vec<String> = paths
        .take(UNREADABLE_NAMED)
        .map(crate::fmt::one_line)
        .collect();
    if n > UNREADABLE_NAMED {
        out.push(format!("and {} more", n - UNREADABLE_NAMED));
    }
    out.join(", ")
}

/// The error for tracked paths that could not be looked at: without them,
/// leep cannot tell whether their files changed, and taking them as gone
/// would record their deletion.
pub fn unreadable_tracked_error(tracked: &[(String, String)]) -> crate::error::CliError {
    let mut why: Vec<&str> = tracked.iter().map(|(_, e)| e.as_str()).collect();
    why.sort_unstable();
    why.dedup();
    let reason = if why.len() == 1 {
        format!(" ({})", why[0])
    } else {
        String::new()
    };
    crate::error::CliError::user(format!(
        "cannot look at {} that {} tracked files, so leep cannot tell whether they changed: \
         {}{reason}",
        if tracked.len() == 1 {
            "1 path".to_string()
        } else {
            format!("{} paths", tracked.len())
        },
        if tracked.len() == 1 {
            "is or holds"
        } else {
            "are or hold"
        },
        name_some(tracked.iter().map(|(p, _)| p.as_str())),
    ))
    .with_hint(readable_hint(
        tracked[0].0.trim_end_matches('/'),
        true,
        tracked.iter().any(|(p, _)| p.ends_with('/')),
    ))
}

/// The error of a command that records untracked files, for those it
/// cannot read. `what` is the command: "commit", "amend".
pub fn refuse_unreadable_files(st: &Status, what: &str) -> Result<()> {
    if st.unreadable_files.is_empty() {
        return Ok(());
    }
    let n = st.unreadable_files.len();
    Err(crate::error::CliError::user(format!(
        "cannot read {} untracked {}, so the {what} cannot take {} in: {}",
        n,
        if n == 1 { "file" } else { "files" },
        if n == 1 { "it" } else { "them" },
        name_some(st.unreadable_files.iter().map(String::as_str)),
    ))
    .with_hint(format!(
        "make each readable by you{}, move it out of the working copy, or ignore it in \
         .leepignore; then run the command again",
        if cfg!(unix) {
            " (`chmod u+r FILE`)"
        } else {
            ""
        }
    )))
}

/// Says once per run which untracked folders could not be listed.
fn warn_unreadable_folders(folders: &[String]) {
    static SAID: std::sync::Mutex<Option<HashSet<String>>> = std::sync::Mutex::new(None);
    let mut said = SAID.lock().unwrap_or_else(|e| e.into_inner());
    let said = said.get_or_insert_with(HashSet::new);
    let new: Vec<&str> = folders
        .iter()
        .filter(|f| said.insert((*f).clone()))
        .map(String::as_str)
        .collect();
    if new.is_empty() {
        return;
    }
    eprintln!(
        "warning: cannot list {} {}, so files in {} are not seen and a commit leaves new ones \
         out: {}",
        new.len(),
        if new.len() == 1 { "folder" } else { "folders" },
        if new.len() == 1 { "it" } else { "them" },
        name_some(new.iter().copied()),
    );
}

/// Most names of [`Status::not_utf8`] a line names before it counts.
pub const NOT_UTF8_NAMED: usize = 5;

/// The line that says which files were left out for their names, or None.
/// `what` is how the command puts it: "status", "the diff", "the commit".
pub fn not_utf8_line(names: &[String], what: &str) -> Option<String> {
    if names.is_empty() {
        return None;
    }
    let mut shown: Vec<&str> = names
        .iter()
        .take(NOT_UTF8_NAMED)
        .map(String::as_str)
        .collect();
    let more = names.len().saturating_sub(NOT_UTF8_NAMED);
    let more = (more > 0).then(|| format!("and {more} more"));
    shown.extend(more.as_deref());
    Some(format!(
        "warning: {what} leaves out {} whose name is not UTF-8, which leep cannot store: {}",
        crate::fmt::plural(names.len(), "file"),
        shown.join(", ")
    ))
}

impl Status {
    pub fn is_clean(&self) -> bool {
        self.entries.is_empty()
    }

    pub fn has_conflicts(&self) -> bool {
        self.entries.iter().any(|e| e.change == Change::Conflicted)
    }

    /// Refuse to go on while any path is conflicted, naming them.
    pub fn refuse_conflicts(&self) -> Result<()> {
        let paths: Vec<&str> = self
            .entries
            .iter()
            .filter(|e| e.change == Change::Conflicted)
            .map(|e| e.path.as_str())
            .collect();
        if paths.is_empty() {
            return Ok(());
        }
        Err(crate::error::CliError::conflict(format!(
            "unresolved conflicts in {}; fix the markers, or `leep resolve PATH` once \
             you have chosen (`leep restore PATH` takes the base version); see `leep status`",
            paths.join(", ")
        )))
    }
}

/// Ignore files read from the working copy root, in this order. A later
/// rule overrides an earlier one, so `.leepignore` wins over `.gitignore`:
/// a repository migrated from git keeps its ignores, and `!pattern` in
/// `.leepignore` can still take a path back. Nested ignore files are not
/// read.
pub const IGNORE_FILES: [&str; 2] = [".gitignore", ".leepignore"];

/// The root ignore files' rules. One that is there but cannot be read
/// stops the caller, as does a set of rules that does not build: without
/// them, the files they keep out would count as new and a commit would
/// take them in. Only one that is not there means no rules. A line that is
/// not a pattern is left out with a warning, since the other rules hold.
fn load_ignore(root: &Path, tracked: &BTreeMap<String, FileState>) -> Result<Gitignore> {
    let mut b = GitignoreBuilder::new(root);
    for name in IGNORE_FILES {
        let unreadable =
            |e: std::io::Error| unreadable_ignore(name, &e.to_string(), tracked.contains_key(name));
        let f = root.join(name);
        match fs::metadata(&f) {
            Ok(md) if md.is_file() => {}
            Ok(_) => continue,
            Err(e) if is_absent(&e) => continue,
            Err(e) => return Err(unreadable(e)),
        }
        match add_rules(&mut b, &f) {
            Ok(bad) => warn_bad_patterns(name, &bad),
            Err(e) if is_absent(&e) => {}
            Err(e) => return Err(unreadable(e)),
        }
    }
    b.build().map_err(|e| {
        crate::error::CliError::user(format!(
            "the rules of {} do not build ({e}), so leep cannot tell which files they keep \
             out",
            IGNORE_FILES.join(" and ")
        ))
        .with_hint("fix the pattern it names, then run the command again")
    })
}

/// Whether the root ignore rules keep the untracked file `path` out, as
/// `status` would: such a file is not the working copy's to merge into.
pub(crate) fn ignores_untracked(
    root: &Path,
    tracked: &BTreeMap<String, FileState>,
    path: &str,
) -> Result<bool> {
    if tracked.contains_key(path) {
        return Ok(false);
    }
    let ignore = load_ignore(root, tracked)?;
    Ok(ignore.matched_path_or_any_parents(path, false).is_ignore())
}

/// The error for a root ignore file that is there but cannot be read.
fn unreadable_ignore(name: &str, why: &str, tracked: bool) -> crate::error::CliError {
    crate::error::CliError::user(format!(
        "cannot read {name} ({why}), so leep cannot tell which files it keeps out"
    ))
    .with_hint(readable_hint(name, tracked, false))
}

/// Adds the rules of the ignore file `f` to `b`, read whole, so only a
/// real read error stops: `GitignoreBuilder::add` stops at the first line
/// that is not UTF-8 and calls it one. Such a line is taken lossily, as
/// the walk takes names, and a leading byte order mark is dropped, as
/// `add` drops it. Each line that is not a pattern is left out, and
/// returned as `line N: why`.
fn add_rules(b: &mut GitignoreBuilder, f: &Path) -> std::io::Result<Vec<String>> {
    let bytes = fs::read(f)?;
    let text = String::from_utf8_lossy(&bytes);
    let text = text.strip_prefix('\u{feff}').unwrap_or(&text);
    let mut bad = Vec::new();
    for (i, line) in text.lines().enumerate() {
        if let Err(e) = b.add_line(Some(f.to_path_buf()), line) {
            bad.push(format!("line {}: {e}", i + 1));
        }
    }
    Ok(bad)
}

/// Says once per run which lines of an ignore file are not patterns.
fn warn_bad_patterns(name: &str, bad: &[String]) {
    static SAID: std::sync::Mutex<Option<HashSet<String>>> = std::sync::Mutex::new(None);
    if bad.is_empty() {
        return;
    }
    let mut said = SAID.lock().unwrap_or_else(|e| e.into_inner());
    if said
        .get_or_insert_with(HashSet::new)
        .insert(name.to_string())
    {
        eprintln!(
            "warning: {name} has lines that are not patterns, left out (the other rules hold): \
             {}",
            crate::fmt::one_line(&bad.join("; "))
        );
    }
}

/// The way out for paths leep cannot look at, `example` among them: make
/// them readable (with chmod, on unix), or move them out of the working
/// copy and, when `tracked`, have `leep restore` bring back the committed
/// version (it has nothing to bring back for an untracked path). macOS
/// renames a folder only with write permission on it, so where `folder`
/// (some of them are folders) it offers no rename there.
pub(crate) fn readable_hint(example: &str, tracked: bool, folder: bool) -> String {
    readable_hint_on(
        example,
        tracked,
        folder && cfg!(target_os = "macos"),
        cfg!(unix),
    )
}

fn readable_hint_on(example: &str, tracked: bool, mac_folder: bool, unix: bool) -> String {
    let chmod = if unix {
        " (`chmod u+rx FOLDER`, `chmod u+r FILE`)"
    } else {
        ""
    };
    let mac = if mac_folder {
        "; a folder macOS protects needs access for your terminal in System Settings, \
         Privacy & Security"
    } else {
        ""
    };
    // The working copy's own folder (`./`) cannot be renamed aside from
    // within it, and restoring `.` would bring nothing back.
    if mac_folder || example == "." {
        format!("make each readable by you{chmod}{mac}; then run the command again")
    } else if tracked {
        format!(
            "make each readable by you{chmod}, or rename it aside and run `leep restore {}` to \
             bring back the committed version; then run the command again",
            crate::fmt::one_line(example)
        )
    } else {
        format!("make each readable by you{chmod}, or rename it aside; then run the command again")
    }
}

fn has_tracked_under(files: &BTreeMap<String, FileState>, dir: &str) -> bool {
    let start = format!("{dir}/");
    files
        .range(start.clone()..)
        .next()
        .is_some_and(|(k, _)| k.starts_with(&start))
}

/// Only regular files and symlinks can be stored. Sockets, FIFOs and devices
/// are skipped, as git does: reading a socket fails and opening a FIFO
/// blocks until a writer appears.
pub(crate) fn is_recordable(md: &Metadata) -> bool {
    md.is_file() || md.file_type().is_symlink()
}

/// All non-ignored files (and symlinks) under `prefixes`, by repo path.
/// Tracked files are listed even if an ignore pattern matches them.
pub fn walk(
    root: &Path,
    prefixes: &[String],
    tracked: &BTreeMap<String, FileState>,
) -> Result<BTreeMap<String, Metadata>> {
    let mut unreadable = Unreadable::default();
    let found = walk_naming(root, prefixes, tracked, &mut Vec::new(), &mut unreadable)?;
    if !unreadable.tracked.is_empty() {
        unreadable.tracked.sort();
        return Err(unreadable_tracked_error(&unreadable.tracked));
    }
    Ok(found)
}

/// [`walk`], adding to `not_utf8` each file or folder it leaves out because
/// its name is not UTF-8 and no ignore rule matches it (a folder once,
/// with a trailing `/`: nothing below it can be stored).
pub fn walk_naming(
    root: &Path,
    prefixes: &[String],
    tracked: &BTreeMap<String, FileState>,
    not_utf8: &mut Vec<String>,
    unreadable: &mut Unreadable,
) -> Result<BTreeMap<String, Metadata>> {
    let ignore = load_ignore(root, tracked)?;
    // A folder that could not be listed, or whose listing broke off: an
    // error if it holds tracked files (the root always does, as far as
    // leep can tell), a warning if it is neither that nor ignored.
    let folder = |dir: &str, ignored: bool, e: &std::io::Error, u: &mut Unreadable| {
        let shown = if dir.is_empty() {
            "./".to_string()
        } else {
            format!("{dir}/")
        };
        u.hidden = true;
        if dir.is_empty() || has_tracked_under(tracked, dir) {
            u.tracked.push((shown, e.to_string()));
        } else if !ignored {
            u.folders.push(shown);
        }
    };
    let mut out = BTreeMap::new();
    // Each directory carries whether it is ignored: one is still walked when
    // it holds tracked files, and then only those are listed, as in git.
    let mut stack: Vec<(String, bool)> = Vec::new();
    for p in prefixes {
        if p.is_empty() {
            stack.push((String::new(), false));
            continue;
        }
        // A prefix below a link is outside the working copy: not walked.
        if crate::state::linked_parent(root, p) {
            continue;
        }
        let md = match fs::symlink_metadata(root.join(p)) {
            Ok(md) => md,
            Err(e) if is_absent(&e) => continue,
            Err(e) => {
                if tracked.contains_key(p) {
                    unreadable.tracked.push((p.clone(), e.to_string()));
                } else {
                    let ignored = ignore.matched_path_or_any_parents(p, true).is_ignore();
                    folder(p, ignored, &e, unreadable);
                }
                continue;
            }
        };
        if md.is_dir() {
            let ignored = ignore.matched_path_or_any_parents(p, true).is_ignore();
            stack.push((p.clone(), ignored));
        } else if is_recordable(&md)
            && (tracked.contains_key(p)
                || !ignore.matched_path_or_any_parents(p, false).is_ignore())
        {
            out.insert(p.clone(), md);
        }
    }
    while let Some((dir, dir_ignored)) = stack.pop() {
        let abs = if dir.is_empty() {
            root.to_path_buf()
        } else {
            root.join(&dir)
        };
        let rd = match fs::read_dir(&abs) {
            Ok(rd) => rd,
            Err(e) if is_absent(&e) => continue,
            Err(e) => {
                folder(&dir, dir_ignored, &e, unreadable);
                continue;
            }
        };
        for entry in rd {
            let entry = match entry {
                Ok(entry) => entry,
                Err(e) => {
                    folder(&dir, dir_ignored, &e, unreadable);
                    break;
                }
            };
            let Some(name) = entry.file_name().to_str().map(str::to_owned) else {
                // Matched as the lossy name: a rule is UTF-8, and the bytes
                // it cannot spell are none of its own.
                let os = entry.file_name();
                let lossy = os.to_string_lossy();
                let rel = if dir.is_empty() {
                    lossy.into_owned()
                } else {
                    format!("{dir}/{lossy}")
                };
                // Never tracked, and never stored: one that cannot be
                // looked at is left out like the rest.
                let Ok(md) = entry.metadata() else {
                    continue;
                };
                let is_dir = md.is_dir();
                if dir_ignored
                    || ignore.matched(&rel, is_dir).is_ignore()
                    || !(is_dir || is_recordable(&md))
                {
                    continue;
                }
                let shown = crate::fmt::os_name(&os);
                let shown = if dir.is_empty() {
                    shown
                } else {
                    format!("{}/{shown}", crate::fmt::one_line(&dir))
                };
                not_utf8.push(if is_dir { format!("{shown}/") } else { shown });
                continue;
            };
            if name == DIR || name == ".git" {
                continue;
            }
            let rel = if dir.is_empty() {
                name
            } else {
                format!("{dir}/{name}")
            };
            let md = match entry.metadata() {
                Ok(md) => md,
                Err(e) if is_absent(&e) => continue,
                Err(e) => {
                    let is_dir = entry.file_type().is_ok_and(|t| t.is_dir());
                    if tracked.contains_key(&rel) {
                        unreadable.tracked.push((rel, e.to_string()));
                    } else if is_dir {
                        let ignored = dir_ignored || ignore.matched(&rel, true).is_ignore();
                        folder(&rel, ignored, &e, unreadable);
                    } else if !(dir_ignored || ignore.matched(&rel, false).is_ignore()) {
                        unreadable.files.push(rel);
                    }
                    continue;
                }
            };
            if md.is_dir() {
                let ignored = dir_ignored || ignore.matched(&rel, true).is_ignore();
                if ignored && !has_tracked_under(tracked, &rel) {
                    continue;
                }
                stack.push((rel, ignored));
            } else if is_recordable(&md)
                && (tracked.contains_key(&rel)
                    || !(dir_ignored || ignore.matched(&rel, false).is_ignore()))
            {
                out.insert(rel, md);
            }
        }
    }
    Ok(out)
}

/// Most directory entries [`untracked_outside`] reads before it stops.
pub const OUTSIDE_WALK: usize = 50_000;

/// Untracked files outside a sparse working copy's prefixes: `leep commit`
/// does not see them, and `leep checkout @ --add-prefix PATH` takes them in.
#[derive(Debug, Default, Clone, PartialEq, Eq, Serialize)]
pub struct Outside {
    /// Sorted, at most as many as asked for: each file in a folder above a
    /// prefix, and each folder outside them all that holds such files, as
    /// one entry ending in `/`.
    pub paths: Vec<String>,
    /// There are more entries than listed.
    #[serde(skip_serializing_if = "std::ops::Not::not")]
    pub more: bool,
    /// How many files were found; with `stopped`, at least that many.
    pub count: usize,
    /// The walk stopped after [`OUTSIDE_WALK`] entries, so there may be
    /// more.
    #[serde(skip_serializing_if = "std::ops::Not::not")]
    pub stopped: bool,
    /// A root ignore file outside the prefixes could not be read from the
    /// server, so files it ignores may be listed.
    #[serde(skip_serializing_if = "std::ops::Not::not")]
    pub ignore_unread: bool,
}

impl Outside {
    pub fn is_empty(&self) -> bool {
        self.count == 0 && !self.stopped
    }
}

/// What the server gave for a root ignore file not on disk.
pub enum Fetched {
    Text(Vec<u8>),
    /// The base has no such file.
    Missing,
    /// The server did not answer in time, or failed: the next file is
    /// not asked for either.
    Failed,
    /// It was answered, but cannot be read as rules: too large, or a link.
    NotRules,
}

/// What a sparse working copy does not see, looked up in sets, so a
/// profile of thousands of paths costs no more per entry than one.
pub struct OutsideScope<'a> {
    wc: &'a WorkCopy,
    /// On a disk that ignores case, every key below is in lower case, and
    /// so is each path looked up.
    fold: bool,
    prefixes: HashSet<String>,
    /// Every folder above a prefix.
    above: HashSet<String>,
    /// The tracked paths, in lower case, when `fold`.
    tracked: HashSet<String>,
}

impl<'a> OutsideScope<'a> {
    /// `None` for a full working copy, which has no outside.
    pub fn new(wc: &'a WorkCopy) -> Option<OutsideScope<'a>> {
        if wc.config.prefixes.is_empty() {
            return None;
        }
        let fold = folds_case(&wc.root);
        let key = |p: &str| {
            if fold {
                p.to_lowercase()
            } else {
                p.to_string()
            }
        };
        let mut above = HashSet::new();
        for p in &wc.config.prefixes {
            let mut at = p.as_str();
            while let Some((up, _)) = at.rsplit_once('/') {
                above.insert(key(up));
                at = up;
            }
        }
        Some(OutsideScope {
            wc,
            fold,
            prefixes: wc.config.prefixes.iter().map(|p| key(p)).collect(),
            above,
            tracked: if fold {
                wc.state.files.keys().map(|p| p.to_lowercase()).collect()
            } else {
                HashSet::new()
            },
        })
    }

    fn key<'p>(&self, p: &'p str) -> std::borrow::Cow<'p, str> {
        if self.fold {
            p.to_lowercase().into()
        } else {
            p.into()
        }
    }

    /// Whether `path` or a folder above it is a prefix, in as many lookups
    /// as it has parts.
    fn within(&self, path: &str) -> bool {
        let path = self.key(path);
        let mut end = 0;
        for part in path.split('/') {
            end += part.len();
            if self.prefixes.contains(&path[..end]) {
                return true;
            }
            end += 1;
        }
        false
    }

    /// Whether folder `dir` holds a prefix below it.
    fn above(&self, dir: &str) -> bool {
        self.above.contains(self.key(dir).as_ref())
    }

    /// Whether `path` lies outside the prefixes.
    pub fn outside(&self, path: &str) -> bool {
        !self.within(path)
    }

    /// Whether `path` is one the working copy does not see: outside its
    /// prefixes and not tracked. `leep status` lists such files (unless
    /// ignored), and `leep workspace remove` says they would be lost.
    pub fn untracked(&self, path: &str) -> bool {
        !self.within(path) && !self.tracked(path)
    }

    /// Whether `path` is tracked, spelled as on disk: where the disk
    /// ignores case, in any case. Only for listing: it would also take a
    /// second file whose name differs only in case for the tracked one.
    fn tracked(&self, path: &str) -> bool {
        self.wc.state.files.contains_key(path)
            || (self.fold && self.tracked.contains(self.key(path).as_ref()))
    }
}

/// The root ignore files, as [`walk`] reads them, with those not on disk
/// and outside the prefixes taken from `fetch` (the base's copy; `None`
/// asks for none). A file on disk always wins. Nested ignore files are not
/// read here either. Also whether one could not be read.
fn outside_ignore(
    wc: &WorkCopy,
    mut fetch: Option<&mut dyn FnMut(&str) -> Fetched>,
) -> (Gitignore, bool) {
    let mut b = GitignoreBuilder::new(&wc.root);
    let mut unread = false;
    for name in IGNORE_FILES {
        let f = wc.root.join(name);
        match fs::metadata(&f) {
            Ok(md) if md.is_file() => {
                if add_rules(&mut b, &f).is_err() {
                    unread = true;
                }
                continue;
            }
            Err(e) if !is_absent(&e) => {
                unread = true;
                continue;
            }
            _ => {}
        }
        let Some(f) = fetch.as_mut().filter(|_| !wc.in_scope(name)) else {
            continue;
        };
        match f(name) {
            Fetched::Text(bytes) => {
                for line in String::from_utf8_lossy(&bytes).lines() {
                    let _ = b.add_line(None, line);
                }
            }
            Fetched::Missing => {}
            Fetched::NotRules => unread = true,
            // A slow server would make each file wait as long: none more.
            Fetched::Failed => {
                unread = true;
                fetch = None;
            }
        }
    }
    (b.build().unwrap_or_else(|_| Gitignore::empty()), unread)
}

#[cfg(unix)]
fn device(md: &Metadata) -> Option<u64> {
    use std::os::unix::fs::MetadataExt;
    Some(md.dev())
}

#[cfg(not(unix))]
fn device(_md: &Metadata) -> Option<u64> {
    None
}

/// The untracked files outside `wc`'s prefixes that no root ignore rule
/// matches, listing at most `list` entries. A full working copy reads
/// nothing. The walk goes down only into folders above a prefix or outside
/// all of them, skips `.leep`, `.git`, ignored folders, nested working
/// copies and other file systems, follows no link, and stops after
/// [`OUTSIDE_WALK`] entries. Root ignore files outside the prefixes come
/// from `fetch`, asked only once the walk meets something outside, so a
/// copy with nothing there asks nothing. Names that are not UTF-8 are left
/// out, as nothing can store them.
pub fn untracked_outside(
    wc: &WorkCopy,
    fetch: &mut dyn FnMut(&str) -> Fetched,
    list: usize,
) -> Outside {
    let mut out = Outside::default();
    let Some(scope) = OutsideScope::new(wc) else {
        return out;
    };
    let (mut ignore, _) = outside_ignore(wc, None);
    let mut asked = false;
    let home = fs::symlink_metadata(&wc.root).ok().and_then(|m| device(&m));
    let mut files = Vec::new();
    let mut folders = std::collections::BTreeSet::new();
    let mut read = 0usize;
    // Each folder carries whether it is ignored (one above a prefix is
    // walked all the same, and lists nothing) and the folder outside the
    // prefixes it lies in, which stands for it in the list.
    let mut stack: Vec<(String, bool, Option<String>)> = vec![(String::new(), false, None)];
    'walk: while let Some((dir, mut dir_ignored, top)) = stack.pop() {
        // Pushed before the base's rules were read: judged again.
        if asked && !dir.is_empty() && ignore.matched_path_or_any_parents(&dir, true).is_ignore() {
            if top.is_some() {
                continue;
            }
            dir_ignored = true;
        }
        let abs = if dir.is_empty() {
            wc.root.clone()
        } else {
            wc.root.join(&dir)
        };
        let Ok(rd) = fs::read_dir(&abs) else { continue };
        for entry in rd {
            read += 1;
            if read > OUTSIDE_WALK {
                out.stopped = true;
                break 'walk;
            }
            let Ok(entry) = entry else { continue };
            let Some(name) = entry.file_name().to_str().map(str::to_owned) else {
                continue;
            };
            if name == DIR || name == ".git" {
                continue;
            }
            let rel = if dir.is_empty() {
                name
            } else {
                format!("{dir}/{name}")
            };
            if scope.within(&rel) {
                continue;
            }
            let Ok(md) = entry.metadata() else { continue };
            let up = md.is_dir() && scope.above(&rel);
            if !up && !asked {
                asked = true;
                let (rules, unread) = outside_ignore(wc, Some(fetch));
                ignore = rules;
                out.ignore_unread = unread;
            }
            if md.is_dir() {
                let ignored = dir_ignored || ignore.matched(&rel, true).is_ignore();
                if (ignored && !up)
                    || (!up && entry.path().join(DIR).is_dir())
                    || device(&md) != home
                {
                    continue;
                }
                let top = top.clone().or_else(|| (!up).then(|| rel.clone()));
                stack.push((rel, ignored, top));
            } else if is_recordable(&md)
                && !dir_ignored
                && !ignore.matched(&rel, false).is_ignore()
                && scope.untracked(&rel)
            {
                out.count += 1;
                match &top {
                    Some(t) => {
                        folders.insert(format!("{t}/"));
                    }
                    None => files.push(rel),
                }
            }
        }
    }
    files.extend(folders);
    files.sort();
    out.more = files.len() > list;
    files.truncate(list);
    out.paths = files;
    out
}

/// A file's mtime in nanoseconds since the epoch; 0 before it or if
/// unreadable. Saturates rather than wrapping, so no file can carry
/// [`crate::state::RACY_MTIME_NS`].
pub fn mtime_ns(md: &Metadata) -> i64 {
    md.modified()
        .ok()
        .and_then(|t| t.duration_since(UNIX_EPOCH).ok())
        .map(|d| i64::try_from(d.as_nanos()).unwrap_or(i64::MAX))
        .unwrap_or(0)
}

#[cfg(unix)]
fn is_executable(md: &Metadata) -> bool {
    use std::os::unix::fs::PermissionsExt;
    md.permissions().mode() & 0o111 != 0
}

/// The kind of a plain file on disk. The exec bit decides.
#[cfg(unix)]
pub(crate) fn local_kind(md: &Metadata, _prev: Option<&FileState>) -> FileKind {
    if is_executable(md) {
        FileKind::Executable
    } else {
        FileKind::Regular
    }
}

/// The kind of a plain file on disk where the filesystem keeps no exec bit
/// (Windows): the stored kind is kept, as git does with
/// `core.filemode=false`, so a checkout never reports a kind change it could
/// not have made. A new file is regular; the bit cannot be set from here.
#[cfg(not(unix))]
pub(crate) fn local_kind(_md: &Metadata, prev: Option<&FileState>) -> FileKind {
    match prev {
        Some(p) if p.kind == FileKind::Executable => FileKind::Executable,
        _ => FileKind::Regular,
    }
}

/// Bytes that represent a file in a blob: contents, or the link target.
pub fn read_content(path: &Path, md: &Metadata) -> Result<Vec<u8>> {
    if md.file_type().is_symlink() {
        Ok(link_bytes(path)?)
    } else {
        Ok(fs::read(path)?)
    }
}

/// A link's target as stored: on Unix its bytes as they are, so a target
/// that is not UTF-8 is kept (as git and the git bridge keep it).
pub fn link_bytes(path: &Path) -> std::io::Result<Vec<u8>> {
    let t = fs::read_link(path)?;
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

/// Describe a file on disk, reusing the cached hash when mtime and size match.
pub fn scan_file(abs: &Path, md: &Metadata, prev: Option<&FileState>) -> Result<FileState> {
    // A FIFO or a device would block the read, or never end it.
    if !is_recordable(md) {
        return Err(crate::error::CliError::user(format!(
            "{} is neither a regular file nor a link",
            abs.display()
        )));
    }
    let mtime = mtime_ns(md);
    if md.file_type().is_symlink() {
        let data = read_content(abs, md)?;
        return Ok(FileState {
            content: Hash::of_blob(&data),
            kind: FileKind::Symlink,
            size: data.len() as u64,
            mtime_ns: mtime,
        });
    }
    let kind = local_kind(md, prev);
    let content = match prev {
        Some(p) if p.size == md.len() && p.mtime_ns == mtime && p.kind != FileKind::Symlink => {
            p.content
        }
        _ => Hash::of_blob(&fs::read(abs)?),
    };
    Ok(FileState {
        content,
        kind,
        size: md.len(),
        mtime_ns: mtime,
    })
}

/// Whether the file system holding `root` (a working copy) ignores case in
/// names, as Windows and macOS do by default: its `.leep` answers to
/// `.LEEP` too.
pub fn folds_case(root: &Path) -> bool {
    let upper = DIR.to_uppercase();
    upper != DIR && fs::symlink_metadata(root.join(upper)).is_ok()
}

/// On a file system that ignores case, a directory keeps the spelling of
/// whichever path created it first: a checkout of `Docs/a.md` and
/// `docs/b.md` puts both in one `Docs`, and the walk then finds
/// `Docs/b.md`. Each found path that is not tracked but names a tracked file
/// not found otherwise, with the same file name and only directories spelled
/// differently, is taken as that file, so `status` does not report a delete
/// and an add for a file nobody touched. A file renamed only in case is
/// still seen: its name differs.
pub fn fold_dir_case<V>(
    found: BTreeMap<String, V>,
    tracked: &BTreeMap<String, FileState>,
) -> BTreeMap<String, V> {
    let mut missing: BTreeMap<String, &String> = tracked
        .keys()
        .filter(|p| !found.contains_key(*p))
        .map(|p| (p.to_lowercase(), p))
        .collect();
    if missing.is_empty() {
        return found;
    }
    let name = |p: &str| p.rsplit('/').next().unwrap_or("").to_string();
    let mut out = BTreeMap::new();
    for (path, v) in found {
        if !tracked.contains_key(&path) {
            let key = path.to_lowercase();
            if let Some(t) = missing.get(&key).copied() {
                if name(t) == name(&path) {
                    missing.remove(&key);
                    out.insert(t.clone(), v);
                    continue;
                }
            }
        }
        out.insert(path, v);
    }
    out
}

/// Compare the working directory with the materialized state.
pub fn status(wc: &WorkCopy) -> Result<Status> {
    let prefixes = wc.prefixes();
    let mut not_utf8 = Vec::new();
    let mut unreadable = Unreadable::default();
    let mut found = walk_naming(
        &wc.root,
        &prefixes,
        &wc.state.files,
        &mut not_utf8,
        &mut unreadable,
    )?;
    not_utf8.sort();
    // Files a merge or cherry-pick in progress created are its own, listed
    // even where an ignore rule matches them, so that the commit that ends
    // it keeps them as the other side has them.
    let made = wc.state.merge_in_progress.iter().flat_map(|m| &m.added);
    let made = made.chain(wc.state.pick_in_progress.iter().flat_map(|p| &p.added));
    let mut forced: HashSet<String> = HashSet::new();
    for p in made {
        if found.contains_key(p) || !wc.in_scope(p) {
            continue;
        }
        match wc.abs_for_read(p).map(fs::symlink_metadata) {
            Some(Ok(md)) if is_recordable(&md) => {
                found.insert(p.clone(), md);
                forced.insert(p.clone());
            }
            Some(Err(e)) if !is_absent(&e) => unreadable.tracked.push((p.clone(), e.to_string())),
            _ => {}
        }
    }
    if folds_case(&wc.root) {
        found = fold_dir_case(found, &wc.state.files);
    }
    let mut entries = Vec::new();
    let mut vanished = Vec::new();
    for (path, md) in &found {
        let prev = wc.state.files.get(path);
        // No path in `found` lies below a link: walk neither follows one nor
        // walks a prefix below one, and the loop above checks each path.
        let abs = wc.abs(path);
        let now = match scan_file(&abs, md, prev) {
            Ok(now) => now,
            // Gone since the walk (build output comes and goes): as if the
            // walk had not found it.
            Err(_) if fs::symlink_metadata(&abs).is_err_and(|e| is_absent(&e)) => {
                vanished.push(path.clone());
                continue;
            }
            Err(e) => {
                match prev {
                    Some(_) => unreadable.tracked.push((path.clone(), e.to_string())),
                    None => unreadable.files.push(path.clone()),
                }
                continue;
            }
        };
        let change = match prev {
            None => Change::Added,
            Some(p) if p.content != now.content || p.kind != now.kind => Change::Modified,
            Some(_) => continue,
        };
        entries.push(StatusEntry {
            path: path.clone(),
            change,
            now: Some(now),
        });
    }
    unreadable.files.sort();
    unreadable.folders.sort();
    for path in vanished {
        found.remove(&path);
    }
    // A tracked file not found while some folder could not be listed may be
    // in it: only one its own look-up does not find as a file or link is gone.
    if unreadable.hidden {
        let named: Vec<String> = unreadable.tracked.iter().map(|(p, _)| p.clone()).collect();
        let under_named = |path: &str| {
            named.iter().any(|n| {
                n == "./" || n == path || (n.ends_with('/') && path.starts_with(n.as_str()))
            })
        };
        for path in wc.state.files.keys() {
            if found.contains_key(path) || !wc.in_scope(path) || under_named(path) {
                continue;
            }
            match wc.abs_for_read(path).map(fs::symlink_metadata) {
                Some(Err(e)) if is_absent(&e) => {}
                None => {}
                Some(Err(e)) => unreadable.tracked.push((path.clone(), e.to_string())),
                // A folder or FIFO in its place is not recorded: it is deleted.
                Some(Ok(md)) if !is_recordable(&md) => {}
                Some(Ok(_)) => unreadable.tracked.push((
                    path.clone(),
                    "in a folder that cannot be listed".to_string(),
                )),
            }
        }
    }
    unreadable.tracked.sort();
    unreadable.tracked.dedup_by(|a, b| a.0 == b.0);
    // Before any is taken as deleted: one not looked at may be there.
    if !unreadable.tracked.is_empty() {
        return Err(unreadable_tracked_error(&unreadable.tracked));
    }
    warn_unreadable_folders(&unreadable.folders);
    for path in wc.state.files.keys() {
        if !found.contains_key(path) && wc.in_scope(path) {
            entries.push(StatusEntry {
                path: path.clone(),
                change: Change::Deleted,
                now: None,
            });
        }
    }
    // The same paths an exit 5 answer counts (`conflicted_count`).
    for path in wc.conflicted_paths() {
        match entries.iter_mut().find(|e| e.path == path) {
            Some(e) => e.change = Change::Conflicted,
            None => {
                // Unresolved, or marker content identical to the recorded
                // state.
                entries.push(StatusEntry {
                    path: path.to_string(),
                    change: Change::Conflicted,
                    now: None,
                });
            }
        }
    }
    entries.sort_by(|a, b| a.path.cmp(&b.path));
    let ignored = entries
        .iter()
        .filter(|e| forced.contains(&e.path))
        .map(|e| e.path.clone())
        .collect();
    Ok(Status {
        entries,
        ignored,
        not_utf8,
        unreadable_files: unreadable.files,
        unreadable_folders: unreadable.folders,
    })
}

/// Renames among the files `st` reports deleted and added. Exact renames
/// read nothing. For similarity, a deleted file's content comes from
/// `fetch_old` (the blob cache) and an added file's from disk; a file whose
/// content cannot be read is left unpaired.
pub fn working_renames(
    wc: &WorkCopy,
    st: &Status,
    opts: RenameOptions,
    mut fetch_old: impl FnMut(&Hash) -> Option<Vec<u8>>,
) -> Detected {
    let (detector, on_disk) = working_detector(wc, st, opts);
    detector.finish_reading(|h| match on_disk.get(h) {
        Some(p) => wc
            .abs_for_read(p)
            .and_then(|a| read_content(&a, &fs::symlink_metadata(&a).ok()?).ok()),
        None => fetch_old(h),
    })
}

/// [`working_renames`], or the exact renames alone once a wanted content
/// cannot be read: with one file's content missing, another could be
/// paired with the added file a full answer gives to it, and the limits on
/// lines and candidates would count less than a full answer does. Nothing
/// more is read after the first that cannot be.
pub fn working_renames_whole(
    wc: &WorkCopy,
    st: &Status,
    opts: RenameOptions,
    mut fetch_old: impl FnMut(&Hash) -> Option<Vec<u8>>,
) -> Detected {
    let missing = std::cell::Cell::new(false);
    let (detector, on_disk) = working_detector(wc, st, opts);
    let found = detector.finish_reading(|h| {
        if missing.get() {
            return None;
        }
        let read = match on_disk.get(h) {
            Some(p) => wc
                .abs_for_read(p)
                .and_then(|a| read_content(&a, &fs::symlink_metadata(&a).ok()?).ok()),
            None => fetch_old(h),
        };
        missing.set(read.is_none());
        read
    });
    if missing.get() {
        return working_detector(wc, st, opts).0.without_similarity();
    }
    found
}

/// The detector for `st`'s deleted and added files, and the path on disk of
/// each added file's content.
fn working_detector<'a>(
    wc: &WorkCopy,
    st: &'a Status,
    opts: RenameOptions,
) -> (RenameDetector, BTreeMap<Hash, &'a str>) {
    let info = |path: &str, s: &FileState| -> Option<FileInfo> {
        Some(FileInfo {
            path: RepoPath::new(path).ok()?,
            content: s.content,
            kind: s.kind,
            size: s.size,
        })
    };
    let mut deleted = Vec::new();
    let mut added = Vec::new();
    let mut on_disk: BTreeMap<Hash, &str> = BTreeMap::new();
    for e in &st.entries {
        match (e.change, &e.now) {
            (Change::Deleted, _) => {
                deleted.extend(wc.state.files.get(&e.path).and_then(|s| info(&e.path, s)))
            }
            (Change::Added, Some(now)) => {
                added.extend(info(&e.path, now));
                on_disk.entry(now.content).or_insert(&e.path);
            }
            _ => {}
        }
    }
    (RenameDetector::new(deleted, added, opts), on_disk)
}

pub fn still_conflicted(wc: &WorkCopy, path: &str) -> bool {
    // Read as bytes: a marker file saved with bytes that are not UTF-8
    // still holds its markers.
    wc.abs_for_read(path)
        .and_then(|a| crate::records::read_plain(&a, None).ok())
        .is_some_and(|b| b.split(|&c| c == b'\n').any(is_marker_bytes))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_readable_hint_offers_no_folder_rename_on_macos() {
        let mac = readable_hint_on("sub", true, true, true);
        assert!(
            !mac.contains("rename") && !mac.contains("leep restore"),
            "{mac}"
        );
        assert!(
            mac.contains("Privacy & Security") && mac.contains("chmod u+rx"),
            "{mac}"
        );
        let other = readable_hint_on("sub", true, false, true);
        assert!(
            other.contains("rename it aside and run `leep restore sub`"),
            "{other}"
        );
        for mac_folder in [false, true] {
            let root = readable_hint_on(".", true, mac_folder, true);
            assert!(
                !root.contains("rename") && !root.contains("leep restore"),
                "{root}"
            );
            assert!(root.contains("chmod u+rx"), "{root}");
            assert_eq!(root.contains("Privacy & Security"), mac_folder, "{root}");
        }
        let untracked = readable_hint_on("new", false, false, false);
        assert!(
            !untracked.contains("leep restore") && !untracked.contains("chmod"),
            "{untracked}"
        );
    }
    use crate::state::Config;

    fn wc(dir: &Path) -> WorkCopy {
        WorkCopy::init(
            dir,
            Config {
                server: "http://x".into(),
                target_ref: "main".into(),
                prefixes: vec![],
                token: None,
                author: None,
                commit: Default::default(),
                land: Default::default(),
                profile: None,
                extra: Vec::new(),
            },
        )
        .unwrap()
    }

    fn write(dir: &Path, rel: &str, body: &str) {
        let p = dir.join(rel);
        fs::create_dir_all(p.parent().unwrap()).unwrap();
        fs::write(p, body).unwrap();
    }

    /// Record every walked file as materialized.
    fn track_all(wc: &mut WorkCopy) {
        let found = walk(&wc.root, &wc.prefixes(), &wc.state.files).unwrap();
        for (p, md) in found {
            let fs = scan_file(&wc.abs(&p), &md, None).unwrap();
            wc.state.files.insert(p, fs);
        }
    }

    fn tracked(paths: &[&str]) -> BTreeMap<String, FileState> {
        paths
            .iter()
            .map(|p| {
                let st = FileState {
                    content: Hash::of_blob(p.as_bytes()),
                    kind: FileKind::Regular,
                    size: 1,
                    mtime_ns: 1,
                };
                (p.to_string(), st)
            })
            .collect()
    }

    fn found(paths: &[&str]) -> BTreeMap<String, ()> {
        paths.iter().map(|p| (p.to_string(), ())).collect()
    }

    #[test]
    fn a_directory_spelled_in_another_case_is_the_tracked_one() {
        // `Docs/a.md` was written first, so `docs/b.md` landed in `Docs`.
        let t = tracked(&["Docs/a.md", "docs/b.md", "src/Main.rs"]);
        let f = fold_dir_case(found(&["Docs/a.md", "Docs/b.md", "src/Main.rs"]), &t);
        assert_eq!(f, found(&["Docs/a.md", "docs/b.md", "src/Main.rs"]));
    }

    #[test]
    fn a_file_renamed_in_case_or_a_new_file_is_still_seen() {
        let t = tracked(&["README.md", "src/a.rs"]);
        // Renamed in case: the file name differs, so it is a change.
        let f = fold_dir_case(found(&["readme.md", "src/a.rs"]), &t);
        assert_eq!(f, found(&["readme.md", "src/a.rs"]));
        // A tracked file that is also found is never replaced.
        let f = fold_dir_case(found(&["README.md", "SRC/a.rs", "src/a.rs"]), &t);
        assert_eq!(f, found(&["README.md", "SRC/a.rs", "src/a.rs"]));
        // Each tracked file takes one found path at most.
        let t = tracked(&["a/x"]);
        let f = fold_dir_case(found(&["A/x"]), &t);
        assert_eq!(f, found(&["a/x"]));
    }

    #[test]
    fn a_case_sensitive_directory_does_not_fold() {
        let d = tempfile::tempdir().unwrap();
        let _wc = wc(d.path());
        // Linux CI: `.LEEP` is a different name. On a file system that folds
        // case it would be found.
        let folds = fs::symlink_metadata(d.path().join(".LEEP")).is_ok();
        assert_eq!(folds_case(d.path()), folds);
    }

    #[test]
    fn a_folding_file_system_shows_no_change_for_directory_case() {
        let d = tempfile::tempdir().unwrap();
        let mut wc = wc(d.path());
        if !folds_case(d.path()) {
            return; // only where names fold, such as Windows
        }
        // A checkout wrote `Docs/a.md` first, then `docs/b.md` into it.
        write(d.path(), "Docs/a.md", "a");
        write(d.path(), "docs/b.md", "b");
        for p in ["Docs/a.md", "docs/b.md"] {
            let md = fs::symlink_metadata(wc.abs(p)).unwrap();
            let st = scan_file(&wc.abs(p), &md, None).unwrap();
            wc.state.files.insert(p.to_string(), st);
        }
        assert!(status(&wc).unwrap().entries.is_empty());
        // A real edit there is still one.
        write(d.path(), "docs/b.md", "bb");
        let st = status(&wc).unwrap();
        assert_eq!(st.entries.len(), 1);
        assert_eq!(
            (st.entries[0].path.as_str(), st.entries[0].change),
            ("docs/b.md", Change::Modified)
        );
    }

    #[test]
    fn line_endings_are_bytes_and_never_a_change() {
        // Leep converts no line endings: what the checkout wrote is what
        // status hashes, so CRLF, LF and mixed files all read clean.
        let d = tempfile::tempdir().unwrap();
        let mut wc = wc(d.path());
        write(d.path(), "crlf.txt", "one\r\ntwo\r\n");
        write(d.path(), "lf.txt", "one\ntwo\n");
        write(d.path(), "mixed.txt", "one\r\ntwo\nthree\r");
        track_all(&mut wc);
        assert!(status(&wc).unwrap().entries.is_empty());
        // An editor that rewrites endings did change the bytes.
        write(d.path(), "lf.txt", "one\r\ntwo\r\n");
        let st = status(&wc).unwrap();
        assert_eq!(st.entries.len(), 1);
        assert_eq!(
            (st.entries[0].path.as_str(), st.entries[0].change),
            ("lf.txt", Change::Modified)
        );
    }

    #[test]
    fn walk_skips_meta_dirs_and_ignored() {
        let d = tempfile::tempdir().unwrap();
        let wc = wc(d.path());
        write(d.path(), ".leepignore", "*.log\ntarget/\n!keep.log\n");
        write(d.path(), "a.txt", "a");
        write(d.path(), "src/b.rs", "b");
        write(d.path(), "x.log", "x");
        write(d.path(), "keep.log", "k");
        write(d.path(), "target/out", "o");
        write(d.path(), "src/target/deep", "o");
        write(d.path(), ".git/config", "g");
        let found = walk(&wc.root, &wc.prefixes(), &BTreeMap::new()).unwrap();
        let keys: Vec<_> = found.keys().map(String::as_str).collect();
        assert_eq!(keys, [".leepignore", "a.txt", "keep.log", "src/b.rs"]);
    }

    #[test]
    fn gitignore_is_read_and_leepignore_wins() {
        let d = tempfile::tempdir().unwrap();
        let wc = wc(d.path());
        write(d.path(), ".gitignore", "*.log\nbuild/\n/env\n");
        write(d.path(), ".leepignore", "!keep.log\n*.tmp\n");
        write(d.path(), "a.txt", "a");
        write(d.path(), "x.log", "x");
        write(d.path(), "keep.log", "k");
        write(d.path(), "y.tmp", "y");
        write(d.path(), "build/out", "o");
        write(d.path(), "env", "secret");
        write(d.path(), "src/env", "kept: anchored to the root");
        let found = walk(&wc.root, &wc.prefixes(), &BTreeMap::new()).unwrap();
        let keys: Vec<_> = found.keys().map(String::as_str).collect();
        assert_eq!(
            keys,
            [".gitignore", ".leepignore", "a.txt", "keep.log", "src/env"]
        );
    }

    /// Only the root's ignore files are read.
    #[test]
    fn nested_ignore_files_are_not_read() {
        let d = tempfile::tempdir().unwrap();
        let wc = wc(d.path());
        write(d.path(), "sub/.gitignore", "*.txt\n");
        write(d.path(), "sub/.leepignore", "*.txt\n");
        write(d.path(), "sub/a.txt", "a");
        let found = walk(&wc.root, &wc.prefixes(), &BTreeMap::new()).unwrap();
        assert!(found.contains_key("sub/a.txt"), "{:?}", found.keys());
    }

    /// A `.git` directory anywhere (a git checkout converted in place, or a
    /// vendored submodule) is never walked, ignore files or not.
    #[test]
    fn git_directories_are_never_walked() {
        let d = tempfile::tempdir().unwrap();
        let wc = wc(d.path());
        write(d.path(), ".git/HEAD", "ref: refs/heads/main");
        write(d.path(), ".git/objects/ab/cdef", "x");
        write(d.path(), "vendor/lib/.git/config", "g");
        write(d.path(), "vendor/lib/src.c", "c");
        let found = walk(&wc.root, &wc.prefixes(), &BTreeMap::new()).unwrap();
        let keys: Vec<_> = found.keys().map(String::as_str).collect();
        assert_eq!(keys, ["vendor/lib/src.c"]);
    }

    #[test]
    fn tracked_files_matching_gitignore_still_show() {
        let d = tempfile::tempdir().unwrap();
        let mut wc = wc(d.path());
        write(d.path(), "config.local", "v1");
        write(d.path(), "out/keep.bin", "b1");
        track_all(&mut wc);
        // The rule arrives after the files were tracked, as when a repository
        // migrated from git carries files its .gitignore also matches.
        write(d.path(), ".gitignore", "*.local\nout/\n");
        write(d.path(), "other.local", "untracked");
        write(d.path(), "out/new.bin", "untracked");
        let s = status(&wc).unwrap();
        assert_eq!(change_of(&s, ".gitignore"), Some(Change::Added));
        assert_eq!(change_of(&s, "config.local"), None);
        assert_eq!(change_of(&s, "other.local"), None);
        assert_eq!(change_of(&s, "out/new.bin"), None);

        write(d.path(), "config.local", "v2, longer");
        write(d.path(), "out/keep.bin", "b2, longer");
        let s = status(&wc).unwrap();
        assert_eq!(change_of(&s, "config.local"), Some(Change::Modified));
        assert_eq!(change_of(&s, "out/keep.bin"), Some(Change::Modified));
        assert_eq!(change_of(&s, "other.local"), None);
        assert_eq!(change_of(&s, "out/new.bin"), None);
    }

    #[test]
    fn walk_honours_prefixes() {
        let d = tempfile::tempdir().unwrap();
        write(d.path(), "a.txt", "a");
        write(d.path(), "src/b.rs", "b");
        write(d.path(), "docs/c.md", "c");
        let found = walk(d.path(), &["src".into(), "a.txt".into()], &BTreeMap::new()).unwrap();
        let keys: Vec<_> = found.keys().map(String::as_str).collect();
        assert_eq!(keys, ["a.txt", "src/b.rs"]);
    }

    fn change_of(s: &Status, p: &str) -> Option<Change> {
        s.entries.iter().find(|e| e.path == p).map(|e| e.change)
    }

    #[test]
    fn detects_add_modify_delete() {
        let d = tempfile::tempdir().unwrap();
        let mut wc = wc(d.path());
        write(d.path(), "keep.txt", "keep");
        write(d.path(), "mod.txt", "old");
        write(d.path(), "del.txt", "bye");
        track_all(&mut wc);
        assert!(status(&wc).unwrap().is_clean());

        write(d.path(), "mod.txt", "new!");
        fs::remove_file(d.path().join("del.txt")).unwrap();
        write(d.path(), "add.txt", "added");
        let s = status(&wc).unwrap();
        assert_eq!(change_of(&s, "mod.txt"), Some(Change::Modified));
        assert_eq!(change_of(&s, "del.txt"), Some(Change::Deleted));
        assert_eq!(change_of(&s, "add.txt"), Some(Change::Added));
        assert_eq!(change_of(&s, "keep.txt"), None);
    }

    #[cfg(unix)]
    #[test]
    fn status_skips_sockets() {
        let d = tempfile::tempdir().unwrap();
        let mut wc = wc(d.path());
        write(d.path(), "a.txt", "a");
        track_all(&mut wc);
        let _sock = std::os::unix::net::UnixListener::bind(d.path().join("app.sock")).unwrap();
        let s = status(&wc).unwrap();
        assert!(s.is_clean(), "{:?}", s.entries);
    }

    /// A FIFO must be skipped without being opened: opening one for reading
    /// blocks until a writer appears, so a regression hangs rather than fails.
    #[cfg(unix)]
    #[test]
    fn status_skips_fifos_without_opening_them() {
        let d = tempfile::tempdir().unwrap();
        let mut wc = wc(d.path());
        write(d.path(), "a.txt", "a");
        track_all(&mut wc);
        let made = std::process::Command::new("mkfifo")
            .arg(d.path().join("x.fifo"))
            .status()
            .unwrap();
        assert!(made.success());
        let (tx, rx) = std::sync::mpsc::channel();
        std::thread::spawn(move || {
            let r = status(&wc).map(|s| s.entries.len());
            let _ = tx.send(r.map_err(|e| e.to_string()));
        });
        let got = rx
            .recv_timeout(std::time::Duration::from_secs(10))
            .expect("status hung on a FIFO");
        assert_eq!(got.unwrap(), 0);
    }

    /// scan_file refuses a FIFO itself, before opening it, whatever walk
    /// skipped: a recorded path reaches it without walk.
    #[cfg(unix)]
    #[test]
    fn scan_file_refuses_a_fifo_without_opening_it() {
        let d = tempfile::tempdir().unwrap();
        let at = d.path().join("x.fifo");
        let c = std::ffi::CString::new(at.to_str().unwrap()).unwrap();
        assert_eq!(unsafe { libc::mkfifo(c.as_ptr(), 0o600) }, 0);
        let md = fs::symlink_metadata(&at).unwrap();
        let (tx, rx) = std::sync::mpsc::channel();
        std::thread::spawn(move || {
            let _ = tx.send(scan_file(&at, &md, None).map_err(|e| e.to_string()));
        });
        let got = rx
            .recv_timeout(std::time::Duration::from_secs(10))
            .expect("scan_file opened the FIFO");
        let e = got.unwrap_err();
        assert!(e.contains("neither a regular file nor a link"), "{e}");
    }

    #[test]
    fn same_size_edit_is_detected() {
        let d = tempfile::tempdir().unwrap();
        let mut wc = wc(d.path());
        write(d.path(), "f.txt", "aaaa");
        track_all(&mut wc);
        // Same size, different content, mtime advanced: must rehash.
        std::thread::sleep(std::time::Duration::from_millis(20));
        write(d.path(), "f.txt", "bbbb");
        let s = status(&wc).unwrap();
        assert_eq!(change_of(&s, "f.txt"), Some(Change::Modified));
    }

    fn set_mtime(dir: &Path, rel: &str, t: std::time::SystemTime) {
        let f = fs::OpenOptions::new()
            .write(true)
            .open(dir.join(rel))
            .unwrap();
        f.set_modified(t).unwrap();
    }

    /// A same-size edit within the timestamp tick of the state write leaves
    /// size and mtime as recorded; saving must have marked the entry racy.
    /// The tick is pinned by setting the mtime explicitly (ahead of the
    /// save), so this does not depend on the filesystem's granularity.
    #[test]
    fn same_size_edit_in_the_tick_of_the_state_write_is_detected() {
        let d = tempfile::tempdir().unwrap();
        let mut wc = wc(d.path());
        let tick = std::time::SystemTime::now() + std::time::Duration::from_secs(3600);
        write(d.path(), "f.txt", "aaaa");
        set_mtime(d.path(), "f.txt", tick);
        track_all(&mut wc);
        wc.save_state().unwrap();

        write(d.path(), "f.txt", "bbbb");
        set_mtime(d.path(), "f.txt", tick);
        let wc = WorkCopy::open(d.path()).unwrap();
        let s = status(&wc).unwrap();
        assert_eq!(change_of(&s, "f.txt"), Some(Change::Modified));
    }

    /// The marks are made in the state in memory too: a scan in the same
    /// process rehashes the file, and a later save, past the tick, keeps the
    /// mark instead of writing the real mtime back.
    #[test]
    fn racy_marks_hold_in_memory_and_through_a_later_save() {
        let d = tempfile::tempdir().unwrap();
        let mut wc = wc(d.path());
        write(d.path(), "f.txt", "aaaa");
        let tick = fs::metadata(d.path().join("f.txt"))
            .unwrap()
            .modified()
            .unwrap();
        track_all(&mut wc);
        {
            let _in_tick = crate::state::pin_fs_clock(&[i64::MIN + 1, i64::MAX]);
            wc.save_state().unwrap();
            assert_eq!(
                wc.state.files["f.txt"].mtime_ns,
                crate::state::RACY_MTIME_NS
            );
            wc.save_state().unwrap();
        }
        write(d.path(), "f.txt", "bbbb");
        set_mtime(d.path(), "f.txt", tick);
        assert_eq!(
            change_of(&status(&wc).unwrap(), "f.txt"),
            Some(Change::Modified)
        );
        let wc = WorkCopy::open(d.path()).unwrap();
        assert_eq!(
            change_of(&status(&wc).unwrap(), "f.txt"),
            Some(Change::Modified)
        );
    }

    /// Entries older than the state write keep their cached hash: the racy
    /// marking must not turn every status into a full rehash.
    #[test]
    fn entries_older_than_the_state_write_stay_cached() {
        let d = tempfile::tempdir().unwrap();
        let mut wc = wc(d.path());
        let old = std::time::UNIX_EPOCH + std::time::Duration::from_secs(1_000_000_000);
        write(d.path(), "f.txt", "aaaa");
        set_mtime(d.path(), "f.txt", old);
        track_all(&mut wc);
        wc.save_state().unwrap();
        let wc = WorkCopy::open(d.path()).unwrap();
        let recorded = &wc.state.files["f.txt"];
        assert_eq!(
            recorded.mtime_ns,
            mtime_ns(&fs::metadata(d.path().join("f.txt")).unwrap())
        );
        // Same stat, different bytes: proof the cache was used, not the file.
        write(d.path(), "f.txt", "bbbb");
        set_mtime(d.path(), "f.txt", old);
        assert!(status(&wc).unwrap().is_clean());
    }

    #[cfg(unix)]
    #[test]
    fn detects_exec_bit_and_symlink_changes() {
        use std::os::unix::fs::{symlink, PermissionsExt};
        let d = tempfile::tempdir().unwrap();
        let mut wc = wc(d.path());
        write(d.path(), "run.sh", "#!/bin/sh\n");
        symlink("target-a", d.path().join("link")).unwrap();
        track_all(&mut wc);
        assert_eq!(wc.state.files["link"].kind, FileKind::Symlink);
        assert!(status(&wc).unwrap().is_clean());

        let p = d.path().join("run.sh");
        let mut perm = fs::metadata(&p).unwrap().permissions();
        perm.set_mode(0o755);
        fs::set_permissions(&p, perm).unwrap();
        fs::remove_file(d.path().join("link")).unwrap();
        symlink("target-b", d.path().join("link")).unwrap();
        let s = status(&wc).unwrap();
        assert_eq!(change_of(&s, "run.sh"), Some(Change::Modified));
        assert_eq!(change_of(&s, "link"), Some(Change::Modified));
    }

    /// A marker file saved with bytes that are not UTF-8 is still
    /// conflicted; such a file without markers is not.
    #[test]
    fn markers_count_in_a_file_that_is_not_utf8() {
        let d = tempfile::tempdir().unwrap();
        let wc = wc(d.path());
        fs::write(
            d.path().join("a.txt"),
            b"<<<<<<< main (landed)\n\xe9t\xe9\n=======\nsummer\n>>>>>>> yours\n",
        )
        .unwrap();
        assert!(still_conflicted(&wc, "a.txt"));
        fs::write(d.path().join("a.txt"), b"\xe9t\xe9\nsummer\n").unwrap();
        assert!(!still_conflicted(&wc, "a.txt"));
        fs::write(d.path().join("a.txt"), b"Title\r\n=======\r\n\xff\r\n").unwrap();
        assert!(
            !still_conflicted(&wc, "a.txt"),
            "a heading underline is no marker"
        );
    }

    /// A link target that is not UTF-8 is read as its bytes: two such
    /// targets differ, where both used to read as the same U+FFFD.
    #[cfg(unix)]
    #[test]
    fn a_link_target_that_is_not_utf8_keeps_its_bytes() {
        use std::ffi::OsStr;
        use std::os::unix::ffi::OsStrExt;
        use std::os::unix::fs::symlink;
        let d = tempfile::tempdir().unwrap();
        let mut wc = wc(d.path());
        let link = d.path().join("link");
        symlink(OsStr::from_bytes(b"t\xff"), &link).unwrap();
        let md = fs::symlink_metadata(&link).unwrap();
        assert_eq!(read_content(&link, &md).unwrap(), b"t\xff");
        track_all(&mut wc);
        assert!(status(&wc).unwrap().is_clean());
        fs::remove_file(&link).unwrap();
        symlink(OsStr::from_bytes(b"t\xfe"), &link).unwrap();
        let s = status(&wc).unwrap();
        assert_eq!(change_of(&s, "link"), Some(Change::Modified));
    }

    /// Without an exec bit to read, a tracked executable stays one and a
    /// new file is regular: no kind change can come from this platform.
    #[cfg(not(unix))]
    #[test]
    fn without_an_exec_bit_the_stored_kind_is_kept() {
        let d = tempfile::tempdir().unwrap();
        write(d.path(), "run.sh", "#!/bin/sh\n");
        let p = d.path().join("run.sh");
        let md = fs::metadata(&p).unwrap();
        let stored = FileState {
            content: Hash::of_blob(b"other"),
            kind: FileKind::Executable,
            size: 1,
            mtime_ns: 0,
        };
        let s = scan_file(&p, &md, Some(&stored)).unwrap();
        assert_eq!(s.kind, FileKind::Executable);
        assert_eq!(
            s.content,
            Hash::of_blob(b"#!/bin/sh\n"),
            "content is rehashed"
        );
        assert_eq!(scan_file(&p, &md, None).unwrap().kind, FileKind::Regular);
        let regular = FileState {
            kind: FileKind::Regular,
            ..stored
        };
        assert_eq!(
            scan_file(&p, &md, Some(&regular)).unwrap().kind,
            FileKind::Regular
        );
    }

    fn renames_of(wc: &WorkCopy, old: &BTreeMap<Hash, Vec<u8>>) -> Vec<(String, String, u8)> {
        let st = status(wc).unwrap();
        working_renames(wc, &st, RenameOptions::default(), |h| old.get(h).cloned())
            .renames
            .into_iter()
            .map(|r| (r.from.to_string(), r.to.to_string(), r.similarity))
            .collect()
    }

    #[test]
    fn working_copy_renames_exact_and_similar() {
        let d = tempfile::tempdir().unwrap();
        let mut wc = wc(d.path());
        let long: String = (0..10).map(|i| format!("line {i}\n")).collect();
        write(d.path(), "same.txt", "unchanged body\n");
        write(d.path(), "edit.txt", &long);
        write(d.path(), "gone.txt", "only deleted\n");
        track_all(&mut wc);
        let old: BTreeMap<Hash, Vec<u8>> = [
            ("unchanged body\n".to_string()),
            long.clone(),
            "only deleted\n".to_string(),
        ]
        .into_iter()
        .map(|b| (Hash::of_blob(b.as_bytes()), b.into_bytes()))
        .collect();
        assert!(renames_of(&wc, &old).is_empty());

        fs::remove_file(d.path().join("same.txt")).unwrap();
        fs::remove_file(d.path().join("edit.txt")).unwrap();
        fs::remove_file(d.path().join("gone.txt")).unwrap();
        write(d.path(), "dir/same.txt", "unchanged body\n");
        write(d.path(), "dir/edit.txt", &format!("{long}more\n"));
        write(d.path(), "fresh.txt", "brand new\n");
        let got = renames_of(&wc, &old);
        assert_eq!(got.len(), 2, "{got:?}");
        assert_eq!(got[0], ("edit.txt".into(), "dir/edit.txt".into(), 96));
        assert_eq!(got[1], ("same.txt".into(), "dir/same.txt".into(), 100));
        // Without the old blobs only the exact rename is found.
        let st = status(&wc).unwrap();
        let exact = working_renames(&wc, &st, RenameOptions::default(), |_| None);
        assert_eq!(exact.renames.len(), 1);
    }

    #[test]
    fn conflicts_show_until_markers_removed() {
        let d = tempfile::tempdir().unwrap();
        let mut wc = wc(d.path());
        write(d.path(), "c.txt", "base");
        track_all(&mut wc);
        write(
            d.path(),
            "c.txt",
            "<<<<<<< ours\nx\n=======\ny\n>>>>>>> theirs\n",
        );
        wc.state.conflicts.push("c.txt".into());
        let s = status(&wc).unwrap();
        assert_eq!(change_of(&s, "c.txt"), Some(Change::Conflicted));
        assert!(s.has_conflicts());
        // Half-removed markers still count; a heading underline does not.
        for leftover in ["x\n>>>>>>> theirs\n", "||||||| base\nx\n"] {
            write(d.path(), "c.txt", leftover);
            let s = status(&wc).unwrap();
            assert_eq!(
                change_of(&s, "c.txt"),
                Some(Change::Conflicted),
                "{leftover:?}"
            );
        }
        write(d.path(), "c.txt", "Title\n=======\nresolved");
        let s = status(&wc).unwrap();
        assert_eq!(change_of(&s, "c.txt"), Some(Change::Modified));
    }
}
