//! `leep whoami` and `leep agent spawn|list|revoke`: who this token is, and
//! the child identities it hands to the agents it starts (ADR 0112).
//!
//! A child is named `<parent>/<name>`, holds grants no wider than its
//! parent's, and its token is shown once: the server keeps only a digest.
//! The wire types are read leniently (every field defaults), so a server
//! that sends fewer fields, or more, still works.

use std::io::Write as _;
use std::path::{Path, PathBuf};

use clap::{Args, Subcommand};
use leep_core::api::{AgentInfo, SpawnAgentResponse};
use leep_core::outln;
use serde::{Deserialize, Serialize};

use super::{print_json, Remote};
use crate::error::{CliError, ErrorKind, Result};
use crate::fmt::{one_line, utc_time};

/// What `GET /v1/whoami` says, with the delegated-identity fields.
#[derive(Clone, Debug, Default, Serialize, Deserialize, PartialEq, Eq)]
#[serde(default)]
pub struct Identity {
    /// Null when the server runs without authentication.
    pub name: Option<String>,
    pub role: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub author: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub kind: Option<String>,
    /// Checks it may post (ADR 0091).
    pub checks: Vec<String>,
    /// Root first, the caller last; empty from servers before ADR 0112.
    pub lineage: Vec<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub grants: Option<Grants>,
    /// Unix seconds; none for an identity that does not expire.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub expires: Option<i64>,
}

/// What an identity may do beyond its role. A `None` flag is one the
/// server did not say.
#[derive(Clone, Debug, Default, Serialize, Deserialize, PartialEq, Eq)]
#[serde(default)]
pub struct Grants {
    #[serde(skip_serializing_if = "Option::is_none")]
    pub role: Option<String>,
    /// Ref patterns it may move; empty means every ref.
    pub refs: Vec<String>,
    /// Paths it may change; empty means every path.
    pub paths: Vec<String>,
    pub checks: Vec<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub review: Option<bool>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub spawn: Option<bool>,
}

/// `POST /v1/agents`.
#[derive(Clone, Debug, Default, Serialize, Deserialize, PartialEq, Eq)]
pub struct SpawnRequest {
    pub name: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub ttl: Option<u64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub role: Option<String>,
    pub refs: Vec<String>,
    pub paths: Vec<String>,
    pub checks: Vec<String>,
    pub review: bool,
    pub spawn: bool,
}

/// One child identity, as `GET /v1/agents` listed it before ADR 0119.
#[derive(Clone, Debug, Default, Serialize, Deserialize, PartialEq, Eq)]
#[serde(default)]
pub struct AgentEntry {
    /// The full name, `<parent>/<name>`.
    pub name: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub parent: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub role: Option<String>,
    pub refs: Vec<String>,
    pub paths: Vec<String>,
    pub checks: Vec<String>,
    pub review: bool,
    pub spawn: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub created: Option<i64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub expires: Option<i64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub revoked: Option<i64>,
}

#[derive(Clone, Debug, Default, Serialize, Deserialize, PartialEq, Eq)]
#[serde(default)]
pub struct AgentsResponse {
    pub agents: Vec<AgentEntry>,
}

#[derive(Clone, Debug, Default, Serialize, Deserialize, PartialEq, Eq)]
#[serde(default)]
pub struct Revoked {
    /// Every identity the revoke ended: the one named and its descendants.
    pub revoked: Vec<String>,
}

#[derive(Subcommand, Debug)]
pub enum AgentCmd {
    /// Make a child identity `<you>/NAME` and print its token, once.
    Spawn(SpawnArgs),
    /// List the identities you made, and theirs.
    List(ListArgs),
    /// Revoke an identity you made, and every identity it made.
    Revoke(RevokeArgs),
}

