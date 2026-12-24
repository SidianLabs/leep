//! What an operator does beside the swarm: run the server (and restart it),
//! garbage-collect, warm the search index.

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::sync::atomic::{AtomicU16, AtomicU32, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant};

use anyhow::{bail, Context, Result};
use serde::Serialize;
use sqlx::{Connection, PgConnection};
use tokio::process::{Child, Command};
use tokio::sync::Mutex;

use crate::invariants::Checker;
use crate::shared::Shared;
use crate::util::Rng;

/// Where the server keeps its state, and how to reach the same stores.
#[derive(Clone, Debug)]
pub struct Stores {
    pub meta: String,
    pub blobs: String,
    /// Directory behind a `file://` blob store, for its size.
    pub blob_dir: Option<PathBuf>,
}

/// Size and health numbers read from Postgres.
#[derive(Clone, Debug, Default, Serialize)]
pub struct PgStats {
    pub db_bytes: i64,
    pub deadlocks: i64,
    pub connections: i64,
    pub tables: BTreeMap<String, i64>,
}

pub async fn pg_stats(url: &str) -> Result<PgStats> {
    let mut c = PgConnection::connect(url).await?;
    let row: (i64, i64) = sqlx::query_as(
        "SELECT pg_database_size(current_database()), \
         COALESCE((SELECT deadlocks FROM pg_stat_database WHERE datname = current_database()), 0)::bigint",
    )
    .fetch_one(&mut c)
    .await?;
    let conns: (i64,) =
        sqlx::query_as("SELECT count(*) FROM pg_stat_activity WHERE datname = current_database()")
            .fetch_one(&mut c)
            .await?;
    let tables: Vec<(String, i64)> = sqlx::query_as(
        "SELECT relname::text, pg_total_relation_size(oid)::bigint FROM pg_class \
         WHERE relkind = 'r' AND relnamespace = 'public'::regnamespace",
    )
    .fetch_all(&mut c)
    .await?;
    Ok(PgStats {
        db_bytes: row.0,
        deadlocks: row.1,
        connections: conns.0,
        tables: tables.into_iter().collect(),
    })
}

/// Bytes under a directory (0 when it is not there).
pub fn dir_size(dir: &Path) -> u64 {
    let mut total = 0;
    let mut stack = vec![dir.to_path_buf()];
    while let Some(d) = stack.pop() {
        let Ok(rd) = std::fs::read_dir(&d) else {
            continue;
        };
        for e in rd.flatten() {
            match e.file_type() {
                Ok(t) if t.is_dir() => stack.push(e.path()),
                Ok(_) => total += e.metadata().map(|m| m.len()).unwrap_or(0),
                Err(_) => {}
            }
        }
    }
    total
}

#[derive(Clone)]
pub struct ServerConfig {
    pub bin_dir: PathBuf,
    pub stores: Stores,
    /// 0: any; the port the first start got is kept for restarts.
    pub port: u16,
    pub metrics_port: u16,
    pub log: PathBuf,
    pub extra: Vec<String>,
    /// `extra` for [`Server::fresh`]: sign-in only, background workers off.
    pub quiet: Vec<String>,
    pub request_timeout: Duration,
}

/// Every background worker of `leep-server` off: the warmer and the blame
/// warmer, both repacks, auto-compaction, search retention and derived
/// segment passes. With the fence at ten years the sweep every start runs
/// removes no retired pack; it still clears what a killed pack write left,
/// under the store's repack lock, as any restart does. Reads still derive
/// a missing index row on demand (written only if new, as any read does).
pub const QUIET_FLAGS: [&str; 17] = [
    "--no-migrate",
    "--indexing",
    "off",
    "--warm-blame-paths",
    "0",
    "--background-repack",
    "off",
    "--background-repack-fence",
    "3650d",
    "--auto-repack",
    "off",
    "--auto-compact",
    "off",
    "--search-retention",
    "off",
    "--derived-segments",
    "off",
];

/// The `leep-server` this run owns.
pub struct Server {
    cfg: ServerConfig,
    child: Mutex<Option<Child>>,
    pub pid: AtomicU32,
    pub incarnation: AtomicU32,
    /// Where it listens: `cfg`'s ports until a start reads the bound ones
    /// from its log, which restarts then bind again.
    port: AtomicU16,
    metrics_port: AtomicU16,
}

impl Server {
    pub fn new(cfg: ServerConfig) -> Server {
        Server {
            child: Mutex::new(None),
            pid: AtomicU32::new(0),
            incarnation: AtomicU32::new(0),
            port: AtomicU16::new(cfg.port),
            metrics_port: AtomicU16::new(cfg.metrics_port),
            cfg,
        }
    }

    pub fn url(&self) -> String {
        format!("http://127.0.0.1:{}", self.port.load(Ordering::Relaxed))
    }

    /// Another server on the same stores, on ports of its own, logging to
    /// `log`: a handle with empty caches and no background worker
    /// ([`QUIET_FLAGS`]), so it changes nothing the run is testing.
    pub fn fresh(&self, log: PathBuf) -> Server {
        Server::new(ServerConfig {
            port: 0,
            metrics_port: 0,
            log,
            extra: self.cfg.quiet.clone(),
            ..self.cfg.clone()
        })
    }

