//! `leep init --keep-files`: a working copy made over the files already in
//! a folder, writing none of them, so the edits of a working copy whose
//! records were lost show as changes again. Only on request: a plain init
//! never takes files it did not write as edits.
//!
//! Every request is made, and every file compared, before anything on disk
//! changes. Then the old records move into `.leep/replaced-N` (never out of
//! `.leep`, where a scan would see them as files), the new config.json is
//! written, and state.json last, with its base and files. A marker,
//! `.leep/keep-files.json`, names the folder and the step while that runs,
//! so a run cut off part-way is finished by the next one.

use std::collections::BTreeMap;
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::OnceLock;

use clap::Args;
use serde::{Deserialize, Serialize};

use super::init::{profile_paths, InitArgs};
use super::{print_json, Ctx};
use crate::cache::Cache;
use crate::client::{Client, RevVia};
use crate::error::{CliError, ErrorKind, Result};
use crate::fmt::short;
use crate::state::{Config, FileState, State, WorkCopy, DIR};
use crate::status::Change;
use leep_core::{outln, ChangesetId};

#[derive(Args, Debug, Default)]
pub struct KeepArgs {
    /// Keep the files already in the folder, writing none of them: the
    /// base is recorded and every file that differs from it shows as a
    /// change. For a working copy whose `.leep` was lost or damaged; the
    /// old records are kept in `.leep/replaced-N`. The base comes from the
    /// old records or the session, checked against the ref's history, or
    /// from `--at`.
    #[arg(long)]
    pub keep_files: bool,
    /// With --keep-files: the changeset the files were edited from, as an
    /// id or a unique prefix of one (not a ref name, which names its
    /// newest state).
    #[arg(long, value_name = "ID", requires = "keep_files")]
    pub at: Option<String>,
}

/// Whether `--ref` was on the command line, set where it is parsed:
/// without it, the ref the old records name is kept.
pub static REF_GIVEN: OnceLock<bool> = OnceLock::new();

/// The marker of a run in progress, in `.leep`.
const MARK: &str = "keep-files.json";
const REPLACED: &str = "replaced-";
/// What a `.leep` that was a file or a link is called among the old records.
const STRAY: &str = "leep-was-not-a-folder";

#[derive(Serialize, Deserialize)]
struct Mark {
    /// The folder in `.leep` the old records are moved into.
    records: String,
    /// Set once they are all there: config.json and state.json at the top
    /// are then this run's own.
    writing: bool,
}

/// Entries of `.leep` that stay where they are: the private mark, which
/// must guard the new copy as it guarded the old; the lock and its files;
/// the marker; and old records moved aside before.
fn stays(name: &str) -> bool {
    name == crate::private::FILE
        || name.starts_with("lock")
        || name == MARK
        || name.starts_with(REPLACED)
}

/// Where the old records are.
enum Place {
    /// No `.leep`.
    None,
    /// A `.leep` that is a file or a link: it holds no records.
    Stray,
    /// Left beside `.leep` by a run cut off just after renaming a stray one.
    StrayParked(PathBuf),
    /// At the top of `.leep`.
    Top,
    /// Where the marker of a cut-off run names them.
    Resumed(Mark),
}

fn place(root: &Path) -> Result<Place> {
    let leep = root.join(DIR);
    let Ok(md) = fs::symlink_metadata(&leep) else {
        let parked = fs::read_dir(root)?.flatten().map(|e| e.path()).find(|p| {
            p.file_name()
                .and_then(|n| n.to_str())
                .is_some_and(|n| n.starts_with(&format!("{DIR}.{REPLACED}")))
        });
        return Ok(parked.map_or(Place::None, Place::StrayParked));
    };
    if md.file_type().is_symlink() || !md.is_dir() {
        return Ok(Place::Stray);
    }
    let mark = crate::records::read_plain(&leep.join(MARK), None)
        .ok()
        .and_then(|b| serde_json::from_slice::<Mark>(&b).ok())
        .filter(|m| m.records.starts_with(REPLACED) && !m.records.contains(['/', '\\']));
    Ok(mark.map_or(Place::Top, Place::Resumed))
}

/// What the old records still tell, read without trusting them.
#[derive(Default)]
struct Old {
    config: Option<Config>,
    /// The base they name: a whole id, or why none could be taken.
    base: Option<std::result::Result<ChangesetId, String>>,
    session: Option<String>,
    /// What they had open that the new copy does not carry over; `None`
    /// when state.json could not be read whole, so it is not known.
    open: Option<Vec<&'static str>>,
    /// Whether there were records at all.
    present: bool,
}

