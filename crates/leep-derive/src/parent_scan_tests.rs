//! The parent's side of the land's skip rule (`land_parent_scan`): a copy
//! of a changeset the head has is left out unless its own parent holds the
//! change, through the copy's origin, what that was copied from, or a
//! server copy of any of them.

use leep_core::api::{LandResponse, RebaseResponse};
use leep_core::ChangesetId;

use crate::tests::{commit, repo, text};
use crate::Repo;
use leep_core::squash_of::{SQUASH_LOOKS_KIND, SQUASH_OF_KIND};

fn landed(resp: LandResponse) -> ChangesetId {
    match resp {
        LandResponse::Landed { landed, .. } => landed,
        other => panic!("expected a land: {other:?}"),
    }
}

async fn head(r: &Repo) -> ChangesetId {
    r.meta().get_ref("main").await.unwrap().unwrap()
}

async fn pick(r: &Repo, cs: ChangesetId, onto: ChangesetId) -> ChangesetId {
    match r.rebase(cs, onto).await.unwrap() {
        RebaseResponse::Rebased { id } => id,
        other => panic!("expected a copy: {other:?}"),
    }
}

const ONE: &str = "1\n2\n3\n";
const A: &str = "A\n2\n3\n";

/// Main: `base`, `y`, then `a` (made on `base`) landed as a copy `c1`, and
/// `c1` reverted. Returns `base`, `a` and `c1`.
async fn copy_landed_and_reverted(r: &Repo) -> (ChangesetId, ChangesetId, ChangesetId) {
    let base = commit(r, &[], &[("f", Some(ONE))], "base").await;
    r.land(base, "main").await.unwrap();
    let y = commit(r, &[base], &[("y", Some("y\n"))], "y").await;
    r.land(y, "main").await.unwrap();
    let a = commit(r, &[base], &[("f", Some(A))], "a").await;
    let c1 = landed(r.land(a, "main").await.unwrap());
    assert_eq!(r.rebased_origin(c1).await.unwrap(), Some(a));
    let undo = commit(r, &[c1], &[("f", Some(ONE))], "revert c1").await;
    r.land(undo, "main").await.unwrap();
    (base, a, c1)
}

/// The origin's own origin is two links away: the branch holds `a`, and
/// the member picks a copy of a copy of it.
#[tokio::test]
async fn a_pick_two_copies_away_from_what_its_parent_holds_lands() {
    let r = repo();
    let (_, a, c1) = copy_landed_and_reverted(&r).await;
    let z = commit(&r, &[head(&r).await], &[("z", Some("z\n"))], "z").await;
    let c2 = pick(&r, c1, z).await;
    r.land(c2, "main").await.unwrap();
    let undo = commit(&r, &[c2], &[("f", Some(ONE))], "revert c2").await;
    r.land(undo, "main").await.unwrap();
    assert_eq!(r.rebased_origin(c2).await.unwrap(), Some(c1));
    let r2 = commit(&r, &[a], &[("f", Some(ONE))], "revert a").await;
    let m = pick(&r, c2, r2).await;
    let got = landed(r.land(m, "main").await.unwrap());
    assert_eq!(
        text(&r, got, "f").await.as_deref(),
        Some(A),
        "the pick lands"
    );
}

/// The branch holds another copy of `a`, not `a` itself.
#[tokio::test]
async fn a_pick_onto_a_parent_holding_another_copy_of_the_original_lands() {
    let r = repo();
    let (base, a, c1) = copy_landed_and_reverted(&r).await;
    let x = commit(&r, &[base], &[("x", Some("x\n"))], "x").await;
    let a2 = pick(&r, a, x).await;
    let r2 = commit(&r, &[a2], &[("f", Some(ONE))], "revert a2").await;
    let m = pick(&r, c1, r2).await;
    let got = landed(r.land(m, "main").await.unwrap());
    assert_eq!(
        text(&r, got, "f").await.as_deref(),
        Some(A),
        "the pick lands"
    );
    assert_eq!(text(&r, got, "x").await.as_deref(), Some("x\n"));
}

/// Without the change on the parent's side, the same pick is left out:
/// main's revert stands.
#[tokio::test]
async fn a_pick_onto_a_parent_without_the_change_is_left_out() {
    let r = repo();
    let (base, _, c1) = copy_landed_and_reverted(&r).await;
    let x = commit(&r, &[base], &[("x", Some("x\n"))], "x").await;
    let m = pick(&r, c1, x).await;
    let got = landed(r.land(m, "main").await.unwrap());
    assert_eq!(
        text(&r, got, "f").await.as_deref(),
        Some(ONE),
        "the revert stands"
    );
    assert_eq!(text(&r, got, "x").await.as_deref(), Some("x\n"));
}

/// A damaged row on the origin's chain leaves the parent's side unknown:
/// the member replays rather than being left out on a guess. The damaged
/// link is not on main, and the branch is longer than main, so no scan of
/// the head's side (which fails a land on a damaged row of a copy that
/// looks like the one landing) reads it.
#[tokio::test]
async fn a_damaged_row_on_the_origins_chain_replays() {
    let r = repo();
    let base = commit(&r, &[], &[("f", Some(ONE))], "base").await;
    r.land(base, "main").await.unwrap();
    let y = commit(&r, &[base], &[("y", Some("y\n"))], "y").await;
    r.land(y, "main").await.unwrap();
    let a = commit(&r, &[base], &[("f", Some(A))], "a").await;
    let u = commit(&r, &[base], &[("u", Some("u\n"))], "u").await;
    let off = pick(&r, a, u).await;
    let c2 = pick(&r, off, y).await;
    assert_eq!(landed(r.land(c2, "main").await.unwrap()), c2);
    let undo = commit(&r, &[c2], &[("f", Some(ONE))], "revert c2").await;
    r.land(undo, "main").await.unwrap();
    let mut x = base;
    for i in 0..5 {
        x = commit(&r, &[x], &[("x", Some(&format!("{i}\n")))], "x").await;
    }
    let m = pick(&r, c2, x).await;
    // Undamaged, it is left out.
    let r0 = Repo::new(r.blobs().clone(), r.meta().clone());
    let left = landed(r0.land(m, "main").await.unwrap());
    assert_eq!(text(&r, left, "f").await.as_deref(), Some(ONE));
    assert!(r
        .meta()
        .cas_ref("main", Some(left), Some(undo))
        .await
        .unwrap());
    r.meta()
        .put_derived(
            crate::REBASED_ORIGIN_KIND,
            &off.0,
            bytes::Bytes::from_static(b"bad"),
        )
        .await
        .unwrap();
    let r = Repo::new(r.blobs().clone(), r.meta().clone());
    let got = landed(r.land(m, "main").await.unwrap());
    assert_eq!(text(&r, got, "f").await.as_deref(), Some(A), "replayed");
}

