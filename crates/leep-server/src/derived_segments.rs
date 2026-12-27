//! Derived segments in the server (ADR 0104, 0105): a compactor pass every
//! `--derived-segments-interval`, under a store-wide lease so one server at
//! a time runs it, in the index lane (ADR 0073), so it draws on the index
//! connections and never on the land path's, and on a blocking thread, so
//! no part of it holds up a request ([`Passes`]).

use std::future::Future;
use std::time::Duration;

use leep_core::lane::{scope, Lane};
use leep_derive::derived_segments::{
    compact_pass, CompactOptions, CompactState, Features, Mode, PassReport, FAMILIES,
};
use leep_derive::Repo;

/// The rest after a pass that left work, instead of the interval: long
/// enough for `repair` waiting on the lease to take it.
const MORE_DELAY: Duration = Duration::from_secs(5);

/// When passes run, and what they do.
#[derive(Clone)]
pub struct Schedule {
    /// Time between two passes; the first runs after `first` plus up to
    /// `jitter`.
    pub interval: Duration,
    pub first: Duration,
    pub jitter: Duration,
    pub pass: CompactOptions,
    /// Records the store feature before mode `retire` deletes a row, and
    /// tells whether it is recorded.
    pub feature: Option<Features>,
}

impl Default for Schedule {
    fn default() -> Self {
        Schedule {
            interval: Duration::from_secs(300),
            first: Duration::from_secs(120),
            jitter: Duration::from_secs(60),
            pass: CompactOptions::default(),
            feature: None,
        }
    }
}

/// Register the task's metrics at zero, so dashboards see them at once.
fn describe() {
    for outcome in ["ok", "busy", "error"] {
        metrics::counter!("leep_derived_segment_passes_total", "outcome" => outcome).increment(0);
    }
    for fam in FAMILIES {
        let family = fam.name;
        for c in fam.columns {
            let kind = c.kind;
            metrics::counter!(
                "leep_derived_segment_mismatch_total",
                "kind" => kind, "family" => family
            )
            .increment(0);
            metrics::counter!(
                "leep_derived_segment_rows_retired_total",
                "kind" => kind, "family" => family
            )
            .increment(0);
        }
        for trigger in ["dead", "aged"] {
            metrics::counter!(
                "leep_derived_segment_expiries_total",
                "family" => family, "trigger" => trigger
            )
            .increment(0);
        }
        for place in ["row", "segment"] {
            metrics::counter!(
                "leep_derived_segment_filters_expired_total",
                "family" => family, "place" => place
            )
            .increment(0);
        }
        for reason in ["stale_walk", "ref_moved", "slow"] {
            metrics::counter!(
                "leep_derived_segment_filter_rounds_aborted_total",
                "family" => family, "reason" => reason
            )
            .increment(0);
        }
        metrics::counter!(
            "leep_derived_segment_filter_late_ref_moves_total",
            "family" => family
        )
        .increment(0);
        metrics::counter!(
            "leep_derived_segment_age_clock_resets_total",
            "family" => family
        )
        .increment(0);
        for what in ["manifest", "index", "segment", "missing"] {
            metrics::counter!(
                "leep_derived_segment_errors_total",
                "what" => what, "family" => family
            )
            .increment(0);
        }
    }
}

fn first_delay(s: &Schedule) -> Duration {
    let nanos = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |d| d.subsec_nanos());
    let seed = u64::from(nanos) ^ u64::from(std::process::id()).wrapping_mul(0x9E37_79B9);
    let jitter_ms = s.jitter.as_millis() as u64;
    let extra = if jitter_ms == 0 { 0 } else { seed % jitter_ms };
    s.first + Duration::from_millis(extra)
}

