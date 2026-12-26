//! `leep reset`: move the working copy's base. Never touches a server ref.

use std::collections::BTreeMap;
use std::fs;

use clap::Args;
use leep_core::outln;
use leep_core::ChangesetId;

use super::{print_json, Ctx};
use crate::error::{naming_discarded, CliError, Result};
use crate::fmt::{one_line, plural, short};
use crate::materialize::target_files;
use crate::state::FileState;
use crate::status::{status, Change};

#[derive(Args, Debug)]
pub struct ResetArgs {
    /// Revision to move the base to (default: the base's first parent, which
    /// undoes the last commit and keeps its changes). Required with `--hard`.
    pub rev: Option<String>,
    /// Also make the files match REV, discarding uncommitted changes. Needs
    /// a REV: the base to discard only the changes, its parent to undo the
    /// last commit too.
    #[arg(long)]
    pub hard: bool,
    /// With `--hard`: allow it with uncommitted changes, and overwrite
    /// untracked files in the way.
    #[arg(long, requires = "hard")]
    pub force: bool,
}

pub fn run(ctx: &mut Ctx, args: &ResetArgs) -> Result<i32> {
    // A hard reset too: `leep restack --abort` is the way out of a restack.
    ctx.refuse_restacking()?;
    // A hard reset is the way out of an unfinished merge, so only the soft
    // one, which would keep its files, is refused.
    if !args.hard {
        ctx.refuse_in_progress()?;
    }
    let old = ctx
        .wc
        .state
        .base
        .ok_or_else(|| CliError::user("nothing to reset: no commits yet"))?;
    let target = match args.rev.as_deref() {
        Some(r) => ctx.remote().resolve(r)?,
        None => {
            let parent = ctx
                .client
                .get_changeset(&old)?
                .changeset
                .parents
                .first()
                .copied();
            if args.hard {
                let dirty = !status(&ctx.wc)?.is_clean();
                return Err(hard_needs_rev(old, parent, dirty));
            }
            parent.ok_or_else(|| {
                CliError::user(format!(
                    "{} has no parent to reset to; give a REV",
                    short(old)
                ))
            })?
        }
    };
    if !args.hard {
        refuse_outside(ctx, old, target)?;
    }
    // Resolves the content before anything changes: an unknown or broken REV
    // fails here.
    let listing = target_files(ctx, &target)?;
    let before = status(&ctx.wc)?;
    if args.hard && !args.force && !before.is_clean() {
        return Err(CliError::user(
            "working copy has uncommitted changes; --hard would discard them",
        )
        .with_hint(
            "`leep status` lists them; `leep commit -m MSG` records them, `leep stash` sets them \
             aside, or `leep reset --hard --force REV` discards them for good",
        ));
    }

    let mut left = crate::materialize::Stats::default();
    let (discarded, kept) = if args.hard {
        // New files not in REV stay; everything else listed is rewritten.
        let (gone, stay): (Vec<_>, Vec<_>) = before
            .entries
            .iter()
            .partition(|e| e.change != Change::Added || listing.contains_key(&e.path));
        let gone: Vec<String> = gone.into_iter().map(|e| e.path.clone()).collect();
        let mut kept: Vec<String> = stay.into_iter().map(|e| e.path.clone()).collect();
        left = crate::materialize::materialize_from(
            ctx,
            target,
            args.force.then_some("reset --hard"),
            None,
        )
        .map_err(|e| crate::materialize::in_the_way_or_force(e, "leep reset --hard --force REV"))?;
        // Files a checkout cut off part-way wrote go too (it names them).
        kept.retain(|p| fs::symlink_metadata(ctx.wc.abs(p)).is_ok());
        (gone, kept)
    } else {
        // Keep the files; only what they are compared against changes. An
        // impossible mtime on changed entries makes status rehash them.
        let mut files = BTreeMap::new();
        for (p, f) in &listing {
            let state = match ctx.wc.state.files.get(p) {
                Some(o) if o.content == f.content && o.kind == f.kind => o.clone(),
                _ => FileState::unverified(f.content, f.kind, f.size),
            };
            files.insert(p.clone(), state);
        }
        ctx.wc.state.files = files;
        ctx.wc.state.base = Some(target);
        ctx.wc.save_state()?;
        (Vec::new(), Vec::new())
    };

    // The files are written: a failure from here on still names what went.
    let after = naming_discarded(status(&ctx.wc), &discarded)?;
    naming_discarded(
        report(
            ctx,
            old,
            target,
            args.hard.then_some(&left),
            &discarded,
            &kept,
            after.entries.len(),
        ),
        &discarded,
    )?;
    Ok(0)
}

