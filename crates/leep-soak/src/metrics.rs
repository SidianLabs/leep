//! Trends: the server's Prometheus metrics, process RSS and CPU, and the sizes
//! of the database and the blob directory, sampled throughout the run.

use std::collections::BTreeMap;
use std::path::PathBuf;
use std::sync::atomic::Ordering;
use std::sync::Arc;
use std::time::Duration;

use serde::Serialize;

use crate::ops::{dir_size, pg_stats, PgStats, Server};
use crate::shared::Shared;
use crate::util::linear_fit;

const CLK_TCK: f64 = 100.0;

#[derive(Clone, Debug, Default, Serialize)]
pub struct Sample {
    pub t: f64,
    pub incarnation: u32,
    pub server_rss_mib: Option<f64>,
    /// What the server's malloc has handed out less what its bounded caches
    /// hold (`leep_malloc_bytes{state="used"}` minus the derive, blob and
    /// pack caches): the memory that grows when something is kept that
    /// should not be. Unlike RSS it leaves out caches filling up to their
    /// limits and freed memory malloc keeps.
    pub server_held_mib: Option<f64>,
    /// The part of [`Sample::server_held_mib`] that is derived segments
    /// ([`INDEX_GAUGES`]): some bytes for each segmented row, so it grows
    /// with the repository by design.
    pub server_index_mib: Option<f64>,
    /// What the server's own gauges say its derive caches may take
    /// (`leep_derive_cache_limit_bytes`). The report adds the segment
    /// indexes ([`rss_ceiling`]) and the blob, pack and malloc bounds it
    /// knows from the flags.
    pub server_bound_mib: Option<f64>,
    /// What the server's gauges say its batch frame cache and its pack
    /// indexes hold ([`COUNTED_GAUGES`]): bounded by a flag and by the
    /// store, so [`rss_ceiling`] counts them in the bounds as they are.
    pub server_counted_mib: Option<f64>,
    pub server_cpu_cores: Option<f64>,
    pub harness_rss_mib: f64,
    pub db_mib: Option<f64>,
    pub blob_mib: Option<f64>,
    pub requests_total: u64,
    pub lands_total: u64,
    pub requests_per_sec: f64,
    pub lands_per_sec: f64,
    pub cache_hit_ratio: Option<f64>,
    pub in_flight: Option<f64>,
    /// `leep_blob_store_size_ratio`: stored over logical bytes (ADR 0100).
    pub blob_store_ratio: Option<f64>,
    /// Automatic delta repacks this server incarnation has run.
    pub auto_repack_runs: Option<f64>,
}

#[derive(Default)]
pub struct Trends {
    pub samples: Vec<Sample>,
    /// Last scrape of each server incarnation.
    pub scrapes: Vec<BTreeMap<String, f64>>,
    /// The server incarnation (`ops::Server::incarnation`) each of
    /// `scrapes` belongs to, so a process that never answered one, or whose
    /// counters started above the last one's, is not taken for another.
    pub scrape_incarnations: Vec<u32>,
    pub pg: Option<PgStats>,
    pub pg_first: Option<PgStats>,
    pub max_deadlocks: i64,
}

/// Parse Prometheus text into `series -> value` (labels kept in the key).
pub fn parse_prometheus(text: &str) -> BTreeMap<String, f64> {
    let mut m = BTreeMap::new();
    for line in text.lines() {
        if line.starts_with('#') || line.trim().is_empty() {
            continue;
        }
        let Some((k, v)) = line.rsplit_once(' ') else {
            continue;
        };
        if let Ok(v) = v.parse::<f64>() {
            m.insert(k.trim().to_string(), v);
        }
    }
    m
}

fn proc_status_kib(pid: u32, field: &str) -> Option<f64> {
    let text = std::fs::read_to_string(format!("/proc/{pid}/status")).ok()?;
    text.lines()
        .find_map(|l| l.strip_prefix(field))
        .and_then(|r| {
            r.trim_start_matches(':')
                .split_whitespace()
                .next()?
                .parse()
                .ok()
        })
}

fn proc_cpu_ticks(pid: u32) -> Option<f64> {
    let text = std::fs::read_to_string(format!("/proc/{pid}/stat")).ok()?;
    // The command name may contain spaces and parentheses: split after it.
    let rest = text.rsplit_once(')')?.1;
    let f: Vec<&str> = rest.split_whitespace().collect();
    // After the name: state is field 0, utime 11, stime 12.
    Some(f.get(11)?.parse::<f64>().ok()? + f.get(12)?.parse::<f64>().ok()?)
}

pub fn sum_prefix(m: &BTreeMap<String, f64>, prefix: &str) -> f64 {
    m.iter()
        .filter(|(k, _)| k.starts_with(prefix))
        .map(|(_, v)| *v)
        .sum()
}

pub struct SamplerCfg {
    pub sh: Arc<Shared>,
    pub trends: Arc<std::sync::Mutex<Trends>>,
    pub server: Option<Arc<Server>>,
    pub pid: Option<u32>,
    pub metrics_url: Option<String>,
    pub pg_url: Option<String>,
    pub blob_dir: Option<PathBuf>,
    pub every: Duration,
}

/// Keep `m` as the last scrape of server incarnation `incarnation`: a slot
/// of its own for a new incarnation, or for a counter reset (`reset`) in a
/// server the run does not restart itself.
pub fn keep_scrape(tr: &mut Trends, incarnation: u32, m: &BTreeMap<String, f64>, reset: bool) {
    if tr.scrape_incarnations.last() == Some(&incarnation) && !reset {
        *tr.scrapes.last_mut().unwrap() = m.clone();
    } else {
        tr.scrapes.push(m.clone());
        tr.scrape_incarnations.push(incarnation);
    }
}

