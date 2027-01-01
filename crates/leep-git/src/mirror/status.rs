//! What the mirror reports: a status document (written to `status.json` in
//! the work directory and served at `GET /status`), Prometheus metrics
//! rendered from it (`GET /metrics`), and the small HTTP listener that serves
//! both and takes `POST /poke` to poll the remote at once.

use std::collections::BTreeMap;
use std::fmt::Write as _;
use std::io::{BufRead, BufReader, Write};
use std::net::{SocketAddr, TcpListener, TcpStream};
use std::path::Path;
use std::sync::{Arc, Condvar, Mutex};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use serde::{Deserialize, Serialize};

/// Version of the status document; bumped only for incompatible changes.
pub const STATUS_VERSION: u32 = 1;

/// Where one mirrored ref stands.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum RefState {
    /// The remote ref is the export of the Leep ref.
    InSync,
    /// Leep moved and the mirror has not caught up yet (or is retrying).
    #[default]
    Pending,
    /// Both sides have commits the other lacks, and the mirror did not merge
    /// them (`--on-divergence report`, or a conflict or refusal). Nothing
    /// moves on either side until someone merges in git; Leep's side is
    /// pushed to the diverged branch to merge from.
    Diverged,
    /// Leep moved the ref back (an undo); the remote still has the newer
    /// commits and the mirror does not force it.
    Rewound,
    /// The remote has commits Leep lacks and importing is off, or the ref
    /// is under a `--ref-prefix` (push-only) and someone pushed to its
    /// branch, before or after the Leep ref was deleted.
    RemoteAhead,
    /// Importing a push was refused by Leep's land policy.
    Refused,
    /// The ref was deleted in Leep; the remote branch is left alone.
    DeletedInLeep,
    /// A git-primary ref Leep moved back was moved forward again to the
    /// remote's tip (ADR 0062). Clears on the next cycle.
    Restored,
    /// The branch of a two-way prefix ref was deleted on the remote while
    /// its work is landed nowhere; the Leep ref is kept (ADR 0062).
    DeletedOnRemote,
    /// The last attempt failed (server, remote or local); retried with backoff.
    Error,
}

impl RefState {
    pub const ALL: [RefState; 10] = [
        RefState::InSync,
        RefState::Pending,
        RefState::Diverged,
        RefState::Rewound,
        RefState::RemoteAhead,
        RefState::Refused,
        RefState::DeletedInLeep,
        RefState::Restored,
        RefState::DeletedOnRemote,
        RefState::Error,
    ];

    pub fn label(self) -> &'static str {
        match self {
            RefState::InSync => "in-sync",
            RefState::Pending => "pending",
            RefState::Diverged => "diverged",
            RefState::Rewound => "rewound",
            RefState::RemoteAhead => "remote-ahead",
            RefState::Refused => "refused",
            RefState::DeletedInLeep => "deleted-in-leep",
            RefState::Restored => "restored",
            RefState::DeletedOnRemote => "deleted-on-remote",
            RefState::Error => "error",
        }
    }

    /// States that clear on their own; anything else needs a person.
    pub fn healthy(self) -> bool {
        matches!(
            self,
            RefState::InSync | RefState::Pending | RefState::Restored
        )
    }
}

#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Counts {
    pub ok: u64,
    pub rejected: u64,
    pub failed: u64,
}

#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct ImportCounts {
    pub landed: u64,
    pub refused: u64,
    pub lost_race: u64,
}

/// The mirror's automatic merges of diverged refs (`--on-divergence merge`).
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct MergeCounts {
    pub landed: u64,
    pub conflicts: u64,
    pub refused: u64,
    pub lost_race: u64,
}

/// Replays of a git-primary ref's unpushed lands onto the remote's commits
/// (ADR 0062).
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct ReplayCounts {
    pub ok: u64,
    pub conflicts: u64,
    pub refused: u64,
    /// The base moved between the mirror's read and the server's check.
    pub stale_base: u64,
}

/// Reviews brought from a ref's pull request into Leep (`--github-reviews`,
/// ADR 0063), by what was posted; `unmapped` counts logins with a review
/// that `--github-users` does not map, per poll.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct GitHubReviewCounts {
    pub approved: u64,
    pub rejected: u64,
    pub withdrawn: u64,
    pub unmapped: u64,
}

