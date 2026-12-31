//! `leep init --keep-files`: a working copy made over the files already in
//! a folder, writing none of them, so the edits of a working copy whose
//! records were lost show as changes again. Only on request: a plain init
//! never takes files it did not write as edits.

use std::collections::BTreeMap;
use std::fs;
use std::path::{Path, PathBuf};

use clap::Args;

use super::init::{profile_paths, InitArgs};
use super::{print_json, Ctx};
use crate::cache::Cache;
use crate::client::Client;
use crate::error::{CliError, ErrorKind, Result};
use crate::fmt::{plural, short};
use crate::state::{Config, FileState, State, WorkCopy, DIR};
use crate::status::Change;
use leep_core::{outln, ChangesetId};

#[derive(Args, Debug, Default)]
pub struct KeepArgs {
    /// Keep the files already in the folder, writing none of them: the
    /// base is recorded and every file that differs from it shows as a
    /// change. For a working copy whose `.leep` was lost or damaged; an old
    /// `.leep` is moved into the new one. The base comes from the old
    /// records or the session, checked against the ref's history, or
    /// from `--at`.
    #[arg(long)]
    pub keep_files: bool,
    /// With --keep-files: the changeset the files were edited from.
    #[arg(long, value_name = "REV", requires = "keep_files")]
    pub at: Option<String>,
}

/// What the old `.leep` still tells, read without trusting it.
#[derive(Default)]
struct Old {
    present: bool,
    config: Option<Config>,
    /// The base it names: a whole id, or why none could be taken.
    base: Option<std::result::Result<ChangesetId, String>>,
    session: Option<String>,
    /// What it had open that the new working copy does not carry over;
    /// `None` when state.json could not be read whole, so it is not known.
    open: Option<Vec<&'static str>>,
}

impl Old {
    /// Read under the checks a working copy is opened with: nothing from
    /// a `.leep` that is a link. A base only as a whole id
    /// ([`WorkCopy::recorded_base`]).
    fn read(root: &Path) -> Old {
        let leep = root.join(DIR);
        let Ok(md) = fs::symlink_metadata(&leep) else {
            return Old::default();
        };
        let mut old = Old {
            present: true,
            ..Old::default()
        };
        if !md.is_dir() || crate::records::check_dir(root).is_err() {
            return old;
        }
        old.config = WorkCopy::recorded_config(root);
        let bytes = crate::records::read_plain(&leep.join("state.json"), None).ok();
        match bytes.as_deref().map(serde_json::from_slice::<State>) {
            Some(Ok(state)) => {
                old.base = state.base.map(Ok);
                old.session = state.session.clone();
                old.open = Some(open_work(&state));
            }
            Some(Err(_)) => {
                old.base = Some(
                    WorkCopy::recorded_base(root)
                        .ok_or_else(|| "no whole base (it is cut off or damaged)".to_string()),
                );
                let text = String::from_utf8_lossy(bytes.as_deref().unwrap_or_default());
                old.session = string_field(&text, "session").filter(|s| !s.is_empty());
            }
            None => {}
        }
        old
    }
}

/// The unfinished work a state records, by name.
fn open_work(s: &State) -> Vec<&'static str> {
    let mut out = Vec::new();
    let mut add = |on: bool, what| {
        if on {
            out.push(what)
        }
    };
    add(s.merge_in_progress.is_some(), "a merge in progress");
    add(s.pick_in_progress.is_some(), "a pick in progress");
    add(s.resolving.is_some(), "a land resolution");
    add(
        !s.conflicts.is_empty() || !s.unresolved.is_empty(),
        "recorded conflicts",
    );
    add(s.restack.is_some(), "a restack in progress");
    add(
        s.pending_land.is_some() || s.pending_squash.is_some(),
        "a land sent without an answer",
    );
    add(
        s.overlaying.is_some() || s.materializing.is_some(),
        "a checkout cut off part-way",
    );
    add(!s.stashes.is_empty(), "stashes");
    out
}

