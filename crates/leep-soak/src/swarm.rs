//! A synthetic many-agent workload against one or more running servers:
//! thousands of cheap async agents that think, sync their working copy, read
//! (log, files, blame, search, diff), upload blobs, create changesets on a
//! possibly stale base and land them, a configurable share of them on a few
//! shared hot files. Reports lands per second, p50/p99 per operation, 409s,
//! conflicts, stalled agents, lands per server, the warmer's lag behind the
//! head and database bytes per land, and checks history at the end: every
//! land writes a unique marker, and a marker found twice is a double land
//! (zero is asserted when land ids are on). See "Many-agent workload" in
//! docs/PERFORMANCE.md.

use std::collections::{BTreeMap, HashMap, HashSet, VecDeque};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use anyhow::{bail, Context, Result};
use clap::Parser;
use leep_core::api::{
    CasRefRequest, ChangesetInfo, CreateChangesetResponse, LandId, LandRequest, LandResponse,
    LogResponse, RefResponse,
};
use leep_core::{Changeset, ChangesetId, FileChange, FileKind, Hash, RepoPath};
use reqwest::{Client, Method, StatusCode};
use serde::Serialize;

#[derive(Parser, Clone)]
#[command(about = "Many simulated agents against running leep-servers")]
struct Args {
    /// Server base URLs, comma separated; agent `i` talks to server
    /// `i % count`. Instances must share the metadata and blob stores.
    #[arg(long, value_delimiter = ',', default_value = "http://127.0.0.1:7070")]
    server: Vec<String>,
    /// The servers' `--metrics-listen` base URLs, to read their land counters.
    #[arg(long, value_delimiter = ',')]
    metrics: Vec<String>,
    /// Simulated agents.
    #[arg(long, default_value_t = 500)]
    agents: usize,
    /// Seconds measured, after the ramp.
    #[arg(long, default_value_t = 60)]
    duration: u64,
    /// Seconds over which agents start, evenly; measuring starts after it.
    #[arg(long, default_value_t = 10)]
    ramp: u64,
    /// Mean think time before each operation, in ms (exponentially
    /// distributed); 0 is a burst with no pauses.
    #[arg(long, default_value_t = 2000)]
    think_ms: u64,
    /// Reads per land cycle.
    #[arg(long, default_value_t = 4)]
    reads: usize,
    /// Weights of the reads: `log=3,files=3,blame=1,search=1,diff=2`.
    #[arg(long, default_value = "log=3,files=3,blame=1,search=1,diff=2")]
    read_mix: String,
    /// Sync the working copy (read the ref and list the agent's files at the
    /// head) at the start of every cycle.
    #[arg(long, default_value_t = true, action = clap::ArgAction::Set)]
    sync: bool,
    /// Files each change writes, each an uploaded blob.
    #[arg(long, default_value_t = 2)]
    files: usize,
    /// Bytes per uploaded blob.
    #[arg(long, default_value_t = 512)]
    blob_bytes: usize,
    /// Shared hot files.
    #[arg(long, default_value_t = 8)]
    hot_files: usize,
    /// Share of written files that are hot files (0 to 1).
    #[arg(long, default_value_t = 0.02)]
    hot_fraction: f64,
    /// Share of blames that ask for a hot file instead of a seeded one (0
    /// to 1): hot files change at nearly every land, which is where blame
    /// costs most (ADR 0083).
    #[arg(long, default_value_t = 0.0)]
    blame_hot: f64,
    /// Largest stale-base distance: a change is made on a head up to this
    /// many observed heads behind the newest (uniform), so it is replayed.
    #[arg(long, default_value_t = 4)]
    stale: usize,
    /// Send a land id with every land (ADR 0057) and resend under it after
    /// errors; `false` resends without one, as old clients do.
    #[arg(long, default_value_t = true, action = clap::ArgAction::Set)]
    land_id: bool,
    /// Ref to land on; created with the hot files when absent.
    #[arg(long, default_value = "main")]
    target: String,
    /// Per-request timeout in seconds. A land that times out is resent.
    #[arg(long, default_value_t = 30)]
    request_timeout: u64,
    /// Postgres URL of the servers' metadata store: enables database bytes
    /// per land and the warmer lag (head generation minus the newest one
    /// with its path-history and log-filter rows).
    #[arg(long)]
    database_url: Option<String>,
    /// Bearer token sent to the servers (not to --metrics or the database),
    /// for servers run with --tokens-file. Help never shows its value. Its
    /// own variable, not `LEEP_TOKEN`, so a swarm run from an agent's shell
    /// never sends that shell's real token to a load test.
    #[arg(long, env = "LEEP_SWARM_TOKEN", hide_env_values = true)]
    token: Option<String>,
    /// Seconds between warmer-lag samples.
    #[arg(long, default_value_t = 2)]
    lag_every: u64,
    /// Skip the end-of-run history check.
    #[arg(long)]
    no_history_check: bool,
    /// Write the results as JSON here as well.
    #[arg(long)]
    json: Option<std::path::PathBuf>,
    /// Seed of the agents' choices.
    #[arg(long, default_value_t = 1)]
    seed: u64,
    /// Send `Leep-Indexing: retry` or `stale-ok` with index-backed reads
    /// (log with a path, blame, search; ADR 0058). Without it reads go as
    /// old clients send them.
    #[arg(long, value_parser = ["retry", "stale-ok"])]
    indexing_header: Option<String>,
}

/// xorshift64*: cheap, seeded, good enough for workload choices.
struct Rng(u64);

impl Rng {
    fn new(seed: u64) -> Rng {
        Rng(seed.wrapping_mul(0x9E37_79B9_7F4A_7C15) | 1)
    }
    fn next(&mut self) -> u64 {
        self.0 ^= self.0 >> 12;
        self.0 ^= self.0 << 25;
        self.0 ^= self.0 >> 27;
        self.0.wrapping_mul(0x2545_F491_4F6C_DD1D)
    }
    fn below(&mut self, n: usize) -> usize {
        (self.next() % n.max(1) as u64) as usize
    }
    fn unit(&mut self) -> f64 {
        (self.next() >> 11) as f64 / (1u64 << 53) as f64
    }
    /// Exponential with mean `mean_ms`.
    fn think(&mut self, mean_ms: u64) -> Duration {
        if mean_ms == 0 {
            return Duration::ZERO;
        }
        let x = -(1.0 - self.unit()).ln() * mean_ms as f64;
        Duration::from_micros((x * 1000.0).min(60_000_000.0) as u64)
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, PartialOrd, Ord)]
enum Read {
    Log,
    Files,
    Blame,
    Search,
    Diff,
}

fn parse_mix(s: &str) -> Result<Vec<(Read, u32)>> {
    let mut out = Vec::new();
    for part in s.split(',').filter(|p| !p.is_empty()) {
        let (k, v) = part
            .split_once('=')
            .context("read mix is kind=weight,...")?;
        let kind = match k.trim() {
            "log" => Read::Log,
            "files" => Read::Files,
            "blame" => Read::Blame,
            "search" => Read::Search,
            "diff" => Read::Diff,
            other => bail!("unknown read {other:?}"),
        };
        out.push((kind, v.trim().parse()?));
    }
    Ok(out)
}

/// Heads seen lately, newest last; bases are picked from here.
struct Heads {
    ring: Mutex<VecDeque<ChangesetId>>,
}

impl Heads {
    fn push(&self, id: ChangesetId) {
        let mut r = self.ring.lock().unwrap();
        if r.back() != Some(&id) {
            r.push_back(id);
            if r.len() > 4096 {
                r.pop_front();
            }
        }
    }
    fn newest(&self) -> Option<ChangesetId> {
        self.ring.lock().unwrap().back().copied()
    }
    fn back(&self, d: usize) -> Option<ChangesetId> {
        let r = self.ring.lock().unwrap();
        let i = r.len().checked_sub(1 + d.min(r.len().saturating_sub(1)))?;
        r.get(i).copied()
    }
}