/// A chain of copies longer than the rebase chain cap leaves it unknown
/// too: the member replays.
#[tokio::test]
async fn an_origin_chain_past_the_cap_replays() {
    let r = repo();
    let base = commit(&r, &[], &[("f", Some(ONE))], "base").await;
    r.land(base, "main").await.unwrap();
    let u = commit(&r, &[base], &[("u", Some("u\n"))], "u").await;
    let v = commit(&r, &[base], &[("v", Some("v\n"))], "v").await;
    let mut c = commit(&r, &[base], &[("f", Some(A))], "a").await;
    for i in 0..crate::signatures::MAX_REBASE_CHAIN {
        c = pick(&r, c, if i % 2 == 0 { u } else { v }).await;
    }
    let h = head(&r).await;
    let top = pick(&r, c, h).await;
    assert_eq!(landed(r.land(top, "main").await.unwrap()), top);
    let undo = commit(&r, &[top], &[("f", Some(ONE))], "revert").await;
    r.land(undo, "main").await.unwrap();
    let x = commit(&r, &[base], &[("x", Some("x\n"))], "x").await;
    let m = pick(&r, top, x).await;
    let got = landed(r.land(m, "main").await.unwrap());
    assert_eq!(text(&r, got, "f").await.as_deref(), Some(A), "replayed");
}

/// `leep rebase main` of a branch whose changes landed, three deep: every
/// copy is left out, and the branch's revert of the middle one stands.
#[tokio::test]
async fn a_rebased_stack_of_three_landed_changes_is_left_out() {
    let r = repo();
    let c0 = commit(&r, &[], &[("a", Some("a\n"))], "base").await;
    r.land(c0, "main").await.unwrap();
    r.land(c0, "rb").await.unwrap();
    let r1 = commit(&r, &[c0], &[("r1", Some("r1\n"))], "rb: r1").await;
    let r2 = commit(&r, &[r1], &[("r2", Some("r2\n"))], "rb: r2").await;
    let r3 = commit(&r, &[r2], &[("r3", Some("r3\n"))], "rb: r3").await;
    r.land(r3, "rb").await.unwrap();
    let undo = commit(&r, &[r3], &[("r2", None)], "revert r2").await;
    let before = landed(r.land(undo, "rb").await.unwrap());
    let z = commit(&r, &[c0], &[("z", Some("z\n"))], "z").await;
    r.land(z, "main").await.unwrap();
    let r1b = pick(&r, r1, z).await;
    let r2b = pick(&r, r2, r1b).await;
    let r3b = pick(&r, r3, r2b).await;
    let zz = commit(&r, &[r3b], &[("zz", Some("zz\n"))], "zz").await;
    let got = landed(r.land(zz, "rb").await.unwrap());
    // Only `z` and `zz` land: their copies, on `before`.
    let z2 = r.get_changeset(got).await.unwrap().parents[0];
    assert_eq!(r.rebased_origin(z2).await.unwrap(), Some(z));
    assert_eq!(r.get_changeset(z2).await.unwrap().parents, vec![before]);
    assert_eq!(text(&r, got, "r2").await, None, "the revert stands");
    assert_eq!(text(&r, got, "r1").await.as_deref(), Some("r1\n"));
    assert_eq!(text(&r, got, "zz").await.as_deref(), Some("zz\n"));
}

/// The stack's base merged an older main of more than the scan's length
/// through its second parent. That main is the origin's history, so the
/// walk does not go down it, and the copy is still left out.
#[tokio::test]
async fn a_base_that_merged_a_long_older_main_still_leaves_the_copy_out() {
    let r = repo();
    let base = commit(&r, &[], &[("f", Some(ONE))], "base").await;
    let mut m0 = base;
    for i in 0..crate::land::LANDED_COPY_SCAN + 8 {
        m0 = commit(&r, &[m0], &[("n", Some(&format!("{i}\n")))], "main").await;
    }
    let a = commit(&r, &[m0], &[("f", Some(A))], "a").await;
    let undo = commit(&r, &[a], &[("f", Some(ONE))], "revert a").await;
    let x = commit(&r, &[base], &[("x", Some("x\n"))], "x").await;
    let j = r.merge(crate::tests::merge_req(x, m0)).await.unwrap();
    let j = match j {
        leep_core::api::MergeResponse::Merged { id } => id,
        other => panic!("{other:?}"),
    };
    let h = r.merge(crate::tests::merge_req(undo, j)).await.unwrap();
    let h = match h {
        leep_core::api::MergeResponse::Merged { id } => id,
        other => panic!("{other:?}"),
    };
    r.land(h, "main").await.unwrap();
    let m = pick(&r, a, j).await;
    let got = landed(r.land(m, "main").await.unwrap());
    assert_eq!(got, h, "left out: nothing new");
    assert_eq!(text(&r, got, "f").await.as_deref(), Some(ONE));
}

/// Main as `base`, a line of more changesets than the scan reads, then
/// `o` (`f` = A, made on `base`) merged in; `after` then sets `f` (or
/// leaves it when `None`). Returns the repo, the line's tip and `o`.
async fn too_long_to_scan(after: Option<&str>) -> (Repo, ChangesetId, ChangesetId) {
    let r = repo();
    let base = commit(&r, &[], &[("f", Some(ONE))], "base").await;
    let mut line = base;
    for i in 0..crate::land::LANDED_COPY_SCAN + 8 {
        line = commit(&r, &[line], &[("n", Some(&format!("{i}\n")))], "main").await;
    }
    let o = commit(&r, &[base], &[("f", Some(A))], "o").await;
    let mut h = match r.merge(crate::tests::merge_req(line, o)).await.unwrap() {
        leep_core::api::MergeResponse::Merged { id } => id,
        other => panic!("{other:?}"),
    };
    if let Some(f) = after {
        h = commit(&r, &[h], &[("f", Some(f))], "after").await;
    }
    r.land(h, "main").await.unwrap();
    (r, line, o)
}

