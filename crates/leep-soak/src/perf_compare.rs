//! The ratio bench's verdict (ADR 0081): compares `leep-land-bench` and
//! `leep-swarm` JSON from runs of a base server (A) and a changed one (B)
//! made in turn on one machine (A, B, A, B, after a warm-up run that is
//! shown but not judged), and fails only on a difference the A runs do not
//! show between themselves.
//!
//! Counts that a healthy server keeps near zero (lands not admitted, 409s,
//! stalled agents, CAS losses, discarded pipelined attempts, shed reads)
//! fail when both B runs exceed `factor` times the larger A value plus
//! `slack`. Work per land and throughput are ratios of means, failing
//! outside a band. p99s fail only when both B runs exceed the slower A run
//! by a factor: in 46 CI attempts all but one p99 alarm was one outlying B
//! run.
//! Pool peaks are shown and not judged: a peak is one of about 25 samples
//! of a gauge capped by the pool, and takes every value up to the cap
//! between runs of one build. A count or ratio check is *inconclusive*,
//! not failed, when the two A runs differ by as much as it allows.
//!
//! A p99 alarm is measured again before it fails the job: when the only
//! failed checks are p99s, the first pass exits 3 and `perf-ratio.sh` runs
//! one more A and one more B, then calls this again with `--extra-a` and
//! `--extra-b`. That pass judges only the alarmed p99s, over all three
//! pairs, by the same rule; every other check keeps its verdict from the
//! first two pairs. An alarm the third pair does not confirm passes with a
//! warning (ADR 0081, amendment of 2026-12-27).
//!
//! Exits 1 if any check failed, 3 if only p99s alarmed and no third pair
//! was given, else 0; writes a Markdown table to stdout and, when
//! `GITHUB_STEP_SUMMARY` is set, to that file too.

use std::fmt::Write as _;
use std::path::PathBuf;

use anyhow::{bail, Context, Result};
use clap::Parser;
use serde_json::Value;

#[derive(Parser)]
#[command(about = "Compare A/B/A/B runs of leep-land-bench and leep-swarm")]
struct Args {
    /// Directories of the base server's runs, comma separated, each with
    /// `land.json` and `swarm.json`.
    #[arg(long, value_delimiter = ',', required = true)]
    a: Vec<PathBuf>,
    /// Directories of the changed server's runs, in the same form.
    #[arg(long, value_delimiter = ',', required = true)]
    b: Vec<PathBuf>,
    /// A warm-up run's directory, in the same form: shown, never judged.
    #[arg(long)]
    warmup: Option<PathBuf>,
    /// A third base run, made after a first pass exited 3; judges only the
    /// p99s that alarmed, with `--extra-b`.
    #[arg(long, requires = "extra_b")]
    extra_a: Option<PathBuf>,
    /// The third changed run, made after `--extra-a`.
    #[arg(long, requires = "extra_a")]
    extra_b: Option<PathBuf>,
}

/// The exit status of a first pass whose only failures are p99 alarms: run
/// one more pair and judge again.
const EXIT_MEASURE_AGAIN: i32 = 3;

/// Where a value comes from: a file of the run and a path into its JSON
/// (`land.json` is an array of rows; the first row is read).
#[derive(Clone, Copy)]
struct Source {
    file: &'static str,
    path: &'static [&'static str],
}

const fn land(path: &'static [&'static str]) -> Source {
    Source {
        file: "land.json",
        path,
    }
}

const fn swarm(path: &'static [&'static str]) -> Source {
    Source {
        file: "swarm.json",
        path,
    }
}

#[derive(Clone, Copy)]
enum Rule {
    /// Fails when every B value exceeds `factor * max(A) + slack`.
    Count { factor: f64, slack: f64 },
    /// Fails when mean(B) / mean(A) is above `max` (higher is worse).
    RatioAbove(f64),
    /// Fails when mean(B) / mean(A) is below `min` (lower is worse).
    RatioBelow(f64),
    /// Fails when every B value exceeds `factor * max(A)`; never
    /// inconclusive, since the larger A value already takes a noisy A in.
    EveryBAbove(f64),
    /// Shown, never judged.
    Report,
}

struct Check {
    name: &'static str,
    source: Source,
    rule: Rule,
    /// Work per land: a change may raise it on purpose, which the failure
    /// text says how to handle.
    work: bool,
}

const fn count(name: &'static str, source: Source, factor: f64, slack: f64) -> Check {
    Check {
        name,
        source,
        rule: Rule::Count { factor, slack },
        work: false,
    }
}

const fn above(name: &'static str, source: Source, max: f64) -> Check {
    Check {
        name,
        source,
        rule: Rule::RatioAbove(max),
        work: false,
    }
}

const fn below(name: &'static str, source: Source, min: f64) -> Check {
    Check {
        name,
        source,
        rule: Rule::RatioBelow(min),
        work: false,
    }
}

const fn work(name: &'static str, source: Source, max: f64) -> Check {
    Check {
        name,
        source,
        rule: Rule::RatioAbove(max),
        work: true,
    }
}

const fn p99(name: &'static str, source: Source) -> Check {
    Check {
        name,
        source,
        rule: Rule::EveryBAbove(P99_FACTOR),
        work: false,
    }
}

const fn report(name: &'static str, source: Source) -> Check {
    Check {
        name,
        source,
        rule: Rule::Report,
        work: false,
    }
}

/// How much slower than the slower A run both B runs' p99 must be. On 46 CI
/// attempts, scaling B: x2 fails some p99 check in 35, x3 in 44; unscaled,
/// one fails (2b06beeb's sync p99, a noisy attempt with no server change).
/// To be tightened once runs with the warm-up show a calmer A side.
const P99_FACTOR: f64 = 1.5;

