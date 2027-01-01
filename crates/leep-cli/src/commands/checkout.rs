//! `leep checkout` and `leep sync`.

use clap::Args;

use super::{print_answer, print_json, Ctx};
use crate::error::{exit, naming_discarded, CliError, Result};
use crate::fmt::{one_line, plural, short};
use crate::materialize::{materialize, materialize_from};
use crate::overlay::{self, rebase_stack};
use crate::snapshot;
use crate::state::{normalize_prefix, ConflictSides};
use crate::status::status;
use leep_core::outln;

#[derive(Args, Debug)]
pub struct CheckoutArgs {
    /// Ref or tag name, changeset id (full, or 4+ leading hex digits), or `@`.
    pub rev: String,
    /// Replace the sparse prefixes with these (repeatable). The whole set
    /// must be given; see --add-prefix to widen. Stops following a profile.
    #[arg(long = "prefix", conflicts_with_all = ["add_prefixes", "profile", "full"])]
    pub prefixes: Vec<String>,
    /// Add sparse prefixes to the current set (repeatable); kept beside a
    /// profile's paths.
    #[arg(long = "add-prefix", value_name = "PREFIX")]
    pub add_prefixes: Vec<String>,
    /// Hold and follow profile NAME of `.leepprofiles` as REV has it,
    /// keeping the paths added beside the profile followed until now.
    #[arg(long, value_name = "NAME", conflicts_with = "full")]
    pub profile: Option<String>,
    /// Hold the whole repository: no prefixes, no profile.
    #[arg(long, conflicts_with = "add_prefixes")]
    pub full: bool,
    /// Discard local changes and overwrite untracked files.
    #[arg(long)]
    pub force: bool,
}

