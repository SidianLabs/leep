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
use super::restore::{holds, on_disk, Seen};
use super::{print_answer, print_json, Ctx};
use crate::client::LogQuery;
use crate::error::{exit, CliError, ErrorKind, Result};
use crate::fmt::{one_line, plural, prose_line, short};
use crate::markers::Labels;
use crate::materialize::{materialize, materialize_listed, target_files};
use crate::overlay::{self, Keep, Pending};
use crate::stacked;
use crate::state::{Aborting, LeftBehind, PickState, RestackState, Taken, MAX_LEFT_BEHIND};
use crate::status::{status, Status};

/// The target when `--onto` is not given.
const TRUNK: &str = "main";
/// The most commits of the branch since its merge base with the target
/// that the plan reads.
const BRANCH_MAX: u64 = 10_000;
/// The most commits of the target since that merge base.
const TARGET_MAX: u64 = 10_000;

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
    /// With `--abort`: discard files too large to keep a copy of (over
    /// 64 MiB) without one; without it they stop the abort (ADR 0146).
    #[arg(long, requires = "abort")]
    pub discard_unkept: bool,
}

pub fn run(ctx: &mut Ctx, args: &RestackArgs) -> Result<i32> {
    if args.abort {
        return abort(ctx, args.discard_unkept);
    }
    if args.go_on {
        return go_on(ctx);
    }
    let plan = plan(ctx, args)?;
    // Under --json the notes still go to stderr: a script cannot miss
    // commits taken on a word nothing confirms.
    let lines = if ctx.json {
        plan.warnings()
    } else {
        plan.said()
    };
    for line in lines {
        eprintln!("{line}");
    }
    if args.dry_run {
        return dry_run(ctx, &plan);
    }
    let taken = plan.taken();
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
        taken: Some(taken),
        reverted_squash: plan.reverted.as_ref().map(|r| r.json()),
        stop_paths: std::collections::BTreeMap::new(),
        stop_kinds: Default::default(),
        resolved: Vec::new(),
        aborting: None,
        took_ignored: Vec::new(),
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
    /// The note `--force` adds when it took `--after` over what the target
    /// shows.
    forced: Option<String>,
    /// The branch's commits taken as on the target, newest first.
    taken_ids: Vec<ChangesetId>,
    /// The commits to copy, oldest first.
    copy: Vec<ChangesetId>,
    /// The target's revert of the squash that holds the lower ref's
    /// commits: the copies then lack those changes, so it is said.
    reverted: Option<crate::held_squash::RevertedSquash>,
    subjects: HashMap<ChangesetId, String>,
    /// What is left out, and why.
    notes: Vec<String>,
    name: String,
}

impl Plan {
    /// The lines every run prints first: what is taken as on the target,
    /// then [`Plan::warnings`].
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
        out.extend(self.warnings());
        out
    }

    /// The notes for commits taken on `--after` alone, or over what the
    /// target shows with `--force`.
    fn warnings(&self) -> Vec<String> {
        let mut out = Vec::new();
        if self.unconfirmed {
            out.push(format!(
                "note: nothing on {} confirms --after: it shows no squash that holds {}; \
                 the commits above are left out on your word",
                one_line(&self.target),
                short(self.held)
            ));
        }
        out.extend(self.forced.clone());
        if let Some(r) = &self.reverted {
            out.extend(r.restack_lines(&self.target, &self.name));
        }
        out
    }

    fn taken(&self) -> Taken {
        let listed = self.unconfirmed || self.forced.is_some();
        Taken {
            held: self.held,
            count: self.taken,
            how: self.how.clone(),
            confirmed: !self.unconfirmed,
            forced: self.forced.is_some(),
            ids: if listed {
                self.taken_ids.clone()
            } else {
                Vec::new()
            },
        }
    }
}

/// The paths an ignore rule matches that this restack's resolutions took
/// in (said on stderr as each was committed).
fn ignored_field(j: &RestackState, doc: &mut serde_json::Value) {
    if let (false, Some(m)) = (j.took_ignored.is_empty(), doc.as_object_mut()) {
        m.insert("ignored_paths".into(), serde_json::json!(j.took_ignored));
    }
}

/// The JSON fields that say what a run took as on the target.
fn taken_fields(t: Option<&Taken>, doc: &mut serde_json::Value) {
    let (Some(t), Some(map)) = (t, doc.as_object_mut()) else {
        return;
    };
    map.insert("held".into(), serde_json::json!(t.held));
    map.insert("taken".into(), serde_json::json!(t.count));
    map.insert("how".into(), serde_json::json!(t.how));
    map.insert("confirmed".into(), serde_json::json!(t.confirmed));
    map.insert("forced".into(), serde_json::json!(t.forced));
    if t.confirmed && !t.forced {
        return;
    }
    map.insert("taken_ids".into(), serde_json::json!(t.ids));
}

/// The ref a finished restack copied from, when `branch` is what it made
/// and this run asks for it again: the working copy was moved to it by
/// that restack, `--as` names it, no `--after` is given, and its copies
/// still sit right on the target's head (`base == head`). Anything less
/// is not certain, and the usual checks go on.
fn finished_here(
    ctx: &Ctx,
    args: &RestackArgs,
    branch: &str,
    base: ChangesetId,
    head: ChangesetId,
) -> Option<String> {
    let r = ctx.wc.state.restacked_from.as_ref()?;
    let asked = args.name.as_deref() == Some(branch) && args.after.is_none();
    if !(asked && r.branch == branch && base == head) {
        return None;
    }
    // The source got commits since (or its tip is not known): they are not
    // in the copies, so the usual checks go on.
    let tip = r.tip?;
    let now = ctx.client.get_ref(&r.from).ok()?.target;
    (now == Some(tip)).then(|| r.from.clone())
}

