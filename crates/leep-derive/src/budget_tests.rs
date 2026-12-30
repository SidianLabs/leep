//! Operation budgets (ADR 0081): the storage work of each hot flow, counted
//! in process over memory stores and checked against [`BUDGETS`] both ways.
//!
//! Wall time on a shared CI runner says little; these counts say the same
//! on every machine. A create that makes two metadata calls at once, or a
//! land batch that asks its four-connection lane for six, fails here before
//! any benchmark runs. Every flow runs on a new `Repo` over stores already
//! filled (a new process, nothing cached), the case where a server makes
//! the most calls.
//!
//! When a line fails, the message says which way. Over budget: find the
//! call that grew in the usage printed beside it; raise the line only if
//! the growth is intended, and say why in the commit. Under budget by more
//! than 20%: lower the line to what was measured, so the gain is kept.

use std::collections::BTreeMap;
use std::sync::Arc;

use bytes::Bytes;
use leep_core::api::LandResponse;
use leep_core::lane::Lane;
use leep_core::memory::{MemoryBlobStore, MemoryMetaStore};
use leep_core::{BlobStore, Changeset, ChangesetId, FileChange, FileKind, MetaStore, RepoPath};
use leep_testkit::budget::{actor, check, Budget, Limit, Measured, Usage};

use crate::land_batch_tests::{build, long_history, make, queue_in_order, release, Gate};
use crate::search::SearchQuery;
use crate::Repo;

const TABLE_AT: &str = "BUDGETS in crates/leep-derive/src/budget_tests.rs";