/// Every check, in the order reported.
const CHECKS: &[Check] = &[
    // Counts that the swarm and the servers report.
    count(
        "swarm lands not admitted",
        swarm(&["admission_refused"]),
        2.0,
        20.0,
    ),
    count("swarm 409s", swarm(&["status_409"]), 2.0, 20.0),
    count("swarm stalled agents", swarm(&["stalled_agents"]), 2.0, 2.0),
    count("swarm CAS losses", swarm(&["cas_losses"]), 2.0, 5.0),
    count(
        "swarm pipelined attempts discarded",
        swarm(&["pipeline_discarded"]),
        2.0,
        10.0,
    ),
    count(
        "swarm reads shed by servers",
        swarm(&["read_class_shed"]),
        2.0,
        50.0,
    ),
    report(
        "swarm max data pool in use",
        swarm(&["max_pool_in_use", "data"]),
    ),
    report(
        "swarm max land pool in use",
        swarm(&["max_pool_in_use", "land"]),
    ),
    count("land-bench CAS losses", land(&["cas_losses"]), 2.0, 5.0),
    count(
        "land-bench stalled agents",
        land(&["stalled_agents"]),
        1.0,
        0.0,
    ),
    // Work per land: the same on any machine, up to batching. On 46 CI
    // attempts the largest mean(B) / mean(A) were 1.08, 1.22, 1.07, 1.01 and
    // 1.04, in this order; two single runs of one build differed by up to
    // 1.24, 1.81, 1.21, 1.02 and 1.11. The land-pool limit stays 1.3, since
    // 1.22 comes too close to a tighter one.
    work(
        "swarm statements per land",
        swarm(&["statements_per_land"]),
        1.15,
    ),
    work(
        "swarm land-pool statements per land",
        swarm(&["land_pool_statements_per_land"]),
        1.3,
    ),
    work(
        "land-bench statements per land",
        land(&["statements_per_land"]),
        1.15,
    ),
    work(
        "swarm write bytes per land",
        swarm(&["write_bytes_per_land"]),
        1.1,
    ),
    work(
        "swarm DB bytes per land",
        swarm(&["db_bytes_per_land"]),
        1.15,
    ),
    above("swarm batch mean", swarm(&["batch_mean"]), 2.0),
    // Wall time: wide bands, for collapses only.
    below("land-bench lands/s", land(&["lands_per_s"]), 0.7),
    p99("land-bench land p99", land(&["p99_ms"])),
    p99("land-bench create p99", land(&["create_p99_ms"])),
    below("swarm lands/s", swarm(&["lands_per_s"]), 0.7),
    p99("swarm land p99", swarm(&["ops", "land", "p99_ms"])),
    p99("swarm create p99", swarm(&["ops", "create", "p99_ms"])),
    p99("swarm sync p99", swarm(&["ops", "sync", "p99_ms"])),
];

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Verdict {
    Pass,
    Fail,
    /// The A runs differ from each other by as much as the check allows.
    Inconclusive,
    /// A value is missing (an older server does not report it).
    Skipped,
    /// A check that is shown and not judged.
    Reported,
    /// A p99 that alarmed on the first two pairs, before the third is run.
    Alarm,
    /// A p99 alarm the third pair did not confirm: passes, with a warning.
    Unconfirmed,
}

/// The verdict of one check over the A and B values, and the number shown
/// for it (the ratio, or B's smallest count against A's allowance).
fn judge(rule: Rule, a: &[f64], b: &[f64]) -> (Verdict, String) {
    if matches!(rule, Rule::Report) {
        return (Verdict::Reported, "-".into());
    }
    if a.is_empty() || b.is_empty() {
        return (Verdict::Skipped, "-".into());
    }
    let max = |v: &[f64]| v.iter().copied().fold(f64::MIN, f64::max);
    let min = |v: &[f64]| v.iter().copied().fold(f64::MAX, f64::min);
    let mean = |v: &[f64]| v.iter().sum::<f64>() / v.len() as f64;
    let ratio = |num: f64, den: f64| {
        if den == 0.0 {
            if num == 0.0 {
                1.0
            } else {
                f64::INFINITY
            }
        } else {
            num / den
        }
    };
    match rule {
        Rule::Report => unreachable!(),
        Rule::EveryBAbove(factor) => {
            let shown = format!(
                "B min / A max {:.2}x (limit {factor})",
                ratio(min(b), max(a))
            );
            if min(b) > factor * max(a) {
                (Verdict::Fail, shown)
            } else {
                (Verdict::Pass, shown)
            }
        }
        Rule::Count { factor, slack } => {
            let allow = |base: f64| factor * base + slack;
            let shown = format!("B min {} vs allowed {}", min(b), allow(max(a)));
            if min(b) <= allow(max(a)) {
                (Verdict::Pass, shown)
            } else if max(a) > allow(min(a)) {
                (Verdict::Inconclusive, shown)
            } else {
                (Verdict::Fail, shown)
            }
        }
        Rule::RatioAbove(_) | Rule::RatioBelow(_) => {
            let r = ratio(mean(b), mean(a));
            // A/A in the direction that would breach: the larger A over the
            // smaller for "above", the smaller over the larger for "below".
            let (bad, aa, limit) = match rule {
                Rule::RatioAbove(m) => (r > m, ratio(max(a), min(a)) > m, m),
                Rule::RatioBelow(m) => (r < m, ratio(min(a), max(a)) < m, m),
                _ => unreachable!(),
            };
            let shown = format!("{r:.2}x (limit {limit})");
            // No throughput at all is a collapse, whatever A did.
            if matches!(rule, Rule::RatioBelow(_)) && max(b) <= 0.0 {
                return (Verdict::Fail, shown);
            }
            match (bad, aa) {
                (false, _) => (Verdict::Pass, shown),
                (true, true) => (Verdict::Inconclusive, shown),
                (true, false) => (Verdict::Fail, shown),
            }
        }
    }
}

fn value(run: &Value, source: Source) -> Option<f64> {
    let mut v = match run {
        Value::Array(rows) => rows.first()?,
        v => v,
    };
    for key in source.path {
        v = v.get(key)?;
    }
    v.as_f64()
}

/// Whether a run's results say its `--metrics` pages could not be read:
/// its counts are then unknown, not missing from the server. Older results
/// without the field read as read.
fn metrics_unread(run: &Value) -> bool {
    let row = match run {
        Value::Array(rows) => rows.first(),
        v => Some(v),
    };
    row.and_then(|r| r.get("metrics_unread"))
        .and_then(Value::as_bool)
        .unwrap_or(false)
}

/// A line for each run of `side` whose metrics could not be read, which
/// fails the comparison: its null counts would otherwise read as a server
/// without the metric and be skipped, or fail as missing with no reason.
fn unread_runs(side: &str, dirs: &[PathBuf], runs: &(Vec<Value>, Vec<Value>)) -> Vec<String> {
    let (land, swarm) = runs;
    let mut lines = Vec::new();
    for (file, results) in [("land.json", land), ("swarm.json", swarm)] {
        for (dir, run) in dirs.iter().zip(results) {
            if metrics_unread(run) {
                lines.push(format!(
                    "{side} run {}: {file} could not read the servers' metrics pages, so its counts are unknown",
                    dir.display()
                ));
            }
        }
    }
    lines
}

