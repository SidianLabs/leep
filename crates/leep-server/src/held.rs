//! Whether one worker of the async runtime was held: it stayed active (did
//! not park) and its busy time did not move. tokio submits a worker's busy
//! time when it parks and at its maintenance, every `event_interval` (61)
//! polls, also on a worker that never parks; so a busy worker running short
//! polls moves it many times a second, and one inside a single long poll
//! cannot. Read from tokio's stable per-worker metrics by the stall watch's
//! plain thread, so it is seen while the runtime itself may stand still.

use std::time::Duration;

/// A hold at least this long is logged and counted.
pub const HELD: Duration = Duration::from_secs(1);

/// How late one tick of the watch thread must come before its lateness is
/// taken off the holds in progress: half of [`HELD`]. A stop of the
/// process that makes a hold on its own lasts a second or more, so it is
/// still taken off whole; a shorter one needs a real hold, or several
/// stops close together, to reach [`HELD`]. Ordinary wakes come late too,
/// and each one taken off shortens a real hold: on macOS the thread was
/// late by 80 ms a tick, up to 150 ms, over a 1.5 s hold, 2.63 s in 33
/// ticks, and with the limit at one tick (100 ms) the hold read 1.036 s.
pub const STOP_TAKEN_OFF: Duration = Duration::from_millis(500);

/// One worker's figures at a sample.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Figures {
    /// `worker_park_unpark_count`: odd while the worker is parked.
    pub park_unpark: u64,
    /// `worker_total_busy_duration`.
    pub busy: Duration,
}

#[derive(Clone, Copy, Debug)]
struct Worker {
    last: Option<Figures>,
    /// When its figures were first seen as they are now, while it is
    /// active: a hold, if they stay so.
    since: Option<Duration>,
}

/// A hold that ended. Times are from the watch's start; both are known to a
/// sample's interval (100 ms).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Hold {
    pub worker: usize,
    pub start: Duration,
    pub end: Duration,
}

impl Hold {
    pub fn length(&self) -> Duration {
        self.end.saturating_sub(self.start)
    }
}

/// The holds of every worker, fed samples. It allocates only in `new`, so
/// the watch thread can feed it in its loop.
#[derive(Debug)]
pub struct Holds {
    workers: Vec<Worker>,
}

impl Holds {
    pub fn new(workers: usize) -> Self {
        Holds {
            workers: vec![
                Worker {
                    last: None,
                    since: None,
                };
                workers
            ],
        }
    }

    pub fn workers(&self) -> usize {
        self.workers.len()
    }

    /// Worker `w`'s figures at `at`. Returns the hold that ended, when it
    /// lasted [`HELD`] or more.
    pub fn sample(&mut self, at: Duration, w: usize, now: Figures) -> Option<Hold> {
        let worker = self.workers.get_mut(w)?;
        let same = worker.last == Some(now);
        let active = now.park_unpark.is_multiple_of(2);
        let mut ended = None;
        if !(same && active) {
            if let Some(start) = worker.since.take() {
                let hold = Hold {
                    worker: w,
                    start,
                    end: at,
                };
                ended = (hold.length() >= HELD).then_some(hold);
            }
        }
        if active && worker.since.is_none() {
            // Figures first seen now: a hold, if they stay, began here.
            if !same {
                worker.since = Some(at);
            }
        }
        if !active {
            worker.since = None;
        }
        worker.last = Some(now);
        ended
    }

    /// The thread's tick at `at` came `late`. Late by [`STOP_TAKEN_OFF`]
    /// or more, the process (or the machine) may have been stopped that
    /// long, and figures that did not move while the thread did not run
    /// say nothing: each hold in progress is shortened by it, never past
    /// `at`, so a stopped process gives no hold and a real one loses only
    /// the time in doubt. Less is kept: a busy machine wakes the thread
    /// late at every tick, and taken off, that hid real holds.
    ///
    /// What this gets wrong: a stop of the whole process shorter than
    /// [`STOP_TAKEN_OFF`] cannot be told from a hold and counts as held, so
    /// a hold of 0.6 to 0.9 s with such a stop in it can be reported; the
    /// thread clock of `leep_tick_lateness_seconds` shows the stop. That is
    /// the lesser error: a missed hold leaves a freeze without a trace. And
    /// a machine that wakes the thread that late many times during a hold
    /// still shortens it.
    pub fn thread_late(&mut self, at: Duration, late: Duration) {
        if late < STOP_TAKEN_OFF {
            return;
        }
        for worker in &mut self.workers {
            if let Some(since) = worker.since {
                worker.since = Some((since + late).min(at));
            }
        }
    }

