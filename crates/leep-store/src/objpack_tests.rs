//! Packed object stores (ADR 0040), over the in-memory and local-filesystem
//! `object_store` backends: reads, listings, deletes, refreshes and repacks,
//! including repacks killed at every step and readers holding old indexes.

use std::collections::{BTreeMap, HashMap};
use std::ops::Range;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use async_trait::async_trait;
use bytes::Bytes;
use futures::stream::BoxStream;
use futures::TryStreamExt;
use leep_core::memory::check_blob_store_contract;
use leep_core::{BlobStore, Error, Hash, TreeNode};
use object_store::local::LocalFileSystem;
use object_store::memory::InMemory;
use object_store::path::Path;
use object_store::{
    CopyOptions, GetOptions, GetResult, ListResult, MultipartUpload, ObjectMeta, ObjectStore,
    ObjectStoreExt, PutMultipartOptions, PutOptions, PutPayload, PutResult,
};

use crate::objrepack::list_all_loose;
use crate::pack::{self, PackIndex};
use crate::{FsBlobStore, ObjectBlobStore, RepackOptions, RepackReport, RepackStep};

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

fn chain_hints(hashes: &[Hash]) -> Vec<(Hash, Option<Hash>)> {
    hashes
        .iter()
        .enumerate()
        .map(|(i, h)| (*h, i.checked_sub(1).map(|p| hashes[p])))
        .collect()
}

/// Each backend, with the temp dir that must outlive it.
fn backends() -> Vec<(
    &'static str,
    Arc<dyn ObjectStore>,
    Option<tempfile::TempDir>,
)> {
    let dir = tempfile::tempdir().unwrap();
    let local = LocalFileSystem::new_with_prefix(dir.path()).unwrap();
    vec![
        ("memory", Arc::new(InMemory::new()), None),
        ("local", Arc::new(local), Some(dir)),
    ]
}

/// Another handle on the same bucket, as another process would open it.
fn handle(store: &Arc<dyn ObjectStore>) -> ObjectBlobStore {
    ObjectBlobStore::new(store.clone())
}

/// A handle that lists packs on every miss and caches nothing decoded.
fn fresh(store: &Arc<dyn ObjectStore>) -> ObjectBlobStore {
    ObjectBlobStore::with_options(store.clone(), 0, Duration::ZERO)
}

async fn repack(store: &ObjectBlobStore, hints: Vec<(Hash, Option<Hash>)>) -> RepackReport {
    store
        .repack_publish(hints, RepackOptions::default())
        .await
        .unwrap()
        .finish()
        .await
        .unwrap()
}

async fn keys(store: &dyn ObjectStore, prefix: &str) -> Vec<String> {
    let p = Path::from(prefix);
    let mut out: Vec<String> = store
        .list(Some(&p))
        .map_ok(|o| o.location.to_string())
        .try_collect()
        .await
        .unwrap();
    out.sort();
    out
}

async fn loose_count(store: &dyn ObjectStore) -> usize {
    list_all_loose(store).await.unwrap().len()
}

async fn pack_ids(store: &dyn ObjectStore) -> Vec<String> {
    crate::objpacks::list_packs_dir(store).await.unwrap().0
}

