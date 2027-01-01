//! `leep resolve`: say that a conflicted file is settled.
//!
//! Needed for conflicts without a text merge, where the local version was
//! kept and there are no markers to delete. Marker files are checked first, so
//! a stray `<<<<<<<` is not committed by accident.
//!
//! `--ours` and `--theirs` settle a file by taking one side whole: the
//! `<<<<<<<` side of its markers or the `>>>>>>>` side (which is which
//! depends on the command; see `docs/CLI.md`), as the conflict recorded it.

use std::fs;

use clap::Args;

use super::restore::{repo_spec, within};
use super::{print_json, Ctx};
use crate::error::{naming_discarded, CliError, Result};
use crate::fmt::plural;
use crate::materialize::write_file;
use crate::state::{ConflictSide, State, RACY_MTIME_NS};
use crate::status::still_conflicted;
use leep_core::outln;

#[derive(Args, Debug)]
#[command(group(clap::ArgGroup::new("side").args(["ours", "theirs", "into"])))]
pub struct ResolveArgs {
    /// Conflicted files or directories (relative to the current directory).
    #[arg(required = true)]
    pub paths: Vec<String>,
    /// Mark files resolved even if conflict markers are still in them.
    #[arg(long, conflicts_with_all = ["ours", "theirs", "into"])]
    pub force: bool,
    /// Take the whole file from the `<<<<<<<` side of the conflict (after
    /// `land` or `sync`, the target ref's landed version; after `merge`,
    /// `cherry-pick` or `revert`, yours; after `stash apply`, the working
    /// copy's), replacing what is on disk, and mark it resolved.
    #[arg(long, conflicts_with = "theirs")]
    pub ours: bool,
    /// Take the whole file from the `>>>>>>>` side (after `land` or `sync`,
    /// yours; after `merge`, the revision being merged; after `cherry-pick`
    /// or `revert`, the picked or reverted change; after `stash apply`, the
    /// stash), replacing what is on disk, and mark it resolved.
    #[arg(long)]
    pub theirs: bool,
    /// For a file one side moved or deleted and the other changed: merge the
    /// change into TARGET, where the file went, and remove PATH (one PATH).
    /// TARGET as it is on disk is merged with the file both sides started
    /// from and the changed version; a conflict leaves markers in TARGET.
    #[arg(long, value_name = "TARGET")]
    pub into: Option<String>,
    /// With `--ours`, `--theirs` or `--into`: discard files too large to
    /// keep a copy of (over 64 MiB) without one; without it they stop the
    /// resolve (ADR 0146).
    #[arg(long, requires = "side")]
    pub discard_unkept: bool,
}

pub fn run(ctx: &mut Ctx, args: &ResolveArgs) -> Result<i32> {
    // A write cut off part way leaves a mix: putting files back or taking
    // a side there could remove what is the user's (an ignored file at a
    // path the operation created); its `--abort` or a checkout settles it.
    ctx.refuse_overlaying()?;
    let specs: Vec<String> = args
        .paths
        .iter()
        .map(|p| repo_spec(ctx, p))
        .collect::<Result<_>>()?;
    let state = &ctx.wc.state;
    let picked: Vec<String> = state
        .conflicts
        .iter()
        .chain(&state.unresolved)
        .filter(|p| specs.iter().any(|s| within(p, s)))
        .cloned()
        .collect::<std::collections::BTreeSet<_>>()
        .into_iter()
        .collect();
    if picked.is_empty() {
        return Err(already_resolved(state, &specs)
            .unwrap_or_else(|| CliError::user("no conflicted file matches")));
    }
    if let Some(target) = &args.into {
        let [path] = picked.as_slice() else {
            return Err(CliError::user(format!(
                "--into takes one conflicted file, and {} match",
                picked.len()
            )));
        };
        let target = repo_spec(ctx, target)?;
        return into(ctx, path, &target, args.discard_unkept);
    }
    if args.ours || args.theirs {
        return take_side(ctx, &picked, args.ours, args.discard_unkept);
    }
    refuse_dropped_changes(ctx, &picked)?;
    if !args.force {
        let marked: Vec<&String> = picked
            .iter()
            .filter(|p| still_conflicted(&ctx.wc, p))
            .collect();
        if !marked.is_empty() {
            return Err(CliError::conflict(format!(
                "conflict markers remain in {}; remove them, or use --force",
                marked
                    .iter()
                    .map(|p| p.as_str())
                    .collect::<Vec<_>>()
                    .join(", ")
            )));
        }
    }
    ctx.wc.state.conflicts.retain(|p| !picked.contains(p));
    ctx.wc.state.unresolved.retain(|p| !picked.contains(p));
    note_resolved(&mut ctx.wc.state, &picked);
    ctx.wc.save_state()?;
    if ctx.json {
        return print_json(&serde_json::json!({ "resolved": picked })).map(|()| 0);
    }
    for p in &picked {
        outln!("resolved {}", crate::fmt::one_line(p));
    }
    outln!("Marked {} resolved", plural(picked.len(), "file"));
    Ok(0)
}

