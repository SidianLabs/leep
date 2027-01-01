//! `leep merge`: merge another revision into the working copy's base.
//!
//! Produces a local, unlanded commit; no ref moves. A clean merge becomes the
//! new base. Conflicts leave a merge in progress: the base stays the first
//! parent, the files hold the clean changes plus conflict markers, and the
//! next `leep commit` adds the other side as the second parent (ADR 0019).

use std::collections::{BTreeMap, BTreeSet};
use std::path::PathBuf;

use clap::Args;
use leep_core::api::{Authorship, Conflict, MergeRequest, MergeResponse};
use leep_core::outln;
use leep_core::{ChangesetId, FileChange, RepoPath};

use super::checkout::{add_followed, all_followed, followed_count, nothing_left};
use super::integrate::{abort, added_paths, load_key, print_conflicts, sign};
use super::{print_answer, print_json, Ctx};
use crate::client::Client;
use crate::error::{exit, CliError, Result};
use crate::fmt::short;
use crate::markers::Labels;
use crate::overlay::{self, Keep, Pending};
use crate::snapshot;
use crate::state::MergeState;

#[derive(Args, Debug, Default)]
pub struct MergeArgs {
    /// Revision to merge in: branch, tag, changeset id or `@`.
    #[arg(required_unless_present = "abort")]
    pub rev: Option<String>,
    /// Message for the merge commit (default: `Merge REV into <target ref>`);
    /// repeat for more paragraphs, joined with a blank line.
    #[arg(short, long, value_name = "MESSAGE", conflicts_with = "abort")]
    pub message: Vec<String>,
    /// Always create a merge commit, even when the base could fast-forward.
    #[arg(long, conflicts_with = "abort")]
    pub no_ff: bool,
    /// Give up a merge that stopped on conflicts: put back what it wrote and
    /// keep every other change.
    #[arg(long)]
    pub abort: bool,
    /// With `--abort`: discard files too large to keep a copy of (over
    /// 64 MiB) without one; without it they stop the abort (ADR 0146).
    #[arg(long, requires = "abort")]
    pub discard_unkept: bool,
    /// Author of a clean merge commit (default as for `commit --author`).
    #[arg(long)]
    pub author: Option<String>,
    /// Sign a clean merge commit with this private key file. After a conflict,
    /// sign the commit with `leep commit --sign`.
    #[arg(long, env = "LEEP_SIGNING_KEY", value_name = "KEYFILE")]
    pub sign: Option<PathBuf>,
    /// Model that made a clean merge commit, recorded as `agent.model` (as
    /// for `commit`). After a conflict, `leep commit` records it.
    #[arg(long, env = "LEEP_AGENT_MODEL")]
    pub agent_model: Option<String>,
    /// Agent session of a clean merge commit, as for `commit`.
    #[arg(long, env = "LEEP_AGENT_SESSION")]
    pub agent_session: Option<String>,
    /// Merge against the base from before a squash of part of this branch
    /// landed on REV, even though that brings back what the branch undid of
    /// it since (see "A branch stacked on a squashed branch" in
    /// docs/CLI.md).
    #[arg(long, conflicts_with = "abort")]
    pub against_old_base: bool,
}

