//! The review lineage rule (ADR 0113): no identity approves or rejects a
//! changeset created by itself, its ancestors or its descendants (or, when
//! the review policy says so, its siblings), and no review request asks
//! one of them.
//!
//! The author is the principal the server recorded when the changeset was
//! stored (`created-by-v1`, through server rebases), never the free-form
//! `author` field a client writes. A changeset stored without
//! authentication has no recorded creator and is not refused.

use axum::http::StatusCode;
use axum::response::Response;
use leep_core::api::error_code;
use leep_core::lineage::{self, Relation};
use leep_core::ChangesetId;
use leep_derive::Repo;

use crate::reload::RuntimeConfig;

/// Whether `siblings` count, from the review policy.
pub(crate) fn siblings(config: &RuntimeConfig) -> bool {
    config.review.as_ref().is_some_and(|s| s.lineage_siblings())
}

/// The refusal text when `reviewer` is family of `id`'s creator.
pub(crate) async fn check(
    repo: &Repo,
    id: ChangesetId,
    reviewer: &str,
    siblings: bool,
) -> leep_core::Result<Option<String>> {
    let Some(made) = repo.created_by_through_rebases(id).await? else {
        return Ok(None);
    };
    Ok(refusal_text(reviewer, &made.principal, siblings))
}

/// The refusal text when `reviewer` is family of `author`.
pub(crate) fn refusal_text(reviewer: &str, author: &str, siblings: bool) -> Option<String> {
    let rel: Relation = lineage::relation(reviewer, author, siblings)?;
    Some(lineage::refusal(reviewer, author, rel))
}

/// The 403 a refused verdict or request answers with.
pub(crate) fn forbidden(text: &str) -> Response {
    crate::auth::reject(StatusCode::FORBIDDEN, error_code::REVIEW_LINEAGE, text)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn family_is_refused_and_strangers_are_not() {
        assert!(refusal_text("o", "o/w", false).is_some());
        assert!(refusal_text("o/w", "o", false).is_some());
        assert!(refusal_text("o/w", "o/w", false).is_some());
        assert!(refusal_text("o/a", "o/b", false).is_none());
        assert!(refusal_text("o/a", "o/b", true).is_some());
        assert!(refusal_text("helium-2", "zen-2", true).is_none());
    }
}
