//! Packed filesystem stores: reads, listings, deletes and repacks, including
//! repacks killed at every step.

use std::collections::BTreeMap;
use std::path::Path;
use std::sync::{Arc, Mutex};

use bytes::Bytes;
use leep_core::memory::check_blob_store_contract;
use leep_core::{BlobStore, Error, Hash, TreeNode};

use crate::pack::{self, IdxEntry, PackIndex};
use crate::{plan_merge, FsBlobStore, RepackMode, RepackOptions, RepackReport, RepackStep};

/// Versions of a growing file: each a small edit of the one before.
fn versions(n: usize) -> Vec<Bytes> {
    let mut text = String::new();
    (0..n)
        .map(|i| {
            text.push_str(&format!(
                "line {i}: the quick brown fox jumps over the lazy dog\n"
            ));
            Bytes::from(text.clone())
        })
        .collect()
}

/// Each version based on the one before it, as the history walk would say.
fn chain_hints(hashes: &[Hash]) -> Vec<(Hash, Option<Hash>)> {
    hashes
        .iter()
        .enumerate()
        .map(|(i, h)| (*h, i.checked_sub(1).map(|p| hashes[p])))
        .collect()
}

async fn repack(store: &FsBlobStore, hints: Vec<(Hash, Option<Hash>)>) -> RepackReport {
    store
        .repack_publish(hints, RepackOptions::default())
        .await
        .unwrap()
        .finish()
        .await
        .unwrap()
}

const INCREMENTAL: RepackMode = RepackMode::Incremental {
    factor: 2,
    max_packs: 8,
};

async fn repack_incremental(store: &FsBlobStore, hints: Vec<(Hash, Option<Hash>)>) -> RepackReport {
    let opts = RepackOptions {
        mode: INCREMENTAL,
        ..RepackOptions::default()
    };
    store
        .repack_publish(hints, opts)
        .await
        .unwrap()
        .finish()
        .await
        .unwrap()
}

fn files_named(root: &Path, pred: impl Fn(&str) -> bool) -> Vec<String> {
    let mut out = Vec::new();
    let mut stack = vec![root.to_path_buf()];
    while let Some(d) = stack.pop() {
        for e in std::fs::read_dir(&d).into_iter().flatten().flatten() {
            let p = e.path();
            if p.is_dir() {
                stack.push(p);
            } else if pred(&e.file_name().to_string_lossy()) {
                out.push(p.display().to_string());
            }
        }
    }
    out.sort();
    out
}

fn loose_count(root: &Path) -> usize {
    files_named(root, |n| {
        n.len() == 62 && n.bytes().all(|c| c.is_ascii_hexdigit())
    })
    .len()
}

fn pack_ids(root: &Path) -> Vec<String> {
    crate::packset::published_ids(&root.join("packs")).unwrap()
}

fn index_of(root: &Path) -> PackIndex {
    let ids = pack_ids(root);
    assert_eq!(ids.len(), 1, "one pack");
    let bytes = std::fs::read(root.join("packs").join(format!("{}.idx", ids[0]))).unwrap();
    PackIndex::decode(bytes).unwrap()
}

async fn list_all(store: &dyn BlobStore, page: usize) -> Vec<leep_core::BlobMeta> {
    let mut out = Vec::new();
    let mut after = None;
    loop {
        let batch = store.list_page(after, page).await.unwrap();
        let Some(last) = batch.last() else {
            return out;
        };
        after = Some(last.hash);
        out.extend(batch);
    }
}

#[tokio::test]
async fn packed_store_passes_the_contract() {
    let dir = tempfile::tempdir().unwrap();
    let store = FsBlobStore::new(dir.path());
    check_blob_store_contract(&store).await;
    let report = repack(&store, Vec::new()).await;
    assert!(report.objects > 10, "{report:?}");
    assert_eq!(loose_count(dir.path()), 0, "every loose copy went");
    // Again on the packed store (its objects are now packed, deletes become
    // tombstones), and from a second handle as another process would see it.
    check_blob_store_contract(&store).await;
    check_blob_store_contract(&FsBlobStore::new(dir.path())).await;
    repack(&store, Vec::new()).await;
    check_blob_store_contract(&FsBlobStore::with_decoded_cache(dir.path(), 0)).await;
}

#[tokio::test]
async fn quiet_fault_wrapper_passes_the_contract_on_a_packed_store() {
    use leep_testkit::{FaultPlan, FaultyBlobStore};
    let dir = tempfile::tempdir().unwrap();
    let store = FsBlobStore::new(dir.path());
    check_blob_store_contract(&store).await;
    repack(&store, Vec::new()).await;
    let faulty = FaultyBlobStore::new(Arc::new(store), FaultPlan::new(1));
    check_blob_store_contract(&faulty).await;
}

#[tokio::test]
async fn reads_after_repack_equal_the_originals_and_deltas_are_used() {
    let dir = tempfile::tempdir().unwrap();
    let store = FsBlobStore::new(dir.path());
    let mut originals: BTreeMap<Hash, Bytes> = BTreeMap::new();
    let vs = versions(80);
    let mut chain = Vec::new();
    for v in &vs {
        let h = store.put(v.clone()).await.unwrap();
        originals.insert(h, v.clone());
        chain.push(h);
    }
    // A tree node, an empty blob, a large incompressible-ish blob.
    let node = TreeNode::default();
    let node_bytes = Bytes::from(node.encode());
    store
        .put_with_hash(node.hash(), node_bytes.clone())
        .await
        .unwrap();
    originals.insert(node.hash(), node_bytes);
    let empty = store.put(Bytes::new()).await.unwrap();
    originals.insert(empty, Bytes::new());
    let big: Vec<u8> = (0..3_000_000u32)
        .map(|i| (i.wrapping_mul(2_654_435_761) >> 13) as u8)
        .collect();
    let big = Bytes::from(big);
    originals.insert(store.put(big.clone()).await.unwrap(), big);

    let loose_bytes: u64 = originals.values().map(|b| b.len() as u64).sum();
    let report = repack(&store, chain_hints(&chain)).await;
    assert_eq!(report.objects, originals.len() as u64);
    assert_eq!(report.loose_before, originals.len() as u64);
    assert_eq!(report.loose_removed, originals.len() as u64);
    assert_eq!((report.loose_after, report.loose_kept), (0, 0));
    assert_eq!(report.logical_bytes, loose_bytes);
    assert!(
        report.deltas >= 70,
        "similar versions are deltas: {report:?}"
    );
    let versions_bytes: u64 = vs.iter().map(|v| v.len() as u64).sum();
    assert!(
        report.pack_bytes < 3_100_000 + versions_bytes / 20,
        "the versions shrink: {report:?}"
    );
    assert_eq!(loose_count(dir.path()), 0);

    // Fresh handle (nothing cached), byte for byte.
    for s in [
        FsBlobStore::new(dir.path()),
        FsBlobStore::with_decoded_cache(dir.path(), 0),
    ] {
        for (h, b) in &originals {
            assert_eq!(s.get(h).await.unwrap().as_ref(), Some(b), "{h}");
            assert!(s.contains(h).await.unwrap());
        }
    }
    // `get_many` over a fresh handle (prefetching whole chains, split over
    // tasks) answers each in order, with packed, loose, repeated and absent
    // hashes mixed.
    let loose = store
        .put(Bytes::from_static(b"loose after the repack"))
        .await
        .unwrap();
    let absent = Hash::of_blob(b"never stored");
    let mut asked: Vec<Hash> = originals.keys().rev().copied().collect();
    asked.extend([loose, absent, chain[3], absent]);
    for s in [
        FsBlobStore::new(dir.path()),
        FsBlobStore::with_decoded_cache(dir.path(), 0),
    ] {
        let got = s.get_many(&asked).await.unwrap();
        assert_eq!(got.len(), asked.len());
        for (h, b) in asked.iter().zip(&got) {
            let want = match originals.get(h) {
                Some(b) => Some(b.clone()),
                None if *h == loose => Some(Bytes::from_static(b"loose after the repack")),
                None => None,
            };
            assert_eq!(b, &want, "{h}");
        }
    }
    // Chains are capped, and every base precedes its delta.
    let idx = index_of(dir.path());
    assert_eq!(
        idx.magic(),
        pack::IDX_MAGIC,
        "new packs use the compact index"
    );
    for e in idx.iter() {
        let mut depth = 0;
        let mut cur = e;
        while let Some(b) = cur.base {
            let base = idx.entry(b);
            assert!(base.offset < cur.offset);
            cur = base;
            depth += 1;
        }
        assert!(depth <= pack::MAX_CHAIN, "depth {depth}");
    }
    assert!(idx.iter().any(|e| e.base.is_some()));
}

#[tokio::test]
async fn listing_merges_loose_and_packed_with_logical_sizes() {
    let dir = tempfile::tempdir().unwrap();
    let store = FsBlobStore::new(dir.path());
    let mut sizes = BTreeMap::new();
    for i in 0..30u32 {
        let b = Bytes::from(format!("packed {i} ").repeat(50 + i as usize));
        sizes.insert(store.put(b.clone()).await.unwrap(), b.len() as u64);
    }
    repack(&store, Vec::new()).await;
    for i in 0..30u32 {
        let b = Bytes::from(format!("loose {i}"));
        sizes.insert(store.put(b.clone()).await.unwrap(), b.len() as u64);
    }
    // Packed and loose at once: listed once.
    store
        .put(Bytes::from("packed 3 ".repeat(53)))
        .await
        .unwrap();
    let all = list_all(&store, 1000).await;
    assert!(
        all.windows(2).all(|w| w[0].hash < w[1].hash),
        "ascending, no repeats"
    );
    let listed: BTreeMap<Hash, u64> = all.iter().map(|m| (m.hash, m.size)).collect();
    assert_eq!(listed, sizes, "complete, with logical sizes");
    for page in [1, 3, 7] {
        assert_eq!(list_all(&store, page).await, all, "page {page}");
    }
    let mid = all[29].hash;
    assert_eq!(store.list_page(Some(mid), 5).await.unwrap(), all[30..35]);
}

