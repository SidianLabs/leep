//! `leep restack`: copy a stacked branch's own commits onto the target as a
//! new ref, once the ref it was stacked on has landed there as one squash
//! (docs/CLI.md, "Restacking a branch"). The old ref stays as it is.
//!
//! Every check runs before anything is copied. The copies are made with the
//! server's rebase, one commit at a time, as `leep rebase` makes them, and
//! no ref holds them until the last one is made: then one create makes the
//! new ref. A conflict stops it as a cherry-pick stops, with a journal in
//! `state.json` ([`RestackState`]) that `--continue` and `--abort` read and
//! that makes other commands refuse.

use std::collections::{HashMap, HashSet};

use clap::Args;
use leep_core::api::{
    Authorship, CasRefRequest, Conflict, LogSummaryEntry, MergeRequest, MergeResponse,
    RebaseRequest, RebaseResponse,
};
use leep_core::outln;
use leep_core::{ChangesetId, FileChange, RepoPath};

use super::commit::CommitArgs;
use super::integrate::{added_paths, print_conflicts};
use super::{print_json, Ctx};
use crate::client::LogQuery;
use crate::error::{exit, CliError, ErrorKind, Result};
use crate::fmt::{one_line, plural, prose_line, short};
use crate::markers::Labels;
use crate::materialize::{materialize, target_files};
use crate::overlay::{self, Keep, Pending};
use crate::stacked;
use crate::state::{PickState, RestackState};
use crate::status::status;

/// The target when `--onto` is not given.
const TRUNK: &str = "main";
/// The most commits of the branch since its merge base with the target
/// that the plan reads.
const BRANCH_MAX: u64 = 10_000;
/// The most commits of the target since that merge base.
const TARGET_MAX: u64 = 10_000;
/// Commits made by hand on a stopped copy that `--continue` follows down to
/// it.
const HAND_COMMITS: usize = 64;

#[derive(Args, Debug, Default)]
pub struct RestackArgs {
    /// Where the copies go: a ref or a revision (default: main).
    #[arg(long, value_name = "REV", conflicts_with_all = ["go_on", "abort"])]
    pub onto: Option<String>,
    /// The new ref (default: BRANCH-2, or the next free name up to
    /// BRANCH-10).
    #[arg(long = "as", value_name = "NAME", conflicts_with_all = ["go_on", "abort"])]
    pub name: Option<String>,
    /// The last commit of the lower ref that the target holds, where the
    /// target's squash does not show it.
    #[arg(long, value_name = "ID", conflicts_with_all = ["go_on", "abort"])]
    pub after: Option<String>,
    /// With --after: take it even though the target's squash shows another
    /// commit.
    #[arg(long, requires = "after")]
    pub force: bool,
    /// Say what would be copied, and copy nothing.
    #[arg(long, conflicts_with_all = ["go_on", "abort"])]
    pub dry_run: bool,
    /// Go on once the conflicts are resolved (committed or not).
    #[arg(long = "continue", conflicts_with = "abort")]
    pub go_on: bool,
    /// Give the restack up: back to the branch as it was, and no ref made.
    #[arg(long)]
    pub abort: bool,
}

pub fn run(ctx: &mut Ctx, args: &RestackArgs) -> Result<i32> {
    if args.abort {
        return abort(ctx);
    }
    if args.go_on {
        return go_on(ctx);
    }
    let plan = plan(ctx, args)?;
    if !ctx.json {
        for line in plan.said() {
            eprintln!("{line}");
        }
    }
    if args.dry_run {
        return dry_run(ctx, &plan);
    }
    let j = RestackState {
        branch: plan.branch,
        branch_tip: plan.tip,
        target: plan.target,
        target_head: plan.head,
        name: plan.name,
        left: plan.copy,
        copied: Vec::new(),
        onto: plan.head,
        notes: plan.notes,
        publish: None,
    };
    proceed(ctx, j)
}

/// What a restack copies, found before anything is written.
struct Plan {
    branch: String,
    tip: ChangesetId,
    target: String,
    head: ChangesetId,
    held: ChangesetId,
    held_subject: String,
    /// The branch's commits in `held`'s history above the merge base: the
    /// lower ref's, taken as already on the target.
    taken: usize,
    /// How `held` was found.
    how: String,
    /// `--after` that nothing on the target points at.
    unconfirmed: bool,
    /// The commits to copy, oldest first.
    copy: Vec<ChangesetId>,
    subjects: HashMap<ChangesetId, String>,
    /// What is left out, and why.
    notes: Vec<String>,
    name: String,
}