    pub fn metrics_url(&self) -> String {
        format!(
            "http://127.0.0.1:{}/metrics",
            self.metrics_port.load(Ordering::Relaxed)
        )
    }

    pub async fn start(&self) -> Result<()> {
        // Counted before the spawn, with the last process gone: a scrape
        // the new one answers is then never read as the old one's. A
        // failed start still counts, as a restart in the chaos events does.
        self.incarnation.fetch_add(1, Ordering::Relaxed);
        let log = std::fs::OpenOptions::new()
            .create(true)
            .append(true)
            .open(&self.cfg.log)?;
        let from = log.metadata()?.len();
        let err = log.try_clone()?;
        let (port, metrics_port) = (
            self.port.load(Ordering::Relaxed),
            self.metrics_port.load(Ordering::Relaxed),
        );
        let mut child = Command::new(self.cfg.bin_dir.join("leep-server"))
            .args(["--listen", &format!("127.0.0.1:{port}")])
            .args(["--meta", &self.cfg.stores.meta])
            .args(["--blobs", &self.cfg.stores.blobs])
            .args(["--metrics-listen", &format!("127.0.0.1:{metrics_port}")])
            .args([
                "--request-timeout",
                &format!("{}s", self.cfg.request_timeout.as_secs()),
            ])
            .args(&self.cfg.extra)
            // The listening lines say where it bound; health alone could
            // come from whatever else took the port meanwhile.
            .env("RUST_LOG", "warn,leep_server::listening=info")
            .stdin(Stdio::null())
            .stdout(log)
            .stderr(err)
            .kill_on_drop(true)
            .spawn()
            .context("spawning leep-server")?;
        let bound = self.wait_listening(&mut child, from).await;
        let (addr, metrics) = match bound {
            Ok(a) => a,
            Err(e) => {
                let _ = child.kill().await;
                return Err(e);
            }
        };
        for (want, got, what) in [(port, addr, "listen"), (metrics_port, metrics, "metrics")] {
            if want != 0 && want != got {
                let _ = child.kill().await;
                bail!("leep-server told to {what} on port {want} bound {got}");
            }
        }
        self.port.store(addr, Ordering::Relaxed);
        self.metrics_port.store(metrics, Ordering::Relaxed);
        self.pid.store(child.id().unwrap_or(0), Ordering::Relaxed);
        *self.child.lock().await = Some(child);
        self.wait_healthy().await
    }

