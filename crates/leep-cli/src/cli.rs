//! Argument parsing and dispatch.

use crate::server_match;
use std::ffi::OsString;
use std::process::ExitCode;
use std::sync::{Arc, Mutex};

use leep_core::api::Notice;

use clap::{CommandFactory, FromArgMatches, Parser, Subcommand};

use crate::cache::Cache;
use crate::client::Client;
use crate::commands::{
    agent, amend, apply, auth, bisect, branch, cache as cache_cmd, checkout, checks, clone, commit,
    completions, config, context, diff, env, files, history, init, keygen, land, land_check, merge,
    note, pick, rebase, reflog, reset, resolve, restack, restore, review, saved, search, session,
    squash, stash, status, upgrade, watch, Ctx, Remote,
};
use crate::error::{CliError, ErrorKind, Result};
use crate::help;
use crate::notices::{self, Memory, NoticeFocus};
use crate::state::{self, WorkCopy};
use crate::term;

const DEFAULT_SERVER: &str = "http://127.0.0.1:8080";

#[derive(Parser, Debug)]
#[command(
    name = "leep",
    version = leep_core::build_version!(),
    about = "Client for the Leep version control server",
    after_help = help::EXIT_CODES
)]
pub struct Cli {
    /// Server URL (overrides LEEP_SERVER and the working copy config). Kept
    /// apart from LEEP_SERVER, which a working copy compares with its own
    /// server (ADR 0136).
    #[arg(long, global = true, hide = true)]
    pub server: Option<String>,
    /// Bearer token (or set LEEP_TOKEN; falls back to `.leep/config.json`).
    #[arg(long, global = true, hide_env_values = true, hide = true)]
    pub token: Option<String>,
    /// Print the raw API response as JSON; an error becomes
    /// `{"error":{"code","message","hint","retryable"}}` on stdout.
    #[arg(long, global = true, hide = true)]
    pub json: bool,
    /// Colour human output: auto (on a terminal, honouring NO_COLOR and
    /// CLICOLOR_FORCE), always or never.
    #[arg(
        long,
        global = true,
        hide = true,
        value_enum,
        default_value_t,
        value_name = "WHEN"
    )]
    pub color: term::ColorChoice,
    #[command(subcommand)]
    pub command: Command,
}

/// `leep land`, and with `--squash` what the one changeset is made with.
#[derive(clap::Args, Debug)]
pub struct LandCmd {
    #[command(flatten)]
    pub land: land::LandArgs,
    #[command(flatten)]
    pub squash: squash::SquashArgs,
}

#[derive(Subcommand, Debug)]
pub enum Command {
    /// Create a working copy.
    #[command(after_help = help::INIT)]
    Init(init::InitCommand),
    /// Make a working copy of a server's repository in a new folder.
    #[command(after_help = help::CLONE)]
    Clone(clone::CloneArgs),
    /// Materialize a revision.
    #[command(after_help = help::CHECKOUT)]
    Checkout(checkout::CheckoutArgs),
    /// Show added, modified, deleted and conflicted files.
    #[command(after_help = help::STATUS)]
    Status,
    /// Show changes (working copy vs base, one changeset, `FROM TO`, or `A...B`).
    #[command(after_help = help::DIFF)]
    Diff(diff::DiffArgs),
    /// Create an author signing key for `leep commit --sign`.
    Keygen(keygen::KeygenArgs),
    /// Read or set Leep's own settings (the author of new changesets).
    #[command(after_help = help::CONFIG)]
    Config(config::ConfigArgs),
    /// Log in to a server once for this user, and see who you are.
    #[command(subcommand, after_help = help::AUTH)]
    Auth(auth::AuthCommand),
    /// Record local changes as a changeset.
    #[command(after_help = help::COMMIT)]
    Commit(commit::CommitArgs),
    /// Fold uncommitted changes and a new message into an unlanded base.
    Amend(amend::AmendArgs),
    /// Shelve uncommitted changes and bring them back later.
    Stash(stash::StashArgs),
    /// List and bring back the copies kept of uncommitted work a command
    /// discarded.
    #[command(after_help = help::SAVED)]
    Saved(saved::SavedArgs),
    /// Discard uncommitted changes to files, or restore them from a revision.
    Restore(restore::RestoreArgs),
    /// Take a patch (from `leep diff` or `git diff`) into the working files.
    #[command(after_help = help::APPLY)]
    Apply(apply::ApplyArgs),
    /// List the files Leep tracks here (no server needed), or at a revision
    #[command(after_help = help::FILES)]
    Files(files::FilesArgs),
    /// Mark conflicted files as resolved so they can be committed.
    #[command(after_help = help::RESOLVE)]
    Resolve(resolve::ResolveArgs),
    /// Move the base (default: undo the last commit, keeping its changes).
    Reset(reset::ResetArgs),
    /// Merge another revision into the working copy (a local commit).
    Merge(merge::MergeArgs),
    /// Move local commits onto another revision.
    Rebase(rebase::RebaseArgs),
    /// Copy a stacked branch's own commits onto the target as a new ref.
    #[command(after_help = help::RESTACK)]
    Restack(restack::RestackArgs),
    /// Copy one changeset onto the working copy's base.
    CherryPick(pick::CherryPickArgs),
    /// Undo one changeset with a new local commit.
    Revert(pick::RevertArgs),
    /// Land the current changeset on the target ref.
    #[command(after_help = help::LAND)]
    Land(LandCmd),
    /// Move to the head of the target ref, keeping uncommitted work.
    #[command(after_help = help::SYNC)]
    Sync(checkout::SyncArgs),
    /// List, create or delete branches.
    #[command(after_help = help::BRANCH)]
    Branch(branch::BranchArgs),
    /// Switch the working copy to another branch.
    #[command(after_help = help::SWITCH)]
    Switch(branch::SwitchArgs),
    /// List, create or delete tags (immutable named revisions).
    Tag(branch::TagArgs),
    /// Show history.
    #[command(after_help = help::LOG)]
    Log(history::LogArgs),
    /// Find the changeset that introduced a bug by binary search.
    #[command(subcommand, after_help = help::BISECT)]
    Bisect(bisect::BisectCmd),
    /// Show the newest changeset that changed a file or directory.
    LastChange(history::LastChangeArgs),
    /// Show one changeset.
    #[command(after_help = help::SHOW)]
    Show(history::ShowArgs),
    /// Print a file at a revision (`REV PATH` or `REV:PATH`).
    #[command(after_help = help::CAT)]
    Cat(history::CatArgs),
    /// Search file contents at a revision on the server, like grep.
    #[command(after_help = help::SEARCH)]
    Search(search::SearchArgs),
    /// Show who last changed each line.
    #[command(after_help = help::BLAME)]
    Blame(history::BlameArgs),
    /// Summarize which agents and authors made the changesets.
    Provenance(history::ProvenanceArgs),
    /// Print the newest changeset that two revisions both have in their
    /// history.
    #[command(after_help = help::MERGE_BASE)]
    MergeBase(history::MergeBaseArgs),
    /// List refs.
    Refs,
    /// Show how refs moved: who, when, and from where to where.
    Reflog(reflog::ReflogArgs),
    /// Move a ref back to where it was before its last (or a chosen) move.
    #[command(after_help = help::UNDO)]
    Undo(reflog::UndoArgs),
    /// Approve or reject changesets, and see what a changeset needs to land.
    #[command(subcommand, after_help = help::REVIEW)]
    Review(review::ReviewCmd),
    /// List the reviews a changeset has (same as `review list`).
    Reviews(review::ListArgs),
    /// Post CI check results, see a ref's known-good `green/<ref>`, and list
    /// the suspects for a failure.
    #[command(subcommand, after_help = help::CHECKS)]
    Checks(checks::ChecksCmd),
    /// Say what you are working on, so other agents see it before it lands.
    #[command(subcommand, after_help = help::SESSION)]
    Session(session::SessionCmd),
    /// Show who is working on or near a path, before anything lands.
    #[command(after_help = help::WHO)]
    Who(session::WhoArgs),
    /// Write and read notes other agents should know about a file, a
    /// directory or a changeset.
    #[command(subcommand, after_help = help::NOTE)]
    Note(note::NoteCmd),
    /// Print coordination events as they happen: sessions starting,
    /// changing paths and ending, notes added, on or around paths.
    #[command(after_help = help::WATCH)]
    Watch(watch::WatchArgs),
    /// Show what the server knows that bears on a task: files, owners,
    /// last changes, work in flight, ref health, possible duplicates.
    #[command(after_help = help::CONTEXT)]
    Context(context::ContextArgs),
    /// Start work on a task: declare your session and show its context.
    #[command(subcommand, after_help = help::WORK)]
    Work(context::WorkCmd),
    /// Show who you are here: principal, role, grants, token source and
    /// expiry, server, working copy and ref, session key and model.
    #[command(after_help = help::WHOAMI)]
    Whoami,
    /// Show, set or clear the agent environment (session key, model, token)
    /// that every later command here reads, so agents need not export it
    /// in each shell.
    #[command(after_help = help::ENV)]
    Env(env::EnvArgs),
    /// Print a shell completion script.
    #[command(after_help = help::COMPLETIONS)]
    Completions(completions::CompletionsArgs),
    /// Make, list and revoke the child identities of agents you start.
    #[command(subcommand, after_help = help::AGENT)]
    Agent(agent::AgentCmd),
    /// Show the size of the local object cache and remove what no working
    /// copy needs.
    #[command(subcommand, after_help = help::CACHE)]
    Cache(cache_cmd::CacheCmd),
    /// Install the latest prebuilt leep and leep-mcp, checksum-verified.
    #[command(after_help = help::UPGRADE)]
    Upgrade(upgrade::UpgradeArgs),
    /// Mark this checkout private, so commands that write to the server
    /// refuse, or clear the mark.
    #[command(after_help = help::PRIVATE)]
    Private(crate::private::PrivateArgs),
    /// More working copies of this repository, each in its own folder.
    #[command(subcommand, after_help = help::WORKSPACE)]
    Workspace(crate::commands::workspace::WorkspaceCmd),
}

