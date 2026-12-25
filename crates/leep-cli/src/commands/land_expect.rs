//! `leep land REV --ref REF --expect-head ID|absent` and `--expect-parent`
//! (ADR 0141): land a revision only if the ref's head is the one named,
//! compared by the server in the same step as the land. The REV form needs
//! no working copy and never touches one; `--squash` takes the same flags
//! (see `squash.rs`).

use clap::Args;
use leep_core::api::{
    error_code, ExpectedHead, LandCheckRequest, LandRequest, LandResponse, FEATURE_LAND_CHECK,
};
use leep_core::{outln, ChangesetId};

use super::land::{self, LandArgs};
use super::{print_json, Remote};
use crate::client::{new_land_id, Client, LandReply};
use crate::error::{exit, CliError, Result};
use crate::fmt::{one_line, plural, short};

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

/// `leep land REV --ref REF --expect-*`, with or without `--check`.
pub fn run(remote: &Remote, rev: &str, args: &LandArgs, expect: &ExpectArgs) -> Result<i32> {
    let target = args.target_ref.as_deref().ok_or_else(|| {
        CliError::user("leep land REV needs --ref: the ref is never taken from a working copy")
    })?;
    if rev.starts_with('@') {
        return Err(CliError::user(
            "leep land REV names a revision on the server; `@` is a working copy's base",
        )
        .with_hint(
            "give its id (`leep log -n 1 @`), or use `leep land --squash` from the branch",
        ));
    }
    let client = remote.client;
    let id = remote.resolve(rev)?;
    let want = match &expect.expect_head {
        Some(text) => expected_head(client, text, args.create)?,
        None => parent_head(client, id, args.create)?,
    };
    // A new id each run: nothing here remembers one. Resends within the
    // run keep it, so a lost answer is not landed twice.
    let req = LandRequest {
        changeset: id,
        target_ref: target.to_string(),
        create: Some(args.create),
        land_id: Some(new_land_id()),
        expect: Some(want),
    };
    if args.check {
        return check(remote, req, want, target);
    }
    if !remote.json {
        eprintln!(
            "landing {} on {target}, {}",
            short(id),
            describe(want, target)
        );
    }
    let reply = client
        .land_reply_resending(&req)
        .map_err(|e| hint_head_moved(land::hint_policy(e, target), target, id))?;
    answer(remote, &reply, id, want, target)
}

fn answer(
    remote: &Remote,
    reply: &LandReply,
    id: ChangesetId,
    want: ExpectedHead,
    target: &str,
) -> Result<i32> {
    if remote.json {
        let mut v = land::land_json(&reply.answer, target)?;
        v["expect"] = expect_json(want)?;
        if let Some(moved) = reply.moved {
            v["moved"] = moved.into();
        }
        if let Some(raw) = &reply.raw_skipped {
            v["skipped"] = raw.clone();
        }
        print_json(&v)?;
        return Ok(match reply.answer {
            LandResponse::Conflicts { .. } => exit::CONFLICT,
            LandResponse::Landed { .. } => exit::OK,
        });
    }
    match &reply.answer {
        LandResponse::Landed {
            landed, attempts, ..
        } => {
            let was = match want {
                ExpectedHead::Head(h) => format!("head was {}", short(h)),
                ExpectedHead::Absent => "created".to_string(),
            };
            outln!(
                "Landed {landed} on {target} ({attempts} attempt{}; {was})",
                if *attempts == 1 { "" } else { "s" }
            );
            if reply.moved == Some(false) {
                eprintln!("{target} did not move: it already had {}", short(id));
            } else if *landed != id {
                eprintln!("rebased from {} onto the head you expected", short(id));
            }
            Ok(exit::OK)
        }
        LandResponse::Conflicts {
            onto, conflicts, ..
        } => {
            let paths: Vec<String> = conflicts
                .iter()
                .map(|c| one_line(c.path.as_str()))
                .collect();
            outln!(
                "{} conflicts with {target} (at {}) in {}: {}; nothing landed, nothing written",
                short(id),
                short(*onto),
                plural(paths.len(), "file"),
                paths.join(", ")
            );
            Ok(exit::CONFLICT)
        }
    }
}

/// `--check`: the server's answer for the same land, nothing landed. A
/// server that did not say it compared the head ignored it.
fn check(remote: &Remote, req: LandRequest, want: ExpectedHead, target: &str) -> Result<i32> {
    let client = remote.client;
    if !client
        .server_features()?
        .iter()
        .any(|f| f == FEATURE_LAND_CHECK)
    {
        return Err(CliError::user(
            "this server cannot check a land without landing it; nothing was sent",
        ));
    }
    let id = req.changeset;
    if !remote.json {
        eprintln!(
            "checking a land of {} on {target}, {}",
            short(id),
            describe(want, target)
        );
    }
    let reply = client
        .land_check(&LandCheckRequest {
            land: req,
            squash: None,
        })
        .map_err(|e| {
            hint_head_moved(land::hint_policy(e, target), target, id)
                .map_message(|m| format!("would be refused: {m}"))
        })?;
    if reply.expect_checked != Some(true) {
        return Err(not_compared(target));
    }
    if remote.json {
        let mut v = land::land_json(&reply.answer, target)?;
        v["check"] = true.into();
        v["expect"] = expect_json(want)?;
        v["expect_checked"] = true.into();
        print_json(&v)?;
    } else {
        match &reply.answer {
            LandResponse::Landed { .. } if reply.moved == Some(false) => {
                outln!("would land nothing new: {target} would not move; nothing landed")
            }
            LandResponse::Landed { .. } => outln!(
                "would land {} on {target} at the head you expect; nothing landed",
                short(id)
            ),
            LandResponse::Conflicts {
                onto, conflicts, ..
            } => outln!(
                "would conflict with {target} (at {}) in {}; nothing landed",
                short(*onto),
                plural(conflicts.len(), "file")
            ),
        }
    }
    Ok(match reply.answer {
        LandResponse::Conflicts { .. } => exit::CONFLICT,
        LandResponse::Landed { .. } => exit::OK,
    })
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