async fn index_of(store: &dyn ObjectStore) -> (String, PackIndex) {
    let ids = pack_ids(store).await;
    assert_eq!(ids.len(), 1, "one pack");
    let bytes = store
        .get(&crate::objpacks::idx_key(&ids[0]))
        .await
        .unwrap()
        .bytes()
        .await
        .unwrap();
    (ids[0].clone(), PackIndex::decode(bytes.to_vec()).unwrap())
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
async fn packed_object_store_passes_the_contract() {
    for (name, objects, _dir) in backends() {
        let store = handle(&objects);
        check_blob_store_contract(&store).await;
        let report = repack(&store, Vec::new()).await;
        assert!(report.objects > 10, "{name}: {report:?}");
        assert_eq!(
            loose_count(&*objects).await,
            0,
            "{name}: every loose copy went"
        );
        assert_eq!(report.loose_removed, report.loose_before, "{name}");
        check_blob_store_contract(&store).await;
        check_blob_store_contract(&handle(&objects)).await;
        repack(&store, Vec::new()).await;
        check_blob_store_contract(&fresh(&objects)).await;
        assert!(
            keys(&*objects, "packs")
                .await
                .iter()
                .all(|k| !k.ends_with(".lease")),
            "{name}: the lease is released"
        );
    }
}

#[tokio::test]
async fn quiet_fault_wrapper_passes_the_contract_on_a_packed_object_store() {
    use leep_testkit::{FaultPlan, FaultyBlobStore};
    let store = ObjectBlobStore::in_memory();
    check_blob_store_contract(&store).await;
    repack(&store, Vec::new()).await;
    let faulty = FaultyBlobStore::new(Arc::new(store), FaultPlan::new(1));
    check_blob_store_contract(&faulty).await;
}

/// The bucket holds `packs/<id>.pack` and `packs/<id>.idx` in the filesystem
/// store's format: copied into a filesystem store, they read there too.
#[tokio::test]
async fn reads_after_repack_equal_the_originals_in_the_shared_format() {
    for (name, objects, _dir) in backends() {
        let store = handle(&objects);
        let mut originals: BTreeMap<Hash, Bytes> = BTreeMap::new();
        let vs = versions(80);
        let mut chain = Vec::new();
        for v in &vs {
            let h = store.put(v.clone()).await.unwrap();
            originals.insert(h, v.clone());
            chain.push(h);
        }
        let node = TreeNode::default();
        let node_bytes = Bytes::from(node.encode());
        store
            .put_with_hash(node.hash(), node_bytes.clone())
            .await
            .unwrap();
        originals.insert(node.hash(), node_bytes);
        originals.insert(store.put(Bytes::new()).await.unwrap(), Bytes::new());
        let big: Vec<u8> = (0..3_000_000u32)
            .map(|i| (i.wrapping_mul(2_654_435_761) >> 13) as u8)
            .collect();
        let big = Bytes::from(big);
        originals.insert(store.put(big.clone()).await.unwrap(), big);

        let report = repack(&store, chain_hints(&chain)).await;
        assert_eq!(report.objects, originals.len() as u64, "{name}");
        assert_eq!(report.loose_removed, originals.len() as u64, "{name}");
        assert_eq!((report.loose_after, report.loose_kept), (0, 0), "{name}");
        assert!(report.deltas >= 70, "{name}: {report:?}");
        assert_eq!(loose_count(&*objects).await, 0);

        let (id, idx) = index_of(&*objects).await;
        assert_eq!(
            keys(&*objects, "packs").await,
            vec![
                "packs/.gen".to_string(),
                format!("packs/{id}.idx"),
                format!("packs/{id}.pack")
            ],
            "{name}: only the stamp, the pack, its index and nothing else"
        );
        assert_eq!(idx.magic(), pack::IDX_MAGIC);
        for s in [handle(&objects), fresh(&objects)] {
            for (h, b) in &originals {
                assert_eq!(s.get(h).await.unwrap().as_ref(), Some(b), "{name}: {h}");
                assert!(s.contains(h).await.unwrap());
            }
        }

        let dir = tempfile::tempdir().unwrap();
        let packs = dir.path().join("packs");
        std::fs::create_dir_all(&packs).unwrap();
        for ext in ["pack", "idx"] {
            let key = Path::from(format!("packs/{id}.{ext}"));
            let bytes = objects.get(&key).await.unwrap().bytes().await.unwrap();
            std::fs::write(packs.join(format!("{id}.{ext}")), bytes).unwrap();
        }
        let fs = FsBlobStore::new(dir.path());
        for (h, b) in &originals {
            assert_eq!(
                fs.get(h).await.unwrap().as_ref(),
                Some(b),
                "{name}: fs reads {h}"
            );
        }
    }
}

#[tokio::test]
async fn listing_merges_loose_and_packed_and_keeps_ages() {
    for (name, objects, _dir) in backends() {
        let store = handle(&objects);
        let mut sizes = BTreeMap::new();
        for i in 0..30u32 {
            let b = Bytes::from(format!("packed {i} ").repeat(50 + i as usize));
            sizes.insert(store.put(b.clone()).await.unwrap(), b.len() as u64);
        }
        let ages: BTreeMap<Hash, Option<i64>> = list_all(&store, 1000)
            .await
            .into_iter()
            .map(|m| (m.hash, m.modified))
            .collect();
        repack(&store, Vec::new()).await;
        let after: BTreeMap<Hash, Option<i64>> = list_all(&store, 1000)
            .await
            .into_iter()
            .map(|m| (m.hash, m.modified))
            .collect();
        assert_eq!(after, ages, "{name}: packed objects keep their loose ages");
        for i in 0..30u32 {
            let b = Bytes::from(format!("loose {i}"));
            sizes.insert(store.put(b.clone()).await.unwrap(), b.len() as u64);
        }
        store
            .put(Bytes::from("packed 3 ".repeat(53)))
            .await
            .unwrap();
        let all = list_all(&store, 1000).await;
        assert!(all.windows(2).all(|w| w[0].hash < w[1].hash), "{name}");
        let listed: BTreeMap<Hash, u64> = all.iter().map(|m| (m.hash, m.size)).collect();
        assert_eq!(listed, sizes, "{name}: complete, with logical sizes");
        for page in [1, 3, 7] {
            assert_eq!(list_all(&store, page).await, all, "{name}: page {page}");
        }
        assert_eq!(
            store.list_page(Some(all[29].hash), 5).await.unwrap(),
            all[30..35]
        );
    }
}

#[tokio::test]
async fn tombstones_hide_packed_objects_an_upload_rescues_and_a_repack_drops_them() {
    for (name, objects, _dir) in backends() {
        let store = handle(&objects);
        let vs = versions(10);
        let mut hashes = Vec::new();
        for v in &vs {
            hashes.push(store.put(v.clone()).await.unwrap());
        }
        repack(&store, chain_hints(&hashes)).await;
        let (id, _) = index_of(&*objects).await;
        let doomed = [hashes[0], hashes[4], hashes[5]];
        let other = handle(&objects);
        assert!(other.contains(&hashes[4]).await.unwrap());
        assert!(other.get(&hashes[4]).await.unwrap().is_some());
        for h in &doomed {
            store.delete(h).await.unwrap();
            store.delete(h).await.unwrap();
        }
        let mut want: Vec<String> = doomed
            .iter()
            .map(|h| format!("packs/tombstones/{id}/{h}"))
            .collect();
        want.sort();
        assert_eq!(keys(&*objects, "packs/tombstones").await, want, "{name}");
        for s in [&store, &other] {
            for (i, h) in hashes.iter().enumerate() {
                let gone = doomed.contains(h);
                // `contains` is exact even from the handle that cached the
                // index before the deletes; `get` follows it.
                assert_eq!(s.contains(h).await.unwrap(), !gone, "{name}: contains {i}");
                assert_eq!(s.get(h).await.unwrap().is_none(), gone, "{name}: get {i}");
            }
            let listed: Vec<Hash> = list_all(s, 3).await.iter().map(|m| m.hash).collect();
            assert_eq!(listed.len(), hashes.len() - doomed.len(), "{name}");
        }
        // An upload rescuing a deleted blob wins over the tombstone.
        store.put(vs[5].clone()).await.unwrap();
        assert_eq!(other.get(&hashes[5]).await.unwrap().unwrap(), vs[5]);
        assert!(other.contains(&hashes[5]).await.unwrap());

        let report = repack(&store, chain_hints(&hashes)).await;
        assert_eq!(report.dropped_tombstoned, 2, "{name}: {report:?}");
        assert_eq!(report.objects, 8);
        assert!(
            keys(&*objects, "packs/tombstones").await.is_empty(),
            "{name}: tombstones of the replaced pack are gone"
        );
        for s in [&store, &other, &fresh(&objects)] {
            for (i, h) in hashes.iter().enumerate() {
                let gone = doomed.contains(h) && *h != hashes[5];
                assert_eq!(s.get(h).await.unwrap().is_none(), gone, "{name}: after {i}");
                assert_eq!(s.contains(h).await.unwrap(), !gone, "{name}: after {i}");
            }
        }
    }
}

#[tokio::test]
async fn a_corrupt_pack_entry_is_a_storage_error_not_wrong_bytes() {
    let objects: Arc<dyn ObjectStore> = Arc::new(InMemory::new());
    let store = handle(&objects);
    let vs = versions(4);
    let mut hashes = Vec::new();
    for v in &vs {
        hashes.push(store.put(v.clone()).await.unwrap());
    }
    repack(&store, chain_hints(&hashes)).await;
    let (id, idx) = index_of(&*objects).await;
    let key = crate::objpacks::pack_key(&id);
    let mut bytes = objects
        .get(&key)
        .await
        .unwrap()
        .bytes()
        .await
        .unwrap()
        .to_vec();
    let e = idx.find(&hashes[0]).unwrap();
    bytes[(e.offset + e.stored_len - 2) as usize] ^= 0x40;
    objects.put(&key, bytes.into()).await.unwrap();
    for h in &hashes {
        match fresh(&objects).get(h).await {
            Err(Error::Storage(msg)) => assert!(msg.contains("corrupt"), "{msg}"),
            other => panic!("expected a storage error, got {other:?}"),
        }
    }
    // A pack whose length is not the index's is refused.
    objects
        .put(&key, Bytes::from_static(b"LEEPPAK1").into())
        .await
        .unwrap();
    assert!(matches!(
        fresh(&objects).get(&hashes[1]).await,
        Err(Error::Storage(_))
    ));
}

#[tokio::test]
async fn one_repack_at_a_time_and_an_expired_lease_is_taken_over() {
    for (name, objects, _dir) in backends() {
        let store = handle(&objects);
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
            "{name}: {:?}",
            second.err()
        );
        first.finish().await.unwrap();
        repack(&store, Vec::new()).await;

        // A repack that died an hour ago left its lease behind.
        let lease = Path::from("packs/repack.lease");
        let stale = "leep repack lease\nholder dead/1/x\nexpires 1000\n";
        objects.put(&lease, stale.into()).await.unwrap();
        repack(&store, Vec::new()).await;
        assert!(objects.head(&lease).await.is_err(), "{name}: released");
        // A live one is respected.
        let live = format!(
            "leep repack lease\nholder other/2/y\nexpires {}\n",
            crate::fs::unix_secs(std::time::SystemTime::now()).unwrap() + 600
        );
        objects.put(&lease, live.into()).await.unwrap();
        let refused = store
            .repack_publish(Vec::new(), RepackOptions::default())
            .await;
        assert!(matches!(refused, Err(Error::Conflict(_))), "{name}");
    }
}

