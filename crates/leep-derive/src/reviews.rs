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
    check_comment, check_source, delegated_ancestors_key, delegated_reviewer_key, review_key,
    DelegatedAncestors, DelegatedReviewer, Review, ReviewSource, DELEGATED_ANCESTORS_KIND,
    DELEGATED_REVIEWER_KIND, REVIEW_KIND, REVIEW_SOURCE_KIND,
};
use leep_core::review_index::{Posted, ReviewRef, REVIEW_INDEX_KIND};
use leep_core::store::{unix_now, DerivedRow};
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

/// Rows one lookup of many names.
const LOOKUP_BATCH: usize = 512;

impl Repo {
    /// Store `review` for `id`, replacing the reviewer's earlier verdict.
    /// `posted` is the token it was posted with, kept in its index row.
    pub async fn put_review(&self, id: ChangesetId, review: &Review, posted: Posted) -> Result<()> {
        self.rescue_changesets(&[id], crate::changeset_gc::RescueBy::Attest)
            .await?;
        self.get_changeset(id).await?;
        check_comment(&review.comment)?;
        // The index row first: a write that stops between the two leaves a
        // row without its review, which counts for nothing, never a review
        // that the index does not know (ADR 0128).
        let index = ReviewRef::new(id, review, posted);
        let rows = [
            DerivedRow::new(REVIEW_INDEX_KIND, index.key(), index.encode().into()),
            DerivedRow::new(
                REVIEW_KIND,
                review_key(id, &review.reviewer),
                review.encode().into(),
            ),
        ];
        self.meta().put_derived_declared(REVIEW_KIND, &rows).await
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
                &review_key(id, reviewer),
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
            .get_derived(REVIEW_SOURCE_KIND, &review_key(id, reviewer))
            .await?;
        Ok(row.and_then(|b| ReviewSource::decode(&b).ok()))
    }

