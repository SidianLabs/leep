//! A land finds a change already on the ref through its server copies,
//! however many times the server rebased it, and does not land it again.

use leep_core::api::LandResponse;
use leep_core::ChangesetId;

use crate::tests::{commit, repo};
use crate::Repo;

/// How many changesets on `head`'s first-parent history carry `message`.
pub(crate) async fn on_ref(r: &Repo, head: ChangesetId, message: &str) -> usize {
    let mut n = 0;
    let mut cur = Some(head);
    while let Some(id) = cur {
        let c = r.get_changeset(id).await.unwrap();
        n += usize::from(c.message == message);
        cur = c.parents.first().copied();
    }
    n
}

fn landed(resp: LandResponse) -> ChangesetId {
    match resp {
        LandResponse::Landed { landed, .. } => landed,
        other => panic!("expected a land: {other:?}"),
    }
}

/// On a Leep-primary ref: O lands on a review ref that moved (copy C1),
/// C1 lands on main that moved (copy C2, whose row names C1), and work
/// built on O lands on main. O must not land a second time.
#[tokio::test]
async fn a_change_copied_through_a_review_ref_is_not_landed_again() {
    let r = repo();
    let base = commit(&r, &[], &[("base", Some("0\n"))], "base").await;
    r.land(base, "main").await.unwrap();
    r.land(base, "review/x").await.unwrap();
    let x = commit(&r, &[base], &[("x", Some("x\n"))], "x").await;
    r.land(x, "review/x").await.unwrap();
    let o = commit(&r, &[base], &[("o", Some("o\n"))], "o").await;
    let c1 = landed(r.land(o, "review/x").await.unwrap());
    assert_ne!(c1, o, "rebased onto the moved review ref");
    let y = commit(&r, &[base], &[("y", Some("y\n"))], "y").await;
    r.land(y, "main").await.unwrap();
    let c2 = landed(r.land(c1, "main").await.unwrap());
    assert_eq!(r.rebased_origin(c2).await.unwrap(), Some(c1));
    let d = commit(&r, &[o], &[("d", Some("d\n"))], "d").await;
    let head = landed(r.land(d, "main").await.unwrap());
    for m in ["o", "x", "y", "d"] {
        assert_eq!(on_ref(&r, head, m).await, 1, "{m} on main once");
    }
}

/// A stack whose middle parent is a change copied twice: only the
/// changesets main lacks land, through replay_stack's per-parent check.
#[tokio::test]
async fn a_stack_on_a_twice_copied_middle_parent_lands_only_what_is_new() {
    let r = repo();
    let base = commit(&r, &[], &[("base", Some("0\n"))], "base").await;
    r.land(base, "main").await.unwrap();
    r.land(base, "review/x").await.unwrap();
    let x = commit(&r, &[base], &[("x", Some("x\n"))], "x").await;
    r.land(x, "review/x").await.unwrap();
    // o1 then o2 on base; both copied to review/x, then to main.
    let o1 = commit(&r, &[base], &[("o1", Some("1\n"))], "o1").await;
    let o2 = commit(&r, &[o1], &[("o2", Some("2\n"))], "o2").await;
    let c1 = landed(r.land(o2, "review/x").await.unwrap());
    let y = commit(&r, &[base], &[("y", Some("y\n"))], "y").await;
    r.land(y, "main").await.unwrap();
    landed(r.land(c1, "main").await.unwrap());
    // n on o2 on o1: the stack's parent o2 and its parent o1 are both
    // twice-copied; only n is new.
    let n = commit(&r, &[o2], &[("n", Some("n\n"))], "n").await;
    let head = landed(r.land(n, "main").await.unwrap());
    for m in ["o1", "o2", "x", "y", "n"] {
        assert_eq!(on_ref(&r, head, m).await, 1, "{m} on main once");
    }
}

/// A chain of `copies` server rebases from `o`, the last landed on main;
/// then work built on `o` lands. Returns the land's answer.
async fn land_on_a_chain(copies: usize) -> leep_core::Result<LandResponse> {
    let r = repo();
    let base = commit(&r, &[], &[("base", Some("0\n"))], "base").await;
    r.land(base, "main").await.unwrap();
    let o = commit(&r, &[base], &[("o", Some("o\n"))], "o").await;
    let mut copy = o;
    for i in 0..copies {
        let t = commit(
            &r,
            &[r.resolve("main").await.unwrap()],
            &[(&format!("t{i}"), Some("t\n"))],
            "t",
        )
        .await;
        r.land(t, "main").await.unwrap();
        copy = match r.rebase(copy, t).await.unwrap() {
            leep_core::api::RebaseResponse::Rebased { id } => id,
            other => panic!("{other:?}"),
        };
    }
    landed(r.land(copy, "main").await.unwrap());
    let d = commit(&r, &[o], &[("d", Some("d\n"))], "d").await;
    r.land(d, "main").await
}

/// The chain is followed as far as `MAX_REBASE_CHAIN` levels past the
/// first copy; one longer is refused with a conflict, never landed again.
#[tokio::test]
async fn a_chain_past_the_bound_is_refused_not_landed_again() {
    let at = crate::signatures::MAX_REBASE_CHAIN + 1;
    let head = landed(land_on_a_chain(at).await.unwrap());
    let _ = head;
    match land_on_a_chain(at + 1).await {
        Err(leep_core::Error::Conflict(m)) => {
            assert!(m.contains("rebase") && m.contains("land again"), "{m}");
        }
        other => panic!("expected a conflict past the bound: {other:?}"),
    }
}