/// The most each flow may ask of its stores. The flows run on one thread
/// (`#[tokio::test]`), so every count is the same on every run and every
/// machine, and the lines are exact. `meta in flight` is the connections a
/// pooled backend lends the flow at once.
#[rustfmt::skip]
const BUDGETS: &[Limit] = &[
    // One changeset of one file on a 300-deep history: the parents, one
    // read of every derived input, the skiplist built one level at a time
    // (nine single reads on a new process), one write. One metadata call
    // at a time (ADR 0067; ADR 0079 section 3).
    Limit::fixed("create", "meta calls", 13),
    Limit::fixed("create", "meta in flight", 1),
    Limit::fixed("create", "blob calls", 6),
    // The same create on a store whose skiplist and history rows (ADR
    // 0104) and generation, last merge, root tree and log filter rows (ADR
    // 0105) were sealed into derived segments and deleted: the same
    // metadata calls (both families' manifests ride on the first batched
    // read of a process), plus each family's segment index and data blob,
    // read once per process.
    Limit::fixed("create sealed", "meta calls", 13),
    Limit::fixed("create sealed", "meta in flight", 1),
    Limit::fixed("create sealed", "blob calls", 10),
    // Eight creates at once, each as its own actor: still one call at a
    // time each, so the shared pool sees one ask per create.
    Limit::fixed("create x8", "meta in flight per create", 1),
    // A land batch of k changesets made on the head of a 1,024-deep
    // history, behind a no-op land in a batch of its own (ADR 0032, 0072,
    // 0079): one changeset read per land, the rest per batch. The land
    // lane's reads may overlap up to the land pool's default size of 4
    // (ADR 0067); ADR 0079's first version asked for 5 or 6.
    Limit::linear("land batch", "meta calls", 37, 1),
    Limit::fixed("land batch", "blob calls", 6),
    Limit::fixed("land batch", "land lane in flight", 4),
    // A land onto a head with k copies of other changes in its scan window.
    // Cold (a new process): the window reads the line ahead in batches that
    // grow, then its rows in one call and their originals' in one more
    // (ADR 0152; one call per copy before). Warm, with 1,024 copies: the
    // prefetch reads the window's rows in one call and the walk its
    // originals' in one more (main before ADR 0129: 19 calls, 2 of them
    // rows); no changeset is read but those the land itself reads. Both
    // include the copy's squash-of-v1 read (ADR 0129).
    Limit::fixed("land among copies", "cold meta calls", 40),
    Limit::fixed("land among copies", "cold rebased-origin calls", 3),
    Limit::fixed("land among copies", "warm meta calls", 21),
    Limit::fixed("land among copies", "warm rebased-origin calls", 3),
    Limit::fixed("land among copies", "warm changesets read", 4),
    // A squash holding h changesets (ADR 0129, amendment of 2026-12-19),
    // counted per batch of 256 held ids: one batched read of their
    // squash-held-v1 rows, then one batched swap (cas_derived_many), one
    // call at a time, as a plain create (h = 1,000: 4 swap calls; one per
    // held id, 1,000, four at a time, before the batched swap). Its land
    // copy, in the land batch's flush, the same; the land's own reads still
    // overlap two at a time on its lane (four before).
    Limit::linear("squash", "squash-held swap calls", 0, 1),
    Limit::linear("squash", "squash-held reads", 0, 1),
    Limit::fixed("squash", "single swaps", 0),
    Limit::fixed("squash", "meta in flight", 1),
    Limit::linear("squash", "land squash-held swap calls", 0, 1),
    Limit::linear("squash", "land squash-held reads", 0, 1),
    Limit::fixed("squash", "land single swaps", 0),
    Limit::fixed("squash", "land lane in flight", 2),
    // merge_bases of a three-changeset branch 2,000 changesets behind the
    // trunk (ADR 0129): the walk of the branch alone, as before squash rows
    // counted (22 calls), the marker's read (an unmarked store stops
    // there), then one batched read each of the branch's squash-of-v1 and
    // squash-held-v1 rows. The trunk is not walked.
    Limit::fixed("merge far behind", "meta calls", 25),
    Limit::fixed("merge far behind", "meta calls over the unmarked store", 2),
    // merge_bases of a branch stacked on the tip of a review ref of h
    // changesets and the squash of that ref (ADR 0129): every one of the h
    // ids the squash's row names is an extra base, until all but the tip
    // are dropped as behind it. Five batched reads per 256 ids (whether
    // they are stored, their generations, skiplists and squash-held-v1
    // rows); the ancestry tests then ride skiplists already read (h = 999:
    // 37 calls, 9,896 before the skiplists were read once and in batches).
    Limit::linear("merge over a squash", "meta calls", 17, 5),
    // The first 100 entries of a log without a path (ADR 0030): changesets
    // and their summary rows a page at a time.
    Limit::fixed("log 100", "meta calls", 26),
    Limit::fixed("log 100", "meta in flight", 4),
    // A cold blame of a file with v versions on a 2,000-deep linear
    // history: about three reads per version, none for the depth (ADR
    // 0065, ADR 0077), plus the one lookup of the newest changer's cached
    // blame before the head walk goes on (ADR 0083), and up to three
    // lookups of cached blames and three reads of files more for the
    // walk's first, small cache lookups (4, 8 and 16 changers).
    Limit::linear("blame", "meta calls", 16, 3),
    Limit::fixed("blame", "meta in flight", 1),
    // A literal search of a 256-file tree on a new process, deriving the
    // trigram index on the way (ADR 0014): every blob read once. Plus, the
    // first time a blob row is missing, one count of the retired
    // `blob-trigrams-v1` rows, repeated at most every 10 minutes, which
    // spares every later miss its fallback read (ADR 0102). And the first
    // miss of a search row reads every derived segment family's manifest
    // in one batched read, at most once a minute (ADR 0106: the search rows
    // may be sealed in family `content-v1`). And the searched changeset's
    // own row, read for its first parent when the process does not hold
    // it: the walk's scope and the predecessor come from that read.
    Limit::fixed("search", "meta calls", 33),
    Limit::fixed("search", "blob calls", 297),
    // The same search on a new process once every row is stored: nothing
    // is derived, and the searched changeset's own row is still read for
    // its first parent (one call; 0 before the walk was scoped).
    Limit::fixed("search warm", "meta calls", 22),
    // The warmer's search derivation of one land that changed one file
    // three directories deep, its parent indexed: per directory on the path
    // one batched row read on the way down and one write on the way up,
    // plus the file's blob row (ADR 0014).
    Limit::fixed("search land", "meta calls", 11),
    // One blob: the condemnation read beside the claim (ADR 0008, 0012). Then
    // 16 in one request: one pack, one flush, two metadata calls.
    Limit::fixed("upload", "meta calls", 2),
    Limit::fixed("upload", "meta in flight", 2),
    Limit::fixed("upload x16", "meta calls", 2),
    Limit::fixed("upload x16", "blob calls", 2),
];

fn budget_check(flow: &str, measured: &Measured, usage: &dyn std::fmt::Display) {
    check(BUDGETS, TABLE_AT, flow, measured, usage);
}

