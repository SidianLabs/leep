//! Which credentials go to which server (ADR 0139). A working copy's token,
//! the agent token and the saved login used to go to whatever server a
//! command talked to, and `LEEP_EXTRA_HEADERS` to every server, so a
//! `LEEP_SERVER` or `--server` pointing elsewhere received them. Now each
//! goes only to the server it belongs to; `--token`, typed for this one
//! command, goes wherever the command goes. What is held back is said once
//! per command on stderr, and named again if the server then answers 401.

use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Mutex;

use crate::commands::auth::{stored_token, TokenSource};
use crate::server_match::{env_server, same, shown};

/// A credential that can be held back. The saved login is not one: it is
/// looked up by the address the command talks to, so it is always that
/// server's own.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Kind {
    EnvToken,
    AgentToken,
    FolderToken,
    ExtraHeaders,
}

impl Kind {
    /// How a person reads it; never a value or a header name.
    pub fn describe(self) -> &'static str {
        match self {
            Kind::EnvToken => "LEEP_TOKEN",
            Kind::AgentToken => "the agent token",
            Kind::FolderToken => "this folder's token",
            Kind::ExtraHeaders => "LEEP_EXTRA_HEADERS",
        }
    }

    /// Its name in `--json`.
    pub fn code(self) -> &'static str {
        match self {
            Kind::EnvToken => "env_token",
            Kind::AgentToken => "agent_token",
            Kind::FolderToken => "folder_token",
            Kind::ExtraHeaders => "extra_headers",
        }
    }
}

/// Where a command runs, which decides whose credentials it holds.
#[derive(Clone, Copy, Debug)]
pub enum Place<'a> {
    /// In a working copy whose server is this.
    Folder(&'a str),
    /// `leep init` or `leep clone`, which make a folder for the server they
    /// name; an agent token that records no server is held back there.
    NewFolder,
    /// Outside a working copy: the server the command names is its own.
    Outside,
}

/// What a command may send, and what it holds back.
#[derive(Clone, Debug, Default)]
pub struct Creds {
    pub token: Option<String>,
    pub source: Option<TokenSource>,
    /// `LEEP_EXTRA_HEADERS`, when it goes.
    pub extra: Option<String>,
    /// Each credential held back, with the address it is for (`None`: an
    /// agent token that records none).
    pub held: Vec<(Kind, Option<Owner>)>,
}

/// The address a held-back credential is for, and why.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Owner {
    pub server: String,
    pub why: &'static str,
}

/// The inputs to [`pick`], apart from the server, as they were found:
/// tests give them by hand.
#[derive(Clone, Debug, Default)]
pub struct Found {
    pub flag: Option<String>,
    pub env_server: Option<String>,
    pub env_token: Option<String>,
    pub extra: Option<String>,
    /// The agent environment names a token file.
    pub agent: bool,
    /// The server the agent environment recorded for its token.
    pub agent_server: Option<String>,
    pub folder_token: Option<String>,
}

impl Found {
    /// What the command line and the environment hold now.
    pub fn now(flag: Option<&str>, folder_token: Option<&str>) -> Found {
        let set = |v: Option<String>| v.filter(|v| !v.trim().is_empty());
        let agent = &crate::agent_env::loaded().env;
        Found {
            flag: set(flag.map(str::to_string)),
            env_server: env_server(),
            env_token: set(std::env::var("LEEP_TOKEN").ok()),
            extra: set(std::env::var(crate::client::EXTRA_HEADERS_ENV).ok()),
            agent: agent.token_file.is_some(),
            agent_server: set(agent.token_server.clone()),
            folder_token: set(folder_token.map(str::to_string)),
        }
    }
}

