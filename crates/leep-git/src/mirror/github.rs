//! GitHub pull request reviews into Leep's review gate (ADR 0063).
//!
//! For each two-way prefix ref whose branch has an open pull request, the
//! mirror reads the pull request's reviews, keeps the latest per login, and
//! posts the matching Leep review for the mapped principal on every
//! changeset of the ref's unlanded stack, through a `review_for` token:
//!
//! | latest GitHub review by a mapped login | Leep review |
//! |---|---|
//! | `APPROVED` on the current head commit | `Approve` |
//! | `CHANGES_REQUESTED` | `Reject` |
//! | `APPROVED` on an older commit, `DISMISSED`, or gone where one was posted | `Withdrawn` |
//!
//! The mirror keeps no record of what it posted: it reads Leep's reviews
//! (its own are the ones whose `source` names this repository) and posts
//! only differences, so a crash anywhere is recovered by the next poll.
//! A review a person posted in Leep directly is never touched.
//!
//! The same client also opens, updates and closes the pull requests of
//! prefix refs (`--github-pulls`) and reads the check runs and commit
//! statuses of pushed commits (`--github-checks`); see `sync.rs` and
//! ADR 0112's "GitHub sync" section.

use std::collections::{BTreeMap, BTreeSet};
use std::time::Duration;

use anyhow::{bail, Context, Result};
use leep_core::api::ReviewEntry;
use leep_core::review::Verdict;
use leep_core::ChangesetId;
use serde::Deserialize;

use super::{log, Mirror};

impl Mirror<'_> {
    /// The login map for this poll: the file's, plus the identities' when
    /// `--github-users-from-identities` is on. Reading identities fails
    /// soft: the file's map still counts.
    pub(super) fn github_logins(&mut self, cfg: &GitHubConfig) -> BTreeMap<String, String> {
        let agents = match (&self.identities, cfg.identities) {
            (Some(ids), true) => match ids.agents() {
                Ok(a) => a,
                Err(e) => {
                    self.count_error("github");
                    log(format!(
                        "reading identities for the GitHub login map: {e:#}"
                    ));
                    Vec::new()
                }
            },
            _ => Vec::new(),
        };
        let now = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map_or(0, |d| d.as_secs() as i64);
        let (users, skipped) = merge_logins(&cfg.users, &agents, now);
        for line in skipped {
            if self.login_warnings.insert(line.clone()) {
                log(line);
            }
        }
        users
    }
}

/// An open pull request for a branch.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Pull {
    pub number: u64,
    /// The head commit the pull request shows now.
    pub head_sha: String,
    /// The branch it merges into, without `refs/heads/`.
    pub base_branch: String,
    pub title: String,
    pub body: String,
}

/// What a GitHub check run or commit status says about a commit.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum GhCheckState {
    /// Queued, running or `pending`: nothing to post yet.
    Pending,
    Pass,
    Fail,
}

/// The latest check run or commit status of one name on a commit.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct GhCheck {
    /// The check run's name or the status's context.
    pub name: String,
    pub state: GhCheckState,
    pub url: String,
    pub summary: String,
}

/// One review on a pull request, as GitHub lists them (oldest first).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct GhReview {
    pub id: u64,
    pub login: String,
    /// `APPROVED`, `CHANGES_REQUESTED`, `DISMISSED`, `COMMENTED`, ...
    pub state: String,
    /// The head commit the review was given on.
    pub commit_id: String,
}

/// What the mirror needs from GitHub. Implemented over HTTPS by
/// [`GitHubClient`]; tests implement it over a map.
pub trait GitHubApi {
    /// The open pull request whose head is `branch` in `owner/repo`.
    fn open_pull(&self, owner: &str, repo: &str, branch: &str) -> Result<Option<Pull>>;
    /// Every review on the pull request, oldest first.
    fn reviews(&self, owner: &str, repo: &str, number: u64) -> Result<Vec<GhReview>>;
    /// The most recently updated closed pull requests whose head is
    /// `branch` (a page of them is enough to tell whether one was closed
    /// at the current commit).
    fn closed_pulls(&self, owner: &str, repo: &str, branch: &str) -> Result<Vec<Pull>>;
    /// Open a pull request from `branch` into `base`.
    fn create_pull(&self, owner: &str, repo: &str, new: &NewPull) -> Result<Pull>;
    /// Set a pull request's title and body.
    fn update_pull(
        &self,
        owner: &str,
        repo: &str,
        number: u64,
        title: &str,
        body: &str,
    ) -> Result<()>;
    /// Comment on a pull request, then close it.
    fn close_pull(&self, owner: &str, repo: &str, number: u64, comment: &str) -> Result<()>;
    /// The latest check run per name and commit status per context on
    /// `sha`. A name used by both is reported once, the check run's.
    fn commit_checks(&self, owner: &str, repo: &str, sha: &str) -> Result<Vec<GhCheck>>;
}

/// A pull request to open.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct NewPull {
    pub branch: String,
    pub base: String,
    pub title: String,
    pub body: String,
}

