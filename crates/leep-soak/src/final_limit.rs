//! How long each final step may run. `verify --full` reads every changeset
//! the run wrote, so its time grows with the history: a fixed limit either
//! fails a long run on time alone or lets a hung step hold a short one for
//! as long. Unless `--final-step-timeout` is given, the limit is worked out
//! from the number of changesets in the store when the swarm stops.

use std::time::Duration;

use anyhow::{Context, Result};
use sqlx::Connection;

use crate::util::fmt_secs;

/// `verify --full --rehash` per changeset of a nearly empty store, and
/// what each 1,000 changesets already in it add to that: the time grows a
/// little faster than the count. Fitted to two soak stores on 8 vCPUs
/// with the default blame budget (docs/PERFORMANCE.md, "A soak store"):
/// 165 s for 6,551 changesets (25.2 ms each) and 588 s for 19,532 (30.1 ms).
/// Verify is the slowest final step and the one that grows with history.
pub const MS_PER_CHANGESET: f64 = 22.75;
pub const MS_PER_CHANGESET_PER_1000: f64 = 0.377;
/// A step fails at this many times its expected time: room for a runner
/// half as fast as the measuring one and a busy disk, and still a fail for
/// a verify that has become several times slower.
pub const FACTOR: f64 = 4.0;
/// No step's limit is shorter: below it a store is too small for its
/// count to say much, and a hung step is caught all the same.
pub const FLOOR: Duration = Duration::from_secs(10 * 60);
/// The limit when the store could not be counted (an outside server, or the
/// count failed): the fixed limit the soak had before.
pub const UNCOUNTED: Duration = Duration::from_secs(20 * 60);

/// What the final steps are bounded by, and where it came from.
#[derive(Debug, Clone, PartialEq)]
pub struct FinalLimit {
    pub limit: Duration,
    /// Changesets in the store when the swarm stopped, when counted.
    pub changesets: Option<u64>,
    /// `given` (`--final-step-timeout`), `changesets`, or `uncounted`.
    pub from: &'static str,
}

/// The expected time of `verify --full --rehash` over `changesets`.
pub fn expected(changesets: u64) -> Duration {
    let n = changesets as f64;
    let ms_each = MS_PER_CHANGESET + MS_PER_CHANGESET_PER_1000 * n / 1000.0;
    Duration::from_secs_f64(n * ms_each / 1000.0)
}

/// The limit for a store of `changesets`.
pub fn limit_for(changesets: u64) -> Duration {
    expected(changesets).mul_f64(FACTOR).max(FLOOR)
}

/// An explicit `--final-step-timeout` wins; otherwise the count decides,
/// and without one the old fixed limit.
pub fn choose(given: Option<Duration>, count: Option<u64>) -> FinalLimit {
    match (given, count) {
        (Some(limit), changesets) => FinalLimit {
            limit,
            changesets,
            from: "given",
        },
        (None, Some(n)) => FinalLimit {
            limit: limit_for(n),
            changesets: Some(n),
            from: "changesets",
        },
        (None, None) => FinalLimit {
            limit: UNCOUNTED,
            changesets: None,
            from: "uncounted",
        },
    }
}

/// What the log says before the final steps: the count, and each step's
/// limit, with the expected time of the verifies.
pub fn plan(l: &FinalLimit, steps: &[&str]) -> Vec<String> {
    let limit = fmt_secs(l.limit);
    let mut out = vec![match (l.from, l.changesets) {
        ("changesets", Some(n)) => format!(
            "final steps: {n} changesets in the store; each step may take {FACTOR} times the expected verify, at least {}: {limit}",
            fmt_secs(FLOOR)
        ),
        ("given", Some(n)) => {
            format!("final steps: {n} changesets in the store; each step may take {limit} (--final-step-timeout)")
        }
        ("given", None) => format!("final steps: each step may take {limit} (--final-step-timeout)"),
        _ => format!("final steps: the changesets were not counted; each step may take {limit}"),
    }];
    for step in steps {
        out.push(match l.changesets {
            Some(n) if step.contains("verify") => format!(
                "  {step}: expected {}, limit {limit}",
                fmt_secs(expected(n))
            ),
            _ => format!("  {step}: limit {limit}"),
        });
    }
    out
}

