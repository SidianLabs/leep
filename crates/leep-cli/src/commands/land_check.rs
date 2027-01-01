//! `leep land --check` and `leep land --squash --check`: what the land would
//! answer now, from the server (`POST /v1/land/check`, ADR 0060 section 3).
//! Nothing lands, nothing is stored and no ref moves. No land id is made
//! and no state is saved; `.leep/notices.json` may change, as with every
//! command that polls notices.

use leep_core::api::{
    LandCheckRequest, LandCheckSquash, LandRequest, LandResponse, FEATURE_LAND_CHECK,
    FEATURE_LAND_CHECK_CONFLICTS_FIRST,
};
use leep_core::signature::NOT_SIGNED_MARKER;
use leep_core::{outln, Changeset, ChangesetId};

use super::land::{self, LandArgs};
use super::{print_answer, Ctx};
use crate::client::LandReply;
use crate::error::{exit, CliError, Result};
use crate::fmt::{one_line, plural, short};
use crate::status::status;

/// What a check found: the three outcomes `--json` names in `would`.
fn would(reply: &LandReply) -> &'static str {
    match reply.answer {
        LandResponse::Landed { .. } if reply.moved == Some(false) => "nothing",
        LandResponse::Landed { .. } => "land",
        LandResponse::Conflicts { .. } => "conflict",
    }
}

/// A conflict exits 5, as the land would; anything else that answered is 0.
fn exit_code(reply: &LandReply) -> i32 {
    match reply.answer {
        LandResponse::Conflicts { .. } => exit::CONFLICT,
        LandResponse::Landed { .. } => exit::OK,
    }
}

/// Refuse before anything is sent when the server cannot check: sending the
/// land instead would land it. Whether it also answers conflicts before a
/// refusal for review (ADR 0060, amendment of 2026-12-27).
pub(super) fn require_check(ctx: &Ctx) -> Result<bool> {
    let features = ctx.client.needed_features()?;
    if features.iter().any(|f| f == FEATURE_LAND_CHECK) {
        return Ok(features
            .iter()
            .any(|f| f == FEATURE_LAND_CHECK_CONFLICTS_FIRST));
    }
    Err(
        CliError::user("this server cannot check a land without landing it; nothing was sent")
            .with_hint(
                "a newer leep-server checks lands; without --check, the land is carried out",
            ),
    )
}

/// The land's answer as `--json` prints it, with `check` and `would`.
pub(super) fn check_json(reply: &LandReply, target: &str) -> Result<serde_json::Value> {
    let mut v = land::land_json(&reply.answer, target)?;
    v["check"] = true.into();
    v["would"] = would(reply).into();
    if let Some(moved) = reply.moved {
        v["moved"] = moved.into();
    }
    if let Some(raw) = &reply.raw_skipped {
        v["skipped"] = raw.clone();
    }
    if let LandResponse::Conflicts { conflicts, .. } = &reply.answer {
        if conflicts.is_empty() {
            v["whole_stack"] = true.into();
        }
    }
    if let Some(r) = &reply.refused {
        v["refused"] = serde_json::to_value(r)?;
    }
    Ok(v)
}

/// The refusal for review a conflicts answer stands in front of, as the
/// land would say it: the first that holds the land back, not all.
fn refused_line(reply: &LandReply) -> Option<String> {
    let r = reply.refused.as_ref()?;
    Some(format!(
        "the land would also be refused: {} (the first thing that holds it back; more may \
         follow); fix the conflicts first, then ask for review of what you land",
        one_line(&r.error)
    ))
}

/// The lines for the members the land would leave out, in the land's words.
/// Read against `head`, the target as the check found it: the copy the
/// answer names is not stored.
fn skipped_lines(ctx: &Ctx, reply: &LandReply, head: ChangesetId, target: &str) -> Vec<String> {
    let Some(list) = reply.skipped.as_ref().filter(|l| !l.is_empty()) else {
        return Vec::new();
    };
    crate::skipped_land::named(ctx, head, list)
        .iter()
        .map(|n| {
            let line = n.line(target);
            match line.strip_prefix("Skipped ") {
                Some(rest) => format!("Would skip {rest}"),
                None => line,
            }
        })
        .collect()
}

/// The unstored squash a check sent, for the words of its refusals.
pub(super) struct Unstored<'a> {
    pub id: ChangesetId,
    pub branch: &'a str,
    pub signing: bool,
}

