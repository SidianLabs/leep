//! Whether the land being handled is a person's (a `kind: human` token, ADR
//! 0098), which land admission gives reserved headroom in a full queue. The
//! server knows the token; the land path, several calls down, reads it here
//! into the land's [`RefUpdateContext`](leep_core::RefUpdateContext).

use std::future::Future;

tokio::task_local! {
    static PRIORITY: bool;
}

/// Run `f` with its lands marked as a person's when `priority`.
pub async fn scope<F: Future>(priority: bool, f: F) -> F::Output {
    PRIORITY.scope(priority, f).await
}

/// Whether the current task's land is a person's: false outside [`scope`].
pub(crate) fn current() -> bool {
    PRIORITY.try_with(|p| *p).unwrap_or(false)
}
