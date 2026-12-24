//! A land's answer says whether it moved the ref and which changesets of
//! its stack it left out, each with the changeset in the ref's history
//! behind it (ADR 0135). It only reports: what lands is decided as before.

use leep_core::api::{LandResponse, LandSkip, LandSkipReason, RebaseResponse};
use leep_core::{ChangesetId, LandId};

use crate::tests::{commit, repo, text};
use crate::{LandConflicts, LandFacts, Repo};

async fn land(r: &Repo, cs: ChangesetId, id: Option<LandId>) -> (ChangesetId, LandFacts) {
    let (resp, facts) = r.land_keyed_facts(cs, "main", None, true, id).await;
    match resp.unwrap() {
        LandResponse::Landed { landed, .. } => (landed, facts),
        other => panic!("expected a land: {other:?}"),
    }
}

async fn head(r: &Repo) -> ChangesetId {
    r.meta().get_ref("main").await.unwrap().unwrap()
}

async fn copy(r: &Repo, cs: ChangesetId, onto: ChangesetId) -> ChangesetId {
    match r.rebase(cs, onto).await.unwrap() {
        RebaseResponse::Rebased { id } => id,
        other => panic!("expected a copy: {other:?}"),
    }
}

fn skip(changeset: ChangesetId, reason: LandSkipReason, evidence: ChangesetId) -> LandSkip {
    LandSkip {
        changeset,
        reason,
        evidence: Some(evidence),
    }
}

/// Main has `base`, `y`, then `a` (on `y`, changing `f`) and its revert.
/// Returns the repo, `base` and `a`.
async fn a_landed_and_reverted() -> (Repo, ChangesetId, ChangesetId) {
    landed_and_reverted_in(repo()).await
}

async fn landed_and_reverted_in(r: Repo) -> (Repo, ChangesetId, ChangesetId) {
    let base = commit(&r, &[], &[("f", Some("1\n2\n3\n"))], "base").await;
    r.land(base, "main").await.unwrap();
    let y = commit(&r, &[base], &[("y", Some("y\n"))], "y").await;
    r.land(y, "main").await.unwrap();
    let a = commit(&r, &[y], &[("f", Some("A\n2\n3\n"))], "a").await;
    r.land(a, "main").await.unwrap();
    let undo = commit(&r, &[a], &[("f", Some("1\n2\n3\n"))], "revert a").await;
    r.land(undo, "main").await.unwrap();
    (r, base, a)
}

/// A pick of `a` onto a base without it, under `x`: `x` lands and the pick
/// is reported left out, with `a` as the reason.
#[tokio::test]
async fn a_member_left_out_is_named_with_its_original() {
    let (r, base, a) = a_landed_and_reverted().await;
    let x = commit(&r, &[base], &[("x", Some("x\n"))], "x").await;
    let c = copy(&r, a, x).await;
    let before = head(&r).await;
    let (got, facts) = land(&r, c, None).await;
    assert_ne!(got, before);
    assert_eq!(text(&r, got, "x").await.as_deref(), Some("x\n"));
    assert_eq!(text(&r, got, "f").await.as_deref(), Some("1\n2\n3\n"));
    assert_eq!(facts.moved, Some(true));
    assert_eq!(
        facts.skipped,
        Some(vec![skip(c, LandSkipReason::OriginalInHistory, a)])
    );
}

/// Every member left out: the ref stays, and the answer says so.
#[tokio::test]
async fn a_land_that_leaves_out_every_member_did_not_move() {
    let (r, base, a) = a_landed_and_reverted().await;
    let c = copy(&r, a, base).await;
    assert_ne!(c, a);
    let before = head(&r).await;
    let (got, facts) = land(&r, c, None).await;
    assert_eq!((got, head(&r).await), (before, before));
    assert_eq!(facts.moved, Some(false));
    assert_eq!(
        facts.skipped,
        Some(vec![skip(c, LandSkipReason::OriginalInHistory, a)])
    );
}