/// How the mirror reaches GitHub.
#[derive(Clone, Debug)]
pub struct GitHubConfig {
    pub owner: String,
    pub repo: String,
    /// GitHub login to Leep principal, from `--github-users`. Only mapped
    /// logins count.
    pub users: BTreeMap<String, String>,
    /// Bring pull request reviews into Leep (`--github-reviews`, ADR 0063).
    pub reviews: bool,
    /// Open, update and close a pull request for each prefix ref
    /// (`--github-pulls`).
    pub pulls: bool,
    /// The branch those pull requests merge into.
    pub pull_base: String,
    /// Post GitHub check runs and statuses on pushed commits as Leep checks
    /// (`--github-checks`).
    pub checks: bool,
    /// Leep check name of a GitHub check: this prefix and the name made
    /// lowercase with every other character a `-` ([`leep_check_name`]).
    pub check_prefix: String,
    /// Also map logins from the `github` field of the mirror token's
    /// delegated identities (`GET /v1/agents`, ADR 0112).
    pub identities: bool,
    /// A token with read access to pull requests.
    pub token: Option<String>,
    /// `https://api.github.com`, or a GitHub Enterprise API root.
    pub api_url: String,
}

impl GitHubConfig {
    /// The `source` every review this mirror posts starts with, which is
    /// how it tells its own reviews from a person's.
    pub fn source_prefix(&self) -> String {
        format!("github:{}/{}#", self.owner, self.repo)
    }
}

/// `owner/repo` from the remote URL of a GitHub repository: `https://`
/// (with or without credentials), `ssh://git@`, and `git@host:` forms, with
/// or without `.git`.
pub fn repo_from_remote(url: &str) -> Option<(String, String)> {
    let rest = if let Some((_, r)) = url.split_once("://") {
        // host[:port]/owner/repo, with an optional user@ before the host.
        let r = r.rsplit_once('@').map_or(r, |(_, h)| h);
        r.split_once('/')?.1
    } else if let Some((_, r)) = url.split_once(':') {
        // git@host:owner/repo
        r
    } else {
        return None;
    };
    let rest = rest.trim_end_matches('/');
    let rest = rest.strip_suffix(".git").unwrap_or(rest);
    let (owner, repo) = rest.split_once('/')?;
    if owner.is_empty() || repo.is_empty() || repo.contains('/') {
        return None;
    }
    Some((owner.to_string(), repo.to_string()))
}

/// `login = principal` per line; `#` starts a comment. A login or
/// principal listed twice is an error, so one review means one thing.
pub fn parse_users(text: &str) -> Result<BTreeMap<String, String>> {
    let mut users = BTreeMap::new();
    let mut principals = BTreeSet::new();
    for (n, raw) in text.lines().enumerate() {
        let line = raw.split('#').next().unwrap_or("").trim();
        if line.is_empty() {
            continue;
        }
        let Some((login, principal)) = line.split_once('=') else {
            bail!("line {}: expected `login = principal`, got {raw:?}", n + 1);
        };
        let (login, principal) = (login.trim(), principal.trim());
        if login.is_empty() || principal.is_empty() {
            bail!("line {}: expected `login = principal`, got {raw:?}", n + 1);
        }
        if users
            .insert(login.to_string(), principal.to_string())
            .is_some()
        {
            bail!("line {}: login {login:?} is listed twice", n + 1);
        }
        if !principals.insert(principal.to_string()) {
            bail!("line {}: principal {principal:?} is listed twice", n + 1);
        }
    }
    Ok(users)
}

/// One identity as `GET /v1/agents` lists it; only what the login map
/// needs, read leniently so new fields never break the mirror.
#[derive(Clone, Debug, Default, Deserialize, PartialEq, Eq)]
pub struct AgentIdentity {
    pub name: String,
    /// The GitHub login of the person or bot this identity stands for.
    #[serde(default)]
    pub github: Option<String>,
    #[serde(default)]
    pub revoked: Option<serde_json::Value>,
    /// Unix seconds.
    #[serde(default)]
    pub expires: Option<i64>,
}

#[derive(Deserialize)]
struct AgentsJson {
    #[serde(default)]
    agents: Vec<AgentIdentity>,
}

/// Where the mirror reads delegated identities from. Implemented over
/// HTTPS by [`LeepAgents`]; tests implement it over a list.
pub trait Identities {
    /// The identities the mirror token may see: its descendants.
    fn agents(&self) -> Result<Vec<AgentIdentity>>;
}

/// `GET /v1/agents` on the Leep server, with the mirror's token.
pub struct LeepAgents {
    http: reqwest::blocking::Client,
    url: String,
    token: Option<String>,
}

impl LeepAgents {
    pub fn new(server: &str, token: Option<String>, timeout: Duration) -> Result<LeepAgents> {
        let http = reqwest::blocking::Client::builder()
            .user_agent("leep-git-mirror")
            .timeout(timeout)
            .build()
            .context("building the identities client")?;
        Ok(LeepAgents {
            http,
            url: format!("{}/v1/agents", server.trim_end_matches('/')),
            token,
        })
    }
}

