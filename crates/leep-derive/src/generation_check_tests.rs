//! A generation row that decodes but breaks its rule is refused where a
//! child would be derived from it, at create and in a derived range,
//! instead of going into every generation after it.

use std::sync::Arc;

use bytes::Bytes;
use leep_core::memory::{MemoryBlobStore, MemoryMetaStore};
use leep_core::{ChangesetId, MetaStore};

use crate::derived::{DerivedKind, Generation};
use crate::tests::commit;
use crate::Repo;

fn stores() -> (Arc<MemoryBlobStore>, Arc<MemoryMetaStore>) {
    (
        Arc::new(MemoryBlobStore::new()),
        Arc::new(MemoryMetaStore::new()),
    )
}

async fn set_generation(meta: &MemoryMetaStore, id: ChangesetId, g: u64) {
    meta.put_derived(
        Generation::NAME,
        &id.0,
        Bytes::copy_from_slice(&g.to_be_bytes()),
    )
    .await
    .unwrap();
}

#[tokio::test]
async fn a_create_on_a_parent_with_a_wrong_generation_is_refused() {
    let (blobs, meta) = stores();
    let r = Repo::new(blobs.clone(), meta.clone());
    let c1 = commit(&r, &[], &[("a", Some("1"))], "c1").await;
    let c2 = commit(&r, &[c1], &[("a", Some("2"))], "c2").await;
    set_generation(&meta, c2, 7).await;
    // A fresh handle: nothing cached, so c2's row is read.
    let r = Repo::new(blobs.clone(), meta.clone());
    let e = crate::tests::try_commit(&r, &[c2], &[("a", Some("3"))], "c3")
        .await
        .unwrap_err()
        .to_string();
    assert!(
        e.contains(&c2.to_string()) && e.contains("repair rederive --kind generation"),
        "{e}"
    );
    // Put right, the same create goes through, at generation 3.
    set_generation(&meta, c2, 2).await;
    let r = Repo::new(blobs, meta);
    let c3 = commit(&r, &[c2], &[("a", Some("3"))], "c3").await;
    assert_eq!(r.generation(c3).await.unwrap(), 3);
}

#[tokio::test]
async fn a_merge_checks_each_parent_it_reads() {
    let (blobs, meta) = stores();
    let r = Repo::new(blobs.clone(), meta.clone());
    let base = commit(&r, &[], &[("a", Some("1"))], "base").await;
    let left = commit(&r, &[base], &[("l", Some("l"))], "left").await;
    let right = commit(&r, &[base], &[("r", Some("r"))], "right").await;
    set_generation(&meta, right, 1).await;
    let r = Repo::new(blobs, meta);
    let e = crate::tests::try_commit(&r, &[left, right], &[], "merge")
        .await
        .unwrap_err()
        .to_string();
    assert!(
        e.contains(&right.to_string()) && e.contains("repair rederive --kind generation"),
        "{e}"
    );
}

#[tokio::test]
async fn a_derived_range_checks_the_row_below_it() {
    let (blobs, meta) = stores();
    let r = Repo::new(blobs.clone(), meta.clone());
    let c1 = commit(&r, &[], &[("a", Some("1"))], "c1").await;
    let c2 = commit(&r, &[c1], &[("a", Some("2"))], "c2").await;
    let c3 = commit(&r, &[c2], &[("a", Some("3"))], "c3").await;
    let c4 = commit(&r, &[c3], &[("a", Some("4"))], "c4").await;
    meta.delete_derived_keys(&[Generation::NAME], &[c3.0, c4.0])
        .await
        .unwrap();
    set_generation(&meta, c2, 9).await;
    let r = Repo::new(blobs.clone(), meta.clone());
    let e = r.generation(c4).await.unwrap_err().to_string();
    assert!(e.contains(&c2.to_string()), "{e}");
    let rows = meta
        .get_derived_many(Generation::NAME, &[c3.0, c4.0])
        .await
        .unwrap();
    assert!(rows.iter().all(Option::is_none), "nothing derived from it");

    set_generation(&meta, c2, 2).await;
    let r = Repo::new(blobs, meta);
    assert_eq!(r.generation(c4).await.unwrap(), 4);
}

/// A right parent row whose own parent's row is gone is not checked, and
/// the create goes through.
#[tokio::test]
async fn a_missing_grandparent_row_leaves_the_check_out() {
    let (blobs, meta) = stores();
    let r = Repo::new(blobs.clone(), meta.clone());
    let c1 = commit(&r, &[], &[("a", Some("1"))], "c1").await;
    let c2 = commit(&r, &[c1], &[("a", Some("2"))], "c2").await;
    meta.delete_derived_keys(&[Generation::NAME], &[c1.0])
        .await
        .unwrap();
    let r = Repo::new(blobs, meta);
    let c3 = commit(&r, &[c2], &[("a", Some("3"))], "c3").await;
    assert_eq!(r.generation(c3).await.unwrap(), 3);
}

/// A grandparent this process holds in its cache checks an uncached
/// parent's row as a stored one would.
#[tokio::test]
async fn a_cached_grandparent_checks_an_uncached_parent() {
    let (blobs, meta) = stores();
    let r = Repo::new(blobs.clone(), meta.clone());
    let c1 = commit(&r, &[], &[("a", Some("1"))], "c1").await;
    let c2 = commit(&r, &[c1], &[("a", Some("2"))], "c2").await;
    let r = Repo::new(blobs.clone(), meta.clone());
    // c1's generation cached; c2's not.
    assert_eq!(r.generation(c1).await.unwrap(), 1);
    assert!(r.cached_generation(c2).is_none());
    let c3 = commit(&r, &[c2], &[("a", Some("3"))], "c3").await;
    assert_eq!(r.generation(c3).await.unwrap(), 3);
    // And refuses a wrong one the same way.
    set_generation(&meta, c2, 5).await;
    let r = Repo::new(blobs, meta);
    assert_eq!(r.generation(c1).await.unwrap(), 1);
    let e = crate::tests::try_commit(&r, &[c2], &[("a", Some("4"))], "c4")
        .await
        .unwrap_err()
        .to_string();
    assert!(e.contains(&c2.to_string()), "{e}");
}
