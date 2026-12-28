//! `leep commit`: upload new blobs, then create a changeset.

use std::collections::BTreeMap;
use std::io::IsTerminal;
use std::path::PathBuf;

use clap::Args;
use leep_core::changeset::{
    EXTRA_AGENT_MODEL, EXTRA_AGENT_PROMPT, EXTRA_AGENT_SESSION, EXTRA_AGENT_TESTS,
    EXTRA_REBASED_FROM, EXTRA_REVERT_OF,
};
use leep_core::outln;
use leep_core::{Changeset, ChangesetId};

use super::restore::{check_scope, repo_spec, within};
use super::{print_json, Ctx};
use crate::error::{CliError, Result};
use crate::fmt::{plural, short};
use crate::sign::AuthorKey;
use crate::snapshot;
use crate::state::ResolvingLand;
use crate::status::{status, Change, Status, StatusEntry};

#[derive(Args, Debug, Default, Clone)]
pub struct CommitArgs {
    /// Record only changes to these files and directories (relative to the
    /// current directory) and leave every other change in the working copy
    /// as it is. Default: every change.
    #[arg(value_name = "PATH")]
    pub paths: Vec<String>,
    /// Commit message; repeat for more paragraphs (`-m SUBJECT -m BODY`),
    /// joined with a blank line. Optional only when finishing a merge,
    /// cherry-pick or revert, which supply their own.
    #[arg(short, long, value_name = "MESSAGE")]
    pub message: Vec<String>,
    /// Read the message from this file, or from stdin for `-`. Trailing
    /// blank space is dropped; `#` lines are kept.
    #[arg(short = 'F', long, value_name = "FILE", conflicts_with = "message")]
    pub file: Option<PathBuf>,
    /// Author (default: $LEEP_AUTHOR, else `leep config author`, else git's
    /// user.name and user.email, else the login name, else the token's name
    /// on the server).
    #[arg(long)]
    pub author: Option<String>,
    /// Model that produced the change.
    #[arg(long, env = "LEEP_AGENT_MODEL")]
    pub agent_model: Option<String>,
    /// Agent session identifier.
    #[arg(long, env = "LEEP_AGENT_SESSION")]
    pub agent_session: Option<String>,
    /// Prompt that led to the change.
    #[arg(long, env = "LEEP_AGENT_PROMPT")]
    pub agent_prompt: Option<String>,
    /// Test results or commands the agent ran.
    #[arg(long, env = "LEEP_AGENT_TESTS")]
    pub agent_tests: Option<String>,
    /// Sign the changeset with this private key file (from `leep keygen`).
    #[arg(long, env = "LEEP_SIGNING_KEY", value_name = "KEYFILE")]
    pub sign: Option<PathBuf>,
    /// Append the trailer `KEY: VALUE` to the message (repeatable), after
    /// those `commit.trailers` in `.leep/config.json` names.
    #[arg(long = "trailer", value_name = "KEY=VALUE")]
    pub trailers: Vec<String>,
    /// Do not warn about files that look like a conflict left unresolved.
    #[arg(long)]
    pub allow_markers: bool,
    /// Do not warn about committing files named like secrets (`.env`,
    /// `*.pem`, `*.key`, `id_rsa`, ...).
    #[arg(long)]
    pub allow_secrets: bool,
}

pub(super) fn author(ctx: &Ctx, args: &CommitArgs) -> Result<String> {
    snapshot::author(ctx, args.author.as_deref())
}

/// The `agent.*` keys of the commit. Without `--agent-session` (or
/// `LEEP_AGENT_SESSION`), the session `leep session start` made here, so
/// the server joins the changeset to it (ADR 0095).
pub(super) fn extra(ctx: &Ctx, args: &CommitArgs) -> BTreeMap<String, String> {
    let session = args
        .agent_session
        .clone()
        .filter(|s| !s.is_empty())
        .or_else(|| ctx.wc.state.session.clone());
    agent_extra(
        &args.agent_model,
        &session,
        &args.agent_prompt,
        &args.agent_tests,
    )
}

/// The `agent.*` keys a changeset made by another command than `commit`
/// (a clean `merge`, a `revert`) records: the model and session, as
/// `commit` takes them, so `leep provenance` counts it with the agent's work.
pub(super) fn made_by(
    ctx: &Ctx,
    model: &Option<String>,
    session: &Option<String>,
) -> BTreeMap<String, String> {
    let session = session
        .clone()
        .filter(|s| !s.is_empty())
        .or_else(|| ctx.wc.state.session.clone());
    agent_extra(model, &session, &None, &None)
}

