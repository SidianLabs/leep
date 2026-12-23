//! `squash-looks-v1` (ADR 0138): written with a squash and with a land's
//! copy of one, taken from an inner squash, written for older squashes by
//! the backfill, checked by `verify`, and deleted with its squash.

use std::collections::BTreeMap;
use std::sync::Arc;

use bytes::Bytes;
use leep_core::api::LandResponse;
use leep_core::memory::{MemoryBlobStore, MemoryMetaStore};
use leep_core::squash_of::{changeset_look, SquashLooks, SQUASH_LOOKS_KIND, SQUASH_OF_KIND};
use leep_core::{Changeset, ChangesetId, FileChange, FileKind, RepoPath};

use std::time::Duration;

use leep_testkit::{Fault, FaultPlan, FaultyMetaStore, Op};

use crate::integrity::{verify, Quiet, VerifyOptions};
use crate::{LooksBackfill, Repo};

fn repo() -> Repo {
    Repo::new(
        Arc::new(MemoryBlobStore::new()),
        Arc::new(MemoryMetaStore::new()),
    )
}

async fn changeset(
    r: &Repo,
    parents: &[ChangesetId],
    files: &[(&str, &str)],
    who: &str,
) -> Changeset {
    let mut changes = BTreeMap::new();
    for (path, body) in files {
        let content = r.put_blob(Bytes::from((*body).to_string())).await.unwrap();
        changes.insert(
            RepoPath::new(*path).unwrap(),
            FileChange::Modify {
                content,
                kind: FileKind::Regular,
                size: body.len() as u64,
            },
        );
    }
    Changeset {
        parents: parents.to_vec(),
        author: who.into(),
        timestamp: 1,
        message: format!("{who} {files:?}"),
        changes,
        extra: BTreeMap::new(),
    }
}

async fn commit(
    r: &Repo,
    parents: &[ChangesetId],
    files: &[(&str, &str)],
    who: &str,
) -> ChangesetId {
    let cs = changeset(r, parents, files, who).await;
    r.create_changeset(cs).await.unwrap()
}

/// `base`, `main` one ahead, and `t1` -> `t2` on `base`.
struct World {
    r: Repo,
    base: ChangesetId,
    t1: ChangesetId,
    t2: ChangesetId,
}

async fn world() -> World {
    world_on(repo()).await
}

async fn world_on(r: Repo) -> World {
    let base = commit(&r, &[], &[("a", "a\n")], "base").await;
    let main = commit(&r, &[base], &[("m", "m\n")], "main").await;
    r.meta().cas_ref("main", None, Some(main)).await.unwrap();
    let t1 = commit(&r, &[base], &[("b", "b\n")], "t1").await;
    let t2 = commit(&r, &[t1], &[("c", "c\n")], "t2").await;
    World { r, base, t1, t2 }
}

/// A squash of `t1`..`t2` on `base`, told apart by `who`.
async fn squash(w: &World, who: &str) -> ChangesetId {
    let cs = changeset(&w.r, &[w.base], &[("b", "b\n"), ("c", "c\n")], who).await;
    w.r.create_squash(cs, w.t2, None).await.unwrap().0
}

async fn looks_row(r: &Repo, id: ChangesetId) -> Option<Vec<u64>> {
    let b = r
        .meta()
        .get_derived(SQUASH_LOOKS_KIND, &id.0)
        .await
        .unwrap()?;
    let l = SquashLooks::decode(&b).unwrap();
    Some(l.looks.iter().map(|l| u64::from_le_bytes(*l)).collect())
}

async fn look_of(r: &Repo, id: ChangesetId) -> u64 {
    let c = r.get_changeset(id).await.unwrap();
    changeset_look(&c.author, c.timestamp, &c.message)
}

async fn sweep(r: &Repo, ids: &[ChangesetId]) {
    r.meta()
        .delete_changesets(ids, crate::gc_unreachable::PER_CHANGESET_KINDS)
        .await
        .unwrap();
}

