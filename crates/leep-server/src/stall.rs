//! Whether the server stood still, and which part of it. Two clocks tick
//! at [`TICK`]: a task on the async runtime and a plain OS thread. How late
//! each tick comes is a histogram, and a stall of [`STALL`] or more is one
//! WARN line, written once it is over. Only the runtime late: no worker ran
//! its task while the process ran. Both late: the process or the whole
//! machine was stopped. This only shows that it happened, not why; the
//! figures in the line are what to look at next.

use std::collections::VecDeque;
use std::sync::atomic::{fence, AtomicU64, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant};

use crate::held::{Figures, Hold, Holds};

/// How often both clocks tick. A tick costs a timer wake on the runtime and
/// a `nanosleep` on the thread, each a few microseconds: about 1 ms of CPU a
/// second for both, and it still sees a stall of a second well.
pub const TICK: Duration = Duration::from_millis(100);
/// A stall at least this long is logged.
pub const STALL: Duration = Duration::from_secs(1);
/// The thread's ticks the runtime has not yet taken: 102 s of them.
const RING: usize = 1024;
/// How long a stall waits to be reported after the tick that found it, so
/// the other clock's late tick, if it was stopped too, is counted with it.
pub const SETTLE: Duration = Duration::from_millis(300);
/// Ended holds of a worker the runtime has not yet taken.
const HOLD_RING: usize = 64;
/// Stalls reported that a late tick of the other clock arriving after its
/// settle time is still matched against, so it is not reported again.
const REPORTED_KEPT: usize = 16;

/// Which part stood still.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Late {
    /// The runtime was late and the thread was not: no worker ran the
    /// runtime's clock while the process ran. Every worker was held, or the
    /// one driving timers and sockets was, while the others slept.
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

/// One stall, as it is reported. Times are from the watch's start.
#[derive(Clone, Debug, PartialEq)]
pub struct Stall {
    pub late: Late,
    /// From the first clock's missed tick to its late one.
    pub start: Duration,
    pub end: Duration,
    /// How late each clock's tick in it was, at most (zero: on time).
    pub runtime_late: Duration,
    pub thread_late: Duration,
    /// How long the thread, running on time, saw the runtime miss its ticks.
    pub runtime_silent: Duration,
}

impl Stall {
    /// How long it stood still, by the clock that was late.
    pub fn length(&self) -> Duration {
        match self.late {
            Late::Thread => self.thread_late,
            _ => self.runtime_late,
        }
    }
}

/// A stall found and not yet reported.
#[derive(Debug)]
struct Pending {
    start: Duration,
    end: Duration,
    runtime_late: Duration,
    thread_late: Duration,
    runtime_silent: Duration,
    report_at: Duration,
}

/// Turns both clocks' ticks into stalls, one each. A tick is fed as the time
/// it came and how late it was, so it covers `at - late .. at`. A late tick
/// opens a stall, or joins one it overlaps; a stall is reported [`SETTLE`]
/// after its last late tick, with the other clock's ticks over the same
/// time. Plain data, so the rules are tested without clocks.
#[derive(Debug, Default)]
pub struct Judge {
    pending: Vec<Pending>,
    /// The spans of the stalls reported last, newest at the back.
    reported: VecDeque<(Duration, Duration)>,
}

fn overlaps(a: (Duration, Duration), b: (Duration, Duration)) -> bool {
    a.0 < b.1 && b.0 < a.1
}

impl Judge {
    /// A tick of the runtime's clock; `silent` is how long the thread saw
    /// the runtime miss its ticks before it.
    pub fn runtime_tick(&mut self, at: Duration, late: Duration, silent: Duration) {
        let span = (at.saturating_sub(late), at);
        if let Some(p) = self.find(span) {
            p.runtime_late = p.runtime_late.max(late);
            p.runtime_silent = p.runtime_silent.max(silent);
            p.start = p.start.min(span.0);
            p.end = p.end.max(at);
            p.report_at = p.report_at.max(at + SETTLE);
        } else if late >= STALL && !self.was_reported(span) {
            self.pending.push(Pending {
                start: span.0,
                end: at,
                runtime_late: late,
                thread_late: Duration::ZERO,
                runtime_silent: silent,
                report_at: at + SETTLE,
            });
        }
    }