/// A repository over `blobs` and `meta` whose calls `Budget` counts.
fn counted(blobs: Arc<dyn BlobStore>, meta: Arc<dyn MetaStore>) -> (Repo, Arc<Budget>) {
    let b = Budget::new(blobs, meta);
    (Repo::new(b.clone(), b.clone()), b)
}

fn plain() -> (Repo, Arc<dyn BlobStore>, Arc<dyn MetaStore>) {
    let blobs: Arc<dyn BlobStore> = Arc::new(MemoryBlobStore::new());
    let meta: Arc<dyn MetaStore> = Arc::new(MemoryMetaStore::new());
    (Repo::new(blobs.clone(), meta.clone()), blobs, meta)
}

fn one_file(path: &str, content: leep_core::Hash, size: usize) -> BTreeMap<RepoPath, FileChange> {
    let mut changes = BTreeMap::new();
    changes.insert(
        RepoPath::new(path).unwrap(),
        FileChange::Modify {
            content,
            kind: FileKind::Regular,
            size: size as u64,
        },
    );
    changes
}

fn changeset(parent: ChangesetId, changes: BTreeMap<RepoPath, FileChange>) -> Changeset {
    Changeset {
        parents: vec![parent],
        author: "t".into(),
        timestamp: 1_700_000_000,
        message: "x".into(),
        changes,
        extra: BTreeMap::new(),
    }
}

#[tokio::test]
async fn create_budget() {
    let (r, blobs, meta) = plain();
    build(&r, &[]).await;
    let head = long_history(&r, 300, 0).await;
    let body = Bytes::from_static(b"1\n");
    let content = r.put_blob(body.clone()).await.unwrap();
    let (fresh, b) = counted(blobs, meta);
    b.start();
    fresh
        .create_changeset(changeset(head, one_file("x/1", content, body.len())))
        .await
        .unwrap();
    let u = b.stop();
    budget_check(
        "create",
        &[
            ("meta calls", 0, u.meta_calls()),
            ("meta in flight", 0, u.meta_in_flight as u64),
            ("blob calls", 0, u.blob_calls()),
        ],
        &u,
    );
}

#[tokio::test]
async fn create_sealed_budget() {
    use crate::derived_segments::{compact_pass, CompactOptions, CompactState, Features, Mode};
    let (r, blobs, meta) = plain();
    build(&r, &[]).await;
    let head = long_history(&r, 300, 0).await;
    let opts = CompactOptions {
        mode: Mode::Retire,
        seal_rows: 1,
        idle_rows: 1,
        idle: std::time::Duration::ZERO,
        lone_wait: std::time::Duration::ZERO,
        retire_after: std::time::Duration::ZERO,
        rest_factor: 0,
        ..CompactOptions::default()
    };
    let hook = Features {
        record: Arc::new(|_| Box::pin(async { Ok(()) })),
        recorded: Arc::new(|_| Box::pin(async { Ok(true) })),
    };
    let mut state = CompactState::default();
    for _ in 0..3 {
        compact_pass(&r, &opts, &mut state, Some(&hook))
            .await
            .unwrap();
    }
    assert_eq!(meta.count_derived("skiplist").await.unwrap(), 0);
    let body = Bytes::from_static(b"1\n");
    let content = r.put_blob(body.clone()).await.unwrap();
    let (fresh, b) = counted(blobs, meta);
    b.start();
    fresh
        .create_changeset(changeset(head, one_file("x/1", content, body.len())))
        .await
        .unwrap();
    let u = b.stop();
    budget_check(
        "create sealed",
        &[
            ("meta calls", 0, u.meta_calls()),
            ("meta in flight", 0, u.meta_in_flight as u64),
            ("blob calls", 0, u.blob_calls()),
        ],
        &u,
    );
}