#[tokio::test]
async fn packed_objects_keep_their_age_and_a_reput_refreshes_it() {
    let dir = tempfile::tempdir().unwrap();
    let store = FsBlobStore::new(dir.path());
    let h = store.put(Bytes::from("old orphan")).await.unwrap();
    let old = std::time::SystemTime::now() - std::time::Duration::from_secs(72 * 3600);
    std::fs::File::options()
        .write(true)
        .open(store.path_for(&h))
        .unwrap()
        .set_modified(old)
        .unwrap();
    let want = crate::fs::unix_secs(old);
    repack(&store, Vec::new()).await;
    assert_eq!(store.list_page(None, 10).await.unwrap()[0].modified, want);
    repack(&store, Vec::new()).await;
    assert_eq!(
        store.list_page(None, 10).await.unwrap()[0].modified,
        want,
        "a second repack does not make it young"
    );
    store.put(Bytes::from("old orphan")).await.unwrap();
    let now = crate::fs::unix_secs(std::time::SystemTime::now()).unwrap();
    assert!(
        store.list_page(None, 10).await.unwrap()[0]
            .modified
            .unwrap()
            >= now - 5
    );
}

#[tokio::test]
async fn tombstones_hide_packed_objects_and_a_full_repack_drops_them() {
    let dir = tempfile::tempdir().unwrap();
    let store = FsBlobStore::new(dir.path());
    let vs = versions(10);
    let mut hashes = Vec::new();
    for v in &vs {
        hashes.push(store.put(v.clone()).await.unwrap());
    }
    repack(&store, chain_hints(&hashes)).await;
    // Delete bases of later deltas: the deltas still read.
    let doomed = [hashes[0], hashes[4], hashes[5]];
    let other = FsBlobStore::new(dir.path());
    assert!(other.contains(&hashes[4]).await.unwrap());
    for h in &doomed {
        store.delete(h).await.unwrap();
        store.delete(h).await.unwrap();
    }
    for s in [&store, &other] {
        for (i, h) in hashes.iter().enumerate() {
            let gone = doomed.contains(h);
            assert_eq!(s.contains(h).await.unwrap(), !gone, "contains {i}");
            assert_eq!(s.get(h).await.unwrap().is_none(), gone, "get {i}");
            if !gone {
                assert_eq!(s.get(h).await.unwrap().unwrap(), vs[i]);
            }
        }
        let expect: Vec<bool> = hashes.iter().map(|h| !doomed.contains(h)).collect();
        assert_eq!(
            s.contains_many(&hashes).await.unwrap(),
            expect,
            "contains_many"
        );
        let listed: Vec<Hash> = list_all(s, 3).await.iter().map(|m| m.hash).collect();
        assert_eq!(listed.len(), hashes.len() - doomed.len());
        assert!(doomed.iter().all(|h| !listed.contains(h)));
    }
    // An upload rescuing a deleted blob wins over the tombstone.
    store.put(vs[5].clone()).await.unwrap();
    assert_eq!(other.get(&hashes[5]).await.unwrap().unwrap(), vs[5]);
    assert!(other.contains(&hashes[5]).await.unwrap());

    let report = repack(&store, chain_hints(&hashes)).await;
    assert_eq!(report.dropped_tombstoned, 2, "{report:?}");
    assert_eq!(report.objects, 8);
    assert!(
        !dir.path().join("packs/tombstones").exists(),
        "no tombstones refer to the new pack"
    );
    for s in [&store, &other, &FsBlobStore::new(dir.path())] {
        for (i, h) in hashes.iter().enumerate() {
            let gone = doomed.contains(h) && *h != hashes[5];
            assert_eq!(s.get(h).await.unwrap().is_none(), gone, "after repack {i}");
        }
    }
    assert_eq!(index_of(dir.path()).len(), 8);
}

/// The first repack makes `packs/` and deletes the loose copies it packed:
/// the store root, which holds the new directory's entry, is synced before
/// the first loose copy is removed.
#[tokio::test]
async fn the_first_repack_syncs_the_store_root_before_removing_loose_copies() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path().join("store");
    let writer = FsBlobStore::new(&root);
    let vs = versions(3);
    let mut hashes = Vec::new();
    for v in &vs {
        hashes.push(writer.put(v.clone()).await.unwrap());
    }
    assert!(!root.join("packs").exists() || pack_ids(&root).is_empty());
    let before = crate::packset::synced::count(&root);
    let at_removal = Arc::new(Mutex::new(None));
    let seen = at_removal.clone();
    let root2 = root.clone();
    let opts = RepackOptions {
        hook: Some(Arc::new(move |s| {
            if s == RepackStep::RemovingLoose(1) {
                *seen.lock().unwrap() = Some(crate::packset::synced::count(&root2));
            }
            Ok(())
        })),
        ..RepackOptions::default()
    };
    let store = FsBlobStore::new(&root);
    let report = store
        .repack_publish(chain_hints(&hashes), opts)
        .await
        .unwrap()
        .finish()
        .await
        .unwrap();
    assert_eq!(report.loose_removed, 3);
    let synced = at_removal.lock().unwrap().expect("loose copies removed");
    assert!(
        synced > before,
        "the root was not synced before a loose copy went"
    );
}

#[tokio::test]
async fn a_corrupt_pack_entry_is_a_storage_error_not_wrong_bytes() {
    let dir = tempfile::tempdir().unwrap();
    let store = FsBlobStore::new(dir.path());
    let vs = versions(4);
    let mut hashes = Vec::new();
    for v in &vs {
        hashes.push(store.put(v.clone()).await.unwrap());
    }
    repack(&store, chain_hints(&hashes)).await;
    let idx = index_of(dir.path());
    let id = &pack_ids(dir.path())[0];
    let path = dir.path().join("packs").join(format!("{id}.pack"));
    let mut bytes = std::fs::read(&path).unwrap();
    // Damage the payload of the first version, the base of all others.
    let e = idx.find(&hashes[0]).unwrap();
    let at = (e.offset + e.stored_len - 2) as usize;
    bytes[at] ^= 0x40;
    std::fs::write(&path, &bytes).unwrap();
    let fresh = FsBlobStore::with_decoded_cache(dir.path(), 0);
    for h in &hashes {
        match fresh.get(h).await {
            Err(Error::Storage(msg)) => assert!(msg.contains("corrupt"), "{msg}"),
            other => panic!("expected a storage error, got {other:?}"),
        }
    }
    // A damaged index is refused too.
    let idx_path = dir.path().join("packs").join(format!("{id}.idx"));
    let mut ib = std::fs::read(&idx_path).unwrap();
    ib[60] ^= 1;
    std::fs::write(&idx_path, &ib).unwrap();
    assert!(matches!(
        FsBlobStore::new(dir.path()).get(&hashes[1]).await,
        Err(Error::Storage(_))
    ));
}

/// A walk's reads of packed objects (`get_many_passing`) leave the decoded
/// cache as it was, and still start from what it holds: a delta whose base
/// is cached decodes without reading the frames below it.
#[tokio::test]
async fn passing_reads_use_the_decoded_cache_and_leave_it_as_it_was() {
    let dir = tempfile::tempdir().unwrap();
    let store = FsBlobStore::new(dir.path());
    let vs = versions(6);
    let mut hashes = Vec::new();
    for v in &vs {
        hashes.push(store.put(v.clone()).await.unwrap());
    }
    repack(&store, chain_hints(&hashes)).await;
    let s = FsBlobStore::new(dir.path());
    assert_eq!(s.get(&hashes[2]).await.unwrap(), Some(vs[2].clone()));
    let held = s.packs.decoded_held();
    assert!(held.0 >= 1, "{held:?}");
    let got = s.get_many_passing(&hashes).await.unwrap();
    assert_eq!(got, vs.iter().cloned().map(Some).collect::<Vec<_>>());
    assert_eq!(s.packs.decoded_held(), held, "nothing new is kept");
    // Damage the first version, the base of every other: what is cached
    // still answers, and so does a delta on top of it, but a store with
    // nothing cached cannot read it.
    let idx = index_of(dir.path());
    assert!(
        idx.find(&hashes[3]).unwrap().base.is_some(),
        "a delta chain"
    );
    let id = &pack_ids(dir.path())[0];
    let path = dir.path().join("packs").join(format!("{id}.pack"));
    let mut bytes = std::fs::read(&path).unwrap();
    let e = idx.find(&hashes[0]).unwrap();
    bytes[(e.offset + e.stored_len - 2) as usize] ^= 0x40;
    std::fs::write(&path, &bytes).unwrap();
    let got = s.get_many_passing(&[hashes[2], hashes[3]]).await.unwrap();
    assert_eq!(got, vec![Some(vs[2].clone()), Some(vs[3].clone())]);
    assert_eq!(s.packs.decoded_held(), held);
    let fresh = FsBlobStore::with_decoded_cache(dir.path(), 0);
    assert!(matches!(
        fresh.get_many_passing(&[hashes[3], hashes[4]]).await,
        Err(Error::Storage(_))
    ));
}

/// A pack written by hand from the layout in docs/FORMATS.md: a raw-block
/// zstd frame and a delta frame against it, with an index in each layout.
/// Readers must keep reading both.
#[tokio::test]
async fn hand_written_pack_reads() {
    let base = b"the quick brown fox jumps over the lazy dog".repeat(4);
    let mut data = base.clone();
    data.extend_from_slice(b" and again");
    let mut whole = vec![0x28, 0xb5, 0x2f, 0xfd, 0x20, 0xac, 0x61, 0x05, 0x00];
    whole.extend_from_slice(&base);
    let delta: &[u8] = &[
        0x28, 0xb5, 0x2f, 0xfd, 0x20, 0xb6, 0x8d, 0x00, 0x00, 0x50, 0x20, 0x61, 0x6e, 0x64, 0x20,
        0x61, 0x67, 0x61, 0x69, 0x6e, 0x01, 0x00, 0x29, 0x47, 0x29, 0x20,
    ];
    let mut packfile = b"LEEPPAK1".to_vec();
    packfile.extend_from_slice(&whole);
    packfile.extend_from_slice(delta);
    let (hb, hd) = (Hash::of_blob(&base), Hash::of_blob(&data));
    let entries = vec![
        IdxEntry {
            hash: hb,
            offset: 8,
            stored_len: whole.len() as u64,
            len: base.len() as u64,
            base: None,
            modified: 1_000,
        },
        IdxEntry {
            hash: hd,
            offset: 8 + whole.len() as u64,
            stored_len: delta.len() as u64,
            len: data.len() as u64,
            base: Some(0),
            modified: 2_000,
        },
    ];
    let pack_len = packfile.len() as u64;
    let pack_hash = *blake3::hash(&packfile).as_bytes();
    for idx in [
        pack::encode_idx1(pack_len, pack_hash, &entries),
        PackIndex::encode(pack_len, pack_hash, &entries).unwrap(),
    ] {
        let id = pack::pack_id(&idx);
        let dir = tempfile::tempdir().unwrap();
        let packs = dir.path().join("packs");
        std::fs::create_dir_all(&packs).unwrap();
        std::fs::write(packs.join(format!("{id}.pack")), &packfile).unwrap();
        std::fs::write(packs.join(format!("{id}.idx")), &idx).unwrap();
        let store = FsBlobStore::new(dir.path());
        assert_eq!(store.get(&hd).await.unwrap().unwrap(), data);
        assert_eq!(store.get(&hb).await.unwrap().unwrap(), base);
        let listed = store.list_page(None, 10).await.unwrap();
        assert_eq!(listed.len(), 2);
        assert!(listed.iter().all(|m| m.modified.is_some()));
        // The writer produces the same pack layout.
        let report = repack(&store, vec![(hb, None), (hd, Some(hb))]).await;
        assert_eq!((report.objects, report.deltas), (2, 1));
        let written =
            std::fs::read(packs.join(format!("{}.pack", report.pack_id.as_ref().unwrap())))
                .unwrap();
        assert_eq!(&written[..8], b"LEEPPAK1");
        let idx = index_of(dir.path());
        assert_eq!(idx.magic(), pack::IDX_MAGIC);
        assert_eq!(idx.find(&hd).unwrap().modified, 2_000);
    }
}