pub fn checkout(ctx: &mut Ctx, args: &CheckoutArgs) -> Result<i32> {
    // Forced too: `leep restack --abort` is the way out of a restack.
    ctx.refuse_restacking()?;
    let id = ctx.remote().resolve(&args.rev)?;
    // Rerunning an interrupted checkout finishes it; `materialize` checks
    // that every difference on disk is part of that move.
    if !args.force && ctx.wc.state.materializing != Some(id) {
        ctx.require_clean_or(Some("`leep checkout --force REV` drops them for good"))?;
    }
    // New prefixes are saved only once the checkout is under way: one
    // refused before its first write keeps the old ones, on disk and here.
    let before = sparse_of(ctx);
    // Said only once the checkout goes on.
    let mut warning = None;
    if let Some(name) = &args.profile {
        // The paths kept beside a profile stay beside the new one.
        let mut extra = ctx.wc.config.extra.clone();
        for p in &args.add_prefixes {
            let p = normalize_prefix(p)?;
            if !extra.contains(&p) {
                extra.push(p);
            }
        }
        ctx.wc.config.prefixes = crate::profiles::prefixes_at(&ctx.client, &id, name, &extra)?;
        ctx.wc.config.profile = Some(name.clone());
        ctx.wc.config.extra = extra;
    } else if args.full {
        ctx.wc.config.prefixes.clear();
        ctx.wc.config.profile = None;
        ctx.wc.config.extra.clear();
    } else if !args.prefixes.is_empty() {
        ctx.wc.config.prefixes = args
            .prefixes
            .iter()
            .map(|p| normalize_prefix(p))
            .collect::<Result<_>>()?;
        ctx.wc.config.profile = None;
        ctx.wc.config.extra.clear();
    } else if !args.add_prefixes.is_empty() {
        // A working copy with no prefixes holds everything already; adding
        // one would narrow it, so there is nothing to widen.
        if ctx.wc.config.prefixes.is_empty() {
            return Err(CliError::user(
                "this working copy is not sparse: it already holds the whole repository",
            ));
        }
        let following = ctx.wc.config.profile.clone();
        for p in &args.add_prefixes {
            let p = normalize_prefix(p)?;
            if following.is_some() && !ctx.wc.config.extra.contains(&p) {
                ctx.wc.config.extra.push(p.clone());
            }
            if !ctx.wc.config.prefixes.contains(&p) {
                ctx.wc.config.prefixes.push(p);
            }
        }
        // The profile as `id` has it, with the paths beside it; when it is
        // wrong there, the list as it was with the new paths.
        if let Some(name) = following {
            let extra = ctx.wc.config.extra.clone();
            match crate::profiles::prefixes_at(&ctx.client, &id, &name, &extra) {
                Ok(paths) => ctx.wc.config.prefixes = paths,
                Err(e) if e.kind() == crate::error::ErrorKind::User => {
                    let kept = ctx.wc.config.prefixes.len();
                    warning = Some(crate::profiles::not_followed(&name, &id, &e, kept));
                }
                Err(e) => {
                    (
                        ctx.wc.config.prefixes,
                        ctx.wc.config.profile,
                        ctx.wc.config.extra,
                    ) = before;
                    return Err(e);
                }
            }
        }
    }
    let left = ctx.wc.state.base;
    // A list changed here is the user's own; otherwise a profile copy
    // follows its profile to `id`, as any move does.
    let mine = (sparse_of(ctx) != before).then(|| before.0.clone());
    let target = ctx.wc.config.target_ref.clone();
    let leaving = super::branch::leaving(ctx, left, id, &target);
    crate::materialize::run_for("checkout", None);
    let done = materialize_from(ctx, id, args.force.then_some("checkout --force"), mine)
        .map_err(|e| crate::materialize::in_the_way_or_force(e, "leep checkout --force REV"));
    let leaving = match done {
        Ok(_) => leaving,
        Err(_) => {
            super::branch::unrecord_leaving(ctx, leaving);
            None
        }
    };
    if let Some(w) = warning {
        if done.is_ok() || ctx.wc.state.materializing == Some(id) {
            eprintln!("{w}");
        }
    }
    let mut config = Ok(());
    if sparse_of(ctx) != before {
        // Stopped part way, the files of the new prefixes may be on disk
        // and recorded: the run that finishes it needs them.
        if done.is_ok() || ctx.wc.state.materializing == Some(id) {
            config = ctx.wc.save_config();
        } else {
            (
                ctx.wc.config.prefixes,
                ctx.wc.config.profile,
                ctx.wc.config.extra,
            ) = before;
        }
    }
    // The run's own error first: it names what was thrown away.
    let stats = done?;
    naming_discarded(config, &stats.discarded)?;
    report(ctx, "Checked out", id, &stats, None)?;
    let settled = super::branch::settle_leaving(ctx, leaving, &target, &target);
    let note = settled.note;
    let earlier = super::branch::settle_earlier(ctx, id, &target, settled.answered);
    crate::materialize::test_hook::abort_at(crate::materialize::BEFORE_NOTES);
    if !ctx.json {
        for note in note.iter().chain(&earlier) {
            eprintln!("{note}");
        }
    }
    super::branch::save_settled(ctx);
    Ok(0)
}

/// What a copy holds: its prefixes, profile and the paths beside it.
fn sparse_of(ctx: &Ctx) -> (Vec<String>, Option<String>, Vec<String>) {
    let c = &ctx.wc.config;
    (c.prefixes.clone(), c.profile.clone(), c.extra.clone())
}

#[derive(Args, Debug, Default)]
pub struct SyncArgs {
    /// Refuse a working copy with uncommitted changes instead of carrying
    /// them over, and do not move local commits: a base that is not on the
    /// target is refused.
    #[arg(long)]
    pub no_rebase: bool,
    /// With --no-rebase, sync even when local commits are not on the target,
    /// leaving them behind (their id is printed on stderr).
    #[arg(long, requires = "no_rebase")]
    pub discard: bool,
    /// After a sync or land was cut off while it carried uncommitted
    /// changes: put back the base and those changes instead of finishing.
    #[arg(long, conflicts_with_all = ["no_rebase", "discard"])]
    pub abort: bool,
}

