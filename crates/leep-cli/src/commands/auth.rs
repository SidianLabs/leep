//! `leep auth`: log in to a server once per machine (ADR 0116, phase 1).
//!
//! Tokens are kept in `hosts.json` beside the user config file, owner-only,
//! keyed by server URL. A command that has no `--token`, no `LEEP_TOKEN` and
//! no token in its working copy takes the stored token whose key is the
//! longest prefix of its server URL.

use std::collections::BTreeMap;
use std::fs;
use std::io::{BufRead, IsTerminal};
use std::path::{Path, PathBuf};

use clap::{Args, Subcommand};
use leep_core::outln;
use serde::{Deserialize, Serialize};

use super::print_json;
use crate::client::Client;
use crate::error::{CliError, Result};
use crate::identity::user_config_path;
use crate::state::atomic_write_mode;

#[derive(Subcommand, Debug)]
pub enum AuthCommand {
    /// Log in through the browser (GitHub) and store the token for this
    /// user; `--with-token` or `--paste` take a token instead.
    Login(LoginArgs),
    /// Issue a short-lived, narrower token for an agent, derived from your
    /// login (printed on stdout).
    Agent(AgentArgs),
    /// Show the stored logins and which token commands here use.
    Status,
    /// Forget the stored token for the server.
    Logout,
    /// Print the stored token for the server (for scripts).
    Token,
}

#[derive(Args, Debug)]
pub struct LoginArgs {
    /// Read a token from stdin instead of logging in through the browser.
    #[arg(long, conflicts_with = "paste")]
    pub with_token: bool,
    /// Prompt for a token (input hidden) instead of logging in through the
    /// browser.
    #[arg(long)]
    pub paste: bool,
    /// Print the login page's address instead of opening a browser.
    #[arg(long)]
    pub no_browser: bool,
    /// Store the token for this exact server URL only, not for every
    /// repository on its host.
    #[arg(long)]
    pub exact: bool,
}

#[derive(Args, Debug)]
pub struct AgentArgs {
    /// The agent's name, one segment of a-z, 0-9 and -; it becomes
    /// `<you>/<name>`.
    pub name: String,
    /// How long the token lives: 30m, 12h, 7d (default 1d, at most 30d,
    /// never past your own token's expiry).
    #[arg(long, value_parser = super::auth_device::parse_ttl)]
    pub ttl: Option<u64>,
    /// read or write (default: yours; never wider).
    #[arg(long, value_parser = ["read", "write"])]
    pub role: Option<String>,
    /// Let the agent post reviews (needs you to be able to).
    #[arg(long)]
    pub review: bool,
}

#[derive(Default, Serialize, Deserialize)]
pub struct Hosts {
    #[serde(default)]
    pub hosts: BTreeMap<String, HostEntry>,
}

#[derive(Clone, Serialize, Deserialize)]
pub struct HostEntry {
    pub token: String,
    /// The identity the server named at login, for `auth status` offline.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub name: Option<String>,
    /// The server URL the token was checked against at login: a host-wide
    /// key has no API of its own, so `auth status` asks this one.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub checked_with: Option<String>,
}

/// `hosts.json` beside the user config file.
pub fn hosts_path() -> Option<PathBuf> {
    user_config_path().map(|p| p.with_file_name("hosts.json"))
}

/// A server URL as a store key: trimmed, without a trailing slash.
pub fn normalize(server: &str) -> String {
    server.trim().trim_end_matches('/').to_string()
}

/// `scheme://host[:port]` of a URL; the URL itself when it has no path.
pub fn origin(server: &str) -> String {
    let s = normalize(server);
    match s.find("://") {
        Some(i) => match s[i + 3..].find('/') {
            Some(j) => s[..i + 3 + j].to_string(),
            None => s,
        },
        None => s,
    }
}

/// Whether what is sent to `server` crosses a network unencrypted.
fn in_clear(server: &str) -> bool {
    let Ok(url) = reqwest::Url::parse(server.trim()) else {
        return false;
    };
    let host = url.host_str().unwrap_or_default();
    let host = host.trim_start_matches('[').trim_end_matches(']');
    let here = host == "localhost"
        || host
            .parse::<std::net::IpAddr>()
            .is_ok_and(|ip| ip.is_loopback());
    url.scheme() == "http" && !here
}