/// A world with a pack, newer loose objects, deleted packed objects and one
/// rescued by a later upload, so every kind of source is in play.
struct World {
    live: BTreeMap<Hash, Bytes>,
    gone: Vec<Hash>,
    hints: Vec<(Hash, Option<Hash>)>,
}

async fn build_world(store: &ObjectBlobStore) -> World {
    let vs = versions(24);
    let mut hashes = Vec::new();
    let mut live = BTreeMap::new();
    for v in &vs[..16] {
        let h = store.put(v.clone()).await.unwrap();
        hashes.push(h);
        live.insert(h, v.clone());
    }
    repack(store, chain_hints(&hashes)).await;
    for v in &vs[16..] {
        let h = store.put(v.clone()).await.unwrap();
        hashes.push(h);
        live.insert(h, v.clone());
    }
    let gone = vec![hashes[2], hashes[3]];
    for h in &gone {
        store.delete(h).await.unwrap();
        live.remove(h);
    }
    store.delete(&hashes[7]).await.unwrap();
    store.put(vs[7].clone()).await.unwrap();
    World {
        live,
        gone,
        hints: chain_hints(&hashes),
    }
}

async fn check_world(objects: &Arc<dyn ObjectStore>, w: &World, what: &str) {
    let store = fresh(objects);
    for (h, b) in &w.live {
        assert_eq!(store.get(h).await.unwrap().as_ref(), Some(b), "{what}: {h}");
        assert!(store.contains(h).await.unwrap(), "{what}");
    }
    for h in &w.gone {
        assert!(
            store.get(h).await.unwrap().is_none(),
            "{what}: {h} stays gone"
        );
        assert!(!store.contains(h).await.unwrap(), "{what}: {h} stays gone");
    }
    let listed: Vec<Hash> = list_all(&store, 5).await.iter().map(|m| m.hash).collect();
    assert_eq!(listed, w.live.keys().copied().collect::<Vec<_>>(), "{what}");
}

/// Abort a repack at each step, as a kill there would leave it, then check
/// every object reads, and that the next repack cleans up and succeeds.
#[tokio::test]
async fn a_repack_killed_at_any_step_leaves_a_readable_store() {
    let steps = [
        RepackStep::Started,
        RepackStep::Wrote(1),
        RepackStep::Wrote(10),
        RepackStep::PackSynced,
        RepackStep::PackRenamed,
        RepackStep::IndexSynced,
        RepackStep::Published,
        RepackStep::RemovingLoose(1),
        RepackStep::RemovingLoose(6),
        RepackStep::LooseMovedAside(4),
        RepackStep::LooseMovedAside(8),
        RepackStep::OldPacksRemoved,
        RepackStep::TombstonesRewritten,
    ];
    for (name, _, _) in backends() {
        for kill_at in steps {
            let mut b = backends();
            let (_, objects, _dir) = b.remove(if name == "memory" { 0 } else { 1 });
            let store = handle(&objects);
            let w = build_world(&store).await;
            check_world(&objects, &w, "before").await;
            let seen = Arc::new(Mutex::new(Vec::new()));
            let log = seen.clone();
            let opts = RepackOptions {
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
            let what = format!("{name}: killed at {kill_at:?}");
            assert!(res.is_err(), "{what} was reached");
            assert!(seen.lock().unwrap().contains(&kill_at), "{what}");
            check_world(&objects, &w, &what).await;

            let report = repack(&store, w.hints.clone()).await;
            check_world(&objects, &w, &format!("{what}, repacked")).await;
            assert_eq!(pack_ids(&*objects).await.len(), 1, "{what}");
            assert_eq!(report.objects, w.live.len() as u64, "{what}");
            assert_eq!(loose_count(&*objects).await, 0, "{what}");
            let (id, _) = index_of(&*objects).await;
            // An emptied retired record stays, empty (ADR 0080).
            let mut left = keys(&*objects, "packs").await;
            if let Ok(r) = objects.get(&Path::from("packs/.retired")).await {
                assert!(r.bytes().await.unwrap().is_empty(), "{what}");
                left.retain(|k| k != "packs/.retired");
            }
            assert_eq!(
                left,
                vec![
                    "packs/.gen".to_string(),
                    format!("packs/{id}.idx"),
                    format!("packs/{id}.pack")
                ],
                "{what}: no garbage, tombstones or lease left"
            );
        }
    }
}

/// Run `f` to completion from a hook, which may be on the runtime's thread.
fn block_on_side<F: std::future::Future<Output = leep_core::Result<()>> + Send + 'static>(
    f: F,
) -> leep_core::Result<()> {
    std::thread::spawn(move || {
        tokio::runtime::Builder::new_current_thread()
            .build()
            .unwrap()
            .block_on(f)
    })
    .join()
    .unwrap()
}

