//! Storage of review attestations (ADR 0011).
//!
//! Like signatures, a review is a derived-data row beside the changeset, not a
//! changeset field. The row key hashes the changeset id and the reviewer's
//! name, so each reviewer owns one row: a second verdict overwrites the first
//! (a reviewer can change their mind) and two reviewers never race. The server
//! knows its principals, so it lists a changeset's reviews with one lookup per
//! principal.

use std::collections::HashMap;

use bytes::Bytes;
use leep_core::review::{
    check_comment, check_source, delegated_reviewer_key, DelegatedReviewer, Review, ReviewSource,
    DELEGATED_REVIEWER_KIND, REVIEW_KIND, REVIEW_SOURCE_KIND,
};
use leep_core::store::unix_now;
use leep_core::{ChangesetId, Hash, Result};

use crate::Repo;

/// How long after a reviewing token expired its row stays. The writer's clock
/// decides, and a reader whose clock is behind may still count the row, so it
/// is far more than servers' clocks should ever differ by (ADR 0119).
const EXPIRED_MARGIN_SECS: i64 = 24 * 3600;
/// Rows one new row looks at for expired ones. One small read beside the
/// write, yet expired rows settle at about one for every hundred live ones:
/// there a new row removes one on average, as fast as they come.
const EXPIRED_PAGE: usize = 100;

pub(crate) fn storage_key(id: ChangesetId, reviewer: &str) -> Hash {
    let mut bytes = Vec::with_capacity(32 + reviewer.len());
    bytes.extend_from_slice(id.0.as_bytes());
    bytes.extend_from_slice(reviewer.as_bytes());
    Hash::of_object("review", &bytes)
}

impl Repo {
    /// Store `review` for `id`, replacing the reviewer's earlier verdict.
    pub async fn put_review(&self, id: ChangesetId, review: &Review) -> Result<()> {
        self.rescue_changesets(&[id], crate::changeset_gc::RescueBy::Attest)
            .await?;
        self.get_changeset(id).await?;
        check_comment(&review.comment)?;
        self.meta()
            .put_derived(
                REVIEW_KIND,
                &storage_key(id, &review.reviewer),
                Bytes::from(review.encode()),
            )
            .await
    }

    /// Store where `reviewer`'s review of `id` came from (ADR 0063).
    pub async fn put_review_source(
        &self,
        id: ChangesetId,
        reviewer: &str,
        source: &ReviewSource,
    ) -> Result<()> {
        check_source(&source.source)?;
        self.meta()
            .put_derived(
                REVIEW_SOURCE_KIND,
                &storage_key(id, reviewer),
                Bytes::from(source.encode()),
            )
            .await
    }

    /// Where `reviewer`'s review of `id` came from, if a row says. A row that
    /// does not decode counts as absent.
    pub async fn get_review_source(
        &self,
        id: ChangesetId,
        reviewer: &str,
    ) -> Result<Option<ReviewSource>> {
        let row = self
            .meta()
            .get_derived(REVIEW_SOURCE_KIND, &storage_key(id, reviewer))
            .await?;
        Ok(row.and_then(|b| ReviewSource::decode(&b).ok()))
    }

    /// `reviewer`'s current verdict on `id`, if any.
    pub async fn get_review(&self, id: ChangesetId, reviewer: &str) -> Result<Option<Review>> {
        match self
            .meta()
            .get_derived(REVIEW_KIND, &storage_key(id, reviewer))
            .await?
        {
            Some(b) => Ok(Some(Review::decode(&b)?)),
            None => Ok(None),
        }
    }

    /// Record that delegated identity `r.name` reviewed here (ADR 0119),
    /// keeping the later-expiring of this and any earlier record.
    pub async fn note_delegated_reviewer(&self, r: &DelegatedReviewer) -> Result<()> {
        let key = delegated_reviewer_key(&r.name);
        let meta = self.meta();
        if let Some(old) = meta.get_derived(DELEGATED_REVIEWER_KIND, &key).await? {
            if DelegatedReviewer::decode(&old).is_ok_and(|o| o.expires >= r.expires) {
                return Ok(());
            }
        }
        meta.put_derived(DELEGATED_REVIEWER_KIND, &key, Bytes::from(r.encode()))
            .await?;
        // Housekeeping, which must not fail the review.
        let expires = |v: &[u8]| DelegatedReviewer::decode(v).ok().map(|r| r.expires);
        if let Err(e) = self
            .drop_expired_rows(DELEGATED_REVIEWER_KIND, key, expires)
            .await
        {
            tracing::warn!(error = %e, "could not remove expired reviewer rows");
        }
        Ok(())
    }

