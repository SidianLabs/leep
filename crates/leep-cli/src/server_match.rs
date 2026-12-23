//! Whether `LEEP_SERVER` names this working copy's own server (ADR 0136).
//! The variable used to override the server a working copy recorded
//! without a word, so a commit made in a checkout of one server could go to
//! another. Now a command that would write there refuses before it sends
//! anything, and one that only reads says so once and goes on as before.

use crate::cli::Command;
use crate::commands::bisect::BisectCmd;
use crate::commands::stash::StashCmd;
use crate::commands::workspace::WorkspaceCmd;
use crate::error::{CliError, ErrorKind};

/// Where a command's server came from, first to last.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Source {
    Flag,
    Env,
    WorkingCopy,
}

impl Source {
    pub fn describe(self) -> &'static str {
        match self {
            Source::Flag => "--server",
            Source::Env => "LEEP_SERVER",
            Source::WorkingCopy => "this working copy's .leep/config.json",
        }
    }
}

/// `LEEP_SERVER`, when set to something.
pub fn env_server() -> Option<String> {
    std::env::var("LEEP_SERVER")
        .ok()
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty())
}

/// Whether requests sent to `used` reach the server recorded as `recorded`.
/// Both are compared as typed may differ: scheme and host without case, a
/// default port as no port, and without a trailing slash; the path prefix
/// must match exactly. An `https` address for a recorded `http` one of the
/// same host counts, since the request then goes out encrypted to the same
/// server, but not the other way round: that would send it in the clear.
/// Credentials, a query and a fragment are not part of the address.
pub fn same(recorded: &str, used: &str) -> bool {
    let (recorded, used) = (recorded.trim(), used.trim());
    match (reqwest::Url::parse(recorded), reqwest::Url::parse(used)) {
        (Ok(r), Ok(u)) => {
            let schemes =
                r.scheme() == u.scheme() || (r.scheme() == "http" && u.scheme() == "https");
            let ports = r.port_or_known_default() == u.port_or_known_default()
                || (r.port().is_none() && u.port().is_none());
            let host = |u: &reqwest::Url| u.host_str().map(str::to_ascii_lowercase);
            schemes
                && ports
                && host(&r) == host(&u)
                && r.path().trim_end_matches('/') == u.path().trim_end_matches('/')
        }
        _ => recorded.trim_end_matches('/') == used.trim_end_matches('/'),
    }
}

/// The name of `cmd` if it must refuse when `LEEP_SERVER` is not the
/// working copy's server: it writes to the server ([`crate::private::writes`]),
/// or it writes the working files or folders from what the server answers,
/// which from another server would be the wrong content. Exhaustive, so a
/// new command has to choose.
pub fn refuses(cmd: &Command) -> Option<&'static str> {
    if let Some(what) = crate::private::writes(cmd) {
        return Some(what);
    }
    match cmd {
        Command::Checkout(_) => Some("checkout"),
        Command::Restore(_) => Some("restore"),
        Command::Reset(_) => Some("reset"),
        Command::Switch(_) => Some("switch"),
        Command::Sync(_) => Some("sync"),
        Command::Apply(_) => Some("apply"),
        Command::Merge(_) => Some("merge --abort"),
        Command::CherryPick(_) => Some("cherry-pick --abort"),
        Command::Revert(_) => Some("revert --abort"),
        Command::Bisect(BisectCmd::Log) => None,
        Command::Bisect(_) => Some("bisect"),
        Command::Workspace(WorkspaceCmd::Add(_)) => Some("workspace add"),
        Command::Workspace(WorkspaceCmd::Remove(_)) => Some("workspace remove"),
        Command::Workspace(WorkspaceCmd::List) => None,
        Command::Stash(a) => match &a.cmd {
            Some(StashCmd::Drop(_)) => Some("stash drop"),
            _ => None,
        },
        // Writes the files from the server's blobs, as restore does.
        Command::Resolve(a) if a.ours || a.theirs => Some("resolve"),
        // Local state only, or reads.
        Command::Resolve(_)
        | Command::Init(_)
        | Command::Clone(_)
        | Command::Status
        | Command::Diff(_)
        | Command::Keygen(_)
        | Command::Config(_)
        | Command::Auth(_)
        | Command::Commit(_)
        | Command::Amend(_)
        | Command::Rebase(_)
        | Command::Land(_)
        | Command::Branch(_)
        | Command::Tag(_)
        | Command::Log(_)
        | Command::LastChange(_)
        | Command::Show(_)
        | Command::Cat(_)
        | Command::Search(_)
        | Command::Blame(_)
        | Command::Provenance(_)
        | Command::MergeBase(_)
        | Command::Refs
        | Command::Reflog(_)
        | Command::Undo(_)
        | Command::Review(_)
        | Command::Reviews(_)
        | Command::Checks(_)
        | Command::Session(_)
        | Command::Note(_)
        | Command::Who(_)
        | Command::Watch(_)
        | Command::Context(_)
        | Command::Work(_)
        | Command::Agent(_)
        | Command::Whoami
        | Command::Env(_)
        | Command::Completions(_)
        | Command::Cache(_)
        | Command::Upgrade(_)
        | Command::Private(_) => None,
    }
}

