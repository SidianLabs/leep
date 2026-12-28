//! A private checkout (`.leep/private.json`): every command that would write
//! to the server refuses inside it before it sends anything, so a slip there
//! cannot publish work that must stay off the server. The client checks
//! every request that writes too, so any Leep program started inside the
//! checkout (the CLI, `leep-mcp`, `leep-git`) is stopped; one started
//! elsewhere, or another client, is not. It is the stopgap private review
//! refs (ADR 0130) replace.

use std::fs;
use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};

use crate::cli::Command;
use crate::commands::{
    agent::AgentCmd, auth::AuthCommand, checks::ChecksCmd, note::NoteCmd, review::ReviewCmd,
    session::SessionCmd, stash::StashCmd, workspace::WorkspaceCmd,
};
use leep_core::outln;

use crate::commands::print_json;
use crate::error::{CliError, Result};
use crate::state::{atomic_write, DIR};

pub const FILE: &str = "private.json";

/// What `leep private on` records. Not an API: only this CLI reads it.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Private {
    /// Unix seconds when it was set.
    pub since: i64,
    /// Why, in the setter's words; shown by `leep status`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub note: Option<String>,
}

/// The mark as `leep status` and `leep private` report it.
#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
#[serde(untagged)]
pub enum Mark {
    Set(Private),
    /// There, but not a mark this version can read: it still guards.
    Unreadable {
        unreadable: String,
    },
}

fn path(root: &Path) -> PathBuf {
    root.join(DIR).join(FILE)
}

/// Whether anything may be at `path`, a dangling link or a directory
/// included: whatever is there counts as a mark. Only "not found" (or a
/// non-directory on the way) means absent; any other error, such as a
/// `.leep` that cannot be searched, counts as present.
fn present(path: &Path) -> bool {
    match fs::symlink_metadata(path) {
        Ok(_) => true,
        Err(e) => !matches!(
            e.kind(),
            std::io::ErrorKind::NotFound | std::io::ErrorKind::NotADirectory
        ),
    }
}

impl Private {
    /// The mark in `root`'s `.leep`, if any.
    pub fn load(root: &Path) -> Option<Mark> {
        let p = path(root);
        if !present(&p) {
            return None;
        }
        Some(match crate::records::read_plain(&p, None) {
            Ok(b) => match serde_json::from_slice(&b) {
                Ok(m) => Mark::Set(m),
                Err(e) => Mark::Unreadable {
                    unreadable: e.to_string(),
                },
            },
            Err(e) => Mark::Unreadable {
                unreadable: e.to_string(),
            },
        })
    }

    pub fn save(&self, root: &Path) -> Result<()> {
        atomic_write(&path(root), &serde_json::to_vec_pretty(self)?)
    }

    /// Removes whatever is at the mark's path, a link or a file.
    pub fn remove(root: &Path) -> Result<()> {
        let p = path(root);
        let gone = match fs::symlink_metadata(&p) {
            Ok(m) if m.is_dir() => fs::remove_dir_all(&p),
            _ => fs::remove_file(&p),
        };
        match gone {
            Err(e) if e.kind() != std::io::ErrorKind::NotFound => Err(e.into()),
            _ => Ok(()),
        }
    }
}

/// The directories `start` is in, nearest first: its ancestors as given and,
/// if it resolves, as resolved, so neither a symlinked path nor one that
/// cannot be resolved lifts a mark.
fn ancestors(start: &Path) -> Vec<PathBuf> {
    let mut out: Vec<PathBuf> = start.ancestors().map(Path::to_path_buf).collect();
    if let Ok(real) = crate::paths::canonical(start) {
        for a in real.ancestors() {
            if !out.iter().any(|o| o == a) {
                out.push(a.to_path_buf());
            }
        }
    }
    out
}

/// The nearest directory at or above `start` whose `.leep` holds a mark:
/// a mark in any ancestor guards, so a `.leep` made inside a marked
/// checkout does not lift it. `None` when there is none.
pub fn marked_root(start: &Path) -> Option<PathBuf> {
    ancestors(start).into_iter().find(|d| present(&path(d)))
}

/// The nearest directory at or above `start` holding a `.leep` directory,
/// for `leep private on`; nothing in it is read.
fn checkout_root(start: &Path) -> Option<PathBuf> {
    ancestors(start).into_iter().find(|d| present(&d.join(DIR)))
}