struct Shared {
    args: Args,
    run: String,
    servers: Vec<String>,
    client: Client,
    heads: Heads,
    mix: Vec<(Read, u32)>,
    stop: AtomicBool,
    measuring: AtomicBool,
    /// Files of the base tree, for blame.
    seeded_files: Vec<String>,
    /// Generation of the head the run started from; the history check stops
    /// there, so a run on a long history does not walk all of it.
    base_generation: u64,
    land_ids_sent: AtomicU64,
}

/// What one agent saw. Merged at the end, so agents never contend.
#[derive(Default)]
struct Tally {
    ops: BTreeMap<&'static str, Vec<u64>>,
    errors: BTreeMap<String, u64>,
    lands_in_window: u64,
    landed_after: u64,
    conflicts: u64,
    status_409: u64,
    resends: u64,
    /// Lands the server did not admit because the ref's queue was full
    /// (503 with `Leep-Refused`, ADR 0060): sent again after `Retry-After`,
    /// not counted as errors or resends.
    admission: u64,
    rebased: u64,
    /// Sent a land inside the window.
    sent_in_window: bool,
    /// Had a land answered (landed or conflicts) inside the window.
    answered_in_window: bool,
    /// Markers of lands answered `Landed`.
    landed: Vec<String>,
    /// Index-backed reads answered 503 because the index lagged, by route.
    indexing: BTreeMap<&'static str, u64>,
    /// Reads answered at an older changeset (`stale-ok`), by route.
    stale: BTreeMap<&'static str, u64>,
    /// Reads the server refused because their class was full (503 with
    /// `Leep-Refused`, ADR 0060, ADR 0074), by the server's class name
    /// (`search`, `blame`, `log_filtered`): shed, not failed or timed out.
    shed: BTreeMap<&'static str, u64>,
}

impl Tally {
    fn time(&mut self, measuring: bool, op: &'static str, t: Instant) {
        if measuring {
            self.ops
                .entry(op)
                .or_default()
                .push(t.elapsed().as_micros() as u64);
        }
    }
    fn error(&mut self, what: impl Into<String>) {
        *self.errors.entry(what.into()).or_default() += 1;
    }
}

enum Answer<T> {
    Ok(T),
    Status(u16),
    /// 503 with `Leep-Refused`: refused before any work (ADR 0060), with
    /// its `Retry-After`.
    Refused(Duration),
    /// Timeout or a lost connection: the request may have applied.
    Lost(String),
}

/// How an index-backed read was answered.
enum ReadAnswer {
    /// 200; `stale` when at an older changeset than asked.
    Ok {
        stale: bool,
    },
    /// 503 because the index lags (ADR 0058).
    Indexing,
    /// 503 with `Leep-Refused`: refused before any work (ADR 0060), with
    /// its `Retry-After`.
    Shed(Duration),
    Status(u16),
    Lost(String),
}

impl Shared {
    /// Whether the measuring window is open now. Asked when an operation
    /// ends, not when its cycle began: a cycle started in the ramp has its
    /// operations and refusals in the window counted too.
    fn in_window(&self) -> bool {
        self.measuring.load(Ordering::Relaxed) && !self.stop.load(Ordering::Relaxed)
    }

    async fn call<T: serde::de::DeserializeOwned>(
        &self,
        server: usize,
        method: Method,
        path: &str,
        body: Option<Vec<u8>>,
    ) -> Answer<T> {
        let mut rq = self
            .client
            .request(method, format!("{}{path}", self.servers[server]));
        if let Some(b) = body {
            rq = rq.header("content-type", "application/json").body(b);
        }
        let res = match rq.send().await {
            Ok(r) => r,
            Err(e) => return Answer::Lost(short_err(&e)),
        };
        let status = res.status();
        if let Some(wait) = refused_wait(status, res.headers()) {
            return Answer::Refused(wait);
        }
        let bytes = match res.bytes().await {
            Ok(b) => b,
            Err(e) => return Answer::Lost(short_err(&e)),
        };
        if status != StatusCode::OK {
            return Answer::Status(status.as_u16());
        }
        match serde_json::from_slice(&bytes) {
            Ok(v) => Answer::Ok(v),
            Err(_) => Answer::Status(599),
        }
    }

    /// GET whose body is read and dropped.
    async fn get_raw(&self, server: usize, path: &str) -> Answer<()> {
        let url = format!("{}{path}", self.servers[server]);
        match self.client.get(url).send().await {
            Err(e) => Answer::Lost(short_err(&e)),
            Ok(r) => {
                let s = r.status();
                match r.bytes().await {
                    Err(e) => Answer::Lost(short_err(&e)),
                    Ok(_) if s == StatusCode::OK => Answer::Ok(()),
                    Ok(_) => Answer::Status(s.as_u16()),
                }
            }
        }
    }

    /// A read, with `--indexing-header` when it is index-backed.
    async fn read(&self, server: usize, path: &str, indexed: bool) -> ReadAnswer {
        let url = format!("{}{path}", self.servers[server]);
        let header = if indexed {
            self.args.indexing_header.as_deref()
        } else {
            None
        };
        read_at(&self.client, url, header, indexed).await
    }

    async fn put_blob(&self, server: usize, data: Vec<u8>) -> Answer<Hash> {
        let h = Hash::of_blob(&data);
        let url = format!("{}/v1/blobs/{h}", self.servers[server]);
        let put = self
            .client
            .put(url)
            .header("content-type", "application/octet-stream")
            .body(data);
        match put.send().await {
            Err(e) => Answer::Lost(short_err(&e)),
            Ok(r) if r.status().is_success() => Answer::Ok(h),
            Ok(r) => Answer::Status(r.status().as_u16()),
        }
    }
}

/// The `Retry-After` of a 503 with `Leep-Refused` (refused before any
/// work, ADR 0060), 1 s when it has none; `None` for any other answer.
fn refused_wait(status: StatusCode, headers: &reqwest::header::HeaderMap) -> Option<Duration> {
    if status != StatusCode::SERVICE_UNAVAILABLE
        || !headers.contains_key(leep_core::api::REFUSED_HEADER)
    {
        return None;
    }
    let secs = headers
        .get("retry-after")
        .and_then(|v| v.to_str().ok())
        .and_then(|v| v.trim().parse::<u64>().ok())
        .unwrap_or(1);
    Some(Duration::from_secs(secs))
}

/// One GET of `url`, sending `Leep-Indexing: <indexing>` when given.
async fn read_at(
    client: &Client,
    url: String,
    indexing: Option<&str>,
    indexed: bool,
) -> ReadAnswer {
    let mut rq = client.get(url);
    if let Some(h) = indexing {
        rq = rq.header("leep-indexing", h);
    }
    match rq.send().await {
        Err(e) => ReadAnswer::Lost(short_err(&e)),
        Ok(r) => {
            let s = r.status();
            if let Some(wait) = refused_wait(s, r.headers()) {
                return ReadAnswer::Shed(wait);
            }
            match r.bytes().await {
                Err(e) => ReadAnswer::Lost(short_err(&e)),
                Ok(b) if s == StatusCode::OK => ReadAnswer::Ok {
                    stale: indexed && contains(&b, b"\"answered_at\""),
                },
                Ok(b) if s == StatusCode::SERVICE_UNAVAILABLE && contains(&b, b"\"indexing\"") => {
                    ReadAnswer::Indexing
                }
                Ok(_) => ReadAnswer::Status(s.as_u16()),
            }
        }
    }
}

/// The server's read class (ADR 0060, ADR 0074) of a swarm read, as named
/// in `leep_read_class_shed_total`, or `None` for one that is never shed.
fn read_class(kind: Read, path: &str) -> Option<&'static str> {
    match kind {
        Read::Search => Some("search"),
        Read::Blame => Some("blame"),
        Read::Log if path.contains("path=") => Some("log_filtered"),
        Read::Log | Read::Files | Read::Diff => None,
    }
}

