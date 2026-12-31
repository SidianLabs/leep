//! `leep workspace`: more working copies of one repository on one machine,
//! each in its own folder on its own branch, sharing the object cache, so
//! several agents can work at once without seeing each other's files
//! (ADR 0133).
//!
//! The first working copy is the *origin*. `add` makes a *linked* one: its
//! `.leep/workspace.json` names the origin, and the origin's
//! `.leep/workspaces.json` lists it. Both are local files beside
//! `state.json`; the server knows nothing of them. `remove` deletes only a
//! folder linked both ways, and refuses while it holds anything that
//! exists nowhere else.

use std::collections::BTreeSet;
use std::fs;
use std::path::{Path, PathBuf};
use std::time::{SystemTime, UNIX_EPOCH};

use clap::{Args, Subcommand};
use leep_core::api::CasRefRequest;
use leep_core::{outln, refname, ChangesetId};
use serde::{Deserialize, Serialize};

use super::clone::make_stage;
use super::init::{head_of, make_in, Made};
use super::{print_json, Ctx};
use crate::agent_env::{self, AgentEnv};
use crate::client::Client;
use crate::error::{CliError, ErrorKind, Result};
use crate::fmt::{one_line, plural, short};
use crate::private::{self, Private};
use crate::state::{atomic_write, WorkCopy, DIR};
use crate::wc_lock::{self, Mode};

/// In a linked workspace: the origin it was made from.
pub const LINK_FILE: &str = "workspace.json";
/// In the origin: the workspaces made from it.
pub const LIST_FILE: &str = "workspaces.json";
/// How many untracked files a refusal names.
const NAMED: usize = 5;

/// What a forced remove keeps of the files leep does not track (ignored,
/// or outside a sparse copy's prefixes): those up to this size, ...
const KEEP_UNTRACKED_MAX: u64 = 64 * 1024;
/// ... at most this many, shallowest first. Build output and dependency
/// folders are what is left out.
const KEEP_UNTRACKED_COUNT: usize = 1000;
/// How many files not kept a remove names on stderr; `--json` lists more.
const NOT_KEPT_SHOWN: usize = 20;
/// How many files not kept the entry and `--json` list.
const NOT_KEPT_LISTED: usize = 1000;

#[derive(Subcommand, Debug)]
pub enum WorkspaceCmd {
    /// Make another working copy of this repository in a new folder, on its
    /// own branch and with its own agent session.
    Add(AddArgs),
    /// This working copy's origin and the workspaces made from it.
    List,
    /// Delete a workspace `add` made, refusing while it holds work that
    /// exists nowhere else.
    Remove(RemoveArgs),
}

#[derive(Args, Debug)]
pub struct AddArgs {
    /// Folder to make; it must not exist (default: beside the origin, named
    /// after it and the branch, e.g. `../repo-review-cli-foo`).
    pub path: Option<PathBuf>,
    /// Create this branch on the server, at this working copy's base (or
    /// --at), and work on it.
    #[arg(
        short = 'c',
        long = "create",
        value_name = "NAME",
        conflicts_with = "branch"
    )]
    pub create: Option<String>,
    /// With -c: where the new branch starts.
    #[arg(long, value_name = "REV", requires = "create")]
    pub at: Option<String>,
    /// Work on this existing branch (default: this working copy's ref).
    #[arg(short = 'b', long = "branch", value_name = "NAME")]
    pub branch: Option<String>,
    /// Check out only this path (repeatable), instead of this working copy's.
    #[arg(long = "prefix", value_name = "PATH", conflicts_with = "full")]
    pub prefixes: Vec<String>,
    /// Check out the whole repository, even if this working copy is sparse.
    #[arg(long)]
    pub full: bool,
    /// Hold and follow profile NAME of `.leepprofiles`, without the paths
    /// added beside this working copy's (default: this working copy's
    /// profile and added paths, if it follows one).
    #[arg(long, value_name = "NAME", conflicts_with_all = ["full", "prefixes"])]
    pub profile: Option<String>,
    /// The new folder's agent session key (default: a new one).
    #[arg(long, value_name = "KEY")]
    pub session: Option<String>,
}

#[derive(Args, Debug)]
pub struct RemoveArgs {
    /// The workspace's folder.
    pub path: PathBuf,
    /// Delete it even with uncommitted changes, untracked or ignored files,
    /// stashes or commits that have not landed. Never a folder `add` did
    /// not make. A copy of its edits, new files and small ignored files is
    /// kept first in this working copy (`leep saved`).
    #[arg(long)]
    pub force: bool,
    /// With `--force`: keep no copy of the work in it.
    #[arg(long, requires = "force")]
    pub no_keep: bool,
}

#[derive(Debug, Serialize, Deserialize)]
struct Link {
    origin: PathBuf,
    /// The session key `add` made for the folder, so `remove` ends only a
    /// session that was this folder's alone; not one given with
    /// `--session`, which may be another folder's too.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    generated_session: Option<String>,
}

#[derive(Debug, Default, Serialize, Deserialize)]
struct List {
    #[serde(default)]
    workspaces: Vec<Entry>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
struct Entry {
    root: PathBuf,
    /// Unix seconds.
    added: u64,
    /// The ref it was made on. A squash land points the folder at the
    /// squash's target, so its own name may no longer say where it is.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    made_for: Option<String>,
}

fn now() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |d| d.as_secs())
}

fn read_json<T: for<'de> Deserialize<'de>>(path: &Path) -> Result<Option<T>> {
    match crate::records::read_plain(path, None) {
        Ok(b) => serde_json::from_slice(&b)
            .map(Some)
            .map_err(|e| CliError::user(format!("bad {}: {e}", path.display()))),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(None),
        Err(e) => Err(CliError::user(format!(
            "cannot read {}: {e}",
            path.display()
        ))),
    }
}

fn link_of(root: &Path) -> Result<Option<Link>> {
    let link: Option<Link> = read_json(&root.join(DIR).join(LINK_FILE))?;
    if let Some(l) = &link {
        folder(LINK_FILE, "origin", &l.origin)?;
    }
    Ok(link)
}

fn list_of(origin: &Path) -> Result<List> {
    let list: List = read_json(&origin.join(DIR).join(LIST_FILE))?.unwrap_or_default();
    for w in &list.workspaces {
        folder(LIST_FILE, "workspaces.root", &w.root)?;
    }
    Ok(list)
}

/// A folder these files name: `add` records it absolute and canonical.
fn folder(file: &str, field: &str, p: &Path) -> Result<()> {
    let plain = p.is_absolute()
        && p.components().all(|c| {
            !matches!(
                c,
                std::path::Component::ParentDir | std::path::Component::CurDir
            )
        });
    if plain {
        return Ok(());
    }
    Err(crate::records::refused(
        file,
        field,
        &format!(
            "names {}, which is not an absolute folder",
            one_line(&p.display().to_string())
        ),
    ))
}

/// How many other working copies are linked with the one at `root`: the
/// workspaces it lists, and its origin if it is a workspace. Each keeps the
/// server it recorded when `leep config server` moves this one.
pub fn linked_count(root: &Path) -> usize {
    let listed = list_of(root).map_or(0, |l| l.workspaces.len());
    let origin = usize::from(matches!(link_of(root), Ok(Some(_))));
    listed + origin
}