#[derive(Args, Debug)]
pub struct SpawnArgs {
    /// The child's name under yours: letters, digits, `-`, `_` and `.`.
    pub name: String,
    /// How long it lives: seconds, or a number with s, m, h or d
    /// (default and limit: your own expiry, as the server sets it).
    #[arg(long, value_parser = parse_ttl, value_name = "DURATION")]
    pub ttl: Option<u64>,
    /// `read` or `write` (default: yours). Never more than yours.
    #[arg(long, value_parser = ["read", "write"])]
    pub role: Option<String>,
    /// A ref pattern it may move (`review/x`, `review/x/*`); repeat for
    /// more. Default: what you may.
    #[arg(long = "ref", value_name = "PATTERN")]
    pub refs: Vec<String>,
    /// A path it may change; repeat for more. Default: what you may.
    #[arg(long = "path", value_name = "PATH")]
    pub paths: Vec<String>,
    /// A check it may post results for; repeat for more. Default: none.
    #[arg(long = "check", value_name = "NAME")]
    pub checks: Vec<String>,
    /// Let it approve and reject changesets.
    #[arg(long)]
    pub review: bool,
    /// Let it make child identities of its own.
    #[arg(long)]
    pub spawn: bool,
    /// Write the token to this new file (mode 0600) instead of printing
    /// it. The file must not exist.
    #[arg(long, value_name = "FILE")]
    pub token_file: Option<PathBuf>,
}

#[derive(Args, Debug)]
pub struct ListArgs {
    /// Revoked and expired identities too.
    #[arg(long)]
    pub all: bool,
}

#[derive(Args, Debug)]
pub struct RevokeArgs {
    /// The identity: its full name (`you/worker`) or its name under yours
    /// (`worker`).
    pub name: String,
}

/// A TTL: seconds, or a number with `s`, `m`, `h` or `d`.
pub fn parse_ttl(s: &str) -> std::result::Result<u64, String> {
    if let Some(days) = s.strip_suffix('d') {
        return crate::cli::parse_secs(days)
            .ok()
            .filter(|_| !days.is_empty() && !days.ends_with(['s', 'm', 'h']))
            .and_then(|d| d.checked_mul(86_400))
            .ok_or_else(|| {
                format!("{s:?} is no duration: give seconds, or a number with s, m, h or d")
            });
    }
    match crate::cli::parse_secs(s) {
        Ok(0) => Err("a TTL must be longer than 0".into()),
        other => other,
    }
}

/// A server without ADR 0112 has no `/v1/agents`: listing or making
/// one there is a 404 that can mean nothing else.
fn unsupported(e: CliError) -> CliError {
    // ADR 0119: the server has /v1/agents but no key to sign children with.
    if e.server_code() == Some(leep_core::api::error_code::LOGIN_UNAVAILABLE) {
        return e.with_hint(
            "spawn through a server that holds the operator's signing key; the token it gives \
             works on every server",
        );
    }
    if e.kind() == ErrorKind::NotFound {
        return CliError::user(
            "this server cannot make agent identities: it is older than ADR 0112 \
             (no /v1/agents)",
        )
        .with_hint("ask the operator for a token from the tokens file (`leep-server gen-token`)");
    }
    e
}

/// What `leep whoami` knows without asking the server: where the server
/// and token come from, the working copy, and the agent environment.
#[derive(Clone, Debug, Default, Serialize)]
pub struct Local {
    /// The server with any userinfo removed (`redact::without_credentials`):
    /// for reading, not a credential to copy.
    pub server: Option<String>,
    /// The server as text shows it, a credential masked (`redact::url`).
    #[serde(skip)]
    pub server_shown: Option<String>,
    /// `--server`, `LEEP_SERVER` or the working copy's config.
    pub server_source: Option<String>,
    /// Where the token comes from; none when no token is sent.
    pub token_source: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub token_file: Option<String>,
    pub working_copy: Option<String>,
    /// The server this working copy recorded, without credentials.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub recorded_server: Option<String>,
    /// `LEEP_SERVER` is not the working copy's server and `--server` was
    /// not given (ADR 0136): commands that write here refuse.
    pub server_mismatch: bool,
    pub target_ref: Option<String>,
    pub base: Option<String>,
    pub session: Option<super::env::InForce>,
    pub model: Option<super::env::InForce>,
}

#[derive(Serialize)]
struct WhoamiOut<'a> {
    #[serde(flatten)]
    identity: &'a Identity,
    local: &'a Local,
}

