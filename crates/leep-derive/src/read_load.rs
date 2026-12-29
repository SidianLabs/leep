//! How busy this process is with reads that cost much.
//!
//! A path log that reads ahead (`path_ahead.rs`) is done sooner because the
//! server and the database work for it at the same time, instead of by
//! turns. That needs a processor to spare. Where every one is taken by other
//! reads, short logs beside it wait longer, though on some stores the whole
//! is done sooner (`docs/PERFORMANCE.md`, "Path logs of busy files"). So the
//! reads that walk history or search it are counted, and a log reads ahead
//! only while few of them run.

use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::Arc;

/// The reads that run now, through a `Repo` and its clones.
pub(crate) struct ReadLoad {
    running: AtomicUsize,
    /// Most of them, at which there is a processor to spare for each.
    most: usize,
}

impl Default for ReadLoad {
    /// A read keeps about one processor busy, here or at the database, and
    /// one that reads ahead up to two.
    fn default() -> Self {
        let cores = std::thread::available_parallelism().map_or(1, |n| n.get());
        ReadLoad::with_most((cores / 2).max(1))
    }
}

impl ReadLoad {
    pub(crate) fn with_most(most: usize) -> Self {
        ReadLoad {
            running: AtomicUsize::new(0),
            most,
        }
    }

    /// Count a read until what this returns is dropped.
    pub(crate) fn enter(self: &Arc<Self>) -> Running {
        self.running.fetch_add(1, Ordering::Relaxed);
        Running(self.clone())
    }

    /// Whether a read that runs, and is counted, may take a second processor.
    pub(crate) fn spare(&self) -> bool {
        self.running.load(Ordering::Relaxed) <= self.most
    }
}

/// One counted read.
pub(crate) struct Running(Arc<ReadLoad>);

impl Drop for Running {
    fn drop(&mut self) {
        self.0.running.fetch_sub(1, Ordering::Relaxed);
    }
}
