//! `leep land --squash`: land a branch as one changeset, with exactly the
//! tree its head has.
//!
//! The working copy's files are never an input. The changeset is made from
//! the server's diff between the branch's head and its merge base with the
//! target, and has that base as its parent. So it holds the branch's changes
//! and nothing else, and when the target has moved on the server rebases it
//! like any land. The manual `reset` and `commit` steps put the branch's
//! tree on the target's head, which undid what had landed in between.

use std::collections::{BTreeMap, BTreeSet};
use std::path::PathBuf;

use clap::Args;
use leep_core::api::{
    Authorship, CasRefRequest, DiffEntry, ExpectedHead, LandResponse, MergeRequest, MergeResponse,
};
use leep_core::{outln, Changeset, ChangesetId, FileChange, RepoPath};

use super::commit::{self, with_trailers, CommitArgs};
use super::land::{land_creating, land_json, review_guidance, session_line};
use super::land_expect::{self, ExpectArgs};
use super::review_range::{landing_range, RANGE_CAP};
use super::{land_check, print_json, Ctx};
use crate::client::LogQuery;
use crate::error::{CliError, ErrorKind, Result};
use crate::fmt::{one_line, plural, short};
use crate::materialize::materialize;
use crate::overlay::contained_in;
use crate::sign::{AuthorKey, Checked};
use crate::snapshot;
use crate::state::PendingSquash;

/// What only a squash takes: it makes a changeset, so what `commit` does.
#[derive(Args, Debug, Default, Clone)]
pub struct SquashArgs {
    /// Land the branch as one changeset with the tree its head has. Needs
    /// `--ref` and a message.
    #[arg(long, conflicts_with = "create")]
    pub squash: bool,
    /// With --squash: refuse when the target has moved past what the branch
    /// holds, so that what lands is exactly the tree you checked.
    #[arg(long, requires = "squash")]
    pub exact: bool,
    /// With --squash: squash from the target as it was before a squash of
    /// part of this branch landed on it, even though that brings back what
    /// the branch undid of it since (see "A branch stacked on a squashed
    /// branch" in docs/CLI.md).
    #[arg(long, requires = "squash")]
    pub against_old_base: bool,
    /// With --squash: the changeset's message; repeat for more paragraphs.
    #[arg(short, long, value_name = "MESSAGE", requires = "squash")]
    pub message: Vec<String>,
    /// With --squash: read the message from this file, or stdin for `-`.
    #[arg(
        short = 'F',
        long,
        value_name = "FILE",
        requires = "squash",
        conflicts_with = "message"
    )]
    pub file: Option<PathBuf>,
    /// With --squash: append the trailer `KEY: VALUE` to the message
    /// (repeatable). The branch's `Co-Authored-By` trailers are kept anyway.
    #[arg(long = "trailer", value_name = "KEY=VALUE", requires = "squash")]
    pub trailers: Vec<String>,
    /// With --squash: the author, as for `leep commit`.
    #[arg(long, requires = "squash")]
    pub author: Option<String>,
    // The rest can come from the environment, where `requires` would refuse
    // every plain land.
    /// With --squash: sign the changeset with this private key file.
    #[arg(long, env = "LEEP_SIGNING_KEY", value_name = "KEYFILE")]
    pub sign: Option<PathBuf>,
    /// With --squash: the model that produced the change.
    #[arg(long, env = "LEEP_AGENT_MODEL")]
    pub agent_model: Option<String>,
    /// With --squash: the agent session identifier.
    #[arg(long, env = "LEEP_AGENT_SESSION")]
    pub agent_session: Option<String>,
    /// With --squash: the prompt that led to the change.
    #[arg(long, env = "LEEP_AGENT_PROMPT")]
    pub agent_prompt: Option<String>,
    /// With --squash: test results or commands the agent ran.
    #[arg(long, env = "LEEP_AGENT_TESTS")]
    pub agent_tests: Option<String>,
}

impl SquashArgs {
    fn as_commit(&self) -> CommitArgs {
        CommitArgs {
            message: self.message.clone(),
            file: self.file.clone(),
            author: self.author.clone(),
            agent_model: self.agent_model.clone(),
            agent_session: self.agent_session.clone(),
            agent_prompt: self.agent_prompt.clone(),
            agent_tests: self.agent_tests.clone(),
            sign: self.sign.clone(),
            trailers: self.trailers.clone(),
            ..CommitArgs::default()
        }
    }
}

/// The branch, the target and the message a squash needs, or the refusal
/// when one is missing; a check asks for them as the land does.
fn inputs<'a>(
    ctx: &Ctx,
    target: Option<&'a str>,
    args: &SquashArgs,
) -> Result<(String, &'a str, String)> {
    let branch = ctx.wc.config.target_ref.clone();
    let target = target.ok_or_else(|| {
        CliError::user("a squash must name the ref it lands on")
            .with_hint("`leep land --squash --ref main -m \"area: what and why\"`")
    })?;
    if target == branch {
        return Err(CliError::user(format!(
            "this working copy is on {branch} itself; a squash lands a branch on another ref"
        ))
        .with_hint(format!(
            "`leep switch BRANCH` first, then `leep land --squash --ref {target}`"
        )));
    }
    let given = match &args.file {
        Some(f) => Some(super::message_file(f)?),
        None => super::paragraphs(&args.message).filter(|m| !m.trim().is_empty()),
    };
    let given = given.ok_or_else(|| {
        CliError::user("a squash needs a message").with_hint(format!(
            "`leep land --squash --ref {target} -m \"area: what and why\"`, or `-F FILE`"
        ))
    })?;
    Ok((branch, target, given))
}

