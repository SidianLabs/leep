//! `leep-server index-reviews` (ADR 0128): give every stored review its
//! index row, then let decisions trust the index. `--undo` goes back to what
//! older servers can share.
//!
//! Exit codes: 0 done; 1 the index cannot be trusted yet (any index rows
//! written stay, unused without the marker; marker, feature and guard are as
//! before this run, except that a review row that cannot be read also takes
//! an earlier run's marker away); 2 could not run (the feature may be recorded and the
//! guard set). After 1 or 2: run it again, or `--undo`.

use std::sync::atomic::Ordering;

use clap::Args;
use leep_core::outln;
use leep_core::review::REVIEW_KIND;
use leep_core::review_index::MAX_ORPHANS;
use leep_core::store::WriteGuard;
use leep_derive::{FillReport, Repo};
use leep_meta::features::{
    add_store_feature, has_store_feature, remove_store_feature, REVIEW_BY_CHANGESET,
};
use leep_meta::SchemaMode;

use crate::repair::{open_meta_only, EXIT_COULD_NOT_RUN};

const EXIT_DONE: i32 = 0;
const EXIT_NOT_TRUSTED: i32 = 1;

#[derive(Args)]
pub struct IndexReviewsArgs {
    /// Go back: decisions stop using the index, and older servers may start
    /// on the store and post reviews again.
    #[arg(long, conflicts_with = "old_servers_stopped")]
    undo: bool,
    /// Acknowledge that no older server runs against this store any more.
    /// Needed only where the database cannot refuse their reviews itself;
    /// Postgres and SQLite can.
    #[arg(long)]
    old_servers_stopped: bool,
}

pub async fn run_index_reviews(meta: &str, args: IndexReviewsArgs) -> i32 {
    match inner(meta, args).await {
        Ok(code) => code,
        Err(e) => {
            eprintln!("error: {e:#}");
            EXIT_COULD_NOT_RUN
        }
    }
}

async fn inner(meta: &str, args: IndexReviewsArgs) -> anyhow::Result<i32> {
    let repo = open_meta_only(meta, "index-reviews").await?;
    let mode = if crate::NO_MIGRATE.load(Ordering::Relaxed) {
        SchemaMode::RequireCurrent
    } else {
        SchemaMode::Migrate
    };
    let feature = StoreFeature { meta, mode };
    run(&repo, &feature, args.undo, args.old_servers_stopped).await
}

/// The store feature `review-by-changeset`, which servers that check
/// features read at start (ADR 0055).
#[async_trait::async_trait]
trait Feature: Sync {
    async fn has(&self) -> anyhow::Result<bool>;
    async fn add(&self) -> anyhow::Result<()>;
    async fn remove(&self) -> anyhow::Result<()>;
}

struct StoreFeature<'a> {
    meta: &'a str,
    mode: SchemaMode,
}

#[async_trait::async_trait]
impl Feature for StoreFeature<'_> {
    async fn has(&self) -> anyhow::Result<bool> {
        Ok(has_store_feature(self.meta, self.mode, REVIEW_BY_CHANGESET).await?)
    }
    async fn add(&self) -> anyhow::Result<()> {
        Ok(add_store_feature(self.meta, self.mode, REVIEW_BY_CHANGESET).await?)
    }
    async fn remove(&self) -> anyhow::Result<()> {
        Ok(remove_store_feature(self.meta, self.mode, REVIEW_BY_CHANGESET).await?)
    }
}

