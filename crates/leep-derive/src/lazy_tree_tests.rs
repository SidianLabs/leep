//! Trees created without their nodes (ADR 0069): every read answers as if
//! the create had stored them, lands land the same changesets, and GC,
//! sweeps and verification treat the missing nodes as derivable, not lost.
//!
//! Most tests run one history twice, on an eager repository and on a lazy
//! one with stores of their own, and compare what cold handles (empty
//! caches, so every unstored node is derived from the stores) answer.

use std::collections::BTreeMap;
use std::sync::Arc;
use std::time::Duration;

use bytes::Bytes;
use leep_core::api::{Authorship, MergeRequest};
use leep_core::memory::{MemoryBlobStore, MemoryMetaStore};
use leep_core::{
    BlobStore, Changeset, ChangesetId, FileChange, FileKind, Hash, RepoPath, TreeNode,
};
use leep_testkit::Rng;

use crate::fault_tests::TestClock;
use crate::lazy_tree::MAX_LAZY_DEPTH;
use crate::Repo;

struct Pair {
    eager: Repo,
    lazy: Repo,
    eager_blobs: Arc<MemoryBlobStore>,
    lazy_blobs: Arc<MemoryBlobStore>,
}

fn pair() -> Pair {
    let eager_blobs = Arc::new(MemoryBlobStore::new());
    let lazy_blobs = Arc::new(MemoryBlobStore::new());
    Pair {
        eager: Repo::new(eager_blobs.clone(), Arc::new(MemoryMetaStore::new())),
        lazy: Repo::new(lazy_blobs.clone(), Arc::new(MemoryMetaStore::new()))
            .with_lazy_create_trees(true),
        eager_blobs,
        lazy_blobs,
    }
}

/// A handle on `r`'s stores with nothing cached.
pub(crate) fn cold(r: &Repo) -> Repo {
    Repo::new(r.blobs().clone(), r.meta().clone())
}

pub(crate) fn rp(s: &str) -> RepoPath {
    RepoPath::new(s).unwrap()
}

pub(crate) fn cs(
    parents: &[ChangesetId],
    changes: BTreeMap<RepoPath, FileChange>,
    msg: &str,
) -> Changeset {
    Changeset {
        parents: parents.to_vec(),
        author: "t".into(),
        timestamp: 1,
        message: msg.into(),
        changes,
        extra: BTreeMap::new(),
    }
}

pub(crate) async fn changes(
    r: &Repo,
    files: &[(&str, Option<&str>)],
) -> BTreeMap<RepoPath, FileChange> {
    let mut out = BTreeMap::new();
    for (p, c) in files {
        let ch = match c {
            Some(t) => {
                let content = r
                    .put_blob(Bytes::copy_from_slice(t.as_bytes()))
                    .await
                    .unwrap();
                FileChange::Modify {
                    content,
                    kind: FileKind::Regular,
                    size: t.len() as u64,
                }
            }
            None => FileChange::Delete,
        };
        out.insert(rp(p), ch);
    }
    out
}

impl Pair {
    /// Create the same changeset on both; both must agree on the outcome.
    async fn commit(
        &self,
        parents: &[ChangesetId],
        files: &[(&str, Option<&str>)],
        msg: &str,
    ) -> Option<ChangesetId> {
        let a = self
            .eager
            .create_changeset(cs(parents, changes(&self.eager, files).await, msg))
            .await;
        let b = self
            .lazy
            .create_changeset(cs(parents, changes(&self.lazy, files).await, msg))
            .await;
        assert_eq!(format!("{a:?}"), format!("{b:?}"), "create {files:?}");
        a.ok()
    }

    async fn land(&self, id: ChangesetId) -> String {
        let a = self.eager.land(id, "main").await;
        let b = self.lazy.land(id, "main").await;
        let (a, b) = (format!("{a:?}"), format!("{b:?}"));
        assert_eq!(a, b, "land {id}");
        a
    }
}

/// What a client can read of `id`, from a cold handle on `r`.
async fn reads(r: &Repo, id: ChangesetId) -> String {
    let r = cold(r);
    let c = r.get_changeset(id).await.unwrap();
    let mut out = format!("root {}\n", r.root_tree(id).await.unwrap());
    let files = r.list_files(id, "").await.unwrap();
    out += &format!("files {files:?}\n");
    out += &format!("dir {:?}\n", r.list_dir(id, "").await.map(|t| t.entries));
    out += &format!(
        "diff {:?}\n",
        r.diff(c.parents.first().copied(), id, "").await
    );
    for f in &files {
        let data = r.read_file(id, &f.path).await.unwrap().map(|(_, b)| b);
        out += &format!("cat {} {data:?}\n", f.path);
        let blame = r.blame(id, &f.path).await.unwrap();
        out += &format!("blame {} {:?}\n", f.path, blame.lines);
        let (last, _) = r.last_change(id, f.path.as_str()).await.unwrap();
        out += &format!("last {} {}\n", f.path, last.id);
    }
    let log: Vec<ChangesetId> = r
        .log(id, Some("d"), 20)
        .await
        .unwrap()
        .into_iter()
        .map(|i| i.id)
        .collect();
    out += &format!("log d {log:?}\n");
    let hits = r
        .search(id, &crate::SearchQuery::new("line"))
        .await
        .unwrap();
    out += &format!("search {:?}\n", hits.matches);
    out
}

async fn root_stored(blobs: &MemoryBlobStore, root: Hash) -> bool {
    root == TreeNode::empty_hash() || blobs.contains(&root).await.unwrap()
}

/// Tree nodes in a store: every stored blob that decodes as one.
async fn tree_nodes(blobs: &MemoryBlobStore) -> usize {
    let mut n = 0;
    for m in blobs.list_page(None, usize::MAX).await.unwrap() {
        let b = blobs.get(&m.hash).await.unwrap().unwrap();
        if TreeNode::decode(&b).is_ok_and(|t| t.hash() == m.hash) {
            n += 1;
        }
    }
    n
}

#[tokio::test]
async fn a_lazy_create_writes_no_tree_node_and_reads_the_same() {
    let p = pair();
    let base = p
        .commit(
            &[],
            &[
                ("d/a/one.txt", Some("line one\n")),
                ("top.txt", Some("t\n")),
            ],
            "base",
        )
        .await
        .unwrap();
    let (eager_nodes, lazy_nodes) = (
        tree_nodes(&p.eager_blobs).await,
        tree_nodes(&p.lazy_blobs).await,
    );
    assert_eq!(eager_nodes, 3, "the root, d and d/a");
    assert_eq!(lazy_nodes, 0, "a lazy create writes no tree node");
    let blobs_before = p
        .lazy_blobs
        .list_page(None, usize::MAX)
        .await
        .unwrap()
        .len();
    let next = p
        .commit(
            &[base],
            &[
                ("d/b/two.txt", Some("line two\n")),
                ("top.txt", None),
                ("d/a/one.txt", Some("line one, again\n")),
            ],
            "next",
        )
        .await
        .unwrap();
    // Only the two contents were uploaded; nothing else was written.
    assert_eq!(
        p.lazy_blobs
            .list_page(None, usize::MAX)
            .await
            .unwrap()
            .len(),
        blobs_before + 2
    );
    assert_eq!(tree_nodes(&p.lazy_blobs).await, 0);
    assert!(tree_nodes(&p.eager_blobs).await > eager_nodes);
    for id in [base, next] {
        assert_eq!(reads(&p.eager, id).await, reads(&p.lazy, id).await);
    }
    // The same checks and errors as a stored create.
    let bad = p
        .commit(&[next], &[("top.txt", None)], "delete absent")
        .await;
    assert!(bad.is_none());
    let clash = p
        .commit(&[next], &[("d/b", Some("x"))], "file over dir")
        .await;
    assert!(clash.is_none());
}

#[tokio::test]
async fn a_lazy_run_is_bounded_and_derives_from_cold_handles() {
    let p = pair();
    let mut tip = p
        .commit(&[], &[("d/f0", Some("line 0\n"))], "c0")
        .await
        .unwrap();
    let mut ids = vec![tip];
    for i in 1..30 {
        let path = format!("d/s{}/f{i}", i % 4);
        let body = format!("line {i}\n");
        tip = p
            .commit(&[tip], &[(path.as_str(), Some(body.as_str()))], "c")
            .await
            .unwrap();
        ids.push(tip);
    }
    // Every (MAX_LAZY_DEPTH + 1)th create stores its tree, whole.
    let stored: Vec<bool> = {
        let mut v = Vec::new();
        for id in &ids {
            v.push(root_stored(&p.lazy_blobs, p.lazy.root_tree(*id).await.unwrap()).await);
        }
        v
    };
    let period = MAX_LAZY_DEPTH as usize + 1;
    for (i, s) in stored.iter().enumerate() {
        assert_eq!(*s, i % period == period - 1, "changeset {i}");
    }
    for id in &ids {
        assert_eq!(reads(&p.eager, *id).await, reads(&p.lazy, *id).await);
    }
    // A cold read of the tip derives at most the run above a stored tree.
    let c = cold(&p.lazy);
    c.list_files(tip, "").await.unwrap();
    assert!((c.lazy_tree_derivations() as usize) < period);
    assert!(c.lazy_tree_derivations() > 0);
}

#[tokio::test]
async fn a_fast_forward_land_stores_the_tree_and_a_copy_reads_the_same() {
    let p = pair();
    let base = p
        .commit(&[], &[("d/f", Some("line base\n"))], "base")
        .await
        .unwrap();
    assert!(p.land(base).await.contains("rebased: false"));
    let root = p.lazy.root_tree(base).await.unwrap();
    assert!(
        root_stored(&p.lazy_blobs, root).await,
        "the ref's tree is stored"
    );
    // A stack of two lazy creates, fast-forwarded: the tip's tree is stored.
    let a = p
        .commit(&[base], &[("d/a", Some("line a\n"))], "a")
        .await
        .unwrap();
    let b = p
        .commit(&[a], &[("e/b", Some("line b\n"))], "b")
        .await
        .unwrap();
    p.land(b).await;
    assert!(root_stored(&p.lazy_blobs, p.lazy.root_tree(b).await.unwrap()).await);
    assert!(!root_stored(&p.lazy_blobs, p.lazy.root_tree(a).await.unwrap()).await);
    // Overlapping changes from an old base: the slow path merges them.
    let side = p
        .commit(&[base], &[("d/f", Some("line base\nside\n"))], "side")
        .await
        .unwrap();
    let on_top = p
        .commit(&[side], &[("d/c", Some("line c\n"))], "on top")
        .await
        .unwrap();
    let landed = p.land(on_top).await;
    assert!(landed.contains("rebased: true"), "{landed}");
    let head = p.eager.meta().get_ref("main").await.unwrap().unwrap();
    assert_eq!(head, p.lazy.meta().get_ref("main").await.unwrap().unwrap());
    for id in [base, a, b, side, on_top, head] {
        assert_eq!(reads(&p.eager, id).await, reads(&p.lazy, id).await);
    }
}

