//! Read-only queries: log, last-change, show, cat, blame, provenance,
//! merge-base, refs.

use clap::Args;
use leep_core::api::{
    BlameResponse, ChangesetInfo, LogSummaryEntry, ProvenanceResponse, SignaturesResponse,
};
use leep_core::changeset::{EXTRA_AGENT_MODEL, EXTRA_AGENT_SESSION};
use leep_core::rename::DEFAULT_THRESHOLD;
use leep_core::{out, outln};

use super::diff::{diff_text, parent_diff};
use super::{print_json, Head, Remote};
use crate::client::LogQuery;
use crate::error::{CliError, ErrorKind, Result};
use crate::fmt::{one_line, prose_line, rename_line, short, utc_time};
use crate::graph::{self, Graph};
use crate::term::{self, Style};

#[derive(Args, Debug)]
pub struct LogArgs {
    /// Starting revision (default: working copy base, else target ref).
    pub rev: Option<String>,
    /// Only changesets touching this file or directory (answered from the
    /// server's path-history index, so cost does not grow with history).
    #[arg(long)]
    pub path: Option<String>,
    /// Like `--path` for one file, but keep going under the file's old name
    /// when it was renamed (found by similarity, as in `leep diff`).
    #[arg(long, value_name = "FILE", conflicts_with = "path")]
    pub follow: Option<String>,
    /// Maximum number of entries; more than one server page (10000) is
    /// fetched page by page.
    #[arg(short = 'n', long, default_value_t = 20)]
    pub limit: u32,
    /// Continue after the page that returned this cursor (the `next` field
    /// of `--json` output); the other flags must match that request's.
    #[arg(long, value_name = "CURSOR")]
    pub after: Option<String>,
    /// Only changesets whose author contains this text (case-insensitive).
    #[arg(long)]
    pub author: Option<String>,
    /// Only changesets made by an agent (have `agent.model`).
    #[arg(long)]
    pub agent: bool,
    /// Only changesets made by this agent model.
    #[arg(long, value_name = "MODEL")]
    pub agent_model: Option<String>,
    /// Only changesets from this agent session.
    #[arg(long, value_name = "SESSION")]
    pub agent_session: Option<String>,
    /// Only changesets with metadata `KEY=VALUE` (or just `KEY` for any
    /// value); repeatable, all must match.
    #[arg(long, value_name = "KEY[=VALUE]")]
    pub extra: Vec<String>,
    /// When the server's index lags, answer at the newest indexed changeset
    /// instead of waiting for it (says which on stderr).
    #[arg(long)]
    pub stale_ok: bool,
    /// One line per changeset: short id and the message's first line. Asks
    /// the server for summary entries (no changed paths, first message line,
    /// `agent.*` metadata), which `--json` prints.
    #[arg(long)]
    pub oneline: bool,
    /// Print every metadata key and the whole message. By default an entry
    /// leaves out `git.*` keys (raw headers of imported git commits) and
    /// prints the message's first paragraph; `--json` always has everything.
    #[arg(short = 'v', long, conflicts_with = "oneline")]
    pub verbose: bool,
    /// Draw the commit graph left of the entries. Not with filters, which
    /// leave out the changesets that connect the shown ones; ignored with
    /// `--json`.
    #[arg(
        long,
        conflicts_with_all = ["path", "follow", "author", "agent", "agent_model", "agent_session", "extra"]
    )]
    pub graph: bool,
    /// The history of a range of lines, followed across renames and merges
    /// (ADR 0144): `START,END:FILE`, `START,+N:FILE`, or `:NAME:FILE` for an
    /// item of a Rust file, named by its full path (`impl Repo > fn land`),
    /// `kind name` (`fn land`) or bare name (`land`). Each changeset that
    /// changed the range prints with the range's part of its diff. Not with
    /// the filters, `--graph`, `--oneline` or `--stale-ok`.
    #[arg(
        short = 'L',
        value_name = "RANGE:FILE",
        conflicts_with_all = [
            "path", "follow", "author", "agent", "agent_model", "agent_session", "extra",
            "graph", "oneline", "stale_ok",
        ]
    )]
    pub lines: Option<String>,
}

impl LogArgs {
    /// The server query these flags stand for. All filters are ANDed. Without
    /// `--path`, filtering scans history linearly on the server.
    pub fn query(&self) -> Result<LogQuery> {
        let mut extra = Vec::new();
        if self.agent {
            extra.push(EXTRA_AGENT_MODEL.to_string());
        }
        if let Some(m) = &self.agent_model {
            extra.push(format!("{EXTRA_AGENT_MODEL}:{m}"));
        }
        if let Some(s) = &self.agent_session {
            extra.push(format!("{EXTRA_AGENT_SESSION}:{s}"));
        }
        for e in &self.extra {
            extra.push(match e.split_once('=') {
                Some(("", _)) => {
                    return Err(CliError::user(format!("bad --extra {e:?}: empty key")))
                }
                Some((k, v)) => format!("{k}:{v}"),
                None if e.is_empty() => return Err(CliError::user("bad --extra: empty key")),
                None => e.clone(),
            });
        }
        Ok(LogQuery {
            path: self.follow.clone().or_else(|| self.path.clone()),
            limit: Some(self.limit),
            author: self.author.clone(),
            extra,
            follow: self.follow.is_some(),
            after: self.after.clone(),
        })
    }
}

#[derive(Args, Debug)]
pub struct ProvenanceArgs {
    /// Starting revision (default: working copy base, else target ref).
    pub rev: Option<String>,
    /// Only count changesets touching this path or directory.
    #[arg(long)]
    pub path: Option<String>,
    /// Maximum number of changesets to scan (server default and cap: 10000).
    #[arg(short = 'n', long)]
    pub limit: Option<u32>,
}

#[derive(Args, Debug)]
pub struct LastChangeArgs {
    /// File or directory, repository-relative.
    pub path: String,
    /// Revision to look from (default: working copy base, else target ref).
    #[arg(long)]
    pub rev: Option<String>,
    /// See `leep log --stale-ok`.
    #[arg(long)]
    pub stale_ok: bool,
}