async fn run(
    repo: &Repo,
    feature: &dyn Feature,
    undo: bool,
    old_servers_stopped: bool,
) -> anyhow::Result<i32> {
    if undo {
        // The marker first: nothing may trust the rows once an older server
        // can write a review without one.
        repo.unmark_review_index().await?;
        repo.meta().set_write_guard(REVIEW_KIND, false).await?;
        feature.remove().await?;
        outln!(
            "index-reviews: undone; older servers may use this store again, and decisions look \
             every reviewer up"
        );
        return Ok(EXIT_DONE);
    }
    // Nothing is recorded before it is known that the run can end in an
    // index decisions may trust.
    let guard = repo.meta().write_guard(REVIEW_KIND).await?;
    if guard == WriteGuard::Unsupported && !old_servers_stopped {
        eprintln!(
            "index-reviews: this database cannot refuse a review that an older server stores \
             without its index row, and a rejection would be missed. Nothing was changed. Stop \
             every older server, then run this again with --old-servers-stopped"
        );
        return Ok(EXIT_NOT_TRUSTED);
    }
    let had_feature = feature.has().await?;
    feature.add().await?;
    let report = index(repo).await?;
    let unreadable = report.undecodable.len() as u64 + report.undecodable_unlisted;
    if unreadable > 0 {
        // Such a review has no index row, so with a marker no decision would
        // look its reviewer up and a rejection would be missed. That holds
        // for a marker an earlier run (or an older build, which skipped such
        // rows and marked anyway) left too: it is taken away. The guard and
        // feature of an earlier run stay; this run's are undone.
        let earlier = repo.review_index_complete().await?.is_some();
        repo.unmark_review_index().await?;
        if !earlier {
            if guard == WriteGuard::Unset {
                repo.meta().set_write_guard(REVIEW_KIND, false).await?;
            }
            if !had_feature {
                feature.remove().await?;
            }
        }
        eprintln!(
            "index-reviews: {unreadable} review row(s) do not decode, and a review without its \
             index row would be missed, so the index is not marked complete{} and decisions go on looking every \
             reviewer up. Such a review counts as a rejection: a land that meets it is refused \
             with a message naming its reviewer. Have that reviewer give the verdict again, which \
             rewrites the row, then run this again",
            if earlier {
                " (the marker of an earlier run is taken away)"
            } else {
                ""
            }
        );
        return Ok(EXIT_NOT_TRUSTED);
    }
    if report.orphans_unlisted > 0 {
        // Marker, guard and feature back to how this run found them: an
        // earlier run's stay. The rows written stay too; without the marker
        // nothing reads them.
        if repo.review_index_complete().await?.is_none() {
            if guard == WriteGuard::Unset {
                repo.meta().set_write_guard(REVIEW_KIND, false).await?;
            }
            if !had_feature {
                feature.remove().await?;
            }
        }
        eprintln!(
            "index-reviews: {} reviews are of changesets that are not stored, and at most \
             {MAX_ORPHANS} can be kept apart, so the index is not marked complete and decisions \
             go on looking every reviewer up. The index rows written stay, unused; the store \
             feature and the guard against older servers are as they were before this run. \
             Restore those changesets and run this again, or run it with --undo to go back to \
             what older servers can share",
            report.orphans.len() as u64 + report.orphans_unlisted
        );
        return Ok(EXIT_NOT_TRUSTED);
    }
    repo.mark_review_index_complete(report.orphans).await?;
    outln!("index-reviews: complete; decisions read only the reviews that exist");
    Ok(EXIT_DONE)
}

/// Set the guard and write every missing row.
async fn index(repo: &Repo) -> anyhow::Result<FillReport> {
    let guard = repo.meta().set_write_guard(REVIEW_KIND, true).await?;
    let report = repo
        .fill_review_index(&|left| eprintln!("index-reviews: {left} review(s) left to match"))
        .await?;
    // Asked again, not remembered: a store handle that does not pass the
    // guard on must not end in success.
    if guard == WriteGuard::Set && repo.meta().write_guard(REVIEW_KIND).await? != WriteGuard::Set {
        anyhow::bail!("the guard against older servers was removed meanwhile; run this again");
    }
    print_fill(&report);
    Ok(report)
}

