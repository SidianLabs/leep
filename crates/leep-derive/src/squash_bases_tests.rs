//! Merge bases that count what squashes hold (ADR 0129): the cases the
//! ADR lists under "Before this is accepted". Each store has the
//! `squash-held-complete-v1` marker set first, as `index-squash-holds`
//! sets it; without it no squash row counts.

use std::collections::BTreeMap;

use leep_core::api::{LandResponse, MergeResponse};
use leep_core::{Changeset, ChangesetId, FileChange};

use crate::tests::{commit, merge_req, repo, text};
use crate::Repo;

/// What `leep land --squash` makes: `tip`'s tree on `parent`, with the
/// claim that it squashes `tip`.
async fn squash(r: &Repo, parent: ChangesetId, tip: ChangesetId) -> ChangesetId {
    let cs = squash_cs(r, parent, tip).await;
    let (id, row) = r.create_squash(cs, tip, None).await.unwrap();
    assert!(row.is_some(), "the claim is kept");
    id
}

/// The same changeset, stored without a claim, as an old client makes it.
async fn unclaimed(r: &Repo, parent: ChangesetId, tip: ChangesetId) -> ChangesetId {
    let cs = squash_cs(r, parent, tip).await;
    r.create_changeset(cs).await.unwrap()
}

async fn squash_cs(r: &Repo, parent: ChangesetId, tip: ChangesetId) -> Changeset {
    let (from, to) = (
        r.root_tree(parent).await.unwrap(),
        r.root_tree(tip).await.unwrap(),
    );
    let mut changes = BTreeMap::new();
    // Both trees may be unstored: read them as the changesets' own.
    let ids = [parent, tip];
    let diff = Repo::under(&ids, r.diff_trees(from, to, "")).await.unwrap();
    for e in diff {
        let ch = match e.new {
            Some(f) => FileChange::Modify {
                content: f.content,
                kind: f.kind,
                size: f.size,
            },
            None => FileChange::Delete,
        };
        changes.insert(e.path, ch);
    }
    Changeset {
        parents: vec![parent],
        author: "squasher".into(),
        timestamp: 1,
        message: "squash".into(),
        changes,
        extra: BTreeMap::new(),
    }
}

/// The merge Leep makes, or the paths it conflicts in.
async fn merged(r: &Repo, ours: ChangesetId, theirs: ChangesetId) -> Result<ChangesetId, String> {
    match r.merge(merge_req(ours, theirs)).await.unwrap() {
        MergeResponse::Merged { id } => Ok(id),
        MergeResponse::Conflicts { conflicts, .. } => Err(conflicts
            .iter()
            .map(|c| c.path.to_string())
            .collect::<Vec<_>>()
            .join(", ")),
    }
}

async fn landed(r: &Repo, id: ChangesetId) -> ChangesetId {
    match r.land(id, "main").await.unwrap() {
        LandResponse::Landed { landed, .. } => landed,
        other => panic!("{other:?}"),
    }
}

/// A trunk `base`, and a review ref `t1` -> `t2` on it that both edit `f`.
struct World {
    r: Repo,
    base: ChangesetId,
    t1: ChangesetId,
    t2: ChangesetId,
}

/// A new process over `r`'s stores: nothing cached, as after a restart.
fn cold(r: &Repo) -> Repo {
    Repo::new(r.blobs().clone(), r.meta().clone())
}

/// A store whose merges count squash rows.
async fn counting() -> Repo {
    let r = repo();
    r.index_squash_holds().await.unwrap();
    r
}

async fn world() -> World {
    let r = counting().await;
    let base = commit(&r, &[], &[("f", Some("0\n")), ("a", Some("a\n"))], "base").await;
    r.meta().cas_ref("main", None, Some(base)).await.unwrap();
    let t1 = commit(&r, &[base], &[("f", Some("1\n"))], "t1").await;
    let t2 = commit(&r, &[t1], &[("f", Some("2\n")), ("g", Some("g\n"))], "t2").await;
    World { r, base, t1, t2 }
}