impl Hosts {
    pub fn load(path: &Path) -> Result<Hosts> {
        let bytes = match fs::read(path) {
            Ok(b) => b,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(Hosts::default()),
            Err(e) => {
                return Err(CliError::user(format!(
                    "cannot read {}: {e}",
                    path.display()
                )))
            }
        };
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let mode = fs::metadata(path)?.permissions().mode();
            if mode & 0o077 != 0 {
                return Err(CliError::user(format!(
                    "{}: permissions {:o} are too open for stored tokens; run `chmod 600 {}`",
                    path.display(),
                    mode & 0o777,
                    path.display()
                )));
            }
        }
        serde_json::from_slice(&bytes)
            .map_err(|e| CliError::user(format!("bad {}: {e}", path.display())))
    }

    pub fn save(&self, path: &Path) -> Result<()> {
        if let Some(dir) = path.parent() {
            fs::create_dir_all(dir)?;
        }
        atomic_write_mode(path, &serde_json::to_vec_pretty(self)?, true)
    }

    /// The key that serves `server`: the longest stored key that equals it
    /// or is a prefix of it ending at a `/`.
    pub fn key_for(&self, server: &str) -> Option<&str> {
        let s = normalize(server);
        self.hosts
            .keys()
            .filter(|k| {
                s == **k
                    || s.strip_prefix(k.as_str())
                        .is_some_and(|r| r.starts_with('/'))
            })
            .max_by_key(|k| k.len())
            .map(String::as_str)
    }

    pub fn token_for(&self, server: &str) -> Option<&str> {
        self.key_for(server)
            .and_then(|k| self.hosts.get(k))
            .map(|e| e.token.as_str())
            .filter(|t| !t.trim().is_empty())
    }
}

/// The stored token for `server`, if any. A store that cannot be read is
/// reported once on stderr and treated as empty, so a broken file never
/// stops a command that has another way to authenticate.
pub fn stored_token(server: &str) -> Option<String> {
    let path = hosts_path()?;
    match Hosts::load(&path) {
        Ok(h) => h.token_for(server).map(str::to_string),
        Err(e) => {
            eprintln!("warning: {e}");
            None
        }
    }
}

fn store_path() -> Result<PathBuf> {
    hosts_path().ok_or_else(|| {
        CliError::user("cannot locate the user config directory; set XDG_CONFIG_HOME or HOME")
    })
}

/// Where the token a command here would use comes from.
#[derive(Serialize, Clone, Copy, PartialEq, Eq, Debug)]
#[serde(rename_all = "snake_case")]
pub enum TokenSource {
    Flag,
    Env,
    /// The token file `.leep/agent.json` names (`leep env`).
    AgentEnv,
    WorkingCopy,
    Store,
}

impl TokenSource {
    pub fn describe(self) -> &'static str {
        match self {
            TokenSource::Flag => "--token",
            TokenSource::Env => "LEEP_TOKEN",
            TokenSource::AgentEnv => "the agent environment's token file (`leep env`)",
            TokenSource::WorkingCopy => "this working copy's .leep/config.json",
            TokenSource::Store => "the stored login (`leep auth login`)",
        }
    }
}

/// What `run` needs from the command line around it.
pub struct AuthCtx<'a> {
    /// `--server`/`LEEP_SERVER`, else the working copy's server.
    pub server: Option<String>,
    pub flag: Option<&'a str>,
    pub env: Option<&'a str>,
    pub working_copy: Option<&'a str>,
    /// The working copy's server, when run in one.
    pub folder: Option<String>,
    /// The server the command line names: `--server`, else `LEEP_SERVER`.
    pub named: Option<String>,
    pub json: bool,
}

impl AuthCtx<'_> {
    /// What goes to `server` ([`crate::credentials::pick_for`]), kept to
    /// be said at the first request. What belongs to the server named
    /// belongs to the one the command line names, the same for every
    /// server asked: `auth status` asks saved logins nobody named.
    pub fn creds(&self, server: &str) -> crate::credentials::Creds {
        let found = crate::credentials::Found::now(self.flag, self.working_copy);
        let place = match &self.folder {
            Some(f) => crate::credentials::Place::Folder(f),
            None => crate::credentials::Place::Outside,
        };
        let c = crate::credentials::pick_for(
            &found,
            server,
            place,
            self.named.as_deref(),
            stored_token,
            || crate::agent_env::token().map(|(t, _)| t),
        );
        crate::credentials::say(server, &c.held);
        c
    }
}

