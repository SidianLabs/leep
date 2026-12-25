//! A ref move while a changeset sweep runs (ADR 0059): it rescues the
//! rebase chains of its target's landed-copy scan window, whatever the ref
//! held before, and answers as it does with no sweep.

use std::collections::BTreeMap;

use leep_core::api::RebaseResponse;
use leep_core::{Changeset, ChangesetId, Error, Hash, RefUpdateContext};

use crate::changeset_gc::{condemn_for_test, is_condemned_for_test};
use crate::tests::{commit, repo};
use crate::Repo;

const AT: i64 = 1_700_000_000;

fn ctx() -> RefUpdateContext {
    RefUpdateContext::new("undo")
}

/// A fresh handle on the same stores, whose cached fence flag is unread.
fn fresh(r: &Repo) -> Repo {
    Repo::new(r.blobs().clone(), r.meta().clone())
}

/// `n` empty changesets on `parent`, the newest last.
async fn chain(r: &Repo, parent: ChangesetId, n: usize, name: &str) -> Vec<ChangesetId> {
    let mut out = Vec::with_capacity(n);
    let mut at = parent;
    for i in 0..n {
        at = r
            .create_changeset(Changeset {
                parents: vec![at],
                author: "t".into(),
                timestamp: AT,
                message: format!("{name} {i}"),
                changes: BTreeMap::new(),
                extra: BTreeMap::new(),
            })
            .await
            .unwrap();
        out.push(at);
    }
    out
}

async fn copy(r: &Repo, cs: ChangesetId, onto: ChangesetId) -> ChangesetId {
    match r.rebase(cs, onto).await.unwrap() {
        RebaseResponse::Rebased { id } => id,
        other => panic!("{other:?}"),
    }
}

/// `main` is rewound to a changeset 10 above `x`, a copy of the copy `m`
/// of `o`. Before, `x` was more than `LANDED_COPY_SCAN` below the head, so
/// no mark kept `m` and `o`, and they are condemned; the rewind brings `x`
/// back into the window, so it must rescue them, though `x` was in the
/// ref's history all along.
#[tokio::test]
async fn a_rewind_rescues_the_chains_it_brings_into_the_window() {
    let r = repo();
    let base = commit(&r, &[], &[("base", Some("0\n"))], "base").await;
    let a = commit(&r, &[base], &[("a", Some("a\n"))], "a").await;
    let b = commit(&r, &[a], &[("b", Some("b\n"))], "b").await;
    let o = commit(&r, &[base], &[("o", Some("o\n"))], "o").await;
    let m = copy(&r, o, a).await;
    let x = copy(&r, m, b).await;
    assert_eq!(r.rebased_origin(x).await.unwrap(), Some(m));
    let above = chain(&r, x, crate::land::LANDED_COPY_SCAN + 100, "above").await;
    let tip = *above.last().unwrap();
    assert!(r.meta().cas_ref("main", None, Some(tip)).await.unwrap());
    condemn_for_test(&r, &[m, o], AT).await;

    let r = fresh(&r);
    let back = above[9];
    assert!(r
        .cas_ref_checked("main", Some(tip), Some(back), &ctx())
        .await
        .unwrap());
    for id in [m, o] {
        assert!(!is_condemned_for_test(&r, id).await, "{id} rescued");
    }
}

/// A move to a changeset the store no longer holds answers that the target
/// is missing, during a sweep as without one.
#[tokio::test]
async fn a_move_to_a_deleted_target_says_the_target_is_missing() {
    for sweep in [false, true] {
        let r = repo();
        let base = commit(&r, &[], &[("base", Some("0\n"))], "base").await;
        assert!(r.meta().cas_ref("main", None, Some(base)).await.unwrap());
        let z = commit(&r, &[base], &[("z", Some("z\n"))], "z").await;
        if sweep {
            condemn_for_test(&r, &[z], AT).await;
        }
        r.meta()
            .delete_changesets(&[z], crate::gc_unreachable::PER_CHANGESET_KINDS)
            .await
            .unwrap();
        let r = fresh(&r);
        match r.cas_ref_checked("main", Some(base), Some(z), &ctx()).await {
            Err(Error::NotFound(m)) => {
                let Error::NotFound(want) = crate::land::ref_target_missing("main", z) else {
                    unreachable!()
                };
                assert_eq!(m, want, "sweep {sweep}");
            }
            other => panic!("sweep {sweep}: {other:?}"),
        }
        assert_eq!(r.meta().get_ref("main").await.unwrap(), Some(base));
    }
}

