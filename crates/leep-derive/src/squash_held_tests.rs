//! The reverse row (ADR 0129): `squash-held-v1` names, for each changeset a
//! squash holds, the squashes that hold it. Written before the squash is
//! stored, for a claim and for a land's copy; built for older squashes by
//! the backfill; stale entries are skipped, never damage.

use std::collections::BTreeMap;
use std::sync::Arc;

use bytes::Bytes;
use leep_core::api::LandResponse;
use leep_core::memory::{MemoryBlobStore, MemoryMetaStore};
use leep_core::squash_of::{SquashHeld, SquashOf, SQUASH_HELD_KIND, SQUASH_OF_KIND};
use leep_core::{Changeset, ChangesetId, FileChange, FileKind, RepoPath};

use crate::integrity::{verify, Quiet, VerifyOptions, VerifyReport};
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

async fn commit(r: &Repo, parents: &[ChangesetId], files: &[(&str, &str)]) -> ChangesetId {
    let cs = changeset(r, parents, files, "agent").await;
    r.create_changeset(cs).await.unwrap()
}

/// `base`, `main` one ahead, and `t1` -> `t2` on `base`.
struct World {
    r: Repo,
    base: ChangesetId,
    main: ChangesetId,
    t1: ChangesetId,
    t2: ChangesetId,
}

async fn world() -> World {
    let r = repo();
    let base = commit(&r, &[], &[("a", "a\n")]).await;
    let main = commit(&r, &[base], &[("m", "m\n")]).await;
    r.meta().cas_ref("main", None, Some(main)).await.unwrap();
    let t1 = commit(&r, &[base], &[("b", "b\n")]).await;
    let t2 = commit(&r, &[t1], &[("c", "c\n")]).await;
    World {
        r,
        base,
        main,
        t1,
        t2,
    }
}

/// A squash of `t1`..`t2` on `parent`, told apart by `who`.
async fn squash(w: &World, parent: ChangesetId, who: &str) -> ChangesetId {
    let cs = changeset(&w.r, &[parent], &[("b", "b\n"), ("c", "c\n")], who).await;
    w.r.create_squash(cs, w.t2, None).await.unwrap().0
}

async fn held(r: &Repo, id: ChangesetId) -> Vec<ChangesetId> {
    r.meta()
        .get_derived(SQUASH_HELD_KIND, &id.0)
        .await
        .unwrap()
        .map(|b| SquashHeld::decode(&b).unwrap().squashes)
        .unwrap_or_default()
}

fn sorted(mut v: Vec<ChangesetId>) -> Vec<ChangesetId> {
    v.sort();
    v
}

async fn full_verify(r: &Repo) -> VerifyReport {
    let opts = VerifyOptions {
        full: true,
        ..VerifyOptions::default()
    };
    verify(r, &opts, &Quiet).await.unwrap()
}

#[tokio::test]
async fn a_squash_is_named_by_every_changeset_it_holds() {
    let w = world().await;
    let s = squash(&w, w.base, "one").await;
    assert_eq!(held(&w.r, w.t2).await, vec![s]);
    assert_eq!(held(&w.r, w.t1).await, vec![s]);
    assert!(held(&w.r, w.base).await.is_empty());
    // A second squash of the same tip, onto another ref's head, is added
    // beside it, in order.
    let s2 = squash(&w, w.base, "two").await;
    assert_eq!(held(&w.r, w.t2).await, sorted(vec![s, s2]));
    // Asking again for a stored squash adds nothing.
    let again = changeset(&w.r, &[w.base], &[("b", "b\n"), ("c", "c\n")], "one").await;
    w.r.create_squash(again, w.t2, None).await.unwrap();
    assert_eq!(held(&w.r, w.t2).await, sorted(vec![s, s2]));
}

#[tokio::test]
async fn concurrent_squashes_of_one_tip_both_stay_named() {
    let w = world().await;
    let mk = |who: &'static str| {
        let w = &w;
        async move { squash(w, w.base, who).await }
    };
    let (a, b) = tokio::join!(mk("left"), mk("right"));
    assert_eq!(held(&w.r, w.t1).await, sorted(vec![a, b]));
}

