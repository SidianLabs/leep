//! GitHub pull requests and checks for mirrored refs (ADR 0114), beside the review sync of ADR 0063 in `github.rs`.
//!
//! - `--github-pulls`: each prefix ref the mirror has pushed gets a pull
//!   request into `--github-pull-base`, titled and described from the ref's
//!   unlanded changesets and kept up to date as the ref moves. It is closed
//!   with a comment once the ref's head is landed on a configured ref, or
//!   when the ref is deleted in Leep. Only pull requests whose body carries
//!   the mirror's marker are edited or closed; one a person opened is left
//!   alone. One a person closed is not opened again until the ref moves.
//! - `--github-checks`: the latest check run per name and commit status per
//!   context on each commit the mirror pushed are posted as Leep checks on
//!   the changeset that commit is, named `--github-check-prefix` + the
//!   GitHub name, so a Leep checks policy can name GitHub CI.
//!
//! Like the review sync, nothing here is remembered between runs: each
//! poll compares GitHub with Leep and acts on the difference, so a crash
//! anywhere is mended by the next poll. A ref is not asked about at every
//! poll, though: see `pace.rs`.

use std::time::{Duration, Instant};

use anyhow::Result;
use gix::ObjectId;
use leep_core::api::PostCheckRequest;
use leep_core::check::{self, Outcome};
use leep_core::ChangesetId;

use super::github::{leep_check_name, GhCheckState, GitHubConfig, NewPull, Pull};
use super::pace::Pace;
use super::{log, CheckPost, Mirror};

/// How long a result the server refused is left before trying again
/// (a token reload may have granted it meanwhile).
const REFUSED_RETRY: Duration = Duration::from_secs(600);
/// Changesets listed in a pull request body.
const LISTED: usize = 50;
/// GitHub refuses bodies over 65536 characters.
const MAX_BODY: usize = 60_000;

/// The line that marks a pull request as the mirror's, for `leep_ref`.
pub fn marker(leep_ref: &str) -> String {
    format!("<!-- leep-mirror ref={leep_ref} -->")
}

fn owned(pull: &Pull, leep_ref: &str) -> bool {
    pull.body.contains(&marker(leep_ref))
}

fn subject(message: &str) -> &str {
    message.lines().next().unwrap_or("").trim()
}

fn cut(s: &str, max: usize) -> String {
    if s.len() <= max {
        return s.to_string();
    }
    let mut end = max;
    while !s.is_char_boundary(end) {
        end -= 1;
    }
    s[..end].to_string()
}

