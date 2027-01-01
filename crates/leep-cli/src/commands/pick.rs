//! `leep cherry-pick` and `leep revert`: replay one changeset's change on the
//! working copy's base, as a local, unlanded commit.
//!
//! Both use `POST /v1/rebase`, which merges three ways with the changeset's
//! first parent as the merge base. A cherry-pick rebases the changeset itself.
//! A revert first stores a temporary changeset that holds the inverse of the
//! change (parent = the reverted changeset, so the three-way merge sees the
//! original change as the base) and rebases that (ADR 0019).

use std::collections::BTreeMap;
use std::path::PathBuf;

use clap::Args;
use leep_core::api::{RebaseRequest, RebaseResponse};
use leep_core::changeset::{EXTRA_REBASED_FROM, EXTRA_REVERT_OF};
use leep_core::outln;
use leep_core::{Changeset, ChangesetId, FileChange};

use super::checkout::{add_followed, all_followed, followed_count, nothing_left};
use super::integrate::{abort, added_paths, load_key, print_conflicts, sign};
use super::{print_answer, print_json, Ctx};
use crate::error::{exit, CliError, Result};
use crate::fmt::short;
use crate::markers::Labels;
use crate::materialize::target_files;
use crate::overlay::{self, contained_in, Keep, Pending};
use crate::sign::AuthorKey;
use crate::snapshot;
use crate::state::PickState;

#[derive(Args, Debug, Default)]
pub struct CherryPickArgs {
    /// Changeset to copy onto the base: branch, tag, changeset id or `@`.
    #[arg(required_unless_present = "abort")]
    pub rev: Option<String>,
    /// Give up a cherry-pick that stopped on conflicts: put back what it
    /// wrote and keep every other change.
    #[arg(long)]
    pub abort: bool,
    /// With `--abort`: discard files too large to keep a copy of (over
    /// 64 MiB) without one; without it they stop the abort (ADR 0146).
    #[arg(long, requires = "abort")]
    pub discard_unkept: bool,
    /// Sign a clean result with this private key file. After a conflict, sign
    /// the commit with `leep commit --sign`.
    #[arg(long, env = "LEEP_SIGNING_KEY", value_name = "KEYFILE")]
    pub sign: Option<PathBuf>,
}

#[derive(Args, Debug, Default)]
pub struct RevertArgs {
    /// Changeset to undo: branch, tag, changeset id or `@`.
    #[arg(required_unless_present = "abort")]
    pub rev: Option<String>,
    /// Give up a revert that stopped on conflicts: put back what it wrote and
    /// keep every other change.
    #[arg(long)]
    pub abort: bool,
    /// With `--abort`: discard files too large to keep a copy of (over
    /// 64 MiB) without one; without it they stop the abort (ADR 0146).
    #[arg(long, requires = "abort")]
    pub discard_unkept: bool,
    /// Author of the revert (default as for `commit --author`).
    #[arg(long)]
    pub author: Option<String>,
    /// Sign a clean result with this private key file. After a conflict, sign
    /// the commit with `leep commit --sign`.
    #[arg(long, env = "LEEP_SIGNING_KEY", value_name = "KEYFILE")]
    pub sign: Option<PathBuf>,
    /// Model that made the revert, recorded as `agent.model` (as for
    /// `commit`).
    #[arg(long, env = "LEEP_AGENT_MODEL")]
    pub agent_model: Option<String>,
    /// Agent session of the revert, as for `commit`.
    #[arg(long, env = "LEEP_AGENT_SESSION")]
    pub agent_session: Option<String>,
}