pub fn whoami(r: &Remote, local: &Local) -> Result<i32> {
    let me = match r.client.identity() {
        Ok(me) => me,
        Err(e) => {
            // What is known here is what the next step needs: which server
            // was asked and with which token.
            if !r.json {
                for line in local_lines(local) {
                    eprintln!("{}", line.trim_start());
                }
            }
            return Err(e);
        }
    };
    if r.json {
        print_json(&WhoamiOut {
            identity: &me,
            local,
        })?;
        return Ok(0);
    }
    for line in whoami_lines(&me, local, now_secs()) {
        outln!("{line}");
    }
    Ok(0)
}

/// The local half of `leep whoami`, one fact per line.
pub fn local_lines(l: &Local) -> Vec<String> {
    local_lines_raw(l).iter().map(|l| one_line(l)).collect()
}

fn local_lines_raw(l: &Local) -> Vec<String> {
    let mut out = Vec::new();
    // Redacted even where no caller filled `server_shown`.
    let shown = l
        .server_shown
        .clone()
        .or_else(|| l.server.as_deref().map(leep_core::redact::url));
    if let Some(s) = shown {
        out.push(match &l.server_source {
            Some(src) => format!("    server: {s} (from {src})"),
            None => format!("    server: {s}"),
        });
    }
    out.push(match (&l.token_source, &l.token_file) {
        (Some(src), Some(f)) => format!("    token: from {src}, {f}"),
        (Some(src), None) => format!("    token: from {src}"),
        _ => "    token: none (run `leep auth login`)".into(),
    });
    if let (true, Some(r)) = (l.server_mismatch, &l.recorded_server) {
        out.push(format!(
            "    mismatch: this working copy's server is {}; commands that write here \
             refuse until LEEP_SERVER matches it or --server is given",
            leep_core::redact::url(r)
        ));
    }
    if let Some(w) = &l.working_copy {
        let mut line = format!("    working copy: {w}");
        if let Some(r) = &l.target_ref {
            line.push_str(&format!(", ref {r}"));
        }
        if let Some(b) = &l.base {
            line.push_str(&format!(", base {b}"));
        }
        out.push(line);
    }
    if let Some(s) = &l.session {
        out.push(format!("    session key: {} (from {})", s.value, s.source));
    }
    if let Some(m) = &l.model {
        out.push(format!("    model: {} (from {})", m.value, m.source));
    }
    out
}

/// What `leep whoami` prints: the name alone on the first line, so
/// `leep whoami | head -1` is the principal, then one fact per line.
pub fn whoami_lines(me: &Identity, local: &Local, now: i64) -> Vec<String> {
    whoami_lines_raw(me, local, now)
        .iter()
        .map(|l| one_line(l))
        .collect()
}

fn whoami_lines_raw(me: &Identity, local: &Local, now: i64) -> Vec<String> {
    let Some(name) = &me.name else {
        let mut out = vec![
            "anonymous".into(),
            "    the server runs without authentication: everyone is anonymous".into(),
        ];
        out.extend(local_lines(local));
        return out;
    };
    let mut out = vec![name.clone()];
    if let Some(k) = &me.kind {
        out.push(format!("    kind: {k}"));
    }
    let role = me
        .grants
        .as_ref()
        .and_then(|g| g.role.clone())
        .or_else(|| me.role.clone());
    if let Some(role) = role {
        out.push(format!("    role: {role}"));
    }
    if me.lineage.len() > 1 {
        out.push(format!("    lineage: {}", me.lineage.join(" > ")));
    } else if !me.lineage.is_empty() {
        out.push("    lineage: (a root identity from the tokens file)".into());
    }
    match &me.grants {
        Some(g) => out.extend(grant_lines(g, "    ")),
        None if !me.checks.is_empty() => out.push(format!("    checks: {}", me.checks.join(" "))),
        None => {}
    }
    out.push(match me.expires {
        Some(t) => format!("    expires: {}", until(now, t)),
        None => "    expires: never".into(),
    });
    if let Some(a) = &me.author {
        out.push(format!("    author: {a:?}"));
    }
    out.extend(local_lines(local));
    out
}

