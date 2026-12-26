//! The clean changes of a merge, cherry-pick, revert or land resolution
//! that fall outside a sparse working copy's prefixes (ADR 0145). They are
//! never written to disk, and nothing stored decides them: the commit that
//! ends the operation asks the server again, with the changeset ids the
//! operation recorded when it started, and records what it answers.

use std::collections::BTreeMap;

use leep_core::api::{
    Authorship, Conflict, MergeRequest, MergeResponse, RebaseRequest, RebaseResponse,
};
use leep_core::changeset::EXTRA_REVERT_OF;
use leep_core::{Changeset, ChangesetId, FileChange, RepoPath};

use crate::commands::Ctx;
use crate::error::{CliError, Result};
use crate::fmt::short;
use crate::state::{MergeState, PickState, ResolvingLand};

/// The operation a commit ends, as recorded when it started.
pub enum Open<'a> {
    Merge(&'a MergeState),
    Pick(&'a PickState),
    Land(&'a ResolvingLand),
}

impl Open<'_> {
    fn verb(&self) -> &'static str {
        match self {
            Open::Merge(_) => "merge",
            Open::Pick(p) if p.revert => "revert",
            Open::Pick(_) => "cherry-pick",
            Open::Land(_) => "land",
        }
    }

    /// The way out that leaves the working copy as it was before.
    fn way_out(&self) -> String {
        match self {
            Open::Land(_) => {
                "`leep reset --hard --force` back to the base you landed from, or resolve \
                 in a full working copy"
                    .to_string()
            }
            _ => format!(
                "`leep {} --abort`, then run it again in a working copy that holds the paths",
                self.verb()
            ),
        }
    }
}

/// The clean changes outside the prefixes that the commit ending `op` on
/// `base` records. Empty for a working copy that is not sparse. Refuses
/// when the prefixes changed since the operation started, when a conflict
/// lies outside them, and when the record of a carried change is gone.
pub fn changes(ctx: &Ctx, base: ChangesetId, op: &Open) -> Result<BTreeMap<RepoPath, FileChange>> {
    let record = ctx.wc.state.sparse_open.as_ref();
    // A restack's picks never carry changes outside: its stops refuse them
    // (`Outside::Refuse`), so there is nothing to ask for.
    if record.is_none() && (ctx.wc.config.prefixes.is_empty() || ctx.wc.state.restack.is_some()) {
        return Ok(BTreeMap::new());
    }
    if let Some(r) = record.filter(|r| r.prefixes != ctx.wc.config.prefixes) {
        return Err(CliError::user(format!(
            "the sparse prefixes changed since the {} started (then {}, now {}): a path \
             now inside was never written, and would be committed as deleted; nothing \
             was committed",
            op.verb(),
            r.prefixes.join(", "),
            ctx.wc.config.prefixes.join(", ")
        ))
        .with_hint(format!(
            "put the prefixes back as they were, or {}",
            op.way_out()
        )));
    }
    // A land's ids are fixed, so a record that says nothing lies outside
    // stands; asking again could only refuse a stack holding a merge
    // (`check_land`), which needs no answer here.
    if let (Open::Land(_), Some(r)) = (op, record) {
        if r.outside.is_empty() {
            return Ok(BTreeMap::new());
        }
    }
    let (conflicts, clean) = ask(ctx, base, op)?;
    let outside_conflicts: Vec<String> = conflicts
        .iter()
        .map(|c| c.path.to_string())
        .filter(|p| !ctx.wc.in_scope(p))
        .collect();
    if !outside_conflicts.is_empty() {
        return Err(CliError::user(format!(
            "the {} now conflicts outside this sparse checkout ({}); nothing was committed",
            op.verb(),
            outside_conflicts.join(", ")
        ))
        .with_hint(op.way_out()));
    }
    let outside: BTreeMap<RepoPath, FileChange> = clean
        .into_iter()
        .filter(|(p, _)| !ctx.wc.in_scope(p.as_str()))
        .collect();
    match record {
        None if !outside.is_empty() => {
            // Only an operation that recorded them carries changes outside;
            // without its record the prefixes it started with are unknown.
            return Err(CliError::user(format!(
                "the {} changes paths outside this sparse checkout ({}), and the record of \
                 the prefixes it started with is gone from .leep/state.json; nothing was \
                 committed",
                op.verb(),
                names(&outside)
            ))
            .with_hint(op.way_out()));
        }
        Some(r) if r.outside != crate::overlay::outside_letters(&outside) => {
            eprintln!(
                "note: the server's answer outside this sparse checkout differs from the \
                 one when the {} started; committing what it answers now: {}",
                op.verb(),
                names(&outside)
            );
        }
        _ => {}
    }
    Ok(outside)
}

fn names(outside: &BTreeMap<RepoPath, FileChange>) -> String {
    if outside.is_empty() {
        return "nothing".to_string();
    }
    crate::overlay::outside_letters(outside)
        .into_iter()
        .map(|(p, l)| format!("{l} {}", crate::fmt::one_line(&p)))
        .collect::<Vec<_>>()
        .join(", ")
}

type Answer = (Vec<Conflict>, BTreeMap<RepoPath, FileChange>);

