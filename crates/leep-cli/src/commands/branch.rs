//! `leep branch`, `leep switch` and `leep tag`: everyday ref management.
//!
//! Branches are refs outside `tags/`; tags live under `tags/` and the server
//! never lets one move. Every write is a compare-and-swap, so a concurrent
//! change fails loudly instead of being overwritten.

use std::collections::BTreeMap;

use clap::Args;
use leep_core::api::{CasRefRequest, CasRefResponse};
use leep_core::outln;
use leep_core::prefix::looks_like_prefix;
use leep_core::refname::{self, is_tag, tag_ref, TAGS_PREFIX};
use leep_core::ChangesetId;

use super::log_lines::shell_word;
use super::{print_json, Ctx};
use crate::error::{CliError, ErrorKind, Result};
use crate::fmt::{one_line, plural, prose_line, short};
use crate::materialize::{materialize, Stats};
use crate::snapshot::now_secs;
use crate::state::{LeftBehind, WorkCopy, MAX_LEFT_BEHIND};

#[derive(Args, Debug)]
pub struct BranchArgs {
    /// Branch to create (or delete with `-d`/`-D`); omit to list branches.
    /// Branches are refs on the server: creating or deleting one does it
    /// for everyone, at once.
    pub name: Option<String>,
    /// Revision to create the branch at (default: the working copy base).
    pub rev: Option<String>,
    /// Delete the branch on the server if its head is already in the target
    /// ref's history.
    #[arg(short = 'd', long = "delete", conflicts_with = "force_delete")]
    pub delete: bool,
    /// Delete the branch on the server even if it is not merged.
    #[arg(short = 'D')]
    pub force_delete: bool,
    /// List the local commits a switch or checkout left on no branch, with
    /// the command that returns to each.
    #[arg(long, conflicts_with_all = ["name", "rev", "delete", "force_delete"])]
    pub left: bool,
    /// With `--left`: drop this commit (its id, or a prefix of it) from
    /// the working copy's list, so `switch` and `status` stop naming it.
    /// Nothing changes on the server.
    #[arg(long, requires = "left", value_name = "ID")]
    pub forget: Option<String>,
}

#[derive(Args, Debug)]
pub struct SwitchArgs {
    /// Branch to switch to.
    pub name: String,
    /// With `-c`: revision to create the branch at (default: the base).
    #[arg(requires = "create")]
    pub rev: Option<String>,
    /// Create the branch first, on the server, for everyone.
    #[arg(short = 'c', long = "create")]
    pub create: bool,
}

#[derive(Args, Debug)]
pub struct TagArgs {
    /// Tag to create (or delete with `-d`); omit to list tags. Give the
    /// short name: `v1` is stored as `tags/v1`.
    pub name: Option<String>,
    /// Revision to tag (default: the working copy base).
    pub rev: Option<String>,
    /// Delete the tag.
    #[arg(short = 'd', long = "delete")]
    pub delete: bool,
}

pub fn branch(ctx: &mut Ctx, args: &BranchArgs) -> Result<i32> {
    if args.left {
        return match args.forget.as_deref() {
            Some(id) => forget_left(ctx, id),
            None => list_left(ctx),
        };
    }
    let Some(name) = args.name.as_deref() else {
        if args.delete || args.force_delete || args.rev.is_some() {
            return Err(CliError::user("a branch name is required"));
        }
        return list_branches(ctx);
    };
    if args.delete || args.force_delete {
        if args.rev.is_some() {
            return Err(CliError::user("`branch -d` takes only a branch name"));
        }
        return delete_branch(ctx, name, args.force_delete);
    }
    let id = target_rev(ctx, args.rev.as_deref())?;
    create_branch(ctx, name, id, false)?;
    forget_restack(ctx, name);
    if ctx.json {
        print_json(&serde_json::json!({ "name": name, "target": id }))?;
    } else {
        outln!("Created branch {name} at {}", short(id));
        eprintln!("{}", created_note(name));
    }
    Ok(0)
}

/// A branch made at this working copy's base while the copy is on a ref
/// other than `main` starts on that ref's work: it is stacked on it. Said,
/// since `-c` at the base reads as "a new branch" and a second one made
/// the same way stacks unnoticed. Nothing when a start was named.
/// A repository whose trunk has another name has no `main` to start
/// from: then nothing is said, as when `main` cannot be read.
pub(crate) fn stacked_on(
    client: &crate::client::Client,
    on: &str,
    new: &str,
    named: bool,
) -> Option<String> {
    let main = super::clone::DEFAULT_REF;
    if named || on == main || on == new {
        return None;
    }
    client.get_ref(main).ok()?.target?;
    Some(on.to_string())
}

/// The note for [`stacked_on`]: `how` starts a branch from `main` instead.
pub(crate) fn stacked_note(on: &str, new: &str, how: &str) -> String {
    let main = super::clone::DEFAULT_REF;
    format!(
        "note: {} starts at this working copy's base, on {}, so it is stacked on {}; to start \
         from {main} instead: {how}",
        crate::fmt::one_line(new),
        crate::fmt::one_line(on),
        crate::fmt::one_line(on)
    )
}

/// Branches are server refs, which an agent used to git can take for local
/// ones: a delete and a create to "move" one deletes it for everyone.
fn created_note(name: &str) -> String {
    format!(
        "{name} is a ref on the server, seen by everyone; {} deletes it there",
        delete_command(name)
    )
}

fn deleted_note(name: &str, head: ChangesetId) -> String {
    format!(
        "{name} is deleted on the server, for everyone; `leep branch {} {head}` makes it again at the head it had",
        shell_word(name)
    )
}

/// The command that deletes `name`, quoted to paste: a ref name may hold
/// characters a shell acts on (`$`, `&`, `;`, ...).
fn delete_command(name: &str) -> String {
    format!("`leep branch -d {}`", shell_word(name))
}

/// Switch, and remember a switch that failed: the target is then still the
/// old ref, which a script that carries on would land on by mistake.
pub fn switch(ctx: &mut Ctx, args: &SwitchArgs) -> Result<i32> {
    // Before anything: a refused switch here is not a failed one.
    ctx.refuse_restacking()?;
    let done = switch_to(ctx, args);
    // Read back from disk: a failure can leave `ctx` half-changed, and that
    // must not be saved. Best effort, so the switch's own error is the one
    // reported.
    if let Ok(mut wc) = WorkCopy::open(&ctx.wc.root) {
        let failed =
            (done.is_err() && args.name != wc.config.target_ref).then(|| args.name.clone());
        // A switch that succeeds settles the target, so a squash's mark too.
        let squashed = wc.state.squashed_from.clone().filter(|_| done.is_err());
        if wc.state.failed_switch != failed || wc.state.squashed_from != squashed {
            wc.state.failed_switch = failed.clone();
            wc.state.squashed_from = squashed.clone();
            let _ = wc.save_state();
        }
        ctx.wc.state.failed_switch = failed;
        ctx.wc.state.squashed_from = squashed;
    }
    done
}

