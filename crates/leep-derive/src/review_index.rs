//! The index from a changeset to its reviewers (ADR 0128): reading it, and
//! filling it for the reviews stored before it. [`Repo::put_review`] writes
//! its rows with each review.

use std::collections::{BTreeSet, HashMap, HashSet};

use bytes::Bytes;
use futures_util::stream::{self, StreamExt, TryStreamExt};
use leep_core::review::{review_key, Review, REVIEW_KIND};
use leep_core::review_index::{
    before_range, complete_key, in_range, index_key, review_hash, Complete, Orphan, Posted,
    ReviewRef, MAX_ORPHANS, REVIEW_INDEX_COMPLETE_KIND, REVIEW_INDEX_KIND,
};
use leep_core::{ChangesetId, Hash, Result};

use crate::Repo;

/// Rows one range read asks for: more than the reviewers of nearly every
/// changeset.
const RANGE_PAGE: usize = 64;
/// Range reads, and the fill's writes, in flight.
const IN_FLIGHT: usize = 8;
/// Changesets the fill hashes with every name at a time.
const FILL_PAGE: usize = 1000;
/// Rows the fill reads at a time.
const FILL_ROWS: usize = 512;

impl Repo {
    /// The marker saying that every stored review has its index row, read on
    /// each call so that an undo or a restore counts from the next decision.
    /// `None`, also for a marker that does not decode, means the reviewers
    /// must be looked up one by one.
    pub async fn review_index_complete(&self) -> Result<Option<Complete>> {
        let row = self
            .meta()
            .get_derived(REVIEW_INDEX_COMPLETE_KIND, &complete_key())
            .await?;
        Ok(row.and_then(|b| {
            Complete::decode(&b)
                .inspect_err(|e| {
                    tracing::warn!(error = %e, "the {REVIEW_INDEX_COMPLETE_KIND} row does not decode")
                })
                .ok()
        }))
    }

    /// Say that every stored review has its index row, but for `orphans`.
    /// Only after a fill, with the guard set or every older server stopped.
    pub async fn mark_review_index_complete(&self, orphans: Vec<Orphan>) -> Result<()> {
        let complete = Complete { orphans }.encode();
        // As a reader will take it: one it refuses would say nothing.
        Complete::decode(&complete)?;
        self.meta()
            .put_derived(REVIEW_INDEX_COMPLETE_KIND, &complete_key(), complete.into())
            .await
    }

    /// Take the marker away: decisions look every reviewer up again.
    pub async fn unmark_review_index(&self) -> Result<()> {
        self.meta()
            .delete_derived_keys(&[REVIEW_INDEX_COMPLETE_KIND], &[complete_key()])
            .await?;
        Ok(())
    }

    /// Who reviewed each of `ids`, by the index and the reviews `complete`
    /// lists apart from it. An id that is missing from the answer has a row
    /// that does not decode, which may hide a name: its reviewers must be
    /// looked up one by one.
    pub async fn indexed_reviewers(
        &self,
        complete: &Complete,
        ids: &[ChangesetId],
    ) -> Result<HashMap<ChangesetId, BTreeSet<String>>> {
        stream::iter(ids.iter().copied())
            .map(|id| async move {
                let Some(mut names) = self.index_range(id).await? else {
                    return Ok(None);
                };
                names.extend(complete.reviewers_of(id).map(String::from));
                Ok(Some((id, names)))
            })
            .buffer_unordered(IN_FLIGHT)
            .try_filter_map(|found| async move { Ok(found) })
            .try_collect()
            .await
    }

    /// The names in `id`'s index rows; `None` if one does not decode.
    async fn index_range(&self, id: ChangesetId) -> Result<Option<BTreeSet<String>>> {
        let mut names = BTreeSet::new();
        let mut after = before_range(id);
        loop {
            let page = self
                .meta()
                .list_derived(REVIEW_INDEX_KIND, after, RANGE_PAGE)
                .await?;
            let more = page.len() == RANGE_PAGE && page.iter().all(|(k, _)| in_range(id, k));
            after = page.last().map(|(k, _)| *k);
            for (_, value) in page.iter().filter(|(k, _)| in_range(id, k)) {
                match ReviewRef::decode(value) {
                    // Another changeset may share the range.
                    Ok(row) if row.changeset == id => {
                        names.insert(row.reviewer);
                    }
                    Ok(_) => {}
                    Err(e) => {
                        tracing::warn!(%id, error = %e, "a {REVIEW_INDEX_KIND} row does not decode");
                        return Ok(None);
                    }
                }
            }
            if !more {
                return Ok(Some(names));
            }
        }
    }