/// Fail, saying which runs, if any run's metrics could not be read: no
/// check is judged on counts that are unknown.
fn fail_unread(lines: &[String]) -> Result<()> {
    if lines.is_empty() {
        return Ok(());
    }
    let text = lines.join("\n");
    println!("{text}");
    if let Ok(path) = std::env::var("GITHUB_STEP_SUMMARY") {
        let mut summary = std::fs::read_to_string(&path).unwrap_or_default();
        summary.push_str(&format!("## Ratio bench\n\n{text}\n"));
        std::fs::write(&path, summary)?;
    }
    bail!(
        "{} runs could not read the servers' metrics, so nothing was judged; see docs/PERFORMANCE.md, \"Ratio bench in CI\"",
        lines.len()
    )
}

/// A run's results; a file with no rows fails the comparison, so that a
/// generator or server that wrote nothing cannot read as checks skipped.
fn load(dir: &std::path::Path, file: &str) -> Result<Value> {
    let p = dir.join(file);
    let text = std::fs::read_to_string(&p).with_context(|| format!("reading {}", p.display()))?;
    let v: Value =
        serde_json::from_str(&text).with_context(|| format!("parsing {}", p.display()))?;
    if is_empty(&v) {
        bail!("{} holds no results", p.display());
    }
    Ok(v)
}

fn is_empty(v: &Value) -> bool {
    match v {
        Value::Array(rows) => rows.first().is_none_or(is_empty),
        Value::Object(m) => m.is_empty(),
        _ => true,
    }
}

fn fmt_values(v: &[f64]) -> String {
    v.iter()
        .map(|x| {
            if x.fract() == 0.0 {
                format!("{x}")
            } else {
                format!("{x:.1}")
            }
        })
        .collect::<Vec<_>>()
        .join(", ")
}

/// One check's row of the table.
struct Row {
    check: &'static Check,
    warmup: Vec<f64>,
    a: Vec<f64>,
    b: Vec<f64>,
    verdict: Verdict,
    shown: String,
    /// Failed because some run does not report the value: no third pair
    /// can clear that.
    missing: bool,
}

/// Judge every check over the readings `get` gives for it: the warm-up
/// run's, the A runs' and the B runs' values, in run order. A value only
/// some A or B runs report reads as missing everywhere.
fn judge_all(get: impl Fn(&Check) -> [Vec<Option<f64>>; 3]) -> Vec<Row> {
    CHECKS.iter().map(|c| judge_one(c, get(c))).collect()
}

/// One check's row over its warm-up, A and B values.
fn judge_one(c: &'static Check, [w, a, b]: [Vec<Option<f64>>; 3]) -> Row {
    let reported = |v: &[Option<f64>]| v.iter().filter(|x| x.is_some()).count();
    let (na, nb) = (reported(&a), reported(&b));
    let missing = |n: usize, side: &str, of: usize| {
        (
            Verdict::Fail,
            format!("reported by {n} of {of} {side} runs"),
        )
    };
    let (verdict, shown) = if matches!(c.rule, Rule::Report) {
        (Verdict::Reported, "-".into())
    } else if na == 0 {
        // Only a value no A run reports may be skipped: an older base
        // does not know it.
        (Verdict::Skipped, "-".into())
    } else if na < a.len() {
        missing(na, "A", a.len())
    } else if nb < b.len() {
        missing(nb, "B", b.len())
    } else {
        let flat = |v: &[Option<f64>]| v.iter().flatten().copied().collect::<Vec<_>>();
        judge(c.rule, &flat(&a), &flat(&b))
    };
    let missing = verdict == Verdict::Fail && shown.starts_with("reported by ");
    Row {
        missing,
        check: c,
        warmup: w.into_iter().flatten().collect(),
        a: a.into_iter().flatten().collect(),
        b: b.into_iter().flatten().collect(),
        verdict,
        shown,
    }
}

/// Whether a first pass's rows call for a third pair: some p99 alarmed and
/// no other check failed (one that did fails the job at once, as does a
/// p99 some run does not report, which no third pair can clear).
fn measure_again(rows: &[Row]) -> bool {
    let alarm = |r: &Row| matches!(r.check.rule, Rule::EveryBAbove(_)) && !r.missing;
    let failed = |want_alarm: bool| {
        rows.iter()
            .any(|r| r.verdict == Verdict::Fail && alarm(r) == want_alarm)
    };
    failed(true) && !failed(false)
}

/// The final pass: each p99 that failed on the first two pairs is judged
/// again over all three (`third` gives a check's values for them), and
/// fails only if the third pair confirms it. Every other row is kept, so a
/// check that passed the first time cannot fail now.
fn confirm(first: Vec<Row>, third: impl Fn(&Check) -> [Vec<Option<f64>>; 3]) -> Vec<Row> {
    first
        .into_iter()
        .map(|r| {
            if r.verdict != Verdict::Fail || !matches!(r.check.rule, Rule::EveryBAbove(_)) {
                return r;
            }
            let values = third(r.check);
            let complete = values.iter().skip(1).flatten().all(Option::is_some);
            let mut again = judge_one(r.check, values);
            match again.verdict {
                // A missing value fails as it says, not as confirmed.
                Verdict::Fail if !complete => {}
                Verdict::Fail => {
                    again.shown = format!("{}; confirmed by a third pair", again.shown)
                }
                _ => {
                    again.verdict = Verdict::Unconfirmed;
                    again.shown = format!("{}; the first two pairs alarmed", again.shown);
                }
            }
            again
        })
        .collect()
}