/// Random histories of creates (on the head, on unlanded changesets, on old
/// changesets), lands, merges and rebases, in both modes: every answer, the
/// head and what every changeset reads are the same.
#[tokio::test]
async fn random_histories_answer_the_same_eager_and_lazy() {
    for seed in 1..=12u64 {
        let p = pair();
        let mut rng = Rng::new(seed);
        let mut known: Vec<ChangesetId> = Vec::new();
        let paths = ["d/a", "d/b", "d/x/c", "e/f", "e/y/g", "top"];
        for step in 0..60 {
            let head = p.eager.meta().get_ref("main").await.unwrap();
            match rng.below(10) {
                0..=4 => {
                    let parent = match (rng.below(3), head) {
                        (0, _) | (_, None) if !known.is_empty() => {
                            Some(known[rng.below(known.len())])
                        }
                        (_, h) => h,
                    };
                    let parents: Vec<ChangesetId> = parent.into_iter().collect();
                    let existing = match parent {
                        Some(id) => p.eager.list_files(id, "").await.unwrap(),
                        None => Vec::new(),
                    };
                    let mut files: Vec<(String, Option<String>)> = Vec::new();
                    for _ in 0..1 + rng.below(3) {
                        if !existing.is_empty() && rng.below(4) == 0 {
                            let f = &existing[rng.below(existing.len())];
                            files.push((f.path.to_string(), None));
                        } else {
                            let path = paths[rng.below(paths.len())].to_string();
                            files.push((path, Some(format!("line {seed} {step}\n"))));
                        }
                    }
                    files.sort();
                    files.dedup_by(|a, b| a.0 == b.0);
                    let files: Vec<(&str, Option<&str>)> = files
                        .iter()
                        .map(|(p, c)| (p.as_str(), c.as_deref()))
                        .collect();
                    if let Some(id) = p.commit(&parents, &files, &format!("s{step}")).await {
                        known.push(id);
                    }
                }
                5..=7 if !known.is_empty() => {
                    let id = known[rng.below(known.len())];
                    let r = p.land(id).await;
                    if let Some(h) = p.eager.meta().get_ref("main").await.unwrap() {
                        if !r.contains("Conflicts") {
                            known.push(h);
                        }
                    }
                }
                8 if known.len() >= 2 => {
                    let ours = known[rng.below(known.len())];
                    let theirs = known[rng.below(known.len())];
                    let req = || MergeRequest {
                        parents: [ours, theirs],
                        message: "merge".into(),
                        authorship: Authorship {
                            author: "t".into(),
                            timestamp: Some(1),
                        },
                        extra: BTreeMap::new(),
                    };
                    let a = p.eager.merge(req()).await;
                    let b = p.lazy.merge(req()).await;
                    assert_eq!(format!("{a:?}"), format!("{b:?}"), "seed {seed} merge");
                    if let Ok(leep_core::api::MergeResponse::Merged { id }) = a {
                        known.push(id);
                    }
                }
                9 if !known.is_empty() && head.is_some() => {
                    let id = known[rng.below(known.len())];
                    let onto = head.unwrap();
                    let a = p.eager.rebase(id, onto).await;
                    let b = p.lazy.rebase(id, onto).await;
                    assert_eq!(format!("{a:?}"), format!("{b:?}"), "seed {seed} rebase");
                    if let Ok(leep_core::api::RebaseResponse::Rebased { id }) = a {
                        known.push(id);
                    }
                }
                _ => {}
            }
        }
        assert_eq!(
            p.eager.meta().list_refs().await.unwrap(),
            p.lazy.meta().list_refs().await.unwrap(),
            "seed {seed}"
        );
        for id in &known {
            assert_eq!(
                reads(&p.eager, *id).await,
                reads(&p.lazy, *id).await,
                "seed {seed}: {id}"
            );
        }
        // Forced lazy creation (the lazy-read sweep) makes the eager side
        // lazy too, so only the answers can be compared.
        if !crate::lazy_tree::sweep_forces_lazy_create() {
            assert!(
                tree_nodes(&p.lazy_blobs).await < tree_nodes(&p.eager_blobs).await,
                "seed {seed}"
            );
        }
    }
}

/// A history with unlanded lazy stacks, a fast-forward and copies.
async fn mixed_history(p: &Pair) -> Vec<ChangesetId> {
    let base = p
        .commit(
            &[],
            &[("d/a", Some("line a\n")), ("e/b", Some("line b\n"))],
            "base",
        )
        .await
        .unwrap();
    p.land(base).await;
    let mut ids = vec![base];
    let mut tip = base;
    for i in 0..5 {
        let path = format!("d/s{i}");
        let body = format!("line {i}\n");
        tip = p
            .commit(&[tip], &[(path.as_str(), Some(body.as_str()))], "stack")
            .await
            .unwrap();
        ids.push(tip);
    }
    let other = p
        .commit(&[base], &[("e/b", Some("line b2\n"))], "other")
        .await
        .unwrap();
    ids.push(other);
    p.land(other).await;
    let abandoned = p
        .commit(&[base], &[("e/gone", Some("line gone\n"))], "abandoned")
        .await
        .unwrap();
    ids.push(abandoned);
    p.land(tip).await;
    ids.push(p.eager.meta().get_ref("main").await.unwrap().unwrap());
    ids
}

#[tokio::test]
async fn verify_accepts_derivable_trees_and_reports_a_wrong_root() {
    use crate::integrity::{verify, Quiet, VerifyOptions};
    let p = pair();
    let ids = mixed_history(&p).await;
    let opts = VerifyOptions {
        full: true,
        rehash: true,
        ..VerifyOptions::default()
    };
    let eager = verify(&p.eager, &opts, &Quiet).await.unwrap();
    let lazy = verify(&p.lazy, &opts, &Quiet).await.unwrap();
    assert!(eager.ok(), "{:#?}", eager.problems);
    assert!(lazy.ok(), "{:#?}", lazy.problems);
    assert_eq!(eager.stats.lazy_tree_nodes, 0);
    assert!(lazy.stats.lazy_tree_nodes > 0);
    assert_eq!(eager.stats.tree_nodes, lazy.stats.tree_nodes);
    assert_eq!(eager.stats.blobs_checked, lazy.stats.blobs_checked);
    // A lazy changeset whose root_tree row is wrong does not derive.
    let abandoned = ids[ids.len() - 2];
    let mut bad = p.lazy.root_tree(abandoned).await.unwrap();
    bad.0[31] ^= 1;
    p.lazy
        .meta()
        .put_derived(
            "root_tree",
            &abandoned.0,
            Bytes::copy_from_slice(bad.as_bytes()),
        )
        .await
        .unwrap();
    let r = verify(&cold(&p.lazy), &opts, &Quiet).await.unwrap();
    assert!(!r.ok());
    assert!(
        r.problems.iter().any(|pr| pr.code == "missing_tree"),
        "{:#?}",
        r.problems
    );
    let err = cold(&p.lazy).list_files(abandoned, "").await.unwrap_err();
    assert!(err.to_string().contains("corrupt tree"), "{err:?}");
}

#[tokio::test]
async fn gc_sweeps_and_reports_keep_and_count_what_eager_mode_does() {
    use crate::changeset_sweep::{self, SweepOptions};
    use crate::gc::{self, GcOptions, Mark};
    use crate::gc_unreachable::{self, UnreachableOptions};
    let p = pair();
    let ids = mixed_history(&p).await;
    let later = leep_core::store::unix_now() + 10 * 86_400;
    let sweep = SweepOptions {
        grace: Duration::from_secs(86_400),
        fence: Duration::from_secs(900),
        batch: 3,
        rate: 0,
        max_delete: u64::MAX,
        index_fence: Duration::from_secs(60),
        tombstone_retention: Duration::from_secs(86_400),
        ..SweepOptions::default()
    };
    let unreachable = UnreachableOptions {
        now: later,
        grace: Duration::from_secs(86_400),
        ref_log_retention: Duration::from_secs(86_400),
        exact_trees: true,
    };
    let eager_report = gc_unreachable::report(&p.eager, &unreachable)
        .await
        .unwrap();
    let lazy_report = gc_unreachable::report(&p.lazy, &unreachable).await.unwrap();
    assert_eq!(lazy_report.missing_nodes, 0);
    for (e, l) in [
        (&eager_report.log_kept, &lazy_report.log_kept),
        (&eager_report.log_pruned, &lazy_report.log_pruned),
    ] {
        assert_eq!(e.reclaimable.changesets, l.reclaimable.changesets);
        assert_eq!(e.reclaimable.contents, l.reclaimable.contents);
        assert!(l.reclaimable.tree_nodes <= e.reclaimable.tree_nodes);
    }
    let blob_gc = GcOptions {
        grace: Duration::ZERO,
        fence: Duration::from_secs(600),
        unsafe_no_fence: false,
        dry_run: false,
        backup_fence: None,
    };
    for r in [&p.eager, &p.lazy] {
        for mode in [Mark::Full, Mark::Incremental] {
            gc::run_with(r, &blob_gc, mode, &TestClock::at(later))
                .await
                .unwrap();
        }
    }
    for id in &ids {
        assert_eq!(reads(&p.eager, *id).await, reads(&p.lazy, *id).await);
    }
    for r in [&p.eager, &p.lazy] {
        changeset_sweep::condemn(r, &sweep, &TestClock::at(later))
            .await
            .unwrap();
        changeset_sweep::collect(r, &sweep, &TestClock::at(later + 901))
            .await
            .unwrap();
        gc::run_with(r, &blob_gc, Mark::Incremental, &TestClock::at(later + 1000))
            .await
            .unwrap();
    }
    let mut left = 0;
    for id in &ids {
        let (e, l) = (
            p.eager.meta().get_changeset(id).await.unwrap(),
            p.lazy.meta().get_changeset(id).await.unwrap(),
        );
        assert_eq!(e.is_some(), l.is_some(), "{id}");
        if e.is_some() {
            left += 1;
            assert_eq!(reads(&p.eager, *id).await, reads(&p.lazy, *id).await);
        }
    }
    assert!(
        left < ids.len(),
        "the sweep deleted the abandoned changeset"
    );
    let opts = crate::integrity::VerifyOptions {
        full: true,
        ..Default::default()
    };
    let v = crate::integrity::verify(&p.lazy, &opts, &crate::integrity::Quiet)
        .await
        .unwrap();
    assert!(v.ok(), "{:#?}", v.problems);
}