pub fn run(cmd: &AuthCommand, ctx: &AuthCtx) -> Result<i32> {
    match cmd {
        AuthCommand::Login(a) => login(a, ctx),
        AuthCommand::Agent(a) => agent(a, ctx),
        AuthCommand::Status => status(ctx),
        AuthCommand::Logout => logout(ctx),
        AuthCommand::Token => token(ctx),
    }
}

fn need_server(ctx: &AuthCtx) -> Result<String> {
    ctx.server.clone().ok_or_else(|| {
        CliError::user(
            "no server given; pass --server URL or set LEEP_SERVER \
             (for example https://leep.sidian.dev/<repo>)",
        )
    })
}

/// The server for `logout` and `token`: the one given, else the only
/// stored one.
fn server_or_only(ctx: &AuthCtx, hosts: &Hosts) -> Result<String> {
    if let Some(s) = &ctx.server {
        return Ok(s.clone());
    }
    let mut keys = hosts.hosts.keys();
    match (keys.next(), keys.next()) {
        (Some(k), None) => Ok(k.clone()),
        (None, _) => Err(CliError::user(
            "not logged in to any server; run `leep auth login`",
        )),
        _ => Err(CliError::user(
            "logged in to several servers; pass --server URL to choose one",
        )),
    }
}

fn read_token(with_token: bool) -> Result<String> {
    let stdin = std::io::stdin();
    let line = if with_token || !stdin.is_terminal() {
        let mut s = String::new();
        stdin.lock().read_line(&mut s)?;
        s
    } else {
        rpassword::prompt_password("Paste your Leep token (input is hidden): ")
            .map_err(|e| CliError::user(format!("cannot read the token: {e}")))?
    };
    let t = line.trim().to_string();
    if t.is_empty() {
        return Err(CliError::user("no token given"));
    }
    if t.chars().any(char::is_whitespace) {
        return Err(CliError::user("a token is one word without spaces"));
    }
    Ok(t)
}

#[derive(Serialize)]
struct LoginOut {
    /// The server, without userinfo.
    server: String,
    /// The token store's entry, without userinfo: it names the entry, but
    /// is not the key when the key held a credential.
    stored_for: String,
    name: Option<String>,
    role: Option<String>,
    kind: Option<String>,
}

/// Browser login when the server offers it and nothing asked for a token;
/// otherwise read a token (stdin or a hidden prompt).
fn obtain_token(a: &LoginArgs, server: &str, json: bool) -> Result<String> {
    let shown = leep_core::redact::url(server);
    if !a.with_token && !a.paste {
        match super::auth_device::auth_config(server)? {
            Some(cfg) if cfg.github.is_some() => {
                let gh = cfg.github.expect("checked");
                // On stderr either way, so `--json` keeps stdout to the result.
                let _ = json;
                // GitHub's code and address among them: shown escaped.
                let mut say = |l: &str| eprintln!("{}", crate::fmt::one_line(l));
                say(&format!("Logging in to {shown} with GitHub."));
                let gh_token = super::auth_device::github_device_flow(
                    &super::auth_device::github_url(),
                    &gh.client_id,
                    !a.no_browser,
                    &mut say,
                )?;
                return Ok(super::auth_device::exchange(server, &gh_token)?.token);
            }
            _ => {
                if !std::io::stdin().is_terminal() {
                    return Err(CliError::user(format!(
                        "{shown} does not offer browser login; pipe a token to `leep auth login --with-token`"
                    )));
                }
                eprintln!("{shown} does not offer browser login; paste a token instead.");
            }
        }
    }
    read_token(a.with_token)
}

