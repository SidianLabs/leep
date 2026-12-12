//! `leep whoami` and `leep agent spawn|list|revoke`: who this token is, and
//! the child identities it hands to the agents it starts (ADR 0112).
//!
//! A child is named `<parent>/<name>`, holds grants no wider than its
//! parent's, and its token is shown once: the server keeps only a digest.
//! `whoami` reads servers older than ADR 0112 too: they send no lineage,
//! grants or expiry.

use std::io::Write as _;
use std::path::{Path, PathBuf};

use clap::{Args, Subcommand};
use leep_core::agent::Grants;
use leep_core::api::{AgentInfo, SpawnAgentRequest, SpawnAgentResponse, WhoAmIResponse};
use leep_core::outln;

use super::{print_json, Remote};
use crate::error::{CliError, ErrorKind, Result};
use crate::fmt::utc_time;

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
    /// The child's name under yours: lowercase letters, digits and `-`,
    /// starting with a letter or digit, at most 48.
    pub name: String,
    /// How long it lives: seconds, or a number with s, m, h or d (default:
    /// an hour, or your own remaining life if shorter; never past it).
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
    if e.kind() == ErrorKind::NotFound {
        return CliError::user(
            "this server cannot make agent identities: it is older than ADR 0112 \
             (no /v1/agents)",
        )
        .with_hint("ask the operator for a token from the tokens file (`leep-server gen-token`)");
    }
    e
}

pub fn whoami(r: &Remote) -> Result<i32> {
    let me = r.client.whoami()?;
    if r.json {
        print_json(&me)?;
        return Ok(0);
    }
    let session = super::session::session_key(None, None);
    for line in whoami_lines(&me, session.as_deref(), now_secs()) {
        outln!("{line}");
    }
    Ok(0)
}