/// A slow-path land of a lazy create, on a handle whose caches never saw
/// the create (another server, or nodes evicted): its tree is derived once,
/// not once per node the merge reads.
#[tokio::test]
async fn a_slow_path_land_derives_the_lazy_tree_once() {
    let blobs = Arc::new(MemoryBlobStore::new());
    let meta = Arc::new(MemoryMetaStore::new());
    let r = Repo::new(blobs.clone(), meta.clone()).with_lazy_create_trees(true);
    let mut files: Vec<(String, String)> = Vec::new();
    for d in 0..20 {
        for f in 0..10 {
            files.push((format!("src/d{d}/sub/f{f}.rs"), format!("line {d} {f}\n")));
        }
    }
    let refs: Vec<(&str, Option<&str>)> = files
        .iter()
        .map(|(p, c)| (p.as_str(), Some(c.as_str())))
        .collect();
    let base = r
        .create_changeset(cs(&[], changes(&r, &refs).await, "base"))
        .await
        .unwrap();
    r.land(base, "main").await.unwrap();
    // Lazy creates on the base, each touching three deep directories.
    let mut lands = Vec::new();
    for i in 0..6 {
        let edits: Vec<(String, String)> = (0..3)
            .map(|k| {
                (
                    format!("src/d{}/sub/f{i}.rs", (i * 3 + k) % 20),
                    format!("line edit {i} {k}\n"),
                )
            })
            .collect();
        let refs: Vec<(&str, Option<&str>)> = edits
            .iter()
            .map(|(p, c)| (p.as_str(), Some(c.as_str())))
            .collect();
        lands.push(
            r.create_changeset(cs(&[base], changes(&r, &refs).await, &format!("e{i}")))
                .await
                .unwrap(),
        );
    }
    // Every land after the first replays the slow way onto a moved head.
    // No cache at all: a busy server's creates churn its derived-node
    // cache faster than a land's merge reads one tree.
    let lander = Repo::new(blobs, meta)
        .with_land_fast_path(false)
        .with_cache_budget(0);
    for (i, id) in lands.iter().enumerate() {
        let before = lander.lazy_tree_derivations();
        let resp = lander.land(*id, "main").await.unwrap();
        let derived = lander.lazy_tree_derivations() - before;
        assert!(
            matches!(resp, leep_core::api::LandResponse::Landed { .. }),
            "{resp:?}"
        );
        assert!(derived <= 1, "land {i} derived {derived} trees");
    }
}

/// Counts the reads that found nothing: on the filesystem store each one
/// rescans the packs.
struct MissCounting {
    inner: Arc<MemoryBlobStore>,
    misses: std::sync::atomic::AtomicUsize,
    exact_misses: std::sync::atomic::AtomicUsize,
}

#[async_trait::async_trait]
impl BlobStore for MissCounting {
    async fn put_with_hash(&self, hash: Hash, data: Bytes) -> leep_core::Result<()> {
        self.inner.put_with_hash(hash, data).await
    }
    async fn get(&self, hash: &Hash) -> leep_core::Result<Option<Bytes>> {
        let got = self.inner.get(hash).await?;
        if got.is_none() {
            self.misses
                .fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        }
        Ok(got)
    }
    /// The exact retry of a miss `get` counted already (ADR 0070); counted
    /// apart, since on a real store each one that misses forces a scan.
    async fn get_exact(&self, hash: &Hash) -> leep_core::Result<Option<Bytes>> {
        let got = self.inner.get_exact(hash).await?;
        if got.is_none() {
            self.exact_misses
                .fetch_add(1, std::sync::atomic::Ordering::Relaxed);
            if std::env::var_os("LEEP_TRACE_EXACT").is_some() {
                eprintln!(
                    "exact miss {hash}\n{}",
                    std::backtrace::Backtrace::force_capture()
                );
            }
        }
        Ok(got)
    }
    async fn contains(&self, hash: &Hash) -> leep_core::Result<bool> {
        self.inner.contains(hash).await
    }
    async fn list_page(
        &self,
        after: Option<Hash>,
        limit: usize,
    ) -> leep_core::Result<Vec<leep_core::BlobMeta>> {
        self.inner.list_page(after, limit).await
    }
    async fn delete(&self, hash: &Hash) -> leep_core::Result<()> {
        self.inner.delete(hash).await
    }
}

/// A slow-path land of a lazy create asks the store for none of its
/// unstored nodes when this process made the create (and for its root alone
/// when another did), and stores no more nodes than the directories its
/// copy rewrites: what it costs follows the paths it changes, not the size
/// of the tree.
#[tokio::test]
async fn a_slow_path_land_stays_off_the_store_and_stores_only_its_paths() {
    use std::sync::atomic::Ordering::Relaxed;
    let mem = Arc::new(MemoryBlobStore::new());
    let blobs = Arc::new(MissCounting {
        inner: mem.clone(),
        misses: Default::default(),
        exact_misses: Default::default(),
    });
    let meta = Arc::new(MemoryMetaStore::new());
    let r = Repo::new(blobs.clone(), meta.clone())
        .with_lazy_create_trees(true)
        .with_land_fast_path(false);
    let mut files: Vec<(String, String)> = Vec::new();
    for a in 0..30 {
        for b in 0..10 {
            files.push((format!("src/m{a}/s{b}/f.rs"), format!("line {a} {b}\n")));
        }
    }
    let refs: Vec<(&str, Option<&str>)> = files
        .iter()
        .map(|(p, c)| (p.as_str(), Some(c.as_str())))
        .collect();
    let base = r
        .create_changeset(cs(&[], changes(&r, &refs).await, "base"))
        .await
        .unwrap();
    r.land(base, "main").await.unwrap();
    let mut made = Vec::new();
    for i in 0..4 {
        let path = format!("src/m{i}/s{i}/new.rs");
        let body = format!("line {i}\n");
        made.push(
            r.create_changeset(cs(&[base], changes(&r, &[(&path, Some(&body))]).await, "e"))
                .await
                .unwrap(),
        );
    }
    let other = Repo::new(blobs.clone(), meta.clone()).with_land_fast_path(false);
    for (i, id) in made.iter().enumerate() {
        let lander = if i % 2 == 0 { &r } else { &other };
        let (misses, stored) = (
            blobs.misses.load(Relaxed),
            mem.list_page(None, usize::MAX).await.unwrap().len(),
        );
        let resp = lander.land(*id, "main").await.unwrap();
        assert!(
            matches!(resp, leep_core::api::LandResponse::Landed { rebased, .. } if rebased == (i > 0)),
            "{resp:?}"
        );
        let missed = blobs.misses.load(Relaxed) - misses;
        let added = mem.list_page(None, usize::MAX).await.unwrap().len() - stored;
        let allowed_misses = if i % 2 == 0 { 0 } else { 1 };
        assert!(missed <= allowed_misses, "land {i}: {missed} store misses");
        // The root, src, src/m<i> and src/m<i>/s<i>: the copy's, or the
        // fast-forwarded tree's.
        assert!(added <= 4, "land {i} stored {added} objects");
    }
}

/// Lazy creates, stacked or not, and the slow-path lands of them made in
/// this process ask the store exactly for nothing: every node they miss is
/// of a tree known unstored, and on a real store each exact miss forces a
/// scan (ADR 0070).
#[tokio::test]
async fn a_slow_path_land_of_a_lazy_create_forces_no_scan() {
    for fast in [false, true] {
        slow_path_lands_force_no_scan(fast).await;
    }
}

async fn slow_path_lands_force_no_scan(fast: bool) {
    use std::sync::atomic::Ordering::Relaxed;
    let mem = Arc::new(MemoryBlobStore::new());
    let blobs = Arc::new(MissCounting {
        inner: mem.clone(),
        misses: Default::default(),
        exact_misses: Default::default(),
    });
    let meta = Arc::new(MemoryMetaStore::new());
    let r = Repo::new(blobs.clone(), meta.clone())
        .with_lazy_create_trees(true)
        .with_land_fast_path(fast);
    let mut files: Vec<(String, String)> = Vec::new();
    for a in 0..20 {
        for b in 0..5 {
            files.push((format!("src/m{a}/s{b}/f.rs"), format!("line {a} {b}\n")));
        }
    }
    files.push(("shared/lib.rs".into(), "shared\n".into()));
    let refs: Vec<(&str, Option<&str>)> = files
        .iter()
        .map(|(p, c)| (p.as_str(), Some(c.as_str())))
        .collect();
    let base = r
        .create_changeset(cs(&[], changes(&r, &refs).await, "base"))
        .await
        .unwrap();
    r.land(base, "main").await.unwrap();
    // Creates on the same base, landed one after another: every land after
    // the first is rebased, some over a change to the same file. Half are
    // made on an unlanded lazy create, as an agent stacks its changes.
    let before = blobs.exact_misses.load(Relaxed);
    let mut made = Vec::new();
    for i in 0..6 {
        let path = format!("src/m{i}/s{i}/new.rs");
        let body = format!("line {i}\n");
        let mut ch = vec![(path.as_str(), Some(body.as_str()))];
        let shared = format!("shared {i}\n");
        if i % 2 == 0 {
            ch.push(("shared/lib.rs", Some(shared.as_str())));
        }
        let parent = if i % 2 == 1 { made[i - 1] } else { base };
        made.push(
            r.create_changeset(cs(&[parent], changes(&r, &ch).await, "e"))
                .await
                .unwrap(),
        );
    }
    let forced = blobs.exact_misses.load(Relaxed) - before;
    assert_eq!(
        forced, 0,
        "creates (fast path {fast}): {forced} exact misses"
    );
    for id in &made {
        let before = blobs.exact_misses.load(Relaxed);
        let _ = r.land(*id, "main").await.unwrap();
        let forced = blobs.exact_misses.load(Relaxed) - before;
        assert_eq!(
            forced, 0,
            "land of {id} (fast path {fast}): {forced} exact misses"
        );
    }
}

/// A directory an unstored changeset inherits from an unstored parent is
/// still found when the caches hold the changeset's root but no longer know
/// who built the directory: a busy server once answered a search of such a
/// changeset "not found: tree ...".
#[tokio::test]
async fn an_inherited_unstored_directory_outlives_its_origin() {
    for views in [false, true] {
        let blobs = Arc::new(MemoryBlobStore::new());
        let meta = Arc::new(MemoryMetaStore::new());
        let r = Repo::new(blobs, meta)
            .with_lazy_create_trees(true)
            .with_cache_budget(64 << 20);
        let commit = |parents: Vec<ChangesetId>, files: Vec<(String, String)>| {
            let r = r.clone();
            async move {
                let refs: Vec<(&str, Option<&str>)> = files
                    .iter()
                    .map(|(p, c)| (p.as_str(), Some(c.as_str())))
                    .collect();
                let c = cs(&parents, changes(&r, &refs).await, "c");
                r.create_changeset(c).await.unwrap()
            }
        };
        let one = |p: &str, t: &str| vec![(p.to_string(), t.to_string())];
        let mut files = one("d/sub/a", "line a\n");
        files.extend(one("e/b", "line b\n"));
        let base = commit(vec![], files).await;
        r.land(base, "main").await.unwrap();
        // `parent` builds d, `child` inherits it.
        let parent = commit(vec![base], one("d/sub/x", "line x\n")).await;
        r.list_dir(parent, "").await.unwrap();
        let child = commit(vec![parent], one("e/y", "line y\n")).await;
        let root = r.root_tree(child).await.unwrap();
        // Other unstored trees are read meanwhile, and the child's root is
        // too, so it alone stays cached.
        for n in 0..24 {
            let files = (0..700)
                .map(|i| (format!("n{n}/m{i}/f"), format!("{n} {i}\n")))
                .collect();
            let other = commit(vec![base], files).await;
            r.list_dir(other, "").await.unwrap();
            if views {
                r.read_tree_view(root).await.unwrap();
            } else {
                r.list_dir(child, "").await.unwrap();
            }
        }
        if views {
            // Views answer path history; read down as it does.
            let mut view = r.read_tree_view(root).await.unwrap();
            for name in ["d", "sub"] {
                let Some(leep_core::TreeEntry::Dir { tree }) = view.get(name).unwrap() else {
                    panic!("{name} is a directory");
                };
                view = r.read_tree_view(tree).await.unwrap();
            }
            assert!(view.get("x").unwrap().is_some());
            continue;
        }
        let hits = r
            .search(child, &crate::SearchQuery::new("line"))
            .await
            .unwrap();
        assert_eq!(hits.matches.len(), 4);
        let listed = r.list_files(child, "").await.unwrap();
        assert_eq!(listed, cold(&r).list_files(child, "").await.unwrap());
    }
}