/// Move to the current head of the target ref, carrying uncommitted changes
/// and unlanded local commits along (see ADR 0017).
pub fn sync(ctx: &mut Ctx, args: &SyncArgs) -> Result<i32> {
    // A sync or land cut off part way: finished (or with --abort undone)
    // first, so the rest goes on from a known state.
    if args.abort {
        return abort_cut_off(ctx);
    }
    if let Some(code) = finish_cut_off(ctx, "sync")? {
        return Ok(code);
    }
    let code = sync_to_head(ctx, args)?;
    // Sync follows the target ref: on a branch, say when `main` has moved
    // on, which only a merge brings in. Not after conflicts: they come
    // first.
    if let (false, exit::OK, Some(b)) = (ctx.json, code, ctx.wc.state.base) {
        if let Some(n) = super::status::trunk_ahead(ctx, b) {
            outln!("{}", super::status::trunk_ahead_line(n));
        }
    }
    Ok(code)
}

fn sync_to_head(ctx: &mut Ctx, args: &SyncArgs) -> Result<i32> {
    ctx.refuse_in_progress()?;
    let name = ctx.wc.config.target_ref.clone();
    if args.no_rebase {
        ctx.require_clean_or(Some("`leep sync` without --no-rebase carries them over"))?;
    }
    let head = ctx.client.get_ref(&name)?.target.ok_or_else(|| {
        CliError::not_found(format!("ref {name} does not exist"))
            .with_hint("`leep refs` lists the refs there are")
    })?;
    let st = status(&ctx.wc)?;
    st.refuse_conflicts()?;
    let base = match ctx.wc.state.base {
        Some(b) if !args.no_rebase => b,
        Some(b) => return strict_sync(ctx, b, head, args.discard),
        None => return plain_sync(ctx, head),
    };
    if base == head {
        let kept = st.entries.len();
        if ctx.json {
            print_json(&with_cut_off(serde_json::json!({
                "base": head, "written": 0, "removed": 0, "kept": kept
            })))?;
        } else {
            outln!(
                "Already at {} ({} kept)",
                short(head),
                plural(kept, "uncommitted change")
            );
        }
        return Ok(0);
    }

    // Unlanded commits move first, so the snapshot is rebased onto them.
    let moved = rebase_stack(ctx, base, head)?;
    let new_base = moved.as_ref().map_or(head, |(tip, ..)| *tip);
    if st.is_clean() {
        if moved.is_none() {
            return plain_sync(ctx, head);
        }
        crate::materialize::run_for("sync", None);
        let stats = materialize(ctx, new_base, false)?;
        return finish(ctx, new_base, &stats, moved, None, None, 0);
    }

    // Before the snapshot is stored, only the server holds anything new
    // (the moved commits, which no ref names yet).
    let snapshot =
        snapshot::create(ctx, &st, "leep: sync snapshot".into(), "sync").map_err(|e| {
            e.map_message(|m| {
                format!(
                    "{m}\nnothing changed locally: the sync stopped while saving your \
                 uncommitted changes on the server, and they are as they were"
                )
            })
        })?;
    // The working copy is as it was: the snapshot is a second copy.
    let kept_msg = |e: CliError| {
        let note = format!(
            "{e}\nnothing changed locally; your uncommitted changes are also saved on the \
             server as snapshot {snapshot}"
        );
        e.map_message(|_| note)
    };
    let labels = crate::markers::Labels::landed(&ctx.wc.config.target_ref);
    let plan = overlay::plan(ctx, snapshot, new_base, &labels).map_err(kept_msg)?;
    let resume = crate::state::Resume {
        by: "sync".into(),
        to: new_base,
        snapshot,
        labels: ctx.wc.config.target_ref.clone(),
    };
    let stats = overlay::apply_carry(ctx, &plan, &st, resume).map_err(|e| {
        if e.left_partly() {
            overlay::left_part_way(e, &st, &plan, snapshot, "sync")
        } else {
            kept_msg(e)
        }
    })?;
    finish(
        ctx,
        new_base,
        &stats,
        moved,
        Some(snapshot),
        Some(&plan),
        st.entries.len(),
    )
}