fn plan(ctx: &Ctx, args: &RestackArgs) -> Result<Plan> {
    ctx.require_clean()?;
    let client = &ctx.client;
    let branch = ctx.wc.config.target_ref.clone();
    let tip = ctx.wc.state.base.ok_or_else(|| {
        CliError::user("nothing to restack: this working copy has no commits yet")
    })?;
    super::squash_plan::check_at_branch_head(&ctx.remote(), &branch, tip)?;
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
    // The same restack run again after the first finished (or was cut off
    // just after it made the ref and moved here): said, when certain, in
    // place of asking which commits the target holds.
    if let Some(from) = finished_here(ctx, args, &branch, base, head) {
        return Err(CliError::nothing_to_do(format!(
            "{} is already the restack of {} onto {}: its copies sit right on {}'s head {}, \
             and this working copy is on it, at {}; nothing changed",
            one_line(&branch),
            one_line(&from),
            one_line(&target),
            one_line(&target),
            short(head),
            short(tip)
        ))
        .with_hint(format!("`leep log {}` lists the copies", one_line(&branch))));
    }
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
    // The base the server's merges count, as `leep merge` takes it.
    let counted = match found.bases.as_slice() {
        [b] if *b != base && by_id.contains_key(b) => Some(*b),
        _ => None,
    };
    if let [b] = found.bases.as_slice() {
        if *b != base && by_id.contains_key(b) {
            let by = match found.squash {
                Some(s) => format!("{}'s squash {}", one_line(&target), short(s)),
                None => format!("{}'s squashes", one_line(&target)),
            };
            seen.push((*b, by));
        }
    }
    // Paired as `leep merge` pairs, so that this takes what its refusal
    // names: only commits outside the counted base's history.
    let pair = stacked::find_pair_above(p.root_tree, &target_log, &branch_log, counted);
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
    // The rows know only squashes of the branch's own commits, not of
    // copies of them (a lower ref restacked, then squashed). The tree pairs
    // only outside the rows' history, so the two do not disagree: an equal
    // tree above where the rows end is the later squash, and one off their
    // line (the branch merged another ref the target holds) is held as
    // well as the rows' commit. Both are taken, as `leep merge` takes them.
    if let [rows, tree] = seen.as_slice() {
        let how = if below(tree.0).contains(&rows.0) {
            format!(
                "{}, above where by {} it ends ({})",
                tree.1,
                rows.1,
                short(rows.0)
            )
        } else {
            format!("{}, and by {} up to {}", tree.1, rows.1, short(rows.0))
        };
        seen = vec![(tree.0, how)];
    }
    let (held, how, unconfirmed, forced) = match &args.after {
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
            let mut forced = None;
            if let Some((d, by)) = seen.iter().find(|(h, _)| *h != a) {
                let (ba, bd) = (below(a), below(*d));
                let apart = ba.symmetric_difference(&bd).count();
                if args.force {
                    forced = Some(format!(
                        "note: --force: taking up to {} although by {by} {}'s squash ends at \
                         {}; {} of {} lie between the two",
                        short(a),
                        one_line(&target),
                        short(*d),
                        plural(apart, "commit"),
                        one_line(&branch)
                    ));
                } else {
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
            (a, how, !confirmed, forced)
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
                // As `leep merge` refuses it: above the rows' commit, the
                // trees cannot say how far the target holds the branch.
                ([one], stacked::Pair::Ambiguous) => {
                    return Err(cannot(format!(
                        "by {} it holds up to {}, and above that more than one of its commits \
                         has a tree equal to one on it",
                        one.1,
                        short(one.0)
                    )))
                }
                ([one], _) => (one.0, one.1.clone(), false, None),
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
    // The counted base is held too unless --after was taken over what the
    // target shows; at or below `held` it adds nothing.
    let also = counted.filter(|_| forced.is_none());
    let mut below_held = below(held);
    if let Some(c) = also {
        below_held.extend(below(c));
    }
    let (own, merges) = stacked::own_commits(&branch_log, &target_log, held, also);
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
                revert: crate::landed::RevertCheck::NotAsked,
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
    // The squashes that hold what the copies leave out: the one the rows
    // count, and one found by its tree. One log read (and a merge base)
    // each within the lookups' limit, as merge's; the first found is said.
    let mut squashes = Vec::new();
    if let (Some(c), Some(s)) = (counted, found.squash) {
        squashes.push((s, c));
    }
    if let stacked::Pair::One { squash, held } = pair {
        squashes.push((squash, held));
    }
    let budget = crate::held_squash::Budget::start();
    let reverted = squashes
        .into_iter()
        .filter(|(_, h)| squash_commit_left_out(&below(*h), &below_held, &on_target))
        .find_map(|(s, _)| {
            crate::held_squash::reverted_squash_of(&ctx.remote(), s, tip, head, budget)
        });
    let taken_ids = branch_log
        .iter()
        .map(|e| e.id)
        .filter(|c| below_held.contains(c))
        .collect();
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
        forced,
        taken_ids,
        copy,
        reverted,
        subjects,
        notes,
        name,
    })
}

/// Whether the copies leave out a commit the counted squash holds: one in
/// `counted` (its commits) that is taken as held and is not on the target.
/// With `--after ... --force` the commits taken may be none of them, and
/// then a revert of that squash takes nothing from the copies.
fn squash_commit_left_out(
    counted: &HashSet<ChangesetId>,
    taken: &HashSet<ChangesetId>,
    on_target: &HashSet<ChangesetId>,
) -> bool {
    counted
        .iter()
        .any(|c| taken.contains(c) && !on_target.contains(c))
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
        let mut doc = serde_json::json!({
            "status": "dry_run", "branch": plan.branch, "tip": plan.tip, "onto": plan.target,
            "head": plan.head, "name": plan.name, "copy": plan.copy, "left_out": plan.notes,
        });
        taken_fields(Some(&plan.taken()), &mut doc);
        if let Some(r) = &plan.reverted {
            doc["reverted_squash"] = r.json();
        }
        print_json(&doc)?;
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
    test_hook::reached(point);
    if cfg!(debug_assertions)
        && std::env::var("LEEP_DEBUG_RESTACK_PAUSE").ok().as_deref() == Some(point)
    {
        eprintln!("leep-restack: paused at {point}");
        loop {
            std::thread::sleep(std::time::Duration::from_secs(3600));
        }
    }
}

/// For tests that call restack in process: a point (as
/// `LEEP_DEBUG_RESTACK_PAUSE` names them) where it panics, as a kill there
/// would stop it, with what it wrote so far left on disk.
#[doc(hidden)]
pub mod test_hook {
    use std::cell::RefCell;

    thread_local! {
        static KILL_AT: RefCell<Option<String>> = const { RefCell::new(None) };
    }

    /// The message of the panic at the point.
    pub const KILLED: &str = "leep-restack: killed at the test's point";

    /// Panic at `point` on this thread from now on (`None`: nowhere).
    pub fn kill_at(point: Option<&str>) {
        KILL_AT.with(|k| *k.borrow_mut() = point.map(str::to_string));
    }

    pub(super) fn kill_point() -> Option<String> {
        KILL_AT.with(|k| k.borrow().clone())
    }

    pub(super) fn reached(point: &str) {
        if KILL_AT.with(|k| k.borrow().as_deref() == Some(point)) {
            KILL_AT.with(|k| *k.borrow_mut() = None);
            std::panic::panic_any(KILLED);
        }
    }
}

/// For the tests of what happens between a check and a write, in debug
/// builds only: `LEEP_DEBUG_RESTACK_WAIT=POINT` makes the command say
/// `leep-restack: waiting at POINT` on stderr and wait for a line on stdin.
fn wait_at(point: &str) {
    if cfg!(debug_assertions)
        && std::env::var("LEEP_DEBUG_RESTACK_WAIT").ok().as_deref() == Some(point)
    {
        eprintln!("leep-restack: waiting at {point}");
        let mut line = String::new();
        let _ = std::io::stdin().read_line(&mut line);
    }
}

/// For the crash tests, in debug builds only:
/// `LEEP_DEBUG_RESTACK_PAUSE=POINT:PATH` pauses as [`pause_at`] does just
/// before the write of `PATH` in the step `POINT`: `stop-moving` (the move to
/// the copy's base) or `stop-writing` (the conflict).
fn pause_at_write(point: &str) -> Option<crate::materialize::test_hook::Guard> {
    if let Some(at) = test_hook::kill_point() {
        let path = at.strip_prefix(point)?.strip_prefix(':')?.to_string();
        return Some(crate::materialize::test_hook::set(move |p| {
            if p == path {
                test_hook::reached(&at);
            }
        }));
    }
    if !cfg!(debug_assertions) {
        return None;
    }
    let said = std::env::var("LEEP_DEBUG_RESTACK_PAUSE").ok()?;
    let path = said.strip_prefix(point)?.strip_prefix(':')?.to_string();
    Some(crate::materialize::test_hook::set(move |p| {
        if p == path {
            pause_at(&said);
        }
    }))
}

/// The way on from a file in the way of a stop, once its journal is saved.
const STOP_AGAIN: &str = "`leep restack --continue`, or `leep restack --abort` to give up";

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
    mut j: RestackState,
    conflicts: Vec<Conflict>,
    clean: std::collections::BTreeMap<RepoPath, FileChange>,
) -> Result<i32> {
    let c = j.left[0];
    let picked = ctx.cache.changeset(&ctx.client, &c)?.changeset;
    // The journal and a target no server takes come first: from here on the
    // base may be a copy no ref holds.
    j.stop_paths.clear();
    j.stop_kinds.clear();
    ctx.wc.state.restack = Some(j.clone());
    ctx.wc.save_state()?;
    ctx.wc.config.target_ref = j.stopped_target();
    ctx.wc.save_config()?;
    pause_at("stop-journal");
    if ctx.wc.state.base != Some(j.onto) {
        let _pause = pause_at_write("stop-moving");
        overlay::move_to_then(ctx, j.onto, Some(STOP_AGAIN))?;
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
        overlay::Outside::Refuse,
    )?;
    plan.pending = Some(Pending::Pick(PickState {
        from: c,
        message: picked.message.clone(),
        revert: false,
        added: added_paths(&plan),
        // `overlay::apply` records every path it writes before the first.
        wrote: None,
        wrote_kinds: Default::default(),
        // Nothing to keep: a restack starts only in a clean working copy
        // (`require_clean` in `plan`), and each step starts where the last
        // one's commit left it clean.
        kept_aside: Vec::new(),
        temp: None,
        resolved: Vec::new(),
    }));
    // The journal is saved and the copy checked out: `leep restack` again
    // would be refused, so a file in the way names the way on.
    plan.again = Some(STOP_AGAIN);
    // Before the first write: what the stop writes is all that --abort may
    // throw away and --continue may commit.
    j.stop_paths = stop_paths(&plan);
    j.stop_kinds = overlay::written_kinds(&plan, &j.stop_paths);
    ctx.wc.state.restack = Some(j.clone());
    ctx.wc.save_state()?;
    let stats = {
        let _pause = pause_at_write("stop-writing");
        overlay::apply(ctx, &plan, None)?
    };
    if ctx.json {
        let mut doc = serde_json::json!({
            "status": "conflicts", "operation": "restack", "branch": j.branch,
            "name": j.name, "commit": c, "base": j.onto, "copied": j.copied.len(),
            "left": j.left.len(), "written": stats.written, "removed": stats.removed,
            "conflicts": plan.conflicts, "unmerged": plan.unmerged,
        });
        taken_fields(j.taken.as_ref(), &mut doc);
        ignored_field(&j, &mut doc);
        super::checkout::add_followed(&mut doc, &plan.followed);
        print_answer(&doc, exit::CONFLICT, &ctx.wc)?;
    } else {
        let left = plan.conflicts.len() + plan.unmerged.len();
        let what = if left == 0 {
            format!(
                "no conflicts left, {}, to check first",
                super::checkout::all_followed(&plan.followed)
            )
        } else {
            format!(
                "{} conflicting{}",
                plural(left, "file"),
                super::checkout::followed_count(&plan.followed)
            )
        };
        outln!(
            "Restack of {} stopped at {} (\"{}\"), {} of {}: {what}",
            one_line(&j.branch),
            short(c),
            prose_line(picked.message.lines().next().unwrap_or("")),
            j.copied.len() + 1,
            j.copied.len() + j.left.len(),
        );
        print_conflicts(&ctx.wc, &plan, c, &labels);
        if left == 0 {
            outln!(
                "{} No ref is made until the last copy.",
                super::checkout::nothing_left(
                    &plan.followed,
                    "`leep restack --continue`; `leep restack --abort` gives it up"
                )
            );
        } else {
            outln!(
                "Resolve them (`leep resolve PATH`), then `leep restack --continue`; `leep \
                 restack --abort` gives it up. No ref is made until the last copy."
            );
        }
    }
    Ok(exit::CONFLICT)
}