pub fn run(ctx: &mut Ctx, args: &MergeArgs) -> Result<i32> {
    if args.abort {
        // A restack's stop is given up only by its own --abort.
        ctx.refuse_restacking()?;
        if ctx.wc.state.merge_in_progress.is_none() {
            // A clean merge or fast-forward cut off while it wrote.
            match ctx.wc.state.clean_cut_off() {
                Some("merge") => {}
                Some(other) => {
                    return Err(CliError::user(format!(
                        "no merge is in progress; a {other} was cut off while writing"
                    ))
                    .with_hint(format!("`leep {other} --abort` puts its files back")))
                }
                None => return Err(CliError::user("no merge is in progress")),
            }
        }
        return abort(ctx, "merge", args.discard_unkept);
    }
    let key = load_key(&args.sign)?;
    let st = ctx.status_for_operation()?;
    let base =
        ctx.wc.state.base.ok_or_else(|| {
            CliError::user("nothing to merge into: the working copy has no base yet")
        })?;
    let name = args.rev.as_deref().unwrap_or_default();
    let other = ctx.remote().resolve(name)?;
    let found = ctx.client.merge_base_counting(&base, &other)?;
    let fork = found.base;

    if fork == Some(other) {
        if ctx.json {
            print_json(
                &serde_json::json!({ "status": "up_to_date", "base": base, "other": other }),
            )?;
        } else {
            outln!(
                "Already up to date: {} is in the history of {}",
                short(other),
                short(base)
            );
        }
        return Ok(0);
    }
    if fork == Some(base) && !args.no_ff {
        let keep = overlay::keep_for_move(ctx, &st, base, other, "merge")?;
        overlay::say_kept(ctx, &keep, "merge", false);
        let stats = overlay::move_to_keeping(ctx, other, None, keep.clone(), Some("merge"))?;
        if ctx.json {
            print_json(&serde_json::json!({
                "status": "fast_forward", "base": other, "previous": base, "other": other,
                "written": stats.written, "removed": stats.removed, "kept_aside": keep,
            }))?;
        } else {
            outln!(
                "Fast-forwarded {} to {} ({} written, {} removed)",
                short(base),
                short(other),
                stats.written,
                stats.removed
            );
        }
        return Ok(0);
    }

    // The base the server merges against: the one it counted by its squash
    // rows, else the plain one. The rows miss a squash of copies (a lower ref
    // restacked, then squashed), so look for an equal tree either way before
    // anything changes.
    let counted = match found.bases.as_slice() {
        [b] if Some(*b) != fork => Some(*b),
        _ => None,
    };
    let merged_from = counted.or(fork);
    if let (Some(fork), false) = (fork, args.against_old_base) {
        let what = format!("merging {}", crate::fmt::one_line(name));
        let branch = ctx.wc.config.target_ref.clone();
        match crate::stacked::check(&ctx.remote(), base, other, fork, counted, false) {
            crate::stacked::Outcome::Clear | crate::stacked::Outcome::Held { .. } => {}
            crate::stacked::Outcome::Unchecked(line) => eprintln!("warning: {line}"),
            o => {
                // The way out starts from the target by name only when it
                // is a ref; `@`, `main~1` or a tag are printed as the id.
                let is_ref = matches!(ctx.client.get_ref(name), Ok(r) if r.target == Some(other));
                let out = crate::stacked::WayOut::find(
                    &ctx.client,
                    &branch,
                    is_ref.then_some(name),
                    other,
                );
                return Err(crate::stacked::refusal(&o, &what, &branch, name, &out));
            }
        }
    }

    let message = super::paragraphs(&args.message)
        .unwrap_or_else(|| default_message(name, other, &ctx.wc.config.target_ref));
    let author = snapshot::author(ctx, args.author.as_deref())?;
    let timestamp = snapshot::now_secs();
    let extra = super::commit::made_by(ctx, &args.agent_model, &args.agent_session);
    let resp = ctx.client.merge(&MergeRequest {
        parents: [base, other],
        message: message.clone(),
        authorship: Authorship {
            author: author.clone(),
            timestamp: Some(timestamp),
        },
        extra: extra.clone(),
    })?;
    // What the server's merge did with a squash it counted, said after it:
    // a merge can be undone, so nothing here stops it.
    let reverted = counted.and_then(|_| {
        let budget = crate::held_squash::Budget::start();
        crate::held_squash::reverted_squash(&ctx.remote(), &found, base, other, budget)
    });
    let say_reverted = |v: &mut serde_json::Value| {
        if let Some(r) = &reverted {
            v["reverted_squash"] = r.json();
        }
    };
    let print_reverted = |conflicted: bool| {
        for line in reverted.iter().flat_map(|r| r.lines(name, conflicted)) {
            eprintln!("{line}");
        }
    };
    match resp {
        MergeResponse::Merged { id } => {
            // The server made it: what it holds is fetched and hashed.
            let checked = match key {
                Some(_) => Some(
                    crate::sign::check_fetched(
                        &ctx.client,
                        id,
                        &crate::sign::Expected {
                            parents: Some(&[base, other]),
                            author: Some(&author),
                            timestamp: Some(timestamp),
                            message: Some(&message),
                            extra: Some(&extra),
                            ..Default::default()
                        },
                    )?
                    .0,
                ),
                None => None,
            };
            let keep = overlay::keep_for_move(ctx, &st, base, id, "merge")?;
            let signed = sign(ctx, &key, checked)?;
            overlay::say_kept(ctx, &keep, "merge", false);
            let root = ctx.wc.root.clone();
            let stats = overlay::move_to_keeping(ctx, id, None, keep.clone(), Some("merge"))
                .map_err(|e| super::commit::not_taken(e, id, &root, "merge"))?;
            if ctx.json {
                let mut v = serde_json::json!({
                    "status": "merged", "base": id, "previous": base, "other": other,
                    "written": stats.written, "removed": stats.removed, "kept_aside": keep,
                    "signed": signed.is_some(),
                });
                say_reverted(&mut v);
                print_json(&v)?;
            } else {
                outln!(
                    "Merged {} into {}: {} ({} written, {} removed)",
                    short(other),
                    short(base),
                    short(id),
                    stats.written,
                    stats.removed
                );
                if let Some(s) = signed {
                    outln!(
                        "signed as {} (key {})",
                        crate::fmt::one_line(&s.name),
                        crate::fmt::one_line(&s.key_id)
                    );
                }
                print_reverted(false);
            }
            Ok(0)
        }
        MergeResponse::Conflicts { conflicts, clean } => {
            check_clean_reported(&ctx.client, merged_from, other, base, &conflicts, &clean)?;
            let base_files = crate::materialize::target_files(ctx, &base)?;
            let mut plan = overlay::plan_conflicts(
                ctx,
                base,
                base_files,
                conflicts,
                clean,
                Keep::Ours,
                &Labels::new("yours", format!("{} (merging)", short(other))),
                overlay::Outside::Carry,
            )?;
            let written = overlay::written_paths(&plan);
            plan.keep = overlay::keep_aside(ctx, &st, written.keys().map(String::as_str), "merge")?;
            plan.pending = Some(Pending::Merge(MergeState {
                other,
                message: message.clone(),
                added: added_paths(&plan),
                wrote: None,
                wrote_kinds: Default::default(),
                kept_aside: plan.keep.iter().cloned().collect(),
                resolved: Vec::new(),
            }));
            overlay::say_kept(ctx, &plan.keep, "merge", true);
            let stats = overlay::apply(ctx, &plan, None)?;
            // Only while conflicts are left: a merge that followed them all
            // did not conflict for the user.
            let not_counted = (plan.conflicts.len() + plan.unmerged.len() > 0)
                .then(|| crate::held_squash::not_counted_line(&found))
                .flatten();
            if ctx.json {
                let mut v = serde_json::json!({
                    "status": "conflicts", "base": base, "other": other, "message": message,
                    "written": stats.written, "removed": stats.removed,
                    "conflicts": plan.conflicts, "unmerged": plan.unmerged,
                    "kept_aside": plan.keep,
                });
                say_reverted(&mut v);
                if not_counted.is_some() {
                    // false when the server says it does not count, null
                    // when it did not say.
                    v["squashes_counted"] = serde_json::json!(found.squashes_counted);
                }
                add_followed(&mut v, &plan.followed);
                print_answer(&v, exit::CONFLICT, &ctx.wc)?;
            } else {
                let left = plan.conflicts.len() + plan.unmerged.len();
                if left == 0 {
                    outln!(
                        "Merged {} without conflicts left: {}",
                        short(other),
                        all_followed(&plan.followed)
                    );
                } else {
                    outln!(
                        "Cannot merge {} cleanly: {} conflicting{}",
                        short(other),
                        crate::fmt::plural(left, "file"),
                        followed_count(&plan.followed)
                    );
                }
                print_conflicts(
                    &ctx.wc,
                    &plan,
                    other,
                    &Labels::new("yours", format!("{} (merging)", short(other))),
                );
                if left == 0 {
                    outln!(
                        "{}",
                        nothing_left(
                            &plan.followed,
                            "`leep commit` to finish the merge, or `leep merge --abort`"
                        )
                    );
                } else {
                    outln!(
                        "Resolve them (`leep resolve PATH` once chosen, or `--ours|--theirs PATH` for one side whole), then `leep commit` to finish the \
                         merge, or `leep merge --abort`."
                    );
                }
                print_reverted(true);
                if let Some(line) = not_counted {
                    eprintln!("{line}");
                }
            }
            Ok(exit::CONFLICT)
        }
    }
}