#[derive(Args, Debug)]
pub struct ShowArgs {
    /// Ref or tag name, changeset id (full, or 4+ leading hex digits), or `@`.
    pub rev: String,
    /// Also print the patch: the changeset's diff against its first parent,
    /// as `leep diff REV` shows it (with `--json`, a `patch` field).
    #[arg(short = 'p', long)]
    pub patch: bool,
    /// Also print the changes per file, against the first parent, as
    /// `leep diff REV --stat` prints them (with `--json`, a `stat` field
    /// holding `diff --json --stat`'s answer).
    #[arg(long, conflicts_with = "patch")]
    pub stat: bool,
}

#[derive(Args, Debug)]
pub struct CatArgs {
    /// Ref or tag name, changeset id (full, or 4+ leading hex digits), or
    /// `@`; or REV:PATH as one argument, as git takes it.
    #[arg(value_name = "REV")]
    pub rev: String,
    /// Repository-relative path (left out with REV:PATH).
    #[arg(value_name = "PATH")]
    pub path: Option<String>,
    /// Write the file's bytes as they are even to a terminal: control
    /// characters and all, and a binary file too.
    #[arg(long)]
    pub raw: bool,
}

#[derive(Args, Debug)]
pub struct BlameArgs {
    /// `[REV] PATH`
    #[arg(num_args = 1..=2, value_name = "[REV] PATH")]
    pub args: Vec<String>,
    /// Annotate each line with its author and agent model instead of the
    /// changeset id alone.
    #[arg(long)]
    pub who: bool,
    /// See `leep log --stale-ok`.
    #[arg(long)]
    pub stale_ok: bool,
}

/// Say on stderr that an answer is for an older changeset than asked
/// (`--stale-ok`, ADR 0058).
pub fn note_stale(answered_at: Option<leep_core::ChangesetId>, behind: Option<u64>) {
    if let Some(at) = answered_at {
        eprintln!(
            "(answered at {}, {} behind)",
            short(at),
            behind.unwrap_or(0)
        );
    }
}

/// How much of a changeset [`header`] prints.
#[derive(Clone, Copy, Debug)]
pub(super) struct Detail {
    /// The 12-digit short id, which every command accepts back; `--json`
    /// always has the full id.
    pub(super) abbreviate: bool,
    /// `Parent:` lines, for `show`.
    pub(super) parents: bool,
    /// Every metadata key and the whole message. Without it `git.*` keys
    /// are left out: imported history carries raw commit headers there
    /// (signatures, encodings), kilobytes per entry that a log reader skips.
    pub(super) full: bool,
}

impl Detail {
    const SHOW: Detail = Detail {
        abbreviate: false,
        parents: true,
        full: true,
    };
}

/// Metadata keys a default `leep log` leaves out.
const QUIET_EXTRA_PREFIX: &str = "git.";

pub(super) fn header(info: &ChangesetInfo, d: Detail) -> String {
    let id = if d.abbreviate {
        short(info.id)
    } else {
        info.id.to_string()
    };
    let mut out = format!(
        "{}\n",
        term::paint(&format!("changeset {id}"), Style::Yellow)
    );
    if d.parents {
        for p in &info.changeset.parents {
            out.push_str(&format!("Parent: {p}\n"));
        }
    }
    out.push_str(&format!("Author: {}\n", one_line(&info.changeset.author)));
    // Only `GET /v1/changesets/{id}` fills it, so in practice only `show`.
    if let Some(by) = &info.created_by {
        out.push_str(&format!("Created-by: {}\n", one_line(&by.principal)));
    }
    out.push_str(&format!("Date:   {}\n", utc_time(info.changeset.timestamp)));
    for (k, v) in &info.changeset.extra {
        if d.full || !k.starts_with(QUIET_EXTRA_PREFIX) {
            out.push_str(&extra_lines(k, v));
        }
    }
    for line in follow_lines(info) {
        out.push_str(&format!("{line}\n"));
    }
    out.push('\n');
    let message = &info.changeset.message;
    let shown = if d.full {
        message.as_str()
    } else {
        first_paragraph(message)
    };
    for line in shown.lines() {
        out.push_str(&format!("    {}\n", prose_line(line)));
    }
    if shown.len() < message.trim().len() {
        out.push_str("    [...]\n");
    }
    out
}

/// One metadata entry. The lines after a value's first are indented, so none
/// of them reads as a header of its own.
fn extra_lines(k: &str, v: &str) -> String {
    let mut lines = v.lines().map(prose_line);
    let mut out = format!("{}: {}\n", one_line(k), lines.next().unwrap_or_default());
    for line in lines {
        out.push_str(&format!("  {line}\n"));
    }
    out
}

/// The message up to its first blank line, without leading blank lines.
fn first_paragraph(message: &str) -> &str {
    let m = message.trim_start_matches(['\n', '\r']);
    let mut end = 0;
    for line in m.split_inclusive('\n') {
        if line.trim().is_empty() {
            break;
        }
        end += line.len();
    }
    m[..end].trim_end()
}

/// `leep log --oneline`: short id and the message's first line.
fn oneline(info: &LogSummaryEntry) -> String {
    format!(
        "{} {}\n",
        term::paint(&short(info.id), Style::Yellow),
        prose_line(subject(&info.message_first_line))
    )
}

/// What `log --follow` adds to an entry: the file's name there, and the
/// rename that gave it that name.
fn follow_lines(info: &ChangesetInfo) -> Vec<String> {
    let mut out = Vec::new();
    if let Some(p) = &info.path_at {
        out.push(format!("File:   {}", one_line(p.as_str())));
    }
    if let Some(r) = &info.renamed {
        let line = rename_line(r.from.as_str(), r.to.as_str(), r.similarity);
        out.push(one_line(&line));
    }
    out
}

/// The first line of a commit message, without a trailing carriage return:
/// what `--oneline` shows and scripts want, without parsing `message`.
pub fn subject(message: &str) -> &str {
    let line = message.split('\n').next().unwrap_or("");
    line.strip_suffix('\r').unwrap_or(line)
}

/// `resp` as JSON, each entry with a `subject` added beside the server's
/// fields. Added here, not in `/v1`: the server's answer is unchanged.
fn with_subjects(resp: &leep_core::api::LogResponse) -> Result<serde_json::Value> {
    let mut v = serde_json::to_value(resp)?;
    if let Some(entries) = v.get_mut("entries").and_then(|e| e.as_array_mut()) {
        for (entry, info) in entries.iter_mut().zip(&resp.entries) {
            if let Some(map) = entry.as_object_mut() {
                let s = subject(&info.changeset.message);
                map.insert("subject".into(), serde_json::Value::String(s.into()));
            }
        }
    }
    Ok(v)
}

