//! Clients that change the same line: each client loops, making a change on
//! the ref's head and landing it. A share of the changes rewrite the first
//! line of one shared file; the rest write a file of the client's own. A
//! change answered with conflicts is made again on the head it lost to (the
//! client fetches the file, rewrites the line, uploads, creates) and landed
//! again, until it lands or the run ends. `--kind region` gives each client
//! its own line of the shared file instead, which merges cleanly, and
//! `--kind mixed` adds such changes to a second file beside the shared
//! line. Reports, per kind of change, the
//! time from the first try to the land and where it went, the clients with
//! no land in the window, and checks that every landed change is on the ref
//! once with its content.

use std::collections::{BTreeMap, HashMap};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use anyhow::{bail, Context, Result};
use clap::Parser;
use leep_core::api::{
    CreateChangesetResponse, FilesResponse, LandId, LandRequest, LandResponse, LogResponse,
    RefResponse,
};
use leep_core::{Changeset, ChangesetId, FileChange, FileKind, Hash, RepoPath};
use reqwest::{Client, StatusCode};

#[derive(Parser)]
struct Args {
    #[arg(long, default_value = "http://127.0.0.1:7070")]
    server: String,
    #[arg(long)]
    metrics: Option<String>,
    #[arg(long, default_value_t = 256)]
    clients: usize,
    /// Seconds clients start new changes; in-flight ones finish after.
    #[arg(long, default_value_t = 60)]
    duration: u64,
    /// Seconds after the window a change still being landed may take.
    #[arg(long, default_value_t = 30)]
    grace: u64,
    /// Share of changes that rewrite the shared line.
    #[arg(long, default_value_t = 0.1)]
    hot: f64,
    /// Lines of the shared file; 0 is 10 per client plus 10 (2,570 at 256
    /// clients).
    #[arg(long, default_value_t = 0)]
    lines: usize,
    /// Seconds before the measured window; changes go on through it.
    #[arg(long, default_value_t = 20)]
    warmup: u64,
    /// Wait this many ms after any 409, 429 or 503 instead of the server's
    /// Retry-After.
    #[arg(long)]
    fixed_wait_ms: Option<u64>,
    #[arg(long, default_value = "main")]
    target: String,
    #[arg(long, default_value_t = 1)]
    seed: u64,
    /// Skip reading the shared file at the head before a redo (its rest
    /// never changes).
    #[arg(long)]
    no_fetch: bool,
    /// line: a shared change rewrites line 1 (a real conflict). region:
    /// client i rewrites its own line 10*i+5, which a merge takes cleanly.
    /// mixed: --hot of the changes are line changes, and as many again are
    /// region changes to a second file.
    #[arg(long, default_value = "line")]
    kind: String,
    /// Seconds a client waits after a conflict before it redoes the change,
    /// drawn evenly from MIN-MAX: a person merging by hand.
    #[arg(long)]
    redo_delay: Option<String>,
    /// Write one JSON object of the results here.
    #[arg(long)]
    json: Option<std::path::PathBuf>,
}

impl Args {
    fn lines_for(&self) -> usize {
        if self.lines == 0 {
            10 * self.clients + 10
        } else {
            self.lines
        }
    }
}

const HOT: &str = "shared/hot.txt";
/// The second shared file of `--kind mixed`, changed region-wise.
const REGION: &str = "shared/region.txt";

/// Client `who`'s own row of a region change rewritten to `marker`.
fn with_row(text: &str, who: usize, marker: &str) -> String {
    let mine = 10 * who + 5;
    let mut out = String::with_capacity(text.len() + 32);
    for (n, l) in text.lines().enumerate() {
        if n + 1 == mine {
            out.push_str(marker);
        } else {
            out.push_str(l);
        }
        out.push('\n');
    }
    out
}

struct Rng(u64);
impl Rng {
    fn next(&mut self) -> u64 {
        self.0 ^= self.0 >> 12;
        self.0 ^= self.0 << 25;
        self.0 ^= self.0 >> 27;
        self.0.wrapping_mul(0x2545_F491_4F6C_DD1D)
    }
    fn unit(&mut self) -> f64 {
        (self.next() >> 11) as f64 / (1u64 << 53) as f64
    }
}

