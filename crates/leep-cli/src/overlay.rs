//! Put a changeset's tree on disk as *uncommitted* changes on top of a new
//! base, without losing what is in the working copy.
//!
//! `sync` and `stash apply` snapshot the local changes on the server, ask it
//! to rebase the snapshot onto the new base, and then call [`apply`] with the
//! result. [`apply`] touches the disk only after everything it needs has been
//! fetched, writes each file through a temp file and rename, and saves the
//! state last. If any step fails, files already written are put back.

use std::collections::{BTreeMap, BTreeSet, HashSet};
use std::fs;
use std::path::Path;

use leep_core::api::{Conflict, FileInfo, RebaseRequest, RebaseResponse};
use leep_core::{ChangesetId, FileChange, FileKind, Hash, RepoPath};

use crate::commands::Ctx;
use crate::error::{CliError, Result};
use crate::fmt::one_line;
use crate::markers::{relabel, Labels};
use crate::materialize::{
    check_not_in_the_way, clear_tmp, list_files, remove_file, tmp_dir, write_file, Stats,
};
use crate::materialize::{download, same_kind, stage, Expect, OwnWrites};
use crate::state::{
    ConflictSide, ConflictSides, FileState, MergeState, Overlaying, PickState, SideFile,
};
use crate::status::{self, mtime_ns, read_content, scan_file, Change, Status};

/// What a path should contain once the overlay is applied.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Want {
    File {
        content: Hash,
        kind: FileKind,
        size: u64,
    },
    /// Conflict markers written by the CLI from the server's merge result.
    Text { text: String, kind: FileKind },
}

impl Want {
    fn from_info(i: &FileInfo) -> Want {
        Want::File {
            content: i.content,
            kind: i.kind,
            size: i.size,
        }
    }

    fn hash(&self) -> Hash {
        match self {
            Want::File { content, .. } => *content,
            Want::Text { text, .. } => Hash::of_blob(text.as_bytes()),
        }
    }

    pub(crate) fn kind(&self) -> FileKind {
        match self {
            Want::File { kind, .. } | Want::Text { kind, .. } => *kind,
        }
    }
}

/// Which side of a conflict with no text merge stays on disk.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Keep {
    /// The rebased changeset's side: local edits being carried (`sync`, `stash`).
    Theirs,
    /// The working copy's side: the base already on disk (`merge`,
    /// `cherry-pick`, `revert`).
    Ours,
}

/// What the plan leaves waiting for a `leep commit`.
#[derive(Debug, PartialEq, Eq)]
pub enum Pending {
    Merge(MergeState),
    Pick(PickState),
}

#[derive(Debug)]
pub struct Plan {
    pub new_base: ChangesetId,
    /// Files of `new_base` under the sparse prefixes; becomes the state.
    pub base_files: BTreeMap<String, FileInfo>,
    /// Desired disk content; a path not listed must not exist.
    pub want: BTreeMap<String, Want>,
    /// Paths that got conflict markers.
    pub conflicts: Vec<String>,
    /// Conflicting paths with no text merge: one side was kept (see [`Keep`]).
    pub unmerged: Vec<String>,
    /// Recorded in the state with the rest, so a half-done merge, pick or
    /// revert is never saved without its files.
    pub pending: Option<Pending>,
    /// Both sides of every conflicting path, for `leep resolve --ours/--theirs`.
    pub sides: BTreeMap<String, ConflictSides>,
}

/// The two sides of the server's conflict `c`, named as the markers name
/// them: `ours` is the `<<<<<<<` side (the server's `ours`).
pub fn sides_of(c: &Conflict, labels: &Labels) -> ConflictSides {
    let side = |label: &str, f: &Option<FileInfo>| ConflictSide {
        label: label.to_string(),
        file: f.as_ref().map(|i| SideFile {
            content: i.content,
            kind: i.kind,
            size: i.size,
        }),
    };
    ConflictSides {
        ours: side(&labels.ours, &c.ours),
        theirs: side(&labels.theirs, &c.theirs),
    }
}