/// A reset that keeps the files compares them with REV from then on. In a
/// sparse copy the paths outside its prefixes are on no disk, so whatever
/// differs there between the old base and REV would never reach the next
/// commit, which a full copy would make of them; that is refused.
fn refuse_outside(ctx: &Ctx, old: ChangesetId, target: ChangesetId) -> Result<()> {
    if ctx.wc.config.prefixes.is_empty() || old == target {
        return Ok(());
    }
    let outside: Vec<String> = ctx
        .client
        .diff(Some(&old), &target, None)?
        .entries
        .iter()
        .map(|e| e.path.to_string())
        .filter(|p| !ctx.wc.in_scope(p))
        .map(|p| one_line(&p))
        .collect();
    if outside.is_empty() {
        return Ok(());
    }
    const SHOWN: usize = 10;
    let mut names = outside
        .iter()
        .take(SHOWN)
        .cloned()
        .collect::<Vec<_>>()
        .join(", ");
    if outside.len() > SHOWN {
        names.push_str(&format!(" and {} more", outside.len() - SHOWN));
    }
    Err(CliError::user(format!(
        "cannot reset from {} to {} keeping the files: they differ outside this sparse \
         checkout ({names}), where no file here holds either side, so the next commit \
         would not record what a full working copy would; nothing was changed",
        short(old),
        short(target)
    ))
    .with_hint(
        "widen this working copy over those paths first (`leep checkout @ --add-prefix \
         PATH`), then reset; to squash a branch, `leep land --squash --ref REF` works on \
         the server",
    ))
}

/// `reset --hard` with no REV: in git that keeps the commit, here the
/// default would also undo it, so the caller says which.
/// Names the commands to run, with `--force` only when the working copy
/// needs it, so each line can be pasted as it is.
fn hard_needs_rev(base: ChangesetId, parent: Option<ChangesetId>, dirty: bool) -> CliError {
    let cmd = if dirty {
        "leep reset --hard --force"
    } else {
        "leep reset --hard"
    };
    let mut msg = format!(
        "reset --hard needs a REV, so that it never drops a commit unasked:\n  \
         {cmd} {}    discard uncommitted changes, keep the last commit",
        short(base)
    );
    if let Some(p) = parent {
        msg.push_str(&format!(
            "\n  {cmd} {}    undo the last commit too",
            short(p)
        ));
    }
    CliError::user(msg)
}

fn report(
    ctx: &Ctx,
    old: ChangesetId,
    new: ChangesetId,
    // With `--hard`, what moving the files did.
    moved: Option<&crate::materialize::Stats>,
    discarded: &[String],
    kept: &[String],
    pending: usize,
) -> Result<()> {
    let hard = moved.is_some();
    if ctx.json {
        let mut out = serde_json::json!({
            "base": new, "previous": old, "hard": hard,
            "discarded": discarded, "kept": kept, "uncommitted": pending,
        });
        if let Some(m) = moved {
            super::checkout::left_fields(&mut out, m);
        }
        return print_json(&out);
    }
    for p in discarded {
        outln!("discarded {}", crate::fmt::one_line(p));
    }
    for p in kept {
        outln!("kept new file {}", crate::fmt::one_line(p));
    }
    if hard {
        outln!(
            "Reset to {} (was {}); discarded {}",
            short(new),
            short(old),
            plural(discarded.len(), "change")
        );
        if let Some(line) = moved.and_then(|m| m.saved_line.as_ref()) {
            outln!("{line}");
        }
    } else {
        outln!(
            "Reset base to {} (was {}); {} kept as uncommitted",
            short(new),
            short(old),
            plural(pending, "change")
        );
    }
    Ok(())
}