/// An empty server copy of a changeset whose own copy landed: left out,
/// with that copy as the reason.
#[tokio::test]
async fn an_empty_copy_is_named_with_the_landed_copy() {
    let r = repo();
    let base = commit(&r, &[], &[("f", Some("1\n"))], "base").await;
    r.land(base, "main").await.unwrap();
    let a = commit(&r, &[base], &[("a", Some("a\n"))], "a").await;
    let o = commit(&r, &[base], &[("o", Some("o\n"))], "o").await;
    r.land(o, "main").await.unwrap();
    let (a2, _) = land(&r, a, None).await;
    assert_ne!(a2, a);
    let e = copy(&r, a, a2).await;
    let p = commit(&r, &[a2], &[("p", Some("p\n"))], "p").await;
    r.land(p, "main").await.unwrap();
    let (got, facts) = land(&r, e, None).await;
    assert_eq!(got, p);
    assert_eq!(facts.moved, Some(false));
    assert_eq!(
        facts.skipped,
        Some(vec![skip(e, LandSkipReason::CopyInHistory, a2)])
    );
}

/// A stack whose copy is on the ref already (a land whose answer was lost,
/// sent again under a new id): only its top is named.
#[tokio::test]
async fn a_stack_landed_before_names_only_its_top() {
    let r = repo();
    let base = commit(&r, &[], &[("f", Some("1\n"))], "base").await;
    r.land(base, "main").await.unwrap();
    let x1 = commit(&r, &[base], &[("x1", Some("1\n"))], "x1").await;
    let x2 = commit(&r, &[x1], &[("x2", Some("2\n"))], "x2").await;
    let o = commit(&r, &[base], &[("o", Some("o\n"))], "o").await;
    r.land(o, "main").await.unwrap();
    let (copy2, first) = land(&r, x2, None).await;
    assert_eq!(first.moved, Some(true));
    assert_eq!(first.skipped, Some(vec![]));
    let (got, again) = land(&r, x2, None).await;
    assert_eq!(got, copy2);
    assert_eq!(again.moved, Some(false));
    assert_eq!(
        again.skipped,
        Some(vec![skip(x2, LandSkipReason::AlreadyLanded, copy2)])
    );
}

/// A changeset the ref already has: nothing moved, nothing left out.
#[tokio::test]
async fn a_changeset_already_on_the_ref_moved_nothing() {
    let r = repo();
    let base = commit(&r, &[], &[("f", Some("1\n"))], "base").await;
    let x = commit(&r, &[base], &[("x", Some("x\n"))], "x").await;
    r.land(x, "main").await.unwrap();
    let (got, facts) = land(&r, base, None).await;
    assert_eq!(got, base);
    assert_eq!(facts.moved, Some(false));
    assert_eq!(facts.skipped, Some(vec![]));
}

/// A fast-forward moved the ref and left nothing out; the same land id
/// again is answered from its record: that land moved the ref, and what it
/// left out was not kept.
#[tokio::test]
async fn a_retry_with_the_same_land_id_says_moved_and_not_what_was_left_out() {
    let r = repo();
    let base = commit(&r, &[], &[("f", Some("1\n"))], "base").await;
    r.land(base, "main").await.unwrap();
    let x = commit(&r, &[base], &[("x", Some("x\n"))], "x").await;
    let id = LandId::from_bytes(&[9; 16]).unwrap();
    let (got, facts) = land(&r, x, Some(id.clone())).await;
    assert_eq!(got, x);
    assert_eq!(facts.moved, Some(true));
    assert_eq!(facts.skipped, Some(vec![]));
    let (again, facts) = land(&r, x, Some(id)).await;
    assert_eq!(again, x);
    assert_eq!(facts.moved, Some(true));
    assert_eq!(facts.skipped, None);
}

