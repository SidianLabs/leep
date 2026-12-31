//! State shared by agents, operators, checkers and the reporter.

use std::collections::{BTreeMap, HashMap, HashSet, VecDeque};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::Mutex;
use std::time::Instant;

use leep_core::{ChangesetId, Hash};
use serde::Serialize;

use crate::config::Args;
use crate::util::fnv;

/// Grace after a restart is healthy during which stragglers are still
/// attributed to it (connections made before the kill, retried requests).
const CHAOS_MARGIN_SECS: f64 = 3.0;

#[derive(Clone, Debug, Serialize)]
pub struct Violation {
    pub at_secs: f64,
    pub kind: String,
    pub detail: String,
    /// Recorded by the report's judgement of the run, which is made again
    /// each time the report is written.
    #[serde(skip)]
    pub judged: bool,
}

#[derive(Default)]
pub struct RouteStat {
    pub count: u64,
    pub micros: Vec<u32>,
}

#[derive(Default)]
pub struct StatsInner {
    pub routes: BTreeMap<&'static str, RouteStat>,
    pub status: BTreeMap<u16, u64>,
    /// (seconds since start, microseconds) of every land answered 200.
    pub land_samples: Vec<(u32, u32)>,
    /// First land request to acknowledgement, retries and conflict redo included.
    pub land_e2e: Vec<u32>,
    /// Every land request answered and every `leep land` run, by route:
    /// when it started and ended (seconds since start) and how long it took.
    /// The land gate leaves out those that overlapped a restart.
    pub land_spans: BTreeMap<&'static str, Vec<(f64, f64, u32)>>,
    pub counters: BTreeMap<&'static str, u64>,
}

#[derive(Default)]
pub struct Stats(pub Mutex<StatsInner>);

impl Stats {
    pub fn inc(&self, name: &'static str) {
        self.add(name, 1);
    }

    pub fn add(&self, name: &'static str, n: u64) {
        *self.0.lock().unwrap().counters.entry(name).or_default() += n;
    }

    pub fn get(&self, name: &'static str) -> u64 {
        self.0
            .lock()
            .unwrap()
            .counters
            .get(name)
            .copied()
            .unwrap_or(0)
    }

    pub fn record(&self, route: &'static str, status: u16, micros: u32, at_secs: u32) {
        let mut s = self.0.lock().unwrap();
        // `leep` runs are not HTTP exchanges; they keep only a latency row.
        if !route.starts_with("cli.") {
            *s.status.entry(status).or_default() += 1;
        }
        let r = s.routes.entry(route).or_default();
        r.count += 1;
        r.micros.push(micros);
        if route == "land" && status == 200 {
            s.land_samples.push((at_secs, micros));
        }
    }

    /// A land request or `leep land` run from `from` to `to`, for the gate.
    pub fn land_span(&self, route: &'static str, from: f64, to: f64, micros: u32) {
        let mut s = self.0.lock().unwrap();
        s.land_spans
            .entry(route)
            .or_default()
            .push((from, to, micros));
    }
}

/// Where a changeset key must be found.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Where {
    /// In the history of this ref, exactly once.
    Ref(String),
    /// Its branch was merged into main and deleted: in main, exactly once.
    Main,
    /// Its branch was deleted unmerged: nowhere to look, but never in main.
    Retired,
}

/// One changeset an agent created; `changes` is empty when the agent cannot
/// see it (a `leep` commit), which only skips the content check.
#[derive(Clone, Debug)]
pub struct Step {
    pub key: String,
    pub changes: Vec<(String, Option<Hash>)>,
}

#[derive(Clone, Debug)]
pub struct Ack {
    pub agent: String,
    pub landed: ChangesetId,
    /// Oldest first; the last one is `landed` itself.
    pub steps: Vec<Step>,
    /// The first answer arrived: `landed` is a head the ref really had.
    pub clean: bool,
    /// `landed` is a server-made copy, so file contents may be merged ones.
    pub rebased: bool,
    pub place: Where,
    /// Ledger version when `place` last changed, so a check that read the
    /// refs earlier can tell it has not seen this change.
    pub place_ver: u64,
    pub verified: bool,
}