/// Finish a `sync` or `land` that was cut off while it wrote files, before
/// `command` does anything else. A carry of uncommitted changes is
/// finished from its record; a checkout (a sync of a clean copy, a land's
/// move) by running it again to its target, which refuses over a file
/// changed since. `Some(code)`: stop there (the finished write left
/// conflicts, or `command` is `land`, which must not land again).
pub(crate) fn finish_cut_off(ctx: &mut Ctx, command: &'static str) -> Result<Option<i32>> {
    if let Some(target) = ctx.wc.state.materializing {
        if ctx.wc.state.overlaying.is_some() || ctx.wc.state.restack.is_some() {
            return Ok(None);
        }
        crate::materialize::run_for(command, None);
        let stats = materialize(ctx, target, false)?;
        if ctx.json && command == "land" {
            let mut out = serde_json::json!({
                "finished": "checkout", "base": target,
                "written": stats.written, "removed": stats.removed,
            });
            if let Some(to) = &stats.finished_switch {
                out["finished_switch"] = serde_json::json!(to);
            }
            print_json(&out)?;
        } else if !ctx.json {
            eprintln!(
                "Finished the checkout of {} that was cut off ({} written, {} removed)",
                short(target),
                stats.written,
                stats.removed
            );
            if let Some(to) = &stats.finished_switch {
                eprintln!("{}", finished_switch_line(to));
                // A sync goes on to the ref's head, or says it is gone.
                if command != "sync" {
                    if let Some((_, line)) = super::branch::ref_since_cut_off(ctx, to, target) {
                        eprintln!("{line}");
                    }
                }
            }
        }
        if command == "land" {
            if !ctx.json {
                outln!("Nothing was sent: run `leep land` again to land anything new");
            }
            return Ok(Some(exit::OK));
        }
        return Ok(None);
    }
    let Some(done) = overlay::finish_cut_off(ctx, false, command)? else {
        return Ok(None);
    };
    let p = &done.plan;
    let conflicted = !p.conflicts.is_empty() || !p.unmerged.is_empty();
    if ctx.json && (conflicted || command == "land") {
        let code = if conflicted { exit::CONFLICT } else { exit::OK };
        let mut v = done.json();
        v["conflicts"] = serde_json::json!(p.conflicts);
        v["unmerged"] = serde_json::json!(p.unmerged);
        print_answer(&v, code, &ctx.wc)?;
        return Ok(Some(code));
    }
    if ctx.json {
        // The sync goes on and gives one answer: this goes in it.
        if let Ok(mut c) = CUT_OFF.lock() {
            *c = Some(done.json());
        }
    } else {
        eprintln!(
            "Finished the {} that was cut off: onto {} ({} written, {} removed), your \
             uncommitted changes carried",
            done.by,
            short(p.new_base),
            done.stats.written,
            done.stats.removed
        );
        for line in done.lines() {
            eprintln!("{line}");
        }
    }
    if conflicted {
        report_conflicts(
            &ctx.wc,
            p.new_base,
            &p.conflicts,
            &p.unmerged,
            &ctx.wc.config.target_ref,
            &ctx.wc.state.sides,
        );
        return Ok(Some(exit::CONFLICT));
    }
    if command == "land" {
        if !ctx.json {
            outln!("Nothing was sent: run `leep land` again to land anything new");
        }
        return Ok(Some(exit::OK));
    }
    Ok(None)
}

/// What finishing a cut-off run did before this `sync` went on, for the
/// `cut_off` field of its one `--json` answer ([`with_cut_off`]).
static CUT_OFF: std::sync::Mutex<Option<serde_json::Value>> = std::sync::Mutex::new(None);

/// `v` with the `cut_off` field, when this sync finished a cut-off one.
fn with_cut_off(mut v: serde_json::Value) -> serde_json::Value {
    if let Some(c) = CUT_OFF.lock().ok().and_then(|c| c.clone()) {
        v["cut_off"] = c;
    }
    v
}

