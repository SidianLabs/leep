//! `leep env`: show, set and clear the persisted agent environment
//! (`.leep/agent.json`, see [`crate::agent_env`]).

use std::path::{Path, PathBuf};

use clap::{Args, Subcommand};
use leep_core::outln;
use serde::Serialize;

use super::print_json;
use crate::agent_env::{self, AgentEnv, MODEL_ENV, PATH_ENV, SESSION_ENV};
use crate::error::{CliError, Result};
use crate::state::{WorkCopy, DIR};

#[derive(Args, Debug)]
pub struct EnvArgs {
    #[command(subcommand)]
    pub cmd: Option<EnvCmd>,
}

#[derive(Subcommand, Debug)]
pub enum EnvCmd {
    /// Show the session key, model and token in force and where each comes
    /// from (the default).
    Show,
    /// Keep a session key, model or token for every later command here.
    Set(SetArgs),
    /// Forget values set with `leep env set` (all of them without flags).
    Unset(UnsetArgs),
    /// Print `export` lines for a shell: `eval "$(leep env export)"`.
    Export,
}

#[derive(Args, Debug)]
pub struct SetArgs {
    /// The agent session key commits and sessions carry.
    #[arg(long, value_name = "KEY", conflicts_with = "new_session")]
    pub session: Option<String>,
    /// Make a fresh session key and keep it.
    #[arg(long)]
    pub new_session: bool,
    /// The agent model, recorded on commits and sessions.
    #[arg(long, value_name = "MODEL")]
    pub model: Option<String>,
    /// Read a token from stdin and keep it in an owner-only file under the
    /// user config directory; `agent.json` only names the file.
    #[arg(long, conflicts_with = "token_file")]
    pub token_stdin: bool,
    /// Use the token in this file (owner-only, outside the working copy).
    #[arg(long, value_name = "PATH")]
    pub token_file: Option<PathBuf>,
}

#[derive(Args, Debug)]
pub struct UnsetArgs {
    #[arg(long)]
    pub session: bool,
    #[arg(long)]
    pub model: bool,
    /// Forget the token file (deleting it when `--token-stdin` made it).
    #[arg(long = "token-file")]
    pub token_file: bool,
}

/// One value in force and where it comes from.
#[derive(Clone, Serialize, Debug, PartialEq, Eq)]
pub struct InForce {
    pub value: String,
    pub source: String,
}

/// The session key in force (as [`super::session::session_key`] picks it)
/// and where it comes from.
pub fn session_in_force(wc: Option<&WorkCopy>) -> Option<InForce> {
    let loaded = agent_env::loaded();
    let from_env = std::env::var(SESSION_ENV)
        .ok()
        .filter(|v| !v.trim().is_empty());
    if let Some(v) = from_env {
        let source = if loaded.caller_session || loaded.env.session.as_deref() != Some(v.trim()) {
            SESSION_ENV.to_string()
        } else {
            file_source(loaded.path.as_deref())
        };
        return Some(InForce {
            value: v.trim().to_string(),
            source,
        });
    }
    wc.and_then(|w| w.state.session.clone()).map(|v| InForce {
        value: v,
        source: ".leep/state.json (made by `leep session start`)".into(),
    })
}

/// The agent model in force and where it comes from.
pub fn model_in_force() -> Option<InForce> {
    let loaded = agent_env::loaded();
    let v = std::env::var(MODEL_ENV)
        .ok()
        .filter(|v| !v.trim().is_empty())?;
    let source = if loaded.caller_model || loaded.env.model.as_deref() != Some(v.trim()) {
        MODEL_ENV.to_string()
    } else {
        file_source(loaded.path.as_deref())
    };
    Some(InForce {
        value: v.trim().to_string(),
        source,
    })
}

fn file_source(path: Option<&Path>) -> String {
    match path {
        Some(p) => format!("the agent environment ({})", p.display()),
        None => "the agent environment".into(),
    }
}

#[derive(Serialize)]
struct ShowOut {
    file: Option<String>,
    stored: AgentEnv,
    session: Option<InForce>,
    model: Option<InForce>,
    token: Option<String>,
}

pub fn run(args: &EnvArgs, json: bool) -> Result<i32> {
    let cwd = std::env::current_dir()?;
    let wc = WorkCopy::discover(&cwd).ok();
    match args.cmd.as_ref().unwrap_or(&EnvCmd::Show) {
        EnvCmd::Show => show(wc.as_ref(), json),
        EnvCmd::Set(a) => set(a, &cwd, wc.as_ref(), json),
        EnvCmd::Unset(a) => unset(a, &cwd, json),
        EnvCmd::Export => export(wc.as_ref()),
    }
}

