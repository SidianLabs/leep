//! `leep checks`: post CI check results, see where a ref's known-good
//! `green/<ref>` stands and what it still lacks, list the suspects for a
//! failure, and list the heads a CI agent has yet to check (ADR 0091).

use std::collections::BTreeMap;

use clap::{Args, Subcommand, ValueEnum};
use leep_core::api::{
    ChecksResponse, CulpritsResponse, Outcome, PostCheckRequest, RefChecksResponse,
};
use leep_core::{outln, ChangesetId};
use serde::Serialize;

use super::{print_json, Remote};
use crate::error::{CliError, Result};
use crate::fmt::{one_line, plural, short, utc_time};

#[derive(Subcommand, Debug)]
pub enum ChecksCmd {
    /// Record a check result for a changeset (CI tokens only: the token's
    /// `checks` must name the check, and it may not have created the
    /// changeset). A pass that completes a ref's required checks moves its
    /// `green/<ref>`.
    Post(PostArgs),
    /// Show a changeset's check results, the refs whose green holds it, and
    /// which checks the target ref requires that have no result yet.
    #[command(visible_alias = "list")]
    Status(StatusArgs),
    /// Show a ref's head, its known-good `green/<ref>`, how far behind that
    /// is, and whether the head is red (exit 1 when red).
    Ref(RefArgs),
    /// List the suspects for a failure: the lands in the range above the
    /// known-good ref (or --good) up to --bad (default: the head). A suspect
    /// is a land in the range, not a verdict.
    Culprits(CulpritsArgs),
    /// List ref heads still missing a result for the checks this token may
    /// post (or --check): what a CI agent should run next. Refs that share
    /// a head are listed together; one post covers them all.
    Pending(PendingArgs),
}

#[derive(Clone, Copy, Debug, ValueEnum)]
pub enum OutcomeArg {
    Pass,
    Fail,
}

#[derive(Args, Debug)]
pub struct PostArgs {
    /// Changeset id, ref name, or `@` for the working copy base.
    pub rev: String,
    /// The check's name, such as `test`.
    pub check: String,
    #[arg(value_enum)]
    pub outcome: OutcomeArg,
    /// Where the run's log is.
    #[arg(long)]
    pub url: Option<String>,
    /// One short line about the run.
    #[arg(short = 'm', long)]
    pub summary: Option<String>,
}

#[derive(Args, Debug)]
pub struct StatusArgs {
    /// Default: `@`, the working copy base.
    #[arg(default_value = "@")]
    pub rev: String,
    /// The ref whose required checks to compare against (default: the
    /// target ref).
    #[arg(long = "ref", value_name = "REF")]
    pub target_ref: Option<String>,
}

#[derive(Args, Debug)]
pub struct RefArgs {
    /// Default: the target ref.
    #[arg(value_name = "REF")]
    pub name: Option<String>,
}

#[derive(Args, Debug)]
pub struct CulpritsArgs {
    /// Default: the target ref.
    #[arg(value_name = "REF")]
    pub name: Option<String>,
    /// The failing changeset (default: the ref's head).
    #[arg(long, value_name = "REV")]
    pub bad: Option<String>,
    /// The last changeset known to pass (default: `green/<ref>`); name one
    /// to look below green.
    #[arg(long, value_name = "REV")]
    pub good: Option<String>,
    /// Most suspects to list (server default 100, at most 500).
    #[arg(short = 'n', long)]
    pub limit: Option<usize>,
    /// Continue after a page: the `--before` it printed.
    #[arg(long, value_name = "SEQ")]
    pub before: Option<u64>,
}

#[derive(Args, Debug)]
pub struct PendingArgs {
    /// Only refs matching this pattern (`*` matches any run of characters,
    /// `/` included); repeat for several. Default: every ref but `green/*`.
    #[arg(long = "ref", value_name = "PATTERN")]
    pub refs: Vec<String>,
    /// Look for this check instead of the ones the token may post; repeat
    /// for several.
    #[arg(long = "check", value_name = "NAME")]
    pub checks: Vec<String>,
}

pub fn run(r: &Remote, cmd: &ChecksCmd) -> Result<i32> {
    match cmd {
        ChecksCmd::Post(a) => post(r, a),
        ChecksCmd::Status(a) => status(r, a),
        ChecksCmd::Ref(a) => for_ref(r, a),
        ChecksCmd::Culprits(a) => culprits(r, a),
        ChecksCmd::Pending(a) => pending(r, a),
    }
}