impl Plan {
    /// The lines every run prints first: what is taken as on the target.
    fn said(&self) -> Vec<String> {
        let mut out = vec![format!(
            "Taking {} of {} as already on {}, the newest {} (\"{}\"), by {}",
            plural(self.taken, "commit"),
            one_line(&self.branch),
            one_line(&self.target),
            short(self.held),
            prose_line(&self.held_subject),
            self.how
        )];
        if self.unconfirmed {
            out.push(format!(
                "note: nothing on {} confirms --after: it shows no squash that holds {}; \
                 the commits above are left out on your word",
                one_line(&self.target),
                short(self.held)
            ));
        }
        out
    }
}

fn plan(ctx: &Ctx, args: &RestackArgs) -> Result<Plan> {
    ctx.require_clean()?;
    let client = &ctx.client;
    let branch = ctx.wc.config.target_ref.clone();
    let tip = ctx.wc.state.base.ok_or_else(|| {
        CliError::user("nothing to restack: this working copy has no commits yet")
    })?;
    super::squash::check_at_branch_head(ctx, &branch, tip)?;
    let target = args.onto.clone().unwrap_or_else(|| TRUNK.to_string());
    if target == branch {
        return Err(CliError::user(format!(
            "{} cannot be restacked onto itself",
            one_line(&branch)
        ))
        .with_hint("name where the copies go with --onto REV"));
    }
    let head = ctx.remote().resolve(&target)?;
    let is_ref = client.get_ref(&target).ok().and_then(|r| r.target) == Some(head);
    let found = client.merge_base_counting(&tip, &head)?;
    let base = found.base.ok_or_else(|| {
        CliError::user(format!(
            "{} shares no history with {}",
            one_line(&branch),
            one_line(&target)
        ))
    })?;
    if base == tip {
        return Err(CliError::nothing_to_do(format!(
            "{} already holds all of {}; nothing to restack",
            one_line(&target),
            one_line(&branch)
        )));
    }
    let p = client
        .log_summary(
            &base,
            &LogQuery {
                limit: Some(1),
                ..Default::default()
            },
        )?
        .entries
        .into_iter()
        .next()
        .ok_or_else(|| CliError::not_found(format!("changeset {} not found", short(base))))?;
    let too_long = || {
        CliError::user(format!(
            "{} or {} has more than {BRANCH_MAX} commits since their merge base {}; too many \
             to restack here",
            one_line(&branch),
            one_line(&target),
            short(base)
        ))
    };
    let branch_log =
        stacked::above(client, &tip, p.generation, 256, BRANCH_MAX)?.ok_or_else(too_long)?;
    let target_log =
        stacked::above(client, &head, p.generation, 64, TARGET_MAX)?.ok_or_else(too_long)?;
    let by_id: HashMap<ChangesetId, &LogSummaryEntry> =
        branch_log.iter().map(|e| (e.id, e)).collect();
    let on_target: HashSet<ChangesetId> = target_log.iter().map(|e| e.id).collect();
    let below = |h: ChangesetId| below(&by_id, h);
    let subject = |id: &ChangesetId| {
        by_id
            .get(id)
            .map(|e| e.message_first_line.clone())
            .unwrap_or_default()
    };

    // Where the target's squash ends, as the server's rows and an equal
    // tree say. Each names a commit of the branch, or nothing.
    let mut seen: Vec<(ChangesetId, String)> = Vec::new();
    if let [b] = found.bases.as_slice() {
        if *b != base && by_id.contains_key(b) {
            let by = match found.squash {
                Some(s) => format!("{}'s squash {}", one_line(&target), short(s)),
                None => format!("{}'s squashes", one_line(&target)),
            };
            seen.push((*b, by));
        }
    }
    let pair = stacked::find_pair(p.root_tree, &target_log, &branch_log);
    if let stacked::Pair::One { squash, held } = pair {
        if !seen.iter().any(|(h, _)| *h == held) {
            seen.push((
                held,
                format!(
                    "its tree, equal to {}'s {}",
                    one_line(&target),
                    short(squash)
                ),
            ));
        }
    }
    let (held, how, unconfirmed) = match &args.after {
        Some(a) => {
            let a = ctx.remote().resolve(a)?;
            if !by_id.contains_key(&a) || on_target.contains(&a) {
                return Err(CliError::user(format!(
                    "--after {} is not one of {}'s commits since its merge base with {} ({})",
                    short(a),
                    one_line(&branch),
                    one_line(&target),
                    short(base)
                ))
                .with_hint(format!(
                    "`leep log {}` lists them; name the last commit of the lower ref",
                    one_line(&branch)
                )));
            }
            if let Some((d, by)) = seen.iter().find(|(h, _)| *h != a) {
                if !args.force {
                    let (ba, bd) = (below(a), below(*d));
                    let apart = ba.symmetric_difference(&bd).count();
                    return Err(CliError::user(format!(
                        "--after {} (\"{}\") is not where {}'s squash ends: by {by} it holds {} \
                         up to {} (\"{}\"), and {} of {} lie between the two; nothing changed",
                        short(a),
                        prose_line(&subject(&a)),
                        one_line(&target),
                        one_line(&branch),
                        short(*d),
                        prose_line(&subject(d)),
                        plural(apart, "commit"),
                        one_line(&branch)
                    ))
                    .with_hint(format!(
                        "drop --after to take {}, or add --force to take {} (the commits at \
                         or below the one taken are left out)",
                        short(*d),
                        short(a)
                    )));
                }
            }
            let confirmed = seen.iter().any(|(h, _)| *h == a);
            let how = if confirmed {
                "--after, as the target shows".to_string()
            } else {
                "--after".to_string()
            };
            (a, how, !confirmed)
        }
        None => {
            let cannot = |why: String| {
                CliError::user(format!(
                    "cannot tell which commits of {} {} already holds: {why}; nothing changed",
                    one_line(&branch),
                    one_line(&target)
                ))
                .with_hint(format!(
                    "name the last commit of the lower ref that {} holds: `leep restack \
                     --after ID` (`leep log {}` lists them)",
                    one_line(&target),
                    one_line(&branch)
                ))
            };
            match (seen.as_slice(), &pair) {
                ([one], _) => (one.0, one.1.clone(), false),
                ([a, b, ..], _) => {
                    return Err(cannot(format!(
                        "by {} it holds up to {}, and by {} up to {}",
                        a.1,
                        short(a.0),
                        b.1,
                        short(b.0)
                    )))
                }
                ([], stacked::Pair::Ambiguous) => {
                    return Err(cannot(
                        "more than one of its commits has a tree equal to one on it".into(),
                    ))
                }
                ([], _) => {
                    return Err(cannot(format!(
                        "it shows no squash holding one of them (none of its changesets since \
                         {} has the tree of one, and the server counts no squash that does), \
                         as when the lower ref got commits after {} started",
                        short(base),
                        one_line(&branch)
                    )))
                }
            }
        }
    };
    let below_held = below(held);
    let (own, merges) = stacked::own_commits(&branch_log, &target_log, held);
    let mut notes = Vec::new();
    for m in &merges {
        let e = by_id[m];
        notes.push(merge_left_out(
            ctx,
            e,
            &target,
            head,
            held,
            &below_held,
            &on_target,
            &by_id,
        )?);
    }
    let merges: HashSet<ChangesetId> = merges.into_iter().collect();
    let own: Vec<ChangesetId> = own.into_iter().filter(|c| !merges.contains(c)).collect();
    let mut skipped = Vec::new();
    let mut copy = Vec::new();
    for (c, landed) in own.iter().zip(crate::landed::copies(ctx, head, &own)?) {
        match landed {
            Some(copy) => skipped.push(crate::landed::Skipped {
                commit: *c,
                landed_as: Some(copy),
                reverted_by: None,
                why: "landed",
            }),
            None => copy.push(*c),
        }
    }
    crate::landed::note_reverts(ctx, head, &mut skipped);
    notes.extend(skipped.iter().map(|s| s.line(&one_line(&target))));
    if copy.is_empty() {
        let mut msg = format!(
            "nothing of {}'s own is left to copy onto {}",
            one_line(&branch),
            one_line(&target)
        );
        for n in &notes {
            msg.push_str("\n  ");
            msg.push_str(n);
        }
        return Err(CliError::nothing_to_do(msg));
    }
    let name = match &args.name {
        Some(n) => {
            leep_core::refname::validate(n)?;
            if client.get_ref(n)?.target.is_some() {
                return Err(CliError::user(format!(
                    "ref {} already exists; nothing changed",
                    one_line(n)
                ))
                .with_hint("name a new ref with --as NAME"));
            }
            n.clone()
        }
        None => {
            let out =
                stacked::WayOut::find(client, &branch, is_ref.then_some(target.as_str()), head);
            out.name.ok_or_else(|| {
                CliError::user(format!(
                    "no free name for the new ref: {} could not be used",
                    if out.all_taken {
                        format!("{}-2 to {}-10", one_line(&branch), one_line(&branch))
                    } else {
                        "the names tried".to_string()
                    }
                ))
                .with_hint("name it with --as NAME")
            })?
        }
    };
    let subjects = copy.iter().map(|c| (*c, subject(c))).collect();
    Ok(Plan {
        held_subject: subject(&held),
        taken: below_held.len(),
        branch,
        tip,
        target,
        head,
        held,
        how,
        unconfirmed,
        copy,
        subjects,
        notes,
        name,
    })
}