fn default_message(rev: &str, other: ChangesetId, target_ref: &str) -> String {
    let base = leep_core::revision::split(rev).0;
    let name = if base == "@" || leep_core::prefix::looks_like_prefix(base) {
        short(other)
    } else {
        rev.to_string()
    };
    format!("Merge {name} into {target_ref}")
}

/// A server that predates the `clean` field answers conflicts with an empty
/// map. Using that would drop the other side's non-conflicting changes from
/// the merge commit without a word, so check that every path the other side
/// changed since the base the server merged against (`from`) is accounted
/// for: reported as clean or conflicting, or already identical in the base.
/// Nothing local has changed when this fails. leep-mcp's merge checks the
/// same.
pub fn check_clean_reported(
    client: &Client,
    from: Option<ChangesetId>,
    other: ChangesetId,
    base: ChangesetId,
    conflicts: &[Conflict],
    clean: &BTreeMap<RepoPath, FileChange>,
) -> Result<()> {
    let known: BTreeSet<&RepoPath> = conflicts
        .iter()
        .map(|c| &c.path)
        .chain(clean.keys())
        .collect();
    for e in client.diff(from.as_ref(), &other, None)?.entries {
        if known.contains(&e.path) {
            continue;
        }
        let ours = client
            .files(&base, e.path.as_str())?
            .files
            .into_iter()
            .find(|f| f.path == e.path);
        let same = match (&ours, &e.new) {
            (None, None) => true,
            (Some(a), Some(b)) => a.content == b.content && a.kind == b.kind,
            _ => false,
        };
        if !same {
            return Err(CliError::user(
                "the server did not report the cleanly merged files along with the conflicts \
                 (it is older than this client); upgrade the server to merge with conflicts",
            ));
        }
    }
    Ok(())
}
