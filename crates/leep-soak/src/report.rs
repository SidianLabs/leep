//! The JSON report, the human summary and the pass/fail decision.

use std::collections::BTreeMap;
use std::path::Path;
use std::sync::{Arc, Mutex};

use anyhow::Result;
use serde_json::{json, Value};

use crate::config::Args;
use crate::metrics::{held_per_land, rss_ceiling, rss_slope, server_side, Trends};
use crate::ops::{DeriveRun, GcRun};
use crate::repo::Layout;
use crate::shared::{Shared, Violation};
use crate::util::{percentile, round2};

/// How long the soak's server keeps rows after the segment that holds them
/// is live (`--debug-derived-segments-retire-after`), where its small
/// limits would retire at once. The gc runs in a process of its own and
/// decides a miss against a manifest up to a minute old
/// (`derived_segments::view::REFRESH`), so rows it may still read must
/// outlive that; at once, it reported live data missing. Twice the
/// refresh, for margin; the refresh's doc names this constant.
pub const RETIRE_AFTER_SECS: u64 = 2 * MANIFEST_REFRESH_SECS;

/// `leep_derive::derived_segments::view::REFRESH`, which leep-soak, a
/// client of the server only, cannot import.
pub const MANIFEST_REFRESH_SECS: u64 = 60;

/// Shortest run asked for retired rows: the delay, plus two minutes for
/// the first passes to seal and for one to retire after it.
pub const RETIRE_JUDGED_FROM_SECS: u64 = RETIRE_AFTER_SECS + 120;

/// How long the longest server incarnation of a run of `run_secs` lived,
/// between the restarts in `restarts`: a row retires only once one process
/// has seen its segment live for [`RETIRE_AFTER_SECS`], and each restart
/// starts that clock again. A restart that never came back ends the run's
/// last incarnation.
pub fn longest_incarnation(run_secs: f64, restarts: &[crate::shared::ChaosEvent]) -> f64 {
    let mut starts: Vec<(f64, Option<f64>)> = restarts.iter().map(|e| (e.start, e.end)).collect();
    starts.sort_by(|a, b| a.0.total_cmp(&b.0));
    let (mut longest, mut from) = (0.0f64, Some(0.0));
    for (start, end) in starts {
        if let Some(f) = from {
            longest = longest.max(start - f);
        }
        from = end;
    }
    if let Some(f) = from {
        longest = longest.max(run_secs - f);
    }
    longest
}

/// Why retirement is not asked of a run (no incarnation lived
/// [`RETIRE_JUDGED_FROM_SECS`]), or `None` when it is.
pub fn retirement_not_judged(
    run_secs: f64,
    restarts: &[crate::shared::ChaosEvent],
) -> Option<String> {
    let longest = longest_incarnation(run_secs, restarts);
    if longest >= RETIRE_JUDGED_FROM_SECS as f64 {
        return None;
    }
    Some(if restarts.is_empty() {
        format!("the run is shorter than {RETIRE_JUDGED_FROM_SECS} s")
    } else {
        format!(
            "no server incarnation lived {RETIRE_JUDGED_FROM_SECS} s (the longest {:.0} s between \
             {} restarts); a row retires only after one process saw its segment live for \
             {RETIRE_AFTER_SECS} s",
            longest,
            restarts.len()
        )
    })
}

/// How long the last server incarnation may go without a finished
/// derived segment pass (the `leep_derived_segments_live` gauge is set
/// only by one) before the run fails: a process stopped mid-pass leaves its
/// lease to lapse after `GC_LEASE_TTL` (60 s), and until then every pass of
/// the next one ends busy; then up to one interval (5 s) to the next try,
/// the first pass's own 5 s, and 20 s for that pass, which after a restart
/// may have a backfill to do.
pub const LIVE_GAUGE_ALLOWANCE_SECS: u64 = 60 + 5 + 5 + 20;

/// The run's last server incarnation: its number (`ops::Server`'s count
/// of starts, the run's first being 1 and each restart in `restarts` one
/// more) and how long it has lived at `run_secs`. A restart that never
/// came back has lived 0 s.
pub fn last_incarnation(run_secs: f64, restarts: &[crate::shared::ChaosEvent]) -> (u32, f64) {
    let n = 1 + restarts.len() as u32;
    match restarts.iter().max_by(|a, b| a.start.total_cmp(&b.start)) {
        None => (n, run_secs),
        Some(e) => (n, e.end.map_or(0.0, |end| run_secs - end)),
    }
}

/// Where the report takes live segments from: the newest scrape (one per
/// server incarnation, `incarnations` naming each) that has the gauge,
/// since only a pass that ended ok sets it.
pub struct LiveSource<'a> {
    pub scrape: Option<&'a BTreeMap<String, f64>>,
    /// Set when that scrape is not the last incarnation's.
    pub note: Option<String>,
    /// The last incarnation lived [`LIVE_GAUGE_ALLOWANCE_SECS`] without
    /// one finished pass: a fault, not the restart's timing.
    pub overdue: bool,
}

pub fn live_source<'a>(
    scrapes: &'a [BTreeMap<String, f64>],
    incarnations: &[u32],
    (last, last_age): (u32, f64),
) -> LiveSource<'a> {
    let has = |m: &BTreeMap<String, f64>| {
        m.keys()
            .any(|k| k.starts_with("leep_derived_segments_live"))
    };
    let Some(i) = scrapes.iter().rposition(has) else {
        return LiveSource {
            scrape: None,
            note: None,
            overdue: false,
        };
    };
    if incarnations.get(i) == Some(&last) {
        return LiveSource {
            scrape: Some(&scrapes[i]),
            note: None,
            overdue: false,
        };
    }
    // The last incarnation's own scrape, if it answered one.
    let own = incarnations
        .iter()
        .rposition(|n| *n == last)
        .map(|j| &scrapes[j]);
    let what = match own {
        Some(m) => {
            let passes = |outcome: &str| {
                crate::metrics::sum_prefix(
                    m,
                    &format!("leep_derived_segment_passes_total{{outcome=\"{outcome}\"}}"),
                )
            };
            format!(
                "has no finished pass ({} busy, {} failed)",
                passes("busy"),
                passes("error")
            )
        }
        None => "answered no scrape".to_string(),
    };
    let from = incarnations
        .get(i)
        .map_or_else(|| "an earlier one".to_string(), |n| n.to_string());
    let overdue = last_age >= LIVE_GAUGE_ALLOWANCE_SECS as f64;
    let mut note = format!(
        "live segments from server incarnation {from} of {last}: the last, {last_age:.0} s \
         old, {what}"
    );
    if overdue {
        note.push_str(&format!(
            "; that is over the {LIVE_GAUGE_ALLOWANCE_SECS} s allowed for a lapsed lease and \
             one pass"
        ));
    }
    LiveSource {
        scrape: Some(&scrapes[i]),
        note: Some(note),
        overdue,
    }
}

pub struct Inputs<'a> {
    pub args: &'a Args,
    pub sh: &'a Arc<Shared>,
    pub out: &'a Path,
    pub trends: &'a Arc<Mutex<Trends>>,
    pub gc_runs: &'a Arc<Mutex<Vec<GcRun>>>,
    pub derive_runs: &'a Arc<Mutex<Vec<DeriveRun>>>,
    pub checker_counts: &'a BTreeMap<&'static str, u64>,
    pub nodes_known: usize,
    pub layout: Layout,
    pub base_url: &'a str,
    pub backend: &'a str,
    /// `pending` when written before the final steps (verify and the restore
    /// drill), so a job killed during them still leaves its report; `done`
    /// after them.
    pub final_steps: &'a str,
}