/// Runs a hook before each batched read of stored nodes, which a walk makes
/// between reading a directory and reading the ones in it when some of them
/// are stored.
pub(crate) struct Between {
    pub(crate) inner: Arc<MemoryBlobStore>,
    pub(crate) hook: std::sync::OnceLock<Box<dyn Fn() + Send + Sync>>,
    /// Runs before each single read, when set.
    pub(crate) single: std::sync::OnceLock<Box<dyn Fn() + Send + Sync>>,
}

#[async_trait::async_trait]
impl BlobStore for Between {
    async fn put_with_hash(&self, hash: Hash, data: Bytes) -> leep_core::Result<()> {
        self.inner.put_with_hash(hash, data).await
    }
    async fn get(&self, hash: &Hash) -> leep_core::Result<Option<Bytes>> {
        if let Some(hook) = self.single.get() {
            hook();
        }
        self.inner.get(hash).await
    }
    async fn get_many(&self, hashes: &[Hash]) -> leep_core::Result<Vec<Option<Bytes>>> {
        if let Some(hook) = self.hook.get() {
            hook();
        }
        self.inner.get_many(hashes).await
    }
    async fn contains(&self, hash: &Hash) -> leep_core::Result<bool> {
        self.inner.contains(hash).await
    }
    async fn list_page(
        &self,
        after: Option<Hash>,
        limit: usize,
    ) -> leep_core::Result<Vec<leep_core::BlobMeta>> {
        self.inner.list_page(after, limit).await
    }
    async fn delete(&self, hash: &Hash) -> leep_core::Result<()> {
        self.inner.delete(hash).await
    }
}

/// A walk of an unstored tree ends although the caches drop every directory
/// as soon as the walk has read it, with all that is known of who built it.
/// A search on a server with small caches answered "not found: tree ...".
#[tokio::test]
async fn a_walk_of_an_unstored_tree_outlives_the_caches() {
    let blobs = Arc::new(Between {
        inner: Arc::new(MemoryBlobStore::new()),
        hook: Default::default(),
        single: Default::default(),
    });
    let r = Repo::new(blobs.clone(), Arc::new(MemoryMetaStore::new())).with_lazy_create_trees(true);
    let base = cs(
        &[],
        changes(
            &r,
            &[
                ("a/b/c/f", Some("line f\n")),
                ("a/k/m/n", Some("line n\n")),
                ("e", Some("line e\n")),
                ("s/t/u/v", Some("line v\n")),
            ],
        )
        .await,
        "base",
    );
    let base = r.create_changeset(base).await.unwrap();
    r.land(base, "main").await.unwrap();
    let deep = [("a/b/c/g", Some("line g\n")), ("a/x/y/z", Some("line z\n"))];
    let child = cs(&[base], changes(&r, &deep).await, "child");
    let child = r.create_changeset(child).await.unwrap();
    // A move between deep directories, for a diff that pairs renames.
    let moved = [("a/x/y/z", None), ("s/t/u/w", Some("line z\n"))];
    let moved = cs(&[child], changes(&r, &moved).await, "moved");
    let moved = r.create_changeset(moved).await.unwrap();
    let renames = leep_core::rename::RenameOptions::default();
    let want = cold(&r).list_files(child, "").await.unwrap();
    let want_diff = cold(&r).diff(None, child, "").await.unwrap();
    // Two separate walks, one per page; the hook empties the caches inside
    // each, and the second starts from its cursor with nothing cached.
    let pages = |r: Repo| async move {
        let first = r.list_files_page(child, "", Some(2), None).await.unwrap();
        let cursor = first.next.clone().expect("a second page");
        let second = r.list_files_page(child, "", Some(2), Some(&cursor)).await;
        (first, second.unwrap())
    };
    let want_pages = pages(cold(&r)).await;
    let renamed = |r: Repo| async move {
        r.diff_page(Some(child), moved, "", Some(&renames), None, None)
            .await
            .unwrap()
    };
    let want_renamed = renamed(cold(&r)).await;
    assert_eq!(want_renamed.renames.len(), 1, "{want_renamed:?}");

    let forget = r.clone();
    let _ = blobs.hook.set(Box::new(move || forget.forget_lazy_trees()));
    r.forget_lazy_trees();
    assert_eq!(r.list_files(child, "").await.unwrap(), want);
    r.forget_lazy_trees();
    assert_eq!(r.diff(None, child, "").await.unwrap(), want_diff);
    for (text, hits) in [("line", 6), ("line z", 1)] {
        r.forget_lazy_trees();
        let found = r.search(child, &crate::SearchQuery::new(text)).await;
        assert_eq!(found.unwrap().matches.len(), hits, "{text}");
    }
    r.forget_lazy_trees();
    assert_eq!(pages(r.clone()).await, want_pages);
    r.forget_lazy_trees();
    assert_eq!(renamed(r.clone()).await, want_renamed);
}

/// A slow-path land merges against an unstored tree, and a git commit id
/// walks one whole, while the caches drop every directory as soon as it is
/// read: neither loses a node.
#[tokio::test]
async fn a_land_and_a_git_commit_walk_an_unstored_tree_past_the_caches() {
    let blobs = Arc::new(Between {
        inner: Arc::new(MemoryBlobStore::new()),
        hook: Default::default(),
        single: Default::default(),
    });
    let r = Repo::new(blobs.clone(), Arc::new(MemoryMetaStore::new()))
        .with_lazy_create_trees(true)
        .with_land_fast_path(false);
    let files = [
        ("a/b/c/f", Some("line f\n")),
        ("a/k/m/n", Some("line n\n")),
        ("s/t/u/v", Some("line v\n")),
    ];
    let base = cs(&[], changes(&r, &files).await, "base");
    let base = r.create_changeset(base).await.unwrap();
    r.land(base, "main").await.unwrap();
    let ours = cs(
        &[base],
        changes(&r, &[("a/b/c/g", Some("g\n"))]).await,
        "ours",
    );
    let ours = r.create_changeset(ours).await.unwrap();
    r.land(ours, "main").await.unwrap();
    let deep = [("s/t/u/w", Some("w\n")), ("a/k/m/o", Some("o\n"))];
    let theirs = cs(&[base], changes(&r, &deep).await, "theirs");
    let theirs = r.create_changeset(theirs).await.unwrap();

    let forget = r.clone();
    let _ = blobs.hook.set(Box::new(move || forget.forget_lazy_trees()));
    r.forget_lazy_trees();
    r.land(theirs, "main").await.unwrap();
    let head = r.meta().get_ref("main").await.unwrap().unwrap();
    assert_ne!(head, theirs, "the land should have rebased");
    let paths: Vec<String> = r
        .list_files(head, "")
        .await
        .unwrap()
        .into_iter()
        .map(|f| f.path.to_string())
        .collect();
    assert_eq!(
        paths,
        ["a/b/c/f", "a/b/c/g", "a/k/m/n", "a/k/m/o", "s/t/u/v", "s/t/u/w"]
    );
    r.forget_lazy_trees();
    r.git_commit_id(theirs).await.unwrap();
}

/// A changeset the walk names that cannot hold the node (here, one never
/// stored) leaves the reader with the NotFound for the node it had before
/// the walk could look there, not an error about that changeset.
#[tokio::test]
async fn a_walk_under_a_changeset_that_cannot_hold_a_node_still_misses_it() {
    let r = Repo::new(
        Arc::new(MemoryBlobStore::new()),
        Arc::new(MemoryMetaStore::new()),
    )
    .with_lazy_create_trees(true);
    let base = cs(&[], changes(&r, &[("a/b/f", Some("f\n"))]).await, "base");
    let base = r.create_changeset(base).await.unwrap();
    r.land(base, "main").await.unwrap();
    let child = cs(
        &[base],
        changes(&r, &[("a/b/g", Some("g\n"))]).await,
        "child",
    );
    let child = r.create_changeset(child).await.unwrap();
    let a = cold(&r).list_dir(child, "a").await.unwrap();
    let Some(leep_core::TreeEntry::Dir { tree }) = a.entries.get("b") else {
        panic!("b is a directory: {a:?}");
    };
    let never = cs(&[base], changes(&r, &[("h", Some("h\n"))]).await, "never").id();
    r.forget_lazy_trees();
    let err = Repo::reading_under(&[never], r.read_tree_shared(*tree))
        .await
        .unwrap_err();
    match err {
        leep_core::Error::NotFound(m) => assert!(m.contains(&tree.to_string()), "{m}"),
        e => panic!("{e:?}"),
    }
    // Under the changeset that holds it, the same read finds it.
    r.forget_lazy_trees();
    Repo::reading_under(&[never, child], r.read_tree_shared(*tree))
        .await
        .unwrap();
}

/// Looking for who built a missing node must not hide damage: a stored
/// directory that is gone is missing from the unstored trees above it too.
#[tokio::test]
async fn a_lost_stored_directory_stays_missing_under_an_unstored_tree() {
    use crate::integrity::{verify, Quiet, VerifyOptions};
    let p = pair();
    let base = p
        .commit(
            &[],
            &[("d/a", Some("line a\n")), ("e/b", Some("line b\n"))],
            "base",
        )
        .await
        .unwrap();
    p.land(base).await;
    let child = p
        .commit(&[base], &[("e/y", Some("line y\n"))], "child")
        .await
        .unwrap();
    let node = p.lazy.list_dir(child, "").await.unwrap();
    let Some(leep_core::TreeEntry::Dir { tree }) = node.entries.get("d") else {
        panic!("d is a directory: {node:?}");
    };
    p.lazy_blobs.delete(tree).await.unwrap();
    let r = cold(&p.lazy);
    for _ in 0..2 {
        let err = r.list_files(child, "").await.unwrap_err();
        assert!(matches!(err, leep_core::Error::NotFound(_)), "{err:?}");
    }
    let opts = VerifyOptions {
        full: true,
        ..VerifyOptions::default()
    };
    let report = verify(&r, &opts, &Quiet).await.unwrap();
    assert!(
        (report.problems.iter()).any(|p| p.code == "missing_tree"),
        "{:#?}",
        report.problems
    );
}

/// A repository on [`Between`] blobs that creates trees unstored, with a
/// landed base and the hook not yet set.
pub(crate) async fn between_repo() -> (Arc<Between>, Repo, ChangesetId) {
    let blobs = Arc::new(Between {
        inner: Arc::new(MemoryBlobStore::new()),
        hook: Default::default(),
        single: Default::default(),
    });
    let r = Repo::new(blobs.clone(), Arc::new(MemoryMetaStore::new())).with_lazy_create_trees(true);
    let files = [
        ("a/b/c/f", Some("line f\n")),
        ("a/k/m/n", Some("line n\n")),
        ("s/t/u/v", Some("line v\n")),
    ];
    let base = cs(&[], changes(&r, &files).await, "base");
    let base = r.create_changeset(base).await.unwrap();
    r.land(base, "main").await.unwrap();
    (blobs, r, base)
}

async fn paths(r: &Repo, id: ChangesetId) -> Vec<String> {
    r.list_files(id, "")
        .await
        .unwrap()
        .into_iter()
        .map(|f| f.path.to_string())
        .collect()
}