fn switch_to(ctx: &mut Ctx, args: &SwitchArgs) -> Result<i32> {
    let mut created = None;
    let done = switch_inner(ctx, args, &mut created);
    match (done, created) {
        // The ref is on the server whatever went wrong after: said at once
        // on stderr, and in the error for `--json`, which has no stderr note.
        (Err(e), Some(at)) if ctx.json => Err(e.map_message(|m| {
            format!(
                "{m} (branch {} was created on the server at {}; {})",
                args.name,
                short(at),
                delete_command(&args.name)
            )
        })),
        (done, _) => done,
    }
}

fn switch_inner(
    ctx: &mut Ctx,
    args: &SwitchArgs,
    created: &mut Option<ChangesetId>,
) -> Result<i32> {
    let name = args.name.as_str();
    // A branch created at the base moves no file, so uncommitted changes
    // (and conflicts not yet resolved) simply stay.
    let mut stays = false;
    // A switch cut off on its way to `name`, finished here.
    let mut resumed = false;
    let stacked = args
        .create
        .then(|| {
            stacked_on(
                &ctx.client,
                &ctx.wc.config.target_ref,
                name,
                args.rev.is_some(),
            )
        })
        .flatten();
    let head = if args.create {
        let at = target_rev(ctx, args.rev.as_deref())?;
        stays = ctx.wc.state.base == Some(at);
        if stays {
            ctx.refuse_in_progress()?;
        } else {
            // The move refuses a change it would write over, naming it;
            // looked at first, so a refused switch makes no branch.
            refuse_for_switch(ctx)?;
            crate::materialize::refuse_overwrite(ctx, at)?;
        }
        let id = create_branch(ctx, name, at, true)?;
        *created = Some(id);
        forget_restack(ctx, name);
        // Before any file is written: if that fails, the branch exists.
        if !ctx.json {
            eprintln!(
                "Created branch {name} on the server, seen by everyone; {} deletes it there",
                delete_command(name)
            );
        }
        id
    } else {
        if is_tag(name) {
            return Err(CliError::user(format!(
                "{name} is a tag, not a branch; check it out with `leep checkout {name}`"
            )));
        }
        match cut_off_switch_to(ctx, name) {
            // Run again, a switch cut off on its way to `name` goes on to
            // where it was going; `materialize` checks every difference on
            // disk is part of that move.
            Some(at) => {
                resumed = true;
                at
            }
            None => {
                // A wrong name is worth saying before a dirty working copy.
                let Some(head) = ctx.client.get_ref(name)?.target else {
                    return Err(missing_branch(ctx, name));
                };
                // The move refuses a change it would write over, naming it.
                refuse_for_switch(ctx)?;
                head
            }
        }
    };
    let left = ctx.wc.state.base;
    let old_target = ctx.wc.config.target_ref.clone();
    let (stats, leaving) = if stays {
        (Stats::default(), None)
    } else {
        let leaving = leaving(ctx, left, head, &old_target);
        crate::materialize::run_for("switch", Some(name));
        match materialize(ctx, head, false) {
            Ok(stats) => (stats, leaving),
            Err(e) => {
                unrecord_leaving(ctx, leaving);
                return Err(e);
            }
        }
    };
    ctx.wc.config.target_ref = name.to_string();
    crate::error::naming_discarded(ctx.wc.save_config(), &stats.discarded)?;
    let settled = settle_leaving(ctx, leaving, name, &old_target);
    let note = settled.note;
    let earlier = settle_earlier(ctx, head, name, settled.answered);
    crate::materialize::test_hook::abort_at(crate::materialize::BEFORE_NOTES);
    let left_here = left_for(ctx, name, Some(head), left, 3);
    let since = resumed
        .then(|| ref_since_cut_off(ctx, name, head))
        .flatten();
    let sharing = if args.create {
        Vec::new()
    } else {
        super::workspace::others_on(&ctx.wc.root, name)
    };
    if ctx.json {
        let mut v = serde_json::json!({
            "target_ref": name, "base": head,
            "written": stats.written, "removed": stats.removed,
            "created": args.create,
        });
        if !sharing.is_empty() {
            v["others_on_ref"] = serde_json::json!(sharing);
        }
        if let Some(on) = &stacked {
            v["stacked_on"] = serde_json::json!(on);
        }
        if let Some(l) = &left_here {
            v["left_behind"] = serde_json::to_value(l)?;
        }
        if let Some((now, _)) = &since {
            v["ref_head_now"] = serde_json::json!(now);
        }
        if !stats.kept_edits.is_empty() {
            v["kept_paths"] = serde_json::json!(stats.kept_edits);
        }
        if !earlier.is_empty() {
            v["left_earlier"] = serde_json::json!(earlier);
        }
        let printed = print_json(&v);
        save_settled(ctx);
        return printed.map(|()| 0);
    }
    let kept = match stats.kept_edits.len() {
        0 => String::new(),
        n => format!("; {} kept", plural(n, "uncommitted change")),
    };
    outln!(
        "Switched to branch {name} at {} ({} written, {} removed{kept})",
        short(head),
        stats.written,
        stats.removed
    );
    if let Some((_, line)) = &since {
        outln!("{line}");
    }
    if let Some(on) = &stacked {
        let how = format!(
            "`leep switch {}`, {}, then `leep switch -c {} {}`",
            shell_word(on),
            delete_command(name),
            shell_word(name),
            super::clone::DEFAULT_REF
        );
        eprintln!("{}", stacked_note(on, name, &how));
    }
    if stays {
        // Best effort: the switch is done whatever the scan says.
        let kept = crate::status::status(&ctx.wc).map_or(0, |s| s.entries.len());
        if kept > 0 {
            eprintln!("{} came along", plural(kept, "uncommitted change"));
        }
    }
    if let Some(note) = note {
        eprintln!("{note}");
    }
    for note in &earlier {
        eprintln!("{note}");
    }
    save_settled(ctx);
    if let Some(l) = left_here {
        eprintln!("note: {}", l.line(name, false));
    }
    if let Some(note) = super::workspace::shared_ref_note(name, &sharing) {
        eprintln!("{note}");
    }
    Ok(0)
}