    /// Give every stored review whose row is missing, or is about an earlier
    /// verdict, an index row. `progress` hears how many reviews are left to
    /// match. Safe beside servers that write the rows themselves, and safe to
    /// repeat after a kill.
    ///
    /// A review names its reviewer but not its changeset, so each stored
    /// changeset is hashed with each name, until no review is left over.
    pub async fn fill_review_index(&self, progress: &(dyn Fn(u64) + Sync)) -> Result<FillReport> {
        let mut report = FillReport::default();
        let mut left: HashMap<String, HashSet<Hash>> = HashMap::new();
        let mut after = None;
        loop {
            let page = self
                .meta()
                .list_derived(REVIEW_KIND, after, FILL_PAGE)
                .await?;
            after = page.last().map(|(k, _)| *k);
            let full = page.len() == FILL_PAGE;
            for (key, value) in page {
                report.reviews += 1;
                match Review::decode(&value) {
                    Ok(r) => {
                        left.entry(r.reviewer).or_default().insert(key);
                    }
                    Err(_) if report.undecodable.len() < MAX_ORPHANS => {
                        report.undecodable.push(key)
                    }
                    Err(_) => report.undecodable_unlisted += 1,
                }
            }
            if !full {
                break;
            }
        }
        // Reviews are mostly asked for, so these changesets match most.
        self.fill_from(&self.requested_changesets().await?, &mut left, &mut report)
            .await?;
        let mut after = None;
        while !left.is_empty() {
            progress(left.values().map(|k| k.len() as u64).sum());
            let ids = self.meta().list_changesets(after, FILL_PAGE).await?;
            let Some(last) = ids.last() else { break };
            after = Some(*last);
            self.fill_from(&ids, &mut left, &mut report).await?;
        }
        // The first by key, so that a run again lists the same ones.
        let mut orphans: Vec<(Hash, String)> = left
            .into_iter()
            .flat_map(|(reviewer, keys)| keys.into_iter().map(move |k| (k, reviewer.clone())))
            .collect();
        if orphans.len() > MAX_ORPHANS {
            orphans.select_nth_unstable_by_key(MAX_ORPHANS, |o| o.0);
            report.orphans_unlisted = (orphans.len() - MAX_ORPHANS) as u64;
            orphans.truncate(MAX_ORPHANS);
        }
        orphans.sort_unstable_by_key(|o| o.0);
        report.orphans = orphans
            .into_iter()
            .map(|(review_key, reviewer)| Orphan {
                review_key,
                reviewer,
            })
            .collect();
        Ok(report)
    }

    /// The changesets review requests name, newest request first.
    async fn requested_changesets(&self) -> Result<Vec<ChangesetId>> {
        use leep_core::review_request::ReviewRequestFilter;
        let mut ids = Vec::new();
        if !self.meta().supports_review_requests() {
            return Ok(ids);
        }
        let mut seen = HashSet::new();
        let mut before = None;
        loop {
            let page = self
                .meta()
                .list_review_requests(&ReviewRequestFilter {
                    before,
                    limit: FILL_PAGE,
                    ..Default::default()
                })
                .await?;
            let Some(last) = page.last() else {
                return Ok(ids);
            };
            before = Some(last.id);
            ids.extend(
                page.iter()
                    .map(|r| r.changeset)
                    .filter(|id| seen.insert(*id)),
            );
        }
    }

    /// Take the reviews of `ids` out of `left` and see to their rows.
    async fn fill_from(
        &self,
        ids: &[ChangesetId],
        left: &mut HashMap<String, HashSet<Hash>>,
        report: &mut FillReport,
    ) -> Result<()> {
        for ids in ids.chunks(FILL_PAGE) {
            let found = matches(ids, left);
            for (id, reviewer, key) in &found {
                if let Some(keys) = left.get_mut(reviewer) {
                    keys.remove(key);
                    if keys.is_empty() {
                        left.remove(reviewer);
                    }
                }
                debug_assert_eq!(*key, review_key(*id, reviewer));
            }
            for found in found.chunks(FILL_ROWS) {
                self.fill_rows(found, report).await?;
            }
        }
        Ok(())
    }