    /// Remove the rows of `kind` among the next [`EXPIRED_PAGE`] after `key`
    /// whose token, by `expires`, expired long ago. Keys are hashes, so each
    /// new row looks at another part of the table, and no job has to scan it.
    async fn drop_expired_rows(
        &self,
        kind: &str,
        key: Hash,
        expires: impl Fn(&[u8]) -> Option<i64>,
    ) -> Result<()> {
        let before = unix_now() - EXPIRED_MARGIN_SECS;
        let meta = self.meta();
        let mut page = meta.list_derived(kind, Some(key), EXPIRED_PAGE).await?;
        // Past the last key the first ones are next.
        let left = EXPIRED_PAGE - page.len();
        if left > 0 {
            page.extend(meta.list_derived(kind, None, left).await?);
        }
        page.retain(|(_, v)| expires(v).is_some_and(|e| e < before));
        if !page.is_empty() {
            // A row written again meanwhile has another value and stays.
            meta.delete_derived_values(kind, &page).await?;
        }
        Ok(())
    }

    /// The delegated identities that have reviewed here with a token that is
    /// live at `now`, in key order. All of them: one left out would be a
    /// verdict that silently does not count. Rows that do not decode are
    /// skipped.
    pub async fn delegated_reviewers(&self, now: i64) -> Result<Vec<DelegatedReviewer>> {
        const PAGE: usize = 1000;
        let mut out = Vec::new();
        let mut after = None;
        loop {
            let page = self
                .meta()
                .list_derived(DELEGATED_REVIEWER_KIND, after, PAGE)
                .await?;
            let full = page.len() == PAGE;
            after = page.last().map(|(key, _)| *key);
            out.extend(
                page.into_iter()
                    .filter_map(|(_, v)| DelegatedReviewer::decode(&v).ok())
                    .filter(|r| now < r.expires),
            );
            if !full {
                return Ok(out);
            }
        }
    }

    /// The stored reviews of each of `ids` by each of `reviewers`, read in
    /// batched lookups instead of one per pair. Rows that do not decode or
    /// name another reviewer count as absent; ids with none are left out.
    pub async fn reviews_by(
        &self,
        ids: &[ChangesetId],
        reviewers: &[String],
    ) -> Result<HashMap<ChangesetId, Vec<Review>>> {
        const BATCH: usize = 512;
        let mut out: HashMap<ChangesetId, Vec<Review>> = HashMap::new();
        // The pairs are numbered, not collected: a page of requests times
        // thousands of reviewers.
        let total = ids.len() * reviewers.len();
        for start in (0..total).step_by(BATCH) {
            let chunk: Vec<(ChangesetId, &String)> = (start..total.min(start + BATCH))
                .map(|i| (ids[i / reviewers.len()], &reviewers[i % reviewers.len()]))
                .collect();
            let keys: Vec<Hash> = chunk.iter().map(|(id, r)| storage_key(*id, r)).collect();
            let rows = self.meta().get_derived_many(REVIEW_KIND, &keys).await?;
            for ((id, name), row) in chunk.iter().zip(rows) {
                let Some(review) = row.and_then(|b| Review::decode(&b).ok()) else {
                    continue;
                };
                if &review.reviewer == *name {
                    out.entry(*id).or_default().push(review);
                }
            }
        }
        Ok(out)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::BTreeMap;
    use std::sync::Arc;

    fn reviewer(name: String, expires: i64) -> DelegatedReviewer {
        DelegatedReviewer {
            jti: name.clone(),
            name,
            expires,
        }
    }

    /// Agent names are many and short-lived: what they leave behind goes
    /// once their token expired, and nothing that may still count does.
    #[tokio::test]
    async fn rows_of_expired_reviewers_are_removed_and_live_ones_all_read() {
        let repo = Repo::new(
            Arc::new(leep_core::memory::MemoryBlobStore::new()),
            Arc::new(leep_core::memory::MemoryMetaStore::new()),
        );
        let now = unix_now();
        // Planted, so that writing them removes nothing yet.
        let planted = [
            ("old", now - 2 * EXPIRED_MARGIN_SECS, 2000),
            ("just", now - EXPIRED_MARGIN_SECS / 2, 20),
            ("live", now + 3600, 5000),
        ];
        for (kind, expires, n) in planted {
            for i in 0..n {
                let row = reviewer(format!("{kind}/{i}"), expires);
                let key = delegated_reviewer_key(&row.name);
                repo.meta()
                    .put_derived(DELEGATED_REVIEWER_KIND, &key, row.encode().into())
                    .await
                    .unwrap();
            }
        }
        assert_eq!(repo.delegated_reviewers(now).await.unwrap().len(), 5000);
        for i in 0..500 {
            let r = reviewer(format!("new/{i}"), now + 3600);
            repo.note_delegated_reviewer(&r).await.unwrap();
        }
        assert_eq!(repo.delegated_reviewers(now).await.unwrap().len(), 5500);
        let mut left = BTreeMap::new();
        for r in repo.delegated_reviewers(i64::MIN).await.unwrap() {
            let kind = r.name.split('/').next().unwrap().to_string();
            *left.entry(kind).or_insert(0) += 1;
        }
        assert_eq!((left["just"], left["live"], left["new"]), (20, 5000, 500));
        let old = left.get("old").copied().unwrap_or(0);
        assert!(
            old <= 10,
            "{old} of 2000 rows of expired reviewers are left"
        );
    }
}