/// The error for `leep switch NAME` when no branch NAME exists. A name that
/// is a changeset id (a reviewer pasting the id of someone's change) gets
/// pointed at `leep checkout` and the branches already at it, rather than at
/// creating a branch named after the hash.
fn missing_branch(ctx: &Ctx, name: &str) -> CliError {
    let create = format!("branch {name} does not exist; create it with `leep switch -c {name}`");
    if !looks_like_prefix(name) {
        return CliError::not_found(create);
    }
    let Ok((id, _)) = ctx.client.resolve_rev(name) else {
        return CliError::not_found(create);
    };
    let target = &ctx.wc.config.target_ref;
    let mut msg = format!(
        "{name} is a changeset, not a branch; look at it with `leep checkout {id}` \
         (checkout keeps the target ref {target}, so a land would go to {target})"
    );
    let at: Vec<String> = ctx
        .client
        .for_an_extra()
        .refs()
        .map(|r| {
            r.refs
                .into_iter()
                .filter(|(n, h)| *h == id && !is_tag(n))
                .map(|(n, _)| n)
                .collect()
        })
        .unwrap_or_default();
    match at.as_slice() {
        [] => msg.push_str(&format!(
            ", or start a branch there with `leep switch -c <name> {}`",
            short(id)
        )),
        [one] => msg.push_str(&format!(
            ", or work on its branch with `leep switch {}`",
            one_line(one)
        )),
        many => {
            let more = match many.len() - many.len().min(3) {
                0 => String::new(),
                n => format!(" and {n} more"),
            };
            msg.push_str(&format!(
                ", or work on a branch at it with `leep switch <branch>` ({}{more})",
                many[..many.len().min(3)]
                    .iter()
                    .map(|b| one_line(b))
                    .collect::<Vec<_>>()
                    .join(", ")
            ))
        }
    }
    CliError::not_found(msg)
}

/// What a move records before it writes anything: the old base, as
/// [`record_leaving`] left it in memory, with the list as it was.
pub struct Leaving {
    left: ChangesetId,
    head: ChangesetId,
    before: Vec<LeftBehind>,
}

/// Before a move from `left` to `head`: put `left` in the list of commits
/// left behind, as unsettled, in memory only. The move saves it with the
/// first state it writes, so the old base is on disk no later than the new
/// one: a kill after the move's last save still leaves it named.
/// [`settle_leaving`] settles it afterwards; [`unrecord_leaving`] takes it
/// back when the move was refused before anything moved. `None` when the
/// move leaves nothing (`left == head`).
pub fn leaving(
    ctx: &mut Ctx,
    left: Option<ChangesetId>,
    head: ChangesetId,
    old_target: &str,
) -> Option<Leaving> {
    let left = left?;
    let before = record_leaving(ctx, left, head, old_target)?;
    Some(Leaving { left, head, before })
}

/// A move refused before anything moved leaves the list as it was, on
/// disk too (a refused checkout saves its state). A move that started
/// keeps the entry: the run that finishes it settles it.
pub fn unrecord_leaving(ctx: &mut Ctx, l: Option<Leaving>) {
    let Some(l) = l else { return };
    let st = &ctx.wc.state;
    if st.base == Some(l.left) && st.materializing != Some(l.head) {
        ctx.wc.state.left_behind = l.before;
        let _ = ctx.wc.save_state();
    }
}

/// What [`settle_leaving`] found.
pub struct Settled {
    /// The note to print when nothing reaches the old base.
    pub note: Option<String>,
    /// Whether the server answered, or nothing had to be asked. When it
    /// did not, [`settle_earlier`] asks nothing more in this run.
    pub answered: bool,
}

/// After the move: settle what [`leaving`] recorded, in memory.
/// [`save_settled`] saves it once the note is out.
pub fn settle_leaving(ctx: &mut Ctx, l: Option<Leaving>, name: &str, old_target: &str) -> Settled {
    match l {
        None => Settled {
            note: None,
            answered: true,
        },
        Some(l) => settle_left(ctx, l.left, l.head, name, old_target, l.before),
    }
}

/// `left` at the front of the list, unsettled; the list as it was.
fn record_leaving(
    ctx: &mut Ctx,
    left: ChangesetId,
    head: ChangesetId,
    old_target: &str,
) -> Option<Vec<LeftBehind>> {
    if left == head {
        return None;
    }
    // The list as it was: put back as it is when something reaches `left`.
    let before = ctx.wc.state.left_behind.clone();
    let list = &mut ctx.wc.state.left_behind;
    list.retain(|l| l.id != left);
    list.insert(
        0,
        LeftBehind {
            id: left,
            target_ref: old_target.to_string(),
            timestamp: now_secs(),
            held: false,
            unsettled: true,
        },
    );
    bound_left(list);
    Some(before)
}

/// Ask whether anything reaches `left` and settle its entry, in memory:
/// settled when nothing does, the list as it was (`before`) when something
/// does, left unsettled when the server did not answer.
fn settle_left(
    ctx: &mut Ctx,
    left: ChangesetId,
    head: ChangesetId,
    name: &str,
    old_target: &str,
    before: Vec<LeftBehind>,
) -> Settled {
    let answer = left_behind_check(ctx, left, head, old_target);
    let list = &mut ctx.wc.state.left_behind;
    match answer {
        // Not answered: it stays unsettled.
        None => {
            return Settled {
                note: None,
                answered: false,
            }
        }
        Some(true) => {
            if let Some(l) = list.iter_mut().find(|l| l.id == left) {
                l.unsettled = false;
            }
            bound_left(list);
        }
        // Something reaches it: as if it was never asked.
        Some(false) => *list = before,
    }
    Settled {
        note: (answer == Some(true)).then(|| left_behind_line(left, name)),
        answered: true,
    }
}

/// Entries an earlier move recorded and never settled, as a move killed
/// just after its last write leaves them: settled now, in memory, with the
/// note that move would have printed for each that nothing reaches, and
/// dropped silently where something does. [`save_settled`] saves them.
/// Bounded, as the files have already moved: nothing is asked when this
/// move's own question went unanswered (`go_on` false), the questions stop
/// at the first one without an answer, and all of them share
/// [`LEFT_WITHIN`]. What is left stays unsettled for the next move, as
/// does one the server has no changeset for.
pub fn settle_earlier(ctx: &mut Ctx, head: ChangesetId, name: &str, go_on: bool) -> Vec<String> {
    let open: Vec<(ChangesetId, String)> = ctx
        .wc
        .state
        .left_behind
        .iter()
        .filter(|l| l.unsettled && l.id != head)
        .map(|l| (l.id, l.target_ref.clone()))
        .collect();
    let mut notes = Vec::new();
    if !go_on || open.is_empty() {
        return notes;
    }
    let until = std::time::Instant::now() + LEFT_WITHIN;
    let mut changed = false;
    for (id, target) in open {
        let nothing_reaches = match left_behind_check_until(ctx, id, head, &target, until) {
            Asked::Answer(a) => a,
            Asked::Unknown => continue,
            Asked::Nothing => break,
        };
        let list = &mut ctx.wc.state.left_behind;
        if nothing_reaches {
            if let Some(l) = list.iter_mut().find(|l| l.id == id) {
                l.unsettled = false;
            }
            notes.push(left_behind_line(id, name));
        } else {
            list.retain(|l| l.id != id);
        }
        changed = true;
    }
    if changed {
        bound_left(&mut ctx.wc.state.left_behind);
    }
    notes
}

