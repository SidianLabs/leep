//! The charges of `cache_cost` against malloc's own count: a cache filled
//! with small values holds about its limit, and entries kept by real reads
//! hold about what they are charged. Linux with glibc only, and each check
//! in a process of its own (this test binary again, filtered to it), since
//! `mallinfo2` counts every thread's allocations.

#![cfg(all(target_os = "linux", target_env = "gnu"))]

use std::collections::BTreeMap;
use std::process::Command;
use std::sync::Arc;

use bytes::Bytes;
use leep_core::memory::{MemoryBlobStore, MemoryMetaStore};
use leep_core::{Changeset, ChangesetId, FileChange, FileKind, Hash, RepoPath, TreeNode};

use crate::cache_cost::HeapSize;
use crate::derived::{FilterRow, HistoryEntry, HistoryNode, Level, SkipEntry, StoredHistoryNode};
use crate::history::LogFilter;
use crate::repo::SizedCache;
use crate::search::SearchQuery;
use crate::tree_ops::TreeView;
use crate::Repo;

const CHILD: &str = "LEEP_CACHE_COST_CHILD";

/// Run test `name` of this module again, alone in a process; true in that
/// process, where the caller does the work.
fn in_own_process(name: &str) -> bool {
    if std::env::var_os(CHILD).is_some() {
        return true;
    }
    let out = Command::new(std::env::current_exe().unwrap())
        .args([
            &format!("cache_cost_tests::{name}"),
            "--exact",
            "--nocapture",
            "--test-threads=1",
        ])
        .env(CHILD, "1")
        // mallinfo2 counts the freed chunks glibc's per-thread cache keeps,
        // up to 7 of each size to 1,032 bytes, as in use; without it, it
        // counts what is held.
        .env("GLIBC_TUNABLES", "glibc.malloc.tcache_count=0")
        .output()
        .unwrap();
    let text =
        String::from_utf8_lossy(&out.stdout).into_owned() + &String::from_utf8_lossy(&out.stderr);
    println!("{text}");
    assert!(out.status.success(), "{name} failed in its own process");
    assert!(text.contains("1 passed"), "{name} did not run: {text}");
    false
}

/// Bytes malloc has handed out and not had back, mapped chunks included.
fn in_use() -> isize {
    // SAFETY: mallinfo2 only reads malloc's counters.
    let m = unsafe { libc::mallinfo2() };
    (m.uordblks + m.hblkhd) as isize
}

/// What dropping `cache` gives back, against what it says it holds.
fn real_and_charged<V: HeapSize, const B: usize>(cache: SizedCache<V, B>) -> (isize, usize) {
    let charged = cache.usage("t").bytes;
    let before = in_use();
    drop(cache);
    (before - in_use(), charged)
}

fn ratio((real, charged): (isize, usize)) -> f64 {
    real as f64 / charged as f64
}

const SMALL_LIMIT: usize = 1 << 20;

/// Fill a cache of 1 MiB with ten times that in small values, each built
/// for its own key: it holds no more than its limit by its charges, and
/// about what it is charged. Real over charged is returned.
fn fill<V: HeapSize>(name: &str, make: impl Fn(u32) -> V) -> f64 {
    let cache: SizedCache<V, SMALL_LIMIT> = SizedCache::default();
    let mut i = 0u32;
    let mut charged = 0;
    while charged < 10 * SMALL_LIMIT {
        let v = make(i);
        charged += crate::cache_cost::charge(&v);
        let mut key = [0u8; 32];
        key[..4].copy_from_slice(&i.to_le_bytes());
        cache.insert(Hash(key), Arc::new(v));
        i += 1;
    }
    let entries = cache.usage("t").entries;
    let (real, held) = real_and_charged(cache);
    assert!(held <= SMALL_LIMIT, "{name}: charged {held}");
    let r = ratio((real, held));
    println!(
        "{name}: {entries} entries, {:.0} bytes each, real {real} of {held} charged: {r:.2}",
        real as f64 / entries as f64
    );
    r
}

fn tree_node(i: u32, entries: u32) -> TreeNode {
    let mut n = TreeNode::default();
    for e in 0..entries {
        n.entries.insert(
            format!("file_{i}_{e}.rs"),
            leep_core::TreeEntry::File {
                content: Hash([e as u8; 32]),
                kind: FileKind::Regular,
                size: 100,
            },
        );
    }
    // Decoded, as the caches get them.
    TreeNode::decode(&n.encode()).unwrap()
}