/// How long an agent waits after a shed read: the `Retry-After` plus up to
/// half again, as `leep` does, so shed agents do not come back in step.
/// `unit` is uniform in [0, 1).
fn shed_backoff(wait: Duration, unit: f64) -> Duration {
    wait.mul_f64(1.0 + unit.clamp(0.0, 1.0) / 2.0)
}

fn contains(hay: &[u8], needle: &[u8]) -> bool {
    hay.windows(needle.len()).any(|w| w == needle)
}

fn short_err(e: &reqwest::Error) -> String {
    if e.is_timeout() {
        "timeout".into()
    } else if e.is_connect() {
        "connect".into()
    } else {
        "transport".into()
    }
}

fn modify(data: &[u8]) -> FileChange {
    FileChange::Modify {
        content: Hash::of_blob(data),
        kind: FileKind::Regular,
        size: data.len() as u64,
    }
}

async fn sleep_unless_stopped(s: &Shared, d: Duration) {
    if !d.is_zero() && !s.stop.load(Ordering::Relaxed) {
        tokio::time::sleep(d).await;
    }
}

async fn agent(s: Arc<Shared>, who: usize, start_after: Duration) -> Tally {
    let mut t = Tally::default();
    let mut rng = Rng::new(s.args.seed ^ (who as u64 + 1).wrapping_mul(0xD1B5_4A32_D192_ED03));
    let server = who % s.servers.len();
    let target = s.args.target.clone();
    let total_weight: u32 = s.mix.iter().map(|m| m.1).sum();
    tokio::time::sleep(start_after).await;
    let mut seq = 0u64;
    let mut last_base: Option<ChangesetId> = None;
    while !s.stop.load(Ordering::Relaxed) {
        seq += 1;
        // Working-copy sync: the ref, then the agent's own files at it.
        let mut head = s.heads.newest();
        if s.args.sync {
            sleep_unless_stopped(&s, rng.think(s.args.think_ms)).await;
            let t0 = Instant::now();
            match s
                .call::<RefResponse>(server, Method::GET, &format!("/v1/refs/{target}"), None)
                .await
            {
                Answer::Ok(r) => {
                    if let Some(h) = r.target {
                        s.heads.push(h);
                        head = Some(h);
                        let _ = s
                            .get_raw(server, &format!("/v1/files/{h}?prefix=agents/a{who}"))
                            .await;
                    }
                }
                Answer::Status(c) => t.error(format!("sync {c}")),
                Answer::Refused(_) => t.error("sync refused"),
                Answer::Lost(e) => t.error(format!("sync {e}")),
            }
            t.time(s.in_window(), "sync", t0);
        }
        let Some(head) = head else {
            tokio::time::sleep(Duration::from_millis(100)).await;
            continue;
        };

        // Reads.
        for _ in 0..s.args.reads {
            if s.stop.load(Ordering::Relaxed) || total_weight == 0 {
                break;
            }
            sleep_unless_stopped(&s, rng.think(s.args.think_ms)).await;
            let mut pick = rng.below(total_weight as usize) as u32;
            let mut kind = s.mix[0].0;
            for &(k, w) in &s.mix {
                if pick < w {
                    kind = k;
                    break;
                }
                pick -= w;
            }
            let hot = format!("hot/h{}", rng.below(s.args.hot_files.max(1)));
            let path = match kind {
                Read::Log if rng.below(2) == 0 => format!("/v1/log/{head}?limit=20&path={hot}"),
                Read::Log => format!("/v1/log/{head}?limit=20"),
                Read::Files => format!("/v1/files/{head}?prefix=d{}", rng.below(10)),
                Read::Blame if (rng.below(1_000_000) as f64) < s.args.blame_hot * 1e6 => {
                    format!("/v1/blame/{head}?path={hot}")
                }
                Read::Blame => {
                    let f = &s.seeded_files[rng.below(s.seeded_files.len())];
                    format!("/v1/blame/{head}?path={f}")
                }
                Read::Search => format!(
                    "/v1/search/{target}?q=agent+{}&limit=20",
                    rng.below(s.args.agents)
                ),
                Read::Diff => match last_base.or_else(|| s.heads.back(8)) {
                    Some(from) => format!("/v1/diff?from={from}&to={head}"),
                    None => format!("/v1/diff?to={head}&prefix=hot"),
                },
            };
            let op = match kind {
                Read::Log => "log",
                Read::Files => "files",
                Read::Blame => "blame",
                Read::Search => "search",
                Read::Diff => "diff",
            };
            let indexed = match kind {
                Read::Log => path.contains("path="),
                Read::Blame | Read::Search => true,
                Read::Files | Read::Diff => false,
            };
            let t0 = Instant::now();
            match s.read(server, &path, indexed).await {
                ReadAnswer::Ok { stale } => {
                    t.time(s.in_window(), op, t0);
                    if stale && s.in_window() {
                        *t.stale.entry(op).or_default() += 1;
                    }
                }
                ReadAnswer::Indexing => {
                    if s.in_window() {
                        *t.indexing.entry(op).or_default() += 1;
                    }
                }
                // Not retried: the agent moves on, after the wait the server
                // asked for, so shed agents do not spin on a full class.
                ReadAnswer::Shed(wait) => {
                    if s.in_window() {
                        let class = read_class(kind, &path).unwrap_or(op);
                        *t.shed.entry(class).or_default() += 1;
                    }
                    sleep_unless_stopped(&s, shed_backoff(wait, rng.unit())).await;
                }
                ReadAnswer::Status(c) => t.error(format!("{op} {c}")),
                ReadAnswer::Lost(e) => t.error(format!("{op} {e}")),
            }
        }
        if s.stop.load(Ordering::Relaxed) {
            break;
        }

        // Write: upload, create on a possibly stale base, land.
        sleep_unless_stopped(&s, rng.think(s.args.think_ms)).await;
        let marker = format!("swarm {} a{who} s{seq}", s.run);
        let mut changes = BTreeMap::new();
        let mut upload_failed = false;
        for f in 0..s.args.files.max(1) {
            let path = if rng.unit() < s.args.hot_fraction {
                format!("hot/h{}", rng.below(s.args.hot_files.max(1)))
            } else {
                format!("agents/a{who}/f{f}")
            };
            let mut body = format!("{marker} file {f}\n");
            while body.len() < s.args.blob_bytes {
                body.push_str("0123456789abcdef0123456789abcdef\n");
            }
            let t0 = Instant::now();
            match s.put_blob(server, body.clone().into_bytes()).await {
                Answer::Ok(_) => t.time(s.in_window(), "upload", t0),
                Answer::Status(c) => {
                    t.error(format!("upload {c}"));
                    upload_failed = true;
                }
                Answer::Refused(_) => {
                    t.error("upload refused");
                    upload_failed = true;
                }
                Answer::Lost(e) => {
                    t.error(format!("upload {e}"));
                    upload_failed = true;
                }
            }
            changes.insert(
                RepoPath::new(path.as_str()).expect("valid path"),
                modify(body.as_bytes()),
            );
        }
        if upload_failed {
            continue;
        }
        let d = if s.args.stale == 0 {
            0
        } else {
            rng.below(s.args.stale + 1)
        };
        let base = s.heads.back(d).unwrap_or(head);
        last_base = Some(base);
        let cs = Changeset {
            parents: vec![base],
            author: format!("swarm-agent-{who}"),
            timestamp: 1_700_000_000 + seq as i64,
            message: marker.clone(),
            changes,
            extra: BTreeMap::new(),
        };
        let t0 = Instant::now();
        let id = match s
            .call::<CreateChangesetResponse>(
                server,
                Method::POST,
                "/v1/changesets",
                Some(serde_json::to_vec(&cs).expect("encodes")),
            )
            .await
        {
            Answer::Ok(r) => r.id,
            Answer::Status(c) => {
                t.error(format!("create {c}"));
                continue;
            }
            Answer::Refused(_) => {
                t.error("create refused");
                continue;
            }
            Answer::Lost(e) => {
                t.error(format!("create {e}"));
                continue;
            }
        };
        t.time(s.in_window(), "create", t0);

        let land_id = s.args.land_id.then(|| {
            let h = blake3::hash(marker.as_bytes());
            LandId::from_bytes(&h.as_bytes()[..16]).expect("16 bytes")
        });
        if land_id.is_some() {
            s.land_ids_sent.fetch_add(1, Ordering::Relaxed);
        }
        let req = serde_json::to_vec(&LandRequest {
            changeset: id,
            target_ref: target.clone(),
            create: None,
            land_id,
        })
        .expect("encodes");
        if s.in_window() {
            t.sent_in_window = true;
        }
        let t0 = Instant::now();
        let mut tries = 0;
        let answer = loop {
            tries += 1;
            match s
                .call::<LandResponse>(server, Method::POST, "/v1/land", Some(req.clone()))
                .await
            {
                Answer::Ok(r) => break Some(r),
                Answer::Status(409) => {
                    t.status_409 += 1;
                    tokio::time::sleep(Duration::from_millis(20 + rng.below(80) as u64)).await;
                }
                // Not admitted (ADR 0060): nothing was queued, so it is
                // sent again, keyed or not, after the wait plus jitter, as
                // `leep land` does. It does not use up the land's tries.
                Answer::Refused(wait) => {
                    if s.in_window() {
                        t.admission += 1;
                    }
                    tries -= 1;
                    sleep_unless_stopped(&s, wait.mul_f64(1.0 + rng.unit() / 2.0)).await;
                    if s.stop.load(Ordering::Relaxed) {
                        break None;
                    }
                }
                // The land may have applied: send it again, as a client would.
                Answer::Status(c) if c >= 500 || c == 408 => {
                    t.error(format!("land {c}"));
                    t.resends += 1;
                    tokio::time::sleep(Duration::from_millis(200)).await;
                }
                Answer::Lost(e) => {
                    t.error(format!("land {e}"));
                    t.resends += 1;
                    tokio::time::sleep(Duration::from_millis(200)).await;
                }
                Answer::Status(c) => {
                    t.error(format!("land {c}"));
                    break None;
                }
            }
            if tries >= 50 {
                t.error("land gave up");
                break None;
            }
        };
        let in_window = s.in_window();
        t.time(in_window, "land", t0);
        match answer {
            Some(LandResponse::Landed {
                landed, rebased, ..
            }) => {
                s.heads.push(landed);
                t.landed.push(marker);
                t.rebased += u64::from(rebased);
                if in_window {
                    t.lands_in_window += 1;
                    t.answered_in_window = true;
                } else {
                    t.landed_after += 1;
                }
            }
            Some(LandResponse::Conflicts { onto, .. }) => {
                s.heads.push(onto);
                t.conflicts += 1;
                if in_window {
                    t.answered_in_window = true;
                }
            }
            None => {}
        }
    }
    t
}