/// `url` as a working copy's server: http or https, with no credentials,
/// query or fragment, and no trailing slash.
pub fn checked_url(url: &str) -> crate::error::Result<String> {
    let url = url.trim();
    let parsed = reqwest::Url::parse(url).map_err(|_| {
        CliError::user("that is not a server URL")
            .with_hint("give the http:// or https:// URL you would pass to --server")
    })?;
    if !matches!(parsed.scheme(), "http" | "https") {
        return Err(CliError::user(format!(
            "a Leep server is reached over http or https, not {}",
            parsed.scheme()
        )));
    }
    if !parsed.username().is_empty() || parsed.password().is_some() {
        return Err(CliError::user(
            "the URL has a user name or password in it, which would be kept in \
             .leep/config.json",
        )
        .with_hint("give the URL without it, and sign in with `leep auth login --server URL`"));
    }
    if parsed.query().is_some() || parsed.fragment().is_some() {
        return Err(CliError::user(
            "the URL has a query or fragment; a server URL has neither",
        ));
    }
    Ok(url.trim_end_matches('/').to_string())
}

/// How a server is shown: never with credentials.
pub fn shown(server: &str) -> String {
    leep_core::redact::url(server)
}

/// The refusal of `what` when `LEEP_SERVER` is `used` and the working copy
/// recorded `recorded`.
pub fn refusal(what: &str, recorded: &str, used: &str) -> CliError {
    CliError::new(
        ErrorKind::ServerMismatch,
        format!(
            "LEEP_SERVER is {}, but this working copy's server is {}; `leep {what}` would act \
             on a server this checkout does not come from, so nothing was sent",
            shown(used),
            shown(recorded)
        ),
    )
    .with_hint(
        "pass --server URL to mean that server, unset LEEP_SERVER to use this working \
         copy's, or, if this working copy's server moved, point it at the new address with \
         `leep config server URL`",
    )
}

/// The check every command in a working copy goes through, before its
/// first request, when `--server` was not given (`flag`) and `LEEP_SERVER`
/// is set. `wc` is the working copy discovered here and `what` the name of
/// the command if it must refuse on a mismatch ([`refuses`]). A working
/// copy that is found but cannot be read, or a current directory that
/// cannot be read, cannot be shown to match, so such a command refuses
/// there too, as a private checkout's writes do; outside a working copy
/// nothing is checked.
pub fn gate(
    flag: Option<&str>,
    wc: &crate::error::Result<crate::state::WorkCopy>,
    what: Option<&str>,
) -> crate::error::Result<()> {
    let (None, Some(used)) = (flag, env_server()) else {
        return Ok(());
    };
    let why = match wc {
        Ok(w) if same(&w.config.server, &used) => return Ok(()),
        Ok(w) => {
            return match what {
                Some(what) => Err(refusal(what, &w.config.server, &used)),
                None => {
                    warn(&w.config.server, &used);
                    Ok(())
                }
            }
        }
        Err(e) => match std::env::current_dir() {
            Err(d) => format!("the current directory cannot be read ({d})"),
            Ok(d) => match crate::wc_lock::root_of(&d) {
                None => return Ok(()),
                Some(root) => format!(
                    "the working copy at {} cannot be read ({e})",
                    root.display()
                ),
            },
        },
    };
    match what {
        Some(what) => Err(CliError::new(
            ErrorKind::ServerMismatch,
            format!(
                "{why}, so whether LEEP_SERVER ({}) is its server cannot be told; `leep {what}` was not sent",
                shown(&used)
            ),
        )
        .with_hint("repair .leep/config.json and .leep/state.json, or pass --server URL to mean that server")),
        None => {
            eprintln!(
                "leep: warning: {why}, so whether LEEP_SERVER ({}) is its server cannot be told; \
                 reading from LEEP_SERVER",
                shown(&used)
            );
            Ok(())
        }
    }
}

/// What `leep auth` must refuse on a mismatch: only `auth agent`, which
/// makes a token on the server with the one in use. `auth login` goes
/// through: it sends only the token it is given or gets, to the server
/// it names, and keeps it for that server alone.
pub fn auth_refuses(cmd: &crate::commands::auth::AuthCommand) -> Option<&'static str> {
    use crate::commands::auth::AuthCommand;
    match cmd {
        AuthCommand::Agent(_) => Some("auth agent"),
        AuthCommand::Login(_) | AuthCommand::Status | AuthCommand::Logout | AuthCommand::Token => {
            None
        }
    }
}