/// Save what [`settle_leaving`] and [`settle_earlier`] settled, once their
/// notes are printed: a move ended before that keeps the entries unsettled
/// on disk, for `leep status` and the next move to name. The marks a look
/// saved meanwhile ([`settle`]) are kept. Best effort.
pub fn save_settled(ctx: &mut Ctx) {
    if let Ok(disk) = WorkCopy::open(&ctx.wc.root) {
        for l in ctx.wc.state.left_behind.iter_mut() {
            l.held |= disk
                .state
                .left_behind
                .iter()
                .any(|d| d.id == l.id && d.held);
        }
    }
    let _ = ctx.wc.save_state();
}

/// Keep the newest [`MAX_LEFT_BEHIND`] settled entries and, apart from
/// them, the newest as many unsettled ones: a record not answered yet never
/// pushes out one that was, and an ordinary switch, whose commit something
/// reaches, drops nothing.
fn bound_left(list: &mut Vec<LeftBehind>) {
    let (mut settled, mut unsettled) = (0, 0);
    list.retain(|l| {
        let n = if l.unsettled {
            &mut unsettled
        } else {
            &mut settled
        };
        *n += 1;
        *n <= MAX_LEFT_BEHIND
    });
}

/// Drop one commit from the working copy's list of those left behind.
fn forget_left(ctx: &mut Ctx, given: &str) -> Result<i32> {
    let given = given.trim().to_ascii_lowercase();
    let hits: Vec<ChangesetId> = ctx
        .wc
        .state
        .left_behind
        .iter()
        .map(|l| l.id)
        .filter(|id| !given.is_empty() && id.to_string().starts_with(&given))
        .collect();
    let id = match hits.as_slice() {
        [one] => *one,
        [] => {
            return Err(CliError::not_found(format!(
                "no commit left behind here starts with {}; `leep branch --left` lists them",
                one_line(&given)
            )))
        }
        many => {
            return Err(CliError::user(format!(
                "{} starts {} commits left behind here; give more of the id",
                one_line(&given),
                many.len()
            )))
        }
    };
    ctx.wc.state.left_behind.retain(|l| l.id != id);
    ctx.wc.save_state()?;
    if ctx.json {
        print_json(&serde_json::json!({ "forgot": id }))?;
    } else {
        outln!(
            "Forgot {} here: switch and status no longer name it; nothing changed on the server",
            short(id)
        );
    }
    Ok(0)
}

/// The commits left behind that nothing has picked up since: not the base's
/// history, nor that of the branch they were made for, nor a branch's head.
/// One recorded before the server answered ([`leaving`]) is settled
/// here: dropped when something reaches it, kept as left behind otherwise.
fn list_left(ctx: &mut Ctx) -> Result<i32> {
    let refs = ctx.client.refs()?.refs;
    let mut out = Vec::new();
    // Unsettled entries, and whether something reaches each.
    let mut settled: Vec<(ChangesetId, bool)> = Vec::new();
    for l in &ctx.wc.state.left_behind {
        let homes = [ctx.wc.state.base, refs.get(&l.target_ref).copied()];
        if refs.values().any(|h| *h == l.id) {
            if l.unsettled {
                settled.push((l.id, true));
            }
            continue;
        }
        // Swept from the server since, if it is not there.
        let cs = match ctx.client.get_changeset(&l.id) {
            Ok(info) => info.changeset,
            Err(e) if e.kind() == ErrorKind::NotFound => continue,
            Err(e) => return Err(e),
        };
        let mut held = false;
        for h in homes.into_iter().flatten() {
            held = held || contained_in(ctx, l.id, h)?;
        }
        if l.unsettled {
            settled.push((l.id, held));
        }
        if !held {
            let subject = cs.message.lines().next().unwrap_or("").to_string();
            out.push((l.clone(), subject));
        }
    }
    if !settled.is_empty() {
        let list = &mut ctx.wc.state.left_behind;
        for (id, reached) in settled {
            if reached {
                list.retain(|l| l.id != id);
            } else if let Some(l) = list.iter_mut().find(|l| l.id == id) {
                l.unsettled = false;
            }
        }
        // Best effort: the next look asks again.
        let _ = ctx.wc.save_state();
    }
    if ctx.json {
        let left: Vec<_> = out
            .iter()
            .map(|(l, subject)| {
                serde_json::json!({
                    "id": l.id, "target_ref": l.target_ref,
                    "timestamp": l.timestamp, "subject": subject
                })
            })
            .collect();
        print_json(&serde_json::json!({ "left": left }))?;
        return Ok(0);
    }
    if out.is_empty() {
        outln!("no commit was left behind here");
        return Ok(0);
    }
    let now = now_secs();
    for (l, subject) in &out {
        let subject = prose_line(subject);
        outln!(
            "{} {subject} (left {}, made for {})",
            short(l.id),
            super::session::ago(now, l.timestamp),
            l.target_ref
        );
        outln!("    leep checkout {}", l.id);
    }
    eprintln!(
        "`leep branch NAME ID` keeps one; until then no ref points at it. \
         `leep branch --left --forget ID` drops one from this list"
    );
    Ok(0)
}

/// The note `leep switch` prints when it leaves `left`, the old base, behind:
/// only when nothing still reaches it. Leaving the head (or history) of the
/// ref we switched away from, or of any other branch, loses nothing. A failed
/// query skips the note; the switch already happened.
pub fn left_behind_note(
    ctx: &Ctx,
    left: ChangesetId,
    head: ChangesetId,
    name: &str,
    old_target: &str,
) -> Option<String> {
    left_behind_check(ctx, left, head, old_target)?.then(|| left_behind_line(left, name))
}

/// Whether nothing reaches `left` once the working copy is at `head`:
/// neither `head`, nor the head of `old_target`, nor any ref's head. `None`
/// when the server could not say.
fn left_behind_check(
    ctx: &Ctx,
    left: ChangesetId,
    head: ChangesetId,
    old_target: &str,
) -> Option<bool> {
    if left == head || contained_in(ctx, left, head).ok()? {
        return Some(false);
    }
    let old_head = ctx.client.get_ref(old_target).ok()?.target;
    if let Some(old_head) = old_head {
        if contained_in(ctx, left, old_head).ok()? {
            return Some(false);
        }
    }
    Some(!ctx.client.refs().ok()?.refs.values().any(|h| *h == left))
}

/// What [`left_behind_check_until`] found out about one entry.
enum Asked {
    /// Whether nothing reaches it.
    Answer(bool),
    /// The server has no such changeset (collected, or another server's):
    /// passed over, left as it is.
    Unknown,
    /// No answer in the time left.
    Nothing,
}