/// A refusal of the check is the land's refusal: the land's guidance, said
/// as what would happen. Anything else (the server or the network failed)
/// is passed on as it is: then nothing was checked.
pub(super) fn refused(
    ctx: &Ctx,
    e: CliError,
    target: &str,
    unstored: Option<&Unstored>,
) -> CliError {
    if !e.http_status().is_some_and(|s| (400..500).contains(&s)) {
        return e;
    }
    if let Some(u) = unstored {
        if land::needs_review(&e) {
            return unstored_needs_review(e, u, target);
        }
        if super::squash_plan::claim_refused(&e) {
            return e
                .map_message(|m| {
                    format!(
                        "this check cannot tell what the land would answer: the server would \
                         not record what the squash holds ({m}); the land would store the \
                         squash without that record and go on"
                    )
                })
                .with_hint("without --check, the land stores the squash unclaimed and lands it");
        }
        if u.signing && e.is_server(leep_core::api::error_code::NOT_SIGNED, NOT_SIGNED_MARKER) {
            return e
                .map_message(|m| {
                    format!(
                        "this check cannot tell whether the land would be refused: {m}\nthe \
                         land would sign the squash first (--sign), and a check sends no \
                         signature"
                    )
                })
                .with_hint("without --check, the land signs the squash, then lands it");
        }
    }
    let e = land::review_guidance(ctx, land::hint_policy(e, target), target);
    let guidance = e.guidance().map(|g| format!("would be refused: {g}"));
    let e = e.map_message(|m| format!("would be refused: {m}"));
    match guidance {
        Some(g) => e.with_guidance(g),
        None => e,
    }
}

/// A squash that is not stored has no review, and nobody could have given
/// it one: the land stores it, then the policy asks for its review. Say so,
/// so the refusal does not read as a review of the branch that is missing.
fn unstored_needs_review(e: CliError, u: &Unstored, target: &str) -> CliError {
    let text = format!(
        "would be refused: {id} needs review before it can land on {target}. {id} is the \
         squash of {branch} this land would make; it is not stored yet, so no review of it can \
         exist. The land would store it first, then wait for its review",
        id = short(u.id),
        branch = one_line(u.branch),
    );
    e.map_message(|_| text.clone())
        .with_guidance(text)
        .with_hint(
            "without --check, the land stores the squash, is refused the same way, and prints \
             the commands that ask for its review",
        )
}

/// `leep land --check`: the land's own checks here, then the server's answer
/// for the working copy's base.
pub fn plain(ctx: &mut Ctx, args: &LandArgs) -> Result<i32> {
    let target_ref = args
        .target_ref
        .clone()
        .unwrap_or_else(|| ctx.wc.config.target_ref.clone());
    // The land's refusals. Naming the ref would also clear these marks; a
    // check leaves them for the land.
    if args.target_ref.is_none() {
        if let Some(wanted) = &ctx.wc.state.failed_switch {
            return Err(land::refuse_after_failed_switch(wanted, &target_ref));
        }
        if let Some(branch) = &ctx.wc.state.squashed_from {
            return Err(land::refuse_after_squash(branch, &target_ref));
        }
    }
    ctx.refuse_in_progress()?;
    let base = ctx.wc.state.base.ok_or_else(|| {
        CliError::user("nothing to land: this working copy has no commits yet")
            .with_hint("record your changes first: `leep commit -m \"what and why\"`")
    })?;
    let st = status(&ctx.wc)?;
    st.refuse_conflicts()?;
    let dirty = !st.is_clean();
    if dirty {
        land::refuse_if_only_uncommitted(ctx, base, &target_ref)?;
    }
    let first = require_check(ctx)?;
    if !ctx.json {
        eprintln!("checking a land of {} on {target_ref}", short(base));
        if dirty {
            eprintln!("{}", land::not_landing_line(&st));
        }
    }
    // The id of a land that got no answer, so the check answers as resending
    // it would; never a new one, which would be saved.
    let land_id = ctx
        .wc
        .state
        .pending_land
        .as_ref()
        .filter(|p| p.changeset == base && p.target_ref == target_ref)
        .map(|p| p.land_id.clone());
    let ctx: &Ctx = ctx;
    let head = ctx.client.get_ref(&target_ref)?.target;
    let check = |create: bool| {
        ctx.client.land_check(&LandCheckRequest {
            land: LandRequest {
                changeset: base,
                target_ref: target_ref.clone(),
                create: Some(create),
                land_id: land_id.clone(),
            },
            squash: None,
            conflicts_first: first,
        })
    };
    let (reply, created) = land::land_creating_with(ctx, &target_ref, args.create, check)
        .map_err(|e| refused(ctx, e.error(), &target_ref, None))?;
    if ctx.json {
        let mut v = check_json(&reply, &target_ref)?;
        if created {
            v["would_create"] = true.into();
        }
        if dirty {
            v["uncommitted"] = land::uncommitted_json(&st, None);
        }
        print_answer(&v, exit_code(&reply), &ctx.wc)?;
        return Ok(exit_code(&reply));
    }
    if created {
        outln!("would create {target_ref}");
    }
    match &reply.answer {
        LandResponse::Landed {
            landed, rebased, ..
        } => {
            let mut lines = Vec::new();
            if reply.moved == Some(false) {
                lines.push(format!(
                    "would land nothing new: {target_ref} would not move; nothing landed"
                ));
            } else if *rebased && *landed != base {
                lines.push(format!(
                    "would land {} on {target_ref}, rebased onto {}, the head now; nothing landed",
                    short(base),
                    head.map_or_else(|| "its head".to_string(), short)
                ));
            } else {
                lines.push(format!(
                    "would land {} on {target_ref}; nothing landed",
                    short(base)
                ));
            }
            lines.extend(skipped_lines(
                ctx,
                &reply,
                head.unwrap_or(*landed),
                &target_ref,
            ));
            for line in lines {
                outln!("{line}");
            }
        }
        LandResponse::Conflicts {
            onto, conflicts, ..
        } => {
            outln!("{}", conflict_text(*onto, conflicts, &target_ref));
            if let Some(line) = refused_line(&reply) {
                outln!("{line}");
            }
        }
    }
    Ok(exit_code(&reply))
}