pub fn cherry_pick(ctx: &mut Ctx, args: &CherryPickArgs) -> Result<i32> {
    if args.abort {
        return abort_pick(ctx, false, args.discard_unkept);
    }
    let key = load_key(&args.sign)?;
    let st = ctx.status_for_operation()?;
    let base = base_of(ctx, "cherry-pick onto")?;
    let rev = ctx
        .remote()
        .resolve(args.rev.as_deref().unwrap_or_default())?;
    let picked = ctx.client.get_changeset(&rev)?.changeset;
    if picked.parents.len() > 1 {
        return Err(CliError::user(format!(
            "{} is a merge; cherry-picking a merge is not supported",
            short(rev)
        )));
    }
    if contained_in(ctx, rev, base)? {
        let err = CliError::user(format!(
            "{} is already in the history of the base {}",
            short(rev),
            short(base)
        ));
        // Picking it again cannot bring back a change the base reverted.
        // Known by its id and what it was copied from, as a revert names
        // the id the changeset had where it was made.
        let mut ids = vec![rev];
        ids.extend(crate::landed::copied_from(&picked.extra));
        let reverted = crate::landed::recent_reverts(ctx, base).and_then(|log| {
            crate::landed::look(&log, &ids, &[], true)
                .reverts
                .standing()
        });
        return Err(match reverted {
            Some(r) => err.with_hint(format!(
                "{} reverted it since; `leep revert {r}` brings its change back",
                short(r)
            )),
            None => err,
        });
    }
    if key.is_some() {
        // The copy is checked against it, so it must be what its id says.
        crate::sign::check_hash(&picked, rev)?;
    }
    let resp = ctx.client.rebase(&RebaseRequest {
        changeset: rev,
        onto: base,
    })?;
    let first_line = picked.message.lines().next().unwrap_or("").to_string();
    finish(
        ctx,
        &Pick {
            from: rev,
            message: picked.message.clone(),
            summary: first_line,
            revert: false,
            temp: None,
            source: picked,
        },
        base,
        resp,
        &key,
        &st,
    )
}

pub fn revert(ctx: &mut Ctx, args: &RevertArgs) -> Result<i32> {
    if args.abort {
        return abort_pick(ctx, true, args.discard_unkept);
    }
    let key = load_key(&args.sign)?;
    let st = ctx.status_for_operation()?;
    let base = base_of(ctx, "revert in")?;
    let rev = ctx
        .remote()
        .resolve(args.rev.as_deref().unwrap_or_default())?;
    let reverted = ctx.client.get_changeset(&rev)?.changeset;
    if reverted.parents.len() > 1 {
        return Err(CliError::user(format!(
            "{} is a merge; reverting a merge needs a mainline, which is not supported yet",
            short(rev)
        )));
    }
    if !contained_in(ctx, rev, base)? {
        return Err(CliError::user(format!(
            "{} is not in the history of the base {}; there is nothing to revert",
            short(rev),
            short(base)
        )));
    }

    // The inverse of what the changeset did, path by path. The tree diff skips
    // paths the changeset recorded without changing them.
    let diff = ctx
        .client
        .diff(reverted.parents.first(), &rev, None)?
        .entries;
    let changes: BTreeMap<_, _> = diff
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
    if changes.is_empty() {
        return Err(CliError::user(format!(
            "{} changes no files; there is nothing to revert",
            short(rev)
        )));
    }
    let summary = reverted.message.lines().next().unwrap_or("").to_string();
    let message = format!("Revert \"{summary}\"\n\nThis reverts {rev}.");
    let source = Changeset {
        parents: vec![rev],
        author: snapshot::author(ctx, args.author.as_deref())?,
        timestamp: snapshot::now_secs(),
        message: message.clone(),
        changes,
        extra: {
            let mut extra = super::commit::made_by(ctx, &args.agent_model, &args.agent_session);
            extra.insert(EXTRA_REVERT_OF.to_string(), rev.to_string());
            extra
        },
    };
    let inverse = ctx.client.create_changeset(&source)?;
    if key.is_some() {
        // The copy is checked against the inverse, so it must be the one
        // leep sent.
        crate::sign::check_made(&source, inverse)?;
    }
    let resp = ctx.client.rebase(&RebaseRequest {
        changeset: inverse,
        onto: base,
    })?;
    finish(
        ctx,
        &Pick {
            from: rev,
            message,
            summary,
            revert: true,
            temp: Some(inverse),
            source,
        },
        base,
        resp,
        &key,
        &st,
    )
}

/// What is being replayed.
struct Pick {
    from: ChangesetId,
    message: String,
    /// First line of the original message, for output.
    summary: String,
    revert: bool,
    /// The changeset that was rebased when it is not `from`: a revert's
    /// inverse.
    temp: Option<ChangesetId>,
    /// The changeset that was rebased (`temp`, else `from`), as checked.
    source: Changeset,
}

impl Pick {
    fn verb(&self) -> &'static str {
        if self.revert {
            "revert"
        } else {
            "cherry-pick"
        }
    }
}

fn base_of(ctx: &Ctx, what: &str) -> Result<ChangesetId> {
    ctx.wc
        .state
        .base
        .ok_or_else(|| CliError::user(format!("cannot {what}: the working copy has no base yet")))
}