/// A move whose expected head the store never held loses the swap, during
/// a sweep as without one.
#[tokio::test]
async fn a_move_from_an_unknown_head_loses_the_swap() {
    for sweep in [false, true] {
        let r = repo();
        let base = commit(&r, &[], &[("base", Some("0\n"))], "base").await;
        assert!(r.meta().cas_ref("main", None, Some(base)).await.unwrap());
        let y = commit(&r, &[base], &[("y", Some("y\n"))], "y").await;
        if sweep {
            condemn_for_test(&r, &[], AT).await;
        }
        let r = fresh(&r);
        let ghost = ChangesetId(Hash::of_blob(b"never stored"));
        let moved = r
            .cas_ref_checked("main", Some(ghost), Some(y), &ctx())
            .await;
        assert!(matches!(moved, Ok(false)), "sweep {sweep}: {moved:?}");
        assert_eq!(r.meta().get_ref("main").await.unwrap(), Some(base));
    }
}

/// A changeset missing in the target's window ends that side of it; the
/// move goes on.
#[tokio::test]
async fn a_move_whose_window_has_a_missing_ancestor_succeeds() {
    let r = repo();
    let base = commit(&r, &[], &[("base", Some("0\n"))], "base").await;
    assert!(r.meta().cas_ref("main", None, Some(base)).await.unwrap());
    let gone = commit(&r, &[base], &[("g", Some("g\n"))], "gone").await;
    let t = commit(&r, &[gone], &[("t", Some("t\n"))], "t").await;
    condemn_for_test(&r, &[], AT).await;
    r.meta()
        .delete_changesets(&[gone], crate::gc_unreachable::PER_CHANGESET_KINDS)
        .await
        .unwrap();
    let r = fresh(&r);
    assert!(r
        .cas_ref_checked("main", Some(base), Some(t), &ctx())
        .await
        .unwrap());
    assert_eq!(r.meta().get_ref("main").await.unwrap(), Some(t));
}

/// The window goes by hops, not by count. `main` moves to `h`, a merge of a
/// line whose far end, 601 hops down, is `x`, a copy of `o`, and of an old
/// trunk of 600 changesets below `o`. A land of `o` leaves the trunk out
/// (it is at or below `o`'s generation) and reaches `x`, so the move must
/// rescue `o`; a window of `LANDED_COPY_SCAN` changesets would spend half
/// of them on the trunk and stop short of `x`.
#[tokio::test]
async fn a_move_rescues_a_copy_past_an_old_branch_it_merges() {
    let r = repo();
    let base = commit(&r, &[], &[("base", Some("0\n"))], "base").await;
    let trunk = *chain(&r, base, 600, "trunk").await.last().unwrap();
    let o = commit(&r, &[trunk], &[("o", Some("o\n"))], "o").await;
    let a = commit(&r, &[trunk], &[("a", Some("a\n"))], "a").await;
    let x = copy(&r, o, a).await;
    assert_eq!(r.rebased_origin(x).await.unwrap(), Some(o));
    let line = *chain(&r, x, 600, "line").await.last().unwrap();
    let h = r
        .create_changeset(Changeset {
            parents: vec![line, trunk],
            author: "t".into(),
            timestamp: AT,
            message: "merge".into(),
            changes: BTreeMap::new(),
            extra: BTreeMap::new(),
        })
        .await
        .unwrap();
    assert!(r.meta().cas_ref("main", None, Some(base)).await.unwrap());
    condemn_for_test(&r, &[o], AT).await;

    let r = fresh(&r);
    assert!(r
        .cas_ref_checked("main", Some(base), Some(h), &ctx())
        .await
        .unwrap());
    assert!(!is_condemned_for_test(&r, o).await, "{o} rescued");
}

/// A copy made inside the fence by `/v1/rebase`, then put on a ref, as
/// `leep restack` does. The rebase rescues what it names, `m` and `b`; a
/// mark run then would not keep `o` either, as no head's window holds the
/// new copy `x`. The ref move to `x` brings it into a window and rescues
/// `o`.
#[tokio::test]
async fn a_restack_rescues_the_chain_of_a_copy_made_inside_the_fence() {
    let r = repo();
    let base = commit(&r, &[], &[("base", Some("0\n"))], "base").await;
    let a = commit(&r, &[base], &[("a", Some("a\n"))], "a").await;
    let b = commit(&r, &[a], &[("b", Some("b\n"))], "b").await;
    let o = commit(&r, &[base], &[("o", Some("o\n"))], "o").await;
    let m = copy(&r, o, a).await;
    assert!(r.meta().cas_ref("main", None, Some(b)).await.unwrap());
    condemn_for_test(&r, &[m, o], AT).await;

    let r = fresh(&r);
    let x = copy(&r, m, b).await;
    assert_eq!(r.rebased_origin(x).await.unwrap(), Some(m));
    assert!(
        !is_condemned_for_test(&r, m).await,
        "the rebase rescues {m}"
    );
    assert!(is_condemned_for_test(&r, o).await, "{o} waits for the move");
    assert!(r
        .cas_ref_checked("review/x", None, Some(x), &ctx())
        .await
        .unwrap());
    assert!(!is_condemned_for_test(&r, o).await, "{o} rescued");
}