/// A pack whose index names a wrong length for an object reads as a
/// storage error, in either index layout, not a panic or an abort.
#[tokio::test]
async fn a_wrong_length_in_the_index_is_a_storage_error() {
    let base = b"the quick brown fox jumps over the lazy dog".repeat(4);
    let whole = pack::compress_whole(&base, 3).unwrap();
    let mut packfile = b"LEEPPAK1".to_vec();
    packfile.extend_from_slice(&whole);
    let hb = Hash::of_blob(&base);
    let pack_len = packfile.len() as u64;
    let pack_hash = *blake3::hash(&packfile).as_bytes();
    for len in [u64::MAX, base.len() as u64 + 1] {
        let entries = vec![IdxEntry {
            hash: hb,
            offset: 8,
            stored_len: whole.len() as u64,
            len,
            base: None,
            modified: 1_000,
        }];
        for idx in [
            pack::encode_idx1(pack_len, pack_hash, &entries),
            PackIndex::encode(pack_len, pack_hash, &entries).unwrap(),
        ] {
            let id = pack::pack_id(&idx);
            let dir = tempfile::tempdir().unwrap();
            let packs = dir.path().join("packs");
            std::fs::create_dir_all(&packs).unwrap();
            std::fs::write(packs.join(format!("{id}.pack")), &packfile).unwrap();
            std::fs::write(packs.join(format!("{id}.idx")), &idx).unwrap();
            let store = FsBlobStore::with_decoded_cache(dir.path(), 0);
            match store.get(&hb).await {
                Err(Error::Storage(msg)) => assert!(msg.contains("corrupt"), "{msg}"),
                other => panic!("expected a storage error, got {other:?}"),
            }
        }
    }
}

/// Write a pack whose index has the original `LEEPIDX1` layout, as stores
/// packed before `LEEPIDX2` hold. Each object is a delta against the one
/// before it. Returns the pack id.
fn write_idx1_pack(root: &Path, objects: &[(Bytes, i64)]) -> String {
    let mut packfile = b"LEEPPAK1".to_vec();
    let mut entries = Vec::new();
    for (i, (data, modified)) in objects.iter().enumerate() {
        let frame = match i.checked_sub(1) {
            Some(b) => pack::compress_delta(&objects[b].0, data, 9)
                .unwrap()
                .unwrap(),
            None => pack::compress_whole(data, 9).unwrap(),
        };
        entries.push(IdxEntry {
            hash: Hash::of_blob(data),
            offset: packfile.len() as u64,
            stored_len: frame.len() as u64,
            len: data.len() as u64,
            base: i.checked_sub(1).map(|b| b as u32),
            modified: *modified,
        });
        packfile.extend_from_slice(&frame);
    }
    let idx = pack::encode_idx1(
        packfile.len() as u64,
        *blake3::hash(&packfile).as_bytes(),
        &entries,
    );
    let id = pack::pack_id(&idx);
    let packs = root.join("packs");
    std::fs::create_dir_all(&packs).unwrap();
    std::fs::write(packs.join(format!("{id}.pack")), &packfile).unwrap();
    std::fs::write(packs.join(format!("{id}.idx")), &idx).unwrap();
    id
}

fn idx_magic(root: &Path, id: &str) -> Vec<u8> {
    std::fs::read(root.join("packs").join(format!("{id}.idx"))).unwrap()[..8].to_vec()
}

/// A deployed store holds `LEEPIDX1` packs; after this change it also gets
/// `LEEPIDX2` ones. Both read, list and take tombstones side by side, and a
/// full repack folds them into one new-format pack.
#[tokio::test]
async fn a_store_with_old_and_new_indexes_reads_lists_deletes_and_repacks() {
    let dir = tempfile::tempdir().unwrap();
    let vs = versions(30);
    // Versions 0..12 in an old pack, with recorded ages; 10 and 11 are also
    // in the new pack below.
    let old: Vec<(Bytes, i64)> = vs[..12]
        .iter()
        .enumerate()
        .map(|(i, v)| (v.clone(), 1_600_000_000 + i as i64))
        .collect();
    let old_id = write_idx1_pack(dir.path(), &old);
    let store = FsBlobStore::new(dir.path());
    let hashes: Vec<Hash> = vs.iter().map(|v| Hash::of_blob(v)).collect();
    for v in &vs[10..24] {
        store.put(v.clone()).await.unwrap();
    }
    // A repack packs everything it sees, so hide the old pack while writing
    // a new one that holds only 10..24.
    let packs = dir.path().join("packs");
    let aside = dir.path().join("old-pack-aside");
    std::fs::create_dir_all(&aside).unwrap();
    for ext in ["idx", "pack"] {
        let name = format!("{old_id}.{ext}");
        std::fs::rename(packs.join(&name), aside.join(&name)).unwrap();
    }
    let store = FsBlobStore::new(dir.path());
    let first = repack(&store, chain_hints(&hashes[10..24])).await;
    let new_id = first.pack_id.unwrap();
    for ext in ["idx", "pack"] {
        let name = format!("{old_id}.{ext}");
        std::fs::rename(aside.join(&name), packs.join(&name)).unwrap();
    }
    for v in &vs[24..] {
        store.put(v.clone()).await.unwrap();
    }
    assert_eq!(idx_magic(dir.path(), &old_id), b"LEEPIDX1");
    assert_eq!(idx_magic(dir.path(), &new_id), b"LEEPIDX2");
    assert_eq!(pack_ids(dir.path()).len(), 2);

    let store = FsBlobStore::new(dir.path());
    let check = |store: FsBlobStore, gone: Vec<Hash>| {
        let vs = vs.clone();
        let hashes = hashes.clone();
        async move {
            for (i, h) in hashes.iter().enumerate() {
                let got = store.get(h).await.unwrap();
                if gone.contains(h) {
                    assert!(got.is_none(), "{i} gone");
                    assert!(!store.contains(h).await.unwrap());
                } else {
                    assert_eq!(got.as_ref(), Some(&vs[i]), "{i}");
                    assert!(store.contains(h).await.unwrap());
                }
            }
            let want: BTreeMap<Hash, u64> = hashes
                .iter()
                .zip(&vs)
                .filter(|(h, _)| !gone.contains(h))
                .map(|(h, v)| (*h, v.len() as u64))
                .collect();
            for page in [1, 4, 1000] {
                let all = list_all(&store, page).await;
                let listed: BTreeMap<Hash, u64> = all.iter().map(|m| (m.hash, m.size)).collect();
                assert_eq!(listed, want, "page {page}");
                assert_eq!(all.len(), want.len(), "listed once each");
            }
            list_all(&store, 1000).await
        }
    };
    let listed = check(FsBlobStore::with_decoded_cache(dir.path(), 0), vec![]).await;
    // Ages of objects only in the old pack come from its records.
    let age = |h: &Hash| listed.iter().find(|m| m.hash == *h).unwrap().modified;
    assert_eq!(age(&hashes[3]), Some(1_600_000_003));

    // Delete the base of the old pack's chain, an object in both packs and
    // one only in the new pack.
    let doomed = vec![hashes[0], hashes[11], hashes[15]];
    for h in &doomed {
        store.delete(h).await.unwrap();
    }
    let tombstones = std::fs::read_to_string(packs.join("tombstones")).unwrap();
    let mut lines: Vec<&str> = tombstones.lines().collect();
    lines.sort();
    let mut want = vec![
        format!("{old_id} {}", hashes[0]),
        format!("{old_id} {}", hashes[11]),
        format!("{new_id} {}", hashes[11]),
        format!("{new_id} {}", hashes[15]),
    ];
    want.sort();
    assert_eq!(lines, want);
    check(FsBlobStore::new(dir.path()), doomed.clone()).await;
    check(store.clone(), doomed.clone()).await;

    // A full repack converts everything to one new-format pack.
    let report = repack(&store, chain_hints(&hashes)).await;
    assert_eq!(report.packs_before, 2);
    assert_eq!(report.objects, 27, "{report:?}");
    assert_eq!(report.dropped_tombstoned, 3, "{report:?}");
    let ids = pack_ids(dir.path());
    assert_eq!(ids.len(), 1);
    assert_eq!(idx_magic(dir.path(), &ids[0]), b"LEEPIDX2");
    assert!(!packs.join("tombstones").exists());
    assert_eq!(loose_count(dir.path()), 0);
    let listed = check(FsBlobStore::with_decoded_cache(dir.path(), 0), doomed).await;
    let age = |h: &Hash| listed.iter().find(|m| m.hash == *h).unwrap().modified;
    assert_eq!(age(&hashes[3]), Some(1_600_000_003), "old ages survive");
}