/// `h` and its ancestors among the branch's commits above the merge base.
fn below(by_id: &HashMap<ChangesetId, &LogSummaryEntry>, h: ChangesetId) -> HashSet<ChangesetId> {
    let mut out = HashSet::from([h]);
    let mut todo = vec![h];
    while let Some(id) = todo.pop() {
        for p in by_id.get(&id).map_or(&[][..], |e| &e.parents[..]) {
            if by_id.contains_key(p) && out.insert(*p) {
                todo.push(*p);
            }
        }
    }
    out
}

/// The note for a merge of the branch that the copies leave out, or the
/// refusal. A merge is left out when each parent but the first is on the
/// target or in the lower ref up to `held` (the branch merged the target,
/// or merged the lower ref again while it was in review), and its tree is
/// what the server's clean merge of its parents gives: then it brought in
/// nothing the copies need. Any other merge holds work of its own (a
/// resolution, an edit, a side branch's commits), so the restack stops
/// before anything is copied.
#[allow(clippy::too_many_arguments)]
fn merge_left_out(
    ctx: &Ctx,
    e: &LogSummaryEntry,
    target: &str,
    head: ChangesetId,
    held: ChangesetId,
    below_held: &HashSet<ChangesetId>,
    on_target: &HashSet<ChangesetId>,
    by_id: &HashMap<ChangesetId, &LogSummaryEntry>,
) -> Result<String> {
    let refuse = |why: String| {
        CliError::user(format!(
            "{} (\"{}\") is a merge that {why}, so restack cannot copy around it; nothing \
             changed",
            short(e.id),
            prose_line(&e.message_first_line)
        ))
        .with_hint(
            "copy the branch by hand: `leep switch -c NAME` from the target, then `leep \
             cherry-pick` each of its own commits and make the merge's changes again",
        )
    };
    let [first, other] = e.parents[..] else {
        return Err(refuse(format!("has {} parents", e.parents.len())));
    };
    let contained = |a: ChangesetId, b: ChangesetId| -> Result<bool> {
        Ok(ctx.client.merge_base(&a, &b)?.base == Some(a))
    };
    let from = if on_target.contains(&other) {
        target.to_string()
    } else if below_held.contains(&other) {
        "the lower ref".to_string()
    } else if by_id.contains_key(&other) {
        return Err(refuse(format!(
            "brings in {}, which is neither on {} nor in the lower ref up to {}",
            short(other),
            one_line(target),
            short(held)
        )));
    } else if contained(other, head)? {
        target.to_string()
    } else if contained(other, held)? {
        "the lower ref".to_string()
    } else {
        return Err(refuse(format!(
            "brings in {}, which is neither on {} nor in the lower ref up to {}",
            short(other),
            one_line(target),
            short(held)
        )));
    };
    let merged = ctx.client.merge(&MergeRequest {
        parents: [first, other],
        message: "leep restack: the clean merge of a merge's parents".into(),
        authorship: Authorship {
            author: "leep restack".into(),
            timestamp: Some(e.timestamp),
        },
        extra: Default::default(),
    })?;
    let MergeResponse::Merged { id } = merged else {
        return Err(refuse("resolved conflicts".into()));
    };
    let tree = ctx
        .client
        .log_summary(
            &id,
            &LogQuery {
                limit: Some(1),
                ..Default::default()
            },
        )?
        .entries
        .first()
        .map(|m| m.root_tree);
    if tree != Some(e.root_tree) {
        return Err(refuse(
            "holds changes of its own beyond a clean merge of its parents".into(),
        ));
    }
    Ok(format!(
        "{} left out: a merge of {} that {} already holds",
        short(e.id),
        one_line(&from),
        one_line(target)
    ))
}