impl Identities for LeepAgents {
    fn agents(&self) -> Result<Vec<AgentIdentity>> {
        let mut req = self.http.get(&self.url);
        if let Some(t) = &self.token {
            req = req.bearer_auth(t);
        }
        let resp = req.send().context("listing identities")?;
        let status = resp.status();
        if !status.is_success() {
            let body: String = resp.text().unwrap_or_default().chars().take(200).collect();
            bail!("the server answered {status} to GET /v1/agents: {body}");
        }
        Ok(resp.json::<AgentsJson>().context("GET /v1/agents")?.agents)
    }
}

/// The login map: `--github-users` first, then each live identity's
/// `github` login. GitHub logins are case-insensitive, so they are
/// compared lowercased. A login the file maps is never taken from an
/// identity, and a login two identities claim maps to neither: one review
/// must mean one principal. Returns the map and a line per login skipped.
pub fn merge_logins(
    file: &BTreeMap<String, String>,
    agents: &[AgentIdentity],
    now: i64,
) -> (BTreeMap<String, String>, Vec<String>) {
    let mut out: BTreeMap<String, String> = file
        .iter()
        .map(|(l, p)| (l.to_ascii_lowercase(), p.clone()))
        .collect();
    let mut claimed: BTreeMap<String, Vec<&str>> = BTreeMap::new();
    for a in agents {
        let revoked = a.revoked.as_ref().is_some_and(|v| {
            !matches!(v, serde_json::Value::Null | serde_json::Value::Bool(false))
        });
        let live = !revoked && a.expires.is_none_or(|e| e > now);
        if let (true, Some(login)) = (live, a.github.as_deref()) {
            let login = login.trim().to_ascii_lowercase();
            if !login.is_empty() {
                claimed.entry(login).or_default().push(&a.name);
            }
        }
    }
    let mut skipped = Vec::new();
    for (login, names) in claimed {
        if let Some(p) = out.get(&login) {
            if names.iter().any(|n| n != p) {
                skipped.push(format!(
                    "GitHub login {login} is mapped to {p} by --github-users; identity {} \
                     claims it too and is ignored",
                    names.join(", ")
                ));
            }
        } else if names.len() > 1 {
            skipped.push(format!(
                "GitHub login {login} is claimed by identities {}; it counts as none of them",
                names.join(", ")
            ));
        } else {
            out.insert(login, names[0].to_string());
        }
    }
    (out, skipped)
}

/// The Leep check name of GitHub check `name`: `prefix` and the name
/// lowercased, every character Leep does not allow as `-`, runs of `-`
/// squeezed, cut to Leep's 64 bytes.
pub fn leep_check_name(prefix: &str, name: &str) -> String {
    let mut slug = String::new();
    for c in name.trim().chars() {
        let c = c.to_ascii_lowercase();
        let c = if matches!(c, 'a'..='z' | '0'..='9' | '_' | '.') {
            c
        } else {
            '-'
        };
        if c == '-' && (slug.is_empty() || slug.ends_with('-')) {
            continue;
        }
        slug.push(c);
    }
    let mut out = format!("{prefix}{}", slug.trim_end_matches('-'));
    out.truncate(leep_core::check::MAX_NAME_BYTES);
    out
}

/// The GitHub REST API over HTTPS.
pub struct GitHubClient {
    http: reqwest::blocking::Client,
    api_url: String,
    token: Option<String>,
}

#[derive(Deserialize)]
struct PullJson {
    number: u64,
    head: RefJson,
    base: RefJson,
    #[serde(default)]
    title: Option<String>,
    #[serde(default)]
    body: Option<String>,
}

impl PullJson {
    fn into_pull(self) -> Option<Pull> {
        Some(Pull {
            number: self.number,
            head_sha: self.head.sha?,
            base_branch: self.base.name,
            title: self.title.unwrap_or_default(),
            body: self.body.unwrap_or_default(),
        })
    }
}

#[derive(Deserialize)]
struct CheckRunsJson {
    #[serde(default)]
    check_runs: Vec<CheckRunJson>,
}

#[derive(Deserialize)]
struct CheckRunJson {
    id: u64,
    name: String,
    status: String,
    conclusion: Option<String>,
    #[serde(default)]
    html_url: Option<String>,
    #[serde(default)]
    output: Option<CheckOutputJson>,
}

#[derive(Deserialize)]
struct CheckOutputJson {
    #[serde(default)]
    title: Option<String>,
}

#[derive(Deserialize)]
struct StatusJson {
    context: String,
    state: String,
    #[serde(default)]
    target_url: Option<String>,
    #[serde(default)]
    description: Option<String>,
}

