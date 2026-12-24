//! A client that replayed a commit whose copy had already landed sends an
//! empty copy of it with its next land. The land leaves that copy out: it
//! changes nothing, and its origin's own copy is on the ref. A copy that
//! still changes files is never left out on the strength of its origin.

use std::sync::Arc;

use leep_core::api::{LandResponse, RebaseResponse};
use leep_core::{ChangesetId, LandId};

use crate::landed_copy_tests::on_ref;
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

async fn copy(r: &Repo, cs: ChangesetId, onto: ChangesetId) -> ChangesetId {
    match r.rebase(cs, onto).await.unwrap() {
        RebaseResponse::Rebased { id } => id,
        other => panic!("expected a copy: {other:?}"),
    }
}

fn lookups(r: &Repo) -> Vec<crate::land_fast::Lookup> {
    r.land_queues
        .lookups
        .lock()
        .unwrap()
        .iter()
        .map(|(_, l)| *l)
        .collect()
}

/// `a` landed as a copy while its working copy stayed on it; the client's
/// sync then replayed `a` onto the head as an empty copy `e`, and built
/// `b` on it. Returns the repo, `e` and `b`.
async fn replayed_after_landing() -> (Repo, ChangesetId, ChangesetId) {
    let r = repo();
    let base = commit(&r, &[], &[("f", Some("1\n"))], "base").await;
    r.land(base, "main").await.unwrap();
    let a = commit(&r, &[base], &[("a", Some("a\n"))], "a").await;
    let o = commit(&r, &[base], &[("o", Some("o\n"))], "o").await;
    r.land(o, "main").await.unwrap();
    let a2 = landed(r.land(a, "main").await.unwrap());
    assert_ne!(a2, a);
    let e = copy(&r, a, a2).await;
    assert!(r.get_changeset(e).await.unwrap().changes.is_empty());
    let b = commit(&r, &[e], &[("b", Some("b\n"))], "b").await;
    (r, e, b)
}

/// Main moves past the client: warm map, or a restarted server.
async fn move_main(r: Repo, restart: bool) -> Repo {
    let h = head(&r).await;
    let p = commit(&r, &[h], &[("p", Some("p\n"))], "p").await;
    r.land(p, "main").await.unwrap();
    if restart {
        Repo::new(Arc::clone(r.blobs()), Arc::clone(r.meta()))
    } else {
        r
    }
}

async fn duplicate_is_left_out(restart: bool) {
    let (r, _, b) = replayed_after_landing().await;
    let r = move_main(r, restart).await;
    let looked = lookups(&r).len();
    let got = landed(r.land(b, "main").await.unwrap());
    assert_eq!(on_ref(&r, got, "a").await, 1, "a once on main");
    assert_eq!(on_ref(&r, got, "b").await, 1);
    assert_eq!(text(&r, got, "b").await.as_deref(), Some("b\n"));
    assert_eq!(
        lookups(&r).len(),
        looked,
        "a stack with an empty copy goes to the slow path without a lookup"
    );
}

#[tokio::test]
async fn an_empty_copy_of_a_landed_change_is_left_out_of_a_stack() {
    duplicate_is_left_out(false).await;
}

#[tokio::test]
async fn an_empty_copy_of_a_landed_change_is_left_out_after_a_restart() {
    duplicate_is_left_out(true).await;
}

/// A stack of only such a copy lands nothing: the answer is the head, the
/// ref stays, and the same land id gets the same answer again.
#[tokio::test]
async fn a_stack_of_only_an_empty_copy_lands_nothing_and_says_so_again() {
    let (r, e, _) = replayed_after_landing().await;
    let r = move_main(r, true).await;
    let h = head(&r).await;
    let id = LandId::from_bytes(&[7; 16]).unwrap();
    let first = r
        .land_keyed(e, "main", None, true, Some(id.clone()))
        .await
        .unwrap();
    assert_eq!(landed(first.clone()), h);
    assert_eq!(head(&r).await, h, "the ref did not move");
    assert_eq!(on_ref(&r, h, "a").await, 1);
    let again = r.land_keyed(e, "main", None, true, Some(id)).await.unwrap();
    assert_eq!(again, first);
}

/// A copy of `a` that still changes files, made on a base without `a`,
/// whose original's own copy is on main but was reverted there since:
/// it is not left out on the strength of its origin, and lands.
#[tokio::test]
async fn a_copy_that_changes_files_is_not_left_out_through_its_origin() {
    let r = repo();
    let base = commit(&r, &[], &[("f", Some("1\n"))], "base").await;
    r.land(base, "main").await.unwrap();
    let a = commit(&r, &[base], &[("a", Some("a\n"))], "a").await;
    let o = commit(&r, &[base], &[("o", Some("o\n"))], "o").await;
    r.land(o, "main").await.unwrap();
    let a2 = landed(r.land(a, "main").await.unwrap());
    let undo = commit(&r, &[a2], &[("a", None)], "revert a").await;
    r.land(undo, "main").await.unwrap();
    let x = commit(&r, &[base], &[("x", Some("x\n"))], "x").await;
    let c = copy(&r, a, x).await;
    assert!(!r.get_changeset(c).await.unwrap().changes.is_empty());
    let r = move_main(r, true).await;
    let got = landed(r.land(c, "main").await.unwrap());
    assert_eq!(text(&r, got, "a").await.as_deref(), Some("a\n"));
    assert_eq!(text(&r, got, "x").await.as_deref(), Some("x\n"));
}

/// When the scan for the original's copy is cut short (more than
/// `LANDED_COPY_SCAN` changesets above it on the ref), the empty copy is
/// not left out on a guess: it replays, as before this rule.
#[tokio::test]
async fn an_empty_copy_replays_when_the_scan_is_cut_short() {
    let (r, e, _) = replayed_after_landing().await;
    let mut p = head(&r).await;
    for i in 0..crate::land::LANDED_COPY_SCAN + 8 {
        let body = format!("{i}\n");
        p = commit(&r, &[p], &[("n", Some(body.as_str()))], "filler").await;
    }
    r.land(p, "main").await.unwrap();
    let got = landed(r.land(e, "main").await.unwrap());
    assert_ne!(got, p, "it replayed");
    assert_eq!(on_ref(&r, got, "a").await, 2, "replayed as before");
}
