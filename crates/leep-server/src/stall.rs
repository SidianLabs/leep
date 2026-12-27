//! Whether the server stood still, and which part of it. Two clocks tick
//! at [`TICK`]: a task on the async runtime and a plain OS thread. How late
//! each tick comes is a histogram, and a stall of [`STALL`] or more is one
//! WARN line, written once it is over. Only the runtime late: its workers
//! were blocked while the process ran. Both late: the process or the whole
//! machine was stopped. This only shows that it happened, not why; the
//! figures in the line are what to look at next.

use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant};

/// How often both clocks tick. A tick costs a timer wake on the runtime and
/// a `nanosleep` on the thread, each a few microseconds, so ten a second is
/// far below what a server's CPU use can show, and still sees a stall of a
/// second well.
pub const TICK: Duration = Duration::from_millis(100);
/// A stall at least this long is logged.
pub const STALL: Duration = Duration::from_secs(1);
/// The thread's ticks the runtime has not yet recorded: 102 s of them.
const RING: usize = 1024;
/// What the runtime waits after a stall before it reads the thread's
/// figures, so a thread that was stopped too has woken and said so.
const SETTLE: Duration = Duration::from_millis(300);

/// Which part stood still.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Late {
    /// The runtime was late and the thread was not: the runtime's workers
    /// were blocked.
    Runtime,
    /// Both were late: the process or the machine was stopped.
    Process,
    /// The thread was late and the runtime was not: the machine gave the
    /// process too little CPU.
    Thread,
}

impl Late {
    pub fn label(self) -> &'static str {
        match self {
            Late::Runtime => "runtime",
            Late::Process => "process",
            Late::Thread => "thread",
        }
    }
}

/// What the runtime saw late by `runtime_late`, when the thread was late
/// by at most `thread_late` over the same time. The thread counts as late
/// with the runtime when it was late for half as long at least, so a short
/// hiccup of the thread within a long block of the runtime does not.
pub fn classify(runtime_late: Duration, thread_late: Duration) -> Option<Late> {
    if runtime_late >= STALL {
        Some(if thread_late * 2 >= runtime_late {
            Late::Process
        } else {
            Late::Runtime
        })
    } else if thread_late >= STALL {
        Some(Late::Thread)
    } else {
        None
    }
}

/// What the two clocks share. The thread writes only atomics.
struct Shared {
    epoch: Instant,
    /// Nanoseconds from `epoch` to the runtime's last tick.
    runtime_tick: AtomicU64,
    /// The thread's largest lateness, in nanoseconds, since the runtime
    /// last took it.
    thread_late: AtomicU64,
    /// The longest the thread saw the runtime miss its ticks, in
    /// nanoseconds, since the runtime last took it.
    runtime_silent: AtomicU64,
    /// The lateness of each of the thread's ticks, in nanoseconds, for the
    /// runtime to record: the thread does not touch the metrics recorder,
    /// which allocates and locks.
    ring: [AtomicU64; RING],
    /// Ticks the thread has written to `ring`.
    written: AtomicU64,
}

fn nanos(d: Duration) -> u64 {
    u64::try_from(d.as_nanos()).unwrap_or(u64::MAX)
}

/// Start both clocks, for the life of the runtime it is called on. The
/// thread ends after the runtime's task is gone.
pub fn spawn_stall_watch() {
    describe();
    let shared = Arc::new(Shared {
        epoch: Instant::now(),
        runtime_tick: AtomicU64::new(0),
        thread_late: AtomicU64::new(0),
        runtime_silent: AtomicU64::new(0),
        ring: std::array::from_fn(|_| AtomicU64::new(0)),
        written: AtomicU64::new(0),
    });
    let thread = shared.clone();
    let started = std::thread::Builder::new()
        .name("leep-stall-watch".into())
        .spawn(move || watch_thread(&thread));
    if let Err(e) = started {
        tracing::warn!(error = %e, "could not start the stall watch thread; only the runtime is watched");
    }
    tokio::spawn(watch_runtime(shared));
}

fn describe() {
    for late in [Late::Runtime, Late::Process, Late::Thread] {
        metrics::counter!("leep_stalls_total", "late" => late.label()).increment(0);
    }
}

/// The plain thread's loop. It allocates nothing and takes no lock, so a
/// runtime or an allocator that is stuck cannot hold it up: only the
/// process being stopped can.
fn watch_thread(s: &Arc<Shared>) {
    let mut due = Instant::now() + TICK;
    // The runtime's task holds the other reference while it runs.
    while Arc::strong_count(s) > 1 {
        let now = Instant::now();
        if due > now {
            std::thread::sleep(due - now);
        }
        let now = Instant::now();
        let late = nanos(now.saturating_duration_since(due));
        s.thread_late.fetch_max(late, Ordering::Relaxed);
        // Only a thread that ran on time saw the runtime stand still; one
        // that was stopped too wakes before the runtime has ticked again.
        if late < nanos(TICK) {
            let since_tick = nanos(now.saturating_duration_since(s.epoch))
                .saturating_sub(s.runtime_tick.load(Ordering::Relaxed));
            s.runtime_silent
                .fetch_max(since_tick.saturating_sub(nanos(TICK)), Ordering::Relaxed);
        }
        let n = s.written.load(Ordering::Relaxed);
        s.ring[(n % RING as u64) as usize].store(late, Ordering::Relaxed);
        s.written.store(n + 1, Ordering::Release);
        due = now + TICK;
    }
}