/// Creates side by side each hold one connection at a time: with a
/// thousand agents creating, the shared pool sees a thousand asks, not two
/// thousand (the regression of ADR 0079's first version).
#[tokio::test]
async fn concurrent_creates_budget() {
    const ACTORS: [&str; 8] = ["c0", "c1", "c2", "c3", "c4", "c5", "c6", "c7"];
    let (r, blobs, meta) = plain();
    build(&r, &[]).await;
    let head = long_history(&r, 300, 0).await;
    let mut specs = Vec::new();
    for (i, name) in ACTORS.iter().enumerate() {
        let body = Bytes::from(format!("{i}\n"));
        let content = r.put_blob(body.clone()).await.unwrap();
        specs.push((
            *name,
            changeset(head, one_file(&format!("x/{i}"), content, body.len())),
        ));
    }
    let (fresh, b) = counted(blobs, meta);
    b.start();
    let creates = specs.into_iter().map(|(name, cs)| {
        let fresh = fresh.clone();
        tokio::spawn(actor(name, async move { fresh.create_changeset(cs).await }))
    });
    for t in creates.collect::<Vec<_>>() {
        t.await.unwrap().unwrap();
    }
    let u = b.stop();
    let per_create = ACTORS.iter().map(|a| u.actor_in_flight(a)).max().unwrap();
    assert_eq!(
        u.actor_in_flight(""),
        0,
        "a create made metadata calls on a task of its own, which the \
         per-create count cannot see; give that task the caller's actor:\n{u}"
    );
    budget_check(
        "create x8",
        &[("meta in flight per create", 0, per_create as u64)],
        &u,
    );
}

/// One land batch of `k` changesets made on the head of a deep history,
/// on a new process: everything the two batches (the no-op blocker's and
/// theirs) asked of the stores.
async fn land_batch(k: usize) -> Usage {
    let gate = Gate::new();
    let blobs: Arc<dyn BlobStore> = Arc::new(MemoryBlobStore::new());
    let r = Repo::new(blobs.clone(), gate.clone());
    build(&r, &[]).await;
    let head = long_history(&r, 1024, 0).await;
    let mut lands = Vec::new();
    for i in 0..k {
        let file = format!("n/{i}");
        lands.push((
            make(&r, &[head], &[(file, Some(format!("{i}\n")))], "n").await,
            None,
        ));
    }
    let (fresh, b) = counted(blobs, gate.clone());
    b.start();
    let (blocker, tasks) = queue_in_order(&fresh, &gate, head, &lands).await;
    release(&gate);
    blocker.await.unwrap().unwrap();
    for t in tasks {
        assert!(matches!(
            t.await.unwrap().unwrap(),
            LandResponse::Landed { .. }
        ));
    }
    let u = b.stop();
    let batches = fresh.land_queues.batches.lock().unwrap().clone();
    assert_eq!(batches.len(), 2, "the lands made one batch: {batches:?}");
    u
}

#[tokio::test]
async fn land_batch_budget() {
    let mut measured = Vec::new();
    let mut usages = String::new();
    for k in [8u64, 32] {
        let u = land_batch(k as usize).await;
        measured.push(("meta calls", k, u.meta_calls()));
        measured.push(("blob calls", k, u.blob_calls()));
        measured.push((
            "land lane in flight",
            0,
            u.lane_in_flight(Lane::Land) as u64,
        ));
        usages.push_str(&format!("k = {k}:\n{u}"));
    }
    budget_check("land batch", &measured, &usages);
}

/// Lands onto a head whose last `k` changesets are the server's copies of
/// other changes (lands that lost their race, as on a busy ref): the first
/// in a new process (nothing cached), then a second in the same process.
/// Neither is a copy of a copy, so the landed-copy walk reads their
/// originals' rows once and no changeset.
async fn land_among_copies(k: usize) -> (Usage, Usage) {
    let (r, blobs, meta) = plain();
    build(&r, &[]).await;
    let old = long_history(&r, 64, 0).await;
    for i in 0..k {
        let file = format!("c/{i}");
        let cs = make(
            &r,
            &[old],
            &[(file, Some(format!("{i}\n")))],
            &format!("c{i}"),
        )
        .await;
        r.land(cs, "main").await.unwrap();
    }
    let e1 = make(&r, &[old], &[("e1".into(), Some("e\n".into()))], "e1").await;
    let e2 = make(&r, &[old], &[("e2".into(), Some("e\n".into()))], "e2").await;
    let (fresh, b) = counted(blobs, meta);
    let mut usage = Vec::new();
    for e in [e1, e2] {
        b.start();
        let answer = fresh.land(e, "main").await.unwrap();
        usage.push(b.stop());
        assert!(matches!(answer, LandResponse::Landed { rebased: true, .. }));
    }
    let warm = usage.pop().unwrap();
    (usage.pop().unwrap(), warm)
}