/// Ask the server to rebase `change` (a snapshot) onto `onto` and turn the
/// answer into a [`Plan`]. Nothing local changes. Conflicts are never
/// resolved here: they become marker files, as in `land`.
pub fn plan(ctx: &Ctx, change: ChangesetId, onto: ChangesetId, labels: &Labels) -> Result<Plan> {
    let base_files = list_files(ctx, &onto)?;
    let resp = ctx.client.rebase(&RebaseRequest {
        changeset: change,
        onto,
    })?;
    match resp {
        RebaseResponse::Rebased { id } => {
            let want = list_files(ctx, &id)?
                .into_iter()
                .map(|(p, f)| (p, Want::from_info(&f)))
                .collect();
            Ok(Plan {
                new_base: onto,
                base_files,
                want,
                conflicts: Vec::new(),
                unmerged: Vec::new(),
                pending: None,
                sides: BTreeMap::new(),
            })
        }
        RebaseResponse::Conflicts {
            conflicts: found,
            clean,
        } => plan_conflicts(ctx, onto, base_files, found, clean, Keep::Theirs, labels),
    }
}

/// The kind of a conflict's marker file: the side kept on disk (`mine`)
/// decides, else the other side, else a plain file.
pub(crate) fn marker_kind(mine: Option<&FileInfo>, other: Option<&FileInfo>) -> FileKind {
    mine.or(other).map_or(FileKind::Regular, |i| i.kind)
}

/// The disk state for a conflicted server answer: `clean` changes on top of
/// `onto`'s files, marker text where the server has one, and for a conflict
/// with no text merge the side `keep` names. `sync` and `stash apply` use it,
/// and so do `merge`, `cherry-pick` and `revert`; they differ only in whose
/// edits are on disk.
pub fn plan_conflicts(
    ctx: &Ctx,
    onto: ChangesetId,
    base_files: BTreeMap<String, FileInfo>,
    found: Vec<Conflict>,
    clean: BTreeMap<RepoPath, FileChange>,
    keep: Keep,
    labels: &Labels,
) -> Result<Plan> {
    let outside: Vec<String> = clean
        .keys()
        .chain(found.iter().map(|c| &c.path))
        .map(|p| p.to_string())
        .filter(|p| !ctx.wc.in_scope(p))
        .collect();
    if !outside.is_empty() {
        return Err(CliError::user(format!(
            "cannot apply here: the changes touch paths outside this sparse \
             checkout ({}); widen it with `leep checkout @ --add-prefix PATH`",
            outside.join(", ")
        )));
    }
    let mut want: BTreeMap<String, Want> = base_files
        .iter()
        .map(|(p, f)| (p.clone(), Want::from_info(f)))
        .collect();
    for (path, change) in clean {
        match change {
            FileChange::Modify {
                content,
                kind,
                size,
            } => want.insert(
                path.to_string(),
                Want::File {
                    content,
                    kind,
                    size,
                },
            ),
            FileChange::Delete => want.remove(path.as_str()),
        };
    }
    let mut conflicts = Vec::new();
    let mut unmerged = Vec::new();
    let mut sides = BTreeMap::new();
    for c in found {
        let path = c.path.to_string();
        sides.insert(path.clone(), sides_of(&c, labels));
        let (mine, other) = match keep {
            Keep::Theirs => (&c.theirs, &c.ours),
            Keep::Ours => (&c.ours, &c.theirs),
        };
        match (&c.merged_with_markers, mine) {
            (Some(text), mine) => {
                let kind = marker_kind(mine.as_ref(), other.as_ref());
                want.insert(
                    path.clone(),
                    Want::Text {
                        text: relabel(text, labels),
                        kind,
                    },
                );
                conflicts.push(path);
            }
            (None, Some(m)) => {
                want.insert(path.clone(), Want::from_info(m));
                unmerged.push(path);
            }
            (None, None) => {
                want.remove(&path);
                unmerged.push(path);
            }
        }
    }
    Ok(Plan {
        new_base: onto,
        base_files,
        want,
        conflicts,
        unmerged,
        pending: None,
        sides,
    })
}

/// What a file undone by the journal looked like before it was changed,
/// what the command left there (`None` while not yet done; `Some(None)`
/// removed), so a file changed again after that is not put back over, and
/// whether its earlier bytes were already saved aside.
struct Undo {
    path: String,
    prev: Option<(Vec<u8>, FileKind)>,
    wrote: Option<Option<(Hash, FileKind)>>,
    saved: bool,
}

/// What a rollback could not do: paths it failed to put back; paths
/// changed again after the command wrote them, left as they are; the
/// folder their earlier content was saved in, and those whose earlier
/// content could not be saved, with why.
#[derive(Default)]
struct NotPutBack {
    failed: Vec<String>,
    kept: Vec<String>,
    saved_in: Option<std::path::PathBuf>,
    unsaved: Vec<(String, String)>,
}

