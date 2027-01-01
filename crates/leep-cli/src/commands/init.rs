//! `leep init`.

use std::collections::HashSet;
use std::fs;
use std::path::{Path, PathBuf};

use clap::Args;

use super::{print_json, Ctx};
use crate::cache::Cache;
use crate::client::Client;
use crate::error::{CliError, Result};
use crate::fmt::{plural, short};
use crate::materialize::{list_files, materialize_listed, prune_empty_dirs};
use crate::state::{normalize_prefix, Config, WorkCopy};
use leep_core::{outln, ChangesetId};

#[derive(Args, Debug)]
pub struct InitArgs {
    /// Target ref that `land` and `sync` use.
    #[arg(long = "ref", default_value = "main")]
    pub target_ref: String,
    /// Check out only this path (repeatable), e.g. `--prefix docs`; default is
    /// the whole repository. Faster on slow links, since init downloads every file.
    #[arg(long = "prefix")]
    pub prefixes: Vec<String>,
    /// Hold and follow profile NAME of the ref's `.leepprofiles`; `--prefix`
    /// paths are kept beside it.
    #[arg(long, value_name = "NAME")]
    pub profile: Option<String>,
    /// Directory to initialize (default: current directory).
    pub dir: Option<PathBuf>,
}

/// `leep init`'s whole command line: [`InitArgs`], which the other
/// commands and tests that make a working copy share, and the flags of
/// `--keep-files`.
#[derive(Args, Debug)]
pub struct InitCommand {
    #[command(flatten)]
    pub args: InitArgs,
    #[command(flatten)]
    pub keep: super::init_keep::KeepArgs,
}

/// Create `.leep` in the directory and check out the ref if it exists.
///
/// `token` authenticates the requests; `store_token` also writes it to
/// `.leep/config.json` (mode 0600).
pub fn run(
    args: &InitArgs,
    server: &str,
    token: Option<String>,
    store_token: bool,
    cache: Cache,
    json: bool,
) -> Result<(Ctx, i32)> {
    let creds = crate::credentials::Creds {
        token,
        ..Default::default()
    };
    run_with(args, server, &creds, store_token, cache, json)
}

/// [`run`] sending what `creds` lets go to `server`
/// ([`crate::credentials`]).
pub fn run_with(
    args: &InitArgs,
    server: &str,
    creds: &crate::credentials::Creds,
    store_token: bool,
    cache: Cache,
    json: bool,
) -> Result<(Ctx, i32)> {
    // Refused before any request: a folder that has a `.leep` in any form
    // is not made a working copy, so no server is asked about it.
    let dir = args.dir.clone().unwrap_or_else(|| PathBuf::from("."));
    if let Ok(root) = crate::paths::canonical(&dir) {
        crate::state::refuse_existing(&root)?;
    }
    let token = creds.token.clone();
    let client = Client::with_credentials(server, token.as_deref(), creds.extra.as_deref())
        .with_busy_notes(!json);
    // Ask first so an unreachable server does not leave a half-made `.leep`.
    let head = head_of(&client, &args.target_ref)?;
    let (prefixes, follow) = profile_paths(
        &client,
        &args.target_ref,
        head,
        args.profile.as_deref(),
        &args.prefixes,
    )?;
    let made = make(
        client,
        server,
        &args.target_ref,
        &prefixes,
        follow,
        &dir,
        token.filter(|_| store_token),
        cache,
        json,
        head,
    )?;
    match made.base {
        Some(id) => {
            if json {
                print_json(&serde_json::json!({ "base": id, "written": made.written }))?;
            } else {
                outln!(
                    "Initialized {} at {} ({})",
                    made.ctx.wc.root.display(),
                    short(id),
                    plural(made.written, "file")
                );
            }
        }
        None => {
            let unrelated = unrelated_to_main(&made.ctx.client, &args.target_ref);
            if json {
                let mut v = serde_json::json!({ "base": null });
                if let Some(w) = &unrelated {
                    v["warning"] = serde_json::json!(w);
                }
                print_json(&v)?;
            } else {
                outln!(
                    "Initialized {}; ref {} does not exist yet",
                    made.ctx.wc.root.display(),
                    args.target_ref
                );
                if let Some(w) = unrelated {
                    eprintln!("warning: {w}");
                }
            }
        }
    }
    Ok((made.ctx, 0))
}

/// When a working copy starts on a ref that does not exist while `main`
/// has a head: it is empty, and what is committed there shares no history
/// with `main`, which a new branch is rarely meant to. Nothing in an empty
/// repository, for `main` itself, or when `main` cannot be read.
pub(crate) fn unrelated_to_main(client: &Client, target_ref: &str) -> Option<String> {
    let main = super::clone::DEFAULT_REF;
    if target_ref == main {
        return None;
    }
    client.get_ref(main).ok()?.target?;
    Some(format!(
        "this working copy is empty: ref {} does not exist yet, and what is committed here \
         will have no history in common with {main}. To start the branch from {main} \
         instead, run here `leep switch {main}`, then `leep switch -c {}`",
        crate::fmt::one_line(target_ref),
        super::log_lines::shell_word(target_ref)
    ))
}

