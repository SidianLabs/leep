//! A land that names the head it expects (ADR 0141): compared in the one
//! step every land, batch member and land check runs, after the land's
//! record and before its replay or policy.

use std::sync::Arc;

use async_trait::async_trait;
use leep_core::api::{ExpectedHead, LandResponse, HEAD_MOVED_MARKER};
use leep_core::{ChangesetId, Error, LandId, Result};

use crate::land_batch_tests::{
    build, gated_repo, hold_reads, intrude, plain_repo, reads_waiting, release, spec, wait_for,
    whole_batches, Parent,
};
use crate::{land_expect, LandPolicy, Repo};

fn id(n: u8) -> LandId {
    LandId::from_bytes(&[n; 16]).unwrap()
}

/// Land `cs` on `main` under land id `n`, expecting `expect`.
async fn land(r: &Repo, cs: ChangesetId, n: u8, expect: ExpectedHead) -> Result<LandResponse> {
    land_expect::scope(
        Some(expect),
        r.land_keyed(cs, "main", None, true, Some(id(n))),
    )
    .await
}

fn landed(r: &Result<LandResponse>) -> ChangesetId {
    match r {
        Ok(LandResponse::Landed { landed, .. }) => *landed,
        other => panic!("not landed: {other:?}"),
    }
}

/// The refusal: `Stale` (409, `retry: false`), naming what the caller sent
/// and never the ref's actual head.
fn assert_head_moved(r: &Result<LandResponse>, actual: Option<ChangesetId>) {
    match r {
        Err(Error::Stale(m)) => {
            assert!(m.contains(HEAD_MOVED_MARKER), "{m}");
            assert!(m.contains("nothing was done"), "{m}");
            if let Some(h) = actual {
                assert!(!m.contains(&h.to_string()), "names the head: {m}");
                assert!(!m.contains(&h.to_string()[..12]), "names the head: {m}");
            }
        }
        other => panic!("not refused: {other:?}"),
    }
}

async fn count(r: &Repo) -> usize {
    r.meta()
        .list_changesets(None, 1_000_000)
        .await
        .unwrap()
        .len()
}

/// With the fast path on and off: a matching head lands, another is
/// refused and moves nothing; `absent` lands only on a missing ref.
#[tokio::test]
async fn a_land_lands_only_on_the_head_it_expects() {
    for fast in [true, false] {
        use Parent::*;
        let r = plain_repo().with_land_fast_path(fast);
        let script = vec![
            spec(&[Base], &[("a", Some("1\n"))], "a"),
            spec(&[Base], &[("b", Some("1\n"))], "b"),
        ];
        let (base, ids) = build(&r, &script).await;
        // A plain fast-forward goes through the check too.
        let other = ChangesetId(leep_core::Hash::of_blob(b"elsewhere"));
        let before = count(&r).await;
        let refused = land(&r, ids[0], 1, ExpectedHead::Head(other)).await;
        assert_head_moved(&refused, Some(base));
        assert_eq!(
            r.meta().get_ref("main").await.unwrap(),
            Some(base),
            "fast={fast}"
        );
        assert_eq!(count(&r).await, before, "nothing stored, fast={fast}");
        let a = landed(&land(&r, ids[0], 2, ExpectedHead::Head(base)).await);
        assert_eq!(a, ids[0], "a fast-forward");
        // A replay onto exactly the expected head is allowed.
        let b = landed(&land(&r, ids[1], 3, ExpectedHead::Head(a)).await);
        assert_ne!(b, ids[1], "rebased onto the expected head");
        // `absent`: refused on an existing ref, lands on a missing one.
        let refused = land(&r, ids[1], 4, ExpectedHead::Absent).await;
        assert_head_moved(&refused, Some(b));
        let made = land_expect::scope(
            Some(ExpectedHead::Absent),
            r.land_keyed(ids[0], "review/new", None, true, Some(id(5))),
        )
        .await;
        assert_eq!(landed(&made), ids[0]);
    }
}

/// A resend of a land that moved the ref, after more moved it on, is
/// answered from its record, not refused for the head its own land moved.
#[tokio::test]
async fn a_resend_is_answered_from_its_record_before_the_head_is_compared() {
    use Parent::*;
    let r = plain_repo();
    let script = vec![
        spec(&[Base], &[("a", Some("1\n"))], "a"),
        spec(&[Base], &[("b", Some("1\n"))], "b"),
    ];
    let (base, ids) = build(&r, &script).await;
    let first = landed(&land(&r, ids[0], 1, ExpectedHead::Head(base)).await);
    r.land(ids[1], "main").await.unwrap();
    let again = land(&r, ids[0], 1, ExpectedHead::Head(base)).await;
    assert_eq!(landed(&again), first, "the recorded answer");
    // A new land id with the same stale head is refused.
    let head = r.meta().get_ref("main").await.unwrap();
    assert_head_moved(&land(&r, ids[0], 2, ExpectedHead::Head(base)).await, head);
}