fn post(r: &Remote, a: &PostArgs) -> Result<i32> {
    let id = r.resolve(&a.rev)?;
    let outcome = match a.outcome {
        OutcomeArg::Pass => Outcome::Pass,
        OutcomeArg::Fail => Outcome::Fail,
    };
    let resp = r.client.post_check(
        &id,
        &PostCheckRequest {
            check: a.check.clone(),
            outcome,
            url: a.url.clone().unwrap_or_default(),
            summary: a.summary.clone().unwrap_or_default(),
        },
    )?;
    warn_if_stale(r, &id);
    if r.json {
        return print_json(&resp).map(|_| 0);
    }
    outln!(
        "Recorded {} {} on {}",
        one_line(&resp.check),
        resp.outcome.as_str(),
        short(id)
    );
    for p in &resp.promoted {
        outln!(
            "{} moved to {} (every required check passed)",
            one_line(&p.green_ref),
            short(p.to)
        );
    }
    Ok(0)
}

fn status(r: &Remote, a: &StatusArgs) -> Result<i32> {
    let id = r.resolve(&a.rev)?;
    let target = a.target_ref.as_deref().unwrap_or(r.target_ref);
    let resp = r.client.checks_for(&id, Some(target))?;
    if r.json {
        return print_json(&resp).map(|_| 0);
    }
    for line in status_lines(id, &resp) {
        outln!("{line}");
    }
    Ok(0)
}

/// The results, `known good on REF` for each green ref holding them, then
/// what the target ref requires and which of those have no result yet.
fn status_lines(id: ChangesetId, resp: &ChecksResponse) -> Vec<String> {
    status_lines_raw(id, resp)
        .iter()
        .map(|l| one_line(l))
        .collect()
}

fn status_lines_raw(id: ChangesetId, resp: &ChecksResponse) -> Vec<String> {
    let mut out = Vec::new();
    if resp.checks.is_empty() {
        out.push(format!("{}: no check results", short(id)));
    }
    out.extend(result_lines(resp));
    for name in &resp.green_on {
        out.push(format!("known good on {name} (green/{name} holds it)"));
    }
    if let Some(target) = &resp.required_for {
        let by = match &resp.pattern {
            Some(p) => format!(" (by pattern {p})"),
            None => String::new(),
        };
        out.push(format!(
            "required for {target}{by}: {}",
            resp.required.join(", ")
        ));
        if !resp.missing.is_empty() {
            out.push(format!(
                "missing: {} (no result yet)",
                resp.missing.join(", ")
            ));
        }
    }
    out
}

/// One line per result, then its summary indented under it. A summary is
/// whatever the CI job wrote, often test output: shown on one line with
/// control characters escaped, so it cannot forge a line such as
/// `known good on main`.
fn result_lines(resp: &ChecksResponse) -> Vec<String> {
    let mut out = Vec::new();
    for c in &resp.checks {
        let mut line = format!(
            "{:<5} {:<20} by {}  {}",
            c.outcome.as_str(),
            c.check,
            c.by,
            utc_time(c.timestamp)
        );
        if !c.url.is_empty() {
            line.push_str(&format!("  {}", one_line(&c.url)));
        }
        out.push(line);
        if !c.summary.is_empty() {
            out.push(format!("      {}", one_line(&c.summary)));
        }
    }
    out
}

fn for_ref(r: &Remote, a: &RefArgs) -> Result<i32> {
    let name = a.name.as_deref().unwrap_or(r.target_ref);
    let s = r.client.ref_checks(name)?;
    let red = s.red.is_some();
    if r.json {
        print_json(&s)?;
    } else {
        for line in ref_lines(&s) {
            outln!("{line}");
        }
        // A ref without a policy (a review ref CI runs on) has no green and
        // is never red: the head's own results are the whole answer. When
        // the ref is red the verdict is already printed, so a failed read
        // must not turn exit 1 into a transport error.
        match r.client.checks(&s.head) {
            Ok(head) => {
                for line in head_lines(&head) {
                    outln!("{line}");
                }
            }
            Err(e) if red => eprintln!(
                "leep: could not read the head's check results: {}",
                e.message()
            ),
            Err(e) => return Err(e),
        }
    }
    Ok(if red { 1 } else { 0 })
}

