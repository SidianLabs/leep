//! `leep apply`: take a patch into the working files.
//!
//! Reads `leep diff` and git patches (see [`crate::patch`]); nothing is sent
//! to the server. Every file is worked out before any is written, and the
//! writes go through [`overlay::apply`], so a failure puts back what was
//! written. A hunk that does not fit becomes conflict markers; a binary
//! file or a deletion that does not match is kept as it is and left
//! unresolved. Either way `leep commit` waits for `leep resolve`.

use std::collections::{BTreeMap, BTreeSet};
use std::fs;
use std::io::Read;
use std::path::PathBuf;

use clap::Args;
use leep_core::api::FileInfo;
use leep_core::{FileKind, Hash, RepoPath};
use serde::Serialize;

use super::{print_answer, Ctx};
use crate::error::{exit, CliError, Result};
use crate::overlay::{self, Plan, Want};
use crate::patch::{self, apply_delta, apply_text, BinaryHunk, Budget, Compares, FilePatch, Fit};
use crate::status::{folds_case, read_content, status, Change};
use leep_core::outln;

#[derive(Args, Debug)]
pub struct ApplyArgs {
    /// The patch file; `-` reads standard input.
    #[arg(value_name = "FILE")]
    pub file: String,
    /// Say what would happen, and write nothing.
    #[arg(long)]
    pub check: bool,
    /// The most binary content the patch may unpack, in MiB, all files
    /// together.
    #[arg(long, value_name = "MIB", default_value_t = patch::DEFAULT_MAX_BINARY_MIB)]
    pub max_binary_mib: usize,
    /// The largest patch read, in MiB; a larger one is refused before the
    /// rest of it is read.
    #[arg(long, value_name = "MIB", default_value_t = DEFAULT_MAX_PATCH_MIB)]
    pub max_patch_mib: usize,
}

/// The default of `--max-patch-mib`: room for the default binary budget's
/// worth of content as base85 (5/4 of it) and the text around it.
pub const DEFAULT_MAX_PATCH_MIB: usize = 512;

/// What happens to one file.
#[derive(Debug, Serialize)]
pub struct FileOutcome {
    pub path: String,
    /// The old path of a rename.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub from: Option<String>,
    /// `added`, `modified`, `deleted`, `renamed`, or `unchanged` (the
    /// patch's result is already there).
    pub change: &'static str,
    /// Hunks found away from their line, and by how many lines.
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub moved: Vec<i64>,
    /// Hunks written as conflict markers.
    #[serde(skip_serializing_if = "is_zero")]
    pub conflicts: usize,
    pub hunks: usize,
    /// Why the file was kept as it is, unresolved.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub kept: Option<String>,
}

fn is_zero(n: &usize) -> bool {
    *n == 0
}

#[derive(Debug, Serialize)]
struct Report<'a> {
    patch: &'a str,
    checked_only: bool,
    files: &'a [FileOutcome],
    conflicts: &'a [String],
    unresolved: &'a [String],
}

