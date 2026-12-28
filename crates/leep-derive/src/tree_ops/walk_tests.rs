//! The paged walks against the old ones: the same items in the same order
//! for every cursor and page size, also with names that sort close to `/`;
//! and what a page costs: store round trips, nodes read and entries built.

use std::cell::Cell;
use std::collections::BTreeSet;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::Arc;

use async_trait::async_trait;
use bytes::Bytes;
use leep_core::memory::{MemoryBlobStore, MemoryMetaStore};
use leep_core::store::{BlobMeta, BlobStore};
use leep_core::{ChangesetId, Hash, Result, TreeNode};

use crate::filter_log::tests::Lcg;
use crate::tests::{commit, repo};
use crate::Repo;

thread_local! {
    /// Entries a walk built on this thread (items put in its queue).
    pub(super) static BUILT: Cell<usize> = const { Cell::new(0) };
}

/// Names that sort around `/` and are prefixes of each other: `a/` sorts
/// after `a b`, `a!`, `a-b` and `a.b`, though `a` sorts before them.
const NAMES: [&str; 10] = [
    "a", "a b", "a!", "a-b", "a.b", "a.b.c", "a0", "ab", "b", "é",
];

fn random_paths(rng: &mut Lcg, n: usize) -> BTreeSet<String> {
    let mut paths = BTreeSet::new();
    while paths.len() < n {
        let depth = 1 + rng.below(4);
        let p = (0..depth)
            .map(|_| NAMES[rng.below(NAMES.len())])
            .collect::<Vec<_>>()
            .join("/");
        let clash = paths.iter().any(|q: &String| {
            *q == p || p.starts_with(&format!("{q}/")) || q.starts_with(&format!("{p}/"))
        });
        if !clash {
            paths.insert(p);
        }
    }
    paths
}

/// A random tree, and a child that deletes, edits and adds files and
/// swaps files for directories and back.
async fn two_trees(r: &Repo, rng: &mut Lcg) -> (ChangesetId, ChangesetId, BTreeSet<String>) {
    let paths = random_paths(rng, 30);
    let bodies: Vec<(String, String)> = paths
        .iter()
        .map(|p| (p.clone(), format!("{p}\n")))
        .collect();
    let files: Vec<(&str, Option<&str>)> = bodies
        .iter()
        .map(|(p, b)| (p.as_str(), Some(b.as_str())))
        .collect();
    let c1 = commit(r, &[], &files, "c1").await;
    let mut now = paths.clone();
    let mut change: Vec<(String, Option<String>)> = Vec::new();
    for p in &paths {
        match rng.below(4) {
            0 => {
                change.push((p.clone(), None));
                now.remove(p);
            }
            1 => change.push((p.clone(), Some("2\n".into()))),
            _ => {}
        }
    }
    // Swap a file for a directory: delete it, add a file under its name.
    let gone: Vec<String> = change
        .iter()
        .filter(|(_, b)| b.is_none())
        .map(|(p, _)| p.clone())
        .collect();
    for p in gone.iter().take(2) {
        let under = format!("{p}/{}", NAMES[rng.below(NAMES.len())]);
        if !now
            .iter()
            .any(|q| under.starts_with(&format!("{q}/")) || q.starts_with(&format!("{under}/")))
        {
            change.push((under.clone(), Some("3\n".into())));
            now.insert(under);
        }
    }
    for p in random_paths(rng, 8) {
        let clash = now
            .iter()
            .any(|q| *q == p || p.starts_with(&format!("{q}/")) || q.starts_with(&format!("{p}/")));
        if !clash {
            change.push((p.clone(), Some("4\n".into())));
            now.insert(p);
        }
    }
    let files: Vec<(&str, Option<&str>)> = change
        .iter()
        .map(|(p, b)| (p.as_str(), b.as_deref()))
        .collect();
    let c2 = commit(r, &[c1], &files, "c2").await;
    let mut all = paths;
    all.extend(now);
    (c1, c2, all)
}

/// Cursors around every path and directory of `paths`: the path itself,
/// and strings that sort just before, inside and after it.
fn cursors(paths: &BTreeSet<String>) -> Vec<Option<String>> {
    let mut stems: BTreeSet<String> = BTreeSet::new();
    for p in paths {
        let mut at = 0;
        while let Some(i) = p[at..].find('/') {
            stems.insert(p[..at + i].to_string());
            at += i + 1;
        }
        stems.insert(p.clone());
    }
    let mut out = vec![None, Some(String::new())];
    for s in stems {
        for tail in ["", "/", "!", "-", ".", "/~", "~"] {
            out.push(Some(format!("{s}{tail}")));
        }
    }
    out
}

const WANTS: [usize; 5] = [1, 2, 7, 1000, usize::MAX];