/// [`left_behind_check`] with each request sent once, all of them by
/// `until`.
fn left_behind_check_until(
    ctx: &Ctx,
    left: ChangesetId,
    head: ChangesetId,
    old_target: &str,
    until: std::time::Instant,
) -> Asked {
    let rest = || {
        let d = until.saturating_duration_since(std::time::Instant::now());
        (!d.is_zero()).then_some(d)
    };
    let asked = || -> std::result::Result<bool, bool> {
        // `Err(true)`: the server does not have it; `Err(false)`: no answer.
        let gone = |e: CliError| e.kind() == ErrorKind::NotFound;
        let holds = |of: ChangesetId| -> std::result::Result<bool, bool> {
            let d = rest().ok_or(false)?;
            let f = ctx
                .client
                .merge_base_once(&left, &of, false, d)
                .map_err(gone)?;
            Ok(f.base == Some(left))
        };
        if left == head || holds(head)? {
            return Ok(false);
        }
        let d = rest().ok_or(false)?;
        let old = ctx.client.get_ref_once(old_target, d).map_err(|_| false)?;
        if let Some(old_head) = old.target {
            if holds(old_head)? {
                return Ok(false);
            }
        }
        let d = rest().ok_or(false)?;
        let refs = ctx.client.refs_once(d).map_err(|_| false)?;
        Ok(!refs.refs.values().any(|h| *h == left))
    };
    match asked() {
        Ok(nothing_reaches) => Asked::Answer(nothing_reaches),
        Err(true) => Asked::Unknown,
        Err(false) => Asked::Nothing,
    }
}

fn left_behind_line(left: ChangesetId, name: &str) -> String {
    format!(
        "note: {} is on no branch and not in {name}'s history; return to it with \
         `leep checkout {left}` or keep it with `leep branch <name> {left}`",
        short(left)
    )
}

/// How long [`left_for`] may take in all, every request together: past
/// it, nothing is said.
pub(crate) const LEFT_WITHIN: std::time::Duration = std::time::Duration::from_secs(1);

/// Changesets of the ref's history whose trees [`left_for`] compares: a
/// squash of a left commit has its tree.
const LEFT_TREE_SCAN: u32 = 32;

/// A commit made for a ref and left behind, that the ref does not hold.
#[derive(Clone, Debug, PartialEq, Eq, serde::Serialize)]
pub struct LeftFor {
    /// The newest such commit.
    pub id: ChangesetId,
    pub subject: String,
    /// Unix seconds when a switch or checkout left it.
    pub left_at: i64,
    /// How many more were left for the ref and not found held, looked at
    /// or not.
    pub more: usize,
}

impl LeftFor {
    /// The line `switch` and `status` print, with a command that works
    /// from the ref with a clean working copy: a merge, which
    /// fast-forwards when the ref has not moved since. `dirty`: the
    /// working copy has changes, to commit first.
    pub fn line(&self, target: &str, dirty: bool) -> String {
        let more = match self.more {
            0 => String::new(),
            n => format!(" ({n} more: `leep branch --left`)"),
        };
        format!(
            "{} \"{}\", made for {} and left behind {}, is not on it{more}; \
             bring it back with `leep merge {}`{}",
            short(self.id),
            one_line(&self.subject).replace('"', "\\\""),
            one_line(target),
            super::session::ago(now_secs(), self.left_at),
            self.id,
            if dirty { " after committing" } else { "" }
        )
    }
}

/// The entries left behind for `target` that a look would ask about: not
/// known to be held, and neither `skip` nor `head`. Asks nothing.
pub(crate) fn left_open<'a>(
    ctx: &'a Ctx,
    target: &str,
    head: Option<ChangesetId>,
    skip: Option<ChangesetId>,
) -> Vec<&'a LeftBehind> {
    ctx.wc
        .state
        .left_behind
        .iter()
        .filter(|l| l.target_ref == target && !l.held && Some(l.id) != skip && Some(l.id) != head)
        .collect()
}

/// [`left_for_within`] with the whole [`LEFT_WITHIN`].
pub fn left_for(
    ctx: &Ctx,
    target: &str,
    head: Option<ChangesetId>,
    skip: Option<ChangesetId>,
    look: usize,
) -> Option<LeftFor> {
    left_for_within(ctx, target, head, skip, look, LEFT_WITHIN)
}

/// The newest commit left behind for `target` that its head (`head`, or
/// the ref's own when `None`) does not hold, as far as a look within
/// `within` tells. Held: in its history, held by a squash the server
/// counts, the tree of one of its newest [`LEFT_TREE_SCAN`] changesets
/// that came after the commit left its history (a squash; [`after_fork`]),
/// or a copy a land made. `skip` is not one. At most `look`
/// entries are asked about, newest first; the rest count in `more`.
/// Entries found held are marked, so the next look does not ask again. A
/// 404 passes an entry over in this look only: it may come from a proxy or
/// a missing head as well, and the list is all that still names the
/// commit. No request when nothing was left for `target`; `None` when the
/// server cannot say in time.
pub fn left_for_within(
    ctx: &Ctx,
    target: &str,
    head: Option<ChangesetId>,
    skip: Option<ChangesetId>,
    look: usize,
    within: std::time::Duration,
) -> Option<LeftFor> {
    let mine = left_open(ctx, target, head, skip);
    if mine.is_empty() {
        return None;
    }
    let until = std::time::Instant::now() + within;
    let left = || {
        let d = until.saturating_duration_since(std::time::Instant::now());
        (!d.is_zero()).then_some(d)
    };
    let mut held: Vec<ChangesetId> = Vec::new();
    let answer = (|| {
        let head = match head {
            Some(h) => h,
            None => ctx.client.get_ref_once(target, left()?).ok()?.target?,
        };
        let (asked, rest) = mine.split_at(mine.len().min(look));
        let mut open = Vec::new();
        for l in asked {
            let fork = match ctx.client.merge_base_once(&l.id, &head, true, left()?) {
                Ok(f) if f.base == Some(l.id) || f.bases.contains(&l.id) => {
                    held.push(l.id);
                    continue;
                }
                Ok(f) => f,
                Err(e) if e.kind() == ErrorKind::NotFound => continue,
                Err(_) => return None,
            };
            match ctx.client.get_changeset_once(&l.id, left()?) {
                Ok(info) => open.push((*l, info, fork)),
                Err(e) if e.kind() == ErrorKind::NotFound => {}
                Err(_) => return None,
            }
        }
        if !open.is_empty() {
            let log = ctx.client.log_once(&head, LEFT_TREE_SCAN, left()?).ok()?;
            open.retain(|(l, info, fork)| {
                let same = after_fork(&log.entries, fork)
                    .iter()
                    .any(|e| e.root_tree == info.root_tree);
                if same {
                    held.push(l.id);
                }
                !same
            });
        }
        // Only a server that named the feature in an answer already had.
        let copies = crate::skew::seen().is_some_and(|s| {
            s.features
                .iter()
                .any(|f| f == leep_core::api::FEATURE_LANDED_COPIES)
        });
        if copies && !open.is_empty() {
            let req = leep_core::api::LandedCopiesRequest {
                onto: head,
                changesets: open.iter().map(|(l, ..)| l.id).collect(),
            };
            // A read token may not ask; that is not knowing, not a copy.
            if let Ok(r) = ctx.client.landed_copies_once(&req, left()?) {
                if r.copies.len() == open.len() {
                    let mut copies = r.copies.into_iter();
                    open.retain(|(l, ..)| {
                        let copied = copies.next().flatten().is_some();
                        if copied {
                            held.push(l.id);
                        }
                        !copied
                    });
                }
            }
        }
        let ((l, info, _), others) = open.split_first()?;
        Some(LeftFor {
            id: l.id,
            subject: info
                .changeset
                .message
                .lines()
                .next()
                .unwrap_or("")
                .to_string(),
            left_at: l.timestamp,
            more: others.len() + rest.len(),
        })
    })();
    if !held.is_empty() {
        settle(ctx, &held);
    }
    answer
}