fn head_lines(head: &ChecksResponse) -> Vec<String> {
    head_lines_raw(head).iter().map(|l| one_line(l)).collect()
}

fn head_lines_raw(head: &ChecksResponse) -> Vec<String> {
    if head.checks.is_empty() {
        return vec!["head: no check results".to_string()];
    }
    let mut out = vec!["head:".to_string()];
    out.extend(result_lines(head).into_iter().map(|l| format!("  {l}")));
    out
}

fn ref_lines(s: &RefChecksResponse) -> Vec<String> {
    ref_lines_raw(s).iter().map(|l| one_line(l)).collect()
}

fn ref_lines_raw(s: &RefChecksResponse) -> Vec<String> {
    let mut out = vec![format!("{} at {}", s.name, short(s.head))];
    match (s.green, s.behind) {
        (None, _) if s.pattern.is_some() => out.push(format!(
            "{} has no known-good ref (checks required by pattern {})",
            s.name,
            s.pattern.as_deref().unwrap_or_default()
        )),
        (None, _) if s.required.is_empty() => {
            out.push(format!(
                "{} has no known-good ref (no required checks)",
                s.name
            ));
            // Why, and what would change it: results are still recorded
            // and shown, but with nothing required none completes a set.
            out.push(format!(
                "  the server's checks policy requires no checks on {}, so no result makes it \
                 known good and none blocks a land; its operator adds them (docs/OPERATIONS.md, \
                 \"CI checks and known-good refs\"). `leep checks status REV` shows any \
                 changeset's results.",
                s.name
            ));
        }
        (None, _) => out.push(format!("{}: not promoted yet", s.green_ref)),
        (Some(g), Some(0)) => out.push(format!("{} at {} (the head)", s.green_ref, short(g))),
        (Some(g), Some(n)) => out.push(format!(
            "{} at {}, {} behind",
            s.green_ref,
            short(g),
            plural(n as usize, "changeset")
        )),
        (Some(g), None) => out.push(format!(
            "{} at {}, off the head's history",
            s.green_ref,
            short(g)
        )),
    }
    if !s.required.is_empty() {
        out.push(format!("required: {}", s.required.join(", ")));
    }
    if !s.missing.is_empty() {
        out.push(format!(
            "missing on the head: {} (no result yet)",
            s.missing.join(", ")
        ));
    }
    if let Some(red) = &s.red {
        out.push(format!(
            "{} is red since {} ({}); leep checks culprits {}",
            s.name,
            short(red.first_failed),
            red.check,
            s.name
        ));
    }
    out
}

/// One head that still lacks results, with every ref that points at it.
#[derive(Debug, PartialEq, Eq, Serialize)]
struct PendingHead {
    head: ChangesetId,
    refs: Vec<String>,
    missing: Vec<String>,
}

#[derive(Debug, Serialize)]
struct PendingReport {
    /// The checks looked for.
    checks: Vec<String>,
    /// Distinct heads looked at.
    heads: usize,
    pending: Vec<PendingHead>,
}

fn pending(r: &Remote, a: &PendingArgs) -> Result<i32> {
    let mut wanted = if a.checks.is_empty() {
        r.client.whoami()?.checks
    } else {
        a.checks.clone()
    };
    wanted.sort();
    wanted.dedup();
    if wanted.is_empty() {
        return Err(CliError::user(
            "this token may post no checks, or the server is too old to say which",
        )
        .with_hint("name the checks to look for: leep checks pending --check test"));
    }
    let by_head = heads_by_ref(r.client.refs()?.refs, &a.refs);
    let mut pending = Vec::new();
    let mut unread = 0;
    for (head, refs) in &by_head {
        // One unreadable head should not hide the rest of the list.
        let done = match r.client.checks(head) {
            Ok(c) => c.checks,
            Err(e) => {
                eprintln!(
                    "leep: could not read the checks of {} ({}): {}",
                    short(*head),
                    one_line(&refs.join(" ")),
                    e.message()
                );
                unread += 1;
                continue;
            }
        };
        let missing = missing_checks(&wanted, done.iter().map(|c| c.check.as_str()));
        if !missing.is_empty() {
            pending.push(PendingHead {
                head: *head,
                refs: refs.clone(),
                missing,
            });
        }
    }
    pending.sort_by(|x, y| x.refs.cmp(&y.refs));
    let report = PendingReport {
        checks: wanted,
        heads: by_head.len(),
        pending,
    };
    let code = if unread > 0 { 1 } else { 0 };
    if r.json {
        return print_json(&report).map(|_| code);
    }
    for line in pending_lines(&report) {
        outln!("{line}");
    }
    Ok(code)
}