/// GC deleting objects while a repack runs: what it deleted stays deleted,
/// and an upload that rescues a deleted blob keeps its loose copy.
#[tokio::test]
async fn deletes_during_a_repack_stay_deleted() {
    for (name, objects, _dir) in backends() {
        let store = handle(&objects);
        let w = build_world(&store).await;
        let victims: Vec<Hash> = w.live.keys().take(3).copied().collect();
        let gc = handle(&objects);
        let published = store
            .repack_publish(w.hints.clone(), RepackOptions::default())
            .await
            .unwrap();
        for h in &victims {
            gc.delete(h).await.unwrap();
        }
        gc.put(w.live[&victims[0]].clone()).await.unwrap();
        published.finish().await.unwrap();
        let reader = fresh(&objects);
        assert_eq!(
            reader.get(&victims[0]).await.unwrap().unwrap(),
            w.live[&victims[0]],
            "{name}"
        );
        for h in &victims[1..] {
            assert!(reader.get(h).await.unwrap().is_none(), "{name}");
            assert!(!reader.contains(h).await.unwrap(), "{name}");
        }

        // A delete while the pack was being written.
        let gc2 = gc.clone();
        let victim = *w.live.keys().nth(5).unwrap();
        let opts = RepackOptions {
            hook: Some(Arc::new(move |s| {
                if s == RepackStep::IndexSynced {
                    let gc = gc2.clone();
                    block_on_side(async move { gc.delete(&victim).await })?;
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
        assert_eq!(r.late_tombstones, 1, "{name}: {r:?}");
        assert!(
            fresh(&objects).get(&victim).await.unwrap().is_none(),
            "{name}"
        );
    }
}

/// GC deletes a packed blob and an upload rescues it in the moment between
/// the repack's last look at the tombstones and its delete of the loose
/// copies: the repack notices and puts the loose copy back.
#[tokio::test]
async fn a_rescue_racing_the_loose_delete_keeps_its_copy() {
    let objects: Arc<dyn ObjectStore> = Arc::new(InMemory::new());
    let store = handle(&objects);
    let vs = versions(3);
    for v in &vs {
        store.put(v.clone()).await.unwrap();
    }
    let victim = Hash::of_blob(&vs[1]);
    let gc = handle(&objects);
    let (gc2, data) = (gc.clone(), vs[1].clone());
    let opts = RepackOptions {
        hook: Some(Arc::new(move |s| {
            if s == RepackStep::RemovingLoose(3) {
                // GC's delete: tombstone the new pack's copy, delete the
                // loose one; then the upload writes it again, unchanged.
                let (gc, data) = (gc2.clone(), data.clone());
                block_on_side(async move {
                    gc.delete(&victim).await?;
                    gc.put(data).await.map(|_| ())
                })?;
            }
            Ok(())
        })),
        ..RepackOptions::default()
    };
    let published = store.repack_publish(Vec::new(), opts).await.unwrap();
    let r = published.finish().await.unwrap();
    assert_eq!(r.loose_kept, 1, "{r:?}");
    assert_eq!(fresh(&objects).get(&victim).await.unwrap().unwrap(), vs[1]);
    assert!(fresh(&objects).contains(&victim).await.unwrap());
}

/// A pack another process publishes becomes visible on a miss, at most one
/// refresh interval after the previous listing.
#[tokio::test]
async fn a_miss_refreshes_and_finds_a_new_pack() {
    let objects: Arc<dyn ObjectStore> = Arc::new(InMemory::new());
    let writer = handle(&objects);
    let h = writer.put(Bytes::from("soon packed")).await.unwrap();
    let eager = fresh(&objects);
    let lazy = ObjectBlobStore::with_options(objects.clone(), 0, Duration::from_secs(3600));
    for r in [&eager, &lazy] {
        assert!(r.get(&Hash::of_blob(b"absent")).await.unwrap().is_none());
    }
    repack(&writer, Vec::new()).await;
    assert_eq!(loose_count(&*objects).await, 0);
    assert_eq!(&eager.get(&h).await.unwrap().unwrap()[..], b"soon packed");
    assert!(eager.contains(&h).await.unwrap());
    // Within the interval a miss does not list tombstones again, but it
    // lists `packs/` for packs published since (ADR 0068): another server's
    // land pack is read at once.
    assert_eq!(&lazy.get(&h).await.unwrap().unwrap()[..], b"soon packed");
    assert!(lazy.contains(&h).await.unwrap());
}

/// A reader holding the index of a pack that a later repack replaced and
/// deleted after its fence: its reads hit a missing pack, refresh and find
/// the object in the new pack, and `contains` sees a delete made in the new
/// pack only.
#[tokio::test]
async fn a_reader_with_an_old_index_finds_objects_in_the_new_pack() {
    for (name, objects, _dir) in backends() {
        let writer = handle(&objects);
        let vs = versions(6);
        let mut hashes = Vec::new();
        for v in &vs {
            hashes.push(writer.put(v.clone()).await.unwrap());
        }
        repack(&writer, chain_hints(&hashes)).await;
        let old = pack_ids(&*objects).await;
        let reader = ObjectBlobStore::with_options(objects.clone(), 0, Duration::from_secs(3600));
        assert_eq!(reader.get(&hashes[0]).await.unwrap().unwrap(), vs[0]);
        writer.put(Bytes::from("one more")).await.unwrap();
        repack(&writer, chain_hints(&hashes)).await;
        let new = pack_ids(&*objects).await;
        assert_ne!(old, new, "{name}: the old pack was replaced and deleted");
        for (h, v) in hashes.iter().zip(&vs) {
            assert_eq!(&reader.get(h).await.unwrap().unwrap(), v, "{name}");
        }

        let stale = ObjectBlobStore::with_options(objects.clone(), 0, Duration::from_secs(3600));
        assert!(stale.contains(&hashes[1]).await.unwrap());
        writer.put(Bytes::from("and another")).await.unwrap();
        repack(&writer, Vec::new()).await;
        writer.delete(&hashes[1]).await.unwrap();
        assert!(!stale.contains(&hashes[1]).await.unwrap(), "{name}");
        assert!(stale.contains(&hashes[2]).await.unwrap(), "{name}");
    }
}

/// Requests by kind, to measure what reads and repacks cost.
#[derive(Debug)]
struct Counting {
    inner: InMemory,
    counts: Mutex<HashMap<&'static str, u64>>,
    /// Ranged reads of these keys fail.
    fail_range: Mutex<Vec<Path>>,
    /// The length of each ranged read.
    range_lens: Mutex<Vec<u64>>,
    /// The bytes each `get_ranges` call asked for, gaps left out.
    asked_bytes: Mutex<Vec<u64>>,
    /// The key of each ranged read.
    range_paths: Mutex<Vec<Path>>,
}

impl Counting {
    fn bump(&self, what: &'static str) {
        *self.counts.lock().unwrap().entry(what).or_default() += 1;
    }

    fn take(&self) -> BTreeMap<&'static str, u64> {
        std::mem::take(&mut *self.counts.lock().unwrap())
            .into_iter()
            .collect()
    }
}

impl std::fmt::Display for Counting {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "Counting({})", self.inner)
    }
}

#[async_trait]
impl ObjectStore for Counting {
    async fn put_opts(
        &self,
        location: &Path,
        payload: PutPayload,
        opts: PutOptions,
    ) -> object_store::Result<PutResult> {
        self.bump("PUT");
        self.inner.put_opts(location, payload, opts).await
    }
    async fn put_multipart_opts(
        &self,
        location: &Path,
        opts: PutMultipartOptions,
    ) -> object_store::Result<Box<dyn MultipartUpload>> {
        self.bump("multipart upload");
        self.inner.put_multipart_opts(location, opts).await
    }
    async fn get_opts(
        &self,
        location: &Path,
        options: GetOptions,
    ) -> object_store::Result<GetResult> {
        self.bump(if options.head {
            "HEAD"
        } else if options.range.is_some() {
            "GET range"
        } else {
            "GET"
        });
        if let Some(object_store::GetRange::Bounded(r)) = &options.range {
            self.range_lens.lock().unwrap().push(r.end - r.start);
            self.range_paths.lock().unwrap().push(location.clone());
        }
        if options.range.is_some() && self.fail_range.lock().unwrap().contains(location) {
            return Err(object_store::Error::Generic {
                store: "Counting",
                source: "injected ranged read failure".into(),
            });
        }
        self.inner.get_opts(location, options).await
    }
    async fn get_ranges(
        &self,
        location: &Path,
        ranges: &[Range<u64>],
    ) -> object_store::Result<Vec<Bytes>> {
        self.asked_bytes
            .lock()
            .unwrap()
            .push(ranges.iter().map(|r| r.end - r.start).sum());
        // The default coalesces and calls `get_range` (counted) per run.
        object_store::coalesce_ranges(
            ranges,
            |r| self.get_range(location, r),
            object_store::OBJECT_STORE_COALESCE_DEFAULT,
        )
        .await
    }
    fn delete_stream(
        &self,
        locations: BoxStream<'static, object_store::Result<Path>>,
    ) -> BoxStream<'static, object_store::Result<Path>> {
        self.bump("DELETE");
        self.inner.delete_stream(locations)
    }
    fn list(&self, prefix: Option<&Path>) -> BoxStream<'static, object_store::Result<ObjectMeta>> {
        self.bump("LIST");
        self.inner.list(prefix)
    }
    async fn list_with_delimiter(&self, prefix: Option<&Path>) -> object_store::Result<ListResult> {
        self.bump("LIST");
        self.inner.list_with_delimiter(prefix).await
    }
    async fn copy_opts(
        &self,
        from: &Path,
        to: &Path,
        options: CopyOptions,
    ) -> object_store::Result<()> {
        self.inner.copy_opts(from, to, options).await
    }
}

