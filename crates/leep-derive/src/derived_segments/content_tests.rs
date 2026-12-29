//! Family `content-v1` (ADR 0106): the code search rows and their keyframes
//! sealed verbatim, numbered by a walk of the heads' trees, only what
//! retention keeps live, and compared by the set or filter they stand for
//! before a row is deleted.

use std::collections::{BTreeMap, HashSet};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use bytes::Bytes;
use leep_core::memory::{MemoryBlobStore, MemoryMetaStore};
use leep_core::{Changeset, ChangesetId, FileChange, FileKind, Hash, MetaStore, Result};

use super::codec::{
    self, SealRow, SegmentRef, COL_BLOB_KEYFRAME, COL_BLOB_TRIGRAMS, COL_TREE_KEYFRAME,
    COL_TREE_TRIGRAMS, FAMILY_CONTENT,
};
use super::tests::{feature_hook, fresh, pass, settle};
use super::*;
use crate::search::retention::{RetentionOptions, RetentionState};
use crate::search::tests::{commit_files, Files};
use crate::search::trigram::{BlobRow, Bloom, StoredBlob, TreeRow};
use crate::search::{SearchQuery, BLOB_KEYFRAME_KIND, BLOB_KIND, KEYFRAME_KIND, TREE_KIND};
use crate::Repo;

/// `generation`, a kind of family `changeset-v2`.
const GENERATION: &str = <crate::derived::Generation as crate::derived::DerivedKind>::NAME;

/// The kinds of `content-v1`, in column order.
const KINDS: [&str; 4] = [BLOB_KIND, BLOB_KEYFRAME_KIND, TREE_KIND, KEYFRAME_KIND];

fn now() -> i64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap()
        .as_secs() as i64
}

fn repo() -> Repo {
    Repo::new(
        Arc::new(MemoryBlobStore::new()),
        Arc::new(MemoryMetaStore::new()),
    )
}

fn file(body: String) -> (Vec<u8>, FileKind) {
    (body.into_bytes(), FileKind::Regular)
}

/// A base of 20 files in four directories, then `lands` edits alternating
/// between two files on `main`, each derived as the warmer derives it: the
/// rows are whole at the base, patches on keyframes after.
async fn chain(r: &Repo, lands: usize) -> Vec<ChangesetId> {
    let mut files = Files::new();
    for d in 0..4 {
        for f in 0..5 {
            files.insert(
                format!("src/d{d}/f{f}.rs"),
                file(format!("fn d{d}_f{f}() {{ needle_{d}_{f} }}\n").repeat(20)),
            );
        }
    }
    let base = commit_files(r, &[], &files).await;
    r.meta().cas_ref("main", None, Some(base)).await.unwrap();
    r.derive_search(base).await.unwrap();
    let mut ids = vec![base];
    let mut bodies = [
        files["src/d1/f1.rs"].0.clone(),
        files["src/d2/f0.rs"].0.clone(),
    ];
    for i in 0..lands {
        let (path, body) = if i % 2 == 0 {
            ("src/d1/f1.rs", &mut bodies[0])
        } else {
            ("src/d2/f0.rs", &mut bodies[1])
        };
        body.extend(format!("fn v{i}() {{ edit_{i} }}\n").as_bytes());
        let one = Files::from([(path.to_string(), (body.clone(), FileKind::Regular))]);
        let prev = *ids.last().unwrap();
        let id = commit_files(r, &[prev], &one).await;
        r.meta()
            .cas_ref("main", Some(prev), Some(id))
            .await
            .unwrap();
        r.derive_search(id).await.unwrap();
        ids.push(id);
    }
    ids
}

/// Small limits, every family named, retention's window of zero judged
/// after every ref log entry: only the current heads are live.
fn opts(mode: Mode) -> CompactOptions {
    CompactOptions {
        content_keep: Some(Duration::ZERO),
        content_skew: Duration::ZERO,
        content_now: Some(now() + 10),
        ..CompactOptions::small(mode)
    }
}

/// Every row of the family's kinds, from the rows themselves.
async fn rows(r: &Repo) -> BTreeMap<(&'static str, Hash), Bytes> {
    let mut out = BTreeMap::new();
    for kind in KINDS {
        for (k, v) in r
            .row_meta()
            .list_derived(kind, None, usize::MAX)
            .await
            .unwrap()
        {
            out.insert((kind, k), v);
        }
    }
    out
}

/// Keys live `content-v1` segments hold a value of `col` for.
async fn sealed(r: &Repo, col: u8) -> HashSet<Hash> {
    let f = fresh(r);
    f.segments().refresh(&**f.row_meta()).await.unwrap();
    f.segments().family(FAMILY_CONTENT).keys_with(col)
}

/// The live set as a pass of [`opts`] sees it.
async fn live(r: &Repo) -> crate::search::retention::ContentLive {
    r.content_live(Some(Duration::ZERO), Duration::ZERO, now() + 10)
        .await
        .unwrap()
}

/// What searches of `id` find, through a new handle.
async fn answers(r: &Repo, id: ChangesetId) -> Vec<String> {
    let mut out = Vec::new();
    for q in [
        "needle_1_1",
        "needle_2_0",
        "edit_3",
        "edit_",
        "fn d3_f4",
        "not_anywhere_xyz",
    ] {
        let found = fresh(r).search(id, &SearchQuery::new(q)).await.unwrap();
        for m in found.matches {
            out.push(format!("{q} {} {} {}", m.path, m.line_number, m.line));
        }
    }
    out
}

/// Each live segment of `m` with the bytes of its data blob the values
/// `dead` picks take, about, as an expiry counts them.
async fn dead_bytes(
    r: &Repo,
    m: &codec::Manifest,
    dead: &dyn Fn(&Hash, u8) -> bool,
) -> Vec<(SegmentRef, u64)> {
    let mut out = Vec::new();
    for s in &m.live {
        let idx = view::load_index(&**r.blobs(), FAMILY_CONTENT, s)
            .await
            .unwrap()
            .unwrap();
        let bytes = view::get_segment_blob(&**r.blobs(), &s.data)
            .await
            .unwrap()
            .unwrap();
        let data = codec::decode_data(&idx, &s.data, bytes).unwrap();
        let idx = Arc::new(idx);
        let n = Arc::new(compactor::Profile::of(&idx, &data).unwrap())
            .with(&idx)
            .unwrap()
            .values(u64::MAX)
            .filter(|v| dead(&v.key, v.col))
            .map(|v| u64::from(v.bytes))
            .sum();
        out.push((*s, n));
    }
    out
}

/// The family's manifest as stored.
async fn manifest(r: &Repo) -> codec::Manifest {
    let (_, view::ManifestRead::Read(m)) = read_manifest(r, FAMILY_CONTENT).await.unwrap() else {
        panic!("no content-v1 manifest")
    };
    m
}

