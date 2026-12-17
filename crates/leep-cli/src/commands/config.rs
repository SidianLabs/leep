//! `leep config`: Leep's own settings, kept in the working copy's
//! `.leep/config.json` or, with `--global`, in the user config file. It needs
//! no server.

use clap::builder::PossibleValuesParser;
use clap::Args;
use leep_core::outln;
use serde::Serialize;

use super::print_json;
use crate::error::{CliError, Result};
use crate::identity::{self, user_config_path, Source, UserConfig};
use crate::state::WorkCopy;

/// The settings `leep config` knows.
pub const KEYS: &[&str] = &["author", REQUIRE_REF];
const REQUIRE_REF: &str = "land.require-ref";
/// `land.require-ref` from the environment, above both config files.
pub const REQUIRE_REF_ENV: &str = "LEEP_LAND_REQUIRE_REF";

#[derive(Args, Debug)]
pub struct ConfigArgs {
    /// Setting to read or change (supported: author, land.require-ref).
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

pub fn run(args: &ConfigArgs, json: bool) -> Result<i32> {
    if args.key == REQUIRE_REF {
        return run_require_ref(args, json);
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