    /// A tick of the plain thread's clock. One late tick that overlaps a
    /// stall already reported is that stall, and is not reported again,
    /// though the report could not count it: when the thread wakes more
    /// than [`SETTLE`] after the runtime from a stop of the whole process,
    /// the line says `runtime` where it was `process`.
    pub fn thread_tick(&mut self, at: Duration, late: Duration) {
        let span = (at.saturating_sub(late), at);
        if let Some(p) = self.find(span) {
            p.thread_late = p.thread_late.max(late);
            p.start = p.start.min(span.0);
            p.end = p.end.max(at);
        } else if late >= STALL && !self.was_reported(span) {
            self.pending.push(Pending {
                start: span.0,
                end: at,
                runtime_late: Duration::ZERO,
                thread_late: late,
                runtime_silent: Duration::ZERO,
                report_at: at + SETTLE,
            });
        }
    }

    /// The stalls whose time to be reported has come by `now`, oldest first.
    pub fn due(&mut self, now: Duration) -> Vec<Stall> {
        let mut out = Vec::new();
        let mut i = 0;
        while i < self.pending.len() {
            if self.pending[i].report_at > now {
                i += 1;
                continue;
            }
            let p = self.pending.remove(i);
            if self.reported.len() == REPORTED_KEPT {
                self.reported.pop_front();
            }
            self.reported.push_back((p.start, p.end));
            if let Some(late) = classify(p.runtime_late, p.thread_late) {
                out.push(Stall {
                    late,
                    start: p.start,
                    end: p.end,
                    runtime_late: p.runtime_late,
                    thread_late: p.thread_late,
                    runtime_silent: p.runtime_silent,
                });
            }
        }
        out
    }

    fn find(&mut self, span: (Duration, Duration)) -> Option<&mut Pending> {
        self.pending
            .iter_mut()
            .find(|p| overlaps((p.start, p.end), span))
    }

    fn was_reported(&self, span: (Duration, Duration)) -> bool {
        self.reported.iter().any(|&r| overlaps(r, span))
    }
}

/// What the two clocks share. The thread writes only atomics.
struct Shared {
    epoch: Instant,
    /// Nanoseconds from `epoch` to the runtime's last tick.
    runtime_tick: AtomicU64,
    /// The longest the thread, on time, saw the runtime miss its ticks, in
    /// nanoseconds, since the runtime last took it.
    runtime_silent: AtomicU64,
    /// Each of the thread's ticks, when it came (nanoseconds from `epoch`)
    /// and how late, for the runtime to take: the thread does not touch the
    /// metrics recorder, which allocates and locks.
    ring_at: [AtomicU64; RING],
    ring_late: [AtomicU64; RING],
    /// Ticks the thread has written to the ring.
    written: AtomicU64,
    /// Holds of a worker that ended ([`crate::held`]), for the runtime to
    /// log: the worker, and its start and end in nanoseconds from `epoch`.
    hold_worker: [AtomicU64; HOLD_RING],
    hold_start: [AtomicU64; HOLD_RING],
    hold_end: [AtomicU64; HOLD_RING],
    holds_written: AtomicU64,
    /// The longest hold of a worker in progress, in nanoseconds.
    longest_hold: AtomicU64,
}

fn nanos(d: Duration) -> u64 {
    u64::try_from(d.as_nanos()).unwrap_or(u64::MAX)
}

/// Start both clocks, for the life of the runtime it is called on, and the
/// watch on its workers. The thread ends after the runtime's task is gone.
pub fn spawn_stall_watch() {
    describe();
    let shared = Arc::new(Shared {
        epoch: Instant::now(),
        runtime_tick: AtomicU64::new(0),
        runtime_silent: AtomicU64::new(0),
        ring_at: std::array::from_fn(|_| AtomicU64::new(0)),
        ring_late: std::array::from_fn(|_| AtomicU64::new(0)),
        written: AtomicU64::new(0),
        hold_worker: std::array::from_fn(|_| AtomicU64::new(0)),
        hold_start: std::array::from_fn(|_| AtomicU64::new(0)),
        hold_end: std::array::from_fn(|_| AtomicU64::new(0)),
        holds_written: AtomicU64::new(0),
        longest_hold: AtomicU64::new(0),
    });
    let thread = shared.clone();
    let metrics = tokio::runtime::Handle::current().metrics();
    let holds = Holds::new(metrics.num_workers());
    let started = std::thread::Builder::new()
        .name("leep-stall-watch".into())
        .spawn(move || watch_thread(&thread, &metrics, holds));
    if let Err(e) = started {
        tracing::warn!(error = %e, "could not start the stall watch thread; only the runtime is watched");
    }
    tokio::spawn(watch_runtime(shared));
}