/// The rows of the `changesets` table of the metadata store at `meta`
/// (`postgres://` or `sqlite://`), within 30 seconds.
pub async fn count_changesets(meta: &str) -> Result<u64> {
    let count = async {
        let n: i64 = if meta.starts_with("postgres") {
            let mut c = sqlx::PgConnection::connect(meta).await?;
            sqlx::query_scalar("SELECT count(*) FROM changesets")
                .fetch_one(&mut c)
                .await?
        } else {
            let mut c = sqlx::SqliteConnection::connect(meta).await?;
            sqlx::query_scalar("SELECT count(*) FROM changesets")
                .fetch_one(&mut c)
                .await?
        };
        Ok::<_, sqlx::Error>(n)
    };
    let n = tokio::time::timeout(Duration::from_secs(30), count)
        .await
        .map_err(|_| anyhow::anyhow!("no count within 30s"))?
        .context("counting changesets")?;
    Ok(u64::try_from(n).unwrap_or(0))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_given_limit_wins() {
        let l = choose(Some(Duration::from_secs(7)), Some(1_000_000));
        assert_eq!(l.limit, Duration::from_secs(7));
        assert_eq!((l.changesets, l.from), (Some(1_000_000), "given"));
    }

    #[test]
    fn without_a_count_the_limit_is_the_old_fixed_one() {
        let l = choose(None, None);
        assert_eq!((l.limit, l.from), (UNCOUNTED, "uncounted"));
    }

    #[test]
    fn the_limit_grows_with_the_changesets() {
        assert_eq!(limit_for(0), FLOOR);
        assert_eq!(choose(None, Some(500)).limit, FLOOR);
        // The floor decides up to about 6,000 changesets.
        assert_eq!(limit_for(5_900), FLOOR);
        assert!(limit_for(6_100) > FLOOR);
        let (a, b, c) = (limit_for(20_000), limit_for(40_000), limit_for(80_000));
        assert!(a > FLOOR && b > a && c > b, "{a:?} {b:?} {c:?}");
        // A little faster than the count: each doubling more than doubles it.
        assert!(b > a * 2 && c > b * 2, "{a:?} {b:?} {c:?}");
    }

    #[test]
    fn the_plan_names_the_count_and_each_steps_limit() {
        let steps = [
            "final check",
            "final verify",
            "verify of the restored stores",
        ];
        let lines = plan(&choose(None, Some(6551)), &steps);
        assert_eq!(
            lines,
            [
                "final steps: 6551 changesets in the store; each step may take 4 times the expected verify, at least 10m 0s: 11m 1s",
                "  final check: limit 11m 1s",
                "  final verify: expected 2m 45s, limit 11m 1s",
                "  verify of the restored stores: expected 2m 45s, limit 11m 1s",
            ]
        );
        let given = plan(
            &choose(Some(Duration::from_secs(60)), Some(10)),
            &steps[..1],
        );
        assert_eq!(given[0], "final steps: 10 changesets in the store; each step may take 1m 0s (--final-step-timeout)");
        let none = plan(&choose(None, None), &[]);
        assert_eq!(
            none,
            ["final steps: the changesets were not counted; each step may take 20m 0s"]
        );
    }

    /// The measured runs (docs/PERFORMANCE.md): each passes at twice its
    /// measured time and fails at `FACTOR` times it, give or take the 10%
    /// that one machine differs from another.
    #[test]
    fn a_verify_much_slower_than_measured_fails() {
        for (changesets, secs) in MEASURED {
            let limit = limit_for(*changesets);
            let measured = Duration::from_secs_f64(*secs);
            assert!(
                measured * 2 < limit,
                "{changesets}: {measured:?} x2 vs {limit:?}"
            );
            // The floor only matters below it: a larger store fails at
            // FACTOR times what it is expected to take.
            if limit > FLOOR {
                let slower = measured.mul_f64(FACTOR * 1.15);
                assert!(slower > limit, "{changesets}: {slower:?} vs {limit:?}");
            }
        }
    }

    /// (changesets, seconds) of `verify --full --rehash` with the default
    /// blame budget on 8 vCPUs, from docs/PERFORMANCE.md: the two the
    /// formula is fitted to, and one from another machine.
    const MEASURED: &[(u64, f64)] = &[(6_551, 165.24), (13_148, 332.0), (19_532, 588.22)];
}
