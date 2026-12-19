//! Maintenance reads of unstored trees name their changesets (ADR 0069):
//! GC's mark, the repack's walk, retention's content liveness and
//! backfill, and the unreachable report each read the trees of changesets
//! created without their nodes through a cold handle that empties its
//! caches before every read of a stored node and refuses a derived node
//! read with no scope at all. A site that reads trees keyed by no
//! changeset sets an empty scope on purpose ([`Repo::under_no_changeset`]),
//! which the check lets through.

use leep_core::{ChangesetId, Hash};

use crate::lazy_tree_tests::{between_repo, Between};
use crate::scope_tests::{commit, strict};
use crate::Repo;

/// A line of two client commits on the landed base, their trees not
/// stored, on ref `work`; and one more on the base that no ref reaches.
/// [`commit`] asserts each one's root is not stored.
async fn lazy_history(r: &Repo, base: ChangesetId) -> (ChangesetId, ChangesetId) {
    let c1 = commit(r, base, &[("a/b/c/f", Some("line f\nline 2\n"))]).await;
    let c2 = commit(r, c1, &[("a/k/m/n", Some("line n\nline 2\n"))]).await;
    r.meta().cas_ref("work", None, Some(c2)).await.unwrap();
    let lost = commit(r, base, &[("s/t/u/w", Some("line w\n"))]).await;
    (c2, lost)
}

/// The contents of the files `lazy_history` writes: on `work`'s head
/// (two), and on the changeset no ref reaches.
fn f() -> Hash {
    Hash::of_blob(b"line f\nline 2\n")
}
fn n() -> Hash {
    Hash::of_blob(b"line n\nline 2\n")
}
fn w() -> Hash {
    Hash::of_blob(b"line w\n")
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
    let cold = strict(&blobs, &r);
    // The mark keeps every stored changeset's files, the unreachable one's
    // too, which it reaches only through unstored trees.
    let full = crate::gc::full_mark_walked(&cold).await.unwrap();
    for (blob, what) in [(f(), "line f"), (n(), "line n"), (w(), "line w")] {
        assert!(full.contains(&blob), "{what} is not in the full mark");
    }
    crate::gc::check_incremental_mark(&cold).await.unwrap();
}

/// Site 12: the repack's walk lists each changeset's objects against its
/// first parent's, under both.
#[tokio::test]
async fn the_repack_walk_goes_through_unstored_trees_past_the_caches() {
    let (blobs, r, head, _) = setup().await;
    let cold = strict(&blobs, &r);
    let order = crate::pack_order::pack_order(&cold).await.unwrap();
    assert!(!order.truncated && !order.limited);
    let listed: std::collections::HashSet<Hash> =
        order.objects.into_iter().map(|(h, _)| h).collect();
    for (blob, what) in [(f(), "line f"), (n(), "line n"), (w(), "line w")] {
        assert!(listed.contains(&blob), "the walk did not list {what}");
    }
    // And the unstored trees' nodes, which only a derivation gives.
    let root = cold.root_tree(head).await.unwrap();
    assert!(listed.contains(&root), "the head's unstored root");
}

/// Site 13: content liveness walks the heads' trees; its first read, under
/// no changeset, is retried under the head that reached a node it missed.
#[tokio::test]
async fn content_liveness_walks_unstored_heads_past_the_caches() {
    let (blobs, r, _, _) = setup().await;
    let cold = strict(&blobs, &r);
    let live = cold
        .content_live(None, std::time::Duration::ZERO, 0)
        .await
        .unwrap();
    // Retention is off, so everything is live; the walk's order is what
    // shows which files the heads' trees hold.
    assert!(live.order(&n()).is_some(), "the head's own file");
    assert!(
        live.order(&f()).is_some(),
        "the file the head inherits from its parent"
    );
    assert!(
        live.order(&w()).is_none(),
        "the file of a changeset no ref reaches"
    );
}