/// [`marked_root`] of the process's current directory. A current directory
/// that cannot be read is answered as marked: it cannot be shown not to be.
pub fn marked_here() -> std::result::Result<Option<PathBuf>, String> {
    match std::env::current_dir() {
        Ok(d) => Ok(marked_root(&d)),
        Err(e) => Err(format!("the current directory cannot be read ({e})")),
    }
}

fn shown(root: &Path) -> String {
    path(root).display().to_string()
}

/// The refusal for `what` in the checkout marked at `root`.
pub fn refusal(what: &str, root: &Path) -> CliError {
    CliError::user(format!(
        "this checkout is private ({}): `leep {what}` would write to the server, so \
         it was not sent",
        shown(root)
    ))
    .with_hint(format!(
        "`leep private off` in {} clears the mark once the work may be published; \
         reads still work here",
        root.display()
    ))
}

/// The refusal for a request that writes (`method` to `url`; `path` is the
/// part of it after the server's own base), if the process runs inside a
/// marked checkout. Looked up on every such request, not cached, so a mark
/// set after a long-running program (an MCP server) started still counts.
pub fn check_request(method: &reqwest::Method, url: &reqwest::Url, path: &str) -> Result<()> {
    if !request_writes(method, path) || test_server(url) {
        return Ok(());
    }
    let why = match marked_here() {
        Ok(None) => return Ok(()),
        Ok(Some(root)) => format!("this checkout is private ({})", shown(&root)),
        Err(e) => format!("{e}, so it may be in a private checkout"),
    };
    Err(CliError::user(format!(
        "{why}: refused to send {method} {path}, which writes to the server"
    ))
    .with_hint("`leep private off` where the mark is clears it once the work may be published"))
}

/// A write a test sends to its own server: the process was started by
/// cargo (a test binary or `cargo run`, which set `CARGO_MANIFEST_DIR`) and
/// the server is on this machine's loopback. Without it, tests could not
/// run in a marked Leep checkout. The hole: under cargo, a tunnel to a real
/// server on a loopback port gets through.
fn test_server(url: &reqwest::Url) -> bool {
    let host = url.host_str().unwrap_or_default();
    let host = host.trim_start_matches('[').trim_end_matches(']');
    let loopback = match host.parse::<std::net::IpAddr>() {
        Ok(ip) => ip.is_loopback(),
        Err(_) => host.eq_ignore_ascii_case("localhost"),
    };
    loopback && std::env::var_os("CARGO_MANIFEST_DIR").is_some()
}

/// Whether a request writes, exactly as the server judges it
/// (`needs_write`): any method but GET and HEAD, except the POSTs that only
/// read. `path` is the server's path, without the base URL's own prefix.
pub fn request_writes(method: &reqwest::Method, path: &str) -> bool {
    use reqwest::Method;
    match *method {
        Method::GET | Method::HEAD => false,
        Method::POST => !matches!(
            path,
            "/v1/blobs/missing" | "/v1/blobs/batch" | "/v1/context"
        ),
        _ => true,
    }
}