/// A completed check run's conclusion. GitHub's own required checks count
/// `neutral` and `skipped` as passing, and so does the mirror.
fn run_state(status: &str, conclusion: Option<&str>) -> GhCheckState {
    if status != "completed" {
        return GhCheckState::Pending;
    }
    match conclusion {
        Some("success" | "neutral" | "skipped") => GhCheckState::Pass,
        Some("failure" | "cancelled" | "timed_out" | "action_required" | "startup_failure") => {
            GhCheckState::Fail
        }
        // `stale`, or a conclusion GitHub adds later: not a verdict.
        _ => GhCheckState::Pending,
    }
}

fn status_state(state: &str) -> GhCheckState {
    match state {
        "success" => GhCheckState::Pass,
        "failure" | "error" => GhCheckState::Fail,
        _ => GhCheckState::Pending,
    }
}

#[derive(Deserialize)]
struct RefJson {
    sha: Option<String>,
    #[serde(rename = "ref")]
    name: String,
}

#[derive(Deserialize)]
struct ReviewJson {
    id: u64,
    user: Option<UserJson>,
    state: String,
    commit_id: Option<String>,
}

#[derive(Deserialize)]
struct UserJson {
    login: String,
}

impl GitHubClient {
    pub fn new(api_url: &str, token: Option<String>, timeout: Duration) -> Result<GitHubClient> {
        let http = reqwest::blocking::Client::builder()
            .user_agent("leep-git-mirror")
            .timeout(timeout)
            .build()
            .context("building the GitHub client")?;
        Ok(GitHubClient {
            http,
            api_url: api_url.trim_end_matches('/').to_string(),
            token,
        })
    }

    fn get<T: serde::de::DeserializeOwned>(
        &self,
        path: &str,
        query: &[(&str, String)],
    ) -> Result<T> {
        let req = self
            .http
            .get(format!("{}{path}", self.api_url))
            .query(query);
        self.send(req, path)
    }

    fn send_json<T: serde::de::DeserializeOwned>(
        &self,
        method: reqwest::Method,
        path: &str,
        body: &serde_json::Value,
    ) -> Result<T> {
        let req = self
            .http
            .request(method, format!("{}{path}", self.api_url))
            .json(body);
        self.send(req, path)
    }

    fn send<T: serde::de::DeserializeOwned>(
        &self,
        req: reqwest::blocking::RequestBuilder,
        path: &str,
    ) -> Result<T> {
        let mut req = req
            .header("Accept", "application/vnd.github+json")
            .header("X-GitHub-Api-Version", "2022-11-28");
        if let Some(t) = &self.token {
            req = req.bearer_auth(t);
        }
        let resp = req.send().context("GitHub request")?;
        let status = resp.status();
        if !status.is_success() {
            let body: String = resp.text().unwrap_or_default().chars().take(200).collect();
            bail!("GitHub answered {status} to {path}: {body}");
        }
        resp.json().context("GitHub answer")
    }
}

impl GitHubApi for GitHubClient {
    fn open_pull(&self, owner: &str, repo: &str, branch: &str) -> Result<Option<Pull>> {
        let pulls: Vec<PullJson> = self.get(
            &format!("/repos/{owner}/{repo}/pulls"),
            &[
                ("head", format!("{owner}:{branch}")),
                ("state", "open".into()),
                ("per_page", "5".into()),
            ],
        )?;
        Ok(pulls.into_iter().next().and_then(PullJson::into_pull))
    }

    fn reviews(&self, owner: &str, repo: &str, number: u64) -> Result<Vec<GhReview>> {
        let mut out = Vec::new();
        for page in 1..=20u32 {
            let batch: Vec<ReviewJson> = self.get(
                &format!("/repos/{owner}/{repo}/pulls/{number}/reviews"),
                &[("per_page", "100".into()), ("page", page.to_string())],
            )?;
            let n = batch.len();
            out.extend(batch.into_iter().filter_map(|r| {
                Some(GhReview {
                    id: r.id,
                    login: r.user?.login,
                    state: r.state,
                    commit_id: r.commit_id.unwrap_or_default(),
                })
            }));
            if n < 100 {
                break;
            }
        }
        Ok(out)
    }

    fn closed_pulls(&self, owner: &str, repo: &str, branch: &str) -> Result<Vec<Pull>> {
        let pulls: Vec<PullJson> = self.get(
            &format!("/repos/{owner}/{repo}/pulls"),
            &[
                ("head", format!("{owner}:{branch}")),
                ("state", "closed".into()),
                ("sort", "updated".into()),
                ("direction", "desc".into()),
                ("per_page", "20".into()),
            ],
        )?;
        Ok(pulls.into_iter().filter_map(PullJson::into_pull).collect())
    }

    fn create_pull(&self, owner: &str, repo: &str, new: &NewPull) -> Result<Pull> {
        let p: PullJson = self.send_json(
            reqwest::Method::POST,
            &format!("/repos/{owner}/{repo}/pulls"),
            &serde_json::json!({
                "head": new.branch,
                "base": new.base,
                "title": new.title,
                "body": new.body,
                "maintainer_can_modify": false,
            }),
        )?;
        p.into_pull()
            .context("GitHub created a pull request without a head commit")
    }