/// A new-format index that is damaged but still named by its own hash (so
/// only the decoder can catch it) is refused, whatever the damage.
#[tokio::test]
async fn corrupt_new_indexes_are_refused_by_the_store() {
    let dir = tempfile::tempdir().unwrap();
    let store = FsBlobStore::new(dir.path());
    let vs = versions(4);
    let mut hashes = Vec::new();
    for v in &vs {
        hashes.push(store.put(v.clone()).await.unwrap());
    }
    repack(&store, chain_hints(&hashes)).await;
    let packs = dir.path().join("packs");
    let id = pack_ids(dir.path()).remove(0);
    let good = std::fs::read(packs.join(format!("{id}.idx"))).unwrap();
    assert_eq!(&good[..8], b"LEEPIDX2");
    let widths: [u8; 5] = good[64..69].try_into().unwrap();
    let rec: usize = widths.iter().map(|&w| w as usize).sum();
    let records = pack::IDX_HEADER_LEN + pack::IDX_FANOUT_LEN + 4 * 32;
    let base_at = (widths[0] + widths[1]) as usize;
    type Damage = Box<dyn Fn(&mut Vec<u8>)>;
    let damages: Vec<(&str, Damage)> = vec![
        (
            "base ordinal past the end",
            Box::new(move |b| b[records + base_at + widths[2] as usize - 1] = 5),
        ),
        (
            "base is itself",
            Box::new(move |b| b[records + base_at + widths[2] as usize - 1] = 1),
        ),
        ("bad widths", Box::new(|b| b[66] = 9)),
        (
            "frame outside the pack",
            Box::new(move |b| {
                for x in &mut b[records + rec..records + rec + widths[0] as usize] {
                    *x = 0xff;
                }
            }),
        ),
        ("pack length", Box::new(|b| b[23] ^= 1)),
    ];
    for (what, damage) in damages {
        let mut bytes = good.clone();
        damage(&mut bytes);
        let body = bytes.len() - 32;
        let sum = *blake3::hash(&bytes[..body]).as_bytes();
        bytes[body..].copy_from_slice(&sum);
        let bad_id = pack::pack_id(&bytes);
        std::fs::remove_file(packs.join(format!("{id}.idx"))).unwrap();
        std::fs::rename(
            packs.join(format!("{id}.pack")),
            packs.join(format!("{bad_id}.pack")),
        )
        .unwrap();
        std::fs::write(packs.join(format!("{bad_id}.idx")), &bytes).unwrap();
        match FsBlobStore::new(dir.path()).get(&hashes[1]).await {
            Err(Error::Storage(msg)) => assert!(msg.contains("corrupt"), "{what}: {msg}"),
            other => panic!("{what}: expected a storage error, got {other:?}"),
        }
        std::fs::remove_file(packs.join(format!("{bad_id}.idx"))).unwrap();
        std::fs::rename(
            packs.join(format!("{bad_id}.pack")),
            packs.join(format!("{id}.pack")),
        )
        .unwrap();
        std::fs::write(packs.join(format!("{id}.idx")), &good).unwrap();
    }
    let fresh = FsBlobStore::new(dir.path());
    for (h, v) in hashes.iter().zip(&vs) {
        assert_eq!(&fresh.get(h).await.unwrap().unwrap(), v);
    }
}

#[tokio::test]
async fn a_second_repack_waits_for_the_first() {
    let dir = tempfile::tempdir().unwrap();
    let store = FsBlobStore::new(dir.path());
    store.put(Bytes::from("x")).await.unwrap();
    let first = store
        .repack_publish(Vec::new(), RepackOptions::default())
        .await
        .unwrap();
    let second = store
        .repack_publish(Vec::new(), RepackOptions::default())
        .await;
    assert!(
        matches!(second, Err(Error::Conflict(_))),
        "{:?}",
        second.err()
    );
    first.finish().await.unwrap();
    repack(&store, Vec::new()).await;
}

/// A world with a pack, newer loose objects, a deleted packed object and one
/// rescued by a later upload, so every kind of source is in play. With
/// `two_packs`, a big pack and a small one an incremental repack wrote, each
/// with a deleted and a rescued object, so an incremental repack of it merges
/// the small pack and keeps the big one.
struct World {
    live: BTreeMap<Hash, Bytes>,
    gone: Vec<Hash>,
    hints: Vec<(Hash, Option<Hash>)>,
}

async fn build_world(store: &FsBlobStore, two_packs: bool) -> World {
    let vs = versions(if two_packs { 70 } else { 24 });
    let (packed, small) = if two_packs { (60, 63) } else { (16, 16) };
    let mut hashes = Vec::new();
    let mut live = BTreeMap::new();
    for (i, v) in vs.iter().enumerate() {
        if i == packed {
            repack(store, chain_hints(&hashes)).await;
        }
        if i == small && small > packed {
            let r = repack_incremental(store, chain_hints(&hashes)).await;
            assert_eq!((r.packs_merged, r.packs_after), (0, 2), "{r:?}");
        }
        let h = store.put(v.clone()).await.unwrap();
        hashes.push(h);
        live.insert(h, v.clone());
    }
    let mut gone = vec![hashes[2], hashes[3]];
    let mut rescued = vec![hashes[7]];
    if two_packs {
        gone.push(hashes[61]);
        rescued.push(hashes[62]);
    }
    for h in &gone {
        store.delete(h).await.unwrap();
        live.remove(h);
    }
    for h in &rescued {
        store.delete(h).await.unwrap();
        store.put(live[h].clone()).await.unwrap();
    }
    World {
        live,
        gone,
        hints: chain_hints(&hashes),
    }
}

async fn check_world(root: &Path, w: &World, what: &str) {
    let store = FsBlobStore::with_decoded_cache(root, 0);
    for (h, b) in &w.live {
        assert_eq!(store.get(h).await.unwrap().as_ref(), Some(b), "{what}: {h}");
        assert!(store.contains(h).await.unwrap(), "{what}");
    }
    for h in &w.gone {
        assert!(
            store.get(h).await.unwrap().is_none(),
            "{what}: {h} stays gone"
        );
    }
    let listed: Vec<Hash> = list_all(&store, 5).await.iter().map(|m| m.hash).collect();
    assert_eq!(listed, w.live.keys().copied().collect::<Vec<_>>(), "{what}");
}

/// Abort a repack at each step, as a kill there would leave it, then check
/// every object reads, and that the next repack cleans up and succeeds.
async fn kill_sweep(mode: RepackMode) {
    let incremental = mode != RepackMode::Full;
    let steps = [
        RepackStep::Started,
        RepackStep::Wrote(1),
        RepackStep::Wrote(5),
        RepackStep::PackSynced,
        RepackStep::PackRenamed,
        RepackStep::IndexSynced,
        RepackStep::Published,
        RepackStep::Retired,
        RepackStep::RemovingLoose(1),
        RepackStep::LooseMovedAside(1),
        RepackStep::LooseMovedAside(5),
        RepackStep::OldPacksRemoved,
        RepackStep::TombstonesRewritten,
    ];
    for kill_at in steps {
        let dir = tempfile::tempdir().unwrap();
        let store = FsBlobStore::new(dir.path());
        let w = build_world(&store, incremental).await;
        check_world(dir.path(), &w, "before").await;
        let big = pack_ids(dir.path());
        let seen = Arc::new(Mutex::new(Vec::new()));
        let log = seen.clone();
        let opts = RepackOptions {
            mode,
            hook: Some(Arc::new(move |s| {
                log.lock().unwrap().push(s);
                if s == kill_at {
                    Err(Error::Storage(format!("killed at {s:?}")))
                } else {
                    Ok(())
                }
            })),
            ..RepackOptions::default()
        };
        let res = match store.repack_publish(w.hints.clone(), opts).await {
            Ok(p) => p.finish().await.map(|_| ()),
            Err(e) => Err(e),
        };
        assert!(res.is_err(), "{kill_at:?} was reached");
        assert!(seen.lock().unwrap().contains(&kill_at));
        let what = format!("{mode:?} killed at {kill_at:?}");
        check_world(dir.path(), &w, &what).await;
        // A temp file is deleted on the error path, not left to a sweep.
        let junk = files_named(dir.path(), |n| n.starts_with(".tmp-"));
        assert!(junk.is_empty(), "{what}: {junk:?}");
        // The fence passes: the sweep deletes what the killed run retired
        // (a pack merged once is never merged again, ADR 0080).
        let swept = store
            .retire_sweep(std::time::Duration::ZERO)
            .await
            .unwrap()
            .unwrap();
        check_world(dir.path(), &w, &format!("{what}, swept")).await;
        // Retired (the hook sees a step once it is durable) and not yet
        // deleted by the killed run's own cleanup.
        let retired_left = matches!(
            kill_at,
            RepackStep::Retired | RepackStep::RemovingLoose(_) | RepackStep::LooseMovedAside(_)
        );
        assert_eq!(swept.retired_removed > 0, retired_left, "{what}: {swept:?}");

        let report = if incremental {
            repack_incremental(&store, w.hints.clone()).await
        } else {
            repack(&store, w.hints.clone()).await
        };
        check_world(dir.path(), &w, &format!("{what}, repacked")).await;
        let after = pack_ids(dir.path());
        let junk = files_named(dir.path(), |n| {
            n.starts_with(".tmp-") || n.starts_with(".repack-")
        });
        assert!(junk.is_empty(), "{what}: {junk:?}");
        assert_eq!(loose_count(dir.path()), 0, "{what}");
        if incremental {
            // The big pack stays, with its tombstones; the small one and
            // everything loose end up in one new pack.
            // A run killed while removing loose copies leaves some loose
            // beside its pack; packing them again may leave that pack
            // unmerged by the geometric rule.
            let loose_left = matches!(kill_at, RepackStep::LooseMovedAside(_));
            assert!(
                after.len() == 2 || (loose_left && after.len() == 3),
                "{what}: {after:?} {report:?}"
            );
            assert!(after.contains(&big[0]) || after.contains(&big[1]), "{what}");
            let tomb = std::fs::read_to_string(dir.path().join("packs/tombstones")).unwrap();
            for line in tomb.lines() {
                assert!(
                    after.iter().any(|id| line.starts_with(id.as_str())),
                    "{what}: {line}"
                );
            }
        } else {
            assert_eq!(after.len(), 1, "{what}");
            assert_eq!(report.objects, w.live.len() as u64, "{what}");
            assert!(!dir.path().join("packs/tombstones").exists(), "{what}");
        }
    }
}

#[tokio::test]
async fn a_repack_killed_at_any_step_leaves_a_readable_store() {
    kill_sweep(RepackMode::Full).await;
}

#[tokio::test]
async fn an_incremental_repack_killed_at_any_step_leaves_a_readable_store() {
    kill_sweep(INCREMENTAL).await;
}