/// Pull requests the mirror opened, updated and closed for a prefix ref
/// (`--github-pulls`).
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct GitHubPullCounts {
    pub opened: u64,
    pub updated: u64,
    pub closed: u64,
}

/// GitHub check runs and commit statuses posted to Leep as checks on the
/// ref's head changeset (`--github-checks`), by outcome; `refused` counts
/// results the server would not take (usually a name the mirror token's
/// `checks` grant does not list).
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct GitHubCheckCounts {
    pub passed: u64,
    pub failed: u64,
    pub refused: u64,
}

/// Land branches landed onto a ref.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct LandCounts {
    pub landed: u64,
    pub conflicts: u64,
    pub refused: u64,
}

/// Where one land branch stands. A landed branch is deleted and leaves the
/// status.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum LandState {
    /// Seen and not landed yet, or landed and waiting to be deleted.
    #[default]
    Pending,
    /// It conflicts with the target ref; the person rebases it and pushes
    /// again.
    Conflict,
    /// The server refused it: land policy, a merge in the branch, or a
    /// target that does not exist.
    Refused,
    /// The last attempt failed; retried with backoff.
    Error,
}

impl LandState {
    pub fn label(self) -> &'static str {
        match self {
            LandState::Pending => "pending",
            LandState::Conflict => "conflict",
            LandState::Refused => "refused",
            LandState::Error => "error",
        }
    }

    /// Needs the person who pushed the branch.
    pub fn failing(self) -> bool {
        matches!(self, LandState::Conflict | LandState::Refused)
    }
}

#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct LandBranchStatus {
    /// The full git ref, `refs/heads/leep-land/<ref>/<name>`.
    pub branch: String,
    /// The Leep ref it lands on; None when the name matches no mirrored ref.
    pub leep_ref: Option<String>,
    pub commit: String,
    pub state: LandState,
    #[serde(default)]
    pub detail: String,
    /// Unix seconds the mirror first saw this commit on the branch.
    pub since: u64,
}

#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct RefStatus {
    pub leep_ref: String,
    pub git_ref: String,
    pub state: RefState,
    /// Why the ref is in this state, for a person to read.
    #[serde(default)]
    pub detail: String,
    pub leep: Option<String>,
    pub exported: Option<String>,
    pub remote: Option<String>,
    /// The mirror-owned branch Leep's side was pushed to while diverged.
    #[serde(default)]
    pub diverged_branch: Option<String>,
    /// Unix seconds since the two sides first differed; null when in sync.
    pub pending_since: Option<u64>,
    pub last_sync: Option<u64>,
    #[serde(default)]
    pub failures: u32,
    #[serde(default)]
    pub pushes: Counts,
    #[serde(default)]
    pub imports: ImportCounts,
    /// Times the ref entered the diverged state.
    #[serde(default)]
    pub divergences: u64,
    #[serde(default)]
    pub merges: MergeCounts,
    #[serde(default)]
    pub land_branches: LandCounts,
    /// The `--ref-prefix` this ref was found under; null for a `--ref` or a
    /// tag.
    #[serde(default)]
    pub ref_prefix: Option<String>,
    /// The remote is this ref's source of truth (ADR 0062).
    #[serde(default)]
    pub git_primary: bool,
    #[serde(default)]
    pub replays: ReplayCounts,
    /// Times a Leep undo was moved forward again to the remote's tip.
    #[serde(default)]
    pub restores: u64,
    /// The open pull request of a prefix ref's branch, when
    /// `--github-reviews` found one.
    #[serde(default)]
    pub pull_request: Option<u64>,
    #[serde(default)]
    pub github_reviews: GitHubReviewCounts,
    #[serde(default)]
    pub github_pulls: GitHubPullCounts,
    #[serde(default)]
    pub github_checks: GitHubCheckCounts,
}

/// A branch under a `--ref-prefix` that the mirror deleted on the remote
/// because its Leep ref was deleted.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct DeletedBranch {
    pub leep_ref: String,
    pub git_ref: String,
    /// The value deleted, which was also the lease.
    pub commit: String,
    /// Unix seconds.
    pub at: u64,
}