/// The command line definition with the help text of [`help`].
pub fn command() -> clap::Command {
    leep_core::help_env::hide_env_values(help::decorate(Cli::command()))
}

/// `checkout` is the base of the checkout the binary was built in, if any.
pub fn main(checkout: Option<&str>) -> ExitCode {
    // Before parsing: flags that read LEEP_AGENT_* see the file's values.
    crate::agent_env::apply();
    let version = leep_core::build::describe(
        env!("CARGO_PKG_VERSION"),
        option_env!("LEEP_BUILD_SOURCE"),
        option_env!("LEEP_BUILD_DATE"),
        checkout,
    );
    let parsed = command()
        .version(&*version.leak())
        .try_get_matches_from(join_wait_values(std::env::args_os().collect()))
        .and_then(|m| {
            // `init --keep-files` keeps the old copy's ref unless --ref is given.
            if let Some(init) = m.subcommand_matches("init") {
                let given =
                    init.value_source("target_ref") == Some(clap::parser::ValueSource::CommandLine);
                let _ = crate::commands::init_keep::REF_GIVEN.set(given);
            }
            Cli::from_arg_matches(&m)
        });
    let cli = match parsed {
        Ok(cli) => cli,
        Err(e) => return usage_error(e),
    };
    let json = cli.json;
    term::init(cli.color);
    // Checked: every write these make goes through the points `changes`
    // hears of, so an error of theirs from a failed write may say whether
    // anything was changed. Every other command says neither.
    if matches!(
        cli.command,
        Command::Commit(_)
            | Command::Amend(_)
            | Command::Switch(_)
            | Command::Checkout(_)
            | Command::Sync(_)
            | Command::Merge(_)
            | Command::Rebase(_)
            | Command::CherryPick(_)
            | Command::Revert(_)
            | Command::Stash(_)
            | Command::Reset(_)
            | Command::Land(_)
            | Command::Restack(_)
    ) {
        crate::changes::claims();
    }
    let result = run(cli);
    // After the output and its pager, once.
    if let Some(note) = term::escaped_note().filter(|_| !json) {
        eprintln!("{note}");
    }
    match result {
        Ok(code) => ExitCode::from(code as u8),
        Err(e) => {
            // A command that kept a copy and then failed names the copy.
            let e = e
                .with_saved(crate::saved::kept_this_run())
                .with_what_changed();
            e.report(json);
            ExitCode::from(e.exit_code() as u8)
        }
    }
}