#[tokio::test]
async fn land_among_copies_budget() {
    let mut measured = Vec::new();
    let mut usages = String::new();
    for k in [8u64, 32, 1024] {
        let (cold, warm) = land_among_copies(k as usize).await;
        if k < 1024 {
            measured.push(("cold meta calls", k, cold.meta_calls()));
            measured.push((
                "cold rebased-origin calls",
                k,
                cold.kind_calls(crate::REBASED_ORIGIN_KIND),
            ));
        } else {
            measured.push(("warm meta calls", 0, warm.meta_calls()));
            measured.push((
                "warm rebased-origin calls",
                0,
                warm.kind_calls(crate::REBASED_ORIGIN_KIND),
            ));
            measured.push((
                "warm changesets read",
                0,
                ["meta.get_changesets", "meta.get_changeset"]
                    .iter()
                    .map(|op| warm.ops.get(op).map_or(0, |t| t.keys))
                    .sum(),
            ));
        }
        usages.push_str(&format!("k = {k}, cold:\n{cold}k = {k}, warm:\n{warm}"));
    }
    budget_check("land among copies", &measured, &usages);
}

/// A squash of a review ref of `h` changesets made on `main`'s head, on a
/// new process, then its land onto `main` moved by one change, which
/// rebases it into a copy with the same row: what each asked of the
/// stores.
async fn squash_and_land(h: usize) -> (Usage, Usage) {
    let (r, blobs, meta) = plain();
    build(&r, &[]).await;
    let base = long_history(&r, 64, 0).await;
    let mut tip = base;
    let mut files = BTreeMap::new();
    for i in 0..h {
        let (path, body) = (format!("s/{i}"), format!("{i}\n"));
        let content = r.put_blob(Bytes::from(body.clone())).await.unwrap();
        files.extend(one_file(&path, content, body.len()));
        tip = make(&r, &[tip], &[(path, Some(body))], &format!("t{i}")).await;
    }
    let other = make(&r, &[base], &[("o".into(), Some("o\n".into()))], "o").await;
    r.land(other, "main").await.unwrap();
    let (fresh, b) = counted(blobs, meta);
    b.start();
    let (s, row) = fresh
        .create_squash(changeset(base, files), tip, None)
        .await
        .unwrap();
    let create = b.stop();
    assert_eq!(row.unwrap().holds.len(), h);
    b.start();
    let landed = fresh.land(s, "main").await.unwrap();
    let land = b.stop();
    assert!(matches!(landed, LandResponse::Landed { rebased: true, .. }));
    (create, land)
}

#[tokio::test]
async fn squash_budget() {
    use leep_core::squash_of::SQUASH_HELD_KIND;
    let mut measured = Vec::new();
    let mut usages = String::new();
    for h in [1u64, 50, 500, 1000] {
        let (create, land) = squash_and_land(h as usize).await;
        // Reads and swaps are both counted per batch of 256 keys.
        let batches = h.div_ceil(256);
        let names = [
            (
                "squash-held swap calls",
                "squash-held reads",
                "single swaps",
                &create,
            ),
            (
                "land squash-held swap calls",
                "land squash-held reads",
                "land single swaps",
                &land,
            ),
        ];
        for (swaps_name, reads_name, singles_name, u) in names {
            let swaps = u.calls("meta.cas_derived_many");
            let singles = u.calls("meta.cas_derived");
            let reads = u.kind_calls(SQUASH_HELD_KIND) - swaps - singles;
            measured.push((swaps_name, batches, swaps));
            measured.push((reads_name, batches, reads));
            measured.push((singles_name, 0, singles));
        }
        if h < 500 {
            usages.push_str(&format!("h = {h}, create:\n{create}h = {h}, land:\n{land}"));
            continue;
        }
        // The most at once, where every round of swaps is full.
        measured.push(("meta in flight", 0, create.meta_in_flight as u64));
        measured.push((
            "land lane in flight",
            0,
            land.lane_in_flight(Lane::Land) as u64,
        ));
        usages.push_str(&format!("h = {h}, create:\n{create}h = {h}, land:\n{land}"));
    }
    budget_check("squash", &measured, &usages);
}

