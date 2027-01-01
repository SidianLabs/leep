//! `leep land`.

use std::collections::BTreeMap;
use std::time::{Duration, Instant};

use clap::Args;
use leep_core::api::{
    error_code, Conflict, LandId, LandRequest, LandResponse, ReviewStatusResponse, SessionEntry,
    FEATURE_LAND_ID,
};
use leep_core::changeset::{EXTRA_AGENT_SESSION, EXTRA_REBASED_FROM};
use leep_core::outln;
use leep_core::refname::MISSING_REF_MARKER;
use leep_core::review::NEEDS_REVIEW_MARKER;
use leep_core::signature::NOT_SIGNED_MARKER;
use leep_core::{ChangesetId, FileChange, FileKind, RepoPath};

use super::{print_answer, print_json, Ctx};
use crate::client::LogQuery;
use crate::client::{new_land_id, LandReply};
use crate::error::{exit, CliError, Delivery, ErrorKind, Result, Unsure};
use crate::fmt::{one_line, plural, short};
use crate::markers::{explain, Labels};
use crate::materialize::{materialize, target_files};
use crate::overlay;
use crate::state::{PendingLand, ResolvingLand, WorkCopy};
use crate::status::{status, Status};

#[derive(Args, Debug)]
pub struct LandArgs {
    /// Ref to land on (default: the working copy's target ref).
    #[arg(long = "ref")]
    pub target_ref: Option<String>,
    /// Create the ref if it does not exist. Without it, landing onto a
    /// missing ref fails (exit 4), so a typo cannot make a branch; only the
    /// first land onto `main` of an empty repository creates it unasked.
    #[arg(long)]
    pub create: bool,
    /// Ask the server what this land would answer now, and land, store and
    /// move nothing: exit 0 when it would land (or has nothing to land), 5
    /// on a conflict, 1 when it would be refused. With `--squash`, the
    /// squash is made here and sent, not stored.
    #[arg(long)]
    pub check: bool,
}

/// With `land.require-ref` on, refuse a land that does not name its ref.
/// Called by the command line, not by [`run`], so the caller's environment
/// and user config do not reach code that uses `run` directly.
pub fn check_ref_named(wc: &WorkCopy, args: &LandArgs) -> Result<()> {
    if args.target_ref.is_some() {
        return Ok(());
    }
    let (on, source) = super::config::require_ref(Some(wc))?;
    if !on {
        return Ok(());
    }
    let target = &wc.config.target_ref;
    Err(CliError::user(format!(
        "this land does not name its ref, and land.require-ref is on (from {source})"
    ))
    .with_hint(format!(
        "the working copy's target is {target}: `leep land --ref {target}` lands there"
    )))
}

/// The refusal of a plain land while the last switch is known to have failed.
pub(super) fn refuse_after_failed_switch(wanted: &str, target: &str) -> CliError {
    CliError::user(format!(
        "the last switch, to {wanted}, failed, so this would land on {target}"
    ))
    .with_hint(format!(
        "retry `leep switch {wanted}`, or name the ref if you mean it: `leep land --ref {target}`"
    ))
}

/// The refusal of a plain land from a copy that a squash of `branch` moved
/// to `target`: the next work would land on the target unreviewed.
pub(super) fn refuse_after_squash(branch: &str, target: &str) -> CliError {
    CliError::user(format!(
        "this working copy moved to {target} when {branch} was squashed onto it, so this \
         would land on {target}"
    ))
    .with_hint(format!(
        "name the ref once if you mean it: `leep land --ref {target}`, or settle it with \
         `leep switch {target}`; `leep switch {branch}` goes back"
    ))
}

/// The answer as `--json` prints it, with the ref added: the server's answer
/// does not name it.
pub(super) fn land_json(resp: &LandResponse, target_ref: &str) -> Result<serde_json::Value> {
    let mut v = serde_json::to_value(resp)?;
    v["target_ref"] = target_ref.into();
    Ok(v)
}