    async fn fill_rows(
        &self,
        found: &[(ChangesetId, String, Hash)],
        report: &mut FillReport,
    ) -> Result<()> {
        let meta = self.meta();
        let keys: Vec<Hash> = found.iter().map(|(id, _, k)| index_key(*id, k)).collect();
        // The row before the review: a verdict posted between the two reads
        // then has another row than the one read, and the swap below fails.
        let rows = meta.get_derived_many(REVIEW_INDEX_KIND, &keys).await?;
        let reviews: Vec<Hash> = found.iter().map(|(_, _, k)| *k).collect();
        let reviews = meta.get_derived_many(REVIEW_KIND, &reviews).await?;
        let mut writes = Vec::new();
        for ((((id, reviewer, _), key), row), review) in
            found.iter().zip(keys).zip(rows).zip(reviews)
        {
            let Some(review) = review else { continue };
            let review = review_hash(&review);
            let current = row
                .as_deref()
                .and_then(|b| ReviewRef::decode(b).ok())
                .is_some_and(|r| r.changeset == *id && r.review == review);
            if current {
                continue;
            }
            let new = ReviewRef {
                changeset: *id,
                reviewer: reviewer.clone(),
                review,
                posted: Posted::Unknown,
            };
            writes.push((key, row, Bytes::from(new.encode())));
        }
        let swapped: Vec<(bool, bool)> = stream::iter(writes)
            .map(|(key, old, new)| async move {
                let won = meta
                    .cas_derived(REVIEW_INDEX_KIND, &key, old.as_deref(), new)
                    .await?;
                Ok::<_, leep_core::Error>((won, old.is_some()))
            })
            .buffer_unordered(IN_FLIGHT)
            .try_collect()
            .await?;
        // A lost swap is a review posted meanwhile, with its own row.
        for (_, replaced) in swapped.into_iter().filter(|(won, _)| *won) {
            if replaced {
                report.replaced += 1;
            } else {
                report.written += 1;
            }
        }
        Ok(())
    }
}

/// What [`Repo::fill_review_index`] did.
#[derive(Debug, Default, PartialEq, Eq)]
pub struct FillReport {
    /// Reviews stored when it started.
    pub reviews: u64,
    /// Index rows added.
    pub written: u64,
    /// Index rows replaced: about an earlier verdict, or not decoding.
    pub replaced: u64,
    /// Keys of reviews that do not decode, [`MAX_ORPHANS`] at most. They
    /// name nobody, and no lookup counts them.
    pub undecodable: Vec<Hash>,
    /// Undecodable reviews beyond those in `undecodable`.
    pub undecodable_unlisted: u64,
    /// Reviews of changesets that are not stored, the first
    /// [`MAX_ORPHANS`] in key order: no more can be marked, and the list is
    /// printed.
    pub orphans: Vec<Orphan>,
    /// Reviews of changesets that are not stored, beyond those in `orphans`.
    /// Not zero means the index cannot be marked complete.
    pub orphans_unlisted: u64,
}