/// `--wait SECS` for the `review` commands whose `--wait` takes an
/// optional value. clap takes such a value only as `--wait=SECS`, since a
/// bare `--wait` may come right before the positional revision. Here a
/// `--wait` followed by a duration ([`parse_secs`]) becomes `--wait=SECS`
/// when the command still has its revision elsewhere (`inbox` has none), so
/// `review status --wait 600 REV`, `review status REV --wait 600` and
/// `review status --wait REV` all mean what they say.
pub fn join_wait_values(args: Vec<OsString>) -> Vec<OsString> {
    /// Options that take their value as the next argument.
    const VALUED: &[&str] = &[
        "--server",
        "--token",
        "--color",
        "--ref",
        "--to",
        "-m",
        "--message",
        "-n",
        "--limit",
    ];
    let text = |a: &OsString| a.to_str().map(str::to_string);
    // Positional words before `--`, skipping option values, with indices.
    let mut words: Vec<(usize, String)> = Vec::new();
    let mut i = 1;
    while i < args.len() {
        let Some(a) = text(&args[i]) else {
            words.push((i, String::new()));
            i += 1;
            continue;
        };
        if a == "--" {
            break;
        }
        if VALUED.contains(&a.as_str()) {
            i += 2;
            continue;
        }
        if !a.starts_with('-') || a == "-" {
            words.push((i, a));
        }
        i += 1;
    }
    let sub = match words.as_slice() {
        [(_, cmd), (_, sub), ..] if cmd == "review" => sub.as_str(),
        _ => return args,
    };
    let needs_rev = match sub {
        "status" | "request" => true,
        "inbox" => false,
        _ => return args,
    };
    let after_sub = words[1].0;
    let waits: Vec<usize> = (after_sub + 1..args.len().saturating_sub(1))
        .take_while(|&i| args[i] != "--")
        .filter(|&i| {
            args[i] == "--wait" && text(&args[i + 1]).is_some_and(|v| parse_secs(&v).is_ok())
        })
        .collect();
    if waits.is_empty() {
        return args;
    }
    let others = words
        .iter()
        .filter(|(i, _)| *i > after_sub && !waits.contains(&(i - 1)))
        .count();
    if needs_rev && others == 0 {
        return args;
    }
    let mut out = Vec::with_capacity(args.len());
    let mut i = 0;
    while i < args.len() {
        if waits.contains(&i) {
            let mut joined = OsString::from("--wait=");
            joined.push(&args[i + 1]);
            out.push(joined);
            i += 2;
        } else {
            out.push(args[i].clone());
            i += 1;
        }
    }
    out
}

/// A `--wait` duration: seconds, or a number with `s`, `m`, `h` or `d`.
pub fn parse_secs(s: &str) -> std::result::Result<u64, String> {
    let (num, unit) = match s.char_indices().last() {
        Some((i, c @ ('s' | 'm' | 'h' | 'd'))) => (&s[..i], c),
        _ => (s, 's'),
    };
    let n: u64 = num
        .parse()
        .ok()
        .filter(|_| !num.is_empty() && num.bytes().all(|b| b.is_ascii_digit()))
        .ok_or_else(|| {
            format!("{s:?} is no duration: give seconds, or a number with s, m, h or d")
        })?;
    let mul = match unit {
        'm' => 60,
        'h' => 3600,
        'd' => 86_400,
        _ => 1,
    };
    n.checked_mul(mul)
        .ok_or_else(|| format!("{s:?} is too long a wait"))
}

/// clap's own output for help and version; for a real usage error also the
/// JSON document when `--json` is on the command line, which clap could not
/// parse for us.
fn usage_error(e: clap::Error) -> ExitCode {
    let code = e.exit_code();
    let json = std::env::args_os().skip(1).any(|a| a == "--json");
    if let Some((name, hint)) = git_habit(&e) {
        CliError::new(
            ErrorKind::Usage,
            format!("unrecognized subcommand '{name}'"),
        )
        .with_hint(hint)
        .report(json);
        return ExitCode::from(code as u8);
    }
    if let Some((arg, hint)) = git_clone_option(&e) {
        CliError::new(ErrorKind::Usage, format!("leep clone has no {arg} option"))
            .with_hint(hint)
            .report(json);
        return ExitCode::from(code as u8);
    }
    if code == 0 || !json {
        let _ = e.print();
        return ExitCode::from(code as u8);
    }
    let text = e.render().to_string();
    let mut lines = text.lines().map(str::trim).filter(|l| !l.is_empty());
    let message = lines
        .next()
        .unwrap_or("bad command line")
        .trim_start_matches("error: ")
        .to_string();
    let rest: Vec<&str> = lines.collect();
    let mut err = CliError::new(ErrorKind::Usage, message);
    if !rest.is_empty() {
        err = err.with_hint(rest.join("\n"));
    }
    err.report(true);
    ExitCode::from(code as u8)
}

/// The git command `e` did not know as a Leep one, and what to run here
/// instead: clap's "similar subcommands" for `fetch` are `switch`, `search`
/// and `watch`, which do something else.
fn git_habit(e: &clap::Error) -> Option<(&'static str, &'static str)> {
    use clap::error::{ContextKind, ContextValue};
    let Some(ContextValue::String(name)) = e.get(ContextKind::InvalidSubcommand) else {
        return None;
    };
    // Only the command itself, not `leep review fetch`.
    let first = std::env::args_os()
        .skip(1)
        .find(|a| !a.to_string_lossy().starts_with('-'))?;
    if first.to_string_lossy() != name.as_str() {
        return None;
    }
    git_command_hint(name)
}

/// A `git clone` option given to `leep clone`, and what to do instead.
fn git_clone_option(e: &clap::Error) -> Option<(String, &'static str)> {
    use clap::error::{ContextKind, ContextValue};
    if e.kind() != clap::error::ErrorKind::UnknownArgument {
        return None;
    }
    let Some(ContextValue::String(arg)) = e.get(ContextKind::InvalidArg) else {
        return None;
    };
    let first = std::env::args_os()
        .skip(1)
        .find(|a| !a.to_string_lossy().starts_with('-'))?;
    if first != "clone" {
        return None;
    }
    let name = arg.split_once('=').map_or(arg.as_str(), |(n, _)| n);
    clone::git_option_hint(name).map(|hint| (name.to_string(), hint))
}

fn git_command_hint(name: &str) -> Option<(&'static str, &'static str)> {
    Some(match name {
        "fetch" => (
            "fetch",
            "there is nothing to fetch: refs are read from the server each time. `leep log main` \
             shows what landed, `leep sync` brings the target ref's head into this working copy",
        ),
        "pull" => (
            "pull",
            "`leep sync` brings the target ref's head into this working copy and keeps your \
             uncommitted changes",
        ),
        "push" => (
            "push",
            "`leep land` puts your commits on the target ref (`--ref NAME` for another)",
        ),
        "add" => (
            "add",
            "there is no staging area: `leep commit` records every change, `leep commit PATH...` \
             only those",
        ),
        _ => return None,
    })
}

/// What goes to `server` from a command run in `wc`, or with no folder
/// in `place` ([`crate::credentials`]); says once what it holds back.
fn creds_for(
    cli: &Cli,
    wc: Option<&WorkCopy>,
    server: &str,
    place: crate::credentials::Place,
) -> crate::credentials::Creds {
    let place = match wc {
        Some(w) => crate::credentials::Place::Folder(&w.config.server),
        None => place,
    };
    crate::credentials::for_server(
        cli.token.as_deref(),
        wc.and_then(|w| w.config.token.as_deref()),
        server,
        place,
    )
}