/// `/v1/merge` and `/v1/rebase` outside a land, where no land batch keeps
/// the nodes it derived: both walk two unstored trees while the caches
/// drop every directory as soon as it is read.
#[tokio::test]
async fn a_merge_and_a_rebase_walk_unstored_trees_past_the_caches() {
    let (blobs, r, base) = between_repo().await;
    let ours = cs(
        &[base],
        changes(&r, &[("a/b/c/g", Some("g\n"))]).await,
        "ours",
    );
    let ours = r.create_changeset(ours).await.unwrap();
    let deep = [("s/t/u/w", Some("w\n")), ("a/k/m/o", Some("o\n"))];
    let theirs = cs(&[base], changes(&r, &deep).await, "theirs");
    let theirs = r.create_changeset(theirs).await.unwrap();
    let want = [
        "a/b/c/f", "a/b/c/g", "a/k/m/n", "a/k/m/o", "s/t/u/v", "s/t/u/w",
    ];

    let forget = r.clone();
    let _ = blobs.hook.set(Box::new(move || forget.forget_lazy_trees()));
    r.forget_lazy_trees();
    let req = MergeRequest {
        parents: [ours, theirs],
        message: "merge".into(),
        authorship: Authorship {
            author: "t".into(),
            timestamp: Some(1),
        },
        extra: BTreeMap::new(),
    };
    let merged = match r.merge_by(req, None).await.unwrap() {
        leep_core::api::MergeResponse::Merged { id } => id,
        other => panic!("{other:?}"),
    };
    r.forget_lazy_trees();
    assert_eq!(paths(&r, merged).await, want);
    r.forget_lazy_trees();
    let rebased = match r.rebase(theirs, ours).await.unwrap() {
        leep_core::api::RebaseResponse::Rebased { id } => id,
        other => panic!("{other:?}"),
    };
    r.forget_lazy_trees();
    assert_eq!(paths(&r, rebased).await, want);
}

/// Verify walks unstored trees while its caches are emptied before each
/// node it derives, and reports no damage: a lost node would be a false
/// `missing_tree`.
#[tokio::test]
async fn verify_of_unstored_trees_past_the_caches_reports_no_damage() {
    use crate::integrity::{verify, Quiet, VerifyOptions};
    let (_blobs, r, base) = between_repo().await;
    let mut parent = base;
    for (i, path) in ["a/b/c/g", "a/k/m/o", "s/t/u/w"].iter().enumerate() {
        let body = format!("{i}\n");
        let c = cs(&[parent], changes(&r, &[(path, Some(&body))]).await, "next");
        parent = r.create_changeset(c).await.unwrap();
    }
    r.meta().cas_ref("side", None, Some(parent)).await.unwrap();
    let opts = VerifyOptions {
        full: true,
        ..VerifyOptions::default()
    };
    crate::integrity::verify::FORGET_BEFORE_LAZY.with(|f| f.set(true));
    let report = verify(&r, &opts, &Quiet).await;
    crate::integrity::verify::FORGET_BEFORE_LAZY.with(|f| f.set(false));
    let report = report.unwrap();
    assert!(report.ok(), "{:#?}", report.problems);
    assert!(report.stats.lazy_tree_nodes > 0);
}

/// The content retention pass walks every head's tree as one frontier. A
/// node it loses is looked for only in the tree of the head that reached
/// it, so with many unstored heads a miss derives one tree, not each head
/// in turn.
#[tokio::test]
async fn the_retention_pass_looks_for_a_lost_node_under_its_own_head() {
    const HEADS: usize = 300;
    let (blobs, r, base) = between_repo().await;
    for i in 0..HEADS {
        let path = format!("d{}/e{}/f{i}", i % 7, i % 3);
        let body = format!("{i}\n");
        let c = cs(&[base], changes(&r, &[(&path, Some(&body))]).await, "head");
        let id = r.create_changeset(c).await.unwrap();
        r.meta()
            .cas_ref(&format!("h/{i}"), None, Some(id))
            .await
            .unwrap();
    }
    let want = cold(&r)
        .content_live(None, Duration::ZERO, 0)
        .await
        .unwrap()
        .live_count();
    let forget = r.clone();
    let _ = blobs.hook.set(Box::new(move || forget.forget_lazy_trees()));
    r.forget_lazy_trees();
    let before = r.lazy_tree_derivations();
    let got = r.content_live(None, Duration::ZERO, 0).await.unwrap();
    let derived = r.lazy_tree_derivations() - before;
    assert_eq!(got.live_count(), want);
    // It did lose nodes and derive them, each under its own head (all
    // heads at once made 135,451 derivations here).
    assert!(derived >= HEADS as u64, "{derived} derivations");
    assert!(derived <= 4 * HEADS as u64, "{derived} derivations");
}

/// A client commit, its tree not stored, on `base`, and another on `base`
/// to put on top of it.
pub(crate) async fn unstored_parent_and_other(
    r: &Repo,
    base: ChangesetId,
) -> (ChangesetId, ChangesetId) {
    let parent = cs(
        &[base],
        changes(r, &[("a/b/c/g", Some("line g\n"))]).await,
        "parent",
    );
    let parent = r.create_changeset(parent).await.unwrap();
    let other = cs(
        &[base],
        changes(r, &[("a/b/c/h", Some("line h\n"))]).await,
        "other",
    );
    let other = r.create_changeset(other).await.unwrap();
    (parent, other)
}

/// Search `id` and derive its index with the caches emptied before each
/// tree read. Its tree is stored and its first parent's is not: the
/// filters are derived after the parent's tree, whose nodes only the
/// parent can derive once the caches have dropped them.
async fn search_past_the_caches(blobs: &Between, r: &Repo, id: ChangesetId, parent: ChangesetId) {
    let root = r.root_tree(id).await.unwrap();
    assert!(r.read_tree_stored_opt(root).await.unwrap().is_some());
    let proot = r.root_tree(parent).await.unwrap();
    assert!(r.read_tree_stored_opt(proot).await.unwrap().is_none());
    assert_eq!(r.parents(id).await.unwrap().first(), Some(&parent));
    let forget = r.clone();
    let _ = blobs.hook.set(Box::new(move || forget.forget_lazy_trees()));
    r.forget_lazy_trees();
    let found = r
        .search(id, &crate::SearchQuery::new("line"))
        .await
        .unwrap();
    assert_eq!(found.matches.len(), 5);
    r.forget_lazy_trees();
    r.derive_search(id).await.unwrap();
}

/// A search of a rebased copy (a land's, whose tree the server stores)
/// on a client commit created without its tree. A soak's search answered
/// "not found: tree" for the parent's root.
#[tokio::test]
async fn a_search_of_a_rebased_copy_reads_its_parents_unstored_tree() {
    let (blobs, r, base) = between_repo().await;
    let (parent, other) = unstored_parent_and_other(&r, base).await;
    let copy = match r.rebase(other, parent).await.unwrap() {
        leep_core::api::RebaseResponse::Rebased { id } => id,
        x => panic!("{x:?}"),
    };
    search_past_the_caches(&blobs, &r, copy, parent).await;
}

/// The same for a merge, whose first parent is a client commit.
#[tokio::test]
async fn a_search_of_a_merge_reads_its_first_parents_unstored_tree() {
    let (blobs, r, base) = between_repo().await;
    let (parent, other) = unstored_parent_and_other(&r, base).await;
    let req = MergeRequest {
        parents: [parent, other],
        message: "merge".into(),
        authorship: Authorship {
            author: "t".into(),
            timestamp: Some(1),
        },
        extra: BTreeMap::new(),
    };
    let merged = match r.merge_by(req, None).await.unwrap() {
        leep_core::api::MergeResponse::Merged { id } => id,
        x => panic!("{x:?}"),
    };
    search_past_the_caches(&blobs, &r, merged, parent).await;
}

/// The same for lands batched onto a ref whose head is a client commit:
/// the first copy's parent is that commit.
#[tokio::test]
async fn a_search_of_a_land_batch_reads_the_old_heads_unstored_tree() {
    let (blobs, r, base) = between_repo().await;
    let (parent, other) = unstored_parent_and_other(&r, base).await;
    r.meta().cas_ref("work", None, Some(parent)).await.unwrap();
    let more = cs(
        &[base],
        changes(&r, &[("s/t/u/w", Some("w\n"))]).await,
        "more",
    );
    let more = r.create_changeset(more).await.unwrap();
    let (a, b) = tokio::join!(r.land(other, "work"), r.land(more, "work"));
    a.unwrap();
    b.unwrap();
    let mut first = r.meta().get_ref("work").await.unwrap().unwrap();
    loop {
        let up = r.parents(first).await.unwrap()[0];
        if up == parent {
            break;
        }
        first = up;
    }
    assert_ne!(first, other, "the land should have rebased");
    search_past_the_caches(&blobs, &r, first, parent).await;
}

/// The warmer's derivation of a rebased copy's index, without a search
/// first, once the parent is indexed: its rows are patched after the
/// parent's.
#[tokio::test]
async fn deriving_a_rebased_copys_index_reads_its_parents_unstored_tree() {
    let (blobs, r, base) = between_repo().await;
    let (parent, other) = unstored_parent_and_other(&r, base).await;
    let copy = match r.rebase(other, parent).await.unwrap() {
        leep_core::api::RebaseResponse::Rebased { id } => id,
        x => panic!("{x:?}"),
    };
    r.derive_search(parent).await.unwrap();
    let forget = r.clone();
    let _ = blobs.hook.set(Box::new(move || forget.forget_lazy_trees()));
    r.forget_lazy_trees();
    let report = r.derive_search(copy).await.unwrap();
    assert!(report.tree_rows > 0);
}

/// A rebased copy of an unstored client commit, `parent`.
pub(crate) async fn copy_on_unstored_parent(
    r: &Repo,
    base: ChangesetId,
) -> (ChangesetId, ChangesetId) {
    let (parent, other) = unstored_parent_and_other(r, base).await;
    let copy = match r.rebase(other, parent).await.unwrap() {
        leep_core::api::RebaseResponse::Rebased { id } => id,
        x => panic!("{x:?}"),
    };
    (parent, copy)
}

/// Empty `r`'s lazy caches now and before every tree read from now on.
fn forget_always(blobs: &Between, r: &Repo) {
    let forget = r.clone();
    let _ = blobs.hook.set(Box::new(move || forget.forget_lazy_trees()));
    r.lazy
        .forget_always
        .store(true, std::sync::atomic::Ordering::Relaxed);
    r.forget_lazy_trees();
}

/// A fresh process that knows the parent's root but not yet the copy's
/// parents: the search reads the parent to scope the walk, and derives the
/// missing filters after the parent's tree under it.
#[tokio::test]
async fn a_search_in_a_fresh_process_scopes_the_parent_it_derives_after() {
    let (blobs, r, base) = between_repo().await;
    let (parent, copy) = copy_on_unstored_parent(&r, base).await;
    let fresh = Repo::new(blobs.clone(), r.meta().clone()).with_lazy_create_trees(true);
    fresh.root_tree(parent).await.unwrap();
    forget_always(&blobs, &fresh);
    let found = fresh
        .search(copy, &crate::SearchQuery::new("line"))
        .await
        .unwrap();
    assert_eq!(found.matches.len(), 5);
    // Each filter it derived was patched after the parent's tree.
    assert!(found.stats.tree_rows_derived > 0);
}