/// The changesets of `log`, the head's newest, newest first, that came
/// after `fork`, the merge base of a left commit with the head: those the
/// commit does not hold, so that one with its tree may be its squash. A
/// commit that undoes a change has the tree of a changeset from before it,
/// which it holds itself. Only a plain line from the head down to the merge
/// base is taken; when that is not sure (the base is not in the log, the
/// line has a merge, the commit shares no history or has several bases with
/// the head) none is, and the commit is named rather than taken for held.
fn after_fork<'a>(
    log: &'a [leep_core::api::ChangesetInfo],
    fork: &leep_core::api::MergeBaseResponse,
) -> &'a [leep_core::api::ChangesetInfo] {
    let Some(base) = fork.base else {
        return &[];
    };
    if fork.bases.iter().any(|b| *b != base) {
        return &[];
    }
    let Some(at) = log.iter().position(|e| e.id == base) else {
        return &[];
    };
    let line = &log[..at];
    let plain = line
        .iter()
        .zip(&log[1..=at])
        .all(|(e, below)| e.changeset.parents == [below.id]);
    if plain {
        line
    } else {
        &[]
    }
}

/// Mark the entries [`left_for`] found held in the working copy's state,
/// read again from disk. Best effort, and silent: only a later look pays if
/// the mark is not kept. `status` writes here under the shared lock
/// ([`crate::wc_lock`] says why that is safe).
fn settle(ctx: &Ctx, held: &[ChangesetId]) {
    let Ok(mut wc) = WorkCopy::open(&ctx.wc.root) else {
        return;
    };
    for l in wc.state.left_behind.iter_mut() {
        l.held |= held.contains(&l.id);
    }
    let _ = wc.save_state();
}

pub fn tag(ctx: &Ctx, args: &TagArgs) -> Result<i32> {
    let Some(short_name) = args.name.as_deref() else {
        if args.delete || args.rev.is_some() {
            return Err(CliError::user("a tag name is required"));
        }
        return list_tags(ctx);
    };
    let full = tag_ref(short_name);
    if args.delete {
        if args.rev.is_some() {
            return Err(CliError::user("`tag -d` takes only a tag name"));
        }
        // Exit 4 as for any name not found: a mistyped name looks the same
        // as a tag a cut-off run already deleted.
        let head = ctx.client.get_ref(&full)?.target.ok_or_else(|| {
            CliError::not_found(format!(
                "tag {short_name} does not exist: already deleted, or never made"
            ))
        })?;
        let label = format!("tag {}", one_line(short_name));
        let gone = matches!(
            swap(ctx, &full, &label, Some(head), None, || {
                format!("tag {short_name} changed while deleting it (409 conflict); run `leep tag` and retry")
            })?,
            Swapped::Gone
        );
        if ctx.json {
            print_json(&serde_json::json!({ "name": short_name, "deleted": head }))?;
        } else if gone {
            outln!("Tag {short_name} is gone (was {})", short(head));
        } else {
            outln!("Deleted tag {short_name} (was {})", short(head));
        }
        return Ok(0);
    }
    let id = target_rev(ctx, args.rev.as_deref())?;
    refname::validate(&full)?;
    let label = format!("tag {}", one_line(short_name));
    let swapped = swap(ctx, &full, &label, None, Some(id), || {
        format!(
            "tag {short_name} already exists; tags never move, delete it with \
             `leep tag -d {short_name}` first"
        )
    })?;
    match swapped {
        // A run again after one cut off once it made the tag: nothing to do.
        Swapped::Already => {
            return Err(CliError::nothing_to_do(format!(
                "{label} already stands at {}",
                short(id)
            )))
        }
        Swapped::MaybeEarlier => {
            return Err(CliError::nothing_to_do(format!(
                "{label} already stands at {}; the answer to this run's write was lost, so \
                 whether this run made it is not known",
                short(id)
            )))
        }
        Swapped::Done | Swapped::Gone => {}
    }
    if ctx.json {
        print_json(&serde_json::json!({ "name": short_name, "target": id }))?;
    } else {
        outln!("Created tag {short_name} at {}", short(id));
    }
    Ok(0)
}

/// A branch `name` was made or deleted: a restack's record that names it
/// no longer says two refs hold the same work. Best effort, as the ref
/// change is done.
fn forget_restack(ctx: &mut Ctx, name: &str) {
    if ctx
        .wc
        .state
        .restacked_from
        .as_ref()
        .is_some_and(|r| r.names(name))
    {
        ctx.wc.state.restacked_from = None;
        let _ = ctx.wc.save_state();
    }
}

/// What a switch refuses before it moves: an operation in progress or cut
/// off, and conflicts. Uncommitted changes are the move's to look at
/// (`materialize`): it goes on when none is on a path it writes.
fn refuse_for_switch(ctx: &Ctx) -> Result<()> {
    ctx.refuse_in_progress()?;
    crate::status::status(&ctx.wc)?.refuse_conflicts()
}

/// After a cut-off switch to `name` was finished at `at`, the changeset it
/// was cut off at: where `name` is now, when that is not `at` (`None` for a
/// ref that is gone), and the line that says so. Best effort: `None` when
/// the server does not answer or is busy, so finishing works without it.
pub(crate) fn ref_since_cut_off(
    ctx: &Ctx,
    name: &str,
    at: ChangesetId,
) -> Option<(Option<ChangesetId>, String)> {
    let now = ctx.client.for_an_extra().get_ref(name).ok()?.target;
    let n = one_line(name);
    let line = match now {
        Some(h) if h == at => return None,
        Some(h) => format!(
            "{n} has moved to {} since the switch was cut off; this working copy is at {}, \
             where the switch was going, and `leep sync` brings it to {n}'s head",
            short(h),
            short(at)
        ),
        None => format!(
            "{n} no longer exists on the server; this working copy is at {}, where the switch \
             was going, and still targets it: `leep switch -c {}` makes it again here, or \
             `leep switch REF` moves to another ref",
            short(at),
            super::log_lines::shell_word(name)
        ),
    };
    Some((now, line))
}