/// A client for `server` sending only what `creds` lets go.
fn client_for(server: &str, creds: &crate::credentials::Creds) -> Client {
    Client::with_credentials(server, creds.token.as_deref(), creds.extra.as_deref())
}

/// The server `--server` or else `LEEP_SERVER` names, and which.
fn given_server(cli: &Cli) -> Option<(String, server_match::Source)> {
    cli.server
        .clone()
        .map(|s| (s, server_match::Source::Flag))
        .or_else(|| server_match::env_server().map(|s| (s, server_match::Source::Env)))
}

/// Where the server in use came from.
fn server_source(cli: &Cli) -> &'static str {
    given_server(cli)
        .map_or(server_match::Source::WorkingCopy, |(_, s)| s)
        .describe()
}

/// The server-free half of `leep whoami`.
fn whoami_local(
    cli: &Cli,
    wc: Option<&WorkCopy>,
    server: &str,
    source: Option<auth::TokenSource>,
) -> agent::Local {
    agent::Local {
        server: Some(leep_core::redact::without_credentials(server)),
        server_shown: Some(leep_core::redact::url(server)),
        server_source: Some(server_source(cli).to_string()),
        token_source: source.map(|s| s.describe().to_string()),
        token_file: source
            .filter(|s| *s == auth::TokenSource::AgentEnv)
            .and(crate::agent_env::loaded().env.token_file.as_ref())
            .map(|f| f.display().to_string()),
        working_copy: wc.map(|w| w.root.display().to_string()),
        recorded_server: wc.map(|w| leep_core::redact::without_credentials(&w.config.server)),
        server_mismatch: cli.server.is_none()
            && wc
                .zip(server_match::env_server())
                .is_some_and(|(w, used)| !server_match::same(&w.config.server, &used)),
        target_ref: wc.map(|w| w.config.target_ref.clone()),
        base: wc.and_then(|w| w.state.base).map(crate::fmt::short),
        session: env::session_in_force(wc),
        model: env::model_in_force(),
    }
}

/// Run `cli`, then show on stderr the overlap notices its answers carried
/// (ADR 0096), escaped: they name other agents' work. Only the ones this
/// working copy has not shown, that the command did not list itself, and
/// that are about the paths it is about ([`notices`]). Unless an answer
/// already did, one `GET /v1/notices` (at most every
/// [`notices::POLL_EVERY_SECS`], never with `--json`) adds the notices
/// addressed to the user: review requests naming them, new notes on their
/// session's paths. A failed ask is ignored; it never fails the command.
pub fn run(cli: Cli) -> Result<i32> {
    let sink: Arc<Mutex<Vec<Notice>>> = Arc::default();
    let focus: Arc<Mutex<NoticeFocus>> = Arc::default();
    let used: Arc<Mutex<Option<Client>>> = Arc::default();
    let ask = !cli.json
        && !matches!(
            cli.command,
            Command::Init(_) | Command::Clone(_) | Command::Keygen(_) | Command::Config(_)
        );
    if let Command::Who(session::WhoArgs {
        path: Some(p),
        overlaps: false,
        ..
    }) = &cli.command
    {
        focus.lock().unwrap().about([p.clone()]);
    }
    // A 401 names what was held back from this server (ADR 0139).
    let out = run_with(cli, &sink, &focus, &used).map_err(crate::credentials::explain);
    let wc = std::env::current_dir()
        .ok()
        .and_then(|d| WorkCopy::discover(&d).ok());
    let dir = wc.as_ref().map(|w| w.root.join(state::DIR));
    let mut memory = dir.as_deref().map(Memory::load).unwrap_or_default();
    let now = notices::now();
    let mut polled = false;
    let client = used.lock().unwrap().take().filter(|_| ask);
    if let Some(client) = &client {
        if client.notices_asked() {
            memory.polled(now, true);
            polled = true;
        } else if !client.notices_off() && memory.poll_due(now) {
            let ok = client.for_an_extra().notices_now().is_ok();
            memory.polled(now, ok);
            polled = true;
        }
    }
    let mut notices = std::mem::take(&mut *sink.lock().unwrap());
    // A `landed` notice about work the base already holds (a `sync` took
    // it, or it was held from before one) says nothing: drop it.
    let base = wc.as_ref().and_then(|w| w.state.base);
    let mut stale_landed = false;
    if let (Some(client), Some(base)) = (&client, base) {
        let mut stale = notices::StaleLanded::new(base, |c, b| {
            if client.refused_lately() {
                return None;
            }
            let fork = client.for_an_extra().merge_base(&c, &b).ok()?.base;
            Some(fork == Some(c))
        });
        let fresh = notices.len();
        notices.retain(|n| !stale.is_stale(n));
        let held = memory.drop_held(|n| stale.is_stale(n));
        stale_landed = held > 0 || notices.len() != fresh;
    }
    // After a restack, while the ref it copied from is still at the tip
    // that was copied, it holds the same work as the one the copy is on: a
    // notice that it shares files says nothing. Held ones are only left
    // out of this command, and kept.
    let copied = wc.as_ref().and_then(|w| {
        let r = w.state.restacked_from.as_ref()?;
        (r.branch == w.config.target_ref).then(|| r.clone())
    });
    let mut aside = Vec::new();
    if let Some(r) = &copied {
        let about_it = |n: &Notice| {
            n.level == leep_core::api::REVIEW_REF_NOTICE && n.untrusted.title == r.from
        };
        aside = memory.set_aside(about_it);
        let judged = !aside.is_empty() || notices.iter().any(about_it);
        // One brief ask, and only when there is a notice to judge; no
        // answer shows it.
        let unmoved = judged
            && match (&client, r.tip) {
                (Some(c), Some(tip)) if !c.refused_lately() => c
                    .get_ref_once(&r.from, crate::client::NOTICE_TIMEOUT)
                    .is_ok_and(|x| x.target == Some(tip)),
                _ => false,
            };
        if unmoved {
            notices.retain(|n| !about_it(n));
        } else {
            memory.put_back(std::mem::take(&mut aside));
        }
    }
    let focus = std::mem::take(&mut *focus.lock().unwrap());
    let changes = polled
        || stale_landed
        || !notices.is_empty()
        || !focus.listed.is_empty()
        || !focus.items.is_empty()
        || memory.holds();
    let shown = memory.select(notices, &focus, now);
    memory.put_back(aside);
    if let Some(dir) = dir.filter(|_| changes) {
        memory.save(&dir);
    }
    for line in session::notice_lines(&shown) {
        eprintln!("{line}");
    }
    if memory.deferred() > 0 {
        eprintln!("{}", session::deferred_line(memory.deferred()));
    }
    // Last, and never instead of the command's own result (ADR 0120).
    if let Some(note) = crate::skew::notice("leep") {
        eprintln!("{note}");
    }
    out
}