pub fn run(
    ctx: &mut Ctx,
    target: Option<&str>,
    args: &SquashArgs,
    expect: &ExpectArgs,
) -> Result<i32> {
    let (branch, target, given) = inputs(ctx, target, args)?;
    let key = args
        .sign
        .as_deref()
        .filter(|p| !p.as_os_str().is_empty())
        .map(AuthorKey::load)
        .transpose()?;
    ctx.refuse_interrupted()?;
    ctx.require_clean()?;
    let tip =
        ctx.wc.state.base.ok_or_else(|| {
            CliError::user("nothing to land: this working copy has no commits yet")
        })?;
    // Before anything is made or moved, the branch included. A squash
    // whose land got no answer is sent again uncompared here: it may be
    // what moved the target, and the server answers from its record of
    // the land id before it compares `expect`.
    let resend = unanswered(ctx, tip, target).is_some();
    let want = expected_before(ctx, target, expect, !resend)?;
    let brought = land_merges(ctx, &branch, tip, target)?;
    let moved = brought.map(|from| (branch.as_str(), from, tip));
    let done = squash_and_land(
        ctx, &branch, tip, target, &given, args, key, moved, expect, want,
    );
    if let (Err(_), Some(from)) = (&done, brought) {
        eprintln!(
            "note: {branch} moved from {} to {} with the clean merges of {target} this \
             command landed there, and the squash did not finish here; running it again goes \
             on from there, and lands it once",
            short(from),
            short(tip)
        );
    }
    done
}

/// The squash itself, once the branch's head is the working copy's base.
#[allow(clippy::too_many_arguments)]
fn squash_and_land(
    ctx: &mut Ctx,
    branch: &str,
    tip: ChangesetId,
    target: &str,
    given: &str,
    args: &SquashArgs,
    key: Option<AuthorKey>,
    branch_moved: Option<BranchMoved>,
    expect: &ExpectArgs,
    want: Option<ExpectedHead>,
) -> Result<i32> {
    let branch = branch.to_string();
    let given = given.to_string();
    // `--expect-parent` expects the head the squash is built on, so a
    // squash on an older head is refused here, as `--exact` refuses it.
    let mut exact = args.clone();
    exact.exact |= expect.expect_parent;
    let args = &exact;
    let resent = unanswered(ctx, tip, target);
    let (id, checked) = match resent {
        Some(id) => {
            eprintln!(
                "the last squash of {} onto {target} got no answer; sending {} again",
                short(tip),
                short(id)
            );
            let checked = match key {
                Some(_) => Some(check_unanswered(ctx, id, tip, target, &given, args)?),
                None => None,
            };
            (id, checked)
        }
        None => match prepare(ctx, &branch, tip, target, &given, args, Run::Land)? {
            Prepared::Squash(id, checked) => (id, checked),
            Prepared::Unstored(_) => {
                return Err(CliError::server(
                    "leep made a squash it did not store; nothing landed",
                ))
            }
            Prepared::Already { head, why } => {
                return already_there(ctx, &branch, tip, target, head, why, branch_moved, false)
            }
        },
    };
    // A changeset made by an earlier try is signed too: that try may have been
    // refused for want of a signature.
    if let Some(k) = &key {
        let c = checked.ok_or_else(|| {
            CliError::server("leep did not check what it was about to sign; nothing was signed")
        })?;
        let s = ctx.client.add_signature(&id, &k.sign(&c)).map_err(|e| {
            CliError::user(format!(
                "could not sign {}: {e}; not landed, run it again",
                short(id)
            ))
        })?;
        eprintln!(
            "signed as {} (key {})",
            crate::fmt::one_line(&s.name),
            crate::fmt::one_line(&s.key_id)
        );
    }
    let want = expected_after(ctx, id, expect, want)?;
    if !ctx.json {
        match want {
            Some(w) => eprintln!(
                "landing {} on {target}, {}",
                short(id),
                land_expect::describe(w, target)
            ),
            None => eprintln!("landing {} on {target}", short(id)),
        }
    }
    let result = land_creating(ctx, id, target, false, want);
    let (reply, _) = result
        .map_err(|e| land_expect::hint_head_moved(review_guidance(ctx, e, target), target, id))?;
    let resp = reply.answer;
    match &resp {
        LandResponse::Landed {
            landed, rebased, ..
        } => {
            ctx.wc.state.pending_squash = None;
            ctx.wc.save_state()?;
            // Read after the land: a failure here must not end the
            // command, which has landed.
            let unchecked = match (resent, want) {
                (Some(_), Some(w)) => landed_elsewhere(ctx, *landed, reply.moved, w),
                _ => Ok(false),
            };
            let moved = follow(ctx, &branch, target, *landed);
            if ctx.json {
                let mut v = land_json(&resp, target)?;
                match &unchecked {
                    Ok(true) => v["expect_checked"] = false.into(),
                    Ok(false) => {}
                    Err(_) => v["expect_checked"] = serde_json::Value::Null,
                }
                v["squashed"] = serde_json::json!({ "ref": branch, "head": tip, "changeset": id });
                add_moved(&mut v, branch_moved);
                print_json(&v)?;
            } else {
                outln!("Landed {landed} on {target}: {branch} as one changeset");
                if let Some(line) = session_line(ctx, id, *landed) {
                    outln!("{line}");
                }
            }
            if *rebased && *landed != id {
                eprintln!("{}", rebased_text(ctx, id, *landed, target, tip));
            }
            match moved {
                Ok(()) => eprintln!(
                    "this working copy now targets {target}; `leep switch {branch}` goes back. \
                     A plain `leep land` here is refused until you name the ref once \
                     (`leep land --ref {target}`) or run `leep switch {target}`"
                ),
                // It landed, so failing here would say the wrong thing.
                Err(e) => eprintln!(
                    "warning: it landed, but the working copy could not move to it: {e}\n\
                     `leep switch {target}` tries again"
                ),
            }
            // Exit 1, not 0, in both: a script that named the head must not
            // read this as a land on it.
            if let Err(e) = &unchecked {
                eprintln!(
                    "warning: it landed as {landed}, but whether the earlier try, whose answer \
                     was lost, expected the same head could not be read: {e}\n\
                     `leep log -n 2 {landed}` shows its first parent: if that is not {}, it \
                     landed without this check",
                    match want {
                        Some(ExpectedHead::Head(h)) => short(h),
                        _ => "the head expected".to_string(),
                    }
                );
                return Ok(crate::error::exit::USER);
            }
            if unchecked.is_ok_and(|u| u) {
                eprintln!(
                    "warning: it landed earlier, without this check, as {landed}: the try whose \
                     answer was lost did not expect {}, and the server answered this one from \
                     its record of that land",
                    match want {
                        Some(ExpectedHead::Head(h)) => short(h),
                        _ => "that head".to_string(),
                    }
                );
                return Ok(crate::error::exit::USER);
            }
            Ok(0)
        }
        LandResponse::Conflicts {
            onto, conflicts, ..
        } => {
            ctx.wc.state.pending_squash = None;
            ctx.wc.save_state()?;
            let paths: Vec<String> = conflicts
                .iter()
                .map(|c| crate::fmt::one_line(c.path.as_str()))
                .collect();
            Err(merge_first(
                &format!(
                    "{branch} conflicts with what landed on {target} (now {}) in {}",
                    short(*onto),
                    paths.join(", ")
                ),
                target,
                &branch,
            ))
        }
    }
}