fn ms(us: u32) -> f64 {
    round2(f64::from(us) / 1000.0)
}

fn dist(mut v: Vec<u32>) -> Value {
    v.sort_unstable();
    let n = v.len();
    if n == 0 {
        return json!({ "count": 0 });
    }
    let mean = v.iter().map(|x| f64::from(*x)).sum::<f64>() / n as f64 / 1000.0;
    json!({
        "count": n,
        "mean_ms": round2(mean),
        "p50_ms": ms(percentile(&v, 50.0).unwrap()),
        "p95_ms": ms(percentile(&v, 95.0).unwrap()),
        "p99_ms": ms(percentile(&v, 99.0).unwrap()),
        "max_ms": ms(*v.last().unwrap()),
    })
}

fn p99_ms(v: &mut [u32]) -> Option<f64> {
    v.sort_unstable();
    percentile(v, 99.0).map(ms)
}

/// One row of the land gate.
#[derive(Debug, PartialEq)]
struct LandGate {
    name: &'static str,
    /// The p99 of what it judges, `None` if there was nothing to judge.
    p99: Option<f64>,
    /// Left out because they overlapped a restart.
    over_restart: usize,
    /// Whether the run had agents that land this way.
    expected: bool,
}

/// The land p99s the gate judges: every land request the client waited
/// for, whatever the answer (a slow 409 or 503 is a slow land too), and
/// `leep land` runs apart, the lands of a CLI soak, each timed from its own
/// start, the command's own resends included. A request or run that
/// overlapped a restart is not judged: it waited the restart out.
fn land_gates(
    st: &crate::shared::StatsInner,
    restarts: &[crate::shared::ChaosEvent],
    args: &crate::config::Args,
) -> [LandGate; 2] {
    let gate = |name, route: &str, expected| {
        let spans = st.land_spans.get(route).map_or(&[][..], Vec::as_slice);
        let (over, judged): (Vec<_>, Vec<_>) = spans
            .iter()
            .partition(|(from, to, _)| restarts.iter().any(|e| e.overlaps(*from, *to)));
        let mut us: Vec<u32> = judged.iter().map(|(_, _, us)| *us).collect();
        LandGate {
            name,
            p99: p99_ms(&mut us),
            over_restart: over.len(),
            expected,
        }
    };
    [
        gate("land p99 (client, ms)", "land", args.agents > 0),
        gate("leep land p99 (ms)", "cli.land", args.cli_agents > 0),
    ]
}

/// A land gate's threshold row, and whether it passed: `None` for a row the
/// run had no agents for. Where lands were expected and none can be judged,
/// the row says so, as the other gates not judged do.
fn land_gate_row(g: &LandGate, limit_ms: f64) -> Option<(Value, Option<bool>)> {
    let note =
        (g.over_restart > 0).then(|| format!("{} over a restart not judged", g.over_restart));
    let Some(p) = g.p99 else {
        let why = note.unwrap_or_else(|| "none ran".into());
        return g.expected.then(|| {
            (
                json!({ "name": g.name, "limit": limit_ms, "value": null, "pass": null, "note": why }),
                None,
            )
        });
    };
    let pass = p <= limit_ms;
    Some((
        json!({ "name": g.name, "limit": limit_ms, "value": p, "pass": pass, "note": note }),
        Some(pass),
    ))
}

/// Record what the whole run is judged on. `run_secs` is when the swarm
/// stopped, which is what was measured: the report is written after the final
/// verify, which can end an hour later.
fn push_violation(sh: &Shared, run_secs: f64, kind: &str, detail: String) {
    eprintln!("VIOLATION [{kind}]: {detail}");
    sh.violations.lock().unwrap().push(Violation {
        at_secs: run_secs,
        kind: kind.to_string(),
        detail,
        judged: true,
    });
}