/// `leep land REV --expect-parent` on a merge expects its first parent.
/// With the ref there, the merge lands as a fast-forward: the ref moves to
/// REV itself, so the landed tree is exactly REV's, whatever its second
/// parent brings. With the fast path on and off.
#[tokio::test]
async fn a_merge_expecting_its_first_parent_lands_as_itself() {
    for fast in [true, false] {
        use Parent::*;
        let r = plain_repo().with_land_fast_path(fast);
        let script = vec![
            spec(&[Base], &[("a", Some("side\n"))], "side"),
            spec(&[Base], &[("b", Some("main\n"))], "main"),
            // The merge of the side into main, with an edit of its own.
            spec(
                &[Script(1), Script(0)],
                &[("a", Some("side\n")), ("c", Some("merge\n"))],
                "merge",
            ),
        ];
        let (_, ids) = build(&r, &script).await;
        r.land(ids[1], "main").await.unwrap();
        let resp = land(&r, ids[2], 1, ExpectedHead::Head(ids[1])).await;
        match &resp {
            Ok(LandResponse::Landed {
                landed, rebased, ..
            }) => {
                assert_eq!(*landed, ids[2], "fast {fast}: REV itself");
                assert!(!rebased, "fast {fast}");
            }
            other => panic!("fast {fast}: not landed: {other:?}"),
        }
        assert_eq!(r.meta().get_ref("main").await.unwrap(), Some(ids[2]));
    }
}

/// Refuses every land on `main`.
struct RefuseAll;

#[async_trait]
impl LandPolicy for RefuseAll {
    fn applies_to(&self, target_ref: &str) -> bool {
        target_ref == "main"
    }

    async fn check_land(
        &self,
        _: &Repo,
        _: &str,
        _: Option<ChangesetId>,
        _: &[ChangesetId],
    ) -> Result<()> {
        Err(Error::Policy("needs review: refused by the test".into()))
    }
}

/// The head is compared before the policy: a stale land gets the 409, and
/// the policy's refusal only when the head matches.
#[tokio::test]
async fn the_head_is_compared_before_the_policy() {
    use Parent::*;
    let r = plain_repo();
    let (base, ids) = build(&r, &[spec(&[Base], &[("a", Some("1\n"))], "a")]).await;
    let r = r.with_land_policy(Arc::new(RefuseAll));
    let other = ChangesetId(leep_core::Hash::of_blob(b"elsewhere"));
    assert_head_moved(
        &land(&r, ids[0], 1, ExpectedHead::Head(other)).await,
        Some(base),
    );
    match land(&r, ids[0], 2, ExpectedHead::Head(base)).await {
        Err(Error::Policy(m)) => assert!(m.contains("needs review"), "{m}"),
        other => panic!("not the policy's refusal: {other:?}"),
    }
}

/// Two lands of one batch expect the same head: the first lands, the
/// second sees the first's result as its head and is refused, storing
/// nothing; a third without `expect` still lands after them. With the
/// fast path on and off.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn the_second_of_a_batch_expecting_one_head_is_refused() {
    for fast in [true, false] {
        use Parent::*;
        let script = vec![
            spec(&[Base], &[("a", Some("1\n"))], "a"),
            spec(&[Base], &[("b", Some("1\n"))], "b"),
            spec(&[Base], &[("c", Some("1\n"))], "c"),
        ];
        let (r, gate) = gated_repo();
        let r = r.with_land_fast_path(fast);
        let (base, ids) = build(&r, &script).await;
        whole_batches(&r);
        wait_for(|| r.land_queues.idle("main")).await;
        // A no-op land of the base holds the leader behind a held head read,
        // so the three queue behind it and make one batch.
        hold_reads(&gate);
        let blocker = {
            let r = r.clone();
            tokio::spawn(async move { r.land(base, "main").await })
        };
        wait_for(|| reads_waiting(&gate) == 1).await;
        let mut tasks = Vec::new();
        for (i, expect) in [
            Some(ExpectedHead::Head(base)),
            Some(ExpectedHead::Head(base)),
            None,
        ]
        .into_iter()
        .enumerate()
        {
            let r2 = r.clone();
            let cs = ids[i];
            tasks.push(tokio::spawn(async move {
                land_expect::scope(
                    expect,
                    r2.land_keyed(cs, "main", None, true, Some(id(i as u8 + 1))),
                )
                .await
            }));
            wait_for(|| r.land_queues.pending("main") == i + 1).await;
        }
        let before = count(&r).await;
        release(&gate);
        blocker.await.unwrap().unwrap();
        let mut results = Vec::new();
        for t in tasks {
            results.push(t.await.unwrap());
        }
        let first = landed(&results[0]);
        assert_eq!(first, ids[0], "a fast-forward onto the expected head");
        assert_head_moved(&results[1], Some(first));
        let third = landed(&results[2]);
        assert_eq!(r.meta().get_ref("main").await.unwrap(), Some(third));
        // Only the third's copy is new: the refused land stored nothing.
        assert_eq!(count(&r).await, before + 1);
        let batches = r.land_queues.batches.lock().unwrap().clone();
        assert!(
            batches.iter().any(|b| b.len() == 3),
            "one batch of three, fast={fast}: {batches:?}"
        );
    }
}