fn save_list(origin: &Path, list: &List) -> Result<()> {
    atomic_write(
        &origin.join(DIR).join(LIST_FILE),
        &serde_json::to_vec_pretty(list)?,
    )
}

/// The origin of the working copy at `root`: the one its link names, or
/// itself.
fn origin_of(root: &Path) -> Result<PathBuf> {
    match link_of(root)? {
        Some(l) => Ok(l.origin),
        None => Ok(root.to_path_buf()),
    }
}

/// Change the origin's list under its working copy lock, the only working
/// copy lock this command holds at that moment.
fn edit_list(origin: &Path, f: impl FnOnce(&mut List)) -> Result<()> {
    let _lock = wc_lock::take(
        origin,
        Mode::Exclusive,
        "workspace",
        wc_lock::wait_from_env()?,
    )?;
    let mut list = list_of(origin)?;
    f(&mut list);
    save_list(origin, &list)
}

/// The other working copies linked with the one at `root` (its origin and
/// the origin's workspaces) whose target is `name`. Only a look, for a
/// note: a folder that is gone, cannot be read or now belongs to another
/// clone (its path used again) is left out.
pub fn others_on(root: &Path, name: &str) -> Vec<PathBuf> {
    let Ok(origin) = origin_of(root) else {
        return Vec::new();
    };
    let listed = list_of(&origin).map_or(Vec::new(), |l| l.workspaces);
    let ours = |r: &PathBuf| matches!(link_of(r), Ok(Some(l)) if l.origin == origin);
    let mine: Vec<PathBuf> = listed.into_iter().map(|w| w.root).filter(ours).collect();
    std::iter::once(origin.clone())
        .chain(mine)
        .filter(|r| r != root && target_of(r).as_deref() == Some(name))
        .collect()
}

/// The target ref in the config of the working copy at `root`, read
/// alone: its state can be many MB, and this runs on every switch.
fn target_of(root: &Path) -> Option<String> {
    #[derive(Deserialize)]
    struct Target {
        #[serde(default = "trunk")]
        target_ref: String,
    }
    fn trunk() -> String {
        super::status::TRUNK.to_string()
    }
    crate::records::check_dir(root).ok()?;
    let b = crate::records::read_plain(&root.join(DIR).join("config.json"), None).ok()?;
    serde_json::from_slice::<Target>(&b)
        .ok()
        .map(|t| t.target_ref)
}

/// The note for a working copy that just went onto `name` while others of
/// the same clone are on it too: lands from each go onto the one ref, so
/// one folder's land moves the ref under the other's commits. None for
/// the trunk, where the origin usually is and every change starts.
pub fn shared_ref_note(name: &str, others: &[PathBuf]) -> Option<String> {
    if name == super::status::TRUNK {
        return None;
    }
    let first = others.first()?;
    let who = match others.len() {
        1 => format!("workspace {} is", first.display()),
        2 => format!("{} and 1 other are", first.display()),
        n => format!("{} and {} others are", first.display(), n - 1),
    };
    Some(format!(
        "note: {who} on {name} too, so lands from both go onto {name} (`leep workspace list` \
         shows where each folder is)"
    ))
}

pub fn run(ctx: &mut Ctx, cmd: &WorkspaceCmd) -> Result<i32> {
    match cmd {
        WorkspaceCmd::Add(a) => add(ctx, a),
        WorkspaceCmd::List => list(ctx),
        WorkspaceCmd::Remove(a) => remove(ctx, a),
    }
}

/// Refuse a server URL with a user name or password in it without
/// printing it: the new folder would keep the credential on disk.
fn refuse_credentials(server: &str) -> Result<()> {
    let has = reqwest::Url::parse(server)
        .map(|u| !u.username().is_empty() || u.password().is_some())
        .unwrap_or_else(|_| server.contains('@'));
    if has {
        return Err(CliError::user(
            "this working copy's server URL has a user name or password in it, and leep \
             workspace add does not copy a credential into a new folder; nothing was made",
        )
        .with_hint(
            "set the server URL without it in .leep/config.json here (`leep init --server URL` \
             makes one), and sign in with `leep auth login` or set LEEP_TOKEN",
        ));
    }
    Ok(())
}

/// The folder name for `target_ref`: `/` and anything unusual become `-`.
fn slug(target_ref: &str) -> String {
    let s: String = target_ref
        .chars()
        .map(|c| {
            if c.is_ascii_alphanumeric() || matches!(c, '.' | '_' | '-') {
                c
            } else {
                '-'
            }
        })
        .collect();
    s.trim_matches(|c| c == '-' || c == '.').to_string()
}

/// Where the new folder goes, its parent folder (which must exist) and its
/// name. Refuses a path that exists, and one inside a working copy, whose
/// status would list every file of the new one.
fn place(given: Option<&Path>, origin: &Path, target_ref: &str) -> Result<(PathBuf, String)> {
    let path = match given {
        Some(p) => std::env::current_dir()?.join(p),
        None => {
            let name = origin
                .file_name()
                .and_then(|n| n.to_str())
                .unwrap_or("leep");
            let parent = origin.parent().unwrap_or(origin);
            parent.join(format!("{name}-{}", slug(target_ref)))
        }
    };
    if fs::symlink_metadata(&path).is_ok() {
        return Err(CliError::user(format!(
            "{} already exists; nothing was made",
            path.display()
        ))
        .with_hint("name a new folder: `leep workspace add PATH`"));
    }
    let name = path
        .file_name()
        .and_then(|n| n.to_str())
        .filter(|n| *n != "." && *n != "..")
        .ok_or_else(|| CliError::user(format!("{} names no new folder", path.display())))?
        .to_string();
    let parent = path
        .parent()
        .ok_or_else(|| CliError::user(format!("{} names no new folder", path.display())))?;
    let parent = crate::paths::canonical(parent).map_err(|_| {
        CliError::user(format!(
            "{} does not exist; make it first",
            parent.display()
        ))
    })?;
    if let Some(wc) = wc_lock::root_of(&parent) {
        return Err(CliError::user(format!(
            "{} is inside the working copy {}, whose status would list every file of the \
             new one; nothing was made",
            path.display(),
            wc.display()
        ))
        .with_hint("put it beside the working copy, for example `../NAME`"));
    }
    Ok((parent.join(&name), name))
}

/// Which token commands in the new folder will use, as far as this command
/// can tell (`LEEP_TOKEN`, then the stored login), for the warning when the
/// origin has an agent token of its own that is not carried over.
fn token_source(server: &str) -> &'static str {
    if std::env::var("LEEP_TOKEN").is_ok_and(|t| !t.trim().is_empty()) {
        "LEEP_TOKEN"
    } else if super::auth::stored_token(server).is_some() {
        "login"
    } else {
        "none"
    }
}

#[derive(Serialize)]
struct Added {
    path: PathBuf,
    target_ref: String,
    created_branch: bool,
    base: Option<ChangesetId>,
    written: usize,
    session: String,
    prefixes: Vec<String>,
    private: bool,
    /// Where the new folder's token comes from: `LEEP_TOKEN`, `login`
    /// (`leep auth login`) or `none`.
    token_source: &'static str,
    /// The origin has an agent token of its own (`leep env set
    /// --token-stdin`), which the new folder does not share.
    agent_token_not_copied: bool,
    /// The origin keeps a token in `.leep/config.json`, not copied.
    config_token_not_copied: bool,
    warnings: Vec<String>,
    /// Other working copies of the same clone already on the branch.
    #[serde(skip_serializing_if = "Vec::is_empty")]
    others_on_ref: Vec<PathBuf>,
    /// The ref the new branch is stacked on: it started at the base of
    /// this working copy, which is on that ref, not on `main`.
    #[serde(skip_serializing_if = "Option::is_none")]
    stacked_on: Option<String>,
}

