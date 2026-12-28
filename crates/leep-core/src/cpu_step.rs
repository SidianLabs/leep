//! CPU-bound steps that would hold an async worker for milliseconds or
//! more (encoding or parsing a large JSON body, hashing a large blob,
//! hashing, compressing or decoding a large changeset) run on a blocking
//! thread under one shared set of permits, held only while the step runs.
//! The blocking pool is shared with the file blob store's reads and writes,
//! which take no permit, and on a small host threads beyond the cores would
//! take CPU from the async workers. Callers run small steps inline, so a
//! small request never waits for a permit. Three-way merges and rename
//! detection have sets of their own.

use std::sync::{Arc, OnceLock};
use std::time::Duration;

use tokio::sync::Semaphore;

use crate::{Error, Result};

/// Steps running at once: half the cores, at least one. On 2 processors one
/// step runs while the other core keeps the async workers answering.
pub fn permits() -> Arc<Semaphore> {
    static PERMITS: OnceLock<Arc<Semaphore>> = OnceLock::new();
    PERMITS
        .get_or_init(|| {
            let cores = std::thread::available_parallelism().map_or(1, |n| n.get());
            Arc::new(Semaphore::new((cores / 2).max(1)))
        })
        .clone()
}

/// How long [`run_soon`] waits for a permit before it runs without one.
pub const SOON: Duration = Duration::from_millis(50);

/// Run `f` on a blocking thread once a permit is free. The permit moves
/// into the thread, so a caller that gives up does not let another step
/// start beside one still running. `what` names the step in an error.
pub async fn run<T, F>(what: &'static str, f: F) -> Result<T>
where
    F: FnOnce() -> T + Send + 'static,
    T: Send + 'static,
{
    let permit = permits()
        .acquire_owned()
        .await
        .map_err(|e| Error::Other(format!("{what}: {e}")))?;
    tokio::task::spawn_blocking(move || {
        let _permit = permit;
        f()
    })
    .await
    .map_err(|e| Error::Other(format!("{what}: {e}")))
}

/// [`run`] for a step that work holding a ref, a land batch or a store
/// write may wait on: it waits for a permit at most [`SOON`], then runs on
/// its blocking thread without one, so it never queues behind other
/// requests' steps for long. The permits only keep the load down; nothing
/// is wrong without them.
pub async fn run_soon<T, F>(what: &'static str, f: F) -> Result<T>
where
    F: FnOnce() -> T + Send + 'static,
    T: Send + 'static,
{
    let permit = tokio::time::timeout(SOON, permits().acquire_owned())
        .await
        .ok()
        .and_then(|p| p.ok());
    tokio::task::spawn_blocking(move || {
        let _permit = permit;
        f()
    })
    .await
    .map_err(|e| Error::Other(format!("{what}: {e}")))
}

#[cfg(test)]
mod tests {
    use super::*;

    /// One test, as both take the process's permits.
    #[tokio::test]
    async fn steps_hold_permits_only_while_they_run() {
        let before = permits().available_permits();
        let seen = run("test step", move || permits().available_permits())
            .await
            .unwrap();
        assert_eq!(seen + 1, before);
        assert_eq!(permits().available_permits(), before);

        // With every permit taken, a soon step waits its while and runs.
        let all = permits().acquire_many_owned(before as u32).await.unwrap();
        let started = std::time::Instant::now();
        let ran = run_soon("test step", || 7).await.unwrap();
        assert_eq!(ran, 7);
        assert!(started.elapsed() >= SOON);
        drop(all);
        assert_eq!(permits().available_permits(), before);
    }
}