#[tokio::test]
async fn a_landed_copy_of_a_squash_is_named_too() {
    for staged in [true, false] {
        let w = world().await;
        let s = squash(&w, w.base, "one").await;
        let landed = if staged {
            w.r.land(s, "main").await.unwrap()
        } else {
            w.r.land_unstaged(s, "main", None).await.unwrap()
        };
        let LandResponse::Landed { landed: copy, .. } = landed else {
            panic!("{landed:?}")
        };
        assert_ne!(copy, s);
        assert_eq!(
            held(&w.r, w.t2).await,
            sorted(vec![s, copy]),
            "staged {staged}"
        );
        let _ = w.main;
    }
}

#[tokio::test]
async fn the_backfill_names_older_squashes_and_sets_the_marker() {
    let w = world().await;
    // A squash stored before the kind existed: its row, no entries.
    let cs = changeset(&w.r, &[w.base], &[("b", "b\n"), ("c", "c\n")], "old").await;
    let s = w.r.create_changeset(cs).await.unwrap();
    let row = SquashOf {
        tip: w.t2,
        holds: vec![w.t2, w.t1],
    };
    w.r.meta()
        .put_derived(SQUASH_OF_KIND, &s.0, Bytes::from(row.encode()))
        .await
        .unwrap();
    assert!(held(&w.r, w.t1).await.is_empty());
    assert!(!w.r.squash_held_complete().await.unwrap());
    // Before the marker a missing entry is counted, not reported.
    let before = full_verify(&w.r).await;
    assert!(before.ok(), "{:#?}", before.problems);
    assert_eq!(before.derived[SQUASH_HELD_KIND].missing, 2);

    assert_eq!(w.r.index_squash_holds().await.unwrap(), (1, 2));
    assert_eq!(held(&w.r, w.t1).await, vec![s]);
    assert!(w.r.squash_held_complete().await.unwrap());
    // Again: nothing changes.
    w.r.index_squash_holds().await.unwrap();
    assert_eq!(held(&w.r, w.t2).await, vec![s]);
    let after = full_verify(&w.r).await;
    assert!(after.ok(), "{:#?}", after.problems);
    assert_eq!(after.derived[SQUASH_HELD_KIND].missing, 0);

    // With the marker, an entry that went missing is reported.
    w.r.meta()
        .delete_derived_keys(&[SQUASH_HELD_KIND], &[w.t1.0])
        .await
        .unwrap();
    let gone = full_verify(&w.r).await;
    let codes: Vec<_> = gone.problems.iter().map(|p| p.code).collect();
    assert_eq!(codes, vec!["missing_squash_held"]);
    w.r.unmark_squash_held().await.unwrap();
    assert!(full_verify(&w.r).await.ok());
}

#[tokio::test]
async fn entries_of_a_deleted_squash_are_stale_not_damage() {
    let w = world().await;
    let s = squash(&w, w.base, "one").await;
    w.r.index_squash_holds().await.unwrap();
    // The sweep deletes S with its own rows; the entries keyed by what it
    // held stay, naming a squash that is gone.
    w.r.meta()
        .delete_changesets(&[s], crate::gc_unreachable::PER_CHANGESET_KINDS)
        .await
        .unwrap();
    assert!(w.r.squash_of(s).await.unwrap().is_none());
    assert_eq!(held(&w.r, w.t1).await, vec![s]);
    // An entry left by a write that failed after its appends: a squash
    // never stored.
    let never = ChangesetId(leep_core::Hash([9; 32]));
    let row = SquashHeld::default().with(never).unwrap().with(s).unwrap();
    w.r.meta()
        .put_derived(SQUASH_HELD_KIND, &w.t2.0, Bytes::from(row.encode()))
        .await
        .unwrap();
    // A held changeset deleted: its row stays, and is still true.
    w.r.meta()
        .delete_changesets(&[w.t2], crate::gc_unreachable::PER_CHANGESET_KINDS)
        .await
        .unwrap();
    let r = full_verify(&w.r).await;
    assert!(r.ok(), "{:#?}", r.problems);
    assert_eq!(r.derived[SQUASH_HELD_KIND].skipped, 3);
    assert_eq!(r.derived[SQUASH_HELD_KIND].mismatched, 0);
}