/// The `agent.*` keys that were given and are not empty.
pub fn agent_extra(
    model: &Option<String>,
    session: &Option<String>,
    prompt: &Option<String>,
    tests: &Option<String>,
) -> BTreeMap<String, String> {
    let mut m = BTreeMap::new();
    for (k, v) in [
        (EXTRA_AGENT_MODEL, model),
        (EXTRA_AGENT_SESSION, session),
        (EXTRA_AGENT_PROMPT, prompt),
        (EXTRA_AGENT_TESTS, tests),
    ] {
        if let Some(v) = v.as_ref().filter(|v| !v.is_empty()) {
            m.insert(k.to_string(), v.clone());
        }
    }
    m
}

/// The conflicted land this commit resolves: one is recorded, the working
/// copy is still on the head it was rebased onto, and `plain` (no merge or
/// pick under way) holds.
fn resolving(ctx: &Ctx, plain: bool) -> Option<&ResolvingLand> {
    ctx.wc
        .state
        .resolving
        .as_ref()
        .filter(|r| plain && ctx.wc.state.base == Some(r.onto))
}

/// Says which files the commit takes in that an ignore rule matches,
/// telling those the merge or pick wrote from those changed since it did.
fn note_ignored(ctx: &Ctx, st: &Status) {
    let state = &ctx.wc.state;
    let wrote = state
        .merge_in_progress
        .as_ref()
        .and_then(|m| m.wrote.as_ref())
        .or_else(|| {
            state
                .pick_in_progress
                .as_ref()
                .and_then(|p| p.wrote.as_ref())
        })
        .or(state.restack.as_ref().map(|r| &r.stop_paths));
    let (changed, as_written): (Vec<_>, Vec<_>) = st
        .entries
        .iter()
        .filter(|e| st.ignored.contains(&e.path))
        .partition(|e| {
            let now = e.now.as_ref().map(|n| n.content);
            wrote
                .and_then(|w| w.get(&e.path))
                .is_some_and(|w| *w != now)
        });
    let op = state.stopped_op().unwrap_or("merge");
    let list = |es: &[&StatusEntry]| {
        es.iter()
            .map(|e| crate::fmt::one_line(&e.path))
            .collect::<Vec<_>>()
            .join(", ")
    };
    if !as_written.is_empty() {
        eprintln!(
            "note: this commit takes in {}, which an ignore rule matches: the {op} added {}",
            list(&as_written),
            if as_written.len() == 1 { "it" } else { "them" }
        );
    }
    if !changed.is_empty() {
        eprintln!(
            "note: this commit takes in {}, which an ignore rule matches: the {op} added {}, \
             and {} changed since",
            list(&changed),
            if changed.len() == 1 { "it" } else { "them" },
            if changed.len() == 1 {
                "it was"
            } else {
                "they were"
            }
        );
    }
}

/// The error for a changeset the server made that this working copy could
/// not record, most likely for a full disk. Nothing moved here, and nothing
/// points at it there: run again, the command makes it anew (the same id
/// within the same second, as the timestamp is part of it).
pub fn not_recorded(e: CliError, id: ChangesetId, what: &str) -> CliError {
    e.map_message(|m| {
        format!(
            "created {} on the server, but could not record it here: {m}; nothing was {what} \
             locally, and the same command run again does it anew (what was made now stays on \
             the server on no ref and does no harm)",
            short(id)
        )
    })
}

/// [`not_recorded`] for a merge, cherry-pick or revert (`op`) the server
/// made, whose files the working copy at `root` then writes: a full disk
/// may stop it before the record of the run is saved, so nothing was
/// written, or after, when its own `--abort` gives it up (ADR 0019). What
/// is on disk tells which.
pub fn not_taken(e: CliError, id: ChangesetId, root: &std::path::Path, op: &str) -> CliError {
    if !e.is_disk_full() {
        return e;
    }
    let cut = crate::state::WorkCopy::open(root).is_ok_and(|wc| wc.state.overlaying.is_some());
    let then = if cut {
        format!(
            "it was cut off, and once there is room `leep {op} --abort` puts back what it wrote \
             and keeps your other changes"
        )
    } else {
        "nothing of it was written, and once there is room the same command run again does it \
         anew"
            .to_string()
    };
    e.map_message(|m| {
        format!(
            "created {} on the server, but could not take it here: {m}; {then} (what was made \
             now stays on the server on no ref and does no harm)",
            short(id)
        )
    })
}

pub fn run(ctx: &mut Ctx, args: &CommitArgs) -> Result<i32> {
    make(ctx, args, true).map(|_| 0)
}

/// [`run`] that prints nothing on stdout, for a command that commits as one
/// of its steps and says what it did itself (`leep restack --continue`).
/// Also gives the paths it took in that an ignore rule matches.
pub(crate) fn record(ctx: &mut Ctx, args: &CommitArgs) -> Result<(ChangesetId, Vec<String>)> {
    make(ctx, args, false)
}