/// The string value of `"key"` in JSON that may be cut off: only a value
/// with its closing quote counts, so a cut-off one is not taken.
fn string_field(text: &str, key: &str) -> Option<String> {
    let at = text.find(&format!("\"{key}\""))? + key.len() + 2;
    let rest = text[at..].trim_start().strip_prefix(':')?.trim_start();
    let rest = rest.strip_prefix('"')?;
    let end = rest.find(['"', '\\'])?;
    (rest.as_bytes()[end] == b'"').then(|| rest[..end].to_string())
}

/// Why `id` cannot be the base of a working copy of `target_ref` at
/// `head`, if it cannot: the server must have it and it must be in the
/// ref's history, or a land from it would carry what the ref never had.
fn unusable(
    client: &Client,
    id: &ChangesetId,
    target_ref: &str,
    head: &ChangesetId,
) -> Result<Option<String>> {
    match client.get_changeset(id) {
        Ok(_) => {}
        Err(e) if e.kind() == ErrorKind::NotFound => {
            return Ok(Some("the server does not have it".into()))
        }
        Err(e) => return Err(e),
    }
    let mb = client.merge_base(id, head)?;
    Ok((mb.base != Some(*id)).then(|| format!("it is not in the history of {target_ref}")))
}

/// The session `key` names on the server, and its base.
fn session_base(client: &Client, key: &str) -> Result<Option<ChangesetId>> {
    let resp = client.sessions(&[
        ("mine", "true".into()),
        ("session", key.into()),
        ("all", "true".into()),
        ("limit", "1".into()),
    ])?;
    Ok(resp.sessions.into_iter().next().and_then(|s| s.base))
}

/// The base the kept files were edited from: `--at`, else the old
/// records' and the session's, each checked. Two that differ, or none,
/// refuse; the ref's head is never taken in their place.
fn choose_base(
    client: &Client,
    keep: &KeepArgs,
    old: &Old,
    target_ref: &str,
    head: &ChangesetId,
) -> Result<ChangesetId> {
    if let Some(at) = &keep.at {
        let (id, _) = client.resolve_rev(at)?;
        if let Some(why) = unusable(client, &id, target_ref, head)? {
            return Err(CliError::user(format!(
                "--at {at} ({}) cannot be the base: {why}",
                short(id)
            )));
        }
        return Ok(id);
    }
    let mut usable: Vec<(&str, ChangesetId)> = Vec::new();
    let mut why_not: Vec<String> = Vec::new();
    match &old.base {
        Some(Ok(id)) => match unusable(client, id, target_ref, head)? {
            None => usable.push(("the old .leep/state.json", *id)),
            Some(why) => why_not.push(format!(
                "the old .leep/state.json names {}, but {why}",
                short(*id)
            )),
        },
        Some(Err(why)) => why_not.push(format!("the old .leep/state.json names {why}")),
        None if old.present => why_not.push("the old .leep names no base".into()),
        None => why_not.push("there is no old .leep here".into()),
    }
    let key = old
        .session
        .clone()
        .or_else(|| std::env::var("LEEP_AGENT_SESSION").ok())
        .filter(|k| !k.trim().is_empty());
    match key {
        None => why_not.push("no session is known".into()),
        Some(key) => match session_base(client, &key) {
            Ok(Some(id)) => match unusable(client, &id, target_ref, head)? {
                None => usable.push(("your session", id)),
                Some(why) => why_not.push(format!(
                    "your session {key:?} has base {}, but {why}",
                    short(id)
                )),
            },
            Ok(None) => why_not.push(format!("your session {key:?} names no base")),
            Err(e) => why_not.push(format!("your session {key:?} could not be read: {e}")),
        },
    }
    match usable.as_slice() {
        [(_, id)] => Ok(*id),
        [(_, x), (_, y)] if x == y => Ok(*x),
        [(a, x), (b, y)] => Err(CliError::user(format!(
            "the files' base is not certain: {a} names {x}, {b} names {y}"
        ))
        .with_hint("give the one the files were edited from with --at REV")),
        _ => Err(CliError::user(format!(
            "no base for the files here can be trusted: {}",
            why_not.join("; ")
        ))
        .with_hint(
            "give the changeset the files were edited from with --at REV \
             (`leep log REF` lists them); the ref's head is not taken in its place",
        )),
    }
}