fn print_fill(r: &FillReport) {
    outln!(
        "index-reviews: {} review(s), {} row(s) added, {} replaced",
        r.reviews,
        r.written,
        r.replaced
    );
    for key in &r.undecodable {
        outln!(
            "  {REVIEW_KIND} {key} does not decode: it cannot be indexed, and a decision that \
             looks its reviewer up counts it as a rejection"
        );
    }
    if r.undecodable_unlisted > 0 {
        outln!(
            "  and {} more {REVIEW_KIND} row(s) that do not decode",
            r.undecodable_unlisted
        );
    }
    for o in &r.orphans {
        outln!(
            "  {REVIEW_KIND} {} by {} is of a changeset that is not stored, or its row names \
             another reviewer than its key (a decision finds whose key it is, if it is a \
             tokens-file reviewer's or a live delegated one's, and counts it as a rejection)",
            o.review_key,
            o.reviewer
        );
    }
    if r.orphans_unlisted > 0 {
        outln!(
            "  and {} more review(s) of changesets that are not stored",
            r.orphans_unlisted
        );
    }
}

#[cfg(test)]
mod tests {
    use std::sync::atomic::AtomicBool;
    use std::sync::Arc;

    use bytes::Bytes;
    use leep_core::memory::{MemoryBlobStore, MemoryMetaStore};
    use leep_core::review::{review_key, Review, Verdict};
    use leep_core::{ChangesetId, Hash, MetaStore};
    use leep_testkit::{FaultPlan, FaultyMetaStore};

    use super::*;

    #[derive(Default)]
    struct Recorded(AtomicBool);

    #[async_trait::async_trait]
    impl Feature for Recorded {
        async fn has(&self) -> anyhow::Result<bool> {
            Ok(self.0.load(Ordering::SeqCst))
        }
        async fn add(&self) -> anyhow::Result<()> {
            self.0.store(true, Ordering::SeqCst);
            Ok(())
        }
        async fn remove(&self) -> anyhow::Result<()> {
            self.0.store(false, Ordering::SeqCst);
            Ok(())
        }
    }

    /// As an older server stores a review: without its index row.
    async fn old_review(meta: &dyn MetaStore, id: ChangesetId) {
        let review = Review {
            reviewer: "ann".into(),
            verdict: Verdict::Approve,
            comment: String::new(),
            timestamp: 7,
        };
        meta.put_derived(
            REVIEW_KIND,
            &review_key(id, "ann"),
            Bytes::from(review.encode()),
        )
        .await
        .unwrap();
    }

    /// A memory store as one without the index: no marker, no guard.
    async fn unindexed() -> Repo {
        let repo = Repo::new(
            Arc::new(MemoryBlobStore::new()),
            Arc::new(MemoryMetaStore::new()),
        );
        repo.unmark_review_index().await.unwrap();
        repo.meta()
            .set_write_guard(REVIEW_KIND, false)
            .await
            .unwrap();
        repo
    }

    /// A database that cannot refuse an older server's review changes
    /// nothing, unless the operator says that none runs.
    #[tokio::test]
    async fn without_a_guard_nothing_changes_until_old_servers_are_stopped() {
        let repo = unindexed().await;
        let meta: Arc<dyn MetaStore> =
            Arc::new(FaultyMetaStore::new(repo.meta().clone(), FaultPlan::new(0)).without_guards());
        let repo = Repo::new(repo.blobs().clone(), meta);
        let feature = Recorded::default();
        assert_eq!(
            run(&repo, &feature, false, false).await.unwrap(),
            EXIT_NOT_TRUSTED
        );
        assert!(!feature.has().await.unwrap());
        assert!(repo.review_index_complete().await.unwrap().is_none());

        assert_eq!(run(&repo, &feature, false, true).await.unwrap(), EXIT_DONE);
        assert!(feature.has().await.unwrap());
        assert!(repo.review_index_complete().await.unwrap().is_some());
    }