async fn drop_looks(r: &Repo, id: ChangesetId) {
    r.meta()
        .delete_derived_keys(&[SQUASH_LOOKS_KIND], &[id.0])
        .await
        .unwrap();
}

async fn problems(r: &Repo) -> Vec<&'static str> {
    let opts = VerifyOptions {
        full: true,
        ..VerifyOptions::default()
    };
    let rep = verify(r, &opts, &Quiet).await.unwrap();
    rep.problems.iter().map(|p| p.code).collect()
}

#[tokio::test]
async fn a_squash_and_its_landed_copy_store_the_looks_of_what_it_holds() {
    for staged in [true, false] {
        let w = world().await;
        let s = squash(&w, "one").await;
        let want = vec![look_of(&w.r, w.t2).await, look_of(&w.r, w.t1).await];
        assert_eq!(looks_row(&w.r, s).await, Some(want.clone()));
        let landed = if staged {
            w.r.land(s, "main").await.unwrap()
        } else {
            w.r.land_unstaged(s, "main", None).await.unwrap()
        };
        let LandResponse::Landed { landed: copy, .. } = landed else {
            panic!("{landed:?}")
        };
        assert_ne!(copy, s);
        assert_eq!(looks_row(&w.r, copy).await, Some(want), "staged {staged}");
    }
}

/// What an inner squash holds may be swept before the outer squash is
/// made: its looks come from the inner squash's row. Without that row
/// the outer squash gets none.
#[tokio::test]
async fn a_squash_of_a_squash_takes_the_inner_looks() {
    for inner_looks in [true, false] {
        let w = world().await;
        let want_t = vec![look_of(&w.r, w.t2).await, look_of(&w.r, w.t1).await];
        let s1 = squash(&w, "inner").await;
        if !inner_looks {
            drop_looks(&w.r, s1).await;
        }
        sweep(&w.r, &[w.t2, w.t1]).await;
        let u = commit(&w.r, &[s1], &[("d", "d\n")], "u").await;
        let cs = changeset(
            &w.r,
            &[w.base],
            &[("b", "b\n"), ("c", "c\n"), ("d", "d\n")],
            "outer",
        )
        .await;
        let (s2, row) = w.r.create_squash(cs, u, None).await.unwrap();
        assert_eq!(row.unwrap().holds, vec![u, s1, w.t2, w.t1]);
        let got = looks_row(&w.r, s2).await;
        if inner_looks {
            let mut want = vec![look_of(&w.r, u).await, look_of(&w.r, s1).await];
            want.extend(want_t);
            assert_eq!(got, Some(want));
        } else {
            assert_eq!(got, None);
        }
    }
}

fn backfill(written: u64, held_swept: u64, undecodable: u64, removed: u64) -> LooksBackfill {
    LooksBackfill {
        written,
        held_swept,
        undecodable,
        removed,
    }
}

/// The backfill writes a missing or damaged row where every look can
/// still be had, and leaves a squash whose held changesets were swept.
#[tokio::test]
async fn the_backfill_writes_the_rows_it_can() {
    let w = world().await;
    let s = squash(&w, "one").await;
    let want = looks_row(&w.r, s).await.unwrap();
    drop_looks(&w.r, s).await;
    assert_eq!(
        w.r.index_squash_looks().await.unwrap(),
        backfill(1, 0, 0, 0)
    );
    assert_eq!(looks_row(&w.r, s).await, Some(want.clone()));
    w.r.meta()
        .put_derived(SQUASH_LOOKS_KIND, &s.0, Bytes::from_static(b"\x01"))
        .await
        .unwrap();
    assert_eq!(
        w.r.index_squash_looks().await.unwrap(),
        backfill(1, 0, 0, 0)
    );
    assert_eq!(looks_row(&w.r, s).await, Some(want));
    assert_eq!(
        w.r.index_squash_looks().await.unwrap(),
        backfill(0, 0, 0, 0)
    );
    drop_looks(&w.r, s).await;
    sweep(&w.r, &[w.t1]).await;
    assert_eq!(
        w.r.index_squash_looks().await.unwrap(),
        backfill(0, 1, 0, 0)
    );
    assert_eq!(looks_row(&w.r, s).await, None);
    // A squash-of row that does not decode is counted on its own.
    w.r.meta()
        .put_derived(SQUASH_OF_KIND, &w.t2.0, Bytes::from_static(b"\x01"))
        .await
        .unwrap();
    assert_eq!(
        w.r.index_squash_looks().await.unwrap(),
        backfill(0, 1, 1, 0)
    );
}