fn add(ctx: &mut Ctx, args: &AddArgs) -> Result<i32> {
    let src = &ctx.wc;
    let origin = origin_of(&src.root)?;
    let server = src.config.server.clone();
    refuse_credentials(&server)?;
    let private = private::marked_root(&src.root).is_some();
    if private && args.create.is_some() {
        // `private::writes` refuses first; this keeps it so if that changes.
        return Err(CliError::user(
            "this checkout is private, and `-c` would create a branch on the server; nothing \
             was made",
        )
        .with_hint("use an existing branch with -b NAME, or none for this working copy's ref"));
    }
    if let Some(k) = &args.session {
        leep_core::coord::check_key("a session key", k).map_err(CliError::from)?;
    }

    // Everything the server is asked comes before anything is written.
    let client = &ctx.client;
    let (target_ref, head, create_at) = match (&args.create, &args.branch) {
        (Some(name), _) => {
            refname::validate(name).map_err(CliError::from)?;
            if client.get_ref(name)?.target.is_some() {
                return Err(CliError::user(format!(
                    "branch {name} already exists; nothing was made"
                ))
                .with_hint(format!("work on it with `leep workspace add -b {name}`")));
            }
            let at = match &args.at {
                Some(r) => ctx.remote().resolve(r)?,
                None => src.state.base.ok_or_else(|| {
                    CliError::user("this working copy has no base yet; give --at REV")
                })?,
            };
            (name.clone(), Some(at), Some(at))
        }
        (None, Some(name)) => {
            let Some(h) = head_of(client, name)? else {
                return Err(CliError::new(
                    ErrorKind::NotFound,
                    format!("the server has no branch {name}; nothing was made"),
                )
                .with_hint(format!("create it with `leep workspace add -c {name}`")));
            };
            (name.clone(), Some(h), None)
        }
        (None, None) => {
            let name = src.config.target_ref.clone();
            let h = head_of(client, &name)?;
            (name, h, None)
        }
    };
    // A profile is taken as the new folder's base has it.
    let (prefixes, profile, extra) = if args.full {
        (Vec::new(), None, Vec::new())
    } else if let Some(name) = &args.profile {
        let at = head.ok_or_else(|| {
            CliError::user(format!(
                "ref {target_ref} does not exist yet, so it has no profiles"
            ))
        })?;
        let paths = crate::profiles::prefixes_at(client, &at, name, &[])?;
        (paths, Some(name.clone()), Vec::new())
    } else if !args.prefixes.is_empty() {
        (args.prefixes.clone(), None, Vec::new())
    } else if let (Some(name), Some(at)) = (&src.config.profile, head) {
        let extra = src.config.extra.clone();
        match crate::profiles::prefixes_at(client, &at, name, &extra) {
            Ok(paths) => (paths, Some(name.clone()), extra),
            Err(e) if e.kind() == ErrorKind::User => {
                eprintln!(
                    "warning: profile [{name}] is not followed at {}: {e}; the new folder \
                     takes this working copy's paths",
                    short(at)
                );
                (src.config.prefixes.clone(), Some(name.clone()), extra)
            }
            Err(e) => return Err(e),
        }
    } else {
        (
            src.config.prefixes.clone(),
            src.config.profile.clone(),
            src.config.extra.clone(),
        )
    };
    let (path, name) = place(args.path.as_deref(), &origin, &target_ref)?;
    let parent = path.parent().unwrap_or(&path).to_path_buf();

    let created = if let Some(at) = create_at {
        let resp = client.cas_ref(
            &target_ref,
            &CasRefRequest {
                expected: None,
                new: Some(at),
                ..CasRefRequest::default()
            },
        )?;
        if !resp.ok {
            return Err(CliError::user(format!(
                "branch {target_ref} already exists; nothing was made"
            )));
        }
        true
    } else {
        false
    };
    // From here a failure leaves no folder and no link; a branch it
    // created stays, and the error says so.
    let kept = |e: CliError| -> CliError {
        if created {
            let note = format!(
                "branch {target_ref} was created on the server at {} and is kept: work on it \
                 with `leep workspace add -b {target_ref}`, or delete it with `leep branch -D \
                 {target_ref}`",
                short(create_at.expect("created has a start"))
            );
            let hint = match e.hint() {
                Some(h) => format!("{h}\n{note}"),
                None => note,
            };
            e.with_hint(hint)
        } else {
            e
        }
    };

    let session = args.session.clone().unwrap_or_else(super::session::new_key);
    let stage = make_stage(&parent, &name).map_err(kept)?;
    let undo = |e: CliError| {
        let _ = fs::remove_dir_all(&stage);
        kept(e)
    };
    let made = make_in(
        ctx.client.clone(),
        &server,
        &target_ref,
        &prefixes,
        (profile.clone(), extra.clone()),
        &stage,
        None,
        ctx.cache.clone(),
        ctx.json,
        head,
        false,
    )
    .map_err(undo)?;
    let Made {
        ctx: new, written, ..
    } = made;
    let model = AgentEnv::load(&src.root.join(DIR).join(agent_env::FILE))
        .ok()
        .and_then(|e| e.model);
    let finish = |mut new: WorkCopy| -> Result<()> {
        // The private mark first, before the folder can be found by name.
        if private {
            Private {
                since: now() as i64,
                note: Some(format!("carried over from {}", src.root.display())),
            }
            .save(&new.root)?;
        }
        new.config.author = src.config.author.clone();
        new.config.commit = src.config.commit.clone();
        new.config.land = src.config.land.clone();
        new.config.profile = profile.clone();
        new.config.extra = extra.clone();
        new.save_config()?;
        AgentEnv {
            session: Some(session.clone()),
            model,
            token_file: None,
            token_server: None,
        }
        .save(&new.root.join(DIR).join(agent_env::FILE))?;
        atomic_write(
            &new.root.join(DIR).join(LINK_FILE),
            &serde_json::to_vec_pretty(&Link {
                origin: origin.clone(),
                generated_session: args.session.is_none().then(|| session.clone()),
            })?,
        )
    };
    let stage_root = new.wc.root.clone();
    finish(new.wc).map_err(undo)?;
    if let Err(e) = fs::rename(&stage_root, &path) {
        return Err(undo(CliError::user(format!(
            "could not move the new workspace into {}: {e}; nothing was made",
            path.display()
        ))));
    }
    let root = crate::paths::canonical(&path)?;
    if let Err(e) = edit_list(&origin, |l| {
        l.workspaces.retain(|w| w.root != root);
        l.workspaces.push(Entry {
            root: root.clone(),
            added: now(),
            made_for: Some(target_ref.clone()),
        });
    }) {
        let _ = fs::remove_dir_all(&root);
        return Err(kept(e));
    }
    ctx.cache.register(&root);

    let agent_token = AgentEnv::load(&src.root.join(DIR).join(agent_env::FILE))
        .is_ok_and(|e| e.token_file.is_some());
    let mut warnings = Vec::new();
    let source = token_source(&server);
    if agent_token {
        warnings.push(format!(
            "this working copy has its own agent token (`leep env`), and the new folder does \
             not share it: commands there use {}, which may be a person's login with wider \
             access than the agent's. Give it its own: `leep auth agent NAME | leep env set \
             --token-stdin` in the new folder",
            match source {
                "LEEP_TOKEN" => "LEEP_TOKEN",
                "login" => "your stored login (`leep auth login`)",
                _ => "no token at all",
            }
        ));
    }
    if src.config.token.is_some() {
        warnings.push(
            "this working copy keeps a token in .leep/config.json; it was not copied, so \
             commands in the new folder use LEEP_TOKEN or your stored login"
                .to_string(),
        );
    }
    let caller = std::env::var(agent_env::SESSION_ENV)
        .ok()
        .filter(|s| agent_env::loaded().caller_session && !s.trim().is_empty());
    if caller.is_some_and(|c| c.trim() != session) {
        warnings.push(format!(
            "LEEP_AGENT_SESSION is set in this shell and wins over the new folder's key: in \
             the shell that works there, `unset LEEP_AGENT_SESSION` or `export \
             LEEP_AGENT_SESSION={session}`"
        ));
    }
    if std::env::var(agent_env::PATH_ENV).is_ok_and(|p| !p.trim().is_empty()) {
        warnings.push(format!(
            "{} is set in this shell and names another agent environment file, which wins \
             over the new folder's .leep/agent.json and its session key: unset it in the \
             shell that works there",
            agent_env::PATH_ENV
        ));
    }
    let base = new_base(&root, head);
    let stacked = created
        .then(|| {
            super::branch::stacked_on(
                &ctx.client,
                &src.config.target_ref,
                &target_ref,
                args.at.is_some(),
            )
        })
        .flatten();
    let sharing = if created {
        Vec::new()
    } else {
        others_on(&root, &target_ref)
    };
    if ctx.json {
        print_json(&Added {
            path: root,
            target_ref,
            created_branch: created,
            base,
            written,
            session,
            prefixes,
            private,
            token_source: source,
            agent_token_not_copied: agent_token,
            config_token_not_copied: src.config.token.is_some(),
            warnings,
            others_on_ref: sharing,
            stacked_on: stacked,
        })?;
        return Ok(0);
    }
    let how = if created {
        format!(" (new, at {})", short(create_at.expect("created")))
    } else {
        String::new()
    };
    match base {
        Some(id) => outln!(
            "Added workspace {} on branch {target_ref}{how} at {} ({})",
            root.display(),
            short(id),
            plural(written, "file")
        ),
        None => outln!(
            "Added workspace {} on branch {target_ref}, which does not exist yet; the first \
             `leep land` there creates it",
            root.display()
        ),
    }
    if let Some(on) = &stacked {
        let how = format!(
            "`leep workspace remove {}`, `leep branch -d {}`, then `leep workspace add -c {} --at {}`",
            shell_dir(&root),
            super::log_lines::shell_word(&target_ref),
            super::log_lines::shell_word(&target_ref),
            super::clone::DEFAULT_REF
        );
        eprintln!("{}", super::branch::stacked_note(on, &target_ref, &how));
    }
    if private {
        outln!("It is private, as this checkout is (`leep private`).");
    }
    outln!(
        "Its agent session is {session}, kept in its .leep/agent.json: every leep command \
         run there uses it."
    );
    outln!("{}", next_step(&root));
    for w in warnings {
        eprintln!("warning: {w}");
    }
    if let Some(note) = shared_ref_note(&target_ref, &sharing) {
        eprintln!("{note}");
    }
    Ok(0)
}