/// What `leep whoami` prints: the name alone on the first line, so
/// `leep whoami | head -1` is the principal, then one fact per line.
pub fn whoami_lines(me: &WhoAmIResponse, session: Option<&str>, now: i64) -> Vec<String> {
    let Some(name) = &me.name else {
        return vec![
            "anonymous".into(),
            "    the server runs without authentication: everyone is anonymous".into(),
        ];
    };
    let mut out = vec![name.clone()];
    if let Some(k) = &me.kind {
        out.push(format!("    kind: {k}"));
    }
    let role = me
        .grants
        .as_ref()
        .map(|g| g.role.clone())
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
    if let Some(k) = session {
        out.push(format!("    session key: {k}"));
    }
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
    let yes = |f: bool| if f { "yes" } else { "no" };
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
            yes(g.review),
            yes(g.spawn)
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

/// The server's rule for a name segment (ADR 0112), checked here first so
/// a typo is not a round trip.
fn valid_name(name: &str) -> Result<()> {
    leep_core::agent::check_segment(name).map_err(|_| {
        CliError::user(format!(
            "{name:?} is no agent name: use 1 to {} lowercase letters, digits or `-`, \
             starting with a letter or digit (the server puts it under your name)",
            leep_core::agent::MAX_SEGMENT_BYTES
        ))
    })
}

/// The request for `a`: an unset list or flag is left out, so it inherits
/// (role, refs, paths) or grants nothing (checks, review, spawn) as the
/// server decides; an empty list would mean "any", wider than a scoped
/// parent.
pub fn spawn_request(a: &SpawnArgs) -> SpawnAgentRequest {
    let some = |v: &Vec<String>| (!v.is_empty()).then(|| v.clone());
    SpawnAgentRequest {
        name: a.name.clone(),
        ttl: a.ttl.map(|t| t.min(i64::MAX as u64) as i64),
        role: a.role.clone(),
        refs: some(&a.refs),
        paths: some(&a.paths),
        checks: some(&a.checks),
        review: a.review.then_some(true),
        spawn: a.spawn.then_some(true),
        ..Default::default()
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
    let mut got = r
        .client
        .spawn_agent(&spawn_request(a))
        .map_err(unsupported)?;
    if got.token.is_empty() {
        return Err(CliError::new(
            ErrorKind::Server,
            "the server made the identity but sent no token",
        )
        .with_hint(format!(
            "revoke it with `leep agent revoke {}` and try again",
            got.agent.name
        )));
    }
    if let Some(p) = &a.token_file {
        if let Err(e) = write_token(p, &got.token) {
            // The token is shown nowhere else: say what to do, not the token.
            return Err(CliError::user(format!(
                "made {} but could not write its token to {}: {e}",
                got.agent.name,
                p.display()
            ))
            .with_hint(format!(
                "the token is lost: `leep agent revoke {}`, then spawn it again",
                got.agent.name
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
    let mut out = vec![format!("spawned {}", got.agent.name)];
    if got.lineage.len() > 1 {
        out.push(format!("    lineage: {}", got.lineage.join(" > ")));
    }
    out.extend(agent_detail(&got.agent, now));
    match token_file {
        Some(p) => out.push(format!(
            "token written to {} (mode 0600); it is not shown again",
            p.display()
        )),
        None => {
            out.push(format!("token: {}", got.token));
            out.push(
                "Shown once: the server keeps only its digest. Give it to the worker as \
                 LEEP_TOKEN; `leep agent revoke NAME` ends it."
                    .into(),
            );
        }
    }
    out
}

fn agent_detail(a: &AgentInfo, now: i64) -> Vec<String> {
    let mut out = vec![format!("    role: {}", a.grants.role)];
    out.extend(grant_lines(&a.grants, "    "));
    out.push(format!("    expires: {}", until(now, a.expires)));
    out
}

fn list(r: &Remote, a: &ListArgs) -> Result<i32> {
    let mut resp = r.client.agents().map_err(unsupported)?;
    if !a.all {
        resp.agents.retain(|x| x.state == "live");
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
    let now = now_secs();
    for x in &resp.agents {
        for line in list_lines(x, now) {
            outln!("{line}");
        }
    }
    if resp.next.is_some() {
        outln!("(more identities follow; `--json` gives the `next` cursor)");
    }
    Ok(0)
}

pub fn list_lines(a: &AgentInfo, now: i64) -> Vec<String> {
    let state = match (a.state.as_str(), a.revoked) {
        ("revoked", Some(t)) => {
            let by = a
                .revoked_by
                .as_deref()
                .map_or(String::new(), |b| format!(" by {b}"));
            format!("revoked {}{by}", super::session::ago(now, t))
        }
        (s, _) => s.to_string(),
    };
    let mut out = vec![format!(
        "{} [{state}] made {} by {}",
        a.name,
        super::session::ago(now, a.created),
        a.parent
    )];
    out.extend(agent_detail(a, now));
    out
}

fn revoke(r: &Remote, a: &RevokeArgs) -> Result<i32> {
    let name = a.name.trim_matches('/');
    if name.is_empty() {
        return Err(CliError::user("name the identity to revoke"));
    }
    // The server takes a full name or one relative to the caller; the
    // full one is said back, so the caller sees what was meant.
    let resp = r.client.revoke_agent(name).map_err(|e| {
        if e.kind() == ErrorKind::NotFound {
            e.with_hint(format!(
                "no identity {name:?} below yours (`leep agent list --all` lists them), or the \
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
        outln!("{name} was already revoked, with everything below it");
    } else {
        outln!("revoked {}", resp.revoked.join(", "));
        outln!("Their tokens stop working on their next request.");
    }
    Ok(0)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn grants() -> Grants {
        Grants {
            role: "write".into(),
            refs: vec!["review/x/*".into()],
            checks: vec!["fmt".into()],
            spawn: true,
            ..Default::default()
        }
    }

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
    fn names_are_the_servers_segments() {
        for ok in ["w1", "worker-7", "0a"] {
            assert!(valid_name(ok).is_ok(), "{ok}");
        }
        for bad in ["", "a/b", "-x", "a b", "a\nb", "W1", "a_b", &"x".repeat(49)] {
            assert!(valid_name(bad).is_err(), "{bad:?}");
        }
    }

    #[test]
    fn unset_grants_are_left_out_of_the_request() {
        let a = SpawnArgs {
            name: "w1".into(),
            ttl: None,
            role: None,
            refs: vec![],
            paths: vec!["docs".into()],
            checks: vec![],
            review: false,
            spawn: true,
            token_file: None,
        };
        let v = serde_json::to_value(spawn_request(&a)).unwrap();
        assert_eq!(
            v,
            serde_json::json!({"name": "w1", "paths": ["docs"], "spawn": true})
        );
    }

    #[test]
    fn whoami_reads_old_and_new_servers() {
        let old: WhoAmIResponse =
            serde_json::from_str(r#"{"name":"ci","role":"write","kind":"agent"}"#).unwrap();
        assert_eq!(
            whoami_lines(&old, Some("k1"), 0),
            [
                "ci",
                "    kind: agent",
                "    role: write",
                "    expires: never",
                "    session key: k1"
            ]
        );
        let new = WhoAmIResponse {
            name: Some("orch/w1".into()),
            role: Some("write".into()),
            kind: Some("agent".into()),
            lineage: vec!["orch".into(), "orch/w1".into()],
            grants: Some(grants()),
            expires: Some(3_660),
            ..old.clone()
        };
        assert_eq!(
            whoami_lines(&new, None, 60),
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
        let anon: WhoAmIResponse = serde_json::from_str(r#"{"name":null,"role":null}"#).unwrap();
        assert_eq!(whoami_lines(&anon, None, 0)[0], "anonymous");
    }

    fn info(name: &str, state: &str) -> AgentInfo {
        AgentInfo {
            name: name.into(),
            parent: "orch".into(),
            state: state.into(),
            grants: grants(),
            created: 0,
            expires: 120,
            revoked: None,
            revoked_by: None,
            github: None,
        }
    }

    #[test]
    fn a_spawn_prints_the_token_once_or_only_the_file() {
        let got = SpawnAgentResponse {
            agent: info("orch/w1", "live"),
            token: "sekrit".into(),
            lineage: vec!["orch".into(), "orch/w1".into()],
        };
        let lines = spawned_lines(&got, None, 60);
        assert_eq!(lines[0], "spawned orch/w1");
        assert_eq!(lines.iter().filter(|l| l.contains("sekrit")).count(), 1);
        assert!(lines.contains(&"token: sekrit".to_string()));
        assert!(lines.contains(&"    may review: no, may spawn: yes".to_string()));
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
    fn list_shows_the_state_and_who_revoked() {
        assert!(list_lines(&info("orch/w1", "live"), 50)[0].starts_with("orch/w1 [live] made"));
        let mut a = info("orch/w1", "revoked");
        a.revoked = Some(40);
        a.revoked_by = Some("orch".into());
        assert!(
            list_lines(&a, 50)[0].starts_with("orch/w1 [revoked just now by orch]"),
            "{:?}",
            list_lines(&a, 50)
        );
    }
}