/// Remember `paths` as settled in the merge or pick in progress, for
/// [`already_resolved`].
fn note_resolved(state: &mut State, paths: &[String]) {
    let list = match (&mut state.merge_in_progress, &mut state.pick_in_progress) {
        (Some(m), _) => &mut m.resolved,
        (None, Some(p)) => &mut p.resolved,
        (None, None) => return,
    };
    for p in paths {
        if !list.contains(p) {
            list.push(p.clone());
        }
    }
}

/// The answer to a resolve that matches no conflicted file but files this
/// merge or pick already settled, as a run again after one cut off leaves
/// them: nothing to do (exit 6), and what finishes it. `None` when none
/// matches, so a path never in conflict keeps its refusal.
fn already_resolved(state: &State, specs: &[String]) -> Option<CliError> {
    let (what, done) = match (&state.merge_in_progress, &state.pick_in_progress) {
        (Some(m), _) => ("merge", &m.resolved),
        (None, Some(p)) if p.revert => ("revert", &p.resolved),
        (None, Some(p)) => ("cherry-pick", &p.resolved),
        (None, None) => return None,
    };
    let hit: Vec<String> = done
        .iter()
        .filter(|p| specs.iter().any(|s| within(p, s)))
        .map(|p| crate::fmt::one_line(p))
        .collect();
    if hit.is_empty() {
        return None;
    }
    let left = state.conflicts.len() + state.unresolved.len();
    let next = if left == 0 {
        format!("`leep commit` finishes the {what}")
    } else {
        format!(
            "{} {} still conflicted (`leep status` lists {them}); resolve {them}, then \
             `leep commit` finishes the {what}",
            plural(left, "file"),
            if left == 1 { "is" } else { "are" },
            them = if left == 1 { "it" } else { "them" },
        )
    };
    let are = if hit.len() == 1 { "is" } else { "are" };
    Some(
        CliError::nothing_to_do(format!(
            "{} {are} already resolved in this {what}",
            hit.join(", ")
        ))
        .with_hint(next),
    )
}

/// Refuse a plain resolve while a path whose conflict deletes against a
/// change still holds what the operation left there (ADR 0147): taking it
/// would drop one side's change without anyone choosing that. Written
/// content, or a delete or a file brought back since, is the person's
/// choice and goes through. Nothing of `picked` is marked when one path is
/// refused.
fn refuse_dropped_changes(ctx: &Ctx, picked: &[String]) -> Result<()> {
    let mut lines = Vec::new();
    for p in picked {
        let Some(sides) = ctx.wc.state.sides.get(p) else {
            continue;
        };
        let Some(d) = &sides.deleted else {
            continue;
        };
        if !left_as_merged(ctx, p, sides, d) {
            continue;
        }
        let (gone, changed) = if sides.ours.file.is_none() {
            ("--ours", "--theirs")
        } else {
            ("--theirs", "--ours")
        };
        let (arg, where_) = super::checkout::path_arg(p);
        let can_into = super::checkout::into_works(
            &ctx.wc,
            Some(sides),
            &[&ctx.wc.state.conflicts, &ctx.wc.state.unresolved],
        );
        let words = super::checkout::deleted_words(Some(sides), p, can_into).unwrap_or_default();
        lines.push(format!(
            "  {}: {words}; `leep resolve {changed} {arg}` writes the changed version here, \
             `leep resolve {gone} {arg}` keeps it deleted{where_}",
            crate::fmt::one_line(p)
        ));
    }
    if lines.is_empty() {
        return Ok(());
    }
    let others = picked.len() - lines.len();
    let not_others = match others {
        0 => String::new(),
        1 => ", nor the other file named".to_string(),
        n => format!(", nor the {n} other files named"),
    };
    Err(CliError::conflict(format!(
        "{} still {} what the operation left after one side deleted it and the other \
         changed it, so a plain resolve would drop a change without a choice:\n{}\n\
         nothing was marked resolved{not_others}",
        plural(lines.len(), "file"),
        if lines.len() == 1 { "holds" } else { "hold" },
        lines.join("\n")
    ))
    .with_hint(
        "put each change where it belongs (`leep resolve --into TARGET PATH` merges it into \
         the file it was moved to), then take a side with `--ours` or `--theirs` as shown; or \
         write what you want at the path (or delete it) and run `leep resolve PATH`. `--force` \
         does not get past this: it is about markers",
    ))
}