/// Three squashes nested, the middle and outer ones without looks rows,
/// the innermost one's held changesets swept: one run writes both rows,
/// each from the innermost row, whatever order the keys come in.
#[tokio::test]
async fn the_backfill_writes_nested_rows_in_one_run() {
    let w = world().await;
    let s1 = squash(&w, "inner").await;
    sweep(&w.r, &[w.t2, w.t1]).await;
    let u = commit(&w.r, &[s1], &[("d", "d\n")], "u").await;
    let cs = changeset(
        &w.r,
        &[w.base],
        &[("b", "b\n"), ("c", "c\n"), ("d", "d\n")],
        "mid",
    )
    .await;
    let (s2, _) = w.r.create_squash(cs, u, None).await.unwrap();
    let v = commit(&w.r, &[s2], &[("e", "e\n")], "v").await;
    let files = [("b", "b\n"), ("c", "c\n"), ("d", "d\n"), ("e", "e\n")];
    let cs = changeset(&w.r, &[w.base], &files, "outer").await;
    let (s3, _) = w.r.create_squash(cs, v, None).await.unwrap();
    let want = (looks_row(&w.r, s2).await, looks_row(&w.r, s3).await);
    assert!(want.0.is_some() && want.1.is_some());
    drop_looks(&w.r, s2).await;
    drop_looks(&w.r, s3).await;
    assert_eq!(
        w.r.index_squash_looks().await.unwrap(),
        backfill(2, 0, 0, 0)
    );
    assert_eq!((looks_row(&w.r, s2).await, looks_row(&w.r, s3).await), want);
}

/// A looks row whose squash is gone: from a sweep by a server older than
/// ADR 0138 (its kind list lacks the kind), or from a sweep between the
/// backfill's listing and its write. `verify` counts it as stale, and the
/// backfill removes it, one it wrote itself included.
#[tokio::test(start_paused = true)]
async fn a_looks_row_that_outlives_its_squash_is_removed() {
    // The older server's sweep.
    let w = world().await;
    let s = squash(&w, "one").await;
    let old: Vec<&str> = crate::gc_unreachable::PER_CHANGESET_KINDS
        .iter()
        .copied()
        .filter(|k| *k != SQUASH_LOOKS_KIND)
        .collect();
    w.r.meta().delete_changesets(&[s], &old).await.unwrap();
    assert!(looks_row(&w.r, s).await.is_some());
    assert!(problems(&w.r).await.is_empty());
    assert_eq!(
        w.r.index_squash_looks().await.unwrap(),
        backfill(0, 0, 0, 1)
    );
    assert_eq!(looks_row(&w.r, s).await, None);
    assert!(problems(&w.r).await.is_empty());

    // The race: the squash is swept while the backfill's write waits.
    let mem: Arc<dyn leep_core::MetaStore> = Arc::new(MemoryMetaStore::new());
    let blobs: Arc<dyn leep_core::BlobStore> = Arc::new(MemoryBlobStore::new());
    let w = world_on(Repo::new(blobs.clone(), mem.clone())).await;
    let s = squash(&w, "one").await;
    drop_looks(&w.r, s).await;
    let plan = FaultPlan::new(7);
    plan.script(Op::PutDerived, 1, Fault::Delay(Duration::from_secs(10)));
    let faulty: Arc<dyn leep_core::MetaStore> = Arc::new(FaultyMetaStore::new(mem.clone(), plan));
    let r = Repo::new(blobs, faulty);
    let backfill_run = r.index_squash_looks();
    let sweep_run = async {
        tokio::time::sleep(Duration::from_secs(1)).await;
        mem.delete_changesets(&[s], crate::gc_unreachable::PER_CHANGESET_KINDS)
            .await
            .unwrap();
    };
    let (got, ()) = tokio::join!(backfill_run, sweep_run);
    assert_eq!(got.unwrap(), backfill(1, 0, 0, 1));
    assert_eq!(looks_row(&w.r, s).await, None);
    assert!(problems(&w.r).await.is_empty());
}