pub fn log(r: &Remote, args: &LogArgs) -> Result<i32> {
    if let Some(spec) = &args.lines {
        return super::log_lines::log_lines(r, args, spec);
    }
    log_of(r, args).map_err(|e| match args.rev.as_deref() {
        Some(rev) => path_given_as_revision(r, e, rev, PathFor::Log),
        None => e,
    })
}

/// The command a path was given to as its revision, for the hint.
#[derive(Clone, Copy, Debug)]
enum PathFor {
    Log,
    Provenance,
}

/// git's `log PATH` habit: a revision that is not one, but names a file or
/// folder on disk or at the target, gets the flags that do what was meant.
/// Only a hint: the argument is never taken as a path.
fn path_given_as_revision(r: &Remote, e: CliError, rev: &str, cmd: PathFor) -> CliError {
    if !missing_revision(&e) {
        return e;
    }
    let path = repo_relative(rev, true).or_else(|| path_at_target(r, rev));
    path_not_revision(e, rev, path.as_deref(), cmd)
}

fn missing_revision(e: &CliError) -> bool {
    e.kind() == ErrorKind::NotFound && e.message().contains("revision")
}

/// `arg` as `--path` takes it, when the target ref holds a file or folder
/// there. Asked of the server, so a sparse copy finds a path outside its
/// prefixes, which is not on disk.
fn path_at_target(r: &Remote, arg: &str) -> Option<String> {
    let path = repo_relative(arg, false)?;
    let client = r.client.for_an_extra();
    let r = Remote {
        client: &client,
        ..*r
    };
    let id = r.resolve(r.target_ref).ok()?;
    let page = client.files_page(&id, &path, Some(1), None).ok()?;
    (!page.files.is_empty()).then_some(path)
}

/// An empty `log --path` reads like a path with no history; a misspelled
/// one is the likelier cause, so say so on stderr (not with `--json`).
/// Only for a whole answer about the asked head: not past `--after`, with
/// `-n 0`, with a cursor for more (`next`), or from an older changeset
/// (`answered_at`, under `--stale-ok`).
fn say_no_path_history(
    args: &LogArgs,
    next: Option<&str>,
    answered_at: Option<leep_core::ChangesetId>,
) {
    let Some(path) = args.path.as_deref().or(args.follow.as_deref()) else {
        return;
    };
    if args.after.is_some() || args.limit == 0 || next.is_some() || answered_at.is_some() {
        return;
    }
    let filtered = args.author.is_some()
        || args.agent
        || args.agent_model.is_some()
        || args.agent_session.is_some()
        || !args.extra.is_empty();
    let rev = args.rev.as_deref().unwrap_or("@");
    eprintln!(
        "no changeset in this history changes {}{}; paths are from the repository's \
         root, as `leep files --rev {}` lists them",
        crate::fmt::one_line(path),
        if filtered { " with these filters" } else { "" },
        crate::fmt::one_line(rev)
    );
    let flag = if args.follow.is_some() {
        "--follow"
    } else {
        "--path"
    };
    if let Some(note) = from_here_note(path, Some(flag)) {
        eprintln!("{note}");
    }
}

/// `path`, which `--path` and `last-change` read from the repository's
/// root, as read from the current directory: `None` unless that is another
/// path and it exists there. An empty answer in a subdirectory most often
/// means the path was typed from where the user is. Compared as the server
/// reads `path`, so `./a.txt` at the root is the same path as `a.txt`.
fn path_from_here(path: &str) -> Option<String> {
    repo_relative(path, true).filter(|here| *here != leep_core::path::normalize(path))
}

/// What to say when `path` from the root found nothing but names a file
/// or directory from here: the argument to give instead, not a whole
/// command, so the revision and filters the user gave still apply. With
/// `flag`, as `flag=PATH`; else the path alone, after `--` if it starts
/// with `-` (a server older than this one takes no `./` before a path).
fn from_here_note(path: &str, flag: Option<&str>) -> Option<String> {
    let here = path_from_here(path)?;
    let word = crate::commands::log_lines::shell_word;
    let arg = match flag {
        Some(flag) => word(&format!("{flag}={here}")),
        None if here.starts_with('-') => format!("-- {}", word(&here)),
        None => word(&here),
    };
    Some(format!(
        "from this directory, {} is {} from the root: give it as `{arg}`",
        crate::fmt::one_line(path),
        crate::fmt::one_line(&here),
    ))
}

/// A 404 for `path`, which names a file from the current directory: say the
/// path is read from the root, and the one to give. Only a hint; the
/// command never reads the other file itself.
fn from_the_root(e: CliError, path: &str) -> CliError {
    match from_here_note(path, None) {
        Some(note) if e.kind() == ErrorKind::NotFound && e.hint().is_none() => {
            e.with_hint(format!("the path is from the repository's root; {note}"))
        }
        _ => e,
    }
}

/// `arg`, a path from the current directory, as `--path` takes it: from
/// the root of the working copy holding the current directory,
/// `/`-separated. With `on_disk`, `None` unless it exists; outside a
/// working copy, `arg` itself as a repository path.
fn repo_relative(arg: &str, on_disk: bool) -> Option<String> {
    let cwd = crate::paths::canonical(&std::env::current_dir().ok()?).ok()?;
    let abs = cwd.join(arg);
    if on_disk && !abs.exists() {
        return None;
    }
    let root = cwd.ancestors().find(|d| d.join(crate::state::DIR).is_dir());
    let rel = match root {
        Some(root) => abs.strip_prefix(root).ok()?.to_path_buf(),
        None if on_disk => return None,
        None => std::path::PathBuf::from(arg),
    };
    let mut parts = Vec::new();
    for c in rel.components() {
        match c {
            std::path::Component::Normal(p) => parts.push(p.to_string_lossy().into_owned()),
            std::path::Component::CurDir => {}
            std::path::Component::ParentDir => {
                parts.pop()?;
            }
            _ => return None,
        }
    }
    (!parts.is_empty()).then(|| parts.join("/"))
}