/// The command to run next, as one line a POSIX shell runs as printed:
/// declare the session the folder's key names.
fn next_step(root: &Path) -> String {
    format!(
        "Next: cd {} && leep session start -t \"what you will do there\"",
        shell_dir(root)
    )
}

/// `root` as a shell word to paste.
fn shell_dir(root: &Path) -> String {
    let p = root.display().to_string();
    let safe = p
        .chars()
        .all(|c| c.is_ascii_alphanumeric() || matches!(c, '/' | '.' | '_' | '-' | ':' | '\\'));
    if safe {
        p
    } else {
        format!("'{}'", p.replace('\'', r"'\''"))
    }
}

fn new_base(root: &Path, head: Option<ChangesetId>) -> Option<ChangesetId> {
    WorkCopy::open(root)
        .ok()
        .and_then(|w| w.state.base)
        .or(head)
}

#[derive(Serialize)]
struct Listed {
    root: PathBuf,
    origin: bool,
    current: bool,
    /// `present`, `missing` or `unreadable`.
    status: &'static str,
    target_ref: Option<String>,
    /// The ref `add` made it on, for a workspace added by a leep that
    /// records it; the origin has none.
    made_for: Option<String>,
    base: Option<ChangesetId>,
    /// Uncommitted changes; `None` when it could not be looked at (missing,
    /// or another command holds it).
    changes: Option<bool>,
}

fn look(root: &Path, origin: bool, here: &Path, made_for: Option<String>) -> Listed {
    let mut l = Listed {
        root: root.to_path_buf(),
        origin,
        current: root == here,
        status: "present",
        target_ref: None,
        made_for,
        base: None,
        changes: None,
    };
    if !root.join(DIR).is_dir() {
        l.status = "missing";
        return l;
    }
    let Ok(wc) = WorkCopy::open(root) else {
        l.status = "unreadable";
        return l;
    };
    l.target_ref = Some(wc.config.target_ref.clone());
    l.base = wc.state.base;
    // Only a look: a command at work there is not waited for.
    if let Ok(_lock) = wc_lock::take(root, Mode::Shared, "workspace list", Default::default()) {
        l.changes = crate::status::status(&wc).ok().map(|s| !s.is_clean());
    }
    l
}

fn list(ctx: &mut Ctx) -> Result<i32> {
    let here = ctx.wc.root.clone();
    let origin = origin_of(&here)?;
    let mut rows = vec![look(&origin, true, &here, None)];
    for w in list_of(&origin)?.workspaces {
        rows.push(look(&w.root, false, &here, w.made_for));
    }
    if ctx.json {
        print_json(&serde_json::json!({ "workspaces": rows }))?;
        return Ok(0);
    }
    for r in rows {
        let changes = match (r.status, r.changes) {
            ("present", Some(true)) => "changes",
            ("present", Some(false)) => "clean",
            ("present", None) => "busy",
            (s, _) => s,
        };
        let moved = match (&r.made_for, &r.target_ref) {
            (Some(made), Some(now)) if made != now => format!("  (made for {})", one_line(made)),
            _ => String::new(),
        };
        outln!(
            "{} {}  {}  {}  {changes}{}{moved}",
            if r.current { "*" } else { " " },
            r.root.display(),
            r.target_ref.as_deref().map(one_line).unwrap_or_default(),
            r.base.map(short).unwrap_or_else(|| "-".into()),
            if r.origin { "  (origin)" } else { "" }
        );
    }
    Ok(0)
}