/// A copy of `o` onto the line, whose history is too long to read for a
/// copy of `o`: it replays. The ref still has `o`'s change, so the copy
/// comes out empty: an empty changeset lands, changing no file.
#[tokio::test]
async fn a_copy_too_far_to_scan_lands_empty_where_the_ref_has_the_change() {
    let (r, line, o) = too_long_to_scan(None).await;
    let before = head(&r).await;
    let m = pick(&r, o, line).await;
    let got = landed(r.land(m, "main").await.unwrap());
    let copy = r.get_changeset(got).await.unwrap();
    assert_eq!(copy.parents, vec![before]);
    assert!(copy.changes.is_empty(), "{:?}", copy.changes);
    assert_eq!(text(&r, got, "f").await.as_deref(), Some(A));
}

/// The same where the ref has reverted `o`: the replay brings the change
/// back, as for any member the land cannot tell is left out.
#[tokio::test]
async fn a_copy_too_far_to_scan_lands_where_the_ref_reverted_the_change() {
    let (r, line, o) = too_long_to_scan(Some(ONE)).await;
    let m = pick(&r, o, line).await;
    let got = landed(r.land(m, "main").await.unwrap());
    assert_eq!(text(&r, got, "f").await.as_deref(), Some(A));
}

/// And where the ref changed the same line since, it conflicts.
#[tokio::test]
async fn a_copy_too_far_to_scan_conflicts_where_the_ref_changed_the_line() {
    let (r, line, o) = too_long_to_scan(Some("B\n2\n3\n")).await;
    let m = pick(&r, o, line).await;
    match r.land(m, "main").await.unwrap() {
        LandResponse::Conflicts { conflicts, .. } => {
            assert_eq!(conflicts.len(), 1);
            assert_eq!(conflicts[0].path.as_str(), "f");
        }
        other => panic!("expected a conflict: {other:?}"),
    }
}

/// What one land of a long stack of copies costs the store: 200 server
/// copies, made onto a fork 2,000 changesets (every tenth a merge) below
/// their originals, all on main. Each member's parent side stops at the
/// fork. This guards against an ancestry search per changeset met, which
/// walked main down to the fork once per member below each member (about
/// 128,000 store calls here, and past the land's deadline at a fork 5,000
/// below), and against stepping down the stack again for every member
/// (about 41,000). It takes about 3,000; most are the head's side. The
/// squash rows of what the walks meet are read once for the land, not
/// again for each member (199 calls more here): the top member's walk
/// meets everything the others do.
#[tokio::test]
async fn a_long_stack_of_copies_forked_far_below_is_answered_within_budget() {
    use bytes::Bytes;
    use leep_core::{Changeset, FileChange, FileKind, RepoPath};
    use std::collections::BTreeMap;
    use std::sync::Arc;

    let blobs: Arc<dyn leep_core::BlobStore> = Arc::new(leep_core::memory::MemoryBlobStore::new());
    let meta: Arc<dyn leep_core::MetaStore> = Arc::new(leep_core::memory::MemoryMetaStore::new());
    let r = Repo::new(blobs.clone(), meta.clone());
    let mut files = Vec::new();
    for body in ["x\n", "y\n"] {
        let content = r
            .blobs()
            .put(Bytes::from_static(body.as_bytes()))
            .await
            .unwrap();
        files.push(FileChange::Modify {
            content,
            kind: FileKind::Regular,
            size: 2,
        });
    }
    let mut w = r.write_batch();
    let mut seq = 0u32;
    let mut cs = |parents: Vec<ChangesetId>, path: Option<String>| {
        seq += 1;
        let mut changes = BTreeMap::new();
        if let Some(p) = path {
            changes.insert(RepoPath::new(p).unwrap(), files[(seq % 2) as usize].clone());
        }
        Changeset {
            parents,
            author: "a".into(),
            timestamp: 1_600_000_000 + i64::from(seq),
            message: format!("c{seq}"),
            changes,
            extra: BTreeMap::new(),
        }
    };
    let base = w
        .create_changeset_with_rows(cs(vec![], Some("base".into())), vec![])
        .await
        .unwrap();
    let fork = w
        .create_changeset_with_rows(cs(vec![base], Some("f".into())), vec![])
        .await
        .unwrap();
    let mut tip = fork;
    for k in 0..2_000 {
        tip = if k % 10 == 9 {
            let side = w
                .create_changeset_with_rows(cs(vec![tip], Some(format!("s{}", k % 7))), vec![])
                .await
                .unwrap();
            w.create_changeset_with_rows(cs(vec![tip, side], None), vec![])
                .await
                .unwrap()
        } else {
            w.create_changeset_with_rows(cs(vec![tip], Some(format!("m{}", k % 5))), vec![])
                .await
                .unwrap()
        };
    }
    let mut originals = Vec::new();
    for i in 0..200 {
        tip = w
            .create_changeset_with_rows(cs(vec![tip], Some(format!("o/{i}"))), vec![])
            .await
            .unwrap();
        originals.push(tip);
    }
    w.flush().await.unwrap();
    r.land(tip, "main").await.unwrap();
    let mut s = fork;
    for &o in &originals {
        s = pick(&r, o, s).await;
    }

    let budget = leep_testkit::budget::Budget::new(blobs, meta);
    let cold = Repo::new(budget.clone(), budget.clone()).with_land_fast_path(false);
    budget.start();
    let got = landed(cold.land(s, "main").await.unwrap());
    let usage = budget.stop();
    let calls = usage.meta_calls();
    assert_eq!(got, tip, "every copy is left out");
    let looks = usage.kind_calls(SQUASH_LOOKS_KIND);
    let rows = usage.kind_calls(SQUASH_OF_KIND);
    assert!(
        looks <= 2 && rows <= 2,
        "{looks} squash-looks-v1 and {rows} squash-of-v1 reads: {:?}",
        usage.kinds
    );
    assert!(
        calls <= 3_500,
        "{calls} metadata calls: {:?} {:?}",
        usage.ops,
        usage.kinds
    );
}

