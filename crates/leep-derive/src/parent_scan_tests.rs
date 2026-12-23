//! The parent's side of the land's skip rule (`land_parent_scan`): a copy
//! of a changeset the head has is left out unless its own parent holds the
//! change, through the copy's origin, what that was copied from, or a
//! server copy of any of them.

use leep_core::api::{LandResponse, RebaseResponse};
use leep_core::ChangesetId;

use crate::tests::{commit, repo, text};
use crate::Repo;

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
/// (about 41,000). It takes about 3,000; most are the head's side.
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
    assert!(
        calls <= 3_500,
        "{calls} metadata calls: {:?} {:?}",
        usage.ops,
        usage.kinds
    );
}