/// A copy of a squash whose original has no looks row (an older server
/// made it) reads the looks again.
#[tokio::test]
async fn a_copy_of_a_squash_without_looks_reads_them() {
    let w = world().await;
    let s = squash(&w, "one").await;
    let want = looks_row(&w.r, s).await;
    drop_looks(&w.r, s).await;
    let LandResponse::Landed { landed: copy, .. } = w.r.land(s, "main").await.unwrap() else {
        panic!()
    };
    assert_ne!(copy, s);
    assert_eq!(looks_row(&w.r, copy).await, want);
}

/// `verify --full` reports a looks row that does not decode, has another
/// count than the holds, or gives a stored changeset another look; a
/// squash without one is not a problem.
#[tokio::test]
async fn verify_reports_a_wrong_looks_row() {
    let w = world().await;
    let s = squash(&w, "one").await;
    assert!(problems(&w.r).await.is_empty());
    drop_looks(&w.r, s).await;
    assert!(problems(&w.r).await.is_empty());
    for bad in [
        Bytes::from_static(b"\x05"),
        Bytes::from(
            SquashLooks {
                looks: vec![[1; 8]],
            }
            .encode(),
        ),
        Bytes::from(
            SquashLooks {
                looks: vec![[1; 8], [2; 8]],
            }
            .encode(),
        ),
    ] {
        w.r.meta()
            .put_derived(SQUASH_LOOKS_KIND, &s.0, bad.clone())
            .await
            .unwrap();
        assert_eq!(problems(&w.r).await, vec!["bad_attestation"], "{bad:?}");
    }
    // A looks row left without its squash row.
    w.r.meta()
        .delete_derived_keys(&[SQUASH_OF_KIND], &[s.0])
        .await
        .unwrap();
    let ok = Bytes::from(SquashLooks { looks: vec![] }.encode());
    w.r.meta()
        .put_derived(SQUASH_LOOKS_KIND, &s.0, ok)
        .await
        .unwrap();
    assert_eq!(problems(&w.r).await, vec!["bad_attestation"]);
}

/// The changeset sweep deletes the row with its squash.
#[tokio::test]
async fn the_sweep_deletes_the_row() {
    use crate::changeset_sweep::{self, SweepOptions};
    use crate::fault_tests::TestClock;
    let w = world().await;
    let s = squash(&w, "one").await;
    assert!(looks_row(&w.r, s).await.is_some());
    // Nothing reaches `s` or what it holds.
    let sweep_opts = SweepOptions {
        grace: Duration::from_secs(86_400),
        fence: Duration::from_secs(900),
        index_fence: Duration::from_secs(60),
        tombstone_retention: Duration::from_secs(86_400),
        ..SweepOptions::default()
    };
    let later = leep_core::store::unix_now() + 10 * 86_400;
    changeset_sweep::condemn(&w.r, &sweep_opts, &TestClock::at(later))
        .await
        .unwrap();
    changeset_sweep::collect(&w.r, &sweep_opts, &TestClock::at(later + 901))
        .await
        .unwrap();
    assert!(w.r.meta().get_changeset(&s).await.unwrap().is_none());
    assert!(w
        .r
        .meta()
        .get_derived(SQUASH_OF_KIND, &s.0)
        .await
        .unwrap()
        .is_none());
    assert!(looks_row(&w.r, s).await.is_none());
}