/// The Markdown table, its totals, and what to do about failed work-per-land
/// checks.
fn render(rows: &[Row]) -> String {
    let mut out = String::new();
    let _ = writeln!(
        out,
        "| check | warm-up (not judged) | A | B | measure | verdict |\n|---|---|---|---|---|---|"
    );
    let count = |v: Verdict| rows.iter().filter(|r| r.verdict == v).count();
    for r in rows {
        let _ = writeln!(
            out,
            "| {} | {} | {} | {} | {} | {} |",
            r.check.name,
            if r.warmup.is_empty() {
                "-".to_string()
            } else {
                fmt_values(&r.warmup)
            },
            fmt_values(&r.a),
            fmt_values(&r.b),
            r.shown,
            match r.verdict {
                Verdict::Pass => "pass",
                Verdict::Fail => "**FAIL**",
                Verdict::Inconclusive => "inconclusive (A/A too far apart)",
                Verdict::Skipped => "skipped (the base does not report it)",
                Verdict::Reported => "report only (not judged)",
                Verdict::Alarm => "alarm: measuring a third pair",
                Verdict::Unconfirmed => "pass (alarm not confirmed by a third pair)",
            }
        );
    }
    let (reported, skipped) = (count(Verdict::Reported), count(Verdict::Skipped));
    let _ = write!(
        out,
        "\n{} failed, {} inconclusive of {} judged checks; {reported} shown and not judged",
        count(Verdict::Fail),
        count(Verdict::Inconclusive),
        rows.len() - reported - skipped
    );
    let names: Vec<&str> = rows
        .iter()
        .filter(|r| r.verdict == Verdict::Skipped)
        .map(|r| r.check.name)
        .collect();
    if names.is_empty() {
        let _ = writeln!(out, ".");
    } else {
        let _ = writeln!(
            out,
            "; {skipped} skipped, not reported by the base: {}.",
            names.join(", ")
        );
    }
    let work: Vec<&str> = rows
        .iter()
        .filter(|r| r.verdict == Verdict::Fail && r.check.work)
        .map(|r| r.check.name)
        .collect();
    if !work.is_empty() {
        let _ = writeln!(
            out,
            "\nMore work per land ({}). If the change does more work on purpose, say so and by \
             how much in its description and in the report; this run then stays red, and the \
             next run compares against the change. There is no way yet to accept the rise in \
             advance (docs/PERFORMANCE.md, \"Ratio bench in CI\").",
            work.join(", ")
        );
    }
    out
}

fn main() -> Result<()> {
    let args: Args = leep_core::help_env::parse();
    if args.a.len() < 2 {
        bail!("give at least two A runs, so their difference can be measured");
    }
    let read = |dirs: &[PathBuf], file: &str| -> Result<Vec<Value>> {
        dirs.iter().map(|d| load(d, file)).collect()
    };
    let runs = |dirs: &[PathBuf]| -> Result<(Vec<Value>, Vec<Value>)> {
        Ok((read(dirs, "land.json")?, read(dirs, "swarm.json")?))
    };
    let warm: Vec<PathBuf> = args.warmup.iter().cloned().collect();
    let (w, a, b) = (runs(&warm)?, runs(&args.a)?, runs(&args.b)?);
    let mut unread = unread_runs("A", &args.a, &a);
    unread.extend(unread_runs("B", &args.b, &b));
    fail_unread(&unread)?;
    let pick = |c: &Check, (land, swarm): &(Vec<Value>, Vec<Value>)| -> Vec<Option<f64>> {
        let runs = if c.source.file == "land.json" {
            land
        } else {
            swarm
        };
        runs.iter().map(|r| value(r, c.source)).collect()
    };
    let mut rows = judge_all(|c| [pick(c, &w), pick(c, &a), pick(c, &b)]);
    let again = measure_again(&rows);
    let mut exit = 0;
    match (&args.extra_a, &args.extra_b) {
        (Some(ea), Some(eb)) if again => {
            let (a3, b3) = (
                runs(&args.a.iter().chain([ea]).cloned().collect::<Vec<_>>())?,
                runs(&args.b.iter().chain([eb]).cloned().collect::<Vec<_>>())?,
            );
            let (ea, eb) = (std::slice::from_ref(ea), std::slice::from_ref(eb));
            let mut unread = unread_runs("A", ea, &runs(ea)?);
            unread.extend(unread_runs("B", eb, &runs(eb)?));
            fail_unread(&unread)?;
            rows = confirm(rows, |c| [pick(c, &w), pick(c, &a3), pick(c, &b3)]);
        }
        (Some(_), _) => {}
        _ if again => {
            for r in rows.iter_mut().filter(|r| r.verdict == Verdict::Fail) {
                r.verdict = Verdict::Alarm;
            }
            exit = EXIT_MEASURE_AGAIN;
        }
        _ => {}
    }
    let mut out = render(&rows);
    if exit == EXIT_MEASURE_AGAIN {
        out.push_str(
            "\nOnly p99 checks alarmed: one more A and B run will confirm or clear them.\n",
        );
    }
    print!("{out}");
    if std::env::var_os("GITHUB_ACTIONS").is_some() {
        for r in rows.iter().filter(|r| r.verdict == Verdict::Unconfirmed) {
            println!(
                "::warning title=Ratio bench::{}: the first two pairs alarmed and a third pair \
                 did not confirm it (docs/PERFORMANCE.md, \"Ratio bench in CI\")",
                r.check.name
            );
        }
    }
    if let Ok(path) = std::env::var("GITHUB_STEP_SUMMARY") {
        let mut summary = std::fs::read_to_string(&path).unwrap_or_default();
        summary.push_str(if exit == EXIT_MEASURE_AGAIN {
            "## Ratio bench, first two pairs\n\n"
        } else {
            "## Ratio bench\n\n"
        });
        summary.push_str(&out);
        std::fs::write(&path, summary)?;
    }
    if exit != 0 {
        std::process::exit(exit);
    }
    let failed = rows.iter().filter(|r| r.verdict == Verdict::Fail).count();
    if failed > 0 {
        bail!("{failed} ratio-bench checks failed; see docs/PERFORMANCE.md, \"Ratio bench in CI\"");
    }
    Ok(())
}

#[cfg(test)]
#[path = "perf_compare_readings.rs"]
mod readings;

#[cfg(test)]
mod tests {
    use super::readings::{Attempt, FALSE_ALARMS, TYPICAL};
    use super::*;

    /// Judge saved readings, with `change` applied to each check's values.
    fn judge_readings(
        at: &Attempt,
        change: impl Fn(&Check, [f64; 2], [f64; 2]) -> ([f64; 2], [f64; 2]),
    ) -> Vec<Row> {
        judge_all(|c| {
            let (a, b) = match at.readings.iter().find(|r| r.0 == c.name) {
                Some(&(_, a, b)) => change(c, a, b),
                None => return [vec![], vec![None, None], vec![None, None]],
            };
            [vec![], a.map(Some).to_vec(), b.map(Some).to_vec()]
        })
    }

