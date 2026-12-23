//! A change applied again on purpose (a cherry-pick of a changeset the ref
//! already has, after a revert) lands like any other change, on every
//! replay path.

use std::sync::Arc;

use leep_core::api::{LandResponse, MergeResponse, RebaseResponse};
use leep_core::ChangesetId;

use crate::land_fast::Lookup;
use crate::tests::{commit, merge_req, repo, text};
use crate::Repo;

fn landed(resp: LandResponse) -> ChangesetId {
    match resp {
        LandResponse::Landed { landed, .. } => landed,
        other => panic!("expected a land: {other:?}"),
    }
}

fn lookups(r: &Repo) -> Vec<Lookup> {
    r.land_queues
        .lookups
        .lock()
        .unwrap()
        .iter()
        .map(|(_, l)| *l)
        .collect()
}

async fn head(r: &Repo) -> ChangesetId {
    r.meta().get_ref("main").await.unwrap().unwrap()
}

/// The server's copy of `cs` onto `onto`, as `leep cherry-pick` makes it.
async fn pick(r: &Repo, cs: ChangesetId, onto: ChangesetId) -> ChangesetId {
    match r.rebase(cs, onto).await.unwrap() {
        RebaseResponse::Rebased { id } => id,
        other => panic!("expected a copy: {other:?}"),
    }
}

/// Main holds `a` landed as itself and then reverted; returns the repo and
/// `a`. The file `f` has three lines, so later changes to different lines
/// of it merge cleanly.
async fn landed_then_reverted() -> (Repo, ChangesetId) {
    let r = repo();
    let base = commit(&r, &[], &[("f", Some("1\n2\n3\n"))], "base").await;
    r.land(base, "main").await.unwrap();
    let a = commit(&r, &[base], &[("f", Some("A\n2\n3\n"))], "a").await;
    assert_eq!(
        landed(r.land(a, "main").await.unwrap()),
        a,
        "a fast-forward"
    );
    let revert = commit(&r, &[a], &[("f", Some("1\n2\n3\n"))], "revert a").await;
    r.land(revert, "main").await.unwrap();
    (r, a)
}

/// Main moves past the pick: `overlap` changes another line of `f`, so the
/// fast path must step aside; otherwise another file changes and the
/// server restarts, so the write map is cold. Returns the repo to land on.
async fn move_main(r: Repo, overlap: bool) -> Repo {
    let h = head(&r).await;
    let other = if overlap {
        commit(&r, &[h], &[("f", Some("1\n2\nZ\n"))], "other").await
    } else {
        commit(&r, &[h], &[("g", Some("g\n"))], "other").await
    };
    r.land(other, "main").await.unwrap();
    if overlap {
        r
    } else {
        Repo::new(Arc::clone(r.blobs()), Arc::clone(r.meta()))
    }
}

async fn alone(overlap: bool) {
    let (r, a) = landed_then_reverted().await;
    let c = pick(&r, a, head(&r).await).await;
    assert_ne!(c, a);
    let r = move_main(r, overlap).await;
    let before = head(&r).await;
    let got = landed(r.land(c, "main").await.unwrap());
    let want = if overlap {
        Lookup::Overlap
    } else {
        Lookup::Cold
    };
    assert_eq!(lookups(&r).last(), Some(&want));
    assert_ne!(got, before, "the pick must land, not answer the old head");
    assert_eq!(text(&r, got, "f").await.unwrap().lines().next(), Some("A"));
}

async fn in_a_stack(overlap: bool) {
    let (r, a) = landed_then_reverted().await;
    let d1 = commit(&r, &[head(&r).await], &[("d1", Some("1\n"))], "d1").await;
    let c = pick(&r, a, d1).await;
    let d2 = commit(&r, &[c], &[("d2", Some("2\n"))], "d2").await;
    let r = move_main(r, overlap).await;
    let got = landed(r.land(d2, "main").await.unwrap());
    let want = if overlap {
        Lookup::Overlap
    } else {
        Lookup::Cold
    };
    assert_eq!(lookups(&r).last(), Some(&want));
    assert_eq!(text(&r, got, "d1").await.as_deref(), Some("1\n"));
    assert_eq!(text(&r, got, "d2").await.as_deref(), Some("2\n"));
    assert_eq!(
        text(&r, got, "f").await.unwrap().lines().next(),
        Some("A"),
        "the picked change must land with the rest of the stack"
    );
}

