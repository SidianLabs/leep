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

use crate::commands::{Ctx, Remote};
use crate::error::{CliError, Result};
use crate::fmt::one_line;
use crate::markers::{relabel, Labels};
use crate::materialize::{
    case_renames, download, name_failed_file, same_kind, stage, Expect, Going, OwnWrites,
};
use crate::materialize::{
    check_not_in_the_way, clear_tmp, files_from, remove_file, target_files, tmp_dir, write_file,
    Stats,
};
use crate::state::{
    ConflictSide, ConflictSides, DeletedConflict, FileState, MarkerSide, MergeState, Overlaying,
    PickState, Resume, SideFile, SparseOpen,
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

    pub(crate) fn hash(&self) -> Hash {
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

impl Pending {
    /// This, with the paths its plan writes recorded (`wrote`, `wrote_kinds`).
    fn with_wrote(&self, plan: &Plan) -> Pending {
        let wrote = written_paths(plan);
        let wrote_kinds = written_kinds(plan, &wrote);
        match self {
            Pending::Merge(m) => Pending::Merge(MergeState {
                wrote: Some(wrote),
                wrote_kinds,
                ..m.clone()
            }),
            Pending::Pick(p) => Pending::Pick(PickState {
                wrote: Some(wrote),
                wrote_kinds,
                ..p.clone()
            }),
        }
    }

    /// Record it in the state as the merge or pick in progress.
    fn record(&self, state: &mut crate::state::State) {
        match self {
            Pending::Merge(m) => state.merge_in_progress = Some(m.clone()),
            Pending::Pick(p) => state.pick_in_progress = Some(p.clone()),
        }
    }
}

/// The point after an operation's last write, before the save that ends
/// it, as the tests name it to a kill.
pub const OVERLAY_WRITTEN: &str = "(overlay: all written)";

/// Whether nothing is at `abs`: a look-up that fails otherwise does not
/// say so.
fn gone(abs: &Path) -> bool {
    matches!(fs::symlink_metadata(abs), Err(e) if status::is_absent(&e))
}

/// Every path `plan` writes or removes over its base, with the content it
/// writes there (`None`: removed): what an abort of the merge, cherry-pick or
/// revert it stops throws away, and nothing else.
pub fn written_paths(plan: &Plan) -> BTreeMap<String, Option<Hash>> {
    let mut out: BTreeMap<String, Option<Hash>> = BTreeMap::new();
    for (p, w) in &plan.want {
        let same = plan
            .base_files
            .get(p)
            .is_some_and(|f| f.content == w.hash() && f.kind == w.kind());
        if !same || plan.conflicts.contains(p) || plan.unmerged.contains(p) {
            out.insert(p.clone(), Some(w.hash()));
        }
    }
    for p in plan
        .base_files
        .keys()
        .filter(|p| !plan.want.contains_key(*p))
    {
        out.insert(p.clone(), None);
    }
    for p in plan.conflicts.iter().chain(&plan.unmerged) {
        out.entry(p.clone()).or_insert(None);
    }
    out
}

/// The kind `plan` writes at each path of `paths` that it writes a file to.
pub fn written_kinds(
    plan: &Plan,
    paths: &BTreeMap<String, Option<Hash>>,
) -> BTreeMap<String, FileKind> {
    paths
        .iter()
        .filter(|(_, h)| h.is_some())
        .filter_map(|(p, _)| plan.want.get(p).map(|w| (p.clone(), w.kind())))
        .collect()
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
    /// What to run once a file in the way is moved, where running the
    /// command again would be refused (a restack's stop, whose journal is
    /// saved first); `None`: the command again, as nothing was written.
    pub again: Option<&'static str>,
    /// A merge, pick, revert or land resolution in a sparse working copy:
    /// its prefixes and the clean changes outside them, which are not
    /// written. Recorded with the pending operation at the last save.
    pub sparse: Option<SparseOpen>,
    /// A land resolution: recorded in the same save as `sparse` and the
    /// files, so the record never stands without its operation.
    pub land: Option<crate::state::ResolvingLand>,
    /// Conflicts followed to where the other side moved the file: no
    /// longer conflicts, their change written at the new path.
    pub followed: Vec<Followed>,
    /// Uncommitted changes the operation goes on with, on paths it does
    /// not write ([`keep_aside`]): left as they are, never written.
    pub keep: BTreeSet<String>,
    /// The merge, cherry-pick or revert with nothing to stop on that this
    /// move makes, recorded with the paths it writes
    /// ([`Overlaying::clean_op`]) so that its `--abort` can put back those
    /// alone after a cut-off.
    pub clean_op: Option<&'static str>,
}

/// A conflict where one side moved the file and the other changed it, which
/// the plan followed (ADR 0147, step 2): the change is written at `to` and
/// `path` is gone, as a merge of the two would have it.
#[derive(Clone, Debug, PartialEq, Eq, serde::Serialize)]
pub struct Followed {
    pub path: String,
    pub to: String,
    /// For the line that says who moved it and whose change went there.
    #[serde(skip)]
    pub sides: ConflictSides,
}

/// What following conflict `c` writes at its `renamed.to`, where `mover`
/// is what the plan writes there now; `None` where it is not followed.
/// Only an exact move is followed, and only where nothing else could have
/// been meant: the move's file still holds the base's content, the search
/// found no other file with it (`also`), and the base is not empty (two
/// empty files are equal without being one file). The mover's file is then
/// the base, so the three-way merge of the file is the changing side's
/// file; a kind changed on one side is kept, on both it is not followed.
fn follow(c: &Conflict, mover: Option<&Want>) -> Option<Want> {
    let r = c.renamed.as_ref()?;
    if !c.deletes_against_change() || c.rename_unsearched || !r.exact || r.also != 0 {
        return None;
    }
    let base = c.base.as_ref()?;
    let changed = c.ours.as_ref().or(c.theirs.as_ref())?;
    if base.size == 0 || base.content == Hash::of_blob(b"") {
        return None;
    }
    let Some(Want::File { content, kind, .. }) = mover else {
        return None;
    };
    if *content != base.content {
        return None;
    }
    let kind = match (*kind == base.kind, changed.kind == base.kind) {
        (true, _) => changed.kind,
        (false, true) => *kind,
        (false, false) if *kind == changed.kind => *kind,
        (false, false) => return None,
    };
    Some(Want::File {
        content: changed.content,
        kind,
        size: changed.size,
    })
}

/// The way past a file in the way of `plan` at `p`.
fn move_out(p: &str, plan: &Plan) -> String {
    match plan.again {
        Some(a) => format!("move {p} out of the folder, then {a}"),
        None => {
            format!("move {p} out of the folder, then run the command again; nothing was written")
        }
    }
}

/// The two sides of the server's conflict `c`, named as the markers name
/// them: `ours` is the `<<<<<<<` side (the server's `ours`).
pub fn sides_of(c: &Conflict, labels: &Labels, keep: Keep) -> ConflictSides {
    let side = |label: &str, f: &Option<FileInfo>| ConflictSide {
        label: label.to_string(),
        file: f.as_ref().map(|i| SideFile {
            content: i.content,
            kind: i.kind,
            size: i.size,
        }),
    };
    let deleted = c.deletes_against_change().then(|| DeletedConflict {
        kept: match keep {
            Keep::Ours => MarkerSide::Ours,
            Keep::Theirs => MarkerSide::Theirs,
        },
        renamed: c.renamed.clone(),
        unsearched: c.rename_unsearched,
        base: side("", &c.base).file,
    });
    ConflictSides {
        ours: side(&labels.ours, &c.ours),
        theirs: side(&labels.theirs, &c.theirs),
        deleted,
    }
}

/// Ask the server to rebase `change` (a snapshot) onto `onto` and turn the
/// answer into a [`Plan`]. Nothing local changes. Conflicts are never
/// resolved here: they become marker files, as in `land`.
pub fn plan(ctx: &Ctx, change: ChangesetId, onto: ChangesetId, labels: &Labels) -> Result<Plan> {
    let base_files = target_files(ctx, &onto)?;
    let resp = ctx.client.rebase(&RebaseRequest {
        changeset: change,
        onto,
    })?;
    match resp {
        RebaseResponse::Rebased { id } => {
            let want = files_from(ctx, &onto, &base_files, &id)?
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
                again: None,
                sparse: None,
                land: None,
                followed: Vec::new(),
                keep: Default::default(),
                clean_op: None,
            })
        }
        RebaseResponse::Conflicts {
            conflicts: found,
            clean,
        } => plan_conflicts(
            ctx,
            onto,
            base_files,
            found,
            clean,
            Keep::Theirs,
            labels,
            Outside::Refuse,
        ),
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
#[allow(clippy::too_many_arguments)]
pub fn plan_conflicts(
    ctx: &Ctx,
    onto: ChangesetId,
    base_files: BTreeMap<String, FileInfo>,
    found: Vec<Conflict>,
    clean: BTreeMap<RepoPath, FileChange>,
    keep: Keep,
    labels: &Labels,
    carry: Outside,
) -> Result<Plan> {
    let mut clean = clean;
    // A conflict outside needs its file on disk to be resolved; a clean
    // change outside only needs a commit to carry it.
    let conflicted: Vec<String> = found
        .iter()
        .map(|c| c.path.to_string())
        .filter(|p| !ctx.wc.in_scope(p))
        .collect();
    let (carried, kept): (
        BTreeMap<RepoPath, FileChange>,
        BTreeMap<RepoPath, FileChange>,
    ) = clean
        .into_iter()
        .partition(|(p, _)| carry == Outside::Carry && !ctx.wc.in_scope(p.as_str()));
    clean = kept;
    let outside: Vec<String> = clean
        .keys()
        .map(|p| p.to_string())
        .filter(|p| !ctx.wc.in_scope(p))
        .chain(conflicted)
        .collect();
    if !outside.is_empty() {
        return Err(CliError::user(format!(
            "cannot apply here: the changes touch paths outside this sparse \
             checkout ({}); widen it with `leep checkout @ --add-prefix PATH`",
            outside.join(", ")
        )));
    }
    let sparse =
        (carry == Outside::Carry && !ctx.wc.config.prefixes.is_empty()).then(|| SparseOpen {
            prefixes: ctx.wc.config.prefixes.clone(),
            outside: outside_letters(&carried),
        });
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
    let mut followed = Vec::new();
    // A move is followed only to a path no other conflict of this answer
    // names or is at: two changes must not meet in one file unseen. Where
    // the disk ignores case, names that differ only in case are one file.
    let fold = status::folds_case(&ctx.wc.root);
    let key = |p: &str| {
        if fold {
            p.to_lowercase()
        } else {
            p.to_string()
        }
    };
    let at: Vec<(String, String)> = found
        .iter()
        .map(|c| (key(c.path.as_str()), c.path.to_string()))
        .collect();
    let mut named: BTreeMap<String, usize> = BTreeMap::new();
    for r in found.iter().filter_map(|c| c.renamed.as_ref()) {
        *named.entry(key(r.to.as_str())).or_default() += 1;
    }
    for c in found {
        let path = c.path.to_string();
        if let Some(to) = c.renamed.as_ref().map(|r| r.to.to_string()) {
            // The conflict's own path may be `to` in another case: a rename
            // only in case, one file on such a disk, followed as such.
            let k = key(&to);
            let alone =
                named.get(&k) == Some(&1) && !at.iter().any(|(ak, ap)| *ak == k && *ap != path);
            if alone && ctx.wc.in_scope(&to) {
                if let Some(w) = follow(&c, want.get(&to)) {
                    want.insert(to.clone(), w);
                    want.remove(&path);
                    followed.push(Followed {
                        path,
                        to,
                        sides: sides_of(&c, labels, keep),
                    });
                    continue;
                }
            }
        }
        sides.insert(path.clone(), sides_of(&c, labels, keep));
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
        again: None,
        sparse,
        land: None,
        followed,
        keep: Default::default(),
        clean_op: None,
    })
}

/// What [`plan_conflicts`] does with clean changes outside a sparse
/// working copy's prefixes.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Outside {
    /// Refuse: there is no commit to carry them (`sync`, `stash`, a
    /// restack's copies).
    Refuse,
    /// Leave them off the disk: the commit that ends the merge, pick,
    /// revert or land resolution asks the server for them again.
    Carry,
}

