//! `leep land --squash`: land a branch as one changeset, with exactly the
//! tree its head has.
//!
//! The working copy's files are never an input. The changeset is made from
//! the server's diff between the target's head and the branch's head, so
//! neither a stale copy nor a moved target can slip into it, which is what
//! the manual `reset` and `commit` steps had to guard against.

use std::collections::{BTreeMap, BTreeSet};
use std::path::PathBuf;

use clap::Args;
use leep_core::api::LandResponse;
use leep_core::{outln, Changeset, ChangesetId, FileChange};

use super::commit::{self, with_trailers, CommitArgs};
use super::land::{land_creating, land_json, review_guidance, session_line};
use super::review_range::{landing_range, RANGE_CAP};
use super::{print_json, Ctx};
use crate::error::{CliError, Result};
use crate::fmt::{plural, short};
use crate::materialize::materialize;
use crate::overlay::contained_in;
use crate::sign::AuthorKey;
use crate::snapshot;
use crate::state::PendingSquash;

/// What only a squash takes: it makes a changeset, so what `commit` does.
#[derive(Args, Debug, Default, Clone)]
pub struct SquashArgs {
    /// Land the branch as one changeset with the tree its head has. Needs
    /// `--ref` and a message.
    #[arg(long, conflicts_with = "create")]
    pub squash: bool,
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

pub fn run(ctx: &mut Ctx, target: Option<&str>, args: &SquashArgs) -> Result<i32> {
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
    let cargs = args.as_commit();
    let given = match &args.file {
        Some(f) => Some(super::message_file(f)?),
        None => super::paragraphs(&args.message).filter(|m| !m.trim().is_empty()),
    };
    let given = given.ok_or_else(|| {
        CliError::user("a squash needs a message").with_hint(format!(
            "`leep land --squash --ref {target} -m \"area: what and why\"`, or `-F FILE`"
        ))
    })?;
    let key = args
        .sign
        .as_deref()
        .filter(|p| !p.as_os_str().is_empty())
        .map(AuthorKey::load)
        .transpose()?;
    ctx.refuse_interrupted()?;
    ctx.require_clean()?;
    let tip = ctx
        .wc
        .state
        .base
        .ok_or_else(|| CliError::user("nothing to land: this working copy has no commits yet"))?;

    let id = match unanswered(ctx, tip, target) {
        Some(id) => {
            eprintln!(
                "the last squash of {} onto {target} got no answer; sending {} again",
                short(tip),
                short(id)
            );
            id
        }
        None => prepare(ctx, &branch, tip, target, &given, &cargs, key.as_ref())?,
    };
    if !ctx.json {
        eprintln!("landing {} on {target}", short(id));
    }
    let result = land_creating(ctx, id, target, false);
    let (resp, _) = result.map_err(|e| review_guidance(ctx, e, target))?;
    match &resp {
        LandResponse::Landed {
            landed, rebased, ..
        } => {
            ctx.wc.state.pending_squash = None;
            ctx.wc.save_state()?;
            let moved = follow(ctx, target, *landed);
            if ctx.json {
                let mut v = land_json(&resp, target)?;
                v["squashed"] = serde_json::json!({ "ref": branch, "head": tip, "changeset": id });
                print_json(&v)?;
            } else {
                outln!("Landed {landed} on {target}: {branch} as one changeset");
                if let Some(line) = session_line(ctx, id, *landed) {
                    outln!("{line}");
                }
            }
            if *rebased && *landed != id {
                eprintln!(
                    "warning: {target} moved while this landed, so the server rebased it. What \
                     landed is {landed}, not the tree of {} your checks ran on; run them on \
                     {target}",
                    short(tip)
                );
            }
            match moved {
                Ok(()) => eprintln!(
                    "this working copy now targets {target}; `leep switch {branch}` goes back"
                ),
                // It landed, so failing here would say the wrong thing.
                Err(e) => eprintln!(
                    "warning: it landed, but the working copy could not move to it: {e}\n\
                     `leep switch {target}` tries again"
                ),
            }
            Ok(0)
        }
        LandResponse::Conflicts {
            onto, conflicts, ..
        } => {
            ctx.wc.state.pending_squash = None;
            ctx.wc.save_state()?;
            let paths: Vec<&str> = conflicts.iter().map(|c| c.path.as_str()).collect();
            Err(moved_on(
                target,
                *onto,
                &branch,
                &format!(" and conflicts in {}", paths.join(", ")),
            ))
        }
    }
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

/// Make the one changeset: every check comes first, so a refusal leaves
/// nothing behind.
fn prepare(
    ctx: &mut Ctx,
    branch: &str,
    tip: ChangesetId,
    target: &str,
    message: &str,
    cargs: &CommitArgs,
    key: Option<&AuthorKey>,
) -> Result<ChangesetId> {
    check_at_branch_head(ctx, branch, tip)?;
    let head = ctx.client.get_ref(target)?.target.ok_or_else(|| {
        CliError::not_found(format!("ref {target} does not exist"))
            .with_hint("`leep refs` lists the refs there are")
    })?;
    if !contained_in(ctx, head, tip)? {
        return Err(moved_on(target, head, branch, ""));
    }
    let diff = ctx.client.diff(Some(&head), &tip, None)?;
    if diff.entries.is_empty() {
        return Err(CliError::nothing_to_do(format!(
            "nothing to land: {branch} has the same files as {target}"
        )));
    }

    let mut trailers = co_authors(ctx, tip, target)?;
    trailers.extend(commit::trailers(ctx, cargs)?);
    let message = with_trailers(message, &trailers);
    // A refused land (one waiting for a review) is tried again with the same
    // changeset, or the approval of it would be for nothing.
    if let Some(s) = &ctx.wc.state.pending_squash {
        if s.tip == tip && s.target_ref == target && s.onto == head {
            let old = ctx.client.get_changeset(&s.changeset);
            if old.is_ok_and(|i| i.changeset.message == message) {
                return Ok(s.changeset);
            }
        }
    }

    let changes: BTreeMap<_, _> = diff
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
        .collect();
    let n = changes.len();
    let id = ctx.client.create_changeset(&Changeset {
        parents: vec![head],
        author: commit::author(ctx, cargs)?,
        timestamp: snapshot::now_secs(),
        message,
        changes,
        extra: commit::extra(ctx, cargs),
    })?;
    // The whole promise of the command, so it is checked and not assumed.
    let left = ctx.client.diff(Some(&tip), &id, None)?.entries;
    if !left.is_empty() {
        return Err(CliError::server(format!(
            "the squash {} differs from {branch} in {}; nothing landed",
            short(id),
            plural(left.len(), "file")
        )));
    }
    if let Some(k) = key {
        let s = ctx.client.add_signature(&id, &k.sign(&id)).map_err(|e| {
            CliError::user(format!(
                "made {} but could not sign it: {e}; nothing landed",
                short(id)
            ))
        })?;
        eprintln!("signed as {} (key {})", s.name, s.key_id);
    }
    ctx.wc.state.pending_squash = Some(PendingSquash {
        changeset: id,
        tip,
        onto: head,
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
    Ok(id)
}

/// The branch's head on the server is what was checked and reviewed. Local
/// commits were not, and commits someone else landed there would be dropped.
fn check_at_branch_head(ctx: &Ctx, branch: &str, tip: ChangesetId) -> Result<()> {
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

fn moved_on(target: &str, head: ChangesetId, branch: &str, why: &str) -> CliError {
    CliError::conflict(format!(
        "{target} has moved to {}, which {branch} does not hold{why}; nothing landed",
        short(head)
    ))
    .with_hint(format!(
        "`leep merge {target}`, `leep land --ref {branch}`, run the checks again, then squash"
    ))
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
fn follow(ctx: &mut Ctx, target: &str, landed: ChangesetId) -> Result<()> {
    materialize(ctx, landed, false)?;
    ctx.wc.config.target_ref = target.to_string();
    ctx.wc.save_config()?;
    ctx.wc.state.failed_switch = None;
    ctx.wc.save_state()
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