fn dry_run(ctx: &Ctx, plan: &Plan) -> Result<i32> {
    if ctx.json {
        print_json(&serde_json::json!({
            "status": "dry_run", "branch": plan.branch, "tip": plan.tip, "onto": plan.target,
            "head": plan.head, "held": plan.held, "taken": plan.taken,
            "confirmed": !plan.unconfirmed, "name": plan.name, "copy": plan.copy,
            "left_out": plan.notes,
        }))?;
        return Ok(0);
    }
    outln!(
        "Would copy {} of {} onto {} as {}, oldest first:",
        plural(plan.copy.len(), "commit"),
        one_line(&plan.branch),
        one_line(&plan.target),
        one_line(&plan.name)
    );
    for c in &plan.copy {
        outln!(
            "  {} {}",
            short(*c),
            prose_line(plan.subjects.get(c).map_or("", String::as_str))
        );
    }
    for n in &plan.notes {
        outln!("  {n}");
    }
    outln!("Nothing was copied (--dry-run).");
    Ok(0)
}

/// For the crash tests, in debug builds only: `LEEP_DEBUG_RESTACK_PAUSE=POINT`
/// makes the command say `leep-restack: paused at POINT` on stderr and wait
/// there to be killed.
fn pause_at(point: &str) {
    if cfg!(debug_assertions)
        && std::env::var("LEEP_DEBUG_RESTACK_PAUSE").ok().as_deref() == Some(point)
    {
        eprintln!("leep-restack: paused at {point}");
        loop {
            std::thread::sleep(std::time::Duration::from_secs(3600));
        }
    }
}

