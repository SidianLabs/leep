//! `leep config`: Leep's own settings, kept in the working copy's
//! `.leep/config.json` or, with `--global`, in the user config file. Only
//! `server` asks a server: the new address, to confirm it.

use clap::builder::PossibleValuesParser;
use clap::Args;
use leep_core::outln;
use serde::Serialize;

use super::print_json;
use crate::error::{CliError, Result};
use crate::identity::{self, user_config_path, Source, UserConfig};
use crate::state::WorkCopy;

/// The settings `leep config` knows.
pub const KEYS: &[&str] = &["author", REQUIRE_REF, SERVER];
/// This working copy's server (ADR 0136).
const SERVER: &str = "server";
const REQUIRE_REF: &str = "land.require-ref";
/// `land.require-ref` from the environment, above both config files.
pub const REQUIRE_REF_ENV: &str = "LEEP_LAND_REQUIRE_REF";

#[derive(Args, Debug)]
pub struct ConfigArgs {
    /// Setting to read or change (supported: author, land.require-ref,
    /// server).
    #[arg(value_parser = PossibleValuesParser::new(KEYS))]
    pub key: String,
    /// New value. Without one, print the value in effect and where it comes
    /// from.
    pub value: Option<String>,
    /// Use the user config file instead of this working copy's
    /// `.leep/config.json`.
    #[arg(long)]
    pub global: bool,
    /// Remove the setting.
    #[arg(long, conflicts_with = "value")]
    pub unset: bool,
}

#[derive(Serialize)]
struct Out {
    author: Option<String>,
    source: Option<Source>,
}

fn user_path() -> Result<std::path::PathBuf> {
    user_config_path().ok_or_else(|| {
        CliError::user("cannot locate the user config file; set XDG_CONFIG_HOME or HOME")
    })
}

fn here() -> Result<WorkCopy> {
    WorkCopy::discover(&std::env::current_dir()?)
}

/// `token` is `--token`, used only by `server`'s probe and never stored.
pub fn run(args: &ConfigArgs, token: Option<&str>, json: bool) -> Result<i32> {
    if args.key == REQUIRE_REF {
        return run_require_ref(args, json);
    }
    if args.key == SERVER {
        return run_server(args, token, json);
    }
    if args.unset {
        return write(None, args.global, json);
    }
    if let Some(v) = &args.value {
        let v = v.trim();
        if v.is_empty() {
            return Err(CliError::user(
                "the author is empty; use `leep config --unset author` to remove it",
            ));
        }
        if v.contains(char::is_control) {
            return Err(CliError::user(
                "the author must be one line without control characters",
            ));
        }
        return write(Some(v.to_string()), args.global, json);
    }
    let out = if args.global {
        let path = user_path()?;
        let author = UserConfig::load(&path)?.author;
        Out {
            source: author.as_ref().map(|_| Source::User),
            author,
        }
    } else {
        let wc = here().ok();
        match identity::resolve(None, wc.as_ref())? {
            Some((a, s)) => Out {
                author: Some(a),
                source: Some(s),
            },
            None => Out {
                author: None,
                source: Some(Source::Server),
            },
        }
    };
    if json {
        print_json(&out)?;
    } else {
        match (&out.author, out.source) {
            (Some(a), Some(s)) => {
                outln!("{a}");
                eprintln!("(from {})", s.describe());
            }
            (None, Some(Source::Server)) => eprintln!(
                "no author set locally; commits use {}",
                Source::Server.describe()
            ),
            _ => eprintln!("no author set in {}", Source::User.describe()),
        }
    }
    Ok(0)
}

/// Set or (with `None`) remove the author at one level.
fn write(author: Option<String>, global: bool, json: bool) -> Result<i32> {
    let level = if global {
        let path = user_path()?;
        let mut c = UserConfig::load(&path)?;
        // Removing from a file that does not exist creates nothing.
        if author.is_some() || path.exists() {
            c.author = author.clone();
            c.save(&path)?;
        }
        Source::User
    } else {
        let mut wc = here()?;
        wc.config.author = author.clone();
        wc.save_config()?;
        Source::Repo
    };
    if json {
        print_json(&Out {
            author: author.clone(),
            source: Some(level),
        })?;
    } else {
        match &author {
            Some(a) => eprintln!("author set to {a:?} in {}", level.describe()),
            None => eprintln!("author removed from {}", level.describe()),
        }
    }
    // Say so when a value above this level hides the change.
    if author.is_some() {
        if let Ok(Some((a, s))) = identity::resolve(None, here().ok().as_ref()) {
            if s < level {
                eprintln!(
                    "note: {} sets the author to {a:?}, which wins",
                    s.describe()
                );
            }
        }
    }
    Ok(0)
}