#[tokio::test]
async fn a_row_that_does_not_decode_or_is_out_of_order_is_reported() {
    let w = world().await;
    let s = squash(&w, w.base, "one").await;
    let s2 = squash(&w, w.base, "two").await;
    let (lo, hi) = if s < s2 { (s, s2) } else { (s2, s) };
    let backwards = SquashHeld {
        squashes: vec![hi, lo],
    };
    w.r.meta()
        .put_derived(SQUASH_HELD_KIND, &w.t1.0, Bytes::from(backwards.encode()))
        .await
        .unwrap();
    w.r.meta()
        .put_derived(SQUASH_HELD_KIND, &w.t2.0, Bytes::from_static(b"\xff"))
        .await
        .unwrap();
    let r = full_verify(&w.r).await;
    let codes: Vec<_> = r.problems.iter().map(|p| p.code).collect();
    assert_eq!(codes, vec!["bad_attestation", "bad_attestation"]);
    // The backfill rewrites both: the damaged row loses nothing it can
    // rebuild, since every entry comes from a forward row.
    w.r.index_squash_holds().await.unwrap();
    assert_eq!(held(&w.r, w.t1).await, vec![lo, hi]);
    assert_eq!(held(&w.r, w.t2).await, vec![lo, hi]);
    assert!(full_verify(&w.r).await.ok());
}

/// An append that read the row before another squash's append landed
/// loses its swap, reads again and keeps both.
#[tokio::test]
async fn an_append_that_loses_its_swap_reads_again_and_keeps_both() {
    let w = world().await;
    let s1 = squash(&w, w.base, "one").await;
    // Read before `s1` was appended: the row was empty then.
    let s2 = ChangesetId(leep_core::Hash([5; 32]));
    let tries = w.r.append_one(s2, w.t1, None).await.unwrap();
    assert_eq!(tries, 2, "one swap lost, the second taken");
    assert_eq!(held(&w.r, w.t1).await, sorted(vec![s1, s2]));
    // Read fresh, an append that is there already swaps nothing.
    let now =
        w.r.meta()
            .get_derived(SQUASH_HELD_KIND, &w.t1.0)
            .await
            .unwrap();
    assert_eq!(w.r.append_one(s1, w.t1, now).await.unwrap(), 0);
}

/// A batch of appends where one row changed after it was read: the batch
/// is one swap call, and only the row that lost is read and swapped again;
/// the others are not touched twice.
#[tokio::test]
async fn a_batch_retries_only_the_rows_that_lost() {
    let w = world().await;
    let s = ChangesetId(leep_core::Hash([6; 32]));
    let other = ChangesetId(leep_core::Hash([1; 32]));
    let ids: Vec<ChangesetId> = (0..5u8)
        .map(|i| ChangesetId(leep_core::Hash([0x40 + i; 32])))
        .collect();
    // Row 2 gained another squash after the batch read it as empty.
    let row = SquashHeld {
        squashes: vec![other],
    };
    w.r.meta()
        .put_derived(SQUASH_HELD_KIND, &ids[2].0, Bytes::from(row.encode()))
        .await
        .unwrap();
    let todo = ids.iter().map(|id| (*id, None)).collect();
    let tried = w.r.append_rows(s, todo).await.unwrap();
    assert_eq!(tried, 6, "five swaps in one batch, then the one that lost");
    for (i, id) in ids.iter().enumerate() {
        let want = if i == 2 {
            sorted(vec![other, s])
        } else {
            vec![s]
        };
        assert_eq!(held(&w.r, *id).await, want, "row {i}");
    }
}