/// A search under a path of a changeset whose tree is not stored: the
/// directory is found under that changeset too.
#[tokio::test]
async fn a_search_under_a_path_of_an_unstored_tree_finds_the_directory() {
    let (blobs, r, base) = between_repo().await;
    let (parent, _) = unstored_parent_and_other(&r, base).await;
    forget_always(&blobs, &r);
    let mut q = crate::SearchQuery::new("line");
    q.path = "a/b".into();
    let found = r.search(parent, &q).await.unwrap();
    assert_eq!(found.matches.len(), 2);
}

/// When the parent's tree has no filters, an older ancestor's stands in.
/// Here the parent's tree is stored (a land's copy) and the ancestor's is
/// not, so only the ancestor itself can derive its nodes: the derivation
/// reads them under it.
#[tokio::test]
async fn deriving_after_an_indexed_ancestor_reads_its_unstored_tree() {
    let (blobs, r, base) = between_repo().await;
    let (p1, other) = unstored_parent_and_other(&r, base).await;
    let rebased = |id, onto| {
        let r = r.clone();
        async move {
            match r.rebase(id, onto).await.unwrap() {
                leep_core::api::RebaseResponse::Rebased { id } => id,
                x => panic!("{x:?}"),
            }
        }
    };
    let x = cs(&[base], changes(&r, &[("s/t/u/x", Some("x\n"))]).await, "x");
    let x = r.create_changeset(x).await.unwrap();
    let p2 = rebased(x, p1).await;
    let copy = rebased(other, p2).await;
    let p2_root = r.root_tree(p2).await.unwrap();
    assert!(r.read_tree_stored_opt(p2_root).await.unwrap().is_some());
    let p1_root = r.root_tree(p1).await.unwrap();
    assert!(r.read_tree_stored_opt(p1_root).await.unwrap().is_none());
    r.derive_search(p1).await.unwrap();
    let rows = r
        .meta()
        .derived_present(crate::search::TREE_KIND, &[p1_root, p2_root])
        .await
        .unwrap();
    assert_eq!(rows, vec![true, false], "the ancestor stands in");
    forget_always(&blobs, &r);
    let report = r.derive_search(copy).await.unwrap();
    assert!(report.tree_rows > 0);
}

/// The retention pass's backfill derives a head's missing filters after
/// its first parent's unstored tree.
#[tokio::test]
async fn the_filter_backfill_reads_a_heads_unstored_parent() {
    let (blobs, r, base) = between_repo().await;
    let (parent, copy) = copy_on_unstored_parent(&r, base).await;
    r.derive_search(parent).await.unwrap();
    r.meta().cas_ref("work", None, Some(copy)).await.unwrap();
    forget_always(&blobs, &r);
    let opts = crate::search::retention::RetentionOptions {
        keep: Duration::ZERO,
        rest_factor: 0,
        skew: Duration::ZERO,
        filters: true,
        ..Default::default()
    };
    let now = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap()
        .as_secs() as i64;
    r.retire_search_rows(&opts, now, &mut Default::default(), || Ok(()))
        .await
        .unwrap();
    let root = r.root_tree(copy).await.unwrap();
    let have = r
        .meta()
        .derived_present(crate::search::TREE_KIND, &[root])
        .await
        .unwrap();
    assert_eq!(have, vec![true]);
}

/// The warmer derives a ref's head's search index after its first
/// parent's unstored tree. (Its history index of the same head is not
/// checked here: that derivation reads outside any scope too, one of the
/// derivations the read sweep lists.)
#[tokio::test]
async fn the_warmer_derives_a_heads_search_index_after_its_unstored_parent() {
    let (blobs, r, base) = between_repo().await;
    let (parent, copy) = copy_on_unstored_parent(&r, base).await;
    r.derive_search(parent).await.unwrap();
    r.meta().cas_ref("work", None, Some(copy)).await.unwrap();
    forget_always(&blobs, &r);
    let mut w = crate::warm::Warmer::new(r.clone(), true);
    w.pass().await.unwrap();
    let root = r.root_tree(copy).await.unwrap();
    let have = r
        .meta()
        .derived_present(crate::search::TREE_KIND, &[root])
        .await
        .unwrap();
    assert_eq!(have, vec![true]);
}

// The cases below read through a cold handle, `f`, on the stores of the
// repository that made the commits. That handle knows the trees it
// created, so a test on it does not show a lost node: on the old search
// code these three answered NotFound, the tests above did not.

/// A cold handle whose caches are emptied before every read of a stored
/// node, single and batched, and `extra` after each single one.
pub(crate) fn cold_forgetting(
    blobs: &Between,
    r: &Repo,
    extra: impl Fn(&Repo) + Send + Sync + 'static,
) -> Repo {
    let f = cold(r);
    let forget = f.clone();
    let _ = blobs.hook.set(Box::new(move || forget.forget_lazy_trees()));
    let single = f.clone();
    let _ = blobs.single.set(Box::new(move || {
        single.forget_lazy_trees();
        extra(&single);
    }));
    f.forget_lazy_trees();
    f
}

fn under(path: &str) -> crate::SearchQuery {
    let mut q = crate::SearchQuery::new("line");
    q.path = path.into();
    q
}

/// A search whose parents the process learns only once the walk has begun,
/// as a busy server learns them from other requests: the scope and the
/// predecessor come from the one read of the parent the search makes first.
#[tokio::test]
async fn a_cold_search_scopes_parents_learned_mid_walk() {
    for knows_parent_root in [false, true] {
        let (blobs, r, base) = between_repo().await;
        let (parent, copy) = copy_on_unstored_parent(&r, base).await;
        let proot = r.root_tree(parent).await.unwrap();
        let learn = move |f: &Repo| {
            f.remember_read(vec![
                crate::repo::RememberedRead {
                    id: copy,
                    parents: Some(Arc::from(vec![parent])),
                    generation: None,
                    root: None,
                },
                crate::repo::RememberedRead {
                    id: parent,
                    parents: None,
                    generation: None,
                    root: Some(proot),
                },
            ])
        };
        let f = cold_forgetting(&blobs, &r, learn);
        if knows_parent_root {
            f.remember_read(vec![crate::repo::RememberedRead {
                id: parent,
                parents: None,
                generation: None,
                root: Some(proot),
            }]);
        }
        let found = f.search(copy, &under("a/b")).await.unwrap();
        assert_eq!(
            found.matches.len(),
            3,
            "knows the parent's root: {knows_parent_root}"
        );
    }
}

/// An indexed ancestor stands in for a parent without filters; its tree is
/// not stored, so the derivation reads it under the ancestor.
#[tokio::test]
async fn a_cold_derivation_reads_the_stand_in_ancestors_unstored_tree() {
    let (blobs, r, base) = between_repo().await;
    let rebased = |id, onto| {
        let r = r.clone();
        async move {
            match r.rebase(id, onto).await.unwrap() {
                leep_core::api::RebaseResponse::Rebased { id } => id,
                x => panic!("{x:?}"),
            }
        }
    };
    let anc = cs(
        &[base],
        changes(&r, &[("a/b/c/g", Some("line g\n"))]).await,
        "anc",
    );
    let anc = r.create_changeset(anc).await.unwrap();
    let mid = cs(
        &[base],
        changes(&r, &[("s/t/u/w", Some("w\n"))]).await,
        "mid",
    );
    let mid = r.create_changeset(mid).await.unwrap();
    let parent = rebased(mid, anc).await;
    let other = cs(
        &[base],
        changes(&r, &[("a/b/c/h", Some("line h\n"))]).await,
        "other",
    );
    let other = r.create_changeset(other).await.unwrap();
    let copy = rebased(other, parent).await;
    r.derive_search(anc).await.unwrap();
    let f = cold_forgetting(&blobs, &r, |_| {});
    let report = f.derive_search(copy).await.unwrap();
    assert!(report.tree_rows > 0);
}

/// A search under a path finds the directory in an unstored tree on a
/// cold handle.
#[tokio::test]
async fn a_cold_search_under_a_path_finds_the_directory_of_an_unstored_tree() {
    let (blobs, r, base) = between_repo().await;
    let (parent, _) = unstored_parent_and_other(&r, base).await;
    let f = cold_forgetting(&blobs, &r, |_| {});
    let found = f.search(parent, &under("a/b")).await.unwrap();
    assert_eq!(found.matches.len(), 2);
}

/// The only conflict of `conflicts`, which must name `to` as where its
/// path went.
fn names_rename(conflicts: &[leep_core::api::Conflict], to: &str) {
    assert_eq!(conflicts.len(), 1, "{conflicts:?}");
    let c = &conflicts[0];
    assert!(!c.rename_unsearched, "{c:?}");
    let renamed = c.renamed.as_ref().unwrap_or_else(|| panic!("{c:?}"));
    assert_eq!(renamed.to.as_str(), to);
}

/// Two changesets with stored trees on `p`, whose tree is not stored: one
/// moves `a/b/c/f` to `x/f`, the other edits it. Each is the server's copy
/// of a client commit on `base`, so neither derives through `p`: the
/// nodes only `p` holds (its `a/b/c`, with the `g` it added) are found
/// only under `p`.
async fn stored_move_and_edit_on(
    r: &Repo,
    base: ChangesetId,
    p: ChangesetId,
) -> (ChangesetId, ChangesetId) {
    let proot = r.root_tree(p).await.unwrap();
    assert!(r.read_tree_stored_opt(proot).await.unwrap().is_none());
    let moved = [("a/b/c/f", None), ("x/f", Some("line f\n"))];
    let edit = [("a/b/c/f", Some("line f\nedited\n"))];
    let mut out = Vec::new();
    for (files, msg) in [(&moved[..], "move f"), (&edit[..], "edit f")] {
        let c = cs(&[base], changes(r, files).await, msg);
        let c = r.create_changeset(c).await.unwrap();
        let copy = match r.rebase(c, p).await.unwrap() {
            leep_core::api::RebaseResponse::Rebased { id } => id,
            other => panic!("{other:?}"),
        };
        let root = r.root_tree(copy).await.unwrap();
        assert!(r.read_tree_stored_opt(root).await.unwrap().is_some());
        out.push(copy);
    }
    (out[0], out[1])
}

/// A merge's conflict names where a side moved the file when only the
/// merge base holds the directories the move left, its tree is not stored
/// and the caches drop every node: the search diffs the base's tree under
/// the base.
#[tokio::test]
async fn a_merge_names_a_rename_from_an_unstored_base_past_the_caches() {
    let (blobs, r, base) = between_repo().await;
    let (p, _) = unstored_parent_and_other(&r, base).await;
    let (ours, theirs) = stored_move_and_edit_on(&r, base, p).await;
    forget_always(&blobs, &r);
    let req = MergeRequest {
        parents: [ours, theirs],
        message: "merge".into(),
        authorship: Authorship {
            author: "t".into(),
            timestamp: Some(1),
        },
        extra: BTreeMap::new(),
    };
    let conflicts = match r.merge_by(req, None).await.unwrap() {
        leep_core::api::MergeResponse::Conflicts { conflicts, .. } => conflicts,
        other => panic!("{other:?}"),
    };
    names_rename(&conflicts, "x/f");
}