    fn update_pull(
        &self,
        owner: &str,
        repo: &str,
        number: u64,
        title: &str,
        body: &str,
    ) -> Result<()> {
        let _: serde_json::Value = self.send_json(
            reqwest::Method::PATCH,
            &format!("/repos/{owner}/{repo}/pulls/{number}"),
            &serde_json::json!({ "title": title, "body": body }),
        )?;
        Ok(())
    }

    fn close_pull(&self, owner: &str, repo: &str, number: u64, comment: &str) -> Result<()> {
        let _: serde_json::Value = self.send_json(
            reqwest::Method::POST,
            &format!("/repos/{owner}/{repo}/issues/{number}/comments"),
            &serde_json::json!({ "body": comment }),
        )?;
        let _: serde_json::Value = self.send_json(
            reqwest::Method::PATCH,
            &format!("/repos/{owner}/{repo}/pulls/{number}"),
            &serde_json::json!({ "state": "closed" }),
        )?;
        Ok(())
    }

    fn commit_checks(&self, owner: &str, repo: &str, sha: &str) -> Result<Vec<GhCheck>> {
        let mut runs: BTreeMap<String, (u64, GhCheck)> = BTreeMap::new();
        for page in 1..=10u32 {
            let batch: CheckRunsJson = self.get(
                &format!("/repos/{owner}/{repo}/commits/{sha}/check-runs"),
                &[("per_page", "100".into()), ("page", page.to_string())],
            )?;
            let n = batch.check_runs.len();
            for r in batch.check_runs {
                // A re-run is a new check run with a larger id.
                if runs.get(&r.name).is_some_and(|(id, _)| *id > r.id) {
                    continue;
                }
                let check = GhCheck {
                    name: r.name.clone(),
                    state: run_state(&r.status, r.conclusion.as_deref()),
                    url: r.html_url.unwrap_or_default(),
                    summary: r.output.and_then(|o| o.title).unwrap_or_default(),
                };
                runs.insert(r.name, (r.id, check));
            }
            if n < 100 {
                break;
            }
        }
        let mut out: BTreeMap<String, GhCheck> =
            runs.into_iter().map(|(k, (_, c))| (k, c)).collect();
        // Statuses come newest first; the first per context is current.
        for page in 1..=10u32 {
            let batch: Vec<StatusJson> = self.get(
                &format!("/repos/{owner}/{repo}/commits/{sha}/statuses"),
                &[("per_page", "100".into()), ("page", page.to_string())],
            )?;
            let n = batch.len();
            for s in batch {
                out.entry(s.context.clone()).or_insert(GhCheck {
                    name: s.context,
                    state: status_state(&s.state),
                    url: s.target_url.unwrap_or_default(),
                    summary: s.description.unwrap_or_default(),
                });
            }
            if n < 100 {
                break;
            }
        }
        Ok(out.into_values().collect())
    }
}

/// The Leep verdict a login's latest review asks for.
fn wanted(latest: &GhReview, head_sha: &str) -> Option<Verdict> {
    match latest.state.as_str() {
        "APPROVED" if latest.commit_id == head_sha => Some(Verdict::Approve),
        "APPROVED" | "DISMISSED" => Some(Verdict::Withdrawn),
        "CHANGES_REQUESTED" => Some(Verdict::Reject),
        _ => None,
    }
}

/// Latest review per login, in the order GitHub lists them; comments and
/// other states that are no verdict are skipped.
fn latest_per_login(reviews: &[GhReview]) -> BTreeMap<&str, &GhReview> {
    let mut latest: BTreeMap<&str, &GhReview> = BTreeMap::new();
    for r in reviews {
        if matches!(
            r.state.as_str(),
            "APPROVED" | "CHANGES_REQUESTED" | "DISMISSED"
        ) {
            latest.insert(r.login.as_str(), r);
        }
    }
    latest
}

