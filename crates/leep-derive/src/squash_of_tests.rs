//! Squash claims (ADR 0129, first part): the row is written only for a
//! claim that holds, only by the write that first stores the squash, and
//! for the copy a land rebases it into.

use std::collections::BTreeMap;
use std::sync::Arc;

use bytes::Bytes;
use leep_core::api::LandResponse;
use leep_core::memory::{MemoryBlobStore, MemoryMetaStore};
use leep_core::squash_of::{SquashOf, MAX_SQUASH_HOLDS, SQUASH_OF_KIND};
use leep_core::{Changeset, ChangesetId, Error, FileChange, FileKind, RepoPath};

use crate::Repo;

fn repo() -> Repo {
    Repo::new(
        Arc::new(MemoryBlobStore::new()),
        Arc::new(MemoryMetaStore::new()),
    )
}

/// A changeset on `parents` writing `files` (path, content), by `author`.
async fn changeset(
    r: &Repo,
    parents: &[ChangesetId],
    files: &[(&str, &str)],
    author: &str,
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
        author: author.into(),
        timestamp: 1,
        message: format!("{author} {files:?}"),
        changes,
        extra: BTreeMap::new(),
    }
}

async fn commit(r: &Repo, parents: &[ChangesetId], files: &[(&str, &str)]) -> ChangesetId {
    let cs = changeset(r, parents, files, "agent").await;
    r.create_changeset(cs).await.unwrap()
}

/// A trunk `base` with `a`, `main` one change ahead of it, and a review
/// ref `t1` -> `t2` made on `base`.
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

/// The squash of `t1`..`t2` on `base`.
async fn squash_cs(w: &World) -> Changeset {
    changeset(&w.r, &[w.base], &[("b", "b\n"), ("c", "c\n")], "squasher").await
}

async fn stored(r: &Repo, id: ChangesetId) -> bool {
    r.meta().get_changeset(&id).await.unwrap().is_some()
}

#[tokio::test]
async fn a_claim_that_holds_is_kept_with_the_squash() {
    let w = world().await;
    let (s, row) =
        w.r.create_squash(squash_cs(&w).await, w.t2, Some("ada"))
            .await
            .unwrap();
    let want = SquashOf {
        tip: w.t2,
        holds: vec![w.t2, w.t1],
    };
    assert_eq!(row, Some(want.clone()));
    assert_eq!(w.r.squash_of(s).await.unwrap(), Some(want));
    // As any authenticated create, the creator too.
    let by = w.r.created_by(s).await.unwrap().map(|c| c.principal);
    assert_eq!(by.as_deref(), Some("ada"));
}

#[tokio::test]
async fn a_false_claim_is_refused_and_stores_nothing() {
    let w = world().await;
    let r = &w.r;
    let refused = |cs: Changeset, tip: ChangesetId, says: &'static str| async move {
        let id = cs.id();
        match r.create_squash(cs, tip, Some("ada")).await {
            Err(Error::Invalid(m)) => {
                assert!(m.contains("squash_of=") && m.contains(says), "{m}")
            }
            other => panic!("{says}: {other:?}"),
        }
        assert!(!stored(r, id).await, "{says}");
        assert!(r.squash_of(id).await.unwrap().is_none());
    };
    // Not the tip's tree: `c` is missing.
    let short = changeset(r, &[w.base], &[("b", "b\n")], "s").await;
    refused(short, w.t2, "not the tree of the tip").await;
    // The tip's tree, on a parent outside the tip's history.
    let side = changeset(r, &[w.base], &[("b", "b\n")], "side").await;
    let side = r.create_changeset(side).await.unwrap();
    assert_ne!(side, w.t1);
    let off = changeset(r, &[side], &[("c", "c\n")], "s").await;
    refused(off, w.t2, "not in the tip's history").await;
    // Two parents.
    let mut two = squash_cs(&w).await;
    two.parents.push(w.main);
    refused(two, w.t2, "one parent").await;
    // A tip that is not stored.
    let ghost = changeset(r, &[w.base], &[("z", "z\n")], "ghost").await.id();
    refused(squash_cs(&w).await, ghost, "no such changeset").await;
    // Nothing to squash.
    let same = changeset(r, &[w.t2], &[], "s").await;
    refused(same, w.t2, "nothing to squash").await;
}

#[tokio::test]
async fn a_claim_past_the_limit_is_refused_not_shortened() {
    let r = repo();
    let base = commit(&r, &[], &[("a", "a\n")]).await;
    let mut tip = base;
    for i in 0..MAX_SQUASH_HOLDS {
        tip = commit(&r, &[tip], &[("f", &format!("{i}\n"))]).await;
    }
    let last = format!("{}\n", MAX_SQUASH_HOLDS - 1);
    let at_limit = changeset(&r, &[base], &[("f", &last)], "s").await;
    let (_, row) = r.create_squash(at_limit, tip, None).await.unwrap();
    let holds = row.unwrap().holds;
    assert_eq!(holds.len(), MAX_SQUASH_HOLDS);
    assert_eq!(holds[0], tip);

    let past = commit(&r, &[tip], &[("f", "past\n")]).await;
    let cs = changeset(&r, &[base], &[("f", "past\n")], "s").await;
    let id = cs.id();
    match r.create_squash(cs, past, None).await {
        Err(Error::Invalid(m)) => assert!(m.contains("more than 1000"), "{m}"),
        other => panic!("{other:?}"),
    }
    assert!(!stored(&r, id).await);
}