/// The command as typed, if it can write to the server: a changeset or blob,
/// a ref, a land, a review, check, note, session or agent, or a token. Every
/// variant is named so a new command has to be placed here.
pub fn writes(cmd: &Command) -> Option<&'static str> {
    match cmd {
        Command::Commit(_) => Some("commit"),
        Command::Amend(_) => Some("amend"),
        // A push uploads the shelved files as a changeset; apply and pop
        // rebase it on the server.
        Command::Stash(a) => match &a.cmd {
            None | Some(StashCmd::Push(_)) => Some("stash"),
            Some(StashCmd::Apply(_)) => Some("stash apply"),
            Some(StashCmd::Pop(_)) => Some("stash pop"),
            Some(StashCmd::List | StashCmd::Show(_) | StashCmd::Drop(_)) => None,
        },
        // Each may ask the server to merge or rebase, which stores the result.
        Command::Merge(a) if !a.abort => Some("merge"),
        Command::Rebase(_) => Some("rebase"),
        // Copies with the server's rebase and makes a ref; an abort only
        // reads.
        Command::Restack(a) if a.abort => None,
        Command::Restack(_) => Some("restack"),
        Command::CherryPick(a) if !a.abort => Some("cherry-pick"),
        Command::Revert(a) if !a.abort => Some("revert"),
        Command::Merge(_) | Command::CherryPick(_) | Command::Revert(_) => None,
        // Reads a patch into the working files; it sends nothing.
        Command::Apply(_) => None,
        // Local copies only: nothing goes to the server.
        Command::Saved(_) => None,
        Command::Land(_) => Some("land"),
        Command::Sync(a) if !a.no_rebase => Some("sync"),
        Command::Sync(_) => None,
        Command::Branch(a) if a.name.is_some() && !a.left => Some("branch"),
        Command::Branch(_) => None,
        Command::Switch(a) if a.create => Some("switch -c"),
        Command::Switch(_) => None,
        Command::Tag(a) if a.name.is_some() => Some("tag"),
        Command::Tag(_) => None,
        Command::Undo(_) => Some("undo"),
        Command::Review(c) => match c {
            ReviewCmd::Approve(_) => Some("review approve"),
            ReviewCmd::Reject(_) => Some("review reject"),
            ReviewCmd::Withdraw(_) => Some("review withdraw"),
            ReviewCmd::Request(_) => Some("review request"),
            ReviewCmd::Cancel(_) => Some("review cancel"),
            ReviewCmd::Status(_)
            | ReviewCmd::List(_)
            | ReviewCmd::Inbox(_)
            | ReviewCmd::Show(_) => None,
        },
        Command::Checks(c) => match c {
            ChecksCmd::Post(_) => Some("checks post"),
            ChecksCmd::Status(_)
            | ChecksCmd::Ref(_)
            | ChecksCmd::Culprits(_)
            | ChecksCmd::Pending(_) => None,
        },
        Command::Session(c) => match c {
            SessionCmd::Start(_) => Some("session start"),
            SessionCmd::Update(_) => Some("session update"),
            SessionCmd::End(_) => Some("session end"),
            SessionCmd::Show(_) | SessionCmd::List(_) => None,
        },
        Command::Note(c) => match c {
            NoteCmd::Add(_) => Some("note add"),
            NoteCmd::Retract(_) => Some("note retract"),
            NoteCmd::Report(_) => Some("note report"),
            NoteCmd::Endorse(_) => Some("note endorse"),
            NoteCmd::List(_) | NoteCmd::Show(_) => None,
        },
        Command::Work(_) => Some("work start"),
        // `-c` creates the branch on the server; `remove` ends a session
        // only outside a private checkout.
        Command::Workspace(c) => match c {
            WorkspaceCmd::Add(a) if a.create.is_some() => Some("workspace add -c"),
            WorkspaceCmd::Add(_) | WorkspaceCmd::List | WorkspaceCmd::Remove(_) => None,
        },
        Command::Agent(c) => match c {
            AgentCmd::Spawn(_) => Some("agent spawn"),
            AgentCmd::Revoke(_) => Some("agent revoke"),
            AgentCmd::List(_) => None,
        },
        // A browser login and a delegated token are issued by the server.
        Command::Auth(c) => match c {
            AuthCommand::Login(a) if !a.with_token && !a.paste => Some("auth login"),
            AuthCommand::Agent(_) => Some("auth agent"),
            AuthCommand::Login(_)
            | AuthCommand::Status
            | AuthCommand::Logout
            | AuthCommand::Token => None,
        },
        Command::Init(_)
        | Command::Clone(_)
        | Command::Checkout(_)
        | Command::Status
        | Command::Files(_)
        | Command::Diff(_)
        | Command::Keygen(_)
        | Command::Config(_)
        | Command::Restore(_)
        | Command::Resolve(_)
        | Command::Reset(_)
        | Command::Log(_)
        | Command::Bisect(_)
        | Command::LastChange(_)
        | Command::Show(_)
        | Command::Cat(_)
        | Command::Search(_)
        | Command::Blame(_)
        | Command::Provenance(_)
        | Command::MergeBase(_)
        | Command::Refs
        | Command::Reflog(_)
        | Command::Reviews(_)
        | Command::Who(_)
        | Command::Watch(_)
        | Command::Context(_)
        | Command::Whoami
        | Command::Env(_)
        | Command::Completions(_)
        | Command::Cache(_)
        | Command::Upgrade(_)
        | Command::Private(_) => None,
    }
}

/// `leep private`: set, clear or show the mark.
#[derive(clap::Args, Debug)]
pub struct PrivateArgs {
    #[command(subcommand)]
    pub cmd: Option<PrivateCmd>,
}