/// The refusal of `workspace add --server URL` for a server other than the
/// working copy's: the new folder records the origin's server, where a
/// branch made on `flag` would not exist.
pub fn workspace_refusal(recorded: &str, flag: &str) -> CliError {
    CliError::new(
        ErrorKind::ServerMismatch,
        format!(
            "--server is {}, but this working copy's server is {}; a workspace records its \
             origin's server, so nothing was made",
            shown(flag),
            shown(recorded)
        ),
    )
    .with_hint(
        "drop --server to make it on this working copy's server, or make a working copy of \
         the other server with `leep init --server URL`",
    )
}

/// `text` from a server answer, fit to print: control characters (a
/// hostile server's terminal escapes) dropped, and every value in
/// `secrets`, which went out as credentials, masked, so a server cannot
/// have one echoed to the screen or a log.
pub fn scrubbed(text: &str, secrets: &[&str]) -> String {
    let mut out: String = text
        .chars()
        .map(|c| if c.is_control() { ' ' } else { c })
        .collect();
    for s in secrets.iter().map(|s| s.trim()).filter(|s| s.len() >= 4) {
        out = out.replace(s, "[redacted]");
    }
    out
}

/// The one warning of a command that only reads, on stderr so a script's
/// output stays the same.
pub fn warn(recorded: &str, used: &str) {
    eprintln!(
        "leep: warning: LEEP_SERVER ({}) is not this working copy's server ({}); reading \
         from LEEP_SERVER (pass --server to mean it, or unset LEEP_SERVER)",
        shown(used),
        shown(recorded)
    );
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn scrubbed_drops_control_characters_and_masks_what_was_sent() {
        let got = scrubbed(
            "\u{1b}[2Jbad\u{7} answer: tok-123456 and gate-abc",
            &["tok-123456", "gate-abc", " "],
        );
        assert_eq!(got, " [2Jbad  answer: [redacted] and [redacted]");
        assert!(!got.chars().any(char::is_control));
    }

    #[test]
    fn the_same_server_written_differently_matches() {
        for (a, b) in [
            ("https://h.example/leep", "https://h.example/leep/"),
            ("https://H.Example/leep", "https://h.example/leep"),
            ("HTTPS://h.example/leep", "https://h.example/leep"),
            ("https://h.example:443/leep", "https://h.example/leep"),
            ("http://127.0.0.1:7070", "http://127.0.0.1:7070/"),
            ("https://u:secret@h.example/leep", "https://h.example/leep"),
            (" https://h.example ", "https://h.example"),
        ] {
            assert!(same(a, b), "{a} vs {b}");
        }
    }

    #[test]
    fn other_servers_do_not_match() {
        for (a, b) in [
            ("https://h.example/leep", "https://h.example/other"),
            ("https://h.example/leep", "https://h.example/Leep"),
            ("https://h.example/leep", "https://h.example"),
            ("https://h.example", "https://g.example"),
            ("http://127.0.0.1:7070", "http://127.0.0.1:7071"),
            ("http://127.0.0.1:7070", "http://localhost:7070"),
        ] {
            assert!(!same(a, b), "{a} vs {b}");
        }
    }

    /// Only an upgrade to https of the same address matches: the request
    /// then goes out encrypted; a downgrade would send it in the clear.
    #[test]
    fn http_and_https_match_only_where_the_request_goes_encrypted() {
        assert!(same("http://h.example/leep", "https://h.example/leep"));
        assert!(same("http://h.example:8080", "https://h.example:8080"));
        assert!(!same("https://h.example/leep", "http://h.example/leep"));
        assert!(!same("http://h.example:8080", "https://h.example:8443"));
    }

    #[test]
    fn unparsable_addresses_compare_as_written() {
        assert!(same("not a url", "not a url/"));
        assert!(!same("not a url", "https://h.example"));
    }

    #[test]
    fn messages_never_show_credentials() {
        let e = refusal(
            "commit",
            "https://user:hunter2@w.example",
            "https://e.example",
        );
        let text = format!("{e} {}", e.hint().unwrap_or_default());
        assert!(!text.contains("hunter2"), "{text}");
        assert_eq!(e.kind(), ErrorKind::ServerMismatch);
    }

    /// Writes to the server refuse, and so do commands that write working
    /// files from the server's answers; reads go on.
    #[test]
    fn writes_refuse_and_reads_go_on() {
        use clap::Parser;
        let cmd = |args: &[&str]| {
            crate::cli::Cli::try_parse_from(std::iter::once("leep").chain(args.iter().copied()))
                .unwrap()
                .command
        };
        for args in [
            &["commit", "-m", "x"][..],
            &["land"],
            &["checkout", "main"],
            &["switch", "main"],
            &["restore", "a.txt"],
            &["sync"],
            &["workspace", "remove", "x"],
            &["workspace", "add", "../x"],
        ] {
            assert!(refuses(&cmd(args)).is_some(), "{args:?}");
        }
        for args in [
            &["log"][..],
            &["status"],
            &["show", "main"],
            &["cat", "main", "a.txt"],
            &["diff"],
            &["whoami"],
            &["workspace", "list"],
            &["stash", "list"],
        ] {
            assert!(refuses(&cmd(args)).is_none(), "{args:?}");
        }
    }
}