/// The server made the copy `id` of `pick.source` on `base`: it is fetched
/// and hashed, and must keep the source's author, time, message and
/// metadata, adding only `leep.rebased_from` naming the source (nothing,
/// when it is the source itself, a fast-forward), and change no path the
/// source leaves alone. How it merged the contents is not computed again.
fn check_copy(
    ctx: &Ctx,
    pick: &Pick,
    base: ChangesetId,
    id: ChangesetId,
) -> Result<crate::sign::Checked> {
    let source = &pick.source;
    let source_id = pick.temp.unwrap_or(pick.from);
    let mut extra = source.extra.clone();
    if id != source_id {
        extra.insert(EXTRA_REBASED_FROM.to_string(), source_id.to_string());
    }
    let (checked, _) = crate::sign::check_fetched(
        &ctx.client,
        id,
        &crate::sign::Expected {
            parents: Some(&[base]),
            author: Some(&source.author),
            timestamp: Some(source.timestamp),
            message: Some(&source.message),
            changes_within: Some(&source.changes),
            extra: Some(&extra),
            ..Default::default()
        },
    )?;
    Ok(checked)
}

fn finish(
    ctx: &mut Ctx,
    pick: &Pick,
    base: ChangesetId,
    resp: RebaseResponse,
    key: &Option<AuthorKey>,
    st: &crate::status::Status,
) -> Result<i32> {
    let verb = pick.verb();
    match resp {
        RebaseResponse::Rebased { id } => {
            let checked = match key {
                Some(_) => Some(check_copy(ctx, pick, base, id)?),
                None => None,
            };
            let keep = overlay::keep_for_move(ctx, st, base, id, verb)?;
            let signed = sign(ctx, key, checked)?;
            overlay::say_kept(ctx, &keep, verb, false);
            let root = ctx.wc.root.clone();
            let stats = overlay::move_to_keeping(ctx, id, None, keep.clone(), Some(verb))
                .map_err(|e| super::commit::not_taken(e, id, &root, verb))?;
            if ctx.json {
                print_json(&serde_json::json!({
                    "status": "picked", "operation": verb, "base": id, "previous": base,
                    "from": pick.from, "changeset": pick.temp,
                    "fast_forward": id == pick.from,
                    "written": stats.written, "removed": stats.removed, "kept_aside": keep,
                    "signed": signed.is_some(),
                }))?;
            } else {
                outln!(
                    "{}",
                    picked_line(pick.revert, pick.from, id, stats.written, stats.removed)
                );
                if let Some(s) = signed {
                    outln!(
                        "signed as {} (key {})",
                        crate::fmt::one_line(&s.name),
                        crate::fmt::one_line(&s.key_id)
                    );
                }
            }
            Ok(0)
        }
        RebaseResponse::Conflicts { conflicts, clean } => {
            let base_files = target_files(ctx, &base)?;
            let mut plan = overlay::plan_conflicts(
                ctx,
                base,
                base_files,
                conflicts,
                clean,
                Keep::Ours,
                &Labels::new("yours", format!("{} ({verb})", short(pick.from))),
                overlay::Outside::Carry,
            )?;
            plan.pending = Some(Pending::Pick(PickState {
                from: pick.from,
                message: pick.message.clone(),
                revert: pick.revert,
                added: added_paths(&plan),
                wrote: None,
                wrote_kinds: Default::default(),
                kept_aside: Vec::new(),
                temp: pick.temp,
                resolved: Vec::new(),
            }));
            let written = overlay::written_paths(&plan);
            plan.keep = overlay::keep_aside(ctx, st, written.keys().map(String::as_str), verb)?;
            if let Some(Pending::Pick(p)) = &mut plan.pending {
                p.kept_aside = plan.keep.iter().cloned().collect();
            }
            overlay::say_kept(ctx, &plan.keep, verb, true);
            let stats = overlay::apply(ctx, &plan, None)?;
            // For a revert the other side is the inverse change.
            let other = pick.temp.unwrap_or(pick.from);
            if ctx.json {
                let mut v = serde_json::json!({
                    "status": "conflicts", "operation": verb, "base": base,
                    "from": pick.from, "changeset": pick.temp, "message": pick.message,
                    "written": stats.written, "removed": stats.removed,
                    "conflicts": plan.conflicts, "unmerged": plan.unmerged,
                    "kept_aside": plan.keep,
                });
                add_followed(&mut v, &plan.followed);
                print_answer(&v, exit::CONFLICT, &ctx.wc)?;
            } else {
                let left = plan.conflicts.len() + plan.unmerged.len();
                if left == 0 {
                    let done = if verb == "revert" {
                        "Reverted"
                    } else {
                        "Cherry-picked"
                    };
                    outln!(
                        "{done} {} (\"{}\") without conflicts left: {}",
                        short(pick.from),
                        crate::fmt::prose_line(&pick.summary),
                        all_followed(&plan.followed)
                    );
                } else {
                    outln!(
                        "Cannot {verb} {} (\"{}\") cleanly: {} conflicting{}",
                        short(pick.from),
                        crate::fmt::prose_line(&pick.summary),
                        crate::fmt::plural(left, "file"),
                        followed_count(&plan.followed)
                    );
                }
                print_conflicts(
                    &ctx.wc,
                    &plan,
                    other,
                    &Labels::new("yours", format!("{} ({verb})", short(pick.from))),
                );
                if left == 0 {
                    let then =
                        format!("`leep commit` to record the {verb}, or `leep {verb} --abort`");
                    outln!("{}", nothing_left(&plan.followed, &then));
                } else {
                    outln!(
                        "Resolve them (`leep resolve PATH` once chosen, or `--ours|--theirs PATH` for one side whole), then `leep commit` to record \
                         the {verb}, or `leep {verb} --abort`."
                    );
                }
            }
            Ok(exit::CONFLICT)
        }
    }
}