/// The paths a new working copy checks out, and what it follows: with
/// `profile`, that profile of the ref's `.leepprofiles` at `head` and
/// `prefixes` kept beside it; else `prefixes` alone. Shared by `init` and
/// `clone`; asked before anything is written.
pub(crate) fn profile_paths(
    client: &Client,
    target_ref: &str,
    head: Option<ChangesetId>,
    profile: Option<&str>,
    prefixes: &[String],
) -> Result<(Vec<String>, Follow)> {
    match (profile, head) {
        (None, _) => Ok((prefixes.to_vec(), (None, Vec::new()))),
        (Some(name), Some(at)) => {
            let extra = prefixes
                .iter()
                .map(|p| normalize_prefix(p))
                .collect::<Result<Vec<_>>>()?;
            let paths = crate::profiles::prefixes_at(client, &at, name, &extra)?;
            Ok((paths, (Some(name.to_string()), extra)))
        }
        (Some(_), None) => Err(CliError::user(format!(
            "ref {target_ref} does not exist yet, so it has no profiles"
        ))),
    }
}

/// The head of `target_ref`, `None` when the ref does not exist yet (and
/// does not look like a changeset id). Asked before anything is written.
pub(crate) fn head_of(client: &Client, target_ref: &str) -> Result<Option<ChangesetId>> {
    let head = client.get_ref(target_ref)?.target;
    if head.is_none() {
        refuse_changeset_ref(client, target_ref)?;
    }
    Ok(head)
}

/// A working copy `make` set up, and what its checkout wrote.
pub(crate) struct Made {
    pub ctx: Ctx,
    pub base: Option<ChangesetId>,
    pub written: usize,
}

/// The profile a new working copy follows and the paths added to it, saved
/// with its config before the first file is written.
pub(crate) type Follow = (Option<String>, Vec<String>);

/// Make `dir` a working copy of `target_ref` on `server` and check out
/// `head` (from [`head_of`]) into it: the one code path of `leep init` and
/// `leep clone`. A failed checkout removes what it wrote, `.leep` included.
#[allow(clippy::too_many_arguments)]
pub(crate) fn make(
    client: Client,
    server: &str,
    target_ref: &str,
    prefixes: &[String],
    follow: Follow,
    dir: &Path,
    stored_token: Option<String>,
    cache: Cache,
    json: bool,
    head: Option<ChangesetId>,
) -> Result<Made> {
    make_in(
        client,
        server,
        target_ref,
        prefixes,
        follow,
        dir,
        stored_token,
        cache,
        json,
        head,
        true,
    )
}

/// [`make`], registering `dir` in the blob cache's known working copies
/// only when `register` is set: a clone built in a staging folder
/// registers the folder it is renamed to instead, once it is complete.
#[allow(clippy::too_many_arguments)]
pub(crate) fn make_in(
    client: Client,
    server: &str,
    target_ref: &str,
    prefixes: &[String],
    follow: Follow,
    dir: &Path,
    stored_token: Option<String>,
    cache: Cache,
    json: bool,
    head: Option<ChangesetId>,
    register: bool,
) -> Result<Made> {
    let (profile, extra) = follow;
    let prefixes = prefixes
        .iter()
        .map(|p| normalize_prefix(p))
        .collect::<Result<Vec<_>>>()?;
    fs::create_dir_all(dir)?;
    let root = crate::paths::canonical(dir)?;
    let wc = WorkCopy::init(
        &root,
        Config {
            server: server.to_string(),
            target_ref: target_ref.to_string(),
            prefixes,
            token: stored_token,
            author: None,
            commit: Default::default(),
            land: Default::default(),
            profile,
            extra,
        },
    )?;
    if register {
        cache.register(&root);
    }
    let mut ctx = Ctx {
        wc,
        client,
        cache,
        json,
    };
    let Some(id) = head else {
        return Ok(Made {
            ctx,
            base: None,
            written: 0,
        });
    };
    // Files already present before init, which a failed checkout must
    // leave alone even when it rewrote them with the same content.
    let listing = match list_files(&ctx, &id) {
        Ok(files) => files,
        // Nothing written yet, but the `.leep` made above would
        // refuse the retry.
        Err(e) => {
            undo_checkout(&ctx, &root, &HashSet::new());
            return Err(e);
        }
    };
    let existed: HashSet<String> = listing
        .keys()
        .filter(|p| fs::symlink_metadata(root.join(p)).is_ok())
        .cloned()
        .collect();
    match materialize_listed(&mut ctx, id, listing, false) {
        Ok(stats) => Ok(Made {
            ctx,
            base: Some(id),
            written: stats.written,
        }),
        Err(e) => {
            undo_checkout(&ctx, &root, &existed);
            Err(e)
        }
    }
}

/// `--ref` names the ref `land` moves, so a changeset id there would give an
/// empty checkout whose first land creates a ref named after the hash. A ref
/// that exists wins, so only a missing one is checked.
fn refuse_changeset_ref(client: &Client, target_ref: &str) -> Result<()> {
    if !leep_core::prefix::looks_like_prefix(target_ref) {
        return Ok(());
    }
    match client.resolve_rev(target_ref) {
        Ok((id, _)) => Err(CliError::user(format!(
            "--ref {target_ref} is a changeset, not a ref; init with the ref \
             to land on (e.g. `leep init --ref main`), then `leep checkout {id}`"
        ))),
        Err(_) => Ok(()),
    }
}

/// Put the directory back as `init` found it after a failed checkout: remove
/// the files it wrote and the `.leep` it made. Otherwise a retry is refused,
/// because the ref may have moved and those files now look untracked.
pub(crate) fn undo_checkout(ctx: &Ctx, root: &std::path::Path, existed: &HashSet<String>) {
    for path in ctx.wc.state.files.keys().filter(|p| !existed.contains(*p)) {
        if let Ok(abs) = ctx.wc.abs_for_write(path) {
            if fs::remove_file(&abs).is_ok() {
                prune_empty_dirs(root, &abs);
            }
        }
    }
    let _ = fs::remove_dir_all(root.join(crate::state::DIR));
}