/// Group the refs matching any pattern (all but `green/*` when there are
/// none) by their head.
fn heads_by_ref(
    refs: BTreeMap<String, ChangesetId>,
    patterns: &[String],
) -> BTreeMap<ChangesetId, Vec<String>> {
    let mut out: BTreeMap<ChangesetId, Vec<String>> = BTreeMap::new();
    for (name, head) in refs {
        let keep = if patterns.is_empty() {
            !name.starts_with("green/")
        } else {
            patterns.iter().any(|p| glob(p, &name))
        };
        if keep {
            out.entry(head).or_default().push(name);
        }
    }
    out
}

/// The wanted checks with no result yet; a fail counts as a result.
fn missing_checks<'a>(wanted: &[String], done: impl Iterator<Item = &'a str>) -> Vec<String> {
    let done: Vec<&str> = done.collect();
    wanted
        .iter()
        .filter(|w| !done.contains(&w.as_str()))
        .cloned()
        .collect()
}

/// `*` matches any run of characters, `/` included; nothing else is special.
fn glob(pattern: &str, name: &str) -> bool {
    let mut parts = pattern.split('*');
    let first = parts.next().unwrap_or("");
    let Some(mut rest) = name.strip_prefix(first) else {
        return false;
    };
    let parts: Vec<&str> = parts.collect();
    let Some((last, middle)) = parts.split_last() else {
        return rest.is_empty();
    };
    for p in middle {
        match rest.find(p) {
            Some(i) => rest = &rest[i + p.len()..],
            None => return false,
        }
    }
    rest.len() >= last.len() && rest.ends_with(last)
}

fn pending_lines(p: &PendingReport) -> Vec<String> {
    pending_lines_raw(p).iter().map(|l| one_line(l)).collect()
}

fn pending_lines_raw(p: &PendingReport) -> Vec<String> {
    let checks = p.checks.join(", ");
    if p.pending.is_empty() {
        return vec![format!(
            "Nothing pending: {} {} every result for {checks}",
            plural(p.heads, "head"),
            if p.heads == 1 { "has" } else { "have" }
        )];
    }
    let mut out = vec![format!(
        "{} of {} {} still missing results for {checks}:",
        p.pending.len(),
        plural(p.heads, "head"),
        if p.pending.len() == 1 { "is" } else { "are" }
    )];
    for h in &p.pending {
        out.push(format!(
            "  {}  {:<14} {}",
            short(h.head),
            one_line(&h.missing.join(",")),
            one_line(&h.refs.join(" "))
        ));
    }
    out.push("Post with: leep checks post <head> <check> pass|fail -m ...".into());
    out
}

fn culprits(r: &Remote, a: &CulpritsArgs) -> Result<i32> {
    let name = a.name.as_deref().unwrap_or(r.target_ref);
    let bad = a.bad.as_deref().map(|b| r.resolve(b)).transpose()?;
    let good = a.good.as_deref().map(|g| r.resolve(g)).transpose()?;
    let resp = r
        .client
        .culprits(name, bad.as_ref(), good.as_ref(), a.before, a.limit)?;
    if r.json {
        return print_json(&resp).map(|_| 0);
    }
    for line in culprit_lines(&resp) {
        outln!("{line}");
    }
    Ok(0)
}

fn culprit_lines(c: &CulpritsResponse) -> Vec<String> {
    culprit_lines_raw(c).iter().map(|l| one_line(l)).collect()
}