fn grant_lines(g: &Grants, indent: &str) -> Vec<String> {
    let list = |v: &[String]| {
        if v.is_empty() {
            "any".to_string()
        } else {
            v.iter()
                .map(|p| format!("{p:?}"))
                .collect::<Vec<_>>()
                .join(" ")
        }
    };
    let flag = |f: Option<bool>| match f {
        Some(true) => "yes",
        Some(false) => "no",
        None => "unknown",
    };
    vec![
        format!("{indent}refs: {}", list(&g.refs)),
        format!("{indent}paths: {}", list(&g.paths)),
        format!(
            "{indent}checks: {}",
            if g.checks.is_empty() {
                "none".to_string()
            } else {
                g.checks.join(" ")
            }
        ),
        format!(
            "{indent}may review: {}, may spawn: {}",
            flag(g.review),
            flag(g.spawn)
        ),
    ]
}

/// `2026-12-12 17:00:00 UTC (in 59m)`, or `(expired 3m ago)`.
fn until(now: i64, t: i64) -> String {
    let d = t - now;
    let rel = if d <= 0 {
        format!("expired {}", super::session::ago(now, t))
    } else {
        format!("in {}", span(d))
    };
    format!("{} UTC ({rel})", utc_time(t))
}

/// `45s`, `59m`, `2h 14m`, `3d 4h`.
fn span(s: i64) -> String {
    match s {
        ..60 => format!("{s}s"),
        60..3_600 => format!("{}m", s / 60),
        3_600..86_400 => format!("{}h {}m", s / 3_600, s % 3_600 / 60),
        _ => format!("{}d {}h", s / 86_400, s % 86_400 / 3_600),
    }
}

fn now_secs() -> i64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |d| d.as_secs() as i64)
}

pub fn run(r: &Remote, cmd: &AgentCmd) -> Result<i32> {
    match cmd {
        AgentCmd::Spawn(a) => spawn(r, a),
        AgentCmd::List(a) => list(r, a),
        AgentCmd::Revoke(a) => revoke(r, a),
    }
}

fn valid_name(name: &str) -> Result<()> {
    let ok = !name.is_empty()
        && name.len() <= 64
        && !name.starts_with(['.', '-'])
        && name
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_' | b'.'));
    if ok {
        Ok(())
    } else {
        Err(CliError::user(format!(
            "{name:?} is no agent name: use 1 to 64 letters, digits, `-`, `_` or `.`, \
             not starting with `.` or `-` (the server puts it under your name)"
        )))
    }
}

fn spawn(r: &Remote, a: &SpawnArgs) -> Result<i32> {
    valid_name(&a.name)?;
    // Refuse a token file that exists before asking the server, so no
    // token is made only to be lost.
    if let Some(p) = &a.token_file {
        if p.exists() {
            return Err(CliError::user(format!(
                "{} exists: the token goes only to a new file",
                p.display()
            )));
        }
    }
    let req = SpawnRequest {
        name: a.name.clone(),
        ttl: a.ttl,
        role: a.role.clone(),
        refs: a.refs.clone(),
        paths: a.paths.clone(),
        checks: a.checks.clone(),
        review: a.review,
        spawn: a.spawn,
    };
    let mut got = r.client.spawn_agent(&req).map_err(unsupported)?;
    if got.token.is_empty() {
        return Err(CliError::new(
            ErrorKind::Server,
            "the server made the identity but sent no token",
        )
        .with_hint("spawn it again"));
    }
    if let Some(p) = &a.token_file {
        if let Err(e) = write_token(p, &got.token) {
            // The token is shown nowhere else: say what to do, not the token.
            return Err(CliError::user(format!(
                "made {} but could not write its token to {}: {e}",
                one_line(&got.agent.name),
                p.display()
            ))
            .with_hint(format!(
                "the token is lost, and ends by itself at {} UTC: spawn it again",
                utc_time(got.agent.expires)
            )));
        }
        got.token.clear();
    }
    if r.json {
        // The token is in the JSON unless it went to a file.
        let mut v = serde_json::to_value(&got)?;
        if let (Some(p), Some(o)) = (&a.token_file, v.as_object_mut()) {
            o.remove("token");
            o.insert("token_file".into(), p.display().to_string().into());
        }
        print_json(&v)?;
        return Ok(0);
    }
    for line in spawned_lines(&got, a.token_file.as_deref(), now_secs()) {
        outln!("{line}");
    }
    Ok(0)
}