fn describe() {
    for late in [Late::Runtime, Late::Process, Late::Thread] {
        metrics::counter!("leep_stalls_total", "late" => late.label()).increment(0);
    }
    metrics::counter!("leep_worker_holds_total").increment(0);
    metrics::gauge!("leep_worker_held_seconds").set(0.0);
}

/// The plain thread's loop. It allocates nothing and takes no lock, so a
/// runtime or an allocator that is stuck cannot hold it up: only the
/// process being stopped can. tokio's per-worker figures are atomic loads.
fn watch_thread(s: &Arc<Shared>, m: &tokio::runtime::RuntimeMetrics, mut holds: Holds) {
    let mut due = Instant::now() + TICK;
    // The runtime's task holds the other reference while it runs.
    while Arc::strong_count(s) > 1 {
        let now = Instant::now();
        if due > now {
            std::thread::sleep(due - now);
        }
        let now = Instant::now();
        let at = nanos(now.saturating_duration_since(s.epoch));
        let late = nanos(now.saturating_duration_since(due));
        // Only a thread that ran on time saw the runtime stand still; one
        // that was stopped too wakes before the runtime has ticked again.
        if late < nanos(TICK) {
            let since_tick = at.saturating_sub(s.runtime_tick.load(Ordering::Relaxed));
            s.runtime_silent
                .fetch_max(since_tick.saturating_sub(nanos(TICK)), Ordering::Relaxed);
        }
        let n = s.written.load(Ordering::Relaxed);
        let i = (n % RING as u64) as usize;
        // Pairs with the reader's acquire fence: a reader that sees this
        // slot's new data also sees `written` past its old index.
        fence(Ordering::Release);
        s.ring_at[i].store(at, Ordering::Relaxed);
        s.ring_late[i].store(late, Ordering::Relaxed);
        s.written.store(n + 1, Ordering::Release);
        let at = Duration::from_nanos(at);
        holds.thread_late(at, Duration::from_nanos(late));
        for w in 0..holds.workers() {
            let now = Figures {
                park_unpark: m.worker_park_unpark_count(w),
                busy: m.worker_total_busy_duration(w),
            };
            if let Some(hold) = holds.sample(at, w, now) {
                let n = s.holds_written.load(Ordering::Relaxed);
                let i = (n % HOLD_RING as u64) as usize;
                // As for the ticks' ring above.
                fence(Ordering::Release);
                s.hold_worker[i].store(w as u64, Ordering::Relaxed);
                s.hold_start[i].store(nanos(hold.start), Ordering::Relaxed);
                s.hold_end[i].store(nanos(hold.end), Ordering::Relaxed);
                s.holds_written.store(n + 1, Ordering::Release);
            }
        }
        s.longest_hold
            .store(nanos(holds.longest(at)), Ordering::Relaxed);
        due = now + TICK;
    }
}