pub async fn sampler(cfg: SamplerCfg) {
    let client = reqwest::Client::builder()
        .no_proxy()
        .timeout(Duration::from_secs(5))
        .build()
        .expect("metrics client");
    let me = std::process::id();
    let mut last_ticks: Option<(f64, f64)> = None;
    let mut last_reqs = (0u64, 0u64, 0.0f64);
    let mut last_incarnation = 0u32;
    let mut round = 0u64;
    let mut blob_mib = None;
    let mut prev_requests_sum = 0.0;
    loop {
        round += 1;
        let t = cfg.sh.now_secs();
        let incarnation = cfg
            .server
            .as_ref()
            .map_or(1, |s| s.incarnation.load(Ordering::Relaxed));
        let pid = cfg
            .server
            .as_ref()
            .map(|s| s.pid.load(Ordering::Relaxed))
            .or(cfg.pid)
            .filter(|p| *p != 0);
        let rss = pid
            .and_then(|p| proc_status_kib(p, "VmRSS"))
            .map(|k| k / 1024.0);
        let ticks = pid.and_then(proc_cpu_ticks);
        let cpu = match (ticks, last_ticks, last_incarnation == incarnation) {
            (Some(now), Some((prev, pt)), true) if t > pt => {
                Some((now - prev) / CLK_TCK / (t - pt))
            }
            _ => None,
        };
        last_ticks = ticks.map(|x| (x, t));
        last_incarnation = incarnation;

        let mut hit_ratio = None;
        let mut in_flight = None;
        let mut blob_store_ratio = None;
        let mut auto_repack_runs = None;
        let mut held = None;
        let mut index = None;
        let mut bound = None;
        let mut counted = None;
        if let Some(url) = &cfg.metrics_url {
            if let Ok(r) = client.get(url).send().await {
                if let Ok(text) = r.text().await {
                    let m = parse_prometheus(&text);
                    let reqs = sum_prefix(&m, "leep_http_requests_total");
                    let now = cfg
                        .server
                        .as_ref()
                        .map_or(1, |s| s.incarnation.load(Ordering::Relaxed));
                    let mut tr = cfg.trends.lock().unwrap();
                    // A restart between the two reads: which process
                    // answered is not known, and the next round tells.
                    if now == incarnation {
                        keep_scrape(&mut tr, incarnation, &m, reqs < prev_requests_sum);
                    }
                    prev_requests_sum = reqs;
                    let hits = m.get("leep_blob_cache_hits_total").copied().unwrap_or(0.0);
                    let miss = m
                        .get("leep_blob_cache_misses_total")
                        .copied()
                        .unwrap_or(0.0);
                    if hits + miss > 0.0 {
                        hit_ratio = Some(hits / (hits + miss));
                    }
                    in_flight = Some(sum_prefix(&m, "leep_requests_in_flight"));
                    blob_store_ratio = m.get("leep_blob_store_size_ratio").copied();
                    auto_repack_runs = m
                        .get("leep_repack_auto_runs_total{outcome=\"ran\"}")
                        .copied();
                    held = held_bytes(&m).map(|b| b / 1048576.0);
                    index = index_bytes(&m).map(|b| b / 1048576.0);
                    bound = bound_bytes(&m).map(|b| b / 1048576.0);
                    counted = counted_bytes(&m).map(|b| b / 1048576.0);
                }
            }
        }
        let mut db_mib = None;
        if let Some(url) = &cfg.pg_url {
            if let Ok(s) = pg_stats(url).await {
                db_mib = Some(s.db_bytes as f64 / 1048576.0);
                let mut tr = cfg.trends.lock().unwrap();
                tr.max_deadlocks = tr.max_deadlocks.max(s.deadlocks);
                if tr.pg_first.is_none() {
                    tr.pg_first = Some(s.clone());
                }
                tr.pg = Some(s);
            }
        }
        if round % 6 == 1 {
            if let Some(d) = cfg.blob_dir.clone() {
                blob_mib = tokio::task::spawn_blocking(move || dir_size(&d))
                    .await
                    .ok()
                    .map(|b| b as f64 / 1048576.0);
            }
        }
        let (reqs, lands) = {
            let s = cfg.sh.stats.0.lock().unwrap();
            (s.status.values().sum::<u64>(), s.land_samples.len() as u64)
        };
        let dt = (t - last_reqs.2).max(0.001);
        let sample = Sample {
            t,
            incarnation,
            server_rss_mib: rss,
            server_held_mib: held,
            server_index_mib: index,
            server_bound_mib: bound,
            server_counted_mib: counted,
            server_cpu_cores: cpu,
            harness_rss_mib: proc_status_kib(me, "VmRSS").unwrap_or(0.0) / 1024.0,
            db_mib,
            blob_mib,
            requests_total: reqs,
            lands_total: lands,
            requests_per_sec: (reqs - last_reqs.0) as f64 / dt,
            lands_per_sec: (lands - last_reqs.1) as f64 / dt,
            cache_hit_ratio: hit_ratio,
            in_flight,
            blob_store_ratio,
            auto_repack_runs,
        };
        last_reqs = (reqs, lands, t);
        cfg.trends.lock().unwrap().samples.push(sample);
        if cfg.sh.stopped() {
            return;
        }
        let end = std::time::Instant::now() + cfg.every;
        while std::time::Instant::now() < end {
            if cfg.sh.stopped() {
                break;
            }
            tokio::time::sleep(Duration::from_millis(200)).await;
        }
    }
}

/// The server's gauges of what it holds of derived segments: their indexes,
/// the merged one on top, and what the compactor keeps between passes.
const INDEX_GAUGES: [&str; 3] = [
    "leep_derived_segment_index_bytes{",
    "leep_derived_segment_merged_bytes{",
    "leep_derived_segment_state_bytes{",
];

/// [`Sample::server_index_mib`] in bytes, from one scrape; `None` from a
/// server that has none of the gauges (segments off, or no pass yet).
pub fn index_bytes(m: &BTreeMap<String, f64>) -> Option<f64> {
    m.keys()
        .any(|k| INDEX_GAUGES.iter().any(|g| k.starts_with(g)))
        .then(|| INDEX_GAUGES.iter().map(|g| sum_prefix(m, g)).sum())
}

/// [`Sample::server_held_mib`] in bytes, from one scrape; `None` without the
/// malloc gauge (another allocator or platform, or an older server).
pub fn held_bytes(m: &BTreeMap<String, f64>) -> Option<f64> {
    let used = m.get("leep_malloc_bytes{state=\"used\"}")?;
    let caches = sum_prefix(m, "leep_derive_cache_bytes{")
        + m.get("leep_blob_cache_bytes").copied().unwrap_or(0.0)
        + m.get("leep_pack_cache_bytes").copied().unwrap_or(0.0);
    Some(used - caches)
}

/// Gauges of parts the server bounds otherwise than by a limit gauge: the
/// batch frame cache (`--batch-frame-cache-bytes`) and the pack indexes,
/// which grow with the packed objects.
const COUNTED_GAUGES: [&str; 2] = ["leep_batch_frame_cache_bytes", "leep_blob_pack_index_bytes"];