/// Write `token` to a new file only its owner may read.
fn write_token(path: &Path, token: &str) -> std::io::Result<()> {
    let mut opts = std::fs::OpenOptions::new();
    opts.write(true).create_new(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt as _;
        opts.mode(0o600);
    }
    let mut f = opts.open(path)?;
    f.write_all(token.as_bytes())?;
    f.write_all(b"\n")?;
    f.sync_all()
}

/// What `leep agent spawn` prints. The token, when not written to a file,
/// is on a line of its own, `token: ...`, shown this once.
pub fn spawned_lines(got: &SpawnAgentResponse, token_file: Option<&Path>, now: i64) -> Vec<String> {
    spawned_lines_raw(got, token_file, now)
        .iter()
        .map(|l| one_line(l))
        .collect()
}

fn spawned_lines_raw(got: &SpawnAgentResponse, token_file: Option<&Path>, now: i64) -> Vec<String> {
    let mut out = vec![format!("spawned {}", got.agent.name)];
    out.extend(spawned_detail(&got.agent, now));
    match token_file {
        Some(p) => out.push(format!(
            "token written to {} (mode 0600); it is not shown again",
            p.display()
        )),
        None => {
            out.push(format!("token: {}", got.token));
            out.push("Shown once: no server keeps it. Give it to the worker as LEEP_TOKEN.".into());
        }
    }
    out.push(
        "It ends at its expiry; only the server's operator can end it sooner (`signed.revoked` \
         in the tokens file)."
            .into(),
    );
    out
}

fn spawned_detail(a: &AgentInfo, now: i64) -> Vec<String> {
    let g = &a.grants;
    let mut out = vec![format!("    role: {}", g.role)];
    out.extend(grant_lines(
        &Grants {
            role: None,
            refs: g.refs.clone(),
            paths: g.paths.clone(),
            checks: g.checks.clone(),
            review: Some(g.review),
            spawn: Some(g.spawn),
        },
        "    ",
    ));
    out.push(format!("    expires: {}", until(now, a.expires)));
    out
}

fn agent_detail(a: &AgentEntry, now: i64) -> Vec<String> {
    let g = Grants {
        role: None,
        refs: a.refs.clone(),
        paths: a.paths.clone(),
        checks: a.checks.clone(),
        review: Some(a.review),
        spawn: Some(a.spawn),
    };
    let mut out = Vec::new();
    if let Some(role) = &a.role {
        out.push(format!("    role: {role}"));
    }
    out.extend(grant_lines(&g, "    "));
    out.push(match a.expires {
        Some(t) => format!("    expires: {}", until(now, t)),
        None => "    expires: no expiry of its own".into(),
    });
    out
}

fn list(r: &Remote, a: &ListArgs) -> Result<i32> {
    let mut resp = r.client.agents().map_err(unsupported)?;
    let now = now_secs();
    if !a.all {
        resp.agents.retain(|x| !gone(x, now));
    }
    if r.json {
        print_json(&resp)?;
        return Ok(0);
    }
    if resp.agents.is_empty() {
        outln!(
            "{}",
            if a.all {
                "you have made no agent identities"
            } else {
                "you have no live agent identities (`--all` shows revoked and expired ones)"
            }
        );
        return Ok(0);
    }
    for x in &resp.agents {
        for line in list_lines(x, now) {
            outln!("{line}");
        }
    }
    Ok(0)
}

/// Revoked, or past its expiry.
fn gone(a: &AgentEntry, now: i64) -> bool {
    a.revoked.is_some() || a.expires.is_some_and(|t| t <= now)
}

pub fn list_lines(a: &AgentEntry, now: i64) -> Vec<String> {
    list_lines_raw(a, now).iter().map(|l| one_line(l)).collect()
}

fn list_lines_raw(a: &AgentEntry, now: i64) -> Vec<String> {
    let state = if let Some(t) = a.revoked {
        format!("revoked {}", super::session::ago(now, t))
    } else if a.expires.is_some_and(|t| t <= now) {
        "expired".to_string()
    } else {
        "live".to_string()
    };
    let mut head = format!("{} [{state}]", a.name);
    if let Some(c) = a.created {
        head.push_str(&format!(" made {}", super::session::ago(now, c)));
    }
    let mut out = vec![head];
    out.extend(agent_detail(a, now));
    out
}

