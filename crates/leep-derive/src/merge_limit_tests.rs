//! A text merge that would hold a CPU for long is refused on every path
//! that merges (S-10, ADR 0122), and refusing it changes nothing.

use leep_core::api::{LandResponse, RebaseOntoResponse};
use leep_core::{ChangesetId, Error};

use crate::tests::{commit, merge_req, repo, text};
use crate::Repo;

fn lines(side: &str, n: usize) -> String {
    (0..n).map(|i| format!("{side}{i}\n")).collect()
}

/// `main` at a base, and two changesets on it that each rewrite all 40,000
/// lines of `big` (and one small file of their own).
async fn rewritten_twice(r: &Repo) -> (ChangesetId, ChangesetId, ChangesetId) {
    const N: usize = 40_000;
    let base = commit(r, &[], &[("big", Some(&lines("b", N)))], "base").await;
    r.land(base, "main").await.unwrap();
    let side = |name: &'static str| {
        let big = lines(name, N);
        async move {
            commit(
                r,
                &[base],
                &[("big", Some(&big)), (name, Some("x\n"))],
                name,
            )
            .await
        }
    };
    (base, side("o").await, side("t").await)
}

#[track_caller]
fn assert_refused<T: std::fmt::Debug>(how: &str, got: leep_core::Result<T>) {
    match got {
        Err(Error::Invalid(m)) if m.starts_with("cannot merge big: ") => {}
        other => panic!("{how}: {other:?}"),
    }
}

#[tokio::test]
async fn a_huge_text_merge_is_refused_everywhere() {
    let r = repo();
    let (base, ours, theirs) = rewritten_twice(&r).await;
    assert_refused("merge", r.merge(merge_req(ours, theirs)).await);
    assert_refused("rebase", r.rebase(theirs, ours).await);
    r.land(ours, "main").await.unwrap();
    assert_refused("land", r.land(theirs, "main").await);
    assert_refused(
        "rebase-onto",
        r.rebase_onto("main", theirs, base, None, None).await,
    );
    assert_eq!(r.meta().get_ref("main").await.unwrap(), Some(ours));

    // The ref's queue goes on, for this file too once the change is made on
    // top of what landed.
    let again = commit(&r, &[ours], &[("big", Some(&lines("t", 40_000)))], "again").await;
    let other = commit(&r, &[base], &[("other", Some("y\n"))], "other").await;
    for cs in [again, other] {
        let got = r.land(cs, "main").await.unwrap();
        assert!(matches!(got, LandResponse::Landed { .. }), "{got:?}");
    }
}

/// A refused member refuses its whole stack: nothing under it lands alone.
#[tokio::test]
async fn a_refused_stack_lands_nothing() {
    let r = repo();
    let (base, ours, _) = rewritten_twice(&r).await;
    r.land(ours, "main").await.unwrap();
    let low = commit(&r, &[base], &[("low", Some("1\n"))], "low").await;
    let big = commit(&r, &[low], &[("big", Some(&lines("t", 40_000)))], "big").await;
    assert_refused("stack", r.land(big, "main").await);
    assert_eq!(r.meta().get_ref("main").await.unwrap(), Some(ours));
    assert_eq!(text(&r, ours, "low").await, None);
}

/// Merges too large for the async worker give what small ones do.
#[tokio::test]
async fn a_large_ordinary_merge_is_made_on_a_blocking_thread() {
    let r = repo();
    let body = lines("l", 5_000);
    let base = commit(&r, &[], &[("f", Some(&body))], "base").await;
    let (o, t) = (
        body.replace("l10\n", "ours\n"),
        body.replace("l4000\n", "theirs\n"),
    );
    let ours = commit(&r, &[base], &[("f", Some(&o))], "ours").await;
    let theirs = commit(&r, &[base], &[("f", Some(&t))], "theirs").await;
    r.land(ours, "main").await.unwrap();
    let got = r
        .rebase_onto("main", theirs, base, None, None)
        .await
        .unwrap();
    let RebaseOntoResponse::Moved { head, .. } = got else {
        panic!("{got:?}")
    };
    let want = o.replace("l4000\n", "theirs\n");
    assert_eq!(text(&r, head, "f").await.as_deref(), Some(want.as_str()));
}