/// What stays in the directory `abs` (walked without following links):
/// the first file this change does not remove, or an empty directory,
/// which no removal prunes. Said as the end of a sentence.
fn first_file_left(abs: &Path, path: &str, todo: &[&String], plan: &Plan) -> Option<String> {
    let removed: HashSet<&str> = todo
        .iter()
        .filter(|p| !plan.want.contains_key(**p))
        .map(|p| p.as_str())
        .collect();
    let mut stack = vec![(abs.to_path_buf(), path.to_string())];
    while let Some((dir, rel)) = stack.pop() {
        let Ok(entries) = fs::read_dir(&dir) else {
            return Some(format!("{rel} in it stays"));
        };
        let mut entries = entries.flatten().peekable();
        if entries.peek().is_none() {
            return Some(if rel == path {
                "it is empty; leep does not remove a directory it did not empty".into()
            } else {
                format!("the empty directory {rel} in it stays")
            });
        }
        for e in entries {
            let name = e.file_name().to_string_lossy().into_owned();
            let child = format!("{rel}/{name}");
            match e.file_type() {
                Ok(t) if t.is_dir() => stack.push((e.path(), child)),
                _ if removed.contains(child.as_str()) => {}
                _ => return Some(format!("{child} in it stays")),
            }
        }
    }
    None
}

/// What is on disk now: the recorded files, except where status saw an
/// edit; and the paths status saw edited.
type Disk = BTreeMap<String, Option<(Hash, FileKind)>>;

fn disk_now(ctx: &Ctx) -> Result<(Disk, HashSet<String>)> {
    let st = status::status(&ctx.wc)?;
    // What is on disk now: the recorded files, except where status saw an edit.
    let mut disk: BTreeMap<String, Option<(Hash, FileKind)>> = ctx
        .wc
        .state
        .files
        .iter()
        .map(|(p, f)| (p.clone(), Some((f.content, f.kind))))
        .collect();
    let mut dirty: HashSet<String> = HashSet::new();
    for e in &st.entries {
        dirty.insert(e.path.clone());
        match (e.change, &e.now) {
            (Change::Deleted, _) => disk.insert(e.path.clone(), None),
            (_, Some(n)) => disk.insert(e.path.clone(), Some((n.content, n.kind))),
            (_, None) => None,
        };
    }
    Ok((disk, dirty))
}

/// The paths whose file must change, removals first: a file may take the
/// place of a directory the same change empties (`dir/a` goes, `dir`
/// comes).
fn todo_of<'a>(plan: &'a Plan, disk: &'a Disk) -> Vec<&'a String> {
    let mut todo: BTreeSet<&String> = BTreeSet::new();
    for p in plan.want.keys().chain(disk.keys()) {
        let now = disk.get(p).copied().flatten();
        let same = match (plan.want.get(p), now) {
            (None, None) => true,
            (Some(w), Some((h, k))) => w.hash() == h && w.kind() == k,
            _ => false,
        };
        if !same {
            todo.insert(p);
        }
    }

    let (gone, made): (Vec<&String>, Vec<&String>) =
        todo.into_iter().partition(|p| !plan.want.contains_key(*p));
    gone.into_iter().chain(made).collect()
}

/// Every check [`apply`] makes before it writes, writing nothing: for
/// `leep apply --check`, whose new contents are not in the cache.
pub fn check(ctx: &Ctx, plan: &Plan) -> Result<()> {
    let (disk, _) = disk_now(ctx)?;
    let todo = todo_of(plan, &disk);
    precheck(ctx, plan, &disk, &todo, false)
}

/// Everything that can fail without touching the disk; with `fetch`, the
/// contents to write are fetched into the cache.
fn precheck(ctx: &Ctx, plan: &Plan, disk: &Disk, todo: &[&String], fetch: bool) -> Result<()> {
    for p in todo {
        let abs = ctx.wc.abs_for_write(p)?;
        // A directory this change empties is not in the way.
        let emptied =
            plan.want.contains_key(*p) && fs::symlink_metadata(&abs).is_ok_and(|md| md.is_dir());
        if emptied {
            if let Some(left) = first_file_left(&abs, p, todo, plan) {
                return Err(CliError::user(format!("{p} is a directory, and {left}")));
            }
        }
        // A file this change keeps (an ignored one, say) where a directory
        // must be: the write would fail on it.
        if plan.want.contains_key(*p) {
            let removed =
                |a: &str| todo.iter().any(|t| t.as_str() == a) && !plan.want.contains_key(a);
            let mut at = 0;
            while let Some(i) = p[at..].find('/') {
                let anc = &p[..at + i];
                let md = fs::symlink_metadata(ctx.wc.root.join(anc));
                if let Some(m) = md.ok().filter(|m| !m.is_dir() && !removed(anc)) {
                    let what = if m.file_type().is_symlink() {
                        "a symbolic link"
                    } else {
                        "a file"
                    };
                    return Err(CliError::user(format!(
                        "{p}: {anc} is {what}, not a directory"
                    )));
                }
                at += i + 1;
            }
        }
        let free = !emptied && disk.get(*p).copied().flatten().is_none();
        match plan.want.get(*p) {
            Some(Want::File { content, .. }) => {
                if fetch {
                    ctx.cache.fetch(&ctx.client, content)?;
                }
                if free {
                    check_not_in_the_way(&abs, p, content)?;
                }
            }
            Some(w @ Want::Text { .. }) if free => {
                check_not_in_the_way(&abs, p, &w.hash())?;
            }
            Some(Want::Text { .. }) => {}
            None => {}
        }
    }
    Ok(())
}