impl Old {
    /// From `dir`, falling back to the top of `.leep` for a file a cut-off
    /// move had not reached yet.
    fn read(dir: &Path, top: Option<&Path>) -> Old {
        let pick = |name: &str| {
            let p = dir.join(name);
            match (fs::symlink_metadata(&p).is_ok(), top) {
                (false, Some(t)) => t.join(name),
                _ => p,
            }
        };
        let config_dir = pick("config.json");
        let mut old = Old {
            config: WorkCopy::config_in(config_dir.parent().unwrap_or(dir)),
            present: true,
            ..Old::default()
        };
        let bytes = crate::records::read_plain(&pick("state.json"), None).ok();
        match bytes.as_deref().map(serde_json::from_slice::<State>) {
            Some(Ok(state)) => {
                old.base = state.base.map(Ok);
                old.session = state.session.clone();
                old.open = Some(open_work(&state));
            }
            Some(Err(_)) => {
                let b = bytes.as_deref().unwrap_or_default();
                old.base = Some(
                    crate::state::base_of_state(b)
                        .ok_or_else(|| "no whole base (it is cut off or damaged)".to_string()),
                );
                old.session =
                    string_field(&String::from_utf8_lossy(b), "session").filter(|s| !s.is_empty());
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

/// What the old config held that the new one does not: named, never shown.
fn config_not_carried(c: &Config) -> Vec<&'static str> {
    let mut out = Vec::new();
    if c.token.is_some() {
        out.push("the token stored in its config.json");
    }
    if c.author.is_some() {
        out.push("its author");
    }
    if c.commit != Default::default() {
        out.push("its commit settings");
    }
    if c.land != Default::default() {
        out.push("its land settings");
    }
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
) -> Result<Option<Unusable>> {
    match client.get_changeset(id) {
        Ok(_) => {}
        Err(e) if e.kind() == ErrorKind::NotFound => return Ok(Some(Unusable::Unknown)),
        Err(e) => return Err(e),
    }
    let mb = client.merge_base(id, head)?;
    Ok((mb.base != Some(*id)).then(|| Unusable::Outside(mb.base, target_ref.to_string())))
}

enum Unusable {
    /// The server does not have it.
    Unknown,
    /// Not in the ref's history; the newest changeset of the ref it is
    /// built on, if any.
    Outside(Option<ChangesetId>, String),
}

impl std::fmt::Display for Unusable {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Unusable::Unknown => f.write_str("the server does not have it"),
            Unusable::Outside(_, r) => write!(f, "it is not in the history of {r}"),
        }
    }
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

/// Where the base came from, as the answer says it.
#[derive(Clone, Copy, PartialEq)]
enum Source {
    At,
    State,
    Session,
}

impl Source {
    fn word(self) -> &'static str {
        match self {
            Source::At => "at",
            Source::State => "state",
            Source::Session => "session",
        }
    }
    fn words(self) -> &'static str {
        match self {
            Source::At => "--at",
            Source::State => "the old .leep/state.json",
            Source::Session => "your session",
        }
    }
}

/// The base the kept files were edited from, and where it came from:
/// `--at`, else the old records', else the session's, each checked. A
/// whole base the old records name is never replaced by the session's;
/// two that differ, or none, refuse; a ref name is never taken.
fn choose_base(
    client: &Client,
    keep: &KeepArgs,
    old: &Old,
    target_ref: &str,
    head: &ChangesetId,
) -> Result<(ChangesetId, Source)> {
    if let Some(at) = &keep.at {
        let refused = || {
            CliError::user(format!(
                "--at {at}: give a changeset id or a unique prefix of one; a ref name names \
                 its newest state, which is rarely what the files were edited from"
            ))
        };
        if !leep_core::prefix::looks_like_prefix(at) {
            return Err(refused());
        }
        let (id, via) = client.resolve_rev(at)?;
        if !matches!(via, RevVia::Id | RevVia::Prefix) {
            return Err(refused());
        }
        if let Some(why) = unusable(client, &id, target_ref, head)? {
            return Err(CliError::user(format!(
                "--at {at} ({}) cannot be the base: {why}",
                short(id)
            )));
        }
        return Ok((id, Source::At));
    }
    let mut usable: Vec<(Source, ChangesetId)> = Vec::new();
    let mut why_not: Vec<String> = Vec::new();
    match &old.base {
        Some(Ok(id)) => match unusable(client, id, target_ref, head)? {
            None => usable.push((Source::State, *id)),
            Some(why) => return Err(refused_state_base(id, &why, target_ref)),
        },
        Some(Err(why)) => why_not.push(format!("the old .leep/state.json names {why}")),
        None if old.present => why_not.push("the old .leep names no base".into()),
        None => why_not.push("there are no old records here".into()),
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
                None => usable.push((Source::Session, id)),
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
        [(from, id)] => Ok((*id, *from)),
        [(a, x), (_, y)] if x == y => Ok((*x, *a)),
        [(a, x), (b, y)] => Err(CliError::user(format!(
            "the files' base is not certain: {} names {x}, {} names {y}",
            a.words(),
            b.words()
        ))
        .with_hint("give the one the files were edited from with --at ID")),
        _ => Err(CliError::user(format!(
            "no base for the files here can be trusted: {}",
            why_not.join("; ")
        ))
        .with_hint(
            "give the changeset the files were edited from with --at ID (`leep log REF` \
             lists them); the ref's newest state is not taken in its place",
        )),
    }
}