/// `merge_bases` of a branch of three changesets made 2,000 changesets
/// back on the trunk and the trunk's head, on a new process, without and
/// with the `squash-held-complete-v1` marker.
async fn merge_far_behind(marked: bool) -> Usage {
    let (r, blobs, meta) = plain();
    build(&r, &[]).await;
    let old = r.meta().get_ref("main").await.unwrap().unwrap();
    let head = long_history(&r, 2_000, 0).await;
    let mut branch = old;
    for i in 0..3 {
        let file = format!("b/{i}");
        branch = make(&r, &[branch], &[(file, Some(format!("{i}\n")))], "b").await;
    }
    if marked {
        r.index_squash_holds().await.unwrap();
    }
    let (fresh, b) = counted(blobs, meta);
    b.start();
    assert_eq!(fresh.merge_bases(branch, head).await.unwrap(), vec![old]);
    b.stop()
}

#[tokio::test]
async fn merge_far_behind_budget() {
    let before = merge_far_behind(false).await;
    let after = merge_far_behind(true).await;
    budget_check(
        "merge far behind",
        &[
            ("meta calls", 0, after.meta_calls()),
            (
                "meta calls over the unmarked store",
                0,
                after.meta_calls() - before.meta_calls(),
            ),
        ],
        &format!("without the marker:\n{before}with it:\n{after}"),
    );
}

/// `merge_bases` of a branch stacked on the tip of a review ref of `h`
/// changesets and the trunk that took the ref's squash, on a new process
/// of a marked store: the squash's row names `h` changesets that only the
/// branch holds, all of them bases until all but the tip are dropped.
async fn merge_over_squash(h: usize) -> Usage {
    let (r, blobs, meta) = plain();
    build(&r, &[]).await;
    r.index_squash_holds().await.unwrap();
    let base = long_history(&r, 64, 0).await;
    let mut tip = base;
    let mut files = BTreeMap::new();
    for i in 0..h {
        let (path, body) = (format!("s/{i}"), format!("{i}\n"));
        let content = r.put_blob(Bytes::from(body.clone())).await.unwrap();
        files.extend(one_file(&path, content, body.len()));
        tip = make(&r, &[tip], &[(path, Some(body))], &format!("t{i}")).await;
    }
    let (s, _) = r
        .create_squash(changeset(base, files), tip, None)
        .await
        .unwrap();
    let stacked = make(&r, &[tip], &[("x".into(), Some("x\n".into()))], "x").await;
    let (fresh, b) = counted(blobs, meta);
    b.start();
    assert_eq!(fresh.merge_bases(stacked, s).await.unwrap(), vec![tip]);
    b.stop()
}

#[tokio::test]
async fn merge_over_squash_budget() {
    let mut measured = Vec::new();
    let mut usages = String::new();
    for h in [10u64, 999] {
        let u = merge_over_squash(h as usize).await;
        // Counted per batch of 256 ids, the size of every batched read.
        measured.push(("meta calls", h.div_ceil(256), u.meta_calls()));
        usages.push_str(&format!("h = {h}:\n{u}"));
    }
    budget_check("merge over a squash", &measured, &usages);
}

#[tokio::test]
async fn log_budget() {
    let (r, blobs, meta) = plain();
    build(&r, &[]).await;
    let head = long_history(&r, 300, 0).await;
    let (fresh, b) = counted(blobs, meta);
    b.start();
    let entries = fresh.log(head, None, 100).await.unwrap();
    let u = b.stop();
    assert_eq!(entries.len(), 100);
    budget_check(
        "log 100",
        &[
            ("meta calls", 0, u.meta_calls()),
            ("meta in flight", 0, u.meta_in_flight as u64),
        ],
        &u,
    );
}

#[tokio::test]
async fn blame_budget() {
    let mut measured = Vec::new();
    let mut usages = String::new();
    for versions in [8u64, 16] {
        let (u, b) =
            crate::deep_blame_tests::sparse_file_blame(2000, versions as usize, true).await;
        assert_eq!(b.1.len(), versions as usize);
        measured.push(("meta calls", versions, u.meta_calls()));
        measured.push(("meta in flight", versions, u.meta_in_flight as u64));
        usages.push_str(&format!("{versions} versions:\n{u}"));
    }
    budget_check("blame", &measured, &usages);
}