fn make(ctx: &mut Ctx, args: &CommitArgs, say: bool) -> Result<(ChangesetId, Vec<String>)> {
    let from_file = args.file.as_deref().map(super::message_file).transpose()?;
    // Fail before uploading anything if the key cannot be used.
    let key = args
        .sign
        .as_deref()
        .filter(|p| !p.as_os_str().is_empty())
        .map(AuthorKey::load)
        .transpose()?;
    ctx.refuse_interrupted()?;
    let mut st = status(&ctx.wc)?;
    st.refuse_conflicts()?;
    crate::status::refuse_unreadable_files(&st, "commit")?;
    // Said before a refusal too: "nothing to commit" while such files sit
    // there is when they would be lost.
    if let (true, Some(line)) = (
        say,
        crate::status::not_utf8_line(&st.not_utf8, "the commit"),
    ) {
        eprintln!("{line}");
    }
    // The same for files outside a sparse copy's prefixes: one walk, at
    // the base the kept ignore files are for.
    if say {
        if let Some(line) = outside_line(&super::status::untracked_outside(ctx, 0)) {
            eprintln!("{line}");
        }
    }
    let merge = ctx.wc.state.merge_in_progress.clone();
    let pick = ctx.wc.state.pick_in_progress.clone();
    // Uncommitted changes the merge, pick or revert went on with stay out
    // of the commit that ends it, and stay uncommitted (ADR 0019).
    let aside = set_aside(ctx, &args.paths, &mut st)?;
    let left = select(ctx, &args.paths, &mut st)?;
    let since = changed_since(ctx, &st);
    // In a sparse working copy, the clean changes outside its prefixes that
    // the operation never wrote: asked for again, never read from a record.
    let open = match (&merge, &pick) {
        (Some(m), _) => Some(crate::outside::Open::Merge(m)),
        (None, Some(p)) => Some(crate::outside::Open::Pick(p)),
        (None, None) => resolving(ctx, true).map(crate::outside::Open::Land),
    };
    let outside = match (open, ctx.wc.state.base) {
        (Some(op), Some(base)) => crate::outside::changes(ctx, base, &op)?,
        _ => BTreeMap::new(),
    };
    // A merge may resolve every conflict in favour of the base and still has
    // a second parent to record.
    if st.is_clean() && merge.is_none() && outside.is_empty() {
        return Err(match &pick {
            // The pick is still waiting: the user has a decision to make.
            Some(p) => CliError::user(format!(
                "nothing to commit: resolving the conflicts left the working copy unchanged; \
                 `leep {} --abort` ends it",
                ctx.wc.state.stopped_op().unwrap_or(if p.revert {
                    "revert"
                } else {
                    "cherry-pick"
                })
            )),
            None if !st.not_utf8.is_empty() => CliError::nothing_to_do(
                "nothing to commit: the files left are only ones whose names leep cannot store",
            )
            .with_hint("rename them to UTF-8 names to commit them"),
            None => CliError::nothing_to_do("nothing to commit, working copy clean").with_hint(
                "edit, add or delete files first; `leep status` shows what changed, `leep land` \
                 sends commits you already made",
            ),
        });
    }
    if let Some(f) = args.file.as_deref().filter(|f| f.as_os_str() != "-") {
        let spec = super::restore::repo_spec(ctx, &f.to_string_lossy()).ok();
        if st.entries.iter().any(|e| Some(&e.path) == spec.as_ref()) {
            eprintln!(
                "note: the message file {} is in the working copy, so this commit records it too",
                f.display()
            );
        }
    }
    let message = from_file
        .or_else(|| super::paragraphs(&args.message))
        .or_else(|| merge.as_ref().map(|m| m.message.clone()))
        .or_else(|| pick.as_ref().map(|p| p.message.clone()))
        .or_else(|| {
            resolving(ctx, merge.is_none() && pick.is_none()).and_then(|r| r.message.clone())
        })
        .ok_or_else(|| {
            CliError::user("a commit message is required")
                .with_hint("say what changed and why: `leep commit -m \"area: what and why\"`")
        })?;
    let message = with_trailers(&message, &trailers(ctx, args)?);
    if !args.allow_markers {
        for (path, line) in leftover_markers(ctx, &st) {
            eprintln!(
                "warning: {}:{line}: a `<<<<<<<`, `=======`, `>>>>>>>` conflict looks \
                 unresolved; committing it anyway (`--allow-markers` silences this)",
                crate::fmt::one_line(&path)
            );
        }
    }

    if !args.allow_secrets {
        warn_secrets(&st);
    }
    // Files the merge or pick created where an ignore rule matches: taken
    // in so the commit holds what the other side has, and said so.
    let ignored: Vec<String> = st
        .entries
        .iter()
        .filter(|e| st.ignored.contains(&e.path))
        .map(|e| e.path.clone())
        .collect();
    if !ignored.is_empty() {
        note_ignored(ctx, &st);
    }
    super::status::warn_old_temp_files(ctx, &st, "committing");

    if let Some(wanted) = &ctx.wc.state.failed_switch {
        eprintln!(
            "warning: the last switch, to {wanted}, failed; committing on {}",
            ctx.wc.config.target_ref
        );
    }

    let (mut changes, held) = snapshot::hold_small_changes(ctx, &st)?;
    changes.extend(outside);

    let mut parents: Vec<_> = ctx.wc.state.base.into_iter().collect();
    parents.extend(merge.as_ref().map(|m| m.other));
    let mut extra = extra(ctx, args);
    if let Some(p) = &pick {
        // Same provenance a clean run records (the server's rebase for a
        // cherry-pick, the inverse changeset for a revert).
        let key = if p.revert {
            EXTRA_REVERT_OF
        } else {
            EXTRA_REBASED_FROM
        };
        extra.insert(key.to_string(), p.from.to_string());
    } else if let Some(r) = resolving(ctx, merge.is_none()) {
        // The resolution of a land's conflicts: name what it replaces, so
        // reviews of identical changes can carry over (the server decides).
        extra.insert(EXTRA_REBASED_FROM.to_string(), r.rebased_from());
    }
    let cs = Changeset {
        parents,
        author: author(ctx, args)?,
        timestamp: snapshot::now_secs(),
        message,
        changes,
        extra,
    };
    let id = snapshot::create_with(ctx, &cs, held)?;
    let checked = key
        .as_ref()
        .map(|_| crate::sign::check_made(&cs, id))
        .transpose()?;
    // Before the working copy moves: if signing fails, nothing local changed
    // and a retry just makes a new changeset.
    let signed_by = match key.as_ref().zip(checked) {
        Some((k, c)) => Some(ctx.client.add_signature(&id, &k.sign(&c)).map_err(|e| {
            CliError::user(format!(
                "created {} but could not sign it: {e}; nothing was committed locally, retry",
                short(id)
            ))
        })?),
        None => None,
    };

    for e in st.entries {
        match e.now {
            Some(now) => {
                ctx.wc.state.files.insert(e.path, now);
            }
            None => {
                ctx.wc.state.files.remove(&e.path);
            }
        }
    }
    ctx.wc.state.conflicts.clear();
    ctx.wc.state.unresolved.clear();
    ctx.wc.state.merge_in_progress = None;
    ctx.wc.state.pick_in_progress = None;
    ctx.wc.state.sparse_open = None;
    ctx.wc.state.base = Some(id);
    ctx.wc
        .save_state()
        .map_err(|e| not_recorded(e, id, "committed"))?;
    super::status::carry_outside_rules(ctx, &cs, id);

    if !say {
        return Ok((id, ignored));
    }
    if ctx.json {
        let mut doc = serde_json::to_value(leep_core::api::CreateChangesetResponse {
            id,
            notices: vec![],
            squash_of: None,
        })?;
        if let (false, Some(m)) = (ignored.is_empty(), doc.as_object_mut()) {
            m.insert("ignored_paths".into(), serde_json::json!(ignored));
        }
        if let (false, Some(m)) = (st.not_utf8.is_empty(), doc.as_object_mut()) {
            m.insert("not_utf8".into(), serde_json::json!(st.not_utf8));
        }
        if let (false, Some(m)) = (aside.is_empty(), doc.as_object_mut()) {
            m.insert("left_out_paths".into(), serde_json::json!(aside));
        }
        if let (false, Some(m)) = (since.is_empty(), doc.as_object_mut()) {
            m.insert("changed_since_paths".into(), serde_json::json!(since));
        }
        print_json(&doc)?;
    } else {
        let summary = format!(
            "committed {} ({}{})",
            short(id),
            plural(cs.changes.len(), "file"),
            match cs.parents.get(1) {
                Some(other) => format!(", merge of {}", short(other)),
                None if left > 0 => format!("; {} left uncommitted", plural(left, "change")),
                None => String::new(),
            }
        );
        let (out, err) = commit_lines(id, summary, std::io::stdout().is_terminal());
        for line in out {
            outln!("{line}");
        }
        for line in err {
            eprintln!("{line}");
        }
        if let Some(s) = signed_by {
            eprintln!(
                "signed as {} (key {})",
                crate::fmt::one_line(&s.name),
                crate::fmt::one_line(&s.key_id)
            );
        }
        let what = match (&merge, &pick) {
            (Some(_), _) => "merge",
            (None, Some(p)) if p.revert => "revert",
            _ => "cherry-pick",
        };
        if !aside.is_empty() {
            eprintln!(
                "Left out of this commit, as they were uncommitted when the {what} started: {}; \
                 they stay uncommitted, and `leep commit` after this one records them",
                crate::materialize::list_paths_up_to(&aside, 10)
            );
        }
        if !since.is_empty() {
            eprintln!(
                "Also in this commit, changed since the {what} started: {}",
                crate::materialize::list_paths_up_to(&since, 10)
            );
        }
    }
    Ok((id, ignored))
}