/// Whether `at` has every path in `changed` as `tip` has it: content, kind
/// and absence. One whole diff of `at` against `tip`, every page of it;
/// a squash pays it once when its target has moved.
fn holds(
    ctx: &Ctx,
    at: ChangesetId,
    tip: ChangesetId,
    changed: &BTreeSet<RepoPath>,
) -> Result<bool> {
    let diff = ctx.client.diff(Some(&at), &tip, None)?;
    Ok(!diff.entries.iter().any(|e| changed.contains(&e.path)))
}

/// Changesets of the target looked at to name the one that landed a branch.
const NAME_WALK: usize = 200;
/// Of those, the ones that touch the branch's paths that are checked.
const NAME_CHECKS: usize = 8;

/// The changeset on the target that made `changed` what `tip` has: in the
/// log's order from `head` (newest generation first, up to `base` or
/// [`NAME_WALK`] entries), the first that touches them, holds them, and
/// whose first parent does not. A squash landed once, or the copy of the
/// branch's head when it landed commit by commit. `None` when the walk
/// does not find it within its bounds; the caller then names none, never
/// a wrong one. Up to two diffs per changeset checked.
fn landed_as(
    ctx: &Ctx,
    head: ChangesetId,
    base: ChangesetId,
    tip: ChangesetId,
    changed: &BTreeSet<RepoPath>,
) -> Result<Option<ChangesetId>> {
    let log = ctx.client.log_all(&head, &LogQuery::default(), NAME_WALK)?;
    let touching = log
        .entries
        .iter()
        .take_while(|e| e.id != base)
        .filter(|e| e.changeset.changes.keys().any(|p| changed.contains(p)))
        .take(NAME_CHECKS);
    for e in touching {
        if !holds(ctx, e.id, tip, changed)? {
            continue;
        }
        match e.changeset.parents.first() {
            Some(p) if holds(ctx, *p, tip, changed)? => continue,
            _ => return Ok(Some(e.id)),
        }
    }
    Ok(None)
}

/// Before a squash this folder recorded is signed: it must hash to its id,
/// sit on `onto` and hold exactly the changes from `onto` to `tip`.
fn check_recorded(
    ctx: &Ctx,
    id: ChangesetId,
    onto: Option<ChangesetId>,
    tip: ChangesetId,
    want: crate::sign::Expected,
) -> Result<(Checked, Changeset)> {
    let onto = onto.ok_or_else(|| CliError::user("no squash is recorded here"))?;
    let diff = ctx.client.diff(Some(&onto), &tip, None)?;
    let changes = squash_changes(diff.entries);
    crate::sign::check_fetched(
        &ctx.client,
        id,
        &crate::sign::Expected {
            parents: Some(&[onto]),
            changes: Some(&changes),
            ..want
        },
    )
}

/// Before the squash a lost answer left open is signed. The record comes
/// from this folder, so besides what [`check_recorded`] checks, its author
/// and message must be the ones this command writes now: else nothing is
/// signed or landed, and the record stays for a run that gives them.
fn check_unanswered(
    ctx: &Ctx,
    id: ChangesetId,
    tip: ChangesetId,
    target: &str,
    given: &str,
    args: &SquashArgs,
) -> Result<Checked> {
    let onto = ctx.wc.state.pending_squash.as_ref().map(|s| s.onto);
    let (checked, cs) = check_recorded(ctx, id, onto, tip, Default::default())?;
    let cargs = args.as_commit();
    let author = commit::author(ctx, &cargs)?;
    let message = squash_message(ctx, tip, target, given, &cargs)?;
    let mut differs = Vec::new();
    if cs.author != author {
        differs.push(format!(
            "its author is {}, and this command's is {}",
            one_line(&cs.author),
            one_line(&author)
        ));
    }
    if cs.message != message {
        let first = |m: &str| one_line(m.lines().next().unwrap_or_default());
        differs.push(format!(
            "its message (\"{}\") is not the one given (\"{}\")",
            first(&cs.message),
            first(&message)
        ));
    }
    if differs.is_empty() {
        return Ok(checked);
    }
    Err(CliError::user(format!(
        "the squash {} that got no answer was not signed or landed: {}",
        short(id),
        differs.join("; ")
    ))
    .with_hint(
        "it is still recorded here; the same command with the message and author of the \
         first try sends it again",
    ))
}

/// The changes a squash of the diff from its parent to the branch's head
/// records, where it is made and where it is checked alike.
fn squash_changes(entries: Vec<DiffEntry>) -> BTreeMap<RepoPath, FileChange> {
    entries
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
        .collect()
}

/// The message of the squash of `tip`: `given`, with the branch's
/// `Co-Authored-By` trailers and those the command adds.
fn squash_message(
    ctx: &Ctx,
    tip: ChangesetId,
    target: &str,
    given: &str,
    cargs: &CommitArgs,
) -> Result<String> {
    let mut trailers = co_authors(ctx, tip, target)?;
    trailers.extend(commit::trailers(ctx, cargs)?);
    Ok(with_trailers(given, &trailers))
}