/// A batch whose swap another server wins is redone on the new head, and
/// each member's `expect` is compared again there: the land expecting the
/// old head, which the lost attempt would have landed, is refused, and the
/// land expecting the other server's head, which the lost attempt refused,
/// lands.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_batch_that_loses_its_swap_compares_expect_again_on_the_new_head() {
    for fast in [true, false] {
        use Parent::*;
        let script = vec![
            spec(&[Base], &[("a", Some("1\n"))], "a"),
            spec(&[Base], &[("b", Some("1\n"))], "b"),
            // Written by the other server.
            spec(&[Base], &[("x", Some("1\n"))], "x"),
        ];
        let (r, gate) = gated_repo();
        let r = r.with_land_fast_path(fast);
        let (base, ids) = build(&r, &script).await;
        let x = ids[2];
        whole_batches(&r);
        wait_for(|| r.land_queues.idle("main")).await;
        hold_reads(&gate);
        let blocker = {
            let r = r.clone();
            tokio::spawn(async move { r.land(base, "main").await })
        };
        wait_for(|| reads_waiting(&gate) == 1).await;
        let mut tasks = Vec::new();
        for (i, expect) in [ExpectedHead::Head(base), ExpectedHead::Head(x)]
            .into_iter()
            .enumerate()
        {
            let r2 = r.clone();
            let cs = ids[i];
            tasks.push(tokio::spawn(async move {
                land_expect::scope(
                    Some(expect),
                    r2.land_keyed(cs, "main", None, true, Some(id(i as u8 + 1))),
                )
                .await
            }));
            wait_for(|| r.land_queues.pending("main") == i + 1).await;
        }
        // The blocker's own batch is a no-op and swaps nothing; the next
        // swap is the batch of the two.
        intrude(&gate, Some(base), x);
        release(&gate);
        blocker.await.unwrap().unwrap();
        let a = tasks.remove(0).await.unwrap();
        let b = tasks.remove(0).await.unwrap();
        assert_head_moved(&a, Some(x));
        let b_landed = landed(&b);
        let Ok(LandResponse::Landed { attempts, .. }) = &b else {
            unreachable!()
        };
        assert_eq!(*attempts, 2, "redone once, fast={fast}");
        assert_eq!(
            r.get_changeset(b_landed).await.unwrap().parents,
            vec![x],
            "b replayed onto the other server's head, fast={fast}"
        );
        assert_eq!(r.meta().get_ref("main").await.unwrap(), Some(b_landed));
        let batches = r.land_queues.batches.lock().unwrap().clone();
        assert!(
            batches.iter().any(|b| b.len() == 2),
            "one batch of two, fast={fast}: {batches:?}"
        );
    }
}

/// A land check gives the same refusal for the same state, and a land
/// with a matching head would land.
#[tokio::test]
async fn a_land_check_compares_the_head_as_the_land_does() {
    use Parent::*;
    let r = plain_repo();
    let (base, ids) = build(&r, &[spec(&[Base], &[("a", Some("1\n"))], "a")]).await;
    let other = ChangesetId(leep_core::Hash::of_blob(b"elsewhere"));
    let cs = ids[0];
    let check = |expect| {
        let r = r.clone();
        async move {
            land_expect::scope(
                Some(expect),
                r.land_check_facts(cs, "main", true, Some(id(1))),
            )
            .await
            .0
        }
    };
    let checked = check(ExpectedHead::Head(other)).await;
    let landed_now = land(&r, cs, 9, ExpectedHead::Head(other)).await;
    assert_head_moved(&checked, Some(base));
    assert_eq!(
        format!("{:?}", checked.unwrap_err()),
        format!("{:?}", landed_now.unwrap_err()),
        "the same refusal"
    );
    assert!(matches!(
        check(ExpectedHead::Head(base)).await,
        Ok(LandResponse::Landed { attempts: 0, .. })
    ));
    assert_eq!(r.meta().get_ref("main").await.unwrap(), Some(base));
}