/// The server's answer for `op` on `base` again: the request the operation
/// made, with the ids it recorded.
fn ask(ctx: &Ctx, base: ChangesetId, op: &Open) -> Result<Answer> {
    match op {
        Open::Merge(m) => merge(ctx, base, m.other, &m.message),
        Open::Pick(p) => {
            let change = if p.revert {
                match p.temp {
                    Some(t) => t,
                    None => inverse(ctx, p.from)?,
                }
            } else {
                p.from
            };
            rebase(ctx, base, change)
        }
        Open::Land(r) => land(ctx, base, r),
    }
}

fn merge(ctx: &Ctx, base: ChangesetId, other: ChangesetId, message: &str) -> Result<Answer> {
    let resp = ctx.client.merge(&MergeRequest {
        parents: [base, other],
        message: message.to_string(),
        authorship: Authorship {
            author: "leep".to_string(),
            timestamp: Some(0),
        },
        extra: BTreeMap::new(),
    })?;
    match resp {
        MergeResponse::Conflicts { conflicts, clean } => Ok((conflicts, clean)),
        // Same inputs, so this should not happen; the merge it made says
        // what merged.
        MergeResponse::Merged { id } => Ok((Vec::new(), changes_to(ctx, base, id)?)),
    }
}

fn rebase(ctx: &Ctx, onto: ChangesetId, changeset: ChangesetId) -> Result<Answer> {
    match ctx.client.rebase(&RebaseRequest { changeset, onto })? {
        RebaseResponse::Conflicts { conflicts, clean } => Ok((conflicts, clean)),
        RebaseResponse::Rebased { id } => Ok((Vec::new(), changes_to(ctx, onto, id)?)),
    }
}

/// A land's stack, newest first in `from`, replayed onto `onto`: one
/// changeset is rebased as land rebases it; a longer stack is merged, which
/// gives the same clean changes only when the merge base is the stack's
/// own base, so that is checked first.
fn land(ctx: &Ctx, onto: ChangesetId, r: &ResolvingLand) -> Result<Answer> {
    let Some(tip) = r.from.first() else {
        return Ok((Vec::new(), BTreeMap::new()));
    };
    if r.from.len() == 1 {
        return rebase(ctx, onto, *tip);
    }
    check_land(ctx, onto, r)?;
    merge(ctx, onto, *tip, "land")
}

/// Refuse a land resolution whose stack of several changesets does not
/// start where `onto` and its newest part: a merge of `onto` with it then
/// answers other changes than the land's replay.
pub fn check_land(ctx: &Ctx, onto: ChangesetId, r: &ResolvingLand) -> Result<()> {
    let (Some(tip), Some(oldest)) = (r.from.first(), r.from.last()) else {
        return Ok(());
    };
    if r.from.len() == 1 {
        return Ok(());
    }
    let stack_base = ctx
        .cache
        .changeset(&ctx.client, oldest)?
        .changeset
        .parents
        .first()
        .copied();
    let mb = ctx.client.merge_base_counting(&onto, tip)?;
    let bases = if mb.bases.is_empty() {
        mb.base.into_iter().collect::<Vec<_>>()
    } else {
        mb.bases
    };
    if stack_base.is_none() || bases != stack_base.into_iter().collect::<Vec<_>>() {
        return Err(CliError::user(format!(
            "cannot work out the land's changes outside this sparse checkout: the stack \
             of {} changesets does not start where {} and {} part (a merge or a squash \
             in it); nothing was changed",
            r.from.len(),
            short(onto),
            short(*tip)
        ))
        .with_hint(
            "resolve this land in a full working copy (`leep workspace add --full`), or \
             widen this one with `leep checkout @ --add-prefix PATH` before landing",
        ));
    }
    Ok(())
}

/// What `to` changes over `from`, path by path.
fn changes_to(
    ctx: &Ctx,
    from: ChangesetId,
    to: ChangesetId,
) -> Result<BTreeMap<RepoPath, FileChange>> {
    Ok(ctx
        .client
        .diff(Some(&from), &to, None)?
        .entries
        .into_iter()
        .map(|e| {
            let change = match e.new {
                Some(f) => FileChange::Modify {
                    content: f.content,
                    kind: f.kind,
                    size: f.size,
                },
                None => FileChange::Delete,
            };
            (e.path, change)
        })
        .collect())
}

/// A new inverse of `rev`, as `leep revert` makes it, for a revert whose
/// record lost the one it made: the rebase answers by content, so an equal
/// inverse gives the same clean changes.
fn inverse(ctx: &Ctx, rev: ChangesetId) -> Result<ChangesetId> {
    let reverted = ctx.cache.changeset(&ctx.client, &rev)?.changeset;
    let changes: BTreeMap<RepoPath, FileChange> = ctx
        .client
        .diff(reverted.parents.first(), &rev, None)?
        .entries
        .into_iter()
        .map(|e| {
            let inverse = match e.old {
                Some(old) => FileChange::Modify {
                    content: old.content,
                    kind: old.kind,
                    size: old.size,
                },
                None => FileChange::Delete,
            };
            (e.path, inverse)
        })
        .collect();
    let mut extra = BTreeMap::new();
    extra.insert(EXTRA_REVERT_OF.to_string(), rev.to_string());
    ctx.client.create_changeset(&Changeset {
        parents: vec![rev],
        author: "leep".to_string(),
        timestamp: 0,
        message: format!("Revert {rev}"),
        changes,
        extra,
    })
}
