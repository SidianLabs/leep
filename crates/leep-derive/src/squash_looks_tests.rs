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

use crate::integrity::{verify, Quiet, VerifyOptions};
use crate::Repo;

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
    let r = repo();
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

/// The backfill writes a missing or damaged row where every look can
/// still be had, and leaves a squash whose held changesets were swept.
#[tokio::test]
async fn the_backfill_writes_the_rows_it_can() {
    let w = world().await;
    let s = squash(&w, "one").await;
    let want = looks_row(&w.r, s).await.unwrap();
    drop_looks(&w.r, s).await;
    assert_eq!(w.r.index_squash_looks().await.unwrap(), (1, 0));
    assert_eq!(looks_row(&w.r, s).await, Some(want.clone()));
    w.r.meta()
        .put_derived(SQUASH_LOOKS_KIND, &s.0, Bytes::from_static(b"\x01"))
        .await
        .unwrap();
    assert_eq!(w.r.index_squash_looks().await.unwrap(), (1, 0));
    assert_eq!(looks_row(&w.r, s).await, Some(want));
    assert_eq!(w.r.index_squash_looks().await.unwrap(), (0, 0));
    drop_looks(&w.r, s).await;
    sweep(&w.r, &[w.t1]).await;
    assert_eq!(w.r.index_squash_looks().await.unwrap(), (0, 1));
    assert_eq!(looks_row(&w.r, s).await, None);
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

/// The sweep deletes the row with its squash.
#[test]
fn the_sweep_deletes_the_row() {
    assert!(crate::gc_unreachable::PER_CHANGESET_KINDS.contains(&SQUASH_LOOKS_KIND));
    assert!(crate::changeset_sweep::WRITTEN_WITH_CHANGESET.contains(&SQUASH_LOOKS_KIND));
}