/// Whether `path` still holds the side the operation kept: no file where
/// that side is the delete, or that side's content (compared by content
/// alone, so a lost executable bit on Windows does not count as a change).
fn left_as_merged(
    ctx: &Ctx,
    path: &str,
    sides: &crate::state::ConflictSides,
    d: &crate::state::DeletedConflict,
) -> bool {
    let kept = match d.kept {
        crate::state::MarkerSide::Ours => &sides.ours,
        crate::state::MarkerSide::Theirs => &sides.theirs,
    };
    let Some(abs) = ctx.wc.abs_for_read(path) else {
        return false;
    };
    match (fs::symlink_metadata(&abs), &kept.file) {
        (Err(e), None) => e.kind() == std::io::ErrorKind::NotFound,
        (Ok(md), Some(f)) if !md.is_dir() => crate::status::read_content(&abs, &md)
            .is_ok_and(|b| leep_core::Hash::of_blob(&b) == f.content),
        _ => false,
    }
}

/// `--ours` / `--theirs`: write the chosen side of each of `picked` and mark
/// it resolved. Every path's side is checked before any file is written.
fn take_side(ctx: &mut Ctx, picked: &[String], ours: bool, discard_unkept: bool) -> Result<i32> {
    let flag = if ours { "--ours" } else { "--theirs" };
    let mut chosen: Vec<(&String, ConflictSide)> = Vec::new();
    let mut unknown = Vec::new();
    for p in picked {
        match ctx.wc.state.sides.get(p) {
            Some(s) => chosen.push((
                p,
                if ours {
                    s.ours.clone()
                } else {
                    s.theirs.clone()
                },
            )),
            None => unknown.push(crate::fmt::one_line(p)),
        }
    }
    if !unknown.is_empty() {
        return Err(CliError::user(format!(
            "no record of the two sides of {}: the conflict was recorded by an older leep, or \
             by `resolve --into` when a side was never uploaded or the server could not be \
             asked; edit the file and run `leep resolve PATH` without {flag}",
            unknown.join(", ")
        )));
    }
    // Fetch everything first, so a failed download writes nothing.
    let mut data = Vec::with_capacity(chosen.len());
    for (p, side) in &chosen {
        data.push(match &side.file {
            Some(f) => Some(crate::materialize::fetch_file(ctx, p, &f.content)?),
            None => None,
        });
    }
    // What is on disk now and not the side taken goes: the markers, and
    // whatever was edited there since. Looked at before any write.
    let mut discarded = Vec::new();
    for (path, side) in &chosen {
        let Some(abs) = ctx.wc.abs_for_read(path) else {
            continue;
        };
        let differs = match fs::symlink_metadata(&abs) {
            // Never read a FIFO or a device: the read could block.
            Ok(md) if !(md.is_file() || md.file_type().is_symlink()) => true,
            // The kind too, as checkout compares it: an executable bit or a
            // link the side does not have is lost as well.
            Ok(md) => match &side.file {
                Some(f) => crate::status::scan_file(&abs, &md, None).map_or(true, |s| {
                    s.content != f.content || !crate::materialize::same_kind(s.kind, f.kind)
                }),
                None => true,
            },
            Err(_) => false,
        };
        if differs {
            discarded.push((*path).clone());
        }
    }
    // A copy of what goes, before the first write (ADR 0146).
    let throws: Vec<(&str, crate::saved::Did)> = chosen
        .iter()
        .filter(|(p, _)| discarded.contains(*p))
        .map(|(p, side)| {
            let did = match side.file {
                Some(_) => crate::saved::Did::Overwrote,
                None => crate::saved::Did::Deleted,
            };
            (p.as_str(), did)
        })
        .collect();
    let kept = super::restore::keep_for(
        ctx,
        "resolve",
        throws,
        super::restore::KeepFirst::Yes { discard_unkept },
    )?;
    // On a failure part way, what was already thrown away is named with
    // the error: the next run cannot see it.
    let mut thrown: Vec<String> = Vec::new();
    let wrote = (|| -> Result<()> {
        for ((path, side), bytes) in chosen.iter().zip(&data) {
            let abs = ctx.wc.abs_for_write(path)?;
            kept.check(&ctx.wc.root, path)?;
            match (&side.file, bytes) {
                (Some(f), Some(b)) => {
                    write_file(&crate::materialize::tmp_dir(&ctx.wc.root), &abs, b, f.kind)?
                }
                _ => match fs::remove_file(&abs) {
                    Ok(()) => {}
                    Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
                    Err(e) => return Err(e.into()),
                },
            }
            if discarded.contains(*path) {
                thrown.push((*path).clone());
            }
            // The file's size and mtime may match what the state recorded:
            // make status hash it again.
            if let Some(f) = ctx.wc.state.files.get_mut(path.as_str()) {
                f.mtime_ns = RACY_MTIME_NS;
            }
        }
        Ok(())
    })();
    if let Err(e) = wrote {
        return Err(e.with_discarded(thrown));
    }
    ctx.wc.state.conflicts.retain(|p| !picked.contains(p));
    ctx.wc.state.unresolved.retain(|p| !picked.contains(p));
    note_resolved(&mut ctx.wc.state, picked);
    naming_discarded(ctx.wc.save_state(), &thrown)?;
    if ctx.json {
        let took: Vec<_> = chosen
            .iter()
            .map(|(p, s)| {
                serde_json::json!({
                    "path": p,
                    "side": if ours { "ours" } else { "theirs" },
                    "label": s.label,
                    "deleted": s.file.is_none(),
                })
            })
            .collect();
        let mut out = serde_json::json!({
            "resolved": picked, "took": took, "discarded": discarded,
        });
        if kept.entry.is_some() || !kept.not_kept.is_empty() {
            out["saved"] = kept.json();
        }
        return print_json(&out).map(|()| 0);
    }
    for line in crate::fmt::discarded_lines(&discarded) {
        outln!("{line}");
    }
    for (p, s) in &chosen {
        if s.file.is_some() {
            outln!("resolved {}: took {}", crate::fmt::one_line(p), s.label);
        } else {
            outln!(
                "resolved {}: took {} (deleted)",
                crate::fmt::one_line(p),
                s.label
            );
        }
    }
    outln!("Marked {} resolved", plural(picked.len(), "file"));
    if let Some(line) = kept.line() {
        outln!("{line}");
    }
    Ok(0)
}