pub fn run(ctx: &mut Ctx, args: &LandArgs) -> Result<i32> {
    // The move after a land that was cut off: finished, and nothing sent.
    if let Some(code) = super::checkout::finish_cut_off(ctx, "land")? {
        return Ok(code);
    }
    match (&args.target_ref, &ctx.wc.state.failed_switch) {
        (None, Some(wanted)) => {
            return Err(refuse_after_failed_switch(
                wanted,
                &ctx.wc.config.target_ref,
            ));
        }
        // Naming the target confirms it. Naming another ref does not: the
        // next plain land would still go to the old target.
        (Some(named), Some(_)) if *named == ctx.wc.config.target_ref => {
            ctx.wc.state.failed_switch = None;
            ctx.wc.save_state()?;
        }
        _ => {}
    }
    match (&args.target_ref, &ctx.wc.state.squashed_from) {
        (None, Some(branch)) => {
            return Err(refuse_after_squash(branch, &ctx.wc.config.target_ref));
        }
        (Some(named), Some(_)) if *named == ctx.wc.config.target_ref => {
            ctx.wc.state.squashed_from = None;
            ctx.wc.save_state()?;
        }
        _ => {}
    }
    ctx.refuse_in_progress()?;
    let base = ctx.wc.state.base.ok_or_else(|| {
        CliError::user("nothing to land: this working copy has no commits yet")
            .with_hint("record your changes first: `leep commit -m \"what and why\"`")
    })?;
    let st = status(&ctx.wc)?;
    st.refuse_conflicts()?;
    let target_ref = args
        .target_ref
        .clone()
        .unwrap_or_else(|| ctx.wc.config.target_ref.clone());
    let dirty = !st.is_clean();
    if dirty {
        refuse_if_only_uncommitted(ctx, base, &target_ref)?;
    }
    if !ctx.json {
        eprintln!("landing {} on {target_ref}", short(base));
        if dirty {
            eprintln!("{}", not_landing_line(&st));
        }
    }
    if args.create && !ctx.json {
        if let Some(w) = unrelated_land(ctx, base, &target_ref) {
            eprintln!("warning: {w}");
        }
    }
    let (reply, created) = match land_creating(ctx, base, &target_ref, args.create) {
        Ok(r) => r,
        Err(e) => {
            let found = conflicts_too(ctx, &e, base, &target_ref);
            let e = review_guidance(ctx, e, &target_ref);
            let hint = fix_first_hint(&target_ref, &ctx.wc.config.target_ref);
            return refused_with(ctx, e, found, &short(base), &target_ref, &hint);
        }
    };
    let resp = reply.answer.clone();
    if created {
        eprintln!("created ref {target_ref}");
    }
    if let (true, LandResponse::Conflicts { conflicts, .. }) = (dirty, &resp) {
        return Err(conflict_while_dirty(&st, conflicts, &target_ref));
    }
    // The land is done; moving the working copy to it can take a while,
    // and its reads are not cut short, so say so before they start.
    if let LandResponse::Landed {
        landed,
        rebased: true,
        ..
    } = &resp
    {
        if !ctx.json && (!dirty || *landed != base) {
            eprintln!("{}", moving_line(*landed, &target_ref));
        }
    }
    let carried = match &resp {
        LandResponse::Landed {
            landed,
            rebased: true,
            ..
        } if dirty && *landed != base => Some(carry(ctx, &st, *landed, &target_ref)),
        _ => None,
    };
    // Kept, not returned: the land is done whatever happens here.
    let moved = match &resp {
        LandResponse::Landed {
            landed,
            rebased: true,
            ..
        } if !dirty => {
            crate::materialize::run_for("land", None);
            materialize(ctx, *landed, false).map(|_| ())
        }
        _ => Ok(()),
    };
    // Only output from here on: the reads share one limit, so a server that
    // stopped answering cannot hold up a land that is done.
    let whole = matches!(resp, LandResponse::Landed { .. }).then(|| {
        let bounded = ctx.client.until(Instant::now() + EXTRAS_WITHIN);
        std::mem::replace(&mut ctx.client, bounded)
    });
    // The stack members the server says it left out, exactly those, so a
    // change the target reverted since is not taken as landed (ADR 0135).
    let skipped = match (&resp, &reply.skipped) {
        (LandResponse::Landed { landed, .. }, Some(list)) if !list.is_empty() => {
            crate::skipped_land::named(ctx, *landed, list)
        }
        _ => Vec::new(),
    };
    let nothing_new = reply.moved == Some(false);
    // A conflict answer is printed only after its conflicts are written
    // into the working copy (below): if writing them fails, `--json` prints
    // just that error, not the answer and then the error.
    if ctx.json && matches!(resp, LandResponse::Landed { .. }) {
        let mut v = land_json(&resp, &target_ref)?;
        // The server's fields as they came; a revert found here has its own.
        if let Some(moved) = reply.moved {
            v["moved"] = moved.into();
        }
        if let Some(raw) = &reply.raw_skipped {
            v["skipped"] = raw.clone();
        }
        let reverts: Vec<serde_json::Value> = skipped
            .iter()
            .filter_map(|n| {
                let r = n.standing_revert()?;
                Some(serde_json::json!({"changeset": n.skip.changeset, "reverted_by": r}))
            })
            .collect();
        if !reverts.is_empty() {
            v["skipped_reverted_by"] = reverts.into();
        }
        if dirty {
            v["uncommitted"] = uncommitted_json(&st, carried.as_ref());
        }
        if let Err(e) = &moved {
            v["working_copy_error"] = e.to_string().into();
        }
        print_json(&v)?;
    }
    match resp {
        LandResponse::Landed {
            landed,
            rebased,
            attempts,
        } => {
            if ctx.wc.state.resolving.take().is_some() {
                ctx.wc.save_state()?;
            }
            if !ctx.json {
                // The head it was replayed onto, and what the copy changes,
                // best effort.
                let client = ctx.client.for_an_extra();
                let copy = (rebased && landed != base)
                    .then(|| ctx.cache.changeset(&client, &landed).ok())
                    .flatten();
                let onto = copy
                    .as_ref()
                    .and_then(|info| info.changeset.parents.first().copied());
                let change = copy.as_ref().and_then(|c| {
                    let orig = ctx.cache.changeset(&client, &base).ok()?;
                    Some(copy_change(base, &orig.changeset, &c.changeset))
                });
                let mut unshown = Vec::new();
                if rebased && landed != base {
                    match (&copy, &change) {
                        (None, _) => unshown.push("which head it was replayed onto"),
                        (Some(_), None) => unshown.push("what the copy changes"),
                        _ => {}
                    }
                }
                let elsewhere = matches!(change, Some(CopyChange::Elsewhere));
                let mut lines =
                    landed_lines(landed, base, rebased, &target_ref, attempts, onto, change);
                if nothing_new {
                    lines.clear();
                } else if elsewhere && !skipped.is_empty() {
                    // The lines below say it, member by member.
                    lines.truncate(1);
                }
                lines.extend(skipped.iter().map(|s| s.line(&target_ref)));
                if nothing_new {
                    lines.push(crate::skipped_land::nothing_new_line(&target_ref));
                    if landed != base && ctx.wc.state.base == Some(landed) {
                        lines.push(crate::skipped_land::followed_line(&target_ref, landed));
                    }
                }
                for line in lines {
                    outln!("{line}");
                }
                if let Some(Ok(plan)) = &carried {
                    outln!("Your uncommitted changes were carried over.");
                    for f in &plan.followed {
                        outln!("{}", super::checkout::followed_line(f));
                    }
                    super::checkout::report_conflicts(
                        &ctx.wc,
                        landed,
                        &plan.conflicts,
                        &plan.unmerged,
                        &target_ref,
                        &plan.sides,
                    );
                }
                match session_line(ctx, base, landed, reply.session_ended) {
                    Ok(Some(line)) => outln!("{line}"),
                    Ok(None) => {}
                    Err(Unread) => unshown.push("whether it ended your session"),
                }
                if let Some(line) = unshown_line(&unshown) {
                    eprintln!("{line}");
                }
                if let Some(line) = still_targets_line(&ctx.wc.config.target_ref, &target_ref) {
                    eprintln!("{line}");
                }
            }
            // The land is done and cannot be taken back, so this is a
            // warning: a failure would read as "it did not land".
            if let Some(Err(e)) = &carried {
                warn(not_carried_text(e, base, landed));
            }
            if let Err(e) = &moved {
                warn(not_moved_text(e, base, landed));
            }
            if let Some(whole) = whole {
                ctx.client = whole;
            }
            Ok(0)
        }
        LandResponse::Conflicts {
            onto,
            conflicts,
            clean,
        } => {
            let from = landed_stack(ctx, base, onto);
            let message = replaced_message(ctx, &from);
            let resolving = ResolvingLand {
                from,
                target_ref: target_ref.clone(),
                onto,
                message,
            };
            // Recorded by the overlay's last save, with the files and any
            // sparse record: a stop between two saves cannot lose it.
            let (unmerged, followed) = rebase_locally(ctx, &resolving, &conflicts, &clean)
                .map_err(|e| not_rebased(e, onto, &target_ref, base))?;
            // No conflicting path: the stack lands only as one changeset.
            let whole_stack = conflicts.is_empty();
            // A followed conflict is no longer one: its change is at the
            // new path.
            let conflicts: Vec<Conflict> = conflicts
                .into_iter()
                .filter(|c| !followed.iter().any(|f| f.path == c.path.as_str()))
                .collect();
            if ctx.json {
                let resp = LandResponse::Conflicts {
                    onto,
                    conflicts,
                    clean,
                };
                let mut v = land_json(&resp, &target_ref)?;
                if whole_stack {
                    v["whole_stack"] = serde_json::Value::Bool(true);
                }
                super::checkout::add_followed(&mut v, &followed);
                print_answer(&v, exit::CONFLICT, &ctx.wc)?;
                return Ok(exit::CONFLICT);
            }
            if whole_stack {
                let known = ctx
                    .wc
                    .state
                    .resolving
                    .as_ref()
                    .is_some_and(|r| r.message.is_some());
                outln!(
                    "{}",
                    whole_stack_text(&resolving_names(ctx), onto, &target_ref, clean.len(), known)
                );
                return Ok(exit::CONFLICT);
            }
            if !ctx.json {
                // Reviews come up only where the target asks for them; a
                // server that does not say is taken to. Asked once and
                // briefly: the files are written, and this is only words.
                let reviewed = ctx
                    .client
                    .review_status_once(&base, &target_ref, crate::client::NOTICE_TIMEOUT)
                    .map_or(true, |st| st.review_required != Some(false));
                if conflicts.is_empty() && !followed.is_empty() {
                    outln!(
                        "Not landed yet: {}, to check first",
                        super::checkout::all_followed(&followed)
                    );
                } else {
                    outln!(
                        "Cannot land cleanly: {} conflict{} against {} on {target_ref}{}",
                        conflicts.len(),
                        if conflicts.len() == 1 { "" } else { "s" },
                        short(onto),
                        super::checkout::followed_count(&followed)
                    );
                }
                for f in &followed {
                    outln!("{}", super::checkout::followed_line(f));
                }
                for c in &conflicts {
                    let note = if unmerged.contains(&c.path.to_string()) {
                        super::checkout::with_deleted_words(
                            ctx.wc.state.sides.get(c.path.as_str()),
                            c.path.as_str(),
                            super::checkout::into_works(
                                &ctx.wc,
                                ctx.wc.state.sides.get(c.path.as_str()),
                                &[&ctx.wc.state.conflicts, &ctx.wc.state.unresolved],
                            ),
                            super::checkout::other_side_note(&short(onto), c.path.as_str()),
                        )
                    } else if c
                        .merged_with_markers
                        .as_deref()
                        .is_some_and(crate::markers::only_insertions)
                    {
                        // ADR 0089's union: say so, or the author reads
                        // both sides to find out keeping both is right.
                        format!(
                            "markers written; both sides added lines here; keeping both \
                             (one side's lines first){}",
                            if reviewed {
                                " carries the review"
                            } else {
                                " is the usual answer"
                            }
                        )
                    } else {
                        "markers written".to_string()
                    };
                    let note = match mode_conflict(c) {
                        Some(m) => format!("{note}; {m}"),
                        None => note,
                    };
                    outln!("{}", super::checkout::conflict_line(c.path.as_str(), &note));
                }
                if conflicts.len() > unmerged.len() {
                    outln!("{}", explain(&Labels::landed(&target_ref)));
                }
                let commit = if ctx
                    .wc
                    .state
                    .resolving
                    .as_ref()
                    .is_some_and(|r| r.message.is_some())
                {
                    "`leep commit` (its message by default)"
                } else {
                    "`leep commit -m MESSAGE`"
                };
                let replaced = resolving_names(ctx);
                if conflicts.is_empty() {
                    outln!(
                        "Your working copy is now on {} with your changes applied.\n{}\n\
                         The commit records that it replaces {replaced} (`leep.rebased_from`).",
                        short(onto),
                        super::checkout::nothing_left(
                            &followed,
                            &format!("run {commit} and `leep land`")
                        ),
                    );
                } else {
                    outln!(
                    "Your working copy is now on {} with your changes applied.\n\
                     Resolve the conflicts (`leep resolve PATH` once chosen, or `leep resolve --ours|--theirs PATH` to take one side whole), then run {commit} and `leep land`.\n\
                     The commit records that it replaces {replaced} (`leep.rebased_from`).",
                    short(onto),
                );
                }
                if reviewed {
                    outln!(
                        "Reviews of {replaced} carry only where your resolution is its change \
                         rebased onto {} (ADR 0089); other paths need review again.",
                        short(onto),
                    );
                }
            }
            Ok(exit::CONFLICT)
        }
    }
}

/// A conflict answer with no conflicting path: a changeset of the stack
/// clashes with the head alone while the stack merges as a whole. The server
/// lands no single copy of the top that would carry every member's change
/// under its message; the author commits the whole stack's change instead.
fn whole_stack_text(
    replaced: &str,
    onto: ChangesetId,
    target_ref: &str,
    files: usize,
    message_known: bool,
) -> String {
    let commit = if message_known {
        "`leep commit` (its message by default)"
    } else {
        "`leep commit -m MESSAGE`"
    };
    format!(
        "Cannot land your stack one changeset at a time on {target_ref}: one of them clashes \
         with {onto} on its own, though together they merge cleanly.\n\
         Your working copy is now on {onto} with the stack's combined change applied ({}).\n\
         Check it with `leep diff`, then run {commit} and `leep land` to land it as one \
         changeset. The commit records that it replaces {replaced} (`leep.rebased_from`).",
        plural(files, "file"),
        onto = short(onto),
    )
}

/// Landing nothing while files are uncommitted means the commit was
/// forgotten. "Landed" would then be true of the base and false of the work.
pub(super) fn refuse_if_only_uncommitted(
    ctx: &Ctx,
    base: ChangesetId,
    target_ref: &str,
) -> Result<()> {
    // A land that got no answer may have put the base there itself; sending
    // it again is how its answer is found.
    let resending = ctx
        .wc
        .state
        .pending_land
        .as_ref()
        .is_some_and(|p| p.changeset == base && p.target_ref == target_ref);
    if resending {
        return Ok(());
    }
    let Some(head) = ctx.client.get_ref(target_ref)?.target else {
        return Ok(());
    };
    if head != base && !overlay::contained_in(ctx, base, head)? {
        return Ok(());
    }
    Err(CliError::user(format!(
        "nothing to land: {} is already on {target_ref}, and your changes are uncommitted; \
         a land sends only commits",
        short(base)
    ))
    .with_hint(
        "`leep status` lists them; `leep commit -m \"what and why\"` records them, \
         then `leep land` again",
    ))
}

/// Most uncommitted files a message names before it only counts them.
const MAX_NAMED: usize = 5;

/// Escaped: the names are other people's text, printed for a person.
fn named<'a>(paths: impl ExactSizeIterator<Item = &'a str>) -> String {
    let n = paths.len();
    let mut out = paths
        .take(MAX_NAMED)
        .map(one_line)
        .collect::<Vec<_>>()
        .join(", ");
    if n > MAX_NAMED {
        out.push_str(&format!(" and {} more", n - MAX_NAMED));
    }
    out
}