#[tokio::test]
async fn a_pick_alone_lands_past_a_moved_head_that_overlaps() {
    alone(true).await;
}

#[tokio::test]
async fn a_pick_alone_lands_on_a_cold_map() {
    alone(false).await;
}

#[tokio::test]
async fn a_pick_in_a_stack_lands_past_a_moved_head_that_overlaps() {
    in_a_stack(true).await;
}

#[tokio::test]
async fn a_pick_in_a_stack_lands_on_a_cold_map() {
    in_a_stack(false).await;
}

/// The parent holds the origin only as a server copy: `a` landed on a
/// moved review ref as `a2`, and as itself on main, where it was reverted.
/// A pick of `a` onto the review ref is applied again on purpose, so it
/// lands on main.
#[tokio::test]
async fn a_pick_onto_a_parent_holding_a_copy_of_its_origin_lands() {
    let (r, a) = landed_then_reverted().await;
    let base = r.get_changeset(a).await.unwrap().parents[0];
    r.land(base, "rb").await.unwrap();
    let x = commit(&r, &[base], &[("x", Some("x\n"))], "x").await;
    r.land(x, "rb").await.unwrap();
    let a2 = landed(r.land(a, "rb").await.unwrap());
    assert_eq!(r.rebased_origin(a2).await.unwrap(), Some(a));
    // Undone on the review ref too, so a pick of `a` there changes files.
    let undo = commit(&r, &[a2], &[("f", Some("1\n2\n3\n"))], "undo on rb").await;
    r.land(undo, "rb").await.unwrap();
    let c = pick(&r, a, undo).await;
    assert!(!r.get_changeset(c).await.unwrap().changes.is_empty());
    for overlap in [true, false] {
        let r = move_main(
            Repo::new(Arc::clone(r.blobs()), Arc::clone(r.meta())),
            overlap,
        )
        .await;
        let before = head(&r).await;
        let got = landed(r.land(c, "main").await.unwrap());
        assert_ne!(got, before, "overlap {overlap}: the pick must land");
        assert_eq!(
            text(&r, got, "f").await.unwrap().lines().next(),
            Some("A"),
            "overlap {overlap}"
        );
        assert_eq!(text(&r, got, "x").await.as_deref(), Some("x\n"));
        // Undo for the next round: main back to where it was.
        assert!(r
            .meta()
            .cas_ref("main", Some(got), Some(before))
            .await
            .unwrap());
    }
}

/// `leep rebase main` of a branch, landed back on the branch, brings along
/// copies of changesets the branch has. One the branch has since
/// reverted is skipped, as git skips a patch already upstream: replaying
/// it would undo the revert.
#[tokio::test]
async fn a_rebased_branch_does_not_undo_a_revert_on_its_target() {
    let r = repo();
    let c0 = commit(&r, &[], &[("a", Some("a\n"))], "base").await;
    r.land(c0, "main").await.unwrap();
    r.land(c0, "rb").await.unwrap();
    let r1 = commit(&r, &[c0], &[("r1", Some("r1\n"))], "rb: r1").await;
    let r2 = commit(&r, &[r1], &[("r2", Some("r2\n"))], "rb: r2").await;
    r.land(r2, "rb").await.unwrap();
    let undo = commit(&r, &[r2], &[("r1", None)], "revert r1").await;
    r.land(undo, "rb").await.unwrap();
    let z = commit(&r, &[c0], &[("z", Some("z\n"))], "z").await;
    r.land(z, "main").await.unwrap();
    // `leep rebase main` of rb's own changes, as a stale checkout of rb
    // would make it.
    let r1b = pick(&r, r1, z).await;
    let r2b = pick(&r, r2, r1b).await;
    let got = landed(r.land(r2b, "rb").await.unwrap());
    assert_eq!(text(&r, got, "z").await.as_deref(), Some("z\n"));
    assert_eq!(text(&r, got, "r2").await.as_deref(), Some("r2\n"));
    assert_eq!(text(&r, got, "r1").await, None, "the revert stands");
}

