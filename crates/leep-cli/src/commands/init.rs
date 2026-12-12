//! `leep init`.

use std::collections::HashSet;
use std::fs;
use std::path::PathBuf;

use clap::Args;

use super::{print_json, Ctx};
use crate::cache::Cache;
use crate::client::Client;
use crate::error::{CliError, Result};
use crate::fmt::{plural, short};
use crate::materialize::{list_files, materialize, prune_empty_dirs};
use crate::state::{normalize_prefix, Config, WorkCopy};
use leep_core::outln;

#[derive(Args, Debug)]
pub struct InitArgs {
    /// Target ref that `land` and `sync` use.
    #[arg(long = "ref", default_value = "main")]
    pub target_ref: String,
    /// Check out only this path (repeatable), e.g. `--prefix docs`; default is
    /// the whole repository. Faster on slow links, since init downloads every file.
    #[arg(long = "prefix")]
    pub prefixes: Vec<String>,
    /// Directory to initialize (default: current directory).
    pub dir: Option<PathBuf>,
}

/// `leep init` as typed: [`InitArgs`] plus what only the command line
/// decides (which token to keep), so callers that build `InitArgs` in code
/// need not change.
#[derive(Args, Debug)]
pub struct InitCommand {
    #[command(flatten)]
    pub args: InitArgs,
    /// Read the bearer token from this file (such as one `leep agent spawn
    /// --token-file` wrote) and keep it in `.leep/config.json` (mode 0600),
    /// so every later command in the working copy uses it without
    /// `LEEP_TOKEN`. `LEEP_TOKEN` and `--token` still win over it.
    #[arg(long, value_name = "FILE")]
    pub token_file: Option<PathBuf>,
}

/// The token in `path`: its first line, trimmed. An empty file is refused
/// rather than initializing a working copy that authenticates as nobody.
pub fn read_token_file(path: &std::path::Path) -> Result<String> {
    let text = fs::read_to_string(path)
        .map_err(|e| CliError::user(format!("cannot read token file {}: {e}", path.display())))?;
    let token = text.lines().next().unwrap_or("").trim().to_string();
    if token.is_empty() {
        return Err(CliError::user(format!(
            "token file {} is empty",
            path.display()
        )));
    }
    Ok(token)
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
    let client = Client::with_token(server, token.as_deref());
    // Ask first so an unreachable server does not leave a half-made `.leep`.
    let head = client.get_ref(&args.target_ref)?.target;
    if head.is_none() {
        refuse_changeset_ref(&client, &args.target_ref)?;
    }
    let dir = args.dir.clone().unwrap_or_else(|| PathBuf::from("."));
    fs::create_dir_all(&dir)?;
    let root = fs::canonicalize(&dir)?;
    let prefixes = args
        .prefixes
        .iter()
        .map(|p| normalize_prefix(p))
        .collect::<Result<Vec<_>>>()?;
    let wc = WorkCopy::init(
        &root,
        Config {
            server: server.to_string(),
            target_ref: args.target_ref.clone(),
            prefixes,
            token: token.filter(|_| store_token),
            author: None,
            commit: Default::default(),
        },
    )?;
    let mut ctx = Ctx {
        wc,
        client,
        cache,
        json,
    };
    match head {
        Some(id) => {
            // Files already present before init, which a failed checkout must
            // leave alone even when it rewrote them with the same content.
            let existed: HashSet<String> = match list_files(&ctx, &id) {
                Ok(files) => files
                    .into_keys()
                    .filter(|p| fs::symlink_metadata(root.join(p)).is_ok())
                    .collect(),
                // Nothing written yet, but the `.leep` made above would
                // refuse the retry.
                Err(e) => {
                    undo_checkout(&ctx, &root, &HashSet::new());
                    return Err(e);
                }
            };
            let stats = match materialize(&mut ctx, id, false) {
                Ok(stats) => stats,
                Err(e) => {
                    undo_checkout(&ctx, &root, &existed);
                    return Err(e);
                }
            };
            if json {
                print_json(&serde_json::json!({ "base": id, "written": stats.written }))?;
            } else {
                outln!(
                    "Initialized {} at {} ({})",
                    root.display(),
                    short(id),
                    plural(stats.written, "file")
                );
            }
        }
        None if json => print_json(&serde_json::json!({ "base": null }))?,
        None => outln!(
            "Initialized {}; ref {} does not exist yet",
            root.display(),
            args.target_ref
        ),
    }
    Ok((ctx, 0))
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