pub(super) fn not_landing_line(st: &Status) -> String {
    format!(
        "not landing {}: {}",
        plural(st.entries.len(), "uncommitted change"),
        named(st.entries.iter().map(|e| e.path.as_str()))
    )
}

/// A conflicted land rewrites the working copy with markers to resolve, and
/// the commit that follows would take the uncommitted files along. Nothing
/// has landed, so leave everything as it is.
fn conflict_while_dirty(st: &Status, conflicts: &[Conflict], target_ref: &str) -> CliError {
    let what = if conflicts.is_empty() {
        "a changeset of your stack clashes with it on its own, so the stack lands only as one \
         changeset you commit"
            .to_string()
    } else {
        format!(
            "conflicts in {}",
            named(conflicts.iter().map(|c| c.path.as_str()))
        )
    };
    CliError::conflict(format!(
        "cannot land cleanly on {target_ref}: {what}. Nothing landed and no file was \
         changed, because resolving them here would mix in your uncommitted changes ({})",
        named(st.entries.iter().map(|e| e.path.as_str()))
    ))
    .with_hint(
        "`leep stash` sets them aside (or `leep commit` records them), then `leep land` again \
         writes the conflicts to resolve; `leep stash pop` brings them back",
    )
}

/// Move the uncommitted changes onto `landed`, the server's rebased copy of
/// the base, as `sync` does.
fn carry(
    ctx: &mut Ctx,
    st: &Status,
    landed: ChangesetId,
    target_ref: &str,
) -> Result<overlay::Plan> {
    let snapshot = crate::snapshot::create(ctx, st, "leep: land snapshot".into(), "land")?;
    let plan = overlay::plan(ctx, snapshot, landed, &Labels::landed(target_ref))?;
    let resume = crate::state::Resume {
        by: "land".into(),
        to: landed,
        snapshot,
        labels: target_ref.to_string(),
    };
    overlay::apply_carry(ctx, &plan, st, resume).map_err(|e| {
        if e.left_partly() {
            overlay::left_part_way(e, st, &plan, snapshot, "land")
        } else {
            e
        }
    })?;
    Ok(plan)
}

pub(super) fn uncommitted_json(
    st: &Status,
    carried: Option<&Result<overlay::Plan>>,
) -> serde_json::Value {
    let paths: Vec<&str> = st.entries.iter().map(|e| e.path.as_str()).collect();
    let (conflicts, unmerged, error) = match carried {
        Some(Ok(p)) => (&p.conflicts[..], &p.unmerged[..], None),
        Some(Err(e)) => (&[][..], &[][..], Some(e.to_string())),
        None => (&[][..], &[][..], None),
    };
    let mut v = serde_json::json!({
        "paths": paths, "conflicts": conflicts, "unmerged": unmerged, "error": error,
    });
    if let Some(Ok(p)) = carried {
        super::checkout::add_followed(&mut v, &p.followed);
    }
    v
}

/// The warnings `land` printed on this thread, for tests that follow
/// them as a user would.
#[doc(hidden)]
pub mod test_hook {
    use std::cell::RefCell;

    thread_local! {
        static WARNED: RefCell<Vec<String>> = const { RefCell::new(Vec::new()) };
    }

    /// The warnings printed since the last call.
    pub fn take_warnings() -> Vec<String> {
        WARNED.with(|w| std::mem::take(&mut *w.borrow_mut()))
    }

    pub(super) fn warned(text: &str) {
        WARNED.with(|w| w.borrow_mut().push(text.to_string()));
    }
}

/// Print a warning after a land that is done.
fn warn(text: String) {
    eprintln!("{text}");
    test_hook::warned(&text);
}

fn not_carried_text(e: &CliError, base: ChangesetId, landed: ChangesetId) -> String {
    if e.left_partly() {
        // Not as it was: [`overlay::left_part_way`] says what is where.
        return format!(
            "warning: it landed, but your uncommitted changes could not be moved onto {}: {e}\n\
             The working copy is on {}, but not all of what the move wrote could be put back.\n\
             hint: {}",
            short(landed),
            short(base),
            e.hint().unwrap_or_default()
        );
    }
    format!(
        "warning: it landed, but your uncommitted changes could not be moved onto {}: {e}\n\
         The working copy is still on {} with your changes. To move it: `leep stash`, \
         `leep checkout {landed}`, `leep stash pop`",
        short(landed),
        short(base)
    )
}

/// A conflict answer whose local rebase failed. `rebase_locally` fetches
/// every blob before its first write and puts back what it wrote when it
/// stops, so the working copy is on the stack again: say that nothing
/// landed and which stack it is, after the error's own words.
fn not_rebased(e: CliError, onto: ChangesetId, target_ref: &str, stack: ChangesetId) -> CliError {
    let where_ = if e.left_partly() {
        format!(
            "not all of what was written could be put back, as said above; your stack is {stack}"
        )
    } else {
        format!("the working copy is back on your stack, {stack}")
    };
    let mine = format!(
        "nothing landed: the stack conflicts with {} on {target_ref}, and the conflicts \
         could not be written into the working copy; {where_}; run `leep land` again",
        short(onto)
    );
    let hint = match e.hint() {
        Some(h) => format!("{mine}; {h}"),
        None => mine,
    };
    e.with_hint(hint)
}

fn not_moved_text(e: &CliError, base: ChangesetId, landed: ChangesetId) -> String {
    format!(
        "warning: it landed, but the working copy could not move to {}: {e}\n\
         The working copy is still on {}. To move it: `leep checkout {landed}`",
        short(landed),
        short(base)
    )
}

/// What a server's copy changes, next to what the original changed itself.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) enum CopyChange {
    /// Only paths the original changed: the change replayed as it was.
    Same,
    /// Nothing: the head already had it.
    Empty,
    /// Also these paths, which the original did not change: the copy holds
    /// more than the original (an older server landed a whole stack as one
    /// copy of its top).
    More(Vec<String>),
    /// The head is no copy of the original: the server skipped it, as its
    /// own copy had landed before (`leep rebase` of a branch whose changes
    /// were on it), and landed only what was below it.
    Elsewhere,
}

pub(crate) fn copy_change(
    base: ChangesetId,
    orig: &leep_core::Changeset,
    copy: &leep_core::Changeset,
) -> CopyChange {
    let base_text = base.to_string();
    if copy.extra.get(EXTRA_REBASED_FROM) != Some(&base_text) {
        return CopyChange::Elsewhere;
    }
    if copy.changes.is_empty() {
        return CopyChange::Empty;
    }
    let more: Vec<String> = copy
        .changes
        .keys()
        .filter(|p| !orig.changes.contains_key(*p))
        .map(|p| p.to_string())
        .collect();
    if more.is_empty() {
        CopyChange::Same
    } else {
        CopyChange::More(more)
    }
}

/// What a successful land says. A server-side rebase gives the copy a new
/// id, and a second line says what the rebase did: replayed the change
/// cleanly onto `onto`, the head it found, so the change is the reviewed
/// one and the original's reviews count (the land policy judged it). That
/// the change is unchanged is said only when `change` shows it: a copy that
/// also changes other paths holds more than this changeset.
fn landed_lines(
    landed: ChangesetId,
    base: ChangesetId,
    rebased: bool,
    target_ref: &str,
    attempts: u32,
    onto: Option<ChangesetId>,
    change: Option<CopyChange>,
) -> Vec<String> {
    // The full id: scripts and agents pass it on (review requests, checks,
    // notes), and a short one can become ambiguous later.
    let mut out = vec![format!(
        "Landed {landed} on {target_ref}{} ({attempts} attempt{})",
        if rebased && landed == base {
            " (rebased)"
        } else {
            ""
        },
        if attempts == 1 { "" } else { "s" },
    )];
    if rebased && landed != base {
        let onto = onto.map_or_else(|| format!("the head of {target_ref}"), short);
        let (from, landed_short) = (short(base), short(landed));
        out.push(match change {
            Some(CopyChange::Same) => format!(
                "rebased from {from} onto {onto}: your changes are unchanged (a clean rebase by \
                 the server), so reviews of {from} count"
            ),
            Some(CopyChange::Empty) => format!(
                "rebased from {from} onto {onto}: {onto} already had your changes, so the copy \
                 changes nothing"
            ),
            Some(CopyChange::More(paths)) => format!(
                "rebased from {from} onto {onto}: the copy also changes {} that {from} does not \
                 (the server merged the changesets below {from} into it); check it with \
                 `leep show {landed_short}`",
                named(paths.iter().map(String::as_str))
            ),
            Some(CopyChange::Elsewhere) => format!(
                "{from} was already on {target_ref} (the server's copy of it landed before), so \
                 it did not land again; what {target_ref} lacked from below it landed as its own \
                 changesets, and {target_ref} is now at {landed_short}"
            ),
            None => format!(
                "rebased from {from} onto {onto} by the server; the land policy judged {from}"
            ),
        });
    }
    out
}

/// After `land --ref R` onto a ref other than the working copy's own,
/// what a plain `leep land` will do next: newcomers took the working copy
/// to follow R, and `leep status` still said `target main`.
fn still_targets_line(wc_target: &str, landed_on: &str) -> Option<String> {
    (!wc_target.is_empty() && wc_target != landed_on).then(|| {
        format!(
            "This working copy still targets {wc_target}: a plain `leep land` lands there. \
             `leep land --ref {landed_on}` lands on {landed_on} again; `leep switch {landed_on}` \
             makes it the working copy's target."
        )
    })
}

/// How long the reads that only add to the output of a land that is done
/// may take, all together.
pub(super) const EXTRAS_WITHIN: Duration = Duration::from_secs(10);

/// A read for the output of a land that is done did not come back.
#[derive(Debug, PartialEq, Eq)]
pub(super) struct Unread;

/// Said on stderr as soon as a land is known to be done, before the working
/// copy moves to it.
pub(super) fn moving_line(landed: ChangesetId, target: &str) -> String {
    format!(
        "landed {} on {target}; now bringing the working copy to it",
        short(landed)
    )
}