/// `sync --abort`: put back the base and the uncommitted changes a cut-off
/// sync or land was carrying.
fn abort_cut_off(ctx: &mut Ctx) -> Result<i32> {
    let Some(done) = overlay::finish_cut_off(ctx, true, "sync --abort")? else {
        // Another operation's write was cut off: its own abort is the way.
        let st = &ctx.wc.state;
        let other = st
            .overlaying
            .as_ref()
            .and(st.stopped_op().or(st.clean_cut_off()));
        if let Some(op) = other {
            return Err(CliError::user(format!(
                "no sync or land was cut off here; a {op} was cut off while writing"
            ))
            .with_hint(format!(
                "`leep {op} --abort` puts its files back and keeps every other change"
            )));
        }
        return Err(CliError::user(
            "no sync or land was cut off here while it carried uncommitted changes; nothing \
             to abort",
        ));
    };
    let base = done.plan.new_base;
    if ctx.json {
        let mut v = done.json();
        if let Some(m) = v.as_object_mut() {
            m.remove("finished");
            m.insert("aborted".into(), serde_json::json!(done.by));
        }
        print_json(&v)?;
    } else {
        outln!(
            "Put back {} and your uncommitted changes, as before the {} ({} written, {} \
             removed)",
            short(base),
            done.by,
            done.stats.written,
            done.stats.removed
        );
        for line in done.lines() {
            outln!("{line}");
        }
    }
    Ok(exit::OK)
}

/// `sync --no-rebase`: move to `head` only when that leaves no local commit
/// behind, unless `discard` says to. A changeset no ref points at is easily
/// lost and may be collected (ADR 0017).
fn strict_sync(
    ctx: &mut Ctx,
    base: leep_core::ChangesetId,
    head: leep_core::ChangesetId,
    discard: bool,
) -> Result<i32> {
    let target = ctx.wc.config.target_ref.clone();
    let fork = ctx.client.merge_base(&base, &head)?.base;
    if fork == Some(base) {
        return plain_sync(ctx, head);
    }
    if !discard {
        let what = match fork {
            Some(f) => {
                let gen = |id| ctx.client.get_changeset(&id).map(|c| c.generation);
                let n = gen(base)?.saturating_sub(gen(f)?) as usize;
                let verb = if n == 1 { "is" } else { "are" };
                format!(
                    "{} ({}..) {verb} not on {target}",
                    plural(n, "local commit"),
                    short(base)
                )
            }
            None => format!("base {} shares no history with {target}", short(base)),
        };
        return Err(CliError::user(format!(
            "{what}; `leep sync` rebases them onto {target}, \
             `leep sync --no-rebase --discard` abandons them"
        ))
        .with_hint(format!(
            "`leep branch <name> {base}` keeps them under a name"
        )));
    }
    // Remembered like a switch's, so `leep branch --left` lists it; on
    // disk with the move's first state, not after its last.
    let leaving = super::branch::leaving(ctx, Some(base), head, &target);
    let code = match plain_sync(ctx, head) {
        Ok(code) => code,
        Err(e) => {
            super::branch::unrecord_leaving(ctx, leaving);
            return Err(e);
        }
    };
    let listed = super::branch::settle_leaving(ctx, leaving, &target, &target)
        .note
        .is_some();
    eprintln!(
        "note: abandoned {}, which is not on {target}; return to it with \
         `leep checkout {base}` or keep it with `leep branch <name> {base}`{}",
        short(base),
        if listed {
            " (`leep branch --left` lists it)"
        } else {
            ""
        }
    );
    super::branch::save_settled(ctx);
    Ok(code)
}

fn plain_sync(ctx: &mut Ctx, head: leep_core::ChangesetId) -> Result<i32> {
    ctx.require_clean()?;
    crate::materialize::run_for("sync", None);
    let stats = materialize(ctx, head, false)?;
    // Clean: nothing to carry, but every sync answer says `kept`.
    report(ctx, "Synced to", head, &stats, Some(0))?;
    Ok(0)
}