/// The paths a stop's plan writes or removes over its base, each with the
/// content it writes there (`None`: removed).
fn stop_paths(plan: &overlay::Plan) -> std::collections::BTreeMap<String, Option<leep_core::Hash>> {
    let mut out = std::collections::BTreeMap::new();
    for (p, w) in &plan.want {
        let same = plan
            .base_files
            .get(p)
            .is_some_and(|f| f.content == w.hash() && f.kind == w.kind());
        if !same {
            out.insert(p.clone(), Some(w.hash()));
        }
    }
    for p in plan.base_files.keys() {
        if !plan.want.contains_key(p) {
            out.insert(p.clone(), None);
        }
    }
    for p in plan.conflicts.iter().chain(&plan.unmerged) {
        if !out.contains_key(p) {
            out.insert(p.clone(), plan.want.get(p).map(|w| w.hash()));
        }
    }
    out
}

/// A stop cut off while it wrote its files: nothing records which are
/// whose, so the way on is `--abort`, which puts them back.
fn refuse_cut_off(ctx: &Ctx, j: &RestackState) -> Result<()> {
    if j.aborting.is_some() {
        return Err(CliError::user(
            "an abort of this restack was cut off, and part of the files may be back on the \
             branch already; --continue cannot go on from there, and nothing changed",
        )
        .with_hint("`leep restack --abort` runs the abort again to the end"));
    }
    if ctx.wc.state.overlaying.is_none() && ctx.wc.state.materializing.is_none() {
        return Ok(());
    }
    Err(CliError::user(
        "the restack was cut off while it wrote files, which may be a mix of before and \
         after; --continue cannot go on from them, and nothing changed",
    )
    .with_hint(format!(
        "`leep restack --abort` puts the files back as {} had them and gives the restack up; \
         then run `leep restack` again",
        one_line(&j.branch)
    )))
}

