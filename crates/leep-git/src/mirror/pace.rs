//! How often the mirror asks GitHub (ADR 0114). GitHub allows a token 5,000
//! requests an hour, shared with everything else that uses it, and a mirror
//! that asked about every ref at every poll would need many times that.
//!
//! - [`Pace`]: when to ask about one ref again. The wait doubles while
//!   nothing is expected to change.
//! - [`Budget`]: the most requests in any hour, whatever the refs do. It
//!   also holds still when GitHub says its own limit is spent.

use std::collections::VecDeque;
use std::time::{Duration, Instant};

/// While checks run, or after an error: from the first wait up to this.
pub const PENDING_MAX: Duration = Duration::from_secs(15 * 60);
/// Once everything finished: from [`PENDING_MAX`] up to this, for a check
/// run again on GitHub.
pub const SETTLED_MAX: Duration = Duration::from_secs(3600);

const HOUR: Duration = Duration::from_secs(3600);

/// When to ask about one ref again.
#[derive(Clone, Debug)]
pub struct Pace {
    first: Duration,
    wait: Duration,
    due: Instant,
}

impl Pace {
    /// Something new: ask after `first`, when GitHub may have an answer.
    pub fn new(first: Duration, now: Instant) -> Pace {
        Pace {
            first,
            wait: first,
            due: now + first,
        }
    }

    /// The same, but ask at once.
    pub fn at_once(first: Duration, now: Instant) -> Pace {
        Pace {
            due: now,
            ..Pace::new(first, now)
        }
    }

    pub fn due(&self, now: Instant) -> bool {
        now >= self.due
    }

    pub fn due_at(&self) -> Instant {
        self.due
    }

    /// Asked, and an answer is still to come (or the question failed).
    pub fn pending(&mut self, now: Instant) {
        // Settled once and running again: somebody is waiting for it.
        let wait = if self.wait > PENDING_MAX {
            self.first
        } else {
            self.wait
        };
        self.wait = (wait * 2).min(PENDING_MAX);
        self.due = now + wait;
    }

    /// Asked, and nothing more is expected.
    pub fn settled(&mut self, now: Instant) {
        // A zero first wait (tests) asks at every poll.
        if !self.first.is_zero() {
            self.wait = (self.wait * 2).clamp(PENDING_MAX + self.first, SETTLED_MAX);
        }
        self.due = now + self.wait;
    }

    /// Asked about something only this side changes: look again in an hour.
    pub fn done(&mut self, now: Instant) {
        self.wait = self.first;
        self.due = now
            + if self.first.is_zero() {
                self.first
            } else {
                SETTLED_MAX
            };
    }

    /// Whether the last question was followed by [`Pace::pending`].
    pub fn backing_off(&self) -> bool {
        self.wait > self.first
    }

    /// Whether the pending waits have grown as long as they get.
    pub fn patient(&self) -> bool {
        self.wait >= PENDING_MAX
    }
}

/// The most requests in any hour.
#[derive(Debug)]
pub struct Budget {
    cap: usize,
    /// When each request of the last hour was made, oldest first.
    made: VecDeque<Instant>,
    /// GitHub's own limit is spent until then.
    held: Option<Instant>,
}

impl Budget {
    pub fn new(cap: u32) -> Budget {
        Budget {
            cap: cap as usize,
            made: VecDeque::new(),
            held: None,
        }
    }

    /// How long until a request may be made; `None` when one may be now.
    pub fn wait(&mut self, now: Instant) -> Option<Duration> {
        while self.made.front().is_some_and(|t| now >= *t + HOUR) {
            self.made.pop_front();
        }
        self.held = self.held.filter(|t| *t > now);
        let full = (self.made.len() >= self.cap)
            .then(|| self.made.front().map_or(now + HOUR, |t| *t + HOUR));
        self.held.max(full).map(|t| t - now)
    }

    /// Count a request, or say how long to wait before making it.
    pub fn take(&mut self, now: Instant) -> Result<(), Duration> {
        match self.wait(now) {
            Some(d) => Err(d),
            None => {
                self.made.push_back(now);
                Ok(())
            }
        }
    }

    /// GitHub refused a request over its own limit: make none for `d`.
    pub fn hold(&mut self, now: Instant, d: Duration) {
        // Its limits reset within the hour; a wilder answer is not believed.
        self.held = self.held.max(Some(now + d.min(HOUR)));
    }
}

/// How long GitHub asks to be left alone, from an answer's headers: after
/// `retry-after` seconds, or at `x-ratelimit-reset` (Unix seconds) when
/// `x-ratelimit-remaining` is 0. `None` when the answer is not about limits.
pub fn asked_to_wait(
    status: u16,
    header: impl Fn(&str) -> Option<String>,
    unix_now: i64,
) -> Option<Duration> {
    if status != 403 && status != 429 {
        return None;
    }
    let number = |name| header(name).and_then(|v| v.trim().parse::<i64>().ok());
    if let Some(s) = number("retry-after") {
        return Some(Duration::from_secs(s.clamp(1, 3600) as u64));
    }
    if number("x-ratelimit-remaining") == Some(0) {
        let s = number("x-ratelimit-reset").map_or(60, |t| t - unix_now);
        return Some(Duration::from_secs(s.clamp(1, 3600) as u64));
    }
    (status == 429).then_some(Duration::from_secs(60))
}