/// `leep init --keep-files`.
pub fn run(
    args: &InitArgs,
    keep: &KeepArgs,
    server: &str,
    creds: &crate::credentials::Creds,
    store_token: bool,
    cache: Cache,
    json: bool,
) -> Result<(Ctx, i32)> {
    let token = creds.token.clone();
    let client = Client::with_credentials(server, token.as_deref(), creds.extra.as_deref())
        .with_busy_notes(!json);
    let target = &args.target_ref;
    let Some(head) = super::init::head_of(&client, target)? else {
        return Err(CliError::user(format!(
            "ref {target} does not exist, so no base can be checked against its history"
        ))
        .with_hint("name the ref the files were a working copy of with --ref"));
    };
    let dir = args.dir.clone().unwrap_or_else(|| PathBuf::from("."));
    let root = crate::paths::canonical(&dir)?;
    if WorkCopy::open(&root).is_ok() {
        return Err(CliError::user(format!(
            "{} is a working copy that can be read; --keep-files is for one that cannot",
            root.display()
        ))
        .with_hint("`leep status` there shows its changes"));
    }
    let old = Old::read(&root);
    let base = choose_base(&client, keep, &old, target, &head)?;
    // The old copy's paths, unless others are asked for: a copy of a few
    // folders kept over the whole tree would count every other file as
    // deleted.
    let inherited = args.prefixes.is_empty() && args.profile.is_none();
    let (profile, extra) = match (&old.config, inherited) {
        (Some(c), true) => (c.profile.clone(), c.extra.clone()),
        _ => (args.profile.clone(), args.prefixes.clone()),
    };
    let (prefixes, follow) = match (&old.config, inherited, &profile) {
        (Some(c), true, None) => (c.prefixes.clone(), (None, Vec::new())),
        _ => profile_paths(&client, target, Some(base), profile.as_deref(), &extra)?,
    };
    let prefixes = prefixes
        .iter()
        .map(|p| crate::state::normalize_prefix(p))
        .collect::<Result<Vec<_>>>()?;

    let stamp = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |d| d.as_secs());
    let aside_name = format!("replaced-{stamp}");
    let leep = root.join(DIR);
    let parked = root.join(format!("{DIR}.{aside_name}"));
    if old.present {
        fs::rename(&leep, &parked).map_err(|e| {
            CliError::user(format!("cannot move the old {} aside: {e}", leep.display()))
        })?;
    }
    let config = Config {
        server: server.to_string(),
        target_ref: target.to_string(),
        prefixes,
        token: token.filter(|_| store_token),
        author: None,
        commit: Default::default(),
        land: Default::default(),
        profile: follow.0,
        extra: follow.1,
    };
    let aside = old.present.then(|| leep.join(&aside_name));
    let (ctx, kept) = match record(client, cache, json, &root, config, base, |leep| {
        // Into the new `.leep` before the files are compared, so it is not
        // counted as new files.
        match &aside {
            Some(a) => fs::rename(&parked, a).map_err(|e| {
                CliError::user(format!(
                    "cannot move the old .leep into {}: {e}",
                    leep.display()
                ))
            }),
            None => Ok(()),
        }
    }) {
        Ok(m) => m,
        Err(e) => {
            if let Some(a) = &aside {
                let _ = fs::rename(a, &parked);
            }
            let _ = fs::remove_dir_all(&leep);
            if old.present {
                let _ = fs::rename(&parked, &leep);
            }
            return Err(e);
        }
    };
    report(&ctx, &kept, base, &old, aside.as_deref())?;
    Ok((ctx, 0))
}

/// What the files here are, measured against the base.
#[derive(Default)]
struct Kept {
    changed: usize,
    added: usize,
    deleted: Vec<String>,
    markers: Vec<String>,
}