/// The runtime's loop. It ticks all the time, a stall's settle time and
/// report included: a report is a task of its own.
async fn watch_runtime(s: Arc<Shared>) {
    let runtime = metrics::histogram!("leep_tick_lateness_seconds", "clock" => "runtime");
    let thread = metrics::histogram!("leep_tick_lateness_seconds", "clock" => "thread");
    let held = metrics::gauge!("leep_worker_held_seconds");
    let workers = tokio::runtime::Handle::current().metrics().num_workers();
    let mut judge = Judge::default();
    let mut read = 0u64;
    let mut holds_read = 0u64;
    let mut due = Instant::now() + TICK;
    loop {
        tokio::time::sleep_until(due.into()).await;
        let now = Instant::now();
        let at = now.saturating_duration_since(s.epoch);
        let late = now.saturating_duration_since(due);
        s.runtime_tick.store(nanos(at), Ordering::Relaxed);
        runtime.record(late.as_secs_f64());
        let silent = Duration::from_nanos(s.runtime_silent.swap(0, Ordering::Relaxed));
        judge.runtime_tick(at, late, silent);
        // The thread's ticks since the last round. Past the ring's length
        // the oldest are lost; a slot the thread wrote again while it was
        // read is dropped.
        let written = s.written.load(Ordering::Acquire);
        for n in read.max(written.saturating_sub(RING as u64))..written {
            let i = (n % RING as u64) as usize;
            let tick_at = Duration::from_nanos(s.ring_at[i].load(Ordering::Relaxed));
            let tick_late = Duration::from_nanos(s.ring_late[i].load(Ordering::Relaxed));
            fence(Ordering::Acquire);
            if s.written.load(Ordering::Relaxed) >= n + RING as u64 {
                continue;
            }
            thread.record(tick_late.as_secs_f64());
            judge.thread_tick(tick_at, tick_late);
        }
        read = written;
        let written = s.holds_written.load(Ordering::Acquire);
        for n in holds_read.max(written.saturating_sub(HOLD_RING as u64))..written {
            let i = (n % HOLD_RING as u64) as usize;
            let hold = Hold {
                worker: s.hold_worker[i].load(Ordering::Relaxed) as usize,
                start: Duration::from_nanos(s.hold_start[i].load(Ordering::Relaxed)),
                end: Duration::from_nanos(s.hold_end[i].load(Ordering::Relaxed)),
            };
            fence(Ordering::Acquire);
            if s.holds_written.load(Ordering::Relaxed) >= n + HOLD_RING as u64 {
                continue;
            }
            metrics::counter!("leep_worker_holds_total").increment(1);
            report_hold(hold, workers, at);
        }
        holds_read = written;
        held.set(Duration::from_nanos(s.longest_hold.load(Ordering::Relaxed)).as_secs_f64());
        for stall in judge.due(at) {
            metrics::counter!("leep_stalls_total", "late" => stall.late.label()).increment(1);
            tokio::spawn(report(stall));
        }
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

/// The WARN line of a worker's hold, once it has ended.
fn report_hold(hold: Hold, workers: usize, now: Duration) {
    let length = hold.length().as_secs_f64();
    tracing::warn!(
        worker = hold.worker,
        workers,
        held_s = secs(hold.length()),
        ended_ago_s = secs(now.saturating_sub(hold.end)),
        "worker {} of {workers} of the async runtime was held for {length:.1} s: it did not \
         park and its busy time did not move, so one task (or a few very long polls) kept it; \
         tasks queued on it waited as long, and on a quiet server so could every timer and \
         socket",
        hold.worker
    );
}

/// The WARN line of one stall, with the memory figures now.
async fn report(stall: Stall) {
    // mallinfo2 walks the arenas under their locks: not on a worker.
    let f = tokio::task::spawn_blocking(crate::observe::memory_figures)
        .await
        .unwrap_or_default();
    let ago = |at: Option<Duration>| at.map(secs);
    let took = |at: Option<Duration>| at.map(micros);
    let length = stall.length().as_secs_f64();
    let message = match stall.late {
        Late::Runtime => format!(
            "the async runtime stood still for {length:.1} s while a plain thread of the process \
             ran: no worker ran its clock (every worker held, or one held while it drove \
             timers and sockets and the others slept)"
        ),
        Late::Process => format!(
            "the whole process stood still for {length:.1} s, the async runtime and a plain \
             thread alike: the process or the machine was stopped, or a VM paused (time a \
             machine spent suspended shows less, or not at all, on Linux and macOS)"
        ),
        Late::Thread => format!(
            "a plain thread of the process was {length:.1} s late while the async runtime was \
             not: the machine gave the process too little CPU"
        ),
    };
    tracing::warn!(
        late = stall.late.label(),
        stall_s = secs(stall.length()),
        runtime_late_s = secs(stall.runtime_late),
        thread_late_s = secs(stall.thread_late),
        runtime_silent_seen_by_thread_s = secs(stall.runtime_silent),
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

    fn ms(n: u64) -> Duration {
        Duration::from_millis(n)
    }

    /// Ticks of both clocks every 100 ms from `from` to `to`, on time.
    fn quiet(j: &mut Judge, from: u64, to: u64) -> Vec<Stall> {
        let mut out = Vec::new();
        for t in (from..=to).step_by(100) {
            j.runtime_tick(ms(t), ms(1), Duration::ZERO);
            j.thread_tick(ms(t + 3), Duration::ZERO);
            out.extend(j.due(ms(t)));
        }
        out
    }

    #[test]
    fn a_stall_is_named_by_which_clock_was_late() {
        let s = Duration::from_secs;
        assert_eq!(classify(ms(900), ms(900)), None);
        assert_eq!(classify(s(60), ms(2)), Some(Late::Runtime));
        assert_eq!(classify(s(60), ms(1_500)), Some(Late::Runtime));
        assert_eq!(classify(s(60), s(30)), Some(Late::Process));
        assert_eq!(classify(s(60), s(60)), Some(Late::Process));
        assert_eq!(classify(ms(200), ms(1_200)), Some(Late::Thread));
    }

    #[test]
    fn quiet_clocks_report_nothing() {
        let mut j = Judge::default();
        assert_eq!(quiet(&mut j, 0, 60_000), vec![]);
    }

    #[test]
    fn a_blocked_runtime_is_one_stall_once_it_has_settled() {
        let mut j = Judge::default();
        quiet(&mut j, 0, 10_000);
        // The thread ticked on time through it and saw the runtime silent.
        for t in (10_100..11_500).step_by(100) {
            j.thread_tick(ms(t), ms(1));
        }
        j.runtime_tick(ms(11_600), ms(1_500), ms(1_400));
        assert_eq!(j.due(ms(11_600)), vec![]);
        let got = quiet(&mut j, 11_700, 13_000);
        assert_eq!(got.len(), 1, "{got:?}");
        assert_eq!(got[0].late, Late::Runtime);
        assert_eq!(got[0].length(), ms(1_500));
        assert_eq!(got[0].runtime_silent, ms(1_400));
    }

    #[test]
    fn a_stopped_process_is_one_stall_whichever_clock_wakes_first() {
        for thread_first in [false, true] {
            let mut j = Judge::default();
            quiet(&mut j, 0, 10_000);
            if thread_first {
                j.thread_tick(ms(13_050), ms(2_950));
                j.runtime_tick(ms(13_060), ms(2_960), Duration::ZERO);
            } else {
                j.runtime_tick(ms(13_060), ms(2_960), Duration::ZERO);
                j.thread_tick(ms(13_150), ms(3_050));
            }
            let got = quiet(&mut j, 13_100, 15_000);
            assert_eq!(got.len(), 1, "{got:?}");
            assert_eq!(got[0].late, Late::Process, "{got:?}");
        }
    }

    #[test]
    fn a_second_stall_in_the_first_ones_settle_time_is_reported_too() {
        let mut j = Judge::default();
        quiet(&mut j, 0, 10_000);
        j.runtime_tick(ms(11_500), ms(1_400), Duration::ZERO);
        // Its settle time has not passed when the next tick is late again.
        j.runtime_tick(ms(12_800), ms(1_200), Duration::ZERO);
        let got = quiet(&mut j, 12_900, 15_000);
        assert_eq!(got.len(), 2, "{got:?}");
        assert!(got.iter().all(|s| s.late == Late::Runtime), "{got:?}");
        assert_eq!((got[0].length(), got[1].length()), (ms(1_400), ms(1_200)));
    }

    #[test]
    fn a_late_thread_after_the_report_is_the_same_stall() {
        let mut j = Judge::default();
        quiet(&mut j, 0, 10_000);
        j.runtime_tick(ms(13_000), ms(2_900), Duration::ZERO);
        let first = quiet(&mut j, 13_100, 13_400);
        assert_eq!(first.len(), 1);
        // The stopped thread wakes 400 ms after the runtime.
        j.thread_tick(ms(13_400), ms(3_300));
        assert_eq!(quiet(&mut j, 13_500, 20_000), vec![]);
    }

    #[test]
    fn the_thread_alone_is_a_stall_of_its_own() {
        let mut j = Judge::default();
        quiet(&mut j, 0, 10_000);
        j.thread_tick(ms(11_300), ms(1_200));
        let got = quiet(&mut j, 11_400, 13_000);
        assert_eq!(got.len(), 1, "{got:?}");
        assert_eq!(got[0].late, Late::Thread);
        assert_eq!(got[0].length(), ms(1_200));
    }

    #[test]
    fn a_short_thread_hiccup_in_a_long_block_leaves_it_the_runtimes() {
        let mut j = Judge::default();
        quiet(&mut j, 0, 10_000);
        j.thread_tick(ms(30_000), ms(1_100));
        j.runtime_tick(ms(70_000), ms(59_900), ms(59_000));
        let got = quiet(&mut j, 70_100, 71_000);
        assert_eq!(got.len(), 1, "{got:?}");
        assert_eq!(got[0].late, Late::Runtime);
    }
}