/// Said when reads for the output of a land that is done did not come back:
/// the land stands, only these parts of its report are missing.
pub(super) fn unshown_line(unshown: &[&str]) -> Option<String> {
    (!unshown.is_empty()).then(|| {
        format!(
            "note: the land is done, but the server did not answer in time (or answered \
             with an error), so this leaves out {}",
            unshown.join(" and ")
        )
    })
}

/// What a land of `base` as `landed` did to the session `base` records:
/// nothing to say when the server answered that it ended none.
pub(super) fn session_line(
    ctx: &Ctx,
    base: ChangesetId,
    landed: ChangesetId,
    ended: Option<bool>,
) -> std::result::Result<Option<String>, Unread> {
    if ended == Some(false) {
        return Ok(None);
    }
    let Some(key) = landed_session(ctx, base)? else {
        return Ok(None);
    };
    Ok(session_of(ctx, &key)?.and_then(|s| session_ended_line(&s, base, landed)))
}

/// The agent session the landed commit records: the server ends that
/// session when its newest commit lands (ADR 0095).
fn landed_session(ctx: &Ctx, base: ChangesetId) -> std::result::Result<Option<String>, Unread> {
    let client = ctx.client.for_an_extra();
    let info = ctx.cache.changeset(&client, &base).map_err(|_| Unread)?;
    Ok(info
        .changeset
        .extra
        .get(EXTRA_AGENT_SESSION)
        .filter(|k| !k.is_empty())
        .cloned())
}

/// The caller's session of `key` as the server has it now: `None` from a
/// server without sessions too.
fn session_of(ctx: &Ctx, key: &str) -> std::result::Result<Option<SessionEntry>, Unread> {
    let query = [
        ("mine", "true".into()),
        ("session", key.to_string()),
        ("all", "true".into()),
        ("limit", "1".into()),
    ];
    match ctx.client.for_an_extra().sessions(&query) {
        Ok(page) => Ok(page.sessions.into_iter().next()),
        Err(e) if e.kind() == ErrorKind::NotFound => Ok(None),
        Err(_) => Err(Unread),
    }
}

/// Said after a land that ended the lander's session, which would
/// otherwise end silently: its claims stop warning anyone. The server ends
/// it just after answering the land, when the landed commit is its newest,
/// so a live session whose head is that commit counts as ended too.
fn session_ended_line(s: &SessionEntry, base: ChangesetId, landed: ChangesetId) -> Option<String> {
    let ending = s.ended.is_none() && s.head == Some(base);
    if !ending && s.landed_as != Some(landed) {
        return None;
    }
    let key = one_line(&s.session);
    Some(if s.origin == "inferred" {
        format!("Session {key} ends with this land; your next commit starts it again")
    } else {
        format!(
            "Session {key} ends with this land: others no longer see its scope or claims. \
             Still working? Run `leep session start` again; what you leave out is kept"
        )
    })
}

/// The changeset a `needs review` refusal names (`changeset <id> needs
/// review: ...`), for the hint's commands.
fn refused_changeset(message: &str) -> Option<ChangesetId> {
    let rest = message.split("changeset ").nth(1)?;
    let (id, after) = rest.split_once(' ')?;
    if !after.starts_with(NEEDS_REVIEW_MARKER) {
        return None;
    }
    id.parse().ok()
}

/// Most changesets a land's stack is followed back through for
/// `leep.rebased_from`; the server bounds its rebase chains the same way.
const MAX_STACK: usize = 64;

/// The changesets landing `base` tried to add, newest first: its
/// first-parent chain down to the generation of its merge base with `onto`.
/// Best effort, from one merge-base call and one summary log: on any error,
/// just `base`.
fn landed_stack(ctx: &Ctx, base: ChangesetId, onto: ChangesetId) -> Vec<ChangesetId> {
    let q = LogQuery {
        limit: Some(MAX_STACK as u32 + 1),
        ..LogQuery::default()
    };
    let (Ok(fork), Ok(log)) = (
        ctx.client.merge_base(&base, &onto),
        ctx.client.log_summary(&base, &q),
    ) else {
        return vec![base];
    };
    let by_id: BTreeMap<ChangesetId, _> = log.entries.iter().map(|e| (e.id, e)).collect();
    let floor = match fork.base {
        Some(f) => match by_id.get(&f) {
            Some(e) => e.generation,
            None => match ctx.cache.changeset(&ctx.client, &f) {
                Ok(info) => info.generation,
                Err(_) => return vec![base],
            },
        },
        None => 0,
    };
    let mut out = Vec::new();
    let mut cur = by_id.get(&base);
    while let Some(e) = cur {
        if e.generation <= floor || out.len() == MAX_STACK {
            break;
        }
        out.push(e.id);
        cur = e.parents.first().and_then(|p| by_id.get(p));
    }
    if out.is_empty() {
        out.push(base);
    }
    out
}

/// The message the resolution commit defaults to: the replaced changeset's,
/// when the land replaces just one. A stack of several has no one message
/// to reuse. Best effort: `None` when it cannot be read.
fn replaced_message(ctx: &Ctx, from: &[ChangesetId]) -> Option<String> {
    match from {
        [one] => ctx
            .cache
            .changeset(&ctx.client, one)
            .ok()
            .map(|info| info.changeset.message),
        _ => None,
    }
}

/// The changesets a conflicted land replaces, for the report.
fn resolving_names(ctx: &Ctx) -> String {
    let from = ctx
        .wc
        .state
        .resolving
        .as_ref()
        .map_or(&[][..], |r| &r.from[..]);
    match from {
        [one] => short(*one),
        many => format!(
            "{} changesets ({})",
            many.len(),
            many.iter()
                .map(|id| short(*id))
                .collect::<Vec<_>>()
                .join(", ")
        ),
    }
}

/// Before `--create` makes `target_ref`: when `base` shares no history
/// with `main` (a working copy started on a ref that did not exist), the
/// new ref holds only what was committed there. Said once more, after
/// `leep init`'s warning. Best effort: nothing when a look-up fails.
fn unrelated_land(ctx: &Ctx, base: ChangesetId, target_ref: &str) -> Option<String> {
    let main = super::clone::DEFAULT_REF;
    if target_ref == main || ctx.client.get_ref(target_ref).ok()?.target.is_some() {
        return None;
    }
    let head = ctx.client.get_ref(main).ok()?.target?;
    if ctx.client.merge_base(&base, &head).ok()?.base.is_some() {
        return None;
    }
    Some(format!(
        "{} has no history in common with {main}, so {} will hold only the files committed \
         in this working copy, none of {main}'s. (Next time, a branch made with `leep switch \
         -c NAME` in a working copy of {main} starts from {main}.)",
        short(base),
        crate::fmt::one_line(target_ref)
    ))
}

/// Land, creating the ref only if asked to or if this is the first land onto
/// `main` of an empty repository (ADR 0036). Returns whether the ref was
/// created.
pub(super) fn land_creating(
    ctx: &mut Ctx,
    base: ChangesetId,
    target_ref: &str,
    create: bool,
) -> Result<(LandReply, bool)> {
    let before = ctx
        .wc
        .state
        .pending_land
        .as_ref()
        .map(|p| p.land_id.clone());
    let squash = ctx
        .wc
        .state
        .pending_squash
        .as_ref()
        .is_some_and(|s| s.changeset == base && s.target_ref == target_ref);
    let land_id = match pending_land_id(ctx, base, target_ref) {
        Ok(id) => id,
        // Before anything was sent (the server's features could not be
        // read, say a refused connection): an id still kept says so.
        Err(e) => {
            let kept = ctx.wc.state.pending_land.as_ref().is_some_and(|p| {
                p.changeset == base
                    && p.target_ref == target_ref
                    && before.as_ref() == Some(&p.land_id)
            });
            return Err(if kept {
                still_kept_hint(e, base, target_ref, squash)
            } else {
                e
            });
        }
    };
    // Kept by an earlier run whose land may have been carried out.
    let kept = before.as_ref() == Some(&land_id);
    let land = |create: bool| {
        let r = ctx.client.land_reply_resending(&LandRequest {
            changeset: base,
            target_ref: target_ref.to_string(),
            create: Some(create),
            land_id: Some(land_id.clone()),
        });
        r.map_err(|e| hint_policy(e, target_ref))
    };
    let result = match land_creating_with(ctx, target_ref, create, land) {
        Ok(r) => Ok(r),
        Err(LandFailed::Land(e)) => Err(e),
        // Nothing of this run may have been carried out: as when nothing
        // was sent, only an id an earlier run left stays.
        Err(LandFailed::Read(e)) => {
            if !kept {
                ctx.wc.state.pending_land = None;
                ctx.wc.save_state()?;
                return Err(e);
            }
            return Err(still_kept_hint(e, base, target_ref, squash));
        }
    };
    // An answer ends this land. An error keeps its id whenever the land may
    // have been carried out, so the next `leep land` resends it under it.
    if !result.as_ref().is_err_and(|e| outcome_unknown(e, kept)) {
        ctx.wc.state.pending_land = None;
        ctx.wc.save_state()?;
    }
    result.map_err(|e| answer_lost(e, base, target_ref, squash, kept))
}

/// Whether a failed land may have been carried out: whatever
/// [`CliError::unsure`] counts (leep-server's own 5xx or 408 among them), an
/// error that sending again can change, an answer that came but could not be
/// read, one after an attempt that may have reached the server, or any
/// answer to the land from something in front of the server. When the id
/// was `kept` from an earlier run, also any error that is not leep-server's own answer (a
/// refused connection, a gateway's page to a read before the land): only
/// the server can say what came of that run's land. A new id may go on
/// such an error, as this run's land did not reach the server.
fn outcome_unknown(e: &CliError, kept: bool) -> bool {
    if e.unsure().is_some() {
        return true;
    }
    match e.delivery() {
        Delivery::Unreadable | Delivery::Lost => true,
        Delivery::Leep => e.is_retryable(),
        Delivery::Unknown | Delivery::NotSent | Delivery::Foreign => kept || e.is_retryable(),
    }
}