fn finish(
    ctx: &Ctx,
    new_base: leep_core::ChangesetId,
    stats: &crate::materialize::Stats,
    moved: Option<(leep_core::ChangesetId, usize, Vec<crate::landed::Skipped>)>,
    snapshot: Option<leep_core::ChangesetId>,
    plan: Option<&overlay::Plan>,
    kept: usize,
) -> Result<i32> {
    let (conflicts, unmerged, followed) = match plan {
        Some(p) => (&p.conflicts[..], &p.unmerged[..], &p.followed[..]),
        None => (&[][..], &[][..], &[][..]),
    };
    let code = if conflicts.is_empty() && unmerged.is_empty() {
        exit::OK
    } else {
        exit::CONFLICT
    };
    if ctx.json {
        let mut v = serde_json::json!({
            "base": new_base, "written": stats.written, "removed": stats.removed,
            "rebased_commits": moved.as_ref().map_or(0, |(_, n, _)| *n),
            "skipped": moved.as_ref().map_or(&[][..], |(_, _, s)| &s[..]),
            "snapshot": snapshot, "conflicts": conflicts, "unmerged": unmerged,
            "kept": kept,
        });
        add_followed(&mut v, followed);
        print_answer(&with_cut_off(v), code, &ctx.wc)?;
        return Ok(code);
    }
    if let Some((_, n, skipped)) = &moved {
        let target = &ctx.wc.config.target_ref;
        for s in skipped {
            outln!("{}", s.line(target));
        }
        if *n > 0 || skipped.is_empty() {
            outln!("Moved {} onto {target}", plural(*n, "local commit"));
        } else {
            outln!(
                "No local commit left to land: each one landed on {target} before, or \
                 replayed onto it changes nothing (see above)"
            );
        }
    }
    outln!(
        "Synced to {} ({} written, {} removed)",
        short(new_base),
        stats.written,
        stats.removed
    );
    if snapshot.is_some() {
        outln!("Your uncommitted changes were carried over.");
    }
    for f in followed {
        outln!("{}", followed_line(f));
    }
    if let (Some(s), false) = (snapshot, followed.is_empty()) {
        outln!(
            "To undo a follow, `leep restore --source {} PATH` brings your file back at its \
             old path from the snapshot, and `leep restore TO` takes back the new path's.",
            short(s)
        );
    }
    report_conflicts(
        &ctx.wc,
        new_base,
        conflicts,
        unmerged,
        &ctx.wc.config.target_ref,
        &ctx.wc.state.sides,
    );
    Ok(code)
}

/// One conflicted file's line. The name is someone else's text: escaped, so
/// a control character in it cannot forge or hide a line.
pub(crate) fn conflict_line(path: &str, note: &str) -> String {
    format!("  C {} ({note})", one_line(path))
}

/// A conflicted name as a command argument: itself, or `PATH` when it prints
/// escaped, since the escaped text is no file's name. The second part says
/// where the real name is, to follow the command.
pub(crate) fn path_arg(path: &str) -> (&str, &'static str) {
    if one_line(path) == path {
        (path, "")
    } else {
        ("PATH", "; `leep --json status` names PATH")
    }
}

/// The note on a file kept as yours, with the command that shows the other
/// side.
pub(crate) fn other_side_note(onto: &str, path: &str) -> String {
    let (arg, where_) = path_arg(path);
    format!(
        "no text merge: kept your version; `leep cat {onto} {arg}` shows the other side{where_}"
    )
}

/// What the line of a conflict where one side deleted the file and the
/// other changed it says first (ADR 0147): who deleted it, where that side
/// moved it if the server found it, and that the other side's change is
/// not there. `None` for other conflicts, and for one an older leep
/// recorded.
pub(crate) fn deleted_words(
    sides: Option<&ConflictSides>,
    path: &str,
    can_into: bool,
) -> Option<String> {
    let sides = sides?;
    let d = sides.deleted.as_ref()?;
    let (gone, changed) = if sides.ours.file.is_none() {
        (&sides.ours, &sides.theirs)
    } else {
        (&sides.theirs, &sides.ours)
    };
    let by = match gone.label.as_str() {
        "yours" => "your side".to_string(),
        "working copy" => "the working copy".to_string(),
        l => l.to_string(),
    };
    let other = match changed.label.as_str() {
        "yours" => "you".to_string(),
        "working copy" => "the working copy".to_string(),
        l => l.to_string(),
    };
    Some(match (&d.renamed, d.unsearched) {
        (Some(r), _) => {
            let to = one_line(r.to.as_str());
            let how = if r.exact {
                String::new()
            } else {
                format!(", {}% similar", r.similarity)
            };
            let also = match r.also {
                0 => String::new(),
                1 => ", as is 1 more file with the same content".to_string(),
                n => format!(", as are {n} more files with the same content"),
            };
            // The command that puts the change there, when it can (see
            // [`into_works`]) and both names can be typed as they are.
            let into = if can_into && one_line(path) == path && to == r.to.as_str() {
                format!(" (`leep resolve --into {to} {path}` merges it there)")
            } else {
                String::new()
            };
            format!(
                "renamed to {to} on {by}{how}{also}; {other} changed it, and that change is not \
                 in {to}{into}"
            )
        }
        (None, true) => format!(
            "deleted on {by}, and where it went is not known (the search did not finish); \
             {other} changed it"
        ),
        (None, false) => format!("deleted on {by}; {other} changed it"),
    })
}