/// Make the disk match `plan.want`, and record `plan.new_base` and its files
/// as the state, so the difference shows up as local changes.
///
/// `seen` is the status the command took before it asked the server for
/// the plan, the local edits the plan carries; `None` when the command
/// required a clean working copy, which the recorded state then describes.
/// A file about to be written or removed that changed since (edited while
/// the server worked or the blobs downloaded) stops the command before its
/// first write; one changed while files are being written stops it, and
/// what was written is put back. Either way the edit is kept.
pub fn apply(ctx: &mut Ctx, plan: &Plan, seen: Option<&Status>) -> Result<Stats> {
    apply_with(ctx, plan, seen, None)
}

/// [`apply`] for a command that saved the local changes it carries as
/// `snapshot` first (`sync`, `land`'s carry): an error that loses a
/// file's earlier content names the snapshot to get it back from. Without
/// one, a file holding uncommitted edits is copied under `.leep/saved/`
/// before it is replaced, as nothing else holds those bytes.
pub fn apply_with(
    ctx: &mut Ctx,
    plan: &Plan,
    seen: Option<&Status>,
    snapshot: Option<ChangesetId>,
) -> Result<Stats> {
    clear_tmp(&ctx.wc.root);
    let tmp = tmp_dir(&ctx.wc.root);
    let (disk, dirty) = disk_now(ctx)?;
    let todo = todo_of(plan, &disk);
    precheck(ctx, plan, &disk, &todo, false)?;
    // Every blob before the first write, batched where the server can.
    download(
        ctx,
        todo.iter().filter_map(|p| match plan.want.get(p.as_str()) {
            Some(Want::File { content, size, .. }) => Some((*content, *size)),
            _ => None,
        }),
    )?;
    let expect = expectations(ctx, plan, &todo, seen);
    let mut edited: Vec<&str> = todo
        .iter()
        .filter(|p| expect.get(p.as_str()).is_some_and(|e| !e.holds(&ctx.wc, p)))
        .map(|p| p.as_str())
        .collect();
    if !edited.is_empty() {
        edited.sort_unstable();
        return Err(edited_before_writing(&edited));
    }

    let before = ctx.wc.state.clone();
    // The journal lives in memory, so a process killed while writing
    // cannot roll back, and until the final save a merge or pick is not
    // recorded as in progress (a commit would drop its other parent) and
    // markers would pass for plain edits. So the files about to be written
    // are recorded first; while they are, commands refuse
    // (`Ctx::refuse_interrupted`) until a checkout puts them back.
    if !todo.is_empty() {
        ctx.wc.state.overlaying = Some(Overlaying {
            base: before.base,
            paths: todo.iter().map(|p| p.to_string()).collect(),
        });
        if let Err(e) = ctx.wc.save_state() {
            ctx.wc.state = before;
            return Err(e);
        }
    }

    let mut journal: Vec<Undo> = Vec::new();
    let mut stats = Stats::default();
    let mut written: HashSet<&str> = HashSet::new();
    let mut own = OwnWrites::new(&ctx.wc.root);
    let mut saved_in: Option<std::path::PathBuf> = None;
    let outcome = (|| -> Result<()> {
        for p in &todo {
            let abs = ctx.wc.abs_for_write(p)?;
            crate::materialize::test_hook::before_write(p);
            if expect
                .get(p.as_str())
                .is_some_and(|e| !e.holds(&ctx.wc, p) && !own.explains(&ctx.wc, p))
            {
                return Err(edited_while_writing(p));
            }
            let prev = match fs::symlink_metadata(&abs) {
                Ok(md) => {
                    let kind = scan_file(&abs, &md, None)?.kind;
                    Some((read_content(&abs, &md)?, kind))
                }
                Err(_) => None,
            };
            // Uncommitted edits with no snapshot to hold them: keep a copy
            // before writing over them, or do not write over them.
            let uncommitted = matches!(expect.get(p.as_str()), Some(Expect::Seen(Some(_), _, _)));
            let saved = match &prev {
                Some((data, kind)) if uncommitted && snapshot.is_none() => {
                    save_aside(ctx, &mut saved_in, p, data, *kind).map_err(|e| {
                        CliError::user(format!(
                            "could not save a copy of {}, which holds uncommitted changes, \
                             before writing over it ({e}); nothing of it was written",
                            one_line(p)
                        ))
                    })?;
                    true
                }
                _ => false,
            };
            journal.push(Undo {
                path: p.to_string(),
                prev,
                wrote: None,
                saved,
            });
            match plan.want.get(*p) {
                Some(Want::File { content, kind, .. }) => {
                    let data = ctx.cache.get(content).ok_or_else(|| {
                        CliError::server(format!("blob {content} vanished from the cache"))
                    })?;
                    write_file(&tmp, &abs, &data, *kind)?;
                    stats.written += 1;
                    written.insert(p.as_str());
                }
                Some(Want::Text { text, kind }) => {
                    write_file(&tmp, &abs, text.as_bytes(), *kind)?;
                    stats.written += 1;
                    written.insert(p.as_str());
                }
                None => {
                    if remove_file(&ctx.wc.root, &abs)? {
                        stats.removed += 1;
                    }
                }
            }
            let left = plan.want.get(*p).map(|w| (w.hash(), w.kind()));
            own.wrote(p, left);
            if let Some(u) = journal.last_mut() {
                u.wrote = Some(left);
            }
        }
        Ok(())
    })();
    let outcome = outcome.and_then(|()| {
        let mut files = BTreeMap::new();
        for (p, nb) in &plan.base_files {
            let matches_base = matches!(plan.want.get(p), Some(Want::File { content, kind, .. })
                if *content == nb.content && *kind == nb.kind);
            let reuse = before
                .files
                .get(p)
                .filter(|o| {
                    o.content == nb.content
                        && o.kind == nb.kind
                        && !dirty.contains(p)
                        && !written.contains(p.as_str())
                })
                .cloned();
            let state = match (matches_base, reuse) {
                (true, Some(o)) => o,
                (true, None) => FileState {
                    content: nb.content,
                    kind: nb.kind,
                    size: nb.size,
                    mtime_ns: mtime_ns(&fs::symlink_metadata(ctx.wc.abs(p))?),
                },
                // Differs from the base on disk: an impossible mtime makes
                // status rehash it instead of trusting size and time.
                (false, _) => FileState::unverified(nb.content, nb.kind, nb.size),
            };
            files.insert(p.clone(), state);
        }
        ctx.wc.state.files = files;
        ctx.wc.state.base = Some(plan.new_base);
        ctx.wc.state.conflicts = plan.conflicts.clone();
        ctx.wc.state.unresolved = plan.unmerged.clone();
        ctx.wc.state.sides = plan.sides.clone();
        ctx.wc.state.overlaying = None;
        match &plan.pending {
            Some(Pending::Merge(m)) => ctx.wc.state.merge_in_progress = Some(m.clone()),
            Some(Pending::Pick(p)) => ctx.wc.state.pick_in_progress = Some(p.clone()),
            None => {}
        }
        ctx.wc.save_state()
    });
    if let Err(e) = outcome {
        let base = before.base;
        ctx.wc.state = before;
        let mut left = rollback(ctx, journal, saved_in);
        if !todo.is_empty() {
            // Clear the record of the write, unless a file could not be put
            // back: then it stays a mix, and commands keep refusing.
            if !left.failed.is_empty() {
                ctx.wc.state.overlaying = Some(Overlaying {
                    base: ctx.wc.state.base,
                    paths: left.failed.clone(),
                });
            }
            let _ = ctx.wc.save_state();
        }
        left.kept.sort_unstable();
        return Err(not_put_back(e, &left, snapshot, base));
    }
    // The edits the copies held are carried into what was written.
    if let Some(d) = saved_in {
        let _ = fs::remove_dir_all(d);
    }
    Ok(stats)
}