impl RefStatus {
    pub fn lag(&self, now: u64) -> u64 {
        self.pending_since.map_or(0, |t| now.saturating_sub(t))
    }
}

#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Status {
    pub version: u32,
    pub pid: u32,
    pub server: String,
    /// The remote URL with credentials removed.
    pub remote: String,
    pub started: u64,
    pub updated: u64,
    /// Seconds between Leep polls, so a reader can tell a stale file.
    pub interval_secs: u64,
    pub ref_log_seq: Option<u64>,
    pub refs: Vec<RefStatus>,
    pub commits_exported: u64,
    pub commits_imported: u64,
    pub cycles: u64,
    /// Failures by stage: `leep`, `git`, `export`, `import`, `github`.
    pub errors: BTreeMap<String, u64>,
    /// Land branches on the remote that are not landed and deleted yet.
    #[serde(default)]
    pub land_branches: Vec<LandBranchStatus>,
    /// Prefix branches deleted on the remote since the mirror started.
    #[serde(default)]
    pub branches_deleted: u64,
    /// The most recent of those deletions, oldest first.
    #[serde(default)]
    pub deleted_branches: Vec<DeletedBranch>,
    /// Two-way prefix refs deleted in Leep after their branch was deleted
    /// on the remote with the work landed (ADR 0062).
    #[serde(default)]
    pub refs_deleted: u64,
    /// The most recent of those, oldest first.
    #[serde(default)]
    pub deleted_refs: Vec<DeletedBranch>,
    /// Set while the mirror is starting and cannot reach the server yet:
    /// since when, and the last error.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub waiting: Option<String>,
}

pub fn now() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0)
}

/// Replace `path` atomically, so a reader never sees half a document.
pub fn write_status(path: &Path, status: &Status) -> std::io::Result<()> {
    let tmp = path.with_extension("json.tmp");
    let body = serde_json::to_vec_pretty(status)?;
    std::fs::write(&tmp, body)?;
    std::fs::rename(&tmp, path)
}

pub fn read_status(path: &Path) -> std::io::Result<Status> {
    let body = std::fs::read(path)?;
    serde_json::from_slice(&body).map_err(std::io::Error::other)
}

fn esc(v: &str) -> String {
    v.replace('\\', "\\\\")
        .replace('"', "\\\"")
        .replace('\n', "\\n")
}