impl Mirror<'_> {
    /// Bring every open pull request's reviews into Leep. Called after each
    /// remote poll. Failures are logged and counted; the next poll tries
    /// again from current values.
    pub(super) fn sync_github_reviews(&mut self) {
        let Some(cfg) = self.cfg.github.clone() else {
            return;
        };
        if self.github.is_none() || !cfg.reviews {
            return;
        }
        let users = self.github_logins(&cfg);
        for i in 0..self.refs.len() {
            if self.refs[i].prefix.is_none() || self.refs[i].bad_name.is_some() {
                continue;
            }
            let (Some(l), Some(_)) = (self.refs[i].leep, self.refs[i].remote) else {
                continue;
            };
            if let Err(e) = self.sync_pull_reviews(i, l, &cfg, &users) {
                self.count_error("github");
                log(format!("{}: GitHub reviews: {e:#}", self.refs[i].spec.leep));
            }
        }
    }

    fn sync_pull_reviews(
        &mut self,
        i: usize,
        l: ChangesetId,
        cfg: &GitHubConfig,
        users: &BTreeMap<String, String>,
    ) -> Result<()> {
        let api = self.github.as_deref().expect("checked");
        let name = self.refs[i].spec.leep.clone();
        let branch = self.refs[i]
            .spec
            .git
            .strip_prefix("refs/heads/")
            .unwrap_or(&self.refs[i].spec.git)
            .to_string();
        let Some(pull) = api.open_pull(&cfg.owner, &cfg.repo, &branch)? else {
            return Ok(());
        };
        // The stack: the ref's first-parent chain down to where it joins
        // the pull request's base, which must be a mirrored ref.
        let base_git = format!("refs/heads/{}", pull.base_branch);
        let Some(base) = self
            .refs
            .iter()
            .find(|r| r.configured && r.spec.git == base_git)
            .and_then(|r| r.leep)
        else {
            log(format!(
                "{name}: pull request #{} targets {}, which is not a mirrored ref; its reviews \
                 are not brought into Leep",
                pull.number, pull.base_branch
            ));
            return Ok(());
        };
        let Some(join) = self.leep.merge_base(l, base)? else {
            return Ok(());
        };
        let mut stack = Vec::new();
        let mut cur = l;
        while cur != join && stack.len() < 1024 {
            stack.push(cur);
            let cs = self.leep.changeset(&cur)?;
            let Some(p) = cs.parents.first() else { break };
            cur = *p;
        }
        if stack.is_empty() {
            return Ok(());
        }

        let reviews = api.reviews(&cfg.owner, &cfg.repo, pull.number)?;
        let latest = latest_per_login(&reviews);
        let mut desired: BTreeMap<&str, (Verdict, String)> = BTreeMap::new();
        let mut unmapped = BTreeSet::new();
        for (login, r) in &latest {
            let Some(principal) = users.get(&login.to_ascii_lowercase()) else {
                unmapped.insert(*login);
                continue;
            };
            if let Some(v) = wanted(r, &pull.head_sha) {
                let source = format!("{}{}/reviews/{}", cfg.source_prefix(), pull.number, r.id);
                desired.insert(principal.as_str(), (v, source));
            }
        }
        let prefix = cfg.source_prefix();
        let mut posted = (0u64, 0u64, 0u64);
        for cs in stack {
            let current: Vec<ReviewEntry> = self.leep.reviews(cs)?;
            let mine =
                |e: &ReviewEntry| e.source.as_deref().is_some_and(|s| s.starts_with(&prefix));
            for (principal, (verdict, source)) in &desired {
                match current.iter().find(|e| e.reviewer == *principal) {
                    // A review the person posted in Leep themselves wins.
                    Some(e) if !mine(e) => continue,
                    Some(e) if e.verdict == *verdict => continue,
                    // Nothing to take back.
                    None if *verdict == Verdict::Withdrawn => continue,
                    _ => {}
                }
                self.leep
                    .post_review(cs, principal, *verdict, source)
                    .with_context(|| format!("posting {verdict:?} for {principal} on {cs}"))?;
                match verdict {
                    Verdict::Approve => posted.0 += 1,
                    Verdict::Reject => posted.1 += 1,
                    Verdict::Withdrawn => posted.2 += 1,
                }
            }
            // Mirror-posted verdicts whose GitHub review is gone.
            for e in current.iter().filter(|e| mine(e)) {
                if desired.contains_key(e.reviewer.as_str()) || e.verdict == Verdict::Withdrawn {
                    continue;
                }
                let source = format!("{}{}/reviews/gone", prefix, pull.number);
                self.leep
                    .post_review(cs, &e.reviewer, Verdict::Withdrawn, &source)
                    .with_context(|| format!("withdrawing {}'s review on {cs}", e.reviewer))?;
                posted.2 += 1;
            }
        }
        let r = &mut self.refs[i];
        let c = &mut r.st.github_reviews;
        c.approved += posted.0;
        c.rejected += posted.1;
        c.withdrawn += posted.2;
        c.unmapped += unmapped.len() as u64;
        r.st.pull_request = Some(pull.number);
        if posted != (0, 0, 0) {
            log(format!(
                "{name}: pull request #{}: posted {} approvals, {} rejections and {} withdrawals \
                 to Leep",
                pull.number, posted.0, posted.1, posted.2
            ));
        }
        for login in unmapped {
            log(format!(
                "{name}: pull request #{}: review by {login}, which neither --github-users nor an \
                 identity maps; ignored",
                pull.number
            ));
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn repositories_are_read_from_every_remote_form() {
        let want = Some(("acme".to_string(), "app".to_string()));
        assert_eq!(repo_from_remote("https://github.com/acme/app.git"), want);
        assert_eq!(repo_from_remote("https://github.com/acme/app"), want);
        assert_eq!(
            repo_from_remote("https://bot:tok@github.com/acme/app.git"),
            want
        );
        assert_eq!(repo_from_remote("ssh://git@github.com/acme/app.git"), want);
        assert_eq!(repo_from_remote("git@github.com:acme/app.git"), want);
        assert_eq!(repo_from_remote("git@github.com:acme/app/"), want);
        assert_eq!(repo_from_remote("/var/tmp/r.git"), None);
        assert_eq!(repo_from_remote("https://github.com/acme"), None);
        assert_eq!(
            repo_from_remote("https://gh.example.com/org/sub/app.git"),
            None
        );
    }

    #[test]
    fn user_files_map_logins_once() {
        let u = parse_users("# reviewers\nada = alice\n grace=bob # ops\n\n").unwrap();
        assert_eq!(u["ada"], "alice");
        assert_eq!(u["grace"], "bob");
        assert!(parse_users("ada alice").is_err());
        assert!(
            parse_users("ada = alice\nada = bob").is_err(),
            "login twice"
        );
        assert!(
            parse_users("ada = alice\ngrace = alice").is_err(),
            "principal twice"
        );
        assert!(parse_users("= alice").is_err());
    }

    #[test]
    fn the_latest_review_per_login_decides() {
        let r = |id, login: &str, state: &str, sha: &str| GhReview {
            id,
            login: login.into(),
            state: state.into(),
            commit_id: sha.into(),
        };
        let reviews = [
            r(1, "ada", "APPROVED", "old"),
            r(2, "ada", "COMMENTED", "new"),
            r(3, "grace", "CHANGES_REQUESTED", "new"),
            r(4, "grace", "APPROVED", "new"),
            r(5, "linus", "APPROVED", "new"),
            r(6, "linus", "DISMISSED", "new"),
        ];
        let latest = latest_per_login(&reviews);
        assert_eq!(latest["ada"].id, 1, "a comment does not replace a verdict");
        assert_eq!(wanted(latest["ada"], "new"), Some(Verdict::Withdrawn));
        assert_eq!(wanted(latest["ada"], "old"), Some(Verdict::Approve));
        assert_eq!(wanted(latest["grace"], "new"), Some(Verdict::Approve));
        assert_eq!(wanted(latest["linus"], "new"), Some(Verdict::Withdrawn));
        assert_eq!(wanted(&r(7, "x", "COMMENTED", "new"), "new"), None);
    }

    #[test]
    fn identities_add_logins_the_file_does_not_map() {
        let id = |name: &str, gh: Option<&str>| AgentIdentity {
            name: name.into(),
            github: gh.map(Into::into),
            revoked: None,
            expires: None,
        };
        let file = BTreeMap::from([("Ada".to_string(), "alice".to_string())]);
        let mut gone = id("mirror/old", Some("old"));
        gone.revoked = Some(serde_json::json!(1700000000));
        let mut expired = id("mirror/late", Some("late"));
        expired.expires = Some(99);
        let agents = [
            id("mirror/grace", Some("Grace")),
            id("mirror/ada2", Some("ada")),
            id("mirror/x", Some("twin")),
            id("mirror/y", Some("twin")),
            id("mirror/none", None),
            gone,
            expired,
        ];
        let (users, skipped) = merge_logins(&file, &agents, 100);
        assert_eq!(users["ada"], "alice", "the file wins");
        assert_eq!(users["grace"], "mirror/grace", "logins are lowercased");
        assert!(!users.contains_key("twin"), "claimed twice counts as none");
        assert!(!users.contains_key("old") && !users.contains_key("late"));
        assert_eq!(users.len(), 2);
        assert_eq!(skipped.len(), 2, "{skipped:?}");
        let parsed: AgentsJson = serde_json::from_str(
            r#"{"agents":[{"name":"m/a","parent":"m","github":"a","revoked":false,"spawn":true}]}"#,
        )
        .unwrap();
        assert_eq!(parsed.agents[0].github.as_deref(), Some("a"));
        let (users, _) = merge_logins(&BTreeMap::new(), &parsed.agents, 0);
        assert_eq!(users["a"], "m/a", "revoked: false is live");
    }

    #[test]
    fn github_check_names_become_leep_check_names() {
        assert_eq!(
            leep_check_name("github.", "Unit tests"),
            "github.unit-tests"
        );
        assert_eq!(
            leep_check_name("github.", "build (ubuntu, 1.97)"),
            "github.build-ubuntu-1.97"
        );
        assert_eq!(leep_check_name("", "ci/circleci: test"), "ci-circleci-test");
        let long = leep_check_name("github.", &"x".repeat(200));
        assert_eq!(long.len(), leep_core::check::MAX_NAME_BYTES);
        assert!(leep_core::check::check_name(&long).is_ok());
    }

    #[test]
    fn only_finished_runs_and_statuses_are_verdicts() {
        assert_eq!(run_state("in_progress", None), GhCheckState::Pending);
        assert_eq!(run_state("completed", Some("success")), GhCheckState::Pass);
        assert_eq!(run_state("completed", Some("skipped")), GhCheckState::Pass);
        assert_eq!(
            run_state("completed", Some("timed_out")),
            GhCheckState::Fail
        );
        assert_eq!(run_state("completed", Some("stale")), GhCheckState::Pending);
        assert_eq!(status_state("pending"), GhCheckState::Pending);
        assert_eq!(status_state("error"), GhCheckState::Fail);
        assert_eq!(status_state("success"), GhCheckState::Pass);
    }

    /// A GitHub API that answers each request from `answer(method, path)`
    /// and records what it was asked, over plain HTTP on a local port.
    fn fake_api(
        answer: impl Fn(&str, &str) -> String + Send + 'static,
    ) -> (String, std::sync::Arc<std::sync::Mutex<Vec<String>>>) {
        use std::io::{BufRead, BufReader, Read, Write};
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let url = format!("http://{}", listener.local_addr().unwrap());
        let seen = std::sync::Arc::new(std::sync::Mutex::new(Vec::new()));
        let log = seen.clone();
        std::thread::spawn(move || {
            for stream in listener.incoming() {
                let Ok(mut stream) = stream else { return };
                let mut reader = BufReader::new(stream.try_clone().unwrap());
                let mut line = String::new();
                reader.read_line(&mut line).unwrap();
                let mut parts = line.split_whitespace();
                let (method, target) = (parts.next().unwrap_or(""), parts.next().unwrap_or(""));
                let mut len = 0usize;
                loop {
                    let mut h = String::new();
                    reader.read_line(&mut h).unwrap();
                    if h.trim().is_empty() {
                        break;
                    }
                    if let Some(v) = h.to_ascii_lowercase().strip_prefix("content-length:") {
                        len = v.trim().parse().unwrap_or(0);
                    }
                }
                let mut body = vec![0; len];
                reader.read_exact(&mut body).unwrap();
                let path = target.split('?').next().unwrap_or("").to_string();
                log.lock().unwrap().push(format!(
                    "{method} {target} {}",
                    String::from_utf8_lossy(&body)
                ));
                let out = answer(method, &path);
                let _ = write!(
                    stream,
                    "HTTP/1.1 200 OK\r\ncontent-type: application/json\r\ncontent-length: {}\r\nconnection: close\r\n\r\n{out}",
                    out.len()
                );
            }
        });
        (url, seen)
    }

    #[test]
    fn the_https_client_reads_checks_and_writes_pull_requests() {
        let (url, seen) = fake_api(|method, path| {
            match (method, path) {
            ("GET", "/repos/acme/app/commits/abc/check-runs") => r#"{"total_count":3,"check_runs":[
                {"id":1,"name":"test","status":"completed","conclusion":"failure","html_url":"u1","output":{"title":"1 failed"}},
                {"id":2,"name":"test","status":"completed","conclusion":"success","html_url":"u2","output":{"title":"ok"}},
                {"id":3,"name":"lint","status":"in_progress","conclusion":null}]}"#
                .into(),
            ("GET", "/repos/acme/app/commits/abc/statuses") => r#"[
                {"context":"deploy","state":"error","target_url":"d2","description":"boom"},
                {"context":"deploy","state":"success","target_url":"d1"},
                {"context":"test","state":"failure"}]"#
                .into(),
            ("POST", "/repos/acme/app/pulls") => r#"{"number":5,"title":"t","body":"b",
                "head":{"ref":"review/a","sha":"abc"},"base":{"ref":"main","sha":"def"}}"#
                .into(),
            _ => "{}".into(),
        }
        });
        let c = GitHubClient::new(&url, Some("tok".into()), Duration::from_secs(5)).unwrap();
        let checks = c.commit_checks("acme", "app", "abc").unwrap();
        let by = |n: &str| checks.iter().find(|c| c.name == n).unwrap().clone();
        assert_eq!(checks.len(), 3);
        assert_eq!(
            by("test").state,
            GhCheckState::Pass,
            "the re-run wins over the status"
        );
        assert_eq!(by("test").url, "u2");
        assert_eq!(by("lint").state, GhCheckState::Pending);
        assert_eq!(
            by("deploy").state,
            GhCheckState::Fail,
            "the newest status wins"
        );
        assert_eq!(by("deploy").summary, "boom");

        let p = c
            .create_pull(
                "acme",
                "app",
                &NewPull {
                    branch: "review/a".into(),
                    base: "main".into(),
                    title: "t".into(),
                    body: "b".into(),
                },
            )
            .unwrap();
        assert_eq!((p.number, p.head_sha.as_str()), (5, "abc"));
        c.close_pull("acme", "app", 5, "Landed").unwrap();
        let seen = seen.lock().unwrap().clone();
        assert!(
            seen.iter()
                .any(|r| r.starts_with("POST /repos/acme/app/pulls ")
                    && r.contains(r#""head":"review/a""#)),
            "{seen:?}"
        );
        assert!(
            seen.iter()
                .any(|r| r.starts_with("POST /repos/acme/app/issues/5/comments ")
                    && r.contains("Landed")),
            "{seen:?}"
        );
        assert!(
            seen.iter()
                .any(|r| r.starts_with("PATCH /repos/acme/app/pulls/5 ")
                    && r.contains(r#""state":"closed""#)),
            "{seen:?}"
        );
    }
}