/// The changes in `st` (what the commit takes) on paths the merge, pick or
/// revert in progress neither wrote nor stopped on: made since it started,
/// and committed with it, as always. Said, so that next to what is left out
/// they do not read as the operation's own. Resolving touches only paths
/// it wrote or stopped on, so an ordinary resolved stop names none. A stop
/// recorded without `wrote` (an older leep) cannot tell, and names none.
fn changed_since(ctx: &Ctx, st: &Status) -> Vec<String> {
    let state = &ctx.wc.state;
    let (wrote, added) = match (&state.merge_in_progress, &state.pick_in_progress) {
        (Some(m), _) => (m.wrote.as_ref(), &m.added),
        (None, Some(p)) => (p.wrote.as_ref(), &p.added),
        (None, None) => return Vec::new(),
    };
    let Some(wrote) = wrote else {
        return Vec::new();
    };
    st.entries
        .iter()
        .map(|e| &e.path)
        .filter(|p| {
            !wrote.contains_key(*p)
                && !added.contains(p)
                && !state.conflicts.contains(p)
                && !state.unresolved.contains(p)
                && !state.sides.contains_key(*p)
        })
        .cloned()
        .collect()
}

/// Takes out of `st` the changes the merge, pick or revert in progress went
/// on with (`kept_aside`), and gives them. A path given to the commit that
/// names only such changes is refused: the commit ending the operation
/// leaves them out, and says how to record them.
fn set_aside(ctx: &Ctx, raw: &[String], st: &mut Status) -> Result<Vec<String>> {
    let kept = ctx.wc.state.kept_aside();
    if kept.is_empty() {
        return Ok(Vec::new());
    }
    let (out, rest): (Vec<StatusEntry>, Vec<StatusEntry>) = std::mem::take(&mut st.entries)
        .into_iter()
        .partition(|e| kept.contains(&e.path));
    st.entries = rest;
    for r in raw {
        let spec = repo_spec(ctx, r)?;
        let theirs = |e: &StatusEntry| within(&e.path, &spec);
        if out.iter().any(theirs) && !st.entries.iter().any(theirs) {
            let op = ctx.wc.state.stopped_op().unwrap_or("merge");
            return Err(CliError::user(format!(
                "{} holds only changes made before the {op} started, which the commit that \
                 ends it leaves out",
                crate::fmt::one_line(r)
            ))
            .with_hint(format!(
                "`leep commit` ends the {op} without them; `leep commit {}` right after records \
                 them",
                crate::fmt::one_line(r)
            )));
        }
    }
    Ok(out.into_iter().map(|e| e.path).collect())
}