/// The refusal for a whole base the old state.json names that cannot be
/// one: often a commit not landed yet. No other source stands in for it.
fn refused_state_base(id: &ChangesetId, why: &Unusable, target_ref: &str) -> CliError {
    let e = CliError::user(format!(
        "the old .leep/state.json names {} as the files' base, but {why}",
        short(*id)
    ));
    let steps = "the steps `leep status` gives here (a new working copy in a new folder";
    match why {
        Unusable::Outside(built_on, _) => {
            let first = format!(
                "it may be a commit not landed yet. Two ways keep the files: {steps}, moved to \
                 {id} before the files are copied over it) keep the commit"
            );
            e.with_hint(match built_on {
                Some(b) => format!(
                    "{first}; or `leep init --keep-files --at {b}` takes {}, the newest \
                     changeset of {target_ref} the commit is built on, and the commit's changes \
                     then show as edits",
                    short(*b)
                ),
                None => format!("{first}; it shares no history with {target_ref}"),
            })
        }
        Unusable::Unknown => e.with_hint(format!(
            "the base is not known: {steps}, with only the edited files copied), or --at ID \
             with the changeset the files were edited from"
        )),
    }
}

/// `leep init --keep-files`. `server_given`: whether `--server` or
/// `LEEP_SERVER` named `server`.
#[allow(clippy::too_many_arguments)]
pub fn run(
    args: &InitArgs,
    keep: &KeepArgs,
    server: &str,
    server_given: bool,
    creds: &crate::credentials::Creds,
    store_token: bool,
    cache: Cache,
    json: bool,
) -> Result<(Ctx, i32)> {
    let dir = args.dir.clone().unwrap_or_else(|| PathBuf::from("."));
    let root = crate::paths::canonical(&dir)?;
    let leep = root.join(DIR);
    let where_ = place(&root)?;
    // Held from here to the end where there is a `.leep` folder to hold it
    // in; commands run meanwhile wait.
    let mut _lock = match where_ {
        Place::Top | Place::Resumed(_) => Some(take_lock(&root)?),
        _ => None,
    };
    if matches!(where_, Place::Top) && WorkCopy::open(&root).is_ok() {
        return Err(CliError::user(format!(
            "{} is a working copy that can be read; --keep-files is for one that cannot",
            root.display()
        ))
        .with_hint("`leep status` there shows its changes"));
    }
    let records: Option<PathBuf> = match &where_ {
        Place::Top => Some(leep.clone()),
        Place::Resumed(m) => Some(leep.join(&m.records)),
        _ => None,
    };
    let old = match (&records, &where_) {
        (Some(r), Place::Resumed(m)) => Old::read(r, (!m.writing).then_some(leep.as_path())),
        (Some(r), _) => Old::read(r, None),
        _ => Old::default(),
    };
    if !server_given {
        if let Some(c) = &old.config {
            let s = crate::state::shell_word(&leep_core::redact::without_credentials(&c.server))
                .unwrap_or_else(|| "URL".into());
            return Err(CliError::user(
                "no server given, and the old .leep/config.json is not asked by itself",
            )
            .with_hint(format!(
                "it names {s}: to use that server, pass `--server {s}` (or set LEEP_SERVER)"
            )));
        }
    }
    let target = match (REF_GIVEN.get().copied().unwrap_or(true), &old.config) {
        (false, Some(c)) => {
            if !json {
                eprintln!(
                    "leep: using the ref {} named in the old .leep/config.json",
                    crate::fmt::one_line(&c.target_ref)
                );
            }
            c.target_ref.clone()
        }
        _ => args.target_ref.clone(),
    };

    let token = creds.token.clone();
    let client = Client::with_credentials(server, token.as_deref(), creds.extra.as_deref())
        .with_busy_notes(!json);
    let Some(head) = super::init::head_of(&client, &target)? else {
        return Err(CliError::user(format!(
            "ref {target} does not exist, so no base can be checked against its history"
        ))
        .with_hint("name the ref the files were a working copy of with --ref"));
    };
    let (base, from) = choose_base(&client, keep, &old, &target, &head)?;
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
        _ => profile_paths(&client, &target, Some(base), profile.as_deref(), &extra)?,
    };
    let prefixes = prefixes
        .iter()
        .map(|p| crate::state::normalize_prefix(p))
        .collect::<Result<Vec<_>>>()?;
    let config = Config {
        server: server.to_string(),
        target_ref: target.clone(),
        prefixes,
        token: token.filter(|_| store_token),
        author: None,
        commit: Default::default(),
        land: Default::default(),
        profile: follow.0,
        extra: follow.1,
    };
    // The new copy in memory, with every file compared, before anything on
    // disk changes.
    let mut ctx = Ctx {
        wc: WorkCopy {
            root: root.clone(),
            config,
            state: State::default(),
        },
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
    let kept = compare(&mut ctx.wc)?;

    let aside = write_records(&root, &where_, &mut ctx.wc, &mut _lock)?;
    ctx.cache.register(&root);
    let mut not_carried: Vec<String> = match &old.open {
        Some(open) => open.iter().map(|s| s.to_string()).collect(),
        None if old.present => vec!["anything else the old state.json held (it could not be \
                                     read whole, so an open merge, pick or land resolution is \
                                     not known)"
            .to_string()],
        None => Vec::new(),
    };
    if let Some(c) = &old.config {
        not_carried.extend(config_not_carried(c).into_iter().map(String::from));
    }
    let head_base = base == head && from == Source::At;
    report(
        &ctx,
        &kept,
        base,
        from,
        head_base,
        aside.as_deref(),
        &not_carried,
    )?;
    Ok((ctx, 0))
}