#[tokio::test]
async fn a_branch_stacked_on_a_squashed_tip_merges_against_the_tip() {
    let w = world().await;
    let s = squash(&w.r, w.base, w.t2).await;
    let stacked = commit(&w.r, &[w.t2], &[("f", Some("3\n"))], "stacked").await;
    assert_eq!(w.r.merge_bases(stacked, s).await.unwrap(), vec![w.t2]);
    assert_eq!(w.r.merge_bases(s, stacked).await.unwrap(), vec![w.t2]);
    let m = merged(&w.r, stacked, s).await.unwrap();
    assert_eq!(text(&w.r, m, "f").await.as_deref(), Some("3\n"));

    // The same squash without its row is the fault the row fixes.
    let old = world().await;
    let s = unclaimed(&old.r, old.base, old.t2).await;
    let stacked = commit(&old.r, &[old.t2], &[("f", Some("3\n"))], "stacked").await;
    assert_eq!(old.r.merge_bases(stacked, s).await.unwrap(), vec![old.base]);
    assert_eq!(merged(&old.r, stacked, s).await, Err("f".to_string()));
}

#[tokio::test]
async fn a_branch_on_an_earlier_tip_merges_against_that_tip() {
    let w = world().await;
    let s = squash(&w.r, w.base, w.t2).await;
    let early = commit(&w.r, &[w.t1], &[("h", Some("h\n"))], "early").await;
    assert_eq!(w.r.merge_bases(early, s).await.unwrap(), vec![w.t1]);
    let m = merged(&w.r, early, s).await.unwrap();
    assert_eq!(text(&w.r, m, "f").await.as_deref(), Some("2\n"));
    assert_eq!(text(&w.r, m, "h").await.as_deref(), Some("h\n"));
}

/// The land rebases the squash over someone else's change. The stacked
/// branch merges against the tip, never the landed copy, whose tree holds
/// the other change too and would make the branch seem to delete it.
#[tokio::test]
async fn a_squash_the_server_rebased_keeps_what_others_landed() {
    let w = world().await;
    let other = commit(&w.r, &[w.base], &[("o", Some("o\n"))], "other").await;
    assert_eq!(landed(&w.r, other).await, other);
    let s = squash(&w.r, w.base, w.t2).await;
    let copy = landed(&w.r, s).await;
    assert_ne!(copy, s, "main moved, so the land rebased");
    let stacked = commit(&w.r, &[w.t2], &[("f", Some("3\n"))], "stacked").await;
    let bases = w.r.merge_bases(stacked, copy).await.unwrap();
    assert_eq!(bases, vec![w.t2]);
    let m = merged(&w.r, stacked, copy).await.unwrap();
    assert_eq!(text(&w.r, m, "f").await.as_deref(), Some("3\n"));
    assert_eq!(text(&w.r, m, "o").await.as_deref(), Some("o\n"));
    assert_eq!(text(&w.r, m, "g").await.as_deref(), Some("g\n"));
}

/// As in git after a real merge: the trunk undid the squash, so the
/// stacked branch takes the undoing where it did not touch the files.
#[tokio::test]
async fn a_reverted_squash_is_taken_without_a_conflict() {
    let w = world().await;
    let s = squash(&w.r, w.base, w.t2).await;
    let revert = commit(&w.r, &[s], &[("f", Some("0\n")), ("g", None)], "revert").await;
    let stacked = commit(&w.r, &[w.t2], &[("h", Some("h\n"))], "stacked").await;
    let m = merged(&w.r, stacked, revert).await.unwrap();
    assert_eq!(text(&w.r, m, "f").await.as_deref(), Some("0\n"));
    assert_eq!(text(&w.r, m, "g").await, None);
    assert_eq!(text(&w.r, m, "h").await.as_deref(), Some("h\n"));
}