    /// `reviewer`'s current verdict on `id`, if any.
    pub async fn get_review(&self, id: ChangesetId, reviewer: &str) -> Result<Option<Review>> {
        match self
            .meta()
            .get_derived(REVIEW_KIND, &review_key(id, reviewer))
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
                expires: r.expires,
                ancestors: ancestors.to_vec(),
            };
            let key = delegated_ancestors_key(&r.jti);
            meta.put_derived(DELEGATED_ANCESTORS_KIND, &key, Bytes::from(row.encode()))
                .await?;
            self.drop_expired_rows(DELEGATED_ANCESTORS_KIND, key, |v| {
                DelegatedAncestors::decode(v).ok().map(|a| a.expires)
            })
            .await;
        }
        meta.put_derived(DELEGATED_REVIEWER_KIND, &key, Bytes::from(r.encode()))
            .await?;
        self.drop_expired_rows(DELEGATED_REVIEWER_KIND, key, |v| {
            DelegatedReviewer::decode(v).ok().map(|r| r.expires)
        })
        .await;
        Ok(())
    }

    /// Remove the rows of `kind` among the next [`EXPIRED_PAGE`] after `key`
    /// whose token, by `expires`, expired long ago. Keys are hashes, so each
    /// new row looks at another part of the table, and no job has to scan it.
    /// Housekeeping: a failure is logged and does not fail the review.
    async fn drop_expired_rows(
        &self,
        kind: &str,
        key: Hash,
        expires: impl Fn(&[u8]) -> Option<i64>,
    ) {
        if let Err(e) = self.try_drop_expired_rows(kind, key, expires).await {
            tracing::warn!(kind, error = %e, "could not remove expired reviewer rows");
        }
    }

    async fn try_drop_expired_rows(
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

    /// The ids of the tokens above each of the tokens `jtis`, where a row
    /// says: none for a token with nothing above it, or whose review an
    /// older server stored. A row that does not decode counts as absent and
    /// is logged: without it, an id above its token does not end a verdict.
    pub async fn delegated_ancestors(&self, jtis: &[&str]) -> Result<HashMap<String, Vec<String>>> {
        let mut out = HashMap::new();
        for chunk in jtis.chunks(LOOKUP_BATCH) {
            let keys: Vec<_> = chunk.iter().map(|j| delegated_ancestors_key(j)).collect();
            let rows = self
                .meta()
                .get_derived_many(DELEGATED_ANCESTORS_KIND, &keys)
                .await?;
            for (jti, row) in chunk.iter().zip(rows) {
                match row.map(|b| DelegatedAncestors::decode(&b)) {
                    Some(Ok(a)) => {
                        out.insert(a.jti, a.ancestors);
                    }
                    Some(Err(e)) => tracing::warn!(
                        jti,
                        error = %e,
                        "a {DELEGATED_ANCESTORS_KIND} row does not decode"
                    ),
                    None => {}
                }
            }
        }
        Ok(out)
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

    /// [`Self::delegated_reviewers`] for the identities `names` alone, in
    /// batched lookups.
    pub async fn delegated_reviewers_named(
        &self,
        names: &[&str],
        now: i64,
    ) -> Result<Vec<DelegatedReviewer>> {
        let mut out = Vec::new();
        for chunk in names.chunks(LOOKUP_BATCH) {
            let keys: Vec<_> = chunk.iter().map(|n| delegated_reviewer_key(n)).collect();
            let rows = self
                .meta()
                .get_derived_many(DELEGATED_REVIEWER_KIND, &keys)
                .await?;
            out.extend(
                chunk
                    .iter()
                    .zip(rows)
                    .filter_map(|(n, v)| Some((n, DelegatedReviewer::decode(&v?).ok()?)))
                    .filter(|(n, r)| r.name == **n && now < r.expires)
                    .map(|(_, r)| r),
            );
        }
        Ok(out)
    }

    /// The stored reviews of each of `ids` by each of `reviewers`, read in
    /// batched lookups instead of one per pair. Rows that do not decode or
    /// name another reviewer are left out; ids with none are left out.
    pub async fn reviews_by(
        &self,
        ids: &[ChangesetId],
        reviewers: &[String],
    ) -> Result<HashMap<ChangesetId, Vec<Review>>> {
        Ok(self.reviews_by_noting(ids, reviewers).await?.0)
    }

    /// [`Self::reviews_by`], also naming each (changeset, reviewer) whose
    /// row is stored but does not decode or names another reviewer: a
    /// verdict that was given and cannot be read, which a land policy must
    /// not take for no verdict.
    pub async fn reviews_by_noting(
        &self,
        ids: &[ChangesetId],
        reviewers: &[String],
    ) -> Result<(
        HashMap<ChangesetId, Vec<Review>>,
        Vec<(ChangesetId, String)>,
    )> {
        let mut out = HashMap::new();
        let mut bad = Vec::new();
        // The pairs are numbered, not collected: a page of requests times
        // thousands of reviewers.
        let total = ids.len() * reviewers.len();
        for start in (0..total).step_by(LOOKUP_BATCH) {
            let chunk: Vec<(ChangesetId, &str)> = (start..total.min(start + LOOKUP_BATCH))
                .map(|i| {
                    let name = &reviewers[i % reviewers.len()];
                    (ids[i / reviewers.len()], name.as_str())
                })
                .collect();
            self.read_reviews(&chunk, &mut out, &mut bad).await?;
        }
        Ok((out, bad))
    }

    /// [`Self::reviews_by`] for each (changeset, reviewer) of `pairs`.
    pub async fn reviews_at(
        &self,
        pairs: &[(ChangesetId, &str)],
    ) -> Result<HashMap<ChangesetId, Vec<Review>>> {
        Ok(self.reviews_at_noting(pairs).await?.0)
    }

    /// [`Self::reviews_at`], naming the rows that cannot be read as
    /// [`Self::reviews_by_noting`] does.
    pub async fn reviews_at_noting(
        &self,
        pairs: &[(ChangesetId, &str)],
    ) -> Result<(
        HashMap<ChangesetId, Vec<Review>>,
        Vec<(ChangesetId, String)>,
    )> {
        let mut out = HashMap::new();
        let mut bad = Vec::new();
        for chunk in pairs.chunks(LOOKUP_BATCH) {
            self.read_reviews(chunk, &mut out, &mut bad).await?;
        }
        Ok((out, bad))
    }

    async fn read_reviews(
        &self,
        pairs: &[(ChangesetId, &str)],
        out: &mut HashMap<ChangesetId, Vec<Review>>,
        bad: &mut Vec<(ChangesetId, String)>,
    ) -> Result<()> {
        let keys: Vec<Hash> = pairs.iter().map(|(id, r)| review_key(*id, r)).collect();
        let rows = self.meta().get_derived_many(REVIEW_KIND, &keys).await?;
        for ((id, name), row) in pairs.iter().zip(rows) {
            let Some(row) = row else {
                continue;
            };
            match Review::decode(&row) {
                Ok(review) if review.reviewer == *name => {
                    out.entry(*id).or_default().push(review);
                }
                _ => {
                    tracing::warn!(changeset = %id, reviewer = %name, "a review row does not decode");
                    bad.push((*id, name.to_string()));
                }
            }
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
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
                let row = DelegatedAncestors {
                    jti: row.jti,
                    expires,
                    ancestors: vec!["parent".into()],
                };
                let key = delegated_ancestors_key(&row.jti);
                repo.meta()
                    .put_derived(DELEGATED_ANCESTORS_KIND, &key, row.encode().into())
                    .await
                    .unwrap();
            }
        }
        assert_eq!(repo.delegated_reviewers(now).await.unwrap().len(), 5000);
        for i in 0..500 {
            let r = reviewer(format!("new/{i}"), now + 3600);
            let above = ["parent".to_string()];
            repo.note_delegated_reviewer(&r, &above).await.unwrap();
        }
        assert_eq!(repo.delegated_reviewers(now).await.unwrap().len(), 5500);
        // One with nothing above it leaves no ancestors row.
        let bare = reviewer("bare/0".into(), now + 3600);
        repo.note_delegated_reviewer(&bare, &[]).await.unwrap();

        let reviewers = repo.delegated_reviewers(i64::MIN).await.unwrap();
        let rows = repo
            .meta()
            .list_derived(DELEGATED_ANCESTORS_KIND, None, 10_000)
            .await
            .unwrap();
        let above = rows
            .iter()
            .map(|(_, v)| DelegatedAncestors::decode(v).unwrap().jti);
        let names = reviewers.into_iter().map(|r| r.name);
        for (what, names, bare) in [
            ("reviewer", names.collect::<Vec<_>>(), 1),
            ("ancestors", above.collect(), 0),
        ] {
            let count = |kind: &str| names.iter().filter(|n| n.starts_with(kind)).count();
            assert_eq!(
                ["just/", "live/", "new/", "bare/"].map(count),
                [20, 5000, 500, bare],
                "{what}"
            );
            let old = count("old/");
            assert!(old <= 10, "{old} of 2000 expired {what} rows are left");
        }
    }

    /// A crash after the ancestors of a newer token were written leaves the
    /// older token's record whole, and its ancestors are still its own.
    #[tokio::test]
    async fn a_half_written_record_leaves_the_one_before_it() {
        use leep_testkit::{Fault, FaultPlan, FaultyMetaStore, Op};
        let plan = FaultPlan::new(1);
        let repo = Repo::new(
            Arc::new(leep_core::memory::MemoryBlobStore::new()),
            Arc::new(FaultyMetaStore::new(
                Arc::new(leep_core::memory::MemoryMetaStore::new()),
                plan.clone(),
            )),
        );
        let now = unix_now();
        let first = reviewer("a/rev".into(), now + 600);
        let newer = DelegatedReviewer {
            jti: "newer".into(),
            expires: now + 3600,
            ..first.clone()
        };
        let note = |r: DelegatedReviewer, above: &'static str| {
            let repo = repo.clone();
            async move { repo.note_delegated_reviewer(&r, &[above.into()]).await }
        };
        note(first.clone(), "x").await.unwrap();
        // Its ancestors are written, its own row is not.
        plan.script(Op::PutDerived, plan.calls(Op::PutDerived) + 2, Fault::Fail);
        note(newer.clone(), "y").await.unwrap_err();
        let above = repo.delegated_ancestors(&["a/rev", "newer"]).await.unwrap();
        assert_eq!(
            (&*above["a/rev"], &*above["newer"]),
            (&["x".to_string()][..], &["y".to_string()][..])
        );
        assert_eq!(repo.delegated_reviewers(now).await.unwrap(), [first]);
        note(newer.clone(), "y").await.unwrap();
        assert_eq!(repo.delegated_reviewers(now).await.unwrap(), [newer]);
    }

    #[tokio::test]
    async fn an_ancestors_row_that_does_not_decode_counts_as_absent() {
        let repo = Repo::new(
            Arc::new(leep_core::memory::MemoryBlobStore::new()),
            Arc::new(leep_core::memory::MemoryMetaStore::new()),
        );
        let row = |n: usize| DelegatedAncestors {
            jti: format!("{n}"),
            expires: i64::MAX,
            ancestors: vec!["above".into(); n],
        };
        let most = leep_core::agent::MAX_DEPTH;
        let rows = [
            ("8", row(most).encode()),
            ("9", row(most + 1).encode()),
            ("bad", vec![0xFF]),
        ];
        for (jti, value) in rows {
            repo.meta()
                .put_derived(
                    DELEGATED_ANCESTORS_KIND,
                    &delegated_ancestors_key(jti),
                    value.into(),
                )
                .await
                .unwrap();
        }
        let above = repo
            .delegated_ancestors(&["8", "9", "bad", "none"])
            .await
            .unwrap();
        assert_eq!(
            above.into_iter().collect::<Vec<_>>(),
            [("8".into(), row(most).ancestors)]
        );
    }

    /// Removing old rows is housekeeping: a store that refuses it does not
    /// cost the reviewer their review.
    #[tokio::test]
    async fn a_review_is_noted_when_old_rows_cannot_be_removed() {
        use leep_testkit::{Fault, FaultPlan, FaultyMetaStore, Op};
        let plan = FaultPlan::new(1);
        let repo = Repo::new(
            Arc::new(leep_core::memory::MemoryBlobStore::new()),
            Arc::new(FaultyMetaStore::new(
                Arc::new(leep_core::memory::MemoryMetaStore::new()),
                plan.clone(),
            )),
        );
        plan.rate(&[Op::ListDerived], 1000, Fault::Fail);
        let r = reviewer("new/0".into(), unix_now() + 3600);
        repo.note_delegated_reviewer(&r, &["parent".into()])
            .await
            .unwrap();
        assert_eq!(plan.calls(Op::ListDerived), 2);
        plan.clear();
        let noted = repo.delegated_reviewers(unix_now()).await.unwrap();
        assert_eq!(noted, [r]);
        let above = repo.delegated_ancestors(&["new/0"]).await.unwrap();
        assert_eq!(above["new/0"], ["parent"]);
    }
}