fn history_node(i: u32, entries: u32) -> HistoryNode {
    HistoryNode {
        entries: (0..entries)
            .map(|e| {
                (
                    format!("file_{i}_{e}.rs"),
                    HistoryEntry::Leaf {
                        changed: vec![ChangesetId(Hash([e as u8; 32]))],
                    },
                )
            })
            .collect(),
    }
}

fn changeset(i: u32, files: u32) -> Changeset {
    let cs = Changeset {
        parents: vec![ChangesetId(Hash([1; 32]))],
        author: format!("agent-{i}"),
        timestamp: 1,
        message: format!("change {i}, with a line that says why"),
        changes: (0..files)
            .map(|f| {
                let path = RepoPath::new(format!("src/m{f}/file_{i}.rs")).unwrap();
                (path, FileChange::Delete)
            })
            .collect(),
        extra: BTreeMap::from([("agent.model".into(), "m1".into())]),
    };
    // Decoded, as the stores answer them.
    Changeset::decode(&cs.encode()).unwrap()
}

/// Small values of each cached type, the case the old charges missed most.
#[test]
fn a_cache_of_small_values_holds_about_its_charge() {
    if !in_own_process("a_cache_of_small_values_holds_about_its_charge") {
        return;
    }
    let checks = [
        fill("u8 (the slot alone)", |_| 0u8),
        fill("tree node of 1 entry", |i| tree_node(i, 1)),
        fill("tree node of 3 entries", |i| tree_node(i, 3)),
        fill("changeset of 3 files", |i| changeset(i, 3)),
        fill("changeset of 40 files", |i| changeset(i, 40)),
        fill("tree view of 2 entries", |i| {
            TreeView::parse(Bytes::from(tree_node(i, 2).encode())).unwrap()
        }),
        fill("history node of 1 entry", |i| {
            StoredHistoryNode::Flat(history_node(i, 1))
        }),
        fill("history node of 4 entries", |i| {
            StoredHistoryNode::Flat(history_node(i, 4))
        }),
        fill("history root", |i| crate::derived::NodeRef {
            cs: ChangesetId(Hash([i as u8; 32])),
            part: i,
            idx: 0,
        }),
        fill("filter of 40 bytes", |i| {
            Bytes::copy_from_slice(&[i as u8; 40])
        }),
        fill("skiplist of 8", |i| -> Arc<[SkipEntry]> {
            (0..8)
                .map(|g| SkipEntry {
                    id: ChangesetId(Hash([i as u8; 32])),
                    generation: g,
                })
                .collect()
        }),
        fill("log filter row", |i| FilterRow {
            depth: i as u64,
            last_merge: 0,
            levels: vec![Level::of(vec![1, 2, 3, i as u64])],
            stops: Vec::new(),
        }),
        fill("author name", |i| Some(format!("agent-{i}"))),
        fill("fingerprints of 3", |i| vec![i as u64, 2, 3]),
    ];
    for r in checks {
        assert!((0.8..=1.15).contains(&r), "held {r:.2} of its charge");
    }
}

/// A repository of `dirs` directories of `per_dir` files and `commits`
/// changes of three files each.
async fn repository(
    dirs: usize,
    per_dir: usize,
    commits: usize,
) -> (Repo, ChangesetId, Vec<String>) {
    let repo = Repo::new(
        Arc::new(MemoryBlobStore::new()),
        Arc::new(MemoryMetaStore::new()),
    );
    let paths: Vec<String> = (0..dirs)
        .flat_map(|d| (0..per_dir).map(move |f| format!("src/d{d:03}/file_{f:04}.rs")))
        .collect();
    let file = |i: usize| {
        let repo = repo.clone();
        async move {
            let data = Bytes::from(format!("fn f{i}() {{}}\n"));
            FileChange::Modify {
                content: repo.blobs().put(data.clone()).await.unwrap(),
                kind: FileKind::Regular,
                size: data.len() as u64,
            }
        }
    };
    let mut changes = BTreeMap::new();
    for (i, p) in paths.iter().enumerate() {
        changes.insert(RepoPath::new(p.clone()).unwrap(), file(i).await);
    }
    let mut parents = Vec::new();
    let mut x: u64 = 7;
    for c in 0..=commits {
        let head = repo
            .create_changeset(Changeset {
                parents,
                author: format!("agent{}", c % 7),
                timestamp: 1 + c as i64,
                message: format!("change {c}"),
                changes,
                extra: BTreeMap::new(),
            })
            .await
            .unwrap();
        parents = vec![head];
        changes = BTreeMap::new();
        for k in 0..3 {
            x = x
                .wrapping_mul(6364136223846793005)
                .wrapping_add(1442695040888963407);
            let p = &paths[(x >> 33) as usize % paths.len()];
            changes.insert(
                RepoPath::new(p.clone()).unwrap(),
                file((1 << 20) | (c * 3 + k)).await,
            );
        }
    }
    (repo, parents[0], paths)
}