/// Copy what is left, then publish; stops at the first conflict.
fn proceed(ctx: &mut Ctx, mut j: RestackState) -> Result<i32> {
    while let Some(&c) = j.left.first() {
        let resp = ctx
            .client
            .rebase(&RebaseRequest {
                changeset: c,
                onto: j.onto,
            })
            .map_err(|e| gone(e, j.onto))?;
        match resp {
            RebaseResponse::Rebased { id } if came_out_empty(ctx, c, id)? => {
                j.notes.push(format!(
                    "{} left out: it changes nothing on {}",
                    short(c),
                    one_line(&j.target)
                ));
                j.left.remove(0);
            }
            RebaseResponse::Rebased { id } => {
                j.copied.push((c, id));
                j.onto = id;
                j.left.remove(0);
                pause_at("copying");
            }
            RebaseResponse::Conflicts { conflicts, clean } => {
                return stop(ctx, j, conflicts, clean);
            }
        }
    }
    pause_at("copied");
    publish(ctx, j)
}

/// Whether the copy of `original` holds no change while `original` did.
fn came_out_empty(ctx: &Ctx, original: ChangesetId, copy: ChangesetId) -> Result<bool> {
    if copy == original {
        return Ok(false);
    }
    if !ctx
        .cache
        .changeset(&ctx.client, &copy)?
        .changeset
        .changes
        .is_empty()
    {
        return Ok(false);
    }
    Ok(!ctx
        .cache
        .changeset(&ctx.client, &original)?
        .changeset
        .changes
        .is_empty())
}

/// A 404 for a copy made before a stop: gc took it.
fn gone(e: CliError, at: ChangesetId) -> CliError {
    if e.kind() != ErrorKind::NotFound {
        return e;
    }
    gone_error(at)
}

fn gone_error(at: ChangesetId) -> CliError {
    CliError::conflict(format!(
        "a copy made before the restack stopped ({}) is gone from the server: no ref held it, \
         and changeset gc deletes such changesets after its grace (`--changeset-grace`, 7 \
         days by default); nothing was published",
        short(at)
    ))
    .with_hint("`leep restack --abort`, then run `leep restack` again")
}

fn stop(
    ctx: &mut Ctx,
    j: RestackState,
    conflicts: Vec<Conflict>,
    clean: std::collections::BTreeMap<RepoPath, FileChange>,
) -> Result<i32> {
    let c = j.left[0];
    let picked = ctx.cache.changeset(&ctx.client, &c)?.changeset;
    // The journal and a target no server takes come first: from here on the
    // base may be a copy no ref holds.
    ctx.wc.state.restack = Some(j.clone());
    ctx.wc.save_state()?;
    ctx.wc.config.target_ref = j.stopped_target();
    ctx.wc.save_config()?;
    pause_at("stop-journal");
    if ctx.wc.state.base != Some(j.onto) {
        overlay::move_to(ctx, j.onto)?;
    }
    pause_at("stop-moved");
    let labels = Labels::new(
        format!("{} so far", one_line(&j.name)),
        format!("{} ({})", short(c), one_line(&j.branch)),
    );
    let base_files = target_files(ctx, &j.onto)?;
    let mut plan = overlay::plan_conflicts(
        ctx,
        j.onto,
        base_files,
        conflicts,
        clean,
        Keep::Ours,
        &labels,
    )?;
    plan.pending = Some(Pending::Pick(PickState {
        from: c,
        message: picked.message.clone(),
        revert: false,
        added: added_paths(&plan),
    }));
    let stats = overlay::apply(ctx, &plan, None)?;
    if ctx.json {
        print_json(&serde_json::json!({
            "status": "conflicts", "operation": "restack", "branch": j.branch,
            "name": j.name, "commit": c, "base": j.onto, "copied": j.copied.len(),
            "left": j.left.len(), "written": stats.written, "removed": stats.removed,
            "conflicts": plan.conflicts, "unmerged": plan.unmerged,
        }))?;
    } else {
        outln!(
            "Restack of {} stopped at {} (\"{}\"), {} of {}: {} conflicting",
            one_line(&j.branch),
            short(c),
            prose_line(picked.message.lines().next().unwrap_or("")),
            j.copied.len() + 1,
            j.copied.len() + j.left.len(),
            plural(plan.conflicts.len() + plan.unmerged.len(), "file")
        );
        print_conflicts(&plan, c, &labels);
        outln!(
            "Resolve them (`leep resolve PATH`), then `leep restack --continue`; `leep \
             restack --abort` gives it up. No ref is made until the last copy."
        );
    }
    Ok(exit::CONFLICT)
}