/// What `remove` sees in a folder before it deletes it, and again after
/// it has moved it out of sight: every file (and link, not followed) but
/// `.leep`'s own, with its size and mtime, so an edit made in between shows.
#[derive(Debug, Default, PartialEq, Eq)]
struct Snapshot {
    files: std::collections::BTreeMap<String, (u64, Option<SystemTime>)>,
    /// Files whose path is not UTF-8, so no tracked path, by their real
    /// path from the root; [`odd_name`] prints one.
    odd: std::collections::BTreeMap<PathBuf, (u64, Option<SystemTime>)>,
    /// Folders inside that are working copies of their own (`.leep`), as
    /// printed.
    nested: Vec<String>,
    /// Folders inside on another device: mounted file systems, as printed.
    mounts: Vec<String>,
}

/// The device a folder is on, to stop at mount points. Unix only: on
/// Windows a volume mounted in a folder is a reparse point, which, like a
/// junction or a link, is not followed (`fs::remove_dir_all` never follows
/// one either), so nothing is lost there by not knowing the device.
#[cfg(unix)]
fn device(_path: &Path, md: &fs::Metadata) -> Option<u64> {
    use std::os::unix::fs::MetadataExt;
    Some(md.dev())
}

#[cfg(not(unix))]
fn device(_path: &Path, _md: &fs::Metadata) -> Option<u64> {
    None
}

fn snapshot(root: &Path) -> Result<Snapshot> {
    snapshot_with(root, &device)
}

fn snapshot_with(
    root: &Path,
    device: &dyn Fn(&Path, &fs::Metadata) -> Option<u64>,
) -> Result<Snapshot> {
    let mut out = Snapshot::default();
    let home = device(root, &fs::symlink_metadata(root)?);
    // The real path to walk, and its `/`-separated name when every part of
    // it is UTF-8 (only those can be tracked paths).
    let mut todo = vec![(PathBuf::new(), Some(String::new()))];
    while let Some((rel, at)) = todo.pop() {
        let print = |rel: &Path, at: &Option<String>| match at {
            Some(p) => crate::fmt::quote_path("", p),
            None => odd_name(rel),
        };
        for e in fs::read_dir(root.join(&rel))? {
            let e = e?;
            let file_name = e.file_name();
            let r = rel.join(&file_name);
            let name = match (&at, file_name.to_str()) {
                (Some(a), Some(n)) if a.is_empty() => Some(n.to_owned()),
                (Some(a), Some(n)) => Some(format!("{a}/{n}")),
                _ => None,
            };
            let md = fs::symlink_metadata(e.path())?;
            if file_name == DIR {
                if !rel.as_os_str().is_empty() {
                    out.nested.push(print(&rel, &at));
                }
                continue;
            }
            if md.is_dir() {
                if device(&e.path(), &md) != home {
                    out.mounts.push(print(&r, &name));
                    continue;
                }
                todo.push((r, name));
            } else if let Some(shown) = name {
                out.files.insert(shown, (md.len(), md.modified().ok()));
            } else {
                out.odd.insert(r, (md.len(), md.modified().ok()));
            }
        }
    }
    out.nested.sort();
    out.mounts.sort();
    Ok(out)
}

/// The files on disk that are neither tracked nor changed. Where the disk
/// ignores case, a path is taken for a tracked one as `leep status` takes
/// it ([`crate::status::fold_dir_case`]): only when that tracked file is
/// not on disk under its own spelling and the file name is the same, so a
/// second file whose spelling differs only in case is still named.
fn untracked_on_disk<V>(
    on_disk: &std::collections::BTreeMap<String, V>,
    tracked: &std::collections::BTreeMap<String, crate::state::FileState>,
    changed: &BTreeSet<String>,
    fold: bool,
) -> Vec<String> {
    let names: std::collections::BTreeMap<String, ()> =
        on_disk.keys().map(|p| (p.clone(), ())).collect();
    let names = if fold {
        crate::status::fold_dir_case(names, tracked)
    } else {
        names
    };
    names
        .into_keys()
        .filter(|p| !tracked.contains_key(p) && !changed.contains(p))
        .collect()
}

/// Why `wc` holds work that exists nowhere else, one line each.
fn what_would_be_lost(
    ctx: &Ctx,
    wc: &WorkCopy,
    on_disk: &Snapshot,
    origin_ref: Option<String>,
) -> Vec<String> {
    let mut why = Vec::new();
    let st = &wc.state;
    if st.materializing.is_some() || st.overlaying.is_some() {
        why.push("a command that writes files was cut off part-way there".into());
    }
    if st.merge_in_progress.is_some() || st.pick_in_progress.is_some() || st.resolving.is_some() {
        why.push("a merge, cherry-pick, revert or land is in progress".into());
    }
    if !st.conflicts.is_empty() || !st.unresolved.is_empty() {
        why.push("it has conflicts to resolve".into());
    }
    if wc.root.join(DIR).join("bisect.json").exists() {
        why.push("a bisect is running".into());
    }
    if !st.stashes.is_empty() {
        why.push(format!("it has {}", plural(st.stashes.len(), "stash")));
    }
    if !st.left_behind.is_empty() {
        why.push(format!(
            "a switch left {} on no branch (`leep branch --left` there)",
            plural(st.left_behind.len(), "commit")
        ));
    }
    let changed: BTreeSet<String> = match crate::status::status(wc) {
        Ok(s) => s.entries.into_iter().map(|e| e.path).collect(),
        Err(e) => {
            why.push(format!("its status could not be read: {e}"));
            BTreeSet::new()
        }
    };
    if !changed.is_empty() {
        why.push(format!(
            "it has uncommitted changes: {}",
            named(changed.iter().map(String::as_str))
        ));
    }
    let untracked = untracked_on_disk(
        &on_disk.files,
        &wc.state.files,
        &changed,
        crate::status::folds_case(&wc.root),
    );
    // Outside a sparse copy's prefixes, by the rule `leep status` lists by
    // (ignored files included here).
    let scope = crate::status::OutsideScope::new(wc);
    let (outside, other): (Vec<String>, Vec<String>) = untracked
        .into_iter()
        .partition(|p| scope.as_ref().is_some_and(|s| s.outside(p)));
    if !outside.is_empty() {
        why.push(format!(
            "it has untracked files outside its prefixes, which no commit there could record: {}",
            listed(
                outside
                    .iter()
                    .map(|p| crate::fmt::quote_path("", p))
                    .collect()
            )
        ));
    }
    let other: Vec<String> = other
        .into_iter()
        .map(|p| crate::fmt::quote_path("", &p))
        .chain(on_disk.odd.keys().map(|p| odd_name(p)))
        .collect();
    if !other.is_empty() {
        why.push(format!(
            "it has files leep does not track (ignored, or with a \
             name that is not UTF-8), which may exist nowhere else: {}",
            listed(other)
        ));
    }
    if wc.config.server != ctx.wc.config.server {
        why.push("it names another server, so its commits cannot be checked".into());
        return why;
    }
    let target = &wc.config.target_ref;
    let head = match ctx.client.get_ref(target) {
        Ok(r) => r.target,
        Err(e) => {
            why.push(format!("cannot check that its commits landed: {e}"));
            return why;
        }
    };
    let Some(head) = head else {
        why.push(format!(
            "its branch {} no longer exists on the server",
            one_line(target)
        ));
        return why;
    };
    let Some(base) = st.base else {
        return why;
    };
    // Landed on its own branch, or on the origin's ref (a workspace's work
    // often lands on main straight from it).
    let mut heads = vec![(target.clone(), head)];
    if let Some(o) = origin_ref.filter(|o| o != target) {
        if let Ok(Some(h)) = ctx.client.get_ref(&o).map(|r| r.target) {
            heads.push((o, h));
        }
    }
    let mut landed = false;
    for (_, h) in &heads {
        match ctx.client.merge_base(&base, h) {
            Ok(m) if m.base == Some(base) => {
                landed = true;
                break;
            }
            Ok(_) => {}
            Err(e) => {
                why.push(format!("cannot check that its commits landed: {e}"));
                return why;
            }
        }
    }
    if !landed {
        let on: Vec<String> = heads.iter().map(|(n, _)| one_line(n)).collect();
        why.push(format!(
            "its base {} has not landed on {}",
            short(base),
            on.join(" or ")
        ));
    }
    why
}

