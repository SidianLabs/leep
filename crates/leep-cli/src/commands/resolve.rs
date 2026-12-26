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
use crate::state::{ConflictSide, RACY_MTIME_NS};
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
        return Err(CliError::user("no conflicted file matches"));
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
        let words = super::checkout::deleted_words(Some(sides), p).unwrap_or_default();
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
            None => unknown.push(p.as_str()),
        }
    }
    if !unknown.is_empty() {
        return Err(CliError::user(format!(
            "no record of the two sides of {} (the conflict was recorded by an older leep); \
             edit the file and run `leep resolve PATH` without {flag}",
            unknown.join(", ")
        )));
    }
    // Fetch everything first, so a failed download writes nothing.
    let mut data = Vec::with_capacity(chosen.len());
    for (_, side) in &chosen {
        data.push(match &side.file {
            Some(f) => Some(ctx.cache.fetch(&ctx.client, &f.content)?),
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

/// `--into TARGET`: merge the change of `path`, a file one side deleted or
/// moved and the other changed, into `target`, where it went, and remove
/// `path` (ADR 0147). Everything is checked and read before the first
/// write, and a copy of what goes is kept first (ADR 0146).
fn into(ctx: &mut Ctx, path: &str, target: &str, discard_unkept: bool) -> Result<i32> {
    let (arg, where_) = super::checkout::path_arg(path);
    let sides = ctx.wc.state.sides.get(path).cloned();
    let Some((sides, d)) = sides.and_then(|s| s.deleted.clone().map(|d| (s, d))) else {
        return Err(CliError::user(format!(
            "{} is not a conflict where one side deleted or moved the file and the other \
             changed it; --into is only for those",
            crate::fmt::one_line(path)
        ))
        .with_hint(format!(
            "edit the file and run `leep resolve {arg}`, or take a side with `--ours` or \
             `--theirs`{where_}"
        )));
    };
    let Some(base) = d.base.clone() else {
        return Err(CliError::user(format!(
            "the conflict at {} was recorded by an older leep, without the file both sides \
             started from, so --into cannot merge it",
            crate::fmt::one_line(path)
        ))
        .with_hint(format!(
            "write the change into the target by hand, delete {}, and run `leep resolve {arg}`; \
             or take a side with `--ours` or `--theirs`{where_}",
            crate::fmt::one_line(path)
        )));
    };
    let (changed, changed_is_ours) = match (&sides.ours.file, &sides.theirs.file) {
        (Some(f), None) => (f.clone(), true),
        (None, Some(f)) => (f.clone(), false),
        _ => {
            return Err(CliError::user(format!(
                "{}: neither side is the delete",
                crate::fmt::one_line(path)
            )))
        }
    };
    let changed_label = if changed_is_ours {
        &sides.ours.label
    } else {
        &sides.theirs.label
    };
    // TARGET: another file, in scope, on disk, not itself a conflict.
    let same = target == path
        || (crate::status::folds_case(&ctx.wc.root)
            && target.to_lowercase() == path.to_lowercase());
    if same {
        return Err(CliError::user(format!(
            "{} is the conflicted file itself{}; name the file it was moved to",
            crate::fmt::one_line(target),
            if target == path {
                ""
            } else {
                " on this disk, which ignores case in names"
            }
        )));
    }
    if !ctx.wc.in_scope(target) {
        return Err(CliError::user(format!(
            "{} is outside this working copy's sparse prefixes",
            crate::fmt::one_line(target)
        )));
    }
    if ctx
        .wc
        .state
        .conflicts
        .iter()
        .chain(&ctx.wc.state.unresolved)
        .any(|p| p == target)
    {
        return Err(CliError::user(format!(
            "{} is itself conflicted; resolve it first",
            crate::fmt::one_line(target)
        )));
    }
    let not_a_file = || {
        CliError::user(format!(
            "{} is not a file in the working copy; --into merges into an existing file",
            crate::fmt::one_line(target)
        ))
    };
    let t_abs = ctx.wc.abs_for_read(target).ok_or_else(not_a_file)?;
    let t_md = match fs::symlink_metadata(&t_abs) {
        Ok(md) if md.is_file() || md.file_type().is_symlink() => md,
        _ => return Err(not_a_file()),
    };
    let t_state = crate::status::scan_file(&t_abs, &t_md, None)?;
    let t_bytes = crate::status::read_content(&t_abs, &t_md)?;
    // PATH as it is on disk, if anything is there: the changed version, or
    // an edit of it since the stop.
    let p_abs = ctx.wc.abs_for_read(path);
    let p_disk = match p_abs.as_ref().map(|a| (a, fs::symlink_metadata(a))) {
        Some((a, Ok(md))) if md.is_file() || md.file_type().is_symlink() => Some((
            crate::status::scan_file(a, &md, None)?,
            crate::status::read_content(a, &md)?,
        )),
        Some((_, Ok(_))) => {
            return Err(CliError::user(format!(
                "{} is not a file now; put the change into the target by hand",
                crate::fmt::one_line(path)
            )))
        }
        _ => None,
    };
    let (c_hash, c_kind, c_bytes) = match &p_disk {
        Some((st, b)) => (st.content, st.kind, b.clone()),
        None => (
            changed.content,
            changed.kind,
            ctx.cache.fetch(&ctx.client, &changed.content)?,
        ),
    };
    let symlinks =
        t_state.kind == leep_core::FileKind::Symlink || c_kind == leep_core::FileKind::Symlink;
    let (merged, write): (Merged, Option<(Vec<u8>, leep_core::FileKind)>) =
        if t_state.content == base.content {
            (Merged::Taken, Some((c_bytes.clone(), c_kind)))
        } else if c_hash == base.content {
            (Merged::Clean, None)
        } else {
            let b_bytes = ctx.cache.fetch(&ctx.client, &base.content)?;
            let texts = (
                std::str::from_utf8(&b_bytes),
                std::str::from_utf8(&t_bytes),
                std::str::from_utf8(&c_bytes),
            );
            let (Ok(b), Ok(t), Ok(c), false) = (texts.0, texts.1, texts.2, symlinks) else {
                return Err(CliError::user(format!(
                    "{} or {} is not text, so the change cannot be merged line by line; \
                     nothing was written",
                    crate::fmt::one_line(path),
                    crate::fmt::one_line(target)
                ))
                .with_hint(format!(
                    "write what you want at {} by hand, delete {}, and run `leep resolve \
                     {arg}`; or take a side with `--ours` or `--theirs`{where_}",
                    crate::fmt::one_line(target),
                    crate::fmt::one_line(path)
                )));
            };
            // The markers' sides as the conflict named them: TARGET stands
            // for the side that moved the file.
            let (ours, theirs) = if changed_is_ours { (c, t) } else { (t, c) };
            let labels = crate::markers::Labels::new(&sides.ours.label, &sides.theirs.label);
            match leep_core::text_merge::merge(
                b,
                ours,
                theirs,
                leep_core::text_merge::DEFAULT_MARKER_LEN,
            ) {
                Ok(m) => (Merged::Clean, Some((m.into_bytes(), t_state.kind))),
                Err(marked) => (
                    Merged::Markers,
                    Some((
                        crate::markers::relabel(&marked, &labels).into_bytes(),
                        t_state.kind,
                    )),
                ),
            }
        };
    // A conflict at TARGET can take a side whole when both versions can be
    // fetched again: TARGET's when it is a committed version.
    let target_sides = if merged == Merged::Markers {
        let t_file = crate::state::SideFile {
            content: t_state.content,
            kind: t_state.kind,
            size: t_bytes.len() as u64,
        };
        let c_file = crate::state::SideFile {
            content: c_hash,
            kind: c_kind,
            size: c_bytes.len() as u64,
        };
        let fetchable = |h: &leep_core::Hash| ctx.cache.fetch(&ctx.client, h).is_ok();
        (fetchable(&t_file.content) && fetchable(&c_file.content)).then(|| {
            let (o, t) = if changed_is_ours {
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
                    file: Some(t),
                },
                deleted: None,
            }
        })
    } else {
        None
    };
    // A copy of what goes, before the first write (ADR 0146).
    let mut throws: Vec<(&str, crate::saved::Did)> = Vec::new();
    if write.is_some() {
        throws.push((target, crate::saved::Did::Overwrote));
    }
    if p_disk.is_some() {
        throws.push((path, crate::saved::Did::Deleted));
    }
    let kept = super::restore::keep_for(
        ctx,
        "resolve",
        throws.clone(),
        super::restore::KeepFirst::Yes { discard_unkept },
    )?;
    let mut thrown: Vec<String> = Vec::new();
    let wrote = (|| -> Result<()> {
        if let Some((bytes, kind)) = &write {
            let abs = ctx.wc.abs_for_write(target)?;
            crate::materialize::test_hook::before_write(target);
            kept.check(&ctx.wc.root, target)?;
            write_file(
                &crate::materialize::tmp_dir(&ctx.wc.root),
                &abs,
                bytes,
                *kind,
            )?;
            thrown.push(target.to_string());
        }
        if p_disk.is_some() {
            let abs = ctx.wc.abs_for_write(path)?;
            crate::materialize::test_hook::before_write(path);
            kept.check(&ctx.wc.root, path)?;
            match fs::remove_file(&abs) {
                Ok(()) => {}
                Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
                Err(e) => return Err(e.into()),
            }
            thrown.push(path.to_string());
        }
        for p in [target, path] {
            if let Some(f) = ctx.wc.state.files.get_mut(p) {
                f.mtime_ns = RACY_MTIME_NS;
            }
        }
        Ok(())
    })();
    if let Err(e) = wrote {
        return Err(e.with_discarded(thrown));
    }
    let state = &mut ctx.wc.state;
    state.conflicts.retain(|p| p != path);
    state.unresolved.retain(|p| p != path);
    state.sides.remove(path);
    if merged == Merged::Markers {
        state.conflicts.push(target.to_string());
        match target_sides {
            Some(s) => {
                state.sides.insert(target.to_string(), s);
            }
            None => {
                state.sides.remove(target);
            }
        }
    }
    naming_discarded(ctx.wc.save_state(), &thrown)?;
    if ctx.json {
        let mut out = serde_json::json!({
            "resolved": [path], "into": target, "merged": merged.name(),
            "removed": p_disk.is_some(),
        });
        if kept.entry.is_some() || !kept.not_kept.is_empty() {
            out["saved"] = kept.json();
        }
        return print_json(&out).map(|()| 0);
    }
    let (p, t) = (crate::fmt::one_line(path), crate::fmt::one_line(target));
    match merged {
        Merged::Taken => outln!(
            "resolved {p}: {changed_label}'s change written to {t}, which held the file both \
             sides started from"
        ),
        Merged::Clean if write.is_none() => {
            outln!("resolved {p}: {t} already holds what {changed_label} has; nothing to merge")
        }
        Merged::Clean => outln!("resolved {p}: {changed_label}'s change merged into {t}"),
        Merged::Markers => {
            let (targ, twhere) = super::checkout::path_arg(target);
            outln!(
                "resolved {p}: {changed_label}'s change merged into {t} with conflict markers; \
                 edit {t}, then `leep resolve {targ}`{twhere}"
            )
        }
    }
    if p_disk.is_some() {
        outln!("removed {p}");
    }
    if let Some(line) = kept.line() {
        outln!("{line}");
    }
    Ok(0)
}