fn go_on(ctx: &mut Ctx) -> Result<i32> {
    let Some(mut j) = ctx.wc.state.restack.clone() else {
        return Err(CliError::user("no restack is in progress here"));
    };
    if j.publish.is_some() {
        return publish(ctx, j);
    }
    ctx.refuse_interrupted()?;
    let Some(&c) = j.left.first() else {
        return publish(ctx, j);
    };
    // Before a resolution is committed on them: gc may have taken copies
    // made before the stop.
    if !j.copied.is_empty() {
        check_copies(ctx, &j, j.onto)?;
    }
    if let Some(p) = ctx.wc.state.pick_in_progress.clone() {
        if p.from != c {
            return Err(CliError::user(format!(
                "a cherry-pick of {} is in progress, not the restack's {}",
                short(p.from),
                short(c)
            ))
            .with_hint("`leep restack --abort` gives the restack up"));
        }
        let st = status(&ctx.wc)?;
        st.refuse_conflicts()?;
        if st.is_clean() {
            ctx.wc.state.pick_in_progress = None;
            ctx.wc.save_state()?;
            j.notes
                .push(format!("{} left out: resolved to no change", short(c)));
            j.left.remove(0);
        } else {
            super::commit::run(ctx, &CommitArgs::default())?;
        }
    } else if !status(&ctx.wc)?.is_clean() {
        return Err(
            CliError::user("the working copy has changes the restack would leave behind")
                .with_hint("`leep commit` them as part of the resolution, or `leep restore` them"),
        );
    }
    let base = ctx
        .wc
        .state
        .base
        .ok_or_else(|| CliError::user("the working copy has no base"))?;
    // Cut off between saving the journal and moving the files: nothing was
    // resolved yet, so the commit is copied again below.
    let unmoved = ctx.wc.state.pick_in_progress.is_none() && base == j.branch_tip;
    if base != j.onto && !unmoved {
        // The resolution, committed here: commits on the stopped copy, by
        // `--continue` or by hand, none of them a merge.
        let mut cur = base;
        for _ in 0..=HAND_COMMITS {
            if cur == j.onto {
                break;
            }
            let cs = ctx
                .cache
                .changeset(&ctx.client, &cur)
                .map_err(|e| gone(e, cur))?
                .changeset;
            match cs.parents[..] {
                [p] => cur = p,
                _ => break,
            }
        }
        if cur != j.onto {
            return Err(CliError::user(format!(
                "the working copy's base {} is not a commit made on the restack's copy {}; \
                 nothing changed",
                short(base),
                short(j.onto)
            ))
            .with_hint("`leep restack --abort` gives the restack up"));
        }
        j.copied.push((c, base));
        j.onto = base;
        j.left.remove(0);
    }
    // Else no resolution is recorded and no pick is waiting (another leep
    // gave it up): the commit is copied again, and stops again if it must.
    proceed(ctx, j)
}