fn record(r: &Option<PassReport>, took: Duration) {
    let Some(r) = r else {
        metrics::counter!("leep_derived_segment_passes_total", "outcome" => "busy").increment(1);
        return;
    };
    metrics::counter!("leep_derived_segment_passes_total", "outcome" => "ok").increment(1);
    metrics::histogram!("leep_derived_segment_pass_seconds").record(took.as_secs_f64());
    for (family, f) in &r.families {
        let family = *family;
        metrics::gauge!("leep_derived_segments_live", "family" => family)
            .set(f.live_segments as f64);
        metrics::gauge!("leep_derived_segment_bytes", "family" => family).set(f.live_bytes as f64);
        metrics::gauge!("leep_derived_segment_unsealed_rows", "family" => family)
            .set(f.unsealed_rows as f64);
        if f.sealed_segments > 0
            || f.merges > 0
            || f.retired_rows > 0
            || f.dropped > 0
            || f.expired > 0
            || f.filter_rows_expired > 0
            || f.filter_values_expired > 0
            || f.filter_rounds_aborted > 0
        {
            tracing::info!(
                family,
                sealed_segments = f.sealed_segments,
                sealed_changesets = f.sealed_keys,
                merges = f.merges,
                expired = f.expired,
                dead_bytes = f.dead_bytes,
                filter_rows_expired = f.filter_rows_expired,
                filter_values_expired = f.filter_values_expired,
                filter_rounds_aborted = f.filter_rounds_aborted,
                filter_rounds_slow = f.filter_rounds_slow,
                filter_late_moves = f.filter_late_moves,
                retired_rows = f.retired_rows,
                mismatched = f.mismatched,
                dropped = f.dropped,
                live_segments = f.live_segments,
                live_bytes = f.live_bytes,
                seconds = took.as_secs_f64(),
                "derived segments pass (ADR 0104, 0105)"
            );
        }
    }
}

/// The running task. Dropping it stops the task at its next await.
#[must_use = "dropping it stops the passes"]
pub struct Passes {
    stop: tokio::sync::oneshot::Sender<()>,
    thread: tokio::task::JoinHandle<()>,
}

impl Passes {
    /// Drive `work` on a blocking thread instead of a runtime worker, where
    /// a long stretch without an await can stop every request: the worker
    /// that waits for the sockets wakes no other when it wakes with one
    /// task, so if that task is this one and the other workers sleep, nobody
    /// waits for the sockets until the stretch ends. A pass has such
    /// stretches that grow with the store (walks over every sealed key,
    /// decoding, and reading a page of rows from a database that answers as
    /// fast as they are read, which never uses up a task's budget), so all
    /// of it runs here rather than each of them giving way on its own.
    fn start(work: impl Future<Output = ()> + Send + 'static) -> Passes {
        let (stop, stopped) = tokio::sync::oneshot::channel::<()>();
        let runtime = tokio::runtime::Handle::current();
        let thread = tokio::task::spawn_blocking(move || {
            runtime.block_on(async move {
                tokio::select! {
                    biased;
                    _ = stopped => {}
                    () = work => {}
                }
            })
        });
        Passes { stop, thread }
    }

    /// Stop the task and wait until it has: the pass is dropped at its next
    /// await with what it holds (its lease lapses). A server does this before
    /// its runtime goes: a pass still running then meets timers and
    /// connections that fail at once, logs that it failed, and panics.
    pub async fn stop(self) {
        drop(self.stop);
        // A panic was reported when it happened.
        let _ = self.thread.await;
    }
}

/// Start the task. `None` for mode `off`.
#[must_use = "dropping it stops the passes"]
pub fn spawn(repo: Repo, schedule: Schedule) -> Option<Passes> {
    if schedule.pass.mode == Mode::Off {
        return None;
    }
    describe();
    Some(Passes::start(scope(Lane::Index, async move {
        tokio::time::sleep(first_delay(&schedule)).await;
        let mut state = CompactState::default();
        loop {
            let started = std::time::Instant::now();
            let mut more = false;
            match compact_pass(&repo, &schedule.pass, &mut state, schedule.feature.as_ref()).await {
                Ok(r) => {
                    more = r.as_ref().is_some_and(|r| r.more);
                    record(&r, started.elapsed())
                }
                Err(e) => {
                    metrics::counter!("leep_derived_segment_passes_total", "outcome" => "error")
                        .increment(1);
                    tracing::warn!(error = %e, "derived segments pass failed; trying again later");
                }
            }
            // A pass that stopped with work left (a backfill, a long
            // retirement) is followed soon, after giving the lease up.
            let rest = if more {
                MORE_DELAY.min(schedule.interval)
            } else {
                schedule.interval
            };
            tokio::time::sleep(rest).await;
        }
    })))
}