async fn merged(r: &Repo, ours: ChangesetId, theirs: ChangesetId) -> ChangesetId {
    match r
        .merge(crate::tests::merge_req(ours, theirs))
        .await
        .unwrap()
    {
        leep_core::api::MergeResponse::Merged { id } => id,
        other => panic!("{other:?}"),
    }
}

/// Lands `m` on `main` from `r` (`warm`: the write map that saw main's
/// lands, so the fast path may take it) or from a new handle on the same
/// stores (cold: the slow path, where skips are decided); returns `f`.
async fn land_f(r: &Repo, m: ChangesetId, warm: bool) -> Option<String> {
    let cold;
    let r = if warm {
        r
    } else {
        cold = Repo::new(r.blobs().clone(), r.meta().clone());
        &cold
    };
    let got = landed(r.land(m, "main").await.unwrap());
    text(r, got, "f").await
}

/// `f` came into main by a merge (its second parent), main reverted it,
/// and a pick of `f` is made on the revert: the change applied again on
/// purpose. `above` puts more changesets on `f`'s branch above it, merged
/// with it.
async fn picked_after_a_merged_revert(above: usize, warm: bool) {
    let r = repo();
    let base = commit(&r, &[], &[("f", Some(ONE))], "base").await;
    r.land(base, "main").await.unwrap();
    let f = commit(&r, &[base], &[("f", Some(A))], "f").await;
    let mut side = f;
    for i in 0..above {
        side = commit(&r, &[side], &[("s", Some(&format!("{i}\n")))], "side").await;
    }
    let y = commit(&r, &[base], &[("y", Some("y\n"))], "y").await;
    r.land(y, "main").await.unwrap();
    let mg = merged(&r, y, side).await;
    r.land(mg, "main").await.unwrap();
    let undo = commit(&r, &[mg], &[("f", Some(ONE))], "revert f").await;
    r.land(undo, "main").await.unwrap();
    let m = pick(&r, f, undo).await;
    let z = commit(&r, &[undo], &[("z", Some("z\n"))], "z").await;
    r.land(z, "main").await.unwrap();
    assert_eq!(land_f(&r, m, warm).await.as_deref(), Some(A), "warm {warm}");
}

#[tokio::test]
async fn a_pick_of_a_change_merged_in_and_reverted_lands() {
    for warm in [false, true] {
        picked_after_a_merged_revert(0, warm).await;
    }
}

#[tokio::test]
async fn a_pick_of_a_change_merged_in_below_more_of_its_branch_lands() {
    for warm in [false, true] {
        picked_after_a_merged_revert(3, warm).await;
    }
}

/// `f` came into main by a merge; a branch on that merge reverts it and
/// picks it again: the stack's base is the merge.
#[tokio::test]
async fn a_pick_on_a_branch_from_the_merge_that_brought_the_change_lands() {
    for warm in [false, true] {
        let r = repo();
        let base = commit(&r, &[], &[("f", Some(ONE))], "base").await;
        r.land(base, "main").await.unwrap();
        let f = commit(&r, &[base], &[("f", Some(A))], "f").await;
        let y = commit(&r, &[base], &[("y", Some("y\n"))], "y").await;
        r.land(y, "main").await.unwrap();
        let mg = merged(&r, y, f).await;
        r.land(mg, "main").await.unwrap();
        let z = commit(&r, &[mg], &[("z", Some("z\n"))], "z").await;
        r.land(z, "main").await.unwrap();
        let undo = commit(&r, &[mg], &[("f", Some(ONE))], "revert f").await;
        let m = pick(&r, f, undo).await;
        assert_eq!(land_f(&r, m, warm).await.as_deref(), Some(A), "warm {warm}");
    }
}

/// The same with `f` brought in as a copy, the merge's second parent a
/// pick of `f` onto another branch.
#[tokio::test]
async fn a_pick_of_a_change_merged_in_as_a_copy_and_reverted_lands() {
    for warm in [false, true] {
        let r = repo();
        let base = commit(&r, &[], &[("f", Some(ONE))], "base").await;
        r.land(base, "main").await.unwrap();
        let f = commit(&r, &[base], &[("f", Some(A))], "f").await;
        let u = commit(&r, &[base], &[("u", Some("u\n"))], "u").await;
        let f2 = pick(&r, f, u).await;
        let y = commit(&r, &[base], &[("y", Some("y\n"))], "y").await;
        r.land(y, "main").await.unwrap();
        let mg = merged(&r, y, f2).await;
        r.land(mg, "main").await.unwrap();
        let undo = commit(&r, &[mg], &[("f", Some(ONE))], "revert f").await;
        r.land(undo, "main").await.unwrap();
        let m = pick(&r, f, undo).await;
        let z = commit(&r, &[undo], &[("z", Some("z\n"))], "z").await;
        r.land(z, "main").await.unwrap();
        assert_eq!(land_f(&r, m, warm).await.as_deref(), Some(A), "warm {warm}");
    }
}

/// A row on the origin's chain names a changeset that is not stored (a
/// middle copy swept with its row): the chain may go on past it, so the
/// parent's history is read whole and compared with the origin's author,
/// timestamp and message. `a`, which `x` was copied from, has them.
#[tokio::test]
async fn a_chain_ending_at_a_changeset_not_stored_is_answered_by_what_looks_like_it() {
    use crate::land_parent_scan::Holds;
    let r = repo();
    let base = commit(&r, &[], &[("f", Some(ONE))], "base").await;
    let a = commit(&r, &[base], &[("f", Some(A))], "a").await;
    let u = commit(&r, &[base], &[("u", Some("u\n"))], "u").await;
    let x = pick(&r, a, u).await;
    let gone = [7u8; 32];
    r.meta()
        .put_derived(
            crate::REBASED_ORIGIN_KIND,
            &x.0,
            bytes::Bytes::copy_from_slice(&gone),
        )
        .await
        .unwrap();
    let on_a = commit(&r, &[a], &[("g", Some("g\n"))], "on a").await;
    let mut line = u;
    for i in 0..crate::land::LANDED_COPY_SCAN {
        line = commit(&r, &[line], &[("n", Some(&format!("{i}\n")))], "line").await;
    }
    let lost = commit(&r, &[base], &[("l", Some("l\n"))], "lost").await;
    let above = commit(&r, &[lost], &[("l", Some("m\n"))], "above").await;
    r.meta()
        .delete_changesets(&[lost], &[crate::REBASED_ORIGIN_KIND])
        .await
        .unwrap();
    let r = Repo::new(r.blobs().clone(), r.meta().clone());
    for (parent, want) in [
        (base, Holds::No),
        (u, Holds::No),
        (a, Holds::Yes),
        (on_a, Holds::Yes),
        (line, Holds::Unknown),
        (above, Holds::Unknown),
    ] {
        let got = r
            .parent_holds(
                x,
                parent,
                None,
                &mut Default::default(),
                &mut Default::default(),
            )
            .await
            .unwrap();
        assert_eq!(got, want, "parent {parent}");
    }
}