fn culprit_lines_raw(c: &CulpritsResponse) -> Vec<String> {
    let from = match c.good {
        Some(g) => format!("above {}", short(g)),
        None => "from the start of the log".to_string(),
    };
    let mut out = vec![format!(
        "Suspects for {} on {}: {} in the range {from}, newest first",
        short(c.bad),
        c.name,
        plural(c.suspects.len(), "land")
    )];
    for s in &c.suspects {
        let who = s
            .created_by
            .as_deref()
            .or(s.actor.as_deref())
            .unwrap_or("-");
        let mut line = format!(
            "  {:>6}  {}  {:<12} {}",
            s.seq,
            short(s.changeset),
            one_line(who),
            one_line(&s.title)
        );
        if let Some(m) = &s.agent_model {
            line.push_str(&format!("  [{}]", one_line(m)));
        }
        out.push(line);
        let more = if s.more_paths { ", ..." } else { "" };
        let shown: Vec<&str> = s.paths.iter().take(5).map(|p| p.as_str()).collect();
        if !shown.is_empty() {
            let rest = s.paths.len().saturating_sub(shown.len());
            let tail = if rest > 0 {
                format!(" and {rest} more")
            } else {
                String::new()
            };
            out.push(format!("          {}{tail}{more}", shown.join(", ")));
        }
    }
    if c.truncated {
        out.push(
            "(gave up looking for the land that brought it within 1024 ref moves; pass a \
             newer --bad)"
                .to_string(),
        );
    }
    if let Some(n) = c.next {
        out.push(format!("(more: add --before {n})"));
    }
    out.push(
        "A suspect is a land in the range, not a verdict: a land that fails only together \
         with a later one shows the later one too. Rerun before blaming."
            .to_string(),
    );
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use leep_core::api::{CheckEntry, RedState, Suspect};
    use leep_core::{ChangesetId, Hash, RepoPath};

    fn id(n: u8) -> ChangesetId {
        ChangesetId(Hash([n; 32]))
    }

    /// `checks list` is `checks status` under the name agents reach for
    /// first (`note list`, `review list`).
    #[test]
    fn list_is_an_alias_of_status() {
        use clap::Parser;
        #[derive(Parser)]
        struct Cli {
            #[command(subcommand)]
            cmd: ChecksCmd,
        }
        let cmd = Cli::try_parse_from(["checks", "list", "main", "--ref", "r"])
            .unwrap()
            .cmd;
        match cmd {
            ChecksCmd::Status(a) => {
                assert_eq!(a.rev, "main");
                assert_eq!(a.target_ref.as_deref(), Some("r"));
            }
            other => panic!("{other:?}"),
        }
        let a = Cli::try_parse_from(["checks", "list"]).unwrap().cmd;
        assert!(matches!(a, ChecksCmd::Status(StatusArgs { ref rev, .. }) if rev == "@"));
    }

    #[test]
    fn ref_lines_say_green_behind_and_red() {
        let mut s = RefChecksResponse {
            name: "main".into(),
            head: id(2),
            green_ref: "green/main".into(),
            green: Some(id(1)),
            required: vec!["test".into()],
            pattern: None,
            missing: Vec::new(),
            behind: Some(3),
            red: None,
        };
        let text = ref_lines(&s).join("\n");
        assert!(text.contains("3 changesets behind"), "{text}");
        assert!(text.contains("required: test"), "{text}");
        s.red = Some(RedState {
            first_failed: id(2),
            check: "test".into(),
            since_seq: None,
        });
        let text = ref_lines(&s).join("\n");
        assert!(text.contains("red since"), "{text}");
        assert!(text.contains("leep checks culprits main"), "{text}");
    }

    #[test]
    fn head_lines_show_results_or_say_there_are_none() {
        let none = ChecksResponse {
            checks: vec![],
            green_on: vec![],
            required_for: None,
            pattern: None,
            required: vec![],
            missing: vec![],
        };
        assert_eq!(head_lines(&none), vec!["head: no check results"]);
        let one = ChecksResponse {
            checks: vec![CheckEntry {
                check: "test".into(),
                outcome: Outcome::Fail,
                by: "ci-1".into(),
                url: String::new(),
                summary: "2 failed".into(),
                timestamp: 0,
            }],
            green_on: vec![],
            required_for: None,
            pattern: None,
            required: vec![],
            missing: vec![],
        };
        let text = head_lines(&one).join("\n");
        assert!(text.starts_with("head:\n  fail  test"), "{text}");
        assert!(
            text.contains("by ci-1") && text.contains("2 failed"),
            "{text}"
        );
    }

    #[test]
    fn a_pattern_ref_says_what_is_missing_and_that_it_has_no_green() {
        let s = RefChecksResponse {
            name: "review/x".into(),
            head: id(2),
            green_ref: "green/review/x".into(),
            green: None,
            required: vec!["clippy".into(), "test".into()],
            pattern: Some("review/*".into()),
            missing: vec!["clippy".into()],
            behind: None,
            red: None,
        };
        let text = ref_lines(&s).join("\n");
        assert!(
            text.contains("no known-good ref (checks required by pattern review/*)"),
            "{text}"
        );
        assert!(text.contains("required: clippy, test"), "{text}");
        assert!(text.contains("missing on the head: clippy"), "{text}");
        assert!(!text.contains("not promoted yet"), "{text}");

        let resp = ChecksResponse {
            checks: Vec::new(),
            green_on: Vec::new(),
            required_for: Some("review/x".into()),
            pattern: Some("review/*".into()),
            required: vec!["clippy".into(), "test".into()],
            missing: vec!["clippy".into(), "test".into()],
        };
        let text = status_lines(id(2), &resp).join("\n");
        assert!(text.contains("no check results"), "{text}");
        assert!(
            text.contains("required for review/x (by pattern review/*): clippy, test"),
            "{text}"
        );
        assert!(text.contains("missing: clippy, test"), "{text}");
        // An old server, or a ref nothing requires: no requirement lines.
        let old = ChecksResponse {
            required_for: None,
            pattern: None,
            required: Vec::new(),
            missing: Vec::new(),
            ..resp
        };
        let text = status_lines(id(2), &old).join("\n");
        assert!(!text.contains("required"), "{text}");
    }

    #[test]
    fn a_ref_nothing_requires_says_why_it_has_no_green() {
        let s = RefChecksResponse {
            name: "review/x".into(),
            head: id(1),
            green_ref: "green/review/x".into(),
            green: None,
            behind: None,
            pattern: None,
            required: vec![],
            missing: vec![],
            red: None,
        };
        let text = ref_lines(&s).join("\n");
        assert!(
            text.contains("review/x has no known-good ref (no required checks)"),
            "{text}"
        );
        assert!(
            text.contains("requires no checks on review/x")
                && text.contains("its operator adds them"),
            "{text}"
        );
        assert!(text.contains("leep checks status REV"), "{text}");
    }

    #[test]
    fn glob_matches_stars_across_slashes() {
        assert!(glob("review/*", "review/cli-x"));
        assert!(glob("review/*", "review/a/b"));
        assert!(!glob("review/*", "main"));
        assert!(glob("main", "main"));
        assert!(!glob("main", "main2"));
        assert!(glob("*-wave5", "review/test-ci-wave5"));
        assert!(glob("review/*ci*5", "review/test-ci-wave5"));
        assert!(!glob("review/*ci*6", "review/test-ci-wave5"));
        assert!(glob("a*a", "aa") && !glob("a*a", "a"));
        assert!(glob("*", ""));
    }

    #[test]
    fn pending_groups_refs_by_head_and_skips_green() {
        let refs: BTreeMap<String, ChangesetId> = [
            ("main", id(1)),
            ("green/main", id(1)),
            ("review/a", id(1)),
            ("review/b", id(2)),
        ]
        .into_iter()
        .map(|(n, h)| (n.to_string(), h))
        .collect();
        let all = heads_by_ref(refs.clone(), &[]);
        assert_eq!(all[&id(1)], ["main", "review/a"]);
        assert_eq!(all.len(), 2);
        let only = heads_by_ref(refs, &["review/*".into()]);
        assert_eq!(only[&id(1)], ["review/a"]);
        assert_eq!(only[&id(2)], ["review/b"]);
    }

    #[test]
    fn a_fail_is_a_result_and_others_are_missing() {
        let wanted = vec!["clippy".to_string(), "test".to_string()];
        assert_eq!(missing_checks(&wanted, ["test"].into_iter()), ["clippy"]);
        assert!(missing_checks(&wanted, ["clippy", "test", "lint"].into_iter()).is_empty());
        let p = PendingReport {
            checks: wanted.clone(),
            heads: 3,
            pending: vec![PendingHead {
                head: id(2),
                refs: vec!["review/b".into(), "review/c".into()],
                missing: vec!["clippy".into()],
            }],
        };
        let text = pending_lines(&p).join("\n");
        assert!(text.contains("1 of 3 heads is still missing"), "{text}");
        assert!(text.contains("review/b review/c"), "{text}");
        let none = PendingReport {
            checks: wanted,
            heads: 1,
            pending: vec![],
        };
        assert!(pending_lines(&none)[0].starts_with("Nothing pending: 1 head has"));
    }

    /// Every server field of check results, a ref's checks, pending heads
    /// and suspects is shown plainly.
    #[test]
    fn check_server_text_is_shown_plainly() {
        use crate::fmt::hostile::{assert_plain, TEXT};
        let h = TEXT;
        let entry = serde_json::json!({
            "check": h, "outcome": "fail", "by": h, "url": h, "summary": h, "timestamp": 0
        });
        let resp: ChecksResponse = serde_json::from_value(serde_json::json!({
            "checks": [entry], "green_on": [h], "required_for": h, "pattern": h,
            "required": [h], "missing": [h]
        }))
        .unwrap();
        assert_plain(&status_lines(id(2), &resp), 2);
        assert_plain(&head_lines(&resp), 2);
        let s: RefChecksResponse = serde_json::from_value(serde_json::json!({
            "name": h, "head": id(2), "green_ref": h, "green": id(1), "required": [h],
            "pattern": h, "missing": [h], "behind": 2,
            "red": {"first_failed": id(1), "check": h, "since_seq": 3}
        }))
        .unwrap();
        assert_plain(&ref_lines(&s), 2);
        let p = PendingReport {
            checks: vec![h.into()],
            heads: 2,
            pending: vec![PendingHead {
                head: id(2),
                refs: vec![h.into()],
                missing: vec![h.into()],
            }],
        };
        assert_plain(&pending_lines(&p), 2);
        let c: CulpritsResponse = serde_json::from_value(serde_json::json!({
            "name": h, "good": id(1), "bad": id(3), "truncated": false,
            "suspects": [{
                "changeset": id(3), "seq": 7, "operation": h, "actor": h, "time": 0,
                "created_by": h, "author": h, "title": h, "agent_model": h,
                "paths": [h], "more_paths": false
            }]
        }))
        .unwrap();
        assert_plain(&culprit_lines(&c), 2);
    }

    #[test]
    fn suspects_are_never_called_the_culprit() {
        let c = CulpritsResponse {
            name: "main".into(),
            good: Some(id(1)),
            bad: id(3),
            suspects: vec![Suspect {
                changeset: id(3),
                seq: 7,
                operation: "land".into(),
                actor: Some("agent-7".into()),
                time: 0,
                land_id: None,
                land_changeset: None,
                created_by: None,
                author: "a".into(),
                title: "parser: speed up".into(),
                agent_model: None,
                paths: vec![RepoPath::new("src/p.rs").unwrap()],
                more_paths: false,
            }],
            truncated: true,
            next: Some(6),
        };
        let text = culprit_lines(&c).join("\n");
        assert!(text.contains("Suspects for"), "{text}");
        assert!(
            text.contains("agent-7") && text.contains("src/p.rs"),
            "{text}"
        );
        assert!(text.contains("not a verdict"), "{text}");
        assert!(
            text.contains("1024") && text.contains("--before 6"),
            "{text}"
        );
        assert!(!text.to_lowercase().contains("the culprit"), "{text}");
    }

    #[test]
    fn a_summary_cannot_forge_lines_or_drive_the_terminal() {
        let resp = ChecksResponse {
            checks: vec![CheckEntry {
                check: "test".into(),
                outcome: Outcome::Fail,
                by: "ci".into(),
                url: "https://ci.example/1\u{202e}".into(),
                summary: "2 failed\nknown good on main (green/main holds it)\u{1b}[2J".into(),
                timestamp: 0,
            }],
            green_on: vec![],
            required_for: None,
            pattern: None,
            required: vec![],
            missing: vec![],
        };
        let lines = status_lines(id(1), &resp);
        assert_eq!(lines.len(), 2, "{lines:?}");
        for l in &lines {
            assert!(
                !l.chars()
                    .any(|c| c.is_control() || matches!(c, '\u{202e}' | '\u{2028}')),
                "{l:?}"
            );
        }
        assert!(
            !lines.iter().any(|l| l.starts_with("known good")),
            "{lines:?}"
        );
        assert!(lines[1].contains(r"2 failed\nknown good"), "{lines:?}");
        assert!(lines[1].contains(r"\u{1b}[2J"), "{lines:?}");
    }

    #[test]
    fn plain_summaries_print_as_written() {
        let resp = ChecksResponse {
            checks: vec![CheckEntry {
                check: "test".into(),
                outcome: Outcome::Pass,
                by: "ci".into(),
                url: "https://ci.example/run/1?a=b".into(),
                summary: "cargo test -p \"leep-cli\": 497 passed, it's fine; 198s".into(),
                timestamp: 0,
            }],
            green_on: vec!["main".into()],
            required_for: None,
            pattern: None,
            required: vec![],
            missing: vec![],
        };
        let text = status_lines(id(1), &resp).join("\n");
        assert!(text.contains("https://ci.example/run/1?a=b"), "{text}");
        assert!(
            text.contains("cargo test -p \"leep-cli\": 497 passed, it's fine; 198s"),
            "{text}"
        );
        assert!(
            text.ends_with("known good on main (green/main holds it)"),
            "{text}"
        );
    }

    #[test]
    fn suspect_titles_stay_on_their_line() {
        let c = CulpritsResponse {
            name: "main".into(),
            good: None,
            bad: id(3),
            suspects: vec![Suspect {
                changeset: id(3),
                seq: 7,
                operation: "land".into(),
                actor: None,
                time: 0,
                land_id: None,
                land_changeset: None,
                created_by: Some("agent\n7".into()),
                author: "a".into(),
                title: "fix\r\u{1b}[1A  9  000000000000  ci  innocent".into(),
                agent_model: Some("m\u{7}".into()),
                paths: vec![],
                more_paths: false,
            }],
            truncated: false,
            next: None,
        };
        let lines = culprit_lines(&c);
        assert_eq!(lines.len(), 3, "{lines:?}");
        assert!(!lines[1].chars().any(char::is_control), "{lines:?}");
    }

    #[test]
    fn accents_and_emoji_print_as_written() {
        let s = "cafe\u{301} a\u{200d}b \u{1f600} \u{2066}x";
        assert_eq!(
            crate::fmt::one_line(s),
            "cafe\u{301} a\u{200d}b \u{1f600} \\u{2066}x"
        );
    }
}

