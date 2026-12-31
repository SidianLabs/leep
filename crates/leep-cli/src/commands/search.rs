//! `leep search`: grep a revision on the server, without checking it out.

use std::io::IsTerminal;

use clap::Args;
use leep_core::api::SearchResponse;
use leep_core::{outln, ChangesetId};
use serde::Serialize;

use super::{print_json, Remote};
use crate::client::{SearchQuery, SEARCH_PAGE};
use crate::error::{exit, Result};

#[derive(Args, Debug)]
pub struct SearchArgs {
    /// Text to find; a literal unless `-E`. Matched within single lines.
    pub query: String,
    /// Revision to search (default: working copy base, else target ref).
    #[arg(long)]
    pub rev: Option<String>,
    /// Ignore case.
    #[arg(short = 'i', long)]
    pub ignore_case: bool,
    /// Treat the query as a regular expression (Rust regex syntax).
    #[arg(short = 'E', long)]
    pub regex: bool,
    /// Only files at or below this path.
    #[arg(long)]
    pub path: Option<String>,
    /// Only paths matching this glob; `*` stays within one directory, `**`
    /// crosses them (for example `**/*.rs`).
    #[arg(long)]
    pub glob: Option<String>,
    /// Maximum matching lines (server default 100); more than one server
    /// page (1000) is fetched page by page.
    #[arg(short = 'n', long)]
    pub limit: Option<u32>,
    /// Continue after the page that returned this cursor (the `next` field
    /// of `--json` output); the query and flags must match that request's.
    #[arg(long, value_name = "CURSOR")]
    pub after: Option<String>,
    /// When the server's index lags, search the newest indexed changeset
    /// instead of waiting for it (says which on stderr).
    #[arg(long)]
    pub stale_ok: bool,
}

impl SearchArgs {
    pub fn query(&self) -> SearchQuery {
        SearchQuery {
            query: self.query.clone(),
            regex: self.regex,
            ignore_case: self.ignore_case,
            path: self.path.clone(),
            glob: self.glob.clone(),
            limit: self.limit,
            after: self.after.clone(),
        }
    }
}

/// `--json`: the server's answer and the full id searched, which a ref
/// named on the first page may have moved from by the next
/// (`--rev ID --after NEXT`).
#[derive(Serialize)]
struct Out<'a> {
    rev: ChangesetId,
    #[serde(flatten)]
    resp: &'a SearchResponse,
}

/// `path:line:text`, one row per matching line.
pub fn search_lines(resp: &SearchResponse) -> Vec<String> {
    resp.matches
        .iter()
        .map(|m| {
            format!(
                "{}:{}:{}",
                crate::fmt::one_line(m.path.as_str()),
                m.line_number,
                crate::fmt::content_line(&m.line, m.line_number == 1)
            )
        })
        .collect()
}

/// Whether a person is at the terminal: no `--json`, no agent model set,
/// and stderr, where the waits are told, is a terminal.
fn interactive(json: bool, agent: bool, stderr_tty: bool) -> bool {
    !json && !agent && stderr_tty
}

/// Exits 1 when nothing matched (text mode), like grep.
pub fn run(r: &Remote, args: &SearchArgs) -> Result<i32> {
    let id = r.resolve_default(args.rev.as_deref())?;
    let client = r.client.clone().with_stale_ok(args.stale_ok);
    let search = || match args.limit {
        Some(n) if n > SEARCH_PAGE => client.search_all(&id, &args.query(), n as usize),
        _ => client.search(&id, &args.query()),
    };
    // Next to many agents the server may shed searches for a moment; a
    // person waits a little, told so, rather than getting exit 3. Agents and
    // scripts get the refusal at once: a swarm asking again would multiply
    // the load while the server sheds it.
    let agent = std::env::var_os(crate::agent_env::MODEL_ENV).is_some_and(|v| !v.is_empty());
    let resp = if interactive(r.json, agent, std::io::stderr().is_terminal()) {
        client.read_resending("searching", search)?
    } else {
        search()?
    };
    super::history::note_stale(resp.answered_at, resp.behind);
    if r.json {
        print_json(&Out {
            rev: id,
            resp: &resp,
        })?;
        return Ok(0);
    }
    for line in search_lines(&resp) {
        outln!("{line}");
    }
    if resp.truncated {
        eprintln!(
            "leep: results truncated after {} matches; narrow the query or raise -n",
            resp.matches.len()
        );
    }
    // A predicate like grep: "no match" is exit 1, not an error (ADR 0034).
    Ok(if resp.matches.is_empty() {
        exit::USER
    } else {
        exit::OK
    })
}

#[cfg(test)]
mod tests {
    use leep_core::api::{SearchMatch, SearchRange};
    use leep_core::RepoPath;

    use super::*;

    #[test]
    fn only_a_person_at_a_terminal_waits_out_a_busy_server() {
        assert!(interactive(false, false, true));
        assert!(!interactive(true, false, true), "--json");
        assert!(!interactive(false, true, true), "an agent");
        assert!(!interactive(false, false, false), "piped");
    }

    #[test]
    fn rows_are_path_line_text() {
        let resp = SearchResponse {
            matches: vec![SearchMatch {
                path: RepoPath::new("src/a.rs").unwrap(),
                line_number: 12,
                line: "  let x = 1; // a:b".into(),
                ranges: vec![SearchRange { start: 2, end: 5 }],
            }],
            ..Default::default()
        };
        assert_eq!(search_lines(&resp), ["src/a.rs:12:  let x = 1; // a:b"]);
        assert!(search_lines(&SearchResponse::default()).is_empty());
    }
}