/// What each path in `todo` held when the command looked at the working
/// copy (`seen`, or the recorded state for a command that required it
/// clean), for [`apply`]'s checks before it writes.
fn expectations(
    ctx: &Ctx,
    plan: &Plan,
    todo: &[&String],
    seen: Option<&Status>,
) -> BTreeMap<String, Expect> {
    let reported: BTreeMap<&str, Option<(Hash, FileKind)>> = seen
        .map(|st| {
            st.entries
                .iter()
                .map(|e| (e.path.as_str(), e.now.as_ref().map(|n| (n.content, n.kind))))
                .collect()
        })
        .unwrap_or_default();
    todo.iter()
        .map(|p| {
            let want = plan.want.get(p.as_str()).map(Want::hash);
            let e = Expect::of(
                reported.get(p.as_str()),
                ctx.wc.state.files.get(p.as_str()),
                want,
            );
            (p.to_string(), e)
        })
        .collect()
}

/// The error for files changed after the command looked at the working
/// copy, before anything was written.
fn edited_before_writing(paths: &[&str]) -> CliError {
    let shown: Vec<String> = paths.iter().take(5).map(|p| one_line(p)).collect();
    let more = match paths.len().saturating_sub(shown.len()) {
        0 => String::new(),
        n => format!(" and {n} more"),
    };
    CliError::user(format!(
        "{}{more} changed while leep was preparing the files to write; nothing was \
         written, and your edits are kept",
        shown.join(", ")
    ))
    .with_hint("the working copy is as it was before this command, with your edits; run it again")
}