/// How `--into` settled TARGET.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Merged {
    /// TARGET held the base: it now holds the changed file.
    Taken,
    /// The change and TARGET merged without a conflict.
    Clean,
    /// TARGET holds markers and is a conflict of its own.
    Markers,
}

impl Merged {
    fn name(self) -> &'static str {
        match self {
            Merged::Taken => "taken",
            Merged::Clean => "clean",
            Merged::Markers => "markers",
        }
    }
}

/// The name the write hooks see once `--into` has read TARGET and PATH,
/// before it keeps a copy of them.
pub const INTO_READ: &str = "(resolve --into: read)";

/// The kind of the file `--into` writes, merged three ways as following a
/// move merges it: TARGET's kind `t`, the base's `b` and the changed
/// side's `c`. `None` when both changed it, each to another kind.
fn merge_kind(
    t: leep_core::FileKind,
    b: leep_core::FileKind,
    c: leep_core::FileKind,
) -> Option<leep_core::FileKind> {
    use crate::materialize::same_kind;
    if same_kind(t, b) {
        Some(c)
    } else if same_kind(c, b) || same_kind(t, c) {
        Some(t)
    } else {
        None
    }
}

/// A file as `--into` read it: its kind and bytes.
struct Read {
    kind: leep_core::FileKind,
    bytes: Vec<u8>,
}

impl Read {
    fn of(abs: &std::path::Path, md: &fs::Metadata) -> Result<Read> {
        Ok(Read {
            kind: crate::status::scan_file(abs, md, None)?.kind,
            bytes: crate::status::read_content(abs, md)?,
        })
    }

    fn hash(&self) -> leep_core::Hash {
        leep_core::Hash::of_blob(&self.bytes)
    }
}

