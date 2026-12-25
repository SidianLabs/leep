//! The head the land being handled expects its ref at (ADR 0141). The
//! server reads it from the request; the land path, several calls down,
//! reads it here into the land's
//! [`RefUpdateContext`](leep_core::RefUpdateContext), as it does a land's
//! priority ([`crate::land_priority`]).

use std::future::Future;

use leep_core::api::{ExpectedHead, HEAD_MOVED_MARKER};
use leep_core::Error;

tokio::task_local! {
    static EXPECT: Option<ExpectedHead>;
}

/// Run `f` with its lands expecting `expect`.
///
/// A task-local reaches only `f`'s own task: a land moved onto another
/// task (`tokio::spawn`, a queue's leader task) before [`current`] is read
/// would land without the comparison, and nothing would fail. The land
/// path reads it into its `RefUpdateContext` on the caller's task, before
/// it joins a queue; keep it that way, or pass `expect` on explicitly. The
/// server's tests land through the route uncoordinated, led and forwarded
/// (`crates/leep-server/tests/land_expect.rs`), which catches such a move.
pub async fn scope<F: Future>(expect: Option<ExpectedHead>, f: F) -> F::Output {
    EXPECT.scope(expect, f).await
}

/// What the current task's land expects: nothing outside [`scope`].
pub(crate) fn current() -> Option<ExpectedHead> {
    EXPECT.try_with(|e| *e).ok().flatten()
}

/// The refusal of a land whose ref is not where it expected: names the ref
/// and what the caller sent, never the ref's actual head, and says
/// resending cannot help (`Stale`, `retry: false`).
pub(crate) fn head_moved(target_ref: &str, expect: ExpectedHead) -> Error {
    let what = match expect {
        ExpectedHead::Head(id) => {
            format!("{target_ref:?} is not at {id}, where {HEAD_MOVED_MARKER} it")
        }
        ExpectedHead::Absent => format!("{target_ref:?} exists, and {HEAD_MOVED_MARKER} it not to"),
    };
    Error::Stale(format!(
        "{what}; nothing was done: read the ref and decide again"
    ))
}