    /// One stored changeset with a review, and `n` reviews of changesets that
    /// are not.
    async fn with_orphans(repo: &Repo, n: usize) -> ChangesetId {
        let cs = leep_core::Changeset {
            parents: vec![],
            author: "t".into(),
            timestamp: 0,
            message: "kept".into(),
            changes: Default::default(),
            extra: Default::default(),
        };
        let kept = repo.create_changeset(cs).await.unwrap();
        old_review(&**repo.meta(), kept).await;
        for n in 0..n {
            let gone = ChangesetId(Hash::of_blob(format!("gone {n}").as_bytes()));
            old_review(&**repo.meta(), gone).await;
        }
        kept
    }

    /// Reviews an older server stored, and orphans, are indexed and the
    /// store marked from the metadata store alone: the blob store refuses
    /// every call, as `open_meta_only` opens it.
    #[tokio::test]
    async fn indexes_stored_reviews_reading_no_blob() {
        let full = unindexed().await;
        with_orphans(&full, 2).await;
        let repo = Repo::new(
            crate::repair::no_blobs("index-reviews"),
            full.meta().clone(),
        );
        let feature = Recorded::default();
        assert_eq!(run(&repo, &feature, false, false).await.unwrap(), EXIT_DONE);
        assert!(feature.has().await.unwrap());
        assert!(repo.review_index_complete().await.unwrap().is_some());
        assert_eq!(index_rows(&repo).await, 1);
        assert_eq!(run(&repo, &feature, true, false).await.unwrap(), EXIT_DONE);
        assert!(repo.review_index_complete().await.unwrap().is_none());
    }

    async fn index_rows(repo: &Repo) -> usize {
        let kind = leep_core::review_index::REVIEW_INDEX_KIND;
        repo.meta()
            .list_derived(kind, None, 1000)
            .await
            .unwrap()
            .len()
    }

    /// Too many reviews of changesets that are not stored: the rows written
    /// stay, unused without the marker; the guard and feature go back to how
    /// the run found them.
    #[tokio::test]
    async fn past_the_orphan_limit_only_index_rows_are_left() {
        let repo = unindexed().await;
        with_orphans(&repo, MAX_ORPHANS + 1).await;
        let feature = Recorded::default();
        assert_eq!(
            run(&repo, &feature, false, false).await.unwrap(),
            EXIT_NOT_TRUSTED
        );
        assert!(!feature.has().await.unwrap());
        assert!(repo.review_index_complete().await.unwrap().is_none());
        assert_eq!(
            repo.meta().write_guard(REVIEW_KIND).await.unwrap(),
            WriteGuard::Unset
        );
        assert_eq!(index_rows(&repo).await, 1);
        // One fewer is within the limit.
        let one = review_key(
            ChangesetId(Hash::of_blob(format!("gone {MAX_ORPHANS}").as_bytes())),
            "ann",
        );
        repo.meta()
            .delete_derived_keys(&[REVIEW_KIND], &[one])
            .await
            .unwrap();
        assert_eq!(run(&repo, &feature, false, false).await.unwrap(), EXIT_DONE);
        assert!(feature.has().await.unwrap());
        let complete = repo.review_index_complete().await.unwrap().unwrap();
        assert_eq!(complete.orphans.len(), MAX_ORPHANS);
    }

    /// The feature and guard an interrupted run left stay when this run
    /// cannot finish, as its message says; `--undo` clears them.
    #[tokio::test]
    async fn past_the_orphan_limit_an_earlier_runs_feature_and_guard_stay() {
        let repo = unindexed().await;
        with_orphans(&repo, MAX_ORPHANS + 1).await;
        let feature = Recorded::default();
        feature.add().await.unwrap();
        repo.meta()
            .set_write_guard(REVIEW_KIND, true)
            .await
            .unwrap();
        assert_eq!(
            run(&repo, &feature, false, false).await.unwrap(),
            EXIT_NOT_TRUSTED
        );
        assert!(feature.has().await.unwrap());
        assert_eq!(
            repo.meta().write_guard(REVIEW_KIND).await.unwrap(),
            WriteGuard::Set
        );
        assert!(repo.review_index_complete().await.unwrap().is_none());

        assert_eq!(run(&repo, &feature, true, false).await.unwrap(), EXIT_DONE);
        assert!(!feature.has().await.unwrap());
        assert_eq!(
            repo.meta().write_guard(REVIEW_KIND).await.unwrap(),
            WriteGuard::Unset
        );
    }