/// Sum of every sample of `name` in a Prometheus text page.
fn metric(page: &str, name: &str) -> f64 {
    page.lines()
        .filter(|l| !l.starts_with('#'))
        .filter(|l| {
            l.strip_prefix(name)
                .is_some_and(|r| r.starts_with(' ') || r.starts_with('{'))
        })
        .filter_map(|l| l.rsplit(' ').next()?.parse::<f64>().ok())
        .sum()
}

/// [`metric`], only samples whose labels contain `label`.
fn metric_labeled(page: &str, name: &str, label: &str) -> f64 {
    page.lines()
        .filter(|l| !l.starts_with('#'))
        .filter(|l| {
            l.strip_prefix(name)
                .is_some_and(|r| r.starts_with('{') && r.contains(label))
        })
        .filter_map(|l| l.rsplit(' ').next()?.parse::<f64>().ok())
        .sum()
}

/// `leep_meta_pool_connections{state="in_use"}` by pool, summed over the
/// servers' pages in `page`.
fn pool_in_use(page: &str) -> BTreeMap<String, f64> {
    let mut out = BTreeMap::new();
    for l in page.lines().filter(|l| !l.starts_with('#')) {
        let Some(rest) = l.strip_prefix("leep_meta_pool_connections{") else {
            continue;
        };
        if !rest.contains("state=\"in_use\"") {
            continue;
        }
        let pool = rest
            .split("pool=\"")
            .nth(1)
            .and_then(|r| r.split('"').next())
            .unwrap_or("");
        if let Some(v) = l.rsplit(' ').next().and_then(|v| v.parse::<f64>().ok()) {
            *out.entry(pool.to_string()).or_default() += v;
        }
    }
    out
}

/// Statements (`leep_meta_statements_total`, of samples labelled `label`
/// if given) the servers sent per land answered `landed`; `None` if they
/// sent none, as servers from before the counter do.
fn statements_per_land(before: &str, after: &str, label: Option<&str>, landed: u64) -> Option<f64> {
    const NAME: &str = "leep_meta_statements_total";
    let read = |page: &str| match label {
        Some(l) => metric_labeled(page, NAME, l),
        None => metric(page, NAME),
    };
    let total = metric(after, NAME);
    (total > 0.0 && landed > 0).then(|| (read(after) - read(before)) / landed as f64)
}

/// Rows of the path-history index.
async fn history_rows(pool: &sqlx::PgPool) -> Result<i64> {
    let (n,): (i64,) =
        sqlx::query_as("SELECT count(*) FROM derived WHERE kind = 'history-tree-v4'")
            .fetch_one(pool)
            .await?;
    Ok(n)
}

/// Every server's metrics page, or `None` if one could not be read or none
/// was named (`--metrics`): a missing page counted as zeros would make a
/// window's deltas wrong.
async fn scrape(client: &Client, metrics: &[String]) -> Option<String> {
    if metrics.is_empty() {
        return None;
    }
    let mut all = String::new();
    for m in metrics {
        let r = client.get(format!("{m}/metrics")).send().await.ok()?;
        let r = r.error_for_status().ok()?;
        all.push_str(&r.text().await.ok()?);
        all.push('\n');
    }
    Some(all)
}

fn pct(sorted: &[u64], p: f64) -> f64 {
    if sorted.is_empty() {
        return 0.0;
    }
    let i = ((sorted.len() as f64 - 1.0) * p).round() as usize;
    sorted[i] as f64 / 1000.0
}

/// Generations the head is ahead of the newest head this run saw that has
/// a row of each index kind: one ref read, one indexed query per kind over
/// the heads seen (at most 4096 ids) and a changeset read per generation
/// needed. Cheap enough to run every few seconds beside the load.
async fn lag_sample(
    s: &Shared,
    pool: &sqlx::PgPool,
    generations: &mut HashMap<ChangesetId, u64>,
) -> Result<(u64, u64)> {
    let Answer::Ok(r) = s
        .call::<RefResponse>(0, Method::GET, &format!("/v1/refs/{}", s.args.target), None)
        .await
    else {
        bail!("reading the ref");
    };
    let head = r.target.context("no head")?;
    let ring: Vec<ChangesetId> = {
        let r = s.heads.ring.lock().unwrap();
        r.iter().rev().copied().collect()
    };
    let keys: Vec<Vec<u8>> = ring.iter().map(|id| id.0.as_bytes().to_vec()).collect();
    let head_gen = generation(s, head, generations).await?;
    let mut out = [0u64; 2];
    for (n, kind) in ["history-tree-v4", "log-filter-v1"].iter().enumerate() {
        let rows: Vec<(Vec<u8>,)> =
            sqlx::query_as("SELECT key FROM derived WHERE kind = $1 AND key = ANY($2)")
                .bind(kind)
                .bind(&keys)
                .fetch_all(pool)
                .await?;
        let have: HashSet<Vec<u8>> = rows.into_iter().map(|r| r.0).collect();
        // The heads seen are in about the order they were made; the oldest
        // seen bounds the lag when none of them is indexed.
        let newest = ring
            .iter()
            .find(|id| have.contains(id.0.as_bytes().as_slice()))
            .or(ring.last())
            .copied()
            .unwrap_or(head);
        out[n] = head_gen.saturating_sub(generation(s, newest, generations).await?);
    }
    Ok((out[0], out[1]))
}