    fn failed(rows: &[Row]) -> Vec<&'static str> {
        rows.iter()
            .filter(|r| r.verdict == Verdict::Fail)
            .map(|r| r.check.name)
            .collect()
    }

    fn check(name: &str) -> &'static Check {
        CHECKS.iter().find(|c| c.name == name).expect(name)
    }

    #[test]
    fn the_four_false_alarms_pass() {
        for at in FALSE_ALARMS {
            let rows = judge_readings(at, |_, a, b| (a, b));
            assert_eq!(failed(&rows), Vec::<&str>::new(), "{}", at.head);
            assert_eq!(rows.len(), CHECKS.len(), "{}", at.head);
        }
    }

    #[test]
    fn a_uniform_three_times_slowdown_fails_typical_attempts() {
        for at in TYPICAL {
            let unchanged = judge_readings(at, |_, a, b| (a, b));
            assert_eq!(failed(&unchanged), Vec::<&str>::new(), "{}", at.head);
            // Every operation three times as long: p99s x3, lands/s / 3.
            let rows = judge_readings(at, |c, a, b| match c.rule {
                Rule::EveryBAbove(_) => (a, b.map(|x| x * 3.0)),
                _ if c.name.ends_with("lands/s") => (a, b.map(|x| x / 3.0)),
                _ => (a, b),
            });
            let p99s: Vec<_> = failed(&rows)
                .into_iter()
                .filter(|n| n.ends_with("p99"))
                .collect();
            assert!(!p99s.is_empty(), "{}: no p99 check failed", at.head);
        }
    }

    #[test]
    fn each_changed_limit_sits_between_its_cases() {
        let ratio = [
            ("swarm statements per land", 1.15),
            ("land-bench statements per land", 1.15),
            ("swarm write bytes per land", 1.1),
            ("swarm DB bytes per land", 1.15),
            // Not tightened: 1.22 was seen with no change of work.
            ("swarm land-pool statements per land", 1.3),
        ];
        for (name, limit) in ratio {
            let c = check(name);
            assert!(c.work, "{name}");
            let a = [100.0, 100.0];
            let at = |f: f64| [100.0 * f, 100.0 * f];
            assert_eq!(
                judge(c.rule, &a, &at(limit - 0.01)).0,
                Verdict::Pass,
                "{name}"
            );
            assert_eq!(
                judge(c.rule, &a, &at(limit + 0.01)).0,
                Verdict::Fail,
                "{name}"
            );
        }
        for name in [
            "land-bench land p99",
            "land-bench create p99",
            "swarm land p99",
            "swarm create p99",
            "swarm sync p99",
        ] {
            let c = check(name);
            let a = [40.0, 50.0];
            // Against the slower A run, 50: the limit is 75.
            assert_eq!(judge(c.rule, &a, &[74.0, 200.0]).0, Verdict::Pass, "{name}");
            assert_eq!(judge(c.rule, &a, &[76.0, 77.0]).0, Verdict::Fail, "{name}");
            // One outlying B run is the noise every p99 alarm was.
            assert_eq!(judge(c.rule, &a, &[45.0, 900.0]).0, Verdict::Pass, "{name}");
            // A noisy A pair no longer makes it inconclusive.
            assert_eq!(
                judge(c.rule, &[10.0, 50.0], &[80.0, 90.0]).0,
                Verdict::Fail,
                "{name}"
            );
        }
    }

    #[test]
    fn pool_peaks_are_shown_and_never_judged() {
        for name in ["swarm max data pool in use", "swarm max land pool in use"] {
            let c = check(name);
            assert_eq!(judge(c.rule, &[1.0, 1.0], &[4.0, 4.0]).0, Verdict::Reported);
            assert_eq!(judge(c.rule, &[], &[]).0, Verdict::Reported);
        }
        let at = &FALSE_ALARMS[2];
        assert_eq!(at.head, "5c873e1b");
        let out = render(&judge_readings(at, |_, a, b| (a, b)));
        assert!(
            out.contains(
                "| swarm max land pool in use | - | 1, 1 | 4, 4 | - | report only (not judged) |"
            ),
            "{out}"
        );
        assert!(
            out.contains("0 failed, 0 inconclusive of 21 judged checks; 2 shown and not judged."),
            "{out}"
        );
    }

    #[test]
    fn a_failed_work_check_says_what_to_do_about_intended_work() {
        let at = &TYPICAL[0];
        let rows = judge_readings(at, |c, a, b| {
            if c.name == "swarm statements per land" {
                (a, b.map(|x| x * 1.3))
            } else {
                (a, b)
            }
        });
        assert_eq!(failed(&rows), vec!["swarm statements per land"]);
        let out = render(&rows);
        assert!(
            out.contains("More work per land (swarm statements per land)"),
            "{out}"
        );
        assert!(out.contains("does more work on purpose"), "{out}");
        let quiet = render(&judge_readings(at, |_, a, b| (a, b)));
        assert!(!quiet.contains("More work per land"), "{quiet}");
    }

    /// A server without a metric writes null with `metrics_unread` false
    /// (or absent, in older results): its check is skipped. A run whose
    /// pages could not be read fails, on either side.
    #[test]
    fn a_failed_scrape_fails_and_a_missing_metric_is_skipped() {
        use serde_json::json;
        let c = check("swarm statements per land");
        let read = json!({ "statements_per_land": null, "metrics_unread": false });
        let old = json!({ "statements_per_land": null });
        let failed = json!({ "statements_per_land": null, "metrics_unread": true });
        let b = json!({ "statements_per_land": 30.0, "metrics_unread": false });
        let rows = judge_all(|k| {
            if k.name == c.name {
                let a = [&read, &old].map(|r| value(r, c.source)).to_vec();
                [vec![], a, vec![value(&b, c.source); 2]]
            } else {
                [vec![], vec![Some(1.0); 2], vec![Some(1.0); 2]]
            }
        });
        let row = rows.iter().find(|r| r.check.name == c.name).unwrap();
        assert_eq!(row.verdict, Verdict::Skipped, "a base without the metric");
        let dirs = [PathBuf::from("a1"), PathBuf::from("a2")];
        let runs = |swarm: [&Value; 2]| (vec![json!([{}]); 2], swarm.map(Value::clone).to_vec());
        assert!(unread_runs("A", &dirs, &runs([&read, &old])).is_empty());
        assert_eq!(
            unread_runs("A", &dirs, &runs([&read, &failed])),
            ["A run a2: swarm.json could not read the servers' metrics pages, so its counts are unknown"]
        );
        let bench = (
            vec![json!([{ "metrics_unread": true }]), json!([{}])],
            vec![b.clone(), b.clone()],
        );
        let lines = unread_runs("B", &dirs, &bench);
        assert_eq!(lines.len(), 1);
        assert!(lines[0].starts_with("B run a1: land.json"), "{lines:?}");
        assert!(fail_unread(&[]).is_ok());
    }

    #[test]
    fn the_warm_up_is_shown_and_not_judged() {
        let rows = judge_all(|_| {
            [
                vec![Some(1000.0)],
                vec![Some(10.0), Some(10.0)],
                vec![Some(10.0), Some(10.0)],
            ]
        });
        assert!(failed(&rows).is_empty());
        let out = render(&rows);
        assert!(
            out.contains("| swarm 409s | 1000 | 10, 10 | 10, 10 |"),
            "{out}"
        );
    }

    /// Every check with a rule of this shape, with its parameters.
    fn checks_where<T>(f: impl Fn(Rule) -> Option<T>) -> Vec<(&'static str, T)> {
        let found: Vec<_> = CHECKS
            .iter()
            .filter_map(|c| f(c.rule).map(|t| (c.name, t)))
            .collect();
        assert!(!found.is_empty());
        found
    }

    #[test]
    fn counts_fail_only_when_every_b_run_exceeds_the_allowance() {
        let counts = checks_where(|r| match r {
            Rule::Count { factor, slack } => Some((factor, slack)),
            _ => None,
        });
        for (name, (factor, slack)) in counts {
            let rule = check(name).rule;
            let allow = factor * 3.0 + slack;
            let a = [3.0, 3.0];
            assert_eq!(
                judge(rule, &a, &[allow, allow + 1.0]).0,
                Verdict::Pass,
                "{name}"
            );
            assert_eq!(
                judge(rule, &a, &[allow + 1.0, 900.0 + allow]).0,
                Verdict::Fail,
                "{name}"
            );
            assert_eq!(
                judge(rule, &a, &[0.0, 900.0 + allow]).0,
                Verdict::Pass,
                "{name}"
            );
            // The A runs themselves differ by more than the allowance.
            let wide = [0.0, slack + 1.0];
            let over = factor * (slack + 1.0) + slack + 1.0;
            assert_eq!(
                judge(rule, &wide, &[over, over]).0,
                Verdict::Inconclusive,
                "{name}"
            );
        }
        // The #253 swarm: no refusals before, thousands after.
        assert_eq!(
            judge(
                check("swarm lands not admitted").rule,
                &[0.0, 0.0],
                &[13_247.0, 12_000.0]
            )
            .0,
            Verdict::Fail
        );
    }

    #[test]
    fn ratios_fail_past_their_limit_and_a_noisy_a_pair_is_inconclusive() {
        let above = checks_where(|r| match r {
            Rule::RatioAbove(m) => Some(m),
            _ => None,
        });
        for (name, m) in above {
            let rule = check(name).rule;
            let a = [100.0, 100.0];
            let past = [100.0 * (m + 0.05); 2];
            assert_eq!(
                judge(rule, &a, &[100.0 * (m - 0.05); 2]).0,
                Verdict::Pass,
                "{name}"
            );
            assert_eq!(judge(rule, &a, &past).0, Verdict::Fail, "{name}");
            let noisy = [100.0, 100.0 * (m + 0.05)];
            let far = [100.0 * (m + 0.05) * m * 2.0; 2];
            assert_eq!(judge(rule, &noisy, &far).0, Verdict::Inconclusive, "{name}");
        }
        let below = checks_where(|r| match r {
            Rule::RatioBelow(m) => Some(m),
            _ => None,
        });
        for (name, m) in below {
            let rule = check(name).rule;
            let a = [100.0, 100.0];
            assert_eq!(
                judge(rule, &a, &[100.0 * (m + 0.05); 2]).0,
                Verdict::Pass,
                "{name}"
            );
            assert_eq!(
                judge(rule, &a, &[100.0 * (m - 0.05); 2]).0,
                Verdict::Fail,
                "{name}"
            );
            let noisy = [100.0, 100.0 * (m - 0.05)];
            assert_eq!(
                judge(rule, &noisy, &[10.0, 10.0]).0,
                Verdict::Inconclusive,
                "{name}"
            );
            // No lands at all is a collapse, even when A had none either.
            assert_eq!(
                judge(rule, &[0.0, 0.0], &[0.0, 0.0]).0,
                Verdict::Fail,
                "{name}"
            );
            assert_eq!(judge(rule, &noisy, &[0.0, 0.0]).0, Verdict::Fail, "{name}");
        }
    }

    #[test]
    fn zero_bases_compare_sanely() {
        let rule = check("swarm statements per land").rule;
        assert_eq!(judge(rule, &[0.0, 0.0], &[0.0, 0.0]).0, Verdict::Pass);
        assert_eq!(judge(rule, &[0.0, 0.0], &[1.0, 1.0]).0, Verdict::Fail);
    }

    /// Every check reported by both runs of each side as 10, except `name`.
    fn readings_except(name: &'static str, a: Vec<Option<f64>>, b: Vec<Option<f64>>) -> Vec<Row> {
        judge_all(move |c| {
            if c.name == name {
                [vec![], a.clone(), b.clone()]
            } else {
                [vec![], vec![Some(10.0); 2], vec![Some(10.0); 2]]
            }
        })
    }

    #[test]
    fn a_reading_missing_from_some_runs_fails() {
        let name = "land-bench land p99";
        for (a, b, shown) in [
            (
                vec![Some(50.0), Some(50.0)],
                vec![None, None],
                "reported by 0 of 2 B runs",
            ),
            (
                vec![Some(50.0), Some(50.0)],
                vec![Some(50.0), None],
                "reported by 1 of 2 B runs",
            ),
            (
                vec![Some(50.0), None],
                vec![Some(50.0), Some(50.0)],
                "reported by 1 of 2 A runs",
            ),
        ] {
            let rows = readings_except(name, a, b);
            assert_eq!(failed(&rows), vec![name]);
            let row = rows.iter().find(|r| r.check.name == name).unwrap();
            assert_eq!(row.shown, shown);
            assert!(render(&rows).contains("1 failed, 0 inconclusive of 21 judged checks"));
        }
    }

    #[test]
    fn a_reading_no_base_run_reports_is_skipped_and_named() {
        let name = "swarm land-pool statements per land";
        for b in [vec![Some(9.0), Some(9.0)], vec![None, None]] {
            let rows = readings_except(name, vec![None, None], b);
            assert!(failed(&rows).is_empty());
            let out = render(&rows);
            assert!(
                out.contains(
                    "0 failed, 0 inconclusive of 20 judged checks; 2 shown and not judged; \
                     1 skipped, not reported by the base: swarm land-pool statements per land."
                ),
                "{out}"
            );
        }
    }

    #[test]
    fn a_results_file_without_rows_is_refused() {
        for v in [
            serde_json::json!([]),
            serde_json::json!([{}]),
            serde_json::json!({}),
            serde_json::json!(null),
        ] {
            assert!(is_empty(&v), "{v}");
        }
        assert!(!is_empty(&serde_json::json!([{ "lands_per_s": 1.0 }])));
        assert!(!is_empty(&serde_json::json!({ "lands_per_s": 1.0 })));
        let dir = std::env::temp_dir().join(format!("leep-perf-compare-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(dir.join("land.json"), "[]").unwrap();
        let err = load(&dir, "land.json").unwrap_err().to_string();
        std::fs::remove_dir_all(&dir).unwrap();
        assert!(err.ends_with("land.json holds no results"), "{err}");
    }

    #[test]
    fn values_are_read_from_rows_and_nested_keys() {
        let land: Value = serde_json::json!([{ "lands_per_s": 12.5 }]);
        assert_eq!(value(&land, super::land(&["lands_per_s"])), Some(12.5));
        let swarm: Value = serde_json::json!({ "ops": { "land": { "p99_ms": 40.0 } } });
        assert_eq!(
            value(&swarm, super::swarm(&["ops", "land", "p99_ms"])),
            Some(40.0)
        );
        assert_eq!(value(&swarm, super::swarm(&["missing"])), None);
    }

    type Readings = [(&'static str, [f64; 2], [f64; 2])];

    /// The first pass over readings given as (check, A, B); checks not
    /// given read as missing everywhere (skipped).
    fn first_pass(readings: &Readings) -> Vec<Row> {
        judge_all(|c| match readings.iter().find(|r| r.0 == c.name) {
            Some(&(_, a, b)) => [vec![], a.map(Some).to_vec(), b.map(Some).to_vec()],
            None => [vec![], vec![None, None], vec![None, None]],
        })
    }

    /// The final pass, with `third` giving each check's third A and B.
    fn final_pass(
        readings: &Readings,
        third: impl Fn(&str, [f64; 2], [f64; 2]) -> (Option<f64>, Option<f64>),
    ) -> Vec<Row> {
        confirm(first_pass(readings), |c| {
            let &(_, a, b) = readings.iter().find(|r| r.0 == c.name).expect(c.name);
            let (a3, b3) = third(c.name, a, b);
            [
                vec![],
                vec![Some(a[0]), Some(a[1]), a3],
                vec![Some(b[0]), Some(b[1]), b3],
            ]
        })
    }

    fn verdicts(rows: &[Row], v: Verdict) -> Vec<&'static str> {
        rows.iter()
            .filter(|r| r.verdict == v)
            .map(|r| r.check.name)
            .collect()
    }

    /// The p99s of three CI attempts on main (27 December 2026) that failed
    /// on one check each, warm-up left out: runs 52077765891, 52083577342
    /// and 52056355806, all on runners whose A runs moved by 2 to 6 times.
    const SLOW_RUNNERS: [(&str, &str, &Readings); 3] = [
        (
            "83531244",
            "swarm sync p99",
            &[
                ("land-bench land p99", [152.7, 52.9], [70.7, 73.3]),
                ("land-bench create p99", [115.6, 44.5], [40.4, 60.3]),
                ("swarm land p99", [211.7, 231.4], [71.8, 247.1]),
                ("swarm create p99", [15.9, 23.7], [23.9, 16.9]),
                ("swarm sync p99", [3.1, 6.3], [64.9, 12.5]),
            ],
        ),
        (
            "70612413",
            "swarm sync p99",
            &[
                ("land-bench land p99", [325.2, 248.3], [183.7, 189.6]),
                ("land-bench create p99", [413.1, 228.4], [122.6, 128.4]),
                ("swarm land p99", [410.2, 207.3], [383.8, 296.1]),
                ("swarm create p99", [193.6, 29.0], [195.4, 296.1]),
                ("swarm sync p99", [75.8, 13.0], [142.1, 147.7]),
            ],
        ),
        (
            "cb26a55b",
            "swarm create p99",
            &[
                ("land-bench land p99", [68.4, 199.8], [116.3, 302.0]),
                ("land-bench create p99", [345.6, 109.5], [50.0, 245.8]),
                ("swarm land p99", [225.8, 45.3], [246.3, 209.6]),
                ("swarm create p99", [29.2, 7.3], [233.7, 124.1]),
                ("swarm sync p99", [3.2, 2.4], [230.7, 3.8]),
            ],
        ),
    ];

    #[test]
    fn a_p99_alarm_on_a_slow_runner_is_measured_again_before_it_fails() {
        for (head, alarmed, readings) in SLOW_RUNNERS {
            let first = first_pass(readings);
            assert_eq!(failed(&first), vec![alarmed], "{head}");
            assert!(measure_again(&first), "{head}");
            // A calm third pair: the A as its slower run, the B as quick.
            let calm = final_pass(readings, |_, a, _| {
                (Some(a[0].max(a[1])), Some(a[0].min(a[1])))
            });
            assert_eq!(failed(&calm), Vec::<&str>::new(), "{head}");
            assert_eq!(
                verdicts(&calm, Verdict::Unconfirmed),
                vec![alarmed],
                "{head}"
            );
            let out = render(&calm);
            assert!(
                out.contains("pass (alarm not confirmed by a third pair)"),
                "{out}"
            );
            // A third B just past the limit, against the largest of three A.
            let slow = final_pass(readings, |_, a, _| {
                let a3 = a[0].min(a[1]);
                (Some(a3), Some(1.5 * a[0].max(a[1]) + 0.1))
            });
            assert_eq!(failed(&slow), vec![alarmed], "{head}");
            let shown = &slow.iter().find(|r| r.check.name == alarmed).unwrap().shown;
            assert!(shown.ends_with("confirmed by a third pair"), "{shown}");
            // A slow third A run raises the bar for all three B runs.
            let slow_a = final_pass(readings, |_, a, b| {
                let top = b[0].max(b[1]);
                (Some(top), Some(1.5 * a[0].max(a[1]) + 0.1))
            });
            assert_eq!(failed(&slow_a), Vec::<&str>::new(), "{head}");
        }
    }

    #[test]
    fn a_three_times_slowdown_still_alarms_and_fails_with_a_third_pair_alike() {
        for at in TYPICAL {
            let slower = |c: &Check, b: [f64; 2]| match c.rule {
                Rule::EveryBAbove(_) => b.map(|x| x * 3.0),
                _ => b,
            };
            let rows = judge_readings(at, |c, a, b| (a, slower(c, b)));
            assert!(measure_again(&rows), "{}", at.head);
            let alarmed = failed(&rows);
            // The third pair repeats the first one's runs, B three times as
            // long: four runs per attempt are all the saved data holds.
            let fin = confirm(rows, |c| {
                let &(_, a, b) = at.readings.iter().find(|r| r.0 == c.name).unwrap();
                let b = slower(c, b);
                [
                    vec![],
                    vec![Some(a[0]), Some(a[1]), Some(a[0])],
                    vec![Some(b[0]), Some(b[1]), Some(b[0])],
                ]
            });
            assert_eq!(failed(&fin), alarmed, "{}", at.head);
        }
    }

    #[test]
    fn a_failed_count_or_work_check_fails_at_once_without_a_third_pair() {
        let (_, alarmed, readings) = SLOW_RUNNERS[0];
        let mut with_work: Vec<_> = readings.to_vec();
        with_work.push(("swarm statements per land", [30.0, 30.0], [40.0, 40.0]));
        let rows = first_pass(&with_work);
        assert_eq!(failed(&rows), vec!["swarm statements per land", alarmed]);
        assert!(!measure_again(&rows));
        let mut with_count: Vec<_> = readings.to_vec();
        with_count.push(("swarm 409s", [0.0, 0.0], [500.0, 600.0]));
        assert!(!measure_again(&first_pass(&with_count)));
        // A uniform slowdown fails lands/s too, so it needs no third pair.
        for at in TYPICAL {
            let rows = judge_readings(at, |c, a, b| match c.rule {
                Rule::EveryBAbove(_) => (a, b.map(|x| x * 3.0)),
                _ if c.name.ends_with("lands/s") => (a, b.map(|x| x / 3.0)),
                _ => (a, b),
            });
            assert!(!measure_again(&rows), "{}", at.head);
        }
        // Nothing failed: nothing to measure again.
        assert!(!measure_again(&judge_readings(&TYPICAL[0], |_, a, b| (
            a, b
        ))));
    }

    #[test]
    fn a_p99_missing_from_a_first_run_fails_at_once() {
        let (_, alarmed, readings) = SLOW_RUNNERS[0];
        let rows = judge_all(|c| match readings.iter().find(|r| r.0 == c.name) {
            Some(&(name, a, b)) if name == alarmed => {
                [vec![], vec![Some(a[0]), None], b.map(Some).to_vec()]
            }
            Some(&(_, a, b)) => [vec![], a.map(Some).to_vec(), b.map(Some).to_vec()],
            None => [vec![], vec![None, None], vec![None, None]],
        });
        assert_eq!(failed(&rows), vec![alarmed]);
        assert!(
            !measure_again(&rows),
            "a missing value asked for a third pair"
        );
        // Beside a real alarm too: the job fails now, with no extra pair.
        let other = "land-bench land p99";
        let rows = judge_all(|c| match readings.iter().find(|r| r.0 == c.name) {
            Some(&(name, a, _)) if name == other => {
                [vec![], a.map(Some).to_vec(), vec![Some(1e6), None]]
            }
            Some(&(_, a, b)) => [vec![], a.map(Some).to_vec(), b.map(Some).to_vec()],
            None => [vec![], vec![None, None], vec![None, None]],
        });
        assert_eq!(failed(&rows), vec![other, alarmed]);
        assert!(!measure_again(&rows));
    }

    #[test]
    fn a_value_missing_from_the_third_pair_fails() {
        for (head, alarmed, readings) in SLOW_RUNNERS {
            for third in [(None, Some(1.0)), (Some(1.0), None)] {
                let rows = final_pass(readings, |_, _, _| third);
                assert_eq!(failed(&rows), vec![alarmed], "{head}");
                let shown = &rows.iter().find(|r| r.check.name == alarmed).unwrap().shown;
                assert!(shown.starts_with("reported by 2 of 3"), "{head}: {shown}");
            }
        }
    }

    #[test]
    fn the_final_pass_judges_only_the_alarmed_checks() {
        let (head, alarmed, readings) = SLOW_RUNNERS[0];
        // A third pair that would fail every p99 on its own reading.
        let rows = final_pass(readings, |_, a, _| (Some(a[0]), Some(1e6)));
        assert_eq!(failed(&rows), vec![alarmed], "{head}");
        for r in &rows {
            if r.check.name != alarmed && !matches!(r.verdict, Verdict::Skipped | Verdict::Reported)
            {
                assert_eq!(r.a.len(), 2, "{}: kept from the first pass", r.check.name);
            }
        }
    }

    #[test]
    fn a_first_pass_alarm_is_shown_as_such() {
        let (_, alarmed, readings) = SLOW_RUNNERS[1];
        let mut rows = first_pass(readings);
        for r in rows.iter_mut().filter(|r| r.verdict == Verdict::Fail) {
            r.verdict = Verdict::Alarm;
        }
        let out = render(&rows);
        assert!(
            out.contains(&format!("| {alarmed} |"))
                && out.contains("alarm: measuring a third pair"),
            "{out}"
        );
        assert!(out.contains("0 failed,"), "{out}");
    }
}