/// Make `.leep` at `root`, put the old one in it with `keep_old`, and
/// record `base` as the files' base and
/// write no file: each one the base has is recorded unverified, so the
/// next scan compares it by content.
fn record(
    client: Client,
    cache: Cache,
    json: bool,
    root: &Path,
    config: Config,
    base: ChangesetId,
    keep_old: impl FnOnce(&Path) -> Result<()>,
) -> Result<(Ctx, Kept)> {
    let wc = WorkCopy::init(root, config)?;
    keep_old(&root.join(DIR))?;
    cache.register(root);
    let mut ctx = Ctx {
        wc,
        client,
        cache,
        json,
    };
    let listing = crate::materialize::list_files(&ctx, &base)?;
    ctx.wc.state.base = Some(base);
    ctx.wc.state.files = listing
        .into_iter()
        .map(|(p, f)| (p, FileState::unverified(f.content, f.kind, f.size)))
        .collect::<BTreeMap<_, _>>();
    ctx.wc.save_state()?;
    let st = crate::status::status(&ctx.wc)?;
    let mut kept = Kept::default();
    for e in &st.entries {
        match e.change {
            Change::Modified | Change::Conflicted => kept.changed += 1,
            Change::Added => kept.added += 1,
            Change::Deleted => kept.deleted.push(e.path.clone()),
        }
        if e.change != Change::Deleted && crate::status::still_conflicted(&ctx.wc, &e.path) {
            kept.markers.push(e.path.clone());
        }
    }
    // Recorded as conflicts, so `leep commit` refuses them until the
    // markers are gone.
    if !kept.markers.is_empty() {
        ctx.wc.state.conflicts = kept.markers.clone();
        ctx.wc.save_state()?;
    }
    Ok((ctx, kept))
}

fn report(
    ctx: &Ctx,
    kept: &Kept,
    base: ChangesetId,
    old: &Old,
    aside: Option<&Path>,
) -> Result<()> {
    let not_carried = match &old.open {
        Some(open) => open.iter().map(|s| s.to_string()).collect::<Vec<_>>(),
        None if old.present => vec!["anything the old state.json held (it could not be read whole, so an open merge, pick or land resolution is not known)".to_string()],
        None => Vec::new(),
    };
    if ctx.json {
        return print_json(&serde_json::json!({
            "base": base,
            "kept_files": true,
            "changed": kept.changed,
            "added": kept.added,
            "deleted": kept.deleted,
            "markers": kept.markers,
            "moved_aside": aside,
            "not_carried_over": not_carried,
        }));
    }
    outln!(
        "Initialized {} at {}, keeping the files here: {} changed, {} new (`leep status` lists them)",
        ctx.wc.root.display(),
        short(base),
        kept.changed,
        kept.added
    );
    if let Some(a) = aside {
        outln!("The old .leep is kept at {}.", a.display());
    }
    if !kept.deleted.is_empty() {
        outln!(
            "{} of the base missing here {} kept as deleted; `leep restore PATH` brings one back.",
            plural(kept.deleted.len(), "file"),
            if kept.deleted.len() == 1 { "is" } else { "are" }
        );
    }
    if !kept.markers.is_empty() {
        outln!(
            "Conflict markers, recorded as conflicts until they are gone: {}",
            kept.markers.join(", ")
        );
    }
    if !not_carried.is_empty() {
        outln!(
            "Not carried over: {}; the files show as plain edits.",
            not_carried.join(", ")
        );
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::string_field;

    #[test]
    fn only_a_whole_value_is_read_from_cut_off_json() {
        let id = "ab".repeat(32);
        let t = format!("{{\"base\": \"{id}\",\"session\":\"s-1\",\"files\":{{\"a");
        assert_eq!(string_field(&t, "session").as_deref(), Some("s-1"));
        assert_eq!(string_field("{\"session\":\"s-", "session"), None);
        assert_eq!(string_field("{\"session\":null}", "session"), None);
        assert_eq!(string_field("{\"session\":\"a\\\"b\"}", "session"), None);
    }
}
