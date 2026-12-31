//! Land throughput under contention: N agents, each in a loop, read `main`,
//! upload blobs, create a changeset on that head and land it onto `main`.
//! Reports lands per second, upload, create and land latency and the server's
//! retry counters for each N, and optionally times a missing-blobs query.
//! Several `--server` URLs share the agents round-robin, to measure server
//! instances that share one database racing for the same ref. Latencies
//! include lands still waiting when the window closes (each agent finishes
//! its land before stopping); lands per second counts only lands answered
//! inside the window, and "stalled agents" those with none answered there.
//! See "Concurrent lands on one ref" in docs/PERFORMANCE.md.

use std::collections::BTreeMap;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use anyhow::{bail, Context, Result};
use clap::Parser;
use leep_core::api::{
    CasRefRequest, CreateChangesetResponse, LandRequest, LandResponse, MissingBlobsRequest,
    MissingBlobsResponse, RefResponse,
};
use leep_core::{Changeset, ChangesetId, FileChange, FileKind, Hash, RepoPath};
use reqwest::Client;

#[derive(Parser)]
#[command(about = "Concurrent lands onto one ref against a running leep-server")]
struct Args {
    /// Server base URLs, comma separated: agent `i` talks to server
    /// `i % count`. Instances must share the metadata and blob stores.
    #[arg(long, value_delimiter = ',', default_value = "http://127.0.0.1:7070")]
    server: Vec<String>,
    /// The servers' `--metrics-listen` base URLs, to read and sum their land
    /// counters.
    #[arg(long, value_delimiter = ',')]
    metrics: Vec<String>,
    /// Agent counts to run, one after another.
    #[arg(long, value_delimiter = ',', default_value = "1,4,16,64")]
    agents: Vec<usize>,
    /// Seconds each agent count runs (after a one-second warm-up).
    #[arg(long, default_value_t = 20)]
    duration: u64,
    /// Ref the agents land onto; created when absent.
    #[arg(long, default_value = "main")]
    target: String,
    /// Files each changeset writes, each its own uploaded blob.
    #[arg(long, default_value_t = 1)]
    files: usize,
    /// Bytes per uploaded blob (at least the edit line).
    #[arg(long, default_value_t = 0)]
    blob_bytes: usize,
    /// Before the land rounds, ask `/v1/blobs/missing` about this many hashes
    /// (none stored) and report the time; 0 skips it.
    #[arg(long, default_value_t = 0)]
    missing: usize,
    /// Hashes per missing-blobs request; 0 sends them all in one.
    #[arg(long, default_value_t = 0)]
    missing_chunk: usize,
    /// Write one JSON row per agent count here as well.
    #[arg(long)]
    json: Option<std::path::PathBuf>,
}

/// One agent count's results, for `--json`.
#[derive(serde::Serialize)]
struct Row {
    servers: usize,
    agents: usize,
    lands: u64,
    lands_per_s: f64,
    p50_ms: f64,
    p99_ms: f64,
    create_p99_ms: f64,
    retried_409: u64,
    /// `--metrics` named servers and a page of theirs could not be read, so
    /// the counts from the pages are unknown (null). A count that is null
    /// while this is false was not on the pages.
    metrics_unread: bool,
    cas_losses: Option<f64>,
    batch_mean: Option<f64>,
    stalled_agents: usize,
    /// `leep_meta_statements_total` per land answered inside the window,
    /// over all traffic and on the land pool (ADR 0081).
    statements_per_land: Option<f64>,
    land_pool_statements_per_land: Option<f64>,
}

struct Http {
    client: Client,
    base: String,
}

impl Http {
    async fn json<T: serde::de::DeserializeOwned>(
        &self,
        method: reqwest::Method,
        path: &str,
        body: Option<Vec<u8>>,
    ) -> Result<(u16, Option<T>)> {
        let mut rq = self.client.request(method, format!("{}{path}", self.base));
        if let Some(b) = body {
            rq = rq.header("content-type", "application/json").body(b);
        }
        let res = rq.send().await?;
        let status = res.status().as_u16();
        let bytes = res.bytes().await?;
        if status != 200 {
            return Ok((status, None));
        }
        Ok((status, Some(serde_json::from_slice(&bytes)?)))
    }

    async fn put_blob(&self, data: &[u8]) -> Result<Hash> {
        let h = Hash::of_blob(data);
        let res = self
            .client
            .put(format!("{}/v1/blobs/{h}", self.base))
            .header("content-type", "application/octet-stream")
            .body(data.to_vec())
            .send()
            .await?;
        if !res.status().is_success() {
            bail!("blob put: {}", res.status());
        }
        Ok(h)
    }

