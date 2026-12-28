//! Derived segments in the server (ADR 0104, 0105): a compactor pass every
//! `--derived-segments-interval`, under a store-wide lease so one server at
//! a time runs it, in the index lane (ADR 0073), so it draws on the index
//! connections and never on the land path's, and on a blocking thread, so
//! no part of it holds up a request ([`Passes`]).

use std::future::Future;
use std::panic::AssertUnwindSafe;
use std::time::Duration;

use futures_util::FutureExt;

use leep_core::lane::{scope, Lane};
use leep_derive::derived_segments::{
    compact_pass, CompactOptions, CompactState, Features, Mode, PassReport, FAMILIES,
};
use leep_derive::gc_lease::GC_LEASE_TTL;
use leep_derive::Repo;

/// The rest after a pass that left work, instead of the interval: long
/// enough for `repair` waiting on the lease to take it.
const MORE_DELAY: Duration = Duration::from_secs(5);

/// The first wait before passes start again after a panic: twice the GC
/// lease's lifetime. A restarted pass takes back the lease the panicked
/// one held without waiting (gc_lease.rs), so whatever the panicked pass
/// had sent, a renewal too, is over well before the next one deletes
/// anything.
pub const RESTART_FIRST: Duration = Duration::from_secs(2 * GC_LEASE_TTL.as_secs());

/// The longest wait before passes start again after a panic, however many
/// panicked since the last pass that completed ([`Schedule::restart`]).
const RESTART_MOST: Duration = Duration::from_secs(3600);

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
    /// The wait before passes start again after one panicked, doubled for
    /// each that panicked since the last pass that completed, up to an
    /// hour: a store whose damage panics every pass is not met in a tight
    /// loop.
    pub restart: Duration,
}

impl Default for Schedule {
    fn default() -> Self {
        Schedule {
            interval: Duration::from_secs(300),
            first: Duration::from_secs(120),
            jitter: Duration::from_secs(60),
            pass: CompactOptions::default(),
            feature: None,
            restart: RESTART_FIRST,
        }
    }
}

/// Register the task's metrics at zero, so dashboards see them at once.
fn describe() {
    for outcome in ["ok", "busy", "error", "panic"] {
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

/// The running task. Dropping it stops the passes at their next await
/// without waiting for them; a server that ends calls [`Passes::stop`],
/// which waits.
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

/// The wait after the `panics`th pass since the last pass that completed
/// panicked: `first`, doubled for each before it, at most [`RESTART_MOST`]
/// (or `first`, if longer).
fn restart_wait(first: Duration, panics: u32) -> Duration {
    let doubled = 1u32
        .checked_shl(panics.saturating_sub(1))
        .unwrap_or(u32::MAX);
    first.saturating_mul(doubled).min(RESTART_MOST.max(first))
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
        let mut panics = 0u32;
        loop {
            let started = std::time::Instant::now();
            let mut more = false;
            let pass = compact_pass(&repo, &schedule.pass, &mut state, schedule.feature.as_ref());
            match AssertUnwindSafe(pass).catch_unwind().await {
                Ok(Ok(r)) => {
                    // `None`: another server held the lease; no pass ran.
                    if r.is_some() {
                        panics = 0;
                    }
                    more = r.as_ref().is_some_and(|r| r.more);
                    record(&r, started.elapsed())
                }
                Ok(Err(e)) => {
                    metrics::counter!("leep_derived_segment_passes_total", "outcome" => "error")
                        .increment(1);
                    tracing::warn!(error = %e, "derived segments pass failed; trying again later");
                }
                Err(_) => {
                    // The panic hook printed its message. What the pass held
                    // was dropped as it unwound; what it knew is started
                    // over.
                    state = CompactState::default();
                    panics = panics.saturating_add(1);
                    let wait = restart_wait(schedule.restart, panics);
                    metrics::counter!("leep_derived_segment_passes_total", "outcome" => "panic")
                        .increment(1);
                    tracing::error!(
                        panics_since_a_pass_completed = panics,
                        restart_in_s = wait.as_secs_f64(),
                        "derived segments pass panicked; passes start again after the wait"
                    );
                    tokio::time::sleep(wait).await;
                    continue;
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

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_wait_after_a_panic_doubles_up_to_an_hour() {
        assert_eq!(RESTART_FIRST, 2 * GC_LEASE_TTL);
        assert_eq!(Schedule::default().restart, RESTART_FIRST);
        let waits: Vec<u64> = (1..=7)
            .map(|n| restart_wait(RESTART_FIRST, n).as_secs())
            .collect();
        assert_eq!(waits, [120, 240, 480, 960, 1920, 3600, 3600]);
        assert_eq!(restart_wait(RESTART_FIRST, u32::MAX), RESTART_MOST);
        let long = Duration::from_secs(7200);
        assert_eq!(restart_wait(long, 3), long);
    }
}