/// Counts forwards; answers each with an error that names it.
#[derive(Default)]
struct CountForwards(std::sync::atomic::AtomicUsize);

#[async_trait]
impl crate::land_coord::LandForward<Result<LandResponse>> for CountForwards {
    async fn forward(
        &self,
        _: &leep_core::Lease,
    ) -> crate::land_coord::Forwarded<Result<LandResponse>> {
        self.0.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
        crate::land_coord::Forwarded::Answered(Err(Error::Other("forwarded".into())))
    }
}

/// A follower forwards a land with `expect` only to a leader whose lease
/// says it compares it (`land-expect` in the lease meta); a lease an older
/// server took has empty meta, and the land is then refused with 503
/// `land-expect`, nothing sent. Without `expect` the land is forwarded as
/// before. A lease this server takes says `land-expect`.
#[tokio::test]
async fn a_follower_forwards_expect_only_to_a_leader_that_compares_it() {
    use crate::land_coord::{
        CoordinatorConfig, LandCoordinator, LAND_FORWARD_PROTOCOL, LAND_LEASE_META,
    };
    use leep_core::memory::{MemoryBlobStore, MemoryMetaStore};
    use leep_core::{LeaseClaim, LeaseKey, MetaStore};

    for (meta, compares) in [
        ("", false),
        ("something-else", false),
        (LAND_LEASE_META, true),
        ("something-else,land-expect", true),
    ] {
        let store: Arc<dyn MetaStore> = Arc::new(MemoryMetaStore::new());
        let cfg = CoordinatorConfig::new("follower", "http://follower/");
        let key = LeaseKey::land("main");
        store
            .acquire_lease(
                &LeaseClaim {
                    key: &key,
                    holder: "leader",
                    address: "http://leader/",
                    protocol: LAND_FORWARD_PROTOCOL,
                    meta,
                },
                cfg.timing(),
            )
            .await
            .unwrap();
        let coord = LandCoordinator::new(store.clone(), cfg);
        let r =
            Repo::new(Arc::new(MemoryBlobStore::new()), store.clone()).with_land_coordinator(coord);
        let (_, ids) = build(&r, &[spec(&[Parent::Base], &[("a", Some("1\n"))], "a")]).await;
        let base = store.get_ref("main").await.unwrap().unwrap();

        let fwd = CountForwards::default();
        let out = land_expect::scope(
            Some(ExpectedHead::Head(base)),
            r.land_coordinated(ids[0], "main", None, true, Some(id(1)), false, &fwd),
        )
        .await;
        let sent = fwd.0.load(std::sync::atomic::Ordering::SeqCst);
        if compares {
            assert_eq!(sent, 1, "meta {meta:?}");
        } else {
            match out {
                Err(Error::Refused { refused, .. }) => {
                    assert_eq!(refused, leep_core::api::REFUSED_LAND_EXPECT)
                }
                other => panic!("meta {meta:?}: {:?}", other.map(|_| ())),
            }
            assert_eq!(sent, 0, "meta {meta:?}: forwarded");
        }
        // Without `expect` every leader of the protocol gets the land.
        let fwd = CountForwards::default();
        let _ = r
            .land_coordinated(ids[0], "main", None, true, Some(id(2)), false, &fwd)
            .await;
        assert_eq!(fwd.0.load(std::sync::atomic::Ordering::SeqCst), 1);
        assert_eq!(store.get_ref("main").await.unwrap(), Some(base));
    }

    // The lease this server takes says it compares `expect`.
    let store: Arc<dyn MetaStore> = Arc::new(MemoryMetaStore::new());
    let cfg = CoordinatorConfig::new("me", "http://me/");
    let timing = cfg.timing();
    let coord = LandCoordinator::new(store.clone(), cfg);
    let r = Repo::new(Arc::new(MemoryBlobStore::new()), store.clone()).with_land_coordinator(coord);
    let (base, ids) = build(&r, &[spec(&[Parent::Base], &[("a", Some("1\n"))], "a")]).await;
    let out = land_expect::scope(
        Some(ExpectedHead::Head(base)),
        r.land_coordinated(
            ids[0],
            "main",
            None,
            true,
            Some(id(3)),
            false,
            &CountForwards::default(),
        ),
    )
    .await;
    assert!(out.is_ok(), "{:?}", out.map(|_| ()));
    let lease = store
        .lease(&LeaseKey::land("main"), timing)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(lease.holder, "me");
    assert_eq!(lease.meta, LAND_LEASE_META);
}