fn take_lock(root: &Path) -> Result<crate::wc_lock::WcLock> {
    crate::wc_lock::take(
        root,
        crate::wc_lock::Mode::Exclusive,
        "init --keep-files",
        crate::wc_lock::wait_from_env()?,
    )
}

/// What the files here are, measured against the base.
#[derive(Default)]
struct Kept {
    changed: usize,
    added: usize,
    deleted: Vec<String>,
    markers: Vec<String>,
}

/// Compare the files on disk with the base `wc` records in memory; files
/// with conflict markers are recorded as conflicts, so `leep commit`
/// refuses them until the markers are gone.
fn compare(wc: &mut WorkCopy) -> Result<Kept> {
    let st = crate::status::status(wc)?;
    let mut kept = Kept::default();
    for e in &st.entries {
        match e.change {
            Change::Modified | Change::Conflicted => kept.changed += 1,
            Change::Added => kept.added += 1,
            Change::Deleted => kept.deleted.push(e.path.clone()),
        }
        if e.change != Change::Deleted && crate::status::still_conflicted(wc, &e.path) {
            kept.markers.push(e.path.clone());
        }
    }
    wc.state.conflicts = kept.markers.clone();
    Ok(kept)
}

/// A test-only fault point at each step of moving the old records and
/// writing the new ones, so a test can cut the run off there.
#[doc(hidden)]
pub mod fault {
    /// `LEEP_TEST_KEEP_FILES_FAIL=STEP[,STEP]` makes the run fail at each
    /// `STEP` (`move-back` fails putting the old records back).
    pub fn on(step: &str) -> bool {
        std::env::var("LEEP_TEST_KEEP_FILES_FAIL").is_ok_and(|s| s.split(',').any(|x| x == step))
    }

    pub fn at(step: &str) -> crate::error::Result<()> {
        if on(step) {
            return Err(crate::error::CliError::user(format!(
                "test fault at {step}"
            )));
        }
        Ok(())
    }
}