/// Make the new ref at the last copy, once every copy is known to be on
/// the server, and move the working copy there.
fn publish(ctx: &mut Ctx, mut j: RestackState) -> Result<i32> {
    if j.copied.is_empty() {
        let notes = j.notes.clone();
        back_to_branch(ctx, &j)?;
        let mut msg = format!(
            "every commit of {}'s came out empty on {}; no ref was made",
            one_line(&j.branch),
            one_line(&j.target)
        );
        for n in &notes {
            msg.push_str("\n  ");
            msg.push_str(n);
        }
        return Err(CliError::nothing_to_do(msg));
    }
    let tip = j.publish.unwrap_or(j.onto);
    check_copies(ctx, &j, tip)?;
    if j.publish.is_none() {
        j.publish = Some(tip);
        ctx.wc.state.restack = Some(j.clone());
        ctx.wc.save_state()?;
    }
    pause_at("journal");
    let made = ctx.client.cas_ref(
        &j.name,
        &CasRefRequest {
            expected: None,
            new: Some(tip),
            ..CasRefRequest::default()
        },
    )?;
    if !made.ok {
        // Made by this restack before it was cut off, or by someone else.
        match ctx.client.get_ref(&j.name)?.target {
            Some(t) if t == tip => {}
            other => {
                return Err(CliError::conflict(format!(
                    "ref {} was made meanwhile{}; nothing was published",
                    one_line(&j.name),
                    other.map_or(String::new(), |t| format!(", at {}", short(t)))
                ))
                .with_hint(
                    "`leep restack --abort`, then `leep restack --as NAME` with a free name",
                ));
            }
        }
    }
    pause_at("created");
    ctx.wc.config.target_ref = j.name.clone();
    ctx.wc.save_config()?;
    if ctx.wc.state.base != Some(tip) {
        overlay::move_to(ctx, tip)?;
    }
    ctx.wc.state.restack = None;
    ctx.wc.save_state()?;
    if ctx.json {
        print_json(&serde_json::json!({
            "status": "restacked", "branch": j.branch, "branch_tip": j.branch_tip,
            "onto": j.target, "head": j.target_head, "name": j.name, "tip": tip,
            "copied": j.copied, "left_out": j.notes,
        }))?;
        return Ok(0);
    }
    outln!(
        "Restacked {} onto {} as {} at {} ({} copied); {} is unchanged",
        one_line(&j.branch),
        one_line(&j.target),
        one_line(&j.name),
        short(tip),
        plural(j.copied.len(), "commit"),
        one_line(&j.branch)
    );
    for n in &j.notes {
        outln!("  {n}");
    }
    outln!(
        "Reviews carry only to clean copies: `leep review status {}`.",
        short(tip)
    );
    outln!(
        "A pull request from {} stays there; open one from {} if you want one.",
        one_line(&j.branch),
        one_line(&j.name)
    );
    Ok(0)
}

/// Every copy must still be on the server before a ref names it: changeset
/// gc may have taken one made before a stop, and a ref must never hold a
/// history with a hole. One log page from the tip covers them all.
fn check_copies(ctx: &Ctx, j: &RestackState, tip: ChangesetId) -> Result<()> {
    let limit = u32::try_from(j.copied.len() + HAND_COMMITS * j.copied.len().min(4) + 1)
        .unwrap_or(u32::MAX);
    let log = ctx
        .client
        .log_summary(
            &tip,
            &LogQuery {
                limit: Some(limit),
                ..Default::default()
            },
        )
        .map_err(|e| gone(e, tip))?;
    let have: HashSet<ChangesetId> = log.entries.iter().map(|e| e.id).collect();
    match j.copied.iter().map(|(_, c)| *c).find(|c| !have.contains(c)) {
        Some(c) => Err(gone_error(c)),
        None => Ok(()),
    }
}

fn abort(ctx: &mut Ctx) -> Result<i32> {
    let Some(j) = ctx.wc.state.restack.clone() else {
        return Err(CliError::user("no restack is in progress here"));
    };
    // A ref made just before a cut-off stays: it is complete, and someone
    // may already use it.
    let made = match j.publish {
        Some(tip) => ctx.client.get_ref(&j.name)?.target == Some(tip),
        None => false,
    };
    let before = status(&ctx.wc).map(|s| s.entries.len()).unwrap_or(0);
    back_to_branch(ctx, &j)?;
    // Files the restack did not write are kept, so they are not counted.
    let discarded = before.saturating_sub(status(&ctx.wc).map(|s| s.entries.len()).unwrap_or(0));
    if ctx.json {
        print_json(&serde_json::json!({
            "status": "aborted", "operation": "restack", "branch": j.branch,
            "base": j.branch_tip, "discarded": discarded, "made": made.then_some(&j.name),
        }))?;
        return Ok(0);
    }
    outln!(
        "Gave up the restack of {}; the working copy is back on it at {} ({} discarded)",
        one_line(&j.branch),
        short(j.branch_tip),
        plural(discarded, "change")
    );
    if made {
        outln!(
            "{} was already made before the restack was cut off, and stays; `leep branch -D \
             {}` deletes it",
            one_line(&j.name),
            one_line(&j.name)
        );
    } else {
        outln!("No ref was made.");
    }
    Ok(0)
}