/// Prometheus text format for `status`.
pub fn render_metrics(s: &Status) -> String {
    let now = now();
    let mut o = String::new();
    let head = |o: &mut String, name: &str, kind: &str, help: &str| {
        let _ = writeln!(o, "# HELP {name} {help}\n# TYPE {name} {kind}");
    };
    head(
        &mut o,
        "leep_mirror_up",
        "gauge",
        "Always 1 while the mirror runs.",
    );
    let _ = writeln!(o, "leep_mirror_up 1");
    head(
        &mut o,
        "leep_mirror_ref_state",
        "gauge",
        "1 for the state each mirrored ref is in, 0 for the others.",
    );
    for r in &s.refs {
        for st in RefState::ALL {
            let _ = writeln!(
                o,
                "leep_mirror_ref_state{{ref=\"{}\",state=\"{}\"}} {}",
                esc(&r.leep_ref),
                st.label(),
                u8::from(r.state == st)
            );
        }
    }
    head(
        &mut o,
        "leep_mirror_lag_seconds",
        "gauge",
        "Seconds since the Leep ref and the remote ref first differed; 0 in sync.",
    );
    for r in &s.refs {
        let _ = writeln!(
            o,
            "leep_mirror_lag_seconds{{ref=\"{}\"}} {}",
            esc(&r.leep_ref),
            r.lag(now)
        );
    }
    head(
        &mut o,
        "leep_mirror_last_sync_timestamp_seconds",
        "gauge",
        "Unix time the ref was last seen in sync.",
    );
    for r in &s.refs {
        if let Some(t) = r.last_sync {
            let _ = writeln!(
                o,
                "leep_mirror_last_sync_timestamp_seconds{{ref=\"{}\"}} {t}",
                esc(&r.leep_ref)
            );
        }
    }
    head(
        &mut o,
        "leep_mirror_pushes_total",
        "counter",
        "Pushes to the remote by result: ok, rejected (by the remote), failed.",
    );
    for r in &s.refs {
        for (k, v) in [
            ("ok", r.pushes.ok),
            ("rejected", r.pushes.rejected),
            ("failed", r.pushes.failed),
        ] {
            let _ = writeln!(
                o,
                "leep_mirror_pushes_total{{ref=\"{}\",result=\"{k}\"}} {v}",
                esc(&r.leep_ref)
            );
        }
    }
    head(
        &mut o,
        "leep_mirror_imports_total",
        "counter",
        "Remote pushes imported into Leep by result: landed, refused (land policy), lost_race.",
    );
    for r in &s.refs {
        for (k, v) in [
            ("landed", r.imports.landed),
            ("refused", r.imports.refused),
            ("lost_race", r.imports.lost_race),
        ] {
            let _ = writeln!(
                o,
                "leep_mirror_imports_total{{ref=\"{}\",result=\"{k}\"}} {v}",
                esc(&r.leep_ref)
            );
        }
    }
    head(
        &mut o,
        "leep_mirror_divergences_total",
        "counter",
        "Times a ref entered the diverged state (both sides moved).",
    );
    for r in &s.refs {
        let _ = writeln!(
            o,
            "leep_mirror_divergences_total{{ref=\"{}\"}} {}",
            esc(&r.leep_ref),
            r.divergences
        );
    }
    head(
        &mut o,
        "leep_mirror_merges_total",
        "counter",
        "Automatic merges of diverged refs by result: landed, conflicts, refused (land policy), lost_race.",
    );
    for r in &s.refs {
        for (k, v) in [
            ("landed", r.merges.landed),
            ("conflicts", r.merges.conflicts),
            ("refused", r.merges.refused),
            ("lost_race", r.merges.lost_race),
        ] {
            let _ = writeln!(
                o,
                "leep_mirror_merges_total{{ref=\"{}\",result=\"{k}\"}} {v}",
                esc(&r.leep_ref)
            );
        }
    }
    head(
        &mut o,
        "leep_mirror_replays_total",
        "counter",
        "Replays of a git-primary ref's unpushed lands onto the remote's commits by result: ok, conflicts, refused, stale_base.",
    );
    for r in &s.refs {
        for (k, v) in [
            ("ok", r.replays.ok),
            ("conflicts", r.replays.conflicts),
            ("refused", r.replays.refused),
            ("stale_base", r.replays.stale_base),
        ] {
            let _ = writeln!(
                o,
                "leep_mirror_replays_total{{ref=\"{}\",result=\"{k}\"}} {v}",
                esc(&r.leep_ref)
            );
        }
    }
    head(
        &mut o,
        "leep_mirror_restores_total",
        "counter",
        "Times a git-primary ref Leep moved back was moved forward again to the remote's tip.",
    );
    for r in &s.refs {
        let _ = writeln!(
            o,
            "leep_mirror_restores_total{{ref=\"{}\"}} {}",
            esc(&r.leep_ref),
            r.restores
        );
    }
    head(
        &mut o,
        "leep_mirror_github_reviews_total",
        "counter",
        "Reviews posted to Leep from a ref's pull request: approved, rejected, withdrawn; unmapped counts reviews by logins --github-users does not map.",
    );
    for r in &s.refs {
        for (k, v) in [
            ("approved", r.github_reviews.approved),
            ("rejected", r.github_reviews.rejected),
            ("withdrawn", r.github_reviews.withdrawn),
            ("unmapped", r.github_reviews.unmapped),
        ] {
            let _ = writeln!(
                o,
                "leep_mirror_github_reviews_total{{ref=\"{}\",result=\"{k}\"}} {v}",
                esc(&r.leep_ref)
            );
        }
    }
    head(
        &mut o,
        "leep_mirror_github_pulls_total",
        "counter",
        "Pull requests the mirror opened, updated and closed for a prefix ref.",
    );
    for r in &s.refs {
        for (k, v) in [
            ("opened", r.github_pulls.opened),
            ("updated", r.github_pulls.updated),
            ("closed", r.github_pulls.closed),
        ] {
            let _ = writeln!(
                o,
                "leep_mirror_github_pulls_total{{ref=\"{}\",result=\"{k}\"}} {v}",
                esc(&r.leep_ref)
            );
        }
    }
    head(
        &mut o,
        "leep_mirror_github_checks_total",
        "counter",
        "GitHub check runs and statuses posted to Leep as checks: passed, failed; refused counts results the server would not take.",
    );
    for r in &s.refs {
        for (k, v) in [
            ("passed", r.github_checks.passed),
            ("failed", r.github_checks.failed),
            ("refused", r.github_checks.refused),
        ] {
            let _ = writeln!(
                o,
                "leep_mirror_github_checks_total{{ref=\"{}\",result=\"{k}\"}} {v}",
                esc(&r.leep_ref)
            );
        }
    }
    head(
        &mut o,
        "leep_mirror_land_branches_total",
        "counter",
        "Land branches by result: landed, conflicts, refused (land policy or a bad branch).",
    );
    for r in &s.refs {
        for (k, v) in [
            ("landed", r.land_branches.landed),
            ("conflicts", r.land_branches.conflicts),
            ("refused", r.land_branches.refused),
        ] {
            let _ = writeln!(
                o,
                "leep_mirror_land_branches_total{{ref=\"{}\",result=\"{k}\"}} {v}",
                esc(&r.leep_ref)
            );
        }
    }
    head(
        &mut o,
        "leep_mirror_land_branches_failing",
        "gauge",
        "Land branches left on the remote because they conflict or were refused.",
    );
    let mut failing: BTreeMap<&str, u64> =
        s.refs.iter().map(|r| (r.leep_ref.as_str(), 0)).collect();
    for b in s.land_branches.iter().filter(|b| b.state.failing()) {
        *failing
            .entry(b.leep_ref.as_deref().unwrap_or(""))
            .or_default() += 1;
    }
    for (r, n) in failing {
        let _ = writeln!(
            o,
            "leep_mirror_land_branches_failing{{ref=\"{}\"}} {n}",
            esc(r)
        );
    }
    head(
        &mut o,
        "leep_mirror_branches_deleted_total",
        "counter",
        "Branches under a --ref-prefix deleted on the remote after their Leep ref was deleted.",
    );
    let _ = writeln!(
        o,
        "leep_mirror_branches_deleted_total {}",
        s.branches_deleted
    );
    head(
        &mut o,
        "leep_mirror_refs_deleted_total",
        "counter",
        "Two-way prefix refs deleted in Leep after their branch was deleted on the remote with the work landed.",
    );
    let _ = writeln!(o, "leep_mirror_refs_deleted_total {}", s.refs_deleted);
    head(
        &mut o,
        "leep_mirror_commits_exported_total",
        "counter",
        "Commits the mirror wrote from changesets.",
    );
    let _ = writeln!(
        o,
        "leep_mirror_commits_exported_total {}",
        s.commits_exported
    );
    head(
        &mut o,
        "leep_mirror_commits_imported_total",
        "counter",
        "Changesets the mirror created from remote commits.",
    );
    let _ = writeln!(
        o,
        "leep_mirror_commits_imported_total {}",
        s.commits_imported
    );
    head(
        &mut o,
        "leep_mirror_errors_total",
        "counter",
        "Failed steps by stage: leep, git, export, import, github.",
    );
    for stage in ["leep", "git", "export", "import", "github"] {
        let _ = writeln!(
            o,
            "leep_mirror_errors_total{{stage=\"{stage}\"}} {}",
            s.errors.get(stage).copied().unwrap_or(0)
        );
    }
    head(
        &mut o,
        "leep_mirror_cycles_total",
        "counter",
        "Poll cycles run.",
    );
    let _ = writeln!(o, "leep_mirror_cycles_total {}", s.cycles);
    head(
        &mut o,
        "leep_mirror_last_cycle_timestamp_seconds",
        "gauge",
        "Unix time the last poll cycle finished.",
    );
    let _ = writeln!(o, "leep_mirror_last_cycle_timestamp_seconds {}", s.updated);
    o
}