async fn generation(
    s: &Shared,
    id: ChangesetId,
    cache: &mut HashMap<ChangesetId, u64>,
) -> Result<u64> {
    if let Some(g) = cache.get(&id) {
        return Ok(*g);
    }
    let Answer::Ok(info) = s
        .call::<ChangesetInfo>(0, Method::GET, &format!("/v1/changesets/{id}"), None)
        .await
    else {
        bail!("reading {id}");
    };
    cache.insert(id, info.generation);
    Ok(info.generation)
}

/// Derived kinds the write path stores (create and land); every other kind
/// is an index built by reads or the warmer.
const WRITE_KINDS: &[&str] = &[
    "root_tree",
    "generation",
    "skiplist",
    "last_merge-v1",
    "rebased-origin-v1",
];

/// Logical bytes in the database: changesets, ref log and refs plus the
/// write path's derived rows, and the other derived rows.
async fn logical_bytes(pool: &sqlx::PgPool) -> Result<(i64, i64)> {
    let base: i64 = sqlx::query_scalar(
        "SELECT (SELECT COALESCE(SUM(octet_length(id) + octet_length(data)), 0) FROM changesets)::BIGINT \
         + (SELECT COALESCE(SUM(pg_column_size(ref_log.*)), 0) FROM ref_log)::BIGINT \
         + (SELECT COALESCE(SUM(pg_column_size(refs.*)), 0) FROM refs)::BIGINT",
    )
    .fetch_one(pool)
    .await?;
    let rows: Vec<(String, i64)> = sqlx::query_as(
        "SELECT kind, SUM(octet_length(key) + octet_length(value))::BIGINT FROM derived GROUP BY kind",
    )
    .fetch_all(pool)
    .await?;
    let (mut write, mut read) = (base, 0);
    for (kind, bytes) in rows {
        if WRITE_KINDS.contains(&kind.as_str()) {
            write += bytes;
        } else {
            read += bytes;
        }
    }
    Ok((write, read))
}

async fn db_bytes(pool: &sqlx::PgPool) -> Result<i64> {
    Ok(
        sqlx::query_scalar("SELECT pg_database_size(current_database())")
            .fetch_one(pool)
            .await?,
    )
}

/// Every marker of this run in `target`'s history, with its count.
async fn history_markers(s: &Shared) -> Result<HashMap<String, u32>> {
    let prefix = format!("swarm {} ", s.run);
    let mut counts = HashMap::new();
    let Answer::Ok(r) = s
        .call::<RefResponse>(0, Method::GET, &format!("/v1/refs/{}", s.args.target), None)
        .await
    else {
        bail!("reading the ref");
    };
    let head = r.target.context("no head")?;
    let mut after: Option<String> = None;
    loop {
        let mut path = format!("/v1/log/{head}?limit=1000");
        if let Some(a) = &after {
            path.push_str(&format!("&after={a}"));
        }
        let page = match s.call::<LogResponse>(0, Method::GET, &path, None).await {
            Answer::Ok(p) => p,
            Answer::Status(c) => bail!("log page: {c}"),
            Answer::Refused(_) => bail!("log page refused"),
            Answer::Lost(e) => bail!("log page: {e}"),
        };
        let mut below_base = false;
        for e in &page.entries {
            if e.generation <= s.base_generation {
                below_base = true;
                continue;
            }
            if e.changeset.message.starts_with(&prefix) {
                *counts.entry(e.changeset.message.clone()).or_default() += 1;
            }
        }
        match page.next {
            // The log is in descending generation order, so once it reaches
            // the base no later page holds this run's lands.
            Some(n) if !below_base => after = Some(n),
            _ => return Ok(counts),
        }
    }
}

/// Seeds the target (unless it exists) and returns the base tree's files and
/// the generation of the head the run starts from.
async fn setup(s: &Shared) -> Result<(Vec<String>, u64)> {
    let mut files = Vec::new();
    let mut changes = BTreeMap::new();
    for d in 0..10 {
        for f in 0..20 {
            files.push(format!("d{d}/f{f}"));
        }
    }
    for h in 0..s.args.hot_files.max(1) {
        files.push(format!("hot/h{h}"));
    }
    let Answer::Ok(r) = s
        .call::<RefResponse>(0, Method::GET, &format!("/v1/refs/{}", s.args.target), None)
        .await
    else {
        bail!("reading {}", s.args.target);
    };
    if let Some(h) = r.target {
        let Answer::Ok(page) = s
            .call::<LogResponse>(0, Method::GET, &format!("/v1/log/{h}?limit=1"), None)
            .await
        else {
            bail!("reading the generation of {}", s.args.target);
        };
        let generation = page.entries.first().map_or(0, |e| e.generation);
        s.heads.push(h);
        return Ok((files, generation));
    }
    for f in &files {
        let data = format!("{f}\nline 2\nline 3\n").into_bytes();
        if !matches!(s.put_blob(0, data.clone()).await, Answer::Ok(_)) {
            bail!("uploading the base tree");
        }
        changes.insert(RepoPath::new(f.as_str())?, modify(&data));
    }
    let root = Changeset {
        parents: vec![],
        author: "swarm".into(),
        timestamp: 1_700_000_000,
        message: "swarm root".into(),
        changes,
        extra: BTreeMap::new(),
    };
    let Answer::Ok(created) = s
        .call::<CreateChangesetResponse>(
            0,
            Method::POST,
            "/v1/changesets",
            Some(serde_json::to_vec(&root)?),
        )
        .await
    else {
        bail!("creating the root");
    };
    let body = serde_json::to_vec(&CasRefRequest {
        expected: None,
        new: Some(created.id),
        operation: None,
        message: None,
    })?;
    match s
        .call::<serde_json::Value>(
            0,
            Method::POST,
            &format!("/v1/refs/{}", s.args.target),
            Some(body),
        )
        .await
    {
        Answer::Ok(_) => {}
        _ => bail!("creating {}", s.args.target),
    }
    s.heads.push(created.id);
    Ok((files, 0))
}

#[derive(Serialize)]
struct OpStats {
    count: usize,
    p50_ms: f64,
    p99_ms: f64,
}