async fn watch_runtime(s: Arc<Shared>) {
    let runtime = metrics::histogram!("leep_tick_lateness_seconds", "clock" => "runtime");
    let thread = metrics::histogram!("leep_tick_lateness_seconds", "clock" => "thread");
    let mut read = 0u64;
    let mut due = Instant::now() + TICK;
    loop {
        tokio::time::sleep_until(due.into()).await;
        let now = Instant::now();
        let late = now.saturating_duration_since(due);
        s.runtime_tick.store(
            nanos(now.saturating_duration_since(s.epoch)),
            Ordering::Relaxed,
        );
        runtime.record(late.as_secs_f64());
        if late >= STALL {
            // A process that was stopped wakes its threads together; give
            // the thread time to say it was late too, ticking meanwhile so
            // it does not count the wait as the runtime standing still.
            let settled = Instant::now() + SETTLE;
            while Instant::now() < settled {
                tokio::time::sleep(TICK).await;
                s.runtime_tick.store(
                    nanos(Instant::now().saturating_duration_since(s.epoch)),
                    Ordering::Relaxed,
                );
            }
        }
        let thread_late = Duration::from_nanos(s.thread_late.swap(0, Ordering::Relaxed));
        let silent = Duration::from_nanos(s.runtime_silent.swap(0, Ordering::Relaxed));
        if let Some(kind) = classify(late, thread_late) {
            report(kind, late, thread_late, silent).await;
        }
        // The thread's ticks since the last round; past the ring's length
        // the oldest are lost, which a stall of the runtime that long
        // already says.
        let written = s.written.load(Ordering::Acquire);
        for n in read.max(written.saturating_sub(RING as u64))..written {
            let ns = s.ring[(n % RING as u64) as usize].load(Ordering::Relaxed);
            thread.record(Duration::from_nanos(ns).as_secs_f64());
        }
        read = written;
        due = Instant::now() + TICK;
    }
}

/// Seconds, to the millisecond, for the log line.
fn secs(d: Duration) -> f64 {
    (d.as_secs_f64() * 1e3).round() / 1e3
}

/// Microseconds: a trim or a `mallinfo2` is often shorter than a
/// millisecond.
fn micros(d: Duration) -> u64 {
    u64::try_from(d.as_micros()).unwrap_or(u64::MAX)
}

async fn report(kind: Late, runtime_late: Duration, thread_late: Duration, silent: Duration) {
    metrics::counter!("leep_stalls_total", "late" => kind.label()).increment(1);
    // mallinfo2 walks the arenas under their locks: not on a worker.
    let f = tokio::task::spawn_blocking(crate::observe::memory_figures)
        .await
        .unwrap_or_default();
    let ago = |at: Option<Duration>| at.map(secs);
    let took = |at: Option<Duration>| at.map(micros);
    let stall = match kind {
        Late::Thread => thread_late,
        _ => runtime_late,
    };
    let message = match kind {
        Late::Runtime => format!(
            "the async runtime stood still for {:.1} s while a plain thread of the process ran: \
             its workers were blocked (a task that does not yield, or blocking work on a worker)",
            stall.as_secs_f64()
        ),
        Late::Process => format!(
            "the whole process stood still for {:.1} s, the async runtime and a plain thread \
             alike: the process or the machine was stopped (a laptop or VM that was suspended \
             or paused looks the same)",
            stall.as_secs_f64()
        ),
        Late::Thread => format!(
            "a plain thread of the process was {:.1} s late while the async runtime was not: \
             the machine gave the process too little CPU",
            stall.as_secs_f64()
        ),
    };
    tracing::warn!(
        late = kind.label(),
        stall_s = secs(stall),
        runtime_late_s = secs(runtime_late),
        thread_late_s = secs(thread_late),
        runtime_silent_seen_by_thread_s = secs(silent),
        resident_bytes = f.resident,
        malloc_used_bytes = f.malloc_used,
        malloc_free_bytes = f.malloc_free,
        last_trim_ago_s = ago(f.last_trim.map(|t| t.ago)),
        last_trim_us = took(f.last_trim.map(|t| t.took)),
        last_malloc_info_ago_s = ago(f.last_info.map(|t| t.ago)),
        last_malloc_info_us = took(f.last_info.map(|t| t.took)),
        "{message}"
    );
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_stall_is_named_by_which_clock_was_late() {
        let s = Duration::from_secs;
        let ms = Duration::from_millis;
        assert_eq!(classify(ms(900), ms(900)), None);
        assert_eq!(classify(s(60), ms(2)), Some(Late::Runtime));
        assert_eq!(classify(s(60), ms(1_500)), Some(Late::Runtime));
        assert_eq!(classify(s(60), s(30)), Some(Late::Process));
        assert_eq!(classify(s(60), s(60)), Some(Late::Process));
        assert_eq!(classify(ms(200), ms(1_200)), Some(Late::Thread));
    }
}