pub fn run(ctx: &mut Ctx, args: &ApplyArgs) -> Result<i32> {
    ctx.refuse_in_progress()?;
    let text = read_patch(&args.file, args.max_patch_mib)?;
    let mut budget = Budget::mib(args.max_binary_mib);
    let patches = patch::parse(&text, &mut budget)?;
    drop(text);
    if patches.is_empty() {
        return Err(CliError::user(format!(
            "{} holds no file changes (a unified diff from `leep diff` or `git diff`)",
            args.file
        )));
    }
    // On a file system that ignores case (macOS and Windows by default),
    // `a.txt` and `A.txt` are one file: paths are compared as it does.
    let fold = folds_case(&ctx.wc.root);
    let remade = refuse_repeated_paths(&patches, fold)?;
    let Some(base) = ctx.wc.state.base else {
        return Err(CliError::user(
            "the working copy has no base yet; check out a revision first",
        ));
    };
    // The rule `status` and `commit` use, which names the paths.
    let st = status(&ctx.wc)?;
    st.refuse_conflicts()?;

    // What is on disk now, as overlay::apply sees it.
    let mut want: BTreeMap<String, Want> = ctx
        .wc
        .state
        .files
        .iter()
        .map(|(p, f)| {
            (
                p.clone(),
                Want::File {
                    content: f.content,
                    kind: f.kind,
                    size: f.size,
                },
            )
        })
        .collect();
    for e in &st.entries {
        match (e.change, &e.now) {
            (Change::Deleted, _) => {
                want.remove(&e.path);
            }
            (_, Some(n)) => {
                want.insert(
                    e.path.clone(),
                    Want::File {
                        content: n.content,
                        kind: n.kind,
                        size: n.size,
                    },
                );
            }
            _ => {}
        }
    }

    let mut outcomes = Vec::new();
    let mut conflicts = Vec::new();
    let mut unresolved = Vec::new();
    let mut blobs: Vec<(Hash, Vec<u8>)> = Vec::new();
    let mut problems = Vec::new();
    if fold {
        problems.extend(case_twins(&patches, &want));
    }
    let mut work = Compares::default();
    // Every block is worked out from the files on disk, so the order does
    // not matter: a swap (`a -> b`, `b -> a`) reads both before either moves.
    let have: BTreeSet<String> = want.keys().cloned().collect();
    let mut planned = Vec::new();
    for p in &patches {
        match plan_file(ctx, p, &have, &mut blobs, &mut budget, &mut work, &remade) {
            Ok(pl) => planned.push(pl),
            Err(e) => problems.push(e.to_string()),
        }
        if budget.exceeded() {
            return Err(CliError::user(format!(
                "nothing applied: the patch unpacks more than {} MiB of binary content \
                 (raise it with --max-binary-mib)",
                budget.limit_mib()
            )));
        }
    }
    keep_unfreed(&mut planned, &remade);
    // Removals before additions: a path one block frees another makes.
    for pl in &planned {
        if let Some(f) = &pl.frees {
            want.remove(f);
        }
    }
    for pl in &mut planned {
        if let Some((path, w)) = pl.makes.take() {
            want.insert(path, w);
        }
    }
    for pl in planned {
        let o = pl.out;
        if o.conflicts > 0 {
            conflicts.push(o.path.clone());
        }
        if o.kept.is_some() {
            unresolved.push(o.path.clone());
        }
        outcomes.push(o);
    }
    // A file the patch makes where a directory is must leave that directory
    // empty: every file in it deleted or renamed away by the patch.
    for p in &patches {
        if let Some(path) = &p.new_path {
            let under = format!("{}/", key(path, fold));
            if let Some(kept) = want.keys().find(|k| key(k, fold).starts_with(&under)) {
                problems.push(format!(
                    "{path} is a directory, and the patch keeps {kept} in it"
                ));
            }
        }
    }
    // A file the patch makes may not sit inside another file it makes
    // (`link` a symbolic link, then `link/x`): the second would be
    // written through the first.
    let files: BTreeMap<String, &str> = want.keys().map(|k| (key(k, fold), k.as_str())).collect();
    for p in &patches {
        if let Some(path) = &p.new_path {
            let mut at = 0;
            while let Some(i) = path[at..].find('/') {
                let parent = &path[..at + i];
                if let Some(file) = files.get(&key(parent, fold)) {
                    let what = match want.get(*file).map(|w| w.kind()) {
                        Some(FileKind::Symlink) => "a symbolic link",
                        _ => "a file",
                    };
                    problems.push(format!("{path}: {file} is {what}, not a directory"));
                    break;
                }
                at += i + 1;
            }
        }
    }
    if !problems.is_empty() {
        return Err(CliError::user(format!(
            "nothing applied: {}",
            problems.join("; ")
        )));
    }

    if work.spent() {
        eprintln!(
            "note: placing the hunks took more than {} line compares; hunks not at \
             their own line were written as conflicts without looking further",
            patch::MAX_COMPARES
        );
    }
    if cfg!(windows) && patches.iter().any(windows_loses) {
        eprintln!(
            "note: on Windows leep apply writes a symbolic link as a plain file holding its \
             target, and cannot set or clear the executable bit; `leep commit` records \
             such a link as a regular file, and a file as executable only when the base \
             has it so"
        );
    }

    {
        let base_files = ctx
            .wc
            .state
            .files
            .iter()
            .map(|(p, f)| {
                Ok((
                    p.clone(),
                    FileInfo {
                        path: RepoPath::new(p).map_err(|e| CliError::user(e.to_string()))?,
                        content: f.content,
                        kind: f.kind,
                        size: f.size,
                    },
                ))
            })
            .collect::<Result<BTreeMap<_, _>>>()?;
        let plan = Plan {
            new_base: base,
            base_files,
            want,
            conflicts: conflicts.clone(),
            unmerged: unresolved.clone(),
            pending: None,
            sides: BTreeMap::new(),
            again: None,
            sparse: None,
            land: None,
            followed: Vec::new(),
            keep: Default::default(),
            clean_op: None,
        };
        if args.check {
            overlay::check(ctx, &plan)?;
        } else {
            for (h, data) in &blobs {
                ctx.cache.put(h, data)?;
            }
            overlay::apply(ctx, &plan, Some(&st))?;
        }
    }

    let code = if conflicts.is_empty() && unresolved.is_empty() {
        exit::OK
    } else {
        exit::CONFLICT
    };
    if ctx.json {
        print_answer(
            &Report {
                patch: &args.file,
                checked_only: args.check,
                files: &outcomes,
                conflicts: &conflicts,
                unresolved: &unresolved,
            },
            code,
            &ctx.wc,
        )?;
        return Ok(code);
    }
    let verb = if args.check { "Would apply" } else { "Applied" };
    outln!(
        "{verb} {} to {} file{}",
        args.file,
        outcomes.len(),
        if outcomes.len() == 1 { "" } else { "s" }
    );
    for o in &outcomes {
        outln!("{}", outcome_line(o));
    }
    if !conflicts.is_empty() {
        outln!(
            "Each conflict holds what is in the file now (`<<<<<<< {}`), what the patch \
             expected there (`||||||| {}`) and what it wants (`=======` to `>>>>>>> {}`). \
             Keep what you want and delete the marker lines.",
            patch::WORKING,
            patch::PATCH_BEFORE,
            patch::PATCH_AFTER
        );
    }
    if code == exit::CONFLICT {
        if args.check {
            outln!("Nothing was written.");
        } else {
            outln!("Resolve the conflicts (`leep resolve`), then `leep commit`.");
        }
    }
    Ok(code)
}

