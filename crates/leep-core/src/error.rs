use thiserror::Error;

use crate::api::LandRefusal;
use crate::ChangesetId;

#[derive(Debug, Error)]
pub enum Error {
    #[error("invalid path {0:?}: {1}")]
    InvalidPath(String, &'static str),
    #[error("invalid hash: {0}")]
    InvalidHash(String),
    /// Caller error: malformed or inconsistent input. Maps to HTTP 400.
    #[error("invalid input: {0}")]
    Invalid(String),
    /// A well-formed request a land policy refuses (review, signatures,
    /// forward-only): nothing is wrong with the input, the target ref's
    /// rules are not met yet. Maps to HTTP 422, with the `code` its marker
    /// text names (ADR 0085).
    #[error("{0}")]
    Policy(String),
    /// A concurrent update won repeatedly; retrying later can succeed. Maps
    /// to HTTP 409.
    #[error("conflict: {0}")]
    Conflict(String),
    /// A land id the ref already recorded for another changeset (ADR 0057).
    /// Maps to HTTP 400 like `Invalid`, with the same text, and carries the
    /// record so clients get it as data ([`LandRefusal`]).
    #[error(
        "invalid input: land id {} already landed {}; use a new land id to land {requested}",
        .refusal.land_id,
        .refusal.changeset
    )]
    LandIdReused {
        refusal: Box<LandRefusal>,
        /// The changeset this land asked for.
        requested: ChangesetId,
    },
    #[error("not found: {0}")]
    NotFound(String),
    /// The index a query needs is further behind than the query may scan
    /// without it (ADR 0058); retrying after `retry_after_ms` can succeed.
    /// Maps to HTTP 503 with `Retry-After`.
    #[error("indexing: {kind} is {behind} changesets behind; retry in {}s", retry_after_ms.div_ceil(1000))]
    Indexing {
        /// The index group's lease name, such as `history-tree-v4`.
        kind: String,
        /// Generations between the requested changeset and the newest one
        /// indexed (a lower bound when that was too far to find).
        behind: u64,
        retry_after_ms: u64,
    },
    /// Refused before any work because one of the server's limits is full
    /// (ADR 0060), such as a ref's land queue: nothing was done, and the
    /// same request may be sent again after `retry_after_ms`. Maps to HTTP
    /// 503, code `unavailable`, with `Retry-After` and `Leep-Refused:
    /// {refused}`.
    #[error("{message}")]
    Refused {
        /// The `Leep-Refused` value, such as
        /// [`crate::api::REFUSED_ADMISSION`].
        refused: &'static str,
        retry_after_ms: u64,
        message: String,
    },
    #[error("encoding error: {0}")]
    Encoding(String),
    #[error("storage error: {0}")]
    Storage(String),
    #[error("{0}")]
    Other(String),
}

pub type Result<T, E = Error> = std::result::Result<T, E>;

/// Ends the [`Error::missing_named_blob`] text.
const NAMED_BY_A_STORED_TREE: &str = " named by a stored tree";

impl Error {
    /// A tree node missing below a changeset that exists. No route takes a
    /// tree hash, so this is never about what a client named.
    pub fn missing_tree(tree: impl std::fmt::Display) -> Error {
        Error::NotFound(format!("tree {tree}"))
    }

    /// A content a stored tree names that the store lacks.
    pub fn missing_named_blob(blob: impl std::fmt::Display) -> Error {
        Error::NotFound(format!("blob {blob}{NAMED_BY_A_STORED_TREE}"))
    }

    /// Whether this is [`Error::missing_tree`] or
    /// [`Error::missing_named_blob`]: damage or a lost read on the server,
    /// not an answer about what the client asked for. A missing changeset,
    /// ref, path or blob the client named reads otherwise.
    pub fn is_internal_missing(&self) -> bool {
        let Error::NotFound(m) = self else {
            return false;
        };
        let hash = |h: &str| h.len() == 64 && h.bytes().all(|b| b.is_ascii_hexdigit());
        if let Some(h) = m.strip_prefix("tree ") {
            return hash(h);
        }
        m.strip_prefix("blob ")
            .and_then(|r| r.strip_suffix(NAMED_BY_A_STORED_TREE))
            .is_some_and(hash)
    }
}

impl From<postcard::Error> for Error {
    fn from(e: postcard::Error) -> Self {
        Error::Encoding(e.to_string())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::Hash;

    #[test]
    fn internal_missing_is_what_its_constructors_make() {
        let h = Hash([0xab; 32]);
        assert!(Error::missing_tree(h).is_internal_missing());
        assert!(Error::missing_named_blob(h).is_internal_missing());
        // What a client named is not.
        for m in [
            format!("blob {h}"),
            format!("changeset {h}"),
            format!("file a/b at {h}"),
            "tree abc".to_string(),
            "tree a/b".to_string(),
        ] {
            assert!(!Error::NotFound(m.clone()).is_internal_missing(), "{m}");
        }
        assert!(!Error::Invalid(format!("tree {h}")).is_internal_missing());
    }
}