/// When the parent's side is too long to scan for a copy of the origin,
/// the member replays rather than being skipped on a guess.
#[tokio::test]
async fn a_pick_whose_parent_cannot_be_scanned_replays() {
    let (r, a) = landed_then_reverted().await;
    let base = r.get_changeset(a).await.unwrap().parents[0];
    let mut p = base;
    for i in 0..crate::land::LANDED_COPY_SCAN + 8 {
        let name = format!("n{}", i % 4);
        let body = format!("{i}\n");
        p = commit(&r, &[p], &[(name.as_str(), Some(body.as_str()))], "filler").await;
    }
    // Main merges the long line, so the pick's stack is the pick alone.
    let h = head(&r).await;
    let MergeResponse::Merged { id: m } = r.merge(merge_req(h, p)).await.unwrap() else {
        panic!("the line merges")
    };
    r.land(m, "main").await.unwrap();
    let c = pick(&r, a, p).await;
    let r = move_main(r, false).await;
    let before = head(&r).await;
    let got = landed(r.land(c, "main").await.unwrap());
    assert_eq!(lookups(&r).last(), Some(&Lookup::Cold));
    assert_ne!(got, before, "not skipped on an unfinished scan");
    assert_eq!(text(&r, got, "f").await.unwrap().lines().next(), Some("A"));
}

/// A branch forked early holds a pick of `a` below `a`'s generation: `a`
/// landed on a long main at generation 100 and was reverted; the branch,
/// forked at generation 3, picked `a` (4), reverted that pick (5) and
/// picked `a` again on purpose (6). Landed on main, the second pick's
/// parent has a copy of `a`, so it brings the change back and lands. The
/// scan of the parent's side must read below `a`'s generation to see it.
#[tokio::test]
async fn a_pick_onto_a_branch_that_forked_early_and_held_a_copy_lands() {
    let r = repo();
    let mut h = commit(&r, &[], &[("f", Some("1\n"))], "base").await;
    let mut fork = h;
    for g in 2..100 {
        let body = format!("{g}\n");
        h = commit(&r, &[h], &[("n", Some(body.as_str()))], "filler").await;
        if g == 3 {
            fork = h;
        }
    }
    r.land(h, "main").await.unwrap();
    let a = commit(&r, &[h], &[("f", Some("A\n"))], "a").await;
    r.land(a, "main").await.unwrap();
    assert_eq!(r.generation(a).await.unwrap(), 100);
    let undo = commit(&r, &[a], &[("f", Some("1\n"))], "revert a").await;
    r.land(undo, "main").await.unwrap();
    assert_eq!(r.generation(fork).await.unwrap(), 3);
    let a2 = pick(&r, a, fork).await;
    let r2 = commit(&r, &[a2], &[("f", Some("1\n"))], "revert a2").await;
    let c = pick(&r, a, r2).await;
    assert_eq!(r.generation(c).await.unwrap(), 6);
    assert_eq!(text(&r, c, "f").await.as_deref(), Some("A\n"));
    let got = landed(r.land(c, "main").await.unwrap());
    assert_eq!(
        text(&r, got, "f").await.as_deref(),
        Some("A\n"),
        "the change picked again on purpose must land"
    );
}

/// An empty member that only claims `leep.rebased_from`, with no row from
/// the server's rebase, is no copy: it lands like any other.
#[tokio::test]
async fn an_empty_member_without_an_origin_row_lands() {
    let (r, a) = landed_then_reverted().await;
    let base = r.get_changeset(a).await.unwrap().parents[0];
    let x = commit(&r, &[base], &[("x", Some("x\n"))], "x").await;
    let mut claim = r.get_changeset(x).await.unwrap();
    claim.parents = vec![x];
    claim.changes.clear();
    claim.message = "claims a".into();
    claim.extra.insert(
        leep_core::changeset::EXTRA_REBASED_FROM.into(),
        a.to_string(),
    );
    let e = r.create_changeset(claim).await.unwrap();
    assert_eq!(r.rebased_origin(e).await.unwrap(), None);
    let got = landed(r.land(e, "main").await.unwrap());
    assert_eq!(
        crate::landed_copy_tests::on_ref(&r, got, "claims a").await,
        1
    );
    assert_eq!(text(&r, got, "x").await.as_deref(), Some("x\n"));
}

