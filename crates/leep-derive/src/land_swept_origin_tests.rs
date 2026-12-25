//! Landing a server copy whose original the changeset sweep deleted
//! (ADR 0059): the original is not in the head's history, so the copy
//! replays, and a copy that changes nothing is looked for by rows alone.

use std::time::Duration;

use leep_core::api::{LandResponse, RebaseResponse};
use leep_core::ChangesetId;

use crate::changeset_sweep::{self, SweepOptions};
use crate::gc::SystemClock;
use crate::tests::{commit, repo};
use crate::Repo;

fn landed(resp: LandResponse) -> ChangesetId {
    match resp {
        LandResponse::Landed { landed, .. } => landed,
        other => panic!("expected a land: {other:?}"),
    }
}

/// Condemn and collect at once, with no grace: every changeset no root
/// reaches is deleted.
async fn sweep(r: &Repo) -> changeset_sweep::SweepCollectReport {
    let opts = SweepOptions {
        grace: Duration::ZERO,
        fence: Duration::ZERO,
        unsafe_no_fence: true,
        index_fence: Duration::ZERO,
        ..SweepOptions::default()
    };
    changeset_sweep::condemn(r, &opts, &SystemClock)
        .await
        .unwrap();
    changeset_sweep::collect(r, &opts, &SystemClock)
        .await
        .unwrap()
}

async fn stored(r: &Repo, id: ChangesetId) -> bool {
    r.meta().get_changeset(&id).await.unwrap().is_some()
}

async fn head(r: &Repo) -> ChangesetId {
    r.meta().get_ref("main").await.unwrap().unwrap()
}

/// `o` (writing `files`), `m` its copy from `/v1/rebase`, and `x` the copy
/// of `m` a land made on `review/r`, which then moved on: after a sweep
/// only the ref log keeps `x`, and `m` and `o` are gone.
struct Swept {
    base: ChangesetId,
    x: ChangesetId,
}

async fn swept(r: &Repo, files: &[(&str, Option<&str>)]) -> Swept {
    let base = commit(r, &[], &[("base", Some("0\n"))], "base").await;
    r.land(base, "main").await.unwrap();
    r.land(base, "review/r").await.unwrap();
    let r1 = commit(r, &[base], &[("r1", Some("r1\n"))], "r1").await;
    r.land(r1, "review/r").await.unwrap();
    let o = commit(r, &[base], files, "o").await;
    let RebaseResponse::Rebased { id: m } = r.rebase(o, r1).await.unwrap() else {
        panic!("rebase");
    };
    let r2 = commit(r, &[r1], &[("r2", Some("r2\n"))], "r2").await;
    r.land(r2, "review/r").await.unwrap();
    let x = landed(r.land(m, "review/r").await.unwrap());
    assert_eq!(r.rebased_origin(x).await.unwrap(), Some(m));
    assert!(r
        .meta()
        .cas_ref("review/r", Some(x), Some(r2))
        .await
        .unwrap());
    let m1 = commit(r, &[base], &[("m1", Some("m1\n"))], "m1").await;
    r.land(m1, "main").await.unwrap();
    sweep(r).await;
    assert!(
        !stored(r, m).await && !stored(r, o).await,
        "the originals are swept"
    );
    assert!(stored(r, x).await, "the ref log keeps x");
    Swept { base, x }
}

/// A copy that changes files lands, replayed, once: the same land again is
/// answered with that copy.
#[tokio::test]
async fn a_copy_whose_original_was_swept_lands_once() {
    let r = repo();
    let s = swept(&r, &[("o", Some("o\n"))]).await;
    let r = Repo::new(r.blobs().clone(), r.meta().clone());
    let first = landed(r.land(s.x, "main").await.unwrap());
    assert_ne!(first, s.x, "replayed onto main");
    assert_eq!(head(&r).await, first);
    let again = landed(r.land(s.x, "main").await.unwrap());
    assert_eq!(again, first, "landed once");
    assert_eq!(head(&r).await, first);
}

/// A copy that changes nothing, whose original was swept, and no copy of
/// that original on the ref: it replays.
#[tokio::test]
async fn an_empty_copy_whose_original_was_swept_replays() {
    let r = repo();
    let s = swept(&r, &[]).await;
    let r = Repo::new(r.blobs().clone(), r.meta().clone());
    let got = landed(r.land(s.x, "main").await.unwrap());
    assert_eq!(head(&r).await, got);
    assert!(r.get_changeset(got).await.unwrap().changes.is_empty());
}