/// The clean changes of an operation outside the prefixes, as status
/// shows them: `D` removed, `M` written (added or changed).
pub fn outside_letters(outside: &BTreeMap<RepoPath, FileChange>) -> BTreeMap<String, String> {
    outside
        .iter()
        .map(|(p, c)| {
            let letter = match c {
                FileChange::Delete => "D",
                _ => "M",
            };
            (p.to_string(), letter.to_string())
        })
        .collect()
}

/// What a file undone by the journal looked like before it was changed
/// (and whether that held uncommitted edits), what the command meant to
/// leave there and what it did (`None` while not yet done; `Some(None)`
/// removed), so a file changed again after that is not put back over, and
/// where its earlier bytes were already copied.
struct Undo {
    path: String,
    prev: Option<(Vec<u8>, FileKind)>,
    uncommitted: bool,
    in_base: bool,
    meant: Option<(Hash, FileKind)>,
    wrote: Option<Option<(Hash, FileKind)>>,
    saved: Option<std::path::PathBuf>,
}

/// A path the rollback did not put back, and where what it held before
/// the command can be had again.
struct Left {
    path: String,
    /// It existed before the command.
    existed: bool,
    /// What it held then had uncommitted edits.
    uncommitted: bool,
    /// The base has it, so a checkout of the base puts it back.
    in_base: bool,
    /// The command wrote it (rather than failing to).
    written: bool,
    /// A copy of that, under `.leep/saved/`.
    copy: Option<std::path::PathBuf>,
    /// Why no copy could be made.
    unsaved: Option<String>,
}

/// What a rollback did: how many paths it put back; those changed again
/// after the command wrote them, left as they are; those it failed to put
/// back; and the folder copies were saved in.
#[derive(Default)]
struct Rollback {
    put_back: usize,
    kept: Vec<Left>,
    failed: Vec<Left>,
    saved_in: Option<std::path::PathBuf>,
}

/// What stays in the directory `abs` (walked without following links):
/// the first file this change does not remove (`removed`, which also
/// takes a file spelled otherwise where case folds), or an empty
/// directory, which no removal prunes. Said as the end of a sentence.
fn first_file_left(abs: &Path, path: &str, removed: &mut Going) -> Option<String> {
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
                _ if removed.holds(&child) => {}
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
    Ok(disk_of(ctx, &status::status(&ctx.wc)?))
}

/// [`disk_now`] as `st` saw it.
fn disk_of(ctx: &Ctx, st: &Status) -> (Disk, HashSet<String>) {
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
    (disk, dirty)
}