#[tokio::test]
async fn a_changeset_stored_without_a_claim_never_gets_a_row() {
    let w = world().await;
    let cs = squash_cs(&w).await;
    let s =
        w.r.create_changeset_by(cs.clone(), Some("ada"))
            .await
            .unwrap();
    assert!(w.r.squash_of(s).await.unwrap().is_none());
    // A claim for it later is checked, but the write inserts nothing, so
    // nothing is recorded, and the answer says so.
    let (again, row) = w.r.create_squash(cs, w.t2, Some("ada")).await.unwrap();
    assert_eq!((again, row), (s, None));
    assert!(w.r.squash_of(s).await.unwrap().is_none());
}

#[tokio::test]
async fn a_second_claim_for_a_stored_squash_keeps_the_first() {
    let w = world().await;
    let cs = squash_cs(&w).await;
    let (s, first) = w.r.create_squash(cs.clone(), w.t2, None).await.unwrap();
    // Another tip with the same tree, made the same way.
    let u1 = commit(&w.r, &[w.base], &[("c", "c\n")]).await;
    let u2 = commit(&w.r, &[u1], &[("b", "b\n")]).await;
    let (again, row) = w.r.create_squash(cs, u2, None).await.unwrap();
    assert_eq!((again, &row), (s, &first));
    assert_eq!(row.unwrap().tip, w.t2);
}

#[tokio::test]
async fn a_squash_inside_a_squash_lists_what_the_inner_one_holds() {
    let w = world().await;
    let (s1, _) =
        w.r.create_squash(squash_cs(&w).await, w.t2, None)
            .await
            .unwrap();
    // A review ref that took the first squash, then went on.
    let u = commit(&w.r, &[s1], &[("d", "d\n")]).await;
    let cs = changeset(
        &w.r,
        &[w.base],
        &[("b", "b\n"), ("c", "c\n"), ("d", "d\n")],
        "s2",
    )
    .await;
    let (_, row) = w.r.create_squash(cs, u, None).await.unwrap();
    assert_eq!(row.unwrap().holds, vec![u, s1, w.t2, w.t1]);
}

/// The copy a land makes of a squash holds what the squash holds; a copy
/// of anything else gets no row. Through the land batch (staged writes)
/// and without it.
#[tokio::test]
async fn a_rebased_squash_gets_the_same_row_and_nothing_else_does() {
    for staged in [true, false] {
        let w = world().await;
        let (s, row) =
            w.r.create_squash(squash_cs(&w).await, w.t2, None)
                .await
                .unwrap();
        let land = |id| {
            let r = w.r.clone();
            async move {
                if staged {
                    r.land(id, "main").await.unwrap()
                } else {
                    r.land_unstaged(id, "main", None).await.unwrap()
                }
            }
        };
        let copy = match land(s).await {
            LandResponse::Landed { landed, .. } => landed,
            other => panic!("{other:?}"),
        };
        assert_ne!(copy, s, "main moved, so the land rebased");
        assert_eq!(w.r.squash_of(copy).await.unwrap(), row, "staged {staged}");
        // A plain change landed the same way gets none.
        let head = w.r.meta().get_ref("main").await.unwrap().unwrap();
        let plain = commit(&w.r, &[w.main], &[("p", "p\n")]).await;
        let plain_copy = match land(plain).await {
            LandResponse::Landed { landed, .. } => landed,
            other => panic!("{other:?}"),
        };
        assert_ne!(plain_copy, plain);
        assert_ne!(head, plain_copy);
        assert!(w.r.squash_of(plain_copy).await.unwrap().is_none());
        assert!(w.r.squash_of(plain).await.unwrap().is_none());
    }
}

/// This server does not read the rows yet (ADR 0129, first part): a
/// merge of a branch stacked on the squashed tip works against the
/// squash's parent as before, whatever the rows say, and a row of a kind
/// it does not know changes nothing, as for a server from before.
#[tokio::test]
async fn merges_do_not_read_the_rows_yet() {
    let with = world().await;
    let without = world().await;
    for (w, claim) in [(&with, true), (&without, false)] {
        let cs = squash_cs(w).await;
        let s = if claim {
            w.r.create_squash(cs, w.t2, None).await.unwrap().0
        } else {
            w.r.create_changeset(cs).await.unwrap()
        };
        w.r.meta()
            .put_derived("squash-of-v9", &s.0, Bytes::from_static(b"\xff\xff"))
            .await
            .unwrap();
        let stacked = commit(&w.r, &[w.t2], &[("e", "e\n")]).await;
        let a = w.r.merge_bases(stacked, s).await.unwrap();
        assert_eq!(a, vec![w.base], "claim {claim}");
    }
    assert!(with
        .r
        .meta()
        .get_derived(SQUASH_OF_KIND, &with.t2.0)
        .await
        .unwrap()
        .is_none());
}