/// Wakes the main loop early: set by `POST /poke` (for example from a
/// GitHub or GitLab push webhook) and by shutdown.
#[derive(Default)]
pub struct Wake {
    flag: Mutex<bool>,
    cv: Condvar,
}

impl Wake {
    pub fn poke(&self) {
        *self.flag.lock().unwrap() = true;
        self.cv.notify_all();
    }

    /// Sleep up to `d`; true if poked meanwhile (the flag is cleared).
    pub fn wait(&self, d: Duration) -> bool {
        let g = self.flag.lock().unwrap();
        let (mut g, _) = self.cv.wait_timeout_while(g, d, |p| !*p).unwrap();
        std::mem::take(&mut *g)
    }
}

/// Serve `/metrics`, `/status`, `/health` and `POST /poke` on `addr` from a
/// background thread. The poke takes no body and carries no instructions,
/// so it needs no authentication: at worst it makes the mirror poll sooner.
pub fn serve(
    addr: SocketAddr,
    status: Arc<Mutex<Status>>,
    wake: Arc<Wake>,
) -> std::io::Result<SocketAddr> {
    let listener = TcpListener::bind(addr)?;
    let local = listener.local_addr()?;
    std::thread::spawn(move || {
        for stream in listener.incoming().flatten() {
            let (status, wake) = (status.clone(), wake.clone());
            std::thread::spawn(move || {
                let _ = handle(stream, &status, &wake);
            });
        }
    });
    Ok(local)
}