    /// A land policy over `repo` with ann and bob as reviewers, and those
    /// delegated below `root`, and whether it lets `id` land on `main`.
    async fn lands(repo: &Repo, id: ChangesetId) -> Result<(), String> {
        use leep_derive::LandPolicy;
        let rules = leep_server::review::ReviewPolicy::parse("{}")
            .unwrap()
            .rules;
        let service = Arc::new(
            leep_server::review::ReviewService::new(vec!["ann".into(), "bob".into()], rules)
                .with_delegated_roots(vec![("root".into(), None)]),
        );
        leep_server::review::RequireReview::new(service, ["main".to_string()])
            .check_land(repo, "main", None, &[id])
            .await
            .map_err(|e| e.to_string())
    }

    /// Ann approved and bob rejected, both on an older server (no index
    /// rows), and bob's row is damaged. Run for the first time, index-reviews
    /// used to mark the index complete without bob, and the land passed.
    /// Now it stops short of the marker, the land is refused naming bob,
    /// and once bob gave his verdict again it completes. A marker an earlier
    /// run left (an older build that skipped such a row) is taken away.
    #[tokio::test]
    async fn a_review_that_cannot_be_read_keeps_the_index_from_completing() {
        for earlier_marker in [false, true] {
            let repo = unindexed().await;
            let content = repo.put_blob(Bytes::from_static(b"1\n")).await.unwrap();
            let cs = leep_core::Changeset {
                parents: vec![],
                author: "t".into(),
                timestamp: 0,
                message: "a file".into(),
                changes: [(
                    leep_core::RepoPath::new("a").unwrap(),
                    leep_core::FileChange::Modify {
                        content,
                        kind: leep_core::FileKind::Regular,
                        size: 2,
                    },
                )]
                .into(),
                extra: Default::default(),
            };
            let kept = repo.create_changeset(cs).await.unwrap();
            // Ann's approval, as an older server stored it.
            old_review(&**repo.meta(), kept).await;
            let bob = review_key(kept, "bob");
            repo.meta()
                .put_derived(REVIEW_KIND, &bob, Bytes::from_static(b"bad"))
                .await
                .unwrap();
            if earlier_marker {
                // As an older build left it: complete, without bob. Until this
                // build's index-reviews runs, a decision reads only ann.
                repo.fill_review_index(&|_| ()).await.unwrap();
                repo.mark_review_index_complete(Vec::new()).await.unwrap();
                lands(&repo, kept).await.unwrap();
            }
            let feature = Recorded::default();
            assert_eq!(
                run(&repo, &feature, false, false).await.unwrap(),
                EXIT_NOT_TRUSTED,
                "earlier marker {earlier_marker}"
            );
            assert!(repo.review_index_complete().await.unwrap().is_none());
            if !earlier_marker {
                assert!(!feature.has().await.unwrap());
                assert_eq!(
                    repo.meta().write_guard(REVIEW_KIND).await.unwrap(),
                    WriteGuard::Unset
                );
            }
            let refused = lands(&repo, kept).await.unwrap_err();
            assert!(
                refused.contains("has a review by bob that cannot be read; bob must give it again"),
                "{refused}"
            );

            // Bob says it again: the row is rewritten, the index completes,
            // and his rejection still stands.
            let again = Review {
                reviewer: "bob".into(),
                verdict: Verdict::Reject,
                comment: String::new(),
                timestamp: 9,
            };
            repo.put_review(kept, &again, leep_core::review_index::Posted::Listed)
                .await
                .unwrap();
            assert_eq!(run(&repo, &feature, false, false).await.unwrap(), EXIT_DONE);
            assert!(repo.review_index_complete().await.unwrap().is_some());
            let refused = lands(&repo, kept).await.unwrap_err();
            assert!(refused.contains("rejected by bob"), "{refused}");
            let approve = Review {
                verdict: Verdict::Approve,
                timestamp: 10,
                ..again
            };
            repo.put_review(kept, &approve, leep_core::review_index::Posted::Listed)
                .await
                .unwrap();
            lands(&repo, kept).await.unwrap();
        }
    }