#[tokio::test]
async fn the_walks_give_what_the_old_ones_gave_for_every_cursor_and_page() {
    let mut rng = Lcg(29);
    for _ in 0..5 {
        let r = repo();
        let (c1, c2, paths) = two_trees(&r, &mut rng).await;
        let (t1, t2) = (
            r.root_tree(c1).await.unwrap(),
            r.root_tree(c2).await.unwrap(),
        );
        let empty = TreeNode::empty_hash();
        let mut prefixes: Vec<String> = vec![String::new()];
        prefixes.extend(
            paths
                .iter()
                .filter_map(|p| p.split_once('/').map(|(d, _)| d.to_string())),
        );
        prefixes.sort();
        prefixes.dedup();
        prefixes.truncate(3);
        for after in cursors(&paths) {
            let after = after.as_deref();
            for prefix in &prefixes {
                for want in WANTS {
                    for id in [c1, c2] {
                        let new = Repo::reading_under(
                            &[id],
                            Box::pin(r.files_after_in(id, prefix, after, want)),
                        )
                        .await
                        .unwrap();
                        let old = Repo::reading_under(
                            &[id],
                            Box::pin(r.old_files_after(id, prefix, after, want)),
                        )
                        .await
                        .unwrap();
                        assert_eq!(
                            new, old,
                            "files of {id} under {prefix:?} after {after:?}, {want}"
                        );
                    }
                    // Under the changesets the trees are of, as `diff_page` reads.
                    for (from, to, of) in [
                        (t1, t2, &[c1, c2][..]),
                        (t2, t1, &[c2, c1][..]),
                        (empty, t2, &[c2][..]),
                    ] {
                        let new = Repo::reading_under(
                            of,
                            Box::pin(r.diff_trees_after(from, to, prefix, after, want)),
                        )
                        .await
                        .unwrap();
                        let old = Repo::reading_under(
                            of,
                            Box::pin(r.old_diff_trees_after(from, to, prefix, after, want)),
                        )
                        .await
                        .unwrap();
                        assert_eq!(new, old, "diff under {prefix:?} after {after:?}, {want}");
                    }
                }
            }
        }
    }
}

/// A memory store that counts its round trips and the blobs asked for.
struct Counting {
    inner: MemoryBlobStore,
    calls: AtomicUsize,
    blobs: AtomicUsize,
}

#[async_trait]
impl BlobStore for Counting {
    async fn put_with_hash(&self, hash: Hash, data: Bytes) -> Result<()> {
        self.inner.put_with_hash(hash, data).await
    }

    async fn get(&self, hash: &Hash) -> Result<Option<Bytes>> {
        self.calls.fetch_add(1, Ordering::Relaxed);
        self.blobs.fetch_add(1, Ordering::Relaxed);
        self.inner.get(hash).await
    }

    async fn get_many(&self, hashes: &[Hash]) -> Result<Vec<Option<Bytes>>> {
        self.calls.fetch_add(1, Ordering::Relaxed);
        self.blobs.fetch_add(hashes.len(), Ordering::Relaxed);
        self.inner.get_many(hashes).await
    }

    async fn list_page(&self, after: Option<Hash>, limit: usize) -> Result<Vec<BlobMeta>> {
        self.inner.list_page(after, limit).await
    }

    async fn delete(&self, hash: &Hash) -> Result<()> {
        self.inner.delete(hash).await
    }
}

#[derive(Debug, PartialEq)]
struct Cost {
    items: usize,
    calls: usize,
    nodes: usize,
    built: usize,
}

struct Shape {
    name: &'static str,
    blobs: Arc<Counting>,
    meta: Arc<MemoryMetaStore>,
    c1: ChangesetId,
    c2: ChangesetId,
}

/// `paths` as one changeset, and a child that edits every file.
async fn shape(name: &'static str, paths: Vec<String>) -> Shape {
    shape_editing(name, paths, |_| true).await
}

/// `paths` as one changeset, and a child that edits the files `edits` picks.
async fn shape_editing(
    name: &'static str,
    paths: Vec<String>,
    edits: impl Fn(&str) -> bool,
) -> Shape {
    let blobs = Arc::new(Counting {
        inner: MemoryBlobStore::new(),
        calls: AtomicUsize::new(0),
        blobs: AtomicUsize::new(0),
    });
    let meta = Arc::new(MemoryMetaStore::new());
    let r = Repo::new(blobs.clone(), meta.clone());
    // Contents of their own, so no two directories are the same node.
    let edit = |v: u8| -> Vec<(String, String)> {
        paths
            .iter()
            .map(|p| (p.clone(), format!("{p} {v}\n")))
            .collect()
    };
    let (one, two) = (edit(1), edit(2));
    let files: Vec<(&str, Option<&str>)> = one
        .iter()
        .map(|(p, b)| (p.as_str(), Some(b.as_str())))
        .collect();
    let c1 = commit(&r, &[], &files, "c1").await;
    let files: Vec<(&str, Option<&str>)> = two
        .iter()
        .filter(|(p, _)| edits(p))
        .map(|(p, b)| (p.as_str(), Some(b.as_str())))
        .collect();
    let c2 = commit(&r, &[c1], &files, "c2").await;
    Shape {
        name,
        blobs,
        meta,
        c1,
        c2,
    }
}

#[derive(Clone, Copy, Debug, PartialEq)]
enum Walk {
    Files,
    Diff,
    OldFiles,
    OldDiff,
}