fn file_path(cwd: &Path) -> Result<PathBuf> {
    agent_env::path_for(cwd, std::env::var(PATH_ENV).ok().as_deref()).ok_or_else(|| {
        CliError::user("not in a leep working copy, so there is no .leep/agent.json to keep it in")
            .with_hint(format!(
                "cd into a working copy (or make one with `leep init`), or set {PATH_ENV} to \
                 a file of your own, such as ~/.config/leep/agent-w1.json"
            ))
    })
}

fn show(wc: Option<&WorkCopy>, json: bool) -> Result<i32> {
    let loaded = agent_env::loaded();
    let session = session_in_force(wc);
    let model = model_in_force();
    let token = std::env::var("LEEP_TOKEN")
        .ok()
        .filter(|t| !t.trim().is_empty())
        .map(|_| "LEEP_TOKEN".to_string())
        .or_else(|| {
            loaded.env.token_file.as_ref().map(|f| {
                let to = loaded.env.token_server.as_deref().map_or_else(
                    || "this folder's server".to_string(),
                    crate::server_match::shown,
                );
                format!("token file {}, sent only to {to}", f.display())
            })
        });
    if json {
        print_json(&ShowOut {
            file: loaded.path.as_ref().map(|p| p.display().to_string()),
            stored: loaded.env.clone(),
            session,
            model,
            token,
        })?;
        return Ok(0);
    }
    match &loaded.path {
        Some(p) if p.exists() => outln!("agent environment: {}", p.display()),
        Some(p) => outln!(
            "agent environment: none yet ({} would hold it)",
            p.display()
        ),
        None => {
            outln!("agent environment: none (not in a working copy, and {PATH_ENV} is not set)")
        }
    }
    if let Some(p) = &loaded.problem {
        outln!("    ignored: {p}");
    }
    let line = |what: &str, v: &Option<InForce>| match v {
        Some(v) => format!("    {what}: {} (from {})", v.value, v.source),
        None => format!("    {what}: none"),
    };
    outln!("{}", line("session key", &session));
    outln!("{}", line("model", &model));
    outln!(
        "    token: {}",
        token.as_deref().map_or_else(
            || "none here (commands fall back to .leep/config.json, then `leep auth login`)".into(),
            |t| format!("from {t}")
        )
    );
    if loaded.env.is_empty() {
        outln!("Set values with `leep env set --session KEY --model NAME --token-stdin`.");
    }
    Ok(0)
}

#[derive(Serialize)]
struct SetOut {
    file: String,
    stored: AgentEnv,
}

fn set(a: &SetArgs, cwd: &Path, wc: Option<&WorkCopy>, json: bool) -> Result<i32> {
    if a.session.is_none()
        && !a.new_session
        && a.model.is_none()
        && !a.token_stdin
        && a.token_file.is_none()
    {
        return Err(CliError::user("nothing to set").with_hint(
            "give one or more of --session KEY, --new-session, --model NAME, --token-stdin, \
             --token-file PATH",
        ));
    }
    let path = file_path(cwd)?;
    let mut env = AgentEnv::load(&path)?;
    let nonempty = |what: &str, v: &str| -> Result<String> {
        let v = v.trim();
        if v.is_empty() || v.chars().any(char::is_control) {
            return Err(CliError::user(format!("{what} must be a non-empty line")));
        }
        Ok(v.to_string())
    };
    if let Some(s) = &a.session {
        env.session = Some(nonempty("--session", s)?);
    }
    if a.new_session {
        env.session = Some(super::session::new_key());
    }
    if let Some(m) = &a.model {
        env.model = Some(nonempty("--model", m)?);
    }
    let old_token = env.token_file.clone();
    if a.token_stdin || a.token_file.is_some() {
        // The token goes to this server only (ADR 0139).
        env.token_server = wc
            .map(|w| w.config.server.clone())
            .or_else(crate::server_match::env_server);
    }
    if a.token_stdin {
        let token = agent_env::read_stdin_token()?;
        let tag = wc
            .and_then(|w| w.root.file_name())
            .map(|n| n.to_string_lossy().into_owned())
            .unwrap_or_else(|| "agent".into());
        env.token_file = Some(agent_env::store_token(&tag, &token)?);
    }
    if let Some(f) = &a.token_file {
        let f = std::path::absolute(f)?;
        agent_env::read_token_file(&f)?;
        let inside = cwd
            .ancestors()
            .find(|d| d.join(DIR).is_dir())
            .and_then(|root| std::fs::canonicalize(root).ok())
            .zip(std::fs::canonicalize(&f).ok())
            .is_some_and(|(root, f)| f.starts_with(root));
        if inside {
            return Err(CliError::user(format!(
                "{} is inside the working copy, where a commit could pick it up",
                f.display()
            ))
            .with_hint(
                "keep tokens outside the working copy: `leep env set --token-stdin < FILE` \
                 copies it to an owner-only file under the user config directory",
            ));
        }
        env.token_file = Some(f);
    }
    env.save(&path)?;
    if let Some(old) = old_token.filter(|o| Some(o) != env.token_file.as_ref()) {
        if agent_env::is_stored_token(&old) {
            let _ = std::fs::remove_file(old);
        }
    }
    if json {
        print_json(&SetOut {
            file: path.display().to_string(),
            stored: env,
        })?;
    } else {
        outln!("Saved the agent environment in {}:", path.display());
        if let Some(s) = &env.session {
            outln!("    session key: {s}");
        }
        if let Some(m) = &env.model {
            outln!("    model: {m}");
        }
        if let Some(f) = &env.token_file {
            outln!("    token file: {} (owner-only)", f.display());
            match &env.token_server {
                Some(s) => outln!("    sent only to: {}", crate::server_match::shown(s)),
                None => outln!(
                    "    sent to: whatever server a command names (no working copy here and \
                     LEEP_SERVER unset, so no server was recorded; init and clone hold it back)"
                ),
            }
        }
        outln!(
            "Flags and LEEP_* variables still win over these. `leep env` shows what is in force."
        );
    }
    Ok(0)
}