/// GC deleting objects while a repack runs: what it deleted stays deleted,
/// and an upload that rescues a deleted blob keeps its loose copy.
#[tokio::test]
async fn deletes_during_a_repack_stay_deleted() {
    let dir = tempfile::tempdir().unwrap();
    let store = FsBlobStore::new(dir.path());
    let w = build_world(&store, false).await;
    let victims: Vec<Hash> = w.live.keys().take(3).copied().collect();
    let gc = FsBlobStore::new(dir.path());
    let published = store
        .repack_publish(w.hints.clone(), RepackOptions::default())
        .await
        .unwrap();
    // After publish, before the fence ends: GC deletes, and one victim is
    // uploaded again.
    for h in &victims {
        gc.delete(h).await.unwrap();
    }
    gc.put(w.live[&victims[0]].clone()).await.unwrap();
    published.finish().await.unwrap();
    let fresh = FsBlobStore::new(dir.path());
    assert_eq!(
        fresh.get(&victims[0]).await.unwrap().unwrap(),
        w.live[&victims[0]]
    );
    for h in &victims[1..] {
        assert!(fresh.get(h).await.unwrap().is_none());
        assert!(!fresh.contains(h).await.unwrap());
    }
    // A delete while the pack was being written (simulated by deleting from
    // the hook just before publish).
    let gc2 = gc.clone();
    let victim = *w.live.keys().nth(5).unwrap();
    let opts = RepackOptions {
        hook: Some(Arc::new(move |s| {
            if s == RepackStep::IndexSynced {
                let gc = gc2.clone();
                std::thread::spawn(move || {
                    tokio::runtime::Builder::new_current_thread()
                        .build()
                        .unwrap()
                        .block_on(gc.delete(&victim))
                })
                .join()
                .unwrap()?;
            }
            Ok(())
        })),
        ..RepackOptions::default()
    };
    let r = store
        .repack_publish(w.hints.clone(), opts)
        .await
        .unwrap()
        .finish()
        .await
        .unwrap();
    assert_eq!(r.late_tombstones, 1, "{r:?}");
    assert!(FsBlobStore::new(dir.path())
        .get(&victim)
        .await
        .unwrap()
        .is_none());
}

#[test]
fn the_merge_rule_keeps_pack_sizes_geometric_and_their_count_bounded() {
    let packs = |sizes: &[u64]| -> Vec<(String, u64)> {
        sizes
            .iter()
            .enumerate()
            .map(|(i, n)| (format!("p{i}"), *n))
            .collect()
    };
    let plan = |sizes: &[u64], loose: u64, max: usize| {
        let mut v = plan_merge(&packs(sizes), loose, 2, max);
        v.sort();
        v
    };
    // A big pack and a few loose objects: the big pack stays.
    assert!(plan(&[1000], 10, 8).is_empty());
    // Small packs roll up into the new one while they are not half its size.
    assert_eq!(plan(&[1000, 4, 3], 2, 8), ["p1", "p2"]);
    assert_eq!(plan(&[1000, 40, 3], 2, 8), ["p2"]);
    // A break in the series high up merges everything below it.
    assert_eq!(plan(&[1000, 900, 3], 1, 8), ["p0", "p1", "p2"]);
    // Nothing loose and already geometric: nothing to do; one pack alone is
    // never rewritten.
    assert!(plan(&[1000, 100, 10], 0, 8).is_empty());
    assert!(plan(&[5], 0, 8).is_empty());
    // max_packs forces the smallest packs together.
    let series = [1 << 20, 1 << 15, 1 << 10, 1 << 5];
    assert_eq!(plan(&series, 0, 2), ["p1", "p2", "p3"]);
    assert_eq!(plan(&series, 1, 3), ["p2", "p3"]);

    // Simulated daily runs: the count stays logarithmic in the history.
    let mut sizes: Vec<u64> = vec![100_000];
    let mut most = 0;
    for day in 0..2000u64 {
        let loose = 20 + day % 50;
        let merged = plan_merge(&packs(&sizes), loose, 2, 8);
        let idx: Vec<usize> = merged.iter().map(|m| m[1..].parse().unwrap()).collect();
        let total = loose + idx.iter().map(|&i| sizes[i]).sum::<u64>();
        sizes = sizes
            .iter()
            .enumerate()
            .filter(|(i, _)| !idx.contains(i))
            .map(|(_, n)| *n)
            .collect();
        sizes.push(total);
        most = most.max(sizes.len());
    }
    assert!(most <= 8, "{most}");
    assert_eq!(
        sizes.iter().sum::<u64>(),
        100_000 + (0..2000u64).map(|d| 20 + d % 50).sum::<u64>()
    );
}

/// An incremental repack packs only loose objects, leaves the big pack as it
/// is, and merging a small pack keeps its deltas without recompressing them.
#[tokio::test]
async fn incremental_repacks_pack_loose_objects_and_merge_small_packs() {
    let dir = tempfile::tempdir().unwrap();
    let store = FsBlobStore::new(dir.path());
    let vs = versions(60);
    let mut hashes = Vec::new();
    for v in &vs[..50] {
        hashes.push(store.put(v.clone()).await.unwrap());
    }
    let first = repack_incremental(&store, chain_hints(&hashes)).await;
    assert_eq!((first.objects, first.packs_after), (50, 1), "{first:?}");
    let big = pack_ids(dir.path());
    let big_bytes = std::fs::read(dir.path().join(format!("packs/{}.pack", big[0]))).unwrap();

    for v in &vs[50..54] {
        hashes.push(store.put(v.clone()).await.unwrap());
    }
    let second = repack_incremental(&store, chain_hints(&hashes)).await;
    assert_eq!(
        (second.objects, second.packs_merged, second.packs_after),
        (4, 0, 2),
        "{second:?}"
    );
    // The first of the four has its base in the big pack, so it is whole;
    // the rest are deltas inside the new pack.
    assert_eq!((second.whole, second.deltas), (1, 3), "{second:?}");

    // Three loose objects are worth merging the four-object pack for
    // (4 < 2 * 3); the big pack is not (50 >= 2 * 7).
    for v in &vs[54..57] {
        hashes.push(store.put(v.clone()).await.unwrap());
    }
    let third = repack_incremental(&store, chain_hints(&hashes)).await;
    assert_eq!(
        (third.objects, third.packs_merged, third.packs_after),
        (7, 1, 2),
        "{third:?}"
    );
    assert_eq!(
        third.frames_reused, 4,
        "the merged pack's frames: {third:?}"
    );
    assert_eq!((third.whole, third.deltas), (1, 6), "{third:?}");
    assert!(pack_ids(dir.path()).contains(&big[0]), "the big pack stays");
    assert_eq!(
        std::fs::read(dir.path().join(format!("packs/{}.pack", big[0]))).unwrap(),
        big_bytes
    );
    let fresh = FsBlobStore::with_decoded_cache(dir.path(), 0);
    for (h, v) in hashes.iter().zip(&vs) {
        assert_eq!(&fresh.get(h).await.unwrap().unwrap(), v);
    }
    assert_eq!(loose_count(dir.path()), 0);

    // A full repack folds both into one, reusing the frames it can.
    let full = repack(&store, chain_hints(&hashes)).await;
    assert_eq!((full.objects, full.packs_after), (57, 1), "{full:?}");
    assert!(full.frames_reused >= 50, "{full:?}");
    for (h, v) in hashes.iter().zip(&vs) {
        assert_eq!(
            &FsBlobStore::new(dir.path()).get(h).await.unwrap().unwrap(),
            v
        );
    }
}

/// An append to `packs/tombstones` killed after any number of bytes leaves a
/// last line without its newline. The next delete must not glue its line to
/// that fragment, which readers would drop, losing a delete that returned.
#[tokio::test]
async fn a_tombstone_append_killed_at_any_byte_loses_no_later_delete() {
    use std::io::Write as _;
    // `<pack id> <hash>\n`: 64 + 1 + 64 + 1 bytes.
    const LINE: usize = 130;
    for cut in 1..LINE {
        let dir = tempfile::tempdir().unwrap();
        let store = FsBlobStore::new(dir.path());
        let vs = versions(3);
        let mut hashes = Vec::new();
        for v in &vs {
            hashes.push(store.put(v.clone()).await.unwrap());
        }
        repack(&store, chain_hints(&hashes)).await;
        store.delete(&hashes[0]).await.unwrap();
        let path = dir.path().join("packs/tombstones");
        let text = std::fs::read_to_string(&path).unwrap();
        let pack_id = text.split(' ').next().unwrap().to_string();
        // The killed append: part of the line deleting hashes[1].
        let torn = crate::packset::tombstone_line(&pack_id, &hashes[1]);
        assert_eq!(torn.len(), LINE);
        let mut f = std::fs::OpenOptions::new()
            .append(true)
            .open(&path)
            .unwrap();
        f.write_all(&torn.as_bytes()[..cut]).unwrap();
        drop(f);

        // Another process deletes hashes[2] afterwards.
        FsBlobStore::new(dir.path())
            .delete(&hashes[2])
            .await
            .unwrap();
        let fresh = FsBlobStore::new(dir.path());
        let what = format!("append killed after {cut} bytes");
        assert!(fresh.get(&hashes[0]).await.unwrap().is_none(), "{what}");
        assert_eq!(
            fresh.get(&hashes[1]).await.unwrap().unwrap(),
            vs[1],
            "the killed delete did not happen: {what}"
        );
        assert!(fresh.get(&hashes[2]).await.unwrap().is_none(), "{what}");
        assert!(std::fs::read(&path).unwrap().ends_with(b"\n"), "{what}");
    }
}

/// Copy a store directory, keeping each file's modification time (packs
/// record it), so two copies repack from the same input.
fn copy_store(from: &Path, to: &Path) {
    for e in std::fs::read_dir(from).unwrap().flatten() {
        let (src, dst) = (e.path(), to.join(e.file_name()));
        if src.is_dir() {
            std::fs::create_dir_all(&dst).unwrap();
            copy_store(&src, &dst);
        } else {
            std::fs::copy(&src, &dst).unwrap();
            let mtime = std::fs::metadata(&src).unwrap().modified().unwrap();
            let f = std::fs::File::options().write(true).open(&dst).unwrap();
            f.set_modified(mtime).unwrap();
        }
    }
}