/// A land that may have been carried out though its answer was lost (a
/// timeout, a dropped connection, a 5xx, also from a gateway in front, or
/// an answer cut short) says so, and when running it again is safe; after
/// leep-server's own 5xx, or a 408 from it or from something in front, it
/// says that the server reported an error or that the request was stopped
/// at a time limit, not that the answer was lost. Not when no
/// attempt was sent (every connection refused): then the error's own
/// hint, to check the URL, stands. The id stays in this working copy
/// for this commit and ref ([`pending_land_id`]): a server that records
/// land ids answers the resend with the first result, and for one that
/// does not, the run stops instead of sending ([`Pending::Ask`]). Another
/// working copy, or a new base, has no such id. A squash is sent again by
/// `leep land --squash` from its branch, which resends the squash it made.
/// An id `kept` from an earlier run that this run's error keeps (something
/// in front of the server refused it) says so too, and an answer that is
/// not worth sending again for (a gateway's login page, which may still
/// have passed the land on) says what may have happened, each beside the
/// error's own hint. A final 409 is no lost answer, but it answers one try
/// alone: a server that gave up on the one coordinating the ref may have
/// forwarded the land before (ADR 0059), so it says that and how to finish
/// it.
fn answer_lost(
    e: CliError,
    base: ChangesetId,
    target_ref: &str,
    squash: bool,
    kept: bool,
) -> CliError {
    let lost = matches!(e.delivery(), Delivery::Unreadable | Delivery::Lost)
        || e.unsure().is_some()
        || (e.is_retryable()
            && e.refused().is_none()
            && e.delivery() != Delivery::NotSent
            && matches!(
                e.kind(),
                ErrorKind::Timeout | ErrorKind::Server | ErrorKind::Unreachable
            ));
    // This run's last answer refused the land, whoever gave it, and says
    // nothing of a try that may have been carried out.
    let refused = e.delivery() == Delivery::Lost && !e.is_retryable();
    let still_kept = kept && (refused || !lost && outcome_unknown(&e, kept));
    if still_kept {
        return still_kept_hint(e, base, target_ref, squash);
    }
    let again = send_again(base, target_ref, squash);
    if !lost && e.kind() == ErrorKind::Conflict && e.is_retryable() {
        let own = e.hint().map(sentence).unwrap_or_default();
        return e.with_hint(format!(
            "{own}This answer speaks for the last try only: where several servers take lands, \
             one before it may have been carried out. To finish it, {again} and the server \
             answers with what the first one did, so it does not land twice. `leep reflog \
             {target_ref}` shows `landed {base}` if it did"
        ));
    }
    if !lost {
        return e;
    }
    let what = match e.hint().filter(|_| refused) {
        Some(own) => format!(
            "{}The land may have been carried out all the same",
            sentence(own)
        ),
        None if refused => "the land may have been carried out all the same".into(),
        None => match e.unsure() {
            Some(Unsure::ServerError) => "the server reported an error, and the land may or \
                                          may not have been carried out"
                .into(),
            Some(Unsure::TimedOut) => "the request was stopped at a time limit (the \
                                       server's, or that of something in front of it), and \
                                       the land may or may not have been carried out"
                .into(),
            Some(Unsure::Lost) | None => {
                "the land may have been carried out before its answer was lost".into()
            }
        },
    };
    e.with_hint(format!(
        "{what}. Once the server \
         answers, {again} and the server answers with what the first one did, so it does not \
         land twice (a server that does not record land ids makes it stop instead). From \
         another working copy it would be a new land: `leep reflog {target_ref}` shows \
         `landed {base}` if it did"
    ))
}

/// How a kept land is sent again under its id.
fn send_again(base: ChangesetId, target_ref: &str, squash: bool) -> String {
    if squash {
        format!(
            "run `leep land --squash --ref {target_ref}` again from this branch, with no new \
             commit and no uncommitted change: it sends the squash it made, {}, again under \
             the same id, whatever message it is given,",
            short(base)
        )
    } else {
        "run the same `leep land` again from this working copy, with no commit, amend or sync \
         before it: it sends the land under the same id"
            .to_string()
    }
}

/// An error of this run that leaves an earlier run's land id kept (it was
/// refused before reaching leep-server, or nothing was sent) keeps its own
/// hint and says what settles the earlier land.
fn still_kept_hint(e: CliError, base: ChangesetId, target_ref: &str, squash: bool) -> CliError {
    let again = send_again(base, target_ref, squash);
    let own = e.hint().map(sentence).unwrap_or_default();
    let hint = format!(
        "{own}An earlier `leep land` of {} onto {target_ref} got no answer and may have been \
         carried out, and nothing from leep-server has said otherwise, so its land id is kept. \
         Once nothing in front of the server refuses it, {again} and the server answers with \
         what the first one did, so it lands once",
        short(base)
    );
    e.with_hint(hint)
}

/// `hint` ended as a sentence, with a space for the next one: a full stop
/// added unless it already ends in one, a `?` or a `!`, also inside a
/// closing quote, bracket or backtick (`run "leep whoami".`).
fn sentence(hint: &str) -> String {
    let h = hint.trim_end();
    let inner = h.trim_end_matches(['"', '\'', '`', ')', ']', '\u{201d}', '\u{2019}']);
    if h.is_empty() {
        String::new()
    } else if inner.ends_with(['.', '?', '!']) {
        format!("{h} ")
    } else {
        format!("{h}. ")
    }
}

/// What to do about a land an earlier run sent without a final answer.
#[derive(Debug, PartialEq, Eq)]
enum Pending {
    /// None for this changeset and ref: a new land, with a new id.
    New,
    /// Send it again under its id: the server answers with the earlier
    /// result if it applied.
    Resend(LandId),
    /// The server does not record land ids, and sending again could land it
    /// twice (once its copy is past the server's landed-copy scan).
    Ask,
}

fn pending(
    p: Option<&PendingLand>,
    base: ChangesetId,
    target_ref: &str,
    server_records_ids: impl FnOnce() -> Result<bool>,
) -> Result<Pending> {
    Ok(match p {
        Some(p) if p.changeset == base && p.target_ref == target_ref => {
            if server_records_ids()? {
                Pending::Resend(p.land_id.clone())
            } else {
                Pending::Ask
            }
        }
        _ => Pending::New,
    })
}

/// The id of the land of `base` onto `target_ref`: the one a land without a
/// final answer used (ADR 0057), when the server records ids, or a new one,
/// saved before it is sent.
fn pending_land_id(ctx: &mut Ctx, base: ChangesetId, target_ref: &str) -> Result<LandId> {
    let client = &ctx.client;
    match pending(ctx.wc.state.pending_land.as_ref(), base, target_ref, || {
        Ok(client
            .needed_features()?
            .iter()
            .any(|f| f == FEATURE_LAND_ID))
    })? {
        Pending::Resend(id) => return Ok(id),
        Pending::Ask => {
            ctx.wc.state.pending_land = None;
            ctx.wc.save_state()?;
            return Err(CliError::user(format!(
                "an earlier `leep land` of {} onto {target_ref} got no answer, and it may have \
                 landed; this server does not record land ids, so sending it again could land it twice",
                short(base)
            ))
            .with_hint(format!(
                "`leep reflog {target_ref}` shows `landed {base}` if it did; if not, run `leep land` again"
            )));
        }
        Pending::New => {}
    }
    let land_id = new_land_id();
    ctx.wc.state.pending_land = Some(PendingLand {
        changeset: base,
        target_ref: target_ref.to_string(),
        land_id: land_id.clone(),
    });
    ctx.wc.save_state()?;
    Ok(land_id)
}

pub(super) fn land_creating_with(
    ctx: &Ctx,
    target_ref: &str,
    create: bool,
    land: impl Fn(bool) -> Result<LandReply>,
) -> std::result::Result<(LandReply, bool), LandFailed> {
    // Whether `--create` will create or just land: asked only when it may.
    let existed = if create {
        ctx.client
            .get_ref(target_ref)
            .map_err(LandFailed::Read)?
            .target
            .is_some()
    } else {
        true
    };
    match land(create) {
        Ok(resp) => {
            let created = !existed && landed(&resp.answer);
            Ok((resp, created))
        }
        Err(e) if missing_ref(&e) => {
            if target_ref == "main" {
                let refs = ctx.client.refs().map_err(LandFailed::Read)?.refs;
                if refs.is_empty() {
                    let resp = land(true).map_err(LandFailed::Land)?;
                    let created = landed(&resp.answer);
                    return Ok((resp, created));
                }
                // Another client's first land got there in between.
                if refs.contains_key("main") {
                    return Ok((land(false).map_err(LandFailed::Land)?, false));
                }
            }
            Err(LandFailed::Land(e.with_hint(format!(
                "`leep land --ref {target_ref} --create` creates it; `leep branch` lists branches"
            ))))
        }
        Err(e) => Err(LandFailed::Land(e)),
    }
}

/// How [`land_creating_with`] failed: on the land itself, or on a read that
/// is not the land (the ref before a land with `--create`, the refs after
/// a land refused for a missing ref). After such a read this run has
/// carried out nothing, whatever the read's error.
pub(super) enum LandFailed {
    Land(CliError),
    Read(CliError),
}

impl LandFailed {
    pub(super) fn error(self) -> CliError {
        match self {
            LandFailed::Land(e) | LandFailed::Read(e) => e,
        }
    }
}

fn landed(resp: &LandResponse) -> bool {
    matches!(resp, LandResponse::Landed { .. })
}

/// A land refused because the ref does not exist and may not be created.
fn missing_ref(e: &CliError) -> bool {
    e.kind() == ErrorKind::NotFound && e.is_server(error_code::REF_MISSING, MISSING_REF_MARKER)
}

/// The server names the changeset a policy refused; add what to do about it.
pub(super) fn hint_policy(e: CliError, target_ref: &str) -> CliError {
    if e.kind() != ErrorKind::User {
        return e;
    }
    if needs_review(&e) {
        let (approve, request) = match refused_changeset(e.message()) {
            Some(id) => (short(id), short(id)),
            None => ("<changeset>".to_string(), "@".to_string()),
        };
        let next = format!(
            "ask one to run `leep review approve {approve}` (`leep review request {request} --ref {target_ref}` asks them for you); \
             `leep review status {approve} --ref {target_ref} --wait` shows what is missing and waits for it."
        );
        return e
            .map_message(|m| {
                format!(
                    "{m}\n{target_ref} needs approval from the owners of the paths a changeset changes: {next}"
                )
            })
            .with_hint(next);
    }
    if e.is_server(error_code::NOT_SIGNED, NOT_SIGNED_MARKER) {
        return e.map_message(|m| format!(
            "{m}\n{target_ref} only accepts signed changesets: every changeset being landed needs a signature. \
             Commit with `leep commit --sign KEYFILE` (or set LEEP_SIGNING_KEY); create a key with `leep keygen`."
        ));
    }
    e
}