fn outcome_line(o: &FileOutcome) -> String {
    let letter = match (o.kept.is_some() || o.conflicts > 0, o.change) {
        (true, _) => 'C',
        (_, "added") => 'A',
        (_, "deleted") => 'D',
        (_, "renamed") => 'R',
        (_, "unchanged") => '=',
        _ => 'M',
    };
    // The names come from the patch: escaped as status escapes them, so
    // none can drive the terminal or pass for another line.
    let one = crate::fmt::one_line;
    let mut line = match &o.from {
        Some(f) => format!("  {letter} {} -> {}", one(f), one(&o.path)),
        None => format!("  {letter} {}", one(&o.path)),
    };
    if let Some(k) = &o.kept {
        line.push_str(&format!(" (kept as it is: {})", one(k)));
    } else if o.conflicts > 0 {
        line.push_str(&format!(
            " ({} of {} hunk{} did not fit: markers written)",
            o.conflicts,
            o.hunks,
            if o.hunks == 1 { "" } else { "s" }
        ));
    } else if o.change == "unchanged" {
        line.push_str(" (already as the patch leaves it)");
    }
    if !o.moved.is_empty() {
        let moved: Vec<String> = o.moved.iter().map(|m| format!("{m:+}")).collect();
        line.push_str(&format!(
            " (found {} away from {} line: {})",
            if o.moved.len() == 1 {
                "one hunk"
            } else {
                "hunks"
            },
            if o.moved.len() == 1 { "its" } else { "their" },
            moved.join(", ")
        ));
    }
    line
}

/// The patch, refused past `max_mib` before more of it is read.
fn read_patch(file: &str, max_mib: usize) -> Result<String> {
    let limit = (max_mib as u64).saturating_mul(1 << 20);
    let mut bytes = Vec::new();
    let read = if file == "-" {
        std::io::stdin().take(limit + 1).read_to_end(&mut bytes)
    } else {
        let f =
            fs::File::open(file).map_err(|e| CliError::user(format!("cannot read {file}: {e}")))?;
        f.take(limit + 1).read_to_end(&mut bytes)
    };
    read.map_err(|e| CliError::user(format!("cannot read {file}: {e}")))?;
    if bytes.len() as u64 > limit {
        return Err(CliError::user(format!(
            "{file} is larger than {max_mib} MiB (raise it with --max-patch-mib)"
        )));
    }
    String::from_utf8(bytes).map_err(|_| {
        CliError::user(format!(
            "{file} is not UTF-8 text; binary files travel inside a patch as `GIT binary patch` blocks"
        ))
    })
}

/// Whether a block makes a symbolic link or sets or clears an executable
/// bit, which Windows working files cannot hold.
fn windows_loses(p: &FilePatch) -> bool {
    let makes_special = matches!(p.new_kind, Some(FileKind::Symlink | FileKind::Executable));
    let clears_exec =
        p.old_kind == Some(FileKind::Executable) && p.new_kind == Some(FileKind::Regular);
    p.new_path.is_some() && (makes_special || clears_exec)
}

/// How a path is compared: as the file system does, so two paths with one
/// key are one file on it.
fn key(path: &str, fold: bool) -> String {
    if fold {
        path.to_lowercase()
    } else {
        path.to_string()
    }
}

