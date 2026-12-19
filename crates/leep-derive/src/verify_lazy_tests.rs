//! What a full verify of a long history of lazily created trees (ADR 0069)
//! costs: tree derivations, and cache entries scanned for nodes whose
//! origin the caches lost. A soak's final verify of 66 thousand such
//! changesets ran for hours without an end; each changeset's nodes are now
//! read under it, so a lost node derives from its chain.

use std::collections::BTreeMap;
use std::sync::Arc;
use std::time::Instant;

use bytes::Bytes;
use leep_core::memory::{MemoryBlobStore, MemoryMetaStore};
use leep_core::{BlobStore, Changeset, ChangesetId, FileChange, FileKind, MetaStore, RepoPath};

use crate::integrity::{verify, Quiet, VerifyOptions, VerifyReport};
use crate::Repo;

/// Directories and files per directory, as the soak's tree has.
const DIRS: usize = 40;
const FILES: usize = 30;
/// Changesets between search derivations of the head.
const SEARCH_EVERY: usize = 25;

fn change(
    r: &mut BTreeMap<RepoPath, FileChange>,
    path: String,
    content: leep_core::Hash,
    size: usize,
) {
    r.insert(
        RepoPath::new(&path).unwrap(),
        FileChange::Modify {
            content,
            kind: FileKind::Regular,
            size: size as u64,
        },
    );
}

fn changeset(parents: Vec<ChangesetId>, changes: BTreeMap<RepoPath, FileChange>) -> Changeset {
    Changeset {
        parents,
        author: "t".into(),
        timestamp: 1_700_000_000,
        message: "c".into(),
        changes,
        extra: BTreeMap::new(),
    }
}

/// A base of `DIRS` x `FILES` files, then `n` lazily created changesets on
/// a line, each changing one file, on ref `main`; the stores.
async fn lazy_line(n: usize) -> (Arc<dyn BlobStore>, Arc<dyn MetaStore>) {
    let blobs: Arc<dyn BlobStore> = Arc::new(MemoryBlobStore::new());
    let meta: Arc<dyn MetaStore> = Arc::new(MemoryMetaStore::new());
    let r = Repo::new(blobs.clone(), meta.clone()).with_lazy_create_trees(true);
    let mut changes = BTreeMap::new();
    for d in 0..DIRS {
        for f in 0..FILES {
            let body = format!("fn f{d}_{f}() {{}}\n");
            let h = r.put_blob(Bytes::from(body.clone())).await.unwrap();
            change(
                &mut changes,
                format!("src/m{d:02}/f{f:03}.rs"),
                h,
                body.len(),
            );
        }
    }
    let mut tip = r
        .create_changeset(changeset(vec![], changes))
        .await
        .unwrap();
    for i in 0..n {
        let (d, f) = (i % DIRS, (i * 7) % FILES);
        let body = format!("fn f{d}_{f}() {{ {i} }}\n");
        let h = r.put_blob(Bytes::from(body.clone())).await.unwrap();
        let mut changes = BTreeMap::new();
        change(
            &mut changes,
            format!("src/m{d:02}/f{f:03}.rs"),
            h,
            body.len(),
        );
        tip = r
            .create_changeset(changeset(vec![tip], changes))
            .await
            .unwrap();
        // The soak warms search on main every so often: rows keyed by the
        // tree nodes of those heads, which verify recomputes by tree.
        if i % SEARCH_EVERY == SEARCH_EVERY - 1 {
            r.derive_search(tip).await.unwrap();
        }
    }
    meta.cas_ref("main", None, Some(tip)).await.unwrap();
    (blobs, meta)
}

/// Text with many trigrams of its own, as the soak's files have, so the
/// filter rows of a few hundred files outgrow a small memo.
fn code(seed: usize) -> String {
    let mut x = seed as u64 ^ 0x9e37_79b9_7f4a_7c15;
    let mut s = String::new();
    for k in 0..12 {
        x = x
            .wrapping_mul(6_364_136_223_846_793_005)
            .wrapping_add(1_442_695_040_888_963_407);
        s.push_str(&format!(
            "pub fn h{k}_{:x}(v: u64) -> u64 {{ v ^ 0x{:x} }}\n",
            x >> 40,
            x >> 20
        ));
    }
    s
}

/// A base of `dirs` x `files` files of [`code`], then `n` lazily created
/// changesets on a line, each changing one file, with search derived on
/// every one as the soak's server does: every tree node has a filter row.
async fn searched_line(
    n: usize,
    dirs: usize,
    files: usize,
) -> (Arc<dyn BlobStore>, Arc<dyn MetaStore>) {
    let blobs: Arc<dyn BlobStore> = Arc::new(MemoryBlobStore::new());
    let meta: Arc<dyn MetaStore> = Arc::new(MemoryMetaStore::new());
    let r = Repo::new(blobs.clone(), meta.clone()).with_lazy_create_trees(true);
    let mut changes = BTreeMap::new();
    for d in 0..dirs {
        for f in 0..files {
            let body = code(d * files + f);
            let h = r.put_blob(Bytes::from(body.clone())).await.unwrap();
            change(
                &mut changes,
                format!("src/m{d:02}/f{f:03}.rs"),
                h,
                body.len(),
            );
        }
    }
    let mut tip = r
        .create_changeset(changeset(vec![], changes))
        .await
        .unwrap();
    r.derive_search(tip).await.unwrap();
    for i in 0..n {
        let (d, f) = (i % dirs, (i * 7) % files);
        let body = code(1_000_000 + i);
        let h = r.put_blob(Bytes::from(body.clone())).await.unwrap();
        let mut changes = BTreeMap::new();
        change(
            &mut changes,
            format!("src/m{d:02}/f{f:03}.rs"),
            h,
            body.len(),
        );
        tip = r
            .create_changeset(changeset(vec![tip], changes))
            .await
            .unwrap();
        r.derive_search(tip).await.unwrap();
    }
    meta.cas_ref("main", None, Some(tip)).await.unwrap();
    (blobs, meta)
}