/// Narrow `st` to the changes `raw` paths name and return how many are left
/// out. Refused before anything is uploaded: a path with nothing to commit
/// (a typo would otherwise leave its change behind unsaid), a selection that
/// splits a merge, pick or land resolution, and one whose tree could not
/// exist.
fn select(ctx: &Ctx, raw: &[String], st: &mut Status) -> Result<usize> {
    if raw.is_empty() {
        return Ok(0);
    }
    let mut specs = Vec::with_capacity(raw.len());
    for r in raw {
        let spec = repo_spec(ctx, r)?;
        check_scope(ctx, &spec)?;
        if !st.entries.iter().any(|e| within(&e.path, &spec)) {
            return Err(no_change(ctx, r, &spec));
        }
        specs.push(spec);
    }
    let (picked, left): (Vec<StatusEntry>, Vec<StatusEntry>) = std::mem::take(&mut st.entries)
        .into_iter()
        .partition(|e| specs.iter().any(|s| within(&e.path, s)));
    st.entries = picked;
    if left.is_empty() {
        return Ok(0);
    }
    let state = &ctx.wc.state;
    let whole = if state.merge_in_progress.is_some() {
        Some("a merge")
    } else if let Some(p) = &state.pick_in_progress {
        Some(if p.revert {
            "a revert"
        } else {
            "a cherry-pick"
        })
    } else if resolving(ctx, true).is_some() {
        Some("the resolution of a land's conflicts")
    } else {
        None
    };
    if let Some(what) = whole {
        return Err(CliError::user(format!(
            "{what} is committed whole, and these paths leave out {}",
            some_paths(&left)
        ))
        .with_hint("run `leep commit` without paths; `leep status` lists what it records"));
    }
    check_tree(ctx, st, &left)?;
    for (from, to, kept) in split_renames(ctx, st, &left) {
        eprintln!(
            "note: {from} looks renamed to {to}, and {kept} is left out: this commit records \
             only the other half"
        );
    }
    Ok(left.len())
}

