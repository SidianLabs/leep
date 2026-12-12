//! `leep checks`: post CI check results, see where a ref's known-good
//! `green/<ref>` stands, and list the suspects for a failure (ADR 0091).

use clap::{Args, Subcommand, ValueEnum};
use leep_core::api::{
    ChecksResponse, CulpritsResponse, Outcome, PostCheckRequest, RefChecksResponse,
};
use leep_core::outln;
use leep_core::ChangesetId;

use super::{print_json, Remote};
use crate::error::Result;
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
    Status(StatusArgs),
    /// Show a ref's head, its known-good `green/<ref>`, how far behind that
    /// is, and whether the head is red (exit 1 when red).
    Ref(RefArgs),
    /// List the suspects for a failure: the lands in the range above the
    /// known-good ref (or --good) up to --bad (default: the head). A suspect
    /// is a land in the range, not a verdict.
    Culprits(CulpritsArgs),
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

pub fn run(r: &Remote, cmd: &ChecksCmd) -> Result<i32> {
    match cmd {
        ChecksCmd::Post(a) => post(r, a),
        ChecksCmd::Status(a) => status(r, a),
        ChecksCmd::Ref(a) => for_ref(r, a),
        ChecksCmd::Culprits(a) => culprits(r, a),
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
    if r.json {
        return print_json(&resp).map(|_| 0);
    }
    outln!(
        "Recorded {} {} on {}",
        resp.check,
        resp.outcome.as_str(),
        short(id)
    );
    for p in &resp.promoted {
        outln!(
            "{} moved to {} (every required check passed)",
            p.green_ref,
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
        // is never red: the head's own results are the whole answer.
        let head = r.client.checks(&s.head)?;
        for line in head_lines(&head) {
            outln!("{line}");
        }
    }
    Ok(if red { 1 } else { 0 })
}

fn head_lines(head: &ChecksResponse) -> Vec<String> {
    if head.checks.is_empty() {
        return vec!["head: no check results".to_string()];
    }
    let mut out = vec!["head:".to_string()];
    out.extend(result_lines(head).into_iter().map(|l| format!("  {l}")));
    out
}

fn ref_lines(s: &RefChecksResponse) -> Vec<String> {
    let mut out = vec![format!("{} at {}", s.name, short(s.head))];
    match (s.green, s.behind) {
        (None, _) if s.pattern.is_some() => out.push(format!(
            "{} has no known-good ref (checks required by pattern {})",
            s.name,
            s.pattern.as_deref().unwrap_or_default()
        )),
        (None, _) if s.required.is_empty() => out.push(format!(
            "{} has no known-good ref (no required checks)",
            s.name
        )),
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