#[tokio::test]
async fn search_budget() {
    let (r, blobs, meta) = plain();
    build(&r, &[]).await;
    let head = r.meta().get_ref("main").await.unwrap().unwrap();
    let mut changes = BTreeMap::new();
    for i in 0..256 {
        let body = Bytes::from(format!("fn f{i}() {{ needle_{} }}\n", i % 7));
        let h = r.put_blob(body.clone()).await.unwrap();
        changes.extend(one_file(&format!("src/m{}/f{i}.rs", i % 16), h, body.len()));
    }
    let tip = r.create_changeset(changeset(head, changes)).await.unwrap();
    let (fresh, b) = counted(blobs, meta);
    b.start();
    let found = fresh
        .search(tip, &SearchQuery::new("needle_3"))
        .await
        .unwrap();
    let u = b.stop();
    assert!(!found.matches.is_empty());
    budget_check(
        "search",
        &[
            ("meta calls", 0, u.meta_calls()),
            ("blob calls", 0, u.blob_calls()),
        ],
        &u,
    );
}

#[tokio::test]
async fn search_warm_budget() {
    let (r, blobs, meta) = plain();
    build(&r, &[]).await;
    let head = r.meta().get_ref("main").await.unwrap().unwrap();
    let mut changes = BTreeMap::new();
    for i in 0..256 {
        let body = Bytes::from(format!("fn f{i}() {{ needle_{} }}\n", i % 7));
        let h = r.put_blob(body.clone()).await.unwrap();
        changes.extend(one_file(&format!("src/m{}/f{i}.rs", i % 16), h, body.len()));
    }
    let tip = r.create_changeset(changeset(head, changes)).await.unwrap();
    r.derive_search(tip).await.unwrap();
    let (fresh, b) = counted(blobs, meta);
    b.start();
    let found = fresh
        .search(tip, &SearchQuery::new("needle_3"))
        .await
        .unwrap();
    let u = b.stop();
    assert!(!found.matches.is_empty());
    assert_eq!(
        found.stats.tree_rows_derived + found.stats.blob_rows_derived,
        0
    );
    budget_check("search warm", &[("meta calls", 0, u.meta_calls())], &u);
}

/// One land's search derivation on a warm process, after a chain of lands
/// each derived as the warmer derives them.
#[tokio::test]
async fn search_land_budget() {
    let (r, blobs, meta) = plain();
    build(&r, &[]).await;
    let head = r.meta().get_ref("main").await.unwrap().unwrap();
    let mut changes = BTreeMap::new();
    for i in 0..256 {
        let body = Bytes::from(format!(
            "fn handler_{i}(x: u32) -> u32 {{\n    // module {} part {}\n    x * {i} + {}\n}}\n",
            i % 16,
            i % 5,
            i * 7919 % 1013
        ));
        let h = r.put_blob(body.clone()).await.unwrap();
        changes.extend(one_file(
            &format!("src/m{}/p{}/f{i}.rs", i % 8, i % 4),
            h,
            body.len(),
        ));
    }
    let mut tip = r.create_changeset(changeset(head, changes)).await.unwrap();
    let (warm, b) = counted(blobs, meta);
    warm.derive_search(tip).await.unwrap();
    let mut body = String::from("fn edited() {}\n");
    for land in 0..7 {
        body.push_str(&format!(
            "let value_{land} = compute_{land}(\"item {land}\");\n"
        ));
        let h = warm.put_blob(Bytes::from(body.clone())).await.unwrap();
        let cs = changeset(tip, one_file("src/m3/p1/f3.rs", h, body.len()));
        tip = warm.create_changeset(cs).await.unwrap();
        if land < 6 {
            warm.derive_search(tip).await.unwrap();
        }
    }
    b.start();
    let report = warm.derive_search(tip).await.unwrap();
    let u = b.stop();
    assert_eq!(report.tree_rows, 4, "root, src, src/m3, src/m3/p1");
    budget_check("search land", &[("meta calls", 0, u.meta_calls())], &u);
}

#[tokio::test]
async fn upload_budget() {
    let (_, blobs, meta) = plain();
    let (r, b) = counted(blobs, meta);
    b.start();
    r.put_blob(Bytes::from_static(b"one blob\n")).await.unwrap();
    let u = b.stop();
    budget_check(
        "upload",
        &[
            ("meta calls", 0, u.meta_calls()),
            ("meta in flight", 0, u.meta_in_flight as u64),
        ],
        &u,
    );
    let many: Vec<Bytes> = (0..16)
        .map(|i| Bytes::from(format!("blob {i}\n")))
        .collect();
    b.start();
    r.put_blobs(many).await.unwrap();
    let u = b.stop();
    budget_check(
        "upload x16",
        &[
            ("meta calls", 0, u.meta_calls()),
            ("blob calls", 0, u.blob_calls()),
        ],
        &u,
    );
}