#[derive(Default)]
pub struct LedgerInner {
    pub acks: Vec<Ack>,
    /// Indexes into `acks` per branch name.
    pub by_ref: HashMap<String, Vec<usize>>,
    /// Keys of changesets whose land answered conflicts and were dropped: no
    /// history may contain them.
    pub forbidden: HashSet<u64>,
    /// Generation of the head a branch started from.
    pub branch_base: HashMap<String, u64>,
    /// Tags agents created, with the id they pointed at.
    pub tags: HashMap<String, ChangesetId>,
    pub tags_deleted: HashSet<String>,
    /// Number of lands whose key could not be told (reverts, picks, merges).
    pub unkeyed_lands: u64,
    /// Bumped by every acknowledgement and every change of an ack's place.
    pub version: u64,
}

#[derive(Default)]
pub struct Ledger(pub Mutex<LedgerInner>);

pub fn key_hash(key: &str) -> u64 {
    fnv(key)
}

impl Ledger {
    pub fn ack(&self, mut ack: Ack) {
        let mut l = self.0.lock().unwrap();
        let idx = l.acks.len();
        if let Where::Ref(r) = &ack.place {
            l.by_ref.entry(r.clone()).or_default().push(idx);
        }
        ack.verified = false;
        l.version += 1;
        ack.place_ver = l.version;
        l.acks.push(ack);
    }

    /// The branch's lands now live in main's history.
    pub fn merge_branch(&self, name: &str) {
        let mut l = self.0.lock().unwrap();
        let idxs = l.by_ref.remove(name).unwrap_or_default();
        l.version += 1;
        let v = l.version;
        for i in idxs {
            l.acks[i].place = Where::Main;
            l.acks[i].place_ver = v;
        }
    }

    /// The branch was deleted without being merged.
    pub fn retire_branch(&self, name: &str) {
        let mut l = self.0.lock().unwrap();
        let idxs = l.by_ref.remove(name).unwrap_or_default();
        let mut keys = Vec::new();
        l.version += 1;
        let v = l.version;
        for i in idxs {
            l.acks[i].place = Where::Retired;
            l.acks[i].place_ver = v;
            keys.extend(l.acks[i].steps.iter().map(|s| key_hash(&s.key)));
        }
        l.forbidden.extend(keys);
    }

    pub fn forbid(&self, keys: &[String]) {
        let mut l = self.0.lock().unwrap();
        l.forbidden.extend(keys.iter().map(|k| key_hash(k)));
    }

    pub fn len(&self) -> usize {
        self.0.lock().unwrap().acks.len()
    }
}

pub struct ChaosEvent {
    pub start: f64,
    pub end: Option<f64>,
    pub kind: String,
}

impl ChaosEvent {
    /// Whether anything from `from` to `to` (seconds since start) falls
    /// inside this restart, or just after it.
    pub fn overlaps(&self, from: f64, to: f64) -> bool {
        to >= self.start - 0.5 && self.end.is_none_or(|end| from <= end + CHAOS_MARGIN_SECS)
    }
}

pub struct Shared {
    pub args: Args,
    pub run_id: String,
    pub start: Instant,
    pub stop: AtomicBool,
    pub stats: Stats,
    pub violations: Mutex<Vec<Violation>>,
    pub chaos: Mutex<Vec<ChaosEvent>>,
    pub ledger: Ledger,
    /// Milliseconds since start of each agent's last completed iteration.
    pub beats: Vec<AtomicU64>,
    /// Per agent, the command or request it is in now and when it started
    /// (ms since the start), so a stall names what it waits on.
    pub doing: Vec<std::sync::Mutex<Option<(String, u64)>>>,
    pub iterations: AtomicU64,
    /// When the measured run began, in milliseconds since `start`; setup
    /// before it counts as negative time.
    pub run0_ms: AtomicU64,
    /// The final checks run with the swarm stopped; a violation then keeps
    /// them going so the report shows everything that is wrong.
    pub finishing: AtomicBool,
    /// The final step running now and when it began, for the progress line.
    pub final_step: Mutex<Option<(String, Instant)>>,
    /// What the final steps are bounded by, set when the swarm stops.
    pub final_limit: Mutex<Option<crate::final_limit::FinalLimit>>,
    /// Each final step's name, seconds taken and whether it ran out of time.
    pub final_times: Mutex<Vec<(String, f64, bool)>>,
    /// When a violation stopped the swarm before `--duration`: the second it
    /// stopped at and the violation's kind.
    pub stopped_early: Mutex<Option<(f64, String)>>,
    /// What a capture of evidence needs; set only when the run owns its
    /// server and stores.
    pub evidence: std::sync::OnceLock<std::sync::Arc<crate::evidence::Ctx>>,
    /// Trees evidence was captured for (at most a few per run).
    pub evidence_seen: Mutex<HashSet<String>>,
    /// Set before the final steps: no capture starts after it.
    pub evidence_closed: AtomicBool,
    /// Captures in flight; awaited before the final steps.
    pub evidence_tasks: Mutex<Vec<tokio::task::JoinHandle<()>>>,
    /// Each CLI agent's latest commands with their output, by agent label,
    /// with the key sequence number current when each ran.
    pub cli_log: Mutex<HashMap<String, VecDeque<(u64, String)>>>,
    /// The CLI's output around each key a history check found wrong, for
    /// the report.
    pub cli_output: Mutex<BTreeMap<String, Vec<String>>>,
    /// The run's tokens: replaced in anything kept of a command's output.
    pub secrets: Mutex<Vec<String>>,
}