/// The hint for a revision that is a path (`path`, from the working
/// copy's root), or `e` as it was.
fn path_not_revision(e: CliError, rev: &str, path: Option<&str>, cmd: PathFor) -> CliError {
    match path {
        Some(path) if missing_revision(&e) => e.with_hint({
            let path = crate::commands::log_lines::shell_word(path);
            match cmd {
                PathFor::Log => format!(
                    "`{rev}` is a path here, not a revision: `leep log --path {path}` lists the \
                 changesets that touched it (`--follow {path}` keeps going across renames)"
                ),
                PathFor::Provenance => format!(
                    "`{rev}` is a path here, not a revision: `leep provenance --path {path}` \
                 counts only the changesets that touched it"
                ),
            }
        }),
        _ => e,
    }
}

fn log_of(r: &Remote, args: &LogArgs) -> Result<i32> {
    let head = r.head(args.rev.as_deref())?;
    let client = r.client.clone().with_stale_ok(args.stale_ok);
    let (q, want) = (args.query()?, args.limit as usize);
    let mut out = String::new();
    if args.oneline {
        let resp = r.ask(&head, |h| client.log_summary_all_at(h, &q, want))?.0;
        note_stale(resp.answered_at, resp.behind);
        if r.json {
            print_json(&resp)?;
            return Ok(0);
        }
        if resp.entries.is_empty() {
            say_no_path_history(args, resp.next.as_deref(), resp.answered_at);
        }
        let mut graph = args.graph.then(Graph::new);
        for info in &resp.entries {
            let line = oneline(info);
            match &mut graph {
                Some(g) => out.push_str(&graph::render(
                    &g.next(&info.id, &info.parents),
                    &[line.trim_end_matches('\n')],
                )),
                None => out.push_str(&line),
            }
        }
        term::page(&out, false)?;
        return Ok(0);
    }
    let resp = r.ask(&head, |h| client.log_all_at(h, &q, want))?.0;
    note_stale(resp.answered_at, resp.behind);
    if r.json {
        print_json(&with_subjects(&resp)?)?;
        return Ok(0);
    }
    if resp.entries.is_empty() {
        say_no_path_history(args, resp.next.as_deref(), resp.answered_at);
    }
    let mut graph = args.graph.then(Graph::new);
    for info in &resp.entries {
        let text = header(
            info,
            Detail {
                abbreviate: true,
                parents: false,
                full: args.verbose,
            },
        );
        match &mut graph {
            Some(g) => {
                let lines: Vec<&str> = text.lines().chain([""]).collect();
                out.push_str(&graph::render(
                    &g.next(&info.id, &info.changeset.parents),
                    &lines,
                ));
            }
            None => {
                out.push_str(&text);
                out.push('\n');
            }
        }
    }
    term::page(&out, false)?;
    Ok(0)
}

pub fn last_change(r: &Remote, args: &LastChangeArgs) -> Result<i32> {
    let id = r.resolve_default(args.rev.as_deref())?;
    let client = r.client.clone().with_stale_ok(args.stale_ok);
    let resp = client
        .last_change(&id, &args.path)
        .map_err(|e| from_the_root(e, &args.path))?;
    note_stale(resp.answered_at, resp.behind);
    if r.json {
        print_json(&resp)?;
        return Ok(0);
    }
    out!(
        "{}",
        header(
            &resp.changeset,
            Detail {
                parents: false,
                ..Detail::SHOW
            }
        )
    );
    for c in &resp.concurrent {
        outln!("also changed concurrently in {c}");
    }
    Ok(0)
}

pub fn show(r: &Remote, args: &ShowArgs) -> Result<i32> {
    show_of(r, args).map_err(|e| path_given_as_revision(r, e, &args.rev, PathFor::Log))
}

fn show_of(r: &Remote, args: &ShowArgs) -> Result<i32> {
    let info = match r.head(Some(&args.rev))? {
        Head::Id(id) => r.cache.changeset(r.client, &id)?,
        head => {
            let info = r.ask(&head, |h| r.client.get_changeset_at(h))?;
            r.cache.put_changeset(&info);
            info
        }
    };
    if args.stat {
        let parent = info.changeset.parents.first().copied();
        let resp = parent_diff(r, parent.as_ref(), &info.id, Some(DEFAULT_THRESHOLD))?;
        let stats = super::diff::file_stats(&super::diff::diff_items(r, &resp)?);
        if r.json {
            let mut v = serde_json::to_value(&info)?;
            v["stat"] = serde_json::to_value(super::diff::StatOut::new(&stats))?;
            print_json(&v)?;
            return Ok(0);
        }
        let mut out = show_text(r, &info)?;
        if !stats.is_empty() {
            out.push('\n');
            out.push_str(&crate::fmt::stat_text(&stats, super::diff::STAT_WIDTH));
        }
        term::page(&out, false)?;
        return Ok(0);
    }
    if !args.patch {
        if r.json {
            print_json(&info)?;
        } else {
            term::page(&show_text(r, &info)?, false)?;
        }
        return Ok(0);
    }
    let parent = info.changeset.parents.first().copied();
    let resp = parent_diff(r, parent.as_ref(), &info.id, Some(DEFAULT_THRESHOLD))?;
    let patch = diff_text(r, &resp)?;
    if r.json {
        let mut v = serde_json::to_value(&info)?;
        v["patch"] = serde_json::Value::String(patch);
        print_json(&v)?;
        return Ok(0);
    }
    let mut out = show_text(r, &info)?;
    out.push('\n');
    out.push_str(&term::diff(&patch));
    term::page(&out, false)?;
    Ok(0)
}

/// What `leep show` prints for `info`: the header with its parents,
/// signers and the changed paths.
pub(crate) fn show_text(r: &Remote, info: &ChangesetInfo) -> Result<String> {
    let id = info.id;
    let mut out = header(info, Detail::SHOW);
    // Older servers lack the endpoint; a changeset is still worth showing.
    if let Ok(sigs) = r.client.signatures(&id) {
        for line in signature_lines(&sigs) {
            out.push_str(&format!("{line}\n"));
        }
    }
    out.push('\n');
    // Ask the server so additions and modifications are told apart.
    let parent = info.changeset.parents.first().copied();
    for e in r.client.diff(parent.as_ref(), &id, None)?.entries {
        let letter = match (&e.old, &e.new) {
            (None, Some(_)) => 'A',
            (Some(_), None) => 'D',
            _ => 'M',
        };
        out.push_str(&format!(
            "{} {}\n",
            term::letter(letter),
            one_line(e.path.as_str())
        ));
    }
    Ok(out)
}