/// Deep in a stack, on a ref whose history holds a merge, a pick of a
/// changeset the ref has (and reverted), made on a base without it, is
/// left out; the members around it land, and the revert stands.
#[tokio::test]
async fn a_pick_deep_in_a_stack_is_left_out_past_a_merge() {
    let (r, a) = landed_then_reverted().await;
    let base = r.get_changeset(a).await.unwrap().parents[0];
    let side = commit(&r, &[base], &[("s", Some("s\n"))], "side").await;
    let MergeResponse::Merged { id: m } = r.merge(merge_req(head(&r).await, side)).await.unwrap()
    else {
        panic!("the side merges")
    };
    r.land(m, "main").await.unwrap();
    let x1 = commit(&r, &[base], &[("x1", Some("1\n"))], "x1").await;
    let c = pick(&r, a, x1).await;
    let x2 = commit(&r, &[c], &[("x2", Some("2\n"))], "x2").await;
    let x3 = commit(&r, &[x2], &[("x3", Some("3\n"))], "x3").await;
    let got = landed(r.land(x3, "main").await.unwrap());
    for (f, body) in [("x1", "1\n"), ("x2", "2\n"), ("x3", "3\n"), ("s", "s\n")] {
        assert_eq!(text(&r, got, f).await.as_deref(), Some(body), "{f}");
    }
    assert_eq!(
        text(&r, got, "f").await.unwrap().lines().next(),
        Some("1"),
        "the revert stands"
    );
    assert_eq!(crate::landed_copy_tests::on_ref(&r, got, "a").await, 1);
}

/// A land that left a pick out while a member below it landed, sent again
/// under the same land id, is answered from its record and moves nothing
/// more. (One that left every member out moved nothing and runs again to
/// the same end: `a_stack_of_only_an_empty_copy_lands_nothing_and_says_so_again`.)
#[tokio::test]
async fn a_land_that_left_a_pick_out_answers_the_same_to_its_retry() {
    let (r, a) = landed_then_reverted().await;
    let base = r.get_changeset(a).await.unwrap().parents[0];
    let x = commit(&r, &[base], &[("x", Some("x\n"))], "x").await;
    let c = pick(&r, a, x).await;
    let id = leep_core::LandId::from_bytes(&[3; 16]).unwrap();
    let first = r
        .land_keyed(c, "main", None, true, Some(id.clone()))
        .await
        .unwrap();
    let h = head(&r).await;
    assert_eq!(landed(first.clone()), h);
    assert_eq!(text(&r, h, "x").await.as_deref(), Some("x\n"));
    let again = r.land_keyed(c, "main", None, true, Some(id)).await.unwrap();
    assert_eq!(landed(again), h);
    assert_eq!(head(&r).await, h, "nothing moved");
}

/// A pick of a landed copy onto a branch that holds the copy's own origin
/// (and reverted it) is that change applied again on purpose: the parent
/// holds the change through the origin of the pick's origin.
#[tokio::test]
async fn a_pick_of_a_copy_onto_a_parent_holding_its_original_lands() {
    let r = repo();
    let base = commit(&r, &[], &[("f", Some("1\n2\n3\n"))], "base").await;
    r.land(base, "main").await.unwrap();
    let y = commit(&r, &[base], &[("y", Some("y\n"))], "y").await;
    r.land(y, "main").await.unwrap();
    let a = commit(&r, &[base], &[("f", Some("A\n2\n3\n"))], "a").await;
    let c1 = landed(r.land(a, "main").await.unwrap());
    assert_eq!(r.rebased_origin(c1).await.unwrap(), Some(a));
    let undo = commit(&r, &[c1], &[("f", Some("1\n2\n3\n"))], "revert c1").await;
    r.land(undo, "main").await.unwrap();
    // The branch reverts `a`, then picks the landed copy of it.
    let r2 = commit(&r, &[a], &[("f", Some("1\n2\n3\n"))], "revert a").await;
    let m = pick(&r, c1, r2).await;
    assert_eq!(r.rebased_origin(m).await.unwrap(), Some(c1));
    assert_eq!(text(&r, m, "f").await.as_deref(), Some("A\n2\n3\n"));
    let got = landed(r.land(m, "main").await.unwrap());
    assert_eq!(
        text(&r, got, "f").await.as_deref(),
        Some("A\n2\n3\n"),
        "the pick lands"
    );
}