fn parse_bool(v: &str) -> Option<bool> {
    match v.trim().to_ascii_lowercase().as_str() {
        "1" | "true" | "yes" | "on" => Some(true),
        "0" | "false" | "no" | "off" => Some(false),
        _ => None,
    }
}

/// Whether `leep land` must name its ref, and where that comes from:
/// `LEEP_LAND_REQUIRE_REF`, the working copy's config, the user config, off.
/// A value that is neither on nor off is an error: a typo in a guard must
/// not turn it off unsaid.
pub fn require_ref(wc: Option<&WorkCopy>) -> Result<(bool, String)> {
    if let Ok(v) = std::env::var(REQUIRE_REF_ENV) {
        if !v.trim().is_empty() {
            let on = parse_bool(&v).ok_or_else(|| {
                CliError::user(format!("{REQUIRE_REF_ENV} must be 1 or 0, not {v:?}"))
            })?;
            return Ok((on, REQUIRE_REF_ENV.into()));
        }
    }
    if let Some(on) = wc.and_then(|w| w.config.land.require_ref) {
        return Ok((on, Source::Repo.describe()));
    }
    if let Some(path) = user_config_path() {
        if let Some(on) = UserConfig::load(&path)?.land.require_ref {
            return Ok((on, Source::User.describe()));
        }
    }
    Ok((false, "the default".into()))
}

fn run_require_ref(args: &ConfigArgs, json: bool) -> Result<i32> {
    let print = |on: Option<bool>, source: &str| -> Result<()> {
        if json {
            return print_json(&serde_json::json!({ "require_ref": on, "source": source }));
        }
        match on {
            Some(on) => {
                outln!("{on}");
                eprintln!("(from {source})");
            }
            None => eprintln!("{REQUIRE_REF} is not set in {source}"),
        }
        Ok(())
    };
    let level = if args.global {
        Source::User
    } else {
        Source::Repo
    }
    .describe();
    let new = match &args.value {
        None if args.unset => None,
        None if args.global => {
            print(UserConfig::load(&user_path()?)?.land.require_ref, &level)?;
            return Ok(0);
        }
        None => {
            let (on, source) = require_ref(here().ok().as_ref())?;
            print(Some(on), &source)?;
            return Ok(0);
        }
        Some(v) => Some(parse_bool(v).ok_or_else(|| {
            CliError::user(format!("{REQUIRE_REF} must be true or false, not {v:?}"))
        })?),
    };
    if args.global {
        let path = user_path()?;
        let mut c = UserConfig::load(&path)?;
        // Removing from a file that does not exist creates nothing.
        if new.is_some() || path.exists() {
            c.land.require_ref = new;
            c.save(&path)?;
        }
    } else {
        let mut wc = here()?;
        wc.config.land.require_ref = new;
        wc.save_config()?;
    }
    if json {
        print(new, &level)?;
    } else {
        match new {
            Some(on) => eprintln!("{REQUIRE_REF} set to {on} in {level}"),
            None => eprintln!("{REQUIRE_REF} removed from {level}"),
        }
    }
    // Say so when a value above this level hides the change.
    if let (Some(on), Ok((now, source))) = (new, require_ref(here().ok().as_ref())) {
        if now != on {
            eprintln!("note: {source} sets {REQUIRE_REF} to {now}, which wins");
        }
    }
    Ok(0)
}

#[derive(Serialize)]
struct ServerOut {
    /// Without credentials.
    server: String,
    /// The address before this change; none when only shown.
    #[serde(skip_serializing_if = "Option::is_none")]
    previous: Option<String>,
    /// The changeset the new address was confirmed by.
    #[serde(skip_serializing_if = "Option::is_none")]
    confirmed_base: Option<String>,
    /// `.leep/config.json` keeps a token, which now goes to the new address.
    config_token: bool,
    /// The agent environment names a token file, whose token now goes to
    /// the new address.
    #[serde(skip_serializing_if = "std::ops::Not::not")]
    agent_token: bool,
    /// Other working copies linked with this one (`leep workspace`), which
    /// still name the old address.
    #[serde(skip_serializing_if = "is_zero")]
    workspaces_left: usize,
}

fn is_zero(n: &usize) -> bool {
    *n == 0
}