/// Retention's pass walks the current heads' trees, adding their blobs and
/// deriving the rows and filters they lack, under the heads.
#[tokio::test]
async fn a_retention_pass_walks_unstored_heads_past_the_caches() {
    let (blobs, r, _, _) = setup().await;
    let cold = strict(&blobs, &r);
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
    let report = crate::search::retention::retention_pass(&cold, &opts, now + 10, &mut state)
        .await
        .unwrap()
        .expect("a first pass runs");
    assert!(report.heads >= 1, "{report:?}");
    // The head's tree: its root and the directories down to both files.
    assert!(report.trees >= 6, "{report:?}");
    assert!(report.live_blobs >= 2, "{report:?}");
    assert_eq!(report.backfill_failed, 0, "{report:?}");
}

/// The unreachable report reads the trees of changesets no ref reaches,
/// their first parents' and copies', and with exact trees the kept ones,
/// under the changesets of each page.
#[tokio::test]
async fn the_unreachable_report_reads_unstored_trees_past_the_caches() {
    let (blobs, r, _, _) = setup().await;
    let cold = strict(&blobs, &r);
    let opts = crate::gc_unreachable::UnreachableOptions {
        now: i64::MAX / 2,
        grace: std::time::Duration::ZERO,
        ref_log_retention: std::time::Duration::ZERO,
        exact_trees: true,
    };
    let report = crate::gc_unreachable::report(&cold, &opts).await.unwrap();
    assert_eq!(report.missing_nodes, 0, "{report:?}");
}

/// Every read under an empty scope ([`Repo::under_no_changeset`]) passes
/// the scope check, so each call is a decision that its read has no
/// changeset to name. The calls are pinned here: a new one fails this test
/// until it is listed, so it is read in review rather than used to quiet
/// the check.
#[test]
fn under_no_changeset_call_sites_are_pinned() {
    const PINNED: &[(&str, usize)] = &[
        // Deleted changesets' roots, kept until the backup fence; and the
        // blob mark's roots computed without a row (`mark_roots`): their
        // apply on a stored or empty base, and the walk of the tree it
        // stored.
        ("gc.rs", 3),
        // Trigram rows keyed by a tree, recomputed.
        ("integrity/repair.rs", 1),
        // Trigram rows and git tree ids keyed by a tree, checked.
        ("integrity/verify.rs", 2),
        // Its definition.
        ("lazy_tree.rs", 1),
        // Content liveness's first read, retried under each node's head.
        ("search/retention.rs", 1),
    ];
    let src = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("src");
    let mut found: Vec<(String, usize)> = Vec::new();
    let mut dirs = vec![src.clone()];
    while let Some(dir) = dirs.pop() {
        for entry in std::fs::read_dir(&dir).unwrap() {
            let path = entry.unwrap().path();
            if path.is_dir() {
                dirs.push(path);
                continue;
            }
            if path.extension().is_none_or(|e| e != "rs") {
                continue;
            }
            let rel = path
                .strip_prefix(&src)
                .unwrap()
                .to_string_lossy()
                .replace('\\', "/");
            if rel == "scope_maint_tests.rs" {
                continue;
            }
            let text = std::fs::read_to_string(&path).unwrap();
            let calls = text.matches("Repo::under_no_changeset(").count()
                + text.matches("Self::under_no_changeset(").count()
                // Other spellings of an empty list: `Repo::under(&[], ..)`,
                // `reading_under(&[], ..)`, and the scope itself.
                + text.matches("under(&[]").count()
                + text.matches("reading_under_scope(Arc::from([])").count();
            if calls > 0 {
                found.push((rel, calls));
            }
        }
    }
    found.sort();
    let pinned: Vec<(String, usize)> = PINNED.iter().map(|(f, n)| (f.to_string(), *n)).collect();
    assert_eq!(
        found, pinned,
        "the calls of under_no_changeset changed: list each new one here with why its read has \
         no changeset to name"
    );
}