/// Put the working copy back on the branch's tip with the branch as its
/// target, and end the restack. Forced, as a cherry-pick's abort is: edits
/// made while resolving are what it throws away; files the restack did not
/// write stay. Each step can run again after a cut-off.
fn back_to_branch(ctx: &mut Ctx, j: &RestackState) -> Result<()> {
    if let Some(p) = ctx.wc.state.pick_in_progress.clone() {
        for path in &p.added {
            let abs = ctx.wc.abs_for_write(path)?;
            if abs.exists() {
                std::fs::remove_file(&abs)
                    .map_err(|e| CliError::user(format!("could not remove {path}: {e}")))?;
            }
        }
    }
    materialize(ctx, j.branch_tip, true)?;
    ctx.wc.config.target_ref = j.branch.clone();
    ctx.wc.save_config()?;
    ctx.wc.state.restack = None;
    ctx.wc.state.pick_in_progress = None;
    ctx.wc.save_state()?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use leep_core::Hash;

    fn id(n: u8) -> ChangesetId {
        ChangesetId(Hash::of_blob(&[n]))
    }

    fn entry(n: u8, parents: &[u8]) -> LogSummaryEntry {
        LogSummaryEntry {
            id: id(n),
            parents: parents.iter().map(|p| id(*p)).collect(),
            author: String::new(),
            timestamp: 0,
            message_first_line: format!("c{n}"),
            agent: Default::default(),
            files_changed: 1,
            generation: u64::from(n),
            root_tree: Hash::of_blob(&[100 + n]),
            path_at: None,
            renamed: None,
        }
    }

    #[test]
    fn below_follows_every_parent_within_the_branch_only() {
        // 1 <- 2 <- 4 (merge of 2 and 3) <- 5; 3's parent 9 is not above
        // the merge base.
        let log = [
            entry(5, &[4]),
            entry(4, &[2, 3]),
            entry(3, &[9]),
            entry(2, &[1]),
            entry(1, &[9]),
        ];
        let by_id: HashMap<ChangesetId, &LogSummaryEntry> = log.iter().map(|e| (e.id, e)).collect();
        let got = below(&by_id, id(4));
        let want: HashSet<ChangesetId> = [1, 2, 3, 4].map(id).into();
        assert_eq!(got, want);
        assert_eq!(below(&by_id, id(1)), HashSet::from([id(1)]));
    }

    fn plan(unconfirmed: bool) -> Plan {
        Plan {
            branch: "review/b".into(),
            tip: id(5),
            target: "main".into(),
            head: id(7),
            held: id(2),
            held_subject: "A: last".into(),
            taken: 2,
            how: "--after".into(),
            unconfirmed,
            copy: vec![id(3)],
            subjects: HashMap::new(),
            notes: vec![],
            name: "review/b-2".into(),
        }
    }

    #[test]
    fn every_run_says_what_it_takes_and_when_nothing_confirms_it() {
        let said = plan(false).said();
        assert_eq!(said.len(), 1);
        assert_eq!(
            said[0],
            format!(
                "Taking 2 commits of review/b as already on main, the newest {} (\"A: last\"), \
                 by --after",
                short(id(2))
            )
        );
        let said = plan(true).said();
        assert_eq!(said.len(), 2);
        assert!(
            said[1].starts_with("note: nothing on main confirms --after"),
            "{said:?}"
        );
    }

    #[test]
    fn the_stopped_target_is_no_ref_name_a_server_takes() {
        let j = RestackState {
            branch: "review/b".into(),
            branch_tip: id(5),
            target: "main".into(),
            target_head: id(7),
            name: "review/b-2".into(),
            left: vec![],
            copied: vec![],
            onto: id(7),
            notes: vec![],
            publish: None,
        };
        assert_eq!(j.stopped_target(), "restack:review/b-2");
        assert!(leep_core::refname::validate(&j.stopped_target()).is_err());
        // The journal survives a round trip, and a state without it loads.
        let s = serde_json::to_string(&j).unwrap();
        assert_eq!(serde_json::from_str::<RestackState>(&s).unwrap(), j);
        let st = serde_json::to_string(&crate::state::State::default()).unwrap();
        assert!(!st.contains("restack"), "{st}");
        let back: crate::state::State = serde_json::from_str(&st).unwrap();
        assert!(back.restack.is_none());
    }
}