/// The chain's last link is a changeset that claims an origin but has no
/// server row for it: the claim proves nothing, and nothing says there is
/// no original behind it either, so the same holds. A commit that only
/// looks like it counts too: that member replays.
#[tokio::test]
async fn a_chain_ending_at_a_claim_without_a_row_is_answered_by_what_looks_like_it() {
    use crate::land_parent_scan::Holds;
    let r = repo();
    let base = commit(&r, &[], &[("f", Some(ONE))], "base").await;
    let a = commit(&r, &[base], &[("f", Some(A))], "a").await;
    let mut claim = r.get_changeset(a).await.unwrap();
    claim.message = "resolved".into();
    claim.extra.insert(
        leep_core::changeset::EXTRA_REBASED_FROM.into(),
        base.to_string(),
    );
    let c = r.create_changeset(claim).await.unwrap();
    let u = commit(&r, &[base], &[("u", Some("u\n"))], "u").await;
    let x = pick(&r, c, u).await;
    assert_eq!(r.rebased_origin(x).await.unwrap(), Some(c));
    let alike = commit(&r, &[base], &[("h", Some("h\n"))], "resolved").await;
    for (parent, want) in [
        (base, Holds::No),
        (a, Holds::No),
        (c, Holds::Yes),
        (alike, Holds::Yes),
    ] {
        let got = r
            .parent_holds(
                x,
                parent,
                None,
                &mut Default::default(),
                &mut Default::default(),
            )
            .await
            .unwrap();
        assert_eq!(got, want, "parent {parent}");
    }
}

/// The origin itself claims to be a copy but has no row (as a copy made
/// by a server older than the rows): what it was copied from is unknown,
/// and here is its own ancestor, `w` picked again onto `w`'s revert. The
/// branch on that revert holds `w`, so the pick replays.
#[tokio::test]
async fn an_origin_claiming_without_a_row_is_answered_by_what_looks_like_it() {
    use crate::land_parent_scan::Holds;
    let r = repo();
    let base = commit(&r, &[], &[("f", Some(ONE))], "base").await;
    let w = commit(&r, &[base], &[("f", Some(A))], "w").await;
    let undo = commit(&r, &[w], &[("f", Some(ONE))], "revert w").await;
    let mut old = r.get_changeset(w).await.unwrap();
    old.parents = vec![undo];
    old.extra.insert(
        leep_core::changeset::EXTRA_REBASED_FROM.into(),
        w.to_string(),
    );
    let o = r.create_changeset(old).await.unwrap();
    assert_eq!(r.rebased_origin(o).await.unwrap(), None);
    let p = commit(&r, &[undo], &[("p", Some("p\n"))], "p").await;
    let q = commit(&r, &[base], &[("q", Some("q\n"))], "q").await;
    for (parent, want) in [(p, Holds::Yes), (q, Holds::No)] {
        let got = r
            .parent_holds(
                o,
                parent,
                Some(parent),
                &mut Default::default(),
                &mut Default::default(),
            )
            .await
            .unwrap();
        assert_eq!(got, want, "parent {parent}");
    }
}

/// Small random histories with merges, reverts, picks (of copies too),
/// copies that only claim their origin (as from a server older than the
/// rows), squashes (ADR 0129, of squashes too), lands as copies and
/// stacks: [`Repo::parent_holds`] must agree with a reference that reads
/// the parent's whole history and what its squashes hold, and follows
/// every changeset's rows and those claims. Then some middle copies and
/// originals no changeset sits on are swept with their rows, and the same
/// questions asked of a cold repo must get the answers from before. A
/// `Yes` where the reference says no is allowed only where the parent's
/// history has a changeset with the origin's author, timestamp and
/// message; a `No` where it says yes never. The histories are far below
/// the scan's caps and hold no damaged row, so it must never answer
/// unknown, but after the sweep where a squash without a looks row (one in
/// three is made so, as before ADR 0138) holds a swept changeset. `LEEP_PARENT_SCAN_SEEDS=N` runs N histories (default 12);
/// `LEEP_PARENT_SCAN_SEED=S` reruns one.
#[tokio::test]
async fn parent_holds_agrees_with_reading_the_whole_history() {
    let seeds: Vec<u64> = match std::env::var("LEEP_PARENT_SCAN_SEED") {
        Ok(s) => vec![s.parse().unwrap()],
        Err(_) => {
            let n = std::env::var("LEEP_PARENT_SCAN_SEEDS")
                .ok()
                .map_or(12, |v| v.parse().unwrap());
            (1..=n).collect()
        }
    };
    let mut seen = Seen::default();
    for seed in &seeds {
        random_history_agrees(*seed, &mut seen).await;
    }
    // What the histories hold, so a generator that stopped making one
    // kind is noticed (one seed alone need not hold all).
    if seeds.len() > 1 {
        assert!(
            seen.yes > 0
                && seen.no > 0
                && seen.merged_original > 0
                && seen.reverts > 0
                && seen.copies_of_copies > 0
                && seen.with_fork > 0
                && seen.claims > 0
                && seen.origin_claims > 0
                && seen.swept_middles > 0
                && seen.swept_firsts > 0
                && seen.through_sweep > 0
                && seen.yes_after_sweep > 0
                && seen.squashes > 0
                && seen.squash_of_squash > 0
                && seen.yes_through_squash > 0
                && seen.swept_held_with_looks > 0
                && seen.swept_held_without_looks > 0,
            "{seen:?}"
        );
    }
    eprintln!("{seen:?}");
}