/// [`a_merge_names_a_rename_from_an_unstored_base_past_the_caches`] for a
/// rebase, whose base is the rebased changeset's parent.
#[tokio::test]
async fn a_rebase_names_a_rename_from_an_unstored_parent_past_the_caches() {
    let (blobs, r, base) = between_repo().await;
    let (p, _) = unstored_parent_and_other(&r, base).await;
    let (moved, onto) = stored_move_and_edit_on(&r, base, p).await;
    forget_always(&blobs, &r);
    let conflicts = match r.rebase_by(moved, onto, None).await.unwrap() {
        leep_core::api::RebaseResponse::Conflicts { conflicts, .. } => conflicts,
        other => panic!("{other:?}"),
    };
    names_rename(&conflicts, "x/f");
}

/// [`a_merge_names_a_rename_from_an_unstored_base_past_the_caches`] for a
/// land, whose base is the stack's fork: here a changeset that landed as
/// a copy, so its own tree is still not stored.
#[tokio::test]
async fn a_land_names_a_rename_from_an_unstored_fork_past_the_caches() {
    let (blobs, r, base) = between_repo().await;
    let (p, other) = unstored_parent_and_other(&r, base).await;
    r.land(other, "main").await.unwrap();
    let copy = match r.land(p, "main").await.unwrap() {
        leep_core::api::LandResponse::Landed { landed, .. } => landed,
        x => panic!("{x:?}"),
    };
    assert_ne!(copy, p);
    let (moved, _) = stored_move_and_edit_on(&r, base, p).await;
    let edit = [("a/b/c/f", Some("line f\nedited on main\n"))];
    let main_edit = cs(&[copy], changes(&r, &edit).await, "edit f on main");
    let main_edit = r.create_changeset(main_edit).await.unwrap();
    r.land(main_edit, "main").await.unwrap();
    forget_always(&blobs, &r);
    let conflicts = match r.land(moved, "main").await.unwrap() {
        leep_core::api::LandResponse::Conflicts { conflicts, .. } => conflicts,
        other => panic!("{other:?}"),
    };
    names_rename(&conflicts, "x/f");
}

/// Counts the puts of objects the store holds already.
struct RewriteCounting {
    inner: Arc<MemoryBlobStore>,
    rewrites: std::sync::atomic::AtomicUsize,
}

#[async_trait::async_trait]
impl BlobStore for RewriteCounting {
    async fn put_with_hash(&self, hash: Hash, data: Bytes) -> leep_core::Result<()> {
        if self.inner.contains(&hash).await? {
            self.rewrites
                .fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        }
        self.inner.put_with_hash(hash, data).await
    }
    async fn get(&self, hash: &Hash) -> leep_core::Result<Option<Bytes>> {
        self.inner.get(hash).await
    }
    async fn contains(&self, hash: &Hash) -> leep_core::Result<bool> {
        self.inner.contains(hash).await
    }
    async fn list_page(
        &self,
        after: Option<Hash>,
        limit: usize,
    ) -> leep_core::Result<Vec<leep_core::BlobMeta>> {
        self.inner.list_page(after, limit).await
    }
    async fn delete(&self, hash: &Hash) -> leep_core::Result<()> {
        self.inner.delete(hash).await
    }
}

/// A long line of creates one process makes and nobody lands: every
/// (MAX_LAZY_DEPTH + 1)th stores its tree. The nodes an earlier one stored
/// are not taken for unstored again, so a later one derives about as many
/// trees as the first and writes none of them again. It grew with every
/// storing create before, deriving the older nodes again one by one once
/// the unstored-node cache had dropped them, and writing them again.
#[tokio::test]
async fn storing_creates_on_a_long_line_stay_cheap_and_rewrite_nothing() {
    use std::sync::atomic::Ordering::Relaxed;
    // No cache, as on a server whose cache is full, and the default one.
    for budget in [Some(0), None] {
        let mem = Arc::new(MemoryBlobStore::new());
        let blobs = Arc::new(RewriteCounting {
            inner: mem,
            rewrites: Default::default(),
        });
        let mut r =
            Repo::new(blobs.clone(), Arc::new(MemoryMetaStore::new())).with_lazy_create_trees(true);
        if let Some(b) = budget {
            r = r.with_cache_budget(b);
        }
        let mut files: Vec<(String, String)> = Vec::new();
        for a in 0..12 {
            for b in 0..4 {
                files.push((format!("m{a}/s{b}/f"), format!("line {a} {b}\n")));
            }
        }
        let refs: Vec<(&str, Option<&str>)> = files
            .iter()
            .map(|(p, c)| (p.as_str(), Some(c.as_str())))
            .collect();
        let base = r
            .create_changeset(cs(&[], changes(&r, &refs).await, "base"))
            .await
            .unwrap();
        r.land(base, "main").await.unwrap();
        let period = MAX_LAZY_DEPTH as usize + 1;
        let mut tip = base;
        let mut storing = Vec::new();
        for i in 0..4 * period {
            // Each create changes two directories, so the tree keeps nodes
            // of every earlier one.
            let mut edit = Vec::new();
            for k in 0..2 {
                let d = (2 * i + k) % 48;
                edit.push((
                    format!("m{}/s{}/f", d / 4, d % 4),
                    format!("edit {i} {k}\n"),
                ));
            }
            let edit: Vec<(&str, Option<&str>)> = edit
                .iter()
                .map(|(p, c)| (p.as_str(), Some(c.as_str())))
                .collect();
            let (derived, rewritten) = (r.lazy_tree_derivations(), blobs.rewrites.load(Relaxed));
            tip = r
                .create_changeset(cs(&[tip], changes(&r, &edit).await, "e"))
                .await
                .unwrap();
            if root_stored(&blobs.inner, r.root_tree(tip).await.unwrap()).await {
                storing.push((
                    r.lazy_tree_derivations() - derived,
                    blobs.rewrites.load(Relaxed) - rewritten,
                ));
            }
        }
        assert_eq!(storing.len(), 4, "budget {budget:?}: {storing:?}");
        // About as many as the first; it grew by about the first each time.
        let bound = storing[0].0 * 5 / 4 + 4;
        for (n, (derived, rewritten)) in storing.iter().enumerate() {
            assert!(
                *derived <= bound,
                "budget {budget:?}, create {n}: {storing:?}"
            );
            // The first may write the landed base's nodes again (its root,
            // 12 directories and 48 below them): a land leaves them cached.
            // None writes what an earlier storing create wrote.
            let allowed = if n == 0 { 1 + 12 + 48 } else { 0 };
            assert!(
                *rewritten <= allowed,
                "budget {budget:?}, create {n}: {storing:?}"
            );
        }
    }
}

/// The files of [`storing_creates_on_a_long_line_stay_cheap_and_rewrite_nothing`]'s
/// base: 12 directories of 4, a file in each.
async fn long_line_base(r: &Repo) -> ChangesetId {
    let mut files: Vec<(String, String)> = Vec::new();
    for a in 0..12 {
        for b in 0..4 {
            files.push((format!("m{a}/s{b}/f"), format!("line {a} {b}\n")));
        }
    }
    let refs: Vec<(&str, Option<&str>)> = files
        .iter()
        .map(|(p, c)| (p.as_str(), Some(c.as_str())))
        .collect();
    let base = r
        .create_changeset(cs(&[], changes(r, &refs).await, "base"))
        .await
        .unwrap();
    r.land(base, "main").await.unwrap();
    base
}

/// The `i`th create of a long line: two directories changed.
async fn long_line_edit(r: &Repo, parent: ChangesetId, i: usize) -> Changeset {
    let mut edit = Vec::new();
    for k in 0..2 {
        let d = (2 * i + k) % 48;
        edit.push((
            format!("m{}/s{}/f", d / 4, d % 4),
            format!("edit {i} {k}\n"),
        ));
    }
    let edit: Vec<(&str, Option<&str>)> = edit
        .iter()
        .map(|(p, c)| (p.as_str(), Some(c.as_str())))
        .collect();
    cs(&[parent], changes(r, &edit).await, "e")
}

/// `id`'s tree is whole in `blobs`, walked there node by node: a stored
/// root must have every node below it. Then every file read through a
/// handle with nothing cached.
async fn reads_whole(r: &Repo, blobs: &MemoryBlobStore, id: ChangesetId) {
    let mut stack = vec![r.root_tree(id).await.unwrap()];
    let mut nodes = 0;
    while let Some(h) = stack.pop() {
        let bytes = blobs
            .get(&h)
            .await
            .unwrap()
            .unwrap_or_else(|| panic!("node {h} of a stored tree is not stored"));
        nodes += 1;
        for e in TreeNode::decode(&bytes).unwrap().entries.values() {
            if let leep_core::TreeEntry::Dir { tree } = e {
                stack.push(*tree);
            }
        }
    }
    assert_eq!(nodes, 1 + 12 + 48);
    let c = cold(r);
    let files = c.list_files(id, "").await.unwrap();
    assert_eq!(files.len(), 48, "{files:?}");
    for f in files {
        assert!(c.read_file(id, &f.path).await.unwrap().is_some());
    }
}

/// Fails one put of `fail`, after the other puts made with it have gone
/// through: a write cut off with an inner node stored and its child not.
struct CutOff {
    inner: Arc<MemoryBlobStore>,
    fail: std::sync::Mutex<Option<Hash>>,
}

#[async_trait::async_trait]
impl BlobStore for CutOff {
    async fn put_with_hash(&self, hash: Hash, data: Bytes) -> leep_core::Result<()> {
        if *self.fail.lock().unwrap() == Some(hash) {
            tokio::time::sleep(Duration::from_millis(50)).await;
            self.fail.lock().unwrap().take();
            return Err(leep_core::Error::Storage("cut off for the test".into()));
        }
        self.inner.put_with_hash(hash, data).await
    }
    async fn get(&self, hash: &Hash) -> leep_core::Result<Option<Bytes>> {
        self.inner.get(hash).await
    }
    async fn contains(&self, hash: &Hash) -> leep_core::Result<bool> {
        self.inner.contains(hash).await
    }
    async fn list_page(
        &self,
        after: Option<Hash>,
        limit: usize,
    ) -> leep_core::Result<Vec<leep_core::BlobMeta>> {
        self.inner.list_page(after, limit).await
    }
    async fn delete(&self, hash: &Hash) -> leep_core::Result<()> {
        self.inner.delete(hash).await
    }
}