pub(super) fn needs_review(e: &CliError) -> bool {
    e.kind() == ErrorKind::User && e.is_server(error_code::NEEDS_REVIEW, NEEDS_REVIEW_MARKER)
}

/// For a land refused for review: whether it would also conflict, asked of
/// a server that answers it (ADR 0060, amendment of 2026-12-27). Nothing
/// for any other refusal.
pub(super) fn conflicts_too(
    ctx: &Ctx,
    e: &CliError,
    id: ChangesetId,
    target: &str,
) -> crate::conflicts_first::Found {
    if !needs_review(e) {
        return crate::conflicts_first::Found::Nothing;
    }
    crate::conflicts_first::check(&ctx.client, id, target)
}

/// A refused land's error `e` (with its guidance), and what
/// [`conflicts_too`] found. Conflicts as well: both facts, exit 5, and
/// `hint`, the way to fix the conflicts before a review; nothing written.
/// No answer: the refusal and one line saying so. Else the refusal.
pub(super) fn refused_with(
    ctx: &Ctx,
    e: CliError,
    found: crate::conflicts_first::Found,
    what: &str,
    target: &str,
    hint: &str,
) -> Result<i32> {
    use crate::conflicts_first::Found;
    match found {
        Found::Nothing => Err(e),
        Found::NotAnswered(why) => {
            let line = crate::conflicts_first::not_answered_line(&why);
            let g = e.guidance().unwrap_or(e.message()).to_string();
            Err(e.with_guidance(format!("{g}\n{line}")))
        }
        Found::Conflicts { answer, refused } => {
            if ctx.json {
                let mut v = land_json(&answer, target)?;
                v["refused"] = serde_json::to_value(&refused)?;
                v["nothing_written"] = true.into();
                print_answer(&v, exit::CONFLICT, &ctx.wc)?;
                return Ok(exit::CONFLICT);
            }
            let LandResponse::Conflicts {
                onto, conflicts, ..
            } = &answer
            else {
                return Err(e);
            };
            let paths: Vec<String> = conflicts
                .iter()
                .map(|c| one_line(c.path.as_str()))
                .collect();
            let place = match paths.len() {
                0 => String::new(),
                n if n <= PATHS_NAMED => format!(" in {}", paths.join(", ")),
                n => format!(
                    " in {} and {} more",
                    paths[..PATHS_NAMED].join(", "),
                    n - PATHS_NAMED
                ),
            };
            // The refusal as the land gave it, with its paths and owners:
            // the first that holds it back, not all that may.
            let review = e.guidance().unwrap_or(e.message()).to_string();
            let text = format!(
                "{} conflicts with what landed on {} (now {}){place}; nothing landed, nothing \
                 written\nit also needs review: {review}\n(that is the first thing that holds it \
                 back; more may follow)",
                one_line(what),
                one_line(target),
                short(*onto)
            );
            Err(CliError::conflict(text.clone())
                .with_guidance(text)
                .with_hint(hint.to_string()))
        }
    }
}

/// How a plain land refused for review and conflicting with `target` gets
/// its conflicts fixed first. `leep sync` brings in the working copy's own
/// target (`own`), so a land onto another ref names a merge of that one.
fn fix_first_hint(target: &str, own: &str) -> String {
    let then = "a review asked for now would not cover the fix";
    if target == own {
        format!(
            "fix the conflicts first, then ask for review: `leep sync` writes them in this \
             working copy to resolve, commit and land; {then}"
        )
    } else {
        let t = crate::stacked::sh_word(target);
        format!(
            "fix the conflicts first, then ask for review: `leep merge {t}` writes them in this \
             working copy; resolve, commit, run the checks and `leep land --ref {t}` again; \
             {then}"
        )
    }
}

/// The most conflicting paths a refused land names.
const PATHS_NAMED: usize = 10;

/// A land that needs review is a normal step, not a failure: say which
/// paths wait for whom and which `OWNERS` files named them, without the
/// HTTP status and request id (`--json` keeps both). Asks the server for the
/// refused changeset's review status; without it, the server's own words.
pub(super) fn review_guidance(ctx: &Ctx, e: CliError, target_ref: &str) -> CliError {
    if !needs_review(&e) {
        return e;
    }
    let id = refused_changeset(e.message());
    let client = ctx.client.for_an_extra();
    let st = id.and_then(|id| client.review_status(&id, target_ref).ok());
    let text = needs_review_text(e.message(), id, st.as_ref(), ctx.json);
    e.with_guidance(text)
}