/// The squash of `tip` a lost answer left open. Its land is sent again as it
/// was: `target` may hold it already, and a new changeset would land twice.
fn unanswered(ctx: &Ctx, tip: ChangesetId, target: &str) -> Option<ChangesetId> {
    let (s, l) = (
        ctx.wc.state.pending_squash.as_ref()?,
        ctx.wc.state.pending_land.as_ref()?,
    );
    (s.tip == tip && s.target_ref == target && l.changeset == s.changeset && l.target_ref == target)
        .then_some(s.changeset)
}

/// What [`prepare`] found to land.
enum Prepared {
    /// The squash, and with `--sign` its checked id.
    Squash(ChangesetId, Option<Checked>),
    /// For a check: the squash a land would make, not stored.
    Unstored(Changeset),
    /// A squash would land a changeset that changes nothing.
    Already { head: ChangesetId, why: Already },
}

/// Why there is nothing to land. The two differ when the target has since
/// changed the branch's files back: then only the second lands again.
enum Already {
    /// The branch's head is in the target's history. What the target did
    /// after it, a revert included, stands: a land must not undo it.
    InHistory,
    /// The target has every file the branch changes as its head has it;
    /// the changeset that put them there, when it is found.
    HasFiles(Option<ChangesetId>),
}

/// Nothing is made or moved, so this is a success (exit 0); typically a
/// land run twice. A squash left waiting for a review is settled with it.
/// The working copy stays on the branch. A `check` saves nothing.
#[allow(clippy::too_many_arguments)]
fn already_there(
    ctx: &mut Ctx,
    branch: &str,
    tip: ChangesetId,
    target: &str,
    head: ChangesetId,
    why: Already,
    moved: Option<BranchMoved>,
    check: bool,
) -> Result<i32> {
    if ctx.wc.state.pending_squash.is_some() && !check {
        ctx.wc.state.pending_squash = None;
        ctx.wc.save_state()?;
    }
    let (reason, landed_as) = match why {
        Already::InHistory => ("in_history", None),
        Already::HasFiles(id) => ("has_files", id),
    };
    if ctx.json {
        // The land answer's shape, so decoders keep working; `squashed`
        // names no changeset, since none was made. `nothing_to_land` is
        // what says that nothing landed.
        let mut v = serde_json::json!({
            "status": "landed",
            "landed": head,
            "rebased": false,
            "attempts": 0,
            "target_ref": target,
            "squashed": { "ref": branch, "head": tip, "changeset": null },
            "nothing_to_land": { "reason": reason, "landed_as": landed_as },
        });
        if check {
            v["check"] = true.into();
            v["would"] = "nothing".into();
            add_would_move(&mut v, moved);
        } else {
            add_moved(&mut v, moved);
        }
        print_json(&v)?;
        return Ok(0);
    }
    match (reason, landed_as) {
        ("in_history", _) => {
            outln!("nothing to land: {branch}'s head {tip} is already in {target}'s history")
        }
        (_, Some(id)) => {
            outln!("nothing to land: {target} already has {branch}'s files (landed as {id})")
        }
        _ => outln!("nothing to land: {target} already has {branch}'s files"),
    }
    Ok(0)
}

/// Make the one changeset: every check comes first, so a refusal leaves
/// nothing behind.
fn prepare(
    ctx: &mut Ctx,
    branch: &str,
    tip: ChangesetId,
    target: &str,
    message: &str,
    args: &SquashArgs,
    run: Run,
) -> Result<Prepared> {
    let cargs = &args.as_commit();
    // A check that found clean merges to land on the branch first checks
    // the squash of the local tip, which they lead to.
    if !matches!(run, Run::Check { merges: true }) {
        check_at_branch_head(ctx, branch, tip)?;
    }
    let checking = matches!(run, Run::Check { .. });
    let head = ctx.client.get_ref(target)?.target.ok_or_else(|| {
        CliError::not_found(format!("ref {target} does not exist"))
            .with_hint("`leep refs` lists the refs there are")
    })?;
    let found = ctx.client.merge_base_counting(&tip, &head)?;
    let base = found.base.ok_or_else(|| {
        CliError::user(format!("{branch} shares no history with {target}"))
            .with_hint("`leep land` takes only work that started from the ref it lands on")
    })?;
    // Before --exact can refuse: a target that moved by landing this very
    // branch has nothing to take from it.
    if base == tip {
        return Ok(Prepared::Already {
            head,
            why: Already::InHistory,
        });
    }
    let diff = ctx.client.diff(Some(&base), &tip, None)?;
    let changed: BTreeSet<RepoPath> = diff.entries.iter().map(|e| e.path.clone()).collect();
    if base != head && !changed.is_empty() && holds(ctx, head, tip, &changed)? {
        let why = Already::HasFiles(landed_as(ctx, head, base, tip, &changed)?);
        return Ok(Prepared::Already { head, why });
    }
    if base != head && !args.against_old_base {
        squashed_below(ctx, &found, tip, head, base, branch, target)?;
    }
    let base = fork(ctx, branch, tip, target, head, base, args.exact)?;
    if diff.entries.is_empty() {
        return Err(CliError::nothing_to_do(format!(
            "nothing to land: {branch} changes no file"
        )));
    }

    let message = squash_message(ctx, tip, target, message, cargs)?;
    // A check signs nothing.
    let signing = args.sign.is_some() && !checking;
    // Asked first only when signing, which also compares it.
    let author = match signing {
        true => Some(commit::author(ctx, cargs)?),
        false => None,
    };
    // A refused land (one waiting for a review) is tried again with the same
    // changeset, or the approval of it would be for nothing. A signed one
    // also needs this author: else a new squash is made, with it.
    if let Some(s) = &ctx.wc.state.pending_squash {
        if s.tip == tip && s.target_ref == target && s.onto == base {
            let id = s.changeset;
            let old = ctx.client.get_changeset(&id);
            if old.is_ok_and(|i| {
                i.changeset.message == message
                    && author.as_ref().is_none_or(|a| i.changeset.author == *a)
            }) {
                let checked = if signing {
                    let want = crate::sign::Expected {
                        author: author.as_deref(),
                        message: Some(&message),
                        ..Default::default()
                    };
                    Some(check_recorded(ctx, id, Some(base), tip, want)?.0)
                } else {
                    None
                };
                return Ok(Prepared::Squash(id, checked));
            }
        }
    }

    let changes = squash_changes(diff.entries);
    let n = changes.len();
    let author = match author {
        Some(a) => a,
        None => commit::author(ctx, cargs)?,
    };
    let cs = Changeset {
        parents: vec![base],
        author,
        timestamp: snapshot::now_secs(),
        message,
        changes,
        extra: commit::extra(ctx, cargs),
    };
    if checking {
        return Ok(Prepared::Unstored(cs));
    }
    let id = create_claiming(ctx, &cs, tip, branch, target)?;
    let checked = signing
        .then(|| crate::sign::check_made(&cs, id))
        .transpose()?;
    // The whole promise of the command, so it is checked and not assumed.
    let left = ctx.client.diff(Some(&tip), &id, None)?.entries;
    if !left.is_empty() {
        return Err(CliError::server(format!(
            "the squash {} differs from {branch} in {}; nothing landed",
            short(id),
            plural(left.len(), "file")
        )));
    }
    ctx.wc.state.pending_squash = Some(PendingSquash {
        changeset: id,
        tip,
        onto: base,
        target_ref: target.to_string(),
    });
    ctx.wc.save_state()?;
    if !ctx.json {
        eprintln!(
            "squashed {branch} ({}, {}) into {}",
            short(tip),
            plural(n, "file"),
            short(id)
        );
    }
    Ok(Prepared::Squash(id, checked))
}