/// The credentials for requests to `server`, first found wins as before:
/// `--token`, `LEEP_TOKEN`, the agent token, this folder's token, the login
/// saved for `server`. Each but `--token` and the saved login is skipped
/// unless `server` is the one it belongs to ([`same`], so an http address
/// takes what belongs to it over https, never the other way round):
/// `LEEP_TOKEN` and `LEEP_EXTRA_HEADERS` belong to the server `LEEP_SERVER`
/// names, set with them, else to the folder's, else to the one the command
/// names; the agent token to the server its environment recorded, else to
/// the folder's (held back by init and clone); the folder's token to the
/// folder's server. `agent_token` reads the agent token file, only when it
/// is the one used.
pub fn pick(
    found: &Found,
    server: &str,
    place: Place,
    stored: impl Fn(&str) -> Option<String>,
    agent_token: impl Fn() -> Option<String>,
) -> Creds {
    let folder = match place {
        Place::Folder(s) => Some(s),
        _ => None,
    };
    let env_owner = match (&found.env_server, folder) {
        (Some(e), _) => Owner {
            server: e.clone(),
            why: "LEEP_SERVER",
        },
        (None, Some(f)) => Owner {
            server: f.to_string(),
            why: "this folder's server",
        },
        (None, None) => Owner {
            server: server.to_string(),
            why: "the server named",
        },
    };
    let agent_owner = match (&found.agent_server, place) {
        (Some(a), _) => Some(Owner {
            server: a.clone(),
            why: "the agent environment's server",
        }),
        (None, Place::Folder(f)) => Some(Owner {
            server: f.to_string(),
            why: "this folder's server",
        }),
        (None, Place::NewFolder) => None,
        (None, Place::Outside) => Some(Owner {
            server: server.to_string(),
            why: "the server named",
        }),
    };
    let goes = |o: &Option<Owner>| o.as_ref().is_some_and(|o| same(&o.server, server));
    let mut c = Creds::default();
    fn take(c: &mut Creds, t: Option<String>, src: TokenSource) {
        if c.token.is_none() {
            if let Some(t) = t {
                c.token = Some(t);
                c.source = Some(src);
            }
        }
    }
    if let Some(t) = &found.flag {
        take(&mut c, Some(t.clone()), TokenSource::Flag);
    }
    // The tokens in their order; one held back is named only where it would
    // have been sent before, ahead of the one used.
    if let Some(t) = &found.env_token {
        let o = Some(env_owner.clone());
        if goes(&o) {
            take(&mut c, Some(t.clone()), TokenSource::Env);
        } else if c.token.is_none() {
            c.held.push((Kind::EnvToken, o));
        }
    }
    if found.agent {
        if goes(&agent_owner) {
            if c.token.is_none() {
                take(&mut c, agent_token(), TokenSource::AgentEnv);
            }
        } else if c.token.is_none() {
            c.held.push((Kind::AgentToken, agent_owner.clone()));
        }
    }
    if let (Some(t), Some(f)) = (&found.folder_token, folder) {
        let o = Some(Owner {
            server: f.to_string(),
            why: "this folder's server",
        });
        if goes(&o) {
            take(&mut c, Some(t.clone()), TokenSource::WorkingCopy);
        } else if c.token.is_none() {
            c.held.push((Kind::FolderToken, o));
        }
    }
    if c.token.is_none() {
        if let Some(t) = stored(server) {
            c.token = Some(t);
            c.source = Some(TokenSource::Store);
        }
    }
    // A held-back token that would not have been used anyway is not one.
    if c.source == Some(TokenSource::Flag) {
        c.held.clear();
    }
    if let Some(x) = &found.extra {
        let o = Some(env_owner);
        if goes(&o) {
            c.extra = Some(x.clone());
        } else {
            c.held.push((Kind::ExtraHeaders, o));
        }
    }
    c
}

/// [`pick`] with what the command line, the environment and the saved
/// logins hold now, and the one line about what it held back.
pub fn for_server(
    flag: Option<&str>,
    folder_token: Option<&str>,
    server: &str,
    place: Place,
) -> Creds {
    let found = Found::now(flag, folder_token);
    let c = pick(&found, server, place, stored_token, || {
        crate::agent_env::token().map(|(t, _)| t)
    });
    say(server, &c.held);
    c
}

static SAID: AtomicBool = AtomicBool::new(false);
static HELD: Mutex<Vec<Kind>> = Mutex::new(Vec::new());
static PENDING: Mutex<Option<String>> = Mutex::new(None);

/// Keep, to say once per command at its first request, what was held back
/// from `server`: a command that asks no server says nothing.
fn say(server: &str, held: &[(Kind, Option<Owner>)]) {
    if held.is_empty() {
        return;
    }
    {
        let mut h = HELD.lock().unwrap_or_else(|e| e.into_inner());
        for (k, _) in held {
            if !h.contains(k) {
                h.push(*k);
            }
        }
    }
    let mut p = PENDING.lock().unwrap_or_else(|e| e.into_inner());
    if p.is_none() {
        *p = Some(line(server, held));
    }
}

/// Called before each request ([`crate::client::Client`]): says what was
/// held back, the first time.
pub fn before_request() {
    if SAID.load(Ordering::Relaxed) {
        return;
    }
    let pending = PENDING.lock().unwrap_or_else(|e| e.into_inner()).clone();
    if let Some(l) = pending {
        if !SAID.swap(true, Ordering::SeqCst) {
            eprintln!("{l}");
        }
    }
}