fn revoke(r: &Remote, a: &RevokeArgs) -> Result<i32> {
    let name = a.name.trim_matches('/');
    if name.is_empty() {
        return Err(CliError::user("name the identity to revoke"));
    }
    // A bare name is under the caller's own.
    let full = if name.contains('/') {
        name.to_string()
    } else {
        match r.client.identity()?.name {
            Some(me) => format!("{me}/{name}"),
            None => name.to_string(),
        }
    };
    let resp = r.client.revoke_agent(&full).map_err(|e| {
        if e.kind() == ErrorKind::NotFound {
            e.with_hint(format!(
                "no identity {full:?} of yours (`leep agent list --all` lists them), or the \
                 server is older than ADR 0112"
            ))
        } else {
            e
        }
    })?;
    if r.json {
        print_json(&resp)?;
        return Ok(0);
    }
    if resp.revoked.is_empty() {
        outln!("revoked {}", one_line(&full));
    } else {
        outln!("revoked {}", one_line(&resp.revoked.join(", ")));
    }
    outln!("Their tokens stop working on their next request.");
    Ok(0)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn ttls_take_days_too() {
        assert_eq!(parse_ttl("90"), Ok(90));
        assert_eq!(parse_ttl("2h"), Ok(7_200));
        assert_eq!(parse_ttl("3d"), Ok(259_200));
        for bad in ["", "0", "d", "1hd", "-1d", "1.5d", "x"] {
            assert!(parse_ttl(bad).is_err(), "{bad}");
        }
    }

    #[test]
    fn names_are_one_segment() {
        for ok in ["w1", "worker-7", "a.b_c"] {
            assert!(valid_name(ok).is_ok(), "{ok}");
        }
        for bad in ["", "a/b", ".x", "-x", "a b", "a\nb", &"x".repeat(65)] {
            assert!(valid_name(bad).is_err(), "{bad:?}");
        }
    }

    #[test]
    fn whoami_reads_old_and_new_servers() {
        let old: Identity =
            serde_json::from_str(r#"{"name":"ci","role":"write","kind":"agent"}"#).unwrap();
        assert_eq!(old.lineage, Vec::<String>::new());
        let local = Local {
            server: Some("https://h/r".into()),
            server_source: Some("LEEP_SERVER".into()),
            token_source: Some("LEEP_TOKEN".into()),
            working_copy: Some("/w".into()),
            target_ref: Some("main".into()),
            session: Some(crate::commands::env::InForce {
                value: "k1".into(),
                source: "LEEP_AGENT_SESSION".into(),
            }),
            ..Local::default()
        };
        assert_eq!(
            whoami_lines(&old, &local, 0),
            [
                "ci",
                "    kind: agent",
                "    role: write",
                "    expires: never",
                "    server: https://h/r (from LEEP_SERVER)",
                "    token: from LEEP_TOKEN",
                "    working copy: /w, ref main",
                "    session key: k1 (from LEEP_AGENT_SESSION)",
            ]
        );
        assert_eq!(
            local_lines(&Local::default()),
            ["    token: none (run `leep auth login`)"]
        );
        let new: Identity = serde_json::from_str(
            r#"{"name":"orch/w1","role":"write","kind":"agent","lineage":["orch","orch/w1"],
                "grants":{"refs":["review/x/*"],"paths":[],"checks":["fmt"],"review":false,
                "spawn":true},"expires":3660,"future":1}"#,
        )
        .unwrap();
        assert_eq!(
            whoami_lines(&new, &Local::default(), 60)[..9],
            [
                "orch/w1",
                "    kind: agent",
                "    role: write",
                "    lineage: orch > orch/w1",
                "    refs: \"review/x/*\"",
                "    paths: any",
                "    checks: fmt",
                "    may review: no, may spawn: yes",
                "    expires: 1970-01-01 01:01:00 UTC (in 1h 0m)",
            ]
        );
        let anon: Identity = serde_json::from_str(r#"{"name":null,"role":null}"#).unwrap();
        assert_eq!(whoami_lines(&anon, &Local::default(), 0)[0], "anonymous");
    }

    /// Every server field of an identity, a spawned agent and a listed one
    /// is shown plainly.
    #[test]
    fn an_agents_server_text_is_shown_plainly() {
        use crate::fmt::hostile::{assert_plain, json};
        let h = json();
        let me: Identity = serde_json::from_str(&format!(
            r#"{{"name":{h},"role":{h},"kind":{h},"lineage":[{h},{h}],
                "grants":{{"refs":[{h}],"paths":[{h}],"checks":[{h}],"review":false,
                "spawn":true}},"expires":3660}}"#
        ))
        .unwrap();
        assert_plain(&whoami_lines(&me, &Local::default(), 60), 5);
        let agent = format!(
            r#"{{"name":{h},"parent":{h},"state":{h},"created":0,"expires":120,
                "grants":{{"role":{h},"refs":[{h}],"paths":[{h}],"checks":[{h}],
                "review":true,"spawn":false}}}}"#
        );
        let got: SpawnAgentResponse = serde_json::from_str(&format!(
            r#"{{"agent":{agent},"token":{h},"lineage":[{h}]}}"#
        ))
        .unwrap();
        assert_plain(&spawned_lines(&got, None, 60), 4);
        let listed: AgentEntry = serde_json::from_str(&format!(
            r#"{{"name":{h},"parent":{h},"role":{h},"refs":[{h}],"paths":[{h}],
                "checks":[{h}],"created":0,"expires":120}}"#
        ))
        .unwrap();
        assert_plain(&list_lines(&listed, 60), 3);
    }

    #[test]
    fn a_spawn_prints_the_token_once_or_only_the_file() {
        let got: SpawnAgentResponse = serde_json::from_str(
            r#"{"agent":{"name":"orch/w1","parent":"orch","state":"live","created":0,
                "expires":120,"grants":{"role":"read","refs":["review/x"],"paths":["docs"],
                "checks":[],"review":true,"spawn":false}},
                "token":"sekrit","lineage":["orch","orch/w1"]}"#,
        )
        .unwrap();
        let lines = spawned_lines(&got, None, 60);
        assert_eq!(lines[0], "spawned orch/w1");
        assert_eq!(lines.iter().filter(|l| l.contains("sekrit")).count(), 1);
        assert!(lines.contains(&"token: sekrit".to_string()));
        for want in [
            "    role: read",
            "    refs: \"review/x\"",
            "    paths: \"docs\"",
            "    may review: yes, may spawn: no",
            "    expires: 1970-01-01 00:02:00 UTC (in 1m)",
        ] {
            assert!(lines.contains(&want.to_string()), "{want}: {lines:#?}");
        }
        // Revoking answers 410 since ADR 0119, so it is not suggested.
        assert!(!lines.concat().contains("agent revoke"), "{lines:#?}");
        let to_file = spawned_lines(&got, Some(Path::new("/tmp/t")), 60);
        assert!(to_file.iter().all(|l| !l.contains("sekrit")), "{to_file:?}");
    }

    #[test]
    fn the_token_file_is_new_and_private() {
        let dir = tempfile::tempdir().unwrap();
        let p = dir.path().join("tok");
        write_token(&p, "abc").unwrap();
        assert_eq!(std::fs::read_to_string(&p).unwrap(), "abc\n");
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt as _;
            let mode = std::fs::metadata(&p).unwrap().permissions().mode();
            assert_eq!(mode & 0o777, 0o600);
        }
        assert!(write_token(&p, "def").is_err());
        assert_eq!(std::fs::read_to_string(&p).unwrap(), "abc\n");
    }

    #[test]
    fn list_marks_revoked_and_expired() {
        let mut a = AgentEntry {
            name: "orch/w1".into(),
            expires: Some(100),
            ..Default::default()
        };
        assert!(list_lines(&a, 50)[0].starts_with("orch/w1 [live]"));
        assert!(list_lines(&a, 200)[0].starts_with("orch/w1 [expired]"));
        assert!(gone(&a, 200));
        a.revoked = Some(40);
        assert!(list_lines(&a, 50)[0].starts_with("orch/w1 [revoked"));
        assert!(gone(&a, 50));
    }
}