/// Counts over the histories of [`random_history_agrees`].
#[derive(Debug, Default)]
struct Seen {
    yes: usize,
    no: usize,
    /// Merges whose other parent is an original some copy names.
    merged_original: usize,
    /// Edits that set `f` back to what it was before its parent's edit.
    reverts: usize,
    copies_of_copies: usize,
    with_fork: usize,
    /// Copies that only claim their origin.
    claims: usize,
    /// Questions whose origin is such a copy.
    origin_claims: usize,
    swept_middles: usize,
    swept_firsts: usize,
    /// Questions after the sweep whose answer depends on a swept
    /// changeset: on the origin's chain, or between a changeset of the
    /// parent's history and one of that chain.
    through_sweep: usize,
    yes_after_sweep: usize,
    /// Yes where the reference says no, from a changeset only alike.
    alike: usize,
    squashes: usize,
    /// Squashes holding a squash.
    squash_of_squash: usize,
    /// Questions whose answer is yes only through what a squash holds.
    yes_through_squash: usize,
    /// Unknown after the sweep: a squash without a looks row holds a
    /// swept changeset.
    unknown_swept_held: usize,
    /// Questions after the sweep where such a squash is in the parent's
    /// history or held by one there.
    swept_held_without_looks: usize,
    /// As that, a squash with its looks row: the answer must be certain.
    swept_held_with_looks: usize,
}

struct Rng(u64);

impl Rng {
    fn below(&mut self, n: usize) -> usize {
        self.0 ^= self.0 << 13;
        self.0 ^= self.0 >> 7;
        self.0 ^= self.0 << 17;
        (self.0 % n as u64) as usize
    }
}