/// The error for a path given to commit that has no change.
fn no_change(ctx: &Ctx, raw: &str, spec: &str) -> CliError {
    let tracked = ctx.wc.state.files.keys().any(|p| within(p, spec));
    if tracked {
        return CliError::nothing_to_do(format!("{raw} has no changes to commit"))
            .with_hint("`leep status` shows what changed; nothing was committed");
    }
    if ctx
        .wc
        .abs_for_read(spec)
        .is_some_and(|a| std::fs::symlink_metadata(a).is_ok())
    {
        return CliError::user(format!(
            "{raw} holds nothing to commit: it is empty or ignored (.gitignore, .leepignore)"
        ));
    }
    CliError::not_found(format!("{raw} does not match any file or change")).with_hint(
        "words after the message are read as paths: quote the whole message, \
         `leep commit -m \"area: what and why\"`",
    )
}

/// A few of `entries`' paths, for a message.
fn some_paths(entries: &[StatusEntry]) -> String {
    let mut s: Vec<&str> = entries.iter().take(3).map(|e| e.path.as_str()).collect();
    let more = format!("{} more", entries.len().saturating_sub(3));
    if entries.len() > 3 {
        s.push(&more);
    }
    s.join(", ")
}

/// Refuse a selection that adds a path while a file it replaces stays: a
/// file that became a directory, or a directory that became a file, is two
/// changes the tree can only hold together.
fn check_tree(ctx: &Ctx, st: &Status, left: &[StatusEntry]) -> Result<()> {
    // Only an uncommitted delete can clash: without it the disk could not
    // hold the new path.
    let kept: Vec<&str> = left
        .iter()
        .filter(|e| e.now.is_none() && ctx.wc.state.files.contains_key(&e.path))
        .map(|e| e.path.as_str())
        .collect();
    for e in st.entries.iter().filter(|e| e.now.is_some()) {
        if let Some(k) = kept
            .iter()
            .find(|k| within(&e.path, k) || within(k, &e.path))
        {
            return Err(CliError::user(format!(
                "cannot commit {} without the delete of {k}: one is a file where the other \
                 needs a directory",
                e.path
            ))
            .with_hint(format!("name both: `leep commit {} {k} -m ...`", e.path)));
        }
    }
    Ok(())
}

/// Exact renames with only one side in `st`: (old path, new path, the side
/// left out). Content alone decides, so it costs no reads.
fn split_renames(ctx: &Ctx, st: &Status, left: &[StatusEntry]) -> Vec<(String, String, String)> {
    let old = |e: &StatusEntry| {
        (e.change == Change::Deleted)
            .then(|| ctx.wc.state.files.get(&e.path))
            .flatten()
            .filter(|f| f.size > 0)
            .map(|f| f.content)
    };
    let new = |e: &StatusEntry| {
        (e.change == Change::Added)
            .then(|| e.now.as_ref().map(|n| n.content))
            .flatten()
    };
    let mut out = Vec::new();
    for (a, b, picked_is_old) in [
        (&st.entries[..], left, true),
        (left, &st.entries[..], false),
    ] {
        let news: BTreeMap<_, _> = b.iter().filter_map(|e| Some((new(e)?, &e.path))).collect();
        for e in a {
            if let Some(to) = old(e).and_then(|h| news.get(&h)) {
                let kept = if picked_is_old { *to } else { &e.path };
                out.push((e.path.clone(), (*to).clone(), kept.clone()));
            }
        }
    }
    out
}

/// Largest file the conflict marker check reads.
const MAX_MARKER_SCAN: u64 = 8 << 20;

/// Files to be committed that hold a whole conflict as the CLI writes one,
/// with the line of its `<<<<<<< `: likely a resolution that kept its
/// markers. Symlinks, binary files and very large ones are not read; a
/// file that cannot be read is skipped (the upload reports it).
fn leftover_markers(ctx: &Ctx, st: &Status) -> Vec<(String, usize)> {
    let mut out = Vec::new();
    for e in &st.entries {
        let Some(now) = &e.now else { continue };
        if !matches!(e.change, Change::Added | Change::Modified)
            || now.kind == leep_core::FileKind::Symlink
            || now.size > MAX_MARKER_SCAN
        {
            continue;
        }
        let Some(abs) = ctx.wc.abs_for_read(&e.path) else {
            continue;
        };
        let Ok(data) = crate::records::read_plain(&abs, Some(MAX_MARKER_SCAN)) else {
            continue;
        };
        if data.contains(&0) {
            continue;
        }
        if let Some(line) = crate::markers::unresolved(&String::from_utf8_lossy(&data)) {
            out.push((e.path.clone(), line));
        }
    }
    out
}