/// Commands kept per CLI agent.
const CLI_LOG_LEN: usize = 200;
/// Characters kept of a command's stdout and of its stderr.
const CLI_LOG_CHARS: usize = 1500;

impl Shared {
    pub fn new(args: Args, run_id: String, agents: usize) -> Shared {
        Shared {
            args,
            run_id,
            start: Instant::now(),
            stop: AtomicBool::new(false),
            stats: Stats::default(),
            violations: Mutex::new(Vec::new()),
            chaos: Mutex::new(Vec::new()),
            ledger: Ledger::default(),
            beats: (0..agents).map(|_| AtomicU64::new(0)).collect(),
            doing: (0..agents).map(|_| std::sync::Mutex::new(None)).collect(),
            iterations: AtomicU64::new(0),
            run0_ms: AtomicU64::new(0),
            finishing: AtomicBool::new(false),
            final_step: Mutex::new(None),
            final_limit: Mutex::new(None),
            final_times: Mutex::new(Vec::new()),
            stopped_early: Mutex::new(None),
            evidence: std::sync::OnceLock::new(),
            evidence_seen: Mutex::new(HashSet::new()),
            evidence_closed: AtomicBool::new(false),
            evidence_tasks: Mutex::new(Vec::new()),
            cli_log: Mutex::new(HashMap::new()),
            cli_output: Mutex::new(BTreeMap::new()),
            secrets: Mutex::new(Vec::new()),
        }
    }

    /// Never keep `token` in a report.
    pub fn keep_secret(&self, token: &str) {
        let t = token.trim();
        if !t.is_empty() {
            self.secrets.lock().unwrap().push(t.to_string());
        }
    }

    /// `text` with every token of the run replaced.
    pub fn redact(&self, text: &str) -> String {
        let mut out = text.to_string();
        for t in self.secrets.lock().unwrap().iter() {
            out = out.replace(t.as_str(), "[token]");
        }
        out
    }

    /// Keep what one `leep` command by CLI agent `label` printed.
    pub fn cli_record(&self, label: &str, seq: u64, args: &[&str], out: &crate::cli_agent::Out) {
        let cut = |t: &str| -> String {
            let t = t.trim_end();
            match t.char_indices().nth(CLI_LOG_CHARS) {
                Some((i, _)) => format!("{}...", &t[..i]),
                None => t.to_string(),
            }
        };
        // Redacted before it is cut, so a cut cannot leave part of a token.
        let line = format!(
            "[{:.1}s] leep {} -> exit {}\n  stdout: {}\n  stderr: {}",
            self.now_secs(),
            self.redact(&args.join(" ")),
            out.code,
            cut(&self.redact(&out.stdout)),
            cut(&self.redact(&out.stderr))
        );
        let mut log = self.cli_log.lock().unwrap();
        let q = log.entry(label.to_string()).or_default();
        if q.len() == CLI_LOG_LEN {
            q.pop_front();
        }
        q.push_back((seq, line));
    }