struct Http {
    c: Client,
    base: String,
}

enum Land {
    Done(LandResponse),
    Refused(Duration),
    Status(u16),
}

impl Http {
    async fn get<T: serde::de::DeserializeOwned>(&self, path: &str) -> Result<T> {
        let r = self.c.get(format!("{}{path}", self.base)).send().await?;
        let s = r.status();
        let b = r.bytes().await?;
        if s != StatusCode::OK {
            bail!("GET {path}: {s}");
        }
        Ok(serde_json::from_slice(&b)?)
    }
    async fn blob(&self, h: Hash) -> Result<Vec<u8>> {
        let r = self
            .c
            .get(format!("{}/v1/blobs/{h}", self.base))
            .send()
            .await?;
        if !r.status().is_success() {
            bail!("blob get {}", r.status());
        }
        Ok(r.bytes().await?.to_vec())
    }
    async fn put(&self, data: &[u8]) -> Result<Hash> {
        let h = Hash::of_blob(data);
        loop {
            let r = self
                .c
                .put(format!("{}/v1/blobs/{h}", self.base))
                .header("content-type", "application/octet-stream")
                .body(data.to_vec())
                .send()
                .await?;
            if r.status().is_success() {
                return Ok(h);
            }
            if r.status() == StatusCode::SERVICE_UNAVAILABLE {
                tokio::time::sleep(Duration::from_millis(200)).await;
                continue;
            }
            bail!("blob put {}", r.status());
        }
    }
    async fn create(&self, cs: &Changeset) -> Result<ChangesetId> {
        loop {
            let r = self
                .c
                .post(format!("{}/v1/changesets", self.base))
                .header("content-type", "application/json")
                .body(serde_json::to_vec(cs)?)
                .send()
                .await?;
            let s = r.status();
            let b = r.bytes().await?;
            if s == StatusCode::OK {
                return Ok(serde_json::from_slice::<CreateChangesetResponse>(&b)?.id);
            }
            if s == StatusCode::SERVICE_UNAVAILABLE {
                tokio::time::sleep(Duration::from_millis(200)).await;
                continue;
            }
            bail!("create {s}: {}", String::from_utf8_lossy(&b));
        }
    }
    async fn land(&self, req: &LandRequest) -> Result<Land> {
        let r = self
            .c
            .post(format!("{}/v1/land", self.base))
            .header("content-type", "application/json")
            .body(serde_json::to_vec(req)?)
            .send()
            .await?;
        let s = r.status();
        if s == StatusCode::SERVICE_UNAVAILABLE
            && r.headers().contains_key(leep_core::api::REFUSED_HEADER)
        {
            let secs = r
                .headers()
                .get("retry-after")
                .and_then(|v| v.to_str().ok())
                .and_then(|v| v.trim().parse::<u64>().ok())
                .unwrap_or(1);
            return Ok(Land::Refused(Duration::from_secs(secs)));
        }
        let b = r.bytes().await?;
        if s != StatusCode::OK {
            return Ok(Land::Status(s.as_u16()));
        }
        Ok(Land::Done(serde_json::from_slice(&b)?))
    }
}

/// One change, from its first try to its end.
#[derive(Clone, Default, serde::Serialize)]
struct Change {
    client: usize,
    hot: bool,
    /// A region change to the second file (`--kind mixed`).
    region: bool,
    marker: String,
    /// Seconds from the run's start.
    start: f64,
    end: Option<f64>,
    landed: Option<String>,
    /// The blob the change put at its path, in the try that landed.
    content: Vec<(String, String)>,
    tries: u32,
    conflicts: u32,
    refusals: u32,
    other_status: u32,
    /// Seconds spent: fetching and making the change again after a loss
    /// (read the file at the head, upload, create), creating the first
    /// time, in land requests, and waiting out refusals and 409s.
    fetch: f64,
    create: f64,
    in_land: f64,
    refused_wait: f64,
    /// Part of fetch and create: the blob upload alone.
    upload: f64,
    uploaded_bytes: u64,
    /// Waiting after conflicts before the redo (`--redo-delay`).
    redo_wait: f64,
}