/// Compression runs on several threads, but every choice of frame depends
/// only on the objects before it: the pack is the same for any thread
/// count, with chains past the cap, frames copied from an old pack, and
/// hints that name bases later in the order or not stored at all.
#[tokio::test]
async fn the_pack_does_not_depend_on_the_thread_count() {
    let dir = tempfile::tempdir().unwrap();
    let store = FsBlobStore::new(dir.path());
    let mut chains: Vec<Vec<Hash>> = Vec::new();
    for f in 0..4 {
        let mut chain = Vec::new();
        for (i, v) in versions(45).into_iter().enumerate() {
            let v = Bytes::from(format!("file {f}\n{}", String::from_utf8_lossy(&v)));
            if i == 20 && f == 0 {
                // Half of one file packed already: its frames are reused.
                let old: Vec<(Hash, Option<Hash>)> = chain_hints(&chain);
                repack(&store, old).await;
            }
            chain.push(store.put(v).await.unwrap());
        }
        chains.push(chain);
    }
    let mut hints: Vec<(Hash, Option<Hash>)> = chains.iter().flat_map(|c| chain_hints(c)).collect();
    // A base named after its delta, a base that is not stored, a self-base.
    hints.swap(50, 51);
    hints.push((chains[1][3], Some(Hash::of_blob(b"not stored"))));
    hints.insert(0, (chains[2][7], Some(chains[2][7])));
    let mut ids = Vec::new();
    for threads in [1, 2, 8] {
        let copy = tempfile::tempdir().unwrap();
        copy_store(dir.path(), copy.path());
        let s = FsBlobStore::new(copy.path());
        let opts = RepackOptions {
            threads,
            ..RepackOptions::default()
        };
        let r = s
            .repack_publish(hints.clone(), opts)
            .await
            .unwrap()
            .finish()
            .await
            .unwrap();
        assert!(r.frames_reused > 10, "{r:?}");
        assert!(r.deltas > 100 && r.whole > 4, "{r:?}");
        let id = r.pack_id.clone().unwrap();
        let bytes = std::fs::read(copy.path().join(format!("packs/{id}.pack"))).unwrap();
        ids.push((id, bytes));
    }
    assert!(
        ids.windows(2).all(|w| w[0] == w[1]),
        "same pack for 1, 2, 8 threads"
    );
}

/// A store whose versions were written by `put_many` as packs of whole
/// frames (land batches, imports: ADR 0068), with one deleted and one
/// deleted and uploaded again, and the ids of those packs.
async fn whole_world(store: &FsBlobStore) -> (World, Vec<String>) {
    let vs = versions(40);
    let hashes: Vec<Hash> = vs.iter().map(|v| Hash::of_blob(v)).collect();
    for chunk in vs.chunks(8) {
        let items: Vec<(Hash, Bytes)> = chunk
            .iter()
            .map(|v| (Hash::of_blob(v), v.clone()))
            .collect();
        store.put_many(items).await.unwrap();
    }
    let mut live: BTreeMap<Hash, Bytes> = hashes.iter().copied().zip(vs.iter().cloned()).collect();
    let gone = vec![hashes[5]];
    store.delete(&hashes[5]).await.unwrap();
    live.remove(&hashes[5]);
    store.delete(&hashes[9]).await.unwrap();
    store.put(live[&hashes[9]].clone()).await.unwrap();
    let ids: Vec<String> = store
        .pack_sizes()
        .unwrap()
        .into_iter()
        .map(|p| p.id)
        .collect();
    let all = ids.iter().cloned().collect();
    let details = store.pack_details(&all).unwrap();
    assert_eq!(details.len(), 5);
    assert!(details.iter().all(|d| d.whole()), "{details:?}");
    let w = World {
        live,
        gone,
        hints: chain_hints(&hashes),
    };
    (w, ids)
}

/// An incremental repack told to merge packs of whole frames writes their
/// objects as deltas against the bases the hints name (ADR 0100) instead of
/// copying the frames, as small as a full repack, and the store passes the
/// contract.
#[tokio::test]
async fn an_incremental_repack_compresses_the_whole_packs_it_is_given() {
    let dir = tempfile::tempdir().unwrap();
    let store = FsBlobStore::new(dir.path()).with_pack_writes(crate::PackWrites {
        min_objects: 4,
        ..crate::PackWrites::default()
    });
    let (w, ids) = whole_world(&store).await;
    let opts = RepackOptions {
        mode: INCREMENTAL,
        packs: ids.clone(),
        ..RepackOptions::default()
    };
    let r = store
        .repack_publish(w.hints.clone(), opts)
        .await
        .unwrap()
        .finish()
        .await
        .unwrap();
    assert_eq!(r.packs_merged, 5, "{r:?}");
    assert_eq!(r.objects, 39, "{r:?}");
    // Only the first version and the one after the deleted version (its
    // base is gone) stay whole, and not as copies of their level-1 frames
    // (ADR 0107): every frame of a whole pack is compressed again.
    assert_eq!(r.frames_reused, 0, "{r:?}");
    assert!(r.whole <= 3, "{r:?}");
    check_world(dir.path(), &w, "redelta").await;
    assert_eq!(pack_ids(dir.path()).len(), 1);
    // Without hints for them, the same store's frames are copied.
    let full_dir = tempfile::tempdir().unwrap();
    let full = FsBlobStore::new(full_dir.path()).with_pack_writes(crate::PackWrites {
        min_objects: 4,
        ..crate::PackWrites::default()
    });
    whole_world(&full).await;
    let copied = repack_incremental(&full, Vec::new()).await;
    assert_eq!(copied.frames_reused, 38, "{copied:?}");
    assert!(r.pack_bytes * 3 < copied.pack_bytes, "{r:?} {copied:?}");
    check_blob_store_contract(&store).await;
    check_blob_store_contract(&FsBlobStore::new(dir.path())).await;
}

/// The same repack killed at each step leaves every live object readable
/// and every deleted one gone, and the next run cleans up and succeeds.
#[tokio::test]
async fn an_incremental_repack_of_whole_packs_killed_at_any_step_leaves_a_readable_store() {
    let steps = [
        RepackStep::Started,
        RepackStep::Wrote(3),
        RepackStep::PackSynced,
        RepackStep::PackRenamed,
        RepackStep::IndexSynced,
        RepackStep::Published,
        RepackStep::Retired,
        RepackStep::RemovingLoose(1),
        RepackStep::LooseMovedAside(1),
        RepackStep::OldPacksRemoved,
        RepackStep::TombstonesRewritten,
    ];
    for kill_at in steps {
        let dir = tempfile::tempdir().unwrap();
        let store = FsBlobStore::new(dir.path()).with_pack_writes(crate::PackWrites {
            min_objects: 4,
            ..crate::PackWrites::default()
        });
        let (w, ids) = whole_world(&store).await;
        let opts = RepackOptions {
            mode: INCREMENTAL,
            packs: ids.clone(),
            hook: Some(Arc::new(move |s| {
                if s == kill_at {
                    Err(Error::Storage(format!("killed at {s:?}")))
                } else {
                    Ok(())
                }
            })),
            ..RepackOptions::default()
        };
        let res = match store.repack_publish(w.hints.clone(), opts).await {
            Ok(p) => p.finish().await.map(|_| ()),
            Err(e) => Err(e),
        };
        assert!(res.is_err(), "{kill_at:?} was reached");
        let what = format!("killed at {kill_at:?}");
        check_world(dir.path(), &w, &what).await;
        store
            .retire_sweep(std::time::Duration::ZERO)
            .await
            .unwrap()
            .unwrap();
        check_world(dir.path(), &w, &format!("{what}, swept")).await;
        let left: Vec<String> = store
            .pack_sizes()
            .unwrap()
            .into_iter()
            .map(|p| p.id)
            .collect();
        let opts = RepackOptions {
            mode: INCREMENTAL,
            packs: left,
            ..RepackOptions::default()
        };
        store
            .repack_publish(w.hints.clone(), opts)
            .await
            .unwrap()
            .finish()
            .await
            .unwrap();
        check_world(dir.path(), &w, &format!("{what}, repacked")).await;
        assert_eq!(loose_count(dir.path()), 0, "{what}");
    }
}

/// The writer's chains reach `MAX_CHAIN` deltas and no more, so a read of
/// any object decodes at most 64 frames: the limit of every reader before
/// ADR 0101.
#[tokio::test]
async fn written_chains_stop_at_the_cap_within_the_old_read_limit() {
    const OLD_READ_LIMIT: usize = 64;
    let dir = tempfile::tempdir().unwrap();
    let store = FsBlobStore::new(dir.path());
    let v = versions(200);
    let mut hashes = Vec::new();
    for b in &v {
        hashes.push(store.put(b.clone()).await.unwrap());
    }
    repack(&store, chain_hints(&hashes)).await;
    let idx = index_of(dir.path());
    let mut deepest = 0;
    for e in idx.iter() {
        let (mut depth, mut cur) = (0, e);
        while let Some(b) = cur.base {
            cur = idx.entry(b);
            depth += 1;
        }
        deepest = deepest.max(depth);
    }
    assert_eq!(deepest, pack::MAX_CHAIN, "chains reach the cap");
    assert!(deepest < OLD_READ_LIMIT, "an old reader decodes them");
    let fresh = FsBlobStore::new(dir.path());
    for (h, b) in hashes.iter().zip(&v) {
        assert_eq!(&fresh.get(h).await.unwrap().unwrap(), b);
    }
}

/// A pack written by hand with one whole frame and `deltas` deltas, each
/// on the one before; returns the store's root and the deepest object.
fn hand_written_chain(deltas: usize) -> (tempfile::TempDir, Hash, Bytes) {
    let v = versions(deltas + 1);
    let mut packfile = b"LEEPPAK1".to_vec();
    let mut entries = Vec::new();
    for (i, b) in v.iter().enumerate() {
        let frame = if i == 0 {
            pack::compress_whole(b, 3).unwrap()
        } else {
            pack::compress_delta(&v[i - 1], b, 3).unwrap().unwrap()
        };
        entries.push(IdxEntry {
            hash: Hash::of_blob(b),
            offset: packfile.len() as u64,
            stored_len: frame.len() as u64,
            len: b.len() as u64,
            base: (i > 0).then(|| (i - 1) as u32),
            modified: 1_000,
        });
        packfile.extend_from_slice(&frame);
    }
    let pack_hash = *blake3::hash(&packfile).as_bytes();
    let idx = PackIndex::encode(packfile.len() as u64, pack_hash, &entries).unwrap();
    let id = pack::pack_id(&idx);
    let dir = tempfile::tempdir().unwrap();
    let packs = dir.path().join("packs");
    std::fs::create_dir_all(&packs).unwrap();
    std::fs::write(packs.join(format!("{id}.pack")), &packfile).unwrap();
    std::fs::write(packs.join(format!("{id}.idx")), &idx).unwrap();
    let last = v.last().unwrap().clone();
    (dir, Hash::of_blob(&last), last)
}