/// `Signed-by` lines for `leep show`, one per trusted signer.
pub fn signature_lines(resp: &SignaturesResponse) -> Vec<String> {
    let mut out: Vec<String> = resp
        .signatures
        .iter()
        .map(|s| {
            format!(
                "Signed-by: {} (key {})",
                one_line(&s.name),
                one_line(&s.key_id)
            )
        })
        .collect();
    if let (Some(via), false) = (resp.via, out.is_empty()) {
        out.push(format!("Signed-via: rebased from {via}"));
    }
    if !resp.verified {
        out.push("Signed-warning: a stored signature failed to verify".into());
    }
    out
}

pub fn cat(r: &Remote, args: &CatArgs) -> Result<i32> {
    let (id, path) = cat_target(r, &args.rev, args.path.as_deref())?;
    let (data, _) = r
        .client
        .file(&id, &path)
        .map_err(|e| from_the_root(e, &path))?;
    // Only a terminal: cat prints no colour, so `--color` and
    // CLICOLOR_FORCE change nothing, and `--json` keeps the bytes.
    let terminal = term::stdout_tty() && !r.json && !args.raw;
    let (out, escaped) = cat_bytes(&path, data, terminal)?;
    if escaped {
        term::mark_escaped();
    }
    leep_core::stdout::write_all(&out)?;
    Ok(0)
}

/// The changeset and path `leep cat` reads: `REV PATH`, or `REV:PATH` as
/// one argument. The whole argument is tried as a revision first (a ref
/// older than the rule that forbids `:` in names keeps working), and split
/// at its first `:` only when the server says it names no revision (404)
/// or is no well-formed one (400, as `main~1:PATH` or `main:a~b` are), so
/// a path may hold a colon and a revision cannot. Any other error stops.
fn cat_target(
    r: &Remote,
    rev: &str,
    path: Option<&str>,
) -> Result<(leep_core::ChangesetId, String)> {
    let not_one = |e: &CliError| e.kind() == ErrorKind::NotFound || e.http_status() == Some(400);
    if let Some(path) = path {
        return match r.resolve(rev) {
            Err(e) if not_one(&e) && rev.contains(':') => Err(e.with_hint(format!(
                "REV:PATH is one argument, read only when it is alone: `leep cat {}` or \
                 `leep cat REV PATH`",
                one_line(rev)
            ))),
            other => other.map(|id| (id, path.to_string())),
        };
    }
    let Some((at, file)) = rev.split_once(':') else {
        return Err(CliError::new(
            ErrorKind::Usage,
            format!(
                "leep cat needs a path: `leep cat {} PATH`, or `leep cat {}:PATH`",
                one_line(rev),
                one_line(rev)
            ),
        ));
    };
    // `@` with a suffix is resolved here, not by the server, and is never
    // a ref name: one that does not parse is not a revision, even outside
    // a working copy, where asking would say there is no base.
    let local = leep_core::revision::split(rev).0 == "@";
    if !(local && leep_core::revision::parse(rev).is_err()) {
        match r.resolve(rev) {
            Ok(id) => {
                return Err(CliError::new(
                    ErrorKind::Usage,
                    format!(
                        "{} is a revision, so leep cat needs a path after it: `leep cat {} PATH`",
                        one_line(rev),
                        one_line(rev)
                    ),
                )
                .with_hint(format!("it is {}", short(id))))
            }
            Err(e) if !not_one(&e) => return Err(e),
            Err(_) => {}
        }
    }
    if at.is_empty() {
        return Err(CliError::user(format!(
            "{} names no revision before the `:`; `leep cat @:{}` reads the working copy's \
             base",
            one_line(rev),
            one_line(file)
        )));
    }
    if file.is_empty() {
        return Err(CliError::user(format!(
            "{} names no file after the `:`; `leep files {}` lists them",
            one_line(rev),
            one_line(at)
        )));
    }
    Ok((r.resolve(at)?, file.to_string()))
}

/// What `leep cat` writes: the bytes, or for a terminal a text file with
/// its control and invisible characters shown escaped (and whether any
/// were), and no binary file at all.
fn cat_bytes(path: &str, data: Vec<u8>, terminal: bool) -> Result<(Vec<u8>, bool)> {
    if !terminal {
        return Ok((data, false));
    }
    let Some(text) = (!data.contains(&0))
        .then(|| std::str::from_utf8(&data).ok())
        .flatten()
    else {
        return Err(CliError::user(format!(
            "{} is a binary file ({} bytes), not written to a terminal",
            crate::fmt::one_line(path),
            data.len()
        ))
        .with_hint("redirect it to a file (`leep cat REV PATH > FILE`), or pass --raw"));
    };
    let (shown, escaped) = term::escape_text(text);
    Ok((shown.into_bytes(), escaped))
}

pub fn blame(r: &Remote, args: &BlameArgs) -> Result<i32> {
    let (rev, path) = match args.args.as_slice() {
        [p] => (None, p),
        [rev, p] => (Some(rev.as_str()), p),
        _ => return Err(CliError::user("usage: leep blame [REV] PATH")),
    };
    let id = r.resolve_default(rev)?;
    let client = r.client.clone().with_stale_ok(args.stale_ok);
    let resp = client
        .blame(&id, path)
        .map_err(|e| missing_blame_path(e, &id, path))?;
    note_stale(resp.answered_at, resp.behind);
    if let Some(cut) = &resp.cut {
        eprintln!("({})", cut.note());
    }
    if r.json {
        print_json(&resp)?;
        return Ok(0);
    }
    for line in blame_lines(&resp, args.who) {
        outln!("{line}");
    }
    Ok(0)
}

/// A path the server has no file for at `id`: its message names the full
/// 64-hex id, which people and agents cannot read or retype. Say it with the
/// short id, and say where blame looks: from the root, naming the path to
/// give when `path` names a file from the current directory.
fn missing_blame_path(e: CliError, id: &leep_core::ChangesetId, path: &str) -> CliError {
    let full = id.to_string();
    if e.kind() != crate::error::ErrorKind::NotFound || !e.message().contains(&full) {
        return e;
    }
    let at = short(id);
    let e = e.map_message(|m| m.replace(&full, &at));
    if let Some(note) = from_here_note(path, None) {
        return e.with_hint(format!(
            "blame reads the file as {at} has it on the server, from the repository's \
             root; {note}"
        ));
    }
    e.with_hint(format!(
        "blame reads the file as {at} has it on the server, not your working copy: \
         give PATH relative to the repository root, and a revision that has it \
         (`leep log` lists them; commit a new file before blaming it)"
    ))
}