/// The changeset a `leep switch` to `name` was writing when it was cut off,
/// if that is what the working copy holds: nothing else is under way.
fn cut_off_switch_to(ctx: &Ctx, name: &str) -> Option<ChangesetId> {
    let st = &ctx.wc.state;
    let f = st.materializing_for.as_ref()?;
    let ours = f.command == "switch" && f.target_ref.as_deref() == Some(name);
    (ours && st.overlaying.is_none() && st.restack.is_none() && st.merge_in_progress.is_none())
        .then_some(st.materializing?)
}

/// Create branch `name` at `id` and return it. `switching`: for `leep
/// switch -c`, whose refusal names the switch that goes there.
fn create_branch(ctx: &Ctx, name: &str, id: ChangesetId, switching: bool) -> Result<ChangesetId> {
    if is_tag(name) {
        return Err(CliError::user(format!(
            "{TAGS_PREFIX} is reserved for tags; create one with `leep tag`"
        )));
    }
    refname::validate(name)?;
    let label = format!("branch {}", one_line(name));
    let swapped = swap(ctx, name, &label, None, Some(id), || {
        let at = ctx.client.get_ref(name).ok().and_then(|r| r.target);
        exists_line(name, id, at, switching)
    })?;
    if let Swapped::Already = swapped {
        return Err(CliError::user(exists_line(name, id, Some(id), switching)));
    }
    if let Swapped::MaybeEarlier = swapped {
        // Where it would have been made, but perhaps made by someone else
        // before: the answer a run again gives, never taken as this run's.
        return Err(CliError::user(format!(
            "{}; the answer to this run's write was lost, so whether this run made it is not \
             known",
            exists_line(name, id, Some(id), switching)
        )));
    }
    Ok(id)
}

/// The refusal to create `name` at `id` where it exists, at `at` when the
/// server said: a run cut off after it made the branch leaves it at the
/// commit the rerun would make it at, which is worth saying.
fn exists_line(name: &str, id: ChangesetId, at: Option<ChangesetId>, switching: bool) -> String {
    let mut line = match at {
        Some(at) if at == id => format!(
            "branch {name} already exists, at {}, where this would have made it",
            short(at)
        ),
        Some(at) => format!("branch {name} already exists, at {}", short(at)),
        None => format!("branch {name} already exists"),
    };
    if switching {
        let w = shell_word(name);
        line.push_str(&format!("; `leep switch {w}` goes there"));
    }
    line
}

fn delete_branch(ctx: &mut Ctx, name: &str, force: bool) -> Result<i32> {
    if is_tag(name) {
        return Err(CliError::user(format!(
            "{name} is a tag; delete it with `leep tag -d {}`",
            &name[TAGS_PREFIX.len()..]
        )));
    }
    let target = ctx.wc.config.target_ref.clone();
    let target = target.as_str();
    if name == target {
        return Err(CliError::user(format!(
            "cannot delete branch {name}: it is this working copy's target; \
             switch to another branch first"
        )));
    }
    let head = ctx
        .client
        .get_ref(name)?
        .target
        .ok_or_else(|| CliError::not_found(format!("branch {name} does not exist")))?;
    // A branch landed with `land --squash` is in the target only as the
    // squash: deleting it is safe when that squash holds its tip and
    // stands (ADR 0129), and only then.
    let mut squash = None;
    if !force {
        let target_head = ctx.client.get_ref(target)?.target;
        let merged = match target_head {
            Some(t) => contained_in(ctx, head, t)?,
            None => false,
        };
        if !merged {
            let held = match target_head {
                Some(t) => crate::held_squash::squashed_tip(&ctx.remote(), head, t),
                None => crate::held_squash::SquashedTip::NotHeld,
            };
            if let Some(why) = held.refusal(name, target) {
                return Err(CliError::user(why));
            }
            if let crate::held_squash::SquashedTip::Holds { squash: s } = held {
                squash = Some(s);
            }
        }
    }
    let label = format!("branch {}", one_line(name));
    let gone = matches!(
        swap(ctx, name, &label, Some(head), None, || {
            format!(
                "branch {name} moved while deleting it (409 conflict); run `leep branch` and retry"
            )
        })?,
        Swapped::Gone
    );
    forget_restack(ctx, name);
    if ctx.json {
        let mut v = serde_json::json!({ "name": name, "deleted": head });
        if let Some(s) = squash {
            v["squash"] = serde_json::json!(s);
        }
        print_json(&v)?;
    } else {
        let deleted = if gone {
            format!("Branch {name} is gone")
        } else {
            format!("Deleted branch {name}")
        };
        match squash {
            Some(s) => outln!(
                "{deleted} (was {}); {} holds it as squash {}",
                short(head),
                one_line(target),
                short(s)
            ),
            None => outln!("{deleted} (was {})", short(head)),
        }
        eprintln!("{}", deleted_note(name, head));
    }
    Ok(0)
}

fn list_branches(ctx: &Ctx) -> Result<i32> {
    let mut resp = ctx.client.refs()?;
    resp.refs.retain(|n, _| !is_tag(n));
    if ctx.json {
        print_json(&resp)?;
        return Ok(0);
    }
    for line in branch_lines(&resp.refs, &ctx.wc.config.target_ref) {
        outln!("{line}");
    }
    Ok(0)
}

/// One line per branch, `*` marking the working copy's target. A target that
/// does not exist yet (a fresh repository) is still shown.
fn branch_lines(refs: &BTreeMap<String, ChangesetId>, current: &str) -> Vec<String> {
    let mut lines: Vec<String> = refs
        .iter()
        .map(|(name, id)| {
            let mark = if name == current { '*' } else { ' ' };
            format!("{mark} {} {}", one_line(name), short(id))
        })
        .collect();
    if !refs.contains_key(current) {
        lines.push(format!("* {} (not created yet)", one_line(current)));
    }
    lines
}

fn list_tags(ctx: &Ctx) -> Result<i32> {
    let mut resp = ctx.client.refs()?;
    resp.refs.retain(|n, _| is_tag(n));
    if ctx.json {
        print_json(&resp)?;
        return Ok(0);
    }
    for (name, id) in &resp.refs {
        outln!("{} {}", one_line(&name[TAGS_PREFIX.len()..]), short(id));
    }
    Ok(0)
}