fn line_file(lines: usize, first: &str) -> String {
    let mut s = format!("{first}\n");
    for i in 2..=lines {
        s.push_str(&format!("line {i}\n"));
    }
    s
}

#[allow(clippy::too_many_arguments)]
async fn client(
    http: Arc<Http>,
    args: Arc<Args>,
    who: usize,
    t0: Instant,
    stop: Arc<AtomicBool>,
    hard_stop: Arc<AtomicBool>,
    out: Arc<Mutex<Vec<Change>>>,
) -> Result<()> {
    let mut rng = Rng(args.seed.wrapping_mul(0x9E37_79B9_7F4A_7C15)
        ^ (who as u64 + 1).wrapping_mul(0xD1B5_4A32_D192_ED03));
    let target = args.target.clone();
    let redo_delay: Option<(f64, f64)> = match &args.redo_delay {
        Some(d) => {
            let (lo, hi) = d.split_once('-').context("--redo-delay MIN-MAX")?;
            Some((lo.parse()?, hi.parse()?))
        }
        None => None,
    };
    let mut seq = 0u64;
    while !stop.load(Ordering::Relaxed) {
        seq += 1;
        let u = rng.unit();
        let hot = u < args.hot;
        let region = args.kind == "mixed" && !hot && u < 2.0 * args.hot;
        let marker = format!("c{who} s{seq}");
        let mut ch = Change {
            client: who,
            hot,
            region,
            marker: marker.clone(),
            start: t0.elapsed().as_secs_f64(),
            ..Default::default()
        };
        let land_key = blake3::hash(marker.as_bytes());
        let mut head: ChangesetId = http
            .get::<RefResponse>(&format!("/v1/refs/{target}"))
            .await?
            .target
            .context("no head")?;
        let mut first = true;
        // Two files of the client's own in every change.
        let mut own = BTreeMap::new();
        let tu = Instant::now();
        for f in 0..2 {
            let body = format!("{marker} file {f}\n");
            let h = http.put(body.as_bytes()).await?;
            ch.uploaded_bytes += body.len() as u64;
            own.insert(format!("own/c{who}/f{f}"), (h, body.len() as u64));
        }
        ch.upload += tu.elapsed().as_secs_f64();
        ch.create += tu.elapsed().as_secs_f64();
        let hot_line = line_file(args.lines_for(), "line 1");
        // Each try: make the change on `head`, land it.
        loop {
            let tf = Instant::now();
            let mut files_now = own.clone();
            if hot {
                // Rewrite the first line of the file at the head. The same
                // bytes on every redo, since the rest does not change.
                let text = if args.no_fetch {
                    hot_line.clone()
                } else {
                    let files: FilesResponse =
                        http.get(&format!("/v1/files/{head}?prefix=shared")).await?;
                    let f = files
                        .files
                        .iter()
                        .find(|f| f.path.as_str() == HOT)
                        .context("hot file")?;
                    String::from_utf8(http.blob(f.content).await?)?
                };
                let body = if args.kind == "region" {
                    with_row(&text, who, &marker)
                } else {
                    let rest = text.split_once('\n').map(|x| x.1).unwrap_or("");
                    format!("{marker}\n{rest}")
                };
                let tu = Instant::now();
                let h = http.put(body.as_bytes()).await?;
                ch.upload += tu.elapsed().as_secs_f64();
                ch.uploaded_bytes += body.len() as u64;
                files_now.insert(HOT.to_string(), (h, body.len() as u64));
            }
            if region {
                let text = if args.no_fetch {
                    hot_line.clone()
                } else {
                    let files: FilesResponse =
                        http.get(&format!("/v1/files/{head}?prefix=shared")).await?;
                    let f = files
                        .files
                        .iter()
                        .find(|f| f.path.as_str() == REGION)
                        .context("region file")?;
                    String::from_utf8(http.blob(f.content).await?)?
                };
                let body = with_row(&text, who, &marker);
                let tu = Instant::now();
                let h = http.put(body.as_bytes()).await?;
                ch.upload += tu.elapsed().as_secs_f64();
                ch.uploaded_bytes += body.len() as u64;
                files_now.insert(REGION.to_string(), (h, body.len() as u64));
            }
            let mut changes = BTreeMap::new();
            for (p, (h, size)) in &files_now {
                changes.insert(
                    RepoPath::new(p.as_str())?,
                    FileChange::Modify {
                        content: *h,
                        kind: FileKind::Regular,
                        size: *size,
                    },
                );
            }
            let cs = Changeset {
                parents: vec![head],
                author: format!("client-{who}"),
                timestamp: 1_700_000_000 + seq as i64,
                message: marker.clone(),
                changes,
                extra: BTreeMap::new(),
            };
            let id = http.create(&cs).await?;
            let made = tf.elapsed().as_secs_f64();
            if first {
                ch.create += made;
            } else {
                ch.fetch += made;
            }
            first = false;
            ch.tries += 1;
            // A new id per try: each try is another changeset.
            let mut key = [0u8; 16];
            key.copy_from_slice(&land_key.as_bytes()[..16]);
            key[15] ^= ch.tries as u8;
            key[14] ^= (ch.tries >> 8) as u8;
            let req = LandRequest {
                changeset: id,
                target_ref: target.clone(),
                create: None,
                land_id: Some(LandId::from_bytes(&key).expect("16 bytes")),
            };
            let answer = loop {
                if hard_stop.load(Ordering::Relaxed) {
                    break None;
                }
                let tl = Instant::now();
                let a = http.land(&req).await?;
                ch.in_land += tl.elapsed().as_secs_f64();
                match a {
                    Land::Done(r) => break Some(r),
                    Land::Refused(w) => {
                        ch.refusals += 1;
                        let w = match args.fixed_wait_ms {
                            Some(ms) => Duration::from_millis(ms),
                            None => w.mul_f64(1.0 + rng.unit() / 2.0),
                        };
                        ch.refused_wait += w.as_secs_f64();
                        tokio::time::sleep(w).await;
                    }
                    Land::Status(s) => {
                        ch.other_status += 1;
                        let w = Duration::from_millis(match args.fixed_wait_ms {
                            Some(ms) => ms,
                            None if s == 409 => 20 + (rng.next() % 80),
                            None => 200,
                        });
                        ch.refused_wait += w.as_secs_f64();
                        tokio::time::sleep(w).await;
                    }
                }
            };
            match answer {
                Some(LandResponse::Landed { landed, .. }) => {
                    ch.end = Some(t0.elapsed().as_secs_f64());
                    ch.landed = Some(landed.to_string());
                    ch.content = files_now
                        .iter()
                        .map(|(p, (h, _))| (p.clone(), h.to_string()))
                        .collect();
                    break;
                }
                Some(LandResponse::Conflicts { onto, .. }) => {
                    ch.conflicts += 1;
                    head = onto;
                    if hard_stop.load(Ordering::Relaxed) {
                        break;
                    }
                    if let Some((lo, hi)) = redo_delay {
                        let w = lo + (hi - lo) * rng.unit();
                        ch.redo_wait += w;
                        tokio::time::sleep(Duration::from_secs_f64(w)).await;
                    }
                }
                None => break,
            }
        }
        out.lock().unwrap().push(ch);
    }
    Ok(())
}