async fn random_history_agrees(seed: u64, seen: &mut Seen) {
    use crate::land_parent_scan::{look, Holds};
    use std::collections::{HashMap, HashSet};

    let r = repo();
    let mut g = Rng(seed.wrapping_mul(0x9e37_79b9_7f4a_7c15) | 1);
    let base = commit(&r, &[], &[("f", Some(ONE))], "base").await;
    r.land(base, "main").await.unwrap();
    let mut nodes = vec![base];
    // Copies made without a row: each one's claimed origin.
    let mut claimed: HashMap<ChangesetId, ChangesetId> = HashMap::new();
    let mut n = 0;
    while nodes.len() < 40 {
        n += 1;
        let at = nodes[g.below(nodes.len())];
        let tip = *nodes.last().unwrap();
        let made = match g.below(9) {
            // A commit, often on the newest (a stack).
            0 | 1 => {
                let on = if g.below(2) == 0 { tip } else { at };
                let file = format!("p{n}");
                Some(commit(&r, &[on], &[(file.as_str(), Some("x\n"))], &format!("c{n}")).await)
            }
            // An edit of `f`; two times in three, where `at` changed it,
            // a revert of that change.
            2 => {
                let was = text(&r, at, "f").await;
                let parents = r.get_changeset(at).await.unwrap().parents;
                let before = match parents.first() {
                    Some(&pp) => text(&r, pp, "f").await,
                    None => None,
                };
                let body = match &before {
                    Some(b) if before != was && g.below(3) > 0 => {
                        seen.reverts += 1;
                        b.clone()
                    }
                    _ if was.as_deref() == Some(ONE) => A.to_string(),
                    _ => ONE.to_string(),
                };
                let file = [("f", Some(body.as_str()))];
                Some(commit(&r, &[at], &file, &format!("r{n}")).await)
            }
            // Merges told apart by message, so few changesets look alike.
            3 => {
                let other = nodes[g.below(nodes.len())];
                let mut req = crate::tests::merge_req(at, other);
                req.message = format!("m{n}");
                match r.merge(req).await {
                    Ok(leep_core::api::MergeResponse::Merged { id }) => Some(id),
                    _ => None,
                }
            }
            4 | 5 => {
                let onto = nodes[g.below(nodes.len())];
                match r.rebase(at, onto).await {
                    Ok(RebaseResponse::Rebased { id }) => Some(id),
                    _ => None,
                }
            }
            // A copy as an older server made it: the claim and no row,
            // onto any changeset, the original's own descendants too.
            6 => {
                let mut copy = r.get_changeset(at).await.unwrap();
                if copy.parents.len() == 1 {
                    copy.parents = vec![nodes[g.below(nodes.len())]];
                    copy.extra.insert(
                        leep_core::changeset::EXTRA_REBASED_FROM.into(),
                        at.to_string(),
                    );
                    match r.create_changeset(copy).await {
                        Ok(id) if !nodes.contains(&id) => {
                            claimed.insert(id, at);
                            seen.claims += 1;
                            Some(id)
                        }
                        _ => None,
                    }
                } else {
                    None
                }
            }
            // A squash of `at` on one of its first-parent ancestors, as
            // `leep land --squash` makes it, told apart by message.
            7 => {
                let mut on = at;
                for _ in 0..=g.below(3) {
                    match r.get_changeset(on).await.unwrap().parents.first() {
                        Some(&p) => on = p,
                        None => break,
                    }
                }
                if on == at {
                    None
                } else {
                    let cs =
                        crate::squash_skip_tests::squash_cs(&r, on, at, &format!("s{n}")).await;
                    match r.create_squash(cs, at, None).await {
                        Ok((id, Some(_))) => {
                            seen.squashes += 1;
                            if g.below(3) == 0 {
                                r.meta()
                                    .delete_derived_keys(&[SQUASH_LOOKS_KIND], &[id.0])
                                    .await
                                    .unwrap();
                            }
                            Some(id)
                        }
                        _ => None,
                    }
                }
            }
            _ => match r.land(at, "main").await {
                Ok(LandResponse::Landed { landed, .. }) => Some(landed),
                _ => None,
            },
        };
        if let Some(id) = made {
            if !nodes.contains(&id) {
                nodes.push(id);
            }
        }
        assert!(n < 2_000, "seed {seed}: the history does not grow");
    }

    // The reference: every history, and the chain of every changeset in
    // them, by rows and claims (a land of a stack made copies not in
    // `nodes`).
    let mut history: HashMap<ChangesetId, HashSet<ChangesetId>> = HashMap::new();
    let mut parents_of: HashMap<ChangesetId, Vec<ChangesetId>> = HashMap::new();
    for &id in &nodes {
        let mut seen = HashSet::from([id]);
        let mut next = vec![id];
        while let Some(x) = next.pop() {
            let ps = r.get_changeset(x).await.unwrap().parents;
            for &p in &ps {
                if seen.insert(p) {
                    next.push(p);
                }
            }
            parents_of.insert(x, ps);
        }
        history.insert(id, seen);
    }
    let all: HashSet<ChangesetId> = history.values().flatten().copied().collect();
    let mut link: HashMap<ChangesetId, ChangesetId> = claimed.clone();
    for &id in &all {
        if let Some(o) = r.rebased_origin(id).await.unwrap() {
            link.insert(id, o);
        }
    }
    let mut chain: HashMap<ChangesetId, Vec<ChangesetId>> = HashMap::new();
    for &id in &all {
        let mut c = vec![id];
        while let Some(&o) = link.get(c.last().unwrap()) {
            if c.contains(&o) {
                break;
            }
            c.push(o);
        }
        chain.insert(id, c);
    }
    let chain_of = |id: &ChangesetId| chain[id].clone();
    // What each squash holds, and every changeset a history holds: its own
    // and what its squashes hold, to any depth.
    let mut rows: HashMap<ChangesetId, Vec<ChangesetId>> = HashMap::new();
    let mut has_looks: HashSet<ChangesetId> = HashSet::new();
    for &id in &all {
        if let Some(row) = r.squash_of(id).await.unwrap() {
            if row.holds.iter().any(|h| rows.contains_key(h)) {
                seen.squash_of_squash += 1;
            }
            if r.squash_looks(id, &row).await.unwrap().is_some() {
                has_looks.insert(id);
            }
            rows.insert(id, row.holds);
        }
    }
    let mut held: HashMap<ChangesetId, HashSet<ChangesetId>> = HashMap::new();
    for &id in &nodes {
        let mut out = HashSet::new();
        let mut next: Vec<ChangesetId> = history[&id].iter().copied().collect();
        while let Some(x) = next.pop() {
            for &h in rows.get(&x).into_iter().flatten() {
                if !history[&id].contains(&h) && out.insert(h) {
                    next.push(h);
                }
            }
        }
        held.insert(id, out);
    }
    let named: HashSet<ChangesetId> = link.values().copied().collect();
    for c in chain.values() {
        if c.len() > 2 {
            seen.copies_of_copies += 1;
        }
    }
    for &id in &nodes {
        let parents = &parents_of[&id];
        if parents.len() > 1 && named.contains(&parents[1]) && chain_of(&parents[1]).len() == 1 {
            seen.merged_original += 1;
        }
    }
    let mut looks = HashMap::new();
    for &id in &all {
        looks.insert(id, look(&r.get_changeset(id).await.unwrap()));
    }
    // The questions, each with what the reference says.
    let mut asked = Vec::new();
    for _ in 0..60 {
        let o = nodes[g.below(nodes.len())];
        let parent = nodes[g.below(nodes.len())];
        let k: HashSet<ChangesetId> = chain_of(&o).into_iter().collect();
        let has = |y: &ChangesetId| chain_of(y).iter().any(|c| k.contains(c));
        let own = history[&parent].iter().any(has);
        let want = own || held[&parent].iter().any(has);
        if want && !own {
            seen.yes_through_squash += 1;
        }
        // The stack's base: some first-parent ancestor of `parent`, or none.
        let mut fork = parent;
        for _ in 0..g.below(4) {
            match parents_of[&fork].first() {
                Some(&p) => fork = p,
                None => break,
            }
        }
        let fork = (g.below(3) > 0).then_some(fork);
        if fork.is_some() {
            seen.with_fork += 1;
        }
        if claimed.contains_key(&o) {
            seen.origin_claims += 1;
        }
        asked.push((o, parent, fork, want));
    }
    let check = |got: Holds,
                 (o, parent, fork, want): (ChangesetId, ChangesetId, _, bool),
                 when: &str,
                 unsure: bool| {
        let alike = history[&parent]
            .iter()
            .chain(&held[&parent])
            .any(|y| looks[y] == looks[&o]);
        let fine = match got {
            Holds::Yes => want || alike,
            Holds::No => !want,
            Holds::Unknown => unsure,
        };
        assert!(
            fine,
            "seed {seed}, {when}: o {o}, parent {parent}, fork {fork:?}: {got:?}, want {want}"
        );
        got == Holds::Yes && !want
    };
    for &q in &asked {
        let (o, parent, fork, want) = q;
        let got = r
            .parent_holds(
                o,
                parent,
                fork,
                &mut crate::land_damaged_origin::Origins::default(),
                &mut Default::default(),
            )
            .await
            .unwrap();
        if want {
            seen.yes += 1;
        } else {
            seen.no += 1;
        }
        if check(got, q, "kept", false) {
            seen.alike += 1;
        }
    }

    // Sweep, with their rows, some changesets that rows or claims name
    // and that no changeset sits on, and that are not on main.
    let mut on_main = HashSet::new();
    let mut next = vec![head(&r).await];
    while let Some(x) = next.pop() {
        if on_main.insert(x) {
            next.extend(parents_of.get(&x).cloned().unwrap_or_default());
        }
    }
    let sat_on: HashSet<ChangesetId> = parents_of.values().flatten().copied().collect();
    let mut swept = Vec::new();
    // And what squashes hold: a review ref's changesets, swept once the
    // ref is deleted after its squash landed.
    let squashed: HashSet<ChangesetId> = rows.values().flatten().copied().collect();
    let mut candidates: Vec<ChangesetId> = named
        .union(&squashed)
        .filter(|x| all.contains(x) && !sat_on.contains(x) && !on_main.contains(x))
        .copied()
        .collect();
    candidates.sort_by_key(|x| x.0 .0);
    for x in candidates {
        if g.below(3) > 0 {
            if link.contains_key(&x) {
                seen.swept_middles += 1;
            } else {
                seen.swept_firsts += 1;
            }
            swept.push(x);
        }
    }
    if swept.is_empty() {
        return;
    }
    r.meta()
        .delete_changesets(
            &swept,
            &[
                crate::REBASED_ORIGIN_KIND,
                SQUASH_OF_KIND,
                SQUASH_LOOKS_KIND,
            ],
        )
        .await
        .unwrap();
    let gone: HashSet<ChangesetId> = swept.into_iter().collect();
    let cold = Repo::new(r.blobs().clone(), r.meta().clone());
    let mut origins = crate::land_damaged_origin::Origins::default();
    let mut looks_kept = crate::land_parent_scan::Looks::default();
    for &q in &asked {
        let (o, parent, fork, want) = q;
        if gone.contains(&o) || gone.contains(&parent) {
            continue;
        }
        if chain_of(&o).iter().any(|c| gone.contains(c))
            || history[&parent]
                .iter()
                .any(|y| chain_of(y).iter().any(|c| gone.contains(c)))
        {
            seen.through_sweep += 1;
        }
        if want {
            seen.yes_after_sweep += 1;
        }
        // One land's maps, carried from question to question.
        let got = cold
            .parent_holds(o, parent, fork, &mut origins, &mut looks_kept)
            .await
            .unwrap();
        // Only a squash without a looks row leaves a swept changeset it
        // holds uncompared.
        let unsure = history[&parent].iter().chain(&held[&parent]).any(|y| {
            !has_looks.contains(y)
                && rows
                    .get(y)
                    .is_some_and(|h| h.iter().any(|x| gone.contains(x)))
        });
        if unsure {
            seen.swept_held_without_looks += 1;
        }
        if history[&parent].iter().chain(&held[&parent]).any(|y| {
            has_looks.contains(y)
                && rows
                    .get(y)
                    .is_some_and(|h| h.iter().any(|x| gone.contains(x)))
        }) {
            seen.swept_held_with_looks += 1;
        }
        if got == Holds::Unknown {
            seen.unknown_swept_held += 1;
        }
        if check(got, q, "swept", unsure) {
            seen.alike += 1;
        }
    }
}