fn run_with(
    cli: Cli,
    sink: &Arc<Mutex<Vec<Notice>>>,
    focus: &Arc<Mutex<NoticeFocus>>,
    used: &Arc<Mutex<Option<Client>>>,
) -> Result<i32> {
    // First, before any request: a private checkout sends no write. The
    // client checks each request too (`private::check_request`).
    if let Some(what) = crate::private::writes(&cli.command) {
        match crate::private::marked_here() {
            Ok(None) => {}
            Ok(Some(root)) => return Err(crate::private::refusal(what, &root)),
            Err(e) => {
                return Err(CliError::user(format!(
                    "{e}, so it may be in a private checkout: `leep {what}` was not sent"
                )))
            }
        }
    }
    // Before anything reads the working copy's state, and before the cache
    // lock (the order `wc_lock` documents); held until this returns.
    crate::answer::set_for_error(None);
    let _wc_lock = crate::wc_lock::for_command(&cli.command)?;
    let json = cli.json;
    crate::answer::stop_printed(false);
    let out = run_locked(cli, sink, focus, used);
    let conflict = crate::error::exit::CONFLICT;
    if json {
        if let Err(e) = &out {
            // Under the lock still: the state the command left.
            crate::answer::set_for_error(
                (e.exit_code() == conflict)
                    .then(crate::answer::conflicted_here)
                    .flatten(),
            );
        }
    }
    // A stop that printed its answer some other way would leave
    // `conflicted_count` out: every one goes through `print_answer`.
    debug_assert!(
        !json || out.as_ref().ok() != Some(&conflict) || crate::answer::take_stop_printed(),
        "an exit 5 answer was printed without `conflicted_count`"
    );
    out
}