/// `leep config server [URL]`: show this working copy's server, or point it
/// at a new address, as for a server that moved. The new address must answer
/// for the working copy's base changeset with that changeset (its id and its
/// hash), asked with a token meant for that address: `--token` (`flag`, never
/// stored), `LEEP_TOKEN`, or a login stored for it. Never the token in
/// `.leep/config.json` or the agent environment's token file, both of which
/// were for the old address; each stays where it is, and the command says
/// it now goes to the new address. `LEEP_EXTRA_HEADERS` go with the probe,
/// as with every request (ADR 0136). Nothing the address chooses is shown
/// or kept (`Client::probe_changeset`). Holds the working copy lock
/// (`wc_lock::mode`), so no command here runs between the check and the
/// write.
fn run_server(args: &ConfigArgs, flag: Option<&str>, json: bool) -> Result<i32> {
    use crate::server_match::{checked_url, shown};
    if args.global {
        return Err(
            CliError::user("the server is a setting of a working copy, not of the user")
                .with_hint("run `leep config server URL` inside the working copy"),
        );
    }
    if args.unset {
        return Err(
            CliError::user("a working copy needs a server; it cannot be removed")
                .with_hint("point it at another address with `leep config server URL`"),
        );
    }
    let wc = here()?;
    let old = wc.config.server.clone();
    let agent_token = crate::agent_env::loaded().env.token_file.is_some();
    let Some(value) = &args.value else {
        if json {
            print_json(&ServerOut {
                server: leep_core::redact::without_credentials(&old),
                previous: None,
                confirmed_base: None,
                config_token: wc.config.token.is_some(),
                agent_token,
                workspaces_left: 0,
            })?;
        } else {
            outln!("{}", shown(&old));
        }
        return Ok(0);
    };
    let new = checked_url(value)?;
    let Some(base) = wc.state.base else {
        return Err(CliError::user(format!(
            "this working copy has no base changeset to confirm {} by; it still points at {}",
            shown(&new),
            shown(&old)
        ))
        .with_hint("make a new working copy there with `leep init --server URL`"));
    };
    // The address the folder moves to counts as its own; the folder's and
    // the agent's tokens are never sent to it (ADR 0139).
    let mut found = crate::credentials::Found::now(flag, None);
    found.agent = false;
    let place = crate::credentials::Place::Folder(&new);
    let creds = crate::credentials::pick(&found, &new, place, super::auth::stored_token, || None);
    crate::credentials::say(&new, &creds.held);
    // What was held back: set, but for the server LEEP_SERVER names.
    let held: Vec<crate::credentials::Kind> = creds.held.iter().map(|(k, _)| *k).collect();
    let hint = if held.is_empty() {
        "check the address; if the server needs a token, sign in to it with `leep auth \
         login --server URL`, set LEEP_TOKEN, or pass --token"
            .to_string()
    } else {
        let names: Vec<&str> = held.iter().map(|k| k.describe()).collect();
        format!(
            "check the address; {} {} set but not sent, as LEEP_SERVER names {}: point \
             LEEP_SERVER at {} or unset it to send {}, or pass --token",
            crate::credentials::and_list(&names),
            if names.len() == 1 { "is" } else { "are" },
            crate::credentials::env_server_shown().unwrap_or_else(|| "another server".into()),
            shown(&new),
            if names.len() == 1 { "it" } else { "them" }
        )
    };
    let codes: Vec<String> = held.iter().map(|k| k.code().to_string()).collect();
    let not_confirmed = |why: String| {
        CliError::user(format!(
            "could not confirm that {} holds this working copy's base {}: {}; it still \
             points at {}",
            shown(&new),
            crate::fmt::short(base),
            why,
            shown(&old)
        ))
        .with_hint(hint.clone())
        .with_held_back(codes.clone())
    };
    let client = crate::client::Client::with_credentials(
        &new,
        creds.token.as_deref(),
        creds.extra.as_deref(),
    );
    let info = client.probe_changeset(&base).map_err(not_confirmed)?;
    if info.id != base || info.changeset.id() != base {
        return Err(not_confirmed(
            "it did not answer as a Leep server with this base".into(),
        ));
    }
    let mut wc = wc;
    wc.config.server = new.clone();
    wc.save_config()?;
    let config_token = wc.config.token.is_some();
    let workspaces_left = super::workspace::linked_count(&wc.root);
    if json {
        print_json(&ServerOut {
            server: leep_core::redact::without_credentials(&new),
            previous: Some(leep_core::redact::without_credentials(&old)),
            confirmed_base: Some(base.to_string()),
            config_token,
            agent_token,
            workspaces_left,
        })?;
    } else {
        eprintln!(
            "this working copy's server is now {} (was {}); it holds the base {}",
            shown(&new),
            shown(&old),
            crate::fmt::short(base)
        );
    }
    let kept: Vec<&str> = [
        (config_token, ".leep/config.json"),
        (agent_token, "the agent environment's token file"),
    ]
    .into_iter()
    .filter_map(|(on, what)| on.then_some(what))
    .collect();
    if !kept.is_empty() {
        eprintln!(
            "note: {} keeps a token, which commands here now send to {}; if it was only for \
             {}, remove it there",
            kept.join(" and "),
            shown(&new),
            shown(&old)
        );
    }
    if workspaces_left > 0 {
        eprintln!(
            "note: {workspaces_left} linked working cop{} (`leep workspace list`) still name {}; \
             run `leep config server URL` in each",
            if workspaces_left == 1 { "y" } else { "ies" },
            shown(&old)
        );
    }
    Ok(0)
}