/// A storing create whose write is cut off after a directory and before
/// one below it, then a storing create in the same process: the tree it
/// stores reads whole from the store, with and without the cache.
#[tokio::test]
async fn a_storing_create_after_a_cut_off_write_stores_a_whole_tree() {
    for budget in [Some(0), None] {
        let blobs = Arc::new(CutOff {
            inner: Arc::new(MemoryBlobStore::new()),
            fail: Default::default(),
        });
        let mut r =
            Repo::new(blobs.clone(), Arc::new(MemoryMetaStore::new())).with_lazy_create_trees(true);
        if let Some(b) = budget {
            r = r.with_cache_budget(b);
        }
        let mut tip = long_line_base(&r).await;
        for i in 0..MAX_LAZY_DEPTH as usize {
            tip = r
                .create_changeset(long_line_edit(&r, tip, i).await)
                .await
                .unwrap();
        }
        // m0 and m0/s0, which the first creates changed and the storing
        // one does not: both unstored, both written by it.
        let tree = |c: &Repo, h: Hash, name: &str| {
            let c = c.clone();
            let name = name.to_string();
            async move {
                match c.read_tree_shared(h).await.unwrap().entries.get(&name) {
                    Some(leep_core::TreeEntry::Dir { tree }) => *tree,
                    other => panic!("{name}: {other:?}"),
                }
            }
        };
        let root = r.root_tree(tip).await.unwrap();
        let m0 = tree(&r, root, "m0").await;
        let s0 = tree(&r, m0, "s0").await;
        assert!(blobs.inner.get(&m0).await.unwrap().is_none());
        *blobs.fail.lock().unwrap() = Some(s0);
        let storing = long_line_edit(&r, tip, MAX_LAZY_DEPTH as usize).await;
        let err = r.create_changeset(storing.clone()).await.unwrap_err();
        assert!(err.to_string().contains("cut off"), "{err}");
        assert!(
            blobs.inner.get(&m0).await.unwrap().is_some(),
            "budget {budget:?}"
        );
        assert!(
            blobs.inner.get(&s0).await.unwrap().is_none(),
            "budget {budget:?}"
        );
        let id = r.create_changeset(storing).await.unwrap();
        assert!(root_stored(&blobs.inner, r.root_tree(id).await.unwrap()).await);
        reads_whole(&r, &blobs.inner, id).await;
    }
}

/// A storing create whose nodes are written but whose changeset row is
/// not; a sweep condemns the nodes, a storing create uses them, then
/// collect: the tree it stored reads whole from the store.
#[tokio::test]
async fn nodes_of_a_failed_row_condemned_then_used_survive_collect() {
    use crate::gc::{self, GcOptions};
    use leep_testkit::{Fault, FaultPlan, FaultyMetaStore, Op};
    for budget in [Some(0), None] {
        let blobs = Arc::new(MemoryBlobStore::new());
        let plan = FaultPlan::new(1);
        plan.rate(&[Op::PutChangeset], 1000, Fault::Fail);
        plan.pause();
        let meta = Arc::new(FaultyMetaStore::new(
            Arc::new(MemoryMetaStore::new()),
            plan.clone(),
        ));
        let mut r = Repo::new(blobs.clone(), meta).with_lazy_create_trees(true);
        if let Some(b) = budget {
            r = r.with_cache_budget(b);
        }
        let mut tip = long_line_base(&r).await;
        for i in 0..MAX_LAZY_DEPTH as usize {
            tip = r
                .create_changeset(long_line_edit(&r, tip, i).await)
                .await
                .unwrap();
        }
        let storing = long_line_edit(&r, tip, MAX_LAZY_DEPTH as usize).await;
        plan.resume();
        r.create_changeset(storing.clone()).await.unwrap_err();
        plan.pause();
        assert!(plan.injected().total() > 0);
        let opts = GcOptions {
            grace: Duration::ZERO,
            fence: Duration::from_secs(600),
            ..GcOptions::default()
        };
        let now = leep_core::store::unix_now() + 3600;
        let condemned = gc::condemn(&r, &opts, &TestClock::at(now)).await.unwrap();
        assert!(condemned.condemned > 0, "{condemned:?}");
        // The client uploads the contents again, as `/v1/blobs/missing`
        // asks, and creates the same changeset.
        let again = long_line_edit(&r, tip, MAX_LAZY_DEPTH as usize).await;
        assert_eq!(again.id(), storing.id());
        let id = r.create_changeset(again).await.unwrap();
        gc::collect(&r, &opts, &TestClock::at(now + 601))
            .await
            .unwrap();
        assert!(root_stored(&blobs, r.root_tree(id).await.unwrap()).await);
        reads_whole(&r, &blobs, id).await;
    }
}

/// A node a storing create wrote, and so forgot, whose changeset is then
/// swept and the node condemned, while another line's lazy tree holds the
/// same node: that line's storing create finds it in the store and does
/// not write it again, and collect must not take it from under the tree.
/// The mark walks every changeset's tree, derived nodes included, and
/// collect marks again what was created since the condemnation. Run with
/// the other line made before the sweep (on a ref, so the sweep keeps it)
/// and after it.
#[tokio::test]
async fn a_forgotten_node_condemned_and_found_again_survives_collect() {
    use crate::changeset_sweep::{self, SweepOptions};
    use crate::gc::{self, GcOptions};
    let x_body = "the same node\n";
    for budget in [Some(0), None] {
        for b_first in [true, false] {
            let blobs = Arc::new(MemoryBlobStore::new());
            let mut r = Repo::new(blobs.clone(), Arc::new(MemoryMetaStore::new()))
                .with_lazy_create_trees(true);
            if let Some(b) = budget {
                r = r.with_cache_budget(b);
            }
            let base = long_line_base(&r).await;
            // B: lazy, its tree holds X, the node of m0/s0 with x_body.
            let make_b = || async {
                r.create_changeset(cs(
                    &[base],
                    changes(&r, &[("m0/s0/f", Some(x_body))]).await,
                    "b",
                ))
                .await
                .unwrap()
            };
            let mut b = None;
            if b_first {
                let id = make_b().await;
                assert!(r.meta().cas_ref("b", None, Some(id)).await.unwrap());
                b = Some(id);
            }
            // C1 on a line of its own, never on a ref: its storing create
            // writes X and forgets it.
            let mut tip = base;
            for i in 0..MAX_LAZY_DEPTH as usize {
                // Away from m0, so X is what C1 itself builds.
                let edit = long_line_edit(&r, tip, i + 4).await;
                tip = r.create_changeset(edit).await.unwrap();
            }
            let c1 = r
                .create_changeset(cs(
                    &[tip],
                    changes(&r, &[("m0/s0/f", Some(x_body))]).await,
                    "c1",
                ))
                .await
                .unwrap();
            let c1_root = r.root_tree(c1).await.unwrap();
            assert!(root_stored(&blobs, c1_root).await, "c1 stores its tree");
            let m0 = match r.read_tree_shared(c1_root).await.unwrap().entries.get("m0") {
                Some(leep_core::TreeEntry::Dir { tree }) => *tree,
                other => panic!("{other:?}"),
            };
            let x = match r.read_tree_shared(m0).await.unwrap().entries.get("s0") {
                Some(leep_core::TreeEntry::Dir { tree }) => *tree,
                other => panic!("{other:?}"),
            };
            assert!(blobs.get(&x).await.unwrap().is_some(), "c1 wrote X");
            // C1's line is swept, then its nodes condemned.
            let later = leep_core::store::unix_now() + 10 * 86_400;
            let sweep = SweepOptions {
                grace: Duration::from_secs(86_400),
                fence: Duration::from_secs(900),
                batch: 3,
                rate: 0,
                max_delete: u64::MAX,
                index_fence: Duration::from_secs(60),
                tombstone_retention: Duration::from_secs(86_400),
                ..SweepOptions::default()
            };
            changeset_sweep::condemn(&r, &sweep, &TestClock::at(later))
                .await
                .unwrap();
            changeset_sweep::collect(&r, &sweep, &TestClock::at(later + 901))
                .await
                .unwrap();
            assert!(
                r.meta().get_changeset(&c1).await.unwrap().is_none(),
                "c1 swept"
            );
            let opts = GcOptions {
                grace: Duration::ZERO,
                fence: Duration::from_secs(600),
                ..GcOptions::default()
            };
            gc::condemn(&r, &opts, &TestClock::at(later + 1000))
                .await
                .unwrap();
            // Kept while B's lazy tree holds it; condemned when B came later.
            let condemned = r
                .meta()
                .get_derived(gc::BLOB_CONDEMNED, &x)
                .await
                .unwrap()
                .is_some();
            assert_eq!(condemned, !b_first, "budget {budget:?}");
            // B's line up to its storing create.
            let mut tip = match b {
                Some(id) => id,
                None => make_b().await,
            };
            for i in 1..=MAX_LAZY_DEPTH as usize {
                let edit = long_line_edit(&r, tip, i + 20).await;
                tip = r.create_changeset(edit).await.unwrap();
            }
            assert!(
                root_stored(&blobs, r.root_tree(tip).await.unwrap()).await,
                "budget {budget:?}, b first {b_first}: the storing create"
            );
            gc::collect(&r, &opts, &TestClock::at(later + 1700))
                .await
                .unwrap();
            assert!(
                blobs.get(&x).await.unwrap().is_some(),
                "budget {budget:?}, b first {b_first}: X collected"
            );
            reads_whole(&r, &blobs, tip).await;
        }
    }
}

/// A storing create derives its parent's chain once, whatever the
/// unstored-node cache holds: with that cache full of other trees' nodes
/// (an unrelated line read between creates), or none at all, every storing
/// create up to the 72nd derives at most the trees of its window, and none
/// writes again what an earlier one wrote. Asked a node at a time, a full
/// cache derived the chain again for each node.
#[tokio::test]
async fn storing_creates_derive_their_window_once_whatever_the_cache_holds() {
    use std::sync::atomic::Ordering::Relaxed;
    let period = MAX_LAZY_DEPTH as usize + 1;
    for budget in [Some(0), Some(1 << 20), None] {
        let blobs = Arc::new(RewriteCounting {
            inner: Arc::new(MemoryBlobStore::new()),
            rewrites: Default::default(),
        });
        let mut r =
            Repo::new(blobs.clone(), Arc::new(MemoryMetaStore::new())).with_lazy_create_trees(true);
        if let Some(b) = budget {
            r = r.with_cache_budget(b);
        }
        let base = long_line_base(&r).await;
        // The unrelated line: lazy creates whose trees reads derive.
        let mut other = base;
        for i in 0..MAX_LAZY_DEPTH as usize {
            let edit = long_line_edit(&r, other, 100 + i).await;
            other = r.create_changeset(edit).await.unwrap();
        }
        let mut tip = base;
        let mut storing = Vec::new();
        for i in 0..8 * period {
            for f in cold(&r).list_files(other, "").await.unwrap() {
                r.read_file(other, &f.path).await.unwrap();
            }
            let edit = long_line_edit(&r, tip, i).await;
            let (derived, rewritten) = (r.lazy_tree_derivations(), blobs.rewrites.load(Relaxed));
            tip = r.create_changeset(edit).await.unwrap();
            if root_stored(&blobs.inner, r.root_tree(tip).await.unwrap()).await {
                storing.push((
                    r.lazy_tree_derivations() - derived,
                    blobs.rewrites.load(Relaxed) - rewritten,
                ));
            }
        }
        assert_eq!(storing.len(), 8, "budget {budget:?}: {storing:?}");
        for (n, (derived, rewritten)) in storing.iter().enumerate() {
            // With no cache the build's reads of the unstored base on the
            // changed paths derive the chain too.
            let most = if budget == Some(0) {
                3 * period
            } else {
                period
            };
            assert!(
                *derived <= most as u64,
                "budget {budget:?}, create {n}: {storing:?}"
            );
            // The landed base's nodes at most, once (see the test above).
            let allowed = if n == 0 { 1 + 12 + 48 } else { 0 };
            assert!(
                *rewritten <= allowed,
                "budget {budget:?}, create {n}: {storing:?}"
            );
        }
    }
}