/// Whether `path` holds what `--into` read there (`hash`): the copy kept
/// of it says so, or, where none was kept, the file on disk now.
fn still_as_read(ctx: &Ctx, kept: &crate::saved::Kept, path: &str, hash: leep_core::Hash) -> bool {
    if let Some(f) = kept.files.iter().find(|f| f.path == path) {
        return f.hash == hash;
    }
    ctx.wc
        .abs_for_read(path)
        .and_then(|a| {
            let md = fs::symlink_metadata(&a).ok()?;
            (md.is_file() || md.file_type().is_symlink())
                .then(|| crate::status::read_content(&a, &md).ok())
                .flatten()
        })
        .is_some_and(|b| leep_core::Hash::of_blob(&b) == hash)
}

/// `--into TARGET`: merge the change of `path`, a file one side deleted or
/// moved and the other changed, into `target`, where it went, and remove
/// `path` (ADR 0147). Everything is fetched, read and checked before a
/// copy of what goes is kept (ADR 0146), and what was read is checked
/// against that copy before the first write.
fn into(ctx: &mut Ctx, path: &str, target: &str, discard_unkept: bool) -> Result<i32> {
    use crate::error::exit;
    let (arg, where_) = super::checkout::path_arg(path);
    let (p, t) = (crate::fmt::one_line(path), crate::fmt::one_line(target));
    let sides = ctx.wc.state.sides.get(path).cloned();
    let Some((sides, d)) = sides.and_then(|s| s.deleted.clone().map(|d| (s, d))) else {
        return Err(CliError::user(format!(
            "{p} is not a conflict where one side deleted or moved the file and the other \
             changed it; --into is only for those"
        ))
        .with_hint(format!(
            "edit the file and run `leep resolve {arg}`, or take a side with `--ours` or \
             `--theirs`{where_}"
        )));
    };
    let Some(base) = d.base.clone() else {
        return Err(CliError::user(format!(
            "the conflict at {p} was recorded by an older leep, without the file both sides \
             started from, so --into cannot merge it"
        ))
        .with_hint(format!(
            "write the change into the target by hand, delete {p}, and run `leep resolve {arg}`; \
             or take a side with `--ours` or `--theirs`{where_}"
        )));
    };
    let (changed, changed_is_ours) = match (&sides.ours.file, &sides.theirs.file) {
        (Some(f), None) => (f.clone(), true),
        (None, Some(f)) => (f.clone(), false),
        _ => return Err(CliError::user(format!("{p}: neither side is the delete"))),
    };
    let (changed_label, gone_flag) = if changed_is_ours {
        (&sides.ours.label, "--theirs")
    } else {
        (&sides.theirs.label, "--ours")
    };
    // "your change", "abc123 (merging)'s change"; "what you have".
    let (whose, who) = match changed_label.as_str() {
        "yours" => ("your".to_string(), "you".to_string()),
        l => (format!("{l}'s"), l.to_string()),
    };
    // The way by hand, for every refusal of the merge itself.
    let by_hand = || {
        format!(
            "write what you want at {t} by hand, delete {p}, and run `leep resolve {gone_flag} \
             {arg}`; or take a side with `--ours` or `--theirs`{where_}"
        )
    };
    // TARGET: another file, in scope, on disk, not itself a conflict.
    let same = target == path
        || (crate::status::folds_case(&ctx.wc.root)
            && target.to_lowercase() == path.to_lowercase());
    if same {
        return Err(CliError::user(format!(
            "{t} is the conflicted file itself{}; name the file it was moved to",
            if target == path {
                ""
            } else {
                " on this disk, which ignores case in names"
            }
        )));
    }
    if !ctx.wc.in_scope(target) {
        return Err(CliError::user(format!(
            "{t} is outside this working copy's sparse prefixes"
        )));
    }
    if ctx
        .wc
        .state
        .conflicts
        .iter()
        .chain(&ctx.wc.state.unresolved)
        .any(|c| c == target)
    {
        return Err(CliError::user(format!(
            "{t} is itself conflicted; resolve it first"
        )));
    }
    if crate::status::ignores_untracked(&ctx.wc.root, &ctx.wc.state.files, target)? {
        return Err(CliError::user(format!(
            "{t} is not tracked and the ignore rules keep it out, so it is not the working \
             copy's file to merge into; nothing was written"
        ))
        .with_hint(by_hand()));
    }
    let not_a_file = || {
        CliError::user(format!(
            "{t} is not a file in the working copy; --into merges into an existing file"
        ))
    };
    let t_abs = ctx.wc.abs_for_read(target).ok_or_else(not_a_file)?;
    // Where the writes go, checked before anything is kept.
    ctx.wc.abs_for_write(target)?;
    // Fetched first: a failed download stops before anything is read.
    let b_bytes = crate::materialize::fetch_file(ctx, path, &base.content)?;
    let changed_bytes = crate::materialize::fetch_file(ctx, path, &changed.content)?;
    let t_read = match fs::symlink_metadata(&t_abs) {
        Ok(md) if md.is_file() || md.file_type().is_symlink() => Read::of(&t_abs, &md)?,
        _ => return Err(not_a_file()),
    };
    // PATH as it is on disk, if anything is there: the changed version, or
    // an edit of it since the stop.
    let p_read = match ctx.wc.abs_for_read(path) {
        None => None,
        Some(a) => match fs::symlink_metadata(&a) {
            Ok(md) if md.is_file() || md.file_type().is_symlink() => Some(Read::of(&a, &md)?),
            Ok(_) => {
                return Err(
                    CliError::user(format!("{p} is not a file now; nothing was written"))
                        .with_hint(by_hand()),
                )
            }
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => None,
            Err(e) => {
                return Err(CliError::user(format!(
                    "cannot look at {p} ({e}), so what it holds is not known; nothing was \
                     written"
                ))
                .with_hint(format!(
                    "make {p} readable and run the command again; or {}",
                    by_hand()
                )))
            }
        },
    };
    if p_read.is_some() {
        ctx.wc.abs_for_write(path)?;
    }
    crate::materialize::test_hook::before_write(INTO_READ);
    let t_hash = t_read.hash();
    let (c_bytes, c_kind) = match &p_read {
        Some(r) => (r.bytes.clone(), r.kind),
        None => (changed_bytes, changed.kind),
    };
    let c_hash = leep_core::Hash::of_blob(&c_bytes);
    let kind = merge_kind(t_read.kind, base.kind, c_kind).ok_or_else(|| {
        CliError::user(format!(
            "{t} and {p} each changed the file's kind ({:?} and {:?}, from {:?}), so --into \
             cannot choose one; nothing was written",
            t_read.kind, c_kind, base.kind
        ))
        .with_hint(by_hand())
    })?;
    let symlinks =
        t_read.kind == leep_core::FileKind::Symlink || c_kind == leep_core::FileKind::Symlink;
    let (content, markers): (Vec<u8>, bool) = if t_hash == base.content {
        (c_bytes.clone(), false)
    } else if c_hash == base.content {
        (t_read.bytes.clone(), false)
    } else {
        let texts = (
            std::str::from_utf8(&b_bytes),
            std::str::from_utf8(&t_read.bytes),
            std::str::from_utf8(&c_bytes),
        );
        let (Ok(b), Ok(tx), Ok(c), false) = (texts.0, texts.1, texts.2, symlinks) else {
            return Err(CliError::user(format!(
                "{p} or {t} is not text, so the change cannot be merged line by line; nothing \
                 was written"
            ))
            .with_hint(by_hand()));
        };
        // The markers' sides as the conflict named them: TARGET stands
        // for the side that moved the file.
        let (ours, theirs) = if changed_is_ours { (c, tx) } else { (tx, c) };
        use leep_core::text_merge::{merge, merge_cost, DEFAULT_MARKER_LEN, MAX_FILE_STEPS};
        if merge_cost(b, ours, theirs, MAX_FILE_STEPS).is_none() {
            return Err(CliError::user(format!(
                "{p} and {t} differ too much to merge here; nothing was written"
            ))
            .with_hint(by_hand()));
        }
        let labels = crate::markers::Labels::new(&sides.ours.label, &sides.theirs.label);
        match merge(b, ours, theirs, DEFAULT_MARKER_LEN) {
            Ok(m) => (m.into_bytes(), false),
            Err(marked) => (crate::markers::relabel(&marked, &labels).into_bytes(), true),
        }
    };
    let write = (leep_core::Hash::of_blob(&content) != t_hash
        || !crate::materialize::same_kind(t_read.kind, kind))
    .then_some((content, kind));
    let merged = match (&write, markers) {
        (_, true) => Merged::Markers,
        (Some(_), false) if t_hash == base.content => Merged::Taken,
        _ => Merged::Clean,
    };
    // A conflict at TARGET can take a side whole when both versions can be
    // fetched again: TARGET's when it is a committed version.
    let mut sides_unasked: Option<String> = None;
    let target_sides = if merged == Merged::Markers {
        let t_file = crate::state::SideFile {
            content: t_hash,
            kind: t_read.kind,
            size: t_read.bytes.len() as u64,
        };
        let c_file = crate::state::SideFile {
            content: c_hash,
            kind: c_kind,
            size: c_bytes.len() as u64,
        };
        // Whether `--ours`/`--theirs` can have both later: from the cache
        // while it holds them, else from the server, which is asked once and
        // briefly for the rest. A cached working file may never have been
        // uploaded, so the record then rests on the cache alone. The record
        // is optional, so a server that cannot be asked leaves it out and
        // says why; nothing else waits on it.
        let mut ask: Vec<leep_core::Hash> = Vec::new();
        for h in [t_file.content, c_file.content] {
            if !ctx.cache.has(&h) && !ask.contains(&h) {
                ask.push(h);
            }
        }
        let fetchable = ask.is_empty()
            || match ctx.client.missing_blobs_once(ask, SIDES_ASK_LIMIT) {
                Ok(missing) => missing.is_empty(),
                Err(e) => {
                    sides_unasked = Some(e.to_string());
                    false
                }
            };
        fetchable.then(|| {
            let (o, th) = if changed_is_ours {
                (c_file, t_file)
            } else {
                (t_file, c_file)
            };
            crate::state::ConflictSides {
                ours: ConflictSide {
                    label: sides.ours.label.clone(),
                    file: Some(o),
                },
                theirs: ConflictSide {
                    label: sides.theirs.label.clone(),
                    file: Some(th),
                },
                deleted: None,
            }
        })
    } else {
        None
    };
    // A copy of what goes, before the first write (ADR 0146), then a look
    // that what was kept, or is there where nothing was, is what was read.
    let mut throws: Vec<(&str, crate::saved::Did, leep_core::Hash)> = Vec::new();
    if write.is_some() {
        throws.push((target, crate::saved::Did::Overwrote, t_hash));
    }
    if p_read.is_some() {
        throws.push((path, crate::saved::Did::Deleted, c_hash));
    }
    let kept = super::restore::keep_for(
        ctx,
        "resolve",
        throws.iter().map(|(p, did, _)| (*p, *did)).collect(),
        super::restore::KeepFirst::Yes { discard_unkept },
    )?;
    for (at, _, hash) in &throws {
        if !still_as_read(ctx, &kept, at, *hash) {
            return Err(CliError::user(format!(
                "{} changed while leep read it, so the merge is not of what is there now; \
                 nothing was written",
                crate::fmt::one_line(at)
            ))
            .with_hint(match kept.entry {
                Some(n) => format!(
                    "what leep kept of it is entry {n} (`leep saved show {n}`); run the command \
                     again to merge the file as it is now"
                ),
                None => "run the command again to merge the file as it is now".to_string(),
            }));
        }
    }
    for at in [target, path] {
        if let Some(f) = ctx.wc.state.files.get_mut(at) {
            f.mtime_ns = RACY_MTIME_NS;
        }
    }
    // Markers make TARGET a conflict: recorded before they are written, so
    // no stop leaves markers that nothing records.
    let before = (
        ctx.wc.state.conflicts.clone(),
        ctx.wc.state.sides.get(target).cloned(),
    );
    if merged == Merged::Markers {
        let state = &mut ctx.wc.state;
        if !state.conflicts.iter().any(|c| c == target) {
            state.conflicts.push(target.to_string());
        }
        match &target_sides {
            Some(s) => {
                state.sides.insert(target.to_string(), s.clone());
            }
            None => {
                state.sides.remove(target);
            }
        }
        ctx.wc.save_state().map_err(|e| {
            CliError::user(format!(
                "could not record {t} as a conflict ({e}); nothing was written"
            ))
        })?;
    }
    if let Some((bytes, kind)) = &write {
        let wrote = (|| -> Result<()> {
            let abs = ctx.wc.abs_for_write(target)?;
            crate::materialize::test_hook::before_write(target);
            kept.check(&ctx.wc.root, target)?;
            write_file(
                &crate::materialize::tmp_dir(&ctx.wc.root),
                &abs,
                bytes,
                *kind,
            )
        })();
        if let Err(e) = wrote {
            if merged != Merged::Markers {
                return Err(e);
            }
            // Take back the record of markers that were not written.
            let state = &mut ctx.wc.state;
            state.conflicts = before.0;
            match before.1 {
                Some(s) => {
                    state.sides.insert(target.to_string(), s);
                }
                None => {
                    state.sides.remove(target);
                }
            }
            return match ctx.wc.save_state() {
                Ok(()) => Err(e),
                Err(s) => Err(CliError::user(format!(
                    "{e}; {t} was recorded as a conflict and then not written, and taking that \
                     record back failed too ({s})"
                ))
                .with_hint(format!(
                    "run `leep resolve {}` to clear it, then run this command again",
                    super::checkout::path_arg(target).0
                ))),
            };
        }
    }
    let mut thrown: Vec<String> = Vec::new();
    if write.is_some() {
        thrown.push(target.to_string());
    }
    if p_read.is_some() {
        let removed = (|| -> Result<()> {
            let abs = ctx.wc.abs_for_write(path)?;
            crate::materialize::test_hook::before_write(path);
            kept.check(&ctx.wc.root, path)?;
            match fs::remove_file(&abs) {
                Ok(()) => Ok(()),
                Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(()),
                Err(e) => Err(e.into()),
            }
        })();
        if let Err(e) = removed {
            let done = match (merged, &write) {
                (_, None) => format!("{t} already held {whose} change"),
                (Merged::Markers, _) => format!(
                    "{t} was written with {whose} change and conflict markers, and \
                     is a conflict of its own"
                ),
                _ => format!("{t} was written with {whose} change"),
            };
            // The state is saved for the racy mtimes; PATH stays a conflict.
            let _ = ctx.wc.save_state();
            return Err(
                CliError::user(format!("{done}, but {p} could not be removed: {e}"))
                    .with_hint(format!(
                        "delete {p}, then run `leep resolve {gone_flag} {arg}`, which keeps it \
                 deleted{where_}"
                    ))
                    .with_discarded(thrown),
            );
        }
        thrown.push(path.to_string());
    }
    let state = &mut ctx.wc.state;
    state.conflicts.retain(|c| c != path);
    state.unresolved.retain(|c| c != path);
    state.sides.remove(path);
    naming_discarded(ctx.wc.save_state(), &thrown)?;
    let code = if merged == Merged::Markers {
        exit::CONFLICT
    } else {
        exit::OK
    };
    if ctx.json {
        let mut out = serde_json::json!({
            "resolved": [path], "into": target, "merged": merged.name(),
            "removed": p_read.is_some(),
        });
        if merged == Merged::Markers {
            out["sides_recorded"] = serde_json::json!(target_sides.is_some());
        }
        if let Some(note) = sides_note(&sides_unasked, target) {
            out["note"] = serde_json::json!(note);
        }
        if kept.entry.is_some() || !kept.not_kept.is_empty() {
            out["saved"] = kept.json();
        }
        super::print_answer(&out, code, &ctx.wc)?;
        return Ok(code);
    }
    match merged {
        Merged::Taken => outln!(
            "resolved {p}: {whose} change written to {t}, which held the file both \
             sides started from"
        ),
        Merged::Clean if write.is_none() => {
            let has = if who == "you" { "have" } else { "has" };
            outln!("resolved {p}: {t} already holds what {who} {has}; nothing to merge")
        }
        Merged::Clean => outln!("resolved {p}: {whose} change merged into {t}"),
        Merged::Markers => {
            let (targ, twhere) = super::checkout::path_arg(target);
            outln!(
                "resolved {p}: {whose} change merged into {t} with conflict markers; \
                 edit {t}, then `leep resolve {targ}`{twhere}"
            )
        }
    }
    if p_read.is_some() {
        outln!("removed {p}");
    }
    if let Some(line) = kept.line() {
        outln!("{line}");
    }
    if let Some(note) = sides_note(&sides_unasked, target) {
        eprintln!("note: {note}");
    }
    Ok(code)
}

/// How long `resolve --into` waits for the server to say whether it holds
/// both versions of a conflicted TARGET.
const SIDES_ASK_LIMIT: std::time::Duration = std::time::Duration::from_secs(3);

/// Why a TARGET left with markers has no record of its two sides, when the
/// server could not be asked (`error`, in the client's words).
fn sides_note(error: &Option<String>, target: &str) -> Option<String> {
    let e = crate::fmt::one_line(error.as_deref()?);
    let (arg, where_) = super::checkout::path_arg(target);
    let target = crate::fmt::one_line(target);
    Some(format!(
        "the server could not be asked whether it holds both versions of {target} ({e}), so \
         their record was left out: `leep resolve --ours|--theirs {arg}` cannot take one whole; \
         edit the markers, then `leep resolve {arg}`{where_}"
    ))
}