/// The line [`say`] prints: the kinds held back and the addresses they are
/// for, never a value or a header name.
pub fn line(server: &str, held: &[(Kind, Option<Owner>)]) -> String {
    let mut groups: Vec<(Option<&Owner>, Vec<&'static str>)> = Vec::new();
    for (k, o) in held {
        match groups.iter_mut().find(|(g, _)| *g == o.as_ref()) {
            Some((_, ks)) => ks.push(k.describe()),
            None => groups.push((o.as_ref(), vec![k.describe()])),
        }
    }
    let all: Vec<&str> = held.iter().map(|(k, _)| k.describe()).collect();
    let mut whose = Vec::new();
    for (o, ks) in &groups {
        let what = and(ks);
        whose.push(match o {
            Some(o) => format!(
                "{what} {} for {} ({})",
                if ks.len() == 1 { "is" } else { "are" },
                shown(&o.server),
                o.why
            ),
            None => format!(
                "{what} records no server (`leep env set --token-stdin` in a folder of {} keeps \
                 one for it)",
                shown(server)
            ),
        });
    }
    format!(
        "leep: not sending {} to {}: {}; --token sends a token to it",
        and(&all),
        shown(server),
        whose.join("; ")
    )
}

fn and(items: &[&str]) -> String {
    match items {
        [] => String::new(),
        [one] => one.to_string(),
        [rest @ .., last] => format!("{} and {last}", rest.join(", ")),
    }
}

/// What this command held back, for the hint of a 401 and `--json`.
pub fn held_back() -> Vec<Kind> {
    HELD.lock().unwrap_or_else(|e| e.into_inner()).clone()
}

/// `e`, with the credentials held back named when the server refused for
/// want of one.
pub fn explain(e: crate::error::CliError) -> crate::error::CliError {
    let held = held_back();
    if held.is_empty() || e.kind() != crate::error::ErrorKind::Auth {
        return e;
    }
    let names: Vec<&str> = held.iter().map(|k| k.describe()).collect();
    let note = format!(
        "{} {} held back, as {} for another server; pass --token to send one here",
        and(&names),
        if names.len() == 1 { "was" } else { "were" },
        if names.len() == 1 {
            "it is"
        } else {
            "they are"
        }
    );
    let hint = match e.hint() {
        Some(h) => format!("{h}; {note}"),
        None => note,
    };
    e.with_hint(hint)
        .with_held_back(held.iter().map(|k| k.code().to_string()).collect())
}

#[cfg(test)]
mod tests {
    use super::*;

    const OWN: &str = "https://leep.example/leep";
    const OTHER: &str = "http://127.0.0.1:7070";

    fn found() -> Found {
        Found {
            env_token: Some("made-up-env".into()),
            extra: Some("X-Made-Up: 1".into()),
            agent: true,
            folder_token: Some("made-up-folder".into()),
            ..Default::default()
        }
    }

    fn run(f: &Found, server: &str, place: Place) -> Creds {
        pick(
            f,
            server,
            place,
            |_| Some("made-up-saved".into()),
            || Some("made-up-agent".into()),
        )
    }

    fn kinds(c: &Creds) -> Vec<Kind> {
        c.held.iter().map(|(k, _)| *k).collect()
    }

    #[test]
    fn in_a_folder_everything_goes_to_its_own_server() {
        let c = run(&found(), OWN, Place::Folder(OWN));
        assert_eq!(c.source, Some(TokenSource::Env));
        assert!(c.extra.is_some());
        assert!(c.held.is_empty());
    }

    #[test]
    fn another_server_gets_only_its_saved_login() {
        let c = run(&found(), OTHER, Place::Folder(OWN));
        assert_eq!(c.source, Some(TokenSource::Store));
        assert_eq!(c.token.as_deref(), Some("made-up-saved"));
        assert!(c.extra.is_none());
        assert_eq!(
            kinds(&c),
            [
                Kind::EnvToken,
                Kind::AgentToken,
                Kind::FolderToken,
                Kind::ExtraHeaders
            ]
        );
    }

    #[test]
    fn leep_server_owns_the_env_token_and_headers() {
        let mut f = found();
        f.env_server = Some(OTHER.into());
        let c = run(&f, OTHER, Place::Folder(OWN));
        assert_eq!(c.source, Some(TokenSource::Env));
        assert!(c.extra.is_some());
        // The folder's own server, asked with --server, gets the agent token
        // but not what belongs to LEEP_SERVER.
        let c = run(&f, OWN, Place::Folder(OWN));
        assert_eq!(c.source, Some(TokenSource::AgentEnv));
        assert_eq!(kinds(&c), [Kind::EnvToken, Kind::ExtraHeaders]);
    }

    #[test]
    fn https_credentials_never_go_over_http() {
        let f = found();
        let c = run(&f, "http://leep.example/leep", Place::Folder(OWN));
        assert_eq!(c.source, Some(TokenSource::Store));
        assert_eq!(
            kinds(&c),
            [
                Kind::EnvToken,
                Kind::AgentToken,
                Kind::FolderToken,
                Kind::ExtraHeaders
            ]
        );
        // The other way round is the same server, encrypted.
        let c = run(&f, OWN, Place::Folder("http://leep.example/leep"));
        assert!(c.held.is_empty());
        assert_eq!(c.source, Some(TokenSource::Env));
    }

    #[test]
    fn the_path_prefix_is_part_of_the_address() {
        let c = run(&found(), "https://leep.example/other", Place::Folder(OWN));
        assert_eq!(c.source, Some(TokenSource::Store));
        assert!(c.extra.is_none());
    }

    #[test]
    fn a_typed_token_goes_anywhere_and_hides_nothing_it_beat() {
        let mut f = found();
        f.flag = Some("made-up-flag".into());
        let c = run(&f, OTHER, Place::Folder(OWN));
        assert_eq!(c.source, Some(TokenSource::Flag));
        // Only the headers, which went with any token before, are named.
        assert_eq!(kinds(&c), [Kind::ExtraHeaders]);
    }

    #[test]
    fn clone_and_init_hold_back_an_agent_token_that_records_no_server() {
        let mut f = found();
        f.env_token = None;
        let c = run(&f, OWN, Place::NewFolder);
        assert_eq!(c.source, Some(TokenSource::Store));
        assert_eq!(kinds(&c), [Kind::AgentToken]);
        assert!(
            c.extra.is_some(),
            "the address typed owns the env's headers"
        );
        f.agent_server = Some(OWN.into());
        let c = run(&f, OWN, Place::NewFolder);
        assert_eq!(c.source, Some(TokenSource::AgentEnv));
        // Inside a folder a token that records none goes on to the folder's
        // own server, so existing folders keep working.
        f.agent_server = None;
        let c = run(&f, OWN, Place::Folder(OWN));
        assert_eq!(c.source, Some(TokenSource::AgentEnv));
    }

    #[test]
    fn a_clone_of_another_server_than_leep_servers_holds_back_the_env() {
        let mut f = found();
        f.env_server = Some(OWN.into());
        f.agent = false;
        let c = run(&f, OTHER, Place::NewFolder);
        assert_eq!(kinds(&c), [Kind::EnvToken, Kind::ExtraHeaders]);
        // Without LEEP_SERVER, the address typed is the env token's.
        f.env_server = None;
        let c = run(&f, OTHER, Place::NewFolder);
        assert_eq!(c.source, Some(TokenSource::Env));
        assert!(c.held.is_empty());
    }

    #[test]
    fn the_agent_token_file_is_read_only_when_it_is_used() {
        let mut f = found();
        f.env_token = None;
        let read = std::cell::Cell::new(0);
        let agent = || {
            read.set(read.get() + 1);
            Some("made-up-agent".into())
        };
        pick(&f, OTHER, Place::Folder(OWN), |_| None, agent);
        assert_eq!(read.get(), 0);
        let agent = || {
            read.set(read.get() + 1);
            Some("made-up-agent".into())
        };
        pick(&f, OWN, Place::Folder(OWN), |_| None, agent);
        assert_eq!(read.get(), 1);
    }

    #[test]
    fn the_line_names_kinds_and_addresses_only() {
        let mut f = found();
        f.env_server = Some("https://gw.example/leep".into());
        let c = run(&f, OTHER, Place::Folder(OWN));
        let l = line(OTHER, &c.held);
        assert_eq!(
            l,
            "leep: not sending LEEP_TOKEN, the agent token, this folder's token and \
             LEEP_EXTRA_HEADERS to http://127.0.0.1:7070: LEEP_TOKEN and LEEP_EXTRA_HEADERS \
             are for https://gw.example/leep (LEEP_SERVER); the agent token and this folder's \
             token are for https://leep.example/leep (this folder's server); --token sends a \
             token to it"
        );
        assert!(!l.contains("made-up") && !l.contains("X-Made-Up"));
    }
}