fn unset(a: &UnsetArgs, cwd: &Path, json: bool) -> Result<i32> {
    let path = file_path(cwd)?;
    let mut env = AgentEnv::load(&path)?;
    let all = !a.session && !a.model && !a.token_file;
    if all || a.session {
        env.session = None;
    }
    if all || a.model {
        env.model = None;
    }
    if all || a.token_file {
        env.token_server = None;
        if let Some(f) = env.token_file.take() {
            if agent_env::is_stored_token(&f) {
                let _ = std::fs::remove_file(f);
            }
        }
    }
    env.save(&path)?;
    if json {
        print_json(&SetOut {
            file: path.display().to_string(),
            stored: env,
        })?;
    } else if env.is_empty() {
        outln!("Removed the agent environment ({}).", path.display());
    } else {
        outln!("Updated the agent environment in {}.", path.display());
    }
    Ok(0)
}

/// `'text'` for a POSIX shell.
fn quote(s: &str) -> String {
    format!("'{}'", s.replace('\'', r"'\''"))
}

fn export(wc: Option<&WorkCopy>) -> Result<i32> {
    for line in export_lines(
        session_in_force(wc).map(|s| s.value).as_deref(),
        model_in_force().map(|m| m.value).as_deref(),
        agent_env::loaded().env.token_file.as_deref(),
        wc.map(|w| w.config.server.as_str()),
    ) {
        outln!("{line}");
    }
    Ok(0)
}

/// The `export` lines: values, never the token itself, which the shell
/// reads from its file. The server goes out whole, userinfo included, on
/// purpose: these lines are for `eval`, and a redacted address would not
/// reach the server. Its output belongs in a shell, not in a log.
pub fn export_lines(
    session: Option<&str>,
    model: Option<&str>,
    token_file: Option<&Path>,
    server: Option<&str>,
) -> Vec<String> {
    let mut out = Vec::new();
    if let Some(s) = server {
        out.push(format!("export LEEP_SERVER={}", quote(s)));
    }
    if let Some(s) = session {
        out.push(format!("export {SESSION_ENV}={}", quote(s)));
    }
    if let Some(m) = model {
        out.push(format!("export {MODEL_ENV}={}", quote(m)));
    }
    if let Some(f) = token_file {
        out.push(format!(
            "export LEEP_TOKEN=\"$(cat {})\"",
            quote(&f.display().to_string())
        ));
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn export_quotes_values_and_never_prints_the_token() {
        assert_eq!(
            export_lines(
                Some("leep-1"),
                Some("it's"),
                Some(Path::new("/h/t.token")),
                Some("https://h/r")
            ),
            [
                "export LEEP_SERVER='https://h/r'",
                "export LEEP_AGENT_SESSION='leep-1'",
                r"export LEEP_AGENT_MODEL='it'\''s'",
                "export LEEP_TOKEN=\"$(cat '/h/t.token')\"",
            ]
        );
        assert!(export_lines(None, None, None, None).is_empty());
    }
}