fn agent(a: &AgentArgs, ctx: &AuthCtx) -> Result<i32> {
    let server = need_server(ctx)?;
    let shown = leep_core::redact::url(&server);
    let parent = ctx.creds(&server).token.ok_or_else(|| {
        CliError::new(
            crate::error::ErrorKind::Auth,
            format!("no token for {shown}, so there is nothing to derive an agent token from"),
        )
        .with_hint({
            let (server, again) = crate::client::hint_server(&server);
            format!("log in first: leep auth login --server {server}{again}")
        })
    })?;
    let issued = super::auth_device::delegate(
        &server,
        &parent,
        &leep_core::api::AgentTokenRequest {
            name: a.name.clone(),
            ttl_secs: a.ttl,
            role: a.role.clone(),
            review: a.review,
            // Scopes and checks: `leep agent spawn` asks for them.
            ..Default::default()
        },
    )?;
    if ctx.json {
        print_json(&issued)?;
    } else {
        outln!("{}", crate::fmt::one_line(&issued.token));
        eprintln!(
            "Issued {} ({}, {}) until {}. Give it to the agent as LEEP_TOKEN, or keep it \
             for one working copy with `leep auth agent NAME | leep env set --token-stdin`.",
            crate::fmt::one_line(&issued.name),
            crate::fmt::one_line(&issued.role),
            crate::fmt::one_line(&issued.kind),
            crate::fmt::one_line(&issued.expires)
        );
    }
    Ok(0)
}

fn login(a: &LoginArgs, ctx: &AuthCtx) -> Result<i32> {
    let server = need_server(ctx)?;
    let shown = leep_core::redact::url(&server);
    if in_clear(&server) {
        eprintln!(
            "warning: {shown} is not https, so anyone on the way to it can read the token \
             this login sends"
        );
    }
    let tok = obtain_token(a, &server, ctx.json)?;
    let extra = ctx.creds(&server).extra;
    let who = Client::with_credentials(&server, Some(&tok), extra.as_deref())
        .whoami()
        .map_err(|e| {
            crate::credentials::name_held(CliError::user(format!(
                "{shown} did not accept the token, so nothing was stored: {e}"
            )))
        })?;
    if who.name.is_none() {
        return Err(CliError::user(format!(
            "{shown} does not check tokens (authentication is off); nothing to store"
        )));
    }
    let key = if a.exact {
        normalize(&server)
    } else {
        origin(&server)
    };
    let path = store_path()?;
    let mut hosts = Hosts::load(&path)?;
    hosts.hosts.insert(
        key.clone(),
        HostEntry {
            token: tok,
            name: who.name.clone(),
            checked_with: Some(normalize(&server)),
        },
    );
    hosts.save(&path)?;
    if ctx.json {
        // JSON goes to CI logs too, so both addresses lose their userinfo.
        // They are for reading, not a key: a server whose address carries
        // the credential needs it given again to be reached.
        print_json(&LoginOut {
            server: leep_core::redact::without_credentials(&server),
            stored_for: leep_core::redact::without_credentials(&key),
            name: who.name,
            role: who.role,
            kind: who.kind,
        })?;
    } else {
        eprintln!(
            "Logged in to {} as {} ({}{}).",
            leep_core::redact::url(&key),
            crate::fmt::one_line(who.name.as_deref().unwrap_or("?")),
            crate::fmt::one_line(who.role.as_deref().unwrap_or("?")),
            who.kind
                .as_deref()
                .map(|k| format!(", {}", crate::fmt::one_line(k)))
                .unwrap_or_default()
        );
        eprintln!("Token stored in {}", path.display());
        if ctx.env.is_some_and(|t| !t.trim().is_empty()) {
            eprintln!(
                "note: LEEP_TOKEN is set and wins over the stored login; unset it to use this one"
            );
        }
    }
    Ok(0)
}

#[derive(Serialize)]
struct HostStatus {
    server: String,
    name: Option<String>,
    role: Option<String>,
    kind: Option<String>,
    /// `ok`, or the server's answer when the token is refused or the
    /// server cannot be reached.
    state: String,
}

#[derive(Serialize)]
struct StatusOut {
    store: String,
    hosts: Vec<HostStatus>,
    /// For the server of this directory, if one is known.
    #[serde(skip_serializing_if = "Option::is_none")]
    server: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    token_source: Option<TokenSource>,
}