/// The line of a conflict the plan followed to where the file was moved
/// (ADR 0147, step 2): who moved it, and whose change is now there.
pub(crate) fn followed_line(f: &crate::overlay::Followed) -> String {
    let s = &f.sides;
    let (gone, changed) = if s.ours.file.is_none() {
        (&s.ours, &s.theirs)
    } else {
        (&s.theirs, &s.ours)
    };
    let who = |label: &str, mine: &str| match label {
        "yours" => mine.to_string(),
        "working copy" => "the working copy".to_string(),
        l => l.to_string(),
    };
    let to = one_line(&f.to);
    format!(
        "  F {} -> {to} (renamed to {to} on {}; {} change is written there; check it)",
        one_line(&f.path),
        who(gone.label.as_str(), "your side"),
        match changed.label.as_str() {
            "yours" => "your".to_string(),
            l => format!("{}'s", who(l, "")),
        },
    )
}

/// `followed` in a stop's `--json` answer, where the plan followed any.
pub(crate) fn add_followed(v: &mut serde_json::Value, followed: &[crate::overlay::Followed]) {
    if !followed.is_empty() {
        v["followed"] = serde_json::json!(followed);
    }
}

/// After "N conflicting" in a stop's first line: how many were followed.
pub(crate) fn followed_count(followed: &[crate::overlay::Followed]) -> String {
    match followed.len() {
        0 => String::new(),
        n => format!(", {} followed to where it was moved", plural(n, "file")),
    }
}

/// A stop's first line, after what happened, when every conflict was
/// followed: "Cannot ... 0 conflicting" would read as a failure.
pub(crate) fn all_followed(followed: &[crate::overlay::Followed]) -> String {
    format!(
        "{} followed to where it was moved",
        plural(followed.len(), "file")
    )
}

/// What to check before the commit that ends an operation whose every
/// conflict was followed: the paths the changes went to.
pub(crate) fn nothing_left(followed: &[crate::overlay::Followed], then: &str) -> String {
    let tos: Vec<String> = followed.iter().map(|f| one_line(&f.to)).collect();
    format!(
        "Nothing is left to resolve: check {}, then {then}.",
        tos.join(", ")
    )
}

/// Whether `leep resolve --into` can take the conflict of `sides` to where
/// the file was moved: the file both sides started from is recorded, and
/// the new path is in scope and not itself one of the `conflicted` paths.
pub(crate) fn into_works(
    wc: &crate::state::WorkCopy,
    sides: Option<&ConflictSides>,
    conflicted: &[&[String]],
) -> bool {
    let Some(d) = sides.and_then(|s| s.deleted.as_ref()) else {
        return false;
    };
    let Some(r) = &d.renamed else {
        return false;
    };
    let to = r.to.as_str();
    d.base.is_some() && wc.in_scope(to) && !conflicted.iter().any(|l| l.iter().any(|p| p == to))
}

/// `note` after what [`deleted_words`] says about the conflict, if anything.
pub(crate) fn with_deleted_words(
    sides: Option<&ConflictSides>,
    path: &str,
    can_into: bool,
    note: String,
) -> String {
    match deleted_words(sides, path, can_into) {
        Some(w) => format!("{w}; {note}"),
        None => note,
    }
}