/// Store the squash with the claim that it holds `tip` (ADR 0129), so a
/// branch stacked on `tip` merges the target cleanly after it lands. A
/// server that refuses the claim (a squash that would hold too much) or
/// does not know claims still gets the squash, and the user is told what
/// it means: such a branch merges against the squash's parent.
fn create_claiming(
    ctx: &Ctx,
    cs: &Changeset,
    tip: ChangesetId,
    branch: &str,
    target: &str,
) -> Result<ChangesetId> {
    // On stderr under --json too: nothing in the answer says it otherwise.
    let unrecorded = |why: &str| {
        eprintln!(
            "note: {why}, so a branch made on {branch} ({}) that merges {} may lose, \
             without a conflict, a commit of its own that undoes part of {branch}; copy \
             such a branch's own commits onto a new ref from {} instead",
            short(tip),
            target,
            target
        );
    };
    match ctx.client.create_squash(cs, tip) {
        Ok((id, Some(_))) => Ok(id),
        Ok((id, None)) => {
            unrecorded("the server does not record what a squash holds");
            Ok(id)
        }
        Err(e) if claim_refused(&e) => {
            unrecorded(&format!(
                "the server did not record what the squash holds ({})",
                e.message()
            ));
            ctx.client.create_changeset(cs)
        }
        Err(e) => Err(e),
    }
}

/// Whether the server refused a squash's claim (ADR 0129), which a land
/// goes on without: [`create_claiming`] stores the squash unclaimed.
pub(super) fn claim_refused(e: &CliError) -> bool {
    e.kind() == ErrorKind::User && e.message().contains("squash_of=")
}

/// Most local merges of the target that a squash lands on the branch itself.
const MERGES_CAP: usize = 16;

/// The branch, and its head before and after the squash landed local merges
/// on it.
type BranchMoved<'a> = (&'a str, ChangesetId, ChangesetId);

/// Whether [`prepare`] makes the squash for a land or for a check.
#[derive(Clone, Copy)]
enum Run {
    Land,
    /// `merges`: the check found clean merges the land would put on the
    /// branch first, so the branch's head is below the local tip.
    Check {
        merges: bool,
    },
}

/// For a check: the branch's move the land would make first.
fn add_would_move(v: &mut serde_json::Value, moved: Option<BranchMoved>) {
    if let Some((branch, from, to)) = moved {
        v["would_move_branch"] = serde_json::json!({ "ref": branch, "from": from, "to": to });
    }
}