/// Whose `LEEP_EXTRA_HEADERS` are, for the state of a login they were
/// not sent to: the owner is fixed once per command, by `LEEP_SERVER`,
/// the folder or `--server`, or there is none.
fn headers_owner(owner: Option<&crate::credentials::Owner>) -> String {
    match owner {
        Some(o) => format!(
            "they are for {} ({})",
            crate::server_match::shown(&o.server),
            o.why
        ),
        None => {
            "they are for no server named here (set LEEP_SERVER to the server they are for)".into()
        }
    }
}

fn status(ctx: &AuthCtx) -> Result<i32> {
    let path = store_path()?;
    let hosts = Hosts::load(&path)?;
    let mut out = Vec::new();
    // Every server's credentials first, so the one line about what is held
    // back, said at the first request, names them all.
    let asked: Vec<(&String, &HostEntry, &str, crate::credentials::Creds)> = hosts
        .hosts
        .iter()
        .map(|(k, e)| {
            let url = e.checked_with.as_deref().unwrap_or(k);
            (k, e, url, ctx.creds(url))
        })
        .collect();
    for (k, e, url, creds) in asked {
        let extra = creds.extra;
        let headers_held = creds
            .held
            .iter()
            .find(|(kind, _)| *kind == crate::credentials::Kind::ExtraHeaders)
            .map(|(_, owner)| headers_owner(owner.as_ref()));
        let s = match Client::with_credentials(url, Some(&e.token), extra.as_deref()).whoami() {
            Ok(w) => HostStatus {
                server: leep_core::redact::without_credentials(k),
                name: w.name,
                role: w.role,
                kind: w.kind,
                state: "ok".into(),
            },
            Err(err) => HostStatus {
                server: leep_core::redact::without_credentials(k),
                name: e.name.clone(),
                role: None,
                kind: None,
                state: {
                    let mut state = leep_core::redact::text(&err.to_string());
                    if let Some(whose) = &headers_held {
                        state.push_str("; LEEP_EXTRA_HEADERS was not sent here: ");
                        state.push_str(whose);
                    }
                    state
                },
            },
        };
        out.push(s);
    }
    let token_source = ctx.server.as_ref().and_then(|s| ctx.creds(s).source);
    // Like `gh auth status`: exit 1 when nothing is logged in, or the server
    // asked about has no token, so scripts can test it.
    let mut failed = out.is_empty() || (ctx.server.is_some() && token_source.is_none());
    if ctx.json {
        failed |= out.iter().any(|h| h.state != "ok");
        print_json(&StatusOut {
            store: path.display().to_string(),
            hosts: out,
            server: ctx
                .server
                .as_deref()
                .map(leep_core::redact::without_credentials),
            token_source,
        })?;
    } else {
        if out.is_empty() {
            eprintln!("Not logged in to any server. Run `leep auth login --server URL`.");
        }
        for h in &out {
            failed |= h.state != "ok";
            outln!("{}", host_line(h));
        }
        if let Some(s) = ctx.server.as_deref().map(leep_core::redact::url) {
            match token_source {
                Some(src) => eprintln!("Commands for {s} use the token from {}.", src.describe()),
                None => eprintln!("Commands for {s} have no token."),
            }
        }
    }
    Ok(if failed { 1 } else { 0 })
}

/// The `auth status` line for one stored login. The name, role, kind and
/// state are the server's words: shown, not obeyed.
fn host_line(h: &HostStatus) -> String {
    let one_line = crate::fmt::one_line;
    let server = one_line(&leep_core::redact::url(&h.server));
    let name = one_line(h.name.as_deref().unwrap_or("?"));
    if h.state == "ok" {
        format!(
            "{server}: logged in as {name} ({}{})",
            one_line(h.role.as_deref().unwrap_or("?")),
            h.kind
                .as_deref()
                .map(|k| format!(", {}", one_line(k)))
                .unwrap_or_default()
        )
    } else {
        format!(
            "{server}: stored token for {name} does not work: {}",
            one_line(&h.state)
        )
    }
}