fn named<'a>(paths: impl Iterator<Item = &'a str>) -> String {
    listed(paths.map(|p| crate::fmt::quote_path("", p)).collect())
}

/// [`named`] for names already made printable.
fn listed(all: Vec<String>) -> String {
    let more = all.len().saturating_sub(NAMED);
    let mut s: Vec<String> = all.into_iter().take(NAMED).collect();
    if more > 0 {
        s.push(format!("and {more} more"));
    }
    s.join(", ")
}

/// The folder at `path` and its origin, when it is a workspace `add` made:
/// its link names an origin, the origin's list holds it, both resolved
/// through symbolic links, and it is not the origin itself.
fn linked(path: &Path) -> Result<(PathBuf, PathBuf, Link)> {
    let not_linked = |why: &str| {
        CliError::user(format!(
            "{} is not a workspace `leep workspace add` made ({why}); leep workspace remove \
             deletes nothing else, even with --force",
            path.display()
        ))
    };
    let target = crate::paths::canonical(path).map_err(|_| not_linked("it does not exist"))?;
    let link = link_of(&target)
        .ok()
        .flatten()
        .ok_or_else(|| not_linked("it has no .leep/workspace.json"))?;
    let origin = crate::paths::canonical(&link.origin)
        .map_err(|_| not_linked("the origin it names is gone"))?;
    if origin == target {
        return Err(not_linked("it names itself as its origin"));
    }
    let listed = list_of(&origin)?
        .workspaces
        .iter()
        .any(|w| crate::paths::canonical(&w.root).is_ok_and(|r| r == target));
    if !listed {
        return Err(not_linked("its origin does not list it"));
    }
    Ok((target, origin, link))
}

/// A name beside `target` that nothing has, to move it out of sight to.
fn hidden_name(target: &Path) -> Result<PathBuf> {
    let name = target
        .file_name()
        .map(|n| n.to_string_lossy().into_owned())
        .unwrap_or_default();
    let parent = target.parent().unwrap_or(target);
    let pid = std::process::id();
    for n in 0..1000 {
        let p = parent.join(format!(".{name}.leep-removing-{pid}-{n}"));
        if fs::symlink_metadata(&p).is_err() {
            return Ok(p);
        }
    }
    Err(CliError::user(format!(
        "no free name beside {} to move it to; nothing was deleted",
        target.display()
    )))
}

/// Move `hidden` back to `target` and refuse with `why`; if it cannot go
/// back, say where it is. Nothing is deleted either way.
fn put_back(hidden: &Path, target: &Path, why: String) -> CliError {
    match fs::rename(hidden, target) {
        Ok(()) => CliError::user(format!(
            "{} was not removed: {why}; it is as it was",
            target.display()
        )),
        Err(e) => CliError::user(format!(
            "{} was not removed: {why}; it could not be moved back ({e}) and is now at {}; \
             nothing in it was deleted",
            target.display(),
            hidden.display()
        ))
        .with_hint(format!(
            "move it back by hand: mv '{}' '{}'",
            hidden.display(),
            target.display()
        )),
    }
}

/// The files that differ between `a` and `b`, as printed.
fn changed_between(a: &Snapshot, b: &Snapshot) -> Vec<String> {
    type Files<K> = std::collections::BTreeMap<K, (u64, Option<SystemTime>)>;
    fn diff<K: Ord + Clone>(a: &Files<K>, b: &Files<K>) -> Vec<K> {
        let mut out: Vec<K> = a
            .iter()
            .filter(|(p, v)| b.get(*p) != Some(v))
            .map(|(p, _)| p.clone())
            .collect();
        out.extend(b.keys().filter(|p| !a.contains_key(*p)).cloned());
        out.sort();
        out
    }
    let mut out: Vec<String> = diff(&a.files, &b.files)
        .iter()
        .map(|p| crate::fmt::quote_path("", p))
        .collect();
    out.extend(diff(&a.odd, &b.odd).iter().map(|p| odd_name(p)));
    out
}

/// A path from the root that is not UTF-8, as printed: each part escaped
/// ([`crate::fmt::os_name`]), joined with `/`.
fn odd_name(rel: &Path) -> String {
    rel.components()
        .map(|c| crate::fmt::os_name(c.as_os_str()))
        .collect::<Vec<_>>()
        .join("/")
}