/// The error for a file changed while files were being written; [`apply`]
/// then puts back what it wrote.
fn edited_while_writing(path: &str) -> CliError {
    CliError::user(format!(
        "{} changed while leep was writing files; what this command wrote was put back, \
         and your edit is kept",
        one_line(path)
    ))
    .with_hint("the working copy is as it was before this command, with your edit; run it again")
}

/// Undo the journal newest first. A path that no longer holds what the
/// command left there was changed again since: it is left as it is, and
/// what it held before the command (perhaps uncommitted work) is saved
/// under `.leep/saved/` rather than written over it.
fn rollback(ctx: &Ctx, journal: Vec<Undo>, saved_in: Option<std::path::PathBuf>) -> NotPutBack {
    let mut left = NotPutBack {
        saved_in,
        ..NotPutBack::default()
    };
    let mut own = OwnWrites::new(&ctx.wc.root);
    for u in &journal {
        if let Some(w) = u.wrote {
            own.wrote(&u.path, w);
        }
    }
    for u in journal.into_iter().rev() {
        let Ok(abs) = ctx.wc.abs_for_write(&u.path) else {
            left.failed.push(u.path);
            continue;
        };
        if let Some(wrote) = u.wrote {
            if !still_holds(&abs, wrote) && !own.explains(&ctx.wc, &u.path) {
                if let (Some((data, kind)), false) = (&u.prev, u.saved) {
                    if let Err(e) = save_aside(ctx, &mut left.saved_in, &u.path, data, *kind) {
                        left.unsaved.push((u.path.clone(), e.to_string()));
                    }
                }
                left.kept.push(u.path);
                continue;
            }
        }
        let ok = match &u.prev {
            Some((data, kind)) => write_file(&tmp_dir(&ctx.wc.root), &abs, data, *kind).is_ok(),
            // Never written (the write itself failed): leave its directories,
            // which may be the user's, alone.
            None if fs::symlink_metadata(&abs).is_err() => true,
            None => remove_file(&ctx.wc.root, &abs).is_ok(),
        };
        if !ok {
            left.failed.push(u.path);
        }
    }
    left
}

/// Whether `abs` holds what the command left there: that content, or
/// nothing when it removed the file.
fn still_holds(abs: &Path, wrote: Option<(Hash, FileKind)>) -> bool {
    match (fs::symlink_metadata(abs), wrote) {
        (Err(e), None) => e.kind() == std::io::ErrorKind::NotFound,
        (Ok(md), Some((h, kind))) if !md.is_dir() => {
            scan_file(abs, &md, None).is_ok_and(|f| f.content == h && same_kind(f.kind, kind))
        }
        _ => false,
    }
}

/// Save what `path` held before the command under one new folder,
/// `.leep/saved/<seconds>-<pid>/`, made on first use.
fn save_aside(
    ctx: &Ctx,
    dir: &mut Option<std::path::PathBuf>,
    path: &str,
    data: &[u8],
    kind: FileKind,
) -> Result<()> {
    let root = match dir {
        Some(d) => d.clone(),
        None => {
            let secs = std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map_or(0, |d| d.as_secs());
            let d = ctx
                .wc
                .root
                .join(crate::state::DIR)
                .join("saved")
                .join(format!("{secs}-{}", std::process::id()));
            fs::create_dir_all(&d)?;
            *dir = Some(d.clone());
            d
        }
    };
    save_aside_in(&root, path, data, kind)
}