/// Blame output rows; with `who`, author and `agent.model` (`-` for humans)
/// are aligned between the id and the line number.
pub fn blame_lines(resp: &BlameResponse, who: bool) -> Vec<String> {
    let who_cols = |l: &leep_core::api::BlameLine| {
        let s = resp.changesets.get(&l.changeset);
        let author = s.map_or("?", |s| s.author.as_str());
        let model = s
            .and_then(|s| s.agent.get(EXTRA_AGENT_MODEL))
            .map_or("-", String::as_str);
        (one_line(author), one_line(model))
    };
    let (mut aw, mut mw) = (0, 0);
    if who {
        for l in &resp.lines {
            let (a, m) = who_cols(l);
            aw = aw.max(a.chars().count());
            mw = mw.max(m.chars().count());
        }
    }
    resp.lines
        .iter()
        .enumerate()
        .map(|(i, l)| {
            if who {
                let (a, m) = who_cols(l);
                format!(
                    "{} {a:<aw$} {m:<mw$} {:>4} | {}",
                    short(l.changeset),
                    i + 1,
                    term::shown_line(&l.text, i == 0)
                )
            } else {
                format!(
                    "{} {:>4} | {}",
                    short(l.changeset),
                    i + 1,
                    term::shown_line(&l.text, i == 0)
                )
            }
        })
        .collect()
}

#[derive(Args, Debug)]
pub struct MergeBaseArgs {
    /// One revision (`@` is the working copy's base).
    pub a: String,
    /// The other.
    pub b: String,
}

pub fn merge_base(r: &Remote, args: &MergeBaseArgs) -> Result<i32> {
    let (a, b) = (r.resolve(&args.a)?, r.resolve(&args.b)?);
    let found = r.client.merge_base_counting(&a, &b)?;
    let Some(base) = found.base else {
        return Err(CliError::not_found(format!(
            "{} and {} share no history",
            args.a, args.b
        )));
    };
    if r.json {
        print_json(&found)?;
    } else {
        outln!("{base}");
    }
    Ok(0)
}

pub fn provenance(r: &Remote, args: &ProvenanceArgs) -> Result<i32> {
    let id = r
        .resolve_default(args.rev.as_deref())
        .map_err(|e| match args.rev.as_deref() {
            Some(rev) => path_given_as_revision(r, e, rev, PathFor::Provenance),
            None => e,
        })?;
    let resp = r.client.provenance(&id, args.path.as_deref(), args.limit)?;
    if r.json {
        print_json(&resp)?;
        return Ok(0);
    }
    out!("{}", provenance_table(&resp));
    if resp.agents.is_empty() && resp.humans.is_empty() {
        let note = args
            .path
            .as_deref()
            .and_then(|p| from_here_note(p, Some("--path")));
        if let Some(note) = note {
            eprintln!("--path is from the repository's root; {note}");
        }
    }
    Ok(0)
}

fn table(header: &[&str], rows: &[Vec<String>]) -> String {
    let widths: Vec<usize> = (0..header.len())
        .map(|c| {
            rows.iter()
                .map(|r| r[c].chars().count())
                .chain([header[c].len()])
                .max()
                .unwrap_or(0)
        })
        .collect();
    let line = |cells: Vec<&str>| {
        let cols: Vec<String> = cells
            .iter()
            .zip(&widths)
            .enumerate()
            .map(|(i, (c, w))| {
                // Counts right-aligned, everything else left.
                if matches!(header[i], "CHANGESETS" | "FILES") {
                    format!("{c:>w$}")
                } else {
                    format!("{c:<w$}")
                }
            })
            .collect();
        format!("{}\n", cols.join("  ").trim_end())
    };
    let mut out = line(header.to_vec());
    for r in rows {
        out.push_str(&line(r.iter().map(String::as_str).collect()));
    }
    out
}

/// Agents and humans as two small tables, plus a note if the scan was cut off.
pub fn provenance_table(p: &ProvenanceResponse) -> String {
    let mut out = String::new();
    if p.agents.is_empty() && p.humans.is_empty() {
        out.push_str("no matching changesets\n");
    }
    let stats = |c: u64, f: u64, first: i64, last: i64| {
        [
            c.to_string(),
            f.to_string(),
            utc_time(first),
            utc_time(last),
        ]
    };
    if !p.agents.is_empty() {
        let rows: Vec<Vec<String>> = p
            .agents
            .iter()
            .map(|a| {
                let mut r = vec![
                    one_line(&a.model),
                    a.session.as_deref().map_or_else(|| "-".into(), one_line),
                ];
                r.extend(stats(a.changesets, a.files_touched, a.first, a.last));
                r
            })
            .collect();
        out.push_str(&table(
            &[
                "AGENT MODEL",
                "SESSION",
                "CHANGESETS",
                "FILES",
                "FIRST",
                "LAST",
            ],
            &rows,
        ));
    }
    if !p.humans.is_empty() {
        if !out.is_empty() {
            out.push('\n');
        }
        let rows: Vec<Vec<String>> = p
            .humans
            .iter()
            .map(|h| {
                let mut r = vec![one_line(&h.author)];
                r.extend(stats(h.changesets, h.files_touched, h.first, h.last));
                r
            })
            .collect();
        out.push_str(&table(
            &["AUTHOR", "CHANGESETS", "FILES", "FIRST", "LAST"],
            &rows,
        ));
    }
    out.push_str(&format!(
        "\nscanned {}{}\n",
        crate::fmt::plural(p.scanned as usize, "changeset"),
        if p.truncated {
            " (truncated: older history not counted; use --limit)"
        } else {
            ""
        }
    ));
    out
}

pub fn refs(r: &Remote) -> Result<i32> {
    let resp = r.client.refs()?;
    if r.json {
        print_json(&resp)?;
        return Ok(0);
    }
    for (name, id) in &resp.refs {
        outln!("{} {id}", one_line(name));
    }
    Ok(0)
}

#[cfg(test)]
mod tests {
    use crate::error::CliError;