/// Refuse changes at paths neither the commit being copied nor the stop
/// touched: committing them would put them in the copy.
fn refuse_strays(ctx: &Ctx, j: &RestackState, c: ChangesetId, st: &Status) -> Result<()> {
    let picked = ctx.cache.changeset(&ctx.client, &c)?.changeset;
    let touched: HashSet<String> = picked
        .changes
        .keys()
        .map(|p| p.to_string())
        .chain(j.stop_paths.keys().cloned())
        .collect();
    let strays: Vec<&str> = st
        .entries
        .iter()
        .map(|e| e.path.as_str())
        .filter(|p| !touched.contains(*p))
        .collect();
    if strays.is_empty() {
        return Ok(());
    }
    Err(CliError::user(format!(
        "{} changed, but neither {} nor the restack touched {}; --continue would put {} in \
         the copy; nothing changed",
        strays.join(", "),
        short(c),
        if strays.len() == 1 { "it" } else { "them" },
        if strays.len() == 1 { "it" } else { "them" },
    ))
    .with_hint(
        "if they belong in the copy, `leep commit` them by hand; else move them out of the \
         folder or remove them (`leep restore PATH` puts a file back); then `leep restack \
         --continue`",
    ))
}

fn go_on(ctx: &mut Ctx) -> Result<i32> {
    let Some(mut j) = ctx.wc.state.restack.clone() else {
        return Err(CliError::user("no restack is in progress here"));
    };
    // First: an abort under way must not end in a published ref.
    refuse_cut_off(ctx, &j)?;
    // This run's output names what this run's resolution takes in.
    j.took_ignored.clear();
    if j.publish.is_some() {
        return publish(ctx, j);
    }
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
        refuse_strays(ctx, &j, c, &st)?;
        if st.is_clean() {
            ctx.wc.state.pick_in_progress = None;
            ctx.wc.save_state()?;
            j.notes
                .push(format!("{} left out: resolved to no change", short(c)));
            j.left.remove(0);
        } else {
            let (id, ignored) = super::commit::record(ctx, &CommitArgs::default())?;
            j.took_ignored.extend(ignored);
            if !ctx.json {
                outln!("committed {} (the resolution of {})", short(id), short(c));
            }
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
        let Some(made) = made_on(ctx, base, j.onto)? else {
            return Err(CliError::user(format!(
                "the working copy's base {} is not a commit made on the restack's copy {}; \
                 nothing changed",
                short(base),
                short(j.onto)
            ))
            .with_hint("`leep restack --abort` gives the restack up"));
        };
        j.resolved.extend(made.into_iter().rev());
        j.copied.push((c, base));
        j.onto = base;
        j.left.remove(0);
        j.stop_paths.clear();
        j.stop_kinds.clear();
    }
    // Else no resolution is recorded and no pick is waiting (another leep
    // gave it up): the commit is copied again, and stops again if it must.
    proceed(ctx, j)
}

/// A walk down a history, newest first.
struct Walked {
    entries: HashMap<ChangesetId, LogSummaryEntry>,
    /// Whether it got down to the commit it was walking to.
    reached: bool,
}

/// The most commits a walk from the working copy's base down to the start
/// of the copies reads: the copies and the commits made by hand on them.
const WALK_MAX: usize = 2 * BRANCH_MAX as usize;
const WALK_PAGE: usize = 256;

/// `from` and its history down to `to`, page by page, `first` on the first
/// page. A commit comes before its parents in the log, so once `to` is read
/// every commit above it is too.
fn walk_down(ctx: &Ctx, from: ChangesetId, to: ChangesetId, first: usize) -> Result<Walked> {
    walk_pages(to, first, |q| {
        ctx.client.log_summary(&from, q).map_err(|e| gone(e, from))
    })
}

/// [`walk_down`] over the pages `page` answers.
fn walk_pages(
    to: ChangesetId,
    first: usize,
    mut page: impl FnMut(&LogQuery) -> Result<leep_core::api::LogSummaryResponse>,
) -> Result<Walked> {
    let mut entries = HashMap::new();
    // Counted as received, not as kept: a server that pages over the same
    // entries again adds nothing to `entries`, and would be asked for ever.
    let mut seen = 0usize;
    let mut q = LogQuery {
        limit: Some(first.clamp(1, WALK_PAGE) as u32),
        ..Default::default()
    };
    loop {
        let page = page(&q)?;
        crate::client::moved_on(q.after.as_deref(), page.next.as_deref())?;
        seen += page.entries.len().max(1);
        for e in page.entries {
            let at = e.id == to;
            entries.insert(e.id, e);
            if at {
                return Ok(Walked {
                    entries,
                    reached: true,
                });
            }
        }
        match page.next {
            Some(next) if seen < WALK_MAX => {
                q.after = Some(next);
                q.limit = Some(WALK_PAGE as u32);
            }
            _ => {
                return Ok(Walked {
                    entries,
                    reached: false,
                })
            }
        }
    }
}

/// The commits from `top` down to `bottom`, `bottom` left out, newest
/// first, when each has one parent and the line reaches `bottom`.
fn made_on(ctx: &Ctx, top: ChangesetId, bottom: ChangesetId) -> Result<Option<Vec<ChangesetId>>> {
    let walked = walk_down(ctx, top, bottom, 66)?;
    if !walked.reached {
        return Ok(None);
    }
    let mut out = Vec::new();
    let mut cur = top;
    while cur != bottom {
        let Some(e) = walked.entries.get(&cur) else {
            return Ok(None);
        };
        match e.parents[..] {
            [p] => {
                out.push(cur);
                cur = p;
            }
            _ => return Ok(None),
        }
    }
    Ok(Some(out))
}

