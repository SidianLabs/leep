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

    /// The thread itself was late, so the process (or the machine) may
    /// have been stopped: figures that did not move meanwhile say nothing,
    /// so every worker is watched again from `at`.
    pub fn thread_late(&mut self, at: Duration) {
        for worker in &mut self.workers {
            if worker.since.is_some() {
                worker.since = Some(at);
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

    #[test]
    fn a_late_thread_restarts_the_watch() {
        let mut h = Holds::new(1);
        h.sample(ms(0), 0, f(2, 0));
        h.sample(ms(100), 0, f(2, 50));
        // The process was stopped 5 s; the figures did not move meanwhile.
        h.thread_late(ms(5_200));
        assert_eq!(h.sample(ms(5_200), 0, f(2, 50)), None);
        assert_eq!(h.longest(ms(5_200)), Duration::ZERO);
        assert_eq!(h.sample(ms(5_300), 0, f(2, 5_100)), None);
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
