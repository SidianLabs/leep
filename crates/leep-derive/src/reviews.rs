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
    check_comment, check_source, delegated_ancestors_key, delegated_reviewer_key,
    DelegatedAncestors, DelegatedReviewer, Review, ReviewSource, DELEGATED_ANCESTORS_KIND,
    DELEGATED_REVIEWER_KIND, REVIEW_KIND, REVIEW_SOURCE_KIND,
};
use leep_core::{ChangesetId, Hash, Result};

use crate::Repo;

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
    /// `ancestors` are the ids of the tokens above its token.
    pub async fn note_delegated_reviewer(
        &self,
        r: &DelegatedReviewer,
        ancestors: &[String],
    ) -> Result<()> {
        let key = delegated_reviewer_key(&r.name);
        let meta = self.meta();
        if let Some(old) = meta.get_derived(DELEGATED_REVIEWER_KIND, &key).await? {
            if DelegatedReviewer::decode(&old).is_ok_and(|o| o.expires >= r.expires) {
                return Ok(());
            }
        }
        // First: a crash between the two leaves a row nobody reads, never a
        // reviewer whose ancestors are unknown.
        if !ancestors.is_empty() {
            let row = DelegatedAncestors {
                jti: r.jti.clone(),
                ancestors: ancestors.to_vec(),
            };
            let key = delegated_ancestors_key(&r.jti);
            meta.put_derived(DELEGATED_ANCESTORS_KIND, &key, Bytes::from(row.encode()))
                .await?;
        }
        meta.put_derived(DELEGATED_REVIEWER_KIND, &key, Bytes::from(r.encode()))
            .await
    }

    /// The ids of the tokens above each of the tokens `jtis`, where a row
    /// says: none for a token with nothing above it, or whose review an
    /// older server stored. Rows that do not decode count as absent.
    pub async fn delegated_ancestors(
        &self,
        jtis: &[String],
    ) -> Result<HashMap<String, Vec<String>>> {
        let keys: Vec<_> = jtis.iter().map(|j| delegated_ancestors_key(j)).collect();
        let rows = self
            .meta()
            .get_derived_many(DELEGATED_ANCESTORS_KIND, &keys)
            .await?;
        Ok(rows
            .into_iter()
            .flatten()
            .filter_map(|b| DelegatedAncestors::decode(&b).ok())
            .map(|a| (a.jti, a.ancestors))
            .collect())
    }

    /// Up to `limit` delegated identities that have reviewed here, in key
    /// order. Rows that do not decode are skipped.
    pub async fn delegated_reviewers(&self, limit: usize) -> Result<Vec<DelegatedReviewer>> {
        let mut out = Vec::new();
        let mut after = None;
        while out.len() < limit {
            let page = self
                .meta()
                .list_derived(DELEGATED_REVIEWER_KIND, after, 1000.min(limit))
                .await?;
            let Some((last, _)) = page.last() else {
                break;
            };
            after = Some(*last);
            let short = page.len() < 1000.min(limit);
            out.extend(
                page.into_iter()
                    .filter_map(|(_, v)| DelegatedReviewer::decode(&v).ok()),
            );
            if short {
                break;
            }
        }
        out.truncate(limit);
        Ok(out)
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
        let pairs: Vec<(ChangesetId, &String)> = ids
            .iter()
            .flat_map(|id| reviewers.iter().map(move |r| (*id, r)))
            .collect();
        let mut out: HashMap<ChangesetId, Vec<Review>> = HashMap::new();
        for chunk in pairs.chunks(BATCH) {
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