/// Move the old records into `.leep/replaced-N` (or finish a cut-off
/// run's move), then write config.json and, last, state.json. The folder
/// holding the old records, if any. On a failure, only what this run wrote
/// is removed and the old records are moved back; if that fails too, the
/// error says where they are.
fn write_records(
    root: &Path,
    where_: &Place,
    wc: &mut WorkCopy,
    lock: &mut Option<crate::wc_lock::WcLock>,
) -> Result<Option<PathBuf>> {
    let leep = root.join(DIR);
    let mut wrote: Vec<PathBuf> = Vec::new();
    let mut made_leep = false;
    let name = match where_ {
        Place::Resumed(m) => m.records.clone(),
        _ => free_name(&leep),
    };
    let records = leep.join(&name);
    let result = (|| -> Result<Option<PathBuf>> {
        let set_mark = |writing: bool| {
            let m = Mark {
                records: name.clone(),
                writing,
            };
            crate::state::atomic_write(&leep.join(MARK), &serde_json::to_vec(&m)?)
        };
        match where_ {
            Place::None => {
                fs::create_dir(&leep)?;
                made_leep = true;
                *lock = Some(take_lock(root)?);
            }
            Place::Stray | Place::StrayParked(_) => {
                let parked = match where_ {
                    Place::StrayParked(p) => p.clone(),
                    _ => {
                        let p = root.join(format!("{DIR}.{name}"));
                        fs::rename(&leep, &p)?;
                        p
                    }
                };
                fault::at("stray-parked")?;
                if fs::symlink_metadata(&leep).is_err() {
                    fs::create_dir(&leep)?;
                }
                // From here a cut-off run is found by the next one, which
                // picks the parked `.leep` up beside it.
                set_mark(false)?;
                *lock = Some(take_lock(root)?);
                fs::create_dir(&records)?;
                fs::rename(&parked, records.join(STRAY))?;
                set_mark(true)?;
            }
            Place::Top => {
                set_mark(false)?;
                fs::create_dir(&records)?;
                move_old(&leep, &records)?;
                set_mark(true)?;
            }
            Place::Resumed(m) if !m.writing => {
                if fs::symlink_metadata(&records).is_err() {
                    fs::create_dir(&records)?;
                }
                let parked = root.join(format!("{DIR}.{name}"));
                if fs::symlink_metadata(&parked).is_ok() {
                    fs::rename(&parked, records.join(STRAY))?;
                }
                move_old(&leep, &records)?;
                set_mark(true)?;
            }
            Place::Resumed(_) => {
                // config.json and state.json at the top are a cut-off
                // run's own: written again below.
                for f in ["config.json", "state.json"] {
                    match fs::remove_file(leep.join(f)) {
                        Err(e) if e.kind() != std::io::ErrorKind::NotFound => return Err(e.into()),
                        _ => {}
                    }
                }
            }
        }
        fault::at("before-config")?;
        wc.save_config()?;
        wrote.push(leep.join("config.json"));
        fault::at("before-state")?;
        wc.save_state()?;
        wrote.push(leep.join("state.json"));
        let _ = fs::remove_file(leep.join(MARK));
        Ok(fs::symlink_metadata(&records)
            .is_ok()
            .then(|| records.clone()))
    })();
    let Err(e) = result else {
        return result;
    };
    // Undo: only this run's own files, then the old records back.
    for f in &wrote {
        let _ = fs::remove_file(f);
    }
    if made_leep {
        *lock = None;
        for f in fs::read_dir(&leep).into_iter().flatten().flatten() {
            if f.file_name().to_string_lossy().starts_with("lock") {
                let _ = fs::remove_file(f.path());
            }
        }
        let _ = fs::remove_dir(&leep);
        return Err(e);
    }
    let back = match where_ {
        Place::Top | Place::Resumed(_) => move_back(&leep, &records),
        // A stray `.leep` held no records; where it is now is named.
        _ => {
            let parked = match where_ {
                Place::StrayParked(p) => p.clone(),
                _ => root.join(format!("{DIR}.{name}")),
            };
            let now = [records.join(STRAY), parked]
                .into_iter()
                .find(|p| fs::symlink_metadata(p).is_ok());
            match now {
                Some(p) => Err(format!(
                    "what was at {} (a file or a link, no records) is at {}",
                    leep.display(),
                    p.display()
                )),
                None => Ok(()),
            }
        }
    };
    match back {
        Ok(()) => {
            let _ = fs::remove_file(leep.join(MARK));
            let _ = fs::remove_dir(&records);
            Err(e)
        }
        Err(where_now) => Err(CliError::user(format!(
            "{}; the old records were not all put back: {where_now}; run `leep init \
             --keep-files` again to finish",
            e.message()
        ))),
    }
}