    /// The ports in this start's listening lines, past byte `from` of the
    /// log. A server that exits first (its address taken) fails the start
    /// with the log's last lines, which hold the bind error.
    ///
    /// Needs a `leep-server` as new as this soak (`--bin-dir` from the same
    /// tree or later): an older one logs those lines under `leep_server`,
    /// which the `warn` filter hides, so its start times out here.
    async fn wait_listening(&self, child: &mut Child, from: u64) -> Result<(u16, u16)> {
        let deadline = Instant::now() + Duration::from_secs(60);
        loop {
            // Exit first, then read: a server that logged its lines and
            // exited is still seen to have logged them.
            let exited = child.try_wait()?;
            let new = read_after(&self.cfg.log, from).await;
            let new = String::from_utf8_lossy(&new);
            // Whole lines only: `addr=127.0.0.1:12` may be the start of
            // port 12345.
            let whole = &new[..new.rfind('\n').map_or(0, |i| i + 1)];
            let port_of = |what: &str| {
                whole
                    .lines()
                    .filter(|l| l.contains(what))
                    .find_map(|l| l.split_whitespace().find_map(|w| w.strip_prefix("addr=")))
                    .and_then(|a| a.parse::<std::net::SocketAddr>().ok())
                    .map(|a| a.port())
            };
            if let (Some(a), Some(m)) = (
                port_of("leep-server listening"),
                port_of("metrics listening on /metrics"),
            ) {
                return Ok((a, m));
            }
            if exited.is_some() || Instant::now() > deadline {
                let lines: Vec<&str> = new.lines().collect();
                let tail = lines[lines.len().saturating_sub(20)..].join("\n");
                bail!(
                    "leep-server did not say where it listens ({}; a leep-server older \
                     than this soak never does at warn); {}:\n{tail}",
                    exited.map_or("60s".to_string(), |s| format!("exited: {s}")),
                    self.cfg.log.display()
                );
            }
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    }

    async fn wait_healthy(&self) -> Result<()> {
        let client = reqwest::Client::builder().no_proxy().build()?;
        let url = format!("{}/v1/health", self.url());
        let deadline = Instant::now() + Duration::from_secs(60);
        loop {
            if let Some(c) = self.child.lock().await.as_mut() {
                if let Some(st) = c.try_wait()? {
                    bail!(
                        "leep-server exited early ({st}); see {}",
                        self.cfg.log.display()
                    );
                }
            }
            if let Ok(r) = client
                .get(&url)
                .timeout(Duration::from_secs(2))
                .send()
                .await
            {
                if r.status().is_success() {
                    return Ok(());
                }
            }
            if Instant::now() > deadline {
                bail!(
                    "leep-server not healthy within 60s; see {}",
                    self.cfg.log.display()
                );
            }
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
    }

    /// Stop the server. `graceful` sends SIGTERM and waits (SIGKILL after
    /// 30s); otherwise SIGKILL at once. Returns what actually happened.
    pub async fn stop(&self, graceful: bool) -> &'static str {
        let mut guard = self.child.lock().await;
        let Some(mut child) = guard.take() else {
            return "not running";
        };
        if graceful {
            if let Some(pid) = child.id() {
                let _ = Command::new("kill")
                    .args(["-TERM", &pid.to_string()])
                    .status()
                    .await;
            }
            match tokio::time::timeout(Duration::from_secs(30), child.wait()).await {
                Ok(_) => return "SIGTERM",
                Err(_) => {
                    let _ = child.start_kill();
                    let _ = child.wait().await;
                    return "SIGTERM timed out, SIGKILL";
                }
            }
        }
        let _ = child.start_kill();
        let _ = child.wait().await;
        "SIGKILL"
    }
}

/// When restart `i` of `restarts` in a run of `total` seconds is due: the
/// restarts split the run evenly, each moved by up to a fifth of a share
/// either way (`u` in [0, 1) from the run's seeded rng).
pub fn chaos_at(total: f64, i: usize, restarts: usize, u: f64) -> f64 {
    let share = 1.0 / (restarts as f64 + 1.0);
    total * ((i as f64 + 1.0) * share + (u - 0.5) * 0.4 * share)
}

/// Seeded restarts spread over the run: two graceful for each SIGKILL.
pub async fn chaos_loop(server: Arc<Server>, sh: Arc<Shared>, restarts: usize) {
    let mut rng = Rng::new(sh.args.seed ^ 0xC4A05);
    let total = sh.args.duration.as_secs_f64();
    for i in 0..restarts {
        let at = chaos_at(total, i, restarts, rng.unit());
        while sh.now_secs() < at {
            if sh.stopped() {
                return;
            }
            tokio::time::sleep(Duration::from_millis(200)).await;
        }
        let graceful = i % 3 != 2;
        let idx = sh.chaos_begin(if graceful { "SIGTERM" } else { "SIGKILL" });
        let how = server.stop(graceful).await;
        eprintln!("chaos: restart {} of {restarts}: {how}", i + 1);
        tokio::time::sleep(Duration::from_millis(300 + rng.below(1200) as u64)).await;
        match server.start().await {
            Ok(()) => sh.chaos_end(idx),
            Err(e) => {
                sh.violate("server_start", format!("restart failed: {e:#}"));
                return;
            }
        }
        sh.stats.inc(if graceful {
            "restarts_sigterm"
        } else {
            "restarts_sigkill"
        });
    }
}

#[derive(Clone, Debug, Default, Serialize)]
pub struct GcRun {
    pub at_secs: f64,
    pub took_secs: f64,
    pub numbers: BTreeMap<String, u64>,
    /// `None` when the run ended before the check could start.
    pub verified: Option<bool>,
}

/// Parse lines like `condemned: 12 blobs, 3400 bytes` and `collect: rescued
/// by reference: 3` into numbers.
pub fn parse_gc_output(text: &str) -> BTreeMap<String, u64> {
    let mut m = BTreeMap::new();
    for line in text.lines() {
        let Some((k, v)) = line.rsplit_once(": ") else {
            continue;
        };
        let nums: Vec<u64> = v
            .split(|c: char| !c.is_ascii_digit())
            .filter_map(|x| x.parse().ok())
            .collect();
        match nums.as_slice() {
            [n] => {
                m.insert(k.trim().to_string(), *n);
            }
            [n, b] => {
                m.insert(k.trim().to_string(), *n);
                m.insert(format!("{} (bytes)", k.trim()), *b);
            }
            _ => {}
        }
    }
    m
}

pub fn gc_durations(timeout: Duration) -> (Duration, Duration) {
    let grace = (timeout * 2).max(Duration::from_secs(20));
    // Above the server's request timeout, the rule of ADR 0012, with margin
    // for a loaded machine.
    let fence = timeout + timeout / 2 + Duration::from_secs(2);
    (grace, fence)
}

/// One changeset sweep (condemn, fence, collect) beside the swarm, with the
/// soak's scaled-down grace and fence. Returns the changesets it deleted.
async fn sweep_changesets(
    bin_dir: &std::path::Path,
    stores: &Stores,
    grace: Duration,
    fence: Duration,
    log: &std::path::Path,
    at: f64,
) -> Result<u64, String> {
    let out = Command::new(bin_dir.join("leep-server"))
        .args(["gc", "--meta", &stores.meta, "--blobs", &stores.blobs])
        .args(["--unreachable", "--rate", "0", "--index-fence", "1s"])
        .args(["--changeset-grace", &format!("{}s", grace.as_secs())])
        .args(["--fence", &format!("{}s", fence.as_secs())])
        .arg("--unsafe-fence")
        .env("RUST_LOG", "warn")
        .stdin(Stdio::null())
        .kill_on_drop(true)
        .output()
        .await
        .map_err(|e| format!("could not run gc --unreachable: {e}"))?;
    let text = String::from_utf8_lossy(&out.stdout).into_owned();
    let _ = std::fs::OpenOptions::new()
        .create(true)
        .append(true)
        .open(log)
        .and_then(|mut f| {
            use std::io::Write;
            writeln!(
                f,
                "--- gc --unreachable at {at:.0}s (exit {})\n{text}{}",
                out.status,
                String::from_utf8_lossy(&out.stderr)
            )
        });
    if !out.status.success() {
        return Err(format!(
            "gc --unreachable failed ({}): {}",
            out.status,
            String::from_utf8_lossy(&out.stderr)
                .chars()
                .take(400)
                .collect::<String>()
        ));
    }
    Ok(parse_gc_output(&text).get("deleted").copied().unwrap_or(0))
}

pub async fn gc_loop(
    bin_dir: PathBuf,
    stores: Stores,
    sh: Arc<Shared>,
    checker: Arc<Mutex<Checker>>,
    runs: Arc<std::sync::Mutex<Vec<GcRun>>>,
    every: Duration,
    log: PathBuf,
) {
    let (grace, fence) = gc_durations(sh.args.request_timeout);
    let mut next = Instant::now() + every;
    while !sh.stopped() {
        tokio::time::sleep(Duration::from_millis(250)).await;
        if Instant::now() < next {
            continue;
        }
        let t0 = Instant::now();
        let at = sh.now_secs();
        let out = Command::new(bin_dir.join("leep-server"))
            .args(["gc", "--meta", &stores.meta, "--blobs", &stores.blobs])
            .args(["--grace", &format!("{}s", grace.as_secs())])
            .args(["--fence", &format!("{}s", fence.as_secs())])
            // The soak's fence is scaled down with its servers' timeouts.
            .arg("--unsafe-fence")
            .env("RUST_LOG", "warn")
            .stdin(Stdio::null())
            .kill_on_drop(true)
            .output()
            .await;
        let out = match out {
            Ok(o) => o,
            Err(e) => {
                sh.violate("gc", format!("could not run gc: {e}"));
                return;
            }
        };
        let text = String::from_utf8_lossy(&out.stdout).into_owned();
        let _ = std::fs::OpenOptions::new()
            .create(true)
            .append(true)
            .open(&log)
            .and_then(|mut f| {
                use std::io::Write;
                writeln!(
                    f,
                    "--- gc at {at:.0}s (exit {})\n{text}{}",
                    out.status,
                    String::from_utf8_lossy(&out.stderr)
                )
            });
        if !out.status.success() {
            // A GC that races a restart may lose its database connection; the
            // next run repeats it (ADR 0012: a crashed run is safe).
            if sh.in_chaos(sh.now_secs()) {
                sh.stats.inc("gc_failed_during_restart");
                next = Instant::now() + every;
                continue;
            }
            sh.violate(
                "gc",
                format!(
                    "gc failed ({}): {}",
                    out.status,
                    String::from_utf8_lossy(&out.stderr)
                        .chars()
                        .take(400)
                        .collect::<String>()
                ),
            );
            return;
        }
        let mut numbers = parse_gc_output(&text);
        if sh.args.sweep_changesets {
            match sweep_changesets(&bin_dir, &stores, grace, fence, &log, at).await {
                Ok(n) => {
                    sh.stats.add("gc_changesets_deleted", n);
                    numbers.insert("changesets deleted".into(), n);
                }
                Err(e) if sh.in_chaos(sh.now_secs()) => {
                    let _ = e;
                    sh.stats.inc("gc_failed_during_restart");
                }
                Err(e) => {
                    sh.violate("gc", e);
                    return;
                }
            }
        }
        sh.stats.inc("gc_runs");
        sh.stats.add(
            "gc_blobs_deleted",
            numbers.get("deleted").copied().unwrap_or(0),
        );
        sh.stats.add(
            "gc_blobs_condemned",
            numbers.get("condemned").copied().unwrap_or(0),
        );
        // Nothing reachable may be gone, now that the collect has finished.
        let verified = {
            let mut c = checker.lock().await;
            match c.verify_reachable().await {
                Ok(()) => Some(true),
                Err(crate::api::Fail::Stop) => None,
                Err(_) => Some(false),
            }
        };
        runs.lock().unwrap().push(GcRun {
            at_secs: at,
            took_secs: t0.elapsed().as_secs_f64(),
            numbers,
            verified,
        });
        next = Instant::now() + every;
    }
}

#[derive(Clone, Debug, Default, Serialize)]
pub struct DeriveRun {
    pub at_secs: f64,
    pub elapsed_secs: f64,
    pub blob_rows: u64,
    pub tree_rows: u64,
}

pub async fn derive_loop(
    bin_dir: PathBuf,
    stores: Stores,
    sh: Arc<Shared>,
    runs: Arc<std::sync::Mutex<Vec<DeriveRun>>>,
    every: Duration,
) {
    let mut next = Instant::now() + every / 2;
    while !sh.stopped() {
        tokio::time::sleep(Duration::from_millis(250)).await;
        if Instant::now() < next {
            continue;
        }
        let t0 = Instant::now();
        let at = sh.now_secs();
        let out = Command::new(bin_dir.join("leep-server"))
            .args(["derive-search", "main"])
            .args(["--meta", &stores.meta, "--blobs", &stores.blobs])
            .env("RUST_LOG", "warn")
            .stdin(Stdio::null())
            .kill_on_drop(true)
            .output()
            .await;
        next = Instant::now() + every;
        let Ok(out) = out else {
            continue;
        };
        if !out.status.success() {
            if sh.in_chaos(sh.now_secs()) {
                continue;
            }
            sh.violate(
                "derive_search",
                format!(
                    "derive-search failed ({}): {}",
                    out.status,
                    String::from_utf8_lossy(&out.stderr)
                        .chars()
                        .take(400)
                        .collect::<String>()
                ),
            );
            return;
        }
        let n = parse_gc_output(&String::from_utf8_lossy(&out.stdout));
        runs.lock().unwrap().push(DeriveRun {
            at_secs: at,
            elapsed_secs: t0.elapsed().as_secs_f64(),
            blob_rows: n.get("blob rows derived").copied().unwrap_or(0),
            tree_rows: n.get("tree rows derived").copied().unwrap_or(0),
        });
        sh.stats.inc("derive_runs");
    }
}

/// One `leep-server backup` (ADR 0026) into `dir`; returns the manifest, or
/// says why not. A backup that exits 1 sealed a snapshot whose check found
/// problems, which is the violation this exists to catch.
fn backup_command(bin_dir: &Path, stores: &Stores, dir: &Path) -> Command {
    let mut c = Command::new(bin_dir.join("leep-server"));
    c.args(["--meta", &stores.meta, "--blobs", &stores.blobs])
        .args(["backup", "--out"])
        .arg(dir)
        .arg("--json")
        .env("RUST_LOG", "warn")
        .stdin(Stdio::null())
        .kill_on_drop(true);
    c
}

async fn run_backup(
    bin_dir: &Path,
    stores: &Stores,
    dir: &Path,
) -> Result<(std::process::Output, Option<serde_json::Value>)> {
    let out = backup_command(bin_dir, stores, dir)
        .output()
        .await
        .context("running leep-server backup")?;
    let manifest = serde_json::from_slice(&out.stdout).ok();
    Ok((out, manifest))
}

fn backup_problem_text(out: &std::process::Output, m: &Option<serde_json::Value>) -> String {
    let problems: Vec<String> = m
        .as_ref()
        .and_then(|r| r["problems"].as_array())
        .map(|ps| {
            ps.iter()
                .take(5)
                .map(|p| {
                    format!(
                        "[{}] {}",
                        p["code"].as_str().unwrap_or("?"),
                        p["message"].as_str().unwrap_or("?")
                    )
                })
                .collect()
        })
        .unwrap_or_default();
    format!(
        "exit {}; {}; stderr: {}",
        out.status,
        problems.join("; "),
        String::from_utf8_lossy(&out.stderr)
            .chars()
            .rev()
            .take(400)
            .collect::<Vec<_>>()
            .into_iter()
            .rev()
            .collect::<String>()
    )
}

/// Back up beside the swarm, every `every`: each snapshot must seal with a
/// clean check however much lands and however GC runs meanwhile.
pub async fn backup_loop(
    bin_dir: PathBuf,
    stores: Stores,
    sh: Arc<Shared>,
    dir: PathBuf,
    every: Duration,
) {
    let mut next = Instant::now() + every;
    while !sh.stopped() {
        tokio::time::sleep(Duration::from_millis(250)).await;
        if Instant::now() < next {
            continue;
        }
        let t0 = Instant::now();
        let (out, manifest) = match run_backup(&bin_dir, &stores, &dir).await {
            Ok(r) => r,
            Err(e) => {
                sh.violate("backup", format!("could not run backup: {e:#}"));
                return;
            }
        };
        sh.stats
            .add("backup_millis", t0.elapsed().as_millis() as u64);
        next = Instant::now() + every;
        if out.status.success() {
            sh.stats.inc("backup_runs");
            let n = |path: &[&str]| {
                path.iter()
                    .try_fold(manifest.as_ref()?.get("manifest")?, |v, k| v.get(*k))?
                    .as_u64()
            };
            sh.stats
                .add("backup_blobs_copied", n(&["blobs", "copied"]).unwrap_or(0));
            continue;
        }
        // A backup that races a restart may lose its database connection and
        // seals nothing (exit 2); the next one repeats it. Exit 1 never excuses.
        if out.status.code() == Some(2) && sh.in_chaos(sh.now_secs()) {
            sh.stats.inc("backup_failed_during_restart");
            continue;
        }
        sh.violate(
            "backup",
            format!("backup failed: {}", backup_problem_text(&out, &manifest)),
        );
        return;
    }
}

/// How a final step's process ended.
pub enum Ran {
    Done(std::process::Output),
    /// It passed the final steps' limit and was killed, after what it was
    /// doing was saved; a violation says so.
    TimedOut,
}

/// Run a final step's process for at most the final steps' limit
/// ([`crate::final_limit`]). A process
/// that runs past it is not a pass: before it is killed, two stack dumps a
/// minute apart (eu-stack or gdb, when either is installed) and
/// `pg_stat_activity` (on Postgres) go into the out directory, and the run
/// gets a `final_step_timeout` violation naming them.
pub async fn run_bounded(
    mut cmd: Command,
    what: &str,
    sh: &Shared,
    stores: &Stores,
    out: &Path,
) -> Result<Ran> {
    let limit = sh.final_step_limit();
    let t0 = Instant::now();
    cmd.stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .kill_on_drop(true);
    let child = cmd.spawn().with_context(|| format!("starting {what}"))?;
    let pid = child.id();
    let mut wait = Box::pin(child.wait_with_output());
    tokio::select! {
        out = &mut wait => {
            sh.final_step_took(what, t0.elapsed().as_secs_f64(), false);
            Ok(Ran::Done(out.with_context(|| format!("running {what}"))?))
        }
        _ = tokio::time::sleep(limit) => {
            sh.final_step_took(what, t0.elapsed().as_secs_f64(), true);
            eprintln!("{what} passed {}; saving what it is doing, then killing it", crate::util::fmt_secs(limit));
            let saved = hung_evidence(pid, what, stores, out).await;
            // Dropping the wait drops the child, which kills it.
            drop(wait);
            sh.violate(
                "final_step_timeout",
                format!(
                    "{what} did not finish within {} and was killed; saved: {}",
                    crate::util::fmt_secs(limit),
                    if saved.is_empty() { "nothing".to_string() } else { saved.join(", ") }
                ),
            );
            Ok(Ran::TimedOut)
        }
    }
}

/// Most [`hung_evidence`] takes; the workflow's budget counts it per step.
pub const HUNG_EVIDENCE_LIMIT: Duration = Duration::from_secs(300);

/// Between the two stack dumps, so they show whether the step moved. The
/// unit tests of a step that runs out of time do not wait for it.
const DUMP_GAP: Duration = if cfg!(test) {
    Duration::ZERO
} else {
    Duration::from_secs(60)
};

/// Two stack dumps of `pid` a minute apart, and `pg_stat_activity`, into
/// the out directory, within [`HUNG_EVIDENCE_LIMIT`]; the names of the
/// files written (each is written as soon as it is taken).
pub(crate) async fn hung_evidence(
    pid: Option<u32>,
    what: &str,
    stores: &Stores,
    out: &Path,
) -> Vec<String> {
    let saved = std::sync::Mutex::new(Vec::new());
    let all = hung_evidence_into(pid, what, stores, out, &saved);
    if tokio::time::timeout(HUNG_EVIDENCE_LIMIT, all)
        .await
        .is_err()
    {
        eprintln!("saving what {what} is doing took over {HUNG_EVIDENCE_LIMIT:?}; going on");
    }
    saved.into_inner().unwrap()
}

async fn hung_evidence_into(
    pid: Option<u32>,
    what: &str,
    stores: &Stores,
    out: &Path,
    saved: &std::sync::Mutex<Vec<String>>,
) {
    let slug: String = what
        .trim_start_matches("final ")
        .chars()
        .map(|c| if c.is_ascii_alphanumeric() { c } else { '-' })
        .collect();
    // The database first: it is quick, and the bound may cut the dumps.
    if stores.meta.starts_with("postgres") {
        let name = format!("final-{slug}-pg_stat_activity.json");
        let rows = crate::pg::activity(&stores.meta)
            .await
            .unwrap_or_else(|e| serde_json::json!({ "error": format!("{e:#}") }));
        if std::fs::write(
            out.join(&name),
            serde_json::to_string_pretty(&rows).unwrap_or_default(),
        )
        .is_ok()
        {
            saved.lock().unwrap().push(name);
        }
    }
    let tool = ["eu-stack", "gdb"].into_iter().find(|t| on_path(t));
    for n in 1..=2 {
        if n == 2 {
            tokio::time::sleep(DUMP_GAP).await;
        }
        let (Some(pid), Some(tool)) = (pid, tool) else {
            break;
        };
        let pid = pid.to_string();
        let mut c = Command::new(tool);
        if tool == "gdb" {
            c.args(["-p", &pid, "-batch", "-ex", "thread apply all bt"]);
        } else {
            c.args(["-p", &pid]);
        }
        c.stdin(Stdio::null()).kill_on_drop(true);
        let text = match tokio::time::timeout(Duration::from_secs(120), c.output()).await {
            Ok(Ok(o)) => format!(
                "{tool} -p {pid}: {}\n{}\n{}",
                o.status,
                String::from_utf8_lossy(&o.stdout),
                String::from_utf8_lossy(&o.stderr)
            ),
            Ok(Err(e)) => format!("{tool}: {e}"),
            Err(_) => format!("{tool} took more than 120s"),
        };
        let name = format!("final-{slug}-stack-{n}.txt");
        if std::fs::write(out.join(&name), text).is_ok() {
            saved.lock().unwrap().push(name);
        }
    }
    if tool.is_none() {
        eprintln!("neither eu-stack nor gdb is installed: no stack dumps of {what}");
    }
}

fn on_path(tool: &str) -> bool {
    std::env::var_os("PATH")
        .map(|p| std::env::split_paths(&p).any(|d| d.join(tool).is_file()))
        .unwrap_or(false)
}

/// With the swarm stopped: take a last backup, restore it into scratch SQLite
/// and file stores (whatever the source backend is: a snapshot restores into
/// either), and verify what came back. Violations are reported under `backup`
/// and `restore`.
pub async fn final_restore_drill(
    bin_dir: &Path,
    stores: &Stores,
    sh: &Shared,
    dir: &Path,
    out_dir: &Path,
) {
    let t0 = Instant::now();
    sh.final_step("final backup");
    let cmd = backup_command(bin_dir, stores, dir);
    let out = match run_bounded(cmd, "final backup", sh, stores, out_dir).await {
        Ok(Ran::Done(o)) => o,
        Ok(Ran::TimedOut) => return,
        Err(e) => {
            sh.violate("backup", format!("could not run the final backup: {e:#}"));
            return;
        }
    };
    let manifest: Option<serde_json::Value> = serde_json::from_slice(&out.stdout).ok();
    sh.stats
        .add("backup_millis", t0.elapsed().as_millis() as u64);
    let manifest = match manifest {
        Some(m) if out.status.success() => m,
        other => {
            sh.violate(
                "backup",
                format!(
                    "the final backup failed: {}",
                    backup_problem_text(&out, &other)
                ),
            );
            return;
        }
    };
    sh.stats.inc("backup_runs");
    let changesets = manifest["manifest"]["counts"]["changesets"]
        .as_u64()
        .unwrap_or(0);
    let scratch = dir.join("restore-drill");
    let _ = std::fs::remove_dir_all(&scratch);
    if let Err(e) = std::fs::create_dir_all(&scratch) {
        sh.violate(
            "restore",
            format!("cannot create {}: {e}", scratch.display()),
        );
        return;
    }
    let meta = format!("sqlite://{}?mode=rwc", scratch.join("meta.db").display());
    let blobs = format!("file://{}", scratch.join("blobs").display());
    let t1 = Instant::now();
    sh.final_step("restore of the final backup");
    let mut cmd = Command::new(bin_dir.join("leep-server"));
    cmd.args(["--meta", &meta, "--blobs", &blobs])
        .args(["restore", "--from"])
        .arg(dir)
        .args(["--rehash", "--json"])
        .env("RUST_LOG", "warn");
    let restored = match run_bounded(cmd, "restore of the final backup", sh, stores, out_dir).await
    {
        Ok(Ran::Done(o)) => o,
        Ok(Ran::TimedOut) => return,
        Err(e) => {
            sh.violate("restore", format!("could not run restore: {e:#}"));
            return;
        }
    };
    sh.stats
        .add("restore_millis", t1.elapsed().as_millis() as u64);
    let report: Option<serde_json::Value> = serde_json::from_slice(&restored.stdout).ok();
    if !restored.status.success()
        || report.as_ref().and_then(|r| r["changesets"].as_u64()) != Some(changesets)
    {
        sh.violate(
            "restore",
            format!(
                "restoring the final backup: {}",
                backup_problem_text(&restored, &report)
            ),
        );
        return;
    }
    sh.stats.add("restore_changesets", changesets);
    final_verify(
        bin_dir,
        &Stores {
            meta,
            blobs,
            blob_dir: Some(scratch.join("blobs")),
        },
        sh,
        out_dir,
        "verify of the restored stores",
    )
    .await;
    // The scratch stores are as large as the soak's; keep them only for --keep-data.
    if !sh.args.keep_data {
        let _ = std::fs::remove_dir_all(&scratch);
    }
}

/// `leep-server verify --full --rehash` over the stores once the swarm has
/// stopped (ADR 0025): everything the run wrote must be reachable, intact and
/// derived correctly, however many restarts, collects and rebases it took.
/// Violations are reported under `verify`.
pub async fn final_verify(
    bin_dir: &Path,
    stores: &Stores,
    sh: &Shared,
    out_dir: &Path,
    what: &str,
) {
    let t0 = Instant::now();
    sh.final_step(what);
    let mut cmd = Command::new(bin_dir.join("leep-server"));
    cmd.args(["--meta", &stores.meta, "--blobs", &stores.blobs])
        .args(["verify", "--full", "--rehash", "--json"])
        .env("RUST_LOG", "warn");
    let out = match run_bounded(cmd, what, sh, stores, out_dir).await {
        Ok(Ran::Done(o)) => o,
        Ok(Ran::TimedOut) => return,
        Err(e) => {
            sh.violate("verify", format!("could not run verify: {e:#}"));
            return;
        }
    };
    let report: Option<serde_json::Value> = serde_json::from_slice(&out.stdout).ok();
    let n = |path: &[&str]| {
        path.iter()
            .try_fold(report.as_ref()?, |v, k| v.get(*k))?
            .as_u64()
    };
    sh.stats.add(
        "verify_changesets",
        n(&["stats", "changesets_reachable"]).unwrap_or(0)
            + n(&["stats", "changesets_other"]).unwrap_or(0),
    );
    sh.stats
        .add("verify_millis", t0.elapsed().as_millis() as u64);
    if out.status.success() {
        return;
    }
    let problems: Vec<String> = report
        .as_ref()
        .and_then(|r| r["problems"].as_array())
        .map(|ps| {
            ps.iter()
                .take(5)
                .map(|p| {
                    format!(
                        "[{}] {}",
                        p["code"].as_str().unwrap_or("?"),
                        p["message"].as_str().unwrap_or("?")
                    )
                })
                .collect()
        })
        .unwrap_or_default();
    sh.violate(
        "verify",
        format!(
            "verify exited {} with {} problems; first: {}; stderr: {}",
            out.status,
            n(&["problems_total"]).unwrap_or(0),
            problems.join("; "),
            String::from_utf8_lossy(&out.stderr)
                .chars()
                .take(400)
                .collect::<String>()
        ),
    );
}

/// What the log at `path` holds past byte `from`: this start's lines, not
/// those of every earlier start of a long run.
async fn read_after(path: &Path, from: u64) -> Vec<u8> {
    use tokio::io::{AsyncReadExt, AsyncSeekExt};
    let mut bytes = Vec::new();
    if let Ok(mut f) = tokio::fs::File::open(path).await {
        if f.seek(std::io::SeekFrom::Start(from)).await.is_ok() {
            let _ = f.read_to_end(&mut bytes).await;
        }
    }
    bytes
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::final_limit::FinalLimit;

    /// A Shared whose final steps are bounded by `limit`, as the run sets it
    /// from the changeset count when the swarm stops (no flag given).
    fn bounded(limit: Duration) -> Shared {
        let args = <crate::config::Args as clap::Parser>::parse_from(["leep-soak"]);
        let sh = Shared::new(args, "r".into(), 1);
        *sh.final_limit.lock().unwrap() = Some(FinalLimit {
            limit,
            changesets: Some(10),
            from: "changesets",
        });
        sh
    }

    fn scratch(name: &str) -> (Stores, PathBuf) {
        let dir = std::env::temp_dir().join(format!("leep-soak-{name}-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let stores = Stores {
            meta: format!("sqlite://{}?mode=rwc", dir.join("meta.db").display()),
            blobs: format!("file://{}", dir.join("blobs").display()),
            blob_dir: None,
        };
        (stores, dir)
    }

    /// A step that runs past the limit worked out from the count (a verify
    /// that hangs, or became FACTOR times slower) is killed and fails the run.
    #[cfg(unix)]
    #[tokio::test]
    async fn a_step_past_the_counted_limit_is_killed_and_fails() {
        let sh = bounded(Duration::from_secs(1));
        let (stores, dir) = scratch("past");
        let mut cmd = Command::new("sleep");
        cmd.arg("60");
        let t0 = Instant::now();
        let ran = run_bounded(cmd, "final verify", &sh, &stores, &dir)
            .await
            .unwrap();
        let _ = std::fs::remove_dir_all(&dir);
        assert!(matches!(ran, Ran::TimedOut));
        assert!(t0.elapsed() < Duration::from_secs(50), "{:?}", t0.elapsed());
        let v = sh.violations.lock().unwrap().clone();
        assert_eq!(v.len(), 1, "{v:?}");
        assert_eq!(v[0].kind, "final_step_timeout");
        assert!(
            v[0].detail
                .starts_with("final verify did not finish within 1s"),
            "{}",
            v[0].detail
        );
        let times = sh.final_times.lock().unwrap().clone();
        assert_eq!(times.len(), 1);
        assert!(times[0].1 >= 1.0 && times[0].2, "{times:?}");
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn a_step_inside_the_limit_records_its_time() {
        let sh = bounded(Duration::from_secs(30));
        let (stores, dir) = scratch("inside");
        let ran = run_bounded(Command::new("true"), "final backup", &sh, &stores, &dir)
            .await
            .unwrap();
        let _ = std::fs::remove_dir_all(&dir);
        assert!(matches!(ran, Ran::Done(o) if o.status.success()));
        assert_eq!(sh.violation_count(), 0);
        let times = sh.final_times.lock().unwrap().clone();
        assert_eq!(times.len(), 1);
        assert_eq!((times[0].0.as_str(), times[0].2), ("final backup", false));
    }

    #[test]
    fn gc_output_is_parsed() {
        let m = parse_gc_output(
            "changesets scanned: 12\ncondemned: 5 blobs, 4096 bytes\ncollect: rescued by reference: 2\n",
        );
        assert_eq!(m["changesets scanned"], 12);
        assert_eq!(m["condemned"], 5);
        assert_eq!(m["condemned (bytes)"], 4096);
        assert_eq!(m["collect: rescued by reference"], 2);
    }

    #[test]
    fn the_fence_exceeds_the_request_timeout() {
        for s in [1, 2, 8, 30] {
            let t = Duration::from_secs(s);
            let (grace, fence) = gc_durations(t);
            assert!(fence > t && grace >= t * 2);
        }
    }
}