/// Make the new ref at the last copy, once every copy is known to be on
/// the server, and move the working copy there.
fn publish(ctx: &mut Ctx, mut j: RestackState) -> Result<i32> {
    if j.copied.is_empty() {
        let notes = j.notes.clone();
        leave_for_branch(ctx, &j)?;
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
    let req = CasRefRequest {
        expected: None,
        new: Some(tip),
        ..CasRefRequest::default()
    };
    // Its ref is made at a copy this restack made, which nobody else has:
    // found there, it is this restack's own (this run's, or an earlier
    // run's cut off after it).
    use super::branch::Wrote;
    let made = match super::branch::cas_or_look(ctx, &j.name, &req, true)? {
        Wrote::Answer(r) => r,
        Wrote::Found | Wrote::MaybeEarlier => {
            eprintln!(
                "note: the answer to making ref {} was lost; it stands at {}, a copy this \
                 restack made, so this goes on",
                one_line(&j.name),
                short(tip)
            );
            leep_core::api::CasRefResponse {
                ok: true,
                current: Some(tip),
            }
        }
        Wrote::Unsure(e, why) => {
            return Err(super::branch::unsure(
                e,
                why,
                &format!("every copy is made, and making ref {}", one_line(&j.name)),
                "`leep restack --continue` finishes it once the server answers: it looks at the \
                 ref and makes it only if it is not there",
            ));
        }
    };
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
        // The ref is made: `--continue` finishes moving there.
        overlay::move_to_then(
            ctx,
            tip,
            Some("`leep restack --continue` to finish moving there"),
        )?;
    }
    ctx.wc.state.restack = None;
    ctx.wc.state.restacked_from = Some(crate::state::RestackedFrom {
        branch: j.name.clone(),
        from: j.branch.clone(),
        tip: Some(j.branch_tip),
    });
    ctx.wc.save_state()?;
    follow_profile(ctx, tip);
    if ctx.json {
        let mut doc = serde_json::json!({
            "status": "restacked", "branch": j.branch, "branch_tip": j.branch_tip,
            "onto": j.target, "head": j.target_head, "name": j.name, "tip": tip,
            "copied": j.copied, "left_out": j.notes,
        });
        taken_fields(j.taken.as_ref(), &mut doc);
        if let Some(r) = &j.reverted_squash {
            doc["reverted_squash"] = r.clone();
        }
        ignored_field(&j, &mut doc);
        print_json(&doc)?;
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

/// A profile copy takes its profile as the restacked tip has it, as any
/// move does: the copies were made on the target's files with the list as
/// it was. The restack is done whatever happens here, so a refusal is said
/// as a warning; a write cut off part way is left for later commands to
/// name, as any other.
fn follow_profile(ctx: &mut Ctx, tip: ChangesetId) {
    if ctx.wc.config.profile.is_none() {
        return;
    }
    if let Err(e) = materialize(ctx, tip, false) {
        eprintln!(
            "warning: the restack is done, but this working copy did not take its profile \
             as {} has it: {}; `leep checkout @` tries again",
            short(tip),
            e.message()
        );
    }
}

/// Every copy must still be on the server before a ref names it: changeset
/// gc may have taken one made before a stop, and a ref must never hold a
/// history with a hole. The walk from the tip goes down to the start of
/// the copies, past any number of commits made by hand.
fn check_copies(ctx: &Ctx, j: &RestackState, tip: ChangesetId) -> Result<()> {
    let walked = walk_down(ctx, tip, j.target_head, j.copied.len() + 2)?;
    match j
        .copied
        .iter()
        .map(|(_, c)| *c)
        .find(|c| !walked.entries.contains_key(c))
    {
        Some(c) => Err(gone_error(c)),
        None => Ok(()),
    }
}

fn abort(ctx: &mut Ctx, discard_unkept: bool) -> Result<i32> {
    let Some(mut j) = ctx.wc.state.restack.clone() else {
        return Err(CliError::user("no restack is in progress here"));
    };
    // The server first: what going back writes, and what there is to say.
    // An abort run again after a cut-off says what the first run found.
    let listing = target_files(ctx, &j.branch_tip)?;
    let mut found = match j.aborting.clone() {
        Some(a) => a,
        None => {
            // A ref made just before a cut-off stays: it is complete, and
            // someone may already use it.
            let made = match j.publish {
                Some(tip) => ctx.client.get_ref(&j.name)?.target == Some(tip),
                None => false,
            };
            let branch_head = ctx.client.get_ref(&j.branch)?.target;
            let (kept, kept_tip) = kept_commits(ctx, &j)?;
            Aborting {
                kept,
                kept_tip,
                discarded: Vec::new(),
                branch_head,
                made,
            }
        }
    };
    let moving = match &ctx.wc.state.overlaying {
        Some(_) => Some(target_files(ctx, &j.onto)?),
        None => None,
    };
    // Then the disk, every path going back writes or removes.
    let look = look_back(ctx, &j, &listing, moving.as_ref())?;
    wait_at("abort-checked");
    if !look.refused.is_empty() {
        let st = &ctx.wc.state;
        let conflicted = !st.conflicts.is_empty() || !st.unresolved.is_empty();
        let cut = st.overlaying.is_some() || st.materializing.is_some();
        return Err(refusal(&j, &look.refused, conflicted, cut));
    }
    // A path to adopt that cannot be looked at, or that is not a file or
    // link, stops the abort here, before anything is written; only "not
    // found" means nothing is there.
    for p in &look.adopt {
        let Some(abs) = ctx.wc.abs_for_read(p) else {
            continue;
        };
        match std::fs::symlink_metadata(&abs) {
            Ok(md) if md.is_file() => {
                if let Err(e) = std::fs::File::open(&abs) {
                    return Err(crate::commands::restore::looking_at(p, e));
                }
            }
            Ok(md) if crate::status::is_recordable(&md) => {}
            Ok(md) => {
                return Err(CliError::user(format!(
                    "{} is {} where the branch has a file, so leep cannot take it back; \
                     nothing was written",
                    crate::fmt::one_line(p),
                    if md.is_dir() {
                        "a folder"
                    } else {
                        "neither a file nor a link"
                    },
                ))
                .with_hint("move it aside, then run `leep restack --abort` again"));
            }
            Err(e) if crate::status::is_absent(&e) => {}
            Err(e) => return Err(crate::commands::restore::looking_at(p, e)),
        }
    }
    // A copy of what going back throws away, before anything is recorded
    // or written (ADR 0146). Each path is looked at again just before its
    // write, so one changed since the copy stops the abort there.
    let throws: Vec<(&str, crate::saved::Did)> = look
        .put_back
        .iter()
        .filter(|(_, seen)| seen.is_some())
        .map(|(p, _)| {
            let did = match ctx.wc.state.files.contains_key(p) {
                true => crate::saved::Did::Overwrote,
                false => crate::saved::Did::Deleted,
            };
            (p.as_str(), did)
        })
        .collect();
    let saved = crate::saved::keep_first(
        &ctx.wc.root,
        &crate::saved::Keeping {
            command: "restack --abort",
            base: ctx.wc.state.base,
            target: Some(j.branch_tip),
            paths: throws,
            in_use: Vec::new(),
        },
        crate::saved::Unkept::Refuse("--discard-unkept"),
        discard_unkept,
    )?;
    // One save before the first write: from here `--continue` refuses, a
    // kill leaves an abort that runs again to the end, and the commits kept
    // are where `leep branch --left` finds them.
    // Run again after a cut-off, it names what the earlier run threw away
    // and what this one throws away, an edit made since included.
    let mut all: std::collections::BTreeSet<String> = found.discarded.drain(..).collect();
    all.extend(look.discarded.iter().cloned());
    found.discarded = all.into_iter().collect();
    j.aborting = Some(found.clone());
    ctx.wc.state.restack = Some(j.clone());
    if let Some(tip) = found.kept_tip {
        let list = &mut ctx.wc.state.left_behind;
        list.retain(|l| l.id != tip);
        list.insert(
            0,
            LeftBehind {
                id: tip,
                target_ref: j.name.clone(),
                timestamp: crate::snapshot::now_secs(),
                held: false,
                unsettled: false,
            },
        );
        list.truncate(MAX_LEFT_BEHIND);
    }
    ctx.wc.save_state()?;
    pause_at("abort-saved");
    put_back(ctx, &look.put_back)?;
    pause_at("abort-removed");
    for p in &look.adopt {
        let Some(abs) = ctx.wc.abs_for_read(p) else {
            continue;
        };
        let md = match std::fs::symlink_metadata(&abs) {
            Ok(md) => md,
            Err(e) if crate::status::is_absent(&e) => continue,
            Err(e) => return Err(crate::commands::restore::looking_at(p, e)),
        };
        let mut now = crate::status::scan_file(&abs, &md, None)?;
        let seen = Seen {
            content: now.content,
            kind: now.kind,
        };
        if let Some(f) = listing.get(p) {
            if holds(Some(seen), Some((f.content, Some(f.kind)))) {
                // Where the file system keeps no modes, the branch's kind.
                now.kind = f.kind;
                ctx.wc.state.files.insert(p.clone(), now);
            }
        }
    }
    for p in &look.adopt_gone {
        ctx.wc.state.files.remove(p);
    }
    let st = &mut ctx.wc.state;
    // A going back that was cut off is not resumed as such, since a resumed
    // checkout refuses every edit, the ones going back keeps too: what it
    // wrote and removed is in the record now, so it runs again as the first.
    if st.materializing == Some(j.branch_tip) {
        st.materializing = None;
        st.materializing_for = None;
    }
    st.overlaying = None;
    st.pick_in_progress = None;
    st.conflicts.clear();
    st.unresolved.clear();
    st.sides.clear();
    ctx.wc.save_state()?;
    // Not forced: it looks at each file again just before it writes or
    // removes it, so an edit made since the look above stops it.
    {
        let _pause = pause_at_write("abort-materialize");
        materialize_listed(ctx, j.branch_tip, listing, false).map_err(|e| {
            e.with_hint(format!(
                "nothing of yours was written over; put the file back as it was or move it out, \
                 then `leep restack --abort` again to go back to {}",
                one_line(&j.branch)
            ))
        })?;
    }
    pause_at("abort-materialized");
    ctx.wc.config.target_ref = j.branch.clone();
    ctx.wc.save_config()?;
    ctx.wc.state.restack = None;
    ctx.wc.save_state()?;
    let Aborting {
        kept,
        kept_tip,
        discarded,
        branch_head,
        made,
    } = found;
    if ctx.json {
        let mut out = serde_json::json!({
            "status": "aborted", "operation": "restack", "branch": j.branch,
            "base": j.branch_tip, "branch_head": branch_head,
            "discarded": discarded.len(), "discarded_paths": discarded,
            "kept": kept, "kept_tip": kept_tip, "made": made.then_some(&j.name),
        });
        if saved.entry.is_some() || !saved.not_kept.is_empty() {
            out["saved"] = saved.json();
        }
        print_json(&out)?;
        return Ok(0);
    }
    outln!(
        "Gave up the restack of {}; the working copy is back on it at {} ({} discarded{})",
        one_line(&j.branch),
        short(j.branch_tip),
        plural(discarded.len(), "change"),
        if discarded.is_empty() {
            String::new()
        } else {
            format!(": {}", discarded.join(", "))
        }
    );
    match branch_head {
        None => outln!(
            "{} was deleted meanwhile; the files are those of its old tip {}, and `leep \
             branch {} {}` makes it again",
            one_line(&j.branch),
            short(j.branch_tip),
            one_line(&j.branch),
            j.branch_tip
        ),
        Some(h) if h != j.branch_tip => outln!(
            "{} moved meanwhile to {}; the files are those of its old tip {}, and `leep sync` \
             brings them up to it",
            one_line(&j.branch),
            short(h),
            short(j.branch_tip)
        ),
        Some(_) => {}
    }
    if let Some(tip) = kept_tip {
        outln!(
            "Kept on the server, on no ref: {} made while it was stopped ({}); `leep branch \
             NAME {}` keeps them, `leep branch --left` lists them",
            plural(kept.len(), "commit"),
            kept.iter()
                .map(|c| short(*c))
                .collect::<Vec<_>>()
                .join(", "),
            tip
        );
    }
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
    if let Some(line) = saved.line() {
        outln!("{line}");
    }
    Ok(0)
}

/// What [`look_back`] found.
struct Look {
    /// Paths to put back as the stop's base (or a commit made on it) has
    /// them, or to remove where it has none, each with what was on disk.
    put_back: Vec<(String, Option<Seen>)>,
    /// Of those, the restack's own writes, with any edits made to them:
    /// what `--abort` says it throws away.
    discarded: Vec<String>,
    /// Changes going back would overwrite or remove that are not the
    /// restack's.
    refused: Vec<(String, Refused)>,
    /// Paths that already hold what the branch has where the record says
    /// otherwise (the stop wrote the branch's version): recorded as they
    /// are, so that going back finds what it expects there.
    adopt: Vec<String>,
    /// Paths the branch lacks and the disk too, where the record has a file
    /// (a cut-off run of going back removed it): dropped from the record.
    adopt_gone: Vec<String>,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Refused {
    /// A file of the user's where the branch has one.
    InTheWay,
    /// An edit of a file the stop's base has.
    Edited,
}

/// Look at the disk, not at status (which leaves out ignored files), at
/// every path that going back to the branch's tip writes or removes, and
/// sort each into what is the restack's to throw away, what loses nothing,
/// and what is the user's. A path is the stop's own once the stop was
/// written in full (its pick is recorded and no write is cut off), or when it holds what the stop
/// writes there; a path a cut-off move was writing, when it holds what the
/// move writes. On a file system that folds case, a path is read through
/// whatever spelling the file has.
fn look_back(
    ctx: &Ctx,
    j: &RestackState,
    listing: &std::collections::BTreeMap<String, leep_core::api::FileInfo>,
    moving: Option<&std::collections::BTreeMap<String, leep_core::api::FileInfo>>,
) -> Result<Look> {
    let st = &ctx.wc.state;
    // The pick is recorded before the stop's first write, so it says the
    // stop was written in full only when no write is cut off.
    let written = st.overlaying.is_none()
        && st
            .pick_in_progress
            .as_ref()
            .is_some_and(|p| j.left.first() == Some(&p.from));
    let added: HashSet<&str> = st
        .pick_in_progress
        .iter()
        .flat_map(|p| p.added.iter().map(String::as_str))
        .collect();
    let cut: HashSet<&str> = st
        .overlaying
        .iter()
        .flat_map(|o| o.paths.iter().map(String::as_str))
        .collect();
    let mut paths: std::collections::BTreeSet<String> = j.stop_paths.keys().cloned().collect();
    paths.extend(added.iter().map(|p| p.to_string()));
    paths.extend(cut.iter().map(|p| p.to_string()));
    for (p, f) in listing {
        if st.files.get(p).map(|r| (r.content, r.kind)) != Some((f.content, f.kind)) {
            paths.insert(p.clone());
        }
    }
    paths.extend(
        st.files
            .keys()
            .filter(|p| !listing.contains_key(*p))
            .cloned(),
    );
    let mut look = Look {
        put_back: Vec::new(),
        discarded: Vec::new(),
        refused: Vec::new(),
        adopt: Vec::new(),
        adopt_gone: Vec::new(),
    };
    for p in paths {
        // Content and kind: a mode change alone is an edit too.
        let rec = st.files.get(&p).map(|f| (f.content, Some(f.kind)));
        let want = listing.get(&p).map(|f| (f.content, Some(f.kind)));
        let disk = on_disk(&ctx.wc, &p)?;
        if disk == Some(Seen::DIR) {
            // A folder is the user's, never the stop's: it is in the way
            // wherever going back writes or removes a file.
            if want.is_some() || rec.is_some() {
                look.refused.push((p, Refused::InTheWay));
            }
            continue;
        }
        if holds(disk, want) {
            if !holds(disk, rec) {
                match disk {
                    Some(_) => look.adopt.push(p),
                    None => look.adopt_gone.push(p),
                }
            }
            continue;
        }
        let stop_writes = j.stop_paths.get(&p);
        let kind = j.stop_kinds.get(&p).copied();
        let ours = (written && (stop_writes.is_some() || added.contains(p.as_str())))
            || stop_writes.is_some_and(|h| holds(disk, h.map(|h| (h, kind))))
            || (cut.contains(p.as_str())
                && moving
                    .is_some_and(|m| holds(disk, m.get(&p).map(|f| (f.content, Some(f.kind))))));
        if ours {
            if !holds(disk, rec) {
                look.put_back.push((p.clone(), disk));
                look.discarded.push(p);
            }
            continue;
        }
        if holds(disk, rec) {
            // As the stop's base or a commit made on it has it.
            continue;
        }
        if rec.is_some() && rec == want {
            // Going back leaves it alone: the edit stays.
            continue;
        }
        if disk.is_none() && rec.is_some() {
            // Deleted: going back brings the branch's version, and nothing
            // of the user's is lost.
            look.put_back.push((p, disk));
            continue;
        }
        if rec.is_none() && want.is_none() {
            // A new file of the user's that the branch lacks: kept.
            continue;
        }
        let why = if rec.is_none() {
            Refused::InTheWay
        } else {
            Refused::Edited
        };
        look.refused.push((p, why));
    }
    Ok(look)
}

/// Put each path back as the working copy's base has it, or remove it where
/// the base has none. Every blob is fetched before the first write, and each
/// path is looked at again just before it is written: one changed since
/// [`look_back`] stops it.
fn put_back(ctx: &mut Ctx, paths: &[(String, Option<Seen>)]) -> Result<()> {
    for (p, _) in paths {
        if let Some(f) = ctx.wc.state.files.get(p) {
            crate::materialize::fetch_file(ctx, p, &f.content)?;
        }
    }
    let tmp = crate::materialize::tmp_dir(&ctx.wc.root);
    let result = (|| -> Result<()> {
        for (p, seen) in paths {
            let abs = ctx.wc.abs_for_write(p)?;
            if on_disk(&ctx.wc, p)? != *seen {
                return Err(CliError::user(format!(
                    "{p} changed since --abort looked at it; it was not written over"
                ))
                .with_hint("`leep restack --abort` again looks at it anew"));
            }
            match ctx.wc.state.files.get(p).cloned() {
                Some(f) => {
                    let data = ctx.cache.get(&f.content).ok_or_else(|| {
                        CliError::server(format!("blob {} vanished from the cache", f.content))
                    })?;
                    crate::materialize::write_file(&tmp, &abs, &data, f.kind)?;
                    let mtime = crate::status::mtime_ns(&std::fs::symlink_metadata(&abs)?);
                    if let Some(s) = ctx.wc.state.files.get_mut(p) {
                        s.mtime_ns = mtime;
                    }
                }
                None => {
                    crate::materialize::remove_file(&ctx.wc.root, &abs)?;
                }
            }
        }
        Ok(())
    })();
    let saved = ctx.wc.save_state();
    result?;
    saved
}

/// The refusal of an abort that would overwrite or remove the user's work,
/// with the way past it for each kind of change.
/// `cut`: a write was cut off, so `leep restore` and `leep commit` refuse
/// too, and deleting the file is the way to drop an edit.
fn refusal(
    j: &RestackState,
    refused: &[(String, Refused)],
    conflicted: bool,
    cut: bool,
) -> CliError {
    let of = |why: Refused| -> Vec<&str> {
        refused
            .iter()
            .filter(|(_, w)| *w == why)
            .map(|(p, _)| p.as_str())
            .collect()
    };
    let (in_way, edited) = (of(Refused::InTheWay), of(Refused::Edited));
    let mut hints = Vec::new();
    if !in_way.is_empty() {
        hints.push(format!(
            "move {} out of the folder (going back to {} writes or removes a file there)",
            in_way.join(" "),
            one_line(&j.branch)
        ));
    }
    if !edited.is_empty() {
        let (them, one) = if edited.len() == 1 {
            ("it", true)
        } else {
            ("them", false)
        };
        // A commit is a way only once the stop's conflicts are resolved.
        let commit = if conflicted || cut {
            String::new()
        } else {
            format!(", or `leep commit` {them} and --abort names the commit")
        };
        let drop = if cut {
            format!("delete {them}")
        } else {
            format!("`leep restore {}`", edited.join(" "))
        };
        hints.push(format!(
            "move {} out of the folder to keep {them}, or {drop} to drop {}{commit}",
            edited.join(" "),
            if one { "the edit" } else { "the edits" }
        ));
    }
    let all: Vec<&str> = refused.iter().map(|(p, _)| p.as_str()).collect();
    CliError::user(format!(
        "going back to {} at {} would overwrite or remove {}, which the restack did not \
         write; nothing changed",
        one_line(&j.branch),
        short(j.branch_tip),
        all.join(", ")
    ))
    .with_hint(format!(
        "{}; then `leep restack --abort` again",
        hints.join("; ")
    ))
}

/// Whether `rev` names one of a stopped restack's copies or a commit made
/// on them: no ref may hold those before the restack publishes them.
pub fn on_a_copy(ctx: &Ctx, rev: &str) -> Result<bool> {
    let Some(j) = &ctx.wc.state.restack else {
        return Ok(false);
    };
    let id = ctx.remote().resolve(rev)?;
    if j.copied.iter().any(|(_, c)| *c == id)
        || j.resolved.contains(&id)
        || (id == j.onto && j.onto != j.target_head)
    {
        return Ok(true);
    }
    let Some(base) = ctx.wc.state.base else {
        return Ok(false);
    };
    if base == j.target_head || base == j.branch_tip || base == j.onto {
        return Ok(false);
    }
    if id == base {
        return Ok(true);
    }
    Ok(made_on(ctx, base, j.onto)?.is_some_and(|m| m.contains(&id)))
}

/// The commits made while the restack was stopped, oldest first: the
/// resolutions it copied and the commits made by hand on the last copy;
/// and the newest commit that holds them all.
fn kept_commits(ctx: &Ctx, j: &RestackState) -> Result<(Vec<ChangesetId>, Option<ChangesetId>)> {
    let mut kept = j.resolved.clone();
    let mut tip = (!kept.is_empty()).then_some(j.onto);
    let Some(base) = ctx.wc.state.base else {
        return Ok((kept, tip));
    };
    let copy = j.copied.iter().any(|(_, c)| *c == base);
    if base == j.onto || base == j.branch_tip || base == j.target_head || copy {
        return Ok((kept, tip));
    }
    match made_on(ctx, base, j.onto)? {
        Some(made) if !made.is_empty() => kept.extend(made.into_iter().rev()),
        Some(_) => {}
        // Not on the copies as a line: name the base, which holds them.
        None => kept.push(base),
    }
    tip = Some(base);
    Ok((kept, tip))
}

/// Back on the branch's tip with the branch as the target, when every
/// commit came out empty: the working copy is clean, on the target or the
/// branch.
fn leave_for_branch(ctx: &mut Ctx, j: &RestackState) -> Result<()> {
    materialize(ctx, j.branch_tip, false)?;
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

    /// A walk stops on pages that repeat, though the entries they send are
    /// all known already and the cursor moves: A, B, A, B, ...
    #[test]
    fn a_walk_down_stops_on_pages_that_repeat() {
        let calls = std::cell::Cell::new(0);
        let walked = walk_pages(id(200), 1, |q| {
            calls.set(calls.get() + 1);
            assert!(calls.get() < 2 * WALK_MAX, "asked for ever");
            let (n, next) = if q.after.as_deref() == Some("a") {
                (2, "b")
            } else {
                (1, "a")
            };
            Ok(leep_core::api::LogSummaryResponse {
                entries: vec![entry(n, &[])],
                next: Some(next.into()),
                answered_at: None,
                behind: None,
            })
        })
        .unwrap();
        assert!(!walked.reached);
        assert_eq!(walked.entries.len(), 2);
        assert!(calls.get() <= WALK_MAX + 1, "{}", calls.get());

        // A page that answers the cursor it was asked with stops at once.
        let err = walk_pages(id(200), 1, |q| {
            Ok(leep_core::api::LogSummaryResponse {
                entries: vec![entry(1, &[])],
                next: Some(q.after.clone().unwrap_or_else(|| "a".into())),
                answered_at: None,
                behind: None,
            })
        })
        .err()
        .expect("stopped");
        assert!(err.to_string().contains("(a)"), "{err}");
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

    #[test]
    fn the_note_needs_a_squash_commit_left_out() {
        let set = |ns: &[u8]| -> HashSet<ChangesetId> { ns.iter().map(|n| id(*n)).collect() };
        // The squash holds 1 and 2. Taken (left out) 1 and 2, or with
        // --after 1 --force just 1: a commit it holds is left out.
        assert!(squash_commit_left_out(
            &set(&[1, 2]),
            &set(&[1, 2, 3]),
            &set(&[])
        ));
        assert!(squash_commit_left_out(&set(&[1, 2]), &set(&[1]), &set(&[])));
        // With --force on a commit outside it (3), none of them is taken:
        // the copies hold 1 and 2, so a revert of the squash takes nothing.
        assert!(!squash_commit_left_out(
            &set(&[1, 2]),
            &set(&[3]),
            &set(&[])
        ));
        // A commit the target has as it is was not left out by the copies.
        assert!(!squash_commit_left_out(
            &set(&[1, 2]),
            &set(&[1, 2]),
            &set(&[1, 2])
        ));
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
            forced: None,
            taken_ids: vec![id(2), id(1)],
            copy: vec![id(3)],
            reverted: None,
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
    fn the_ids_taken_are_listed_only_when_nothing_or_force_took_them() {
        let t = plan(false).taken();
        assert!(t.confirmed && !t.forced && t.ids.is_empty(), "{t:?}");
        let mut doc = serde_json::json!({});
        taken_fields(Some(&t), &mut doc);
        assert!(doc.get("taken_ids").is_none(), "{doc}");
        assert_eq!(doc["taken"], 2);
        let t = plan(true).taken();
        assert_eq!(t.ids, vec![id(2), id(1)]);
        let mut p = plan(false);
        p.forced = Some("note: --force: taking up to it".into());
        let t = p.taken();
        assert!(t.forced && t.ids.len() == 2, "{t:?}");
        assert_eq!(
            p.warnings(),
            vec!["note: --force: taking up to it".to_string()]
        );
        let mut doc = serde_json::json!({});
        taken_fields(Some(&t), &mut doc);
        assert_eq!(doc["taken_ids"].as_array().map(Vec::len), Some(2), "{doc}");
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
            taken: None,
            reverted_squash: None,
            stop_paths: std::collections::BTreeMap::new(),
            stop_kinds: Default::default(),
            resolved: vec![],
            aborting: None,
            took_ignored: Vec::new(),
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
