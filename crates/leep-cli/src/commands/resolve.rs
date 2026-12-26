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
#[command(group(clap::ArgGroup::new("side").args(["ours", "theirs"])))]
pub struct ResolveArgs {
    /// Conflicted files or directories (relative to the current directory).
    #[arg(required = true)]
    pub paths: Vec<String>,
    /// Mark files resolved even if conflict markers are still in them.
    #[arg(long, conflicts_with_all = ["ours", "theirs"])]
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
    /// With `--ours` or `--theirs`: discard files too large to keep a copy
    /// of (over 64 MiB) without one; without it they stop the resolve
    /// (ADR 0146).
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
        let words = super::checkout::deleted_words(Some(sides)).unwrap_or_default();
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
        "put each change where it belongs, then take a side with `--ours` or `--theirs` as \
         shown; or write what you want at the path (or delete it) and run `leep resolve PATH`. \
         `--force` does not get past this: it is about markers",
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