pub fn write(i: Inputs) -> Result<bool> {
    let sh = i.sh;
    // Written before the final steps and again after: judge afresh.
    sh.violations.lock().unwrap().retain(|v| !v.judged);
    let args = i.args;
    let run_secs = sh.stats.get("run_secs_x1000") as f64 / 1000.0;
    let run_secs = if run_secs > 0.0 {
        run_secs
    } else {
        sh.now_secs().max(1.0)
    };
    let st = sh.stats.0.lock().unwrap();
    let tr = i.trends.lock().unwrap();
    let gc_runs = i.gc_runs.lock().unwrap().clone();
    let derive_runs = i.derive_runs.lock().unwrap().clone();

    // ---- latency ----
    let mut land_us: Vec<u32> = st.land_samples.iter().map(|(_, us)| *us).collect();
    let land = dist(land_us.clone());
    let land_p99 = p99_ms(&mut land_us);
    let land_gates = land_gates(&st, &sh.chaos.lock().unwrap(), args);
    let mut windows: BTreeMap<u32, Vec<u32>> = BTreeMap::new();
    for (t, us) in &st.land_samples {
        windows.entry(t / 60).or_default().push(*us);
    }
    let per_minute: Vec<Value> = windows
        .into_iter()
        .map(|(m, mut v)| {
            v.sort_unstable();
            json!({
                "minute": m,
                "lands": v.len(),
                "p50_ms": ms(percentile(&v, 50.0).unwrap()),
                "p99_ms": ms(percentile(&v, 99.0).unwrap()),
            })
        })
        .collect();
    let routes: BTreeMap<String, Value> = st
        .routes
        .iter()
        .map(|(k, r)| ((*k).to_string(), dist(r.micros.clone())))
        .collect();
    let land_requests = st.land_samples.len() as f64;
    let counters: BTreeMap<String, u64> = st
        .counters
        .iter()
        .map(|(k, v)| ((*k).to_string(), *v))
        .collect();
    let status: BTreeMap<String, u64> =
        st.status.iter().map(|(k, v)| (k.to_string(), *v)).collect();
    let requests: u64 = st.status.values().sum();
    let c = |name: &str| counters.get(name).copied().unwrap_or(0);
    let http_404 = st.status.get(&404).copied().unwrap_or(0);
    let e2e = dist(st.land_e2e.clone());
    drop(st);

    // ---- trends ----
    let fit = rss_slope(&tr.samples, run_secs, args.rss_min_window_secs as f64);
    let held = held_per_land(
        &tr.samples,
        run_secs,
        args.rss_min_window_secs as f64,
        args.sample_interval.as_secs_f64(),
    );
    let at_floor = |f| {
        held.at_floor(
            f,
            args.held_slope_min_window_secs as f64,
            args.sample_interval.as_secs_f64(),
        )
    };
    let (held_floor, rest_floor) = (at_floor(&held.floor), at_floor(&held.rest_floor));
    // The figures a floor is judged beside, as information only.
    let information = |f: &crate::metrics::FloorFit, slope: Option<f64>| {
        json!({
            "floor_over_second_half_mib_h": f.whole_mib_per_hour.map(round2),
            "slope_over_all_samples_mib_h": slope.map(round2),
        })
    };
    // The bounds the gauges leave out: the blob cache, the pack cache and
    // the 64 MiB of freed memory the malloc trim waits for. That last is
    // where the next trim starts, above what the previous one could not
    // give back, not a bound: fragmentation can hold more.
    let ceiling = rss_ceiling(
        &tr.samples,
        run_secs,
        args.cache_mib as f64 + 64.0 + 64.0,
        args.max_index_kib_per_land,
        3.0 * args.sample_interval.as_secs_f64(),
    );
    let server = server_side(&tr.scrapes);
    let first = |f: fn(&crate::metrics::Sample) -> Option<f64>| tr.samples.iter().find_map(f);
    let last = |f: fn(&crate::metrics::Sample) -> Option<f64>| tr.samples.iter().rev().find_map(f);
    let cpu: Vec<f64> = tr
        .samples
        .iter()
        .filter_map(|s| s.server_cpu_cores)
        .collect();
    let cpu_mean = (!cpu.is_empty()).then(|| cpu.iter().sum::<f64>() / cpu.len() as f64);
    let rss_max = tr
        .samples
        .iter()
        .filter_map(|s| s.server_rss_mib)
        .fold(None, |m: Option<f64>, x| Some(m.map_or(x, |m| m.max(x))));
    let restarts = c("restarts_sigterm") + c("restarts_sigkill");

    // ---- thresholds ----
    let mut thresholds = Vec::new();
    let limit_ms = args.max_land_p99.as_secs_f64() * 1000.0;
    for g in &land_gates {
        let Some((row, pass)) = land_gate_row(g, limit_ms) else {
            continue;
        };
        thresholds.push(row);
        if let (Some(false), Some(p)) = (pass, g.p99) {
            push_violation(
                sh,
                run_secs,
                "threshold_land_p99",
                format!("{} {p} exceeds {limit_ms} ms", g.name),
            );
        }
    }
    match (fit.evaluated, fit.slope_mib_per_hour, args.max_rss_slope_mib_h) {
        (true, Some(s), Some(limit)) => {
            let pass = s <= limit;
            thresholds.push(json!({ "name": "server RSS slope (MiB/h)", "limit": limit, "value": round2(s), "pass": pass }));
            if !pass {
                push_violation(
                    sh, run_secs,
                    "threshold_rss_slope",
                    format!(
                        "server RSS grows {s:.1} MiB/h over the second half (limit {limit}); {:?} to {:?} MiB",
                        fit.start_mib, fit.end_mib
                    ),
                );
            }
        }
        (_, _, limit) => thresholds.push(json!({ "name": "server RSS slope (MiB/h)", "limit": limit, "value": fit.slope_mib_per_hour.map(round2), "pass": null, "note": fit.why_not.clone().or_else(|| limit.is_none().then(|| "reported, not judged".to_string())) })),
    }
    match (ceiling.evaluated, ceiling.over_mib) {
        (true, Some(over)) => {
            let pass = over <= args.max_rss_over_bounds_mib;
            thresholds.push(json!({ "name": "server RSS over its bounds at the end (MiB)", "limit": args.max_rss_over_bounds_mib, "value": round2(over), "pass": pass }));
            if !pass {
                push_violation(
                    sh, run_secs,
                    "threshold_rss_ceiling",
                    format!(
                        "server RSS {:.0} MiB at {:.0}s is {over:.0} MiB over its bounds of {:.0} MiB (allowance {})",
                        ceiling.rss_mib.unwrap_or(0.0), ceiling.t.unwrap_or(0.0),
                        ceiling.bounds_mib.unwrap_or(0.0), args.max_rss_over_bounds_mib
                    ),
                );
            }
        }
        _ => thresholds.push(json!({ "name": "server RSS over its bounds at the end (MiB)", "limit": args.max_rss_over_bounds_mib, "value": null, "pass": null, "note": ceiling.why_not })),
    }
    match (held.evaluated, held.kib_per_land) {
        (true, Some(k)) => {
            let pass = k <= args.max_held_kib_per_land;
            thresholds.push(json!({ "name": "server memory outside caches (KiB per land)", "limit": args.max_held_kib_per_land, "value": round2(k), "pass": pass }));
            if !pass {
                push_violation(
                    sh, run_secs,
                    "threshold_held_growth",
                    format!(
                        "server memory outside its caches grows {k:.1} KiB per land over the second half (limit {}); {:?} to {:?} MiB over {:.0} lands",
                        args.max_held_kib_per_land, held.start_mib, held.end_mib, held.lands
                    ),
                );
            }
        }
        _ => thresholds.push(json!({ "name": "server memory outside caches (KiB per land)", "limit": args.max_held_kib_per_land, "value": held.kib_per_land, "pass": null, "note": held.why_not })),
    }
    match (held.evaluated, held.index_kib_per_land) {
        (true, Some(k)) => {
            let pass = k <= args.max_index_kib_per_land;
            thresholds.push(json!({ "name": "server segment indexes (KiB per land)", "limit": args.max_index_kib_per_land, "value": round2(k), "pass": pass }));
            if !pass {
                push_violation(
                    sh, run_secs,
                    "threshold_index_growth",
                    format!(
                        "what the server holds of its derived segments grows {k:.2} KiB per land over the second half (limit {}), to {:.0} MiB, over {:.0} lands",
                        args.max_index_kib_per_land, held.index_end_mib.unwrap_or(0.0), held.lands
                    ),
                );
            }
        }
        _ => thresholds.push(json!({ "name": "server segment indexes (KiB per land)", "limit": args.max_index_kib_per_land, "value": held.index_kib_per_land, "pass": null, "note": held.why_not })),
    }
    match &held_floor {
        Ok((m, from)) => {
            let pass = *m <= args.max_held_mib_h;
            thresholds.push(json!({ "name": "server memory outside caches (MiB/h)", "limit": args.max_held_mib_h, "value": round2(*m), "pass": pass, "from_minute": round2(from / 60.0), "information": information(&held.floor, held.mib_per_hour) }));
            if !pass {
                push_violation(
                    sh, run_secs,
                    "threshold_held_slope",
                    format!(
                        "server memory outside its caches grows {m:.1} MiB/h at its floor from minute {:.0} (limit {}); {:?} to {:?} MiB",
                        from / 60.0, args.max_held_mib_h, held.start_mib, held.end_mib
                    ),
                );
            }
        }
        Err(why) => thresholds.push(json!({ "name": "server memory outside caches (MiB/h)", "limit": args.max_held_mib_h, "value": held.floor.mib_per_hour.map(round2), "pass": null, "note": why, "information": information(&held.floor, held.mib_per_hour) })),
    }
    let name = "server memory outside caches and segment indexes (MiB/h)";
    match &rest_floor {
        Ok((m, from)) => {
            let pass = *m <= args.max_held_rest_mib_h;
            thresholds.push(json!({ "name": name, "limit": args.max_held_rest_mib_h, "value": round2(*m), "pass": pass, "from_minute": round2(from / 60.0), "information": information(&held.rest_floor, held.rest_mib_per_hour) }));
            if !pass {
                push_violation(
                    sh, run_secs,
                    "threshold_held_rest_slope",
                    format!(
                        "{name} grows {m:.1} at its floor from minute {:.0} (limit {})",
                        from / 60.0, args.max_held_rest_mib_h
                    ),
                );
            }
        }
        Err(why) => thresholds.push(json!({ "name": name, "limit": args.max_held_rest_mib_h, "value": held.rest_floor.mib_per_hour.map(round2), "pass": null, "note": why, "information": information(&held.rest_floor, held.rest_mib_per_hour) })),
    }
    if let Some(p) = &tr.pg {
        let pass = p.deadlocks == 0;
        thresholds.push(
            json!({ "name": "postgres deadlocks", "limit": 0, "value": p.deadlocks, "pass": pass }),
        );
        if !pass {
            push_violation(
                sh,
                run_secs,
                "postgres_deadlock",
                format!("{} deadlocks reported by Postgres", p.deadlocks),
            );
        }
    }
    // The blob store stays compressed: the automatic delta repack keeps
    // up with what lands write (ADR 0100, ADR 0101). Judged on samples of
    // the second half taken after the server's first automatic run.
    let ratios: Vec<f64> = tr
        .samples
        .iter()
        .filter(|s| s.t >= run_secs / 2.0 && s.auto_repack_runs.is_some_and(|n| n >= 1.0))
        .filter_map(|s| s.blob_store_ratio)
        .collect();
    match ratios.iter().copied().reduce(f64::max) {
        Some(worst) => {
            let pass = worst <= args.max_blob_store_ratio;
            thresholds.push(json!({ "name": "blob store size ratio, second half (max)", "limit": args.max_blob_store_ratio, "value": round2(worst), "last": ratios.last().copied().map(round2), "pass": pass }));
            if !pass {
                push_violation(
                    sh, run_secs,
                    "threshold_blob_store_ratio",
                    format!(
                        "the blob store held {worst:.2} bytes per logical byte in the second half (limit {})",
                        args.max_blob_store_ratio
                    ),
                );
            }
        }
        None => thresholds.push(json!({ "name": "blob store size ratio, second half (max)", "limit": args.max_blob_store_ratio, "value": null, "pass": null, "note": "no automatic delta repack ran in the second half" })),
    }
    // Derived segments (ADR 0104, 0105): passes ran under the load, sealed,
    // and in mode retire deleted rows, in every family. Counted over every
    // server incarnation. Rows are retired only RETIRE_AFTER_SECS after
    // their segment, so a shorter run is not asked for them.
    if !tr.scrapes.is_empty() && args.derived_segments != "off" && run_secs >= 60.0 {
        let sum = |p: &str| -> f64 {
            tr.scrapes
                .iter()
                .map(|m| crate::metrics::sum_prefix(m, p))
                .sum()
        };
        let passes = sum("leep_derived_segment_passes_total{outcome=\"ok\"}");
        let (not_judged, source) = {
            let chaos = sh.chaos.lock().unwrap();
            let retire_mode = args.derived_segments == "retire";
            (
                retire_mode
                    .then(|| retirement_not_judged(run_secs, &chaos))
                    .flatten(),
                live_source(
                    &tr.scrapes,
                    &tr.scrape_incarnations,
                    last_incarnation(run_secs, &chaos),
                ),
            )
        };
        let live = source.scrape.map_or(0.0, |m| {
            crate::metrics::sum_prefix(m, "leep_derived_segments_live")
        });
        let retired = sum("leep_derived_segment_rows_retired_total");
        let retire_mode = args.derived_segments == "retire";
        let retire = retire_mode && not_judged.is_none();
        // Per family: the last scrape's live segments, rows retired over
        // every incarnation.
        let of_family = |m: &BTreeMap<String, f64>, p: &str, family: &str| -> f64 {
            let label = format!("family=\"{family}\"");
            m.iter()
                .filter(|(k, _)| k.starts_with(p) && k.contains(&label))
                .map(|(_, v)| *v)
                .sum()
        };
        let mut families = Vec::new();
        let mut families_pass = true;
        for family in ["changeset-v1", "changeset-v2", "content-v1"] {
            let live = source
                .scrape
                .map_or(0.0, |m| of_family(m, "leep_derived_segments_live", family));
            let retired: f64 = tr
                .scrapes
                .iter()
                .map(|m| of_family(m, "leep_derived_segment_rows_retired_total", family))
                .sum();
            families_pass &= live >= 1.0 && (!retire || retired >= 1.0);
            families.push(json!({ "family": family, "live": live, "retired": retired }));
        }
        let pass = passes >= 1.0
            && live >= 1.0
            && (!retire || retired >= 1.0)
            && families_pass
            && !source.overdue;
        let mut t = json!({ "name": "derived segment passes (ok, live segments, rows retired)", "limit": "at least one pass sealed (and retired), in every family", "value": [passes, live, retired, families], "pass": pass });
        let notes: Vec<String> = source
            .note
            .clone()
            .into_iter()
            .chain(not_judged.map(|why| format!("retirement NOT JUDGED: {why}")))
            .collect();
        if !notes.is_empty() {
            t["note"] = json!(notes.join("; "));
        }
        thresholds.push(t);
        if !pass {
            push_violation(
                sh,
                run_secs,
                "derived_segments_idle",
                format!(
                    "derived segment passes did not do their work: {passes} passes, {live} live \
                     segments, {retired} rows retired; by family {families:?}{}",
                    source
                        .note
                        .as_ref()
                        .map_or(String::new(), |n| format!("; {n}"))
                ),
            );
        }
    }
    let acks = sh.ledger.len();
    let lands = acks as f64;
    if args.duration.as_secs() >= 10 && acks == 0 {
        push_violation(
            sh,
            run_secs,
            "no_progress",
            "no land was acknowledged".into(),
        );
    }
    // Shed reads and lands not admitted are 503s the clients saw and
    // counted apart (ADR 0060).
    let server_5xx = (server.requests_by_class.get("5xx").copied().unwrap_or(0.0)
        - c("shed_503") as f64
        - c("admission_503") as f64)
        .max(0.0);
    let client_5xx = c("server_errors_5xx");
    if restarts == 0 && server_5xx > 0.0 && client_5xx == 0 && !args.chaos {
        push_violation(
            sh,
            run_secs,
            "server_5xx_unseen",
            format!("the server counted {server_5xx} 5xx answers the clients never saw"),
        );
    }
    for g in &gc_runs {
        if g.verified == Some(false) {
            push_violation(
                sh,
                run_secs,
                "gc",
                format!("a GC at {:.0}s was not verified", g.at_secs),
            );
        }
    }
    let mut baseline = Value::Null;
    if let Some(path) = &args.baseline {
        match std::fs::read_to_string(path)
            .ok()
            .and_then(|t| serde_json::from_str::<Value>(&t).ok())
        {
            Some(b) => {
                let bp = b["latency"]["land"]["p99_ms"].as_f64();
                let bt = b["throughput"]["lands_per_sec"].as_f64();
                let mut cmp = json!({ "file": path, "land_p99_ms": bp, "lands_per_sec": bt });
                if let (Some(bp), Some(p)) = (bp, land_p99) {
                    let pass = p <= bp * args.max_regression;
                    cmp["p99_pass"] = pass.into();
                    if !pass {
                        push_violation(
                            sh,
                            run_secs,
                            "baseline_regression",
                            format!(
                                "land p99 {p} ms vs baseline {bp} ms (factor {})",
                                args.max_regression
                            ),
                        );
                    }
                }
                if let Some(bt) = bt {
                    let now = lands / run_secs;
                    let pass = now >= bt / args.max_regression;
                    cmp["throughput_pass"] = pass.into();
                    if !pass {
                        push_violation(
                            sh,
                            run_secs,
                            "baseline_regression",
                            format!(
                                "{now:.1} lands/s vs baseline {bt:.1} (factor {})",
                                args.max_regression
                            ),
                        );
                    }
                }
                baseline = cmp;
            }
            None => push_violation(
                sh,
                run_secs,
                "baseline_regression",
                format!("cannot read baseline {}", path.display()),
            ),
        }
    }

    // ---- warnings (never fail the run) ----
    let mut warnings: Vec<String> = Vec::new();
    if args.gc_every().is_some() && args.duration.as_secs() >= 60 && gc_runs.is_empty() {
        warnings.push("no GC completed during the run".into());
    }
    if !gc_runs.is_empty() && c("gc_blobs_deleted") == 0 {
        warnings
            .push("GC ran but deleted nothing: the garbage it exists for was not reclaimed".into());
    }
    if c("timeouts_408") > 0 {
        warnings.push(format!(
            "{} requests hit the server's request timeout (408)",
            c("timeouts_408")
        ));
    }
    if args.chaos && restarts < args.chaos_restarts as u64 {
        warnings.push(format!(
            "only {restarts} of {} restarts happened",
            args.chaos_restarts
        ));
    }
    if (args.rate_limit.is_some() || args.max_concurrent.is_some()) && c("throttled_429") == 0 {
        warnings.push("request limits are configured but no request was throttled".into());
    }
    if c("land_conflicts") == 0 && args.duration.as_secs() >= 60 {
        warnings.push("no land ever conflicted; the conflict paths were not exercised".into());
    }
    let slope_judged = fit.evaluated && fit.slope_mib_per_hour.is_some();
    if let (Some(limit), false) = (args.max_rss_slope_mib_h, slope_judged) {
        warnings.push(format!(
            "--max-rss-slope-mib-h {limit} was not judged: {}",
            fit.why_not.as_deref().unwrap_or("no reason given")
        ));
    }

    let violations: Vec<Violation> = sh.violations.lock().unwrap().clone();
    let mut kinds: BTreeMap<String, usize> = BTreeMap::new();
    for v in &violations {
        *kinds.entry(v.kind.clone()).or_default() += 1;
    }
    let passed = violations.is_empty();

    let samples_json: Vec<Value> = tr
        .samples
        .iter()
        .map(|s| serde_json::to_value(s).unwrap())
        .collect();
    let pending = i.final_steps == "pending";
    // A run whose first check never completed was not run: not a pass.
    let result = match (passed, i.final_steps) {
        (false, _) => "fail",
        (true, "pending") => "pending",
        (true, "skipped") => "incomplete",
        (true, _) => "pass",
    };
    let passed = result == "pass" || result == "pending";
    let limit = sh.final_limit.lock().unwrap().clone();
    let times = sh.final_times.lock().unwrap().clone();
    let early = sh.stopped_early.lock().unwrap().clone();
    let report = json!({
        "result": result,
        "final_steps": i.final_steps,
        // What bounded each final step, and what each took.
        "final_step_limit": limit.as_ref().map(|l| json!({
            "secs": l.limit.as_secs(),
            "from": l.from,
            "changesets": l.changesets,
        })),
        "final_step_secs": times
            .iter()
            .map(|(step, secs, out)| json!({ "step": step, "secs": round2(*secs), "timed_out": out }))
            .collect::<Vec<_>>(),
        // A violation stopped the swarm before --duration.
        "stopped_early": early.as_ref().map(|(at, kind)| json!({
            "at_secs": round2(*at),
            "of_secs": args.duration.as_secs(),
            "violation": kind,
        })),
        "run_id": sh.run_id,
        "seed": args.seed,
        "config": {
            "duration_secs": args.duration.as_secs(),
            "agents": args.agents,
            "cli_agents": args.cli_agents,
            "files": i.layout.total(),
            "think_ms": args.think.as_millis() as u64,
            "request_timeout_secs": args.request_timeout.as_secs(),
            "backend": i.backend,
            "server": i.base_url,
            "chaos": args.chaos,
            "policy": !args.no_policy,
            "rate_limit": args.rate_limit,
            "max_concurrent": args.max_concurrent,
            "gc_interval_secs": args.gc_every().map(|d| d.as_secs()),
            "derive_interval_secs": args.derive_every().map(|d| d.as_secs()),
            "thresholds": {
                "max_land_p99_ms": limit_ms,
                "max_rss_slope_mib_h": args.max_rss_slope_mib_h,
                "max_held_kib_per_land": args.max_held_kib_per_land,
                "max_held_mib_h": args.max_held_mib_h,
                "max_index_kib_per_land": args.max_index_kib_per_land,
                "max_held_rest_mib_h": args.max_held_rest_mib_h,
                "max_rss_over_bounds_mib": args.max_rss_over_bounds_mib,
            },
        },
        "run_secs": round2(run_secs),
        "violations": violations,
        "violation_kinds": kinds,
        "cli_output": sh.cli_output.lock().unwrap().clone(),
        "warnings": warnings,
        "thresholds": thresholds,
        "baseline": baseline,
        "throughput": {
            "land_requests": land_requests as u64,
            "lands_acked": acks,
            "lands_per_sec": round2(lands / run_secs),
            "requests": requests,
            "requests_per_sec": round2(requests as f64 / run_secs),
            "agent_iterations": sh.iterations.load(std::sync::atomic::Ordering::Relaxed),
        },
        "latency": {
            "land": land,
            "land_end_to_end": e2e,
            "land_per_minute": per_minute,
            "routes": routes,
        },
        "status_counts": status,
        "errors": {
            "server_5xx": client_5xx,
            "attributed_to_restart": c("attributed_to_restart"),
            "transport_errors": c("transport_errors"),
            "throttled_429": c("throttled_429"),
            "shed_503": c("shed_503"),
            "admission_503": c("admission_503"),
            "timeouts_408": c("timeouts_408"),
            "land_409": c("land_409"),
            "missing_blob_retries": c("missing_blob_retries"),
            "http_404": http_404,
        },
        "workload": counters,
        "invariants": {
            "checks": i.checker_counts,
            "changesets_known": i.nodes_known,
            "acks": acks,
        },
        "restarts": sh.chaos.lock().unwrap().iter().map(|e| json!({
            "kind": e.kind, "start_secs": round2(e.start), "end_secs": e.end.map(round2),
        })).collect::<Vec<_>>(),
        "gc": gc_runs,
        "derive_search": derive_runs,
        "server_metrics": server,
        "resources": {
            "rss_fit": fit,
            "held_fit": held,
            "rss_ceiling": ceiling,
            "server_rss_mib": { "first": first(|s| s.server_rss_mib), "last": last(|s| s.server_rss_mib), "max": rss_max },
            "server_cpu_cores_mean": cpu_mean,
            "harness_rss_mib": { "first": first(|s| Some(s.harness_rss_mib)), "last": last(|s| Some(s.harness_rss_mib)) },
            "db_mib": { "first": first(|s| s.db_mib), "last": last(|s| s.db_mib) },
            // Growth of pg_database_size per acknowledged land: compare runs
            // with and without --sweep-changesets (ADR 0059).
            "db_bytes_per_land": match (first(|s| s.db_mib), last(|s| s.db_mib)) {
                (Some(a), Some(b)) if acks > 0 => Some(round2((b - a) * 1048576.0 / acks as f64)),
                _ => None,
            },
            "blob_mib": { "first": first(|s| s.blob_mib), "last": last(|s| s.blob_mib) },
            "postgres_tables_bytes": tr.pg.as_ref().map(|p| &p.tables),
            "postgres_connections": tr.pg.as_ref().map(|p| p.connections),
        },
        "samples": samples_json,
    });
    std::fs::write(
        i.out.join("report.json"),
        serde_json::to_string_pretty(&report)?,
    )?;

    // ---- summary ----
    let mut s = String::new();
    let f = |v: &Value| v.as_f64().map_or("n/a".to_string(), |x| format!("{x:.1}"));
    s.push_str(&format!(
        "leep-soak {} ({}): {} after {:.0}s, {} agents + {} cli, seed {}, backend {}\n",
        sh.run_id,
        if args.chaos { "chaos" } else { "steady" },
        match result {
            "pass" => "PASS",
            "pending" => "no violation yet, final steps pending",
            "incomplete" => "INCOMPLETE (the first check did not complete; nothing ran)",
            _ => "FAIL",
        },
        run_secs,
        args.agents,
        args.cli_agents,
        args.seed,
        i.backend
    ));
    if let Some((at, kind)) = &early {
        s.push_str(&format!(
            "stopped     early, at {at:.0}s of {}s, on a violation [{kind}]\n",
            args.duration.as_secs()
        ));
    }
    if let Some(l) = &limit {
        let used = times
            .iter()
            .map(|(step, secs, out)| {
                format!(
                    "{step} {}{}",
                    crate::util::fmt_secs(std::time::Duration::from_secs_f64(*secs)),
                    if *out { " (timed out)" } else { "" }
                )
            })
            .collect::<Vec<_>>();
        s.push_str(&format!(
            "final steps limit {} each, {}; {}\n",
            crate::util::fmt_secs(l.limit),
            match (l.from, l.changesets) {
                ("given", _) => "from --final-step-timeout".to_string(),
                (_, Some(n)) => format!("from {n} changesets"),
                _ => "changesets not counted".to_string(),
            },
            if used.is_empty() {
                "none run yet".to_string()
            } else {
                used.join(", ")
            }
        ));
    }
    s.push_str(&format!(
        "throughput  {:.1} lands/s ({} acknowledged, {} land requests answered), {:.0} requests/s\n",
        lands / run_secs,
        acks,
        land_requests as u64,
        requests as f64 / run_secs
    ));
    s.push_str(&format!(
        "land (client)  p50 {} ms  p95 {} ms  p99 {} ms  max {} ms; end to end p50 {} ms p99 {} ms\n",
        f(&report["latency"]["land"]["p50_ms"]),
        f(&report["latency"]["land"]["p95_ms"]),
        f(&report["latency"]["land"]["p99_ms"]),
        f(&report["latency"]["land"]["max_ms"]),
        f(&report["latency"]["land_end_to_end"]["p50_ms"]),
        f(&report["latency"]["land_end_to_end"]["p99_ms"]),
    ));
    s.push_str(&format!(
        "land (server)  attempts mean {}  CAS losses {}  p99 <= {} ms; outcomes {:?}\n",
        server
            .land_attempts_mean
            .map_or("n/a".into(), |x| format!("{x:.2}")),
        server.land_cas_losses,
        server
            .land_duration_p99_ms
            .map_or("n/a".into(), |x| format!("{x:.0}")),
        server.land_by_outcome,
    ));
    s.push_str(&format!(
        "workload  fast-forward {}  rebased {}  conflicts {}  branches {} (merged {}, retired {})  tags {}  release lands {}  policy refusals {}\n",
        c("lands_fast_forward"), c("lands_rebased"), c("land_conflicts"), c("branches_created"),
        c("branches_merged"), c("branches_retired"), c("tags_created"), c("release_lands"), c("policy_refusals"),
    ));
    s.push_str(&format!(
        "errors  5xx {}  attributed to restarts {}  transport {}  429 {}  shed 503 {}  admission 503 {}  408 {}  land 409 {}  missing-blob retries {}\n",
        client_5xx, c("attributed_to_restart"), c("transport_errors"), c("throttled_429"),
        c("shed_503"), c("admission_503"), c("timeouts_408"), c("land_409"), c("missing_blob_retries"),
    ));
    s.push_str(&format!(
        "server  RSS {} -> {} MiB (max {}), slope {} MiB/h over {:.0}s ({}), CPU {} cores, cache hit {}\n",
        f(&report["resources"]["server_rss_mib"]["first"]),
        f(&report["resources"]["server_rss_mib"]["last"]),
        f(&report["resources"]["server_rss_mib"]["max"]),
        fit.slope_mib_per_hour.map_or("n/a".into(), |x| format!("{x:.1}")),
        fit.window_secs,
        if fit.evaluated && args.max_rss_slope_mib_h.is_some() { "judged" } else { "not judged" },
        cpu_mean.map_or("n/a".into(), |x| format!("{x:.2}")),
        server.cache_hit_ratio.map_or("n/a".into(), |x| format!("{:.0}%", x * 100.0)),
    ));
    // A memory check that could not run says why, so a soak on a platform
    // without the gauges (macOS, musl) does not read as a pass on memory.
    let judged = |ok: bool, why: Option<&str>| {
        if ok {
            "judged".to_string()
        } else {
            format!("NOT JUDGED: {}", why.unwrap_or("no reason given"))
        }
    };
    // A floor's judged growth and where its fit starts; then, as
    // information, its fit over the whole second half and the slope.
    let floor = |f: &crate::metrics::FloorFit, slope: Option<f64>| {
        let mib = |x: Option<f64>| x.map_or("n/a".into(), |x| format!("{x:.1}"));
        format!(
            "{} MiB/h at its floor{} (information: floor over the second half {}, slope {})",
            mib(f.mib_per_hour),
            f.from_secs.map_or(String::new(), |from| format!(
                " from minute {:.0}",
                from / 60.0
            )),
            mib(f.whole_mib_per_hour),
            mib(slope),
        )
    };
    s.push_str(&format!(
        "server  outside caches {} -> {} MiB, {} KiB per land over {:.0} lands ({}), {} ({})\n",
        held.start_mib.map_or("n/a".into(), |x| format!("{x:.0}")),
        held.end_mib.map_or("n/a".into(), |x| format!("{x:.0}")),
        held.kib_per_land
            .map_or("n/a".into(), |x| format!("{x:.2}")),
        held.lands,
        judged(held.evaluated, held.why_not.as_deref()),
        floor(&held.floor, held.mib_per_hour),
        judged(
            held_floor.is_ok(),
            held_floor.as_ref().err().map(String::as_str)
        ),
    ));
    s.push_str(&format!(
        "server  of that, segment indexes {} MiB at the end, {} KiB per land; the rest {} ({})\n",
        held.index_end_mib
            .map_or("n/a".into(), |x| format!("{x:.0}")),
        held.index_kib_per_land
            .map_or("n/a".into(), |x| format!("{x:.2}")),
        floor(&held.rest_floor, held.rest_mib_per_hour),
        judged(
            rest_floor.is_ok(),
            rest_floor.as_ref().err().map(String::as_str)
        ),
    ));
    s.push_str(&format!(
        "server  RSS at the end {} MiB, bounds {} MiB ({} of it frame cache and pack indexes), over by {} MiB (allowance {}; {})\n",
        ceiling.rss_mib.map_or("n/a".into(), |x| format!("{x:.0}")),
        ceiling
            .bounds_mib
            .map_or("n/a".into(), |x| format!("{x:.0}")),
        ceiling
            .counted_mib
            .map_or("n/a".into(), |x| format!("{x:.0}")),
        ceiling.over_mib.map_or("n/a".into(), |x| format!("{x:.0}")),
        args.max_rss_over_bounds_mib,
        judged(ceiling.evaluated, ceiling.why_not.as_deref()),
    ));
    s.push_str(&format!(
        "storage  database {} -> {} MiB, blobs {} -> {} MiB; harness RSS {} -> {} MiB\n",
        f(&report["resources"]["db_mib"]["first"]),
        f(&report["resources"]["db_mib"]["last"]),
        f(&report["resources"]["blob_mib"]["first"]),
        f(&report["resources"]["blob_mib"]["last"]),
        f(&report["resources"]["harness_rss_mib"]["first"]),
        f(&report["resources"]["harness_rss_mib"]["last"]),
    ));
    s.push_str(&format!(
        "gc  {} runs, {} blobs condemned, {} deleted, {} changesets deleted, db bytes per land {}, all verified: {}; derive-search {} runs; restarts {} ({} SIGTERM, {} SIGKILL)\n",
        gc_runs.len(), c("gc_blobs_condemned"), c("gc_blobs_deleted"), c("gc_changesets_deleted"),
        f(&report["resources"]["db_bytes_per_land"]),
        gc_runs.iter().all(|g| g.verified != Some(false)), derive_runs.len(), restarts, c("restarts_sigterm"), c("restarts_sigkill"),
    ));
    s.push_str(&format!("invariant checks  {:?}\n", i.checker_counts));
    for t in &thresholds {
        s.push_str(&format!(
            "threshold  {}: {} (limit {}) {}{}\n",
            t["name"].as_str().unwrap_or(""),
            t["value"],
            t["limit"],
            match t["pass"].as_bool() {
                Some(true) => "ok",
                Some(false) => "EXCEEDED",
                None => "not judged",
            },
            t["note"]
                .as_str()
                .map(|n| format!("; {n}"))
                .unwrap_or_default(),
        ));
    }
    for w in &warnings {
        s.push_str(&format!("warning  {w}\n"));
    }
    for v in violations.iter().take(15) {
        s.push_str(&format!(
            "VIOLATION [{}] at {:.1}s: {}\n",
            v.kind, v.at_secs, v.detail
        ));
    }
    if violations.len() > 15 {
        s.push_str(&format!(
            "... and {} more in report.json\n",
            violations.len() - 15
        ));
    }
    for (key, lines) in sh.cli_output.lock().unwrap().iter() {
        s.push_str(&format!("CLI output around {key}:\n"));
        for l in lines {
            s.push_str(&format!("{l}\n"));
        }
    }
    std::fs::write(i.out.join("summary.txt"), &s)?;
    if pending {
        eprintln!("report and summary written; final steps pending");
        return Ok(passed);
    }
    println!("\n{s}");
    println!("report: {}", i.out.join("report.json").display());
    Ok(passed)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::shared::ChaosEvent;

    fn restarts(at: &[(f64, f64)]) -> Vec<ChaosEvent> {
        at.iter()
            .map(|(s, e)| ChaosEvent {
                start: *s,
                end: Some(*e),
                kind: "SIGTERM".into(),
            })
            .collect()
    }

    /// The 5-minute chaos soaks of 2026-12-23: every incarnation under
    /// 120 s, so retirement could not happen and is not asked for.
    #[test]
    fn a_short_chaos_run_is_not_judged_on_retirement() {
        let r = restarts(&[
            (58.49, 60.08),
            (109.76, 110.79),
            (182.99, 183.88),
            (241.2, 242.51),
        ]);
        assert!((longest_incarnation(300.14, &r) - 72.2).abs() < 0.01);
        let why = retirement_not_judged(300.14, &r).expect("not judged");
        assert!(why.contains("no server incarnation lived 240 s"), "{why}");
        assert!(why.contains("the longest 72 s between 4 restarts"), "{why}");
        // The same length without restarts is judged.
        assert_eq!(retirement_not_judged(300.14, &[]), None);
        assert_eq!(
            retirement_not_judged(200.0, &[]).as_deref(),
            Some("the run is shorter than 240 s")
        );
    }

    fn scrape(pairs: &[(&str, f64)]) -> BTreeMap<String, f64> {
        pairs.iter().map(|(k, v)| (k.to_string(), *v)).collect()
    }

    const LIVE_CS1: &str = "leep_derived_segments_live{family=\"changeset-v1\"}";
    const BUSY: &str = "leep_derived_segment_passes_total{outcome=\"busy\"}";
    const ERR: &str = "leep_derived_segment_passes_total{outcome=\"error\"}";

    /// The 5-minute chaos soak of 2026-12-23 that failed on "-0 live
    /// segments": the last incarnation, 58 s old, had no finished pass,
    /// and earlier ones had the gauge.
    #[test]
    fn live_segments_come_from_the_newest_incarnation_with_a_finished_pass() {
        let s = vec![
            scrape(&[(LIVE_CS1, 3.0)]),
            scrape(&[(LIVE_CS1, 7.0)]),
            scrape(&[(BUSY, 11.0), (ERR, 0.0)]),
        ];
        let r = restarts(&[(58.49, 60.09), (241.19, 242.47)]);
        let (last, age) = last_incarnation(300.2, &r);
        assert_eq!(last, 3);
        assert!((age - 57.73).abs() < 0.01, "{age}");
        let src = live_source(&s, &[1, 2, 3], (last, age));
        assert_eq!(src.scrape, Some(&s[1]));
        assert!(!src.overdue);
        let note = src.note.expect("says where live came from");
        assert!(
            note.contains(
                "from server incarnation 2 of 3: the last, 58 s old, has no finished pass \
                 (11 busy, 0 failed)"
            ),
            "{note}"
        );
        // The slots' own numbers count, not their places: incarnation 2
        // answered no scrape, or wrote over 1's.
        let s3 = vec![scrape(&[(LIVE_CS1, 7.0)]), scrape(&[(BUSY, 4.0)])];
        let note = live_source(&s3, &[1, 3], (3, 40.0)).note.unwrap();
        assert!(note.contains("from server incarnation 1 of 3"), "{note}");
        // The last incarnation's own gauge wins, and needs no note.
        let s2 = vec![scrape(&[(LIVE_CS1, 3.0)]), scrape(&[(LIVE_CS1, 0.0)])];
        let src = live_source(&s2, &[1, 2], (2, 500.0));
        assert_eq!(src.scrape, Some(&s2[1]));
        assert!(src.note.is_none() && !src.overdue);
        // No scrape with the gauge: nothing to take it from.
        let none = vec![scrape(&[(BUSY, 2.0)])];
        let src = live_source(&none, &[1], (1, 30.0));
        assert!(src.scrape.is_none() && src.note.is_none());
    }

    /// A last incarnation that lived the allowance with no finished pass
    /// fails, whatever the earlier ones did: its passes never end.
    #[test]
    fn a_last_incarnation_without_a_finished_pass_past_the_allowance_fails() {
        let s = vec![scrape(&[(LIVE_CS1, 7.0)]), scrape(&[(BUSY, 18.0)])];
        let allow = LIVE_GAUGE_ALLOWANCE_SECS as f64;
        assert!(!live_source(&s, &[1, 2], (2, allow - 0.5)).overdue);
        let src = live_source(&s, &[1, 2], (2, allow));
        assert!(src.overdue);
        assert!(src.note.unwrap().contains("over the 90 s allowed"));
        // A restart that never came back leaves no last incarnation to
        // wait for; without restarts the whole run is the one.
        let mut r = restarts(&[(100.0, 101.0)]);
        assert_eq!(last_incarnation(400.0, &r), (2, 299.0));
        r.push(ChaosEvent {
            start: 200.0,
            end: None,
            kind: "SIGKILL".into(),
        });
        assert_eq!(last_incarnation(400.0, &r), (3, 0.0));
        assert_eq!(last_incarnation(400.0, &[]), (1, 400.0));
    }

    /// A last process whose /metrics never answered has no slot: it counts
    /// as one with no finished pass, and fails from the allowance on, even
    /// though the newest slot (the process before it) has the gauge.
    #[test]
    fn a_last_incarnation_that_answered_no_scrape_has_no_finished_pass() {
        let s = vec![scrape(&[(LIVE_CS1, 3.0)]), scrape(&[(LIVE_CS1, 7.0)])];
        let src = live_source(&s, &[1, 2], (3, 30.0));
        assert_eq!(src.scrape, Some(&s[1]));
        assert!(!src.overdue);
        let note = src.note.unwrap();
        assert!(
            note.contains("from server incarnation 2 of 3: the last, 30 s old, answered no scrape"),
            "{note}"
        );
        let src = live_source(&s, &[1, 2], (3, 95.0));
        assert!(src.overdue);
        assert!(src
            .note
            .unwrap()
            .contains("answered no scrape; that is over the 90 s"));
    }

    /// The land gate takes every answer, not only 200s, and `leep land`
    /// runs on their own row; the throughput samples stay lands only. What
    /// overlapped a restart is left out, and counted.
    #[test]
    fn the_land_gate_judges_every_answer_and_leep_land_runs() {
        let args = <crate::config::Args as clap::Parser>::parse_from(["leep-soak"]);
        let gate = |name, p99, over_restart| LandGate {
            name,
            p99,
            over_restart,
            expected: true,
        };
        let stats = crate::shared::Stats::default();
        stats.record("land", 200, 1_000, 1);
        stats.land_span("land", 1.0, 1.0, 1_000);
        stats.record("land", 409, 9_000_000, 11);
        stats.land_span("land", 2.0, 11.0, 9_000_000);
        let st = stats.0.lock().unwrap();
        assert_eq!(st.land_samples.len(), 1, "throughput counts lands only");
        assert_eq!(
            land_gates(&st, &[], &args),
            [
                gate("land p99 (client, ms)", Some(9000.0), 0),
                gate("leep land p99 (ms)", None, 0)
            ]
        );
        // A restart from 5 s to 6 s: the slow land spanned it.
        let restart = ChaosEvent {
            start: 5.0,
            end: Some(6.0),
            kind: "SIGTERM".into(),
        };
        assert_eq!(
            land_gates(&st, std::slice::from_ref(&restart), &args)[0],
            gate("land p99 (client, ms)", Some(1.0), 1)
        );
        drop(st);
        let cli = crate::shared::Stats::default();
        cli.land_span("cli.land", 3.0, 10.0, 7_000_000);
        let st = cli.0.lock().unwrap();
        assert_eq!(
            land_gates(&st, &[], &args)[1],
            gate("leep land p99 (ms)", Some(7000.0), 0)
        );
        assert_eq!(
            land_gates(&st, &[restart], &args)[1],
            gate("leep land p99 (ms)", None, 1)
        );
    }

    /// A gate with nothing to judge is a "not judged" row where its agents
    /// ran, and no row where none did.
    #[test]
    fn a_land_gate_without_lands_is_not_judged() {
        let g = |p99, over_restart, expected| LandGate {
            name: "leep land p99 (ms)",
            p99,
            over_restart,
            expected,
        };
        let (row, pass) = land_gate_row(&g(None, 0, true), 5000.0).unwrap();
        assert_eq!(
            (row["pass"].clone(), row["note"].clone(), pass),
            (Value::Null, json!("none ran"), None)
        );
        let (row, _) = land_gate_row(&g(None, 2, true), 5000.0).unwrap();
        assert_eq!(row["note"], json!("2 over a restart not judged"));
        assert!(land_gate_row(&g(None, 0, false), 5000.0).is_none());
        let (row, pass) = land_gate_row(&g(Some(6000.0), 1, true), 5000.0).unwrap();
        assert_eq!((row["pass"].clone(), pass), (json!(false), Some(false)));
        assert_eq!(row["note"], json!("1 over a restart not judged"));
        let (row, pass) = land_gate_row(&g(Some(10.0), 0, true), 5000.0).unwrap();
        assert_eq!((row["note"].clone(), pass), (Value::Null, Some(true)));
    }

    /// A slot per incarnation, whatever the counters: a new process whose
    /// first scrape is already above the last one's still gets its own.
    #[test]
    fn each_incarnation_keeps_its_own_scrape() {
        let mut tr = Trends::default();
        crate::metrics::keep_scrape(&mut tr, 1, &scrape(&[(BUSY, 1.0)]), false);
        crate::metrics::keep_scrape(&mut tr, 1, &scrape(&[(BUSY, 2.0)]), false);
        crate::metrics::keep_scrape(&mut tr, 2, &scrape(&[(BUSY, 9.0)]), false);
        assert_eq!(tr.scrape_incarnations, vec![1, 2]);
        assert_eq!(tr.scrapes[0][BUSY], 2.0);
        assert_eq!(tr.scrapes[1][BUSY], 9.0);
        // A server not restarted by the run: a counter reset opens a slot.
        crate::metrics::keep_scrape(&mut tr, 2, &scrape(&[(BUSY, 0.0)]), true);
        assert_eq!(tr.scrape_incarnations, vec![1, 2, 2]);
    }

    /// CI's soak, 30 minutes with the default 4 restarts, is judged at any
    /// jitter: five incarnations share the run, so one lives at least a
    /// fifth of it less the restarts' own time, here each taking as long
    /// as the 30 s a graceful stop may wait, plus the pause after it.
    #[test]
    fn a_thirty_minute_chaos_run_is_judged_at_any_jitter() {
        let (total, n) = (1800.0, 4);
        for mask in 0..(1u32 << n) {
            for (lo, hi) in [(0.0, 0.999_999), (0.999_999, 0.0)] {
                let at: Vec<(f64, f64)> = (0..n)
                    .map(|i| {
                        let u = if mask & (1 << i) == 0 { lo } else { hi };
                        let s = crate::ops::chaos_at(total, i, n, u);
                        (s, s + 31.5)
                    })
                    .collect();
                let r = restarts(&at);
                assert_eq!(retirement_not_judged(total, &r), None, "{at:?}");
                assert!(longest_incarnation(total, &r) >= 300.0, "{at:?}");
            }
        }
        // A restart that never came back ends the last incarnation there.
        let mut r = restarts(&[(100.0, 101.0)]);
        r.push(ChaosEvent {
            start: 200.0,
            end: None,
            kind: "SIGKILL".into(),
        });
        assert_eq!(longest_incarnation(1800.0, &r), 100.0);
    }
}
