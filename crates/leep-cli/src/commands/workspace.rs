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
    /// not make.
    #[arg(long)]
    pub force: bool,
}

#[derive(Debug, Serialize, Deserialize)]
struct Link {
    origin: PathBuf,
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
}

fn now() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |d| d.as_secs())
}

fn read_json<T: for<'de> Deserialize<'de>>(path: &Path) -> Result<Option<T>> {
    match fs::read(path) {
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
    read_json(&root.join(DIR).join(LINK_FILE))
}

fn list_of(origin: &Path) -> Result<List> {
    Ok(read_json(&origin.join(DIR).join(LIST_FILE))?.unwrap_or_default())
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
    let prefixes = if args.full {
        Vec::new()
    } else if args.prefixes.is_empty() {
        src.config.prefixes.clone()
    } else {
        args.prefixes.clone()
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
        new.save_config()?;
        AgentEnv {
            session: Some(session.clone()),
            model,
            token_file: None,
        }
        .save(&new.root.join(DIR).join(agent_env::FILE))?;
        atomic_write(
            &new.root.join(DIR).join(LINK_FILE),
            &serde_json::to_vec_pretty(&Link {
                origin: origin.clone(),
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
    if private {
        outln!("It is private, as this checkout is (`leep private`).");
    }
    outln!(
        "Its agent session is {session}, kept in its .leep/agent.json: every leep command \
         run there uses it."
    );
    outln!(
        "Next: cd {} && leep session start --intent \"...\" PATH...",
        root.display()
    );
    for w in warnings {
        eprintln!("warning: {w}");
    }
    Ok(0)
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
    base: Option<ChangesetId>,
    /// Uncommitted changes; `None` when it could not be looked at (missing,
    /// or another command holds it).
    changes: Option<bool>,
}

fn look(root: &Path, origin: bool, here: &Path) -> Listed {
    let mut l = Listed {
        root: root.to_path_buf(),
        origin,
        current: root == here,
        status: "present",
        target_ref: None,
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
    let mut rows = vec![look(&origin, true, &here)];
    for w in list_of(&origin)?.workspaces {
        rows.push(look(&w.root, false, &here));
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
        outln!(
            "{} {}  {}  {}  {changes}{}",
            if r.current { "*" } else { " " },
            r.root.display(),
            r.target_ref.as_deref().map(one_line).unwrap_or_default(),
            r.base.map(short).unwrap_or_else(|| "-".into()),
            if r.origin { "  (origin)" } else { "" }
        );
    }
    Ok(0)
}

/// Every file under `root` (but `.leep`) as a repository path, links
/// included and not followed.
fn files_on_disk(root: &Path) -> Result<BTreeSet<String>> {
    let mut out = BTreeSet::new();
    let mut todo = vec![PathBuf::new()];
    while let Some(rel) = todo.pop() {
        for e in fs::read_dir(root.join(&rel))? {
            let e = e?;
            let name = e.file_name().to_string_lossy().into_owned();
            if rel.as_os_str().is_empty() && name == DIR {
                continue;
            }
            let r = rel.join(&name);
            if e.file_type()?.is_dir() {
                todo.push(r);
            } else {
                out.insert(r.to_string_lossy().replace('\\', "/"));
            }
        }
    }
    Ok(out)
}

/// Why `wc` holds work that exists nowhere else, one line each.
fn what_would_be_lost(ctx: &Ctx, wc: &WorkCopy, origin_ref: Option<String>) -> Vec<String> {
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
    match files_on_disk(&wc.root) {
        Ok(all) => {
            let other: Vec<&str> = all
                .iter()
                .filter(|p| !wc.state.files.contains_key(*p) && !changed.contains(*p))
                .map(String::as_str)
                .collect();
            if !other.is_empty() {
                why.push(format!(
                    "it has files leep does not track (ignored, or outside its paths), which \
                     may exist nowhere else: {}",
                    named(other.into_iter())
                ));
            }
        }
        Err(e) => why.push(format!("its files could not be listed: {e}")),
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
    let all: Vec<&str> = paths.collect();
    let mut s: Vec<String> = all
        .iter()
        .take(NAMED)
        .map(|p| crate::fmt::quote_path("", p))
        .collect();
    if all.len() > NAMED {
        s.push(format!("and {} more", all.len() - NAMED));
    }
    s.join(", ")
}

fn remove(ctx: &mut Ctx, args: &RemoveArgs) -> Result<i32> {
    let not_linked = |why: &str| {
        CliError::user(format!(
            "{} is not a workspace `leep workspace add` made ({why}); leep workspace remove \
             deletes nothing else, even with --force",
            args.path.display()
        ))
    };
    // Links resolved: what is checked is what is deleted.
    let target =
        crate::paths::canonical(&args.path).map_err(|_| not_linked("it does not exist"))?;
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
    let wc = WorkCopy::open(&target)?;
    if !args.force {
        let origin_ref = WorkCopy::open(&origin).ok().map(|o| o.config.target_ref);
        let why = what_would_be_lost(ctx, &wc, origin_ref);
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
    let session = AgentEnv::load(&target.join(DIR).join(agent_env::FILE))
        .ok()
        .and_then(|e| e.session);
    // Ending a session writes to the server: not from or for a private
    // checkout.
    let private =
        private::marked_root(&target).is_some() || !matches!(private::marked_here(), Ok(None));

    // Out of sight first, so no command finds a half-deleted folder by name.
    let name = target
        .file_name()
        .map(|n| n.to_string_lossy().into_owned())
        .unwrap_or_default();
    let parent = target.parent().unwrap_or(&target).to_path_buf();
    let trash = parent.join(format!(".{name}.leep-removing-{}", std::process::id()));
    let moved = match fs::rename(&target, &trash) {
        Ok(()) => {
            drop(lock);
            true
        }
        // Windows will not move a folder with a file open in it.
        Err(_) => {
            drop(lock);
            fs::rename(&target, &trash).is_ok()
        }
    };
    let gone = if moved { &trash } else { &target };
    fs::remove_dir_all(gone).map_err(|e| {
        CliError::user(format!(
            "could not delete all of {}: {e}; delete what is left by hand",
            gone.display()
        ))
    })?;
    edit_list(&origin, |l| {
        l.workspaces
            .retain(|w| w.root != target && w.root != args.path);
    })?;
    let ended = match session.filter(|_| !private) {
        Some(key) => end_session(&ctx.client, &key),
        None => false,
    };
    if ctx.json {
        print_json(&serde_json::json!({
            "removed": target,
            "session_ended": ended,
        }))?;
    } else {
        outln!("Removed workspace {}", target.display());
        if ended {
            outln!("Ended its agent session.");
        }
    }
    Ok(0)
}

/// End the live session `key` on the server, if there is one of the
/// caller's. Best effort: a server without sessions, or none live, is fine.
fn end_session(client: &Client, key: &str) -> bool {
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