/// [`Sample::server_counted_mib`] in bytes, from one scrape; `None` from a
/// server with neither gauge.
pub fn counted_bytes(m: &BTreeMap<String, f64>) -> Option<f64> {
    let got: Vec<f64> = COUNTED_GAUGES
        .iter()
        .filter_map(|g| m.get(*g).copied())
        .collect();
    (!got.is_empty()).then(|| got.iter().sum())
}

/// The derive caches' limits the server reports ([`Sample::server_bound_mib`]);
/// `None` from a server without the cache limit gauges.
pub fn bound_bytes(m: &BTreeMap<String, f64>) -> Option<f64> {
    let limits = sum_prefix(m, "leep_derive_cache_limit_bytes{");
    (limits > 0.0).then_some(limits)
}

/// Server RSS at the end of the run (the last sample of the last
/// incarnation within it) against what its bounded parts may take.
#[derive(Clone, Debug, Default, Serialize)]
pub struct RssCeiling {
    pub evaluated: bool,
    pub why_not: Option<String>,
    pub t: Option<f64>,
    pub rss_mib: Option<f64>,
    /// [`Sample::server_bound_mib`] plus the segment indexes, as far as they
    /// may grow, plus [`Sample::server_counted_mib`] and `fixed_mib`.
    pub bounds_mib: Option<f64>,
    /// The part of `bounds_mib` that is [`Sample::server_counted_mib`].
    pub counted_mib: Option<f64>,
    /// RSS less the bounds: what the allowance must cover.
    pub over_mib: Option<f64>,
}

/// [`RssCeiling`]. The frame cache and pack indexes count for what their
/// gauges say they hold. `fixed_mib` is the bounds the gauges leave out (the blob
/// and pack caches, and the 64 MiB of freed memory the malloc trim waits
/// for, which is a threshold above what the last trim could not give back,
/// not a bound: fragmentation can hold more). The segment indexes count for
/// what they hold, up to what they held at the start and
/// `index_kib_per_land` for each land since: beyond that they are what this
/// is to catch, and must not raise their own bound. Judged only on a sample
/// at most `max_age` seconds before the end.
pub fn rss_ceiling(
    samples: &[Sample],
    run_secs: f64,
    fixed_mib: f64,
    index_kib_per_land: f64,
    max_age: f64,
) -> RssCeiling {
    let mut c = RssCeiling::default();
    let Some(last_inc) = samples.iter().rev().find(|s| s.server_rss_mib.is_some()) else {
        c.why_not = Some("no RSS samples (server pid unknown)".into());
        return c;
    };
    let last_inc = last_inc.incarnation;
    let Some(s) = samples
        .iter()
        .rev()
        .filter(|s| s.incarnation == last_inc && s.t <= run_secs)
        .find(|s| s.server_rss_mib.is_some() && s.server_bound_mib.is_some())
    else {
        c.why_not = Some("no cache limit gauges in the server's metrics".into());
        return c;
    };
    if s.t < run_secs - max_age {
        c.why_not = Some(format!(
            "the last sample with RSS and the cache limit gauges is at {:.0}s, \
             more than {max_age:.0}s before the end ({run_secs:.0}s)",
            s.t
        ));
        return c;
    }
    let index = |s: &Sample| Some((s.server_index_mib?, s.lands_total as f64));
    let index = match (samples.iter().find_map(index), index(s)) {
        (Some((start, from)), Some((now, to))) => {
            now.min(start + index_kib_per_land * (to - from) / 1024.0)
        }
        _ => 0.0,
    };
    let counted = s.server_counted_mib.unwrap_or(0.0);
    let (rss, bounds) = (
        s.server_rss_mib.unwrap(),
        s.server_bound_mib.unwrap() + index + counted + fixed_mib,
    );
    c.t = Some(s.t);
    c.counted_mib = Some(counted);
    c.rss_mib = Some(rss);
    c.bounds_mib = Some(bounds);
    c.over_mib = Some(rss - bounds);
    c.evaluated = true;
    c
}

#[derive(Clone, Debug, Default, Serialize)]
pub struct RssFit {
    pub evaluated: bool,
    pub why_not: Option<String>,
    pub slope_mib_per_hour: Option<f64>,
    pub r: Option<f64>,
    pub samples: usize,
    pub window_secs: f64,
    pub start_mib: Option<f64>,
    pub end_mib: Option<f64>,
}

/// Linear fit of server RSS over the second half of the run, restricted to
/// the last server incarnation (a restart resets memory, which is not a
/// leak). `min_window` is the shortest window worth judging.
pub fn rss_slope(samples: &[Sample], run_secs: f64, min_window: f64) -> RssFit {
    let pts = second_half(samples, run_secs, |s| Some((s.t, s.server_rss_mib?)));
    let Some(pts) = pts else {
        return RssFit {
            why_not: Some("no RSS samples (server pid unknown)".into()),
            ..RssFit::default()
        };
    };
    fit_over_time(pts, min_window)
}

/// Growth of [`Sample::server_held_mib`] per acknowledged land, in KiB, over
/// the second half of the run of the last server incarnation, and of
/// [`Sample::server_index_mib`] beside it. Per land, not per hour: some of
/// what a server holds grows with history (segment and pack indexes, about
/// 40 to 50 bytes a row or object), and a faster run makes more of it
/// without leaking. Samples come every `every` seconds.
pub fn held_per_land(samples: &[Sample], run_secs: f64, min_window: f64, every: f64) -> HeldFit {
    let mut fit = HeldFit::default();
    let pts = second_half(samples, run_secs, |s| {
        let index = s.server_index_mib.unwrap_or(0.0);
        Some((s.t, s.lands_total as f64, s.server_held_mib?, index))
    });
    let Some(pts) = pts else {
        fit.why_not = Some("no malloc gauge in the server's metrics".into());
        return fit;
    };
    fit.samples = pts.len();
    if pts.len() < 3 {
        fit.why_not = Some("fewer than three samples in the window".into());
        return fit;
    }
    let (first, last) = (pts[0], pts[pts.len() - 1]);
    fit.window_secs = last.0 - first.0;
    fit.lands = last.1 - first.1;
    fit.start_mib = Some(first.2);
    fit.end_mib = Some(last.2);
    let xs: Vec<f64> = pts.iter().map(|p| p.1).collect();
    let ys: Vec<f64> = pts.iter().map(|p| p.2 * 1024.0).collect();
    if let Some((slope, r)) = linear_fit(&xs, &ys) {
        fit.kib_per_land = Some(slope);
        fit.r = Some(r);
    }
    let index: Vec<f64> = pts.iter().map(|p| p.3 * 1024.0).collect();
    fit.index_kib_per_land = linear_fit(&xs, &index).map(|(slope, _)| slope);
    fit.index_end_mib = Some(last.3);
    let hours: Vec<f64> = pts.iter().map(|p| p.0 / 3600.0).collect();
    let mibs: Vec<f64> = pts.iter().map(|p| p.2).collect();
    fit.mib_per_hour = linear_fit(&hours, &mibs).map(|(slope, _)| slope);
    let rest: Vec<f64> = pts.iter().map(|p| p.2 - p.3).collect();
    fit.rest_mib_per_hour = linear_fit(&hours, &rest).map(|(slope, _)| slope);
    let from = run_secs / 2.0;
    let held: Vec<(f64, f64)> = pts.iter().map(|p| (p.0, p.2)).collect();
    fit.floor = floor_fit(&held, from, run_secs, every);
    let rest: Vec<(f64, f64)> = pts.iter().map(|p| (p.0, p.2 - p.3)).collect();
    fit.rest_floor = floor_fit(&rest, from, run_secs, every);
    if fit.window_secs < min_window || fit.lands < 100.0 {
        fit.why_not = Some(format!(
            "{:.0} lands over {:.0}s; reported, not judged under 100 lands or {:.0}s",
            fit.lands, fit.window_secs, min_window
        ));
    } else {
        fit.evaluated = true;
    }
    fit
}

