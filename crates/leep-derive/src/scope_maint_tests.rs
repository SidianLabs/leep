//! Maintenance reads of unstored trees name their changesets (ADR 0069):
//! GC's mark, the repack's walk, retention's content liveness and
//! backfill, and the unreachable report each read the trees of changesets
//! created without their nodes through a cold handle that empties its
//! caches before every read of a stored node and refuses a derived node
//! read under no changeset.

use leep_core::ChangesetId;

use crate::lazy_tree_tests::{between_repo, Between};
use crate::scope_tests::{commit, strict};
use crate::Repo;

/// A line of two client commits on the landed base, their trees not
/// stored, on ref `work`; and one more on the base that no ref reaches.
async fn lazy_history(r: &Repo, base: ChangesetId) -> (ChangesetId, ChangesetId) {
    let c1 = commit(r, base, &[("a/b/c/f", Some("line f\nline 2\n"))]).await;
    let c2 = commit(r, c1, &[("a/k/m/n", Some("line n\nline 2\n"))]).await;
    r.meta().cas_ref("work", None, Some(c2)).await.unwrap();
    let lost = commit(r, base, &[("s/t/u/w", Some("line w\n"))]).await;
    (c2, lost)
}

async fn setup() -> (std::sync::Arc<Between>, Repo, ChangesetId, ChangesetId) {
    let (blobs, r, base) = between_repo().await;
    let (head, lost) = lazy_history(&r, base).await;
    (blobs, r, head, lost)
}

/// Site 10: the mark walks each stored changeset's tree under it.
#[tokio::test]
async fn gc_marks_unstored_trees_past_the_caches() {
    let (blobs, r, _, _) = setup().await;
    let f = strict(&blobs, &r);
    crate::gc::check_incremental_mark(&f).await.unwrap();
}

/// Site 12: the repack's walk lists each changeset's objects against its
/// first parent's, under both.
#[tokio::test]
async fn the_repack_walk_goes_through_unstored_trees_past_the_caches() {
    let (blobs, r, _, _) = setup().await;
    let f = strict(&blobs, &r);
    let order = crate::pack_order::pack_order(&f).await.unwrap();
    assert!(!order.truncated);
}

/// Site 13: content liveness walks the heads' trees; its cache-only first
/// read retries a miss under the head that reached the node.
#[tokio::test]
async fn content_liveness_walks_unstored_heads_past_the_caches() {
    let (blobs, r, head, _) = setup().await;
    let f = strict(&blobs, &r);
    let live = f
        .content_live(None, std::time::Duration::ZERO, 0)
        .await
        .unwrap();
    let blob = leep_core::Hash::of_blob(b"line n\nline 2\n");
    assert!(live.live(&blob), "the head's new file");
    let _ = head;
}

/// Retention's pass walks the current heads' trees, adding their blobs and
/// deriving the rows and filters they lack, under the heads.
#[tokio::test]
async fn a_retention_pass_walks_unstored_heads_past_the_caches() {
    let (blobs, r, _, _) = setup().await;
    let f = strict(&blobs, &r);
    let opts = crate::search::retention::RetentionOptions {
        keep: std::time::Duration::ZERO,
        skew: std::time::Duration::ZERO,
        ..Default::default()
    };
    let mut state = crate::search::retention::RetentionState::default();
    let now = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap()
        .as_secs() as i64;
    let report = crate::search::retention::retention_pass(&f, &opts, now + 10, &mut state)
        .await
        .unwrap();
    assert!(report.is_some());
}

/// The unreachable report reads the trees of changesets no ref reaches,
/// their first parents' and copies', and with exact trees the kept ones,
/// under the changesets of each page.
#[tokio::test]
async fn the_unreachable_report_reads_unstored_trees_past_the_caches() {
    let (blobs, r, _, _) = setup().await;
    let f = strict(&blobs, &r);
    let opts = crate::gc_unreachable::UnreachableOptions {
        now: i64::MAX / 2,
        grace: std::time::Duration::ZERO,
        ref_log_retention: std::time::Duration::ZERO,
        exact_trees: true,
    };
    let report = crate::gc_unreachable::report(&f, &opts).await.unwrap();
    assert_eq!(report.missing_nodes, 0, "{report:?}");
}
