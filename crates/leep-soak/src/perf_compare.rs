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
//! Exits 1 if any check failed, else 0; writes a Markdown table to stdout
//! and, when `GITHUB_STEP_SUMMARY` is set, to that file too.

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
}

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
}

/// Judge every check over the readings `get` gives for it: the warm-up
/// run's, the A runs' and the B runs' values, in run order. A value only
/// some A or B runs report reads as missing everywhere.
fn judge_all(get: impl Fn(&Check) -> [Vec<Option<f64>>; 3]) -> Vec<Row> {
    CHECKS
        .iter()
        .map(|c| {
            let [w, a, b] = get(c);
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
            Row {
                check: c,
                warmup: w.into_iter().flatten().collect(),
                a: a.into_iter().flatten().collect(),
                b: b.into_iter().flatten().collect(),
                verdict,
                shown,
            }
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
    let warm: Vec<PathBuf> = args.warmup.iter().cloned().collect();
    let runs = |dirs: &[PathBuf]| -> Result<(Vec<Value>, Vec<Value>)> {
        Ok((read(dirs, "land.json")?, read(dirs, "swarm.json")?))
    };
    let (w, a, b) = (runs(&warm)?, runs(&args.a)?, runs(&args.b)?);
    let rows = judge_all(|c| {
        let pick = |(land, swarm): &(Vec<Value>, Vec<Value>)| {
            let runs = if c.source.file == "land.json" {
                land
            } else {
                swarm
            };
            runs.iter().map(|r| value(r, c.source)).collect()
        };
        [pick(&w), pick(&a), pick(&b)]
    });
    let out = render(&rows);
    print!("{out}");
    if let Ok(path) = std::env::var("GITHUB_STEP_SUMMARY") {
        let mut summary = std::fs::read_to_string(&path).unwrap_or_default();
        summary.push_str("## Ratio bench\n\n");
        summary.push_str(&out);
        std::fs::write(&path, summary)?;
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
}