impl Mirror<'_> {
    fn branch_of(&self, i: usize) -> String {
        let git = &self.refs[i].spec.git;
        git.strip_prefix("refs/heads/").unwrap_or(git).to_string()
    }

    /// The ref's unlanded stack, newest first: its first-parent chain down
    /// to where it joins `base` (a branch name), when `base` is a mirrored
    /// ref; just the head otherwise.
    fn stack_over(&self, l: ChangesetId, base: &str) -> Result<Vec<ChangesetId>> {
        let base_git = format!("refs/heads/{base}");
        let Some(b) = self
            .refs
            .iter()
            .find(|r| r.configured && r.spec.git == base_git)
            .and_then(|r| r.leep)
        else {
            return Ok(vec![l]);
        };
        let Some(join) = self.leep.merge_base(l, b)? else {
            return Ok(vec![l]);
        };
        let mut stack = Vec::new();
        let mut cur = l;
        while cur != join && stack.len() < 1024 {
            stack.push(cur);
            let cs = self.leep.changeset(&cur)?;
            let Some(p) = cs.parents.first() else { break };
            cur = *p;
        }
        Ok(stack)
    }

    /// Title and body of the pull request for `leep_ref` over `stack`
    /// (newest first, not empty): the oldest changeset's subject, its
    /// message body, and the stack, oldest first.
    fn pull_text(&self, leep_ref: &str, stack: &[ChangesetId]) -> Result<(String, String)> {
        let oldest = self.leep.changeset(stack.last().expect("not empty"))?;
        let title = cut(subject(&oldest.message), 256);
        let mut body = String::new();
        let rest = oldest
            .message
            .split_once('\n')
            .map_or("", |(_, r)| r)
            .trim();
        if !rest.is_empty() {
            body.push_str(rest);
            body.push_str("\n\n");
        }
        body.push_str(&format!("### Changesets in Leep ref `{leep_ref}`\n\n"));
        for id in stack.iter().rev().take(LISTED) {
            let cs = self.leep.changeset(id)?;
            let short: String = id.to_string().chars().take(12).collect();
            body.push_str(&format!(
                "- `{short}` {} ({})\n",
                subject(&cs.message),
                cs.author
            ));
        }
        if stack.len() > LISTED {
            body.push_str(&format!("- and {} more\n", stack.len() - LISTED));
        }
        body = cut(&body, MAX_BODY);
        body.push_str(&format!(
            "\nMirrored from Leep by leep-git mirror. Land it in Leep, not on GitHub: this \
             pull request is closed when `{leep_ref}` is landed or deleted in Leep.\n\n{}\n",
            marker(leep_ref)
        ));
        Ok((title, body))
    }

    /// Is `l` landed on a configured ref? Asked again only when `l` or a
    /// configured ref moves.
    fn landed_memo(&mut self, i: usize, l: ChangesetId) -> Result<bool> {
        let heads: Vec<ChangesetId> = self
            .refs
            .iter()
            .filter(|r| r.configured && !r.spec.is_tag())
            .filter_map(|r| r.leep)
            .collect();
        if let Some((v, h, landed)) = &self.refs[i].landed_memo {
            if *v == l && *h == heads {
                return Ok(*landed);
            }
        }
        let landed = self.landed_elsewhere(l)?;
        self.refs[i].landed_memo = Some((l, heads, landed));
        Ok(landed)
    }

    /// Open, update or close the pull request of every pushed prefix ref.
    pub(super) fn sync_github_pulls(&mut self) {
        let Some(cfg) = self.cfg.github.clone() else {
            return;
        };
        if !cfg.pulls || self.github_paused() {
            return;
        }
        let now = Instant::now();
        for i in self.by_turn(|r| r.pull_pace.as_ref().map(|(_, p)| p.due_at())) {
            let r = &self.refs[i];
            if r.prefix.is_none() || r.bad_name.is_some() || r.forget {
                continue;
            }
            // Only once the branch holds exactly Leep's head.
            let (Some(l), Some(g)) = (r.leep, r.remote) else {
                continue;
            };
            if r.local != Some(g) {
                continue;
            }
            let mut pace = match self.refs[i].pull_pace.take() {
                Some((at, p)) if at == l => p,
                // There is nothing to wait for: the push is done.
                _ => Pace::at_once(cfg.first_wait, now),
            };
            let turn = pace.due(now)
                || (self.refs[i].owns_pull
                    && !pace.backing_off()
                    && self.landed_memo(i, l).unwrap_or(false));
            if turn {
                if self.github_paused() {
                    self.refs[i].pull_pace = Some((l, pace));
                    return;
                }
                match self.sync_pull(i, l, g, &cfg) {
                    Ok(()) => pace.done(now),
                    Err(e) => {
                        pace.pending(now);
                        self.count_error("github");
                        log(format!(
                            "{}: GitHub pull request: {e:#}",
                            self.refs[i].spec.leep
                        ));
                    }
                }
            }
            self.refs[i].pull_pace = Some((l, pace));
        }
    }

    fn sync_pull(
        &mut self,
        i: usize,
        l: ChangesetId,
        g: ObjectId,
        cfg: &GitHubConfig,
    ) -> Result<()> {
        let api = self.github.as_deref().expect("checked");
        let name = self.refs[i].spec.leep.clone();
        let branch = self.branch_of(i);
        let open = api.open_pull(&cfg.owner, &cfg.repo, &branch)?;
        self.refs[i].owns_pull = open.as_ref().is_some_and(|p| owned(p, &name));
        match open {
            Some(p) if owned(&p, &name) => {
                self.refs[i].st.pull_request = Some(p.number);
                if self.landed_memo(i, l)? {
                    let comment = format!(
                        "Landed in Leep: `{name}` at changeset `{l}` is on a mirrored ref. \
                         Closed by leep-git mirror."
                    );
                    let api = self.github.as_deref().expect("checked");
                    api.close_pull(&cfg.owner, &cfg.repo, p.number, &comment)?;
                    self.refs[i].st.github_pulls.closed += 1;
                    self.refs[i].st.pull_request = None;
                    self.refs[i].owns_pull = false;
                    log(format!("{name}: landed; closed pull request #{}", p.number));
                    return Ok(());
                }
                let stack = self.stack_over(l, &p.base_branch)?;
                if stack.is_empty() {
                    return Ok(());
                }
                let (title, body) = self.pull_text(&name, &stack)?;
                if p.title != title || p.body != body {
                    let api = self.github.as_deref().expect("checked");
                    api.update_pull(&cfg.owner, &cfg.repo, p.number, &title, &body)?;
                    self.refs[i].st.github_pulls.updated += 1;
                    log(format!("{name}: updated pull request #{}", p.number));
                }
            }
            // A person's pull request: theirs to keep up to date.
            Some(p) => self.refs[i].st.pull_request = Some(p.number),
            None => {
                self.refs[i].st.pull_request = None;
                let closed = api.closed_pulls(&cfg.owner, &cfg.repo, &branch)?;
                let sha = g.to_string();
                if closed.iter().any(|p| owned(p, &name) && p.head_sha == sha) {
                    // Closed by a person at this very commit, or by the
                    // mirror on landing: not reopened until the ref moves.
                    return Ok(());
                }
                if self.landed_memo(i, l)? {
                    return Ok(());
                }
                let stack = self.stack_over(l, &cfg.pull_base)?;
                if stack.is_empty() {
                    return Ok(());
                }
                let (title, body) = self.pull_text(&name, &stack)?;
                let new = NewPull {
                    branch,
                    base: cfg.pull_base.clone(),
                    title,
                    body,
                };
                let api = self.github.as_deref().expect("checked");
                let p = api.create_pull(&cfg.owner, &cfg.repo, &new)?;
                let r = &mut self.refs[i];
                r.st.github_pulls.opened += 1;
                r.st.pull_request = Some(p.number);
                r.owns_pull = true;
                log(format!(
                    "{name}: opened pull request #{} into {}",
                    p.number, cfg.pull_base
                ));
            }
        }
        Ok(())
    }

    /// The mirror's open pull request for a prefix ref about to be
    /// deleted on the remote. Errors are logged: deleting the branch goes
    /// ahead, and GitHub closes the pull request with it anyway.
    pub(super) fn pull_to_close(&mut self, i: usize) -> Option<u64> {
        let cfg = self.cfg.github.as_ref().filter(|c| c.pulls)?;
        let api = self.github.as_deref()?;
        self.refs[i].prefix.as_ref()?;
        let name = &self.refs[i].spec.leep;
        match api.open_pull(&cfg.owner, &cfg.repo, &self.branch_of(i)) {
            Ok(Some(p)) if owned(&p, name) => Some(p.number),
            Ok(_) => None,
            Err(e) => {
                self.count_error("github");
                log(format!("{name}: finding its pull request to close: {e:#}"));
                None
            }
        }
    }

    /// Close the pull request of a prefix ref deleted in Leep, saying
    /// whether its work was landed.
    pub(super) fn close_pull_of_deleted(&mut self, i: usize, number: u64, g: ObjectId) {
        let (Some(cfg), Some(_)) = (self.cfg.github.clone(), self.github.as_deref()) else {
            return;
        };
        let name = self.refs[i].spec.leep.clone();
        let landed = self
            .ex
            .map
            .leep(&g)
            .map(|(id, _)| id)
            .and_then(|id| self.landed_elsewhere(id).ok().filter(|l| *l).map(|_| id));
        let comment = match landed {
            Some(id) => format!(
                "Landed in Leep (changeset `{id}`), and the Leep ref `{name}` was deleted. \
                 Closed by leep-git mirror."
            ),
            None => format!(
                "The Leep ref `{name}` was deleted without landing. Closed by leep-git mirror."
            ),
        };
        let api = self.github.as_deref().expect("checked");
        match api.close_pull(&cfg.owner, &cfg.repo, number, &comment) {
            Ok(()) => {
                self.refs[i].st.github_pulls.closed += 1;
                log(format!(
                    "{name}: deleted in Leep; closed pull request #{number}"
                ));
            }
            Err(e) => {
                self.count_error("github");
                log(format!("{name}: closing pull request #{number}: {e:#}"));
            }
        }
    }

    /// Post the GitHub checks of every pushed commit to its changeset.
    pub(super) fn sync_github_checks(&mut self) {
        let Some(cfg) = self.cfg.github.clone() else {
            return;
        };
        if !cfg.checks || self.github_paused() {
            return;
        }
        let now = Instant::now();
        for i in self.by_turn(|r| r.check_pace.as_ref().map(|(_, p)| p.due_at())) {
            let r = &self.refs[i];
            if r.spec.is_tag() || r.bad_name.is_some() || r.forget {
                continue;
            }
            let (Some(l), Some(g)) = (r.leep, r.remote) else {
                continue;
            };
            if r.local != Some(g) {
                continue;
            }
            let mut pace = match self.refs[i].check_pace.take() {
                Some((at, p)) if at == g => p,
                _ => Pace::new(cfg.first_wait, now),
            };
            if pace.due(now) {
                if self.github_paused() {
                    self.refs[i].check_pace = Some((g, pace));
                    return;
                }
                match self.sync_commit_checks(i, l, g, &cfg) {
                    Ok(Seen::Finished) => pace.settled(now),
                    // No CI here, most likely.
                    Ok(Seen::Nothing) if pace.patient() => pace.settled(now),
                    Ok(Seen::Nothing | Seen::Running) => pace.pending(now),
                    Err(e) => {
                        pace.pending(now);
                        self.count_error("github");
                        log(format!("{}: GitHub checks: {e:#}", self.refs[i].spec.leep));
                    }
                }
            }
            self.refs[i].check_pace = Some((g, pace));
        }
    }

    /// The refs' indexes, the one that has waited longest first, so a spent
    /// budget does not always cut off the same refs. Refs with no turn yet
    /// come first.
    fn by_turn(&self, due: impl Fn(&super::Tracked) -> Option<Instant>) -> Vec<usize> {
        let mut order: Vec<usize> = (0..self.refs.len()).collect();
        order.sort_by_key(|&i| due(&self.refs[i]));
        order
    }

    /// Is GitHub out of reach for now: not configured, or no request left?
    /// A pause is logged once.
    pub(super) fn github_paused(&mut self) -> bool {
        let Some(api) = self.github.as_deref() else {
            return true;
        };
        let wait = api.paused();
        if let (Some(d), false) = (wait, self.github_pause_told) {
            log(format!(
                "GitHub: no request for the next {} s: the hour's requests \
                 (--github-calls-per-hour) or GitHub's own limit are spent",
                d.as_secs() + 1
            ));
        }
        self.github_pause_told = wait.is_some();
        wait.is_some()
    }

    fn sync_commit_checks(
        &mut self,
        i: usize,
        l: ChangesetId,
        g: ObjectId,
        cfg: &GitHubConfig,
    ) -> Result<Seen> {
        let api = self.github.as_deref().expect("checked");
        let found = api.commit_checks(&cfg.owner, &cfg.repo, &g.to_string())?;
        let running = found.iter().any(|c| c.state == GhCheckState::Pending);
        if found.is_empty() {
            return Ok(Seen::Nothing);
        }
        if found.iter().all(|c| c.state == GhCheckState::Pending) {
            return Ok(Seen::Running);
        }
        let current = self.leep.checks(l)?;
        let name = self.refs[i].spec.leep.clone();
        let (folded, collisions) = fold_checks(&cfg.check_prefix, &found);
        for line in collisions {
            if self.collisions_told.insert(line.clone()) {
                log(format!("{name}: {line}"));
            }
        }
        for f in folded {
            let (check, url, summary) = (f.check, f.url, f.summary);
            let Some(outcome) = f.outcome else { continue };
            if current
                .iter()
                .any(|e| e.check == check && e.outcome == outcome && e.url == url)
            {
                continue;
            }
            if self
                .refused_checks
                .get(&(l, check.clone()))
                .is_some_and(|until| Instant::now() < *until)
            {
                continue;
            }
            let req = PostCheckRequest {
                check: check.clone(),
                outcome,
                url,
                summary,
            };
            match self.leep.post_check(l, &req)? {
                CheckPost::Posted => {
                    self.refused_checks.remove(&(l, check.clone()));
                    let counts = &mut self.refs[i].st.github_checks;
                    match outcome {
                        Outcome::Pass => counts.passed += 1,
                        Outcome::Fail => counts.failed += 1,
                    }
                    log(format!(
                        "{name}: posted GitHub {} as Leep check {check}: {} on {l}",
                        f.members.join(", "),
                        outcome.as_str()
                    ));
                }
                CheckPost::Refused(why) => {
                    self.refs[i].st.github_checks.refused += 1;
                    let now = Instant::now();
                    self.refused_checks.retain(|_, until| *until > now);
                    self.refused_checks
                        .insert((l, check.clone()), now + REFUSED_RETRY);
                    log(format!(
                        "{name}: the server refused Leep check {check} (from GitHub {}): {why}",
                        f.members.join(", ")
                    ));
                }
            }
        }
        Ok(if running {
            Seen::Running
        } else {
            Seen::Finished
        })
    }
}