/// A stack whose lower member is such a copy lands whole.
#[tokio::test]
async fn a_stack_on_a_copy_whose_original_was_swept_lands() {
    let r = repo();
    let s = swept(&r, &[("o", Some("o\n"))]).await;
    let r = Repo::new(r.blobs().clone(), r.meta().clone());
    let y = commit(&r, &[s.x], &[("y", Some("y\n"))], "y").await;
    let got = landed(r.land(y, "main").await.unwrap());
    assert_eq!(head(&r).await, got);
    let top = r.get_changeset(got).await.unwrap();
    assert_eq!(top.message, "y");
    let below = r.get_changeset(top.parents[0]).await.unwrap();
    assert_eq!(below.message, "o", "x replayed under y");
    assert_ne!(top.parents[0], s.base);
}

/// A copy that changes nothing whose original is gone, while the ref holds
/// another copy (`c`) whose row names that original: found by rows alone,
/// with no generation of the original to stop the scan, and left out.
#[tokio::test]
async fn an_empty_copy_of_a_gone_original_is_found_by_rows() {
    let r = repo();
    let base = commit(&r, &[], &[("base", Some("0\n"))], "base").await;
    r.land(base, "main").await.unwrap();
    let o = commit(&r, &[base], &[], "o").await;
    let y = commit(&r, &[base], &[("y", Some("y\n"))], "y").await;
    r.land(y, "main").await.unwrap();
    let c = landed(r.land(o, "main").await.unwrap());
    let z = commit(&r, &[c], &[("z", Some("z\n"))], "z").await;
    r.land(z, "main").await.unwrap();
    // A second copy, below `head` and not in its history: no fast-forward.
    let w = commit(&r, &[base], &[("w", Some("w\n"))], "w").await;
    let RebaseResponse::Rebased { id: e } = r.rebase(o, w).await.unwrap() else {
        panic!("rebase");
    };
    assert_eq!(r.rebased_origin(e).await.unwrap(), Some(o));
    // Deleted as the sweep deletes, with its own rows (its generation).
    let n = r
        .meta()
        .delete_changesets(&[o], crate::gc_unreachable::PER_CHANGESET_KINDS)
        .await
        .unwrap();
    assert_eq!(n, 1);
    let r = Repo::new(r.blobs().clone(), r.meta().clone());
    let got = landed(r.land(e, "main").await.unwrap());
    // `w` replays onto `z`; `e` is left out as a copy of `c`.
    let top = r.get_changeset(got).await.unwrap();
    assert_eq!((top.message.as_str(), top.parents.clone()), ("w", vec![z]));
    assert_eq!(head(&r).await, got);
    assert_eq!(r.rebased_origin(c).await.unwrap(), Some(o));
}

/// An id that never existed is still a 404, landed alone and asked of
/// `/v1/landed-copies`, and so is a stack member no longer stored. Only an
/// original met through a copy's row counts as swept.
#[tokio::test]
async fn an_id_that_never_existed_is_not_found() {
    use leep_core::{Error, Hash};
    let meta = std::sync::Arc::new(leep_core::memory::MemoryMetaStore::new());
    let r = Repo::new(
        std::sync::Arc::new(leep_core::memory::MemoryBlobStore::new()),
        meta.clone(),
    );
    let base = commit(&r, &[], &[("base", Some("0\n"))], "base").await;
    r.land(base, "main").await.unwrap();
    let y = commit(&r, &[base], &[("y", Some("y\n"))], "y").await;
    r.land(y, "main").await.unwrap();
    let ghost = ChangesetId(Hash::of_blob(b"never stored"));
    let not_found = |what: &str, got: leep_core::Result<LandResponse>| match got {
        Err(Error::NotFound(m)) => assert!(m.contains(&ghost.to_string()), "{what}: {m}"),
        other => panic!("{what}: expected a 404: {other:?}"),
    };
    not_found("alone", r.land(ghost, "main").await);
    // A stack whose lower member is no longer stored, its rows kept.
    let gone = commit(&r, &[base], &[("g", Some("g\n"))], "gone").await;
    let top = commit(&r, &[gone], &[("t", Some("t\n"))], "top").await;
    assert!(meta.remove_changeset(&gone));
    match r.land(top, "main").await {
        Err(Error::NotFound(m)) => assert!(m.contains(&gone.to_string()), "stack member: {m}"),
        other => panic!("stack member: expected a 404: {other:?}"),
    }
    assert_eq!(head(&r).await, y);
    match r.landed_copies(y, &[ghost]).await {
        Err(Error::NotFound(_)) => {}
        other => panic!("landed-copies: expected a 404: {other:?}"),
    }
}