/// Past one batch: of 300 rows, swapped in two calls of 256 and 44, one in
/// the second call lost; only it is swapped again, and every row ends with
/// the squash.
#[tokio::test]
async fn a_row_that_lost_in_a_later_batch_is_retried_alone() {
    let w = world().await;
    let s = ChangesetId(leep_core::Hash([6; 32]));
    let other = ChangesetId(leep_core::Hash([1; 32]));
    let ids: Vec<ChangesetId> = (0..300u32)
        .map(|i| ChangesetId(leep_core::Hash::of_blob(&i.to_be_bytes())))
        .collect();
    let late = ids[280];
    let row = SquashHeld {
        squashes: vec![other],
    };
    w.r.meta()
        .put_derived(SQUASH_HELD_KIND, &late.0, Bytes::from(row.encode()))
        .await
        .unwrap();
    let todo = ids.iter().map(|id| (*id, None)).collect();
    assert_eq!(w.r.append_rows(s, todo).await.unwrap(), 301);
    for id in &ids {
        let want = if *id == late {
            sorted(vec![other, s])
        } else {
            vec![s]
        };
        assert_eq!(held(&w.r, *id).await, want);
    }
}

/// Squashes stored before the kind existed: `n` changesets on `base`, each
/// with a row naming it and no entry.
async fn old_squashes(w: &World, n: usize) -> Vec<(ChangesetId, ChangesetId)> {
    let mut out = Vec::new();
    for i in 0..n {
        let held = commit(&w.r, &[w.base], &[("o", &format!("{i}\n"))]).await;
        let cs = changeset(&w.r, &[w.base], &[("o", &format!("{i}\n"))], "old").await;
        let s = w.r.create_changeset(cs).await.unwrap();
        let row = SquashOf {
            tip: held,
            holds: vec![held],
        };
        w.r.meta()
            .put_derived(SQUASH_OF_KIND, &s.0, Bytes::from(row.encode()))
            .await
            .unwrap();
        out.push((s, held));
    }
    out
}

/// A backfill that stopped partway (here, through more than one page,
/// half the rows done) sets no marker; run again, it finishes and sets it.
#[tokio::test]
async fn a_backfill_stopped_partway_finishes_when_run_again() {
    let w = world().await;
    let old = old_squashes(&w, 300).await;
    for &(s, h) in &old[..150] {
        w.r.append_one(s, h, None).await.unwrap();
    }
    assert!(!w.r.squash_held_complete().await.unwrap());
    let before = full_verify(&w.r).await;
    assert!(before.ok(), "{:#?}", before.problems);
    assert_eq!(before.derived[SQUASH_HELD_KIND].missing, 150);
    assert_eq!(w.r.index_squash_holds().await.unwrap(), (300, 300));
    for &(s, h) in &old {
        assert_eq!(held(&w.r, h).await, vec![s]);
    }
    let after = full_verify(&w.r).await;
    assert!(after.ok(), "{:#?}", after.problems);
    assert_eq!(after.derived[SQUASH_HELD_KIND].missing, 0);
}

/// Squashes made while the backfill pages are named, whether its pages
/// reach their rows or not: each squash appends its own entries before it
/// is stored.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn squashes_made_while_the_backfill_pages_are_named() {
    let w = world().await;
    old_squashes(&w, 600).await;
    let backfill = {
        let r = w.r.clone();
        tokio::spawn(async move { r.index_squash_holds().await.unwrap() })
    };
    let mut made = Vec::new();
    for i in 0..20 {
        made.push(squash(&w, w.base, &format!("during {i}")).await);
        tokio::task::yield_now().await;
    }
    backfill.await.unwrap();
    assert!(w.r.squash_held_complete().await.unwrap());
    for s in made {
        assert!(held(&w.r, w.t1).await.contains(&s));
        assert!(held(&w.r, w.t2).await.contains(&s));
    }
    let r = full_verify(&w.r).await;
    assert!(r.ok(), "{:#?}", r.problems);
    assert_eq!(r.derived[SQUASH_HELD_KIND].missing, 0);
}