/// `leep land --squash --check`: the squash is made here, as the land would
/// make it, and sent to be checked, not stored. A squash left waiting for a
/// review is checked by its id instead, so a review of it counts.
pub fn check(
    ctx: &mut Ctx,
    target: Option<&str>,
    args: &SquashArgs,
    expect: &ExpectArgs,
) -> Result<i32> {
    let (branch, target, given) = inputs(ctx, target, args)?;
    let mut exact = args.clone();
    exact.exact |= expect.expect_parent;
    let args = &exact;
    // Loaded as the land loads it, so a key it would refuse is refused
    // here too; nothing is signed.
    args.sign
        .as_deref()
        .filter(|p| !p.as_os_str().is_empty())
        .map(AuthorKey::load)
        .transpose()?;
    ctx.refuse_interrupted()?;
    ctx.require_clean()?;
    let tip =
        ctx.wc.state.base.ok_or_else(|| {
            CliError::user("nothing to land: this working copy has no commits yet")
        })?;
    land_check::require_check(ctx)?;
    // A squash whose land got no answer may have landed and moved the
    // target: comparing here would say it was not landed.
    let resend = unanswered(ctx, tip, target).is_some();
    if resend && expect.given() && !ctx.json {
        eprintln!(
            "the last land of this squash got no answer and may have gone through; a check \
             cannot tell. `leep land --squash` sends it again under the same id and says what \
             came of it"
        );
    }
    let want = expected_before(ctx, target, expect, !resend)?;
    let merges = clean_merges(ctx, &branch, tip, target)?;
    let moved = merges.map(|(from, _)| (branch.as_str(), from, tip));
    if let (Some((from, n)), false) = (merges, ctx.json) {
        eprintln!(
            "the land would first put {} of {target} on {branch} (moving it from {} to {}); \
             no check that runs on {branch} has seen the merged result. This checks the \
             squash of {}",
            plural(n, "clean merge"),
            short(from),
            short(tip),
            short(tip)
        );
    }
    let run = Run::Check {
        merges: merges.is_some(),
    };
    let (id, unstored) = match unanswered(ctx, tip, target) {
        Some(id) => (id, None),
        None => match prepare(ctx, &branch, tip, target, &given, args, run)? {
            Prepared::Squash(id, _) => (id, None),
            Prepared::Unstored(cs) => (cs.id(), Some(cs)),
            Prepared::Already { head, why } => {
                return already_there(ctx, &branch, tip, target, head, why, moved, true)
            }
        },
    };
    let stored = unstored.is_none();
    let land_id = ctx
        .wc
        .state
        .pending_land
        .as_ref()
        .filter(|p| p.changeset == id && p.target_ref == target)
        .map(|p| p.land_id.clone());
    if !ctx.json {
        let what = if stored {
            ""
        } else {
            ", made here and not stored"
        };
        eprintln!(
            "checking a land of {branch} on {target} as one changeset ({}{what})",
            short(id)
        );
    }
    let head = ctx.client.get_ref(target)?.target.ok_or_else(|| {
        CliError::not_found(format!("ref {target} does not exist"))
            .with_hint("`leep refs` lists the refs there are")
    })?;
    let want = match (&unstored, expect.expect_parent) {
        (Some(cs), true) => Some(
            cs.parents
                .first()
                .map_or(ExpectedHead::Absent, |p| ExpectedHead::Head(*p)),
        ),
        _ => expected_after(ctx, id, expect, want)?,
    };
    // A land with `expect` carries a land id; a check makes one it keeps
    // nowhere.
    let land_id = land_id.or_else(|| want.map(|_| crate::client::new_land_id()));
    let req = land_check::squash_request(id, target, land_id, unstored.map(|cs| (cs, tip)), want);
    let why = land_check::Unstored {
        id,
        branch: &branch,
        signing: args.sign.is_some(),
    };
    let reply = ctx.client.land_check(&req).map_err(|e| {
        land_expect::hint_head_moved(
            land_check::refused(ctx, e, target, (!stored).then_some(&why)),
            target,
            id,
        )
    })?;
    if want.is_some() && reply.expect_checked != Some(true) {
        return Err(land_expect::not_compared(target));
    }
    if ctx.json {
        let mut v = land_check::check_json(&reply, target)?;
        if let Some(w) = want {
            v["expect"] = land_expect::expect_json(w)?;
            v["expect_checked"] = true.into();
        }
        v["squashed"] = serde_json::json!({
            "ref": branch, "head": tip, "changeset": id, "stored": stored
        });
        add_would_move(&mut v, moved);
        print_json(&v)?;
    } else {
        land_check::squash_text(ctx, &reply, &branch, target, id, tip, head);
    }
    Ok(land_check::squash_exit(&reply))
}

/// Name in `--json` the branch's move by this command, so a script sees it:
/// absent when the branch did not move.
fn add_moved(v: &mut serde_json::Value, moved: Option<BranchMoved>) {
    if let Some((branch, from, to)) = moved {
        v["branch_moved"] = serde_json::json!({ "ref": branch, "from": from, "to": to });
    }
}

/// Land on `branch` the local commits above its head when every one is a
/// merge of the target exactly as the server makes it, unedited: nothing in
/// them was written by hand. A clean merge can still fail to build or pass
/// its tests when both sides changed things that depend on each other, so
/// the combination is tested only if someone tested it, and nothing on the
/// branch has seen it before this lands it there. The move swaps from the
/// head read here, so a branch that moved meanwhile is
/// refused, never rebased, and the server's policy for the branch applies as
/// to a land. Anything else is left to [`check_at_branch_head`], which
/// refuses it as before. Returns the head it moved the branch from.
fn land_merges(
    ctx: &Ctx,
    branch: &str,
    tip: ChangesetId,
    target: &str,
) -> Result<Option<ChangesetId>> {
    let Some((head, merges)) = clean_merges(ctx, branch, tip, target)? else {
        return Ok(None);
    };
    let req = CasRefRequest {
        expected: Some(head),
        new: Some(tip),
        message: Some(format!("land --squash: clean merges of {target}")),
        ..CasRefRequest::default()
    };
    let moved = ctx.client.cas_ref(branch, &req).map_err(|e| {
        e.with_hint(format!(
            "it may have moved {branch} to {} or not; running it again is safe",
            short(tip)
        ))
    })?;
    if !moved.ok {
        let now = moved.current.map_or("nothing".to_string(), short);
        return Err(CliError::user(format!(
            "{branch} moved to {now} while this ran, so the merges were not landed; nothing landed"
        ))
        .with_hint("`leep sync` brings it in; check the result, then squash"));
    }
    eprintln!(
        "landed {} on {branch} (from {}): {} of {target}, as the server makes them; the \
         merged result was not on {branch} before, so no check that runs on {branch} has \
         seen it",
        short(tip),
        short(head),
        plural(merges, "clean merge")
    );
    Ok(Some(head))
}