/// A check's conflict answer for a plain land: what the land would do next,
/// and that this run wrote nothing.
fn conflict_text(
    onto: ChangesetId,
    conflicts: &[leep_core::api::Conflict],
    target: &str,
) -> String {
    if conflicts.is_empty() {
        return format!(
            "would not land your stack one changeset at a time on {target} (now {}): one of \
             them clashes with it on its own, though together they merge cleanly; nothing \
             landed, nothing written\n`leep land` would put the stack's combined change in this \
             working copy, to commit and land as one changeset",
            short(onto)
        );
    }
    let paths: Vec<String> = conflicts
        .iter()
        .map(|c| one_line(c.path.as_str()))
        .collect();
    format!(
        "would conflict with {target} (now {}) in {}: {}; nothing landed, no markers \
         written\n`leep land` would write the markers in this working copy for you to resolve",
        short(onto),
        plural(paths.len(), "file"),
        paths.join(", ")
    )
}

/// The squash check's request: the stored squash by id, or the unstored one
/// in the body.
pub(super) fn squash_request(
    id: ChangesetId,
    target: &str,
    land_id: Option<leep_core::api::LandId>,
    unstored: Option<(Changeset, ChangesetId)>,
    conflicts_first: bool,
) -> LandCheckRequest {
    LandCheckRequest {
        land: LandRequest {
            changeset: id,
            target_ref: target.to_string(),
            create: Some(false),
            land_id,
        },
        squash: unstored.map(|(changeset, tip)| LandCheckSquash { changeset, tip }),
        conflicts_first,
    }
}

/// The squash check's answer as text. `onto` is the target's head as the
/// check found it, `merges` the clean merges the land would put on the
/// branch first (said before this, by the caller).
pub(super) fn squash_text(
    ctx: &Ctx,
    reply: &LandReply,
    branch: &str,
    target: &str,
    id: ChangesetId,
    tip: ChangesetId,
    head: ChangesetId,
) {
    match &reply.answer {
        LandResponse::Landed {
            landed, rebased, ..
        } => {
            if reply.moved == Some(false) {
                outln!("would land nothing new: {target} would not move; nothing landed");
            } else {
                outln!(
                    "would land {branch} on {target} as one changeset ({}); nothing landed",
                    short(id)
                );
                if *rebased && *landed != id {
                    outln!(
                        "{target} has moved to {}, so the server would rebase the squash onto \
                         it: its files would not be those of {} that your checks ran on; \
                         `--exact` refuses instead",
                        short(head),
                        short(tip)
                    );
                }
            }
            for line in skipped_lines(ctx, reply, head, target) {
                outln!("{line}");
            }
        }
        LandResponse::Conflicts {
            onto, conflicts, ..
        } => {
            let paths: Vec<String> = conflicts
                .iter()
                .map(|c| one_line(c.path.as_str()))
                .collect();
            // A squash is one changeset, so the server names its paths; a
            // list without any is said plainly all the same.
            let place = match paths.is_empty() {
                true => String::new(),
                false => format!(" in {}", paths.join(", ")),
            };
            outln!(
                "would conflict: {branch} conflicts with what landed on {target} (now \
                 {}){place}; nothing landed\n`leep merge {target}`, `leep land --ref \
                 {branch}`, run the checks again, then squash",
                short(*onto),
            );
            if let Some(line) = refused_line(reply) {
                outln!("{line}");
            }
        }
    }
}

pub(super) fn squash_exit(reply: &LandReply) -> i32 {
    exit_code(reply)
}
