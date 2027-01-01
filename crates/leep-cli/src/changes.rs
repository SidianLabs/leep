//! Whether a command had changed anything lasting before it failed, for
//! the words an error from a failed write ends with: "nothing was changed"
//! or "leep had already changed something" only where that is true.
//!
//! Only the commands [`crate::cli`] names as checked may say either
//! ([`claims`]): their writes all go through the points below. Every other
//! command says neither, so a new one is safe until it is checked.
//!
//! A lasting change, noted by [`changed`], is a file or folder of the
//! working copy made or removed ([`crate::materialize::write_file`] and the
//! removals beside it), a record of leep's own saved ([`crate::state`],
//! durable writes only), a copy kept in `.leep/saved` ([`crate::saved`],
//! and the copies a merge sets aside), or a good answer to a request that
//! moves a ref or adds something others see. A request that is not a GET
//! may change something on the server even when its answer is lost, so each
//! is noted as [`unknown`] before it is sent ([`sent`]), except the few that
//! leave what anyone sees as it was: queries sent as POSTs (a land check,
//! a context query) and uploads of blobs. A blob is stored under its hash
//! alone, with no row saying who sent it, and is reachable from nothing
//! until a changeset names it. Creating a changeset, a merge, a rebase and
//! landed copies are not on that list: they also store rows (who made it,
//! what a squash holds, a copy's link) that change what others are told.
//!
use std::sync::atomic::{AtomicU8, Ordering};

const CHANGED: u8 = 1;
const UNKNOWN: u8 = 2;
const CLAIMS: u8 = 4;
/// Debug builds: a request named by `LEEP_DEBUG_FAIL_WRITES_AFTER` went.
const FAIL_NOW: u8 = 8;

static SEEN: AtomicU8 = AtomicU8::new(0);

/// Something lasting was changed.
pub fn changed() {
    SEEN.fetch_or(CHANGED, Ordering::Relaxed);
}

/// Something may have been changed, and it is not known whether it was.
pub fn unknown() {
    SEEN.fetch_or(UNKNOWN, Ordering::Relaxed);
}

/// This command was checked: its writes all go through the points above.
pub fn claims() {
    SEEN.fetch_or(CLAIMS, Ordering::Relaxed);
}

/// A request about to be sent, by method and path (`/v1/...`).
pub fn sent(method: &str, path: &str) {
    passed(path);
    if !leaves_as_is(method, path) {
        unknown();
    }
}

/// For the tests, in debug builds: the command got to `point` (a request
/// path, or `saved` for a kept copy), which `LEEP_DEBUG_FAIL_WRITES_AFTER`
/// may name.
pub(crate) fn passed(point: &str) {
    if cfg!(debug_assertions)
        && std::env::var("LEEP_DEBUG_FAIL_WRITES_AFTER").is_ok_and(|p| point.starts_with(&p))
    {
        SEEN.fetch_or(FAIL_NOW, Ordering::Relaxed);
    }
}

/// Requests known to change nothing anyone sees.
fn leaves_as_is(method: &str, path: &str) -> bool {
    match method {
        "GET" | "HEAD" => true,
        "PUT" => path.starts_with("/v1/blobs/"),
        "POST" => matches!(
            path,
            "/v1/blobs/missing"
                | "/v1/blobs/batch"
                | "/v1/blobs/upload"
                | "/v1/land/check"
                | "/v1/context"
        ),
        _ => false,
    }
}

/// `r`, noting a change when it is `Ok`: for a request that changes
/// something on the server.
pub fn after<T, E>(r: Result<T, E>) -> Result<T, E> {
    if r.is_ok() {
        changed();
    }
    r
}

/// For the tests, in debug builds only: whether a durable write of `path`
/// should fail, as `LEEP_DEBUG_FAIL_WRITE=NAME` asks for files named NAME
/// (with `LEEP_DEBUG_FAIL_WRITES_AFTER=POINT`, only once [`passed`] it).
pub(crate) fn fail_write(path: &std::path::Path) -> bool {
    if !cfg!(debug_assertions) {
        return false;
    }
    let Ok(name) = std::env::var("LEEP_DEBUG_FAIL_WRITE") else {
        return false;
    };
    let after = std::env::var("LEEP_DEBUG_FAIL_WRITES_AFTER").is_ok();
    path.file_name().is_some_and(|n| n == name.as_str())
        && (!after || SEEN.load(Ordering::Relaxed) & FAIL_NOW != 0)
}

/// What is known of the changes so far, for a command that [`claims`].
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum SoFar {
    Nothing,
    Something,
    Unknown,
}

fn so_far_of(seen: u8) -> SoFar {
    if seen & CLAIMS == 0 {
        SoFar::Unknown
    } else if seen & CHANGED != 0 {
        SoFar::Something
    } else if seen & UNKNOWN != 0 {
        SoFar::Unknown
    } else {
        SoFar::Nothing
    }
}

pub fn so_far() -> SoFar {
    so_far_of(SEEN.load(Ordering::Relaxed))
}

/// The end of the message of a failed write, by [`so_far`]; `None` where
/// nothing can be said.
pub fn words() -> Option<&'static str> {
    match so_far() {
        SoFar::Nothing => Some("nothing was changed"),
        SoFar::Something => Some(
            "leep had already changed something before that; `leep status` shows where this \
             working copy stands",
        ),
        SoFar::Unknown => None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_a_checked_command_claims_and_a_sent_write_claims_nothing() {
        assert_eq!(so_far_of(0), SoFar::Unknown);
        assert_eq!(so_far_of(CHANGED), SoFar::Unknown);
        assert_eq!(so_far_of(CLAIMS), SoFar::Nothing);
        assert_eq!(so_far_of(CLAIMS | UNKNOWN), SoFar::Unknown);
        assert_eq!(so_far_of(CLAIMS | CHANGED), SoFar::Something);
        assert_eq!(so_far_of(CLAIMS | CHANGED | UNKNOWN), SoFar::Something);
        assert!(leaves_as_is("POST", "/v1/blobs/missing"));
        assert!(leaves_as_is("PUT", "/v1/blobs/abc"));
        for (m, p) in [
            ("POST", "/v1/land"),
            ("POST", "/v1/refs/main"),
            ("POST", "/v1/submit"),
            ("POST", "/v1/sessions"),
            ("DELETE", "/v1/sessions/3"),
            ("POST", "/v1/git/style"),
            ("POST", "/v1/notes"),
            ("POST", "/v1/changesets"),
            ("POST", "/v1/merge"),
            ("POST", "/v1/rebase"),
            ("POST", "/v1/landed-copies"),
        ] {
            assert!(!leaves_as_is(m, p), "{m} {p}");
        }
    }
}