/// What a commit's GitHub checks looked like, for when to ask again.
enum Seen {
    Nothing,
    Running,
    Finished,
}

/// The Leep check one or more GitHub checks fold into.
#[derive(Debug, PartialEq, Eq)]
struct Folded {
    check: String,
    /// `None` while any member has not finished and none failed: nothing
    /// to post yet.
    outcome: Option<Outcome>,
    url: String,
    summary: String,
    /// The GitHub names, sorted.
    members: Vec<String>,
}

/// Group GitHub checks by the Leep check name they map to. Distinct
/// GitHub names can fold into one (`Lint` and `lint`, or two long names
/// alike in their first 64 bytes); posting each would flip Leep's newest
/// result every time. So a group fails if any member failed, passes only if every member passed,
/// and otherwise waits. Names Leep cannot hold are dropped. Returns the
/// groups and a line per collision.
fn fold_checks(prefix: &str, found: &[super::github::GhCheck]) -> (Vec<Folded>, Vec<String>) {
    let mut groups: std::collections::BTreeMap<String, Vec<&super::github::GhCheck>> =
        Default::default();
    for c in found {
        let check = leep_check_name(prefix, &c.name);
        if check::check_name(&check).is_ok() {
            groups.entry(check).or_default().push(c);
        }
    }
    let mut out = Vec::new();
    let mut collisions = Vec::new();
    for (check, mut members) in groups {
        members.sort_by(|a, b| a.name.cmp(&b.name));
        let names: Vec<String> = members.iter().map(|c| c.name.clone()).collect();
        if members.len() > 1 {
            collisions.push(format!(
                "GitHub checks {} all map to Leep check {check}; it passes only when all of \
                 them pass",
                names.join(", ")
            ));
        }
        let failed: Vec<_> = members
            .iter()
            .filter(|c| c.state == GhCheckState::Fail)
            .collect();
        let (outcome, shown) = if let Some(first) = failed.first() {
            (Some(Outcome::Fail), **first)
        } else if members.iter().all(|c| c.state == GhCheckState::Pass) {
            (Some(Outcome::Pass), members[0])
        } else {
            (None, members[0])
        };
        let url = if shown.url.len() <= check::MAX_URL_BYTES {
            shown.url.clone()
        } else {
            String::new()
        };
        let mut summary = format!("GitHub {}: {}", shown.name, shown.summary)
            .trim_end_matches([' ', ':'])
            .to_string();
        if members.len() > 1 {
            summary = format!("{summary} (of {})", names.join(", "));
        }
        out.push(Folded {
            check,
            outcome,
            url,
            summary: cut(&summary, check::MAX_SUMMARY_BYTES),
            members: names,
        });
    }
    (out, collisions)
}