    async fn head(&self, target: &str) -> Result<Option<ChangesetId>> {
        let (_, r): (_, Option<RefResponse>) = self
            .json(reqwest::Method::GET, &format!("/v1/refs/{target}"), None)
            .await?;
        Ok(r.and_then(|r| r.target))
    }

    async fn create(&self, cs: &Changeset) -> Result<ChangesetId> {
        let (status, r): (_, Option<CreateChangesetResponse>) = self
            .json(
                reqwest::Method::POST,
                "/v1/changesets",
                Some(serde_json::to_vec(cs)?),
            )
            .await?;
        Ok(r.with_context(|| format!("create changeset: {status}"))?.id)
    }
}

fn modify(data: &[u8]) -> FileChange {
    FileChange::Modify {
        content: Hash::of_blob(data),
        kind: FileKind::Regular,
        size: data.len() as u64,
    }
}

#[derive(Default)]
struct Totals {
    /// Lands answered inside the measured window: the throughput.
    lands: u64,
    /// Latency of every land answered after the window opened, including
    /// those still waiting when it closed, so a starved land is not dropped
    /// from the percentiles.
    latencies_us: Vec<u64>,
    put_us: Vec<u64>,
    create_us: Vec<u64>,
    rebased: u64,
    retried_409: u64,
    attempts_above_one: u64,
    /// Lands answered by each server, to show one instance starving another.
    per_server: Vec<u64>,
    /// Agents that had a land answered inside the window.
    progressed: std::collections::HashSet<usize>,
}

#[allow(clippy::too_many_arguments)]
async fn agent(
    http: Arc<Http>,
    target: String,
    files: usize,
    blob_bytes: usize,
    who: usize,
    server: usize,
    stop: Arc<AtomicBool>,
    measuring: Arc<AtomicBool>,
    totals: Arc<Mutex<Totals>>,
) -> Result<()> {
    let mut seq = 0u64;
    while !stop.load(Ordering::Relaxed) {
        seq += 1;
        let head = http.head(&target).await?;
        let mut changes = BTreeMap::new();
        let mut puts = Vec::with_capacity(files);
        for f in 0..files {
            let mut body = format!("agent {who} edit {seq} file {f} {:?}\n", Instant::now());
            while body.len() < blob_bytes {
                body.push_str("0123456789abcdef");
            }
            let t = Instant::now();
            http.put_blob(body.as_bytes()).await?;
            puts.push(t.elapsed().as_micros() as u64);
            let name = if files == 1 {
                "f".to_string()
            } else {
                format!("f{f}")
            };
            changes.insert(
                RepoPath::new(format!("agents/a{who}/{name}").as_str())?,
                modify(body.as_bytes()),
            );
        }
        let cs = Changeset {
            parents: head.into_iter().collect(),
            author: format!("bench-agent-{who}"),
            timestamp: 1_700_000_000 + seq as i64,
            message: format!("agent {who} edit {seq}"),
            changes,
            extra: BTreeMap::new(),
        };
        let tc = Instant::now();
        let id = http.create(&cs).await?;
        let create_us = tc.elapsed().as_micros() as u64;
        let req = serde_json::to_vec(&LandRequest {
            changeset: id,
            target_ref: target.clone(),
            create: None,
            land_id: None,
        })?;
        let t0 = Instant::now();
        let mut retried = 0;
        let resp = loop {
            let (status, r): (_, Option<LandResponse>) = http
                .json(reqwest::Method::POST, "/v1/land", Some(req.clone()))
                .await?;
            match (status, r) {
                (200, Some(r)) => break r,
                (409, _) => {
                    retried += 1;
                    tokio::time::sleep(Duration::from_millis(50)).await;
                }
                (s, _) => bail!("land answered {s}"),
            }
        };
        let dt = t0.elapsed();
        let LandResponse::Landed {
            rebased, attempts, ..
        } = resp
        else {
            bail!("unexpected conflicts: agents edit disjoint files");
        };
        if measuring.load(Ordering::Relaxed) {
            let mut t = totals.lock().unwrap();
            t.latencies_us.push(dt.as_micros() as u64);
            t.put_us.extend(puts);
            t.create_us.push(create_us);
            t.rebased += u64::from(rebased);
            t.retried_409 += retried;
            t.attempts_above_one += u64::from(attempts > 1);
            if !stop.load(Ordering::Relaxed) {
                t.lands += 1;
                t.progressed.insert(who);
                if t.per_server.len() <= server {
                    t.per_server.resize(server + 1, 0);
                }
                t.per_server[server] += 1;
            }
        }
    }
    Ok(())
}