    /// The longest hold in progress at `at` (zero: none).
    pub fn longest(&self, at: Duration) -> Duration {
        let held = self.workers.iter().filter_map(|w| w.since);
        held.map(|s| at.saturating_sub(s)).max().unwrap_or_default()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn ms(n: u64) -> Duration {
        Duration::from_millis(n)
    }

    fn f(park_unpark: u64, busy_ms: u64) -> Figures {
        Figures {
            park_unpark,
            busy: ms(busy_ms),
        }
    }

    #[test]
    fn a_worker_held_in_one_poll_is_a_hold_once_it_ends() {
        let mut h = Holds::new(2);
        let mut ended = Vec::new();
        // Worker 0 busy with short polls until 1 s, then held 2.5 s.
        for t in (0..=1_000).step_by(100) {
            ended.extend(h.sample(ms(t), 0, f(4, t)));
        }
        for t in (1_100..=3_500).step_by(100) {
            ended.extend(h.sample(ms(t), 0, f(4, 1_050)));
        }
        assert_eq!(h.longest(ms(3_500)), ms(2_400));
        assert_eq!(ended, vec![]);
        // It parks: the hold ends.
        ended.extend(h.sample(ms(3_600), 0, f(5, 3_550)));
        assert_eq!(
            ended,
            vec![Hold {
                worker: 0,
                start: ms(1_100),
                end: ms(3_600)
            }]
        );
        assert_eq!(ended[0].length(), ms(2_500));
        assert_eq!(h.longest(ms(3_600)), Duration::ZERO);
    }

    #[test]
    fn steady_short_polls_are_no_hold() {
        let mut h = Holds::new(1);
        for t in (0..=60_000).step_by(100) {
            // The busy time moves at every maintenance, many times a sample.
            assert_eq!(h.sample(ms(t), 0, f(2, t / 2)), None);
            assert!(h.longest(ms(t)) <= ms(100), "{t}");
        }
    }

    #[test]
    fn a_parked_worker_is_no_hold() {
        let mut h = Holds::new(1);
        for t in (0..=60_000).step_by(100) {
            assert_eq!(h.sample(ms(t), 0, f(7, 300)), None);
            assert_eq!(h.longest(ms(t)), Duration::ZERO);
        }
    }

    #[test]
    fn a_hold_shorter_than_a_second_is_not_reported() {
        let mut h = Holds::new(1);
        h.sample(ms(0), 0, f(2, 0));
        for t in (100..=900).step_by(100) {
            assert_eq!(h.sample(ms(t), 0, f(2, 50)), None);
        }
        assert_eq!(h.sample(ms(1_000), 0, f(2, 900)), None);
    }

    /// The ticks of a worker held from 0 until it moves at `end`, with the
    /// thread's tick due at `due` coming `late`.
    fn held_with_a_late_thread(end: u64, due: u64, late: u64) -> Option<Hold> {
        let mut h = Holds::new(1);
        let mut ended = None;
        let mut t = 0;
        while t < end {
            if t == due {
                t += late;
                h.thread_late(ms(t), ms(late));
            }
            ended = ended.or(h.sample(ms(t), 0, f(2, 0)));
            t += 100;
        }
        ended.or(h.sample(ms(t), 0, f(2, t)))
    }

    #[test]
    fn a_late_thread_takes_only_its_lateness_off_a_hold() {
        // Held 2.1 s, the thread 600 ms late in the middle: 1.5 s.
        let hold = held_with_a_late_thread(2_100, 900, 600).unwrap();
        assert_eq!((hold.start, hold.end), (ms(600), ms(2_100)));
        assert_eq!(hold.length(), ms(1_500));
    }

    /// A tick late by less than [`STOP_TAKEN_OFF`] takes nothing off.
    #[test]
    fn a_tick_late_under_the_limit_keeps_the_hold() {
        let hold = held_with_a_late_thread(1_650, 900, 450).unwrap();
        assert_eq!((hold.start, hold.end), (ms(0), ms(1_650)));
    }

    /// A busy machine wakes the watch thread late at every tick, as macOS
    /// did, 80 to 150 ms in turn; that is no stop of the process, and a
    /// hold keeps its length.
    #[test]
    fn a_thread_late_at_every_tick_keeps_the_hold() {
        let mut h = Holds::new(1);
        let mut ended = None;
        let mut t = 0;
        let mut tick = 0;
        while t < 1_500 {
            ended = ended.or(h.sample(ms(t), 0, f(2, 0)));
            let late = [80, 100, 120, 150][tick % 4];
            tick += 1;
            t += 100 + late;
            h.thread_late(ms(t), ms(late));
        }
        let hold = ended.or(h.sample(ms(t), 0, f(2, t))).expect("a hold");
        assert_eq!(hold.start, ms(0), "{hold:?}");
        assert!(hold.length() >= ms(1_500), "{hold:?}");
    }

    #[test]
    fn a_stopped_process_is_no_hold() {
        // An active worker whose figures did not move while the whole
        // process was stopped 3 s.
        assert_eq!(held_with_a_late_thread(3_400, 300, 3_000), None);
        let mut h = Holds::new(1);
        h.sample(ms(0), 0, f(2, 0));
        h.thread_late(ms(3_200), ms(3_000));
        assert_eq!(h.longest(ms(3_200)), ms(200));
    }

    #[test]
    fn each_worker_is_judged_alone() {
        let mut h = Holds::new(3);
        let mut ended = Vec::new();
        for t in (0..=2_000).step_by(100) {
            ended.extend(h.sample(ms(t), 0, f(2, t)));
            ended.extend(h.sample(ms(t), 1, f(2, 0)));
            ended.extend(h.sample(ms(t), 2, f(9, 0)));
        }
        ended.extend(h.sample(ms(2_100), 1, f(3, 2_000)));
        assert_eq!(ended.len(), 1, "{ended:?}");
        assert_eq!((ended[0].worker, ended[0].length()), (1, ms(2_100)));
    }
}