#[derive(Clone, Debug, Default, Serialize)]
pub struct HeldFit {
    pub evaluated: bool,
    pub why_not: Option<String>,
    pub kib_per_land: Option<f64>,
    /// The same growth over time. Unlike RSS it leaves out freed memory
    /// malloc keeps, so a steady leak shows here when the land rate hides
    /// it per land; judged on its own window ([`Args::held_slope_min_window_secs`]).
    ///
    /// [`Args::held_slope_min_window_secs`]: crate::config::Args::held_slope_min_window_secs
    pub mib_per_hour: Option<f64>,
    pub r: Option<f64>,
    /// Growth of the segment indexes, a part of the two above.
    pub index_kib_per_land: Option<f64>,
    /// `mib_per_hour` without the segment indexes.
    pub rest_mib_per_hour: Option<f64>,
    /// The growth of what is held at its floor: judged, where
    /// `mib_per_hour` is now information.
    pub floor: FloorFit,
    /// The same without the segment indexes.
    pub rest_floor: FloorFit,
    pub index_end_mib: Option<f64>,
    pub samples: usize,
    pub window_secs: f64,
    pub lands: f64,
    pub start_mib: Option<f64>,
    pub end_mib: Option<f64>,
}

/// Length of the windows whose smallest value is a figure's floor.
pub const FLOOR_WINDOW_SECS: f64 = 600.0;
/// Fewest windows a floor fit is drawn through.
pub const FLOOR_MIN_WINDOWS: usize = 3;

/// Growth of a figure at its floor over the second half: the smallest value
/// in each full [`FLOOR_WINDOW_SECS`] window, and a line fitted through
/// those. A segment pass, a repack or a retention pass lifts the figure
/// for minutes, and some run every minute; a fit over every sample is then
/// decided by where those peaks fall, where the floors are what stays.
#[derive(Clone, Debug, Default, Serialize)]
pub struct FloorFit {
    /// The steepest fit through the floors of the windows from one of them
    /// on to the last, over at least [`FLOOR_MIN_WINDOWS`], in MiB/h: a
    /// leak that starts late shows at its full rate, where a fit over
    /// every window spreads it over windows that had none. What is judged.
    pub mib_per_hour: Option<f64>,
    /// Where that fit starts: its first window's start, in seconds of the
    /// run.
    pub from_secs: Option<f64>,
    /// The fit through every window's floor, as information.
    pub whole_mib_per_hour: Option<f64>,
    /// Full windows of the second half with a sample.
    pub windows: usize,
}

/// [`FloorFit`] of `pts` (seconds, MiB), sampled every `every` seconds,
/// in windows from `from`, the start of the second half. Only full windows
/// count: one that would end after `to`, the run's end, is left out, since
/// its floor would stand for less time than the others'; as for
/// [`HeldFit::over_time`], the last may end up to two sample intervals
/// after it. A window also counts only with at least half the samples it
/// should hold (failed scrapes, a server that came up late in it): a
/// single sample taken in a peak is no floor.
pub fn floor_fit(pts: &[(f64, f64)], from: f64, to: f64, every: f64) -> FloorFit {
    let mut floors = Vec::new();
    let enough = (FLOOR_WINDOW_SECS / every / 2.0).ceil() as usize;
    for k in 0.. {
        let start = from + f64::from(k) * FLOOR_WINDOW_SECS;
        let end = start + FLOOR_WINDOW_SECS;
        if end > to + 2.0 * every {
            break;
        }
        let window: Vec<&(f64, f64)> = pts.iter().filter(|p| p.0 >= start && p.0 < end).collect();
        if window.len() < enough {
            continue;
        }
        if let Some(&&(t, mib)) = window.iter().min_by(|a, b| a.1.total_cmp(&b.1)) {
            floors.push((start, t, mib));
        }
    }
    let slope = |f: &[(f64, f64, f64)]| {
        let hours: Vec<f64> = f.iter().map(|p| p.1 / 3600.0).collect();
        let mibs: Vec<f64> = f.iter().map(|p| p.2).collect();
        linear_fit(&hours, &mibs).map(|(slope, _)| slope)
    };
    let mut fit = FloorFit {
        windows: floors.len(),
        ..Default::default()
    };
    if floors.len() < FLOOR_MIN_WINDOWS {
        return fit;
    }
    fit.whole_mib_per_hour = slope(&floors);
    for i in 0..=floors.len() - FLOOR_MIN_WINDOWS {
        if let Some(m) = slope(&floors[i..]) {
            if fit.mib_per_hour.is_none_or(|best| m > best) {
                fit.mib_per_hour = Some(m);
                fit.from_secs = Some(floors[i].0);
            }
        }
    }
    fit
}

impl HeldFit {
    /// `floor`'s judged growth and where its fit starts, if the second
    /// half covers at least `min_window` seconds (as for
    /// [`HeldFit::over_time`]) and holds [`FLOOR_MIN_WINDOWS`] full windows,
    /// else why it is not judged.
    pub fn at_floor(
        &self,
        floor: &FloorFit,
        min_window: f64,
        every: f64,
    ) -> Result<(f64, f64), String> {
        self.over_time(min_window, every)?;
        match (floor.mib_per_hour, floor.from_secs) {
            (Some(m), Some(from)) => Ok((m, from)),
            _ => Err(format!(
                "{} full {:.0}-minute windows in the second half; judged from {FLOOR_MIN_WINDOWS}",
                floor.windows,
                FLOOR_WINDOW_SECS / 60.0
            )),
        }
    }