/// Reads that fill the caches: trees, path history, filtered logs, blame
/// and search.
async fn read_all(repo: &Repo, head: ChangesetId, paths: &[String]) {
    repo.list_files(head, "").await.unwrap();
    let mut stack = vec![repo.root_tree(head).await.unwrap()];
    while let Some(t) = stack.pop() {
        repo.read_tree_view(t).await.unwrap();
        for e in repo.read_tree(t).await.unwrap().entries.into_values() {
            if let leep_core::TreeEntry::Dir { tree } = e {
                stack.push(tree);
            }
        }
    }
    for p in paths {
        repo.last_change(head, p).await.unwrap();
    }
    let by = LogFilter {
        author: Some("agent3".into()),
        ..Default::default()
    };
    for p in paths.iter().step_by(11) {
        let dir = p.rsplit_once('/').unwrap().0;
        repo.log_filtered(head, Some(dir), 30, &by).await.unwrap();
    }
    for p in paths.iter().step_by(13).take(30) {
        repo.blame(head, &RepoPath::new(p.clone()).unwrap())
            .await
            .unwrap();
    }
    repo.derive_search(head).await.unwrap();
    repo.search(head, &SearchQuery::new("fn f1")).await.unwrap();
}

/// The entries `cache` holds that nothing else holds, moved to a cache of
/// their own: what dropping it gives back against its charges. `None` if
/// there are too few to tell.
fn kept<V: HeapSize, const B: usize>(cache: &SizedCache<V, B>) -> Option<(isize, usize, usize)> {
    let entries = cache.entries();
    cache.clear();
    let alone: SizedCache<V, { usize::MAX / 4 }> = SizedCache::default();
    let mut n = 0;
    for (h, v, _) in entries {
        if Arc::strong_count(&v) == 1 {
            alone.insert(h, v);
            n += 1;
        }
    }
    (n >= 20).then(|| {
        let (real, charged) = real_and_charged(alone);
        (real, charged, n)
    })
}

/// Entries real reads keep, in directories of 2, 30 and 1,000 files.
#[test]
fn entries_of_real_reads_hold_about_their_charge() {
    if !in_own_process("entries_of_real_reads_hold_about_their_charge") {
        return;
    }
    let rt = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .unwrap();
    let mut seen = 0;
    let mut off = Vec::new();
    for (shape, dirs, per_dir) in [
        ("2 a dir", 150, 2),
        ("30 a dir", 10, 30),
        ("1,000 a dir", 1, 1000),
    ] {
        let (repo, head, paths) = rt.block_on(repository(dirs, per_dir, 200));
        rt.block_on(read_all(&repo, head, &paths));
        // Not `tree-views`: a view keeps the bytes the store answered,
        // which a memory store shares with its own copy.
        let caches = [
            ("tree-nodes", kept(&repo.nodes)),
            ("history-nodes", kept(&repo.history_rows)),
            ("history-parts", kept(&repo.history_parts)),
            ("history-roots", kept(&repo.history_roots)),
            ("search-filters", kept(&repo.search_trees)),
        ];
        for (name, k) in caches {
            let Some((real, charged, n)) = k else {
                println!("{shape}: {name}: too few entries held by it alone");
                continue;
            };
            let r = ratio((real, charged));
            println!(
                "{shape}: {name}: {n} entries, real {:.0} charged {:.0} each: {r:.2}",
                real as f64 / n as f64,
                charged as f64 / n as f64
            );
            if !(0.8..=1.2).contains(&r) {
                off.push(format!("{shape}: {name} holds {r:.2} of its charge"));
            }
            seen += 1;
        }
    }
    assert!(off.is_empty(), "{off:?}");
    assert!(seen >= 12, "only {seen} caches had entries of their own");
}

