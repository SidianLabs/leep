//! `leep land REV --ref REF`: land a revision the server has, with no
//! working copy, leaving any working copy alone (ADR 0141, "The CLI").
//! With `--expect-head` or `--expect-parent` it goes to
//! `POST /v1/land/expect`, which compares the head in the same step;
//! without them to `POST /v1/land`, as any land.
//!
//! What lands with REV, its first-parent chain down to where it joins the
//! ref's history, is said before anything is sent: a land of a revision
//! takes every changeset below it that the ref lacks, which may be someone
//! else's unreviewed work.

use std::collections::HashMap;

use leep_core::api::{
    ExpectedHead, LandCheckRequest, LandId, LandRequest, LandResponse, LogSummaryEntry,
    FEATURE_LAND_CHECK,
};
use leep_core::{outln, ChangesetId};

use super::land::{self, LandArgs};
use super::land_expect::{
    describe, expect_json, expected_head, hint_head_moved, not_compared, parent_head, ExpectArgs,
};
use super::{print_json, Remote};
use crate::client::{new_land_id, Client, LandReply, LogQuery};
use crate::error::{exit, CliError, Result};
use crate::fmt::{one_line, plural, short};

/// The most changesets the stack line names; the rest are counted.
const NAMED: usize = 20;

/// The log page the stack is read from: a small read (`client.rs`). The
/// server lands at most 1024 at once (`MAX_LAND_STACK`), so a longer
/// chain is refused there anyway.
const PAGE: u32 = 1000;

/// `leep land REV --ref REF [--expect-*] [--check] [--land-id ID]`.
pub fn run(
    remote: &Remote,
    rev: &str,
    args: &LandArgs,
    expect: &ExpectArgs,
    land_id: Option<&str>,
) -> Result<i32> {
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
    // Before any request: a wrong id is the caller's to fix.
    let given = land_id.map(parse_land_id).transpose()?;
    // An id kept from an earlier run may have landed even when this run's
    // error says nothing was sent.
    let kept = given.is_some();
    let client = remote.client;
    let id = remote.resolve(rev)?;
    let want = match (&expect.expect_head, expect.expect_parent) {
        (Some(text), _) => Some(expected_head(client, text, args.create)?),
        (None, true) => Some(parent_head(client, id, args.create)?),
        (None, false) => None,
    };
    let stack = stack_of(client, id, target, args.create)?;
    // A name is said beside the id it was read as.
    let named = if id.to_string().starts_with(&rev.to_ascii_lowercase()) {
        String::new()
    } else {
        format!(" ({})", one_line(rev))
    };
    // A new id each run unless one is given: nothing here remembers one.
    // Resends within the run keep it, so a lost answer is not landed twice.
    let land_id = given.unwrap_or_else(new_land_id);
    let req = LandRequest {
        changeset: id,
        target_ref: target.to_string(),
        create: Some(args.create),
        land_id: Some(land_id.clone()),
        expect: want,
    };
    let lead = match want {
        Some(w) => format!("{}{named} on {target}, {}", short(id), describe(w, target)),
        None => format!("{}{named} on {target}", short(id)),
    };
    if args.check {
        if !remote.json {
            eprintln!("checking a land of {lead}");
        }
        stack.say(target);
        return check(remote, req, want, target, &stack);
    }
    if !remote.json {
        eprintln!("landing {lead}");
    }
    stack.say(target);
    let reply = client.land_reply_resending(&req).map_err(|e| {
        let e = hint_head_moved(land::hint_policy(e, target), target, id);
        let e = match land::missing_ref(&e) {
            true => e.with_hint(format!(
                "`--create` creates {target}; `leep refs` lists the refs there are"
            )),
            false => e,
        };
        let e = merge_refused(e, &stack, target);
        match land::outcome_unknown(&e, kept) {
            true => unknown_outcome(e, &land_id, id, target),
            false => e,
        }
    })?;
    answer(remote, &reply, id, want, target, &land_id, &stack)
}

/// A land refused as invalid whose listed stack holds a merge, on a head
/// that moved past where the revision forked: the server replays a stack
/// onto a moved head only without merges, so the way on is a new merge of
/// the target into the branch, made where the branch is worked on. On a
/// head that did not move, a refusal has another reason, and nothing is
/// added.
fn merge_refused(e: CliError, stack: &Stack, target: &str) -> CliError {
    let merge = stack.members.iter().find(|m| m.parents.len() > 1);
    let (Some(m), Some(400), true) = (merge, e.http_status(), stack.moved) else {
        return e;
    };
    let way = format!(
        "{} in the list above is a merge, and {target} has moved past what it merged: in a \
         working copy of the branch, `leep merge {target}`, land that on the branch's ref, \
         and land its new tip",
        short(m.id)
    );
    let hint = match e.hint() {
        Some(h) => format!("{h}. {way}"),
        None => way,
    };
    e.with_hint(hint)
}