#[cfg(test)]
mod tests {
    use super::*;

    const FIRST: Duration = Duration::from_secs(30);

    fn secs(p: &Pace, now: Instant) -> u64 {
        (p.due_at() - now).as_secs()
    }

    #[test]
    fn waits_grow_while_pending_and_longer_once_settled() {
        let now = Instant::now();
        let mut p = Pace::new(FIRST, now);
        assert!(!p.due(now) && p.due(now + FIRST));
        let mut waits = vec![secs(&p, now)];
        for _ in 0..7 {
            p.pending(now);
            waits.push(secs(&p, now));
        }
        assert_eq!(waits, [30, 30, 60, 120, 240, 480, 900, 900]);
        assert!(p.patient());
        let mut waits = vec![];
        for _ in 0..3 {
            p.settled(now);
            waits.push(secs(&p, now));
        }
        assert_eq!(waits, [1800, 3600, 3600]);
        // Run again on GitHub: quick once more.
        p.pending(now);
        assert_eq!(secs(&p, now), 30);
    }

    #[test]
    fn a_check_that_settles_at_once_is_looked_at_again_after_a_quarter_of_an_hour() {
        let now = Instant::now();
        let mut p = Pace::new(FIRST, now);
        p.settled(now);
        assert_eq!(secs(&p, now), 930);
    }

    /// The whole point: 75 refs, the count that would have made 36,000
    /// requests an hour when each was asked about every 15 seconds.
    #[test]
    fn seventy_five_refs_stay_far_below_githubs_limit() {
        let start = Instant::now();
        let hour = |settle_after: Option<u64>| {
            let mut asked = 0;
            for _ in 0..75 {
                let mut p = Pace::new(FIRST, start);
                for s in (0..3600).step_by(15) {
                    let now = start + Duration::from_secs(s);
                    if p.due(now) {
                        asked += 2; // check runs, statuses
                        match settle_after {
                            Some(t) if s >= t => p.settled(now),
                            _ => p.pending(now),
                        }
                    }
                }
            }
            asked
        };
        assert!(hour(None) <= 1_500, "nothing ever finishes: {}", hour(None));
        assert!(hour(Some(600)) <= 1_200, "{}", hour(Some(600)));
        assert!(hour(Some(0)) <= 600, "{}", hour(Some(0)));
    }

    #[test]
    fn the_budget_is_a_hard_cap_over_any_hour() {
        let now = Instant::now();
        let mut b = Budget::new(3);
        for i in 0..3 {
            assert_eq!(b.take(now + Duration::from_secs(i * 60)), Ok(()));
        }
        let later = now + Duration::from_secs(600);
        assert_eq!(b.take(later), Err(Duration::from_secs(3000)));
        // The oldest is an hour old: room for one, not for three.
        let hour = now + HOUR;
        assert_eq!(b.take(hour), Ok(()));
        assert_eq!(b.take(hour), Err(Duration::from_secs(60)));
        assert!(Budget::new(0).take(now).is_err());
    }

    #[test]
    fn githubs_own_limit_holds_every_request() {
        let now = Instant::now();
        let mut b = Budget::new(100);
        b.hold(now, Duration::from_secs(90));
        assert_eq!(b.take(now), Err(Duration::from_secs(90)));
        assert_eq!(b.take(now + Duration::from_secs(90)), Ok(()));
        b.hold(now, Duration::from_secs(999_999));
        assert_eq!(b.take(now), Err(HOUR));
    }

    #[test]
    fn answers_about_limits_are_told_from_other_refusals() {
        let ask = |status, hs: &[(&str, &str)]| {
            let hs: Vec<(String, String)> = hs
                .iter()
                .map(|(a, b)| (a.to_string(), b.to_string()))
                .collect();
            asked_to_wait(
                status,
                move |n| hs.iter().find(|(k, _)| k == n).map(|(_, v)| v.clone()),
                1_000,
            )
            .map(|d| d.as_secs())
        };
        assert_eq!(ask(429, &[("retry-after", "42")]), Some(42));
        let spent = [
            ("x-ratelimit-remaining", "0"),
            ("x-ratelimit-reset", "1500"),
        ];
        assert_eq!(ask(403, &spent), Some(500));
        assert_eq!(ask(403, &[("x-ratelimit-remaining", "17")]), None);
        assert_eq!(ask(429, &[]), Some(60));
        assert_eq!(ask(404, &spent), None);
    }
}