/// The bases come from the rows alone: with the tip collected, and with
/// another squash of it collected, which leaves its entry in `t1`'s
/// `squash-held-v1` row (and, from a sweep older than the row's kind, its
/// own `squash-of-v1` row), a branch on an earlier tip still merges against
/// that one, on a new process too. The branch is newer than the tip, so the
/// ancestry test of the collected tip gets past the generations.
#[tokio::test]
async fn a_collected_tip_changes_nothing() {
    let w = world().await;
    let s = squash(&w.r, w.base, w.t2).await;
    let mut cs = squash_cs(&w.r, w.base, w.t2).await;
    cs.message = "an abandoned squash".into();
    let (gone, gone_row) = w.r.create_squash(cs, w.t2, None).await.unwrap();
    let mut early = w.t1;
    for i in 0..3 {
        early = commit(&w.r, &[early], &[("h", Some(&format!("{i}\n")))], "early").await;
    }
    let before = w.r.merge_bases(early, s).await.unwrap();
    assert_eq!(before, vec![w.t1]);
    w.r.meta()
        .delete_changesets(&[w.t2, gone], crate::gc_unreachable::PER_CHANGESET_KINDS)
        .await
        .unwrap();
    assert!(w.r.meta().get_changeset(&w.t2).await.unwrap().is_none());
    assert!(w.r.squash_of(gone).await.unwrap().is_none());
    let held =
        w.r.meta()
            .get_derived(leep_core::squash_of::SQUASH_HELD_KIND, &w.t1.0)
            .await
            .unwrap()
            .unwrap();
    let held = leep_core::squash_of::SquashHeld::decode(&held).unwrap();
    assert!(held.squashes.contains(&gone), "the stale entry stays");
    for r in [&w.r, &cold(&w.r)] {
        assert_eq!(r.merge_bases(early, s).await.unwrap(), before);
        assert_eq!(r.merge_bases(s, early).await.unwrap(), before);
    }
    // As an old sweep leaves it: the row of the collected squash.
    w.r.meta()
        .put_derived(
            leep_core::squash_of::SQUASH_OF_KIND,
            &gone.0,
            bytes::Bytes::from(gone_row.unwrap().encode()),
        )
        .await
        .unwrap();
    assert_eq!(cold(&w.r).merge_bases(early, s).await.unwrap(), before);
    merged(&cold(&w.r), early, s).await.unwrap();
}

/// A squash that is not stored counts for nothing, though both its rows
/// are there and name a changeset one side holds.
#[tokio::test]
async fn a_squash_that_is_not_stored_counts_for_nothing() {
    let w = world().await;
    let r = &w.r;
    let on_t1 = commit(r, &[w.t1], &[("n", Some("n\n"))], "on t1").await;
    let trunk = commit(r, &[w.base], &[("m", Some("m\n"))], "trunk").await;
    let never = ChangesetId(leep_core::Hash([7; 32]));
    let row = leep_core::squash_of::SquashOf {
        tip: w.t1,
        holds: vec![w.t1],
    };
    r.meta()
        .put_derived(
            leep_core::squash_of::SQUASH_OF_KIND,
            &never.0,
            bytes::Bytes::from(row.encode()),
        )
        .await
        .unwrap();
    r.append_one(never, w.t1, None).await.unwrap();
    for r in [r, &cold(r)] {
        assert_eq!(r.merge_bases(on_t1, trunk).await.unwrap(), vec![w.base]);
        assert_eq!(r.merge_bases(trunk, on_t1).await.unwrap(), vec![w.base]);
    }
}

/// Each side merged the other's starting point, and one side took the
/// review ref's tip where the other took its squash: two bases, the tip
/// and the other change, neither behind the other, and the merge holds
/// both sides' work.
#[tokio::test]
async fn a_criss_cross_counts_the_squash() {
    let w = world().await;
    let r = &w.r;
    let s = squash(r, w.base, w.t2).await;
    let q = commit(r, &[w.base], &[("q", Some("q\n"))], "q").await;
    // A merge's changes are against its first parent: each takes `q`.
    let a = commit(r, &[w.t2, q], &[("q", Some("q\n"))], "a").await;
    let b = commit(r, &[s, q], &[("q", Some("q\n"))], "b").await;
    let a2 = commit(r, &[a], &[("x", Some("a\n"))], "a2").await;
    let b2 = commit(r, &[b], &[("y", Some("b\n"))], "b2").await;
    let mut want = vec![w.t2, q];
    want.sort_by_key(|&c| std::cmp::Reverse(c));
    let mut got = r.merge_bases(a2, b2).await.unwrap();
    got.sort_by_key(|&c| std::cmp::Reverse(c));
    assert_eq!(got, want);
    let m = merged(r, a2, b2).await.unwrap();
    for f in ["f", "g", "q", "x", "y"] {
        assert!(text(r, m, f).await.is_some(), "{f}");
    }
    assert_eq!(text(r, m, "f").await.as_deref(), Some("2\n"));
}