#[derive(Serialize)]
struct Report {
    servers: usize,
    agents: usize,
    think_ms: u64,
    duration_s: f64,
    land_id: bool,
    lands: u64,
    lands_per_s: f64,
    landed_total: u64,
    rebased: u64,
    conflicts: u64,
    status_409: u64,
    resends: u64,
    /// Lands not admitted (503 with `Leep-Refused`, ADR 0060), each sent
    /// again after its `Retry-After`.
    admission_refused: u64,
    /// Agents that sent a land inside the window and had none answered there.
    stalled_agents: usize,
    /// Agents that sent no land inside the window (still thinking, reading
    /// or building one when it closed).
    incomplete_cycles: usize,
    lands_per_server: Vec<u64>,
    double_lands: Option<usize>,
    lost_lands: Option<usize>,
    ops: BTreeMap<String, OpStats>,
    /// Over the whole run, setup and drain included, unlike the window's
    /// counts: an error is worth seeing whenever it happened.
    errors: BTreeMap<String, u64>,
    /// `--metrics` named servers and a page of theirs could not be read, so
    /// the counts from the pages are unknown. A count that is null while
    /// this is false was not on the pages: a server without that metric.
    metrics_unread: bool,
    /// This and the other counts from the servers' metrics are deltas from
    /// the window's start until every agent finished; `None` when a
    /// server's metrics page could not be read or none was named, never a
    /// count of zero.
    cas_losses: Option<f64>,
    batch_mean: Option<f64>,
    land_recorded: Option<f64>,
    warmer_lag_history: Option<(u64, u64)>,
    warmer_lag_log_filter: Option<(u64, u64)>,
    /// `--indexing-header`, if any.
    indexing_header: Option<String>,
    /// Lands a second per agent, the rate ADR 0058's sizing rests on.
    lands_per_agent_s: f64,
    /// Index-backed reads answered 503 (index behind), by route.
    indexing_answers: BTreeMap<String, u64>,
    /// Reads answered at an older changeset, by route.
    stale_answers: BTreeMap<String, u64>,
    /// Reads refused because their class was full (ADR 0060, ADR 0074),
    /// by class (`search`, `blame`, `log_filtered`).
    shed_reads: BTreeMap<String, u64>,
    /// Queries that derived an index inline in `lease` or `off` mode
    /// (`leep_query_inline_derive_total`; 0 while a lease lives).
    inline_derives: Option<f64>,
    /// Path-history values computed, over every server, and rows added: the
    /// excess is derivation done twice.
    history_derived: Option<f64>,
    history_rows_added: Option<i64>,
    /// Land batches whose pipelined attempt was thrown away (ADR 0072).
    pipeline_discarded: Option<f64>,
    /// Reads the servers shed (`leep_read_class_shed_total`), which counts
    /// every refusal; `shed_reads` counts those agents saw.
    read_class_shed: Option<f64>,
    /// The most metadata connections in use at once per pool (`data`,
    /// `land`, `index`), sampled once a second from
    /// `leep_meta_pool_connections` and summed over the servers.
    max_pool_in_use: BTreeMap<String, f64>,
    /// Metadata statements per land answered `landed`, over all traffic and
    /// on the land pool alone (`leep_meta_statements_total`, ADR 0081);
    /// `None` from a server that does not count them.
    statements_per_land: Option<f64>,
    land_pool_statements_per_land: Option<f64>,
    db_bytes_per_land: Option<f64>,
    /// Logical bytes per land written by the write path (changesets, ref
    /// log, refs and their derived rows), and by indexes reads and the
    /// warmer built.
    write_bytes_per_land: Option<f64>,
    index_bytes_per_land: Option<f64>,
    load_average: String,
}

fn lag_summary(v: &mut [u64]) -> Option<(u64, u64)> {
    if v.is_empty() {
        return None;
    }
    v.sort_unstable();
    Some((v[v.len() / 2], *v.last().unwrap()))
}

/// The servers' client, which sends `--token` on every request, and the
/// metrics scraper, which sends no token: the token goes nowhere else.
fn clients(args: &Args) -> Result<(Client, Client)> {
    let mut headers = reqwest::header::HeaderMap::new();
    if let Some(token) = args.token.as_deref().filter(|t| !t.is_empty()) {
        let mut v =
            reqwest::header::HeaderValue::from_str(&format!("Bearer {token}")).map_err(|_| {
                anyhow::anyhow!("--token / LEEP_SWARM_TOKEN is not a valid header value")
            })?;
        v.set_sensitive(true);
        headers.insert(reqwest::header::AUTHORIZATION, v);
    }
    let scraper = Client::builder()
        .no_proxy()
        .redirect(reqwest::redirect::Policy::none())
        .timeout(Duration::from_secs(args.request_timeout))
        .build()?;
    let servers = Client::builder()
        .no_proxy()
        .default_headers(headers)
        // The server's token goes nowhere else.
        .redirect(reqwest::redirect::Policy::none())
        .timeout(Duration::from_secs(args.request_timeout))
        .tcp_nodelay(true)
        // Below the server's default --header-read-timeout (30 s).
        .pool_idle_timeout(Duration::from_secs(20))
        .pool_max_idle_per_host(args.agents.max(16))
        .build()?;
    Ok((servers, scraper))
}

