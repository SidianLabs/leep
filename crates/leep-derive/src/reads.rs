//! Who may read what. Every reader may read any changeset, file and ref
//! today (ADR 0112 limits writes only), so [`may_read`] answers yes; it is
//! the one place to narrow when reads are.

use leep_core::ChangesetId;

/// Where a path is read: under a ref, or in a changeset.
#[derive(Clone, Copy, Debug)]
pub enum ReadAt<'a> {
    Ref(&'a str),
    Changeset(ChangesetId),
}

/// Whether the caller may read `path` at `at`. A caller refused is told
/// nothing about it: what reads it leaves it out without a word.
pub fn may_read(principal: Option<&str>, _at: ReadAt<'_>, path: &str) -> bool {
    #[cfg(test)]
    if refused_in_tests(principal, path) {
        return false;
    }
    let _ = (principal, path);
    true
}

/// (principal, path) pairs [`may_read`] refuses in tests, so code that
/// filters by it can be tested before any reader is refused for real.
#[cfg(test)]
static REFUSED: std::sync::Mutex<Vec<(String, String)>> = std::sync::Mutex::new(Vec::new());

/// Refuse `principal` the file `path`, for the rest of the test process:
/// use a principal no other test uses.
#[cfg(test)]
pub(crate) fn refuse_in_tests(principal: &str, path: &str) {
    REFUSED
        .lock()
        .unwrap()
        .push((principal.to_string(), path.to_string()));
}

#[cfg(test)]
fn refused_in_tests(principal: Option<&str>, path: &str) -> bool {
    let Some(who) = principal else {
        return false;
    };
    REFUSED
        .lock()
        .unwrap()
        .iter()
        .any(|(p, f)| p == who && f == path)
}
