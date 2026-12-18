//! Waits that end on progress, not on a count of ticks or sleeps. A slow
//! runner takes longer to do the same work, so a test that waits for the
//! work, with one generous wall-clock backstop against a hang, asks the same
//! of every runner.

use std::fmt::Display;
use std::time::{Duration, Instant};

/// The backstop of a loop that ends on its own condition, for loops that do
/// work of their own between checks (an async tick, say).
pub struct Backstop {
    what: String,
    limit: Duration,
    until: Instant,
}

impl Backstop {
    pub fn new(what: impl Into<String>, limit: Duration) -> Self {
        Backstop {
            what: what.into(),
            limit,
            until: Instant::now() + limit,
        }
    }

    /// Panics once the backstop has passed, with the progress the loop last
    /// saw, so a failure says how far the work got.
    #[track_caller]
    pub fn check(&self, progress: impl Display) {
        assert!(
            Instant::now() < self.until,
            "{}: not done after {:?}; last progress: {progress}",
            self.what,
            self.limit
        );
    }
}

/// Polls `poll` every `every` until it is done, and returns what it gave.
/// `Err` carries the progress so far, which the panic names if `limit`
/// passes first.
#[track_caller]
pub fn wait_for<T>(
    what: &str,
    limit: Duration,
    every: Duration,
    mut poll: impl FnMut() -> Result<T, String>,
) -> T {
    let backstop = Backstop::new(what, limit);
    loop {
        match poll() {
            Ok(done) => return done,
            Err(progress) => backstop.check(progress),
        }
        std::thread::sleep(every);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn returns_once_the_condition_holds() {
        let mut n = 0;
        let got = wait_for("count", Duration::from_secs(5), Duration::ZERO, || {
            n += 1;
            if n == 3 {
                Ok(n)
            } else {
                Err(format!("{n} polls"))
            }
        });
        assert_eq!(got, 3);
    }

    #[test]
    #[should_panic(expected = "count: not done after 20ms; last progress: 2 of 3")]
    fn past_the_backstop_it_names_the_last_progress() {
        wait_for(
            "count",
            Duration::from_millis(20),
            Duration::from_millis(5),
            || Err::<(), _>("2 of 3".to_string()),
        );
    }
}