    /// The growth per hour if the samples cover at least `min_window`
    /// seconds, else why it is not judged. Samples come every `every`
    /// seconds, so the first and the last may each miss up to that much of
    /// the half they stand for.
    pub fn over_time(&self, min_window: f64, every: f64) -> Result<f64, String> {
        match self.mib_per_hour {
            Some(m) if self.window_secs + 2.0 * every >= min_window => Ok(m),
            Some(_) => Err(format!(
                "second half {:.0}s; judged from {min_window:.0}s",
                self.window_secs
            )),
            None => Err(self.why_not.clone().unwrap_or_else(|| "no samples".into())),
        }
    }
}

/// The points `point` gives for the samples in the second half of the run
/// that belong to the last server incarnation with such a point; `None`
/// when no sample has one.
fn second_half<P>(
    samples: &[Sample],
    run_secs: f64,
    point: impl Fn(&Sample) -> Option<P>,
) -> Option<Vec<P>> {
    let last_inc = samples
        .iter()
        .rev()
        .find(|s| point(s).is_some())?
        .incarnation;
    let from = run_secs / 2.0;
    Some(
        samples
            .iter()
            .filter(|s| s.incarnation == last_inc && s.t >= from && s.t <= run_secs)
            .filter_map(point)
            .collect(),
    )
}

fn fit_over_time(pts: Vec<(f64, f64)>, min_window: f64) -> RssFit {
    let mut fit = RssFit {
        samples: pts.len(),
        ..Default::default()
    };
    if pts.len() < 3 {
        fit.why_not = Some("fewer than three samples in the window".into());
        return fit;
    }
    fit.window_secs = pts.last().unwrap().0 - pts[0].0;
    fit.start_mib = Some(pts[0].1);
    fit.end_mib = Some(pts.last().unwrap().1);
    let xs: Vec<f64> = pts.iter().map(|p| p.0 / 3600.0).collect();
    let ys: Vec<f64> = pts.iter().map(|p| p.1).collect();
    if let Some((slope, r)) = linear_fit(&xs, &ys) {
        fit.slope_mib_per_hour = Some(slope);
        fit.r = Some(r);
    }
    if fit.window_secs < min_window {
        fit.why_not = Some(format!(
            "window of {:.0}s is shorter than {:.0}s; reported, not judged",
            fit.window_secs, min_window
        ));
    } else {
        fit.evaluated = true;
    }
    fit
}

#[derive(Clone, Debug, Default, Serialize)]
pub struct ServerSide {
    pub incarnations: usize,
    pub requests_by_class: BTreeMap<String, f64>,
    pub land_by_outcome: BTreeMap<String, f64>,
    pub land_cas_losses: f64,
    pub land_attempts_mean: Option<f64>,
    pub land_duration_mean_ms: Option<f64>,
    pub land_duration_p99_ms: Option<f64>,
    pub land_lock_wait_mean_ms: Option<f64>,
    pub derive: BTreeMap<String, DeriveStat>,
    pub search_total: f64,
    pub search_mean_ms: Option<f64>,
    pub cache_hits: f64,
    pub cache_misses: f64,
    pub cache_hit_ratio: Option<f64>,
    pub limited: BTreeMap<String, f64>,
}

#[derive(Clone, Debug, Default, Serialize)]
pub struct DeriveStat {
    pub count: f64,
    pub mean_ms: Option<f64>,
}

fn label(series: &str, name: &str) -> Option<String> {
    let start = series.find(&format!("{name}=\""))? + name.len() + 2;
    let rest = &series[start..];
    Some(rest[..rest.find('"')?].to_string())
}

/// Upper bound of the bucket holding the q-quantile of merged histograms.
fn bucket_quantile(scrapes: &[BTreeMap<String, f64>], metric: &str, q: f64) -> Option<f64> {
    let mut buckets: BTreeMap<u64, f64> = BTreeMap::new();
    let mut inf = 0.0;
    for m in scrapes {
        for (k, v) in m {
            if !k.starts_with(&format!("{metric}_bucket")) {
                continue;
            }
            match label(k, "le")?.as_str() {
                "+Inf" => inf += v,
                le => {
                    *buckets
                        .entry((le.parse::<f64>().ok()? * 1e6) as u64)
                        .or_default() += v
                }
            }
        }
    }
    if inf == 0.0 {
        return None;
    }
    let want = inf * q;
    buckets
        .iter()
        .find(|(_, c)| **c >= want)
        .map(|(le, _)| *le as f64 / 1e6)
}