/// The line a clean cherry-pick or revert prints. When the server answers
/// with the picked id itself (its parent already is the base), nothing was
/// copied: the base just moves to it, and the line must not read as a copy.
fn picked_line(
    revert: bool,
    from: ChangesetId,
    id: ChangesetId,
    written: usize,
    removed: usize,
) -> String {
    let files = format!("{written} written, {removed} removed");
    if !revert && id == from {
        format!(
            "Cherry-picked {} as is (fast-forward, same id): its parent is already \
             the base, so no copy was made ({files})",
            short(from)
        )
    } else {
        let done = if revert { "Reverted" } else { "Cherry-picked" };
        format!("{done} {} as {} ({files})", short(from), short(id))
    }
}

fn abort_pick(ctx: &mut Ctx, revert: bool, discard_unkept: bool) -> Result<i32> {
    // A restack's stop is a pick too; giving it up is `leep restack --abort`.
    ctx.refuse_restacking()?;
    let what = if revert { "revert" } else { "cherry-pick" };
    match ctx.wc.state.pick_in_progress.clone() {
        Some(p) if p.revert == revert => abort(ctx, what, discard_unkept),
        Some(p) => Err(CliError::user(format!(
            "the operation in progress is a {}; use `leep {} --abort`",
            if p.revert { "revert" } else { "cherry-pick" },
            if p.revert { "revert" } else { "cherry-pick" },
        ))),
        // A clean one cut off while it wrote.
        None => match ctx.wc.state.clean_cut_off() {
            Some(op) if op == what => abort(ctx, what, discard_unkept),
            Some(op) => Err(CliError::user(format!(
                "no {what} is in progress; a {op} was cut off while writing"
            ))
            .with_hint(format!("`leep {op} --abort` puts its files back"))),
            None => Err(CliError::user(format!("no {what} is in progress"))),
        },
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use leep_core::Hash;

    fn id(n: u8) -> ChangesetId {
        ChangesetId(Hash([n; 32]))
    }

    #[test]
    fn picked_line_says_when_the_pick_is_a_fast_forward() {
        let line = picked_line(false, id(1), id(1), 2, 0);
        assert!(line.starts_with(&format!("Cherry-picked {} as is", short(id(1)))));
        assert!(line.contains("fast-forward, same id"), "{line}");
        assert!(!line.contains(" as 0"), "no copy id: {line}");
        assert!(line.ends_with("(2 written, 0 removed)"), "{line}");
    }

    #[test]
    fn picked_line_names_the_copy_otherwise() {
        let line = picked_line(false, id(1), id(2), 1, 3);
        assert_eq!(
            line,
            format!(
                "Cherry-picked {} as {} (1 written, 3 removed)",
                short(id(1)),
                short(id(2))
            )
        );
        let line = picked_line(true, id(1), id(2), 1, 0);
        assert!(line.starts_with("Reverted"), "{line}");
        assert!(!line.contains("fast-forward"), "{line}");
    }
}
