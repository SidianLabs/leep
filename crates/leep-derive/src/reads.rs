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
pub fn may_read(_principal: Option<&str>, _at: ReadAt<'_>, _path: &str) -> bool {
    true
}