pub fn server_side(scrapes: &[BTreeMap<String, f64>]) -> ServerSide {
    let mut s = ServerSide {
        incarnations: scrapes.len(),
        ..Default::default()
    };
    let total = |prefix: &str| scrapes.iter().map(|m| sum_prefix(m, prefix)).sum::<f64>();
    let exact = |name: &str| {
        scrapes
            .iter()
            .map(|m| m.get(name).copied().unwrap_or(0.0))
            .sum::<f64>()
    };
    for m in scrapes {
        for (k, v) in m {
            if k.starts_with("leep_http_requests_total") {
                if let Some(st) = label(k, "status") {
                    *s.requests_by_class
                        .entry(format!("{}xx", &st[..1.min(st.len())]))
                        .or_default() += v;
                }
            } else if k.starts_with("leep_land_total") {
                if let Some(o) = label(k, "outcome") {
                    *s.land_by_outcome.entry(o).or_default() += v;
                }
            } else if k.starts_with("leep_derive_total") {
                if let Some(kind) = label(k, "kind") {
                    s.derive.entry(kind).or_default().count += v;
                }
            } else if k.starts_with("leep_requests_limited_total") {
                if let Some(r) = label(k, "reason") {
                    *s.limited.entry(r).or_default() += v;
                }
            }
        }
    }
    s.land_cas_losses = exact("leep_land_cas_losses_total");
    let mean = |sum: &str, count: &str, scale: f64| {
        let c = exact(count);
        (c > 0.0).then(|| exact(sum) / c * scale)
    };
    s.land_attempts_mean = mean("leep_land_attempts_sum", "leep_land_attempts_count", 1.0);
    s.land_duration_mean_ms = mean(
        "leep_land_duration_seconds_sum",
        "leep_land_duration_seconds_count",
        1000.0,
    );
    s.land_lock_wait_mean_ms = mean(
        "leep_land_lock_wait_seconds_sum",
        "leep_land_lock_wait_seconds_count",
        1000.0,
    );
    s.land_duration_p99_ms =
        bucket_quantile(scrapes, "leep_land_duration_seconds", 0.99).map(|x| x * 1000.0);
    for (kind, d) in s.derive.iter_mut() {
        let sum: f64 = scrapes
            .iter()
            .map(|m| {
                m.iter()
                    .filter(|(k, _)| {
                        k.starts_with("leep_derive_duration_seconds_sum")
                            && label(k, "kind").as_deref() == Some(kind.as_str())
                    })
                    .map(|(_, v)| *v)
                    .sum::<f64>()
            })
            .sum();
        if d.count > 0.0 {
            d.mean_ms = Some(sum / d.count * 1000.0);
        }
    }
    s.search_total = total("leep_search_total");
    s.search_mean_ms = mean(
        "leep_search_duration_seconds_sum",
        "leep_search_duration_seconds_count",
        1000.0,
    );
    s.cache_hits = exact("leep_blob_cache_hits_total");
    s.cache_misses = exact("leep_blob_cache_misses_total");
    if s.cache_hits + s.cache_misses > 0.0 {
        s.cache_hit_ratio = Some(s.cache_hits / (s.cache_hits + s.cache_misses));
    }
    s
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn prometheus_text_and_quantiles() {
        let m = parse_prometheus(
            "# TYPE x counter\nleep_land_total{outcome=\"landed\"} 7\n\
             leep_land_duration_seconds_bucket{le=\"0.1\"} 90\n\
             leep_land_duration_seconds_bucket{le=\"1\"} 99\n\
             leep_land_duration_seconds_bucket{le=\"+Inf\"} 100\n\
             leep_land_duration_seconds_sum 12\nleep_land_duration_seconds_count 100\n",
        );
        let s = server_side(std::slice::from_ref(&m));
        assert_eq!(s.land_by_outcome["landed"], 7.0);
        assert_eq!(s.land_duration_p99_ms, Some(1000.0));
        assert!((s.land_duration_mean_ms.unwrap() - 120.0).abs() < 1e-9);
        let both = server_side(&[m.clone(), m]);
        assert_eq!(both.land_by_outcome["landed"], 14.0);
    }

    #[test]
    fn rss_slope_uses_the_second_half_of_the_last_incarnation() {
        let samples: Vec<Sample> = (0..100)
            .map(|i| Sample {
                t: f64::from(i) * 10.0,
                incarnation: if i < 30 { 1 } else { 2 },
                server_rss_mib: Some(if i < 50 {
                    500.0
                } else {
                    100.0 + f64::from(i - 50) * 0.5
                }),
                ..Default::default()
            })
            .collect();
        let f = rss_slope(&samples, 1000.0, 100.0);
        assert!(f.evaluated);
        let slope = f.slope_mib_per_hour.unwrap();
        // 0.5 MiB per 10 s is 180 MiB per hour.
        assert!((slope - 180.0).abs() < 1.0, "{slope}");
        assert!(!rss_slope(&samples, 1000.0, 9000.0).evaluated);
    }

    /// Held memory rising 100 MiB an hour at 3 lands a second: both fits.
    #[test]
    fn held_growth_is_fitted_per_land_and_per_hour() {
        let samples: Vec<Sample> = (0..=360)
            .map(|i| {
                let t = i as f64 * 10.0;
                Sample {
                    t,
                    incarnation: 1,
                    lands_total: (t * 3.0) as u64,
                    server_held_mib: Some(200.0 + 100.0 * t / 3600.0),
                    server_index_mib: Some(10.0 * t / 3600.0),
                    ..Default::default()
                }
            })
            .collect();
        let h = held_per_land(&samples, 3600.0, 300.0, 10.0);
        assert!(h.evaluated, "{h:?}");
        assert!((h.mib_per_hour.unwrap() - 100.0).abs() < 0.5, "{h:?}");
        // 100 MiB over 10,800 lands.
        let want = 100.0 * 1024.0 / 10_800.0;
        assert!((h.kib_per_land.unwrap() - want).abs() < 0.1, "{h:?}");
        // A tenth of it is the segment indexes.
        let index = h.index_kib_per_land.unwrap();
        assert!((index - want / 10.0).abs() < 0.01, "{h:?}");
        assert!((h.rest_mib_per_hour.unwrap() - 90.0).abs() < 0.5, "{h:?}");
    }

    /// Indexes that grew by 400 MiB in the first half of an hour and then
    /// stayed pass the limits on growth, which read the second half, but not
    /// the ceiling; the same run with the growth they are allowed passes.
    #[test]
    fn segment_indexes_do_not_raise_their_own_bound() {
        let run = |grows_to: f64| {
            let samples: Vec<Sample> = (0..=360)
                .map(|i| {
                    let t = i as f64 * 10.0;
                    let index = 8.0 + grows_to * (t / 1800.0).min(1.0);
                    Sample {
                        t,
                        incarnation: 1,
                        lands_total: (t * 4.0) as u64,
                        server_index_mib: Some(index),
                        server_held_mib: Some(100.0 + index),
                        server_bound_mib: Some(100.0),
                        server_rss_mib: Some(400.0 + index),
                        ..Default::default()
                    }
                })
                .collect();
            let held = held_per_land(&samples, 3600.0, 300.0, 10.0);
            assert!(held.index_kib_per_land.unwrap() < 0.1, "{held:?}");
            assert!(held.rest_mib_per_hour.unwrap().abs() < 0.1, "{held:?}");
            rss_ceiling(&samples, 3600.0, 200.0, 3.0, 30.0).over_mib
        };
        // 14,400 lands at 3 KiB: 42 MiB.
        assert_eq!(run(400.0), Some(400.0 + 408.0 - 300.0 - 8.0 - 42.1875));
        assert_eq!(run(20.0), Some(100.0));
    }

    /// The samples of a run of an hour, between which some seconds of its
    /// second half fall, are enough for a limit judged from half an hour.
    #[test]
    fn an_hour_is_judged_over_time_and_less_is_not() {
        let judged = |run_secs: f64, restart: f64| {
            let samples: Vec<Sample> = (0..)
                .map(|i| 4.0 + i as f64 * 10.3)
                .take_while(|t| *t <= run_secs)
                .map(|t| Sample {
                    t,
                    incarnation: 1 + (t >= restart) as u32,
                    lands_total: (t * 3.0) as u64,
                    server_held_mib: Some(200.0 + 100.0 * t / 3600.0),
                    ..Default::default()
                })
                .collect();
            let held = held_per_land(&samples, run_secs, 300.0, 10.0);
            assert!(held.window_secs < run_secs / 2.0, "{held:?}");
            held.over_time(1800.0, 10.0)
        };
        assert!((judged(3600.0, 0.0).unwrap() - 100.0).abs() < 0.5);
        assert!(judged(3540.0, 0.0).is_err());
        // Only what the last server process held is fitted.
        assert!(judged(3600.0, 1900.0).is_err());
        assert!(HeldFit::default().over_time(1800.0, 10.0).is_err());
    }

    /// Samples every 10 s of a figure on a floor of 100 MiB, with peaks like
    /// a soak's: every minute a segment pass lifts it for 10 to 40 s by up
    /// to 150 MiB, in most minutes a repack for 20 to 60 s by up to
    /// 270 MiB, and every 20 minutes a long pass for 4 to 15 minutes by 10
    /// to 50 MiB, which lifts whole windows' floors; and a leak of `leak`
    /// MiB/h from `leak_from` seconds on. The peaks come from a fixed seed,
    /// so each call gives the same samples.
    fn with_peaks(run_secs: f64, leak: f64, leak_from: f64) -> Vec<(f64, f64)> {
        let mut state = 0x2545_f491_4f6c_dd1d_u64;
        let mut next = move |n: u64| {
            state ^= state << 13;
            state ^= state >> 7;
            state ^= state << 17;
            state % n
        };
        let n = (run_secs / 10.0) as usize;
        let mut lift = vec![0.0_f64; n + 1];
        for start in (0..=n).step_by(120) {
            let at = start + next(60) as usize;
            let (len, high) = (24 + next(67) as usize, 10.0 + next(41) as f64);
            for l in lift.iter_mut().skip(at).take(len) {
                *l = l.max(high);
            }
        }
        for minute in 0..=n / 6 {
            let repack = next(10) < 7;
            for (len, high) in [(4, 130), (5, 250)]
                .into_iter()
                .take(1 + usize::from(repack))
            {
                let at = minute * 6 + next(5) as usize;
                let (len, high) = (1 + next(len) as usize, 20.0 + next(high) as f64);
                for l in lift.iter_mut().skip(at).take(len) {
                    *l = l.max(high);
                }
            }
        }
        lift.iter()
            .enumerate()
            .map(|(i, l)| {
                let t = i as f64 * 10.0;
                (t, 100.0 + l + leak * (t - leak_from).max(0.0) / 3600.0)
            })
            .collect()
    }

    fn judged_at_floor(run_secs: f64, leak: f64, leak_from: f64) -> f64 {
        let pts = with_peaks(run_secs, leak, leak_from);
        let f = floor_fit(&pts, run_secs / 2.0, run_secs, 10.0);
        f.mib_per_hour.unwrap()
    }

    /// Peaks alone read about nothing at the floor, where a fit over every
    /// sample reads whatever their timing gives; a leak above the limit
    /// fails whether it starts with the run or at two thirds of it, and one
    /// of half the limit passes.
    #[test]
    fn the_floor_judges_what_stays_and_a_late_leak() {
        let limit = 120.0;
        for run in [3600.0, 7200.0, 10_800.0] {
            let only = judged_at_floor(run, 0.0, 0.0);
            assert!(only < limit / 2.0, "{run}: peaks only {only}");
            let from_start = judged_at_floor(run, 150.0, 0.0);
            assert!(from_start > limit, "{run}: {from_start}");
            let half = judged_at_floor(run, limit / 2.0, 0.0);
            assert!(half < limit && half > 50.0, "{run}: {half}");
        }
        // From two thirds on: at least the three windows the fit needs lie
        // after the leak starts in a run of two hours or more.
        for run in [7200.0, 10_800.0] {
            let late = judged_at_floor(run, 150.0, run * 2.0 / 3.0);
            assert!(late > limit, "{run}: late leak {late}");
            let pts = with_peaks(run, 150.0, run * 2.0 / 3.0);
            let f = floor_fit(&pts, run / 2.0, run, 10.0);
            assert!(f.whole_mib_per_hour.unwrap() < late, "{f:?}");
            assert!(
                f.from_secs.unwrap() >= run / 2.0 + FLOOR_WINDOW_SECS,
                "{f:?}"
            );
        }
    }

    /// Only full windows count, a last one two sample intervals short
    /// included, and a fit needs three of them.
    #[test]
    fn a_floor_needs_three_full_windows() {
        let pts = with_peaks(3600.0, 0.0, 0.0);
        let f = floor_fit(&pts, 1800.0, 3600.0, 10.0);
        assert_eq!(f.windows, 3);
        assert_eq!(f.from_secs, Some(1800.0));
        assert_eq!(f.mib_per_hour, f.whole_mib_per_hour);
        assert_eq!(floor_fit(&pts, 1800.0, 3580.0, 10.0).windows, 3);
        // A last window cut shorter than that is left out, and two are
        // not enough.
        let f = floor_fit(&pts, 1800.0, 3579.0, 10.0);
        assert_eq!((f.windows, f.mib_per_hour), (2, None));
        let f = floor_fit(&pts[..200], 1000.0, 2000.0, 10.0);
        assert_eq!((f.windows, f.mib_per_hour), (1, None));
    }

    /// A window left with few samples (failed scrapes, a server that came
    /// up late in it) counts only with half of them or more: one sample
    /// caught in a peak is not its floor.
    #[test]
    fn a_window_with_few_samples_is_no_floor() {
        let flat: Vec<(f64, f64)> = (0..=720).map(|i| (f64::from(i) * 10.0, 100.0)).collect();
        let thin = |keep: usize| {
            let mut n = 0;
            let pts: Vec<(f64, f64)> = flat
                .iter()
                .filter(|p| {
                    let inside = (6600.0..7200.0).contains(&p.0);
                    n += usize::from(inside);
                    !inside || n <= keep
                })
                .map(|&(t, mib)| {
                    (
                        t,
                        if (6600.0..7200.0).contains(&t) {
                            160.0
                        } else {
                            mib
                        },
                    )
                })
                .collect();
            floor_fit(&pts, 3600.0, 7200.0, 10.0)
        };
        // The last window holds one sample, in a peak 60 MiB above the
        // floor: left out.
        let f = thin(1);
        assert_eq!(f.windows, 5);
        assert!(f.mib_per_hour.unwrap().abs() < 1e-9, "{f:?}");
        // Half the window's samples: it counts, peak and all.
        let f = thin(30);
        assert_eq!(f.windows, 6);
        assert!(f.mib_per_hour.unwrap() > 100.0, "{f:?}");
    }

    /// The run lengths the docs and CI use: an hour is judged at its floor,
    /// the weekly CI run of 30 minutes is not, and says why.
    #[test]
    fn an_hour_is_judged_at_its_floor_and_half_an_hour_is_not() {
        let held = |run_secs: f64| {
            let samples: Vec<Sample> = with_peaks(run_secs, 0.0, 0.0)
                .into_iter()
                .map(|(t, mib)| Sample {
                    t,
                    incarnation: 1,
                    lands_total: (t * 3.0) as u64,
                    server_held_mib: Some(mib),
                    server_index_mib: Some(10.0 * t / 3600.0),
                    ..Default::default()
                })
                .collect();
            held_per_land(&samples, run_secs, 300.0, 10.0)
        };
        let h = held(3600.0);
        let (m, from) = h.at_floor(&h.floor, 1800.0, 10.0).unwrap();
        assert!(m < 60.0 && from == 1800.0, "{h:?}");
        // Of that, the segment indexes grow 10 MiB/h.
        let (rest, _) = h.at_floor(&h.rest_floor, 1800.0, 10.0).unwrap();
        assert!(rest < m, "{h:?}");
        // A run a few seconds short of an hour still is, as it was before.
        let h = held(3580.0);
        assert!(h.at_floor(&h.floor, 1800.0, 10.0).is_ok(), "{h:?}");
        let h = held(1800.0);
        let why = h.at_floor(&h.floor, 1800.0, 10.0).unwrap_err();
        assert!(why.contains("judged from 1800"), "{why}");
        // A second half long enough, but with two full windows only.
        let h = held(3600.0);
        let short = FloorFit {
            windows: 2,
            ..Default::default()
        };
        let why = h.at_floor(&short, 1800.0, 10.0).unwrap_err();
        assert!(why.contains("2 full 10-minute windows"), "{why}");
    }

    /// The frame cache and the pack indexes count in the bounds for what
    /// their gauges say they hold; nothing else moves.
    #[test]
    fn the_frame_cache_and_pack_indexes_count_in_the_bounds() {
        let m = BTreeMap::from([
            ("leep_batch_frame_cache_bytes".to_string(), 30.0),
            ("leep_blob_pack_index_bytes".to_string(), 12.0),
            ("leep_malloc_bytes{state=\"used\"}".to_string(), 100.0),
        ]);
        assert_eq!(counted_bytes(&m), Some(42.0));
        assert_eq!(held_bytes(&m), Some(100.0), "held is unchanged");
        let only = BTreeMap::from([("leep_blob_pack_index_bytes".to_string(), 12.0)]);
        assert_eq!(counted_bytes(&only), Some(12.0));
        assert_eq!(counted_bytes(&BTreeMap::new()), None);
        let at = |counted| {
            let s = Sample {
                t: 10.0,
                incarnation: 1,
                server_rss_mib: Some(500.0),
                server_bound_mib: Some(100.0),
                server_counted_mib: counted,
                ..Default::default()
            };
            rss_ceiling(&[s], 10.0, 50.0, 3.0, 20.0)
        };
        let c = at(Some(42.0));
        assert_eq!(
            (c.bounds_mib, c.counted_mib, c.over_mib),
            (Some(192.0), Some(42.0), Some(308.0))
        );
        let c = at(None);
        assert_eq!(
            (c.bounds_mib, c.counted_mib, c.over_mib),
            (Some(150.0), Some(0.0), Some(350.0))
        );
    }

    #[test]
    fn the_ceiling_reads_the_last_sample_of_the_last_incarnation_in_the_run() {
        let sample = |t: f64, incarnation, rss: f64, bound| Sample {
            t,
            incarnation,
            server_rss_mib: Some(rss),
            server_bound_mib: bound,
            ..Default::default()
        };
        let samples = vec![
            sample(10.0, 1, 900.0, Some(100.0)),
            sample(20.0, 2, 300.0, Some(100.0)),
            sample(30.0, 2, 350.0, None),
            sample(40.0, 2, 999.0, Some(100.0)),
        ];
        let c = rss_ceiling(&samples, 35.0, 50.0, 3.0, 20.0);
        assert!(c.evaluated);
        assert_eq!(
            (c.t, c.rss_mib, c.bounds_mib),
            (Some(20.0), Some(300.0), Some(150.0))
        );
        assert_eq!(c.over_mib, Some(150.0));
        let m = BTreeMap::from([
            (
                "leep_derive_cache_limit_bytes{cache=\"a\"}".to_string(),
                3.0,
            ),
            (
                "leep_derive_cache_limit_bytes{cache=\"b\"}".to_string(),
                4.0,
            ),
            (
                "leep_derived_segment_index_bytes{family=\"c\"}".to_string(),
                5.0,
            ),
        ]);
        assert_eq!(index_bytes(&m), Some(5.0));
        let mut m = m;
        for (gauge, bytes) in [
            ("leep_derived_segment_merged_bytes{family=\"c\"}", 6.0),
            ("leep_derived_segment_state_bytes{family=\"c\"}", 7.0),
            ("leep_derive_cache_bytes{cache=\"a\"}", 2.0),
            ("leep_malloc_bytes{state=\"used\"}", 100.0),
        ] {
            m.insert(gauge.to_string(), bytes);
        }
        assert_eq!(index_bytes(&m), Some(18.0));
        assert_eq!(bound_bytes(&m), Some(7.0));
        assert_eq!(held_bytes(&m), Some(98.0));
        assert_eq!(index_bytes(&BTreeMap::new()), None);
        assert_eq!(bound_bytes(&BTreeMap::new()), None);
        let old = vec![sample(10.0, 1, 900.0, None)];
        assert!(!rss_ceiling(&old, 35.0, 50.0, 3.0, 20.0).evaluated);
        // The last sample with both is too long before the end: not judged.
        let c = rss_ceiling(&samples, 35.0, 50.0, 3.0, 10.0);
        assert!(!c.evaluated);
        assert!(c.why_not.unwrap().contains("at 20s"));
    }
}