fn hist(page: &str, name: &str) -> (f64, f64) {
    let mut sum = 0.0;
    let mut count = 0.0;
    for l in page.lines().filter(|l| !l.starts_with('#')) {
        let v = l.rsplit(' ').next().and_then(|v| v.parse::<f64>().ok());
        if let Some(r) = l.strip_prefix(&format!("{name}_sum")) {
            if r.starts_with(' ') || r.starts_with('{') {
                sum += v.unwrap_or(0.0);
            }
        } else if let Some(r) = l.strip_prefix(&format!("{name}_count")) {
            if r.starts_with(' ') || r.starts_with('{') {
                count += v.unwrap_or(0.0);
            }
        }
    }
    (sum, count)
}

fn counter(page: &str, name: &str) -> f64 {
    page.lines()
        .filter(|l| !l.starts_with('#'))
        .filter(|l| {
            l.strip_prefix(name)
                .is_some_and(|r| r.starts_with(' ') || r.starts_with('{'))
        })
        .filter_map(|l| l.rsplit(' ').next()?.parse::<f64>().ok())
        .sum()
}

fn labeled(page: &str, name: &str, label: &str) -> f64 {
    page.lines()
        .filter(|l| !l.starts_with('#'))
        .filter(|l| {
            l.strip_prefix(name)
                .is_some_and(|r| r.starts_with('{') && r.contains(label))
        })
        .filter_map(|l| l.rsplit(' ').next()?.parse::<f64>().ok())
        .sum()
}