/// The revision to point a new ref at: `rev`, else the working copy base.
fn target_rev(ctx: &Ctx, rev: Option<&str>) -> Result<ChangesetId> {
    match rev {
        Some(r) => ctx.remote().resolve(r),
        None => ctx.wc.state.base.ok_or_else(|| {
            CliError::user("working copy has no base yet; commit first or give a REV")
        }),
    }
}

/// How long each look at a ref around a write may take.
const LOOK: std::time::Duration = std::time::Duration::from_secs(5);

/// What a ref write with no answer came to ([`cas_or_look`]).
pub(crate) enum Wrote {
    /// The server's answer.
    Answer(CasRefResponse),
    /// No answer, and the ref was found where the write asked, with the
    /// write known to be this run's.
    Found,
    /// No answer; the ref stands where the write asked, but it may have
    /// stood there before this run sent anything.
    MaybeEarlier,
    /// No answer that says what came of it; the write may or may not have
    /// been carried out.
    Unsure(CliError, Why),
}

/// Why a ref write may or may not have been carried out.
pub(crate) use crate::error::Unsure as Why;

/// One compare-and-swap whose answer may be lost. The write is never sent
/// again; the ref is read once instead. `absent_seen`, for a create: the
/// ref was seen absent just before this write, so a ref found at the id
/// asked for was made after that look. A delete found gone says only that
/// the ref is gone now.
pub(crate) fn cas_or_look(
    ctx: &Ctx,
    name: &str,
    req: &CasRefRequest,
    absent_seen: bool,
) -> Result<Wrote> {
    let (e, why) = match ctx.client.cas_ref(name, req) {
        Ok(r) => return Ok(Wrote::Answer(r)),
        Err(e) => match why_unsure(&e) {
            Some(why) => (e, why),
            None => return Err(e),
        },
    };
    match ctx.client.get_ref_once(name, LOOK) {
        Ok(r) if r.target == req.new => {
            crate::changes::changed();
            // A create found at its id after the ref was seen absent: made
            // by this write, or by another client's create of the same ref
            // at the same id between that look and this write. Going on is
            // harmless then: the ref stands exactly where it would if this
            // write had won, nothing here moves it again, and the other
            // client's own answer tells it what it did.
            if req.new.is_some() && !absent_seen {
                Ok(Wrote::MaybeEarlier)
            } else {
                Ok(Wrote::Found)
            }
        }
        _ => Ok(Wrote::Unsure(e, why)),
    }
}

/// Why a failed ref write may have been carried out, or `None` where it
/// certainly was not ([`CliError::unsure`]).
fn why_unsure(e: &CliError) -> Option<Why> {
    e.unsure()
}

/// The error for a ref write that may or may not have been carried out:
/// `what` is what it did ("making branch X"), `shown` the ref as `leep
/// refs` lists it, `next` what finishes or shows it.
pub(crate) fn unsure(e: CliError, why: Why, what: &str, next: &str) -> CliError {
    let said = match why {
        Why::Lost => "the answer was lost",
        Why::ServerError => "the server reported an error",
        Why::TimedOut => "the server stopped the request at its time limit",
    };
    e.map_message(|m| format!("{what} may or may not have been done: {m}"))
        .with_hint(format!("{said}; {next}"))
}

/// What a swap came to, for its caller's output.
enum Swapped {
    /// Answered, or found done with the write known to be this run's (a
    /// note said so).
    Done,
    /// A delete whose answer was lost, the ref found gone (a note said so).
    Gone,
    /// A create whose answer was lost, the ref found at the id asked for
    /// but perhaps there before.
    MaybeEarlier,
    /// A create that found the ref already at the id asked for, before it
    /// sent anything or in the server's refusal: nothing was written.
    Already,
}

/// One compare-and-swap; `lost` explains a lost race: the ref already exists
/// (create) or moved (delete). `label` names the ref in words ("branch X",
/// "tag v1"). A create first looks at the ref: one there is refused with
/// `lost`, before anything is sent.
fn swap(
    ctx: &Ctx,
    name: &str,
    label: &str,
    expected: Option<ChangesetId>,
    new: Option<ChangesetId>,
    lost: impl FnOnce() -> String,
) -> Result<Swapped> {
    let mut absent_seen = false;
    if expected.is_none() {
        match ctx.client.get_ref_once(name, LOOK) {
            Ok(r) if r.target.is_some() && r.target == new => return Ok(Swapped::Already),
            Ok(r) if r.target.is_some() => return Err(CliError::user(lost())),
            Ok(_) => absent_seen = true,
            Err(_) => {}
        }
    }
    let req = CasRefRequest {
        expected,
        new,
        ..CasRefRequest::default()
    };
    let resp = match cas_or_look(ctx, name, &req, absent_seen)? {
        Wrote::Answer(r) => r,
        Wrote::Found => {
            match new {
                Some(id) => eprintln!(
                    "note: the answer to making {label} was lost; it stands at {}, where this \
                     asked, and was not there when this run looked just before, so this goes on",
                    short(id)
                ),
                None => eprintln!(
                    "note: the answer to deleting {label} was lost; {label} is gone now, so this \
                     goes on"
                ),
            }
            return Ok(match new {
                Some(_) => Swapped::Done,
                None => Swapped::Gone,
            });
        }
        Wrote::MaybeEarlier => return Ok(Swapped::MaybeEarlier),
        Wrote::Unsure(e, why) => {
            let w = shell_word(name);
            let what = match new {
                Some(_) => format!("making {label}"),
                None => format!("deleting {label}"),
            };
            return Err(unsure(
                e,
                why,
                &what,
                &format!(
                    "`leep refs` shows whether {w} is there and where, once the server answers"
                ),
            ));
        }
    };
    if resp.ok {
        Ok(Swapped::Done)
    } else if expected.is_none() && resp.current.is_some() && resp.current == new {
        Ok(Swapped::Already)
    } else if expected.is_none() {
        // A create loses only to a ref that exists: a state, not a race.
        Err(CliError::user(lost()))
    } else {
        Err(CliError::lost_race(lost()))
    }
}

/// Whether `a` is in the history of `b` (inclusive), by the merge base.
fn contained_in(ctx: &Ctx, a: ChangesetId, b: ChangesetId) -> Result<bool> {
    Ok(ctx.client.merge_base(&a, &b)?.base == Some(a))
}

#[cfg(test)]
mod tests {
    use leep_core::Hash;

    use super::*;

    #[test]
    fn current_branch_is_starred() {
        let id = ChangesetId(Hash::of_blob(b"x"));
        let refs = BTreeMap::from([("dev".to_string(), id), ("main".to_string(), id)]);
        let s = short(id);
        assert_eq!(
            branch_lines(&refs, "main"),
            [format!("  dev {s}"), format!("* main {s}")]
        );
        assert_eq!(
            branch_lines(&BTreeMap::new(), "main"),
            ["* main (not created yet)"]
        );
    }
}