/// Two picks left out of one land, under a member that lands: named
/// oldest first.
#[tokio::test]
async fn members_left_out_are_named_oldest_first() {
    let r = repo();
    let base = commit(&r, &[], &[("f", Some("1\n"))], "base").await;
    r.land(base, "main").await.unwrap();
    let y = commit(&r, &[base], &[("y", Some("y\n"))], "y").await;
    r.land(y, "main").await.unwrap();
    let a1 = commit(&r, &[y], &[("p", Some("p\n"))], "a1").await;
    r.land(a1, "main").await.unwrap();
    let a2 = commit(&r, &[a1], &[("q", Some("q\n"))], "a2").await;
    r.land(a2, "main").await.unwrap();
    let c1 = copy(&r, a1, base).await;
    let c2 = copy(&r, a2, c1).await;
    let x = commit(&r, &[c2], &[("x", Some("x\n"))], "x").await;
    let (got, facts) = land(&r, x, None).await;
    assert_eq!(text(&r, got, "x").await.as_deref(), Some("x\n"));
    assert_eq!(facts.moved, Some(true));
    assert_eq!(
        facts.skipped,
        Some(vec![
            skip(c1, LandSkipReason::OriginalInHistory, a1),
            skip(c2, LandSkipReason::OriginalInHistory, a2),
        ])
    );
}

/// Under the strict policy the stack is judged whole first, without the
/// member left out (`whole_without`): its change, which the ref reverted,
/// neither conflicts nor comes back, and the answer names it.
#[tokio::test]
async fn a_member_left_out_under_the_strict_policy_is_named() {
    let (r, base, a) =
        landed_and_reverted_in(repo().with_land_conflicts(LandConflicts::strict())).await;
    let c = copy(&r, a, base).await;
    let x = commit(&r, &[c], &[("x", Some("x\n"))], "x").await;
    let (got, facts) = land(&r, x, None).await;
    assert_eq!(text(&r, got, "x").await.as_deref(), Some("x\n"));
    assert_eq!(text(&r, got, "f").await.as_deref(), Some("1\n2\n3\n"));
    assert_eq!(facts.moved, Some(true));
    assert_eq!(
        facts.skipped,
        Some(vec![skip(c, LandSkipReason::OriginalInHistory, a)])
    );
}

/// A member `t` that clashes with the head alone, over a pick `b` left out,
/// while the stack without `b` changes nothing against the head (`t` undoes
/// `b`'s line, which the head changed otherwise): the stack lands as one
/// empty copy of `t`. What that copy folds in is not known one by one, so
/// the answer names nothing rather than a list that looks complete.
#[tokio::test]
async fn a_stack_landed_as_one_empty_copy_names_no_skips() {
    let r = repo();
    let base = commit(&r, &[], &[("k", Some("1\n2\n3\n"))], "base").await;
    r.land(base, "main").await.unwrap();
    let y = commit(&r, &[base], &[("y", Some("y\n"))], "y").await;
    r.land(y, "main").await.unwrap();
    let o = commit(&r, &[y], &[("k", Some("1\nB\n3\n"))], "o").await;
    r.land(o, "main").await.unwrap();
    let h = commit(&r, &[o], &[("k", Some("1\nH\n3\n"))], "h").await;
    r.land(h, "main").await.unwrap();
    let b = copy(&r, o, base).await;
    let t = commit(&r, &[b], &[("k", Some("1\n2\n3\n"))], "t").await;
    // `t` alone clashes with the head.
    assert!(matches!(
        r.rebase(t, h).await.unwrap(),
        RebaseResponse::Conflicts { .. }
    ));
    let (got, facts) = land(&r, t, None).await;
    assert_ne!(got, h);
    let landed = r.get_changeset(got).await.unwrap();
    assert_eq!(landed.parents, vec![h]);
    assert!(landed.changes.is_empty());
    assert_eq!(text(&r, got, "k").await.as_deref(), Some("1\nH\n3\n"));
    assert_eq!(facts.moved, Some(true));
    assert_eq!(facts.skipped, None);
}