/// Sum of every sample of `name` (any labels) in a Prometheus text page.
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

/// Every server's metrics page, concatenated so `metric` sums across them;
/// `None` if one could not be read or none was named, since a missing page
/// counted as zeros would make the window's deltas wrong.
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

#[tokio::main]
async fn main() -> Result<()> {
    let args: Args = leep_core::help_env::parse();
    let client = Client::builder()
        .no_proxy()
        // The server's token goes nowhere else.
        .redirect(reqwest::redirect::Policy::none())
        .timeout(Duration::from_secs(120))
        .tcp_nodelay(true)
        // Below the server's default --header-read-timeout (30 s).
        .pool_idle_timeout(Duration::from_secs(20))
        .pool_max_idle_per_host(256)
        .build()?;
    let servers: Vec<Arc<Http>> = args
        .server
        .iter()
        .map(|s| {
            Arc::new(Http {
                client: client.clone(),
                base: s.trim_end_matches('/').to_string(),
            })
        })
        .collect();
    let http = Arc::clone(&servers[0]);

    if args.missing > 0 {
        let hashes: Vec<Hash> = (0..args.missing)
            .map(|i| Hash::of_blob(format!("never stored {i}").as_bytes()))
            .collect();
        let chunk = if args.missing_chunk == 0 {
            hashes.len()
        } else {
            args.missing_chunk
        };
        for round in 0..3 {
            let t = Instant::now();
            let mut missing = 0;
            for part in hashes.chunks(chunk) {
                let (status, r): (_, Option<MissingBlobsResponse>) = http
                    .json(
                        reqwest::Method::POST,
                        "/v1/blobs/missing",
                        Some(serde_json::to_vec(&MissingBlobsRequest {
                            hashes: part.to_vec(),
                        })?),
                    )
                    .await?;
                missing += r
                    .with_context(|| format!("missing blobs: {status}"))?
                    .missing
                    .len();
            }
            println!(
                "missing-blobs round {round}: {} hashes in {} requests of {chunk}: {:.1} ms ({missing} missing)",
                hashes.len(),
                hashes.len().div_ceil(chunk),
                t.elapsed().as_secs_f64() * 1000.0
            );
        }
    }

    if http.head(&args.target).await?.is_none() {
        let mut changes = BTreeMap::new();
        for d in 0..10 {
            for f in 0..20 {
                let data = format!("file {d}/{f}\n").into_bytes();
                http.put_blob(&data).await?;
                changes.insert(RepoPath::new(format!("d{d}/f{f}").as_str())?, modify(&data));
            }
        }
        let root = http
            .create(&Changeset {
                parents: vec![],
                author: "bench".into(),
                timestamp: 1_700_000_000,
                message: "bench root".into(),
                changes,
                extra: BTreeMap::new(),
            })
            .await?;
        let (status, _): (_, Option<serde_json::Value>) = http
            .json(
                reqwest::Method::POST,
                &format!("/v1/refs/{}", args.target),
                Some(serde_json::to_vec(&CasRefRequest {
                    expected: None,
                    new: Some(root),
                    operation: None,
                    message: None,
                })?),
            )
            .await?;
        if status != 200 {
            bail!("creating {}: {status}", args.target);
        }
    }

    println!(
        "| servers | agents | lands | lands/s | p50 ms | p99 ms | max ms | blob puts/s | put p50/p99 ms | create p50/p99 ms | replayed | 409 retries | CAS losses | attempts>1 | lock wait mean ms | batch mean | lands per server | stalled agents |"
    );
    println!("|---|---|---|---|---|---|---|---|---|---|---|---|---|---|---|---|---|---|");
    let mut rows = Vec::new();
    for &n in &args.agents {
        let stop = Arc::new(AtomicBool::new(false));
        let measuring = Arc::new(AtomicBool::new(false));
        let totals = Arc::new(Mutex::new(Totals::default()));
        let tasks: Vec<_> = (0..n)
            .map(|i| {
                tokio::spawn(agent(
                    Arc::clone(&servers[i % servers.len()]),
                    args.target.clone(),
                    args.files.max(1),
                    args.blob_bytes,
                    i,
                    i % servers.len(),
                    Arc::clone(&stop),
                    Arc::clone(&measuring),
                    Arc::clone(&totals),
                ))
            })
            .collect();
        tokio::time::sleep(Duration::from_secs(1)).await;
        let before = scrape(&client, &args.metrics).await;
        measuring.store(true, Ordering::Relaxed);
        let started = Instant::now();
        tokio::time::sleep(Duration::from_secs(args.duration)).await;
        stop.store(true, Ordering::Relaxed);
        let elapsed = started.elapsed().as_secs_f64();
        let after = scrape(&client, &args.metrics).await;
        for t in tasks {
            t.await??;
        }
        let pages = before.as_deref().zip(after.as_deref());
        let d = |name: &str| pages.map(|(b, a)| metric(a, name) - metric(b, name));
        let shown = |v: Option<f64>| v.map_or("-".to_string(), |v| v.to_string());
        let mut t = totals.lock().unwrap();
        t.latencies_us.sort_unstable();
        t.put_us.sort_unstable();
        t.create_us.sort_unstable();
        let lands = t.lands;
        t.per_server.resize(servers.len(), 0);
        let stalled = n - t.progressed.len();
        let waits = d("leep_land_lock_wait_seconds_count").unwrap_or(0.0);
        let batches = d("leep_land_batch_size_count").unwrap_or(0.0);
        println!(
            "| {} | {n} | {lands} | {:.1} | {:.1} | {:.1} | {:.1} | {:.0} | {:.1} / {:.1} | {:.1} / {:.1} | {} | {} | {} | {} | {} | {} | {} | {stalled} |",
            servers.len(),
            lands as f64 / elapsed,
            pct(&t.latencies_us, 0.5),
            pct(&t.latencies_us, 0.99),
            pct(&t.latencies_us, 1.0),
            t.put_us.len() as f64 / elapsed,
            pct(&t.put_us, 0.5),
            pct(&t.put_us, 0.99),
            pct(&t.create_us, 0.5),
            pct(&t.create_us, 0.99),
            t.rebased,
            t.retried_409,
            shown(d("leep_land_cas_losses_total")),
            t.attempts_above_one,
            match d("leep_land_lock_wait_seconds_sum") {
                Some(sum) if waits > 0.0 => format!("{:.1}", 1000.0 * sum / waits),
                _ => "-".into(),
            },
            match d("leep_land_batch_size_sum") {
                Some(sum) if batches > 0.0 => format!("{:.2}", sum / batches),
                _ => "-".into(),
            },
            t.per_server
                .iter()
                .map(u64::to_string)
                .collect::<Vec<_>>()
                .join(" / "),
        );
        let statements = |label: Option<&str>| {
            let read = |page: &str| match label {
                Some(l) => metric_labeled(page, "leep_meta_statements_total", l),
                None => metric(page, "leep_meta_statements_total"),
            };
            let (before, after) = pages?;
            (metric(after, "leep_meta_statements_total") > 0.0 && lands > 0)
                .then(|| (read(after) - read(before)) / lands as f64)
        };
        rows.push(Row {
            servers: servers.len(),
            agents: n,
            lands,
            lands_per_s: lands as f64 / elapsed,
            p50_ms: pct(&t.latencies_us, 0.5),
            p99_ms: pct(&t.latencies_us, 0.99),
            create_p99_ms: pct(&t.create_us, 0.99),
            retried_409: t.retried_409,
            metrics_unread: !args.metrics.is_empty() && pages.is_none(),
            cas_losses: d("leep_land_cas_losses_total"),
            batch_mean: d("leep_land_batch_size_sum")
                .filter(|_| batches > 0.0)
                .map(|sum| sum / batches),
            stalled_agents: stalled,
            statements_per_land: statements(None),
            land_pool_statements_per_land: statements(Some("pool=\"land\"")),
        });
    }
    if let Some(p) = &args.json {
        std::fs::write(p, serde_json::to_vec_pretty(&rows)?)?;
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A metrics page that cannot be read, or none to read, makes the
    /// scrape `None`, so the counts are unknown rather than zero.
    #[tokio::test]
    async fn a_failed_scrape_is_none_not_an_empty_page() {
        let client = Client::new();
        assert_eq!(scrape(&client, &[]).await, None);
        let dead = vec!["http://127.0.0.1:9".to_string()];
        assert_eq!(scrape(&client, &dead).await, None);
    }
}