/// `--land-id` as the server takes it: 32 to 64 lowercase hex digits.
fn parse_land_id(text: &str) -> Result<LandId> {
    text.parse::<LandId>().map_err(|_| {
        CliError::user(format!(
            "--land-id takes 32 to 64 lowercase hex digits (16 to 32 bytes), not {:?}; nothing \
             was sent",
            one_line(text)
        ))
        .with_hint(
            "make one per job, for example `openssl rand -hex 16`, and give the same one to \
             every retry of that job's land",
        )
    })
}

/// A land whose answer never came: it may have landed. Sending it again
/// under the same id gets its answer from the server's record, and lands
/// it once if it had not.
fn unknown_outcome(e: CliError, land_id: &LandId, id: ChangesetId, target: &str) -> CliError {
    let again = format!(
        "run the same command with `--land-id {land_id}` to get its answer: the server answers \
         from its record if it landed, and lands it once if not; that id is for {} on {target} \
         only",
        short(id)
    );
    let hint = match e.hint() {
        Some(h) => format!("{again}. {h}"),
        None => again,
    };
    e.with_hint(hint).with_land_id(land_id)
}

/// The changesets of a revision's first-parent chain that are not in the
/// target's history, newest first, down to where the chain joins it. The
/// server (`land_stack.rs`) stops sooner at one the target already has as
/// a copy (landed rebased) and lands only those above it; finding that
/// would cost a request per changeset, so the list says it instead.
struct Stack {
    members: Vec<LogSummaryEntry>,
    /// The chain went on past the log page: there are more than `members`.
    more: bool,
    /// The target's head is past where the revision forked from it, so a
    /// merge in the list merged an older head.
    moved: bool,
}

impl Stack {
    /// The lines on stderr, before anything is sent, when more than the
    /// revision itself lands.
    fn say(&self, target: &str) {
        if self.members.len() < 2 && !self.more {
            return;
        }
        let n = self.members.len();
        let count = match self.more {
            true => format!("more than {n} changesets"),
            false => format!("{n} changesets"),
        };
        eprintln!(
            "{count} are not in {target}'s history; this lands them, newest first, except \
             one {target} already has as a copy and those below it:"
        );
        for e in self.members.iter().take(NAMED) {
            eprintln!(
                "  {} {}: {}",
                short(e.id),
                one_line(&e.author),
                one_line(&e.message_first_line)
            );
        }
        let rest = n.saturating_sub(NAMED);
        match (rest, self.more) {
            (0, false) => {}
            (r, false) => eprintln!("  and {r} more"),
            (r, true) => eprintln!("  and more than {r} others"),
        }
    }

    fn ids(&self) -> Vec<String> {
        self.members.iter().map(|e| e.id.to_string()).collect()
    }
}

/// Read what a land of `id` on `target` takes. Any read that fails stops
/// the command: a stack nobody was told about is never landed.
fn stack_of(client: &Client, id: ChangesetId, target: &str, create: bool) -> Result<Stack> {
    let unread = |e: CliError| {
        e.map_message(|m| {
            format!(
                "could not read what a land of {} on {target} takes ({m}); nothing was sent",
                short(id)
            )
        })
    };
    let head = client.get_ref(target).map_err(unread)?.target;
    let q = LogQuery {
        limit: Some(PAGE),
        ..LogQuery::default()
    };
    let page = client.log_summary(&id, &q).map_err(unread)?;
    let by_id: HashMap<ChangesetId, &LogSummaryEntry> =
        page.entries.iter().map(|e| (e.id, e)).collect();
    let mut chain: Vec<LogSummaryEntry> = Vec::new();
    let mut cur = by_id.get(&id).copied();
    let mut more = false;
    while let Some(e) = cur {
        chain.push(e.clone());
        cur = match e.parents.first() {
            Some(p) => {
                let next = by_id.get(p).copied();
                more = next.is_none();
                next
            }
            None => None,
        };
    }
    if chain.first().map(|e| e.id) != Some(id) {
        return Err(unread(CliError::server(format!(
            "the log of {} does not start with it",
            short(id)
        ))));
    }
    let Some(head) = head else {
        if !create {
            return Err(CliError::not_found(format!(
                "ref {target:?} does not exist; nothing was sent"
            ))
            .with_hint(format!(
                "`--create` creates {target}; `leep refs` lists the refs there are"
            )));
        }
        // A new ref takes the whole chain.
        return Ok(Stack {
            members: chain,
            more,
            moved: false,
        });
    };
    let in_head = |c: ChangesetId| -> Result<bool> {
        Ok(client.merge_base(&c, &head).map_err(unread)?.base == Some(c))
    };
    let Some(fork) = client.merge_base(&id, &head).map_err(unread)?.base else {
        return Err(CliError::user(format!(
            "{} shares no history with {target}: landing it would replay all of its history \
             onto {target}; nothing was sent",
            short(id)
        ))
        .with_hint(format!(
            "check the revision and the ref; a history of its own goes on a new ref: `leep land \
             {} --ref NEW --create`",
            short(id)
        )));
    };
    // Where the chain joins the head's history: at the fork when the chain
    // holds it (a branch that never merged the target), else the first
    // member the head holds, found by halving, since a member's ancestors
    // are held whenever it is.
    let joins = match chain.iter().position(|e| e.id == fork) {
        Some(k) => k,
        None => {
            let (mut lo, mut hi) = (0, chain.len());
            while lo < hi {
                let mid = (lo + hi) / 2;
                if in_head(chain[mid].id)? {
                    hi = mid;
                } else {
                    lo = mid + 1;
                }
            }
            lo
        }
    };
    let more = more && joins == chain.len();
    chain.truncate(joins);
    Ok(Stack {
        members: chain,
        more,
        moved: fork != head,
    })
}