/// Warn on stderr about the files `st` would record whose names say they
/// hold secrets, and what to do before landing. Never refuses: a fixture or
/// a public certificate is named the same way.
pub(super) fn warn_secrets(st: &Status) {
    let named: Vec<String> = st
        .entries
        .iter()
        .filter(|e| e.now.is_some() && secret_named(&e.path))
        .map(|e| crate::fmt::one_line(&e.path))
        .collect();
    if named.is_empty() {
        return;
    }
    let one = named.len() == 1;
    eprintln!(
        "warning: committing {} named like {}: {}; committing anyway",
        plural(named.len(), "file"),
        if one { "a secret" } else { "secrets" },
        named.join(", "),
    );
    eprintln!(
        "hint: a commit sends {it} to the server, where anyone who may read the \
         repository can read {it}, landed or not; if {it} {holds} a secret, treat it as \
         shared and replace it, and keep {it} out of the land: move {it} out of the working \
         copy, add {it} to .leepignore, `leep amend` (`--allow-secrets` silences this)",
        it = if one { "it" } else { "them" },
        holds = if one { "holds" } else { "hold" },
    );
}

/// Whether a path's file name is one secrets are usually kept in: `.env`
/// and `.env.*` (but not the `.example`, `.sample` and `.template` files
/// that document them), `*.pem`, `*.key`, and SSH private keys.
fn secret_named(path: &str) -> bool {
    let name = path.rsplit('/').next().unwrap_or(path).to_ascii_lowercase();
    let name = name.as_str();
    if name == ".env" {
        return true;
    }
    if let Some(rest) = name.strip_prefix(".env.") {
        return !matches!(rest, "example" | "sample" | "template" | "dist");
    }
    matches!(name, "id_rsa" | "id_dsa" | "id_ecdsa" | "id_ed25519")
        || name.ends_with(".pem")
        || name.ends_with(".key")
}

/// The trailers to append: `commit.trailers` from `.leep/config.json`, then
/// `--trailer`s, as `Key: value` lines.
pub(super) fn trailers(ctx: &Ctx, args: &CommitArgs) -> Result<Vec<String>> {
    let from_config = ctx.wc.config.commit.trailers.iter().map(|t| {
        parse_trailer(t)
            .map_err(|why| CliError::user(format!("`commit.trailers` in .leep/config.json: {why}")))
    });
    let from_args = args
        .trailers
        .iter()
        .map(|t| parse_trailer(t).map_err(|why| CliError::user(format!("--trailer: {why}"))));
    from_config.chain(from_args).collect()
}

/// `Key=value` or `Key: value` as the trailer line `Key: value`. A key is
/// letters, digits and `-`; the value is one non-empty line.
pub fn parse_trailer(t: &str) -> std::result::Result<String, String> {
    let split = t
        .find([':', '='])
        .ok_or_else(|| format!("{t:?} is no KEY=VALUE"))?;
    let (key, value) = (t[..split].trim(), t[split + 1..].trim());
    if key.is_empty() || !key.chars().all(|c| c.is_ascii_alphanumeric() || c == '-') {
        return Err(format!(
            "{t:?}: the key must be letters, digits and `-`, like Co-Authored-By"
        ));
    }
    if value.is_empty() || value.contains(['\n', '\r']) {
        return Err(format!("{t:?}: the value must be one non-empty line"));
    }
    Ok(format!("{key}: {value}"))
}

/// Whether `line` reads as a trailer, `Key: value`.
fn is_trailer_line(line: &str) -> bool {
    line.split_once(": ").is_some_and(|(k, v)| {
        !k.is_empty()
            && !v.trim().is_empty()
            && k.chars().all(|c| c.is_ascii_alphanumeric() || c == '-')
    })
}