#[tokio::main]
async fn main() -> Result<()> {
    let args: Args = leep_core::help_env::parse();
    let (client, scraper) = clients(&args)?;
    let run = {
        let t = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)?
            .as_nanos();
        hex::encode(&blake3::hash(format!("{t} {}", args.seed).as_bytes()).as_bytes()[..6])
    };
    let mut shared = Shared {
        servers: args
            .server
            .iter()
            .map(|s| s.trim_end_matches('/').to_string())
            .collect(),
        mix: parse_mix(&args.read_mix)?,
        args: args.clone(),
        run,
        client: client.clone(),
        heads: Heads {
            ring: Mutex::new(VecDeque::new()),
        },
        stop: AtomicBool::new(false),
        measuring: AtomicBool::new(false),
        seeded_files: Vec::new(),
        base_generation: 0,
        land_ids_sent: AtomicU64::new(0),
    };
    (shared.seeded_files, shared.base_generation) = setup(&shared).await?;
    let s = Arc::new(shared);
    let pool = match &args.database_url {
        Some(u) => Some(
            sqlx::postgres::PgPoolOptions::new()
                .max_connections(2)
                .connect(u)
                .await?,
        ),
        None => None,
    };

    let ramp = Duration::from_secs(args.ramp);
    let tasks: Vec<_> = (0..args.agents)
        .map(|i| {
            let start = ramp.mul_f64(i as f64 / args.agents.max(1) as f64);
            tokio::spawn(agent(Arc::clone(&s), i, start))
        })
        .collect();
    tokio::time::sleep(ramp).await;

    let before = scrape(&scraper, &args.metrics).await;
    let bytes_before = match &pool {
        Some(p) => Some((db_bytes(p).await?, logical_bytes(p).await?)),
        None => None,
    };
    let history_before = match &pool {
        Some(p) => Some(history_rows(p).await?),
        None => None,
    };
    s.measuring.store(true, Ordering::Relaxed);
    let started = Instant::now();
    let lags = Arc::new(Mutex::new((Vec::new(), Vec::new())));
    let lag_task = pool.clone().map(|p| {
        let (s, lags) = (Arc::clone(&s), Arc::clone(&lags));
        tokio::spawn(async move {
            let mut generations = HashMap::new();
            while !s.stop.load(Ordering::Relaxed) {
                if let Ok((h, l)) = lag_sample(&s, &p, &mut generations).await {
                    let mut g = lags.lock().unwrap();
                    g.0.push(h);
                    g.1.push(l);
                }
                tokio::time::sleep(Duration::from_secs(s.args.lag_every.max(1))).await;
            }
        })
    });
    let pool_task = (!args.metrics.is_empty()).then(|| {
        let (s, client) = (Arc::clone(&s), scraper.clone());
        tokio::spawn(async move {
            let mut max: BTreeMap<String, f64> = BTreeMap::new();
            while !s.stop.load(Ordering::Relaxed) {
                let page = scrape(&client, &s.args.metrics).await;
                for (pool, n) in pool_in_use(page.as_deref().unwrap_or("")) {
                    let m = max.entry(pool).or_default();
                    *m = m.max(n);
                }
                tokio::time::sleep(Duration::from_secs(1)).await;
            }
            max
        })
    });
    tokio::time::sleep(Duration::from_secs(args.duration)).await;
    s.stop.store(true, Ordering::Relaxed);
    let elapsed = started.elapsed().as_secs_f64();
    let max_pool_in_use = match pool_task {
        Some(t) => t.await?,
        None => BTreeMap::new(),
    };
    let mut tally = Tally::default();
    let (mut stalled, mut incomplete) = (0, 0);
    let mut per_server = vec![0u64; s.servers.len()];
    for (i, t) in tasks.into_iter().enumerate() {
        let a = t.await?;
        stalled += usize::from(a.sent_in_window && !a.answered_in_window);
        incomplete += usize::from(!a.sent_in_window);
        per_server[i % s.servers.len()] += a.lands_in_window;
        for (k, v) in a.ops {
            tally.ops.entry(k).or_default().extend(v);
        }
        for (k, v) in a.errors {
            *tally.errors.entry(k).or_default() += v;
        }
        tally.lands_in_window += a.lands_in_window;
        tally.landed_after += a.landed_after;
        tally.conflicts += a.conflicts;
        tally.status_409 += a.status_409;
        tally.resends += a.resends;
        tally.admission += a.admission;
        tally.rebased += a.rebased;
        tally.landed.extend(a.landed);
        for (k, v) in a.indexing {
            *tally.indexing.entry(k).or_default() += v;
        }
        for (k, v) in a.stale {
            *tally.stale.entry(k).or_default() += v;
        }
        for (k, v) in a.shed {
            *tally.shed.entry(k).or_default() += v;
        }
    }
    if let Some(t) = lag_task {
        t.await?;
    }
    // Once every agent has finished, as `landed_total` and the byte counts
    // are: lands answered after the window are in the deltas too.
    let after = scrape(&scraper, &args.metrics).await;
    let bytes_after = match &pool {
        Some(p) => Some((db_bytes(p).await?, logical_bytes(p).await?)),
        None => None,
    };
    let history_after = match &pool {
        Some(p) => Some(history_rows(p).await?),
        None => None,
    };
    let (doubles, lost) = if args.no_history_check {
        (None, None)
    } else {
        let counts = history_markers(&s).await?;
        let doubles = counts.values().filter(|c| **c > 1).count();
        let lost = tally
            .landed
            .iter()
            .filter(|m| !counts.contains_key(*m))
            .count();
        (Some(doubles), Some(lost))
    };
    // Deltas of the servers' counters; `None` when a scrape failed.
    let pages = before.as_deref().zip(after.as_deref());
    let d = |name: &str| pages.map(|(b, a)| metric(a, name) - metric(b, name));
    let d_labeled = |name: &str, label: &str| {
        pages.map(|(b, a)| metric_labeled(a, name, label) - metric_labeled(b, name, label))
    };
    let batches = d("leep_land_batch_size_count").unwrap_or(0.0);
    let landed_total = tally.landed.len() as u64;
    let per_land = |before: Option<i64>, after: Option<i64>| match (before, after) {
        (Some(b), Some(a)) if landed_total > 0 => Some((a - b) as f64 / landed_total as f64),
        _ => None,
    };
    let (mut lh, mut ll) = std::mem::take(&mut *lags.lock().unwrap());
    let report = Report {
        servers: s.servers.len(),
        agents: args.agents,
        think_ms: args.think_ms,
        duration_s: elapsed,
        land_id: args.land_id,
        lands: tally.lands_in_window,
        lands_per_s: tally.lands_in_window as f64 / elapsed,
        landed_total,
        rebased: tally.rebased,
        conflicts: tally.conflicts,
        status_409: tally.status_409,
        resends: tally.resends,
        admission_refused: tally.admission,
        stalled_agents: stalled,
        incomplete_cycles: incomplete,
        lands_per_server: per_server,
        double_lands: doubles,
        lost_lands: lost,
        ops: tally
            .ops
            .iter_mut()
            .map(|(k, v)| {
                v.sort_unstable();
                (
                    k.to_string(),
                    OpStats {
                        count: v.len(),
                        p50_ms: pct(v, 0.5),
                        p99_ms: pct(v, 0.99),
                    },
                )
            })
            .collect(),
        errors: tally.errors.clone(),
        metrics_unread: !args.metrics.is_empty() && pages.is_none(),
        cas_losses: d("leep_land_cas_losses_total"),
        batch_mean: d("leep_land_batch_size_sum")
            .filter(|_| batches > 0.0)
            .map(|sum| sum / batches),
        land_recorded: d("leep_land_recorded_total"),
        warmer_lag_history: lag_summary(&mut lh),
        warmer_lag_log_filter: lag_summary(&mut ll),
        indexing_header: args.indexing_header.clone(),
        lands_per_agent_s: tally.lands_in_window as f64 / elapsed / args.agents.max(1) as f64,
        indexing_answers: tally
            .indexing
            .iter()
            .map(|(k, v)| (k.to_string(), *v))
            .collect(),
        stale_answers: tally
            .stale
            .iter()
            .map(|(k, v)| (k.to_string(), *v))
            .collect(),
        shed_reads: tally
            .shed
            .iter()
            .map(|(k, v)| (k.to_string(), *v))
            .collect(),
        inline_derives: d("leep_query_inline_derive_total"),
        history_derived: d_labeled("leep_derive_total", "kind=\"history-tree-v4\""),
        history_rows_added: match (history_before, history_after) {
            (Some(b), Some(a)) => Some(a - b),
            _ => None,
        },
        pipeline_discarded: d_labeled("leep_land_pipeline_total", "outcome=\"discarded\""),
        read_class_shed: d("leep_read_class_shed_total"),
        max_pool_in_use,
        statements_per_land: pages.and_then(|(b, a)| statements_per_land(b, a, None, landed_total)),
        land_pool_statements_per_land: pages
            .and_then(|(b, a)| statements_per_land(b, a, Some("pool=\"land\""), landed_total)),
        db_bytes_per_land: per_land(bytes_before.map(|b| b.0), bytes_after.map(|a| a.0)),
        write_bytes_per_land: per_land(bytes_before.map(|b| b.1 .0), bytes_after.map(|a| a.1 .0)),
        index_bytes_per_land: per_land(bytes_before.map(|b| b.1 .1), bytes_after.map(|a| a.1 .1)),
        load_average: std::fs::read_to_string("/proc/loadavg")
            .map(|l| l.split_whitespace().take(3).collect::<Vec<_>>().join(" "))
            .unwrap_or_default(),
    };
    print_report(&report);
    if let Some(p) = &args.json {
        std::fs::write(p, serde_json::to_vec_pretty(&report)?)?;
    }
    if args.land_id && report.double_lands.unwrap_or(0) > 0 {
        bail!(
            "{} lands are in history twice with land ids on",
            report.double_lands.unwrap_or(0)
        );
    }
    if report.lost_lands.unwrap_or(0) > 0 {
        bail!(
            "{} lands answered `landed` are not in history",
            report.lost_lands.unwrap_or(0)
        );
    }
    Ok(())
}