/// A `replaced-N` name not taken in `leep`.
fn free_name(leep: &Path) -> String {
    let mut n = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |d| d.as_secs());
    loop {
        let name = format!("{REPLACED}{n}");
        if fs::symlink_metadata(leep.join(&name)).is_err() {
            return name;
        }
        n += 1;
    }
}

/// Move every entry of `leep` but those that stay into `records`, state.json
/// and config.json first.
fn move_old(leep: &Path, records: &Path) -> Result<()> {
    let mut names: Vec<String> = fs::read_dir(leep)?
        .flatten()
        .map(|e| e.file_name().to_string_lossy().into_owned())
        .filter(|n| !stays(n))
        .collect();
    names.sort_by_key(|n| (n != "state.json", n != "config.json", n.clone()));
    for (i, n) in names.iter().enumerate() {
        fault::at(&format!("move-{i}"))?;
        fs::rename(leep.join(n), records.join(n))?;
    }
    Ok(())
}

/// Move the old records back from `records` to the top of `leep`. On
/// failure, where they are now.
fn move_back(leep: &Path, records: &Path) -> std::result::Result<(), String> {
    let entries = fs::read_dir(records).map_err(|e| format!("{}: {e}", records.display()))?;
    let mut failed = Vec::new();
    for e in entries.flatten() {
        let to = leep.join(e.file_name());
        let res = if fs::symlink_metadata(&to).is_ok() {
            Err(std::io::Error::other("a file of that name is in the way"))
        } else if fault::on("move-back") {
            Err(std::io::Error::other("test fault at move-back"))
        } else {
            fs::rename(e.path(), &to)
        };
        if let Err(err) = res {
            failed.push(format!("{} ({err})", e.file_name().to_string_lossy()));
        }
    }
    if failed.is_empty() {
        Ok(())
    } else {
        Err(format!("{} is in {}", failed.join(", "), records.display()))
    }
}

fn report(
    ctx: &Ctx,
    kept: &Kept,
    base: ChangesetId,
    from: Source,
    head_base: bool,
    aside: Option<&Path>,
    not_carried: &[String],
) -> Result<()> {
    // A base newer than the files makes others' work look like changes
    // to take out; only the diff shows it.
    let check_diff = from == Source::Session || head_base;
    if ctx.json {
        return print_json(&serde_json::json!({
            "base": base,
            "base_from": from.word(),
            "kept_files": true,
            "changed": kept.changed,
            "added": kept.added,
            "deleted": kept.deleted,
            "markers": kept.markers,
            "moved_aside": aside,
            "not_carried_over": not_carried,
            "check_diff": check_diff,
        }));
    }
    outln!(
        "Initialized {} at {} (from {}), keeping the files here: {} changed, {} new (`leep \
         status` lists them)",
        ctx.wc.root.display(),
        short(base),
        from.words(),
        kept.changed,
        kept.added
    );
    if check_diff {
        outln!(
            "Look at `leep diff` before committing: this base may be newer than the files, and \
             lines it takes out that you did not touch are someone else's change; put your \
             edits into their version by hand instead."
        );
    }
    if let Some(a) = aside {
        outln!("The old records are kept at {}.", a.display());
    }
    if !kept.deleted.is_empty() {
        outln!(
            "{} of the base missing here {} kept as deleted; `leep restore PATH` brings one back.",
            crate::fmt::plural(kept.deleted.len(), "file"),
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
    use super::{stays, string_field};

    #[test]
    fn only_a_whole_value_is_read_from_cut_off_json() {
        let id = "ab".repeat(32);
        let t = format!("{{\"base\": \"{id}\",\"session\":\"s-1\",\"files\":{{\"a");
        assert_eq!(string_field(&t, "session").as_deref(), Some("s-1"));
        assert_eq!(string_field("{\"session\":\"s-", "session"), None);
        assert_eq!(string_field("{\"session\":null}", "session"), None);
        assert_eq!(string_field("{\"session\":\"a\\\"b\"}", "session"), None);
    }

    #[test]
    fn the_private_mark_and_the_lock_stay_in_place() {
        for n in [
            "private.json",
            "lock",
            "lock.holder",
            "lock.pid-7",
            "keep-files.json",
        ] {
            assert!(stays(n), "{n}");
        }
        assert!(stays("replaced-1798700000"));
        for n in ["config.json", "state.json", "agent.json", "cache"] {
            assert!(!stays(n), "{n}");
        }
    }
}