/// Main holds `o`, the land's copy of `x` (a review ref's changeset), and
/// `after` then sets `f` (`None`: leaves it). A branch on `base` picks
/// `o`. With `swept`, `x` is then swept with its row, as after its review
/// ref is deleted. Returns the repo (a new handle, cold) and the pick.
async fn pick_of_a_landed_copy(after: Option<&str>, swept: bool) -> (Repo, ChangesetId) {
    let r = repo();
    let base = commit(&r, &[], &[("f", Some(ONE))], "base").await;
    r.land(base, "main").await.unwrap();
    let y = commit(&r, &[base], &[("y", Some("y\n"))], "y").await;
    r.land(y, "main").await.unwrap();
    let x = commit(&r, &[base], &[("f", Some(A))], "x").await;
    let o = landed(r.land(x, "main").await.unwrap());
    assert_eq!(r.rebased_origin(o).await.unwrap(), Some(x));
    if let Some(f) = after {
        let c = commit(&r, &[o], &[("f", Some(f))], "after").await;
        r.land(c, "main").await.unwrap();
    }
    let z = commit(&r, &[head(&r).await], &[("z", Some("z\n"))], "z").await;
    r.land(z, "main").await.unwrap();
    let b = commit(&r, &[base], &[("b", Some("b\n"))], "b").await;
    let m = pick(&r, o, b).await;
    if swept {
        r.meta()
            .delete_changesets(&[x], &[crate::REBASED_ORIGIN_KIND])
            .await
            .unwrap();
    }
    (Repo::new(r.blobs().clone(), r.meta().clone()), m)
}

/// With `x` swept, the chain of `o` ends at a changeset not stored; the
/// branch's history is read whole, and nothing in it has `o`'s author,
/// timestamp and message, so the pick is left out as when `x` is kept.
#[tokio::test]
async fn a_pick_of_a_copy_whose_original_was_swept_is_left_out_where_main_has_it() {
    for swept in [false, true] {
        let (r, m) = pick_of_a_landed_copy(None, swept).await;
        let got = landed(r.land(m, "main").await.unwrap());
        let b = r.get_changeset(m).await.unwrap().parents[0];
        assert_eq!(
            r.rebased_origin(got).await.unwrap(),
            Some(b),
            "swept {swept}"
        );
    }
}

/// Where main reverted the change, the revert stands, swept or kept.
#[tokio::test]
async fn a_pick_of_a_copy_whose_original_was_swept_leaves_a_revert_standing() {
    for swept in [false, true] {
        let (r, m) = pick_of_a_landed_copy(Some(ONE), swept).await;
        let got = landed(r.land(m, "main").await.unwrap());
        assert_eq!(
            text(&r, got, "f").await.as_deref(),
            Some(ONE),
            "swept {swept}"
        );
    }
}

/// Where main changed the lines since, main's lines stand, swept or kept.
#[tokio::test]
async fn a_pick_of_a_copy_whose_original_was_swept_leaves_mains_later_change() {
    for swept in [false, true] {
        let (r, m) = pick_of_a_landed_copy(Some("B\n2\n3\n"), swept).await;
        let got = landed(r.land(m, "main").await.unwrap());
        assert_eq!(
            text(&r, got, "f").await.as_deref(),
            Some("B\n2\n3\n"),
            "swept {swept}"
        );
    }
}

/// A branch that picked `o`, reverted it, then picked `o` again: the
/// change applied again on purpose comes back on a main that reverted it,
/// swept or kept. With `x` swept the first pick is found by its author,
/// timestamp and message.
#[tokio::test]
async fn a_pick_again_after_the_branch_reverted_it_lands_when_the_original_was_swept() {
    for swept in [false, true] {
        let (r, m) = pick_of_a_landed_copy(Some(ONE), false).await;
        let o = r.rebased_origin(m).await.unwrap().unwrap();
        let x = r.rebased_origin(o).await.unwrap().unwrap();
        let b = r.get_changeset(m).await.unwrap().parents[0];
        let had = pick(&r, o, b).await;
        let undo = commit(&r, &[had], &[("f", Some(ONE))], "revert on the branch").await;
        let again = pick(&r, o, undo).await;
        if swept {
            r.meta()
                .delete_changesets(&[x], &[crate::REBASED_ORIGIN_KIND])
                .await
                .unwrap();
        }
        let r = Repo::new(r.blobs().clone(), r.meta().clone());
        let got = landed(r.land(again, "main").await.unwrap());
        assert_eq!(
            text(&r, got, "f").await.as_deref(),
            Some(A),
            "swept {swept}"
        );
    }
}