/// [`run_with`] once the working copy's lock is held.
fn run_locked(
    cli: Cli,
    sink: &Arc<Mutex<Vec<Notice>>>,
    focus: &Arc<Mutex<NoticeFocus>>,
    used: &Arc<Mutex<Option<Client>>>,
) -> Result<i32> {
    if let Command::Private(args) = &cli.command {
        return crate::private::run(&std::env::current_dir()?, args, cli.json);
    }
    if let Command::Keygen(args) = &cli.command {
        return keygen::run(args);
    }
    if let Command::Config(args) = &cli.command {
        return config::run(args, cli.token.as_deref(), cli.json);
    }
    if let Command::Completions(args) = &cli.command {
        return completions::run(args);
    }
    if let Command::Env(args) = &cli.command {
        return env::run(args, cli.json);
    }
    if let Command::Auth(c) = &cli.command {
        let wc = WorkCopy::discover(&std::env::current_dir()?);
        server_match::gate(cli.server.as_deref(), &wc, server_match::auth_refuses(c))?;
        let wc = wc.ok();
        let env = std::env::var("LEEP_TOKEN").ok();
        let ctx = auth::AuthCtx {
            server: given_server(&cli)
                .map(|(s, _)| s)
                .or_else(|| wc.as_ref().map(|w| w.config.server.clone())),
            flag: cli.token.as_deref(),
            env: env.as_deref(),
            working_copy: wc.as_ref().and_then(|w| w.config.token.as_deref()),
            folder: wc.as_ref().map(|w| w.config.server.clone()),
            named: given_server(&cli).map(|(s, _)| s),
            json: cli.json,
        };
        return auth::run(c, &ctx);
    }
    if let Command::Upgrade(args) = &cli.command {
        // Anywhere: a working copy only lends its server and token, sent
        // with downloads from that server's own origin.
        let wc = WorkCopy::discover(&std::env::current_dir()?).ok();
        let server = given_server(&cli)
            .map(|(s, _)| s)
            .or_else(|| wc.as_ref().map(|w| w.config.server.clone()));
        let creds = server
            .as_deref()
            .map(|s| creds_for(&cli, wc.as_ref(), s, crate::credentials::Place::Outside));
        let token = creds.as_ref().and_then(|c| c.token.clone());
        let extra = creds.as_ref().and_then(|c| c.extra.clone());
        return upgrade::run(
            args,
            server.as_deref(),
            token.as_deref(),
            extra.as_deref(),
            cli.json,
        );
    }
    let cache = Cache::from_env()?;
    if let Command::Cache(c) = &cli.command {
        return cache_cmd::run(c, &cache, cli.json);
    }
    // Held from first use to exit, so `leep cache prune` never removes an
    // object between this command fetching it and reading it.
    let cache = cache.holding();
    if let Command::Init(init::InitCommand { args, keep }) = &cli.command {
        let given = given_server(&cli).map(|(s, _)| s);
        let server = given.as_deref().unwrap_or(DEFAULT_SERVER);
        let creds = creds_for(&cli, None, server, crate::credentials::Place::NewFolder);
        // Only an explicit `--token` is persisted, never an ambient env var.
        let store = cli.token.as_deref().is_some_and(|t| !t.trim().is_empty());
        if keep.keep_files {
            return crate::commands::init_keep::run(
                args,
                keep,
                server,
                given.is_some(),
                &creds,
                store,
                cache,
                cli.json,
            )
            .map(|(_, code)| code);
        }
        return init::run_with(args, server, &creds, store, cache, cli.json).map(|(_, code)| code);
    }
    if let Command::Clone(args) = &cli.command {
        // The URL is the server; the token is used, never stored.
        let server = clone::server_url(&args.url)?;
        let creds = creds_for(&cli, None, &server, crate::credentials::Place::NewFolder);
        return clone::run(args, &creds, cache, cli.json);
    }

    let cwd = std::env::current_dir()?;
    let wc = WorkCopy::discover(&cwd);
    // A command whose answer or write depends on the working copy (its
    // ref, base or session) goes on without one only where there is none.
    // In one that cannot be read, `main` would stand in for its ref, and
    // `undo` would move `main`, so it fails with the working copy's error
    // before anything is sent, ahead of the gate below, whose hint to pass
    // --server would not help here.
    let damaged = match &wc {
        Err(_) if depends_on_working_copy(&cli.command) => damaged_copy_at(&cwd),
        _ => None,
    };
    if damaged.is_some() {
        return Err(damaged_error(wc.expect_err("checked above"), &cwd));
    }
    // In a working copy, LEEP_SERVER must name its own server unless
    // --server says otherwise (ADR 0136): a command that would write
    // refuses before it sends anything; one that reads says so once.
    let warned = server_match::gate(
        cli.server.as_deref(),
        &wc,
        server_match::refuses(&cli.command),
    )?;
    // The others take only extras from the working copy (its ref, base and
    // session in whoami, the "(this session)" mark, where a note is judged):
    // they go on without them, and say so once.
    if let Err(e) = &wc {
        if !warned
            && takes_extras_from_working_copy(&cli.command)
            && damaged_copy_at(&cwd).is_some()
        {
            eprintln!(
                "leep: warning: {}; going on without its ref, base and session",
                not_a_folder(&cwd).unwrap_or_else(|| e.message().to_string())
            );
        }
    }
    if let (
        Command::Workspace(crate::commands::workspace::WorkspaceCmd::Add(_)),
        Some(flag),
        Ok(w),
    ) = (&cli.command, &cli.server, &wc)
    {
        if !server_match::same(&w.config.server, flag) {
            return Err(server_match::workspace_refusal(&w.config.server, flag));
        }
    }
    // A working copy that cannot be read is not asked about, but the
    // server its config.json names is offered, for the person to choose.
    let recorded = wc.is_err().then(|| damaged_server(&cwd)).flatten();
    let server_for = |wc: Option<&WorkCopy>| -> Result<String> {
        given_server(&cli)
            .map(|(s, _)| s)
            .or_else(|| wc.map(|w| w.config.server.clone()))
            .ok_or_else(|| {
                let e = CliError::user(
                    "no server given, and this is not a leep working copy that names one",
                );
                match &recorded {
                    Some(s) => e.with_hint(format!(
                        "pass --server URL or set LEEP_SERVER; this folder's .leep/config.json \
                         names {s}, so to ask that server pass `--server {s}`"
                    )),
                    None => e.with_hint(
                        "pass --server URL or set LEEP_SERVER (for example \
                         https://leep.sidian.dev/<repo>), or cd into a working copy made by \
                         `leep init`",
                    ),
                }
            })
    };

    if let Command::Whoami = &cli.command {
        let wc = wc.as_ref().ok();
        let server = server_for(wc)?;
        let creds = creds_for(&cli, wc, &server, crate::credentials::Place::Outside);
        let source = creds.source;
        let client = client_for(&server, &creds)
            .with_busy_notes(!cli.json)
            .with_notice_sink(sink.clone())
            .with_notice_focus(focus.clone());
        let target_ref = wc.map_or("main", |w| w.config.target_ref.as_str());
        let remote = Remote {
            client: &client,
            cache: &cache,
            base: wc.and_then(|w| w.state.base),
            target_ref,
            json: cli.json,
        };
        return agent::whoami(&remote, &whoami_local(&cli, wc, &server, source));
    }

    // Sessions work in a working copy or, with LEEP_AGENT_SESSION, outside
    // one; `start` keeps the key it makes in the working copy.
    if let Command::Session(_)
    | Command::Who(_)
    | Command::Note(_)
    | Command::Watch(_)
    | Command::Context(_)
    | Command::Work(_) = &cli.command
    {
        let mut wc = wc.ok();
        let server = server_for(wc.as_ref())?;
        let creds = creds_for(
            &cli,
            wc.as_ref(),
            &server,
            crate::credentials::Place::Outside,
        );
        let client = client_for(&server, &creds)
            .with_busy_notes(!cli.json)
            .with_session(session::session_key(None, wc.as_ref()).as_deref())
            .with_notice_sink(sink.clone())
            .with_notice_focus(focus.clone());
        *used.lock().unwrap() = Some(client.clone());
        let target_ref = wc
            .as_ref()
            .map_or_else(|| "main".to_string(), |w| w.config.target_ref.clone());
        let remote = Remote {
            client: &client,
            cache: &cache,
            base: wc.as_ref().and_then(|w| w.state.base),
            target_ref: &target_ref,
            json: cli.json,
        };
        return match &cli.command {
            Command::Session(c) => session::run(&remote, c, wc.as_mut()),
            Command::Who(a) => session::who(&remote, a, wc.as_ref()),
            Command::Note(c) => note::run(&remote, c),
            Command::Watch(a) => watch::watch(&remote, a),
            Command::Context(a) => context::context(&remote, a),
            Command::Work(c) => context::run(&remote, c, wc.as_mut()),
            _ => unreachable!("matched above"),
        };
    }

    // Server-only commands work outside a working copy when a server is
    // given; in one that cannot be read they failed above.
    if server_only(&cli.command) && wc.is_err() {
        // With no working copy there is no ref to default to.
        if let Command::Undo(a) = &cli.command {
            if a.refname.is_none() {
                return Err(CliError::user(
                    "outside a working copy, `leep undo` needs the ref to move back: \
                     `leep undo main`, for example",
                ));
            }
        }
        let server = server_for(None)?;
        let creds = creds_for(&cli, None, &server, crate::credentials::Place::Outside);
        let client = client_for(&server, &creds)
            .with_busy_notes(!cli.json)
            .with_session(session::session_key(None, None).as_deref())
            .with_notice_sink(sink.clone())
            .with_notice_focus(focus.clone());
        *used.lock().unwrap() = Some(client.clone());
        let remote = Remote {
            client: &client,
            cache: &cache,
            base: None,
            target_ref: "main",
            json: cli.json,
        };
        return read_only_cmd(&cli.command, &remote);
    }

    let wc = wc?;
    if crate::wc_lock::held_exclusive() {
        crate::folder_session::note(&wc.root, session::session_key(None, Some(&wc)).as_deref());
    }
    cache.register(&wc.root);
    let server = server_for(Some(&wc))?;
    let creds = creds_for(&cli, Some(&wc), &server, crate::credentials::Place::Outside);
    // Every request is a heartbeat of the agent's session (ADR 0095), and
    // a commit names where it is meant to land, so a session inferred from
    // it hears of lands there.
    let client = client_for(&server, &creds)
        .with_busy_notes(!cli.json)
        .with_session(session::session_key(None, Some(&wc)).as_deref())
        .with_target_ref(Some(&wc.config.target_ref))
        .with_notice_sink(sink.clone())
        .with_notice_focus(focus.clone());
    *used.lock().unwrap() = Some(client.clone());
    let mut ctx = Ctx {
        wc,
        client,
        cache,
        json: cli.json,
    };
    match &cli.command {
        Command::Commit(_)
        | Command::Amend(_)
        | Command::Land(_)
        | Command::Merge(_)
        | Command::Rebase(_)
        | Command::Restack(_)
        | Command::CherryPick(_)
        | Command::Revert(_)
        | Command::Sync(_) => ctx.refuse_bisecting()?,
        _ => {}
    }
    if let Some(r) = &ctx.wc.state.restack {
        // Ref writes that would act on the stopped restack's branch or put
        // a ref on one of its copies, which no ref may hold yet.
        let ours = |n: &str| n == r.branch || n == r.name;
        // A missing revision is the base; any revision is resolved.
        let on_copy = |rev: &Option<String>| match rev {
            None => Ok(true),
            Some(rev) => restack::on_a_copy(&ctx, rev),
        };
        let moves = match &cli.command {
            Command::Branch(a) if a.delete || a.force_delete => a.name.as_deref().is_some_and(ours),
            Command::Branch(a) => a.name.is_some() && on_copy(&a.rev)?,
            Command::Tag(a) => !a.delete && a.name.is_some() && on_copy(&a.rev)?,
            Command::Undo(a) => a.refname.as_deref().is_none_or(ours),
            Command::Workspace(crate::commands::workspace::WorkspaceCmd::Add(a)) => {
                a.branch.is_none() && (a.create.is_none() || on_copy(&a.at)?)
            }
            _ => false,
        };
        if moves {
            ctx.refuse_restacking()?;
        }
    }
    match &cli.command {
        Command::Init(_)
        | Command::Clone(_)
        | Command::Keygen(_)
        | Command::Config(_)
        | Command::Auth(_)
        | Command::Env(_)
        | Command::Completions(_)
        | Command::Whoami
        | Command::Upgrade(_)
        | Command::Private(_) => {
            unreachable!("handled above")
        }
        Command::Checkout(a) => checkout::checkout(&mut ctx, a),
        Command::Bisect(c) => bisect::run(&mut ctx, c),
        Command::Status => status::run(&ctx),
        Command::Diff(a) => diff::run(&ctx, a),
        Command::Commit(a) => commit::run(&mut ctx, a),
        Command::Amend(a) => amend::run(&mut ctx, a),
        Command::Stash(a) => stash::run(&mut ctx, a),
        Command::Saved(a) => saved::run(&mut ctx, a),
        Command::Restore(a) => restore::run(&mut ctx, a),
        Command::Apply(a) => apply::run(&mut ctx, a),
        Command::Files(a) => files::run(&ctx, a),
        Command::Resolve(a) => resolve::run(&mut ctx, a),
        Command::Reset(a) => reset::run(&mut ctx, a),
        Command::Merge(a) => merge::run(&mut ctx, a),
        Command::Rebase(a) => rebase::run(&mut ctx, a),
        Command::Restack(a) => restack::run(&mut ctx, a),
        Command::CherryPick(a) => pick::cherry_pick(&mut ctx, a),
        Command::Revert(a) => pick::revert(&mut ctx, a),
        Command::Land(a) => {
            land::check_ref_named(&ctx.wc, &a.land)?;
            if a.squash.squash && a.land.check {
                squash::check(&mut ctx, a.land.target_ref.as_deref(), &a.squash)
            } else if a.squash.squash {
                squash::run(&mut ctx, a.land.target_ref.as_deref(), &a.squash)
            } else if a.land.check {
                land_check::plain(&mut ctx, &a.land)
            } else {
                land::run(&mut ctx, &a.land)
            }
        }
        Command::Sync(a) => checkout::sync(&mut ctx, a),
        Command::Workspace(c) => crate::commands::workspace::run(&mut ctx, c),
        Command::Branch(a) => branch::branch(&mut ctx, a),
        Command::Switch(a) => branch::switch(&mut ctx, a),
        Command::Tag(a) => branch::tag(&ctx, a),
        Command::Undo(a) => {
            let dir = ctx.wc.root.join(crate::state::DIR);
            reflog::undo_in(&ctx.remote(), a, Some(&dir))
        }
        other => read_only_cmd(other, &ctx.remote()),
    }
}

