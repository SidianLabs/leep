//! Whether a command had changed anything lasting before it failed, for
//! the words an error from a failed write ends with: "nothing was changed"
//! only where that is true.
//!
//! A lasting change is a file of the working copy written or removed
//! ([`crate::materialize::write_file`], [`crate::materialize::remove_file`]),
//! one of leep's own records saved ([`crate::state::atomic_write`] and its
//! kin), or something moved or added on the server (a ref, a land, a note,
//! a review). Commands that also write files some other way say so at their
//! start ([`unknown`]), and then nothing is claimed either way.

use std::sync::atomic::{AtomicU8, Ordering};

const CHANGED: u8 = 1;
const UNKNOWN: u8 = 2;

static SEEN: AtomicU8 = AtomicU8::new(0);

/// Something lasting was changed.
pub fn changed() {
    SEEN.fetch_or(CHANGED, Ordering::Relaxed);
}

/// This command writes files in ways [`changed`] does not hear of.
pub fn unknown() {
    SEEN.fetch_or(UNKNOWN, Ordering::Relaxed);
}

/// What is known of the changes so far.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum SoFar {
    Nothing,
    Something,
    Unknown,
}

pub fn so_far() -> SoFar {
    let seen = SEEN.load(Ordering::Relaxed);
    if seen & CHANGED != 0 {
        SoFar::Something
    } else if seen & UNKNOWN != 0 {
        SoFar::Unknown
    } else {
        SoFar::Nothing
    }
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

/// `r`, noting a change when it is `Ok`: for a request that changes
/// something on the server.
pub fn after<T, E>(r: Result<T, E>) -> Result<T, E> {
    if r.is_ok() {
        changed();
    }
    r
}