#[derive(clap::Subcommand, Debug)]
pub enum PrivateCmd {
    /// Mark this checkout private: commands that write to the server refuse.
    On {
        /// Why, shown by `leep status` (kept in the checkout only).
        #[arg(long)]
        note: Option<String>,
    },
    /// Clear the mark, once the work may be published.
    Off,
}

#[derive(Serialize)]
struct Report<'a> {
    private: bool,
    /// The mark that guards here, when there is one.
    #[serde(skip_serializing_if = "Option::is_none")]
    path: Option<String>,
    #[serde(flatten)]
    mark: Option<&'a Mark>,
}

/// `leep private`. Needs only a `.leep` directory, not a readable checkout,
/// so a broken one can still be marked and cleared. Each answer names the
/// directory it marked, cleared or found marked: the nearest `.leep` may be
/// a stray one inside the checkout meant.
pub fn run(here: &Path, args: &PrivateArgs, json: bool) -> Result<i32> {
    let not_a_checkout = || {
        CliError::user("not a leep working copy (no .leep found here or in any parent directory)")
    };
    let mut said = None;
    match &args.cmd {
        Some(PrivateCmd::On { note }) => {
            let root = checkout_root(here).ok_or_else(not_a_checkout)?;
            let mark = Private {
                since: crate::notices::now(),
                note: note.clone().filter(|n| !n.trim().is_empty()),
            };
            mark.save(&root)?;
            said = Some(format!("marked {} private", root.display()));
        }
        Some(PrivateCmd::Off) => {
            // The nearest mark; one further up still guards, and says so.
            if let Some(root) = marked_root(here) {
                Private::remove(&root)?;
                said = Some(format!("removed the mark at {}", shown(&root)));
            }
        }
        None => {}
    }
    let root = marked_root(here);
    let mark = root.as_deref().and_then(Private::load);
    if json {
        print_json(&Report {
            private: mark.is_some(),
            path: root.as_deref().map(shown),
            mark: mark.as_ref(),
        })?;
        return Ok(0);
    }
    if let Some(s) = said {
        outln!("{s}");
    }
    match (&mark, &root) {
        (Some(m), Some(r)) => {
            if matches!(args.cmd, Some(PrivateCmd::Off)) {
                outln!("still private: a mark further up guards here");
            }
            outln!("{}", status_line(m, r))
        }
        _ if matches!(args.cmd, Some(PrivateCmd::Off)) => {
            outln!("this checkout is no longer private: commands may write to the server")
        }
        _ => outln!("this checkout is not private"),
    }
    Ok(0)
}

/// The line `leep private` and `leep status` print for a private checkout
/// whose mark is in `root`'s `.leep`.
pub fn status_line(m: &Mark, root: &Path) -> String {
    let note = match m {
        Mark::Set(p) => p
            .note
            .as_deref()
            .map(|n| format!(" ({n})"))
            .unwrap_or_default(),
        Mark::Unreadable { unreadable } => format!(" (the mark cannot be read: {unreadable})"),
    };
    format!(
        "private{note}: commands that write to the server refuse here (mark at {}; \
         `leep private off` there clears it)",
        shown(root)
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use reqwest::Method;

    #[test]
    fn writes_are_judged_as_the_server_judges_them() {
        assert!(!request_writes(&Method::GET, "/v1/refs/main"));
        assert!(!request_writes(&Method::HEAD, "/v1/blobs/x"));
        assert!(!request_writes(&Method::POST, "/v1/blobs/missing"));
        assert!(!request_writes(&Method::POST, "/v1/blobs/batch"));
        // As the server matches: the whole path, so a ref named like a
        // read endpoint is still a write.
        assert!(request_writes(&Method::POST, "/v1/refs/x/v1/context"));
        assert!(request_writes(&Method::POST, "/v1/refs/x/v1/blobs/missing"));
        assert!(request_writes(&Method::PUT, "/v1/blobs/x"));
        assert!(request_writes(&Method::POST, "/v1/blobs/upload"));
        assert!(request_writes(&Method::POST, "/v1/changesets"));
        assert!(request_writes(&Method::POST, "/v1/land"));
        assert!(request_writes(&Method::POST, "/v1/submit"));
        assert!(request_writes(&Method::DELETE, "/v1/notes/1"));
        assert!(request_writes(&Method::PATCH, "/v1/anything"));
    }
}