/// What a read and a repack cost in requests, for ADR 0040. Printed with
/// `--nocapture`; the asserts pin the per-read costs.
#[tokio::test]
async fn request_counts() {
    let counting = Arc::new(Counting {
        inner: InMemory::new(),
        counts: Mutex::default(),
        fail_range: Mutex::default(),
        range_lens: Mutex::default(),
        asked_bytes: Mutex::default(),
        range_paths: Mutex::default(),
    });
    let objects: Arc<dyn ObjectStore> = counting.clone();
    let store = handle(&objects);
    let vs = versions(200);
    let mut hashes = Vec::new();
    for v in &vs {
        hashes.push(store.put(v.clone()).await.unwrap());
    }
    counting.take();
    let report = repack(&store, chain_hints(&hashes)).await;
    let repack_counts = counting.take();
    println!(
        "repack of {} loose objects: {repack_counts:?}",
        report.objects
    );
    let again = repack(&store, chain_hints(&hashes)).await;
    let again_counts = counting.take();
    println!("the same repack again: {again_counts:?}");
    assert_eq!(again.pack_id, report.pack_id, "nothing changed");
    assert!(
        !again_counts.contains_key("multipart upload"),
        "{again_counts:?}"
    );

    let reader = ObjectBlobStore::with_options(objects.clone(), 0, Duration::from_secs(3600));
    reader.get(&hashes[0]).await.unwrap().unwrap();
    println!("first read (loads the index): {:?}", counting.take());
    reader.get(&hashes[199]).await.unwrap().unwrap();
    let cold = counting.take();
    println!("packed read, depth-32 chain, no decoded cache: {cold:?}");
    assert_eq!(cold.get("GET"), Some(&1), "one loose miss");
    assert!(cold.get("GET range").is_some_and(|n| *n <= 2), "{cold:?}");
    let cached =
        ObjectBlobStore::with_options(objects.clone(), 64 << 20, Duration::from_secs(3600));
    cached.get(&hashes[198]).await.unwrap();
    counting.take();
    cached.get(&hashes[199]).await.unwrap();
    let warm = counting.take();
    println!("packed read, base in the decoded cache: {warm:?}");
    assert_eq!(
        (warm.get("GET"), warm.get("GET range")),
        (Some(&1), Some(&1))
    );
    reader.contains(&hashes[5]).await.unwrap();
    let contains = counting.take();
    println!("packed contains: {contains:?}");
    assert_eq!(contains.get("HEAD"), Some(&3), "loose, tombstone, index");
    assert!(reader
        .get(&Hash::of_blob(b"absent"))
        .await
        .unwrap()
        .is_none());
    let miss = counting.take();
    println!("miss within the refresh interval: {miss:?}");
    // The loose GET, and a GET of the unchanged stamp (none if one less
    // than 50 ms old is reused) instead of a listing of `packs/` (ADR 0070).
    assert!(
        miss.get("GET").is_some_and(|n| (1..=2).contains(n)),
        "{miss:?}"
    );
    assert!(!miss.contains_key("HEAD"), "{miss:?}");
    assert!(!miss.contains_key("LIST"), "{miss:?}");
    assert!(reader
        .get(&Hash::of_blob(b"absent"))
        .await
        .unwrap()
        .is_none());
    let again = counting.take();
    println!("another miss within the stamp window: {again:?}");
    assert!(again.get("GET").is_some_and(|n| *n <= 2), "{again:?}");
    assert!(!again.contains_key("LIST"), "{again:?}");
    assert!(reader
        .get_exact(&Hash::of_blob(b"absent"))
        .await
        .unwrap()
        .is_none());
    let exact = counting.take();
    println!("exact miss: {exact:?}");
    assert_eq!(exact.get("LIST"), Some(&1), "one forced listing: {exact:?}");
}

/// An object store's full repack leaves loose objects that start with a
/// `leave_loose` prefix and that the hints do not list (segment blobs, ADR
/// 0108): they read back as before and a delete removes them; one the hints
/// list is packed.
#[tokio::test]
async fn a_full_repack_leaves_segment_blobs_loose() {
    for (name, objects, _dir) in backends() {
        let store = handle(&objects);
        let leave = crate::LeaveLoose::new([b"leep:derived-segment-index-v1\0".to_vec()]);
        let seg = Bytes::from(format!(
            "leep:derived-segment-index-v1\0{}",
            "rows ".repeat(50)
        ));
        let seg_hash = store.put(seg.clone()).await.unwrap();
        let listed = Bytes::from(format!(
            "leep:derived-segment-index-v1\0{}",
            "file ".repeat(9)
        ));
        let listed_hash = store.put(listed.clone()).await.unwrap();
        let plain: Vec<Hash> = {
            let mut v = Vec::new();
            for b in versions(8) {
                v.push(store.put(b).await.unwrap());
            }
            v
        };
        assert_eq!(
            store
                .loose_matching(&[(seg_hash, seg.len() as u64), (plain[0], 1)], &leave)
                .await
                .unwrap(),
            vec![seg_hash]
        );
        let mut hints = chain_hints(&plain);
        hints.push((listed_hash, None));
        let r = store
            .repack_publish(
                hints,
                RepackOptions {
                    leave_loose: leave,
                    ..RepackOptions::default()
                },
            )
            .await
            .unwrap()
            .finish()
            .await
            .unwrap();
        assert_eq!(r.left_loose, vec![seg_hash], "{name}: {r:?}");
        assert_eq!(r.objects, 9, "{name}: {r:?}");
        assert_eq!(loose_count(&*objects).await, 1, "{name}");
        let reader = fresh(&objects);
        assert_eq!(reader.get(&seg_hash).await.unwrap().unwrap(), seg);
        assert_eq!(reader.get(&listed_hash).await.unwrap().unwrap(), listed);
        store.delete(&seg_hash).await.unwrap();
        assert_eq!(loose_count(&*objects).await, 0, "{name}");
        assert!(
            !fresh(&objects).contains(&seg_hash).await.unwrap(),
            "{name}"
        );
        check_blob_store_contract(&fresh(&objects)).await;
    }
}