fn handle(mut stream: TcpStream, status: &Mutex<Status>, wake: &Wake) -> std::io::Result<()> {
    stream.set_read_timeout(Some(Duration::from_secs(5)))?;
    let mut reader = BufReader::new(stream.try_clone()?);
    let mut line = String::new();
    reader.read_line(&mut line)?;
    // Drain the headers; no request here has a body worth reading.
    let mut h = String::new();
    while reader.read_line(&mut h)? > 2 {
        h.clear();
    }
    let mut parts = line.split_whitespace();
    let (method, path) = (parts.next().unwrap_or(""), parts.next().unwrap_or(""));
    let path = path.split('?').next().unwrap_or("");
    let (code, ctype, body) = match (method, path) {
        ("GET", "/metrics") => (
            "200 OK",
            "text/plain; version=0.0.4",
            render_metrics(&status.lock().unwrap()),
        ),
        ("GET", "/status") => (
            "200 OK",
            "application/json",
            serde_json::to_string_pretty(&*status.lock().unwrap()).unwrap_or_default(),
        ),
        ("GET", "/health") => ("200 OK", "text/plain", "ok\n".to_string()),
        ("POST", "/poke") => {
            wake.poke();
            ("202 Accepted", "text/plain", "polling\n".to_string())
        }
        _ => ("404 Not Found", "text/plain", "not found\n".to_string()),
    };
    write!(
        stream,
        "HTTP/1.1 {code}\r\nContent-Type: {ctype}\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
        body.len()
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn metrics_name_every_state_and_escape_ref_names() {
        let s = Status {
            refs: vec![RefStatus {
                leep_ref: "we\"ird".into(),
                state: RefState::Diverged,
                pending_since: Some(now() - 30),
                ..Default::default()
            }],
            ..Default::default()
        };
        let m = render_metrics(&s);
        assert!(m.contains("leep_mirror_ref_state{ref=\"we\\\"ird\",state=\"diverged\"} 1"));
        assert!(m.contains("leep_mirror_ref_state{ref=\"we\\\"ird\",state=\"in-sync\"} 0"));
        let lag: u64 = m
            .lines()
            .find(|l| l.starts_with("leep_mirror_lag_seconds{"))
            .and_then(|l| l.rsplit(' ').next())
            .and_then(|v| v.parse().ok())
            .unwrap();
        assert!((30..40).contains(&lag), "{lag}");
    }

    #[test]
    fn status_round_trips_through_its_file() {
        let dir = tempfile::tempdir().unwrap();
        let p = dir.path().join("status.json");
        let s = Status {
            version: STATUS_VERSION,
            refs: vec![RefStatus {
                leep_ref: "main".into(),
                git_ref: "refs/heads/main".into(),
                state: RefState::InSync,
                ..Default::default()
            }],
            ..Default::default()
        };
        write_status(&p, &s).unwrap();
        assert_eq!(read_status(&p).unwrap(), s);
    }
}