/// `message` with `trailers` appended, git style: in the message's own
/// trailer block when its last paragraph is one, else in a new paragraph.
/// A trailer the message already has is not repeated.
pub fn with_trailers(message: &str, trailers: &[String]) -> String {
    let message = message.trim_end();
    let mut new: Vec<&str> = Vec::new();
    for t in trailers {
        let have = message.lines().any(|l| l.trim_end() == t) || new.contains(&t.as_str());
        if !have {
            new.push(t);
        }
    }
    if new.is_empty() {
        return message.to_string();
    }
    let last = message.rsplit("\n\n").next().unwrap_or("");
    let in_block = message.contains("\n\n") && last.lines().all(is_trailer_line);
    let sep = if message.is_empty() {
        ""
    } else if in_block {
        "\n"
    } else {
        "\n\n"
    };
    format!("{message}{sep}{}", new.join("\n"))
}

/// What `leep commit` prints to stdout and to stderr. On a terminal one
/// line says it all; piped, stdout is the full id alone, for scripts
/// (`id=$(leep commit -m ...)`), and the summary goes to stderr.
pub(super) fn commit_lines(
    id: ChangesetId,
    summary: String,
    tty: bool,
) -> (Vec<String>, Vec<String>) {
    if tty {
        (vec![summary], vec![])
    } else {
        (vec![id.to_string()], vec![summary])
    }
}

/// The one line `leep commit` says about untracked files outside a sparse
/// working copy's prefixes, which it leaves out.
fn outside_line(o: &crate::status::Outside) -> Option<String> {
    if o.is_empty() {
        return None;
    }
    Some(format!(
        "leep commit leaves out {}{} outside this sparse checkout's prefixes (`leep status` \
         lists them; `leep checkout @ --add-prefix PATH` takes them in{})",
        if o.stopped { "at least " } else { "" },
        plural(o.count, "untracked file"),
        if o.ignore_unread {
            "; the ignore rules there could not be read"
        } else {
            ""
        }
    ))
}

#[cfg(test)]
mod tests {
    use leep_core::Hash;

    use super::*;

    #[test]
    fn trailers_parse_from_either_form_and_refuse_bad_keys() {
        assert_eq!(
            parse_trailer("Co-Authored-By=Claude <noreply@anthropic.com>"),
            Ok("Co-Authored-By: Claude <noreply@anthropic.com>".into())
        );
        assert_eq!(parse_trailer("Refs: #12"), Ok("Refs: #12".into()));
        // The first separator splits: a value may hold either.
        assert_eq!(parse_trailer("Link=a:b=c"), Ok("Link: a:b=c".into()));
        for bad in ["novalue", "=x", "Bad Key=x", "K=", "K=a\nb"] {
            assert!(parse_trailer(bad).is_err(), "{bad}");
        }
    }

    #[test]
    fn trailers_join_the_message_s_own_block_and_are_not_repeated() {
        let co = "Co-Authored-By: Claude <noreply@anthropic.com>".to_string();
        let refs = "Refs: #12".to_string();
        assert_eq!(
            with_trailers("cli: add x\n", std::slice::from_ref(&co)),
            format!("cli: add x\n\n{co}")
        );
        assert_eq!(
            with_trailers(
                "cli: add x\n\nwhy\n\nRefs: #12\n",
                &[co.clone(), refs.clone()]
            ),
            format!("cli: add x\n\nwhy\n\nRefs: #12\n{co}")
        );
        // A subject that looks like a trailer is no trailer block.
        assert_eq!(
            with_trailers("cli: add x", std::slice::from_ref(&refs)),
            "cli: add x\n\nRefs: #12"
        );
        assert_eq!(with_trailers("m", &[]), "m");
        assert_eq!(
            with_trailers("m", &[refs.clone(), refs.clone()]),
            "m\n\nRefs: #12"
        );
    }

    #[test]
    fn files_named_like_secrets_are_told_apart_from_their_examples() {
        for p in [
            ".env",
            "app/.env",
            ".env.local",
            ".env.production",
            "certs/server.pem",
            "tls.key",
            "home/.ssh/id_rsa",
            "id_ed25519",
            ".ENV",
            "certs/PROD.PEM",
            ".Env.Local",
        ] {
            assert!(secret_named(p), "{p}");
        }
        for p in [
            ".env.example",
            "app/.env.sample",
            ".env.template",
            "env.rs",
            ".envrc",
            "id_rsa.pub",
            "id_ed25519.pub",
            "keys.rs",
            "docs/api.key.md",
            "pem.txt",
            ".ENV.EXAMPLE",
        ] {
            assert!(!secret_named(p), "{p}");
        }
    }

    #[test]
    fn a_terminal_gets_one_line_and_a_pipe_the_full_id() {
        let id = ChangesetId(Hash::of_blob(b"c"));
        let summary = format!("committed {} (3 files)", short(id));
        assert_eq!(
            commit_lines(id, summary.clone(), true),
            (vec![summary.clone()], vec![])
        );
        assert_eq!(
            commit_lines(id, summary.clone(), false),
            (vec![id.to_string()], vec![summary])
        );
    }
}