    /// When `key` (`RUN:LABEL:SEQ`) is one a CLI agent made, keep and print
    /// that agent's commands from the key's commit to the one after the
    /// next, where a duplicate of it would be made and landed.
    pub fn cli_evidence(&self, key: &str) {
        let mut parts = key.rsplitn(3, ':');
        let (Some(seq), Some(label)) = (parts.next(), parts.next()) else {
            return;
        };
        let Ok(seq) = seq.parse::<u64>() else {
            return;
        };
        let lines: Vec<String> = match self.cli_log.lock().unwrap().get(label) {
            Some(q) => q
                .iter()
                .filter(|(s, _)| (seq..=seq + 2).contains(s))
                .map(|(_, l)| l.clone())
                .collect(),
            None => return,
        };
        let mut out = self.cli_output.lock().unwrap();
        if out.contains_key(key) || out.len() >= 5 {
            return;
        }
        eprintln!("CLI output around {key}:");
        for l in &lines {
            eprintln!("{l}");
        }
        out.insert(key.to_string(), lines);
    }

    /// The longest a final step may run: what was set when the swarm
    /// stopped, or before that what the flags alone give.
    pub fn final_step_limit(&self) -> std::time::Duration {
        self.final_limit
            .lock()
            .unwrap()
            .as_ref()
            .map(|l| l.limit)
            .unwrap_or_else(|| crate::final_limit::choose(self.args.final_step_timeout, None).limit)
    }

    /// Record how long the final step `step` took.
    pub fn final_step_took(&self, step: &str, secs: f64, timed_out: bool) {
        self.final_times
            .lock()
            .unwrap()
            .push((step.to_string(), secs, timed_out));
    }

    /// Name the final step that starts now, for the progress line.
    pub fn final_step(&self, step: &str) {
        eprintln!(
            "[final] {step} starts at {:.0}s (limit {})",
            self.now_secs(),
            crate::util::fmt_secs(self.final_step_limit())
        );
        *self.final_step.lock().unwrap() = Some((step.to_string(), Instant::now()));
    }

    /// Seconds since the measured run began.
    pub fn now_secs(&self) -> f64 {
        self.start.elapsed().as_secs_f64() - self.run0_ms.load(Ordering::Relaxed) as f64 / 1000.0
    }

    /// Setup is over: restart the clock and give every agent a fresh beat.
    pub fn start_run(&self) {
        let now = self.start.elapsed().as_millis() as u64;
        self.run0_ms.store(now, Ordering::Relaxed);
        for b in &self.beats {
            b.store(now, Ordering::Relaxed);
        }
    }

    pub fn stopped(&self) -> bool {
        self.stop.load(Ordering::Relaxed)
    }

    /// Note that `agent` started `what` (`None`: finished it).
    pub fn doing(&self, agent: usize, what: Option<String>) {
        if let Some(d) = self.doing.get(agent) {
            let at = self.start.elapsed().as_millis() as u64;
            *d.lock().unwrap_or_else(|e| e.into_inner()) = what.map(|w| (w, at));
        }
    }

    /// What `agent` is in now, and for how long, for a stall's message.
    pub fn doing_now(&self, agent: usize) -> String {
        let now = self.start.elapsed().as_millis() as u64;
        match self
            .doing
            .get(agent)
            .and_then(|d| d.lock().unwrap_or_else(|e| e.into_inner()).clone())
        {
            Some((what, at)) => format!("in `{what}` for {}s", now.saturating_sub(at) / 1000),
            None => "between commands".to_string(),
        }
    }

    /// `agent` is alive but idle by design (thinking between iterations):
    /// not a stall, though not an iteration either.
    pub fn alive(&self, agent: usize) {
        if let Some(b) = self.beats.get(agent) {
            b.store(self.start.elapsed().as_millis() as u64, Ordering::Relaxed);
        }
    }

    pub fn beat(&self, agent: usize) {
        self.iterations.fetch_add(1, Ordering::Relaxed);
        if let Some(b) = self.beats.get(agent) {
            b.store(self.start.elapsed().as_millis() as u64, Ordering::Relaxed);
        }
    }