/// Refuse a patch that names one file in two blocks, or renames a file to
/// a name that is the same file here (`a.txt` to `A.txt` where case is
/// ignored). Each block is worked out against the file on disk, so a second
/// change to it would silently replace the first. One pair is git's own
/// and allowed: a block that frees a path (deletes it or renames it away)
/// and one that makes it (adds it or renames to it), as git writes a file
/// that becomes a symbolic link, or a name a rename leaves and a new file
/// takes. The paths so freed and made again are returned.
fn refuse_repeated_paths(patches: &[FilePatch], fold: bool) -> Result<BTreeSet<String>> {
    // Per path: each block naming it, and whether it frees or makes it.
    let mut seen: BTreeMap<String, Vec<(&str, usize, Role)>> = BTreeMap::new();
    for p in patches {
        if let (Some(a), Some(b)) = (&p.old_path, &p.new_path) {
            if a != b && key(a, fold) == key(b, fold) {
                return Err(CliError::user(format!(
                    "the patch renames {a} to {b} (line {}), one file on this file system, \
                     which ignores case; rename it by hand",
                    p.line
                )));
            }
        }
        let paths: BTreeSet<&str> = p
            .old_path
            .iter()
            .chain(&p.new_path)
            .map(String::as_str)
            .collect();
        for path in paths {
            let role = match (
                p.old_path.as_deref() == Some(path),
                p.new_path.as_deref() == Some(path),
            ) {
                (true, false) => Role::Frees,
                (false, true) => Role::Makes,
                _ => Role::Changes,
            };
            seen.entry(key(path, fold))
                .or_default()
                .push((path, p.line, role));
        }
    }
    let mut remade = BTreeSet::new();
    for blocks in seen.values() {
        match blocks.as_slice() {
            [_] => {}
            [(a, _, ra), (b, _, rb)]
                if a == b
                    && matches!(
                        (ra, rb),
                        (Role::Frees, Role::Makes) | (Role::Makes, Role::Frees)
                    ) =>
            {
                remade.insert(a.to_string());
            }
            [(first, line, _), (path, second, _), ..] => {
                let what = if first == path {
                    format!("{path} is in {} file blocks of the patch", blocks.len())
                } else {
                    format!(
                        "{first} and {path} are one file on this file system, which \
                         ignores case, and both are in the patch"
                    )
                };
                return Err(CliError::user(format!(
                    "{what} (lines {line} and {second}); apply such patches one at a time"
                )));
            }
            [] => {}
        }
    }
    Ok(remade)
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Role {
    Frees,
    Makes,
    Changes,
}

/// Where case is ignored: each path the patch names that is one file with
/// a differently spelled path the working copy has (`A.txt` and `a.txt`),
/// which it would read and write as that file under two names.
fn case_twins(patches: &[FilePatch], have: &BTreeMap<String, Want>) -> Vec<String> {
    let have: BTreeMap<String, &str> = have.keys().map(|k| (key(k, true), k.as_str())).collect();
    let mut out = Vec::new();
    for p in patches {
        let paths: BTreeSet<&String> = p.old_path.iter().chain(&p.new_path).collect();
        for path in paths {
            if let Some(twin) = have.get(&key(path, true)).filter(|t| **t != path) {
                out.push(format!(
                    "{path}: the working copy has {twin}, one file with it on this file \
                     system, which ignores case"
                ));
            }
        }
    }
    out
}

/// Where `path` is, refused when a directory on the way is a symbolic link:
/// what is behind it is outside the working copy, and nothing there may be
/// read, written, or reported on.
fn inside(ctx: &Ctx, path: &str) -> Result<PathBuf> {
    let mut dir = ctx.wc.root.clone();
    let mut parts = path.split('/').peekable();
    while let Some(part) = parts.next() {
        if parts.peek().is_none() {
            break;
        }
        dir.push(part);
        match fs::symlink_metadata(&dir) {
            Ok(md) if md.file_type().is_symlink() => {
                return Err(CliError::user(format!(
                    "{path}: {} is a symbolic link; leep apply does not read or write \
                     through one",
                    dir.strip_prefix(&ctx.wc.root).unwrap_or(&dir).display()
                )));
            }
            Ok(_) => {}
            Err(_) => break,
        }
    }
    Ok(ctx.wc.root.join(path))
}

/// The file at `path` as it is on disk, if there is one.
fn on_disk(ctx: &Ctx, path: &str) -> Result<Option<(Vec<u8>, FileKind)>> {
    on_disk_or_dir(ctx, path, false)
}

/// As [`on_disk`], but a directory is no file: a path the patch makes may
/// be one the patch empties (`dir/a` deleted, `dir` added), which `run`
/// checks once every block is planned.
fn on_disk_or_dir(ctx: &Ctx, path: &str, dir_is_none: bool) -> Result<Option<(Vec<u8>, FileKind)>> {
    let abs = inside(ctx, path)?;
    let md = match fs::symlink_metadata(&abs) {
        Ok(md) => md,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        // A file on the way (`d` for `d/x`): nothing is at the path. If `d`
        // stays, `run` refuses a path under a file.
        Err(e) if e.kind() == std::io::ErrorKind::NotADirectory => return Ok(None),
        Err(e) => return Err(CliError::user(format!("cannot read {path}: {e}"))),
    };
    if md.is_dir() {
        if dir_is_none {
            return Ok(None);
        }
        return Err(CliError::user(format!("{path} is a directory")));
    }
    if !md.is_file() && !md.file_type().is_symlink() {
        // A FIFO or a device would block or never end.
        return Err(CliError::user(format!(
            "{path} is not a regular file or a symbolic link"
        )));
    }
    let kind = if md.file_type().is_symlink() {
        FileKind::Symlink
    } else if is_executable(&md) {
        FileKind::Executable
    } else {
        FileKind::Regular
    };
    Ok(Some((read_content(&abs, &md)?, kind)))
}

#[cfg(unix)]
fn is_executable(md: &fs::Metadata) -> bool {
    use std::os::unix::fs::PermissionsExt;
    md.permissions().mode() & 0o111 != 0
}

#[cfg(not(unix))]
fn is_executable(_: &fs::Metadata) -> bool {
    false
}

fn check_path(ctx: &Ctx, p: &FilePatch, path: &str) -> Result<()> {
    RepoPath::new(path)
        .map_err(|e| CliError::user(format!("{path} (patch line {}): {e}", p.line)))?;
    crate::state::check_repo_path(path, cfg!(windows))?;
    if !ctx.wc.in_scope(path) {
        return Err(CliError::user(format!(
            "{path} is outside this checkout's prefixes"
        )));
    }
    Ok(())
}

/// A block that makes a path another block frees is kept as it is when
/// that block did not free it (it was kept: the file there differs from
/// what the patch deletes): writing it would replace the file the patch
/// left alone. A rename so kept frees nothing either, so this repeats.
fn keep_unfreed(planned: &mut [Planned], remade: &BTreeSet<String>) {
    loop {
        let freed: BTreeSet<String> = planned.iter().filter_map(|p| p.frees.clone()).collect();
        // Paths whose making block is kept: the block freeing one is kept
        // too, so the pair stays whole and the report says what is there.
        let unmade: BTreeSet<String> = planned
            .iter()
            .filter(|p| p.makes.is_none() && p.out.kept.is_some())
            .filter_map(|p| p.target.clone())
            .filter(|t| remade.contains(t))
            .collect();
        let mut changed = false;
        for pl in planned.iter_mut() {
            let why = match (&pl.makes, &pl.frees) {
                (Some((path, _)), _) if remade.contains(path) && !freed.contains(path) => {
                    format!("the patch's block that frees {path} kept the file there as it is")
                }
                (_, Some(path)) if unmade.contains(path) => format!(
                    "the patch's block that makes {path} again was kept, so {path} stays as it is"
                ),
                _ => continue,
            };
            pl.out.kept = Some(why);
            pl.out.conflicts = 0;
            pl.out.moved.clear();
            pl.makes = None;
            pl.frees = None;
            changed = true;
        }
        if !changed {
            return;
        }
    }
}

/// One block worked out: what it reports, the path it frees (a deletion,
/// or a rename's old path) and the file it makes. A block kept as it is
/// frees and makes nothing.
struct Planned {
    out: FileOutcome,
    frees: Option<String>,
    makes: Option<(String, Want)>,
    /// The path the block makes where it had none (an addition, or a
    /// rename's new path), whether or not it is kept.
    target: Option<String>,
}

/// Work out one file's result from the files on disk; new binary contents
/// go to `blobs` for the cache. `have` is the working copy's files: a path
/// outside it (ignored) is not the patch's to change. Errors are problems
/// that stop the whole apply.
fn plan_file(
    ctx: &Ctx,
    p: &FilePatch,
    have: &BTreeSet<String>,
    blobs: &mut Vec<(Hash, Vec<u8>)>,
    budget: &mut Budget,
    work: &mut Compares,
    remade: &BTreeSet<String>,
) -> Result<Planned> {
    let name = p.path().to_string();
    if p.binary_without_content {
        return Err(CliError::user(format!(
            "{name}: a binary change without its content; make the patch with \
             `leep diff --binary` or `git diff --binary`"
        )));
    }
    for path in p.old_path.iter().chain(&p.new_path) {
        check_path(ctx, p, path)?;
        inside(ctx, path)?;
    }
    let mut planned = Planned {
        out: FileOutcome {
            path: name.clone(),
            from: None,
            change: "modified",
            moved: Vec::new(),
            conflicts: 0,
            hunks: p.hunks.len(),
            kept: None,
        },
        frees: None,
        makes: None,
        target: p
            .new_path
            .clone()
            .filter(|n| p.old_path.as_ref() != Some(n)),
    };
    let out = &mut planned.out;
    let old = match &p.old_path {
        Some(o) => match (have.contains(o), on_disk(ctx, o)?) {
            (true, Some(f)) => Some(f),
            // status leaves an ignored file out: it is not one of the
            // working copy's files, and a rename would copy it and leave it.
            (false, Some(_)) => {
                return Err(CliError::user(format!(
                    "{o} is ignored, not one of the working copy's files, and the patch \
                     changes it"
                )))
            }
            (_, None) => {
                return Err(CliError::user(format!(
                    "{o} is not in the working copy, and the patch changes it"
                )))
            }
        },
        None => None,
    };
    let Some(new_path) = &p.new_path else {
        // A deletion: only of the content the patch says.
        out.change = "deleted";
        let from = p.old_path.clone().expect("a deletion has an old path");
        let (data, now) = old.expect("a deletion has an old path");
        if let Some(said) = p.old_kind.filter(|k| *k != now) {
            out.kept = Some(format!(
                "its mode is {}, not the {} the patch deletes",
                patch::mode_of_kind(now),
                patch::mode_of_kind(said)
            ));
            return Ok(planned);
        }
        let expected: Option<Vec<u8>> = match &p.binary {
            Some(b) => match &b.reverse {
                Some(BinaryHunk::Literal(d)) => Some(d.clone()),
                Some(BinaryHunk::Delta(d)) => apply_delta(&[], d, budget).ok(),
                None => None,
            },
            None => Some(patch::whole(&p.hunks).0.into_bytes()),
        };
        match expected {
            Some(e) if e == data => planned.frees = Some(from),
            Some(_) => out.kept = Some("it differs from what the patch deletes".into()),
            None => out.kept = Some("the patch does not say what it deletes".into()),
        }
        return Ok(planned);
    };
    if p.old_path.is_none() {
        out.change = "added";
    } else if p.is_rename() {
        out.change = "renamed";
        out.from = p.old_path.clone();
    }
    let kind = p
        .new_kind
        .or(old.as_ref().map(|(_, k)| *k))
        .unwrap_or(FileKind::Regular);
    if let Some((_, now)) = &old {
        // A symlink that becomes a file (or back) with no content in the
        // block would keep the link's target as the file's content. git
        // writes it as a deletion and an addition, leep with the content.
        let content = !p.hunks.is_empty() || p.binary.is_some();
        if (*now == FileKind::Symlink) != (kind == FileKind::Symlink) && !content {
            return Err(CliError::user(format!(
                "{name}: the patch changes a symlink into a file or a file into a \
                 symlink with a mode line and no content"
            )));
        }
        // The mode the patch says the file had must be the one it has.
        if let Some(said) = p.old_kind.filter(|k| k != now) {
            out.kept = Some(format!(
                "its mode is {}, not the {} the patch changes",
                patch::mode_of_kind(*now),
                patch::mode_of_kind(said)
            ));
            return Ok(planned);
        }
    }
    let base: &[u8] = old.as_ref().map_or(&[][..], |(d, _)| d);

    // The new content, or why the file is kept.
    let result: std::result::Result<Vec<u8>, String> = match &p.binary {
        Some(b) => binary_result(base, old.is_some(), b, p.old_blob.as_deref(), budget),
        None if p.hunks.is_empty() => Ok(base.to_vec()),
        None => {
            let text = std::str::from_utf8(base).map_err(|_| {
                CliError::user(format!(
                    "{name}: not text in the working copy, and the patch has a text change for it"
                ))
            })?;
            // A hunk with no old lines (`diff -U0`) has nothing to check
            // where it goes against; only an empty file has one place.
            if let Some(k) = p.hunks.iter().position(|h| h.old.is_empty()) {
                if !text.is_empty() {
                    return Err(CliError::user(format!(
                        "{name}: hunk {} has no context and removes no line (as `diff -U0` \
                         writes), so nothing shows where it goes; leep apply takes such a \
                         hunk only into an empty or new file",
                        k + 1
                    )));
                }
            }
            let (t, fits) = apply_text(text, &p.hunks, work);
            for f in &fits {
                match f {
                    Fit::Exact => {}
                    Fit::Moved(n) => out.moved.push(*n),
                    Fit::Conflict => out.conflicts += 1,
                }
            }
            Ok(t.into_bytes())
        }
    };
    let data = match result {
        Ok(d) => d,
        Err(why) => {
            out.kept = Some(why);
            return Ok(planned);
        }
    };

    // Where it goes must be free, unless it already holds the result, or
    // another block frees it (`run` checks that block did).
    let free = remade.contains(new_path);
    if let Some(from) = p.old_path.as_ref().filter(|o| *o != new_path) {
        // Holding the result counts only with the result's kind: a link or
        // an executable there would change mode without a word.
        if let Some((now, k)) = on_disk_or_dir(ctx, new_path, true)?.filter(|_| !free) {
            if now != data || k != kind {
                return Err(CliError::user(format!(
                    "{new_path} already exists; the patch renames {from} to it"
                )));
            }
        }
        planned.frees = Some(from.clone());
    } else if p.old_path.is_none() {
        if let Some((now, k)) = on_disk_or_dir(ctx, new_path, true)?.filter(|_| !free) {
            if now == data && k == kind {
                out.change = "unchanged";
                return Ok(planned);
            }
            return Err(CliError::user(format!(
                "{new_path} already exists; the patch adds it"
            )));
        }
    } else if old.as_ref().is_some_and(|(d, k)| *d == data && *k == kind) {
        out.change = "unchanged";
    }
    let w = match String::from_utf8(data) {
        Ok(text) if p.binary.is_none() => Want::Text { text, kind },
        Ok(text) => {
            let data = text.into_bytes();
            binary_want(data, kind, blobs)
        }
        Err(e) => binary_want(e.into_bytes(), kind, blobs),
    };
    planned.makes = Some((new_path.clone(), w));
    Ok(planned)
}

/// A binary part's new content over `base`, or why the file is kept. The
/// reverse part must give back the file on disk, whether a literal or a
/// delta applied to the result. A delta copies ranges of the file it is
/// applied to, so an edit inside a copied range passes both deltas: with
/// a delta the block's full `index` id (`old_blob`) must be the file's
/// git blob id, as git apply checks, and without one the file is kept.
/// With no reverse part an existing file cannot be checked, and is kept.
fn binary_result(
    base: &[u8],
    exists: bool,
    b: &patch::Binary,
    old_blob: Option<&str>,
    budget: &mut Budget,
) -> std::result::Result<Vec<u8>, String> {
    let differs = || "it differs from what the patch changes".to_string();
    if exists {
        let delta = matches!(b.forward, BinaryHunk::Delta(_))
            || matches!(b.reverse, Some(BinaryHunk::Delta(_)));
        match old_blob {
            Some(id) if patch::git_blob_id(base).as_deref() != Some(id) => return Err(differs()),
            Some(_) => {}
            None if delta => {
                return Err(
                    "the patch's binary delta cannot be checked against the file: \
                            its block has no full `index` line (git diff --binary writes one)"
                        .into(),
                )
            }
            None => {}
        }
    }
    if let Some(BinaryHunk::Literal(r)) = &b.reverse {
        if r.as_slice() != base {
            return Err(differs());
        }
    }
    let new = match &b.forward {
        BinaryHunk::Literal(d) => d.clone(),
        BinaryHunk::Delta(d) => apply_delta(base, d, budget)
            .map_err(|e| format!("the patch's delta does not fit it ({e})"))?,
    };
    match &b.reverse {
        Some(BinaryHunk::Literal(_)) => {}
        Some(BinaryHunk::Delta(r)) => {
            if apply_delta(&new, r, budget).ok().as_deref() != Some(base) {
                return Err(differs());
            }
        }
        None if exists => {
            return Err(
                "the patch does not say what it changes: its binary part has no \
                        reverse block to check the file against"
                    .into(),
            )
        }
        None => {}
    }
    Ok(new)
}

fn binary_want(data: Vec<u8>, kind: FileKind, blobs: &mut Vec<(Hash, Vec<u8>)>) -> Want {
    let content = Hash::of_blob(&data);
    let size = data.len() as u64;
    blobs.push((content, data));
    Want::File {
        content,
        kind,
        size,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_summary_escapes_names_from_the_patch() {
        let o = FileOutcome {
            path: "new\u{1b}[2J.txt".into(),
            from: Some("old\nname".into()),
            change: "renamed",
            moved: Vec::new(),
            conflicts: 0,
            hunks: 1,
            kept: Some("it is \u{1b}[31mred".into()),
        };
        assert_eq!(
            outcome_line(&o),
            "  C old\\nname -> new\\u{1b}[2J.txt (kept as it is: it is \\u{1b}[31mred)"
        );
    }

    fn block(old: Option<&str>, new: Option<&str>, line: usize) -> FilePatch {
        FilePatch::named(old, new, line)
    }

    /// A git delta that inserts `dst` whole, checking only the source's
    /// length, as a delta of unrelated content does.
    fn insert_delta(src_len: usize, dst: &[u8]) -> Vec<u8> {
        let varint = |mut n: usize, out: &mut Vec<u8>| loop {
            let b = (n & 0x7f) as u8;
            n >>= 7;
            if n == 0 {
                out.push(b);
                return;
            }
            out.push(b | 0x80);
        };
        let mut d = Vec::new();
        varint(src_len, &mut d);
        varint(dst.len(), &mut d);
        for c in dst.chunks(127) {
            d.push(c.len() as u8);
            d.extend_from_slice(c);
        }
        d
    }

    fn bin(forward: BinaryHunk, reverse: Option<BinaryHunk>) -> patch::Binary {
        patch::Binary { forward, reverse }
    }

    #[test]
    fn a_binary_part_is_checked_against_the_file_both_ways() {
        let budget = &mut Budget::mib(1);
        let (made, edited) = (b"AAAA".as_slice(), b"BBBB".as_slice());
        // Forward and reverse deltas, as git writes them when smaller: the
        // forward one fits any file of the length, so the reverse one must
        // give back the file on disk.
        let deltas = bin(
            BinaryHunk::Delta(insert_delta(4, b"NEW!")),
            Some(BinaryHunk::Delta(insert_delta(4, made))),
        );
        let id = patch::git_blob_id(made).unwrap();
        let id = Some(id.as_str());
        assert_eq!(
            binary_result(made, true, &deltas, id, budget).unwrap(),
            b"NEW!"
        );
        let e = binary_result(edited, true, &deltas, id, budget).unwrap_err();
        assert!(e.contains("differs"), "{e}");
        // A forward literal with a reverse delta, likewise.
        let lit = bin(
            BinaryHunk::Literal(b"NEW!".to_vec()),
            Some(BinaryHunk::Delta(insert_delta(4, made))),
        );
        assert!(binary_result(made, true, &lit, id, budget).is_ok());
        assert!(binary_result(edited, true, &lit, id, budget).is_err());
        // With no reverse part an existing file cannot be checked: kept.
        for forward in [
            BinaryHunk::Literal(b"NEW!".to_vec()),
            BinaryHunk::Delta(insert_delta(4, b"NEW!")),
        ] {
            let e = binary_result(made, true, &bin(forward, None), id, budget).unwrap_err();
            assert!(e.contains("no reverse block"), "{e}");
        }
        // A new file has nothing to check.
        let new = bin(BinaryHunk::Literal(b"NEW!".to_vec()), None);
        assert_eq!(
            binary_result(b"", false, &new, None, budget).unwrap(),
            b"NEW!"
        );
        // Deltas that copy the file and add to it pass both ways over a
        // file edited inside the copied range; the block's blob id does not.
        let copy_add = |len: usize, add: &[u8]| {
            let mut d = insert_delta(len, b"");
            d.truncate(2);
            d[1] = (len + add.len()) as u8;
            d.extend([0x90, len as u8]);
            d.push(add.len() as u8);
            d.extend_from_slice(add);
            d
        };
        let copy_back = |len: usize, from: usize| {
            let mut d = vec![from as u8, len as u8];
            d.extend([0x90, len as u8]);
            d
        };
        let grows = bin(
            BinaryHunk::Delta(copy_add(4, b"++")),
            Some(BinaryHunk::Delta(copy_back(4, 6))),
        );
        assert_eq!(
            binary_result(made, true, &grows, id, budget).unwrap(),
            b"AAAA++"
        );
        let e = binary_result(edited, true, &grows, id, budget).unwrap_err();
        assert!(e.contains("differs"), "{e}");
        let e = binary_result(edited, true, &grows, None, budget).unwrap_err();
        assert!(e.contains("no full `index` line"), "{e}");
        // A reverse literal is compared as it is.
        let both = bin(
            BinaryHunk::Literal(b"NEW!".to_vec()),
            Some(BinaryHunk::Literal(made.to_vec())),
        );
        assert!(binary_result(made, true, &both, None, budget).is_ok());
        assert!(binary_result(edited, true, &both, None, budget).is_err());
    }

    #[test]
    fn a_path_may_be_freed_by_one_block_and_made_by_another() {
        // git's type change: the file deleted, the link added.
        let swap = [block(Some("x"), None, 1), block(None, Some("x"), 5)];
        assert_eq!(
            refuse_repeated_paths(&swap, false).unwrap(),
            BTreeSet::from(["x".to_string()])
        );
        // A name a rename leaves and a new file takes, in either order.
        let reuse = [block(None, Some("a"), 1), block(Some("a"), Some("b"), 5)];
        refuse_repeated_paths(&reuse, false).unwrap();
        // A change and an addition of one path, or three blocks: refused.
        let both = [block(Some("x"), Some("x"), 1), block(None, Some("x"), 5)];
        let e = refuse_repeated_paths(&both, false).unwrap_err().to_string();
        assert!(
            e.contains("x is in 2 file blocks") && e.contains("lines 1 and 5"),
            "{e}"
        );
        let three = [
            block(Some("x"), None, 1),
            block(None, Some("x"), 5),
            block(Some("x"), Some("y"), 9),
        ];
        let e = refuse_repeated_paths(&three, false)
            .unwrap_err()
            .to_string();
        assert!(e.contains("x is in 3 file blocks"), "{e}");
        // Two additions of one path are not a pair either.
        let twice = [block(None, Some("x"), 1), block(None, Some("x"), 5)];
        refuse_repeated_paths(&twice, false).unwrap_err();
    }

    #[test]
    fn paths_that_are_one_file_where_case_is_ignored_are_refused() {
        let two = [
            block(Some("a.txt"), Some("a.txt"), 1),
            block(Some("A.txt"), Some("A.txt"), 9),
        ];
        let e = refuse_repeated_paths(&two, true).unwrap_err().to_string();
        assert!(
            e.contains("a.txt and A.txt") && e.contains("lines 1 and 9"),
            "{e}"
        );
        // Where case counts, both apply.
        refuse_repeated_paths(&two, false).unwrap();
        let rename = [block(Some("a.txt"), Some("A.txt"), 3)];
        let e = refuse_repeated_paths(&rename, true)
            .unwrap_err()
            .to_string();
        assert!(e.contains("renames a.txt to A.txt"), "{e}");
        refuse_repeated_paths(&rename, false).unwrap();

        let have: BTreeMap<String, Want> = [(
            "d/a.txt".to_string(),
            Want::Text {
                text: String::new(),
                kind: FileKind::Regular,
            },
        )]
        .into();
        for p in [
            block(None, Some("D/A.txt"), 1),
            block(Some("x"), Some("d/A.TXT"), 1),
            block(Some("D/a.txt"), Some("D/a.txt"), 1),
        ] {
            let found = case_twins(std::slice::from_ref(&p), &have);
            assert_eq!(found.len(), 1, "{p:?}: {found:?}");
            assert!(found[0].contains("d/a.txt"), "{found:?}");
        }
        assert!(case_twins(&[block(Some("d/a.txt"), Some("d/a.txt"), 1)], &have).is_empty());
    }
}
