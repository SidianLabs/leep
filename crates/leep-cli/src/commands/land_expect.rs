//! `--expect-head ID|absent` and `--expect-parent` (ADR 0141): land only
//! if the ref's head is the one named, compared by the server in the same
//! step as the land. `leep land REV` (`land_rev.rs`) and `--squash`
//! (`squash.rs`) take them.

use clap::Args;
use leep_core::api::{error_code, ExpectedHead};
use leep_core::ChangesetId;

use crate::client::Client;
use crate::error::{CliError, Result};
use crate::fmt::{one_line, short};

/// What the ref's head must be for the land to happen.
#[derive(Args, Debug, Default, Clone)]
#[group(id = "expect", multiple = false)]
pub struct ExpectArgs {
    /// Land only if the ref's head is this changeset, given by its id (all
    /// of it or a unique prefix of 4 or more hex digits, never a name), or
    /// `absent`: only if the ref does not exist (needs --create). The
    /// server compares it in the same step as the land; on a mismatch
    /// nothing is done and the exit code is 5.
    #[arg(long, value_name = "ID|absent")]
    pub expect_head: Option<String>,
    /// Land only if the ref's head is REV's first parent, so the land is a
    /// fast-forward of exactly the tree that was checked (with --squash:
    /// the squash's own parent, the head it was built on).
    #[arg(long)]
    pub expect_parent: bool,
}

impl ExpectArgs {
    pub fn given(&self) -> bool {
        self.expect_head.is_some() || self.expect_parent
    }
}

/// `--expect-head` as the server takes it. Only digits: the full id
/// resolved must start with what was typed, so a ref whose name looks
/// like hex can never stand in for an id.
pub fn expected_head(client: &Client, text: &str, create: bool) -> Result<ExpectedHead> {
    if text == "absent" {
        if !create {
            return Err(CliError::user(
                "--expect-head absent lands only on a ref that does not exist, which needs \
                 --create; nothing was sent",
            )
            .with_hint("add --create, or name the head you expect"));
        }
        return Ok(ExpectedHead::Absent);
    }
    let typed = text.to_ascii_lowercase();
    let hex = typed.chars().all(|c| c.is_ascii_hexdigit());
    if !hex || typed.len() < 4 || typed.len() > 64 {
        return Err(CliError::user(format!(
            "--expect-head takes a changeset id (4 to 64 hex digits) or `absent`, not {:?}; \
             nothing was sent",
            one_line(text)
        ))
        .with_hint(
            "give the id of the head you checked, not a name: a name would be read again now, \
             which defeats the check",
        ));
    }
    let id = if typed.len() == 64 {
        let id: ChangesetId = typed
            .parse()
            .map_err(|_| CliError::user(format!("{typed} is not a changeset id")))?;
        // Unknown to the server is not found, not a mismatch.
        client.get_changeset(&id)?;
        id
    } else {
        client.resolve_prefix(&typed)?
    };
    if !id.to_string().starts_with(&typed) {
        return Err(CliError::user(format!(
            "{typed} resolved to {id}, which does not start with it; nothing was sent"
        )));
    }
    Ok(ExpectedHead::Head(id))
}

/// `--expect-parent`: `rev`'s first parent, or `absent` for a root.
pub fn parent_head(client: &Client, rev: ChangesetId, create: bool) -> Result<ExpectedHead> {
    let info = client.get_changeset(&rev)?;
    match info.changeset.parents.first() {
        Some(p) => Ok(ExpectedHead::Head(*p)),
        None if create => Ok(ExpectedHead::Absent),
        None => Err(CliError::user(format!(
            "{} has no parent, so --expect-parent expects the ref not to exist, which needs \
             --create; nothing was sent",
            short(rev)
        ))),
    }
}

/// How a person reads what was expected.
pub fn describe(expect: ExpectedHead, target: &str) -> String {
    match expect {
        ExpectedHead::Head(id) => format!("expecting {target} at {}", short(id)),
        ExpectedHead::Absent => format!("expecting {target} not to exist"),
    }
}

/// `expect` as `--json` prints it, the wire form.
pub fn expect_json(expect: ExpectedHead) -> Result<serde_json::Value> {
    Ok(serde_json::to_value(expect)?)
}

/// A refusal for a head that is not the one expected. A second run after
/// a land that went through (the process died before its answer) has a
/// new land id, so it is refused too: the hint says how to tell. The ref
/// log names what was landed even when the server rebased it, so the
/// landed id may differ from `landing`.
pub fn hint_head_moved(e: CliError, target: &str, landing: ChangesetId) -> CliError {
    if e.server_code() != Some(error_code::HEAD_MOVED) {
        return e;
    }
    e.with_hint(format!(
        "`leep reflog {target}` shows `landed {landing}` if an earlier land of it went \
         through, rebased or not; `leep log -n 1 {target}` shows its head now"
    ))
}

/// A check whose server did not compare the head.
pub fn not_compared(target: &str) -> CliError {
    CliError::user(format!(
        "the server answered the check without comparing the head of {target} (a leep-server \
         older than ADR 0141); nothing was landed"
    ))
    .with_hint("upgrade the server; until then it cannot check an expected head")
}

/// `--expect-*` on a land of the working copy's base: refused, as that
/// form moves and carries the working copy; `leep land REV` or `--squash`
/// takes them. With `--squash`, `--against-old-base` builds on another
/// head than the one expected, so it is refused too.
pub fn refuse_bare(expect: &ExpectArgs, squash: &super::squash::SquashArgs) -> Result<()> {
    if !expect.given() {
        return Ok(());
    }
    if !squash.squash {
        return Err(CliError::user(
            "--expect-head and --expect-parent need a revision to land (`leep land REV --ref \
             REF`) or --squash; a plain `leep land` lands this working copy's base and moves it",
        )
        .with_hint("`leep land <id> --ref REF --expect-head <head>` lands that revision and leaves this working copy alone"));
    }
    if squash.against_old_base {
        return Err(CliError::user(
            "--against-old-base builds the squash on an older head than the one expected; it \
             cannot be used with --expect-head or --expect-parent",
        ));
    }
    Ok(())
}