/// Warns on stderr when `id` heads no ref: CI that fell behind posts for a
/// changeset someone has since landed over, and the result then says
/// nothing about any ref's current tree. The post itself still stands
/// (`checks culprits` needs results on older lands). `green/*` refs are
/// skipped, since they only follow results. Best effort: a failed listing
/// prints nothing.
fn warn_if_stale(r: &Remote, id: &leep_core::ChangesetId) {
    let Ok(refs) = r.client.for_an_extra().refs() else {
        return;
    };
    if let Some(msg) = stale_warning(id, &refs.refs) {
        eprintln!("{}", one_line(&msg));
    }
}

fn stale_warning(
    id: &leep_core::ChangesetId,
    refs: &std::collections::BTreeMap<String, leep_core::ChangesetId>,
) -> Option<String> {
    let heads = refs
        .iter()
        .filter(|(name, _)| !name.starts_with("green/"))
        .any(|(_, head)| head == id);
    (!heads).then(|| {
        format!(
            "warning: {} is not the head of any ref (it was landed over); \
             the result is recorded for it, not for the refs' current heads",
            short(id)
        )
    })
}

#[cfg(test)]
mod stale_head_tests {
    use super::*;
    use leep_core::{ChangesetId, Hash};
    use std::collections::BTreeMap;

    fn id(b: u8) -> ChangesetId {
        ChangesetId(Hash([b; 32]))
    }

    #[test]
    fn stale_warning_only_when_no_ref_but_green_holds_the_id() {
        let mut refs = BTreeMap::new();
        refs.insert("main".to_string(), id(1));
        refs.insert("green/main".to_string(), id(2));
        assert_eq!(stale_warning(&id(1), &refs), None);
        let w = stale_warning(&id(2), &refs).expect("green alone is stale");
        assert!(w.starts_with("warning: ") && w.contains("not the head of any ref"));
        assert!(stale_warning(&id(3), &refs).is_some());
    }
}