/// The branch's head and how many local commits above it are clean merges
/// of the target, as [`land_merges`] would land them; `None` when the local
/// tip is not above the head. Reads only, so a check asks it too, and
/// refuses as the land does.
fn clean_merges(
    ctx: &Ctx,
    branch: &str,
    tip: ChangesetId,
    target: &str,
) -> Result<Option<(ChangesetId, usize)>> {
    let Some(head) = ctx.client.get_ref(branch)?.target else {
        return Ok(None);
    };
    if head == tip || !contained_in(ctx, head, tip)? {
        return Ok(None);
    }
    let Some(onto) = ctx.client.get_ref(target)?.target else {
        return Ok(None);
    };
    let refuse = |why: String| {
        CliError::user(format!(
            "this working copy has commits that are not on {branch} yet: {why}; nothing landed"
        ))
        .with_hint(format!(
            "`leep land --ref {branch}`, run the checks, then squash"
        ))
    };
    let mut at = tip;
    let mut merges = 0;
    while at != head {
        if merges == MERGES_CAP {
            return Err(refuse(format!(
                "more than {MERGES_CAP}, so they are not landed for you"
            )));
        }
        let cs = ctx.client.get_changeset(&at)?.changeset;
        let &[ours, theirs] = cs.parents.as_slice() else {
            return Err(refuse(format!("{} is not a merge of {target}", short(at))));
        };
        if !contained_in(ctx, head, ours)? || !contained_in(ctx, theirs, onto)? {
            return Err(refuse(format!(
                "{} is not a merge of {target} into {branch}",
                short(at)
            )));
        }
        let again = ctx.client.merge(&MergeRequest {
            parents: [ours, theirs],
            message: cs.message.clone(),
            authorship: Authorship {
                author: cs.author.clone(),
                timestamp: Some(cs.timestamp),
            },
            extra: cs.extra.clone(),
        })?;
        if !matches!(again, MergeResponse::Merged { id } if id == at) {
            return Err(refuse(format!(
                "the merge {} is not the clean merge the server makes: it resolves conflicts \
                 or holds edits, which nobody has reviewed or tested on {branch}",
                short(at)
            )));
        }
        merges += 1;
        at = ours;
    }
    Ok(Some((head, merges)))
}

/// The branch's head on the server is what was checked and reviewed. Local
/// commits were not, and commits someone else landed there would be dropped.
pub(crate) fn check_at_branch_head(ctx: &Ctx, branch: &str, tip: ChangesetId) -> Result<()> {
    let Some(head) = ctx.client.get_ref(branch)?.target else {
        return Err(CliError::user(format!(
            "{branch} is not on the server yet, so nothing has been checked there"
        ))
        .with_hint(format!("`leep land --ref {branch} --create` lands it")));
    };
    if head == tip {
        return Ok(());
    }
    if contained_in(ctx, head, tip)? {
        return Err(CliError::user(format!(
            "this working copy has commits that are not on {branch} yet"
        ))
        .with_hint(format!(
            "`leep land --ref {branch}`, run the checks, then squash"
        )));
    }
    Err(CliError::user(format!(
        "{branch} has moved to {}, and this working copy is on {}; squashing would drop what \
         landed there",
        short(head),
        short(tip)
    ))
    .with_hint("`leep sync` brings it in; check the result, then squash"))
}

/// Refuse to squash from the plain base when the target holds part of the
/// branch as a squash: by the server's rows when it counts them, else by
/// an equal tree (see [`crate::stacked`]). Either way the branch's commits
/// that undid part of the squashed branch would lose to it.
fn squashed_below(
    ctx: &Ctx,
    found: &leep_core::api::MergeBaseResponse,
    tip: ChangesetId,
    head: ChangesetId,
    base: ChangesetId,
    branch: &str,
    target: &str,
) -> Result<()> {
    if let [held] = found.bases.as_slice() {
        if *held != base {
            let by = found
                .squash
                .map(|s| format!(" as {}", short(s)))
                .unwrap_or_default();
            let why = format!(
                "{target} holds {branch} up to {}{by} (a squash), and a squash of {branch} \
                 would start from before it; leep merge {target} first",
                short(*held)
            );
            return Err(merge_first(&why, target, branch));
        }
    }
    let what = format!("squashing {} onto {}", one_line(branch), one_line(target));
    match crate::stacked::check(ctx, tip, head, base, true) {
        crate::stacked::Outcome::Clear => Ok(()),
        crate::stacked::Outcome::Unchecked(line) => {
            eprintln!("warning: {line}");
            Ok(())
        }
        o => {
            let out = crate::stacked::WayOut::find(&ctx.client, branch, Some(target), head);
            Err(crate::stacked::refusal(&o, &what, branch, target, &out))
        }
    }
}

fn merge_first(why: &str, target: &str, branch: &str) -> CliError {
    CliError::conflict(format!("{why}; nothing landed")).with_hint(format!(
        "`leep merge {target}`, `leep land --ref {branch}`, run the checks again, then squash"
    ))
}

/// Where the branch left the target: the squash's parent. Its diff from
/// there must be the branch's own changes, so a second, equally new common
/// changeset is refused. The branch then merged the target while the target
/// took an older head of the branch; from that head the diff also has the
/// target's changes, and landing them would bring back any the target has
/// reverted since.
fn fork(
    ctx: &Ctx,
    branch: &str,
    tip: ChangesetId,
    target: &str,
    head: ChangesetId,
    base: ChangesetId,
    exact: bool,
) -> Result<ChangesetId> {
    if base == head {
        return Ok(base);
    }
    if exact {
        let why = format!(
            "{target} has moved to {}, which {branch} does not hold (it has {})",
            short(head),
            short(base)
        );
        return Err(merge_first(&why, target, branch));
    }
    let range = landing_range(&ctx.remote(), tip, target)?;
    let own: BTreeSet<ChangesetId> = range.entries.iter().map(|e| e.id).collect();
    let mut joins = BTreeSet::new();
    for id in &own {
        let info = ctx.cache.changeset(&ctx.client, id)?;
        joins.extend(info.changeset.parents.iter().copied());
    }
    let mut one_base = !range.truncated;
    for p in joins.difference(&own).filter(|p| **p != base) {
        one_base = one_base && contained_in(ctx, *p, base)?;
    }
    if one_base {
        return Ok(base);
    }
    let why = if range.truncated {
        format!(
            "{target} has moved to {}, and {branch} has more than {RANGE_CAP} changesets, too \
             many to tell its own changes from {target}'s",
            short(head)
        )
    } else {
        format!(
            "{branch} and {target} have each merged the other, so the changes of {branch} alone \
             cannot be told from {target}'s"
        )
    };
    Err(merge_first(&why, target, branch))
}