fn remove(ctx: &mut Ctx, args: &RemoveArgs) -> Result<i32> {
    let (target, origin, _) = linked(&args.path)?;
    let here = crate::paths::canonical(&std::env::current_dir()?)?;
    if here.starts_with(&target) {
        return Err(CliError::user(format!(
            "you are in {}; cd out of it first",
            target.display()
        )));
    }
    let lock = wc_lock::take(
        &target,
        Mode::Exclusive,
        "workspace remove",
        wc_lock::wait_from_env()?,
    )?;
    if !lock.is_held() && !args.force {
        return Err(CliError::user(format!(
            "{} was not removed: locks do not work there, so a command could be at work in \
             it",
            target.display()
        ))
        .with_hint("make sure nothing runs there, then remove it with --force"));
    }
    // Again under the lock: the links may have changed while it waited.
    let (again, origin_again, link) = linked(&args.path)?;
    if again != target || origin_again != origin {
        return Err(CliError::user(format!(
            "{} changed while waiting for its lock; nothing was deleted",
            args.path.display()
        )));
    }
    let wc = WorkCopy::open(&target)?;
    let before = snapshot(&target)?;
    if !before.nested.is_empty() {
        return Err(CliError::user(format!(
            "{} was not removed: it holds another working copy, in {}; leep workspace remove \
             never deletes one, even with --force",
            target.display(),
            listed(before.nested.clone())
        ))
        .with_hint("move it out first, or delete it yourself"));
    }
    if !before.mounts.is_empty() {
        return Err(CliError::user(format!(
            "{} was not removed: a file system is mounted inside it, at {}; leep workspace \
             remove never deletes across one, even with --force",
            target.display(),
            listed(before.mounts.clone())
        )));
    }
    if !args.force {
        let origin_ref = WorkCopy::open(&origin).ok().map(|o| o.config.target_ref);
        let why = what_would_be_lost(ctx, &wc, &before, origin_ref);
        if !why.is_empty() {
            let lines: Vec<String> = why.iter().map(|w| format!("  {w}")).collect();
            return Err(CliError::user(format!(
                "{} was not removed:\n{}",
                target.display(),
                lines.join("\n")
            ))
            .with_hint(
                "commit and land what you want to keep, or copy it elsewhere; --force deletes \
                 the folder anyway",
            ));
        }
    }
    // Copies the removed folder kept of its own work go with it: said
    // before anything goes, with the way to keep them.
    let own_saved = crate::saved::list(&target)
        .map(|l| l.entries.len() + l.older.len())
        .unwrap_or(0);
    if own_saved > 0 {
        eprintln!(
            "{} of its own work, in its .leep/saved, go{} with it; to keep {}, run `leep saved \
             restore N --to DIR` inside it first",
            if own_saved == 1 {
                "1 saved copy".to_string()
            } else {
                format!("{own_saved} saved copies")
            },
            if own_saved == 1 { "es" } else { "" },
            if own_saved == 1 { "it" } else { "them" }
        );
    }
    // Before anything is moved or deleted, and only once nothing above
    // refused: a copy of what exists only there.
    let kept = match args.force && !args.no_keep {
        true => Some(keep_before_remove(ctx, &wc, &target, &before)?),
        false => None,
    };
    let session = AgentEnv::load(&target.join(DIR).join(agent_env::FILE))
        .ok()
        .and_then(|e| e.session)
        .filter(|k| link.generated_session.as_deref() == Some(k.as_str()));
    // Ending a session writes to the server: not from or for a private
    // checkout.
    let private =
        private::marked_root(&target).is_some() || !matches!(private::marked_here(), Ok(None));
    drop(wc);
    // For the tests: between the copy and the move.
    crate::materialize::test_hook::before_write("workspace remove");

    // Out of sight first, so no command finds a half-deleted folder by name,
    // and what is deleted is what was checked.
    let hidden = hidden_name(&target)?;
    let mut lock = Some(lock);
    if fs::rename(&target, &hidden).is_err() {
        // Windows will not move a folder with a file open in it, the lock
        // file included; the check below covers the moment without it.
        lock.take();
        if let Err(e) = fs::rename(&target, &hidden) {
            return Err(CliError::user(format!(
                "{} was not removed: it could not be moved out of sight to be deleted ({e}); \
                 it is as it was",
                target.display()
            )));
        }
    }
    let after = match snapshot(&hidden) {
        Ok(a) => a,
        Err(e) => {
            return Err(put_back(
                &hidden,
                &target,
                format!("it could not be read again ({e})"),
            ))
        }
    };
    if !after.nested.is_empty() || !after.mounts.is_empty() {
        return Err(put_back(
            &hidden,
            &target,
            "a working copy or a mount appeared in it".to_string(),
        ));
    }
    // Forced with a copy: a file changed since it was looked at may hold
    // what the copy does not, so it is not deleted either.
    let kept_entry = kept.as_ref().and_then(|k| k.entry);
    if !args.force || kept.is_some() {
        let changed = changed_between(&before, &after);
        if !changed.is_empty() {
            let why = match kept_entry {
                Some(n) => format!(
                    "files changed after leep kept a copy: {}. Saved copy {n} holds what \
                     they were; run the command again to keep them as they are now",
                    listed(changed)
                ),
                None => format!(
                    "files changed while it was being checked: {}",
                    listed(changed)
                ),
            };
            return Err(put_back(&hidden, &target, why));
        }
    }
    drop(lock);
    // Unlisted before anything is deleted, so a busy origin leaves it whole.
    if let Err(e) = edit_list(&origin, |l| {
        l.workspaces.retain(|w| w.root != target);
    }) {
        return Err(put_back(
            &hidden,
            &target,
            format!("its origin's list could not be changed: {}", e.message()),
        ));
    }
    if let Err(e) = fs::remove_dir_all(&hidden) {
        return Err(CliError::user(format!(
            "{} was unlisted and moved to {}, but deleting it stopped part way ({e}); delete \
             what is left there by hand",
            target.display(),
            hidden.display()
        )));
    }
    let ended = match session.filter(|_| !private) {
        Some(key) => end_session(&ctx.client, &key),
        None => false,
    };
    if ctx.json {
        let mut v = serde_json::json!({
            "removed": target,
            "session_ended": ended,
            "own_saved": own_saved,
        });
        if let Some(k) = kept
            .as_ref()
            .filter(|k| k.entry.is_some() || !k.not_kept.is_empty())
        {
            v["saved"] = k.json();
        }
        print_json(&v)?;
    } else {
        outln!("Removed workspace {}", target.display());
        if let Some(line) = kept.as_ref().and_then(|k| k.line()) {
            outln!("{line}");
        }
        if ended {
            outln!("Ended its agent session.");
        }
    }
    Ok(0)
}

/// Keep a copy of the work in `target` that exists nowhere else before a
/// forced remove: its uncommitted edits and new files, and the files leep
/// does not track up to [`KEEP_UNTRACKED_MAX`], at most
/// [`KEEP_UNTRACKED_COUNT`], shallowest first. The rest, and names that
/// are not UTF-8, are named on stderr before anything goes. The entry is
/// written in the working copy the command runs in, under its lock.
fn keep_before_remove(
    ctx: &Ctx,
    wc: &WorkCopy,
    target: &Path,
    before: &Snapshot,
) -> Result<crate::saved::Kept> {
    use crate::saved::{Did, Keeping, NotKept};
    let no_keep = |e: CliError| {
        let h = e.hint().map(|h| format!("{h}; ")).unwrap_or_default();
        e.with_hint(format!(
            "{h}or remove it without a copy: leep workspace remove --force --no-keep {}",
            target.display()
        ))
    };
    let st = crate::status::status(wc).map_err(|e| {
        no_keep(CliError::user(format!(
            "{} was not removed: its status could not be read to keep a copy of its work \
             ({e}); nothing was deleted",
            target.display()
        )))
    })?;
    let changed: BTreeSet<String> = st.entries.iter().map(|e| e.path.clone()).collect();
    let mut keep: Vec<String> = st
        .entries
        .iter()
        .filter(|e| {
            e.change != crate::status::Change::Deleted && before.files.contains_key(&e.path)
        })
        .map(|e| e.path.clone())
        .collect();
    let mut untracked: Vec<(usize, String, u64)> = untracked_on_disk(
        &before.files,
        &wc.state.files,
        &changed,
        crate::status::folds_case(&wc.root),
    )
    .into_iter()
    .map(|p| {
        let size = before.files.get(&p).map_or(0, |f| f.0);
        (p.matches('/').count(), p, size)
    })
    .collect();
    untracked.sort();
    let mut not_kept = Vec::new();
    let mut taken = 0;
    for (_, path, size) in untracked {
        let why = if size > KEEP_UNTRACKED_MAX {
            "not tracked, over 64 KiB"
        } else if taken >= KEEP_UNTRACKED_COUNT {
            "not tracked, past the first 1000"
        } else {
            taken += 1;
            keep.push(path);
            continue;
        };
        not_kept.push(NotKept {
            path,
            size,
            why: why.to_string(),
        });
    }
    for (rel, (size, _)) in &before.odd {
        not_kept.push(NotKept {
            path: odd_name(rel),
            size: *size,
            why: "a name that is not UTF-8".to_string(),
        });
    }
    for n in not_kept.iter().take(NOT_KEPT_SHOWN) {
        eprintln!("{}", crate::saved::not_kept_line(n));
    }
    if not_kept.len() > NOT_KEPT_SHOWN {
        eprintln!(
            "not kept: {} more (`--json` lists up to {NOT_KEPT_LISTED})",
            plural(not_kept.len() - NOT_KEPT_SHOWN, "file")
        );
    }
    not_kept.truncate(NOT_KEPT_LISTED);
    let k = Keeping {
        command: "workspace remove",
        base: wc.state.base,
        target: None,
        paths: keep.iter().map(|p| (p.as_str(), Did::Deleted)).collect(),
        in_use: Vec::new(),
    };
    // `workspace remove` takes no lock on the working copy it runs in;
    // writing an entry there does.
    let _here = wc_lock::take(
        &ctx.wc.root,
        Mode::Exclusive,
        "workspace remove",
        wc_lock::wait_from_env()?,
    )?;
    crate::saved::keep_folder(
        target,
        &ctx.wc.root,
        target.display().to_string(),
        &k,
        not_kept,
    )
    .map_err(no_keep)
}