/// The caches bounded by entries report an estimate of their bytes: it is
/// about what they hold, filled through a full turn of both generations.
#[test]
fn caches_bounded_by_entries_report_about_their_size() {
    if !in_own_process("caches_bounded_by_entries_report_about_their_size") {
        return;
    }
    let mut off = Vec::new();
    let mut check = |name: &str, real: isize, reported: usize, entries: usize| {
        let r = real as f64 / reported as f64;
        println!(
            "{name}: {entries} entries, real {:.0} reported {:.0} each: {r:.2}",
            real as f64 / entries as f64,
            reported as f64 / entries as f64
        );
        if !(0.8..=1.2).contains(&r) {
            off.push(format!("{name}: {r:.2}"));
        }
    };
    for (limit, n) in [(1 << 14, 3 << 14), (1 << 16, 5 << 15)] {
        let before = in_use();
        let (c, u) = crate::repo::AncestryCache::filled_for_test(limit, n);
        let held = in_use() - before;
        drop(c);
        check("ancestry", held, u.bytes, u.entries);

        let before = in_use();
        let (c, u) = crate::repo::SkiplistCache::filled_for_test(limit / 8, n / 8, 17);
        let held = in_use() - before;
        drop(c);
        check("new-skiplists of 17", held, u.bytes, u.entries);

        let before = in_use();
        let mut origins = crate::lazy_tree::TwoGen::<Hash, ChangesetId>::new(limit);
        let mut depths = crate::lazy_tree::TwoGen::<ChangesetId, u32>::new(limit);
        for i in 0..n {
            let mut k = [0u8; 32];
            k[..8].copy_from_slice(&(i as u64).to_le_bytes());
            origins.insert(Hash(k), ChangesetId(Hash(k)));
        }
        let o = in_use() - before;
        for i in 0..n {
            let mut k = [0u8; 32];
            k[..8].copy_from_slice(&(i as u64).to_le_bytes());
            depths.insert(ChangesetId(Hash(k)), i as u32);
        }
        let d = in_use() - before - o;
        check(
            "unstored-tree origins",
            o,
            origins.len() * crate::cache_cost::ORIGIN_ENTRY_BYTES,
            origins.len(),
        );
        check(
            "unstored-tree depths",
            d,
            depths.len() * crate::cache_cost::DEPTH_ENTRY_BYTES,
            depths.len(),
        );
    }
    assert!(off.is_empty(), "{off:?}");
}

/// The ancestry cache counts what its maps hold, their tables' room
/// included, as it fills, as its maps swap, and as reads move entries from
/// the older map to the newer one (the older keeps its room until it is
/// dropped); and its limit bounds that. The limit is just past where a
/// table doubles (14,336 entries fill 16,384 buckets): counted by entries,
/// each map held a table of twice the room its entries were charged for,
/// and the cache held about 10% more than its limit.
#[test]
fn the_ancestry_cache_counts_the_room_its_maps_keep() {
    if !in_own_process("the_ancestry_cache_counts_the_room_its_maps_keep") {
        return;
    }
    let entries = 14_400;
    let before = in_use();
    let c = crate::repo::AncestryCache::of_entries_for_test(entries);
    let mut off = Vec::new();
    let mut check = |at: &str, c: &crate::repo::AncestryCache| {
        let real = in_use() - before;
        let u = c.usage_for_test();
        let r = real as f64 / u.bytes as f64;
        println!(
            "{at}: {} entries, real {real} reported {} limit {}: {r:.2}",
            u.entries, u.bytes, u.limit_bytes
        );
        if !(0.9..=1.1).contains(&r) {
            off.push(format!("{at}: real over reported {r:.2}"));
        }
        if real as f64 > 1.02 * u.limit_bytes as f64 {
            off.push(format!(
                "{at}: real {real} over the limit {}",
                u.limit_bytes
            ));
        }
    };
    // Filling: the count follows each doubling of the newer table.
    for i in 0..entries {
        c.put_for_test(i);
        if i % 1_000 == 999 {
            check(&format!("filling, {i}"), &c);
        }
    }
    // Past the limit the maps swap; the older is dropped at the next swap.
    for i in entries..4 * entries {
        c.put_for_test(i);
        if i % 4_000 == 3_999 {
            check(&format!("swapping, {i}"), &c);
        }
    }
    // Reads move the older map's entries to the newer one.
    for i in (0..4 * entries).rev() {
        c.read_for_test(i);
        if i % 4_000 == 0 {
            check(&format!("reading, {i}"), &c);
        }
    }
    drop(c);
    assert!(off.is_empty(), "{off:?}");
}