/// A ranged read that fails for one loose object does not hide the answers
/// for the others (ADR 0108): the sniff reports that one's error and the
/// rest's matches, and a full repack given `leave_loose` packs the one it
/// could not read (as before) and leaves the segments loose.
#[tokio::test]
async fn a_failed_sniff_of_one_object_keeps_the_others() {
    let counting = Arc::new(Counting {
        inner: InMemory::new(),
        counts: Mutex::default(),
        fail_range: Mutex::default(),
        range_lens: Mutex::default(),
        asked_bytes: Mutex::default(),
        range_paths: Mutex::default(),
    });
    let objects: Arc<dyn ObjectStore> = counting.clone();
    let store = handle(&objects);
    let leave = crate::LeaveLoose::new([b"leep:gc-mark-segment-v1\0".to_vec()]);
    let mut segs = Vec::new();
    for i in 0..4 {
        let b = format!("leep:gc-mark-segment-v1\0{}", format!("{i} ").repeat(40));
        segs.push((
            store.put(Bytes::from(b.clone())).await.unwrap(),
            b.len() as u64,
        ));
    }
    let plain = Bytes::from_static(b"an ordinary loose object\n");
    let plain_hash = store.put(plain.clone()).await.unwrap();
    counting
        .fail_range
        .lock()
        .unwrap()
        .push(ObjectBlobStore::key(&segs[1].0));
    let mut ask = segs.clone();
    ask.push((plain_hash, plain.len() as u64));
    let got: HashMap<Hash, Result<bool, String>> = store
        .loose_sniff(&ask, &leave)
        .await
        .into_iter()
        .map(|(h, r)| (h, r.map_err(|e| e.to_string())))
        .collect();
    assert_eq!(got.len(), 5);
    assert!(got[&segs[1].0].is_err(), "{got:?}");
    for (h, _) in segs.iter().filter(|(h, _)| *h != segs[1].0) {
        assert_eq!(got[h], Ok(true));
    }
    assert_eq!(got[&plain_hash], Ok(false));
    assert!(store.loose_matching(&ask, &leave).await.is_err());

    let r = store
        .repack_publish(
            Vec::<(Hash, Option<Hash>)>::new(),
            RepackOptions {
                leave_loose: leave,
                ..RepackOptions::default()
            },
        )
        .await
        .unwrap()
        .finish()
        .await
        .unwrap();
    let mut left: Vec<Hash> = segs
        .iter()
        .map(|(h, _)| *h)
        .filter(|h| *h != segs[1].0)
        .collect();
    left.sort();
    assert_eq!(r.left_loose, left, "{r:?}");
    assert_eq!(
        r.objects, 2,
        "the plain object and the unread segment: {r:?}"
    );
    assert_eq!(loose_count(&*objects).await, 3);
    counting.fail_range.lock().unwrap().clear();
    let reader = fresh(&objects);
    for (h, _) in &segs {
        assert!(reader.contains(h).await.unwrap());
    }
    assert_eq!(reader.get(&plain_hash).await.unwrap().unwrap(), plain);
}

/// `read_order` on the object store gives packed objects by offset in the
/// packs already listed, then the rest as asked, every position once, and
/// makes no request: before the first listing it gives the order asked.
/// `read_lens` gives the packed objects' lengths, also without a request.
#[tokio::test]
async fn read_order_makes_no_request() {
    let counting = Arc::new(Counting {
        inner: InMemory::new(),
        counts: Mutex::default(),
        fail_range: Mutex::default(),
        range_lens: Mutex::default(),
        asked_bytes: Mutex::default(),
        range_paths: Mutex::default(),
    });
    let objects: Arc<dyn ObjectStore> = counting.clone();
    let store = handle(&objects);
    let vs = versions(8);
    let mut hashes = Vec::new();
    for v in &vs {
        hashes.push(store.put(v.clone()).await.unwrap());
    }
    repack(&store, chain_hints(&hashes)).await;
    let absent = Hash::of_blob(b"absent");
    let asked = [hashes[6], absent, hashes[2], hashes[6], hashes[0]];
    let s = handle(&objects);
    counting.take();
    assert_eq!(
        s.read_order(&asked).await.unwrap(),
        (0..asked.len()).collect::<Vec<_>>()
    );
    assert!(counting.take().is_empty(), "no listing for a hint");
    s.warm().await.unwrap();
    counting.take();
    let order = s.read_order(&asked).await.unwrap();
    assert!(counting.take().is_empty(), "no request");
    let (_, idx) = index_of(&*objects).await;
    let offset = |i: usize| idx.find(&asked[i]).unwrap().offset;
    let (packed, rest) = order.split_at(4);
    assert!(
        packed.windows(2).all(|w| offset(w[0]) <= offset(w[1])),
        "{order:?}"
    );
    assert_eq!(rest, &[1]);
    counting.take();
    let lens = s.read_lens(&asked).await.unwrap();
    assert!(counting.take().is_empty(), "no request for lengths");
    for (i, len) in lens.iter().enumerate() {
        let packed = idx.find(&asked[i]).map(|e| e.len);
        assert_eq!(*len, packed, "length of position {i}");
        if let Some(len) = len {
            assert_eq!(*len, s.get(&asked[i]).await.unwrap().unwrap().len() as u64);
        }
    }
    let ordered: Vec<Hash> = order.iter().map(|&i| asked[i]).collect();
    let got = s.get_many_passing(&ordered).await.unwrap();
    for (k, &i) in order.iter().enumerate() {
        assert_eq!(got[k], s.get(&asked[i]).await.unwrap());
    }
}

fn counting() -> (Arc<Counting>, Arc<dyn ObjectStore>) {
    let counting = Arc::new(Counting {
        inner: InMemory::new(),
        counts: Mutex::default(),
        fail_range: Mutex::default(),
        range_lens: Mutex::default(),
        asked_bytes: Mutex::default(),
        range_paths: Mutex::default(),
    });
    let objects: Arc<dyn ObjectStore> = counting.clone();
    (counting, objects)
}

/// `versions(n)` put and repacked as one delta chain.
async fn packed_chain(objects: &Arc<dyn ObjectStore>, n: usize) -> (Vec<Bytes>, Vec<Hash>) {
    let store = handle(objects);
    let vs = versions(n);
    let mut hashes = Vec::new();
    for v in &vs {
        hashes.push(store.put(v.clone()).await.unwrap());
    }
    repack(&store, chain_hints(&hashes)).await;
    (vs, hashes)
}

/// A passing read of many packed objects answers as `get` does, loose and
/// absent ones included, and fetches the frames of all their chains in one
/// ranged read of the pack, not one per object.
#[tokio::test]
async fn passing_reads_fetch_a_calls_frames_together() {
    let (counting, objects) = counting();
    let (vs, hashes) = packed_chain(&objects, 40).await;
    let store = handle(&objects);
    let loose = store.put(Bytes::from_static(b"loose")).await.unwrap();
    let absent = Hash::of_blob(b"absent");
    let mut asked = vec![hashes[39], absent, hashes[0], loose, hashes[20], hashes[39]];
    asked.extend(hashes.iter().rev().step_by(3));
    let s = handle(&objects);
    s.warm().await.unwrap();
    counting.take();
    let got = s.get_many_passing(&asked).await.unwrap();
    let counts = counting.take();
    for (h, b) in asked.iter().zip(&got) {
        let want = hashes.iter().position(|x| x == h).map(|i| vs[i].clone());
        let want = want.or((*h == loose).then(|| Bytes::from_static(b"loose")));
        assert_eq!(b, &want, "{h}");
    }
    assert_eq!(counts.get("GET range"), Some(&1), "{counts:?}");
    assert_eq!(
        counts.get("GET").copied(),
        Some(asked.len() as u64),
        "a loose look each"
    );
}