/// Readers decode up to `READ_CHAIN_LIMIT` frames (255 deltas over a whole
/// frame), so a later writer may raise its cap that far; one more is a
/// corrupt pack.
#[tokio::test]
async fn reads_follow_chains_up_to_the_read_limit() {
    let (dir, h, want) = hand_written_chain(pack::READ_CHAIN_LIMIT - 1);
    let store = FsBlobStore::new(dir.path());
    assert_eq!(store.get(&h).await.unwrap().unwrap(), want);
    let (dir, h, _) = hand_written_chain(pack::READ_CHAIN_LIMIT);
    let store = FsBlobStore::new(dir.path());
    let err = store.get(&h).await.unwrap_err();
    assert!(err.to_string().contains("delta chain too long"), "{err}");
}

/// Two packs a delta repack wrote, as the automatic delta repack leaves
/// them (ADR 0100): the first `first` versions as one chain, then the rest
/// by a later run that left the older pack alone, so the first version it
/// wrote is whole although its previous version is in the older pack.
/// With `deletes`, GC then deletes a base in the older pack and that whole
/// head, after the walk named them (`hints` still does). Returns the pack
/// ids, older first.
async fn delta_world(
    store: &FsBlobStore,
    first: usize,
    total: usize,
    deletes: bool,
) -> (World, Vec<String>) {
    let vs = versions(total);
    let mut hashes = Vec::new();
    let mut live = BTreeMap::new();
    for v in &vs[..first] {
        let h = store.put(v.clone()).await.unwrap();
        hashes.push(h);
        live.insert(h, v.clone());
    }
    repack_incremental(store, chain_hints(&hashes)).await;
    let older = pack_ids(store.root());
    assert_eq!(older.len(), 1);
    for v in &vs[first..] {
        let h = store.put(v.clone()).await.unwrap();
        hashes.push(h);
        live.insert(h, v.clone());
    }
    let opts = RepackOptions {
        mode: INCREMENTAL,
        fold_only: Some(Vec::new()),
        ..RepackOptions::default()
    };
    store
        .repack_publish(chain_hints(&hashes), opts)
        .await
        .unwrap()
        .finish()
        .await
        .unwrap();
    let mut ids = older.clone();
    ids.extend(
        pack_ids(store.root())
            .into_iter()
            .filter(|id| !older.contains(id)),
    );
    assert_eq!(ids.len(), 2);
    let newer: std::collections::HashSet<String> = [ids[1].clone()].into();
    let whole = store.whole_in(&newer).unwrap();
    assert!(whole(&hashes[first]).is_some(), "the head is whole");
    assert!(whole(&hashes[first + 1]).is_none(), "the next is a delta");
    let details = store.pack_details(&newer).unwrap();
    assert!(
        details[0].deltas > 0 && details[0].whole_bytes > 0,
        "{details:?}"
    );
    let mut gone = Vec::new();
    if deletes {
        gone = vec![hashes[first / 2], hashes[first]];
        for h in &gone {
            store.delete(h).await.unwrap();
            live.remove(h);
        }
    }
    let w = World {
        live,
        gone,
        hints: chain_hints(&hashes),
    };
    (w, ids)
}

fn consolidation(packs: Vec<String>) -> RepackOptions {
    RepackOptions {
        mode: INCREMENTAL,
        packs,
        fold_only: Some(Vec::new()),
        loose_subset: Some(Arc::new(Default::default())),
        mark: true,
        ..RepackOptions::default()
    }
}

/// Merging the two packs with the walk's hints (a consolidation, ADR 0107)
/// compresses the whole head against its base, now in the same pack, and
/// copies every delta frame; the result is within 5% of a full repack.
#[tokio::test]
async fn a_consolidation_compresses_whole_heads_against_bases_in_the_other_pack() {
    let dir = tempfile::tempdir().unwrap();
    let store = FsBlobStore::new(dir.path());
    let (w, ids) = delta_world(&store, 30, 60, false).await;
    let copy = tempfile::tempdir().unwrap();
    copy_store(dir.path(), copy.path());
    let r = store
        .repack_publish(w.hints.clone(), consolidation(ids))
        .await
        .unwrap()
        .finish()
        .await
        .unwrap();
    assert_eq!((r.packs_merged, r.objects), (2, 60), "{r:?}");
    assert_eq!(r.whole, 1, "only the first version: {r:?}");
    assert_eq!(r.frames_reused, 59, "every old frame but the head's: {r:?}");
    check_world(dir.path(), &w, "consolidated").await;
    let full = repack(&FsBlobStore::new(copy.path()), w.hints.clone()).await;
    assert!(
        r.pack_bytes as f64 <= full.pack_bytes as f64 * 1.05,
        "{} bytes, a full repack {}",
        r.pack_bytes,
        full.pack_bytes
    );
    check_blob_store_contract(&FsBlobStore::new(dir.path())).await;
}

/// A head that becomes a delta joins its chain to the chain below it.
/// Frames are copied while their base is under the cap; the one that would
/// go past it is written whole, so no chain exceeds `MAX_CHAIN` and the
/// deepest object reads.
#[tokio::test]
async fn joined_chains_stay_within_the_cap() {
    let dir = tempfile::tempdir().unwrap();
    let store = FsBlobStore::new(dir.path());
    let (w, ids) = delta_world(&store, 40, 180, false).await;
    let r = store
        .repack_publish(w.hints.clone(), consolidation(ids))
        .await
        .unwrap()
        .finish()
        .await
        .unwrap();
    assert!(r.frames_reused > 150, "{r:?}");
    let idx = index_of(dir.path());
    let depth_of = |e: IdxEntry| {
        let (mut depth, mut cur) = (0, e);
        while let Some(b) = cur.base {
            cur = idx.entry(b);
            depth += 1;
        }
        depth
    };
    let deepest = idx.iter().map(depth_of).max().unwrap();
    assert_eq!(deepest, pack::MAX_CHAIN, "{r:?}");
    let head = idx.find(&w.hints[40].0).unwrap();
    assert_eq!(depth_of(head), 40, "the head is a delta on its base");
    check_world(dir.path(), &w, "joined").await;
}

/// A consolidation after GC deleted a base and a whole head the walk had
/// named, killed at each step: every live object reads and the deleted
/// ones stay gone, and the next run cleans up, drops them and succeeds.
#[tokio::test]
async fn a_consolidation_killed_at_any_step_leaves_a_readable_store() {
    let steps = [
        RepackStep::Started,
        RepackStep::Wrote(3),
        RepackStep::Wrote(40),
        RepackStep::PackSynced,
        RepackStep::PackRenamed,
        RepackStep::IndexSynced,
        RepackStep::Published,
        RepackStep::Retired,
        RepackStep::OldPacksRemoved,
        RepackStep::TombstonesRewritten,
    ];
    for kill_at in steps {
        let dir = tempfile::tempdir().unwrap();
        let store = FsBlobStore::new(dir.path());
        let (w, ids) = delta_world(&store, 30, 60, true).await;
        let opts = RepackOptions {
            hook: Some(Arc::new(move |s| {
                if s == kill_at {
                    Err(Error::Storage(format!("killed at {s:?}")))
                } else {
                    Ok(())
                }
            })),
            ..consolidation(ids)
        };
        let res = match store.repack_publish(w.hints.clone(), opts).await {
            Ok(p) => p.finish().await.map(|_| ()),
            Err(e) => Err(e),
        };
        assert!(res.is_err(), "{kill_at:?} was reached");
        let what = format!("killed at {kill_at:?}");
        check_world(dir.path(), &w, &what).await;
        store
            .retire_sweep(std::time::Duration::ZERO)
            .await
            .unwrap()
            .unwrap();
        check_world(dir.path(), &w, &format!("{what}, swept")).await;
        let left = pack_ids(dir.path());
        let r = store
            .repack_publish(w.hints.clone(), consolidation(left))
            .await
            .unwrap()
            .finish()
            .await
            .unwrap();
        assert_eq!(r.objects, 58, "{what}: {r:?}");
        check_world(dir.path(), &w, &format!("{what}, consolidated")).await;
        assert_eq!(pack_ids(dir.path()).len(), 1, "{what}");
        check_blob_store_contract(&FsBlobStore::new(dir.path())).await;
    }
}

/// Packs written after a repack was planned (land packs written while its
/// walk ran) are not taken in by the geometric rule: a consolidation (ADR
/// 0107) merges exactly the two delta packs it names, and a delta run only
/// the packs it listed, so the land pack stays whole for the delta run that
/// compresses it. Without `fold_only` the same repack folds it in.
#[tokio::test]
async fn packs_written_after_the_plan_are_not_merged() {
    let dir = tempfile::tempdir().unwrap();
    let store = FsBlobStore::new(dir.path()).with_pack_writes(crate::PackWrites {
        min_objects: 4,
        ..crate::PackWrites::default()
    });
    let (mut w, ids) = delta_world(&store, 30, 60, false).await;
    let land: Vec<(Hash, Bytes)> = (0..8)
        .map(|i| Bytes::from(format!("a land after the plan, object {i}\n")))
        .map(|d| (Hash::of_blob(&d), d))
        .collect();
    store.put_many(land.clone()).await.unwrap();
    w.live.extend(land.iter().cloned());
    let land_pack: Vec<String> = pack_ids(dir.path())
        .into_iter()
        .filter(|id| !ids.contains(id))
        .collect();
    assert_eq!(land_pack.len(), 1);
    let land_set = land_pack.iter().cloned().collect();
    assert!(store.pack_details(&land_set).unwrap()[0].whole());

    // As the old `leave` did, from the listing before the land pack.
    let copy = tempfile::tempdir().unwrap();
    copy_store(dir.path(), copy.path());
    let unplanned = RepackOptions {
        fold_only: None,
        ..consolidation(ids.clone())
    };
    let r = FsBlobStore::new(copy.path())
        .repack_publish(w.hints.clone(), unplanned)
        .await
        .unwrap()
        .finish()
        .await
        .unwrap();
    assert_eq!(r.packs_merged, 3, "the race this guards against: {r:?}");

    let r = store
        .repack_publish(w.hints.clone(), consolidation(ids.clone()))
        .await
        .unwrap()
        .finish()
        .await
        .unwrap();
    assert_eq!((r.packs_merged, r.objects), (2, 60), "{r:?}");
    let after = pack_ids(dir.path());
    assert_eq!(after.len(), 2, "{after:?}");
    assert!(after.contains(&land_pack[0]), "the land pack is left");
    assert!(store.pack_details(&land_set).unwrap()[0].whole());
    check_world(dir.path(), &w, "consolidated beside a land pack").await;

    // A delta run that listed only the consolidated pack folds that one
    // in, not the land pack written after its listing.
    let consolidated: Vec<String> = after.into_iter().filter(|id| *id != land_pack[0]).collect();
    let more = Bytes::from_static(b"one more loose object\n");
    w.live.insert(store.put(more.clone()).await.unwrap(), more);
    let delta_run = RepackOptions {
        mode: RepackMode::Incremental {
            factor: 2,
            max_packs: 1,
        },
        fold_only: Some(consolidated.clone()),
        mark: true,
        ..RepackOptions::default()
    };
    let r = store
        .repack_publish(Vec::<(Hash, Option<Hash>)>::new(), delta_run)
        .await
        .unwrap()
        .finish()
        .await
        .unwrap();
    assert_eq!(r.packs_merged, 1, "{r:?}");
    let after = pack_ids(dir.path());
    assert!(after.contains(&land_pack[0]), "{after:?}");
    assert!(!after.contains(&consolidated[0]), "{after:?}");
    check_world(dir.path(), &w, "after the delta run").await;
    check_blob_store_contract(&FsBlobStore::new(dir.path())).await;
}