/// After a server rebase: what landed is not what was checked, so name all
/// three changesets.
fn rebased_text(
    ctx: &Ctx,
    id: ChangesetId,
    landed: ChangesetId,
    target: &str,
    tip: ChangesetId,
) -> String {
    let parent = |id| {
        let info = ctx.cache.changeset(&ctx.client, &id).ok();
        let p = info.and_then(|i| i.changeset.parents.first().copied());
        p.map_or_else(|| "an unknown changeset".to_string(), short)
    };
    format!(
        "note: {target} had moved, so the server rebased the squash from {} onto {}, as {landed}. \
         Its files are not those of {} that your checks ran on; `--exact` refuses instead",
        parent(id),
        parent(landed),
        short(tip)
    )
}

/// The `Co-Authored-By` trailers of the branch's own commits, oldest first
/// and once each: a squash keeps the credit of everyone who worked on it.
fn co_authors(ctx: &Ctx, tip: ChangesetId, target: &str) -> Result<Vec<String>> {
    let range = landing_range(&ctx.remote(), tip, target)?;
    if range.truncated {
        eprintln!(
            "warning: more than {RANGE_CAP} changesets; Co-Authored-By trailers of the oldest \
             are not copied"
        );
    }
    let mut messages = Vec::new();
    for e in range.entries.iter().rev() {
        let info = ctx.cache.changeset(&ctx.client, &e.id)?;
        messages.push(info.changeset.message);
    }
    Ok(co_author_lines(messages.iter().map(String::as_str)))
}

fn co_author_lines<'a>(messages: impl Iterator<Item = &'a str>) -> Vec<String> {
    let mut seen = BTreeSet::new();
    messages
        .flat_map(|m| m.rsplit("\n\n").next().unwrap_or_default().lines())
        .filter_map(|l| {
            let (k, v) = l.split_once(':')?;
            let v = v.trim();
            let mine = k.trim().eq_ignore_ascii_case("co-authored-by") && !v.is_empty();
            mine.then(|| format!("Co-Authored-By: {v}"))
        })
        .filter(|l| seen.insert(l.to_lowercase()))
        .collect()
}

/// Put the clean working copy on what landed, so the next work starts there.
/// The mark is saved before the target, so a save that fails between them
/// leaves a copy that refuses a plain land, never one on the target without
/// the mark.
fn follow(ctx: &mut Ctx, branch: &str, target: &str, landed: ChangesetId) -> Result<()> {
    materialize(ctx, landed, false)?;
    ctx.wc.state.failed_switch = None;
    ctx.wc.state.squashed_from = Some(branch.to_string());
    ctx.wc.save_state()?;
    ctx.wc.config.target_ref = target.to_string();
    ctx.wc.save_config()
}

/// `--expect-head` before anything is made or moved: the target must be
/// at the head named now, or nothing is done (ADR 0141). The server
/// compares it again in the land itself.
fn expected_before(
    ctx: &Ctx,
    target: &str,
    expect: &ExpectArgs,
    compare: bool,
) -> Result<Option<ExpectedHead>> {
    let Some(text) = &expect.expect_head else {
        return Ok(None);
    };
    if text == "absent" {
        return Err(CliError::user(
            "a squash lands only on a ref that exists (--squash and --create exclude each \
             other), so --expect-head absent cannot be met; nothing was made or sent",
        )
        .with_hint("name the head you expect, by its id"));
    }
    let want = land_expect::expected_head(&ctx.client, text, false)?;
    if !compare {
        return Ok(Some(want));
    }
    let head = ctx.client.get_ref(target)?.target;
    if !want.met_by(head) {
        let shown = match want {
            ExpectedHead::Head(id) => format!("{target:?} is not at {id}"),
            ExpectedHead::Absent => format!("{target:?} exists"),
        };
        return Err(CliError::conflict(format!(
            "{shown}, where the land expected it; nothing was made or landed: read the ref and \
             decide again"
        ))
        .with_hint(format!("`leep log -n 1 {target}` shows its head now")));
    }
    Ok(Some(want))
}

/// Whether a land answered from the server's record of an earlier try
/// sits somewhere `want` does not allow. A land compared now that moves
/// the ref sits on the head it expected, and so does an earlier one that
/// happened to land there: only another first parent shows the earlier try
/// was not compared. A land that moved nothing (`moved: false`, ADR 0135)
/// was compared now, and names the head or a changeset the head already
/// holds, whose parent says nothing; a record's answer always says it moved.
fn landed_elsewhere(
    ctx: &Ctx,
    landed: ChangesetId,
    moved: Option<bool>,
    want: ExpectedHead,
) -> Result<bool> {
    let ExpectedHead::Head(head) = want else {
        return Ok(false);
    };
    if moved == Some(false) || landed == head {
        return Ok(false);
    }
    let info = ctx.client.get_changeset(&landed)?;
    Ok(info.changeset.parents.first() != Some(&head))
}

/// What the land of the squash `id` expects: the head named, or with
/// `--expect-parent` the squash's own parent.
fn expected_after(
    ctx: &Ctx,
    id: ChangesetId,
    expect: &ExpectArgs,
    want: Option<ExpectedHead>,
) -> Result<Option<ExpectedHead>> {
    if !expect.expect_parent {
        return Ok(want);
    }
    land_expect::parent_head(&ctx.client, id, false).map(Some)
}

#[cfg(test)]
mod tests {
    use super::co_author_lines;

    #[test]
    fn co_authors_are_kept_once_from_trailer_blocks_only() {
        let messages = [
            "a\n\nwhy\n\nRefs: #1\nCo-Authored-By: Ada <a@x>",
            "b\n\nCo-authored-by:  ada <A@x>\nCo-Authored-By: Bo <b@x>",
            "c\n\nCo-Authored-By: Not A Trailer, this is prose\n\nmore",
            "no body",
        ];
        assert_eq!(
            co_author_lines(messages.into_iter()),
            ["Co-Authored-By: Ada <a@x>", "Co-Authored-By: Bo <b@x>"]
        );
    }
}