    #[test]
    fn a_path_given_as_the_revision_is_pointed_at_path() {
        let missing = || CliError::not_found("server: not found: revision \"docs/a.md\" (404)");
        // From `docs/`, `a.md` is `docs/a.md` from the root.
        let e = super::path_not_revision(missing(), "a.md", Some("docs/a.md"), super::PathFor::Log);
        let hint = e.hint().unwrap();
        assert!(hint.contains("`a.md` is a path here"), "{hint}");
        assert!(hint.contains("leep log --path docs/a.md"), "{hint}");
        assert!(hint.contains("--follow docs/a.md"), "{hint}");
        // Not a path here, or another error: left as it was.
        assert_eq!(
            super::path_not_revision(missing(), "a.md", None, super::PathFor::Log).hint(),
            None
        );
        let other = CliError::user("bad --extra");
        assert_eq!(
            super::path_not_revision(other, "a.md", Some("docs/a.md"), super::PathFor::Log).hint(),
            None
        );
    }

    #[test]
    fn cat_escapes_text_and_refuses_binary_only_for_a_terminal() {
        let text = b"\xef\xbb\xbffn\na\x1b[2Jb\r\nc\rd\n".to_vec();
        let (out, escaped) = super::cat_bytes("x.rs", text.clone(), true).unwrap();
        assert!(escaped);
        assert_eq!(
            String::from_utf8(out).unwrap(),
            "\u{feff}fn\na\\u{1b}[2Jb\r\nc\\rd\n"
        );
        assert_eq!(
            super::cat_bytes("x.rs", text.clone(), false).unwrap(),
            (text, false)
        );
        let plain = b"plain\ttext\r\n".to_vec();
        assert_eq!(
            super::cat_bytes("p", plain.clone(), true).unwrap(),
            (plain, false)
        );
        for bin in [&b"\x7fELF\0x"[..], &b"\xff\xfe"[..]] {
            let e = super::cat_bytes("b.bin", bin.to_vec(), true).unwrap_err();
            assert_eq!(e.exit_code(), 1);
            assert!(e.message().contains("binary file"), "{}", e.message());
            assert!(e.hint().unwrap().contains("--raw"));
            assert_eq!(
                super::cat_bytes("b.bin", bin.to_vec(), false).unwrap().0,
                bin
            );
        }
    }

    #[test]
    fn the_subject_is_the_first_line_without_a_carriage_return() {
        assert_eq!(super::subject("one\r\ntwo\r\n"), "one");
        assert_eq!(super::subject("one\ntwo"), "one");
        assert_eq!(super::subject("one\r"), "one");
        assert_eq!(super::subject("a\rb\nc"), "a\rb");
        assert_eq!(super::subject(""), "");
        assert_eq!(super::subject("\nbody"), "");
    }

    use std::collections::BTreeMap;

    use leep_core::api::{AgentStat, BlameLine, ChangesetSummary, HumanStat};
    use leep_core::{ChangesetId, Hash, RepoPath};

    use super::*;

    fn log_args() -> LogArgs {
        LogArgs {
            stale_ok: false,
            rev: None,
            path: None,
            follow: None,
            limit: 20,
            author: None,
            agent: false,
            agent_model: None,
            agent_session: None,
            extra: vec![],
            after: None,
            oneline: false,
            verbose: false,
            graph: false,
            lines: None,
        }
    }

    #[test]
    fn log_flags_map_to_query_params() {
        assert_eq!(
            log_args().query().unwrap().params(),
            [("limit", "20".to_string())]
        );
        let q = LogArgs {
            path: Some("src".into()),
            author: Some("ann".into()),
            agent: true,
            agent_model: Some("claude-x".into()),
            agent_session: Some("42".into()),
            extra: vec!["ci=green".into(), "reviewed".into(), "k=a=b".into()],
            ..log_args()
        }
        .query()
        .unwrap();
        let p = q.params();
        let extras: Vec<_> = p
            .iter()
            .filter(|(k, _)| *k == "extra")
            .map(|(_, v)| v.as_str())
            .collect();
        assert_eq!(
            extras,
            [
                "agent.model",
                "agent.model:claude-x",
                "agent.session:42",
                "ci:green",
                "reviewed",
                "k:a=b"
            ]
        );
        assert!(p.contains(&("path", "src".into())));
        assert!(p.contains(&("author", "ann".into())));
        assert!(p.contains(&("limit", "20".into())));
    }

    #[test]
    fn follow_asks_for_one_file_with_the_follow_flag() {
        let q = LogArgs {
            follow: Some("src/a.rs".into()),
            ..log_args()
        }
        .query()
        .unwrap();
        assert!(q.follow);
        let p = q.params();
        assert!(p.contains(&("path", "src/a.rs".into())));
        assert!(p.contains(&("follow", "true".into())));
        // Plain log never sends it.
        assert!(!log_args()
            .query()
            .unwrap()
            .params()
            .iter()
            .any(|(k, _)| *k == "follow"));
    }

    #[test]
    fn follow_entries_show_the_name_and_the_rename() {
        let id = cid(1);
        let mut info = ChangesetInfo {
            id,
            changeset: leep_core::Changeset {
                parents: vec![],
                author: "a".into(),
                timestamp: 0,
                message: "m".into(),
                changes: BTreeMap::new(),
                extra: BTreeMap::new(),
            },
            generation: 1,
            root_tree: Hash::of_blob(b""),
            path_at: None,
            renamed: None,
            created_by: None,
        };
        assert!(follow_lines(&info).is_empty());
        info.path_at = Some(RepoPath::new("b.txt").unwrap());
        info.renamed = Some(leep_core::api::RenameEntry {
            from: RepoPath::new("a.txt").unwrap(),
            to: RepoPath::new("b.txt").unwrap(),
            similarity: 91,
            exact: false,
        });
        assert_eq!(
            follow_lines(&info),
            ["File:   b.txt", "renamed: a.txt -> b.txt (91%)"]
        );
    }