/// End the live session `key` on the server, if there is one of the
/// caller's. Best effort: a server without sessions, or none live, is fine,
/// and a busy one is not waited for: the workspace is gone by now.
fn end_session(client: &Client, key: &str) -> bool {
    let client = client.for_an_extra();
    let Ok(resp) = client.sessions(&[
        ("mine", "true".into()),
        ("session", key.into()),
        ("limit", "1".into()),
    ]) else {
        return false;
    };
    match resp.sessions.into_iter().next() {
        Some(s) => client.end_session(s.id).is_ok(),
        None => false,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The case rule of what remove counts as untracked, on made-up paths,
    /// so it holds on every disk.
    #[test]
    fn untracked_on_disk_takes_a_case_only_spelling_for_a_tracked_file_only_when_it_is_missing() {
        use std::collections::BTreeMap;
        let state = crate::state::FileState::unverified(
            leep_core::Hash::of_blob(b"x"),
            leep_core::FileKind::Regular,
            1,
        );
        let tracked = |paths: &[&str]| -> BTreeMap<String, crate::state::FileState> {
            paths
                .iter()
                .map(|p| (p.to_string(), state.clone()))
                .collect()
        };
        let disk = |paths: &[&str]| -> BTreeMap<String, ()> {
            paths.iter().map(|p| (p.to_string(), ())).collect()
        };
        let none = BTreeSet::new();
        // Only the other spelling on disk: the tracked file, folded.
        assert!(
            untracked_on_disk(&disk(&["Docs/x"]), &tracked(&["docs/x"]), &none, true).is_empty()
        );
        // Both spellings on disk: the second is a file of its own.
        assert_eq!(
            untracked_on_disk(
                &disk(&["Docs/x", "docs/x"]),
                &tracked(&["Docs/x"]),
                &none,
                true
            ),
            ["docs/x"]
        );
        // Another file name is never folded.
        assert_eq!(
            untracked_on_disk(&disk(&["Docs/X"]), &tracked(&["docs/x"]), &none, true),
            ["Docs/X"]
        );
        // Without folding, spellings are paths of their own.
        assert_eq!(
            untracked_on_disk(&disk(&["Docs/x"]), &tracked(&["docs/x"]), &none, false),
            ["Docs/x"]
        );
        // A changed file is named as changed instead.
        let changed: BTreeSet<String> = ["new".to_string()].into();
        assert!(untracked_on_disk(&disk(&["new"]), &tracked(&[]), &changed, false).is_empty());
    }

    #[test]
    fn a_snapshot_stops_at_mounts_and_nested_working_copies() {
        let d = tempfile::tempdir().unwrap();
        let root = d.path();
        for dir in [".leep", "a/mnt/deep", "b/.leep", "c"] {
            fs::create_dir_all(root.join(dir)).unwrap();
        }
        fs::write(root.join("a/x.txt"), "x").unwrap();
        fs::write(root.join("a/mnt/deep/y.txt"), "y").unwrap();
        fs::write(root.join(".leep/state.json"), "{}").unwrap();
        // `a/mnt` is on another device.
        let dev = |p: &Path, _: &fs::Metadata| Some(if p.ends_with("mnt") { 2 } else { 1 });
        let s = snapshot_with(root, &dev).unwrap();
        assert_eq!(s.mounts, ["a/mnt"]);
        assert_eq!(s.nested, ["b"]);
        let files: Vec<&str> = s.files.keys().map(String::as_str).collect();
        assert_eq!(
            files,
            ["a/x.txt"],
            "not .leep's own, nothing past the mount"
        );
    }

    #[test]
    fn changes_between_snapshots_are_named() {
        let d = tempfile::tempdir().unwrap();
        fs::write(d.path().join("a"), "1").unwrap();
        fs::write(d.path().join("b"), "1").unwrap();
        let one = snapshot(d.path()).unwrap();
        assert!(changed_between(&one, &snapshot(d.path()).unwrap()).is_empty());
        fs::write(d.path().join("a"), "22").unwrap();
        fs::write(d.path().join("c"), "new").unwrap();
        fs::remove_file(d.path().join("b")).unwrap();
        let two = snapshot(d.path()).unwrap();
        assert_eq!(changed_between(&one, &two), ["a", "b", "c"]);
    }

    #[cfg(unix)]
    #[test]
    fn names_that_are_not_utf8_stay_distinct_and_print_escaped() {
        use std::ffi::OsStr;
        use std::os::unix::ffi::OsStrExt;
        let d = tempfile::tempdir().unwrap();
        let dir = d.path().join(OsStr::from_bytes(b"d\xff"));
        if let Err(e) = fs::create_dir(&dir) {
            eprintln!("skipped: this file system takes only UTF-8 names ({e})");
            return;
        }
        fs::write(dir.join("in.txt"), "1").unwrap();
        fs::write(d.path().join(OsStr::from_bytes(b"f\xfe")), "1").unwrap();
        fs::write(d.path().join(OsStr::from_bytes(b"f\xfd")), "1").unwrap();
        fs::write(d.path().join("ok.txt"), "1").unwrap();
        let one = snapshot(d.path()).unwrap();
        let files: Vec<&str> = one.files.keys().map(String::as_str).collect();
        assert_eq!(files, ["ok.txt"]);
        let odd: Vec<String> = one.odd.keys().map(|p| odd_name(p)).collect();
        assert_eq!(odd, ["d\\xff/in.txt", "f\\xfd", "f\\xfe"]);
        fs::write(dir.join("in.txt"), "22").unwrap();
        let two = snapshot(d.path()).unwrap();
        assert_eq!(changed_between(&one, &two), ["d\\xff/in.txt"]);
        // A name spelled with a literal backslash prints the same as the
        // byte, and is still a file of its own.
        fs::write(d.path().join("f\\xfe"), "1").unwrap();
        let both = snapshot(d.path()).unwrap();
        assert_eq!(both.odd.len(), 3);
        assert!(both.files.contains_key("f\\xfe"));
    }

    #[test]
    fn the_next_step_runs_as_printed() {
        assert_eq!(
            next_step(Path::new("/w/repo-x")),
            "Next: cd /w/repo-x && leep session start -t \"what you will do there\""
        );
        assert!(next_step(Path::new("/w/it's here")).contains("cd '/w/it'\\''s here' &&"));
    }
}