/// The ranged reads of each round of a passing read, from a hook run after
/// each round's fetch.
fn rounds_of(counting: &Arc<Counting>) -> Arc<Mutex<Vec<Vec<u64>>>> {
    counting.range_lens.lock().unwrap().clear();
    let rounds: Arc<Mutex<Vec<Vec<u64>>>> = Arc::default();
    let (c, r) = (counting.clone(), rounds.clone());
    crate::objpacks::AFTER_FETCH.with(|h| {
        *h.borrow_mut() = Some(Box::new(move |_| {
            r.lock()
                .unwrap()
                .push(std::mem::take(&mut *c.range_lens.lock().unwrap()))
        }))
    });
    rounds
}

/// Past its limit of frame bytes, a passing read fetches the rest in
/// further rounds. A round passes the limit by at most its last object's
/// new frames: here one, since the frames below it are in the call's cache
/// from earlier rounds. Every frame is fetched once.
#[tokio::test]
async fn passing_reads_go_in_rounds_within_their_frame_limit() {
    let (counting, objects) = counting();
    let (vs, hashes) = packed_chain(&objects, 60).await;
    let s = handle(&objects);
    s.warm().await.unwrap();
    let (_, idx) = index_of(&*objects).await;
    let frames: Vec<u64> = hashes
        .iter()
        .map(|h| idx.find(h).unwrap().stored_len)
        .collect();
    let limit = (frames.iter().sum::<u64>() / 5) as usize;
    let rounds = rounds_of(&counting);
    let own = crate::packset::PassCache::new(1 << 20);
    let got = s
        .packs
        .get_many_passing_within(&hashes, &own, limit, crate::objpacks::PASS_GAP)
        .await
        .unwrap();
    crate::objpacks::AFTER_FETCH.with(|h| *h.borrow_mut() = None);
    assert_eq!(got, vs.iter().cloned().map(Some).collect::<Vec<_>>());
    let rounds: Vec<u64> = rounds
        .lock()
        .unwrap()
        .iter()
        .map(|r| r.iter().sum())
        .collect();
    assert!(rounds.len() >= 4, "rounds: {rounds:?}");
    let widest = *frames.iter().max().unwrap();
    assert!(
        rounds.iter().all(|&r| r <= limit as u64 + widest),
        "{rounds:?} within {limit}"
    );
    assert_eq!(rounds.iter().sum::<u64>(), frames.iter().sum::<u64>());
}

/// Small frames far apart in a pack, with other content between them, are
/// fetched in reads that span at most the round's limit, gaps included. A
/// gap wider than the one reads merge across is not merged: the reads are
/// then the frames, each fetched once. With a gap that merges them, the
/// reads still span at most the limit.
#[tokio::test]
async fn passing_reads_fetch_far_frames_without_what_lies_between() {
    let (counting, objects) = counting();
    let store = handle(&objects);
    let mut small = Vec::new();
    let mut hints = Vec::new();
    let mut seed = 7u64;
    for i in 0..48 {
        let text = format!("node {i}: ").repeat(200);
        let h = store.put(Bytes::from(text.clone())).await.unwrap();
        small.push((h, Bytes::from(text)));
        hints.push((h, None));
        // About 100 KiB that does not compress, as file content between
        // tree nodes.
        let big: Vec<u8> = (0..100 << 10)
            .map(|_| {
                seed = seed.wrapping_mul(6364136223846793005).wrapping_add(1);
                (seed >> 56) as u8
            })
            .collect();
        hints.push((store.put(Bytes::from(big)).await.unwrap(), None));
    }
    repack(&store, hints).await;
    let (_, idx) = index_of(&*objects).await;
    let mut at: Vec<(u64, u64)> = small
        .iter()
        .map(|(h, _)| {
            let e = idx.find(h).unwrap();
            (e.offset, e.stored_len)
        })
        .collect();
    at.sort();
    // The test's premise: the frames lie about 100 KiB apart, nearer than
    // `object_store` coalesces.
    let gaps: Vec<u64> = at.windows(2).map(|w| w[1].0 - (w[0].0 + w[0].1)).collect();
    assert!(
        gaps.iter().all(|&g| g > 64 << 10 && g < 1 << 20),
        "{gaps:?}"
    );
    let frames: u64 = at.iter().map(|(_, l)| l).sum();
    let widest = at.iter().map(|(_, l)| *l).max().unwrap();
    let asked: Vec<Hash> = small.iter().map(|(h, _)| *h).collect();
    let want: Vec<Option<Bytes>> = small.iter().map(|(_, b)| Some(b.clone())).collect();
    // Rounds of a quarter of the frames, then one round whose reads may
    // merge four or so frames each.
    for (gap, limit) in [(64 << 10, (frames / 4) as usize), (1 << 20, 400 << 10)] {
        let s = handle(&objects);
        s.warm().await.unwrap();
        let rounds = rounds_of(&counting);
        let own = crate::packset::PassCache::new(1 << 20);
        let got = s
            .packs
            .get_many_passing_within(&asked, &own, limit, gap)
            .await
            .unwrap();
        crate::objpacks::AFTER_FETCH.with(|h| *h.borrow_mut() = None);
        assert_eq!(got, want, "gap {gap}");
        let rounds = rounds.lock().unwrap().clone();
        for r in &rounds {
            assert!(
                r.iter().all(|&l| l <= limit as u64),
                "gap {gap}: a read past {limit}: {r:?}"
            );
        }
        let reads: Vec<u64> = rounds.iter().flatten().copied().collect();
        if gap < gaps.iter().copied().min().unwrap() {
            let mut lens: Vec<u64> = at.iter().map(|(_, l)| *l).collect();
            let mut got_lens = reads.clone();
            lens.sort();
            got_lens.sort();
            assert_eq!(got_lens, lens, "one read per frame, each once");
            assert!(rounds.len() >= 4, "rounds: {rounds:?}");
            for r in &rounds {
                let held: u64 = r.iter().sum();
                assert!(held <= limit as u64 + widest, "{held} in a round");
            }
        } else {
            assert!(reads.len() < at.len(), "gap {gap} merges: {reads:?}");
        }
    }
}