/// When neither side is clear within the budget, the walk of both sides
/// gives the same bases as the walk of one: here each side holds a squash
/// of a tip only the other side holds.
#[tokio::test]
async fn the_walk_of_both_sides_agrees_with_the_walk_of_one() {
    let w = world().await;
    let r = &w.r;
    let u1 = commit(r, &[w.base], &[("u", Some("1\n"))], "u1").await;
    let u2 = commit(r, &[u1], &[("u", Some("2\n"))], "u2").await;
    let s_t = squash(r, w.base, w.t2).await;
    let s_u = squash(r, w.base, u2).await;
    let x = commit(r, &[w.t2, s_u], &[], "x").await;
    let y = commit(r, &[u2, s_t], &[], "y").await;
    let want = vec![w.t2, u2];
    for (a, b) in [(x, y), (y, x)] {
        let one = r.merge_bases(a, b).await.unwrap();
        let both = crate::ancestry::MERGE_BASES_SIDE_BUDGET_FOR_TEST
            .scope(0, r.merge_bases(a, b))
            .await
            .unwrap();
        assert_eq!(one, both);
        let mut sorted = one.clone();
        sorted.sort();
        let mut w2 = want.clone();
        w2.sort();
        assert_eq!(sorted, w2);
    }
}

/// A review ref that took a squash of its own (`s_in`, of `x2`) is
/// squashed onto the trunk. A branch on `x2` merges against `x2`; one
/// that also took the ref's tip merges against the tip alone, because
/// `x2` is in the row of a squash in the tip's history.
#[tokio::test]
async fn a_squash_inside_a_squash() {
    let w = world().await;
    let r = &w.r;
    let x1 = commit(r, &[w.base], &[("x", Some("1\n"))], "x1").await;
    let x2 = commit(r, &[x1], &[("x", Some("2\n"))], "x2").await;
    let s_in = squash(r, w.base, x2).await;
    let u = commit(r, &[s_in], &[("d", Some("d\n"))], "u").await;
    let s_out = squash(r, w.base, u).await;
    let row = r.squash_of(s_out).await.unwrap().unwrap();
    assert_eq!(row.holds, vec![u, s_in, x2, x1]);

    let on_x2 = commit(r, &[x2], &[("x", Some("3\n"))], "on x2").await;
    assert_eq!(r.merge_bases(on_x2, s_out).await.unwrap(), vec![x2]);
    let m = merged(r, on_x2, s_out).await.unwrap();
    assert_eq!(text(r, m, "x").await.as_deref(), Some("3\n"));
    assert_eq!(text(r, m, "d").await.as_deref(), Some("d\n"));

    let took_u = commit(r, &[on_x2, u], &[("d", Some("d\n"))], "took u").await;
    assert_eq!(r.merge_bases(took_u, s_out).await.unwrap(), vec![u]);
    assert_eq!(r.merge_bases(s_out, took_u).await.unwrap(), vec![u]);
    let m = merged(r, took_u, s_out).await.unwrap();
    assert_eq!(text(r, m, "x").await.as_deref(), Some("3\n"));
}