fn answer(
    remote: &Remote,
    reply: &LandReply,
    id: ChangesetId,
    want: Option<ExpectedHead>,
    target: &str,
    land_id: &LandId,
    stack: &Stack,
) -> Result<i32> {
    if remote.json {
        let mut v = land::land_json(&reply.answer, target)?;
        if let Some(w) = want {
            v["expect"] = expect_json(w)?;
        }
        if let Some(moved) = reply.moved {
            v["moved"] = moved.into();
        }
        if let Some(raw) = &reply.raw_skipped {
            v["skipped"] = raw.clone();
        }
        v["land_id"] = land_id.to_string().into();
        v["stack"] = stack.ids().into();
        if stack.more {
            v["stack_more"] = true.into();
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
                Some(ExpectedHead::Head(h)) => format!("; head was {}", short(h)),
                Some(ExpectedHead::Absent) => "; created".to_string(),
                None => String::new(),
            };
            outln!(
                "Landed {landed} on {target} ({attempts} attempt{}{was})",
                if *attempts == 1 { "" } else { "s" }
            );
            if reply.moved == Some(false) {
                match want {
                    Some(_) => eprintln!("{target} did not move: it already had {}", short(id)),
                    None => eprintln!("{target} already holds {}; it did not move", short(id)),
                }
            } else if *landed != id {
                match want {
                    Some(_) => eprintln!("rebased from {} onto the head you expected", short(id)),
                    None => eprintln!("rebased from {} onto the head of {target}", short(id)),
                }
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
            eprintln!(
                "hint: resolve it in a working copy: `leep checkout {}`, `leep merge {target}`, \
                 commit, then land that",
                short(id)
            );
            Ok(exit::CONFLICT)
        }
    }
}

/// `--check`: the server's answer for the same land, nothing landed. With
/// `--expect-*`, a server that did not say it compared the head ignored it.
fn check(
    remote: &Remote,
    req: LandRequest,
    want: Option<ExpectedHead>,
    target: &str,
    stack: &Stack,
) -> Result<i32> {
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
    let reply = client
        .land_check(&LandCheckRequest {
            land: req,
            squash: None,
        })
        .map_err(|e| {
            hint_head_moved(land::hint_policy(e, target), target, id)
                .map_message(|m| format!("would be refused: {m}"))
        })?;
    if want.is_some() && reply.expect_checked != Some(true) {
        return Err(not_compared(target));
    }
    if remote.json {
        let mut v = land::land_json(&reply.answer, target)?;
        v["check"] = true.into();
        if let Some(w) = want {
            v["expect"] = expect_json(w)?;
            v["expect_checked"] = true.into();
        }
        v["stack"] = stack.ids().into();
        if stack.more {
            v["stack_more"] = true.into();
        }
        print_json(&v)?;
    } else {
        let at = match want {
            Some(_) => " at the head you expect",
            None => "",
        };
        match &reply.answer {
            LandResponse::Landed { .. } if reply.moved == Some(false) => {
                outln!("would land nothing new: {target} would not move; nothing landed")
            }
            LandResponse::Landed { .. } => {
                outln!("would land {} on {target}{at}; nothing landed", short(id))
            }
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