fn logout(ctx: &AuthCtx) -> Result<i32> {
    let path = store_path()?;
    let mut hosts = Hosts::load(&path)?;
    let server = server_or_only(ctx, &hosts)?;
    let shown = leep_core::redact::url(&server);
    let Some(key) = hosts.key_for(&server).map(str::to_string) else {
        return Err(CliError::user(format!("not logged in to {shown}")));
    };
    hosts.hosts.remove(&key);
    hosts.save(&path)?;
    if ctx.json {
        print_json(&serde_json::json!({
            "logged_out": leep_core::redact::without_credentials(&key)
        }))?;
    } else {
        eprintln!(
            "Logged out of {}. The token itself still works until the operator revokes it.",
            leep_core::redact::url(&key)
        );
    }
    Ok(0)
}

fn token(ctx: &AuthCtx) -> Result<i32> {
    let path = store_path()?;
    let hosts = Hosts::load(&path)?;
    let server = server_or_only(ctx, &hosts)?;
    let shown = leep_core::redact::url(&server);
    match hosts.token_for(&server) {
        Some(t) => {
            outln!("{t}");
            Ok(0)
        }
        None => Err(CliError::user(format!(
            "not logged in to {shown}; run `leep auth login`"
        ))),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_stored_logins_server_text_is_shown_plainly() {
        use crate::fmt::hostile::{assert_plain, TEXT};
        let mut h = HostStatus {
            server: "https://leep.test/r".into(),
            name: Some(TEXT.into()),
            role: Some(TEXT.into()),
            kind: Some(TEXT.into()),
            state: "ok".into(),
        };
        assert_plain(&[host_line(&h)], 1);
        h.state = TEXT.into();
        assert_plain(&[host_line(&h)], 1);
        assert!(host_line(&h).starts_with("https://leep.test/r: stored token for x\\u{1b}"));
    }

    fn store(keys: &[&str]) -> Hosts {
        let mut h = Hosts::default();
        for k in keys {
            h.hosts.insert(
                k.to_string(),
                HostEntry {
                    token: format!("t-{k}"),
                    name: None,
                    checked_with: None,
                },
            );
        }
        h
    }

    #[test]
    fn origin_and_normalize() {
        assert_eq!(
            origin("https://leep.sidian.dev/sidian-leep/"),
            "https://leep.sidian.dev"
        );
        assert_eq!(origin("http://127.0.0.1:8080"), "http://127.0.0.1:8080");
        assert_eq!(normalize(" https://h/r/ "), "https://h/r");
    }

    #[test]
    fn only_http_to_another_machine_is_in_clear() {
        for (server, clear) in [
            ("http://leep.internal:7070", true),
            ("HTTP://10.0.0.4/repo", true),
            ("http://localhost.example.com", true),
            ("https://leep.internal", false),
            ("http://127.0.0.1:8080", false),
            ("http://localhost:8080/repo", false),
            ("http://[::1]:8080", false),
            ("not a url", false),
        ] {
            assert_eq!(in_clear(server), clear, "{server}");
        }
    }

    #[test]
    fn the_longest_prefix_at_a_path_boundary_wins() {
        let h = store(&["https://h", "https://h/a"]);
        assert_eq!(h.key_for("https://h/a"), Some("https://h/a"));
        assert_eq!(h.key_for("https://h/a/"), Some("https://h/a"));
        assert_eq!(h.key_for("https://h/ab"), Some("https://h"));
        assert_eq!(h.key_for("https://h/b"), Some("https://h"));
        assert_eq!(h.key_for("https://h"), Some("https://h"));
        // Another host that merely starts with the same text is not served.
        assert_eq!(h.key_for("https://hx/a"), None);
        assert_eq!(h.token_for("https://h/a/v1"), Some("t-https://h/a"));
    }

    #[test]
    fn the_store_is_private_and_round_trips() {
        let dir = tempfile::tempdir().unwrap();
        let p = dir.path().join("leep").join("hosts.json");
        assert!(Hosts::load(&p).unwrap().hosts.is_empty());
        store(&["https://h"]).save(&p).unwrap();
        assert_eq!(
            Hosts::load(&p).unwrap().token_for("https://h/r"),
            Some("t-https://h")
        );
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            assert_eq!(
                fs::metadata(&p).unwrap().permissions().mode() & 0o777,
                0o600
            );
            fs::set_permissions(&p, fs::Permissions::from_mode(0o644)).unwrap();
            assert!(Hosts::load(&p).is_err());
        }
    }
}