    /// A rejection is stored under a reviewer's key with a body naming ann
    /// (one damaged byte in a name still decodes): bob's, from the tokens
    /// file, or root/rev's, a live delegated reviewer. The fill cannot match
    /// it and keeps it as an orphan under ann's name, so the index completes;
    /// a decision used to read only ann then, and the land passed. Now it
    /// finds whose key the orphan's is and refuses the land naming them. The
    /// same holds for a marker an older build wrote with that orphan. The
    /// key of a delegated reviewer whose token has expired is not found, as
    /// a verdict of theirs would not count either.
    #[tokio::test]
    async fn a_review_row_naming_another_reviewer_is_found_past_a_complete_index() {
        let now = leep_core::store::unix_now();
        let cases = [
            ("bob", None, true),
            ("root/rev", Some(now + 3600), true),
            ("root/old", Some(now - 1), false),
        ];
        for (who, token, found) in cases {
            for by_this_build in [true, false] {
                let repo = unindexed().await;
                if let Some(expires) = token {
                    let row = leep_core::review::DelegatedReviewer {
                        name: who.into(),
                        expires,
                        jti: format!("id-{who}"),
                    };
                    repo.note_delegated_reviewer(&row, &[]).await.unwrap();
                }
                let content = repo.put_blob(Bytes::from_static(b"1\n")).await.unwrap();
                let cs = leep_core::Changeset {
                    parents: vec![],
                    author: "t".into(),
                    timestamp: 0,
                    message: "a file".into(),
                    changes: [(
                        leep_core::RepoPath::new("a").unwrap(),
                        leep_core::FileChange::Modify {
                            content,
                            kind: leep_core::FileKind::Regular,
                            size: 2,
                        },
                    )]
                    .into(),
                    extra: Default::default(),
                };
                let kept = repo.create_changeset(cs).await.unwrap();
                old_review(&**repo.meta(), kept).await;
                let wrong = Review {
                    reviewer: "ann".into(),
                    verdict: Verdict::Reject,
                    comment: String::new(),
                    timestamp: 8,
                };
                repo.meta()
                    .put_derived(
                        REVIEW_KIND,
                        &review_key(kept, who),
                        Bytes::from(wrong.encode()),
                    )
                    .await
                    .unwrap();
                if by_this_build {
                    let feature = Recorded::default();
                    assert_eq!(run(&repo, &feature, false, false).await.unwrap(), EXIT_DONE);
                } else {
                    let report = repo.fill_review_index(&|_| ()).await.unwrap();
                    repo.mark_review_index_complete(report.orphans)
                        .await
                        .unwrap();
                }
                let complete = repo.review_index_complete().await.unwrap().unwrap();
                assert_eq!(complete.orphans.len(), 1);
                assert_eq!(complete.orphans[0].review_key, review_key(kept, who));
                let landed = lands(&repo, kept).await;
                let case = format!("{who}, this build {by_this_build}: {landed:?}");
                if found {
                    let want = format!(
                        "has a review by {who} that cannot be read; {who} must give it again"
                    );
                    assert!(landed.unwrap_err().contains(&want), "{case}");
                } else {
                    assert!(landed.is_ok(), "{case}");
                }
            }
        }
    }
}