    #[test]
    fn default_log_entries_hide_git_headers_and_the_message_body() {
        let mut extra = BTreeMap::new();
        extra.insert("agent.model".to_string(), "m1".to_string());
        extra.insert("git.extra_headers".to_string(), "gpgsig ...".to_string());
        extra.insert("leep.rebased_from".to_string(), "abc".to_string());
        let info = ChangesetInfo {
            id: cid(1),
            changeset: leep_core::Changeset {
                parents: vec![cid(2)],
                author: "a".into(),
                timestamp: 0,
                message: "\nsubject\nmore subject\n\nbody\n\nmore body\n".into(),
                changes: BTreeMap::new(),
                extra,
            },
            generation: 2,
            root_tree: Hash::of_blob(b""),
            path_at: None,
            renamed: None,
            created_by: None,
        };
        let quiet = header(
            &info,
            Detail {
                abbreviate: true,
                parents: false,
                full: false,
            },
        );
        assert!(
            quiet.contains("agent.model: m1\nleep.rebased_from: abc\n"),
            "{quiet}"
        );
        assert!(
            !quiet.contains("git.") && !quiet.contains("Parent:"),
            "{quiet}"
        );
        assert!(
            quiet.ends_with("\n\n    subject\n    more subject\n    [...]\n"),
            "{quiet}"
        );
        let full = header(&info, Detail::SHOW);
        assert!(
            full.contains(&format!(
                "changeset {}\nParent: {}\nAuthor: a\n",
                cid(1),
                cid(2)
            )),
            "{full}"
        );
        assert!(full.contains("git.extra_headers: gpgsig ...\n"), "{full}");
        // The creator sits with the author, above the message.
        let created = header(
            &ChangesetInfo {
                created_by: Some(leep_core::api::CreatedBy {
                    principal: "cy".into(),
                    timestamp: 0,
                }),
                ..info.clone()
            },
            Detail::SHOW,
        );
        assert!(
            created.contains("\nAuthor: a\nCreated-by: cy\nDate:   "),
            "{created}"
        );
        assert!(
            full.contains("    body\n    \n    more body\n") && !full.contains("[...]"),
            "{full}"
        );
        assert_eq!(first_paragraph("one line"), "one line");
        assert_eq!(first_paragraph("a\r\n\r\nb"), "a");
        assert_eq!(first_paragraph(""), "");
    }

    #[test]
    fn oneline_is_the_short_id_and_the_subject() {
        let entry = |message: &str| LogSummaryEntry {
            id: cid(1),
            parents: vec![],
            author: "a".into(),
            timestamp: 0,
            message_first_line: message.lines().next().unwrap_or("").into(),
            agent: BTreeMap::new(),
            files_changed: 0,
            generation: 1,
            root_tree: Hash::of_blob(b""),
            path_at: None,
            renamed: None,
        };
        let id = short(cid(1));
        assert_eq!(
            oneline(&entry("subject\n\nbody")),
            format!("{id} subject\n")
        );
        assert_eq!(oneline(&entry("")), format!("{id} \n"));
    }

    #[test]
    fn empty_extra_key_is_a_user_error() {
        for bad in ["=x", ""] {
            let a = LogArgs {
                extra: vec![bad.into()],
                ..log_args()
            };
            assert!(a.query().is_err(), "{bad:?}");
        }
    }

    fn cid(n: u8) -> ChangesetId {
        ChangesetId(Hash::of_blob(&[n]))
    }

    #[test]
    fn blame_of_a_missing_path_names_the_short_id_and_hints() {
        let id = cid(7);
        let server = CliError::not_found(format!(
            "server: not found: file no/such.rs at {id} (404 Not Found)"
        ));
        let e = missing_blame_path(server, &id, "no/such.rs");
        assert_eq!(e.exit_code(), 4);
        assert!(!e.message().contains(&id.to_string()), "{}", e.message());
        assert!(e.message().contains(&short(id)), "{}", e.message());
        assert!(e
            .hint()
            .unwrap()
            .contains("relative to the repository root"));
        // Other errors pass untouched.
        let other = missing_blame_path(CliError::user("x"), &id, "x");
        assert_eq!((other.message(), other.hint()), ("x", None));
    }

    #[test]
    fn blame_who_annotates_author_and_model() {
        let (human, bot) = (cid(1), cid(2));
        let line = |c, t: &str| BlameLine {
            changeset: c,
            origin_line: 1,
            text: t.into(),
        };
        let summary = |author: &str, model: Option<&str>| ChangesetSummary {
            author: author.into(),
            timestamp: 0,
            message_first_line: String::new(),
            agent: model
                .map(|m| BTreeMap::from([(EXTRA_AGENT_MODEL.to_string(), m.to_string())]))
                .unwrap_or_default(),
        };
        let resp = BlameResponse {
            answered_at: None,
            behind: None,
            cut: None,
            path: RepoPath::new("f").unwrap(),
            lines: vec![line(human, "a"), line(bot, "b")],
            changesets: BTreeMap::from([
                (human, summary("ann", None)),
                (bot, summary("robot", Some("m1"))),
            ]),
        };
        let plain = blame_lines(&resp, false);
        assert_eq!(plain[0], format!("{}    1 | a", short(human)));
        let who = blame_lines(&resp, true);
        assert_eq!(who[0], format!("{} ann   -     1 | a", short(human)));
        assert_eq!(who[1], format!("{} robot m1    2 | b", short(bot)));
        // A server without summaries degrades to placeholders.
        let bare = BlameResponse {
            changesets: BTreeMap::new(),
            ..resp
        };
        assert!(blame_lines(&bare, true)[0].contains(" ? - "));
    }

    #[test]
    fn provenance_table_lists_agents_humans_and_truncation() {
        let p = ProvenanceResponse {
            agents: vec![AgentStat {
                model: "m1".into(),
                session: Some("s1".into()),
                changesets: 12,
                files_touched: 3,
                first: 0,
                last: 86_400,
            }],
            humans: vec![HumanStat {
                author: "ann".into(),
                changesets: 1,
                files_touched: 1,
                first: 5,
                last: 5,
            }],
            scanned: 13,
            truncated: true,
        };
        let t = provenance_table(&p);
        let lines: Vec<&str> = t.lines().collect();
        assert_eq!(
            lines[0],
            "AGENT MODEL  SESSION  CHANGESETS  FILES  FIRST                LAST"
        );
        assert_eq!(
            lines[1],
            "m1           s1               12      3  1970-01-01 00:00:00  1970-01-02 00:00:00"
        );
        assert!(lines[3].starts_with("AUTHOR"));
        assert!(lines[4].starts_with("ann"));
        assert!(t.ends_with(
            "scanned 13 changesets (truncated: older history not counted; use --limit)\n"
        ));
        let empty = ProvenanceResponse {
            agents: vec![],
            humans: vec![],
            scanned: 0,
            truncated: false,
        };
        assert_eq!(
            provenance_table(&empty),
            "no matching changesets\n\nscanned 0 changesets\n"
        );
    }
}