/// Say which carried-over files need a decision, and how to make it. `sync`
/// and `land` move uncommitted changes the same way, so they say it alike.
pub fn report_conflicts(
    wc: &crate::state::WorkCopy,
    new_base: leep_core::ChangesetId,
    conflicts: &[String],
    unmerged: &[String],
    target_ref: &str,
    sides: &std::collections::BTreeMap<String, ConflictSides>,
) {
    if conflicts.is_empty() && unmerged.is_empty() {
        return;
    }
    for p in conflicts {
        outln!("{}", conflict_line(p, "markers written"));
    }
    if !conflicts.is_empty() {
        let labels = crate::markers::Labels::landed(target_ref);
        outln!("{}", crate::markers::explain(&labels));
    }
    for p in unmerged {
        let can_into = into_works(wc, sides.get(p), &[conflicts, unmerged]);
        let note = with_deleted_words(
            sides.get(p),
            p,
            can_into,
            other_side_note(&short(new_base), p),
        );
        outln!("{}", conflict_line(p, &note));
    }
    outln!(
        "Resolve the conflicts (`leep resolve PATH` when you have chosen, \
         `leep resolve --ours|--theirs PATH` for one side whole, or `leep restore PATH`, which \
         drops your uncommitted version for good), then `leep commit`."
    );
}

/// Said when a command other than `switch` finished a cut-off switch.
fn finished_switch_line(to: &str) -> String {
    format!(
        "That finished the `leep switch {}` that was cut off: this working copy now targets {}",
        super::log_lines::shell_word(to),
        crate::fmt::one_line(to)
    )
}

fn report(
    ctx: &Ctx,
    verb: &str,
    id: leep_core::ChangesetId,
    stats: &crate::materialize::Stats,
    kept: Option<usize>,
) -> Result<()> {
    if ctx.json {
        let mut out = serde_json::json!({
            "base": id, "written": stats.written, "removed": stats.removed,
            "discarded": stats.discarded,
        });
        if let Some(k) = kept {
            out["kept"] = serde_json::json!(k);
        }
        if let Some(to) = &stats.finished_switch {
            out["finished_switch"] = serde_json::json!(to);
        }
        left_fields(&mut out, stats);
        print_json(&with_cut_off(out))
    } else {
        for line in crate::fmt::discarded_lines(&stats.discarded) {
            outln!("{line}");
        }
        outln!(
            "{verb} {} ({} written, {} removed)",
            short(id),
            stats.written,
            stats.removed
        );
        if let Some(to) = &stats.finished_switch {
            outln!("{}", finished_switch_line(to));
            if let Some((_, line)) = super::branch::ref_since_cut_off(ctx, to, id) {
                outln!("{line}");
            }
        }
        if let Some(line) = &stats.saved_line {
            outln!("{line}");
        }
        Ok(())
    }
}

/// A forced run after a checkout cut off part-way: every file it removed
/// of that checkout's, and every one it kept, where text names twenty.
pub(crate) fn left_fields(out: &mut serde_json::Value, stats: &crate::materialize::Stats) {
    if !stats.left_removed.is_empty() {
        out["cut_off_removed"] = serde_json::json!(stats.left_removed);
    }
    if !stats.left_kept.is_empty() {
        out["cut_off_kept"] = serde_json::json!(stats.left_kept);
    }
    if let Some(saved) = &stats.saved {
        out["saved"] = saved.clone();
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Control, bidi and line-separator characters in a conflicted name
    /// print escaped, on the file's one line.
    #[test]
    fn conflict_lines_escape_odd_names() {
        let odd = "a\u{1b}[2J\nC b\u{202e}\u{2028}.txt";
        let line = conflict_line(odd, "markers written");
        assert_eq!(
            line,
            "  C a\\u{1b}[2J\\nC b\\u{202e}\\u{2028}.txt (markers written)"
        );
        assert!(!line.chars().any(|c| c.is_control()), "{line:?}");
        assert_eq!(
            other_side_note("abc123", odd),
            "no text merge: kept your version; `leep cat abc123 PATH` shows the other side; \
             `leep --json status` names PATH"
        );
        // A tab is escaped in a name, unlike in a message (`prose_line`).
        assert_eq!(conflict_line("a\tb", "x"), "  C a\\tb (x)");
        assert_eq!(
            conflict_line("src/a b.rs", &other_side_note("abc123", "src/a b.rs")),
            "  C src/a b.rs (no text merge: kept your version; `leep cat abc123 src/a b.rs` \
             shows the other side)"
        );
    }
}