    /// Record a broken invariant or threshold. The run stops at once unless
    /// `--no-fail-fast`, so the stores still show what went wrong.
    pub fn violate(&self, kind: &str, detail: impl Into<String>) {
        let detail = detail.into();
        let at = self.now_secs();
        eprintln!("VIOLATION [{kind}] at {at:.1}s: {detail}");
        crate::evidence::on_violation(self, kind, &detail);
        let mut v = self.violations.lock().unwrap();
        // A run in trouble repeats itself; keep the report readable.
        let same = v.iter().filter(|x| x.kind == kind).count();
        if same < 20 {
            v.push(Violation {
                at_secs: at,
                kind: kind.to_string(),
                detail,
                judged: false,
            });
        }
        drop(v);
        self.stats.inc("violations");
        if !self.args.no_fail_fast && !self.finishing.load(Ordering::Relaxed) {
            self.stop.store(true, Ordering::Relaxed);
        }
    }

    /// When the swarm stopped before `deadline` (seconds), which only a
    /// violation does without `--no-fail-fast`: record it for the report
    /// and return the line that says so.
    pub fn note_stopped_early(&self, run_secs: f64, deadline: f64) -> Option<String> {
        if !self.stopped() {
            return None;
        }
        let first = self.violations.lock().unwrap().first().cloned();
        let (kind, detail) = first
            .map(|v| (v.kind, v.detail))
            .unwrap_or_else(|| ("unknown".into(), "no violation recorded".into()));
        *self.stopped_early.lock().unwrap() = Some((run_secs, kind.clone()));
        Some(format!(
            "the run stopped early, at {run_secs:.0}s of {deadline:.0}s, on a violation: \
             [{kind}] {detail}; the final checks run on the stores as it left them"
        ))
    }

    pub fn violation_count(&self) -> usize {
        self.violations.lock().unwrap().len()
    }

    pub fn chaos_begin(&self, kind: &str) -> usize {
        let mut c = self.chaos.lock().unwrap();
        c.push(ChaosEvent {
            start: self.now_secs(),
            end: None,
            kind: kind.to_string(),
        });
        c.len() - 1
    }

    pub fn chaos_end(&self, idx: usize) {
        let now = self.now_secs();
        if let Some(e) = self.chaos.lock().unwrap().get_mut(idx) {
            e.end = Some(now);
        }
    }

    /// Is `t` (seconds since start) inside a restart, or just after one?
    pub fn in_chaos(&self, t: f64) -> bool {
        self.chaos.lock().unwrap().iter().any(|e| e.overlaps(t, t))
    }
}

/// `<<SOAK:run:agent:n>>`: unique, with delimiters so no token is a prefix of
/// another.
pub fn token_for(key: &str) -> String {
    format!("<<SOAK:{key}>>")
}