/// Three branches, each stacked on the one before, land in order as
/// squashes; each merges the trunk without a conflict before it lands,
/// though each edits a file the one before it edited.
#[tokio::test]
async fn three_stacked_branches_land_in_order() {
    let r = counting().await;
    let base = commit(&r, &[], &[("f", Some("0\n"))], "base").await;
    r.meta().cas_ref("main", None, Some(base)).await.unwrap();
    let t1 = commit(&r, &[base], &[("f", Some("1\n"))], "t1").await;
    let t2 = commit(&r, &[t1], &[("f", Some("2\n"))], "t2").await;
    let t3 = commit(&r, &[t2], &[("f", Some("3\n"))], "t3").await;

    let s1 = landed(&r, squash(&r, base, t1).await).await;
    // The second branch merges the trunk, then squashes onto it.
    assert_eq!(r.merge_bases(t2, s1).await.unwrap(), vec![t1]);
    let m2 = merged(&r, t2, s1).await.unwrap();
    assert_eq!(text(&r, m2, "f").await.as_deref(), Some("2\n"));
    let s2 = landed(&r, squash(&r, s1, m2).await).await;

    assert_eq!(r.merge_bases(t3, s2).await.unwrap(), vec![t2]);
    let m3 = merged(&r, t3, s2).await.unwrap();
    assert_eq!(text(&r, m3, "f").await.as_deref(), Some("3\n"));
    let s3 = landed(&r, squash(&r, s2, m3).await).await;
    assert_eq!(text(&r, s3, "f").await.as_deref(), Some("3\n"));
    assert_eq!(r.parents(s3).await.unwrap().to_vec(), vec![s2]);
}

/// Only a claimed squash changes a merge: an unclaimed one, one with a
/// row of another kind, or with a row that does not decode, merges
/// against the squash's parent as before.
#[tokio::test]
async fn only_a_claimed_squash_changes_the_bases() {
    let w = world().await;
    let s = unclaimed(&w.r, w.base, w.t2).await;
    let stacked = commit(&w.r, &[w.t2], &[("e", Some("e\n"))], "stacked").await;
    for kind in ["squash-of-v9", leep_core::squash_of::SQUASH_OF_KIND] {
        w.r.meta()
            .put_derived(kind, &s.0, bytes::Bytes::from_static(b"\xff\xff"))
            .await
            .unwrap();
        assert_eq!(
            w.r.merge_bases(stacked, s).await.unwrap(),
            vec![w.base],
            "{kind}"
        );
    }
}

/// Until `index-squash-holds` sets its marker, no squash row counts: the
/// merge is the one made before ADR 0129, and costs what it cost.
#[tokio::test]
async fn before_the_marker_no_row_counts() {
    let r = repo();
    let base = commit(&r, &[], &[("f", Some("0\n"))], "base").await;
    let t1 = commit(&r, &[base], &[("f", Some("1\n"))], "t1").await;
    let t2 = commit(&r, &[t1], &[("f", Some("2\n"))], "t2").await;
    let s = squash(&r, base, t2).await;
    let stacked = commit(&r, &[t2], &[("f", Some("3\n"))], "stacked").await;
    assert_eq!(r.merge_bases(stacked, s).await.unwrap(), vec![base]);
    r.index_squash_holds().await.unwrap();
    assert_eq!(r.merge_bases(stacked, s).await.unwrap(), vec![t2]);
    r.unmark_squash_held().await.unwrap();
    assert_eq!(r.merge_bases(stacked, s).await.unwrap(), vec![base]);
}

/// Either side may be the short one, and the short side may hold the
/// squash or what it holds: the walk of one side finds both.
#[tokio::test]
async fn the_short_side_may_hold_the_squash_or_the_tip() {
    let w = world().await;
    let r = &w.r;
    let s = squash(r, w.base, w.t2).await;
    // The trunk goes on far past the squash; the branch is on `t2`.
    let mut trunk = s;
    for i in 0..30 {
        trunk = commit(r, &[trunk], &[("t", Some(&format!("{i}\n")))], "trunk").await;
    }
    let stacked = commit(r, &[w.t2], &[("e", Some("e\n"))], "stacked").await;
    assert_eq!(r.merge_bases(stacked, trunk).await.unwrap(), vec![w.t2]);
    assert_eq!(r.merge_bases(trunk, stacked).await.unwrap(), vec![w.t2]);
    // Now the review ref goes on far past `t2`, and the short side is the
    // squash's.
    let mut long = w.t2;
    for i in 0..30 {
        long = commit(r, &[long], &[("l", Some(&format!("{i}\n")))], "long").await;
    }
    assert_eq!(r.merge_bases(long, s).await.unwrap(), vec![w.t2]);
    assert_eq!(r.merge_bases(s, long).await.unwrap(), vec![w.t2]);
}