/// The commands of the session group, and `whoami`, that read extras from
/// the working copy (its ref, base or session) when there is one: in one
/// that cannot be read they go on without them, with a warning, unless
/// [`depends_on_working_copy`] refused them.
fn takes_extras_from_working_copy(cmd: &Command) -> bool {
    matches!(
        cmd,
        Command::Whoami
            | Command::Session(_)
            | Command::Who(_)
            | Command::Note(_)
            | Command::Watch(_)
            | Command::Context(_)
            | Command::Work(_)
    )
}

/// Whether `cmd`'s answer or write depends on the working copy it runs in:
/// its ref, base or session key. Outside one these take `main`, the
/// server's default or no session; in one that cannot be read that would
/// stand in silently. The server-only commands all count (they were
/// decided as a group); of the others, those that take the ref, base or
/// session from the working copy when no flag or `LEEP_AGENT_SESSION`
/// gives it. `whoami`, `watch`, `session list`, `who` without
/// `--overlaps` and notes by id take only extras from it
/// ([`takes_extras_from_working_copy`]) and go on with a warning.
fn depends_on_working_copy(cmd: &Command) -> bool {
    use crate::commands::note::NoteCmd;
    use crate::commands::session::SessionCmd;
    // A session key given some other way than the working copy.
    let keyed = |flag: Option<&str>| session::session_key(flag, None).is_some();
    match cmd {
        c if server_only(c) => true,
        Command::Session(s) => match s {
            SessionCmd::Start(_) => true,
            SessionCmd::Update(a) => !keyed(a.session.as_deref()),
            SessionCmd::End(a) => a.id.is_none() && !keyed(a.session.as_deref()),
            SessionCmd::Show(a) => a.id.is_none() && !keyed(None),
            SessionCmd::List(_) => false,
        },
        Command::Who(a) => a.overlaps && !keyed(None),
        Command::Note(n) => match n {
            NoteCmd::Add(a) => a.at.is_none(),
            NoteCmd::List(a) => a.target_ref.is_none(),
            _ => false,
        },
        Command::Context(a) => a.target_ref.is_none(),
        Command::Work(_) => true,
        _ => false,
    }
}

/// Where a working copy that did not open is: the nearest `.leep` folder
/// at or above `cwd`, else the nearest `.leep` in any form (a file, a
/// dangling link), as [`WorkCopy::discover`] picks it, or `cwd` itself when
/// it cannot be read. `None` only when there is surely none.
fn damaged_copy_at(cwd: &std::path::Path) -> Option<std::path::PathBuf> {
    match crate::paths::canonical(cwd) {
        Err(_) => Some(cwd.to_path_buf()),
        Ok(c) => {
            let leep = |d: &std::path::Path| d.join(state::DIR);
            c.ancestors()
                .find(|d| leep(d).is_dir())
                .or_else(|| c.ancestors().find(|d| leep(d).symlink_metadata().is_ok()))
                .map(std::path::Path::to_path_buf)
        }
    }
}