fn med(v: &mut [f64]) -> (f64, f64, f64, f64) {
    if v.is_empty() {
        return (f64::NAN, f64::NAN, f64::NAN, f64::NAN);
    }
    v.sort_by(|a, b| a.partial_cmp(b).unwrap());
    let p = |q: f64| v[((v.len() - 1) as f64 * q).round() as usize];
    (p(0.0), p(0.5), p(0.9), p(1.0))
}

#[tokio::main]
async fn main() -> Result<()> {
    let args = Arc::new(Args::parse());
    let http = Arc::new(Http {
        c: Client::builder()
            .pool_max_idle_per_host(args.clients + 8)
            .timeout(Duration::from_secs(600))
            .build()?,
        base: args.server.trim_end_matches('/').to_string(),
    });
    let scrape = |m: Option<String>| async move {
        match m {
            Some(m) => reqwest::get(format!("{m}/metrics"))
                .await
                .ok()?
                .text()
                .await
                .ok(),
            None => None,
        }
    };

    // The ref with the shared file, made once.
    let target = args.target.clone();
    let head = match http.get::<RefResponse>(&format!("/v1/refs/{target}")).await {
        Ok(r) if r.target.is_some() => r.target.unwrap(),
        _ => {
            let text = line_file(args.lines_for(), "line 1");
            let h = http.put(text.as_bytes()).await?;
            let mut changes = BTreeMap::new();
            changes.insert(
                RepoPath::new(HOT)?,
                FileChange::Modify {
                    content: h,
                    kind: FileKind::Regular,
                    size: text.len() as u64,
                },
            );
            if args.kind == "mixed" {
                changes.insert(
                    RepoPath::new(REGION)?,
                    FileChange::Modify {
                        content: h,
                        kind: FileKind::Regular,
                        size: text.len() as u64,
                    },
                );
            }
            let cs = Changeset {
                parents: vec![],
                author: "setup".into(),
                timestamp: 1_700_000_000,
                message: "setup".into(),
                changes,
                extra: BTreeMap::new(),
            };
            let id = http.create(&cs).await?;
            match http
                .land(&LandRequest {
                    changeset: id,
                    target_ref: target.clone(),
                    create: Some(true),
                    land_id: None,
                })
                .await?
            {
                Land::Done(LandResponse::Landed { landed, .. }) => landed,
                _ => bail!("setup land failed"),
            }
        }
    };
    eprintln!("start head {head}");

    let stop = Arc::new(AtomicBool::new(false));
    let hard = Arc::new(AtomicBool::new(false));
    let out = Arc::new(Mutex::new(Vec::new()));
    let t0 = Instant::now();
    let mut tasks = Vec::new();
    for who in 0..args.clients {
        tasks.push(tokio::spawn(client(
            http.clone(),
            args.clone(),
            who,
            t0,
            stop.clone(),
            hard.clone(),
            out.clone(),
        )));
    }
    tokio::time::sleep(Duration::from_secs(args.warmup)).await;
    let before = scrape(args.metrics.clone()).await;
    tokio::time::sleep(Duration::from_secs(args.duration)).await;
    stop.store(true, Ordering::Relaxed);
    let after_window = scrape(args.metrics.clone()).await;
    tokio::time::sleep(Duration::from_secs(args.grace)).await;
    hard.store(true, Ordering::Relaxed);
    let mut errors = 0;
    for t in tasks {
        match t.await {
            Ok(Ok(())) => {}
            Ok(Err(e)) => {
                errors += 1;
                eprintln!("client error: {e:#}");
            }
            Err(e) => {
                errors += 1;
                eprintln!("client panicked: {e}");
            }
        }
    }
    let changes = out.lock().unwrap().clone();
    let w0 = args.warmup as f64;
    let d = w0 + args.duration as f64;

    // Who landed in the window.
    let mut landed_in: HashMap<usize, u32> = HashMap::new();
    let mut lands_in_window = 0u64;
    for c in &changes {
        if let Some(e) = c.end {
            if e > w0 && e <= d {
                lands_in_window += 1;
                *landed_in.entry(c.client).or_default() += 1;
            }
        }
    }
    let left_out = args.clients - landed_in.len();
    let lost: Vec<&Change> = changes.iter().filter(|c| c.landed.is_none()).collect();
    let mut report = serde_json::Map::new();
    report.insert("clients".into(), args.clients.into());
    report.insert("hot".into(), args.hot.into());
    report.insert("lands_in_window".into(), lands_in_window.into());
    report.insert(
        "lands_per_s".into(),
        (lands_in_window as f64 / args.duration as f64).into(),
    );
    report.insert("left_out".into(), left_out.into());
    report.insert("not_landed".into(), lost.len().into());
    report.insert(
        "not_landed_hot".into(),
        lost.iter().filter(|c| c.hot).count().into(),
    );
    report.insert("client_errors".into(), errors.into());
    println!(
        "clients {} hot {}: {} lands in {}s = {:.1}/s; clients with no land in the window: {}; changes not landed: {} ({} contested); client errors {}",
        args.clients, args.hot, lands_in_window, args.duration, lands_in_window as f64 / args.duration as f64, left_out, lost.len(),
        lost.iter().filter(|c| c.hot).count(), errors
    );
    for (name, class) in [("contested", 0), ("region", 1), ("elsewhere", 2)] {
        if class == 1 && args.kind != "mixed" {
            continue;
        }
        let of = |c: &Change| {
            if c.hot {
                0
            } else if c.region {
                1
            } else {
                2
            }
        };
        let set: Vec<&Change> = changes
            .iter()
            .filter(|c| {
                of(c) == class && c.landed.is_some() && c.end.is_some_and(|e| e > w0 && e <= d)
            })
            .collect();
        let mut total: Vec<f64> = set.iter().map(|c| c.end.unwrap() - c.start).collect();
        let mut tries: Vec<f64> = set.iter().map(|c| c.tries as f64).collect();
        let sum = |f: &dyn Fn(&Change) -> f64| set.iter().map(|c| f(c)).sum::<f64>();
        let (tot, fe, cr, il, rw) = (
            sum(&|c| c.end.unwrap() - c.start),
            sum(&|c| c.fetch),
            sum(&|c| c.create),
            sum(&|c| c.in_land),
            sum(&|c| c.refused_wait),
        );
        let up = sum(&|c| c.upload);
        let rdw = sum(&|c| c.redo_wait);
        let upb = sum(&|c| c.uploaded_bytes as f64);
        let (a, m, p9, z) = med(&mut total);
        let (_, tm, t9, tz) = med(&mut tries);
        let conf: u32 = set.iter().map(|c| c.conflicts).sum();
        let refu: u32 = set.iter().map(|c| c.refusals).sum();
        let oth: u32 = set.iter().map(|c| c.other_status).sum();
        println!(
            "{name}: {} landed; time to land s min/median/p90/max {a:.2}/{m:.2}/{p9:.2}/{z:.2}; tries median/p90/max {tm}/{t9}/{tz}; conflicts {conf}, refusals {refu}, other statuses {oth}",
            set.len()
        );
        if tot > 0.0 {
            println!(
                "  {name} time split: in land requests {:.0}%, waiting out refusals/409 {:.0}%, fetch+redo after a loss {:.0}%, first create {:.0}%, other {:.0}%",
                100.0 * il / tot, 100.0 * rw / tot, 100.0 * fe / tot, 100.0 * cr / tot,
                100.0 * (tot - il - rw - fe - cr) / tot
            );
            println!(
                "  {name} uploads: {:.0}% of the time (inside fetch+redo and first create), {:.1} MB in all, {:.0} KB per landed change",
                100.0 * up / tot, upb / 1e6, upb / 1e3 / set.len().max(1) as f64
            );
            if rdw > 0.0 {
                println!(
                    "  {name} waiting before redos: {:.0}% of the time",
                    100.0 * rdw / tot
                );
            }
        }
        report.insert(format!("{name}_landed"), set.len().into());
        report.insert(
            format!("{name}_lands_per_s"),
            (set.len() as f64 / args.duration as f64).into(),
        );
        report.insert(format!("{name}_median_s"), m.into());
        report.insert(format!("{name}_p90_s"), p9.into());
        report.insert(format!("{name}_max_s"), z.into());
        report.insert(format!("{name}_conflicts"), conf.into());
        report.insert(format!("{name}_refusals"), refu.into());
        report.insert(format!("{name}_split_in_land"), (il / tot.max(1e-9)).into());
        report.insert(
            format!("{name}_split_refused_wait"),
            (rw / tot.max(1e-9)).into(),
        );
        report.insert(
            format!("{name}_split_fetch_redo"),
            (fe / tot.max(1e-9)).into(),
        );
    }
    // Clients stuck behind a contested change: how many were, over time.
    for s in [10.0, 20.0, 30.0, 45.0, 60.0, 80.0] {
        let stuck = changes
            .iter()
            .filter(|c| c.hot && c.start <= s && c.end.is_none_or(|e| e > s))
            .count();
        let busy = changes
            .iter()
            .filter(|c| !c.hot && c.start <= s && c.end.is_none_or(|e| e > s))
            .count();
        println!("  at {s:>4}s: {stuck} clients on a contested change, {busy} on another");
        report.insert(format!("stuck_at_{s}"), stuck.into());
    }

    if let (Some(b), Some(a)) = (&before, &after_window) {
        let dh = |n: &str| {
            let (s1, c1) = hist(b, n);
            let (s2, c2) = hist(a, n);
            (s2 - s1, c2 - c1)
        };
        let dc = |n: &str| counter(a, n) - counter(b, n);
        let (bs, bc) = dh("leep_land_batch_size");
        let (bt, btc) = dh("leep_land_batch_seconds");
        let (ld, ldc) = dh("leep_land_duration_seconds");
        let (rs, rc) = dh("leep_land_replay_seconds");
        let (br, brc) = dh("leep_land_batch_replay_seconds");
        println!(
            "server: batches {bc:.0}, mean size {:.1}, mean batch {:.0} ms (replay {:.0} ms); land request mean {:.0} ms over {ldc:.0}; replays {rc:.0} mean {:.2} ms; slow replays {:.0}, fast {:.0}; refused {:.0}; CAS losses {:.0}",
            bs / bc.max(1.0), 1e3 * bt / btc.max(1.0), 1e3 * br / brc.max(1.0), 1e3 * ld / ldc.max(1.0),
            1e3 * rs / rc.max(1.0),
            labeled(a, "leep_land_replays_total", "slow") - labeled(b, "leep_land_replays_total", "slow"),
            labeled(a, "leep_land_replays_total", "fast") - labeled(b, "leep_land_replays_total", "fast"),
            dc("leep_land_admission_refused_total"), dc("leep_land_cas_losses_total"),
        );
        for (k, v) in [
            ("batches", bc),
            ("batch_mean_size", bs / bc.max(1.0)),
            ("batch_mean_ms", 1e3 * bt / btc.max(1.0)),
            ("land_request_mean_ms", 1e3 * ld / ldc.max(1.0)),
            ("refused", dc("leep_land_admission_refused_total")),
        ] {
            report.insert(format!("server_{k}"), v.into());
        }
        let land_total: Vec<String> = a
            .lines()
            .filter(|l| l.starts_with("leep_land_total{"))
            .map(|l| l.to_string())
            .collect();
        println!("  {}", land_total.join("; "));
    }

    // Every landed change once on the ref, with its content.
    let mut want: HashMap<String, (&Change, usize)> = HashMap::new();
    for c in changes.iter().filter(|c| c.landed.is_some()) {
        want.insert(c.marker.clone(), (c, 0));
    }
    let tip = http
        .get::<RefResponse>(&format!("/v1/refs/{target}"))
        .await?
        .target
        .context("head")?;
    let mut after: Option<String> = None;
    let (mut seen, mut stray, mut wrong) = (0usize, 0usize, 0usize);
    loop {
        let q = match &after {
            Some(a) => format!("/v1/log/{tip}?limit=1000&after={a}"),
            None => format!("/v1/log/{tip}?limit=1000"),
        };
        let page: LogResponse = http.get(&q).await?;
        for e in &page.entries {
            if e.changeset.message == "setup" {
                continue;
            }
            seen += 1;
            match want.get_mut(&e.changeset.message) {
                Some((c, n)) => {
                    *n += 1;
                    let mut ok = e.changeset.changes.len() == c.content.len();
                    for (p, h) in &c.content {
                        // A clean merge of another line lands the merged
                        // file: the final file is checked below instead.
                        let merged = (args.kind == "region" && p == HOT) || p == REGION;
                        ok &= matches!(e.changeset.changes.get(&RepoPath::new(p.as_str())?),
                            Some(FileChange::Modify { content, .. }) if merged || content.to_string() == *h);
                    }
                    if !ok {
                        wrong += 1;
                    }
                }
                None => stray += 1,
            }
        }
        match page.next {
            Some(n) => after = Some(n),
            None => break,
        }
    }
    if args.kind == "region" || args.kind == "mixed" {
        // Each client's row holds its last landed shared change.
        let (file, mine): (&str, fn(&Change) -> bool) = if args.kind == "region" {
            (HOT, |c| c.hot)
        } else {
            (REGION, |c| c.region)
        };
        let files: FilesResponse = http.get(&format!("/v1/files/{tip}?prefix=shared")).await?;
        let f = files
            .files
            .iter()
            .find(|f| f.path.as_str() == file)
            .context("region file")?;
        let text = String::from_utf8(http.blob(f.content).await?)?;
        let rows: Vec<&str> = text.lines().collect();
        let mut last: HashMap<usize, (f64, &str)> = HashMap::new();
        for c in changes.iter().filter(|c| mine(c) && c.landed.is_some()) {
            let e = c.end.unwrap_or(0.0);
            if last.get(&c.client).is_none_or(|(t, _)| *t < e) {
                last.insert(c.client, (e, c.marker.as_str()));
            }
        }
        let bad_rows = last
            .iter()
            .filter(|(who, (_, m))| rows.get(10 * **who + 4) != Some(m))
            .count();
        println!(
            "shared file: {} rows; clients whose row is not their last landed change: {bad_rows}",
            rows.len()
        );
        wrong += bad_rows;
    }
    let twice = want.values().filter(|(_, n)| *n > 1).count();
    let missing = want.values().filter(|(_, n)| *n == 0).count();
    println!(
        "history: {seen} changes on the ref; landed changes missing {missing}, twice {twice}, with other content {wrong}; on the ref but not answered landed {stray}"
    );
    report.insert("history_missing".into(), missing.into());
    report.insert("history_twice".into(), twice.into());
    report.insert("history_wrong".into(), wrong.into());
    report.insert("history_stray".into(), stray.into());
    if let Some(p) = &args.json {
        let mut all = serde_json::Map::new();
        all.insert("summary".into(), serde_json::Value::Object(report));
        all.insert("changes".into(), serde_json::to_value(&changes)?);
        std::fs::write(p, serde_json::to_vec(&all)?)?;
    }
    if missing + twice + wrong + stray > 0 {
        bail!("history check failed");
    }
    Ok(())
}