/// The paths whose file must change, removals first: a file may take the
/// place of a directory the same change empties (`dir/a` goes, `dir`
/// comes).
fn todo_of<'a>(plan: &'a Plan, disk: &'a Disk) -> Vec<&'a String> {
    let mut todo: BTreeSet<&String> = BTreeSet::new();
    for p in plan.want.keys().chain(disk.keys()) {
        if plan.keep.contains(p) {
            continue;
        }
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
    let renamed = renamed_in(ctx, plan, &todo);
    precheck(ctx, plan, &disk, &todo, &renamed)
}

/// The paths in `todo` that a rename changing only case writes where
/// case is ignored ([`case_renames`]): until the old spelling is removed
/// they open that file, whose own checks cover them.
fn renamed_in(ctx: &Ctx, plan: &Plan, todo: &[&String]) -> HashSet<String> {
    let removes = todo
        .iter()
        .filter(|p| !plan.want.contains_key(p.as_str()))
        .map(|p| p.as_str());
    let writes = todo
        .iter()
        .filter(|p| plan.want.contains_key(p.as_str()))
        .filter(|p| !ctx.wc.state.files.contains_key(p.as_str()))
        .map(|p| p.as_str());
    case_renames(&ctx.wc.root, writes, removes)
        .into_keys()
        .map(str::to_string)
        .collect()
}

/// Everything that can fail without touching the disk. The contents to
/// write are downloaded after it, by [`apply_with`].
fn precheck(
    ctx: &Ctx,
    plan: &Plan,
    disk: &Disk,
    todo: &[&String],
    renamed: &HashSet<String>,
) -> Result<()> {
    let removed = |a: &str| todo.iter().any(|t| t.as_str() == a) && !plan.want.contains_key(a);
    // The same, also where the disk folds case and spells one of them
    // otherwise.
    let removed_set: HashSet<&str> = todo
        .iter()
        .filter(|p| !plan.want.contains_key(p.as_str()))
        .map(|p| p.as_str())
        .collect();
    let mut going = Going::new(&ctx.wc.root, &removed_set);
    for p in todo {
        let abs = ctx.wc.abs_for_write_past(p, &removed)?;
        // Below a link removed first, nothing is there to be in the way.
        let past_link = crate::state::linked_parent(&ctx.wc.root, p);
        // A directory this change empties is not in the way.
        let emptied = plan.want.contains_key(*p)
            && !past_link
            && fs::symlink_metadata(&abs).is_ok_and(|md| md.is_dir());
        if emptied {
            if let Some(left) = first_file_left(&abs, p, &mut going) {
                return Err(CliError::user(format!("{p} is a directory, and {left}"))
                    .with_hint(move_out(p, plan)));
            }
        }
        // A file this change keeps (an ignored one, say) where a directory
        // must be: the write would fail on it.
        if plan.want.contains_key(*p) {
            let mut at = 0;
            while let Some(i) = p[at..].find('/') {
                let anc = &p[..at + i];
                let md = fs::symlink_metadata(ctx.wc.root.join(anc));
                if let Some(m) = md.ok().filter(|m| !m.is_dir() && !going.holds(anc)) {
                    let what = if m.file_type().is_symlink() {
                        "a symbolic link"
                    } else {
                        "a file"
                    };
                    return Err(
                        CliError::user(format!("{p}: {anc} is {what}, not a directory"))
                            .with_hint(move_out(anc, plan)),
                    );
                }
                at += i + 1;
            }
        }
        let free = !emptied
            && !past_link
            && disk.get(*p).copied().flatten().is_none()
            && !renamed.contains(*p);
        match plan.want.get(*p) {
            Some(Want::File { content, .. }) => {
                if free {
                    check_not_in_the_way(&abs, p, content).map_err(|e| in_the_way(e, p, plan))?;
                }
            }
            Some(w @ Want::Text { .. }) if free => {
                check_not_in_the_way(&abs, p, &w.hash()).map_err(|e| in_the_way(e, p, plan))?;
            }
            Some(Want::Text { .. }) => {}
            None => {}
        }
    }
    Ok(())
}

/// A file of the user's where this change writes one: the commands that
/// overlay have no `--force` for it, so the way past is to move it.
fn in_the_way(e: CliError, p: &str, plan: &Plan) -> CliError {
    e.with_hint(move_out(p, plan))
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
    apply_inner(ctx, plan, seen, snapshot, None, None)
}

/// [`apply_with`] for a `sync` or `land` that carries the uncommitted
/// changes in `resume.snapshot` onto `resume.to`: `resume` is recorded
/// with the paths before the first write, so that a run cut off is
/// finished by running the command again ([`finish_cut_off`]).
pub fn apply_carry(ctx: &mut Ctx, plan: &Plan, seen: &Status, resume: Resume) -> Result<Stats> {
    let snapshot = resume.snapshot;
    apply_inner(ctx, plan, Some(seen), Some(snapshot), Some(resume), None)
}

/// `only`: write no path but these (those a cut-off run listed). Any other
/// path that differs from the plan was changed by the user since, and is
/// left as an uncommitted change.
fn apply_inner(
    ctx: &mut Ctx,
    plan: &Plan,
    seen: Option<&Status>,
    snapshot: Option<ChangesetId>,
    resume: Option<Resume>,
    only: Option<&BTreeSet<String>>,
) -> Result<Stats> {
    clear_tmp(&ctx.wc.root);
    let tmp = tmp_dir(&ctx.wc.root);
    let (disk, dirty) = disk_now(ctx)?;
    let all = todo_of(plan, &disk);
    let todo: Vec<&String> = match only {
        Some(o) => all
            .iter()
            .filter(|p| o.contains(p.as_str()))
            .copied()
            .collect(),
        None => all.clone(),
    };
    let left: HashSet<&str> = all
        .iter()
        .filter(|p| !todo.contains(p))
        .map(|p| p.as_str())
        .collect();
    let renamed = renamed_in(ctx, plan, &todo);
    precheck(ctx, plan, &disk, &todo, &renamed)?;
    // Every blob before the first write, batched where the server can.
    let files = || {
        todo.iter().filter_map(|p| match plan.want.get(p.as_str()) {
            Some(Want::File { content, size, .. }) => Some((p.as_str(), *content, *size)),
            _ => None,
        })
    };
    name_failed_file(
        download(&ctx.remote(), files().map(|(_, h, n)| (h, n))),
        files().map(|(p, h, _)| (p, h)),
    )?;
    let expect = expectations(ctx, plan, &todo, seen);
    let mut edited: Vec<&str> = todo
        .iter()
        .filter(|p| !renamed.contains(p.as_str()))
        .filter(|p| expect.get(p.as_str()).is_some_and(|e| !e.holds(&ctx.wc, p)))
        .map(|p| p.as_str())
        .collect();
    if !edited.is_empty() {
        edited.sort_unstable();
        return Err(edited_before_writing(&edited));
    }

    let before = ctx.wc.state.clone();
    let pending = plan.pending.as_ref().map(|p| p.with_wrote(plan));
    // A clean merge, pick or revert, by what each path is to hold.
    let clean_op = plan.clean_op.map(|by| crate::state::CleanOp {
        by: by.to_string(),
        wrote: todo
            .iter()
            .map(|p| (p.to_string(), plan.want.get(p.as_str()).map(Want::hash)))
            .collect(),
        wrote_kinds: todo
            .iter()
            .filter_map(|p| plan.want.get(p.as_str()).map(|w| (p.to_string(), w.kind())))
            .collect(),
    });
    // The journal lives in memory, so a process killed while writing
    // cannot roll back, and until the final save a merge or pick is not
    // recorded as in progress (a commit would drop its other parent) and
    // markers would pass for plain edits. So the files about to be written
    // are recorded first; while they are, commands refuse
    // (`Ctx::refuse_interrupted`) until a checkout puts them back. The merge
    // or pick is recorded with them, with every path it writes, so that its
    // `--abort` can put them back from any point.
    // A run that finishes a cut-off one keeps that one's paths on record
    // too: those it no longer writes may hold what the cut-off run wrote.
    let earlier: Vec<String> = before
        .overlaying
        .as_ref()
        .filter(|_| resume.is_some())
        .map(|o| o.paths.clone())
        .unwrap_or_default();
    let with_earlier = |paths: Vec<String>| -> Vec<String> {
        let mut all: BTreeSet<String> = earlier.iter().cloned().collect();
        all.extend(paths);
        all.into_iter().collect()
    };
    if !todo.is_empty() {
        ctx.wc.state.overlaying = Some(Overlaying {
            base: before.base,
            paths: with_earlier(todo.iter().map(|p| p.to_string()).collect()),
            aborting: false,
            discarded: Vec::new(),
            unsure: false,
            sparse: None,
            resume: resume.clone(),
            clean_op: clean_op.clone(),
        });
        if let Some(p) = &pending {
            p.record(&mut ctx.wc.state);
        }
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
    let mut stopped_at: Option<&str> = None;
    let outcome = (|| -> Result<()> {
        for p in &todo {
            let abs = ctx.wc.abs_for_write(p)?;
            crate::materialize::test_hook::before_write(p);
            if expect
                .get(p.as_str())
                .is_some_and(|e| !e.holds(&ctx.wc, p) && !own.explains(&ctx.wc, p))
            {
                stopped_at = Some(p.as_str());
                return Err(edited_while_writing(p));
            }
            let prev = match fs::symlink_metadata(&abs) {
                Ok(md) => {
                    let kind = scan_file(&abs, &md, None)?.kind;
                    Some((read_content(&abs, &md)?, kind))
                }
                Err(e) if crate::status::is_absent(&e) => None,
                // Not known to be gone: writing could lose what is there.
                Err(e) => return Err(crate::commands::restore::looking_at(p, e)),
            };
            // Uncommitted edits with no snapshot to hold them: keep a copy
            // before writing over them, or do not write over them.
            let uncommitted = matches!(expect.get(p.as_str()), Some(Expect::Seen(Some(_), _, _)));
            let saved = match &prev {
                Some((data, kind)) if uncommitted && snapshot.is_none() => {
                    Some(save_aside(ctx, &mut saved_in, p, data, *kind).map_err(|e| {
                        CliError::user(format!(
                            "could not save a copy of {}, which holds uncommitted changes, \
                             before writing over it ({e}); nothing of it was written",
                            one_line(p)
                        ))
                    })?)
                }
                _ => None,
            };
            let meant = plan.want.get(*p).map(|w| (w.hash(), w.kind()));
            journal.push(Undo {
                path: p.to_string(),
                prev,
                uncommitted,
                in_base: before.files.contains_key(p.as_str()),
                meant,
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
        // For the tests of a kill after the last write, before the save.
        crate::materialize::test_hook::before_write(OVERLAY_WRITTEN);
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
            // A change the operation went on with still differs from the
            // base on disk, as one a cut-off run left does.
            let as_base = matches_base && !left.contains(p.as_str()) && !plan.keep.contains(p);
            let state = match (as_base, reuse) {
                (true, Some(o)) => o,
                (true, None) => FileState {
                    content: nb.content,
                    kind: nb.kind,
                    size: nb.size,
                    mtime_ns: mtime_ns(&fs::symlink_metadata(ctx.wc.abs_for_write(p)?)?),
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
        if let Some(p) = &pending {
            p.record(&mut ctx.wc.state);
        }
        // Only now, with every file written: a write cut off before this
        // must read as one ([`Overlaying::sparse`]).
        if let Some(r) = &plan.land {
            ctx.wc.state.resolving = Some(r.clone());
        }
        ctx.wc.state.sparse_open = plan.sparse.clone();
        ctx.wc.save_state()
    });
    if let Err(e) = outcome {
        let base = before.base;
        ctx.wc.state = before;
        let done = rollback(ctx, journal, saved_in);
        if !todo.is_empty() {
            // Clear the record of the write, unless a file could not be put
            // back: then it stays a mix, and commands keep refusing. The
            // merge or pick stays recorded with it, so that its `--abort`
            // can put those files back and keep every other change.
            if !done.failed.is_empty() {
                ctx.wc.state.overlaying = Some(Overlaying {
                    base: ctx.wc.state.base,
                    paths: with_earlier(done.failed.iter().map(|l| l.path.clone()).collect()),
                    aborting: false,
                    discarded: Vec::new(),
                    unsure: false,
                    sparse: None,
                    resume: resume.clone(),
                    clean_op: clean_op.clone(),
                });
                if let Some(p) = &pending {
                    p.record(&mut ctx.wc.state);
                }
            }
            let _ = ctx.wc.save_state();
        }
        // Every file holds its earlier content again: the copies are not
        // needed. Otherwise they may be the only copy of an edit.
        if done.kept.is_empty() && done.failed.is_empty() {
            if let Some(d) = &done.saved_in {
                let _ = fs::remove_dir_all(d);
            }
        }
        let op = match done.failed.is_empty() {
            true => None,
            false => ctx.wc.state.stopped_op().or(ctx.wc.state.clean_cut_off()),
        };
        let back = Back {
            base,
            target_ref: &ctx.wc.config.target_ref,
            op,
        };
        return Err(rolled_back(e, stopped_at, &done, snapshot, &back));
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
            let want = plan.want.get(p.as_str()).map(|w| (w.hash(), w.kind()));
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

/// The head of the error for a file changed while files were being
/// written; [`rolled_back`] says what the rollback did.
fn edited_while_writing(path: &str) -> CliError {
    CliError::user(format!(
        "{} changed while leep was writing files",
        one_line(path)
    ))
}

/// Undo the journal newest first. A path that no longer holds what the
/// command left there was changed again since: it is left as it is, and
/// what it held before the command (perhaps uncommitted work) is copied
/// under `.leep/saved/` rather than written over it. So is the earlier
/// content of a path that cannot be put back.
fn rollback(ctx: &Ctx, journal: Vec<Undo>, saved_in: Option<std::path::PathBuf>) -> Rollback {
    let mut done = Rollback {
        saved_in,
        ..Rollback::default()
    };
    let mut own = OwnWrites::new(&ctx.wc.root);
    for u in &journal {
        if let Some(w) = u.wrote {
            own.wrote(&u.path, w);
        }
    }
    for u in journal.into_iter().rev() {
        let abs = ctx.wc.abs_for_write(&u.path);
        let ours =
            |w| abs.as_ref().is_ok_and(|a| still_holds(a, w)) || own.explains(&ctx.wc, &u.path);
        // A path that cannot be checked counts as not put back.
        let restore = abs.is_err()
            || match u.wrote {
                Some(w) => ours(w),
                // The write itself failed: whatever it left is put back, but a
                // path that holds neither that nor what was there was changed
                // by someone else.
                None => {
                    if abs.as_ref().is_ok_and(|a| holds_prev(a, &u.prev)) {
                        done.put_back += 1;
                        continue;
                    }
                    abs.as_ref().is_ok_and(|a| gone(a)) || ours(u.meant)
                }
            };
        let ok = restore
            && abs.as_ref().is_ok_and(|abs| match &u.prev {
                Some((data, kind)) => write_file(&tmp_dir(&ctx.wc.root), abs, data, *kind).is_ok(),
                None if gone(abs) => true,
                None => remove_file(&ctx.wc.root, abs).is_ok(),
            });
        if ok {
            done.put_back += 1;
            continue;
        }
        let mut left = Left {
            path: u.path,
            existed: u.prev.is_some(),
            uncommitted: u.uncommitted,
            in_base: u.in_base,
            written: u.wrote.is_some(),
            copy: u.saved,
            unsaved: None,
        };
        if let (Some((data, kind)), None) = (&u.prev, &left.copy) {
            match save_aside(ctx, &mut done.saved_in, &left.path, data, *kind) {
                Ok(at) => left.copy = Some(at),
                Err(e) => left.unsaved = Some(e.to_string()),
            }
        }
        if restore {
            done.failed.push(left);
        } else {
            done.kept.push(left);
        }
    }
    done.kept.sort_unstable_by(|a, b| a.path.cmp(&b.path));
    done.failed.sort_unstable_by(|a, b| a.path.cmp(&b.path));
    done
}

/// Whether `abs` holds `prev`, what it held before the command (`None`:
/// nothing).
fn holds_prev(abs: &Path, prev: &Option<(Vec<u8>, FileKind)>) -> bool {
    still_holds(abs, prev.as_ref().map(|(d, k)| (Hash::of_blob(d), *k)))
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
/// `.leep/saved/<seconds>-<pid>/`, made on first use. Returns the copy.
fn save_aside(
    ctx: &Ctx,
    dir: &mut Option<std::path::PathBuf>,
    path: &str,
    data: &[u8],
    kind: FileKind,
) -> Result<std::path::PathBuf> {
    let root = match dir {
        Some(d) => d.clone(),
        None => {
            let secs = std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map_or(0, |d| d.as_secs());
            let saved = ctx.wc.root.join(crate::state::DIR).join("saved");
            // Never a link: the copies would be written where it points.
            if fs::symlink_metadata(&saved).is_ok_and(|m| m.file_type().is_symlink()) {
                return Err(CliError::user(format!(
                    "{} is a link, and leep's folder of saved copies is never one; \
                     nothing was written",
                    saved.display()
                )));
            }
            let d = saved.join(format!("{secs}-{}", std::process::id()));
            fs::create_dir_all(&d)?;
            *dir = Some(d.clone());
            d
        }
    };
    save_aside_in(&root, path, data, kind)
}

/// Save `data` as `path` under `root`, a new file of `kind`. Returns the
/// copy.
fn save_aside_in(
    root: &Path,
    path: &str,
    data: &[u8],
    kind: FileKind,
) -> Result<std::path::PathBuf> {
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
            Ok(()) => {
                crate::changes::changed();
                return Ok(at);
            }
            Err(_) if fs::symlink_metadata(&at).is_ok() => continue,
            Err(e) => return Err(e),
        }
    }
    Err(CliError::user(format!(
        "no free name for a copy of {}",
        one_line(path)
    )))
}

/// `names` joined, and whether there is one.
fn listed(paths: &[&str]) -> (String, bool) {
    let names: Vec<String> = paths.iter().map(|p| one_line(p)).collect();
    (names.join(", "), names.len() == 1)
}

/// What `leep checkout --force` goes back to after a failed put back: the
/// base, or the head of the target ref for a working copy with none.
struct Back<'a> {
    base: Option<ChangesetId>,
    target_ref: &'a str,
    /// The merge, cherry-pick or revert kept on record with the files that
    /// could not be put back, whose `--abort` is the way out.
    op: Option<&'static str>,
}

impl Back<'_> {
    /// The revision to name in the command.
    fn rev(&self) -> String {
        self.base
            .map_or_else(|| self.target_ref.to_string(), |b| b.to_string())
    }

    /// Who has a file: "the base", or "the head of REF".
    fn who(&self) -> String {
        match self.base {
            Some(_) => "the base".into(),
            None => format!("the head of {}", self.target_ref),
        }
    }
}

/// The paths of `ls`.
fn paths<'a>(ls: impl Iterator<Item = &'a Left>) -> Vec<&'a str> {
    ls.map(|l| l.path.as_str()).collect()
}

/// "it" or "them", and the like, by count.
fn by_count<'a>(one: bool, it: &'a str, them: &'a str) -> &'a str {
    if one {
        it
    } else {
        them
    }
}

/// The command's error `e`, said once from what the rollback really did:
/// what it put back, left or failed to put back, and where the earlier
/// content of each path not put back can be had again. `stopped_at` is the
/// file whose edit stopped the command.
fn rolled_back(
    e: CliError,
    stopped_at: Option<&str>,
    done: &Rollback,
    snapshot: Option<ChangesetId>,
    back: &Back,
) -> CliError {
    let mut parts = vec![e.message().to_string()];
    if done.kept.is_empty() && done.failed.is_empty() {
        let Some(p) = stopped_at else {
            return e;
        };
        parts.push(if done.put_back > 0 {
            "what this command wrote was put back, and your edit is kept".into()
        } else {
            "nothing was written, and your edit is kept".into()
        });
        return CliError::user(parts.join("; ")).with_hint(format!(
            "the working copy is as it was before this command, with your edit to {}; \
             run it again",
            one_line(p)
        ));
    }
    if let Some(p) = stopped_at {
        parts.push(format!("your edit to {} is kept", one_line(p)));
    }
    let kept = paths(done.kept.iter());
    let failed = paths(done.failed.iter());
    let after = paths(done.kept.iter().filter(|l| l.written));
    if !after.is_empty() {
        let (names, one) = listed(&after);
        let (was, it, is) = if one {
            ("was", "it", "it is")
        } else {
            ("were", "them", "they are")
        };
        parts.push(format!(
            "{names} {was} changed again after leep wrote {it}, so {is} left as you made {it}"
        ));
    }
    // Its write failed, and it holds neither that nor what it held before.
    let during = paths(done.kept.iter().filter(|l| !l.written));
    if !during.is_empty() {
        let (names, one) = listed(&during);
        parts.push(format!(
            "{names} changed while leep was writing files, so {} left as you made {}",
            by_count(one, "it is", "they are"),
            by_count(one, "it", "them"),
        ));
    }
    if !failed.is_empty() {
        parts.push(format!("{} could not be put back", listed(&failed).0));
    }
    if done.put_back > 0 {
        parts.push("everything else this command wrote was put back".into());
    }
    let all = done.failed.iter().map(|l| (l, true));
    for (l, failed) in all.chain(done.kept.iter().map(|l| (l, false))) {
        let p = one_line(&l.path);
        if !l.existed {
            if failed {
                parts.push(format!("{p} did not exist before this command"));
            }
            continue;
        }
        let mut s = match (&l.copy, &l.unsaved) {
            (Some(c), _) => format!(
                "what {p} held before this command is saved as {}",
                c.display()
            ),
            (None, Some(why)) => {
                format!("what {p} held before this command could not be saved ({why})")
            }
            (None, None) => format!("what {p} held before this command could not be saved"),
        };
        match (snapshot, back.base) {
            (Some(snap), _) => s.push_str(&format!(
                "; it is in the snapshot of your changes, `leep cat {snap} {p}`"
            )),
            (None, Some(b)) if !l.uncommitted && l.in_base => s.push_str(&format!(
                "; it is the committed version, `leep cat {b} {p}`"
            )),
            _ => {}
        }
        parts.push(s);
    }

    // Who holds an edit made since the command began.
    let mut later: Vec<&str> = kept.clone();
    if let Some(p) = stopped_at {
        later.push(p);
        later.sort_unstable();
    }
    let mut hint = Vec::new();
    if failed.is_empty() {
        let (names, one) = listed(&later);
        hint.push(format!(
            "the working copy is as it was before this command, except for {names}, which \
             {} your later {}; copy back from where it is named above what you need, then \
             run the command again",
            by_count(one, "holds", "hold"),
            by_count(one, "edit", "edits"),
        ));
    } else {
        // As `Ctx::refuse_overlaying` says it, for these files.
        let (rev, who) = (back.rev(), back.who());
        let tracked = paths(done.failed.iter().filter(|l| l.in_base));
        let puts = if tracked.is_empty() {
            String::new()
        } else {
            let (names, one) = listed(&tracked);
            format!(
                ", which puts {names} back as {who} has {}",
                by_count(one, "it", "them")
            )
        };
        match back.op {
            Some(op) => hint.push(format!(
                "commands refuse until `leep {op} --abort`, which puts back the files the \
                 {op} wrote and keeps every other change"
            )),
            None => hint.push(format!(
                "commands refuse until `leep checkout --force {rev}`{puts}; it also drops \
                 every other uncommitted edit in the working copy, so copy the files you \
                 changed out of the folder first"
            )),
        }
        for (existed, it, them) in [
            (false, "delete it", "delete them"),
            (
                true,
                "replace it with what it held before, from where that is named above",
                "replace each with what it held before, from where that is named above",
            ),
        ] {
            let stay = paths(
                &mut done
                    .failed
                    .iter()
                    .filter(|l| !l.in_base && l.existed == existed),
            );
            if stay.is_empty() {
                continue;
            }
            let (names, one) = listed(&stay);
            hint.push(format!(
                "{names}, which {who} does not have, {} holding what leep wrote: {}",
                by_count(one, "stays", "stay"),
                by_count(one, it, them),
            ));
        }
        let edits = paths(
            &mut done
                .failed
                .iter()
                .filter(|l| l.existed && l.uncommitted && l.in_base),
        );
        if !edits.is_empty() {
            let (names, one) = listed(&edits);
            hint.push(format!(
                "the checkout does not bring back the uncommitted {} {names} held: copy {} \
                 back from where it is named above",
                by_count(one, "edit", "edits"),
                by_count(one, "it", "them"),
            ));
        }
        if !later.is_empty() {
            let (names, one) = listed(&later);
            hint.push(format!(
                "{names} {} your later {}",
                by_count(one, "holds", "hold"),
                by_count(one, "edit", "edits"),
            ));
        }
    }
    CliError::user(parts.join("; "))
        .with_hint(hint.join("; "))
        .with_left_partly()
}

/// The error of a command that carried local changes, saved first as
/// `snapshot`, onto `plan.new_base` and could not put back all it wrote
/// (`e.left_partly()`): the changes are no longer as they were on disk, so
/// say where they are, also in `--json`'s error, and give steps that move
/// them onto the new base from whatever the working copy holds. Files the
/// new base lacks survive its checkout and a status that is not clean
/// stops `stash apply`, so the steps name the new files to delete.
pub(crate) fn left_part_way(
    e: CliError,
    st: &Status,
    plan: &Plan,
    snapshot: ChangesetId,
    what: &str,
) -> CliError {
    let onto = plan.new_base;
    let new: Vec<&str> = st
        .entries
        .iter()
        .filter(|e| e.change == Change::Added && !plan.base_files.contains_key(&e.path))
        .map(|e| e.path.as_str())
        .collect();
    let delete = if new.is_empty() {
        "delete any file `leep status` then lists".to_string()
    } else {
        format!(
            "delete {}, which the snapshot holds, and any other file `leep status` then lists",
            listed(&new).0
        )
    };
    let mut hint = e.hint().map(|h| format!("{h}; ")).unwrap_or_default();
    hint.push_str(&format!(
        "to move your changes onto {onto} once you have copied what you need: \
         (1) `leep checkout --force {onto}`, which overwrites every edit, including any made \
         after the {what} began, which the snapshot does not hold; (2) {delete}; \
         (3) `leep stash apply {snapshot}`"
    ));
    e.map_message(|m| {
        format!(
            "{m}; your uncommitted changes as they were before the {what} are saved on the \
             server as snapshot {snapshot}"
        )
    })
    .with_hint(hint)
}

/// Whether `a` is in the history of `b` (inclusive), by the merge base.
pub fn contained_in(ctx: &Ctx, a: ChangesetId, b: ChangesetId) -> Result<bool> {
    contained_by(&ctx.remote(), a, b)
}

/// [`contained_in`] without a working copy.
pub fn contained_by(r: &Remote, a: ChangesetId, b: ChangesetId) -> Result<bool> {
    Ok(r.client.merge_base(&a, &b)?.base == Some(a))
}

/// What moving a stack of local commits did.
pub enum Moved {
    /// `base` is already in the target's history: nothing local to move.
    Contained,
    Moved {
        tip: ChangesetId,
        /// Commits replayed.
        count: usize,
        /// Commits left out, oldest first (`crate::landed`).
        skipped: Vec<crate::landed::Skipped>,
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
    // A commit `head` already holds as a copy is not replayed: its copy
    // would be empty, and the next land would send it.
    let copies = crate::landed::copies(ctx, head, &stack)?;
    let mut onto = head;
    let mut count = 0;
    let mut skipped = Vec::new();
    for (c, copy) in stack.iter().zip(copies).rev() {
        if let Some(copy) = copy {
            skipped.push(crate::landed::Skipped {
                commit: *c,
                landed_as: Some(copy),
                reverted_by: None,
                revert: crate::landed::RevertCheck::NotAsked,
                why: "landed",
            });
            continue;
        }
        match ctx.client.rebase(&RebaseRequest {
            changeset: *c,
            onto,
        })? {
            RebaseResponse::Rebased { id } if crate::landed::came_out_empty(ctx, *c, id)? => {
                skipped.push(crate::landed::Skipped {
                    commit: *c,
                    landed_as: None,
                    reverted_by: None,
                    revert: crate::landed::RevertCheck::NotAsked,
                    why: "empty",
                });
            }
            RebaseResponse::Rebased { id } => {
                onto = id;
                count += 1;
            }
            RebaseResponse::Conflicts { conflicts, .. } => {
                return Ok(Moved::Conflict {
                    commit: *c,
                    conflicts,
                });
            }
        }
    }
    crate::landed::note_reverts(ctx, head, &mut skipped);
    Ok(Moved::Moved {
        tip: onto,
        count,
        skipped,
    })
}

/// [`move_stack`] for `sync`: a conflict inside the stack is an error rather
/// than markers, because `land` is the command that squashes a stack and
/// reports conflicts for it. Returns the new tip, how many commits moved
/// and the ones left out, or `None` when `base` is already in `head`'s
/// history.
pub fn rebase_stack(
    ctx: &Ctx,
    base: ChangesetId,
    head: ChangesetId,
) -> Result<Option<(ChangesetId, usize, Vec<crate::landed::Skipped>)>> {
    match move_stack(ctx, base, head)? {
        Moved::Contained => Ok(None),
        Moved::Moved {
            tip,
            count,
            skipped,
        } => Ok(Some((tip, count, skipped))),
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
    move_to_then(ctx, id, None)
}

/// [`move_to`], with what to run once a file in the way is moved
/// ([`Plan::again`]).
pub fn move_to_then(ctx: &mut Ctx, id: ChangesetId, again: Option<&'static str>) -> Result<Stats> {
    move_to_keeping(ctx, id, again, BTreeSet::new(), None)
}

/// [`move_to_then`], leaving `keep` as it is: uncommitted changes on paths
/// the move does not write ([`keep_aside`]). `clean_op`: the merge,
/// cherry-pick or revert the move ends ([`Plan::clean_op`]).
pub fn move_to_keeping(
    ctx: &mut Ctx,
    id: ChangesetId,
    again: Option<&'static str>,
    keep: BTreeSet<String>,
    clean_op: Option<&'static str>,
) -> Result<Stats> {
    let base_files = target_files(ctx, &id)?;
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
            again,
            sparse: None,
            land: None,
            followed: Vec::new(),
            keep,
            clean_op,
        },
        None,
    )
}

/// The uncommitted changes in `st` that an operation writing or removing
/// `touched` goes on with, leaving them as they are. One on a path it
/// touches refuses it before anything is written, naming them: the path
/// itself, another spelling of it where the disk folds case, a file where
/// it needs a folder, or a path under a file it writes. `what` names the
/// operation in the refusal.
pub fn keep_aside<'a>(
    ctx: &Ctx,
    st: &Status,
    touched: impl IntoIterator<Item = &'a str>,
    what: &str,
) -> Result<BTreeSet<String>> {
    let touched: HashSet<&str> = touched.into_iter().collect();
    let folders: HashSet<&str> = touched
        .iter()
        .flat_map(|p| p.match_indices('/').map(move |(i, _)| &p[..i]))
        .collect();
    let same = crate::materialize::SameFile::new(
        touched.iter().copied(),
        status::folds_case(&ctx.wc.root),
    );
    let mut hit: Vec<String> = Vec::new();
    let mut keep = BTreeSet::new();
    for e in &st.entries {
        let p = e.path.as_str();
        let under_a_file = p.match_indices('/').any(|(i, _)| touched.contains(&p[..i]));
        let spelled = match e.change {
            // An untracked file is in the way only of its own path.
            Change::Added => same.is_one_of(p),
            _ => same.touches(p),
        };
        if touched.contains(p) || folders.contains(p) || under_a_file || spelled {
            hit.push(e.path.clone());
        } else {
            keep.insert(e.path.clone());
        }
    }
    if hit.is_empty() {
        return Ok(keep);
    }
    Err(CliError::user(format!(
        "{} {} uncommitted changes that this {what} would overwrite; nothing was written",
        crate::materialize::list_paths_up_to(&hit, 10),
        if hit.len() == 1 { "has" } else { "have" },
    ))
    .with_hint(format!(
        "`leep commit -m MSG` records them, or `leep stash` sets them aside; changes to files the \
         {what} does not write stay as they are"
    )))
}

/// The paths that differ between `from` and `to`: what a move from one
/// to the other writes or removes.
pub fn changed_between(ctx: &Ctx, from: ChangesetId, to: ChangesetId) -> Result<Vec<String>> {
    Ok(ctx
        .client
        .diff(Some(&from), &to, None)?
        .entries
        .into_iter()
        .map(|e| e.path.to_string())
        .collect())
}

/// The uncommitted changes in `st` a move from `from` to `to` goes on
/// with: none to look at, or those on paths it does not write
/// ([`keep_aside`]).
pub fn keep_for_move(
    ctx: &Ctx,
    st: &Status,
    from: ChangesetId,
    to: ChangesetId,
    what: &str,
) -> Result<BTreeSet<String>> {
    if st.entries.is_empty() {
        return Ok(BTreeSet::new());
    }
    let changed = changed_between(ctx, from, to)?;
    keep_aside(ctx, st, changed.iter().map(String::as_str), what)
}

/// Says, before the first write, which uncommitted changes the operation
/// goes on with: on stderr, so that `--json` keeps one answer on stdout.
pub fn say_kept(ctx: &Ctx, keep: &BTreeSet<String>, what: &str, ends: bool) {
    if let Some(line) = kept_aside_line(keep, what, ends) {
        if !ctx.json {
            eprintln!("{line}");
        }
    }
}

/// The line that names the uncommitted changes an operation went on with;
/// `ends`: a commit is still to end it, and leaves them out.
pub fn kept_aside_line(keep: &BTreeSet<String>, what: &str, ends: bool) -> Option<String> {
    if keep.is_empty() {
        return None;
    }
    let paths: Vec<&String> = keep.iter().collect();
    let tail = if ends {
        format!("; the commit that ends the {what} leaves them out, and they stay uncommitted")
    } else {
        String::new()
    };
    Some(format!(
        "Kept {} the {what} does not touch, as they are: {}{tail}",
        crate::fmt::plural(keep.len(), "uncommitted change"),
        crate::materialize::list_paths_up_to(&paths, 10),
    ))
}

/// What [`finish_cut_off`] did.
pub struct Finished {
    /// The plan it wrote: the carry's own, or for an abort the base with
    /// the uncommitted changes.
    pub plan: Plan,
    pub stats: Stats,
    /// The command that was cut off, `sync` or `land`.
    pub by: String,
    /// The paths edited after the cut, kept in `leep saved` before they
    /// were written, and the entry's line and `--json`.
    pub kept_paths: Vec<String>,
    pub kept: Option<String>,
    pub saved: Option<serde_json::Value>,
    /// The paths deleted after the cut and written again.
    pub back: Vec<String>,
}

impl Finished {
    /// The `cut_off` part of the command's `--json`.
    pub fn json(&self) -> serde_json::Value {
        serde_json::json!({
            "finished": self.by, "base": self.plan.new_base,
            "written": self.stats.written, "removed": self.stats.removed,
            "kept_edited": self.kept_paths, "saved": self.saved,
            "deleted_and_back": self.back,
        })
    }

    /// The text lines for what changed since the cut.
    pub fn lines(&self) -> Vec<String> {
        let mut out = Vec::new();
        if let Some(line) = &self.kept {
            out.push(format!(
                "{} changed since the cut; {line}",
                crate::fmt::few(&self.kept_paths)
            ));
        }
        if !self.back.is_empty() {
            out.push(format!(
                "{} {} deleted since the cut and {} back",
                crate::fmt::few(&self.back),
                if self.back.len() == 1 { "was" } else { "were" },
                if self.back.len() == 1 { "is" } else { "are" },
            ));
        }
        out
    }
}

/// Finish the `sync` or `land` that was cut off while it carried
/// uncommitted changes (`overlaying.resume`), or with `abort` put back the
/// base and those changes. `None`: nothing of the kind is on record.
///
/// The plan is asked for again from what was recorded, so the rerun
/// writes what the cut-off run meant to. Every path it had listed must
/// hold what it held before (the snapshot's file) or what the write was
/// putting there; one holding anything else was changed since, and a
/// copy of it is kept with `leep saved` before it is written. Only the
/// listed paths are written: any other change is the user's, made since,
/// and stays an uncommitted change.
pub fn finish_cut_off(
    ctx: &mut Ctx,
    abort: bool,
    command: &'static str,
) -> Result<Option<Finished>> {
    let Some(o) = ctx.wc.state.overlaying.clone() else {
        return Ok(None);
    };
    let Some(r) = o.resume.clone() else {
        return Ok(None);
    };
    if o.aborting || o.sparse.is_some() {
        return Ok(None);
    }
    // Only Leep's own 404 says the server lacks it: one from a proxy says
    // nothing about the snapshot, and the record may still be finished.
    let gone = |e: CliError| match (e.kind(), e.from_leep()) {
        (crate::error::ErrorKind::NotFound, true) => snapshot_gone(&o, &r, abort),
        _ => e,
    };
    let labels = Labels::landed(&r.labels);
    let forward = plan(ctx, r.snapshot, r.to, &labels).map_err(gone)?;
    // Listed: the record is the old base's, not the snapshot's.
    let before = crate::materialize::list_files(ctx, &r.snapshot).map_err(gone)?;
    let target = match (abort, ctx.wc.state.base) {
        (false, _) => forward,
        (true, Some(base)) => {
            let base_files = crate::materialize::list_files(ctx, &base).map_err(gone)?;
            let meant: BTreeMap<String, Option<(Hash, FileKind)>> = o
                .paths
                .iter()
                .map(|p| (p.clone(), forward.want.get(p).map(|w| (w.hash(), w.kind()))))
                .collect();
            let back = Plan {
                new_base: base,
                want: before
                    .iter()
                    .map(|(p, f)| (p.clone(), Want::from_info(f)))
                    .collect(),
                base_files,
                conflicts: Vec::new(),
                unmerged: Vec::new(),
                pending: None,
                sides: BTreeMap::new(),
                again: None,
                sparse: None,
                land: None,
                followed: Vec::new(),
                keep: Default::default(),
                clean_op: None,
            };
            return finish_to(ctx, &o, &r, back, &before, Some(meant), command).map(Some);
        }
        (true, None) => {
            return Err(CliError::user(
                "this working copy has no base to go back to; nothing was written",
            ))
        }
    };
    finish_to(ctx, &o, &r, target, &before, None, command).map(Some)
}

/// The error for a cut-off carry whose snapshot, or a changeset it moves
/// between, the server no longer has: no ref holds a snapshot, so the
/// server's sweep collects it after its grace time.
fn snapshot_gone(o: &Overlaying, r: &Resume, abort: bool) -> CliError {
    let base = o.base.map_or_else(|| r.labels.clone(), |b| b.to_string());
    CliError::user(format!(
        "the {} that was cut off cannot be {}: the server no longer has its snapshot {} \
         (a changeset no ref holds is collected after a grace time) or a changeset it \
         moved between; nothing was written",
        r.by,
        if abort { "undone" } else { "finished" },
        r.snapshot
    ))
    .with_hint(format!(
        "your uncommitted changes are still in the files: each listed file holds your \
         edits as before the {by}, or merged onto {to}. `leep checkout --force {base}` \
         keeps a copy of each file it puts back with `leep saved` (not of one over 64 MiB) \
         and clears the record; then `leep saved show N` and `leep saved restore N` bring \
         them back",
        by = r.by,
        to = crate::fmt::short(r.to),
    ))
}

/// Write `target` over the paths `o` lists. `meant`: what the cut-off run
/// was putting at each, when `target` is not that run's own plan (an
/// abort); `before`: what each held before it.
fn finish_to(
    ctx: &mut Ctx,
    o: &Overlaying,
    r: &Resume,
    target: Plan,
    before: &BTreeMap<String, FileInfo>,
    meant: Option<BTreeMap<String, Option<(Hash, FileKind)>>>,
    command: &'static str,
) -> Result<Finished> {
    // One look at the disk decides what to keep, and the writes are
    // checked against it: apply_inner looks again only to find what
    // differs, and a file changed between the two looks stops the write
    // before it is written over. Deciding from the second look instead
    // would write over an edit made after the keep.
    let st = status::status(&ctx.wc)?;
    let (disk, _) = disk_of(ctx, &st);
    let same = |now: Option<(Hash, FileKind)>, want: Option<(Hash, FileKind)>| match (now, want) {
        (None, None) => true,
        (Some((h, k)), Some((wh, wk))) => h == wh && same_kind(k, wk),
        _ => false,
    };
    let mut edited: Vec<&str> = Vec::new();
    let mut back: Vec<String> = Vec::new();
    for p in &o.paths {
        let now = disk.get(p).copied().flatten();
        let was = before.get(p).map(|f| (f.content, f.kind));
        let meant = match &meant {
            Some(m) => m.get(p).copied().flatten(),
            None => target.want.get(p).map(|w| (w.hash(), w.kind())),
        };
        if same(now, was) || same(now, meant) {
            continue;
        }
        match now {
            Some(_) => edited.push(p.as_str()),
            None => back.push(p.clone()),
        }
    }
    let kept = if edited.is_empty() {
        crate::saved::Kept::default()
    } else {
        let k = crate::saved::Keeping {
            command,
            base: ctx.wc.state.base,
            target: Some(target.new_base),
            paths: edited
                .iter()
                .map(|p| {
                    let did = match target.want.contains_key(*p) {
                        true => crate::saved::Did::Overwrote,
                        false => crate::saved::Did::Deleted,
                    };
                    (*p, did)
                })
                .collect(),
            in_use: Vec::new(),
        };
        let kept = crate::saved::keep(&ctx.wc.root, &k, crate::saved::MAX_FILE)?;
        if !kept.not_kept.is_empty() {
            let names: Vec<&str> = kept.not_kept.iter().map(|n| n.path.as_str()).collect();
            return Err(CliError::user(format!(
                "{} changed since the {} was cut off, and {} too large to keep a copy of; \
                 nothing was written",
                crate::fmt::few(&names),
                r.by,
                if names.len() == 1 {
                    "it is"
                } else {
                    "they are"
                }
            ))
            .with_hint("move them out of the folder, then run the command again"));
        }
        kept
    };
    crate::materialize::test_hook::wait_at("finish-checked");
    let only: BTreeSet<String> = o.paths.iter().cloned().collect();
    let stats = apply_inner(
        ctx,
        &target,
        Some(&st),
        Some(r.snapshot),
        Some(r.clone()),
        Some(&only),
    )?;
    Ok(Finished {
        plan: target,
        stats,
        by: r.by.clone(),
        kept: kept.line(),
        saved: kept.entry.map(|_| kept.json()),
        kept_paths: edited.iter().map(|p| p.to_string()).collect(),
        back,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    mod follows {
        use super::*;
        use leep_core::api::ConflictRename;

        const REG: FileKind = FileKind::Regular;
        const EXE: FileKind = FileKind::Executable;

        fn info(text: &str, kind: FileKind) -> FileInfo {
            FileInfo {
                path: RepoPath::new("a.txt").unwrap(),
                content: Hash::of_blob(text.as_bytes()),
                kind,
                size: text.len() as u64,
            }
        }

        fn file(text: &str, kind: FileKind) -> Want {
            Want::from_info(&info(text, kind))
        }

        /// a.txt moved to b.txt on our side, changed on theirs.
        fn moved(base: (&str, FileKind), changed: (&str, FileKind)) -> Conflict {
            let mut c = Conflict::new(
                RepoPath::new("a.txt").unwrap(),
                Some(info(base.0, base.1)),
                None,
                Some(info(changed.0, changed.1)),
                None,
            );
            c.renamed = Some(ConflictRename {
                to: RepoPath::new("b.txt").unwrap(),
                similarity: 100,
                exact: true,
                also: 0,
            });
            c
        }

        #[test]
        fn an_exact_move_takes_the_change() {
            let c = moved(("old\n", REG), ("new\n", REG));
            assert_eq!(
                follow(&c, Some(&file("old\n", REG))),
                Some(file("new\n", REG))
            );
            // The other way round: theirs moved, ours changed.
            let mut back = c.clone();
            std::mem::swap(&mut back.ours, &mut back.theirs);
            assert_eq!(
                follow(&back, Some(&file("old\n", REG))),
                Some(file("new\n", REG))
            );
        }

        #[test]
        fn a_kind_changed_on_one_side_is_kept() {
            let mover_exe = moved(("old\n", REG), ("new\n", REG));
            assert_eq!(
                follow(&mover_exe, Some(&file("old\n", EXE))),
                Some(file("new\n", EXE))
            );
            let changer_exe = moved(("old\n", REG), ("new\n", EXE));
            assert_eq!(
                follow(&changer_exe, Some(&file("old\n", REG))),
                Some(file("new\n", EXE))
            );
            let both_same = moved(("old\n", REG), ("new\n", EXE));
            assert_eq!(
                follow(&both_same, Some(&file("old\n", EXE))),
                Some(file("new\n", EXE))
            );
            let both = moved(("old\n", REG), ("new\n", FileKind::Symlink));
            assert_eq!(follow(&both, Some(&file("old\n", EXE))), None);
        }

        #[test]
        fn nothing_else_is_followed() {
            let c = moved(("old\n", REG), ("new\n", REG));
            let mover = file("old\n", REG);
            // The file at the new path is not the base's any more.
            assert_eq!(follow(&c, Some(&file("edited\n", REG))), None);
            assert_eq!(follow(&c, None), None);
            let text = Want::Text {
                text: "old\n".into(),
                kind: REG,
            };
            assert_eq!(follow(&c, Some(&text)), None);
            let mut similar = c.clone();
            similar.renamed.as_mut().unwrap().exact = false;
            assert_eq!(follow(&similar, Some(&mover)), None);
            let mut also = c.clone();
            also.renamed.as_mut().unwrap().also = 1;
            assert_eq!(follow(&also, Some(&mover)), None);
            let mut unsearched = c.clone();
            unsearched.rename_unsearched = true;
            assert_eq!(follow(&unsearched, Some(&mover)), None);
            let empty = moved(("", REG), ("x = 1\n", REG));
            assert_eq!(follow(&empty, Some(&file("", REG))), None);
            let mut both_changed = c.clone();
            both_changed.ours = Some(info("ours\n", REG));
            assert_eq!(follow(&both_changed, Some(&mover)), None);
        }
    }

    fn left(path: &str, written: bool, in_base: bool) -> Left {
        Left {
            path: path.into(),
            existed: true,
            uncommitted: false,
            in_base,
            written,
            copy: None,
            unsaved: None,
        }
    }

    /// A file whose write failed and that holds something else was
    /// changed while leep wrote files, not "again after leep wrote it".
    #[test]
    fn a_file_kept_after_a_failed_write_is_said_to_have_changed_meanwhile() {
        let done = Rollback {
            put_back: 1,
            kept: vec![left("a.txt", false, true), left("b.txt", true, true)],
            ..Rollback::default()
        };
        let back = Back {
            base: None,
            target_ref: "main",
            op: None,
        };
        let e = rolled_back(CliError::user("io error"), None, &done, None, &back);
        let msg = e.message();
        assert!(
            msg.contains("a.txt changed while leep was writing files, so it is left"),
            "{msg}"
        );
        assert!(
            msg.contains("b.txt was changed again after leep wrote it"),
            "{msg}"
        );
        assert!(!msg.contains("a.txt was changed again"), "{msg}");
    }

    /// With no base, the hint names the checkout of the target ref in full,
    /// as `Ctx::refuse_overlaying` does.
    #[test]
    fn a_failed_put_back_with_no_base_names_the_target_ref() {
        let done = Rollback {
            failed: vec![left("a.txt", true, true)],
            ..Rollback::default()
        };
        let back = Back {
            base: None,
            target_ref: "main",
            op: None,
        };
        let e = rolled_back(CliError::user("io error"), None, &done, None, &back);
        let hint = e.hint().unwrap();
        assert!(
            hint.contains(
                "commands refuse until `leep checkout --force main`, which puts a.txt back \
                 as the head of main has it"
            ),
            "{hint}"
        );
    }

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
        assert_eq!(
            save("a.txt", b"second", FileKind::Regular),
            root.join("a.txt.1"),
            "the copy made is the one named"
        );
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