/// For a `.leep` above `cwd` that is no folder, with no working copy
/// above it, the words that say so.
fn not_a_folder(cwd: &std::path::Path) -> Option<String> {
    let leep = damaged_copy_at(cwd)?.join(state::DIR);
    (leep.symlink_metadata().is_ok() && !leep.is_dir()).then(|| {
        format!(
            "{} is not a folder, so this is no working copy that can be read",
            leep.display()
        )
    })
}

/// The error for a command refused in a working copy that cannot be read:
/// its own error, or for a `.leep` that is no folder one that says so,
/// with the damaged-copy hint unless the error carries one already (a
/// `.leep` that is a link says to make a new working copy).
fn damaged_error(e: CliError, cwd: &std::path::Path) -> CliError {
    let e = match not_a_folder(cwd) {
        Some(m) => CliError::user(m),
        None if e.hint().is_some() => return e,
        None => e,
    };
    match damaged_copy_at(cwd) {
        Some(root) => e.with_hint(state::damaged_hint(&root)),
        None => e,
    }
}

/// The server a working copy that cannot be read still names in its
/// config.json, quoted to paste, for the hint that offers it.
fn damaged_server(cwd: &std::path::Path) -> Option<String> {
    let c = WorkCopy::recorded_config(&damaged_copy_at(cwd)?)?;
    state::shell_word(&leep_core::redact::without_credentials(&c.server))
}

/// Commands that also work outside a working copy, on the server alone.
/// Reviews and undo write to the server but touch no local state.
fn server_only(cmd: &Command) -> bool {
    matches!(
        cmd,
        Command::Log(_)
            | Command::LastChange(_)
            | Command::Show(_)
            | Command::Cat(_)
            | Command::Blame(_)
            | Command::Search(_)
            | Command::Provenance(_)
            | Command::MergeBase(_)
            | Command::Refs
            | Command::Reflog(_)
            | Command::Undo(_)
            | Command::Review(_)
            | Command::Reviews(_)
            | Command::Checks(_)
            | Command::Agent(_)
    )
}

fn read_only_cmd(cmd: &Command, r: &Remote) -> Result<i32> {
    match cmd {
        Command::Log(a) => history::log(r, a),
        Command::LastChange(a) => history::last_change(r, a),
        Command::Show(a) => history::show(r, a),
        Command::Cat(a) => history::cat(r, a),
        Command::Blame(a) => history::blame(r, a),
        Command::Search(a) => search::run(r, a),
        Command::Provenance(a) => history::provenance(r, a),
        Command::MergeBase(a) => history::merge_base(r, a),
        Command::Refs => history::refs(r),
        Command::Reflog(a) => reflog::reflog(r, a),
        Command::Undo(a) => reflog::undo(r, a),
        Command::Review(c) => review::run(r, c),
        Command::Reviews(a) => review::list(r, a),
        Command::Checks(c) => checks::run(r, c),
        Command::Agent(c) => agent::run(r, c),
        _ => unreachable!("not a read-only command"),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn join(args: &[&str]) -> Vec<String> {
        let args = std::iter::once("leep")
            .chain(args.iter().copied())
            .map(OsString::from)
            .collect();
        join_wait_values(args)
            .into_iter()
            .skip(1)
            .map(|a| a.into_string().unwrap())
            .collect()
    }

    /// A hint for a name that became a command would never show.
    #[test]
    fn git_command_hints_name_no_leep_command() {
        for name in ["fetch", "pull", "push", "add"] {
            assert!(git_command_hint(name).is_some(), "{name}");
            let c = command();
            assert!(c.find_subcommand(name).is_none(), "{name} is a command now");
        }
        assert!(
            git_command_hint("comit").is_none(),
            "clap suggests for typos"
        );
    }

    #[test]
    fn a_wait_value_after_a_space_is_joined_only_when_it_is_no_revision() {
        assert_eq!(
            join(&["review", "status", "abc", "--wait", "600"]),
            ["review", "status", "abc", "--wait=600"]
        );
        assert_eq!(
            join(&["review", "status", "--wait", "10m", "abc", "--ref", "main"]),
            ["review", "status", "--wait=10m", "abc", "--ref", "main"]
        );
        // The number is the revision: nothing else is.
        assert_eq!(
            join(&["review", "status", "--wait", "1234"]),
            ["review", "status", "--wait", "1234"]
        );
        // No duration: a bare --wait before the revision.
        assert_eq!(
            join(&["review", "request", "--wait", "abc", "-m", "5"]),
            ["review", "request", "--wait", "abc", "-m", "5"]
        );
        assert_eq!(
            join(&["--server", "x", "review", "inbox", "--wait", "1"]),
            ["--server", "x", "review", "inbox", "--wait=1"]
        );
        assert_eq!(
            join(&["review", "inbox", "--wait", "--mine"]),
            ["review", "inbox", "--wait", "--mine"]
        );
        // Other commands, and anything after `--`, are left alone.
        for args in [
            &["log", "--wait", "5"][..],
            &["review", "approve", "abc", "--wait", "5"],
            &["review", "status", "abc", "--", "--wait", "5"],
        ] {
            assert_eq!(join(args), args);
        }
    }

    #[test]
    fn joined_waits_parse() {
        let parse = |args: &[&str]| {
            let args = std::iter::once("leep").chain(args.iter().copied());
            let args = join_wait_values(args.map(OsString::from).collect());
            Cli::from_arg_matches(&command().try_get_matches_from(args).unwrap()).unwrap()
        };
        let Command::Review(review::ReviewCmd::Status(s)) =
            parse(&["review", "status", "--wait", "2m", "abc"]).command
        else {
            panic!()
        };
        assert_eq!((s.rev.as_str(), s.wait), ("abc", Some(120)));
        let Command::Review(review::ReviewCmd::Status(s)) =
            parse(&["review", "status", "--wait", "abc"]).command
        else {
            panic!()
        };
        assert_eq!((s.rev.as_str(), s.wait), ("abc", Some(3600)));
    }

    #[test]
    fn durations_take_seconds_minutes_hours_and_days() {
        assert_eq!(parse_secs("90"), Ok(90));
        assert_eq!(parse_secs("90s"), Ok(90));
        assert_eq!(parse_secs("2m"), Ok(120));
        assert_eq!(parse_secs("1h"), Ok(3600));
        assert_eq!(parse_secs("5d"), Ok(5 * 86_400));
        assert_eq!(parse_secs("0"), Ok(0));
        for bad in ["", "m", "d", "-5", "+5", "1.5", "abc", "5w", "1 m"] {
            assert!(parse_secs(bad).is_err(), "{bad}");
        }
    }
}