#[cfg(test)]
mod tests {
    use super::super::github::GhCheck;
    use super::*;

    #[test]
    fn colliding_github_checks_fold_into_one_leep_check() {
        let c = |name: &str, state| GhCheck {
            name: name.into(),
            state,
            url: format!("u/{name}"),
            summary: "s".into(),
        };
        let found = [
            c("Lint", GhCheckState::Pass),
            c("lint", GhCheckState::Fail),
            c("build (ubuntu, 1.97)", GhCheckState::Pass),
            c("build (ubuntu 1.97)", GhCheckState::Pending),
            c("test", GhCheckState::Pass),
            c("Docs", GhCheckState::Pass),
            c("docs", GhCheckState::Pass),
        ];
        let (folded, collisions) = fold_checks("github.", &found);
        let by = |n: &str| folded.iter().find(|f| f.check == n).unwrap();
        assert_eq!(
            by("github.lint").outcome,
            Some(Outcome::Fail),
            "any failure fails"
        );
        assert_eq!(by("github.lint").url, "u/lint", "the failing one is shown");
        assert_eq!(
            by("github.build-ubuntu-1.97").outcome,
            None,
            "a pending member holds it"
        );
        assert_eq!(by("github.docs").outcome, Some(Outcome::Pass));
        assert_eq!(by("github.docs").members, ["Docs", "docs"]);
        assert_eq!(by("github.test").outcome, Some(Outcome::Pass));
        assert_eq!(folded.len(), 4);
        assert_eq!(collisions.len(), 3);
        // Order does not matter: the same answer whichever is listed first.
        let mut rev = found.clone();
        rev.reverse();
        assert_eq!(fold_checks("github.", &rev).0, folded);
    }

    #[test]
    fn bodies_are_cut_on_a_character_boundary() {
        assert_eq!(cut("héllo", 2), "h");
        assert_eq!(cut("abc", 5), "abc");
        assert_eq!(subject("one\ntwo"), "one");
    }

    #[test]
    fn only_marked_pull_requests_are_the_mirrors() {
        let p = |body: &str| Pull {
            number: 1,
            head_sha: "a".into(),
            base_branch: "main".into(),
            title: String::new(),
            body: body.into(),
        };
        assert!(owned(
            &p(&format!("x\n{}\n", marker("review/a"))),
            "review/a"
        ));
        assert!(!owned(&p(&marker("review/ab")), "review/a"));
        assert!(!owned(&p("by hand"), "review/a"));
    }
}