/// Save `data` as `path` under `root`, a new file of `kind`.
fn save_aside_in(root: &Path, path: &str, data: &[u8], kind: FileKind) -> Result<()> {
    let to = root.join(path);
    if let Some(parent) = to.parent() {
        fs::create_dir_all(parent)?;
    }
    // Each copy a new file, with its kind; where case is ignored `A.txt`
    // and `a.txt` are one name, so a taken name gets a number.
    let name = to.file_name().map(|n| n.to_os_string()).unwrap_or_default();
    for n in 0..1000 {
        let at = if n == 0 {
            to.clone()
        } else {
            let mut alt = name.clone();
            alt.push(format!(".{n}"));
            to.with_file_name(alt)
        };
        match stage(&at, data, kind) {
            Ok(()) => return Ok(()),
            Err(_) if fs::symlink_metadata(&at).is_ok() => continue,
            Err(e) => return Err(e),
        }
    }
    Err(CliError::user(format!(
        "no free name for a copy of {}",
        one_line(path)
    )))
}

/// The command's error `e`, with what the rollback left undone and where
/// any earlier content that could not be saved can be had again.
fn not_put_back(
    e: CliError,
    left: &NotPutBack,
    snapshot: Option<ChangesetId>,
    base: Option<ChangesetId>,
) -> CliError {
    if left.kept.is_empty() && left.failed.is_empty() {
        return e;
    }
    let mut msg = e.message().to_string();
    let mut hint = e.hint().map(str::to_string);
    if !left.kept.is_empty() {
        let names = left
            .kept
            .iter()
            .map(|p| one_line(p))
            .collect::<Vec<_>>()
            .join(", ");
        let (one, them) = (
            left.kept.len() == 1,
            if left.kept.len() == 1 { "it" } else { "they" },
        );
        msg = format!(
            "{msg}; {names} {} changed again after leep wrote {}, so {them} {} left as you made {}",
            if one { "was" } else { "were" },
            if one { "it" } else { "them" },
            if one { "is" } else { "are" },
            if one { "it" } else { "them" },
        );
        let saved = left
            .saved_in
            .as_ref()
            .map(|d| {
                format!(
                    "; what {them} held before this command is saved in {}",
                    d.display()
                )
            })
            .unwrap_or_default();
        hint = Some(format!(
            "the working copy is as it was before this command, except for {names}, which \
             {} your later {}{saved}; run the command again, and copy back what you need",
            if one { "holds" } else { "hold" },
            if one { "edit" } else { "edits" },
        ));
    }
    for (p, why) in &left.unsaved {
        let from = match (snapshot, base) {
            (Some(s), _) => format!(
                "; it is in the snapshot of your changes, `leep cat {s} {}`",
                one_line(p)
            ),
            (None, Some(b)) => format!(
                "; it is the committed version, `leep cat {b} {}`",
                one_line(p)
            ),
            (None, None) => String::new(),
        };
        msg = format!(
            "{msg}; what {} held before this command could not be saved ({why}){from}",
            one_line(p)
        );
    }
    if !left.failed.is_empty() {
        msg = format!(
            "{msg}; could not put back: {} (commands refuse until `leep checkout --force` \
             puts them back, which also overwrites every edited file: copy your edits \
             elsewhere first)",
            left.failed
                .iter()
                .map(|p| one_line(p))
                .collect::<Vec<_>>()
                .join(", ")
        );
    }
    let mut out = CliError::user(msg).with_left_partly();
    if let Some(h) = hint {
        out = out.with_hint(h);
    }
    out
}

/// Whether `a` is in the history of `b` (inclusive), by the merge base.
pub fn contained_in(ctx: &Ctx, a: ChangesetId, b: ChangesetId) -> Result<bool> {
    Ok(ctx.client.merge_base(&a, &b)?.base == Some(a))
}

/// What moving a stack of local commits did.
pub enum Moved {
    /// `base` is already in the target's history: nothing local to move.
    Contained,
    Moved {
        tip: ChangesetId,
        count: usize,
    },
    /// A commit does not apply; nothing was changed.
    Conflict {
        commit: ChangesetId,
        conflicts: Vec<Conflict>,
    },
}