/// Prefixes as the server passes them (ADR 0108), and objects shaped like
/// its segment blobs.
fn segment_like() -> (crate::LeaveLoose, Vec<Bytes>) {
    let prefixes = [
        b"leep:gc-mark-segment-v1\0".to_vec(),
        b"leep:derived-segment-data-v1\0".to_vec(),
    ];
    let blobs = (0..3)
        .map(|i| {
            let mut b = prefixes[i % 2].clone();
            b.extend_from_slice(format!("segment {i} ").repeat(40).as_bytes());
            Bytes::from(b)
        })
        .collect();
    (crate::LeaveLoose::new(prefixes), blobs)
}

/// Loose objects that start with a `leave_loose` prefix and that the hints
/// do not list stay loose through a full and an incremental repack, read
/// back as before, and a delete removes their bytes at once (no tombstone);
/// one the hints list (a file a changeset names that starts the same way)
/// is packed and reads back byte for byte.
#[tokio::test]
async fn segment_blobs_stay_loose_and_a_delete_removes_their_bytes() {
    for mode in [RepackMode::Full, INCREMENTAL] {
        let dir = tempfile::tempdir().unwrap();
        let store = FsBlobStore::new(dir.path());
        let (leave, segs) = segment_like();
        let mut seg_hashes = Vec::new();
        for s in &segs {
            seg_hashes.push(store.put(s.clone()).await.unwrap());
        }
        seg_hashes.sort();
        let mut file = segs[0].to_vec();
        file.extend_from_slice(b"but a file a changeset names\n");
        let file = Bytes::from(file);
        let file_hash = store.put(file.clone()).await.unwrap();
        let plain: Vec<Hash> = {
            let mut v = Vec::new();
            for b in versions(10) {
                v.push(store.put(b).await.unwrap());
            }
            v
        };
        let mut hints = chain_hints(&plain);
        hints.push((file_hash, None));
        assert_eq!(
            store
                .loose_matching(&[seg_hashes[0], plain[0], file_hash], &leave)
                .unwrap(),
            vec![seg_hashes[0], file_hash]
        );
        let opts = RepackOptions {
            mode,
            leave_loose: leave.clone(),
            ..RepackOptions::default()
        };
        let r = store
            .repack_publish(hints.clone(), opts.clone())
            .await
            .unwrap()
            .finish()
            .await
            .unwrap();
        assert_eq!(r.left_loose, seg_hashes, "{mode:?}: {r:?}");
        assert_eq!(r.objects, 11, "{mode:?}: {r:?}");
        assert_eq!(r.loose_after, 3, "{mode:?}: {r:?}");
        assert!(
            !store.is_loose(&file_hash),
            "{mode:?}: the listed file is packed"
        );
        let fresh = FsBlobStore::new(dir.path());
        assert_eq!(fresh.get(&file_hash).await.unwrap().unwrap(), file);
        for (h, b) in seg_hashes.iter().zip({
            let mut s = segs.clone();
            s.sort_by_key(|b| Hash::of_blob(b));
            s
        }) {
            assert!(fresh.is_loose(h), "{mode:?}");
            assert_eq!(fresh.get(h).await.unwrap().unwrap(), b);
        }
        // A second repack leaves them too, and packs nothing new.
        let r = store
            .repack_publish(hints, opts)
            .await
            .unwrap()
            .finish()
            .await
            .unwrap();
        assert_eq!(r.left_loose, seg_hashes, "{mode:?}: {r:?}");
        assert_eq!(r.loose_before, 0, "{mode:?}: {r:?}");
        // A delete (GC's) unlinks them: their bytes are gone at once.
        let (_, before) = store.loose_stats().unwrap();
        let sizes: u64 = segs.iter().map(|b| b.len() as u64).sum();
        for h in &seg_hashes {
            store.delete(h).await.unwrap();
        }
        assert_eq!(store.loose_stats().unwrap(), (0, before - sizes));
        for h in &seg_hashes {
            assert!(!FsBlobStore::new(dir.path()).contains(h).await.unwrap());
        }
        let tombs = dir
            .path()
            .join(crate::packset::PACKS_DIR)
            .join("tombstones");
        assert!(
            std::fs::read(tombs).map_or(true, |b| b.is_empty()),
            "{mode:?}"
        );
        check_blob_store_contract(&FsBlobStore::new(dir.path())).await;
    }
}

/// `read_order` gives packed objects by offset in the packs scanned, then
/// the rest as asked, every position once; before any scan it gives the
/// order asked, scanning nothing. Only a hint: reading in any order, or
/// after the packs it saw were repacked away, answers the same.
#[tokio::test]
async fn read_order_follows_the_packs_and_is_only_a_hint() {
    let dir = tempfile::tempdir().unwrap();
    let store = FsBlobStore::new(dir.path());
    let vs = versions(8);
    let mut hashes = Vec::new();
    for v in &vs {
        hashes.push(store.put(v.clone()).await.unwrap());
    }
    repack(&store, chain_hints(&hashes)).await;
    let loose = store.put(Bytes::from_static(b"loose")).await.unwrap();
    let absent = Hash::of_blob(b"absent");
    let asked = [
        hashes[5], absent, hashes[1], loose, hashes[7], hashes[1], hashes[0],
    ];
    let s = FsBlobStore::new(dir.path());
    assert_eq!(
        s.read_order(&asked).await.unwrap(),
        (0..asked.len()).collect::<Vec<_>>()
    );
    assert!(s.packs.current().is_none(), "the hint scanned nothing");
    s.warm().await.unwrap();
    let order = s.read_order(&asked).await.unwrap();
    let idx = index_of(dir.path());
    let offset = |i: usize| idx.find(&asked[i]).map(|e| e.offset);
    let (packed, rest) = order.split_at(5);
    assert!(
        packed.windows(2).all(|w| offset(w[0]) <= offset(w[1])),
        "{order:?}"
    );
    assert!(packed.iter().all(|&i| offset(i).is_some()));
    assert_eq!(rest, &[1, 3], "the rest as asked");
    let mut sorted = order.clone();
    sorted.sort_unstable();
    assert_eq!(sorted, (0..asked.len()).collect::<Vec<_>>());
    let want: Vec<Option<Bytes>> = asked
        .iter()
        .map(|h| s.get(h))
        .collect::<futures::future::JoinAll<_>>()
        .await
        .into_iter()
        .map(|r| r.unwrap())
        .collect();
    // Lengths for the packed objects, from the index; none for the loose
    // or the absent one.
    let lens = s.read_lens(&asked).await.unwrap();
    for (i, len) in lens.iter().enumerate() {
        let packed = offset(i).map(|_| want[i].as_ref().unwrap().len() as u64);
        assert_eq!(*len, packed, "length of position {i}");
    }
    assert_eq!(
        FsBlobStore::new(dir.path())
            .read_lens(&asked)
            .await
            .unwrap(),
        vec![None; asked.len()],
        "before any scan, none"
    );
    // The packs it saw go: the objects move to a new pack, read as before.
    repack(&store, hashes.iter().rev().map(|h| (*h, None)).collect()).await;
    s.packs.refresh().unwrap();
    let ordered: Vec<Hash> = order.iter().map(|&i| asked[i]).collect();
    let got = s.get_many_passing(&ordered).await.unwrap();
    for (k, &i) in order.iter().enumerate() {
        assert_eq!(got[k], want[i]);
    }
    assert_eq!(s.get_many_passing(&asked).await.unwrap(), want);
}

/// A passing call keeps what it decodes in a cache of its own: a later
/// object of the call above a base it decoded starts from there, so a
/// chain is decoded about once per call. The cache holds at most its limit
/// and goes with the call.
#[tokio::test]
async fn a_passing_call_decodes_a_chain_once() {
    use crate::packset::{PassCache, Reads};
    let dir = tempfile::tempdir().unwrap();
    let store = FsBlobStore::new(dir.path());
    let vs = versions(10);
    let mut hashes = Vec::new();
    for v in &vs {
        hashes.push(store.put(v.clone()).await.unwrap());
    }
    repack(&store, chain_hints(&hashes)).await;
    // No shared cache: only the call's own can help.
    let s = FsBlobStore::with_decoded_cache(dir.path(), 0);
    let own = PassCache::new(1 << 20);
    assert_eq!(
        s.packs.get_with(&hashes[9], Reads::Pass(&own)).unwrap(),
        Some(vs[9].clone())
    );
    let (n, bytes) = own.held();
    assert_eq!(n, 10, "every object of the chain decoded is kept");
    assert!(bytes > 0 && bytes <= 1 << 20);
    // Damage the base of every other version: the call still reads them
    // from its own cache, a new call cannot.
    let idx = index_of(dir.path());
    let id = &pack_ids(dir.path())[0];
    let path = dir.path().join("packs").join(format!("{id}.pack"));
    let mut packed = std::fs::read(&path).unwrap();
    let e = idx.find(&hashes[0]).unwrap();
    packed[(e.offset + e.stored_len - 2) as usize] ^= 0x40;
    std::fs::write(&path, &packed).unwrap();
    for (h, v) in hashes.iter().zip(&vs) {
        assert_eq!(
            s.packs.get_with(h, Reads::Pass(&own)).unwrap(),
            Some(v.clone())
        );
    }
    let other = PassCache::new(1 << 20);
    assert!(s.packs.get_with(&hashes[4], Reads::Pass(&other)).is_err());
    // A limit smaller than the chain keeps only what fits.
    let small = PassCache::new(vs[9].len() * 2);
    let s = FsBlobStore::with_decoded_cache(dir.path(), 0);
    let _ = s.packs.get_with(&hashes[9], Reads::Pass(&small));
    assert!(small.held().1 <= vs[9].len() * 2);
}
