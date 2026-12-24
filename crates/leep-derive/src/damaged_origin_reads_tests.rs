//! A `rebased-origin-v1` row that does not decode, met by a reader whose
//! answer can go on without it: review requests closed by a land or a
//! listing. Each goes past the row and notes it once instead of failing.
//! The context pack's history section is tested in `context_tests`.

use bytes::Bytes;

use leep_core::api::LandResponse;
use leep_core::review_request::{NewReviewRequest, ReviewRequestFilter, ReviewRequestState};
use leep_core::store::unix_now;
use leep_core::ChangesetId;

use crate::tests::{commit, repo};
use crate::Repo;

fn landed(resp: LandResponse) -> ChangesetId {
    match resp {
        LandResponse::Landed { landed, .. } => landed,
        other => panic!("expected a land: {other:?}"),
    }
}

async fn damage(r: &Repo, id: ChangesetId) {
    r.meta()
        .put_derived(
            crate::REBASED_ORIGIN_KIND,
            &id.0,
            Bytes::from_static(b"bad"),
        )
        .await
        .unwrap();
    assert!(r.rebased_origin(id).await.is_err());
}

fn noted(r: &Repo, id: ChangesetId) -> bool {
    r.land_queues.damaged_origins.lock().unwrap().contains(&id)
}

/// `base` on main, `y` landed, then `o` (requested for review) landed as
/// the copy `c`.
async fn requested_and_copied(r: &Repo) -> (u64, ChangesetId, ChangesetId) {
    let base = commit(r, &[], &[("base", Some("0\n"))], "base").await;
    r.land(base, "main").await.unwrap();
    let o = commit(r, &[base], &[("o", Some("o\n"))], "o").await;
    let (q, _) = r
        .request_review(
            NewReviewRequest {
                changeset: o,
                target_ref: "main".into(),
                requester: "ada".into(),
                reviewers: vec!["rhea".into()],
                message: String::new(),
                created: unix_now(),
            },
            None,
        )
        .await
        .unwrap();
    let y = commit(r, &[base], &[("y", Some("y\n"))], "y").await;
    r.land(y, "main").await.unwrap();
    let c = landed(r.land(o, "main").await.unwrap());
    assert_eq!(r.rebased_origin(c).await.unwrap(), Some(o));
    (q.id, o, c)
}

async fn state(r: &Repo, q: u64) -> (ReviewRequestState, Option<ChangesetId>) {
    let q = r.review_request(q).await.unwrap();
    (q.state, q.landed_as)
}

/// A listing walks the head's first-parent chain for copies; a copy above
/// whose row does not decode no longer ends the walk.
#[tokio::test]
async fn a_listing_goes_past_a_damaged_row_to_close_a_landed_request() {
    let r = repo();
    let (q, _, c) = requested_and_copied(&r).await;
    let base = r.get_changeset(c).await.unwrap().parents[0];
    let p = commit(&r, &[base], &[("p", Some("p\n"))], "p").await;
    let d = landed(r.land(p, "main").await.unwrap());
    damage(&r, d).await;
    let filter = ReviewRequestFilter {
        reviewer: Some("rhea".into()),
        states: vec![ReviewRequestState::Open],
        limit: 50,
        ..Default::default()
    };
    assert!(r.review_requests(&filter, None).await.unwrap().0.is_empty());
    assert_eq!(state(&r, q).await, (ReviewRequestState::Landed, Some(c)));
    assert!(noted(&r, d));
}

/// Closing after a land with no ref log entry for it walks down through
/// server copies: one whose row does not decode is still a copy, and its
/// own `leep.rebased_from` closes the request it names.
#[tokio::test]
async fn closing_after_a_land_goes_past_a_damaged_row() {
    let r = repo();
    let (q, _, c) = requested_and_copied(&r).await;
    damage(&r, c).await;
    // Never a ref's head, so no log entry names it.
    let z = commit(&r, &[c], &[("z", Some("z\n"))], "z").await;
    let closed = r
        .close_landed_review_requests("main", z, z, None, None)
        .await
        .unwrap();
    assert_eq!(closed, 1);
    assert_eq!(state(&r, q).await, (ReviewRequestState::Landed, Some(c)));
    assert!(noted(&r, c));
}
