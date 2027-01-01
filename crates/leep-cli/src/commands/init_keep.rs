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

/// What happens to an entry of the old `.leep`.
#[derive(Clone, Copy, Debug, PartialEq)]
enum Fate {
    /// Left where it is, read as before.
    Stays,
    /// Moved with the old records.
    Moves,
    /// Moved with the old records, and named as not carried over.
    Lost(&'static str),
}

/// Every name leep keeps in `.leep` and what happens to it. A name in
/// [`crate::records::KEPT`] missing here fails a test. Names not here move.
const ENTRIES: &[(&str, Fate)] = &[
    ("config.json", Fate::Moves),
    ("state.json", Fate::Moves),
    // The agent's own login and model: an agent in the folder goes on as
    // itself, not as the person.
    (crate::agent_env::FILE, Fate::Stays),
    (crate::wc_lock::LOCK_FILE, Fate::Stays),
    (crate::wc_lock::HOLDER_FILE, Fate::Stays),
    ("clock", Fate::Moves),
    ("abort-progress", Fate::Lost("an abort in progress")),
    ("bisect.json", Fate::Lost("a bisect")),
    // What an undo cut off had sent: it speaks of the old copy's server.
    (crate::commands::reflog::UNDO_FILE, Fate::Moves),
    (crate::notices::FILE, Fate::Moves),
    (crate::folder_session::FILE, Fate::Moves),
    // The link to a workspace's origin, and an origin's list of its
    // workspaces.
    (crate::commands::workspace::LINK_FILE, Fate::Stays),
    (crate::commands::workspace::LIST_FILE, Fate::Stays),
    ("tmp", Fate::Moves),
    (
        "saved",
        Fate::Lost("saved copies (kept with the old records)"),
    ),
    // Anything there, a link too, is the mark that keeps the copy private:
    // it guards the new copy as it guarded the old.
    (crate::private::FILE, Fate::Stays),
    (MARK, Fate::Stays),
];

fn fate(name: &str) -> Fate {
    if name.starts_with(crate::wc_lock::ALIVE_PREFIX) || name.starts_with(REPLACED) {
        return Fate::Stays;
    }
    ENTRIES
        .iter()
        .find(|(n, _)| *n == name)
        .map_or(Fate::Moves, |(_, f)| *f)
}

fn stays(name: &str) -> bool {
    fate(name) == Fate::Stays
}

/// `name` is `PREFIX` and digits only.
fn numbered(name: &str, prefix: &str) -> bool {
    name.strip_prefix(prefix)
        .is_some_and(|d| !d.is_empty() && d.bytes().all(|b| b.is_ascii_digit()))
}

/// A stray `.leep` a cut-off run parked beside the folder's `.leep`. A
/// run parks only a file or a link: a real folder of that name is the
/// user's.
fn parked_stray(root: &Path) -> Option<PathBuf> {
    let prefix = format!("{DIR}.{REPLACED}");
    fs::read_dir(root)
        .ok()?
        .flatten()
        .filter(|e| numbered(&e.file_name().to_string_lossy(), &prefix))
        .find(|e| fs::symlink_metadata(e.path()).is_ok_and(|m| !m.is_dir()))
        .map(|e| e.path())
}

/// `dir/name`, or `dir/name.N` for the first N free: nothing is moved over
/// an existing name.
fn free_in(dir: &Path, name: &str) -> PathBuf {
    let mut p = dir.join(name);
    let mut n = 1;
    while fs::symlink_metadata(&p).is_ok() {
        p = dir.join(format!("{name}.{n}"));
        n += 1;
    }
    p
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

/// Whether a `leep init --keep-files` run was cut off in `root`, as its
/// marker in `.leep` says. The damaged-copy hint then names the run that
/// finishes it first.
pub fn cut_off_in(root: &Path) -> bool {
    matches!(place(root), Ok(Place::Resumed(_)))
}

fn place(root: &Path) -> Result<Place> {
    let leep = root.join(DIR);
    let Ok(md) = fs::symlink_metadata(&leep) else {
        return Ok(parked_stray(root).map_or(Place::None, Place::StrayParked));
    };
    if md.file_type().is_symlink() || !md.is_dir() {
        return Ok(Place::Stray);
    }
    // Whoever made the folder may have written the marker: it counts only
    // when its records folder is a real folder in `.leep`, or, while
    // moving, not there yet.
    let mark = crate::records::read_plain(&leep.join(MARK), None)
        .ok()
        .and_then(|b| serde_json::from_slice::<Mark>(&b).ok())
        .filter(|m| {
            numbered(&m.records, REPLACED)
                && match fs::symlink_metadata(leep.join(&m.records)) {
                    Ok(md) => md.is_dir() && !md.file_type().is_symlink(),
                    Err(e) => e.kind() == std::io::ErrorKind::NotFound && !m.writing,
                }
        });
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
) -> Result<(ChangesetId, Source, Option<String>)> {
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
        return Ok((id, Source::At, None));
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
    // A session whose base cannot be one, beside a usable base from the
    // old records, is a sign that something is off: said in one line.
    let note = match usable.as_slice() {
        [(Source::State, _)] => why_not
            .iter()
            .find(|w| w.starts_with("your session"))
            .cloned(),
        _ => None,
    }
    .map(|w| format!("{w}; the base the old .leep/state.json names is used"));
    match usable.as_slice() {
        [(from, id)] => Ok((*id, *from, note)),
        [(a, x), (_, y)] if x == y => Ok((*x, *a, None)),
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
    let mut where_ = place(&root)?;
    // Held from here to the end where there is a `.leep` folder to hold it
    // in; commands run meanwhile wait. What is there is read again once it
    // is held.
    let mut _lock = None;
    if matches!(where_, Place::Top | Place::Resumed(_)) {
        _lock = Some(take_lock(&root)?);
        where_ = place(&root)?;
    }
    // A copy that can be read is never rebuilt, whatever a marker says: a
    // run cut off after its state.json was saved left a whole copy.
    if matches!(where_, Place::Top | Place::Resumed(_)) && WorkCopy::open(&root).is_ok() {
        let _ = fs::remove_file(leep.join(MARK));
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
        // Also while writing: a move back that failed part-way leaves some
        // old entries at the top, a state.json among them perhaps.
        (Some(r), Place::Resumed(_)) => Old::read(r, Some(leep.as_path())),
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
    let (base, from, note) = choose_base(&client, keep, &old, &target, &head)?;
    if let Some(n) = note.filter(|_| !json) {
        eprintln!("leep: note: {n}");
    }
    // Moved entries that matter, named as not carried over.
    let lost: Vec<&'static str> = match &records {
        Some(r) => ENTRIES
            .iter()
            .filter_map(|(n, f)| match f {
                Fate::Lost(what) => Some((n, *what)),
                _ => None,
            })
            .filter(|(n, _)| {
                fs::symlink_metadata(r.join(n)).is_ok()
                    || fs::symlink_metadata(leep.join(n)).is_ok()
            })
            .map(|(_, w)| w)
            .collect(),
        None => Vec::new(),
    };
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
    not_carried.extend(lost.into_iter().map(String::from));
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

/// Test-only fault points at each step of moving the old records and
/// writing the new ones, read in debug builds only.
#[doc(hidden)]
pub mod fault {
    /// Whether `LEEP_TEST_KEEP_FILES_FAIL=STEP[,STEP]` names `step`.
    pub fn on(step: &str) -> bool {
        named("LEEP_TEST_KEEP_FILES_FAIL", step)
    }

    #[cfg(debug_assertions)]
    fn named(var: &str, step: &str) -> bool {
        std::env::var(var).is_ok_and(|s| s.split(',').any(|x| x == step))
    }

    #[cfg(not(debug_assertions))]
    fn named(_: &str, _: &str) -> bool {
        false
    }

    /// With `LEEP_TEST_KEEP_FILES_PAUSE=STEP:PATH`, at `step` write
    /// `PATH.reached` and wait (up to 60 s) until `PATH` exists, so a test
    /// can act between two steps.
    pub fn pause(step: &str) {
        #[cfg(debug_assertions)]
        if let Some(path) = std::env::var("LEEP_TEST_KEEP_FILES_PAUSE")
            .ok()
            .and_then(|v| v.strip_prefix(&format!("{step}:")).map(String::from))
        {
            let _ = std::fs::write(format!("{path}.reached"), "");
            let until = std::time::Instant::now() + std::time::Duration::from_secs(60);
            while !std::path::Path::new(&path).exists() && std::time::Instant::now() < until {
                std::thread::sleep(std::time::Duration::from_millis(20));
            }
        }
        #[cfg(not(debug_assertions))]
        let _ = step;
    }

    /// Fail at `step` when [`on`] names it; with
    /// `LEEP_TEST_KEEP_FILES_ABORT=STEP`, end the process there, as a kill
    /// would.
    pub fn at(step: &str) -> crate::error::Result<()> {
        if named("LEEP_TEST_KEEP_FILES_ABORT", step) {
            std::process::abort();
        }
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
    let mut writing_began = false;
    let name = match where_ {
        Place::Resumed(m) => m.records.clone(),
        _ => free_name(root),
    };
    let records = leep.join(&name);
    let writing = matches!(where_, Place::Resumed(m) if m.writing);
    let mut parked: Option<PathBuf> = match where_ {
        Place::StrayParked(p) => Some(p.clone()),
        // Also beside a `.leep` that holds no records yet: a run cut off
        // between making the folder and writing the marker.
        Place::Top | Place::Resumed(_) => parked_stray(root),
        _ => None,
    };
    let mut made_leep = false;
    let result = (|| -> Result<Option<PathBuf>> {
        let set_mark = |writing: bool| {
            let m = Mark {
                records: name.clone(),
                writing,
            };
            crate::state::atomic_write(&leep.join(MARK), &serde_json::to_vec(&m)?)
        };
        match where_ {
            Place::None | Place::StrayParked(_) => {
                fault::pause("before-create");
                match fs::create_dir(&leep) {
                    Ok(()) => made_leep = true,
                    Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => {
                        return Err(CliError::user(format!(
                            "another run made {} meanwhile; nothing here was changed",
                            leep.display()
                        ))
                        .with_hint("run `leep init --keep-files` again once that run is done"))
                    }
                    Err(e) => return Err(e.into()),
                }
            }
            Place::Stray => {
                let p = root.join(format!("{DIR}.{name}"));
                fs::rename(&leep, &p)?;
                parked = Some(p);
                fault::at("stray-parked")?;
                fs::create_dir(&leep)?;
            }
            Place::Top | Place::Resumed(_) => {}
        }
        if lock.is_none() {
            *lock = Some(take_lock(root)?);
        }
        let has_records = matches!(where_, Place::Top | Place::Resumed(_)) || parked.is_some();
        if has_records && !writing {
            set_mark(false)?;
            if fs::symlink_metadata(&records).is_err() {
                fs::create_dir(&records)?;
            }
            if let Some(p) = &parked {
                fs::rename(p, free_in(&records, STRAY))?;
            }
            if matches!(where_, Place::Top | Place::Resumed(_)) {
                move_old(&leep, &records)?;
            }
            set_mark(true)?;
        } else if writing {
            // Whatever does not stay is at the top either because a move
            // back failed part-way (then its name is free in the records
            // folder, and it goes back there) or because a cut-off run
            // wrote it (then it goes in as NAME.unfinished). Nothing is
            // deleted.
            let top: Vec<_> = fs::read_dir(&leep)?
                .flatten()
                .map(|e| e.file_name())
                .filter(|n| !stays(&n.to_string_lossy()))
                .collect();
            for n in top {
                let n = n.to_string_lossy().into_owned();
                let to = match fs::symlink_metadata(records.join(&n)) {
                    Err(_) => records.join(&n),
                    Ok(_) => free_in(&records, &format!("{n}.unfinished")),
                };
                fs::rename(leep.join(&n), to)?;
            }
            if let Some(p) = &parked {
                fs::rename(p, free_in(&records, STRAY))?;
            }
        }
        // Every old entry that does not stay is in the records folder now:
        // any such name at the top from here on is this run's own.
        writing_began = true;
        fault::at("before-config")?;
        wc.save_config()?;
        fault::at("before-state")?;
        wc.save_state()?;
        fault::at("after-state")?;
        let _ = fs::remove_file(leep.join(MARK));
        Ok(has_records.then(|| records.clone()))
    })();
    let Err(e) = result else {
        return result;
    };
    // Undo: only this run's own files (config.json, state.json and what
    // saving them made, such as the clock), then the old records back.
    if writing_began {
        for f in fs::read_dir(&leep).into_iter().flatten().flatten() {
            let n = f.file_name();
            if !stays(&n.to_string_lossy()) {
                let _ = fs::remove_file(f.path()).or_else(|_| fs::remove_dir(f.path()));
            }
        }
    }
    match where_ {
        // Only a run that made `.leep` clears it.
        Place::None if !made_leep => Err(e),
        Place::None => {
            *lock = None;
            for f in fs::read_dir(&leep).into_iter().flatten().flatten() {
                let n = f.file_name();
                if n.to_string_lossy().starts_with("lock") || n == MARK {
                    let _ = fs::remove_file(f.path());
                }
            }
            let _ = fs::remove_dir(&leep);
            Err(e)
        }
        Place::Top | Place::Resumed(_) => match move_back(&leep, &records) {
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
        },
        // A stray `.leep` held no records: where it is now is named, and
        // the next run finishes.
        Place::Stray | Place::StrayParked(_) => {
            let now = [Some(records.join(STRAY)), parked]
                .into_iter()
                .flatten()
                .find(|p| fs::symlink_metadata(p).is_ok());
            match now {
                Some(p) if p != leep => Err(CliError::user(format!(
                    "{}; what was at {} (a file or a link, no records) is at {}; run `leep init \
                     --keep-files` again to finish",
                    e.message(),
                    leep.display(),
                    p.display()
                ))),
                _ => Err(e),
            }
        }
    }
}

/// A `replaced-N` name taken neither in `.leep` nor beside it.
fn free_name(root: &Path) -> String {
    let mut n = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |d| d.as_secs());
    loop {
        let name = format!("{REPLACED}{n}");
        let taken = |p: PathBuf| fs::symlink_metadata(p).is_ok();
        if !taken(root.join(DIR).join(&name)) && !taken(root.join(format!("{DIR}.{name}"))) {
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
        fs::rename(leep.join(n), free_in(records, n))?;
    }
    Ok(())
}

/// Move the old records back from `records` to the top of `leep`. On
/// failure, where they are now.
fn move_back(leep: &Path, records: &Path) -> std::result::Result<(), String> {
    // Nothing had moved yet.
    if fs::symlink_metadata(records).is_err() {
        return Ok(());
    }
    let mut entries: Vec<_> = fs::read_dir(records)
        .map_err(|e| format!("{}: {e}", records.display()))?
        .flatten()
        .collect();
    entries.sort_by_key(|e| e.file_name());
    let mut failed = Vec::new();
    for (i, e) in entries.iter().enumerate() {
        let to = leep.join(e.file_name());
        let res = if fs::symlink_metadata(&to).is_ok() {
            Err(std::io::Error::other("a file of that name is in the way"))
        } else if fault::on("move-back") || (i % 2 == 1 && fault::on("move-back-half")) {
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
    use super::{fate, free_in, numbered, parked_stray, stays, string_field, Fate, ENTRIES};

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
    fn the_private_mark_the_agent_and_the_lock_stay_in_place() {
        for n in [
            "private.json",
            "agent.json",
            "workspace.json",
            "workspaces.json",
            "lock",
            "lock.holder",
            "lock.pid-7",
            "keep-files.json",
        ] {
            assert!(stays(n), "{n}");
        }
        assert!(stays("replaced-1798700000"));
        for n in ["config.json", "state.json", "cache", "saved", "bisect.json"] {
            assert!(!stays(n), "{n}");
        }
        assert_eq!(fate("bisect.json"), Fate::Lost("a bisect"));
    }

    /// A name leep starts keeping in `.leep` gets a fate here too.
    #[test]
    fn every_kept_name_has_a_fate() {
        for n in crate::records::KEPT {
            assert!(ENTRIES.iter().any(|(e, _)| e == n), "{n}");
        }
    }

    #[test]
    fn only_a_numbered_stray_is_taken_as_parked() {
        let root = tempfile::tempdir().unwrap();
        let r = root.path();
        std::fs::create_dir(r.join(".leep.replaced-1")).unwrap();
        std::fs::write(r.join(".leep.replaced-x"), "").unwrap();
        assert_eq!(parked_stray(r), None, "a folder is the user's");
        std::fs::write(r.join(".leep.replaced-2"), "stray").unwrap();
        assert_eq!(parked_stray(r), Some(r.join(".leep.replaced-2")));
        #[cfg(unix)]
        {
            std::fs::remove_file(r.join(".leep.replaced-2")).unwrap();
            std::os::unix::fs::symlink("nowhere", r.join(".leep.replaced-3")).unwrap();
            assert_eq!(parked_stray(r), Some(r.join(".leep.replaced-3")));
        }
        assert!(numbered(".leep.replaced-12", ".leep.replaced-"));
        assert!(!numbered(".leep.replaced-", ".leep.replaced-"));
        assert!(!numbered(".leep.replaced-1x", ".leep.replaced-"));
        let d = tempfile::tempdir().unwrap();
        std::fs::write(d.path().join("a"), "").unwrap();
        std::fs::write(d.path().join("a.1"), "").unwrap();
        assert_eq!(free_in(d.path(), "a"), d.path().join("a.2"));
        assert_eq!(free_in(d.path(), "b"), d.path().join("b"));
    }
}