/// The guidance text of a `needs review` refusal: from the review status
/// when there is one, every path still waiting with what it needs; else the
/// server's first line without its `server:` prefix and HTTP status.
/// Up to [`super::review::WAITING_LISTED`] of them unless `all`, then
/// how many more wait.
fn needs_review_text(
    message: &str,
    id: Option<ChangesetId>,
    st: Option<&ReviewStatusResponse>,
    all: bool,
) -> String {
    // The rows `review status` would show, chosen by the same function.
    let (rows, more) = st
        .map(|st| super::review::waiting_rows(st, all))
        .unwrap_or_default();
    let waiting: Vec<(&'static str, String, String)> = rows
        .into_iter()
        .map(|p| {
            let (state, why) = super::review::path_state(p);
            // The server's names, escaped, so a name cannot break a row;
            // the width is the escaped one.
            (state, one_line(&why), one_line(p.path.as_str()))
        })
        .collect();
    match (id, st) {
        (Some(id), Some(st)) if !waiting.is_empty() => {
            let width = waiting
                .iter()
                .map(|w| w.2.chars().count())
                .max()
                .unwrap_or(0);
            let mut out = format!(
                "{} needs review before it can land on {}:",
                short(id),
                one_line(&st.target_ref)
            );
            for (state, why, path) in waiting {
                out.push_str(&format!("\n  {state:<8} {path:<width$}  {why}"));
            }
            if let Some(m) = more {
                out.push('\n');
                out.push_str(&m);
            }
            out
        }
        _ => plain_server_text(message.lines().next().unwrap_or(message)).to_string(),
    }
}

/// `server: TEXT (422 Unprocessable Entity)` as just `TEXT`.
fn plain_server_text(m: &str) -> &str {
    let m = m.strip_prefix("server: ").unwrap_or(m);
    let Some(i) = m.rfind(" (") else {
        return m;
    };
    let status = &m.as_bytes()[i + 2..];
    let is_status = m.ends_with(')')
        && status.len() > 4
        && status[..3].iter().all(u8::is_ascii_digit)
        && status[3] == b' ';
    if is_status {
        &m[..i]
    } else {
        m
    }
}

/// Move the working copy to `onto` and re-apply the local changes there:
/// `clean` as-is, conflicts as marker files (or the local version when no
/// text merge exists). The user then resolves and commits once on `onto`,
/// which lands as a fast-forward. Returns the conflicted paths without
/// markers.
fn rebase_locally(
    ctx: &mut Ctx,
    resolving: &ResolvingLand,
    conflicts: &[Conflict],
    clean: &BTreeMap<RepoPath, FileChange>,
) -> Result<(Vec<String>, Vec<overlay::Followed>)> {
    let (target_ref, onto) = (resolving.target_ref.as_str(), resolving.onto);
    // A conflict outside needs its file on disk. Clean changes outside are
    // left off it and asked for again by the resolving commit (ADR 0145),
    // which can do that only where the stack starts where the two part.
    let outside: Vec<String> = conflicts
        .iter()
        .map(|c| c.path.to_string())
        .filter(|p| !ctx.wc.in_scope(p))
        .map(|p| one_line(&p))
        .collect();
    if !outside.is_empty() {
        return Err(CliError::user(format!(
            "cannot resolve here: the conflicting stack touches paths outside this \
             sparse checkout ({}); widen it with `leep checkout @ --add-prefix PATH` and land again",
            outside.join(", ")
        )));
    }
    if clean.keys().any(|p| !ctx.wc.in_scope(p.as_str())) {
        crate::outside::check_land(ctx, onto, resolving)?;
    }

    // `onto`'s files with the stack's changes and the conflicts on top,
    // written in one checked pass with a journal, as `sync` writes: a file
    // changed meanwhile stops it before or while it writes, and what it
    // wrote is put back, so the working copy is on the stack again.
    let plan = overlay::plan_conflicts(
        ctx,
        onto,
        target_files(ctx, &onto)?,
        conflicts.to_vec(),
        clean.clone(),
        overlay::Keep::Theirs,
        &Labels::landed(target_ref),
        overlay::Outside::Carry,
    )?;
    let plan = overlay::Plan {
        land: Some(resolving.clone()),
        ..plan
    };
    overlay::apply(ctx, &plan, None)?;
    Ok((plan.unmerged, plan.followed))
}

/// The kind a marker file is written with: yours (`theirs`, the stack
/// being landed) where it exists, so a mode is never silently dropped.
/// Both sides have the file with different kinds: a mode conflict the
/// markers cannot show, reported so it is not settled unseen.
fn mode_conflict(c: &Conflict) -> Option<String> {
    let mode = |k: FileKind| match k {
        FileKind::Regular => "644",
        FileKind::Executable => "755",
        FileKind::Symlink => "symlink",
    };
    match (&c.ours, &c.theirs) {
        (Some(o), Some(t)) if o.kind != t.kind => Some(format!(
            "mode differs: landed {}, yours {}; kept yours",
            mode(o.kind),
            mode(t.kind)
        )),
        _ => None,
    }
}

#[cfg(test)]
mod tests {
    #[test]
    fn a_hint_ends_as_a_sentence_before_the_next() {
        use super::sentence;
        assert_eq!(sentence("check the URL"), "check the URL. ");
        assert_eq!(sentence("check the URL."), "check the URL. ");
        assert_eq!(sentence("is the token set?"), "is the token set? ");
        assert_eq!(sentence("run `leep whoami`"), "run `leep whoami`. ");
        assert_eq!(sentence("run \"leep whoami.\""), "run \"leep whoami.\" ");
        assert_eq!(sentence("(see the docs.)"), "(see the docs.) ");
        assert_eq!(sentence("  "), "");
    }

    use super::*;

    /// The kind a conflict's marker file gets in the working copy.
    fn conflict_kind(c: &Conflict) -> FileKind {
        overlay::marker_kind(c.theirs.as_ref(), c.ours.as_ref())
    }
    use leep_core::api::FileInfo;
    use leep_core::Hash;

    /// A carry that left the working copy part way does not say the
    /// changes are still there, and prints the hint with the steps.
    #[test]
    fn a_carry_left_part_way_does_not_say_the_changes_are_there() {
        let [base, landed] = [b"a", b"b"].map(|b| ChangesetId(Hash::of_blob(b)));
        let partly = CliError::user("a.txt could not be put back")
            .with_hint("(1) `leep checkout --force X`")
            .with_left_partly();
        let text = not_carried_text(&partly, base, landed);
        assert!(!text.contains("with your changes"), "{text}");
        assert!(!text.contains("`leep stash`"), "{text}");
        assert!(
            text.contains("hint: (1) `leep checkout --force X`"),
            "{text}"
        );

        let whole = CliError::user("server said no");
        let text = not_carried_text(&whole, base, landed);
        assert!(
            text.contains("is still on") && text.contains("with your changes"),
            "{text}"
        );
    }

    /// The files a message names print escaped, so an odd name stays one
    /// entry of the list.
    #[test]
    fn named_files_are_escaped() {
        let names = ["ok.txt", "a\u{1b}]0;x\u{7}\nb", "c\u{202e}d"];
        assert_eq!(
            named(names.iter().copied()),
            "ok.txt, a\\u{1b}]0;x\\u{7}\\nb, c\\u{202e}d"
        );
    }

    #[test]
    fn a_marker_file_takes_its_kind_from_the_conflict() {
        let side = |kind| {
            Some(FileInfo {
                path: RepoPath::new("run.sh").unwrap(),
                content: Hash::of_blob(b"x"),
                kind,
                size: 1,
            })
        };
        let c = |ours, theirs| Conflict {
            path: RepoPath::new("run.sh").unwrap(),
            base: None,
            ours,
            theirs,
            merged_with_markers: Some(String::new()),
            renamed: None,
            rename_unsearched: false,
        };
        let exec = c(side(FileKind::Executable), side(FileKind::Executable));
        assert_eq!(conflict_kind(&exec), FileKind::Executable);
        assert_eq!(mode_conflict(&exec), None);
        let added = c(None, side(FileKind::Executable));
        assert_eq!(conflict_kind(&added), FileKind::Executable);
        assert_eq!(
            conflict_kind(&c(side(FileKind::Executable), None)),
            FileKind::Executable
        );
        let differ = c(side(FileKind::Executable), side(FileKind::Regular));
        assert_eq!(conflict_kind(&differ), FileKind::Regular, "yours wins");
        assert_eq!(
            mode_conflict(&differ).as_deref(),
            Some("mode differs: landed 755, yours 644; kept yours")
        );
    }

    #[test]
    fn a_pending_land_is_resent_only_to_a_server_that_records_ids() {
        let (a, b) = (
            ChangesetId(Hash::of_blob(b"a")),
            ChangesetId(Hash::of_blob(b"b")),
        );
        let id = new_land_id();
        let p = PendingLand {
            changeset: a,
            target_ref: "main".into(),
            land_id: id.clone(),
        };
        let ask = |p, cs, r: &str, has: Result<bool>| pending(p, cs, r, || has).ok();
        assert_eq!(ask(None, a, "main", Ok(true)), Some(Pending::New));
        assert_eq!(
            ask(Some(&p), a, "main", Ok(true)),
            Some(Pending::Resend(id))
        );
        assert_eq!(ask(Some(&p), a, "main", Ok(false)), Some(Pending::Ask));
        // A server that cannot be asked is not taken for an old one: the
        // land stays pending.
        let down = Err(CliError::new(ErrorKind::Unreachable, "down"));
        assert_eq!(ask(Some(&p), a, "main", down), None);
        // Another changeset or ref is another land; the server is not asked.
        let never = || -> Result<bool> { unreachable!() };
        assert_eq!(pending(Some(&p), b, "main", never).ok(), Some(Pending::New));
        assert_eq!(pending(Some(&p), a, "dev", never).ok(), Some(Pending::New));
    }

    #[test]
    fn a_review_refusal_names_the_changeset_in_its_commands() {
        let id = ChangesetId(Hash::of_blob(b"refused"));
        let e = CliError::user(format!(
            "changeset {id} needs review: path a needs approval from any reviewer"
        ))
        .with_server_code(Some(error_code::NEEDS_REVIEW.into()));
        let msg = hint_policy(e, "main").to_string();
        let s = short(id);
        assert!(msg.contains(&format!("`leep review approve {s}`")), "{msg}");
        assert!(
            msg.contains(&format!(
                "`leep review request {s} --ref main` asks them for you"
            )),
            "{msg}"
        );
        assert!(
            msg.contains(&format!("`leep review status {s} --ref main --wait`")),
            "{msg}"
        );
        assert_eq!(refused_changeset("changeset abc needs review: x"), None);
        assert_eq!(refused_changeset(&format!("changeset {id} is fine")), None);
    }

    #[test]
    fn a_land_on_another_ref_says_where_the_next_land_goes() {
        let l = still_targets_line("main", "review/x").unwrap();
        assert!(
            l.starts_with("This working copy still targets main: a plain `leep land` lands there."),
            "{l}"
        );
        assert!(
            l.contains("`leep land --ref review/x` lands on review/x again"),
            "{l}"
        );
        assert!(l.contains("`leep switch review/x`"), "{l}");
        assert_eq!(still_targets_line("main", "main"), None);
        assert_eq!(still_targets_line("", "review/x"), None);
    }

    #[test]
    fn a_land_that_ends_the_session_says_how_to_go_on() {
        let id = |b: &[u8]| ChangesetId(Hash::of_blob(b));
        let (base, landed, newer) = (id(b"base"), id(b"landed"), id(b"newer"));
        let session = |v: serde_json::Value| -> SessionEntry {
            let mut s = serde_json::json!({
                "id": 1, "principal": "p", "session": "chrome-1-17",
                "origin": "declared", "state": "active", "created": 1, "last_seen": 1,
            });
            s.as_object_mut()
                .unwrap()
                .extend(v.as_object().unwrap().clone());
            serde_json::from_value(s).unwrap()
        };
        let line = |v| session_ended_line(&session(v), base, landed);

        // Ended by this land, or about to be: the land hook runs after the answer.
        for v in [
            serde_json::json!({ "state": "landed", "ended": 2, "landed_as": landed, "head": base }),
            serde_json::json!({ "head": base }),
        ] {
            let l = line(v).unwrap();
            assert!(l.contains("Session chrome-1-17 ends with this land"), "{l}");
            assert!(l.contains("`leep session start` again"), "{l}");
        }
        // Nobody started this one, so there is nothing to start again.
        let l = line(serde_json::json!({ "origin": "inferred", "head": base })).unwrap();
        assert!(l.contains("your next commit starts it again"), "{l}");
        assert!(!l.contains("session start"), "{l}");

        // It has newer work, or ended some other way: this land ended nothing.
        for v in [
            serde_json::json!({ "head": newer }),
            serde_json::json!({ "state": "abandoned", "ended": 2, "head": base }),
            serde_json::json!({ "state": "landed", "ended": 2, "landed_as": newer, "head": newer }),
        ] {
            assert_eq!(line(v), None);
        }
    }

    #[test]
    fn a_rebased_land_names_the_original_whose_reviews_count() {
        let (a, b) = (
            ChangesetId(Hash::of_blob(b"a")),
            ChangesetId(Hash::of_blob(b"b")),
        );
        let h = ChangesetId(Hash::of_blob(b"h"));
        assert_eq!(
            landed_lines(a, b, true, "main", 1, Some(h), Some(CopyChange::Same)),
            [
                format!("Landed {a} on main (1 attempt)"),
                format!(
                    "rebased from {} onto {}: your changes are unchanged (a clean rebase by \
                     the server), so reviews of {} count",
                    short(b),
                    short(h),
                    short(b)
                )
            ]
        );
        assert!(
            landed_lines(a, b, true, "main", 1, None, Some(CopyChange::Same))[1]
                .contains("onto the head of main:")
        );
        assert_eq!(
            landed_lines(a, a, false, "main", 2, None, None),
            [format!("Landed {a} on main (2 attempts)")]
        );
    }

    /// A copy that holds more than the original (an older server folded the
    /// stack below into it) is never called unchanged, nor one whose change
    /// was already there, nor one that could not be read.
    #[test]
    fn a_rebased_land_says_unchanged_only_when_the_copy_is_the_change() {
        let (a, b, h) = (
            ChangesetId(Hash::of_blob(b"a")),
            ChangesetId(Hash::of_blob(b"b")),
            ChangesetId(Hash::of_blob(b"h")),
        );
        let more = CopyChange::More(vec!["z.txt".into()]);
        for change in [Some(more), Some(CopyChange::Empty), None] {
            let lines = landed_lines(a, b, true, "rb", 1, Some(h), change.clone());
            assert!(!lines[1].contains("unchanged"), "{change:?}: {lines:?}");
        }
        let more = landed_lines(
            a,
            b,
            true,
            "rb",
            1,
            Some(h),
            Some(CopyChange::More(vec!["z.txt".into()])),
        );
        assert!(more[1].contains("also changes z.txt"), "{more:?}");
        assert!(
            more[1].contains(&format!("leep show {}", short(a))),
            "{more:?}"
        );

        // A copy names its original in `leep.rebased_from`.
        let cs = |paths: &[&str], from: Option<ChangesetId>| leep_core::Changeset {
            parents: vec![],
            author: "t".into(),
            timestamp: 0,
            message: "m".into(),
            changes: paths
                .iter()
                .map(|p| (RepoPath::new(*p).unwrap(), leep_core::FileChange::Delete))
                .collect(),
            extra: from
                .map(|f| (EXTRA_REBASED_FROM.to_string(), f.to_string()))
                .into_iter()
                .collect(),
        };
        let of_b = Some(b);
        assert_eq!(
            copy_change(b, &cs(&["r.txt"], None), &cs(&["r.txt"], of_b)),
            CopyChange::Same
        );
        assert_eq!(
            copy_change(b, &cs(&["r.txt"], None), &cs(&[], of_b)),
            CopyChange::Empty
        );
        assert_eq!(
            copy_change(b, &cs(&["r.txt"], None), &cs(&["z.txt"], of_b)),
            CopyChange::More(vec!["z.txt".into()])
        );
        // The head is a copy of another changeset, or none: `b` was skipped.
        for other in [Some(a), None] {
            assert_eq!(
                copy_change(b, &cs(&["r.txt"], None), &cs(&["z.txt"], other)),
                CopyChange::Elsewhere
            );
        }
        let lines = landed_lines(a, b, true, "rb", 1, Some(h), Some(CopyChange::Elsewhere));
        assert!(lines[1].contains("did not land again"), "{lines:?}");
        assert!(!lines[1].contains("unchanged"), "{lines:?}");
    }

    #[test]
    fn a_review_refusal_reads_as_guidance_without_http_noise() {
        let id = ChangesetId(Hash::of_blob(b"refused"));
        let raw = format!(
            "server: changeset {id} needs review: path a.rs needs approval from one of [rhea] \
             (422 Unprocessable Entity)"
        );
        // No status from the server: its words, without prefix and status.
        assert_eq!(
            needs_review_text(&raw, Some(id), None, false),
            format!("changeset {id} needs review: path a.rs needs approval from one of [rhea]")
        );
        assert_eq!(plain_server_text("server: x (y)"), "x (y)");
        assert_eq!(plain_server_text("x (4ü2 z)"), "x (4ü2 z)");
        assert_eq!(plain_server_text("x (500 Internal)"), "x");
        let p = |path: &str, rule: &str, files: &[&str]| leep_core::api::PathReview {
            approvable: None,
            unreadable_by: Vec::new(),
            path: RepoPath::new(path).unwrap(),
            rule: rule.into(),
            owners: vec!["rhea".into()],
            approved_by: vec![],
            rejected_by: vec![],
            carried_from: None,
            carried_rule: None,
            carry: None,
            owners_files: files.iter().map(|f| f.to_string()).collect(),
            carry_source: None,
        };
        let st = ReviewStatusResponse {
            review_required: None,
            changeset: id,
            target_ref: "main".into(),
            approved: false,
            paths: vec![
                p("CHANGELOG.md", "auto:docs_only", &[]),
                p("src/lib.rs", "pending", &["src/OWNERS", "OWNERS"]),
            ],
            on_refs: vec![],
            refused: None,
            origins: vec![],
        };
        assert_eq!(
            needs_review_text(&raw, Some(id), Some(&st), false),
            format!(
                "{} needs review before it can land on main:\n  \
                 PENDING  src/lib.rs  needs one of: rhea (from src/OWNERS, OWNERS)",
                short(id)
            )
        );
        // A server's name with control characters stays on its row, escaped,
        // and the columns line up on the escaped width.
        let st = ReviewStatusResponse {
            paths: vec![
                p("a\u{1b}[2J\nb", "pending", &[]),
                p("src/lib.rs", "pending", &[]),
            ],
            ..st
        };
        let text = needs_review_text(&raw, Some(id), Some(&st), false);
        let rows: Vec<&str> = text.lines().skip(1).collect();
        assert_eq!(rows.len(), 2, "{text:?}");
        assert!(
            rows[0].starts_with("  PENDING  a\\u{1b}[2J\\nb  needs"),
            "{text:?}"
        );
        assert!(
            rows[1].starts_with("  PENDING  src/lib.rs     needs"),
            "{text:?}"
        );
        assert!(
            !text.chars().any(|c| c != '\n' && c.is_control()),
            "{text:?}"
        );
        // A first land of a whole tree: ten rows, then the count and the
        // command that lists every path; --json lists them all.
        let st = ReviewStatusResponse {
            paths: (0..116)
                .map(|i| p(&format!("src/f{i:03}.rs"), "pending", &[]))
                .collect(),
            ..st
        };
        let text = needs_review_text(&raw, Some(id), Some(&st), false);
        let rows: Vec<&str> = text.lines().skip(1).collect();
        assert_eq!(rows.len(), 11, "{text}");
        assert_eq!(
            rows[10],
            format!(
                "  ... and 106 more paths need review (`leep review status {} --ref main --all` \
                 lists every path)",
                short(id)
            )
        );
        let all = needs_review_text(&raw, Some(id), Some(&st), true);
        assert_eq!(all.lines().count(), 117, "{all}");
        // The 50th rejected and the 80th that no owner can approve come
        // first, as `review status` lists them.
        let mut st = st;
        st.paths[49].rule = "rejected".into();
        st.paths[49].rejected_by = vec!["dan".into()];
        st.paths[79].approvable = Some(false);
        let text = needs_review_text(&raw, Some(id), Some(&st), false);
        let rows: Vec<&str> = text.lines().skip(1).collect();
        assert!(
            rows[0].contains("REJECTED") && rows[0].contains("src/f049.rs"),
            "{text}"
        );
        assert!(rows[1].contains("src/f079.rs"), "{text}");
        assert!(rows[2].contains("src/f000.rs"), "{text}");
        let status = super::super::review::status_lines_with(&st, None, &[], false);
        let status_rows: Vec<&String> = status
            .iter()
            .filter(|l| l.starts_with("  PENDING") || l.starts_with("  REJECTED"))
            .collect();
        for (a, b) in rows[..10].iter().zip(&status_rows) {
            assert_eq!(
                a.split_whitespace().nth(1),
                b.split_whitespace().nth(1),
                "{text}"
            );
        }
        assert!(
            rows[10].starts_with("  ... and 106 more paths need review ("),
            "{text}"
        );
    }

    #[test]
    fn a_review_refusal_says_how_to_ask_and_wait() {
        let e =
            CliError::user("changeset abc needs review: path a needs approval from any reviewer")
                .with_server_code(Some(error_code::NEEDS_REVIEW.into()));
        let msg = hint_policy(e, "main").to_string();
        assert!(msg.contains("`leep review approve <changeset>`"), "{msg}");
        assert!(
            msg.contains("`leep review request @ --ref main` asks them for you"),
            "{msg}"
        );
        assert!(
            msg.contains("`leep review status <changeset> --ref main --wait`"),
            "{msg}"
        );
    }

    /// A final 409 answers the last try alone: with an id to send again, it
    /// says that an earlier one may have landed and how to finish it, and
    /// keeps its own hint. A 409 that sending again cannot change (the land
    /// is settled, its id gone) is said as it is.
    #[test]
    fn a_final_409_says_the_land_may_have_been_carried_out() {
        let base = ChangesetId(leep_core::Hash([7; 32]));
        let e = CliError::lost_race("forwarding failed")
            .with_delivery(Delivery::Leep)
            .with_hint("run it again");
        assert!(outcome_unknown(&e, false));
        let e = answer_lost(e, base, "main", false, false);
        let hint = e.hint().unwrap();
        assert!(hint.starts_with("run it again. This answer"), "{hint}");
        assert!(hint.contains("may have been carried out"), "{hint}");
        assert!(hint.contains("does not land twice"), "{hint}");
        assert!(hint.contains(&format!("`landed {base}`")), "{hint}");

        let settled = CliError::lost_race("stale")
            .with_delivery(Delivery::Leep)
            .retryable(false);
        assert!(!outcome_unknown(&settled, false));
        assert_eq!(
            answer_lost(settled, base, "main", false, false).hint(),
            None
        );
    }

    /// leep-server's own 5xx or 408 after a land is said as what it is, not
    /// as a lost answer, and running the same land again stays the way to
    /// settle it. A lost answer keeps its words.
    #[test]
    fn a_server_error_on_a_land_says_the_server_reported_it() {
        let base = ChangesetId(leep_core::Hash([7; 32]));
        for (status, words) in [
            (500, "the server reported an error"),
            (503, "the server reported an error"),
            (
                408,
                "the request was stopped at a time limit (the server's, or that of",
            ),
        ] {
            let e = CliError::server("unavailable")
                .with_http_status(status)
                .with_delivery(Delivery::Leep)
                .retryable(false);
            assert!(outcome_unknown(&e, false), "{status}");
            let hint = answer_lost(e, base, "main", false, false)
                .hint()
                .unwrap()
                .to_string();
            assert!(hint.starts_with(words), "{status}: {hint}");
            assert!(
                hint.contains("may or may not have been carried out"),
                "{hint}"
            );
            assert!(!hint.contains("answer was lost"), "{hint}");
            assert!(hint.contains("run the same `leep land` again"), "{hint}");
        }
        let e = CliError::server("connection closed").with_delivery(Delivery::Lost);
        let hint = answer_lost(e, base, "main", false, false)
            .hint()
            .unwrap()
            .to_string();
        assert!(hint.contains("before its answer was lost"), "{hint}");
    }

    /// The reads that only add to a done land's report say what they left
    /// out, and nothing when they left out nothing.
    #[test]
    fn a_report_cut_short_says_what_it_leaves_out() {
        assert_eq!(unshown_line(&[]), None);
        let line = unshown_line(&[
            "which head it was replayed onto",
            "whether it ended your session",
        ])
        .unwrap();
        assert!(line.starts_with("note: the land is done"), "{line}");
        assert!(
            line.ends_with("which head it was replayed onto and whether it ended your session"),
            "{line}"
        );
        let id = ChangesetId(leep_core::Hash([7; 32]));
        assert!(moving_line(id, "main").starts_with(&format!("landed {} on main", short(id))));
    }
}