fn print_report(r: &Report) {
    let opt = |v: Option<usize>| v.map_or("-".to_string(), |v| v.to_string());
    let lag = |v: Option<(u64, u64)>| v.map_or("-".to_string(), |(m, x)| format!("{m} / {x}"));
    let count = |v: Option<f64>| v.map_or("-".to_string(), |v| v.to_string());
    if r.metrics_unread {
        println!(
            "metrics: a server's page could not be read; the counts from them are unknown (-)"
        );
    }
    println!(
        "servers {} | agents {} | think {} ms | land ids {} | {:.0} s | load {}",
        r.servers,
        r.agents,
        r.think_ms,
        if r.land_id { "on" } else { "off" },
        r.duration_s,
        r.load_average
    );
    println!(
        "| lands | lands/s | rebased | conflicts | 409s | resends | CAS losses | batch mean | recorded-id answers | stalled agents | incomplete cycles | lands per server | double lands | lost lands | warmer lag history p50/max | log-filter p50/max | DB bytes/land | write bytes/land | index bytes/land |"
    );
    println!("|---|---|---|---|---|---|---|---|---|---|---|---|---|---|---|---|---|---|---|");
    println!(
        "| {} | {:.1} | {} | {} | {} | {} | {} | {} | {} | {} of {} | {} | {} | {} | {} | {} | {} | {} | {} | {} |",
        r.lands,
        r.lands_per_s,
        r.rebased,
        r.conflicts,
        r.status_409,
        r.resends,
        count(r.cas_losses),
        r.batch_mean.map_or("-".into(), |b| format!("{b:.1}")),
        count(r.land_recorded),
        r.stalled_agents,
        r.agents,
        r.incomplete_cycles,
        r.lands_per_server
            .iter()
            .map(u64::to_string)
            .collect::<Vec<_>>()
            .join(" / "),
        opt(r.double_lands),
        opt(r.lost_lands),
        lag(r.warmer_lag_history),
        lag(r.warmer_lag_log_filter),
        r.db_bytes_per_land.map_or("-".into(), |b| format!("{b:.0}")),
        r.write_bytes_per_land.map_or("-".into(), |b| format!("{b:.0}")),
        r.index_bytes_per_land.map_or("-".into(), |b| format!("{b:.0}")),
    );
    println!("| op | count | p50 ms | p99 ms |");
    println!("|---|---|---|---|");
    for (k, v) in &r.ops {
        println!("| {k} | {} | {:.1} | {:.1} |", v.count, v.p50_ms, v.p99_ms);
    }
    println!(
        "indexing header {} | lands/s per agent {:.4} | indexing answers {:?} | stale answers {:?} | shed reads {:?} | lands not admitted {} | inline derivations {} | history derived {} for {} rows",
        r.indexing_header.as_deref().unwrap_or("none"),
        r.lands_per_agent_s,
        r.indexing_answers,
        r.stale_answers,
        r.shed_reads,
        r.admission_refused,
        count(r.inline_derives),
        count(r.history_derived),
        r.history_rows_added.map_or("-".into(), |n| n.to_string()),
    );
    println!(
        "pipeline discarded {} | reads shed by servers {} | max pool in use {:?} | statements per land {} (land pool {})",
        count(r.pipeline_discarded),
        count(r.read_class_shed),
        r.max_pool_in_use,
        r.statements_per_land.map_or("-".into(), |v| format!("{v:.1}")),
        r.land_pool_statements_per_land.map_or("-".into(), |v| format!("{v:.1}")),
    );
    if !r.errors.is_empty() {
        println!("errors (whole run, not only the window): {:?}", r.errors);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use tokio::io::{AsyncReadExt, AsyncWriteExt};

    /// A server that answers every request with `head` and an empty body.
    async fn answering(head: &'static str) -> String {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        tokio::spawn(async move {
            while let Ok((mut sock, _)) = listener.accept().await {
                tokio::spawn(async move {
                    let mut buf = [0u8; 4096];
                    let _ = sock.read(&mut buf).await;
                    let _ = sock.write_all(head.as_bytes()).await;
                });
            }
        });
        format!("http://{addr}")
    }

    /// A server that answers 200 and keeps the head of every request.
    async fn recording() -> (String, Arc<Mutex<Vec<String>>>) {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let seen = Arc::new(Mutex::new(Vec::new()));
        let heads = Arc::clone(&seen);
        tokio::spawn(async move {
            while let Ok((mut sock, _)) = listener.accept().await {
                let heads = Arc::clone(&heads);
                tokio::spawn(async move {
                    let mut buf = [0u8; 4096];
                    let n = sock.read(&mut buf).await.unwrap_or(0);
                    heads
                        .lock()
                        .unwrap()
                        .push(String::from_utf8_lossy(&buf[..n]).to_ascii_lowercase());
                    let _ = sock
                        .write_all(
                            b"HTTP/1.1 200 OK\r\ncontent-length: 0\r\nconnection: close\r\n\r\n",
                        )
                        .await;
                });
            }
        });
        (format!("http://{addr}"), seen)
    }

    /// A metrics page that cannot be read, or none to read, makes the scrape
    /// `None`, so the window's deltas are unknown rather than counted from
    /// zero.
    #[tokio::test]
    async fn a_failed_scrape_is_none_not_an_empty_page() {
        let client = Client::new();
        assert_eq!(scrape(&client, &[]).await, None);
        let dead = vec!["http://127.0.0.1:9".to_string()];
        assert_eq!(scrape(&client, &dead).await, None);
    }

    /// `--token` goes to the servers on every request and never to the
    /// metrics endpoints; without one, no Authorization is sent.
    #[tokio::test]
    async fn the_token_goes_to_the_servers_only() {
        let (url, seen) = recording().await;
        let args = Args::parse_from(["leep-swarm", "--token", "sekret-for-test"]);
        let (servers, scraper) = clients(&args).unwrap();
        servers
            .get(format!("{url}/v1/refs/main"))
            .send()
            .await
            .unwrap();
        scrape(&scraper, std::slice::from_ref(&url)).await;
        let heads = seen.lock().unwrap().clone();
        assert_eq!(heads.len(), 2, "{heads:?}");
        assert!(
            heads[0].contains("authorization: bearer sekret-for-test"),
            "{}",
            heads[0]
        );
        assert!(!heads[1].contains("authorization"), "{}", heads[1]);

        let (url, seen) = recording().await;
        // Whatever LEEP_SWARM_TOKEN the test process has.
        let mut none = Args::parse_from(["leep-swarm"]);
        none.token = None;
        let (servers, _) = clients(&none).unwrap();
        servers
            .get(format!("{url}/v1/refs/main"))
            .send()
            .await
            .unwrap();
        assert!(!seen.lock().unwrap()[0].contains("authorization"));
    }

    #[tokio::test]
    async fn a_shed_read_carries_its_retry_after() {
        let client = Client::new();
        let shed = answering(
            "HTTP/1.1 503 Service Unavailable\r\nretry-after: 3\r\nleep-refused: read-class\r\n\
             content-length: 0\r\nconnection: close\r\n\r\n",
        )
        .await;
        let a = read_at(&client, format!("{shed}/v1/blame/x?path=a"), None, true).await;
        assert!(matches!(a, ReadAnswer::Shed(w) if w == Duration::from_secs(3)));

        // Without Retry-After, a second; without Leep-Refused, not shed.
        let bare = answering(
            "HTTP/1.1 503 Service Unavailable\r\nleep-refused: read-class\r\n\
             content-length: 0\r\nconnection: close\r\n\r\n",
        )
        .await;
        let a = read_at(&client, format!("{bare}/v1/log/x?path=a"), None, true).await;
        assert!(matches!(a, ReadAnswer::Shed(w) if w == Duration::from_secs(1)));
        let failing = answering(
            "HTTP/1.1 503 Service Unavailable\r\nretry-after: 3\r\n\
             content-length: 0\r\nconnection: close\r\n\r\n",
        )
        .await;
        let a = read_at(&client, format!("{failing}/v1/blame/x"), None, true).await;
        assert!(matches!(a, ReadAnswer::Status(503)));
    }

    #[test]
    fn shed_reads_are_counted_by_the_servers_class() {
        assert_eq!(read_class(Read::Blame, "/v1/blame/x?path=f"), Some("blame"));
        assert_eq!(
            read_class(Read::Log, "/v1/log/x?limit=20&path=hot/h1"),
            Some("log_filtered")
        );
        assert_eq!(read_class(Read::Log, "/v1/log/x?limit=20"), None);
        assert_eq!(
            read_class(Read::Search, "/v1/search/main?q=a"),
            Some("search")
        );
        assert_eq!(read_class(Read::Files, "/v1/files/x"), None);
        assert_eq!(read_class(Read::Diff, "/v1/diff?to=x"), None);
    }

    #[test]
    fn pool_gauges_and_statements_are_read_by_label() {
        let page = "# TYPE x gauge\n\
            leep_meta_pool_connections{pool=\"data\",state=\"in_use\"} 7\n\
            leep_meta_pool_connections{pool=\"data\",state=\"idle\"} 3\n\
            leep_meta_pool_connections{pool=\"land\",state=\"in_use\"} 2\n\
            leep_meta_statements_total{op=\"get_ref\",pool=\"land\"} 30\n\
            leep_meta_statements_total{op=\"get_ref\",pool=\"data\"} 70\n";
        let pools = pool_in_use(page);
        assert_eq!(pools["data"], 7.0);
        assert_eq!(pools["land"], 2.0);
        assert_eq!(statements_per_land("", page, None, 10), Some(10.0));
        assert_eq!(
            statements_per_land("", page, Some("pool=\"land\""), 10),
            Some(3.0)
        );
        assert_eq!(statements_per_land("", "", None, 10), None);
    }

    #[test]
    fn a_shed_agent_waits_the_retry_after_plus_up_to_half() {
        let w = Duration::from_secs(2);
        assert_eq!(shed_backoff(w, 0.0), w);
        assert_eq!(shed_backoff(w, 0.5), Duration::from_millis(2500));
        assert!(shed_backoff(w, 0.999_999) < Duration::from_secs(3));
        assert_eq!(shed_backoff(w, 7.0), Duration::from_secs(3));
    }
}