fn seal_rows(
    rows: &BTreeMap<(&'static str, Hash), Bytes>,
    order: &dyn Fn(&Hash) -> u64,
) -> Vec<SealRow> {
    let mut by_key: BTreeMap<Hash, Vec<(u8, Bytes)>> = BTreeMap::new();
    for ((kind, k), v) in rows {
        let col = codec::family(FAMILY_CONTENT)
            .unwrap()
            .column_of(kind)
            .unwrap();
        by_key.entry(*k).or_default().push((col, v.clone()));
    }
    by_key
        .into_iter()
        .map(|(key, mut values)| {
            values.sort_by_key(|(c, _)| *c);
            SealRow {
                key,
                order: order(&key),
                values,
            }
        })
        .collect()
}

/// Real rows of a head tree (whole rows, patches, keyframes of both kinds)
/// come back from a segment as they went in, and a directory's filter and
/// its files' rows are neighbours in the walk's numbering.
#[tokio::test]
async fn content_segments_round_trip_real_head_trees() {
    let r = repo();
    let ids = chain(&r, 9).await;
    let all = rows(&r).await;
    for kind in KINDS {
        assert!(all.keys().any(|(k, _)| *k == kind), "{kind}");
    }
    assert!(all
        .iter()
        .any(|((k, _), v)| *k == BLOB_KIND
            && matches!(StoredBlob::parse(v), Ok(StoredBlob::Patch(_)))));
    assert!(all
        .iter()
        .any(|((k, _), v)| *k == TREE_KIND && matches!(TreeRow::parse(v), Ok(TreeRow::Patch(_)))));
    let l = live(&r).await;
    let seal = seal_rows(&all, &|k| l.order(k).map_or(1 << 40, u64::from));
    let (enc, bad) = codec::encode(FAMILY_CONTENT, &seal, 3).unwrap();
    assert!(bad.is_empty(), "{bad:?}");
    let idx = codec::decode_index(&enc.index.0, &enc.index.1).unwrap();
    let data = codec::decode_data(&idx, &enc.data.0, enc.data.1.clone()).unwrap();
    let mut back = BTreeMap::new();
    for (k, col, v) in codec::read_all(&idx, &data).unwrap() {
        back.insert((codec::column_kind(FAMILY_CONTENT, col).unwrap(), k), v);
    }
    assert_eq!(back, all);
    // A directory, then its files, in the walk.
    let head = *ids.last().unwrap();
    let root = r.root_tree(head).await.unwrap();
    let src = r.read_tree(root).await.unwrap();
    let leep_core::TreeEntry::Dir { tree: src } = src.entries["src"] else {
        panic!()
    };
    let src = r.read_tree(src).await.unwrap();
    let leep_core::TreeEntry::Dir { tree: d1 } = src.entries["d1"] else {
        panic!()
    };
    let at = l.order(&d1).unwrap();
    let node = r.read_tree(d1).await.unwrap();
    for (i, e) in node.entries.values().enumerate() {
        let leep_core::TreeEntry::File { content, .. } = e else {
            panic!()
        };
        assert_eq!(l.order(content), Some(at + 1 + i as u32));
    }
    assert!(l.live(&d1) && !l.all);
}

/// A value that is not its kind is never sealed: the row stays.
#[test]
fn content_values_that_are_not_their_kind_are_not_sealed() {
    let whole = Bytes::from(BlobRow::Trigrams(vec![1, 2, 3]).encode());
    let cases: [(u8, &[u8]); 6] = [
        (COL_BLOB_TRIGRAMS, b"\x07junk"),
        (COL_BLOB_TRIGRAMS, b"\x01\x80"),
        (COL_BLOB_KEYFRAME, &[0, 1]),
        (COL_TREE_TRIGRAMS, b"\x09"),
        (COL_TREE_KEYFRAME, &[3]),
        (COL_TREE_KEYFRAME, b"\x02\xff\xff\xff\xff\xff"),
    ];
    for (i, (col, v)) in cases.iter().enumerate() {
        let rows = vec![
            SealRow {
                key: Hash([i as u8 + 1; 32]),
                order: 0,
                values: vec![(*col, Bytes::copy_from_slice(v))],
            },
            SealRow {
                key: Hash([0xee; 32]),
                order: 1,
                values: vec![(COL_BLOB_TRIGRAMS, whole.clone())],
            },
        ];
        let (enc, bad) = codec::encode(FAMILY_CONTENT, &rows, 1).unwrap();
        assert_eq!(bad.len(), 1, "case {i}");
        assert_eq!(enc.seg.rows, 2, "case {i}: the key still has its place");
    }
}

/// Fixed rows of every column: their segment bytes never change.
pub(crate) fn golden_content_rows() -> Vec<SealRow> {
    let whole = Bytes::from(BlobRow::Trigrams(vec![1, 70, 4000, 65_000]).encode());
    let mut f = Bloom::default();
    for c in [3, 99, 12_345] {
        f.insert(c);
    }
    let filter = Bytes::from(f.encode_row());
    vec![
        SealRow {
            key: Hash([1; 32]),
            order: 2,
            values: vec![
                (COL_BLOB_TRIGRAMS, whole.clone()),
                (COL_BLOB_KEYFRAME, whole.clone()),
            ],
        },
        SealRow {
            key: Hash([2; 32]),
            order: 0,
            values: vec![
                (COL_TREE_TRIGRAMS, filter.clone()),
                (COL_TREE_KEYFRAME, filter),
            ],
        },
        SealRow {
            key: Hash([3; 32]),
            order: 1,
            values: vec![(COL_TREE_TRIGRAMS, Bytes::from_static(&[3]))],
        },
        SealRow {
            key: Hash([4; 32]),
            order: 3,
            values: vec![(COL_BLOB_TRIGRAMS, Bytes::from_static(&[0, 1]))],
        },
    ]
}

const GOLDEN_CONTENT_INDEX: &str =
    "d8ed2abe1042da3fbe92f04d1858e9eb76e43b1d72e2512d9fdff50f3eba0225";
const GOLDEN_CONTENT_DATA: &str =
    "4c3d92f7102e41722b2009aa0b48375a84a6ae2b98fbe59c4e18fdf22929fdd0";

/// The bytes of a `content-v1` segment are fixed (FORMATS.md), and every
/// flipped bit of either blob is refused.
#[test]
fn content_golden_bytes_and_every_damaged_bit_is_refused() {
    let (enc, bad) = codec::encode(FAMILY_CONTENT, &golden_content_rows(), 11).unwrap();
    assert!(bad.is_empty());
    assert_eq!(
        (enc.index.0.to_string(), enc.data.0.to_string()),
        (
            GOLDEN_CONTENT_INDEX.to_string(),
            GOLDEN_CONTENT_DATA.to_string()
        ),
        "the content-v1 segment bytes changed"
    );
    let (ih, index) = &enc.index;
    let (dh, data) = &enc.data;
    let idx = codec::decode_index(ih, index).unwrap();
    assert_eq!(idx.family, FAMILY_CONTENT);
    for bit in 0..index.len() * 8 {
        let mut d = index.to_vec();
        d[bit / 8] ^= 1 << (bit % 8);
        assert!(codec::decode_index(ih, &d).is_err(), "index bit {bit}");
    }
    for bit in 0..data.len() * 8 {
        let mut d = data.to_vec();
        d[bit / 8] ^= 1 << (bit % 8);
        assert!(
            codec::decode_data(&idx, dh, d.into()).is_err(),
            "data bit {bit}"
        );
    }
    let d = codec::decode_data(&idx, dh, data.clone()).unwrap();
    let back = codec::read_all(&idx, &d).unwrap();
    assert_eq!(back.len(), 6);
}

/// Sealed and retired, the search rows of the head are gone from the rows
/// and every search answers as before; rows retention no longer keeps
/// (superseded versions) are neither sealed nor retired; keyframes all are.
#[tokio::test]
async fn sealed_and_retired_search_answers_as_rows_did() {
    let r = repo();
    let ids = chain(&r, 9).await;
    let head = *ids.last().unwrap();
    let want = answers(&r, head).await;
    let old = answers(&r, ids[3]).await;
    let before = rows(&r).await;
    let log = Arc::new(Mutex::new(Vec::new()));
    let hook = feature_hook(log.clone());
    let mut state = CompactState::default();
    let report = settle(&r, &opts(Mode::Retire), &mut state, Some(&hook)).await;
    assert!(report.retired_rows > 0, "{report:?}");
    assert_eq!(report.mismatched, 0);
    // The profiles keep 8 bytes a value, what retention keeps 36 a node.
    let mut values = 0;
    for col in [
        COL_BLOB_TRIGRAMS,
        COL_BLOB_KEYFRAME,
        COL_TREE_TRIGRAMS,
        COL_TREE_KEYFRAME,
    ] {
        values += sealed(&r, col).await.len() as u64;
    }
    let last = pass(&r, &opts(Mode::Retire), &mut state, Some(&hook)).await;
    let (kept, bytes) = state.kept_content();
    assert!(values > 0 && kept > 0, "{values} {kept}");
    assert!(bytes >= 36 * kept, "{bytes} bytes for {kept}");
    assert!(last.state_bytes >= 8 * values + bytes, "{last:?}");
    assert!(log.lock().unwrap().contains(&FEATURE_3), "{log:?}");
    let l = live(&r).await;
    let after = rows(&r).await;
    for (kind, k) in before.keys() {
        let kept = after.contains_key(&(*kind, *k));
        match *kind {
            BLOB_KEYFRAME_KIND | KEYFRAME_KIND => assert!(!kept, "{kind} {k}"),
            _ => assert_eq!(kept, !l.live(k), "{kind} {k}"),
        }
    }
    assert!(
        after.keys().any(|(k, _)| *k == BLOB_KIND),
        "superseded rows stay rows"
    );
    for col in [COL_BLOB_TRIGRAMS, COL_TREE_TRIGRAMS] {
        assert!(sealed(&r, col).await.iter().all(|k| l.live(k)));
    }
    assert_eq!(answers(&r, head).await, want);
    assert_eq!(answers(&r, ids[3]).await, old);
    // The head derives nothing: every row it needs is sealed.
    let f = fresh(&r);
    let derived = f.derive_search(head).await.unwrap();
    assert_eq!((derived.blob_rows, derived.tree_rows), (0, 0));
    assert_eq!(rows(&r).await, after);
}

/// As the heads move on, merges leave out the blob rows retention no
/// longer keeps, and no live segment is left a third dead; keyframes and
/// directory filters stay (a stored filter means its subtree's are).
#[tokio::test]
async fn merges_leave_dead_keys_out_and_rewrite_mostly_dead_segments() {
    let r = repo();
    let ids = chain(&r, 2).await;
    let mut st = CompactState::default();
    let o = CompactOptions {
        fanout: 64,
        ..opts(Mode::Build)
    };
    settle(&r, &o, &mut st, None).await;
    let first = sealed(&r, COL_BLOB_TRIGRAMS).await;
    let keyframes = sealed(&r, COL_BLOB_KEYFRAME).await;
    let trees = sealed(&r, COL_TREE_TRIGRAMS).await;
    assert!(!first.is_empty() && !keyframes.is_empty() && !trees.is_empty());
    // Many more lands: the first segments' versions of the two files and
    // the directories above them go dead.
    let mut files = Files::new();
    let mut prev = *ids.last().unwrap();
    for i in 0..12 {
        for d in 0..4 {
            files.insert(
                format!("src/d{d}/f{}.rs", i % 5),
                file(format!("fn later_{i}_{d}() {{}}\n").repeat(10)),
            );
        }
        let id = commit_files(&r, &[prev], &files).await;
        r.meta()
            .cas_ref("main", Some(prev), Some(id))
            .await
            .unwrap();
        r.derive_search(id).await.unwrap();
        prev = id;
        files.clear();
    }
    let want = answers(&r, prev).await;
    let o = CompactOptions {
        content_now: Some(now() + 10),
        ..o
    };
    let report = settle(&r, &o, &mut st, None).await;
    assert!(report.merges > 0, "{report:?}");
    let l = live(&r).await;
    let (_, view::ManifestRead::Read(m)) = read_manifest(&r, FAMILY_CONTENT).await.unwrap() else {
        panic!()
    };
    for (s, dead) in dead_bytes(&r, &m, &|k, col| col == COL_BLOB_TRIGRAMS && !l.live(k)).await {
        assert!(
            dead * 3 < u64::from(s.data_len),
            "segment {} is {dead} of {} bytes dead",
            s.index,
            s.data_len
        );
    }
    let now_sealed = sealed(&r, COL_BLOB_TRIGRAMS).await;
    assert!(
        first.iter().any(|k| !l.live(k) && !now_sealed.contains(k)),
        "a dead key was left out"
    );
    assert!(keyframes.is_subset(&sealed(&r, COL_BLOB_KEYFRAME).await));
    assert!(trees.iter().any(|k| !l.live(k)), "a directory filter died");
    assert!(trees.is_subset(&sealed(&r, COL_TREE_TRIGRAMS).await));
    assert_eq!(answers(&r, prev).await, want);
}

/// The values of columns `repair drop` cleared count as dead, also with
/// nothing else dead: a segment they fill a third of is written again
/// without them.
#[tokio::test]
async fn a_segment_cleared_columns_fill_is_rewritten() {
    let r = repo();
    chain(&r, 9).await;
    let mut st = CompactState::default();
    let hook = feature_hook(Arc::default());
    let o = CompactOptions {
        fanout: 64,
        content_expire_after: None,
        ..opts(Mode::Retire)
    };
    settle(&r, &o, &mut st, Some(&hook)).await;
    let cols = [COL_TREE_TRIGRAMS, COL_TREE_KEYFRAME];
    let lease = acquire_for(&r, "test").await.unwrap();
    drop_columns(&r, &lease, FAMILY_CONTENT, &cols)
        .await
        .unwrap();
    crate::gc_lease::release(lease, Ok(())).await.unwrap();
    let filled = async || {
        let m = manifest(&r).await;
        let cleared = dead_bytes(&r, &m, &|_, col| cols.contains(&col)).await;
        let full = |(s, n): &&(SegmentRef, u64)| {
            !s.has(COL_TREE_TRIGRAMS) && n * 3 >= u64::from(s.data_len)
        };
        cleared.iter().filter(full).count()
    };
    let blobs = sealed(&r, COL_BLOB_TRIGRAMS).await;
    assert!(filled().await > 0);
    settle(&r, &o, &mut st, Some(&hook)).await;
    assert_eq!(filled().await, 0);
    assert_eq!(sealed(&r, COL_BLOB_TRIGRAMS).await, blobs);
}

/// A segment whose dead values are under a third of its bytes is
/// rewritten by the age rule only once they stayed over the floor for
/// `content_expire_after`, never with the rule off, and the rewrite drops
/// exactly the dead blob rows (ADR 0109).
#[tokio::test]
async fn the_age_rule_rewrites_a_segment_dead_for_long_enough() {
    let r = repo();
    let ids = chain(&r, 0).await;
    let mut st = CompactState::default();
    // The base's 26 keys fill more than half a segment, so no merge takes
    // it: only an expiry rewrites it.
    let o = CompactOptions {
        content_max_rows: 32,
        content_expire_after: None,
        content_expire_floor: 1,
        ..opts(Mode::Build)
    };
    settle(&r, &o, &mut st, None).await;
    let before = manifest(&r).await;
    // Four of the twenty files change: their whole rows go dead, a small
    // share of the segment.
    let mut files = Files::new();
    for path in [
        "src/d0/f0.rs",
        "src/d1/f2.rs",
        "src/d2/f3.rs",
        "src/d3/f4.rs",
    ] {
        files.insert(path.to_string(), file("fn changed() {}\n".repeat(3)));
    }
    let id = commit_files(&r, &[ids[0]], &files).await;
    r.meta()
        .cas_ref("main", Some(ids[0]), Some(id))
        .await
        .unwrap();
    r.derive_search(id).await.unwrap();
    let want = answers(&r, id).await;
    let o = CompactOptions {
        content_now: Some(now() + 10),
        ..o
    };
    let l = live(&r).await;
    let shares = dead_bytes(&r, &before, &|k, col| {
        col == COL_BLOB_TRIGRAMS && !l.live(k)
    })
    .await;
    let (old, dead) = shares
        .iter()
        .copied()
        .max_by_key(|(_, d)| *d)
        .expect("a segment");
    let len = u64::from(old.data_len);
    assert!(
        dead * 20 >= len && dead * 3 < len,
        "the setup needs 5% to a third dead: {dead} of {len}"
    );
    // Off: the third rule alone, which this segment does not meet.
    let p = settle(&r, &o, &mut st, None).await;
    assert_eq!(p.expired, 0, "{p:?}");
    assert!(p.dead_bytes >= dead, "{p:?}");
    assert!(manifest(&r).await.live.contains(&old));
    // On: the first pass starts the clock, a later one past the age
    // rewrites it.
    let o = CompactOptions {
        content_expire_after: Some(Duration::from_millis(300)),
        ..o
    };
    let p = pass(&r, &o, &mut st, None).await;
    assert_eq!(p.expired, 0, "{p:?}");
    assert!(manifest(&r).await.live.contains(&old));
    tokio::time::sleep(Duration::from_millis(350)).await;
    let p = pass(&r, &o, &mut st, None).await;
    assert_eq!(p.expired, 1, "{p:?}");
    let after = manifest(&r).await;
    assert!(!after.live.contains(&old));
    assert!(after.retired.contains(&old.data));
    let l = live(&r).await;
    for (_, dead) in dead_bytes(&r, &after, &|k, col| col == COL_BLOB_TRIGRAMS && !l.live(k)).await
    {
        assert_eq!(dead, 0);
    }
    let p = settle(&r, &o, &mut st, None).await;
    assert_eq!((p.expired, p.dead_bytes), (0, 0), "{p:?}");
    assert_eq!(answers(&r, id).await, want);
}

/// Passes further apart than `failing_gap` (another server held the
/// lease, or none ran) start the age clocks again: a segment the age rule
/// would rewrite by now is not, and the reset is counted.
#[tokio::test(start_paused = true)]
async fn a_gap_between_passes_starts_the_age_clock_again() {
    let r = repo();
    let ids = chain(&r, 0).await;
    let mut st = CompactState::default();
    // The base's 26 keys fill more than half a segment, so no merge takes
    // it: only an expiry rewrites it.
    let o = CompactOptions {
        content_max_rows: 32,
        content_expire_after: None,
        content_expire_floor: 1,
        ..opts(Mode::Build)
    };
    settle(&r, &o, &mut st, None).await;
    let before = manifest(&r).await;
    // Four of the twenty files change: their whole rows go dead, a small
    // share of the segment.
    let mut files = Files::new();
    for path in [
        "src/d0/f0.rs",
        "src/d1/f2.rs",
        "src/d2/f3.rs",
        "src/d3/f4.rs",
    ] {
        files.insert(path.to_string(), file("fn changed() {}\n".repeat(3)));
    }
    let id = commit_files(&r, &[ids[0]], &files).await;
    r.meta()
        .cas_ref("main", Some(ids[0]), Some(id))
        .await
        .unwrap();
    r.derive_search(id).await.unwrap();
    let want = answers(&r, id).await;
    let o = CompactOptions {
        content_now: Some(now() + 10),
        ..o
    };
    let l = live(&r).await;
    let shares = dead_bytes(&r, &before, &|k, col| {
        col == COL_BLOB_TRIGRAMS && !l.live(k)
    })
    .await;
    let (old, dead) = shares
        .iter()
        .copied()
        .max_by_key(|(_, d)| *d)
        .expect("a segment");
    let len = u64::from(old.data_len);
    assert!(
        dead * 20 >= len && dead * 3 < len,
        "the setup needs 5% to a third dead: {dead} of {len}"
    );
    // Off: the third rule alone, which this segment does not meet.
    let p = settle(&r, &o, &mut st, None).await;
    assert_eq!(p.expired, 0, "{p:?}");
    assert!(p.dead_bytes >= dead, "{p:?}");
    assert!(manifest(&r).await.live.contains(&old));
    let gappy = CompactOptions {
        content_expire_after: Some(Duration::from_millis(300)),
        failing_gap: Duration::from_millis(100),
        ..o
    };
    let p = pass(&r, &gappy, &mut st, None).await;
    assert_eq!(p.expired, 0, "{p:?}");
    tokio::time::sleep(Duration::from_millis(350)).await;
    // Without the gap rule this pass would rewrite it: the clock started a
    // pass ago, an age before.
    let p = pass(&r, &gappy, &mut st, None).await;
    assert_eq!((p.expired, p.age_clocks_reset), (0, 1), "{p:?}");
    let _ = want;
}

/// Commit deleting `paths` on `main` after `prev`, derived.
async fn delete_files(r: &Repo, prev: ChangesetId, paths: &[String]) -> ChangesetId {
    let changes = paths
        .iter()
        .map(|p| {
            (
                leep_core::RepoPath::new(p.as_str()).unwrap(),
                FileChange::Delete,
            )
        })
        .collect();
    let id = r
        .create_changeset(Changeset {
            parents: vec![prev],
            author: "t".into(),
            timestamp: 1,
            message: "delete".into(),
            changes,
            extra: BTreeMap::new(),
        })
        .await
        .unwrap();
    r.meta()
        .cas_ref("main", Some(prev), Some(id))
        .await
        .unwrap();
    r.derive_search(id).await.unwrap();
    id
}

/// Each sealed patch of the family names a keyframe a live segment holds.
async fn patches_resolve(r: &Repo) {
    let f = fresh(r);
    let blob_kf = sealed(r, COL_BLOB_KEYFRAME).await;
    let tree_kf = sealed(r, COL_TREE_KEYFRAME).await;
    for k in sealed(r, COL_BLOB_TRIGRAMS).await {
        if let Some(v) = f.meta().get_derived(BLOB_KIND, &k).await.unwrap() {
            if let Some(b) = StoredBlob::parse(&v).ok().and_then(|s| s.base()) {
                assert!(blob_kf.contains(&b), "blob {k} patches on a lost keyframe");
            }
        }
    }
    for k in sealed(r, COL_TREE_TRIGRAMS).await {
        if let Some(v) = f.meta().get_derived(TREE_KIND, &k).await.unwrap() {
            if let Ok(TreeRow::Patch(p)) = TreeRow::parse(&v) {
                assert!(
                    tree_kf.contains(&p.base),
                    "tree {k} patches on a lost keyframe"
                );
            }
        }
    }
}

/// No segment holds unnamed blob keyframes (all of `kf` but `named`) of
/// 5% of its bytes or more: the age rule would have rewritten it.
async fn unnamed_under_floor(r: &Repo, kf: &HashSet<Hash>, named: Hash) {
    let m = manifest(r).await;
    for (s, n) in dead_bytes(r, &m, &|k, col| {
        col == COL_BLOB_KEYFRAME && kf.contains(k) && *k != named
    })
    .await
    {
        assert!(n * 20 < u64::from(s.data_len), "{n} of {}", s.data_len);
    }
}

/// A keyframe stays sealed while a kept patch (in a segment or a row) or a
/// row of its own names it, and is left out one delay after the last one
/// went, counted from a pass after it went: not by the rewrite that drops
/// its patches (ADR 0109). Unnamed keyframes are dead bytes to the age
/// rule: under 5% of a segment they stay until more of it dies.
#[tokio::test]
async fn a_keyframe_is_dropped_a_delay_after_its_last_patch() {
    let r = repo();
    let ids = chain(&r, 9).await;
    let mut st = CompactState::default();
    let hook = feature_hook(Arc::default());
    // Small segments: a keyframe is over 5% of the one holding it.
    let o = CompactOptions {
        content_max_rows: 6,
        content_expire_after: Some(Duration::from_millis(300)),
        content_expire_floor: 1,
        ..opts(Mode::Retire)
    };
    settle(&r, &o, &mut st, Some(&hook)).await;
    let blob_kf = sealed(&r, COL_BLOB_KEYFRAME).await;
    let tree_kf = sealed(&r, COL_TREE_KEYFRAME).await;
    assert!(!blob_kf.is_empty() && !tree_kf.is_empty());
    // Patches of the two edited files' versions, before they go.
    let all_rows = {
        let f = fresh(&r);
        let mut out = Vec::new();
        for k in sealed(&r, COL_BLOB_TRIGRAMS).await {
            let v = f.meta().get_derived(BLOB_KIND, &k).await.unwrap().unwrap();
            if let Ok(StoredBlob::Patch(_)) = StoredBlob::parse(&v) {
                out.push((k, v));
            }
        }
        out
    };
    assert!(!all_rows.is_empty());
    // The directories of the edited files go: every blob patch, and the
    // two directories' filters, are dead.
    let gone: Vec<String> = (0..5)
        .flat_map(|f| [format!("src/d1/f{f}.rs"), format!("src/d2/f{f}.rs")])
        .collect();
    let head = delete_files(&r, *ids.last().unwrap(), &gone).await;
    let want = answers(&r, head).await;
    let o = CompactOptions {
        mode: Mode::Build,
        content_now: Some(now() + 10),
        ..o
    };
    // Retention deletes the dead blob rows.
    let l = live(&r).await;
    let dead: Vec<Hash> = rows(&r)
        .await
        .keys()
        .filter(|(kind, k)| *kind == BLOB_KIND && !l.live(k))
        .map(|(_, k)| *k)
        .collect();
    r.row_meta()
        .delete_derived_keys(&[BLOB_KIND], &dead)
        .await
        .unwrap();
    // A dead patch written again as a row names its keyframe; from here
    // on in `build`, so no pass retires it against a segment value.
    let (kept, kept_row) = all_rows[0].clone();
    let kept_base = StoredBlob::parse(&kept_row).unwrap().base().unwrap();
    r.row_meta()
        .put_derived(BLOB_KIND, &kept, kept_row)
        .await
        .unwrap();
    let p = settle(&r, &o, &mut st, Some(&hook)).await;
    assert!(p.merges + p.expired > 0, "{p:?}");
    // No rewrite drops a keyframe the pass it finds it unnamed.
    assert_eq!(sealed(&r, COL_BLOB_KEYFRAME).await, blob_kf);
    assert_eq!(sealed(&r, COL_TREE_KEYFRAME).await, tree_kf);
    // A delay on, the age rule has left every dead patch out ...
    tokio::time::sleep(Duration::from_millis(350)).await;
    settle(&r, &o, &mut st, Some(&hook)).await;
    assert!(
        sealed(&r, COL_BLOB_TRIGRAMS)
            .await
            .iter()
            .all(|k| all_rows.iter().all(|(d, _)| d != k)),
        "the dead patches were left out"
    );
    // ... and another on, the keyframes they named.
    tokio::time::sleep(Duration::from_millis(350)).await;
    settle(&r, &o, &mut st, Some(&hook)).await;
    let blob_after = sealed(&r, COL_BLOB_KEYFRAME).await;
    let tree_after = sealed(&r, COL_TREE_KEYFRAME).await;
    assert!(blob_after.contains(&kept_base), "a row names it");
    assert!(blob_after.len() < blob_kf.len(), "unnamed keyframes went");
    unnamed_under_floor(&r, &blob_after, kept_base).await;
    // The dead directories' filters go root first, and the keyframes they
    // named after them.
    assert!(tree_after.is_subset(&tree_kf));
    patches_resolve(&r).await;
    assert_eq!(answers(&r, head).await, want);
    // Once the row goes, its keyframe is unnamed again, and a delay on is
    // dead to the expiry rules: no segment keeps unnamed keyframes over the
    // floor.
    r.row_meta()
        .delete_derived_keys(&[BLOB_KIND], &[kept])
        .await
        .unwrap();
    tokio::time::sleep(Duration::from_millis(350)).await;
    settle(&r, &o, &mut st, Some(&hook)).await;
    let blob_last = sealed(&r, COL_BLOB_KEYFRAME).await;
    assert!(blob_last.is_subset(&blob_after));
    unnamed_under_floor(&r, &blob_last, Hash::of_blob(b"none")).await;
    // Nothing more to do.
    let again = settle(&r, &o, &mut st, Some(&hook)).await;
    assert_eq!(
        (again.sealed_segments, again.merges, again.expired),
        (0, 0, 0),
        "{again:?}"
    );
    patches_resolve(&r).await;
    assert_eq!(answers(&r, head).await, want);
}

/// Every keyframe a live segment's patch stands on is itself in a live
/// segment, so every sealed patch resolves.
async fn named_keyframes_are_sealed(r: &Repo) {
    let named = |rows: Vec<Option<Hash>>| rows.into_iter().flatten().collect::<Vec<_>>();
    let f = fresh(r);
    let mut bases = [Vec::new(), Vec::new()];
    for (i, (col, kind)) in [
        (COL_BLOB_TRIGRAMS, BLOB_KIND),
        (COL_TREE_TRIGRAMS, TREE_KIND),
    ]
    .into_iter()
    .enumerate()
    {
        let mut got = Vec::new();
        for k in sealed(r, col).await {
            let v = f
                .meta()
                .get_derived(kind, &k)
                .await
                .unwrap()
                .expect("sealed");
            let column = codec::family(FAMILY_CONTENT).unwrap().column(col).unwrap();
            got.push(column.equal.base(&v));
        }
        bases[i] = named(got);
    }
    let [blob, tree] = bases;
    assert!(!blob.is_empty() && !tree.is_empty(), "no patch to check");
    let kf = sealed(r, COL_BLOB_KEYFRAME).await;
    assert!(blob.iter().all(|b| kf.contains(b)));
    let kf = sealed(r, COL_TREE_KEYFRAME).await;
    assert!(tree.iter().all(|b| kf.contains(b)));
    patches_resolve(r).await;
}

/// A segment's profile holds no keys, so it is read only with the index it
/// was measured with: with that, it gives what the segment holds, value by
/// value; with the index of another segment of the very same rows, nothing.
#[tokio::test]
async fn a_profile_is_read_only_with_its_own_index() {
    let r = repo();
    chain(&r, 9).await;
    let rows = rows(&r).await;
    let up = |k: &Hash| u64::from(k.0[0]);
    let down = |k: &Hash| u64::from(255 - k.0[0]);
    let encoded = |order: &dyn Fn(&Hash) -> u64, nonce| {
        let (enc, bad) = codec::encode(FAMILY_CONTENT, &seal_rows(&rows, order), nonce).unwrap();
        assert!(bad.is_empty());
        let idx = codec::decode_index(&enc.index.0, &enc.index.1).unwrap();
        let data = codec::decode_data(&idx, &enc.data.0, enc.data.1.clone()).unwrap();
        (Arc::new(idx), data)
    };
    let segs = [encoded(&up, 1), encoded(&down, 2), encoded(&up, 3)];
    let fam = codec::family(FAMILY_CONTENT).unwrap();
    for (i, (idx, data)) in segs.iter().enumerate() {
        let p = Arc::new(compactor::Profile::of(idx, data).unwrap());
        for (j, (other, _)) in segs.iter().enumerate() {
            assert_eq!(p.with(other).is_some(), i == j, "{i} {j}");
        }
        let p = p.with(idx).unwrap();
        let of = |mask| -> Vec<_> {
            let values = p.values(mask);
            values.map(|v| (v.key, v.col, v.bytes, v.base)).collect()
        };
        let got = of(u64::MAX);
        let want: Vec<_> = codec::read_all_sized(idx, data)
            .unwrap()
            .into_iter()
            .map(|(key, col, v, bytes)| {
                let kf = match col {
                    COL_BLOB_TRIGRAMS => Some(COL_BLOB_KEYFRAME),
                    COL_TREE_TRIGRAMS => Some(COL_TREE_KEYFRAME),
                    _ => None,
                };
                let base = kf.and_then(|c| Some((c, fam.column(col)?.equal.base(&v)?)));
                (key, col, bytes, base)
            })
            .collect();
        assert_eq!(got.len(), rows.len());
        assert!(want.iter().any(|w| w.3.is_some()), "no patch among them");
        assert_eq!(got, want);
        // Some columns only: the same without the others.
        for mask in 0..2u64 << fam.columns.len() {
            let some = want.iter().filter(|w| mask & (1 << w.1) != 0);
            assert_eq!(of(mask), some.copied().collect::<Vec<_>>(), "{mask:b}");
        }
    }
}

/// Were a segment ever to hold another's profile between passes, it is
/// measured again, not read against the wrong keys: no keyframe a patch
/// stands on goes, and what a pass keeps is of the live segments.
#[tokio::test]
async fn a_profile_of_another_segment_is_never_used() {
    let r = repo();
    let ids = chain(&r, 9).await;
    let mut st = CompactState::default();
    let hook = feature_hook(Arc::default());
    let o = CompactOptions {
        content_max_rows: 6,
        content_expire_after: Some(Duration::from_millis(5)),
        content_expire_floor: 1,
        ..opts(Mode::Retire)
    };
    settle(&r, &o, &mut st, Some(&hook)).await;
    let head = *ids.last().unwrap();
    let want = answers(&r, head).await;
    named_keyframes_are_sealed(&r).await;
    for _ in 0..6 {
        assert!(st.mix_up_profiles() > 2);
        tokio::time::sleep(Duration::from_millis(10)).await;
        pass(&r, &o, &mut st, Some(&hook)).await;
        let (ok, held) = st.profiles_match(&manifest(&r).await.live);
        assert!(ok && held > 2, "{ok} {held}");
        named_keyframes_are_sealed(&r).await;
        assert_eq!(answers(&r, head).await, want);
    }
}

/// While a segment's index cannot be loaded nothing is judged dead by it:
/// not the segment, no keyframe (its patches may stand on any), and, when it
/// may hold directory filters, no filter. With what the passes before knew
/// of it, and in a process that just started; whether the read fails or the
/// store has no such blob for a moment. Once it loads, what is dead goes.
#[tokio::test]
async fn nothing_goes_while_a_segment_index_is_not_loaded() {
    let flaky = Arc::new(super::tests::Flaky {
        inner: Arc::new(MemoryBlobStore::new()),
        failing: Mutex::default(),
    });
    let r = Repo::new(flaky.clone(), Arc::new(MemoryMetaStore::new()));
    let ids = chain(&r, 9).await;
    let mut st = CompactState::default();
    let hook = feature_hook(Arc::default());
    let o = CompactOptions {
        content_max_rows: 6,
        content_expire_after: None,
        content_expire_floor: 1,
        drop_failing_after: Some(Duration::from_secs(3600)),
        ..opts(Mode::Retire)
    };
    settle(&r, &o, &mut st, Some(&hook)).await;
    // Both edited directories go: patches, filters and keyframes die.
    let gone: Vec<String> = (0..5)
        .flat_map(|f| [format!("src/d1/f{f}.rs"), format!("src/d2/f{f}.rs")])
        .collect();
    let head = delete_files(&r, *ids.last().unwrap(), &gone).await;
    let want = answers(&r, head).await;
    let o = CompactOptions {
        content_expire_after: Some(Duration::from_millis(5)),
        content_now: Some(now() + 10),
        ..o
    };
    // Retention deletes the dead blob rows, which name keyframes too.
    let l = live(&r).await;
    let dead: Vec<Hash> = rows(&r)
        .await
        .keys()
        .filter(|(kind, k)| *kind == BLOB_KIND && !l.live(k))
        .map(|(_, k)| *k)
        .collect();
    r.row_meta()
        .delete_derived_keys(&[BLOB_KIND], &dead)
        .await
        .unwrap();
    let blob_kf = sealed(&r, COL_BLOB_KEYFRAME).await;
    let tree_kf = sealed(&r, COL_TREE_KEYFRAME).await;
    let filters = sealed(&r, COL_TREE_TRIGRAMS).await;
    // Those with filters first: with any other, the dead filters may go, and
    // a segment that held them is written again. So each round takes the
    // segments live when it starts.
    let ways = [(false, false), (false, true), (true, false), (true, true)];
    let rounds = [true, false].map(|holds| ways.map(|w| (holds, w)));
    for (holds_filters, (started, missing)) in rounds.into_iter().flatten() {
        let round: Vec<SegmentRef> = manifest(&r)
            .await
            .live
            .into_iter()
            .filter(|s| s.has(COL_TREE_TRIGRAMS) == holds_filters)
            .collect();
        let mut tried = 0;
        for s in round {
            if !manifest(&r).await.live.contains(&s) {
                continue;
            }
            tried += 1;
            let index = r.blobs().get(&s.index).await.unwrap().unwrap();
            if missing {
                r.blobs().delete(&s.index).await.unwrap();
            } else {
                flaky.failing.lock().unwrap().insert(s.index);
            }
            let mut new = CompactState::default();
            // A segment missing in two passes in a row is dropped.
            for _ in 0..if missing { 1 } else { 3 } {
                tokio::time::sleep(Duration::from_millis(10)).await;
                // A handle that holds no index from before.
                let f = fresh(&r);
                let st = if started { &mut new } else { &mut st };
                let p = pass(&f, &o, st, Some(&hook)).await;
                assert_eq!((p.failing > 0, p.dropped), (!missing, 0), "{p:?}");
                if holds_filters {
                    let gone = (p.filter_values_expired, p.filter_rows_expired);
                    assert_eq!(gone, (0, 0), "{p:?}");
                }
            }
            flaky.failing.lock().unwrap().clear();
            r.blobs().put_with_hash(s.index, index).await.unwrap();
            assert!(manifest(&r).await.live.contains(&s), "it was dropped");
            assert!(blob_kf.is_subset(&sealed(&r, COL_BLOB_KEYFRAME).await));
            assert!(tree_kf.is_subset(&sealed(&r, COL_TREE_KEYFRAME).await));
            if holds_filters {
                assert!(filters.is_subset(&sealed(&r, COL_TREE_TRIGRAMS).await));
            }
            assert_eq!(answers(&r, head).await, want);
        }
        assert!(tried > 0, "{holds_filters} {started} {missing}");
    }
    for _ in 0..4 {
        tokio::time::sleep(Duration::from_millis(10)).await;
        settle(&r, &o, &mut st, Some(&hook)).await;
    }
    assert!(sealed(&r, COL_BLOB_KEYFRAME).await.len() < blob_kf.len());
    assert!(sealed(&r, COL_TREE_TRIGRAMS).await.len() < filters.len());
    patches_resolve(&r).await;
    assert_eq!(answers(&r, head).await, want);
}

/// Delete the blob rows no head holds, as retention does: they name
/// keyframes too.
async fn drop_dead_blob_rows(r: &Repo) {
    let l = live(r).await;
    let dead: Vec<Hash> = rows(r)
        .await
        .into_keys()
        .filter(|(kind, k)| *kind == BLOB_KIND && !l.live(k))
        .map(|(_, k)| k)
        .collect();
    r.row_meta()
        .delete_derived_keys(&[BLOB_KIND], &dead)
        .await
        .unwrap();
}

/// The keyframe (in column `kf`) of each sealed patch of column `col`, and
/// whether the segment that holds the patch holds it too.
async fn patches_by_segment(r: &Repo, col: u8, kf: u8) -> Vec<(Hash, bool)> {
    let column = codec::family(FAMILY_CONTENT).unwrap().column(col).unwrap();
    let mut out = Vec::new();
    for s in manifest(r).await.live {
        let idx = view::load_index(&**r.blobs(), FAMILY_CONTENT, &s)
            .await
            .unwrap()
            .unwrap();
        let bytes = view::get_segment_blob(&**r.blobs(), &s.data)
            .await
            .unwrap()
            .unwrap();
        let data = codec::decode_data(&idx, &s.data, bytes).unwrap();
        let held: HashSet<Hash> = idx.keys_with(kf).copied().collect();
        for (_, c, v) in codec::read_all(&idx, &data).unwrap() {
            if let Some(b) = column.equal.base(&v).filter(|_| c == col) {
                out.push((b, held.contains(&b)));
            }
        }
    }
    out
}

/// A pass that merges leaves out the keyframes nothing names, and keeps one
/// that only a patch in another segment stands on.
#[tokio::test]
async fn a_merge_keeps_a_keyframe_named_from_another_segment() {
    let r = repo();
    let ids = chain(&r, 9).await;
    let mut st = CompactState::default();
    let hook = feature_hook(Arc::default());
    let o = CompactOptions {
        content_max_rows: 6,
        content_expire_after: Some(Duration::from_millis(5)),
        content_expire_floor: 1,
        ..opts(Mode::Retire)
    };
    settle(&r, &o, &mut st, Some(&hook)).await;
    let before = sealed(&r, COL_BLOB_KEYFRAME).await;
    // One of the two edited directories goes: its keyframes die, those of
    // the other stay named.
    let gone: Vec<String> = (0..5).map(|f| format!("src/d1/f{f}.rs")).collect();
    let head = delete_files(&r, *ids.last().unwrap(), &gone).await;
    let want = answers(&r, head).await;
    drop_dead_blob_rows(&r).await;
    let mut o = CompactOptions {
        content_now: Some(now() + 10),
        ..o
    };
    let mut merged = 0;
    for round in 0..8 {
        tokio::time::sleep(Duration::from_millis(10)).await;
        let apart: Vec<Hash> = patches_by_segment(&r, COL_BLOB_TRIGRAMS, COL_BLOB_KEYFRAME)
            .await
            .into_iter()
            .filter(|(_, beside)| !beside)
            .map(|(b, _)| b)
            .collect();
        // Room to merge, once keyframes have waited out their delay.
        if round == 4 {
            o.content_max_rows = 40;
        }
        let p = pass(&r, &o, &mut st, Some(&hook)).await;
        if p.merges > 0 && !apart.is_empty() {
            merged += 1;
        }
        let kf = sealed(&r, COL_BLOB_KEYFRAME).await;
        assert!(apart.iter().all(|b| kf.contains(b)), "{round}: {p:?}");
        named_keyframes_are_sealed(&r).await;
        assert_eq!(answers(&r, head).await, want);
    }
    assert!(merged > 0, "no merge with a patch apart from its keyframe");
    assert!(sealed(&r, COL_BLOB_KEYFRAME).await.len() < before.len());
}

/// A segment with a value that may be a patch and does not parse, as one a
/// later version sealed could hold: it may stand on any keyframe, so none
/// goes, and the segment is kept as the sound one it is. Without such a
/// value the same passes drop keyframes.
#[tokio::test]
async fn no_keyframe_goes_beside_a_sealed_row_that_does_not_parse() {
    for later in [None, Some(BLOB_KIND), Some(TREE_KIND)] {
        let r = repo();
        let ids = chain(&r, 9).await;
        let gone: Vec<String> = (0..5)
            .flat_map(|f| [format!("src/d1/f{f}.rs"), format!("src/d2/f{f}.rs")])
            .collect();
        let head = *ids.last().unwrap();
        let mut st = CompactState::default();
        let hook = feature_hook(Arc::default());
        let o = CompactOptions {
            content_max_rows: 6,
            content_expire_after: Some(Duration::from_millis(5)),
            content_expire_floor: 1,
            ..opts(Mode::Retire)
        };
        settle(&r, &o, &mut st, Some(&hook)).await;
        let blob_kf = sealed(&r, COL_BLOB_KEYFRAME).await;
        let tree_kf = sealed(&r, COL_TREE_KEYFRAME).await;
        let prev = delete_files(&r, head, &gone).await;
        let new = file("fn new_one() { of_the_head }\n".repeat(20));
        let one = Files::from([("src/d3/new.rs".to_string(), new)]);
        let head = commit_files(&r, &[prev], &one).await;
        r.meta()
            .cas_ref("main", Some(prev), Some(head))
            .await
            .unwrap();
        r.derive_search(head).await.unwrap();
        let o = CompactOptions {
            content_now: Some(now() + 10),
            ..o
        };
        drop_dead_blob_rows(&r).await;
        // A row of the head that no segment holds yet.
        let l = live(&r).await;
        let mut odd = None;
        if let Some(kind) = later {
            let (_, key) = *rows(&r)
                .await
                .keys()
                .find(|(k, h)| *k == kind && l.live(h))
                .expect("a live row to seal");
            let row = Bytes::from_static(&[codec::LATER_ROW, 1, 2, 3]);
            r.row_meta().put_derived(kind, &key, row).await.unwrap();
            odd = Some((kind, key));
        }
        for _ in 0..6 {
            tokio::time::sleep(Duration::from_millis(10)).await;
            let p = settle(&r, &o, &mut st, Some(&hook)).await;
            assert_eq!((p.failing, p.dropped), (0, 0), "{p:?}");
        }
        let blob_now = sealed(&r, COL_BLOB_KEYFRAME).await;
        let tree_now = sealed(&r, COL_TREE_KEYFRAME).await;
        let Some((kind, key)) = odd else {
            assert!(blob_now.len() < blob_kf.len() && tree_now.len() < tree_kf.len());
            continue;
        };
        let col = codec::family(FAMILY_CONTENT)
            .unwrap()
            .column_of(kind)
            .unwrap();
        assert!(sealed(&r, col).await.contains(&key), "it was not sealed");
        assert!(blob_kf.is_subset(&blob_now) && tree_kf.is_subset(&tree_now));
    }
}

/// In `build`, every keyframe keeps its row, so none is left out however
/// long its patches are gone: its row would only be sealed again.
#[tokio::test]
async fn a_keyframe_with_its_own_row_is_kept() {
    let r = repo();
    let ids = chain(&r, 9).await;
    let mut st = CompactState::default();
    let o = CompactOptions {
        content_expire_after: Some(Duration::from_millis(100)),
        content_expire_floor: 1,
        ..opts(Mode::Build)
    };
    settle(&r, &o, &mut st, None).await;
    let blob_kf = sealed(&r, COL_BLOB_KEYFRAME).await;
    let gone: Vec<String> = (0..5)
        .flat_map(|f| [format!("src/d1/f{f}.rs"), format!("src/d2/f{f}.rs")])
        .collect();
    let head = delete_files(&r, *ids.last().unwrap(), &gone).await;
    let o = CompactOptions {
        content_now: Some(now() + 10),
        ..o
    };
    settle(&r, &o, &mut st, None).await;
    tokio::time::sleep(Duration::from_millis(150)).await;
    let p = settle(&r, &o, &mut st, None).await;
    assert!(
        blob_kf.is_subset(&sealed(&r, COL_BLOB_KEYFRAME).await),
        "{p:?}"
    );
    let again = settle(&r, &o, &mut st, None).await;
    assert_eq!((again.sealed_segments, again.merges), (0, 0), "{again:?}");
    patches_resolve(&r).await;
    let _ = answers(&r, head).await;
}

/// Every directory filter stored, as a row or a live segment's value.
async fn stored_filters(r: &Repo) -> HashSet<Hash> {
    let mut out: HashSet<Hash> = r
        .row_meta()
        .list_derived_keys(TREE_KIND, None, usize::MAX)
        .await
        .unwrap()
        .into_iter()
        .collect();
    out.extend(sealed(r, COL_TREE_TRIGRAMS).await);
    out
}

/// A stored filter means its subtree's filters are stored: checked for
/// every stored filter whose tree node is stored.
async fn closure_holds(r: &Repo) {
    let stored = stored_filters(r).await;
    let keys: Vec<Hash> = stored.iter().copied().collect();
    let nodes = r.read_trees_stored(&keys).await.unwrap();
    for (tree, node) in nodes {
        for e in node.entries.values() {
            if let leep_core::TreeEntry::Dir { tree: d } = e {
                assert!(stored.contains(d), "{tree}'s filter over a missing {d}");
            }
        }
    }
}

/// Every directory of `id`'s tree.
async fn dirs_of(r: &Repo, id: ChangesetId) -> Vec<Hash> {
    let mut out = vec![r.root_tree(id).await.unwrap()];
    let mut at = 0;
    while at < out.len() {
        let node = r.read_tree(out[at]).await.unwrap();
        for e in node.entries.values() {
            if let leep_core::TreeEntry::Dir { tree } = e {
                out.push(*tree);
            }
        }
        at += 1;
    }
    out
}

/// A pause hook checking the closure at the expiry's two points.
fn closure_hook(r: &Repo, seen: Arc<Mutex<Vec<&'static str>>>) -> PauseHook {
    let r = r.clone();
    PauseHook(Arc::new(move |at| {
        let r = r.clone();
        let seen = seen.clone();
        Box::pin(async move {
            if at.starts_with("content-v1:expire") {
                closure_holds(&r).await;
                seen.lock().unwrap().push(at);
            }
        })
    }))
}

/// Directory filters no head in the window holds go, rows and segment
/// values alike, a round at most once per `content_expire_after`, and a
/// stored filter still means its subtree's are, at every step (ADR 0109).
/// Searches of the head answer as before, and of an old revision derive
/// what they need again.
#[tokio::test]
async fn dead_directory_filters_go_root_first() {
    let r = repo();
    let ids = chain(&r, 9).await;
    let seen = Arc::new(Mutex::new(Vec::new()));
    let hook = feature_hook(Arc::default());
    let o = CompactOptions {
        content_expire_after: Some(Duration::from_millis(300)),
        content_expire_floor: 1,
        pause: Some(closure_hook(&r, seen.clone())),
        ..opts(Mode::Retire)
    };
    let mut st = CompactState::default();
    settle(&r, &o, &mut st, Some(&hook)).await;
    // The head's filters sealed; then more lands: the sealed ones of the
    // edited directories die in segments, the lands' own as rows.
    let mut prev = *ids.last().unwrap();
    let mut files = Files::new();
    for i in 0..3 {
        files.insert(
            format!("src/d{}/f{i}.rs", i + 1),
            file(format!("fn round_{i}() {{ fresh_{i} }}\n").repeat(5)),
        );
        let id = commit_files(&r, &[prev], &files).await;
        r.meta()
            .cas_ref("main", Some(prev), Some(id))
            .await
            .unwrap();
        r.derive_search(id).await.unwrap();
        prev = id;
        files.clear();
    }
    let head = prev;
    let want = answers(&r, head).await;
    let old = answers(&r, ids[4]).await;
    let o = CompactOptions {
        content_now: Some(now() + 10),
        ..o
    };
    let l = live(&r).await;
    let dead: HashSet<Hash> = stored_filters(&r)
        .await
        .into_iter()
        .filter(|k| !l.live(k))
        .collect();
    let rows_dead = rows(&r)
        .await
        .keys()
        .filter(|(kind, k)| *kind == TREE_KIND && dead.contains(k))
        .count();
    let sealed_dead = sealed(&r, COL_TREE_TRIGRAMS)
        .await
        .iter()
        .filter(|k| dead.contains(k))
        .count();
    assert!(
        rows_dead > 0 && sealed_dead > 0,
        "{rows_dead} {sealed_dead}"
    );
    settle(&r, &o, &mut st, Some(&hook)).await;
    closure_holds(&r).await;
    let mut rows_gone = 0;
    let mut values_gone = 0;
    for _ in 0..3 {
        tokio::time::sleep(Duration::from_millis(350)).await;
        let p = settle(&r, &o, &mut st, Some(&hook)).await;
        rows_gone += p.filter_rows_expired;
        values_gone += p.filter_values_expired;
        closure_holds(&r).await;
    }
    assert!(
        rows_gone > 0 && values_gone > 0,
        "{rows_gone} {values_gone}"
    );
    let left = stored_filters(&r).await;
    assert!(
        left.iter().all(|k| l.live(k)),
        "every dead filter went: {} left",
        left.iter().filter(|k| !l.live(k)).count()
    );
    for d in dirs_of(&r, head).await {
        assert!(left.contains(&d), "the head's {d} stays");
    }
    assert!(seen.lock().unwrap().contains(&"content-v1:expire-stored"));
    assert!(seen
        .lock()
        .unwrap()
        .contains(&"content-v1:expire-rows-deleted"));
    // Nothing more to remove: a later round finds nothing.
    tokio::time::sleep(Duration::from_millis(350)).await;
    let p = settle(&r, &o, &mut st, Some(&hook)).await;
    assert_eq!((p.filter_rows_expired, p.filter_values_expired), (0, 0));
    assert_eq!(answers(&r, head).await, want);
    assert_eq!(answers(&r, ids[4]).await, old);
    closure_holds(&r).await;
}

/// A ref that moves back to an old revision after the row deletes and
/// before the swap: the swap is not made, the segments keep their filters,
/// and retention's backfill derives every filter of the revision the ref
/// now names that the row deletes took (ADR 0109).
#[tokio::test]
async fn no_filter_is_swapped_out_when_the_ref_moves_before_the_swap() {
    let r = repo();
    let ids = chain(&r, 9).await;
    let hook = feature_hook(Arc::default());
    let mut st = CompactState::default();
    let o = CompactOptions {
        content_expire_after: Some(Duration::from_millis(200)),
        content_expire_floor: 1,
        ..opts(Mode::Retire)
    };
    settle(&r, &o, &mut st, Some(&hook)).await;
    // The sealed head dies when two lands follow it, and the first of
    // them when the second does.
    let sealed_head = *ids.last().unwrap();
    let mut prev = sealed_head;
    let mut lands = Vec::new();
    for i in 0..2 {
        let files = Files::from([(
            format!("src/d0/f{i}.rs"),
            file(format!("fn moved_{i}() {{}}\n").repeat(4)),
        )]);
        let id = commit_files(&r, &[prev], &files).await;
        r.meta()
            .cas_ref("main", Some(prev), Some(id))
            .await
            .unwrap();
        r.derive_search(id).await.unwrap();
        lands.push(id);
        prev = id;
    }
    let head = prev;
    // The first land's filters are rows, dead once the second lands.
    let back = lands[0];
    let back_dirs = dirs_of(&r, back).await;
    assert!(rows(&r).await.contains_key(&(TREE_KIND, back_dirs[0])));
    let before = sealed(&r, COL_TREE_TRIGRAMS).await;
    // At the swap's last pause the ref goes back to the sealed head.
    let moved = Arc::new(Mutex::new(false));
    let pause = {
        let r = r.clone();
        let moved = moved.clone();
        PauseHook(Arc::new(move |at| {
            let r = r.clone();
            let moved = moved.clone();
            Box::pin(async move {
                if at == "content-v1:expire-stored" && !*moved.lock().unwrap() {
                    r.meta()
                        .cas_ref("main", Some(head), Some(back))
                        .await
                        .unwrap();
                    *moved.lock().unwrap() = true;
                }
            })
        }))
    };
    let o = CompactOptions {
        content_now: Some(now() + 10),
        pause: Some(pause),
        ..o
    };
    settle(&r, &o, &mut st, Some(&hook)).await;
    tokio::time::sleep(Duration::from_millis(250)).await;
    let p = pass(&r, &o, &mut st, Some(&hook)).await;
    assert!(*moved.lock().unwrap(), "the swap was reached: {p:?}");
    assert!(p.filter_rows_expired > 0, "{p:?}");
    let gone = stored_filters(&r).await;
    assert!(
        back_dirs.iter().any(|d| !gone.contains(d)),
        "the row deletes took filters of the revision the ref now names"
    );
    assert_eq!(p.filter_values_expired, 0, "{p:?}");
    assert!(
        before.is_subset(&sealed(&r, COL_TREE_TRIGRAMS).await),
        "the segments keep every filter"
    );
    // Filters the sealed head needs may be gone as rows: retention's
    // backfill derives them again.
    let ropts = RetentionOptions {
        keep: Duration::ZERO,
        skew: Duration::ZERO,
        rest_factor: 0,
        filters: true,
        ..RetentionOptions::default()
    };
    let mut rs = RetentionState::default();
    r.retire_search_rows(&ropts, now() + 10, &mut rs, || Ok(()))
        .await
        .unwrap();
    let now_stored = stored_filters(&r).await;
    for d in &back_dirs {
        assert!(now_stored.contains(d), "{d} of the head is stored");
    }
    closure_holds(&r).await;
    // The next round, on a walk of the new head, keeps them.
    let o = CompactOptions {
        content_now: Some(now() + 10),
        pause: None,
        ..o
    };
    tokio::time::sleep(Duration::from_millis(250)).await;
    settle(&r, &o, &mut st, Some(&hook)).await;
    let kept = stored_filters(&r).await;
    for d in &back_dirs {
        assert!(kept.contains(d), "{d} of the head stays");
    }
    closure_holds(&r).await;
}

/// Three lands on `main` after `prev`, each derived: the sealed filters of
/// the directories they edit die in segments, their own as rows.
async fn land_three(r: &Repo, mut prev: ChangesetId, tag: &str) -> ChangesetId {
    for i in 0..3 {
        let files = Files::from([(
            format!("src/d{}/{tag}{i}.rs", i + 1),
            file(format!("fn {tag}_{i}() {{ fresh_{i} }}\n").repeat(5)),
        )]);
        let id = commit_files(r, &[prev], &files).await;
        r.meta()
            .cas_ref("main", Some(prev), Some(id))
            .await
            .unwrap();
        r.derive_search(id).await.unwrap();
        prev = id;
    }
    prev
}

/// Whether every directory of `id` has a stored filter in `stored`.
async fn back_dirs_stored(r: &Repo, id: ChangesetId, stored: &HashSet<Hash>) -> bool {
    dirs_of(r, id).await.iter().all(|d| stored.contains(d))
}

/// Dead filters stored now: (as rows, as segment values).
async fn dead_filters(r: &Repo) -> (HashSet<Hash>, HashSet<Hash>) {
    let l = live(r).await;
    let rows: HashSet<Hash> = r
        .row_meta()
        .list_derived_keys(TREE_KIND, None, usize::MAX)
        .await
        .unwrap()
        .into_iter()
        .filter(|k| !l.live(k))
        .collect();
    let sealed: HashSet<Hash> = sealed(r, COL_TREE_TRIGRAMS)
        .await
        .into_iter()
        .filter(|k| !l.live(k))
        .collect();
    (rows, sealed)
}

/// A segment is rewritten for its dead filters only when they take the
/// expiry floor: under it nothing is swapped out, and filters below the
/// ones it keeps stay too, until it has held back dead filters below its
/// own for `FLOOR_PIN_ROUNDS` rounds in a row; then it goes. With the floor
/// met but a round's bytes for one segment, every round gives something
/// back, a segment (with those holding its filters' dead parents) at a
/// time, and every dead filter goes in the end, the rule holding
/// throughout.
#[tokio::test(start_paused = true)]
async fn filter_rounds_keep_to_the_floor_and_the_round_bytes() {
    let r = repo();
    let ids = chain(&r, 9).await;
    let hook = feature_hook(Arc::default());
    let seen = Arc::new(Mutex::new(Vec::new()));
    let o = CompactOptions {
        content_expire_after: Some(Duration::from_secs(3600)),
        pause: Some(closure_hook(&r, seen.clone())),
        ..opts(Mode::Retire)
    };
    let mut st = CompactState::default();
    settle(&r, &o, &mut st, Some(&hook)).await;
    let head = land_three(&r, *ids.last().unwrap(), "floor").await;
    let (_, sealed_dead) = dead_filters(&r).await;
    assert!(!sealed_dead.is_empty());
    let o = CompactOptions {
        content_now: Some(now() + 10),
        ..o
    };
    for round in 0..compactor::FLOOR_PIN_ROUNDS {
        tokio::time::sleep(Duration::from_secs(3601)).await;
        let p = settle(&r, &o, &mut st, Some(&hook)).await;
        assert_eq!(
            p.filter_values_expired, 0,
            "round {round}: a few hundred dead bytes are under the floor"
        );
        closure_holds(&r).await;
    }
    assert_eq!(
        dead_filters(&r).await.1,
        sealed_dead,
        "every segment kept them"
    );
    // Overdue: the segments holding back dead filters below go.
    tokio::time::sleep(Duration::from_secs(3601)).await;
    let p = settle(&r, &o, &mut st, Some(&hook)).await;
    assert!(p.filter_values_expired > 0, "{p:?}");
    closure_holds(&r).await;
    // The floor met, a round's bytes for one segment.
    let o = CompactOptions {
        content_expire_floor: 1,
        content_filter_round_bytes: 1,
        ..o
    };
    let mut rounds = 0;
    while dead_filters(&r).await != Default::default() {
        rounds += 1;
        assert!(
            rounds < 30,
            "dead filters left: {:?}",
            dead_filters(&r).await
        );
        tokio::time::sleep(Duration::from_secs(3601)).await;
        let before: HashSet<Hash> = manifest(&r).await.live.iter().map(|s| s.index).collect();
        let p = settle(&r, &o, &mut st, Some(&hook)).await;
        let after: HashSet<Hash> = manifest(&r).await.live.iter().map(|s| s.index).collect();
        assert!(
            p.filter_values_expired + p.filter_rows_expired > 0,
            "round {rounds} gave nothing back: {p:?}"
        );
        assert!(
            before.difference(&after).count() <= 1,
            "round {rounds} rewrote {} segments",
            before.difference(&after).count()
        );
        closure_holds(&r).await;
    }
    for d in dirs_of(&r, head).await {
        assert!(
            stored_filters(&r).await.contains(&d),
            "the head's {d} stays"
        );
    }
}

/// In `build` no row is deleted: a dead filter with a row stays, and so
/// does everything below it, while the segment copies of rows go.
#[tokio::test(start_paused = true)]
async fn in_build_filter_rows_stay_and_their_segment_copies_go() {
    let r = repo();
    let ids = chain(&r, 9).await;
    let o = CompactOptions {
        content_expire_after: Some(Duration::from_secs(3600)),
        content_expire_floor: 1,
        ..opts(Mode::Build)
    };
    let mut st = CompactState::default();
    settle(&r, &o, &mut st, None).await;
    land_three(&r, *ids.last().unwrap(), "build").await;
    let o = CompactOptions {
        content_now: Some(now() + 10),
        ..o
    };
    let (rows_dead, _) = dead_filters(&r).await;
    assert!(!rows_dead.is_empty());
    let mut values = 0;
    for _ in 0..3 {
        tokio::time::sleep(Duration::from_secs(3601)).await;
        let p = settle(&r, &o, &mut st, None).await;
        assert_eq!(p.filter_rows_expired, 0, "{p:?}");
        values += p.filter_values_expired;
        closure_holds(&r).await;
    }
    let (rows_left, _) = dead_filters(&r).await;
    assert_eq!(rows_left, rows_dead, "every row stays");
    assert!(values > 0, "segment copies of rows went");
}

/// Lands that keep moving `main` during the rounds end each before it
/// stores anything; the next is tried well within the hour, not a whole
/// expiry age later, and once the lands stop a round completes.
#[tokio::test(start_paused = true)]
async fn rounds_a_moving_ref_ends_early_are_tried_again_soon() {
    let r = repo();
    let ids = chain(&r, 9).await;
    let hook = feature_hook(Arc::default());
    let after = Duration::from_secs(10 * 3600);
    let o = CompactOptions {
        content_expire_after: Some(after),
        content_expire_floor: 1,
        ..opts(Mode::Retire)
    };
    let mut st = CompactState::default();
    settle(&r, &o, &mut st, Some(&hook)).await;
    let head = land_three(&r, *ids.last().unwrap(), "busy").await;
    // At each of the first three rounds, after its row deletes, another
    // land.
    let lands = Arc::new(Mutex::new((head, 0usize)));
    let pause = {
        let r = r.clone();
        let lands = lands.clone();
        PauseHook(Arc::new(move |at| {
            let r = r.clone();
            let lands = lands.clone();
            Box::pin(async move {
                if at != "content-v1:expire-rows-deleted" {
                    return;
                }
                let (prev, n) = *lands.lock().unwrap();
                if n >= 3 {
                    return;
                }
                let files = Files::from([(
                    format!("src/d0/busy{n}.rs"),
                    file(format!("fn busy_{n}() {{}}\n").repeat(4)),
                )]);
                let id = commit_files(&r, &[prev], &files).await;
                r.meta()
                    .cas_ref("main", Some(prev), Some(id))
                    .await
                    .unwrap();
                r.derive_search(id).await.unwrap();
                *lands.lock().unwrap() = (id, n + 1);
            })
        }))
    };
    let o = CompactOptions {
        content_now: Some(now() + 10),
        pause: Some(pause),
        ..o
    };
    tokio::time::sleep(after).await;
    let started = tokio::time::Instant::now();
    let mut aborted = 0;
    let mut slow = 0;
    let mut values = 0;
    for _ in 0..12 {
        let p = settle(&r, &o, &mut st, Some(&hook)).await;
        aborted += p.filter_rounds_aborted;
        slow += p.filter_rounds_slow;
        values += p.filter_values_expired;
        closure_holds(&r).await;
        if values > 0 {
            break;
        }
        tokio::time::sleep(Duration::from_secs(3601)).await;
    }
    assert_eq!((aborted, slow), (3, 0), "three ended by a moved ref");
    assert!(values > 0, "a round completed");
    assert!(
        started.elapsed() < after,
        "{:?}: retried within the hour, not an expiry age later",
        started.elapsed()
    );
    let (head, _) = *lands.lock().unwrap();
    for d in dirs_of(&r, head).await {
        assert!(
            stored_filters(&r).await.contains(&d),
            "the head's {d} stays"
        );
    }
}

/// A ref that moves back to an old revision after a round's last check,
/// just before its swap: the swap is made, the move is counted, and
/// retention's backfill derives again every filter the revision the ref
/// now names lacks.
#[tokio::test(start_paused = true)]
async fn a_ref_move_after_the_last_check_is_counted_and_repaired() {
    let r = repo();
    let ids = chain(&r, 9).await;
    let hook = feature_hook(Arc::default());
    let mut st = CompactState::default();
    let o = CompactOptions {
        content_expire_after: Some(Duration::from_secs(3600)),
        content_expire_floor: 1,
        ..opts(Mode::Retire)
    };
    settle(&r, &o, &mut st, Some(&hook)).await;
    let back = *ids.last().unwrap();
    let head = land_three(&r, back, "late").await;
    let back_dirs = dirs_of(&r, back).await;
    let moved = Arc::new(Mutex::new(false));
    let ropts = RetentionOptions {
        keep: Duration::ZERO,
        skew: Duration::ZERO,
        rest_factor: 0,
        filters: true,
        ..RetentionOptions::default()
    };
    // Retention's state across passes: its pass right after the move finds
    // every filter of the head stored, and checks them all.
    let rs = Arc::new(tokio::sync::Mutex::new(RetentionState::default()));
    let pause = {
        let r = r.clone();
        let moved = moved.clone();
        let rs = rs.clone();
        let ropts = ropts.clone();
        PauseHook(Arc::new(move |at| {
            let r = r.clone();
            let moved = moved.clone();
            let rs = rs.clone();
            let ropts = ropts.clone();
            Box::pin(async move {
                if at == "content-v1:expire-checked" && !*moved.lock().unwrap() {
                    r.meta()
                        .cas_ref("main", Some(head), Some(back))
                        .await
                        .unwrap();
                    *moved.lock().unwrap() = true;
                    let mut rs = rs.lock().await;
                    r.retire_search_rows(&ropts, now() + 10, &mut rs, || Ok(()))
                        .await
                        .unwrap();
                    let stored = stored_filters(&r).await;
                    assert!(back_dirs_stored(&r, back, &stored).await);
                }
            })
        }))
    };
    let o = CompactOptions {
        content_now: Some(now() + 10),
        pause: Some(pause),
        ..o
    };
    settle(&r, &o, &mut st, Some(&hook)).await;
    tokio::time::sleep(Duration::from_secs(3601)).await;
    let p = pass(&r, &o, &mut st, Some(&hook)).await;
    assert!(*moved.lock().unwrap(), "{p:?}");
    assert!(p.filter_values_expired > 0, "{p:?}");
    assert_eq!(p.filter_late_moves, 1, "{p:?}");
    let missing = stored_filters(&r).await;
    assert!(
        back_dirs.iter().any(|d| !missing.contains(d)),
        "the swap took filters of the revision the ref now names"
    );
    // No ref moved since retention's last pass: the expiry alone wakes the
    // next, which checks every node of the head again.
    let mut rs = rs.lock().await;
    let rep = r
        .retire_search_rows(&ropts, now() + 10, &mut rs, || Ok(()))
        .await
        .unwrap();
    assert!(!rep.skipped, "{rep:?}");
    assert!(rep.filters > 0, "{rep:?}");
    let stored = stored_filters(&r).await;
    for d in &back_dirs {
        assert!(stored.contains(d), "{d} of the head is stored again");
    }
    closure_holds(&r).await;
}

/// A pass that loses its lease in a round, between its stores and its
/// swap, swaps nothing: the segments and the rule stand, and a later
/// pass's round completes.
#[tokio::test(start_paused = true)]
async fn a_round_that_loses_its_lease_swaps_nothing() {
    let r = repo();
    let ids = chain(&r, 9).await;
    let hook = feature_hook(Arc::default());
    let mut st = CompactState::default();
    let o = CompactOptions {
        content_expire_after: Some(Duration::from_secs(3600)),
        content_expire_floor: 1,
        ..opts(Mode::Retire)
    };
    settle(&r, &o, &mut st, Some(&hook)).await;
    land_three(&r, *ids.last().unwrap(), "lease").await;
    let lost = Arc::new(Mutex::new(false));
    let other = Arc::new(tokio::sync::Mutex::new(None));
    let pause = {
        let r = r.clone();
        let lost = lost.clone();
        let other = other.clone();
        PauseHook(Arc::new(move |at| {
            let r = r.clone();
            let lost = lost.clone();
            let other = other.clone();
            Box::pin(async move {
                if at != "content-v1:expire-stored" || *lost.lock().unwrap() {
                    return;
                }
                // Another server takes the lease: the renewal fails.
                let l = r
                    .row_meta()
                    .lease(&lease_key(), crate::gc_lease::timing())
                    .await
                    .unwrap()
                    .expect("held");
                assert!(r
                    .row_meta()
                    .release_lease(&l.key, &l.holder, l.epoch)
                    .await
                    .unwrap());
                *other.lock().await = Some(
                    crate::gc_lease::GcLease::acquire_key(r.row_meta(), lease_key(), "other")
                        .await
                        .unwrap(),
                );
                tokio::time::sleep(crate::gc_lease::GC_LEASE_RENEW * 2).await;
                *lost.lock().unwrap() = true;
            })
        }))
    };
    let o = CompactOptions {
        content_now: Some(now() + 10),
        pause: Some(pause),
        ..o
    };
    settle(&r, &o, &mut st, Some(&hook)).await;
    tokio::time::sleep(Duration::from_secs(3601)).await;
    let before = manifest(&r).await;
    let sealed_before = sealed(&r, COL_TREE_TRIGRAMS).await;
    let got = compact_pass(&r, &o, &mut st, Some(&hook)).await;
    assert!(*lost.lock().unwrap());
    assert!(
        got.is_err()
            || got
                .as_ref()
                .is_ok_and(|p| p.as_ref().is_some_and(|p| p.filter_values_expired == 0)),
        "{got:?}"
    );
    assert_eq!(manifest(&r).await, before, "no swap");
    assert_eq!(sealed(&r, COL_TREE_TRIGRAMS).await, sealed_before);
    closure_holds(&r).await;
    // The lease is free again: a later round completes.
    let held = other.lock().await.take().flatten();
    crate::gc_lease::release(held, Ok(())).await.unwrap();
    let mut values = 0;
    for _ in 0..3 {
        tokio::time::sleep(Duration::from_secs(3601)).await;
        values += settle(&r, &o, &mut st, Some(&hook))
            .await
            .filter_values_expired;
        closure_holds(&r).await;
    }
    assert!(values > 0);
}

/// A round whose first store is older than `content_filter_round_max` at
/// its swap is abandoned: no swap, and its next try comes an hour on (it
/// stored blobs), not at the next pass; that one completes.
#[tokio::test(start_paused = true)]
async fn a_round_slower_than_its_bound_swaps_nothing() {
    let r = repo();
    let ids = chain(&r, 9).await;
    let hook = feature_hook(Arc::default());
    let mut st = CompactState::default();
    let o = CompactOptions {
        content_expire_after: Some(Duration::from_secs(3600)),
        content_expire_floor: 1,
        content_filter_round_max: Duration::from_secs(60),
        ..opts(Mode::Retire)
    };
    settle(&r, &o, &mut st, Some(&hook)).await;
    land_three(&r, *ids.last().unwrap(), "slow").await;
    let slowed = Arc::new(Mutex::new(false));
    let pause = {
        let slowed = slowed.clone();
        PauseHook(Arc::new(move |at| {
            let slowed = slowed.clone();
            Box::pin(async move {
                if at == "content-v1:expire-stored" && !*slowed.lock().unwrap() {
                    *slowed.lock().unwrap() = true;
                    tokio::time::sleep(Duration::from_secs(61)).await;
                }
            })
        }))
    };
    let o = CompactOptions {
        content_now: Some(now() + 10),
        pause: Some(pause),
        ..o
    };
    settle(&r, &o, &mut st, Some(&hook)).await;
    tokio::time::sleep(Duration::from_secs(3601)).await;
    let before = manifest(&r).await;
    let p = pass(&r, &o, &mut st, Some(&hook)).await;
    assert!(*slowed.lock().unwrap());
    assert_eq!(
        (
            p.filter_rounds_aborted,
            p.filter_rounds_slow,
            p.filter_values_expired
        ),
        (1, 1, 0),
        "{p:?}"
    );
    assert_eq!(manifest(&r).await, before, "no swap");
    closure_holds(&r).await;
    // Not tried again at once: it stored blobs.
    tokio::time::sleep(Duration::from_secs(600)).await;
    let p = pass(&r, &o, &mut st, Some(&hook)).await;
    assert_eq!(
        (p.filter_rounds_aborted, p.filter_values_expired),
        (0, 0),
        "{p:?}"
    );
    tokio::time::sleep(Duration::from_secs(3601)).await;
    let p = settle(&r, &o, &mut st, Some(&hook)).await;
    assert!(p.filter_values_expired > 0, "{p:?}");
    closure_holds(&r).await;
}

/// `--derived-segments-expire-after off`: no keyframe is left out, however
/// long no patch names it; with it on, in the same setup, some go.
#[tokio::test(start_paused = true)]
async fn with_expiry_off_no_keyframe_goes() {
    let (blob, tree) = keyframes_kept(None).await;
    assert!(blob && tree);
    let (blob, tree) = keyframes_kept(Some(Duration::from_secs(2 * 3600))).await;
    assert!(!(blob && tree), "with expiry on a keyframe goes");
}

/// Whether every blob and every tree keyframe sealed at first is still
/// sealed after files are deleted and half a day of passes, with
/// `expire_after`.
async fn keyframes_kept(expire_after: Option<Duration>) -> (bool, bool) {
    let r = repo();
    let ids = chain(&r, 9).await;
    let mut st = CompactState::default();
    let hook = feature_hook(Arc::default());
    let o = CompactOptions {
        content_max_rows: 6,
        content_expire_after: expire_after,
        content_expire_floor: 1,
        ..opts(Mode::Retire)
    };
    settle(&r, &o, &mut st, Some(&hook)).await;
    let blob_kf = sealed(&r, COL_BLOB_KEYFRAME).await;
    let tree_kf = sealed(&r, COL_TREE_KEYFRAME).await;
    assert!(!blob_kf.is_empty() && !tree_kf.is_empty());
    let gone: Vec<String> = (0..5)
        .flat_map(|f| [format!("src/d1/f{f}.rs"), format!("src/d2/f{f}.rs")])
        .collect();
    delete_files(&r, *ids.last().unwrap(), &gone).await;
    // Retention deletes the dead blob rows.
    let l = live(&r).await;
    let dead: Vec<Hash> = rows(&r)
        .await
        .keys()
        .filter(|(kind, k)| *kind == BLOB_KIND && !l.live(k))
        .map(|(_, k)| *k)
        .collect();
    r.row_meta()
        .delete_derived_keys(&[BLOB_KIND], &dead)
        .await
        .unwrap();
    // From here on in `build`, as the keyframe expiry test runs.
    let o = CompactOptions {
        mode: Mode::Build,
        content_now: Some(now() + 10),
        ..o
    };
    // Passes every half hour (closer than `failing_gap`, so no clock
    // starts again) for half a day.
    for _ in 0..24 {
        settle(&r, &o, &mut st, Some(&hook)).await;
        tokio::time::sleep(Duration::from_secs(1800)).await;
    }
    let p = settle(&r, &o, &mut st, Some(&hook)).await;
    if expire_after.is_none() {
        assert_eq!(
            (p.filter_rows_expired, p.filter_values_expired),
            (0, 0),
            "{p:?}"
        );
    }
    (
        blob_kf.is_subset(&sealed(&r, COL_BLOB_KEYFRAME).await),
        tree_kf.is_subset(&sealed(&r, COL_TREE_KEYFRAME).await),
    )
}

/// A round that runs past its bound between two stores stores nothing
/// more: it ends at the next store's check, before the swap.
#[tokio::test(start_paused = true)]
async fn a_round_past_its_bound_between_stores_stores_no_more() {
    let r = repo();
    let ids = chain(&r, 9).await;
    let hook = feature_hook(Arc::default());
    let mut st = CompactState::default();
    let o = CompactOptions {
        content_expire_after: Some(Duration::from_secs(3600)),
        content_max_rows: 6,
        content_expire_floor: 1,
        content_filter_round_max: Duration::from_secs(60),
        ..opts(Mode::Retire)
    };
    settle(&r, &o, &mut st, Some(&hook)).await;
    land_three(&r, *ids.last().unwrap(), "between").await;
    // (stores seen, whether the round reached its last check)
    let seen = Arc::new(Mutex::new((0usize, false)));
    let pause = {
        let seen = seen.clone();
        PauseHook(Arc::new(move |at| {
            let seen = seen.clone();
            Box::pin(async move {
                if at == "content-v1:expire-segment-stored" {
                    let first = {
                        let mut g = seen.lock().unwrap();
                        g.0 += 1;
                        g.0 == 1
                    };
                    if first {
                        tokio::time::sleep(Duration::from_secs(61)).await;
                    }
                } else if at == "content-v1:expire-stored" {
                    seen.lock().unwrap().1 = true;
                }
            })
        }))
    };
    let o = CompactOptions {
        content_now: Some(now() + 10),
        pause: Some(pause),
        ..o
    };
    settle(&r, &o, &mut st, Some(&hook)).await;
    tokio::time::sleep(Duration::from_secs(3601)).await;
    let before = manifest(&r).await;
    let p = pass(&r, &o, &mut st, Some(&hook)).await;
    assert_eq!(*seen.lock().unwrap(), (1, false), "one store, then the end");
    assert_eq!(
        (
            p.filter_rounds_aborted,
            p.filter_rounds_slow,
            p.filter_values_expired
        ),
        (1, 1, 0),
        "{p:?}"
    );
    assert_eq!(manifest(&r).await, before, "no swap");
    closure_holds(&r).await;
}

/// Rounds that keep running past their bound back off: each waits at
/// least twice as long as the one before (it stores its segments again at
/// each try), and a round that completes starts the waits again from one
/// to four hours.
#[tokio::test(start_paused = true)]
async fn rounds_past_their_bound_back_off_until_one_completes() {
    let r = repo();
    let ids = chain(&r, 9).await;
    let hook = feature_hook(Arc::default());
    let mut st = CompactState::default();
    let after = Duration::from_secs(100 * 3600);
    let hour = Duration::from_secs(3600);
    let o = CompactOptions {
        content_expire_after: Some(after),
        content_expire_floor: 1,
        content_filter_round_max: Duration::from_secs(60),
        ..opts(Mode::Retire)
    };
    settle(&r, &o, &mut st, Some(&hook)).await;
    let head = land_three(&r, *ids.last().unwrap(), "backoff").await;
    // Whether rounds run slow, and when each slow one reached its swap.
    let slow = Arc::new(Mutex::new((true, Vec::<tokio::time::Instant>::new())));
    let pause = {
        let slow = slow.clone();
        PauseHook(Arc::new(move |at| {
            let slow = slow.clone();
            Box::pin(async move {
                if at != "content-v1:expire-stored" || !slow.lock().unwrap().0 {
                    return;
                }
                slow.lock().unwrap().1.push(tokio::time::Instant::now());
                tokio::time::sleep(Duration::from_secs(61)).await;
            })
        }))
    };
    let o = CompactOptions {
        content_now: Some(now() + 10),
        pause: Some(pause),
        ..o
    };
    let step = Duration::from_secs(1800);
    tokio::time::sleep(after).await;
    let slows = slow_tries(&r, &o, &mut st, &hook, &slow, 4).await;
    assert_eq!(slows, 4);
    let at = slow.lock().unwrap().1.clone();
    for k in 1..4 {
        let gap = at[k] - at[k - 1];
        let least = hour * (1 << (k - 1));
        assert!(
            gap + Duration::from_secs(120) >= least,
            "try {k} after {gap:?}, under {least:?}"
        );
        assert!(
            gap <= least * 4 + step + Duration::from_secs(120),
            "try {k} after {gap:?}"
        );
    }
    // Fast again: the next try completes.
    slow.lock().unwrap().0 = false;
    let mut values = 0;
    for _ in 0..100 {
        let p = pass(&r, &o, &mut st, Some(&hook)).await;
        values += p.filter_values_expired;
        if values > 0 {
            break;
        }
        tokio::time::sleep(step).await;
    }
    assert!(values > 0, "a round completed");
    closure_holds(&r).await;
    // More dead filters, slow rounds again: the first wait is back to one to
    // four hours.
    land_three(&r, head, "again").await;
    *slow.lock().unwrap() = (true, Vec::new());
    tokio::time::sleep(after).await;
    let slows = slow_tries(&r, &o, &mut st, &hook, &slow, 2).await;
    assert_eq!(slows, 2);
    let at = slow.lock().unwrap().1.clone();
    let gap = at[1] - at[0];
    assert!(
        gap + Duration::from_secs(120) >= hour && gap <= hour * 4 + step + Duration::from_secs(120),
        "{gap:?}"
    );
}

/// Passes every half hour until `n` slow tries in all (none completing):
/// how many slow rounds the passes counted.
async fn slow_tries(
    r: &Repo,
    o: &CompactOptions,
    st: &mut CompactState,
    hook: &Features,
    slow: &Mutex<(bool, Vec<tokio::time::Instant>)>,
    n: usize,
) -> u64 {
    let mut slows = 0;
    for _ in 0..400 {
        if slow.lock().unwrap().1.len() >= n {
            break;
        }
        let p = pass(r, o, st, Some(hook)).await;
        assert_eq!(p.filter_values_expired, 0, "{p:?}");
        slows += p.filter_rounds_slow;
        tokio::time::sleep(Duration::from_secs(1800)).await;
    }
    assert_eq!(slow.lock().unwrap().1.len(), n);
    slows
}

/// A segment overdue under its floor that a round chose stays overdue
/// when that round ends early: the next try rewrites it, not one seven
/// rounds later.
#[tokio::test(start_paused = true)]
async fn an_overdue_segment_stays_overdue_when_its_round_ends_early() {
    let r = repo();
    let ids = chain(&r, 9).await;
    let hook = feature_hook(Arc::default());
    let o = CompactOptions {
        content_expire_after: Some(Duration::from_secs(3600)),
        content_filter_round_max: Duration::from_secs(60),
        ..opts(Mode::Retire)
    };
    let mut st = CompactState::default();
    settle(&r, &o, &mut st, Some(&hook)).await;
    land_three(&r, *ids.last().unwrap(), "overdue").await;
    // Armed, the next round runs past its bound after its stores. (A
    // moved ref would do as well, but its land's seal and merge can
    // replace the segment.)
    let arm = Arc::new(Mutex::new((false, 0usize)));
    let pause = {
        let arm = arm.clone();
        PauseHook(Arc::new(move |at| {
            let arm = arm.clone();
            Box::pin(async move {
                let (armed, n) = *arm.lock().unwrap();
                if at != "content-v1:expire-stored" || !armed {
                    return;
                }
                *arm.lock().unwrap() = (false, n + 1);
                tokio::time::sleep(Duration::from_secs(61)).await;
            })
        }))
    };
    let o = CompactOptions {
        content_now: Some(now() + 10),
        pause: Some(pause),
        ..o
    };
    for round in 0..compactor::FLOOR_PIN_ROUNDS {
        tokio::time::sleep(Duration::from_secs(3601)).await;
        let p = settle(&r, &o, &mut st, Some(&hook)).await;
        assert_eq!(p.filter_values_expired, 0, "round {round}: {p:?}");
    }
    // Overdue now; its round ends early.
    arm.lock().unwrap().0 = true;
    tokio::time::sleep(Duration::from_secs(3601)).await;
    let p = settle(&r, &o, &mut st, Some(&hook)).await;
    assert_eq!(arm.lock().unwrap().1, 1, "{p:?}");
    assert_eq!(
        (p.filter_rounds_slow, p.filter_values_expired),
        (1, 0),
        "{p:?}"
    );
    // The next try (within the hour: the expiry age caps the wait)
    // rewrites it.
    tokio::time::sleep(Duration::from_secs(3601)).await;
    let p = settle(&r, &o, &mut st, Some(&hook)).await;
    assert!(p.filter_values_expired > 0, "{p:?}");
    closure_holds(&r).await;
}

/// A directory filter row that is a patch on a keyframe no longer stored:
/// `verify` counts it, and reports it wrong only when its tree is in the
/// search window; `repair` rewrites exactly those, and leaves the others
/// (what keyframe expiry leaves behind) alone.
#[tokio::test]
async fn verify_and_repair_judge_patches_on_gone_keyframes_by_the_window() {
    let r = repo();
    let ids = chain(&r, 9).await;
    let head = *ids.last().unwrap();
    // A revision no ref ever named: outside the window.
    let files = Files::from([(
        "src/d0/unlanded.rs".to_string(),
        file("fn unlanded() {}\n".repeat(4)),
    )]);
    let off = commit_files(&r, &[head], &files).await;
    r.derive_search(off).await.unwrap();
    let root = r.root_tree(off).await.unwrap();
    let row = r
        .meta()
        .get_derived(TREE_KIND, &root)
        .await
        .unwrap()
        .unwrap();
    let Ok(TreeRow::Patch(p)) = TreeRow::parse(&row) else {
        panic!("the unlanded root's filter is a patch")
    };
    let base = p.base;
    r.row_meta()
        .delete_derived_keys(&[KEYFRAME_KIND], &[base])
        .await
        .unwrap();
    // Every filter row on that keyframe, in the window or not.
    let window = r
        .content_live(
            Some(crate::search::retention::DEFAULT_KEEP),
            crate::search::retention::DEFAULT_SKEW,
            now(),
        )
        .await
        .unwrap();
    let mut on_base = Vec::new();
    for ((kind, k), v) in rows(&r).await {
        if kind == TREE_KIND {
            if let Ok(TreeRow::Patch(p)) = TreeRow::parse(&v) {
                if p.base == base {
                    on_base.push((k, window.live(&k)));
                }
            }
        }
    }
    assert!(on_base.contains(&(root, false)), "{on_base:?}");
    let in_window = on_base.iter().filter(|(_, l)| *l).count() as u64;
    assert!(in_window > 0, "{on_base:?}");
    let full = crate::integrity::VerifyOptions {
        full: true,
        derived: vec![TREE_KIND, KEYFRAME_KIND],
        ..crate::integrity::VerifyOptions::default()
    };
    let v = crate::integrity::verify(&r, &full, &crate::integrity::Quiet)
        .await
        .unwrap();
    let t = &v.derived[TREE_KIND];
    assert_eq!(t.stale_patches, on_base.len() as u64, "{t:?}");
    assert_eq!(t.mismatched, in_window, "{t:?}");
    let fixed = crate::integrity::rederive(
        &r,
        &crate::integrity::RederiveOptions {
            kinds: vec![TREE_KIND],
            scope: crate::integrity::Scope::Refs(vec!["main".into()]),
            dry_run: false,
            max_problems: 1000,
            jobs: 1,
            missing_only: false,
        },
        &crate::integrity::Quiet,
    )
    .await
    .unwrap();
    let k = &fixed.kind_reports[TREE_KIND];
    assert_eq!(k.stale_patches, on_base.len() as u64, "{k:?}");
    assert_eq!(k.overwritten, in_window, "{k:?}");
    // The one outside the window is as it was.
    assert_eq!(
        r.meta()
            .get_derived(TREE_KIND, &root)
            .await
            .unwrap()
            .unwrap(),
        row
    );
    let v = crate::integrity::verify(&r, &full, &crate::integrity::Quiet)
        .await
        .unwrap();
    assert_eq!(v.derived[TREE_KIND].mismatched, 0, "{:?}", v.derived);
}

/// A row rewritten as another patch (here the whole set) of what its
/// segment holds is retired: compared by the set or filter, not the
/// bytes. A row standing for another set stays and is counted once.
#[tokio::test]
async fn rows_are_compared_by_the_set_they_stand_for() {
    let r = repo();
    let ids = chain(&r, 9).await;
    let head = *ids.last().unwrap();
    let mut st = CompactState::default();
    settle(&r, &opts(Mode::Build), &mut st, None).await;
    let all = rows(&r).await;
    let l = live(&r).await;
    let (blob, patch) = all
        .iter()
        .find_map(|((kind, k), v)| {
            (*kind == BLOB_KIND
                && l.live(k)
                && matches!(StoredBlob::parse(v), Ok(StoredBlob::Patch(_))))
            .then(|| (*k, v.clone()))
        })
        .expect("a live blob patch");
    let base = StoredBlob::parse(&patch).unwrap().base().unwrap();
    let kf = all[&(BLOB_KEYFRAME_KIND, base)].clone();
    let whole = Bytes::from(BlobRow::of_stored(&patch, Some(&kf)).unwrap().encode());
    assert_ne!(whole, patch);
    r.row_meta()
        .put_derived(BLOB_KIND, &blob, whole)
        .await
        .unwrap();
    let (tree, tpatch) = all
        .iter()
        .find_map(|((kind, k), v)| {
            (*kind == TREE_KIND && l.live(k) && matches!(TreeRow::parse(v), Ok(TreeRow::Patch(_))))
                .then(|| (*k, v.clone()))
        })
        .expect("a live tree patch");
    let TreeRow::Patch(p) = TreeRow::parse(&tpatch).unwrap() else {
        panic!()
    };
    let tkf = all[&(KEYFRAME_KIND, p.base)].clone();
    let twhole = Bytes::from(
        Bloom::of_row(&tpatch, Some(&tkf))
            .unwrap()
            .unwrap()
            .encode_row(),
    );
    r.row_meta()
        .put_derived(TREE_KIND, &tree, twhole)
        .await
        .unwrap();
    // Another blob's row, standing for another set.
    let (other, wrong) = all
        .iter()
        .find_map(|((kind, k), v)| {
            (*kind == BLOB_KIND && l.live(k) && *k != blob && v.first() == Some(&1))
                .then(|| (*k, v.clone()))
        })
        .unwrap();
    let wrong_for = all
        .keys()
        .find(|(kind, k)| *kind == BLOB_KIND && l.live(k) && *k != other && *k != blob)
        .unwrap()
        .1;
    r.row_meta()
        .put_derived(BLOB_KIND, &wrong_for, wrong)
        .await
        .unwrap();
    let hook = feature_hook(Arc::default());
    let report = settle(&r, &opts(Mode::Retire), &mut st, Some(&hook)).await;
    assert_eq!(report.mismatched, 1, "{report:?}");
    let left = rows(&r).await;
    assert!(!left.contains_key(&(BLOB_KIND, blob)));
    assert!(!left.contains_key(&(TREE_KIND, tree)));
    assert!(left.contains_key(&(BLOB_KIND, wrong_for)), "rows win");
    // Once more: not read or counted again.
    let again = settle(&r, &opts(Mode::Retire), &mut st, Some(&hook)).await;
    assert_eq!(again.mismatched, 0);
    let _ = head;
}

/// Keyframes lost while the patches on them are sealed (a `repair drop`
/// race, a lost segment): the patch reads as not stored, a search derives
/// the row whole and answers right, and a pass never retires a row against
/// a patch it cannot resolve.
#[tokio::test]
async fn a_sealed_patch_whose_keyframe_is_lost_reads_as_not_stored() {
    let r = repo();
    let ids = chain(&r, 9).await;
    let head = *ids.last().unwrap();
    let want = answers(&r, head).await;
    let mut st = CompactState::default();
    let hook = feature_hook(Arc::default());
    settle(&r, &opts(Mode::Retire), &mut st, Some(&hook)).await;
    assert!(rows(&r)
        .await
        .keys()
        .all(|(k, _)| *k != BLOB_KEYFRAME_KIND && *k != KEYFRAME_KIND));
    let patched: Vec<Hash> = {
        let f = fresh(&r);
        let mut out = Vec::new();
        for k in sealed(&r, COL_BLOB_TRIGRAMS).await {
            let v = f.meta().get_derived(BLOB_KIND, &k).await.unwrap().unwrap();
            if matches!(StoredBlob::parse(&v), Ok(StoredBlob::Patch(_))) {
                out.push(k);
            }
        }
        out
    };
    assert!(!patched.is_empty());
    // Every keyframe column cleared: the keyframes are nowhere.
    let lease = acquire_for(&r, "test").await.unwrap();
    drop_columns(
        &r,
        &lease,
        FAMILY_CONTENT,
        &[COL_BLOB_KEYFRAME, COL_TREE_KEYFRAME],
    )
    .await
    .unwrap();
    crate::gc_lease::release(lease, Ok(())).await.unwrap();
    assert!(sealed(&r, COL_BLOB_KEYFRAME).await.is_empty());
    assert_eq!(answers(&r, head).await, want);
    // The search wrote whole rows for the patched blobs it probed.
    let written = rows(&r).await;
    let restored: Vec<&Hash> = patched
        .iter()
        .filter(|k| written.contains_key(&(BLOB_KIND, **k)))
        .collect();
    assert!(!restored.is_empty());
    for k in &restored {
        assert_eq!(written[&(BLOB_KIND, **k)].first(), Some(&1));
    }
    // A pass compares them with patches it cannot resolve: neither equal
    // nor counted unequal. The rows resolve alone, so they are sealed again
    // into a new segment, which answers for them, and then retired: the
    // store converges instead of comparing them every pass.
    let report = settle(&r, &opts(Mode::Retire), &mut st, Some(&hook)).await;
    assert_eq!(report.mismatched, 0, "{report:?}");
    // The pass that finds them only marks them; the next ones seal and
    // retire.
    let report = settle(&r, &opts(Mode::Retire), &mut st, Some(&hook)).await;
    assert_eq!(report.mismatched, 0, "{report:?}");
    assert!(
        report.sealed_segments > 0 && report.retired_rows > 0,
        "{report:?}"
    );
    let still = rows(&r).await;
    let f = fresh(&r);
    for k in &restored {
        assert!(!still.contains_key(&(BLOB_KIND, **k)), "{k} was retired");
        let v = f.meta().get_derived(BLOB_KIND, k).await.unwrap().unwrap();
        assert_eq!(v.first(), Some(&1), "the whole row answers now");
    }
    let again = settle(&r, &opts(Mode::Retire), &mut st, Some(&hook)).await;
    assert_eq!(
        (again.sealed_segments, again.retired_rows),
        (0, 0),
        "{again:?}"
    );
    assert_eq!(answers(&r, head).await, want);
}

/// A content-v1 read never fails for another family's segments, and the
/// reverse: an index blob of `content-v1` that cannot be read now (a
/// transient error) does not fail a `generation` read.
#[tokio::test]
async fn one_familys_failing_index_does_not_fail_anothers_reads() {
    let blobs: Arc<dyn leep_core::BlobStore> = Arc::new(MemoryBlobStore::new());
    let flaky = Arc::new(super::tests::Flaky {
        inner: blobs.clone(),
        failing: Mutex::default(),
    });
    let r = Repo::new(flaky.clone(), Arc::new(MemoryMetaStore::new()));
    let ids = chain(&r, 5).await;
    let hook = feature_hook(Arc::default());
    settle(
        &r,
        &opts(Mode::Retire),
        &mut CompactState::default(),
        Some(&hook),
    )
    .await;
    assert_eq!(r.row_meta().count_derived(GENERATION).await.unwrap(), 0);
    let (_, view::ManifestRead::Read(m)) = read_manifest(&r, FAMILY_CONTENT).await.unwrap() else {
        panic!()
    };
    for s in &m.live {
        flaky.failing.lock().unwrap().insert(s.index);
    }
    let keys: Vec<Hash> = ids.iter().map(|i| i.0).collect();
    let f = fresh(&r);
    let one = f.meta().get_derived(GENERATION, &keys[3]).await.unwrap();
    assert!(one.is_some());
    let f = fresh(&r);
    let many = f.meta().get_derived_many(GENERATION, &keys).await.unwrap();
    assert!(many.iter().all(Option::is_some));
    let f = fresh(&r);
    let kinds = f
        .meta()
        .get_derived_kinds(&[(GENERATION, &keys)])
        .await
        .unwrap();
    assert!(kinds[0].iter().all(Option::is_some));
    // The search rows' own read leaves the unreadable segments out: the
    // key reads as missing (it derives again), not as an error.
    let f = fresh(&r);
    let root = f.root_tree(ids[5]).await.unwrap();
    assert!(f.meta().get_derived(TREE_KIND, &root).await.is_ok());
}

/// Small segments are merged even when larger ones sit between them: a
/// small one between two others joins its smaller neighbour when they fit
/// (the newest waits for the next seal), and a run of small ones merges.
#[tokio::test]
async fn isolated_small_segments_merge_with_a_neighbour() {
    let r = repo();
    let o = CompactOptions {
        content_max_bytes: 1000,
        content_max_rows: 1000,
        ..opts(Mode::Build)
    };
    let none = None;
    let fam = codec::family(FAMILY_CONTENT).unwrap();
    let p = compactor::Pass::load(&r, fam, &o, &none, None)
        .await
        .unwrap();
    let seg = |n: u8, len: u32| SegmentRef {
        index: Hash([n; 32]),
        data: Hash([n + 100; 32]),
        rows: 10,
        columns: 2,
        data_len: len,
    };
    let fits = |run: &[SegmentRef]| {
        let mut b = 0;
        run.iter()
            .take_while(|s| {
                b += s.data_len;
                b <= 1000
            })
            .count()
    };
    let all = |_: &SegmentRef| true;
    let oversize = HashSet::new();
    // [F F r F F r]: the middle small one joins a neighbour.
    let live = [
        seg(1, 600),
        seg(2, 600),
        seg(3, 100),
        seg(4, 600),
        seg(5, 600),
        seg(6, 100),
    ];
    assert_eq!(p.content_run(&live, &all, &fits, &oversize), Some((1, 2)));
    // Only the newest is small: it waits.
    assert_eq!(p.content_run(&live[3..], &all, &fits, &oversize), None);
    // A run of small ones merges, as many as fit.
    let live = [
        seg(1, 300),
        seg(2, 300),
        seg(3, 300),
        seg(4, 300),
        seg(5, 900),
    ];
    assert_eq!(p.content_run(&live, &all, &fits, &oversize), Some((0, 3)));
}

/// Over many small seals the live segments stay bounded: about twice the
/// family's bytes over the cap.
#[tokio::test]
async fn content_segments_stay_bounded_over_many_seals() {
    let r = repo();
    let o = CompactOptions {
        content_max_bytes: 4096,
        ..opts(Mode::Build)
    };
    let mut st = CompactState::default();
    let mut files = Files::new();
    let base = {
        for d in 0..6 {
            for f in 0..4 {
                files.insert(
                    format!("src/d{d}/f{f}.rs"),
                    file(format!("fn d{d}_f{f}() {{ token_{d}_{f} }}\n").repeat(8)),
                );
            }
        }
        commit_files(&r, &[], &files).await
    };
    r.meta().cas_ref("main", None, Some(base)).await.unwrap();
    r.derive_search(base).await.unwrap();
    let mut prev = base;
    for i in 0..40 {
        let one = Files::from([(
            format!("src/d{}/f{}.rs", i % 6, i % 4),
            file(format!("fn land_{i}() {{ edit_{i} }}\n").repeat(6)),
        )]);
        let id = commit_files(&r, &[prev], &one).await;
        r.meta()
            .cas_ref("main", Some(prev), Some(id))
            .await
            .unwrap();
        r.derive_search(id).await.unwrap();
        prev = id;
        let o = CompactOptions {
            content_now: Some(now() + 10),
            ..o.clone()
        };
        settle(&r, &o, &mut st, None).await;
    }
    let (_, view::ManifestRead::Read(m)) = read_manifest(&r, FAMILY_CONTENT).await.unwrap() else {
        panic!()
    };
    let bytes: u64 = m.live.iter().map(|s| s.data_len as u64).sum();
    let bound = 2 * bytes / 4096 + 2;
    assert!(
        m.live.len() as u64 <= bound,
        "{} live segments for {bytes} bytes (bound {bound})",
        m.live.len()
    );
    assert!(m.live.len() > 1, "the cap splits the family");
}

/// Retention deletes rows a pass is sealing (the head moved back between
/// the pass's walk and retention's): the sealed values stay right, and the
/// passes after it leave the now dead keys out and settle.
#[tokio::test]
async fn retention_deleting_rows_a_pass_is_sealing() {
    let r = repo();
    let ids = chain(&r, 9).await;
    let head = *ids.last().unwrap();
    let base = ids[0];
    let fired = Arc::new(Mutex::new(false));
    let (r2, f2) = (r.clone(), fired.clone());
    let mut o = opts(Mode::Build);
    o.pause = Some(PauseHook(Arc::new(move |point| {
        let (r, fired) = (r2.clone(), f2.clone());
        Box::pin(async move {
            if point != "content-v1:seal-stored"
                || std::mem::replace(&mut *fired.lock().unwrap(), true)
            {
                return;
            }
            assert!(r
                .meta()
                .cas_ref("main", Some(head), Some(base))
                .await
                .unwrap());
            let keep = RetentionOptions {
                keep: Duration::ZERO,
                skew: Duration::ZERO,
                rest_factor: 0,
                ..RetentionOptions::default()
            };
            let rep = r
                .retire_search_rows(&keep, now() + 10, &mut RetentionState::default(), || Ok(()))
                .await
                .unwrap();
            assert!(rep.deleted > 0, "{rep:?}");
        })
    })));
    let mut st = CompactState::default();
    settle(&r, &o, &mut st, None).await;
    assert!(*fired.lock().unwrap());
    // Values the head held are still answered, by the segments.
    let base_answers = answers(&r, base).await;
    let head_answers = answers(&r, head).await;
    let plain = repo();
    let pids = chain(&plain, 9).await;
    assert_eq!(head_answers, answers(&plain, pids[9]).await);
    assert_eq!(base_answers, answers(&plain, pids[0]).await);
    // Later passes see only the base live and settle.
    let o = CompactOptions {
        content_now: Some(now() + 10),
        pause: None,
        ..o
    };
    let mut st = CompactState::default();
    settle(&r, &o, &mut st, None).await;
    let l = live(&r).await;
    assert!(l.live(&r.root_tree(base).await.unwrap()));
}

/// A search storing a row (`put_derived_if_absent`) for a key whose row
/// was retired: the next pass compares it with the sealed value, equal by
/// the set it stands for, and deletes it again.
#[tokio::test]
async fn a_row_resurrected_for_a_sealed_key_converges() {
    let r = repo();
    chain(&r, 9).await;
    let mut st = CompactState::default();
    let hook = feature_hook(Arc::default());
    settle(&r, &opts(Mode::Retire), &mut st, Some(&hook)).await;
    let l = live(&r).await;
    let key = sealed(&r, COL_BLOB_TRIGRAMS)
        .await
        .into_iter()
        .find(|k| l.live(k))
        .unwrap();
    let data = r.read_content(&key).await.unwrap().unwrap();
    let whole = Bytes::from(BlobRow::of(&data).encode());
    let kept = r
        .meta()
        .put_derived_if_absent(BLOB_KIND, &key, whole.clone())
        .await
        .unwrap();
    assert_eq!(kept, whole, "no row was there");
    let report = settle(&r, &opts(Mode::Retire), &mut st, Some(&hook)).await;
    assert_eq!(
        (report.retired_rows, report.mismatched),
        (1, 0),
        "{report:?}"
    );
    assert!(r
        .row_meta()
        .get_derived(BLOB_KIND, &key)
        .await
        .unwrap()
        .is_none());
}

/// A derivation rewriting a row (as another right patch) between a pass's
/// compare and its delete: the delete is value-conditional, so the row
/// stays, and the next pass retires it.
#[tokio::test]
async fn a_row_rewritten_between_compare_and_delete_stays() {
    let inner = Arc::new(MemoryMetaStore::new());
    let racing = Arc::new(Racing {
        inner: inner.clone(),
        rewrite: Mutex::new(None),
    });
    let r = Repo::new(Arc::new(MemoryBlobStore::new()), racing.clone());
    chain(&r, 9).await;
    let mut st = CompactState::default();
    settle(&r, &opts(Mode::Build), &mut st, None).await;
    let l = live(&r).await;
    let all = rows(&r).await;
    let (key, patch) = all
        .iter()
        .find_map(|((kind, k), v)| {
            (*kind == BLOB_KIND
                && l.live(k)
                && matches!(StoredBlob::parse(v), Ok(StoredBlob::Patch(_))))
            .then(|| (*k, v.clone()))
        })
        .unwrap();
    let base = StoredBlob::parse(&patch).unwrap().base().unwrap();
    let whole = Bytes::from(
        BlobRow::of_stored(&patch, Some(&all[&(BLOB_KEYFRAME_KIND, base)]))
            .unwrap()
            .encode(),
    );
    *racing.rewrite.lock().unwrap() = Some((key, whole.clone()));
    let hook = feature_hook(Arc::default());
    let o = opts(Mode::Retire);
    pass(&r, &o, &mut st, Some(&hook)).await;
    assert!(racing.rewrite.lock().unwrap().is_none(), "the race fired");
    assert_eq!(
        inner.get_derived(BLOB_KIND, &key).await.unwrap(),
        Some(whole),
        "the rewritten row stays"
    );
    settle(&r, &o, &mut st, Some(&hook)).await;
    assert!(inner.get_derived(BLOB_KIND, &key).await.unwrap().is_none());
}

/// `repair drop --kind blob-trigrams-v2` (and the tree kind) clears both of
/// its columns, keyframes with patches, before deleting the rows; `verify`
/// and `repair rederive` see the keys only segments hold.
#[tokio::test]
async fn repair_and_verify_see_sealed_content_keys() {
    let r = repo();
    let ids = chain(&r, 9).await;
    let head = *ids.last().unwrap();
    let want = answers(&r, head).await;
    let mut st = CompactState::default();
    let hook = feature_hook(Arc::default());
    settle(&r, &opts(Mode::Retire), &mut st, Some(&hook)).await;
    let n_blob = sealed(&r, COL_BLOB_TRIGRAMS).await.len() as u64;
    let n_rows = rows(&r)
        .await
        .keys()
        .filter(|(k, _)| *k == BLOB_KIND)
        .count() as u64;
    let full = crate::integrity::VerifyOptions {
        full: true,
        derived: KINDS.to_vec(),
        ..crate::integrity::VerifyOptions::default()
    };
    let v = crate::integrity::verify(&r, &full, &crate::integrity::Quiet)
        .await
        .unwrap();
    assert!(v.ok(), "{:?}", v.problems);
    assert_eq!(
        v.derived[BLOB_KIND].checked,
        n_blob + n_rows,
        "{:?}",
        v.derived
    );
    assert!(v.derived[TREE_KIND].checked >= sealed(&r, COL_TREE_TRIGRAMS).await.len() as u64);
    // A wrong value sealed (a row written wrong, then sealed and retired):
    // verify finds it through the segment, and rederive writes a row,
    // which wins.
    let r2 = repo();
    let ids2 = chain(&r2, 3).await;
    let l = live(&r2).await;
    let victim = rows(&r2)
        .await
        .into_iter()
        .find(|((kind, k), v)| *kind == BLOB_KIND && l.live(k) && v.first() == Some(&1))
        .unwrap()
        .0
         .1;
    let wrong = Bytes::from(BlobRow::Trigrams(vec![5, 6, 7]).encode());
    r2.row_meta()
        .put_derived(BLOB_KIND, &victim, wrong)
        .await
        .unwrap();
    let mut st2 = CompactState::default();
    settle(&r2, &opts(Mode::Retire), &mut st2, Some(&hook)).await;
    assert!(r2
        .row_meta()
        .get_derived(BLOB_KIND, &victim)
        .await
        .unwrap()
        .is_none());
    let v = crate::integrity::verify(&r2, &full, &crate::integrity::Quiet)
        .await
        .unwrap();
    assert_eq!(v.derived[BLOB_KIND].mismatched, 1, "{:?}", v.problems);
    let opts_r = crate::integrity::RederiveOptions {
        kinds: vec![BLOB_KIND],
        scope: crate::integrity::Scope::All,
        dry_run: false,
        max_problems: 100,
        jobs: 1,
        missing_only: false,
    };
    crate::integrity::rederive(&r2, &opts_r, &crate::integrity::Quiet)
        .await
        .unwrap();
    assert!(r2
        .row_meta()
        .get_derived(BLOB_KIND, &victim)
        .await
        .unwrap()
        .is_some());
    assert!(
        crate::integrity::verify(&r2, &full, &crate::integrity::Quiet)
            .await
            .unwrap()
            .ok()
    );
    let _ = ids2;
    // Drop: both columns of each kind cleared, the rows gone, the answers
    // derived again the same.
    crate::integrity::drop_kinds(&r, &[BLOB_KIND, TREE_KIND], false, &crate::integrity::Quiet)
        .await
        .unwrap();
    for col in [
        COL_BLOB_TRIGRAMS,
        COL_BLOB_KEYFRAME,
        COL_TREE_TRIGRAMS,
        COL_TREE_KEYFRAME,
    ] {
        assert!(sealed(&r, col).await.is_empty(), "column {col}");
    }
    assert!(rows(&r).await.is_empty());
    assert_eq!(answers(&r, head).await, want);
}

/// Rewrites one row (`rewrite`) just before the first value-conditional
/// delete of `blob-trigrams-v2` rows: a derivation racing a pass.
struct Racing {
    inner: Arc<MemoryMetaStore>,
    rewrite: Mutex<Option<(Hash, Bytes)>>,
}

#[async_trait::async_trait]
impl MetaStore for Racing {
    async fn delete_derived_values(&self, kind: &str, rows: &[(Hash, Bytes)]) -> Result<u64> {
        if kind == BLOB_KIND {
            let fire = {
                let mut w = self.rewrite.lock().unwrap();
                match &*w {
                    Some((k, _)) if rows.iter().any(|(r, _)| r == k) => w.take(),
                    _ => None,
                }
            };
            if let Some((k, v)) = fire {
                self.inner.put_derived(kind, &k, v).await?;
            }
        }
        self.inner.delete_derived_values(kind, rows).await
    }
    async fn put_changeset(&self, cs: &Changeset) -> Result<ChangesetId> {
        self.inner.put_changeset(cs).await
    }
    async fn get_changeset(&self, id: &ChangesetId) -> Result<Option<Changeset>> {
        self.inner.get_changeset(id).await
    }
    async fn get_changesets(&self, ids: &[ChangesetId]) -> Result<Vec<Option<Changeset>>> {
        self.inner.get_changesets(ids).await
    }
    fn supports_stored_at(&self) -> bool {
        self.inner.supports_stored_at()
    }

    async fn changesets_stored_at(&self, ids: &[ChangesetId]) -> Result<Vec<Option<u64>>> {
        self.inner.changesets_stored_at(ids).await
    }
    async fn list_changesets(
        &self,
        after: Option<ChangesetId>,
        limit: usize,
    ) -> Result<Vec<ChangesetId>> {
        self.inner.list_changesets(after, limit).await
    }
    async fn get_ref(&self, name: &str) -> Result<Option<ChangesetId>> {
        self.inner.get_ref(name).await
    }
    async fn cas_ref(
        &self,
        name: &str,
        expected: Option<ChangesetId>,
        new: Option<ChangesetId>,
    ) -> Result<bool> {
        self.inner.cas_ref(name, expected, new).await
    }
    async fn cas_ref_logged(
        &self,
        name: &str,
        expected: Option<ChangesetId>,
        new: Option<ChangesetId>,
        ctx: &leep_core::RefUpdateContext,
    ) -> Result<bool> {
        self.inner.cas_ref_logged(name, expected, new, ctx).await
    }
    async fn ref_log(
        &self,
        name: Option<&str>,
        before_seq: Option<u64>,
        limit: usize,
    ) -> Result<Vec<leep_core::RefLogEntry>> {
        self.inner.ref_log(name, before_seq, limit).await
    }
    async fn list_refs(&self) -> Result<BTreeMap<String, ChangesetId>> {
        self.inner.list_refs().await
    }
    async fn get_derived(&self, kind: &str, key: &Hash) -> Result<Option<Bytes>> {
        self.inner.get_derived(kind, key).await
    }
    async fn get_derived_many(&self, kind: &str, keys: &[Hash]) -> Result<Vec<Option<Bytes>>> {
        self.inner.get_derived_many(kind, keys).await
    }
    async fn get_derived_kinds(
        &self,
        reads: &[(&str, &[Hash])],
    ) -> Result<Vec<Vec<Option<Bytes>>>> {
        self.inner.get_derived_kinds(reads).await
    }
    async fn derived_present(&self, kind: &str, keys: &[Hash]) -> Result<Vec<bool>> {
        self.inner.derived_present(kind, keys).await
    }
    async fn put_derived(&self, kind: &str, key: &Hash, value: Bytes) -> Result<()> {
        self.inner.put_derived(kind, key, value).await
    }
    async fn put_derived_if_absent(&self, kind: &str, key: &Hash, value: Bytes) -> Result<Bytes> {
        self.inner.put_derived_if_absent(kind, key, value).await
    }
    async fn put_derived_many(&self, rows: &[leep_core::DerivedRow]) -> Result<()> {
        self.inner.put_derived_many(rows).await
    }
    async fn put_changeset_with_derived(
        &self,
        cs: &Changeset,
        rows: &[leep_core::DerivedRow],
    ) -> Result<ChangesetId> {
        self.inner.put_changeset_with_derived(cs, rows).await
    }
    async fn list_derived(
        &self,
        kind: &str,
        after: Option<Hash>,
        limit: usize,
    ) -> Result<Vec<(Hash, Bytes)>> {
        self.inner.list_derived(kind, after, limit).await
    }
    async fn list_derived_keys(
        &self,
        kind: &str,
        after: Option<Hash>,
        limit: usize,
    ) -> Result<Vec<Hash>> {
        self.inner.list_derived_keys(kind, after, limit).await
    }
    async fn count_derived(&self, kind: &str) -> Result<u64> {
        self.inner.count_derived(kind).await
    }
    async fn estimate_derived(&self, kind: &str) -> Result<leep_core::RowCount> {
        self.inner.estimate_derived(kind).await
    }
    async fn delete_derived_keys(&self, kinds: &[&str], keys: &[Hash]) -> Result<u64> {
        self.inner.delete_derived_keys(kinds, keys).await
    }
    async fn cas_derived(
        &self,
        kind: &str,
        key: &Hash,
        expected: Option<&[u8]>,
        new: Bytes,
    ) -> Result<bool> {
        self.inner.cas_derived(kind, key, expected, new).await
    }
    fn supports_leases(&self) -> bool {
        self.inner.supports_leases()
    }
    async fn lease(
        &self,
        key: &leep_core::LeaseKey,
        timing: leep_core::LeaseTiming,
    ) -> Result<Option<leep_core::Lease>> {
        self.inner.lease(key, timing).await
    }
    async fn acquire_lease(
        &self,
        claim: &leep_core::LeaseClaim<'_>,
        timing: leep_core::LeaseTiming,
    ) -> Result<leep_core::Lease> {
        self.inner.acquire_lease(claim, timing).await
    }
    async fn renew_leases(
        &self,
        holder: &str,
        held: &[(leep_core::LeaseKey, u64)],
        timing: leep_core::LeaseTiming,
    ) -> Result<Vec<Option<Duration>>> {
        self.inner.renew_leases(holder, held, timing).await
    }
    async fn release_lease(
        &self,
        key: &leep_core::LeaseKey,
        holder: &str,
        epoch: u64,
    ) -> Result<bool> {
        self.inner.release_lease(key, holder, epoch).await
    }
}

/// A row marked to seal again whose row then goes (deleted here, as
/// retention or `repair drop` would) is forgotten at the next listing: it
/// does not make every later listing seal at once, below the thresholds.
#[tokio::test]
async fn a_stale_reseal_mark_does_not_bypass_the_seal_threshold() {
    let r = repo();
    let ids = chain(&r, 9).await;
    let head = *ids.last().unwrap();
    let mut st = CompactState::default();
    let hook = feature_hook(Arc::default());
    settle(&r, &opts(Mode::Retire), &mut st, Some(&hook)).await;
    let lease = acquire_for(&r, "test").await.unwrap();
    drop_columns(
        &r,
        &lease,
        FAMILY_CONTENT,
        &[COL_BLOB_KEYFRAME, COL_TREE_KEYFRAME],
    )
    .await
    .unwrap();
    crate::gc_lease::release(lease, Ok(())).await.unwrap();
    // A search writes whole rows for the patched blobs it probes.
    answers(&r, head).await;
    let restored: Vec<(&'static str, Hash)> = rows(&r).await.into_keys().collect();
    assert!(restored.iter().any(|(k, _)| *k == BLOB_KIND));
    let hold = CompactOptions {
        seal_rows: 1_000,
        idle_rows: 1_000,
        ..opts(Mode::Retire)
    };
    // This pass marks them to seal again (their sealed patches cannot be
    // resolved); then their rows go.
    pass(&r, &hold, &mut st, Some(&hook)).await;
    for (kind, key) in &restored {
        r.row_meta()
            .delete_derived_keys(&[kind], &[*key])
            .await
            .unwrap();
    }
    // A new land: a few unsealed rows, far below the thresholds.
    let one = Files::from([(
        "src/d3/f4.rs".to_string(),
        file("fn later() { fresh_token }\n".repeat(5)),
    )]);
    let id = commit_files(&r, &[head], &one).await;
    r.meta()
        .cas_ref("main", Some(head), Some(id))
        .await
        .unwrap();
    r.derive_search(id).await.unwrap();
    let hold = CompactOptions {
        content_now: Some(now() + 10),
        ..hold
    };
    for _ in 0..3 {
        let p = pass(&r, &hold, &mut st, Some(&hook)).await;
        let c = p.family(codec::FAMILY_CONTENT_NAME).cloned().unwrap();
        assert_eq!(c.sealed_segments, 0, "{c:?}");
    }
}

/// A blob held by two directories (and by two versions of a directory) is
/// numbered once, after the first directory that holds it, and is live.
#[tokio::test]
async fn a_file_shared_across_directories_is_numbered_once() {
    let r = repo();
    let body = file("fn shared() { same_bytes }\n".repeat(4));
    let mut files = Files::new();
    files.insert("a/x.rs".into(), body.clone());
    files.insert("b/y.rs".into(), body.clone());
    files.insert("b/z.rs".into(), file("fn z() {}\n".into()));
    let base = commit_files(&r, &[], &files).await;
    let next = commit_files(
        &r,
        &[base],
        &Files::from([("b/z.rs".to_string(), file("fn z2() {}\n".into()))]),
    )
    .await;
    r.meta().cas_ref("main", None, Some(base)).await.unwrap();
    r.meta()
        .cas_ref("main", Some(base), Some(next))
        .await
        .unwrap();
    let blob = Hash::of_blob(&body.0);
    for keep in [None, Some(Duration::from_secs(3600))] {
        let l = r.content_live(keep, Duration::ZERO, now()).await.unwrap();
        assert!(l.live(&blob));
        let root = r.root_tree(next).await.unwrap();
        let at = l.order(&blob).unwrap();
        assert!(at > l.order(&root).unwrap());
        // `a/` comes first in the walk: the shared file sits right after it.
        let node = r.read_tree(root).await.unwrap();
        let leep_core::TreeEntry::Dir { tree: a } = node.entries["a"] else {
            panic!()
        };
        assert_eq!(l.order(&a).unwrap() + 1, at);
    }
}

/// Every land makes a new version of each directory above its files. The
/// walk of a window of them keeps a subdirectory once, where it is first
/// found, not in every version of its parent: that cost the lands times how
/// wide the directory is (a gigabyte for 60,000 lands of two files under
/// directories of a few hundred). What it finds live is every tree and file
/// of every head all the same.
#[tokio::test]
async fn the_live_walk_keeps_a_subdirectory_once_however_many_versions_hold_it() {
    const WIDE: usize = 60;
    const LANDS: usize = 40;
    let r = repo();
    let files: Files = (0..WIDE)
        .map(|d| (format!("agents/a{d}/f"), file(format!("agent {d}\n"))))
        .collect();
    let mut ids = vec![commit_files(&r, &[], &files).await];
    r.meta().cas_ref("main", None, Some(ids[0])).await.unwrap();
    for i in 0..LANDS {
        let one = Files::from([(format!("agents/a{i}/f"), file(format!("land {i}\n")))]);
        let id = commit_files(&r, &ids[i..], &one).await;
        r.meta()
            .cas_ref("main", Some(ids[i]), Some(id))
            .await
            .unwrap();
        ids.push(id);
    }

    let held = live_is_what_each_head_holds(&r, &ids).await;
    let listed = r.live_walk_listed(&ids).await.unwrap();
    assert!(
        listed <= held.len(),
        "the walk keeps {listed} hashes of the {} its {} heads hold",
        held.len(),
        ids.len()
    );
}

/// Asserts that the live walk of the window finds every tree and file of
/// each head of `ids` (all its heads), walked one head at a time, and
/// nothing else, and numbers them without a gap; returns them.
async fn live_is_what_each_head_holds(r: &Repo, ids: &[ChangesetId]) -> HashSet<Hash> {
    let mut held: HashSet<Hash> = HashSet::new();
    for id in ids {
        let mut dirs = vec![r.root_tree(*id).await.unwrap()];
        while let Some(d) = dirs.pop() {
            held.insert(d);
            for e in r.read_tree(d).await.unwrap().entries.values() {
                match *e {
                    leep_core::TreeEntry::Dir { tree } => dirs.push(tree),
                    leep_core::TreeEntry::File { content, .. } => {
                        held.insert(content);
                    }
                }
            }
        }
    }
    let live = r
        .content_live(Some(Duration::from_secs(3600)), Duration::ZERO, now())
        .await
        .unwrap();
    let mut places: Vec<u32> = held
        .iter()
        .map(|k| live.order(k).expect("held by a head, so live"))
        .collect();
    places.sort_unstable();
    assert_eq!(places, (0..live.live_count() as u32).collect::<Vec<_>>());
    held
}

/// A subdirectory `t` with one of its own, under `at`.
fn shared_dir(at: &str) -> Files {
    Files::from([
        (format!("{at}f"), file("shared f\n".into())),
        (format!("{at}t/g"), file("shared g\n".into())),
        (format!("{at}t/u/h"), file("shared h\n".into())),
    ])
}

/// One subdirectory held at several depths, by one head and by several,
/// whichever of them the walk meets first.
#[tokio::test]
async fn a_subdirectory_at_several_depths_is_live_with_all_below_it() {
    let one_head: Files = ["a/b/c/s/", "m/s/", "z/y/s/"]
        .iter()
        .flat_map(|at| shared_dir(at))
        .collect();
    let deep = shared_dir("a/b/c/s/");
    let shallow = shared_dir("s/");
    for heads in [
        vec![&one_head],
        vec![&deep, &shallow],
        vec![&shallow, &deep],
        vec![&deep, &one_head, &shallow],
    ] {
        let r = repo();
        let mut ids = Vec::new();
        for (i, files) in heads.into_iter().enumerate() {
            let id = commit_files(&r, &[], files).await;
            r.meta()
                .cas_ref(&format!("h{i}"), None, Some(id))
                .await
                .unwrap();
            ids.push(id);
        }
        live_is_what_each_head_holds(&r, &ids).await;
    }
}

/// The root of one head is a subdirectory of another, met before it or
/// after it.
#[tokio::test]
async fn a_root_that_is_another_heads_subdirectory_is_live_with_all_below_it() {
    let root = shared_dir("");
    let mut above = shared_dir("d/s/");
    above.insert("d/own".into(), file("own\n".into()));
    for heads in [[&root, &above], [&above, &root]] {
        let r = repo();
        let mut ids = Vec::new();
        for (i, files) in heads.into_iter().enumerate() {
            let id = commit_files(&r, &[], files).await;
            r.meta()
                .cas_ref(&format!("h{i}"), None, Some(id))
                .await
                .unwrap();
            ids.push(id);
        }

        live_is_what_each_head_holds(&r, &ids).await;
    }
}

/// A level of over a thousand narrow directories, then versions of a wide
/// one: several batches and reads of the walk.
#[tokio::test]
async fn a_level_of_narrow_then_wide_directories_is_live_whole() {
    let r = repo();
    let mut files: Files = (0..1100)
        .map(|d| (format!("n{d:04}/f"), file(format!("narrow {d}\n"))))
        .collect();
    files.extend((0..300).map(|f| (format!("wide/f{f}"), file(format!("wide {f}\n")))));
    let mut ids = vec![commit_files(&r, &[], &files).await];
    r.meta().cas_ref("main", None, Some(ids[0])).await.unwrap();
    for i in 0..5 {
        let one = Files::from([(format!("wide/f{i}"), file(format!("again {i}\n")))]);
        let id = commit_files(&r, &ids[i..], &one).await;
        r.meta()
            .cas_ref("main", Some(ids[i]), Some(id))
            .await
            .unwrap();
        ids.push(id);
    }
    live_is_what_each_head_holds(&r, &ids).await;
}

/// Random heads that share subtrees at random depths (a head's root may be
/// another head's subdirectory, and one subtree may sit at several depths
/// of one head), with new versions of some heads: the live walk finds
/// every tree and file a plain walk of each head finds, and nothing else.
#[tokio::test]
async fn random_shared_trees_are_live_whole() {
    use crate::land_fast_tests::Rng;
    const SEEDS: u64 = 40;
    for seed in 0..SEEDS {
        let mut rng = Rng::new(seed);
        let name = |rng: &mut Rng| ["a", "b", "c", "d", "e"][rng.below(5)].to_string();
        let path = |rng: &mut Rng, depth: usize| -> String {
            (0..depth).map(|_| format!("{}/", name(rng))).collect()
        };
        // Subtrees to share, each a few files up to three deep.
        let shared: Vec<Files> = (0..1 + rng.below(4))
            .map(|s| {
                (0..1 + rng.below(5))
                    .map(|f| {
                        let at = {
                            let d = rng.below(3);
                            path(&mut rng, d)
                        };
                        (format!("{at}s{s}f{f}"), file(format!("shared {s} {f}\n")))
                    })
                    .collect()
            })
            .collect();
        let r = repo();
        let mut ids = Vec::new();
        for h in 0..2 + rng.below(4) {
            // Mounted at the root, a shared subtree is the whole head.
            let mut files = Files::new();
            for _ in 0..rng.below(4) {
                let at = {
                    let d = rng.below(5);
                    path(&mut rng, d)
                };
                let s = &shared[rng.below(shared.len())];
                files.extend(s.iter().map(|(p, f)| (format!("{at}{p}"), f.clone())));
            }
            for f in 0..rng.below(4) {
                let at = {
                    let d = rng.below(4);
                    path(&mut rng, d)
                };
                let body = format!("head {h} file {f} {}\n", rng.below(3));
                files.insert(format!("{at}own{f}"), file(body));
            }
            if files.is_empty() {
                files = shared[0].clone();
            }
            let mut id = commit_files(&r, &[], &files).await;
            r.meta()
                .cas_ref(&format!("h{h}"), None, Some(id))
                .await
                .unwrap();
            ids.push(id);
            // New versions of the head: each rewrites the directories above
            // one file, and keeps the rest of the tree.
            for v in 0..rng.below(3) {
                let at = {
                    let d = rng.below(4);
                    path(&mut rng, d)
                };
                let one = Files::from([(format!("{at}v"), file(format!("{h} {v}\n")))]);
                let next = commit_files(&r, &[id], &one).await;
                r.meta()
                    .cas_ref(&format!("h{h}"), Some(id), Some(next))
                    .await
                    .unwrap();
                ids.push(next);
                id = next;
            }
        }
        live_is_what_each_head_holds(&r, &ids).await;
    }
}