/// `pass_reads` over many random sets of frames, some wider than the
/// limit, some touching, some far apart: every frame lies in exactly one
/// read; reads are in order and do not overlap; frames share a read only
/// when at most `gap` apart; a read spans at most the limit or is one
/// frame; a group's reads span at most the limit together, or the group is
/// one read.
#[test]
fn pass_reads_keep_their_bounds_on_random_frames() {
    let mut x: u64 = 0x9e37_79b9_7f4a_7c15;
    let mut next = move |n: u64| {
        x ^= x << 13;
        x ^= x >> 7;
        x ^= x << 17;
        x % n
    };
    for case in 0..5_000 {
        let limit = 1 + next(4 << 10);
        let gap = [0, 1, 64, 1 << 10, 64 << 10][next(5) as usize];
        let mut frames = BTreeMap::new();
        let mut at = next(1 << 10);
        for _ in 0..1 + next(60) {
            let len = match next(8) {
                0 => limit + 1 + next(2 * limit),
                1 => limit,
                _ => 1 + next(limit / 2 + 1),
            };
            frames.insert(at, len);
            at += len + [0, next(64), next(2 << 10), next(256 << 10)][next(4) as usize];
        }
        let groups = crate::objpacks::pass_reads(&frames, gap, limit);
        let what =
            format!("case {case}: gap {gap} limit {limit} frames {frames:?} groups {groups:?}");
        let reads: Vec<&Range<u64>> = groups.iter().flatten().collect();
        for w in reads.windows(2) {
            assert!(w[0].end <= w[1].start, "{what}");
        }
        for g in &groups {
            assert!(!g.is_empty(), "{what}");
            let span: u64 = g.iter().map(|r| r.end - r.start).sum();
            assert!(span <= limit || g.len() == 1, "{what}");
        }
        for r in &reads {
            let inside: Vec<(u64, u64)> = frames
                .range(r.start..r.end)
                .map(|(&o, &l)| (o, l))
                .collect();
            assert!(!inside.is_empty(), "{what}");
            assert_eq!(inside[0].0, r.start, "{what}");
            assert_eq!(inside.last().map(|(o, l)| o + l), Some(r.end), "{what}");
            for w in inside.windows(2) {
                assert!(w[1].0 <= w[0].0 + w[0].1 + gap, "{what}");
            }
            assert!(r.end - r.start <= limit || inside.len() == 1, "{what}");
        }
        for (&o, &l) in &frames {
            let holding = reads
                .iter()
                .filter(|r| r.start <= o && o + l <= r.end)
                .count();
            assert_eq!(holding, 1, "{what}: frame at {o}");
        }
    }
}

/// A pack repacked away after the view was listed answers 404 once: the
/// passing read lists `packs/` again and plans what is left on that view,
/// so it fetches the rest as a read on a fresh view does, not one object
/// at a time. A frame that fails its hash is an error.
#[tokio::test]
async fn passing_reads_plan_again_after_a_gone_pack_and_refuse_damage() {
    let (counting, objects) = counting();
    let (vs, hashes) = packed_chain(&objects, 40).await;
    let (before, _) = index_of(&*objects).await;
    let stale = [handle(&objects), handle(&objects)];
    for s in &stale {
        s.warm().await.unwrap();
    }
    // Another process repacks: the pack these views list goes.
    repack(
        &handle(&objects),
        hashes.iter().rev().map(|h| (*h, None)).collect(),
    )
    .await;
    let (after, idx) = index_of(&*objects).await;
    assert_ne!(before, after, "a new pack");
    let keys = [
        crate::objpacks::pack_key(&before),
        crate::objpacks::pack_key(&after),
    ];
    // Ranged reads of the gone pack and of the new one since the last call.
    let asked = || {
        let paths = std::mem::take(&mut *counting.range_paths.lock().unwrap());
        keys.clone()
            .map(|k| paths.iter().filter(|p| **p == k).count())
    };
    let frames: u64 = hashes.iter().map(|h| idx.find(h).unwrap().stored_len).sum();
    // Rounds of about a quarter of the frames, and rounds of one object.
    for (s, limit) in stale.iter().zip([frames as usize / 4, 1]) {
        let read = |s: &ObjectBlobStore| {
            let own = crate::packset::PassCache::new(1 << 20);
            let (packs, hashes) = (s.packs.clone(), hashes.clone());
            async move {
                packs
                    .get_many_passing_within(&hashes, &own, limit, crate::objpacks::PASS_GAP)
                    .await
                    .unwrap()
            }
        };
        let listed_now = handle(&objects);
        listed_now.warm().await.unwrap();
        asked();
        assert_eq!(read(&listed_now).await.len(), hashes.len());
        let [_, want] = asked();
        assert!(want < hashes.len() || limit == 1, "{want} reads");
        let got = read(s).await;
        assert_eq!(got, vs.iter().cloned().map(Some).collect::<Vec<_>>());
        assert_eq!(asked(), [1, want], "limit {limit}");
    }
    let key = &keys[1];
    let mut bytes = objects
        .get(key)
        .await
        .unwrap()
        .bytes()
        .await
        .unwrap()
        .to_vec();
    let e = idx.find(&hashes[3]).unwrap();
    bytes[(e.offset + e.stored_len - 2) as usize] ^= 0x40;
    objects.put(key, bytes.into()).await.unwrap();
    match fresh(&objects).get_many_passing(&hashes).await {
        Err(Error::Storage(msg)) => assert!(msg.contains("corrupt"), "{msg}"),
        other => panic!("expected a storage error, got {other:?}"),
    }
}

/// A pack this view loaded whose `.pack` is then deleted with nothing in
/// its place stays listed, and answers 404 on every view: past
/// [`PASS_REPLANS`](crate::objpacks::PASS_REPLANS) the passing read reads
/// its objects alone, which report it as `get` does, and stops listing.
#[tokio::test]
async fn passing_reads_stop_planning_again_for_a_pack_that_stays_gone() {
    let (counting, objects) = counting();
    let (_, hashes) = packed_chain(&objects, 6).await;
    let (id, _) = index_of(&*objects).await;
    let s = handle(&objects);
    s.warm().await.unwrap();
    objects
        .delete(&crate::objpacks::pack_key(&id))
        .await
        .unwrap();
    counting.take();
    let own = crate::packset::PassCache::new(1 << 20);
    let read = s
        .packs
        .get_many_passing_within(&hashes, &own, 1, crate::objpacks::PASS_GAP)
        .await;
    let lists = counting.take().get("LIST").copied().unwrap_or(0);
    let missing = |r: leep_core::Result<()>| match r {
        Err(Error::Storage(msg)) => assert!(msg.contains("is missing"), "{msg}"),
        Ok(_) => panic!("expected a storage error"),
        Err(e) => panic!("expected a storage error, got {e:?}"),
    };
    missing(read.map(|_| ()));
    missing(s.get(&hashes[0]).await.map(|_| ()));
    // A listing of `packs/` is a few LISTs (tombstones, packs); each lone
    // read lists up to three times more.
    let most = (crate::objpacks::PASS_REPLANS + 3 * hashes.len()) as u64 * 4;
    assert!(lists <= most, "{lists} LISTs");
}

/// A chain planned down to an object the shared cache held, which it no
/// longer holds when the round decodes, needs frames the round did not
/// fetch: they are fetched, never reported as damage.
#[tokio::test]
async fn a_frame_the_plan_needs_later_is_fetched() {
    let (counting, objects) = counting();
    let (vs, hashes) = packed_chain(&objects, 16).await;
    let s = handle(&objects);
    assert_eq!(s.get(&hashes[9]).await.unwrap(), Some(vs[9].clone()));
    counting.take();
    crate::objpacks::AFTER_FETCH.with(|h| *h.borrow_mut() = Some(Box::new(|d| d.clear())));
    let asked = [hashes[12], hashes[11]];
    let got = s.get_many_passing(&asked).await.unwrap();
    crate::objpacks::AFTER_FETCH.with(|h| *h.borrow_mut() = None);
    assert_eq!(got, vec![Some(vs[12].clone()), Some(vs[11].clone())]);
    let counts = counting.take();
    assert!(
        counts.get("GET range").copied().unwrap_or(0) >= 2,
        "{counts:?}"
    );
}