/// Tree filter rows checked, both kinds.
fn tree_rows_checked(report: &VerifyReport) -> u64 {
    [crate::search::KEYFRAME_KIND, crate::search::TREE_KIND]
        .iter()
        .filter_map(|k| report.derived.get(*k))
        .map(|k| k.checked)
        .sum()
}

/// `verify --full --rehash` from a fresh handle, as an operator runs it
/// after a restore, and how long it took.
/// Caches small enough that a history of a few thousand changesets
/// outgrows them, as 66 thousand outgrow the default ones.
const SMALL_CACHES: usize = crate::repo::DEFAULT_CACHE_BYTES / 64;

async fn verify_cold(
    blobs: &Arc<dyn BlobStore>,
    meta: &Arc<dyn MetaStore>,
    cache_bytes: usize,
) -> (VerifyReport, std::time::Duration) {
    let fresh = Repo::new(blobs.clone(), meta.clone()).with_cache_budget(cache_bytes);
    let opts = VerifyOptions {
        full: true,
        rehash: true,
        ..VerifyOptions::default()
    };
    let t0 = Instant::now();
    let report = verify(&fresh, &opts, &Quiet).await.unwrap();
    (report, t0.elapsed())
}

/// The derivations and scans a verify makes grow with the changesets, not
/// with their square, however small the caches: twice the history costs
/// about twice the derivations, and no climb through the caches, as every
/// lazy node is read under its changeset. With caches this small each
/// changeset's root tree row is derived again from its chain, a level of
/// its path at a time: about 35 derivations per changeset, where the
/// default caches need about one.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn verify_of_a_lazy_history_derives_each_tree_about_once() {
    const N: usize = 150;
    let mut derivations = Vec::new();
    for n in [N, 2 * N] {
        let (blobs, meta) = lazy_line(n).await;
        let (report, _) = verify_cold(&blobs, &meta, SMALL_CACHES).await;
        assert!(report.problems.is_empty(), "{:?}", report.problems);
        let s = &report.stats;
        assert!(s.lazy_tree_nodes > 0, "the history is lazy: {s:?}");
        assert!(
            s.lazy_derivations <= 48 * n as u64,
            "{} derivations for {n} changesets: {s:?}",
            s.lazy_derivations
        );
        assert_eq!(s.lazy_climb_scanned, 0, "{s:?}");
        // Rows keyed by a tree are recomputed under no changeset: none may
        // be skipped because the small caches lost its node's origin.
        let k = &report.derived[crate::search::TREE_KIND];
        assert!(k.checked > 0, "{k:?}");
        assert_eq!((k.skipped, k.unreachable), (0, 0), "{k:?}");
        derivations.push(s.lazy_derivations);
    }
    assert!(
        derivations[1] * 2 <= derivations[0] * 5,
        "derivations grew faster than the history: {derivations:?}"
    );
}

/// A full verify reads each tree node about once per kind of filter row,
/// not once per directory of the tree per row: rows checked in key
/// order, each recomputing what a small memo had lost, made a soak's
/// final verify cost rows x tree size (30 minutes for 9 thousand
/// changesets; most of a day for 66 thousand).
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn verify_reads_each_tree_node_about_once_per_filter_kind() {
    const N: usize = 200;
    let (blobs, meta) = searched_line(N, 12, 50).await;
    let (report, _) = verify_cold(&blobs, &meta, SMALL_CACHES).await;
    assert!(report.problems.is_empty(), "{:?}", report.problems);
    let rows = tree_rows_checked(&report);
    let s = &report.stats;
    println!(
        "rows={rows} frames={} clears={}",
        s.tree_row_frames, s.tree_row_memo_clears
    );
    assert!(
        rows >= 2 * N as u64,
        "every changeset's nodes have rows: {rows}"
    );
    assert!(
        s.tree_row_memo_clears > 0,
        "the memo is small enough to matter: {s:?}"
    );
    // One pass per kind, keyframes then patches, each reading every node
    // that has a row once; in key order it was eight times that here.
    assert!(
        s.tree_row_frames <= 3 * s.tree_nodes,
        "{} tree nodes read to check {rows} filter rows of {} nodes: {s:?}",
        s.tree_row_frames,
        s.tree_nodes
    );
}

/// The timing behind the budget above: `LEEP_VERIFY_EXPERIMENT=1000,2000,4000
/// cargo test -p leep-derive --release verify_lazy_experiment -- --ignored
/// --nocapture` prints, per history length, the time and the counts.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
#[ignore]
async fn verify_lazy_experiment() {
    let sizes = std::env::var("LEEP_VERIFY_EXPERIMENT").unwrap_or_else(|_| "1000".into());
    let cache_bytes =
        std::env::var("LEEP_VERIFY_CACHE_BYTES").map_or(SMALL_CACHES, |v| v.parse().unwrap());
    for n in sizes.split(',').map(|s| s.trim().parse::<usize>().unwrap()) {
        let (blobs, meta) = lazy_line(n).await;
        let (report, took) = verify_cold(&blobs, &meta, cache_bytes).await;
        let s = &report.stats;
        println!(
            "VERIFY-LAZY n={n} cache_bytes={cache_bytes} secs={:.2} problems={} tree_nodes={} \
             lazy_tree_nodes={} derivations={} climb_scanned={}",
            took.as_secs_f64(),
            report.problems.len(),
            s.tree_nodes,
            s.lazy_tree_nodes,
            s.lazy_derivations,
            s.lazy_climb_scanned
        );
    }
}