/// The key of a changeset message that starts `soak <key> `, if any. Reverts,
/// merges and cherry-picks have other messages and carry no key.
pub fn key_of_message(msg: &str) -> Option<&str> {
    let rest = msg.strip_prefix("soak ")?;
    rest.split_whitespace().next()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn ack(key: &str, place: Where) -> Ack {
        Ack {
            agent: "a00".into(),
            landed: ChangesetId(Hash::of_blob(key.as_bytes())),
            steps: vec![Step {
                key: key.into(),
                changes: Vec::new(),
            }],
            clean: true,
            rebased: false,
            place,
            place_ver: 0,
            verified: false,
        }
    }

    #[test]
    fn keys_come_only_from_soak_messages() {
        assert_eq!(
            key_of_message("soak r:a01:0000007 edit x"),
            Some("r:a01:0000007")
        );
        assert_eq!(key_of_message("Revert \"soak r:a01:0000007 edit x\""), None);
        assert_eq!(key_of_message("Merge feature/a into main"), None);
        assert_eq!(token_for("r:a01:7"), "<<SOAK:r:a01:7>>");
    }

    #[test]
    fn branch_lands_move_with_their_branch() {
        let l = Ledger::default();
        l.ack(ack("k1", Where::Ref("feature/a-1".into())));
        l.ack(ack("k2", Where::Ref("feature/a-2".into())));
        l.ack(ack("k3", Where::Ref("main".into())));
        l.merge_branch("feature/a-1");
        l.retire_branch("feature/a-2");
        let g = l.0.lock().unwrap();
        assert_eq!(g.acks[0].place, Where::Main);
        assert_eq!(g.acks[1].place, Where::Retired);
        assert_eq!(g.acks[2].place, Where::Ref("main".into()));
        // Only what was dropped unmerged may never show up in main.
        assert!(g.forbidden.contains(&key_hash("k2")) && !g.forbidden.contains(&key_hash("k1")));
    }

    #[test]
    fn a_run_stopped_by_a_violation_says_so() {
        let args = <crate::config::Args as clap::Parser>::parse_from(["leep-soak"]);
        let sh = Shared::new(args, "r".into(), 1);
        assert_eq!(sh.note_stopped_early(120.0, 120.0), None);
        assert!(sh.stopped_early.lock().unwrap().is_none());
        sh.violate("deadlock", "agent 3 made no progress for 120s");
        sh.violate("stall", "a later one");
        let line = sh.note_stopped_early(41.2, 120.0).unwrap();
        assert_eq!(
            line,
            "the run stopped early, at 41s of 120s, on a violation: [deadlock] agent 3 made no \
             progress for 120s; the final checks run on the stores as it left them"
        );
        let (at, kind) = sh.stopped_early.lock().unwrap().clone().unwrap();
        assert_eq!((at, kind.as_str()), (41.2, "deadlock"));
    }

    #[test]
    fn with_no_fail_fast_a_violation_does_not_stop_the_run() {
        let args =
            <crate::config::Args as clap::Parser>::parse_from(["leep-soak", "--no-fail-fast"]);
        let sh = Shared::new(args, "r".into(), 1);
        sh.violate("deadlock", "x");
        assert_eq!(sh.note_stopped_early(120.0, 120.0), None);
    }

    #[test]
    fn a_wrong_key_brings_the_cli_output_around_it() {
        let args = <crate::config::Args as clap::Parser>::parse_from(["leep-soak"]);
        let sh = Shared::new(args, "r".into(), 1);
        let out = |s: &str| crate::cli_agent::Out {
            code: 0,
            stdout: s.into(),
            stderr: String::new(),
        };
        sh.keep_secret("s3cr3t-value");
        for seq in 7..12 {
            sh.cli_record(
                "c00",
                seq,
                &["land"],
                &out(&format!("step {seq} s3cr3t-value")),
            );
        }
        sh.cli_evidence("r:c00:0000009");
        sh.cli_evidence("r:a01:0000009");
        let got = sh.cli_output.lock().unwrap().clone();
        assert_eq!(got.keys().collect::<Vec<_>>(), ["r:c00:0000009"]);
        let lines = &got["r:c00:0000009"];
        assert_eq!(lines.len(), 3, "{lines:?}");
        assert!(lines[0].contains("stdout: step 9") && lines[2].contains("stdout: step 11"));
        assert!(lines
            .iter()
            .all(|l| !l.contains("s3cr3t") && l.contains("[token]")));
    }

    #[test]
    fn restarts_attribute_a_window_and_a_margin() {
        let args = <crate::config::Args as clap::Parser>::parse_from(["leep-soak"]);
        let sh = Shared::new(args, "r".into(), 1);
        assert!(!sh.in_chaos(sh.now_secs()));
        let i = sh.chaos_begin("SIGKILL");
        assert!(sh.in_chaos(sh.now_secs()));
        sh.chaos_end(i);
        assert!(
            sh.in_chaos(sh.now_secs()),
            "stragglers just after the restart"
        );
        assert!(!sh.in_chaos(sh.now_secs() + 10.0));
    }

    /// A span overlaps a restart if any part of it does, even when both of
    /// its ends are outside.
    #[test]
    fn a_span_across_a_restart_overlaps_it() {
        let e = ChaosEvent {
            start: 10.0,
            end: Some(20.0),
            kind: "SIGTERM".into(),
        };
        assert!(e.overlaps(5.0, 30.0));
        assert!(e.overlaps(5.0, 10.0) && e.overlaps(22.0, 30.0));
        assert!(!e.overlaps(1.0, 9.0) && !e.overlaps(24.0, 30.0));
        let open = ChaosEvent { end: None, ..e };
        assert!(open.overlaps(100.0, 101.0) && !open.overlaps(1.0, 9.0));
    }
}