/// The reviews in `left` that are of one of `ids`, hashed on every core.
fn matches(
    ids: &[ChangesetId],
    left: &HashMap<String, HashSet<Hash>>,
) -> Vec<(ChangesetId, String, Hash)> {
    let of = |ids: &[ChangesetId]| {
        let mut out = Vec::new();
        for id in ids {
            for (name, keys) in left {
                let key = review_key(*id, name);
                if keys.contains(&key) {
                    out.push((*id, name.clone(), key));
                }
            }
        }
        out
    };
    let cores = std::thread::available_parallelism().map_or(1, |n| n.get());
    // Threads cost more than a small page's hashes.
    if cores == 1 || ids.len() * left.len() < 20_000 {
        return of(ids);
    }
    std::thread::scope(|s| {
        let parts: Vec<_> = ids
            .chunks(ids.len().div_ceil(cores))
            .map(|part| s.spawn(move || of(part)))
            .collect();
        parts
            .into_iter()
            .flat_map(|p| p.join().expect("hashing does not panic"))
            .collect()
    })
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;

    use leep_core::memory::{MemoryBlobStore, MemoryMetaStore};
    use leep_core::review::Verdict;
    use leep_core::Changeset;

    use super::*;
    use crate::integrity::{drop_kinds, verify, Quiet, VerifyOptions};

    fn repo() -> Repo {
        Repo::new(
            Arc::new(MemoryBlobStore::new()),
            Arc::new(MemoryMetaStore::new()),
        )
    }

    async fn changeset(r: &Repo, message: &str) -> ChangesetId {
        let cs = Changeset {
            parents: vec![],
            author: "t".into(),
            timestamp: 0,
            message: message.into(),
            changes: Default::default(),
            extra: Default::default(),
        };
        r.create_changeset(cs).await.unwrap()
    }

    fn review(who: &str, verdict: Verdict) -> Review {
        Review {
            reviewer: who.into(),
            verdict,
            comment: String::new(),
            timestamp: 7,
        }
    }

    /// As a server from before the index stores it.
    async fn old_review(r: &Repo, id: ChangesetId, review: &Review) {
        let key = review_key(id, &review.reviewer);
        let value = Bytes::from(review.encode());
        r.meta()
            .put_derived(REVIEW_KIND, &key, value)
            .await
            .unwrap();
    }

    async fn names(r: &Repo, id: ChangesetId) -> Option<Vec<String>> {
        let complete = r.review_index_complete().await.unwrap().unwrap_or_default();
        let mut found = r.indexed_reviewers(&complete, &[id]).await.unwrap();
        Some(found.remove(&id)?.into_iter().collect())
    }

    async fn index_row(r: &Repo, id: ChangesetId, who: &str) -> Option<ReviewRef> {
        let key = index_key(id, &review_key(id, who));
        let row = r.meta().get_derived(REVIEW_INDEX_KIND, &key).await.unwrap();
        row.map(|b| ReviewRef::decode(&b).unwrap())
    }

    /// More reviewers than one range read returns, beside another
    /// changeset's.
    #[tokio::test]
    async fn the_index_names_every_reviewer_of_a_changeset() {
        let r = repo();
        let (a, b) = (changeset(&r, "a").await, changeset(&r, "b").await);
        let mut want: Vec<_> = (0..2 * RANGE_PAGE + 1).map(|i| format!("r{i}")).collect();
        want.sort();
        for who in &want {
            let v = review(who, Verdict::Approve);
            r.put_review(a, &v, Posted::Listed).await.unwrap();
        }
        let v = review("other", Verdict::Reject);
        r.put_review(b, &v, Posted::Listed).await.unwrap();
        assert_eq!(names(&r, a).await.unwrap(), want);
        assert_eq!(names(&r, b).await.unwrap(), ["other"]);
        let none = changeset(&r, "c").await;
        assert!(names(&r, none).await.unwrap().is_empty());
    }

    /// A row that does not decode could hide a name, so its changeset is not
    /// answered for; the others are.
    #[tokio::test]
    async fn a_changeset_with_a_damaged_row_is_left_out() {
        let r = repo();
        let (a, b) = (changeset(&r, "a").await, changeset(&r, "b").await);
        for id in [a, b] {
            let v = review("ann", Verdict::Approve);
            r.put_review(id, &v, Posted::Listed).await.unwrap();
        }
        let key = index_key(a, &review_key(a, "bob"));
        r.meta()
            .put_derived(REVIEW_INDEX_KIND, &key, Bytes::from_static(b"?"))
            .await
            .unwrap();
        assert_eq!(names(&r, a).await, None);
        assert_eq!(names(&r, b).await.unwrap(), ["ann"]);
    }

    #[tokio::test]
    async fn the_fill_adds_what_is_missing_and_keeps_what_knows_more() {
        let r = repo();
        let a = changeset(&r, "a").await;
        // Stored before the index, stored with it, and stored with it but
        // replaced by an older server.
        old_review(&r, a, &review("old", Verdict::Approve)).await;
        for who in ["new", "both"] {
            let v = review(who, Verdict::Approve);
            r.put_review(a, &v, Posted::Listed).await.unwrap();
        }
        old_review(&r, a, &review("both", Verdict::Reject)).await;
        // Of a changeset that is not stored, and one nobody can read.
        let gone = ChangesetId(Hash::of_blob(b"gone"));
        old_review(&r, gone, &review("old", Verdict::Reject)).await;
        let bad = Hash::of_blob(b"bad");
        r.meta()
            .put_derived(REVIEW_KIND, &bad, Bytes::from_static(b"?"))
            .await
            .unwrap();

        let orphan = Orphan {
            review_key: review_key(gone, "old"),
            reviewer: "old".into(),
        };
        let report = r.fill_review_index(&|_| ()).await.unwrap();
        let want = FillReport {
            reviews: 5,
            written: 1,
            replaced: 1,
            undecodable: vec![bad],
            orphans: vec![orphan.clone()],
            ..FillReport::default()
        };
        assert_eq!(report, want);
        let again = r.fill_review_index(&|_| ()).await.unwrap();
        assert_eq!((again.written, again.replaced), (0, 0));

        assert_eq!(names(&r, a).await.unwrap(), ["both", "new", "old"]);
        for (who, posted) in [
            ("old", Posted::Unknown),
            ("new", Posted::Listed),
            ("both", Posted::Unknown),
        ] {
            let row = index_row(&r, a, who).await.unwrap();
            assert_eq!(row.posted, posted, "{who}");
            let stored = r.get_review(a, who).await.unwrap().unwrap();
            assert_eq!(row.review, review_hash(&stored.encode()), "{who}");
        }
        // The orphan's changeset is answered for by the marker alone.
        r.mark_review_index_complete(vec![orphan]).await.unwrap();
        assert_eq!(names(&r, gone).await.unwrap(), ["old"]);
    }

    /// Past the limit the report lists the first by key and counts the rest,
    /// the same ones on each run.
    #[tokio::test]
    async fn past_the_limit_the_report_lists_the_first_and_counts_the_rest() {
        let r = repo();
        let extra = 3;
        let mut gone = Vec::new();
        for n in 0..MAX_ORPHANS + extra {
            let id = ChangesetId(Hash::of_blob(format!("gone {n}").as_bytes()));
            old_review(&r, id, &review("old", Verdict::Approve)).await;
            let bad = Hash::of_blob(format!("bad {n}").as_bytes());
            r.meta()
                .put_derived(REVIEW_KIND, &bad, Bytes::from_static(b"?"))
                .await
                .unwrap();
            gone.push(review_key(id, "old"));
        }
        gone.sort();
        let report = r.fill_review_index(&|_| ()).await.unwrap();
        let listed: Vec<_> = report.orphans.iter().map(|o| o.review_key).collect();
        assert_eq!(listed, gone[..MAX_ORPHANS]);
        assert_eq!(report.orphans_unlisted, extra as u64);
        assert_eq!(report.undecodable.len(), MAX_ORPHANS);
        assert_eq!(report.undecodable_unlisted, extra as u64);
        assert_eq!(r.fill_review_index(&|_| ()).await.unwrap(), report);
    }

    /// The hashing on several threads finds what one finds.
    #[test]
    fn matching_on_many_cores_misses_nothing() {
        let ids: Vec<_> = (0..3000u32)
            .map(|i| ChangesetId(Hash::of_blob(&i.to_be_bytes())))
            .collect();
        let mut left: HashMap<String, HashSet<Hash>> = HashMap::new();
        for (i, id) in ids.iter().enumerate() {
            let who = format!("r{}", i % 10);
            let key = review_key(*id, &who);
            left.entry(who).or_default().insert(key);
        }
        let mut found: Vec<_> = matches(&ids, &left).into_iter().map(|m| m.0).collect();
        found.sort();
        let mut want = ids.clone();
        want.sort();
        assert_eq!(found, want);
        assert!(matches(&ids, &HashMap::new()).is_empty());
    }

    /// `verify --full` names a review that a land would not see, only while
    /// the index is trusted, and a trusted index without its guard.
    #[tokio::test]
    async fn verify_finds_reviews_the_index_misses() {
        let r = repo();
        let a = changeset(&r, "a").await;
        let opts = VerifyOptions {
            full: true,
            derived: vec![REVIEW_KIND, REVIEW_INDEX_KIND, REVIEW_INDEX_COMPLETE_KIND],
            ..Default::default()
        };
        let problems = || async {
            let report = verify(&r, &opts, &Quiet).await.unwrap();
            let codes = report.problems.iter().map(|p| p.message.clone());
            codes.collect::<Vec<_>>()
        };
        let v = review("new", Verdict::Approve);
        r.put_review(a, &v, Posted::Listed).await.unwrap();
        assert!(problems().await.is_empty());

        old_review(&r, a, &review("old", Verdict::Reject)).await;
        let found = problems().await;
        assert_eq!(found.len(), 1, "{found:?}");
        assert!(found[0].contains("by old has no review-by-changeset-v1 row"));
        r.unmark_review_index().await.unwrap();
        assert!(problems().await.is_empty());

        let orphans = r.fill_review_index(&|_| ()).await.unwrap().orphans;
        r.mark_review_index_complete(orphans).await.unwrap();
        assert!(problems().await.is_empty());
        r.meta().set_write_guard(REVIEW_KIND, false).await.unwrap();
        let found = problems().await;
        assert_eq!(found.len(), 1, "{found:?}");
        assert!(found[0].contains("nothing keeps an older server"));
        r.meta().set_write_guard(REVIEW_KIND, true).await.unwrap();

        // An index row whose review is gone, and what to run for it.
        let gone = review_key(a, "new");
        r.meta()
            .delete_derived_keys(&[REVIEW_KIND], &[gone])
            .await
            .unwrap();
        let found = problems().await;
        assert_eq!(found.len(), 1, "{found:?}");
        assert!(found[0].contains("by new that is not stored"), "{found:?}");
        assert!(found[0].contains("repair drop --kind review-by-changeset-v1"));
    }

    /// Dropping the rows takes the marker too, so nothing trusts what is
    /// left; the marker alone is not for `repair drop`.
    #[tokio::test]
    async fn dropping_the_index_stops_decisions_from_using_it() {
        let r = repo();
        let a = changeset(&r, "a").await;
        let v = review("ann", Verdict::Approve);
        r.put_review(a, &v, Posted::Listed).await.unwrap();
        assert!(drop_kinds(&r, &[REVIEW_INDEX_COMPLETE_KIND], false, &Quiet)
            .await
            .is_err());
        assert!(r.review_index_complete().await.unwrap().is_some());
        drop_kinds(&r, &[REVIEW_INDEX_KIND], false, &Quiet)
            .await
            .unwrap();
        assert_eq!(r.review_index_complete().await.unwrap(), None);
        assert_eq!(index_row(&r, a, "ann").await, None);
        assert!(r.get_review(a, "ann").await.unwrap().is_some());
    }

    /// The marker goes in a walk of its own, before the rows: a drop that
    /// fails between the two leaves rows without a marker, never a marker
    /// over rows that are gone, and running it again finishes.
    #[tokio::test]
    async fn a_drop_cut_short_leaves_no_marker_over_missing_rows() {
        use leep_testkit::{Fault, FaultPlan, FaultyMetaStore, Op};
        assert_eq!(
            crate::integrity::repair::drop_phases(&[REVIEW_INDEX_KIND]).unwrap(),
            (vec![REVIEW_INDEX_COMPLETE_KIND], vec![REVIEW_INDEX_KIND])
        );
        // The first step of each walk fails: before the marker goes, and
        // after it went, before any row.
        for nth in [1, 2] {
            let base = repo();
            let a = changeset(&base, "a").await;
            let v = review("ann", Verdict::Approve);
            base.put_review(a, &v, Posted::Listed).await.unwrap();
            assert!(base.review_index_complete().await.unwrap().is_some());
            let plan = FaultPlan::new(nth);
            plan.script(Op::DeleteDerivedKind, nth, Fault::Fail);
            let faulty = Repo::new(
                base.blobs().clone(),
                Arc::new(FaultyMetaStore::new(base.meta().clone(), plan.clone())),
            );
            assert!(drop_kinds(&faulty, &[REVIEW_INDEX_KIND], false, &Quiet)
                .await
                .is_err());
            assert_eq!(plan.calls(Op::DeleteDerivedKind), nth);
            let marked = base.review_index_complete().await.unwrap().is_some();
            assert_eq!(marked, nth == 1, "the marker goes first, in its own walk");
            assert!(index_row(&base, a, "ann").await.is_some(), "no row went");

            drop_kinds(&base, &[REVIEW_INDEX_KIND], false, &Quiet)
                .await
                .unwrap();
            assert_eq!(base.review_index_complete().await.unwrap(), None);
            assert_eq!(index_row(&base, a, "ann").await, None);
        }
    }
}