/// Move the unlanded commits ending at `base` onto `head`, oldest first, with
/// the server's single-changeset rebase.
///
/// The rebased copies are new changesets; nothing local changes until the
/// caller moves the base to the returned tip.
pub fn move_stack(ctx: &Ctx, base: ChangesetId, head: ChangesetId) -> Result<Moved> {
    let fork = ctx.client.merge_base(&base, &head)?.base;
    if fork == Some(base) {
        return Ok(Moved::Contained);
    }
    let Some(fork) = fork else {
        return Err(CliError::user(
            "the base shares no history with the target ref; \
             use `leep checkout` to move to it",
        ));
    };
    let mut stack = Vec::new();
    let mut cur = base;
    while cur != fork {
        let info = ctx.client.get_changeset(&cur)?.changeset;
        if info.parents.len() > 1 {
            return Err(CliError::user(
                "local commits include a merge, which cannot be rebased; \
                 `leep land` or `leep checkout` instead",
            ));
        }
        stack.push(cur);
        cur = *info.parents.first().ok_or_else(|| {
            CliError::user("local commits do not descend from the target ref's history")
        })?;
    }
    let mut onto = head;
    for c in stack.iter().rev() {
        match ctx.client.rebase(&RebaseRequest {
            changeset: *c,
            onto,
        })? {
            RebaseResponse::Rebased { id } => onto = id,
            RebaseResponse::Conflicts { conflicts, .. } => {
                return Ok(Moved::Conflict {
                    commit: *c,
                    conflicts,
                });
            }
        }
    }
    Ok(Moved::Moved {
        tip: onto,
        count: stack.len(),
    })
}

/// [`move_stack`] for `sync`: a conflict inside the stack is an error rather
/// than markers, because `land` is the command that squashes a stack and
/// reports conflicts for it. Returns the new tip and how many commits moved,
/// or `None` when `base` is already in `head`'s history.
pub fn rebase_stack(
    ctx: &Ctx,
    base: ChangesetId,
    head: ChangesetId,
) -> Result<Option<(ChangesetId, usize)>> {
    match move_stack(ctx, base, head)? {
        Moved::Contained => Ok(None),
        Moved::Moved { tip, count } => Ok(Some((tip, count))),
        Moved::Conflict { commit, conflicts } => Err(CliError::conflict(format!(
            "local commit {} conflicts with the target ref in {} file{}; \
             nothing changed. Run `leep land` to bring it up to date and \
             resolve the conflicts",
            crate::fmt::short(commit),
            conflicts.len(),
            if conflicts.len() == 1 { "" } else { "s" }
        ))),
    }
}

/// Put `id`'s files on a clean working copy and make it the base.
///
/// Goes through [`apply`], so everything is fetched before the first write,
/// writes are journalled and undone on failure, and the state is saved last.
/// `merge`, `rebase`, `cherry-pick` and `revert` use it instead of
/// `materialize`, which keeps the files it already wrote.
pub fn move_to(ctx: &mut Ctx, id: ChangesetId) -> Result<Stats> {
    let base_files = list_files(ctx, &id)?;
    let want = base_files
        .iter()
        .map(|(p, f)| (p.clone(), Want::from_info(f)))
        .collect();
    apply(
        ctx,
        &Plan {
            new_base: id,
            base_files,
            want,
            conflicts: Vec::new(),
            unmerged: Vec::new(),
            pending: None,
            sides: BTreeMap::new(),
        },
        None,
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Saved copies keep their kind, and a name taken already (twice the
    /// same path, or two spellings where case is ignored) gets a number.
    #[cfg(unix)]
    #[test]
    fn saved_copies_keep_their_kind_and_never_overwrite_each_other() {
        use std::os::unix::fs::PermissionsExt;
        let d = tempfile::tempdir().unwrap();
        let root = d.path().join("saved");
        let save = |p: &str, data: &[u8], k| save_aside_in(&root, p, data, k).unwrap();
        save("bin/run.sh", b"#!/bin/sh\n", FileKind::Executable);
        save("a.txt", b"first", FileKind::Regular);
        save("a.txt", b"second", FileKind::Regular);
        save("link", b"a.txt", FileKind::Symlink);
        let md = fs::metadata(root.join("bin/run.sh")).unwrap();
        assert_eq!(md.permissions().mode() & 0o111, 0o111);
        assert_eq!(fs::read(root.join("a.txt")).unwrap(), b"first");
        assert_eq!(fs::read(root.join("a.txt.1")).unwrap(), b"second");
        assert_eq!(
            fs::read_link(root.join("link")).unwrap(),
            Path::new("a.txt")
        );
    }
}