impl Shape {
    /// What one walk costs on a fresh repo (no cache), past reading the
    /// root trees.
    async fn cost(&self, walk: Walk, after: Option<&str>, want: usize) -> Cost {
        let r = Repo::new(self.blobs.clone(), self.meta.clone());
        let (t1, t2) = (
            r.root_tree(self.c1).await.unwrap(),
            r.root_tree(self.c2).await.unwrap(),
        );
        let (calls, nodes) = (
            self.blobs.calls.load(Ordering::Relaxed),
            self.blobs.blobs.load(Ordering::Relaxed),
        );
        BUILT.with(|b| b.set(0));
        let id = self.c1;
        // Under the changesets read, as the server's callers read.
        let both = [self.c1, self.c2];
        let items = match walk {
            Walk::Files => Repo::reading_under(&[id], r.files_after_in(id, "", after, want))
                .await
                .unwrap()
                .len(),
            Walk::OldFiles => Repo::reading_under(&[id], r.old_files_after(id, "", after, want))
                .await
                .unwrap()
                .len(),
            Walk::Diff => Repo::reading_under(&both, r.diff_trees_after(t1, t2, "", after, want))
                .await
                .unwrap()
                .len(),
            Walk::OldDiff => {
                Repo::reading_under(&both, r.old_diff_trees_after(t1, t2, "", after, want))
                    .await
                    .unwrap()
                    .len()
            }
        };
        Cost {
            items,
            calls: self.blobs.calls.load(Ordering::Relaxed) - calls,
            nodes: self.blobs.blobs.load(Ordering::Relaxed) - nodes,
            built: BUILT.with(|b| b.get()),
        }
    }
}

async fn shapes(scale: usize) -> Vec<Shape> {
    let s = scale;
    vec![
        // Directories of many files.
        shape(
            "A",
            (0..10 * s)
                .flat_map(|d| (0..50 * s).map(move |f| format!("m/d{d:03}/f{f:05}")))
                .collect(),
        )
        .await,
        // An ordinary tree: directories of directories of a few files.
        shape(
            "B",
            (0..5 * s)
                .flat_map(|a| {
                    (0..4 * s)
                        .flat_map(move |b| (0..10).map(move |f| format!("a{a:02}/b{b:02}/f{f:02}")))
                })
                .collect(),
        )
        .await,
        // A chain 12 levels deep, with files at the bottom.
        shape(
            "chain",
            (0..20 * s)
                .map(|f| format!("{}/f{f:04}", ["c"; 12].join("/")))
                .collect(),
        )
        .await,
        // A diff where most of each directory is the same.
        shape_editing(
            "one change per directory",
            (0..10 * s)
                .flat_map(|d| (0..50 * s).map(move |f| format!("m/d{d:03}/f{f:05}")))
                .collect(),
            |p| p.ends_with("f00007"),
        )
        .await,
        // Many directories of one file each.
        shape(
            "one-file dirs",
            (0..1000 * s).map(|d| format!("d{d:05}/f")).collect(),
        )
        .await,
    ]
}

/// A page builds about the entries it returns and reads no more nodes than
/// the old walk, in at most about twice its round trips; a whole walk costs
/// what it did.
#[tokio::test]
async fn a_page_builds_what_it_returns_in_few_round_trips() {
    for s in shapes(1).await {
        let r = Repo::new(s.blobs.clone(), s.meta.clone());
        let (t1, t2) = (
            r.root_tree(s.c1).await.unwrap(),
            r.root_tree(s.c2).await.unwrap(),
        );
        let files: Vec<String> = r
            .list_files(s.c1, "")
            .await
            .unwrap()
            .into_iter()
            .map(|f| f.path.to_string())
            .collect();
        let diff: Vec<String> = Repo::reading_under(&[s.c1, s.c2], r.diff_trees(t1, t2, ""))
            .await
            .unwrap()
            .into_iter()
            .map(|e| e.path.to_string())
            .collect();
        for (walk, old, paths) in [
            (Walk::Files, Walk::OldFiles, &files),
            (Walk::Diff, Walk::OldDiff, &diff),
        ] {
            let new = s.cost(walk, None, usize::MAX).await;
            let was = s.cost(old, None, usize::MAX).await;
            let (n, o) = (
                (new.items, new.calls, new.nodes),
                (was.items, was.calls, was.nodes),
            );
            assert_eq!(n, o, "{} whole {walk:?}", s.name);
            let total = paths.len();
            for want in [1, 11, 101] {
                // At the start, in the middle and near the end.
                for at in [0, total / 2, total.saturating_sub(want)] {
                    let after = at.checked_sub(1).map(|i| paths[i].as_str());
                    let new = s.cost(walk, after, want).await;
                    let was = s.cost(old, after, want).await;
                    let what = format!(
                        "{} {walk:?} of {want} after {after:?}: {new:?}, old {was:?}",
                        s.name
                    );
                    assert_eq!(new.items, was.items, "{what}");
                    assert!(new.built <= 2 * want, "{what}");
                    assert!(new.nodes <= was.nodes, "{what}");
                    assert!(new.calls <= 2 * was.calls, "{what}");
                }
            }
        }
    }
}