/// A plain trunk changeset `h` after `s1` (a squash of `x2`): a branch on
/// `x1` that merged `h` merges a later squash naming `x1` against `h`
/// alone. `x1` is in the row of `s1`, which is behind `h`; the reverse row
/// of `x1` finds `s1` without a walk of the common history.
#[tokio::test]
async fn a_squash_behind_the_base_hides_what_it_holds() {
    let w = world().await;
    let r = &w.r;
    let x1 = commit(r, &[w.base], &[("x1", Some("1\n"))], "x1").await;
    let x2 = commit(r, &[x1], &[("x2", Some("2\n"))], "x2").await;
    let s1 = landed(r, squash(r, w.base, x2).await).await;
    let h = landed(r, commit(r, &[s1], &[("h", Some("h\n"))], "h").await).await;
    let y = commit(r, &[x1], &[("y", Some("y\n"))], "y").await;
    let s2 = landed(r, squash(r, w.base, y).await).await;
    assert_eq!(r.parents(s2).await.unwrap().to_vec(), vec![h]);
    assert!(r.squash_of(s2).await.unwrap().unwrap().holds.contains(&x1));

    let z = commit(r, &[x1], &[("z", Some("z\n"))], "z").await;
    let m = merged(r, z, h).await.unwrap();
    assert_eq!(r.merge_bases(m, s2).await.unwrap(), vec![h]);
    assert_eq!(r.merge_bases(s2, m).await.unwrap(), vec![h]);
    let m2 = merged(r, m, s2).await.unwrap();
    for f in ["x1", "x2", "y", "z", "h"] {
        assert!(text(r, m2, f).await.is_some(), "{f}");
    }
}

/// A branch on `x1` that merged the trunk after `s1` (a squash of `x2`,
/// so of `x1` too) landed merges a later squash that names `x1` against
/// `s1` alone: `x1` is in the row of `s1`, the common base.
#[tokio::test]
async fn a_common_squash_hides_what_it_holds() {
    let w = world().await;
    let r = &w.r;
    let x1 = commit(r, &[w.base], &[("x1", Some("1\n"))], "x1").await;
    let x2 = commit(r, &[x1], &[("x2", Some("2\n"))], "x2").await;
    let s1 = landed(r, squash(r, w.base, x2).await).await;
    // Another branch on `x1`, squashed on the squash's parent and landed
    // over `s1`: the copy names `x1` too.
    let y = commit(r, &[x1], &[("y", Some("y\n"))], "y").await;
    let s2 = landed(r, squash(r, w.base, y).await).await;
    assert_eq!(r.parents(s2).await.unwrap().to_vec(), vec![s1]);
    assert!(r.squash_of(s2).await.unwrap().unwrap().holds.contains(&x1));

    let z = commit(r, &[x1], &[("z", Some("z\n"))], "z").await;
    let m = merged(r, z, s1).await.unwrap();
    assert_eq!(r.merge_bases(m, s2).await.unwrap(), vec![s1]);
    let m2 = merged(r, m, s2).await.unwrap();
    for f in ["x1", "x2", "y", "z"] {
        assert!(text(r, m2, f).await.is_some(), "{f}");
    }
}

/// A valid claim whose holds the other side does not have changes nothing:
/// a branch on the squash's own parent merges against that parent.
#[tokio::test]
async fn a_claim_the_other_side_does_not_hold_is_ignored() {
    let w = world().await;
    let r = &w.r;
    let s = squash(r, w.base, w.t2).await;
    let on_base = commit(r, &[w.base], &[("n", Some("n\n"))], "on base").await;
    assert_eq!(r.merge_bases(on_base, s).await.unwrap(), vec![w.base]);
    assert_eq!(r.merge_bases(s, on_base).await.unwrap(), vec![w.base]);
    merged(r, on_base, s).await.unwrap();
}
