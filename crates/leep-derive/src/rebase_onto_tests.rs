//! `rebase-onto` (ADR 0062): the git mirror's replay of a git-primary ref
//! onto commits git gained, ordered with the ref's lands.

use std::collections::BTreeMap;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use async_trait::async_trait;
use leep_core::api::{LandResponse, RebaseOntoResponse};
use leep_core::changeset::EXTRA_REBASED_FROM;
use leep_core::memory::{MemoryBlobStore, MemoryMetaStore};
use leep_core::refname::NOT_FORWARD_MARKER;
use leep_core::{ChangesetId, Error, LandId, Lease, MetaStore, Result};
use leep_testkit::{Fault, FaultPlan, FaultyMetaStore, Op};

use crate::land_coord::{Coordinated, CoordinatorConfig, Forwarded, LandCoordinator, LandForward};
use crate::tests::{commit, repo};
use crate::{LandPolicy, Repo, GIT_MIRROR_OPERATION};

/// `main` at `b` over `a` over `base`, with `t` (git's side, two commits)
/// also on `base`: neither contains the other.
struct Split {
    base: ChangesetId,
    a: ChangesetId,
    b: ChangesetId,
    t1: ChangesetId,
    t: ChangesetId,
}

async fn split(r: &Repo) -> Split {
    let base = commit(r, &[], &[("base", Some("0\n"))], "base").await;
    r.land(base, "main").await.unwrap();
    let a = commit(r, &[base], &[("a", Some("a\n"))], "a").await;
    let b = commit(r, &[a], &[("b", Some("b\n"))], "b").await;
    r.land(b, "main").await.unwrap();
    let t1 = commit(r, &[base], &[("t1", Some("t1\n"))], "t1").await;
    let t = commit(r, &[t1], &[("t", Some("t\n"))], "t").await;
    Split { base, a, b, t1, t }
}

fn land_id(n: u8) -> LandId {
    format!("{n:02x}112233445566778899aabbccddeeff")
        .parse()
        .unwrap()
}

/// The copy `rebase` makes of `cs` onto `onto` when the change applies as is.
async fn copy_id(r: &Repo, cs: ChangesetId, onto: ChangesetId) -> ChangesetId {
    let mut c = r.get_changeset(cs).await.unwrap();
    c.parents = vec![onto];
    c.extra.insert(EXTRA_REBASED_FROM.into(), cs.to_string());
    c.id()
}

#[tokio::test]
async fn replays_the_stack_onto_git_and_logs_one_move() {
    let r = repo();
    let s = split(&r).await;
    let RebaseOntoResponse::Moved { head, rebased } = r
        .rebase_onto("main", s.t, s.base, Some("mirror"), None)
        .await
        .unwrap()
    else {
        panic!("expected a move")
    };
    let a2 = copy_id(&r, s.a, s.t).await;
    let b2 = copy_id(&r, s.b, a2).await;
    assert_eq!(rebased, vec![(s.a, a2), (s.b, b2)]);
    assert_eq!(head, b2);
    assert_eq!(r.resolve("main").await.unwrap(), b2);
    assert_eq!(r.rebased_origin(b2).await.unwrap(), Some(s.b));
    let files: Vec<_> = r
        .list_files(head, "")
        .await
        .unwrap()
        .into_iter()
        .map(|f| f.path.as_str().to_string())
        .collect();
    assert_eq!(files, ["a", "b", "base", "t", "t1"]);
    let log = r.ref_log_page(Some("main"), None, None, 10).await.unwrap();
    let e = &log.entries[0];
    assert_eq!(
        (e.operation.as_str(), e.old, e.new, e.actor.as_deref()),
        (GIT_MIRROR_OPERATION, Some(s.b), Some(b2), Some("mirror"))
    );
    assert_eq!(log.entries.len(), 3, "two lands and one replay");
}

#[tokio::test]
async fn a_git_side_that_contains_the_head_is_a_fast_forward() {
    let r = repo();
    let s = split(&r).await;
    let on_top = commit(&r, &[s.b], &[("g", Some("g\n"))], "g").await;
    let resp = r
        .rebase_onto("main", on_top, s.b, None, None)
        .await
        .unwrap();
    assert_eq!(
        resp,
        RebaseOntoResponse::Moved {
            head: on_top,
            rebased: vec![]
        }
    );
    assert_eq!(r.resolve("main").await.unwrap(), on_top);
    // Already there: nothing moves, the same answer.
    let again = r.rebase_onto("main", s.b, s.b, None, None).await.unwrap();
    assert_eq!(
        again,
        RebaseOntoResponse::Moved {
            head: on_top,
            rebased: vec![]
        }
    );
}

#[tokio::test]
async fn a_moved_base_is_refused_and_moves_nothing() {
    let r = repo();
    let s = split(&r).await;
    let r2 = r.rebase_onto("main", s.t, s.a, None, None).await;
    assert!(matches!(r2, Err(Error::Stale(_))), "{r2:?}");
    assert_eq!(r.resolve("main").await.unwrap(), s.b);
    assert!(matches!(
        r.rebase_onto("nope", s.t, s.base, None, None).await,
        Err(Error::NotFound(_))
    ));
    assert!(matches!(
        r.rebase_onto("tags/v1", s.t, s.base, None, None).await,
        Err(Error::Invalid(_))
    ));
}

#[tokio::test]
async fn conflicts_store_nothing_and_move_nothing() {
    let r = repo();
    let base = commit(&r, &[], &[("x", Some("0\n"))], "base").await;
    r.land(base, "main").await.unwrap();
    let a = commit(&r, &[base], &[("a", Some("a\n"))], "a").await;
    let b = commit(&r, &[a], &[("x", Some("leep\n"))], "b").await;
    r.land(b, "main").await.unwrap();
    let t = commit(&r, &[base], &[("x", Some("git\n"))], "t").await;
    let RebaseOntoResponse::Conflicts {
        onto, conflicts, ..
    } = r.rebase_onto("main", t, base, None, None).await.unwrap()
    else {
        panic!("expected conflicts")
    };
    assert_eq!(onto, t);
    assert_eq!(conflicts[0].path.as_str(), "x");
    assert_eq!(r.resolve("main").await.unwrap(), b);
    // `a` replayed cleanly before `b` conflicted; its copy was not stored.
    let a2 = copy_id(&r, a, t).await;
    assert_eq!(r.meta().get_changeset(&a2).await.unwrap(), None);
    let log = r.ref_log_page(Some("main"), None, None, 10).await.unwrap();
    assert_eq!(log.entries.len(), 2, "no move logged");
}

#[tokio::test]
async fn a_land_id_answers_a_retry_with_the_first_result() {
    let r = repo();
    let s = split(&r).await;
    let first = r
        .rebase_onto("main", s.t, s.base, None, Some(land_id(1)))
        .await
        .unwrap();
    let RebaseOntoResponse::Moved { head, .. } = first.clone() else {
        panic!()
    };
    // An agent lands on top; the retry still answers as the first call did,
    // though its expected base is no longer the merge base.
    let c = commit(&r, &[head], &[("c", Some("c\n"))], "c").await;
    r.land(c, "main").await.unwrap();
    let again = r
        .rebase_onto("main", s.t, s.base, None, Some(land_id(1)))
        .await
        .unwrap();
    assert_eq!(again, first);
    assert_eq!(r.resolve("main").await.unwrap(), c);
    // The id names that replay: another `onto` under it is refused.
    let other = r
        .rebase_onto("main", s.t1, s.base, None, Some(land_id(1)))
        .await;
    assert!(
        matches!(other, Err(Error::LandIdReused { .. })),
        "{other:?}"
    );
}

/// A swap that applied and whose answer was lost, or came after the call's
/// time was up: the answer is the move, where a land id finds its record in
/// time, or the swap's error, never that the base moved. A keyed call sent
/// again finds the move.
#[tokio::test(start_paused = true)]
async fn a_swap_that_applied_unheard_is_not_answered_as_a_conflict() {
    let late = crate::MAX_MOVE_TIME + Duration::from_secs(1);
    for fault in [Fault::FailAfter, Fault::Stall(late)] {
        for id in [None, Some(land_id(1))] {
            let what = format!("{fault:?}, {id:?}");
            let r = repo();
            let s = split(&r).await;
            let plan = FaultPlan::new(1);
            plan.script(Op::CasRef, 1, fault);
            let server = Repo::new(
                r.blobs().clone(),
                Arc::new(FaultyMetaStore::new(r.meta().clone(), plan.clone())),
            );
            let answer = server
                .rebase_onto("main", s.t, s.base, None, id.clone())
                .await;
            let a2 = copy_id(&r, s.a, s.t).await;
            let b2 = copy_id(&r, s.b, a2).await;
            let moved = RebaseOntoResponse::Moved {
                head: b2,
                rebased: vec![(s.a, a2), (s.b, b2)],
            };
            match &answer {
                Ok(m) if id.is_some() && fault == Fault::FailAfter => {
                    assert_eq!(*m, moved, "{what}")
                }
                Err(Error::Storage(_)) if id.is_none() || fault != Fault::FailAfter => {}
                _ => panic!("{what}: {answer:?}"),
            }
            if id.is_some() {
                let again = server.rebase_onto("main", s.t, s.base, None, id).await;
                assert_eq!(again.unwrap(), moved, "{what}");
            }
            assert_eq!(plan.calls(Op::CasRef), 1, "{what}");
            assert_eq!(r.resolve("main").await.unwrap(), b2, "{what}");
        }
    }
}

/// Records the histories it was asked about; refuses `deny`.
struct Recorder {
    seen: Mutex<Vec<Vec<ChangesetId>>>,
    deny: Option<ChangesetId>,
    protects: bool,
}

impl Recorder {
    fn new(deny: Option<ChangesetId>, protects: bool) -> Arc<Self> {
        Arc::new(Recorder {
            seen: Mutex::new(Vec::new()),
            deny,
            protects,
        })
    }
}

#[async_trait]
impl LandPolicy for Recorder {
    fn applies_to(&self, target_ref: &str) -> bool {
        target_ref == "main"
    }

    fn protects(&self, target_ref: &str) -> bool {
        self.protects && self.applies_to(target_ref)
    }

    async fn check_land(
        &self,
        _repo: &Repo,
        _target_ref: &str,
        _head: Option<ChangesetId>,
        new_history: &[ChangesetId],
    ) -> Result<()> {
        self.seen.lock().unwrap().push(new_history.to_vec());
        match self.deny {
            Some(d) if new_history.contains(&d) => Err(Error::Invalid("refused".into())),
            _ => Ok(()),
        }
    }
}

#[tokio::test]
async fn the_policy_checks_the_imported_changesets_only() {
    let plain = repo();
    let s = split(&plain).await;
    let policy = Recorder::new(None, false);
    let r = plain.clone().with_land_policy(policy.clone());
    assert!(matches!(
        r.rebase_onto("main", s.t, s.base, None, None)
            .await
            .unwrap(),
        RebaseOntoResponse::Moved { .. }
    ));
    let seen = policy.seen.lock().unwrap().clone();
    assert_eq!(seen.len(), 1);
    let mut checked = seen[0].clone();
    checked.sort();
    let mut imported = vec![s.t1, s.t];
    imported.sort();
    assert_eq!(checked, imported, "git's changesets, not the stack's");

    // A refused import moves nothing.
    let plain = repo();
    let s = split(&plain).await;
    let r = plain
        .clone()
        .with_land_policy(Recorder::new(Some(s.t1), false));
    let refused = r.rebase_onto("main", s.t, s.base, None, None).await;
    assert!(matches!(refused, Err(Error::Invalid(_))), "{refused:?}");
    assert_eq!(r.resolve("main").await.unwrap(), s.b);
}

#[tokio::test]
async fn a_protected_ref_is_refused() {
    let plain = repo();
    let s = split(&plain).await;
    let r = plain.clone().with_land_policy(Recorder::new(None, true));
    let Err(Error::Policy(m)) = r.rebase_onto("main", s.t, s.base, None, None).await else {
        panic!("expected a refusal")
    };
    assert!(
        m.contains(NOT_FORWARD_MARKER) && m.contains("GitHub"),
        "{m}"
    );
    assert_eq!(r.resolve("main").await.unwrap(), s.b);
}

/// Lands racing a replay are never lost: each is in the replayed stack (it
/// landed first) or above the result (it queued after), and the final head
/// holds every land's file.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn lands_racing_a_replay_are_kept() {
    let r = repo();
    let s = split(&r).await;
    let mut ids = Vec::new();
    for i in 0..24 {
        let name = format!("land/{i}");
        ids.push(commit(&r, &[s.b], &[(&name, Some("x\n"))], &name).await);
    }
    let mut tasks = Vec::new();
    for (i, id) in ids.iter().copied().enumerate() {
        let r = r.clone();
        tasks.push(tokio::spawn(async move { r.land(id, "main").await }));
        if i == 8 {
            tokio::task::yield_now().await;
        }
    }
    let replay = {
        let r = r.clone();
        tokio::spawn(async move { r.rebase_onto("main", s.t, s.base, None, None).await })
    };
    let mut landed = Vec::new();
    for t in tasks {
        match t.await.unwrap().unwrap() {
            LandResponse::Landed { landed: l, .. } => landed.push(l),
            other => panic!("{other:?}"),
        }
    }
    let RebaseOntoResponse::Moved { head, rebased } = replay.await.unwrap().unwrap() else {
        panic!("expected a move")
    };
    let originals: BTreeMap<_, _> = rebased.iter().copied().collect();
    for l in &landed {
        assert!(
            originals.contains_key(l) || r.is_ancestor(head, *l).await.unwrap(),
            "{l} is neither replayed nor above the replay"
        );
    }
    let tip = r.resolve("main").await.unwrap();
    let files = r.list_files(tip, "").await.unwrap();
    for i in 0..24 {
        let name = format!("land/{i}");
        assert!(files.iter().any(|f| f.path.as_str() == name), "{name} lost");
    }
    for name in ["a", "b", "t", "t1"] {
        assert!(files.iter().any(|f| f.path.as_str() == name), "{name} lost");
    }
    let log = r.meta().ref_log(Some("main"), None, 1000).await.unwrap();
    assert_eq!(
        log.iter()
            .filter(|e| e.operation == GIT_MIRROR_OPERATION)
            .count(),
        1
    );
}

/// A follower forwards a replay to the server holding the ref's lease,
/// which queues it with its lands.
#[tokio::test]
async fn a_replay_is_forwarded_to_the_lease_holder() {
    let meta: Arc<dyn MetaStore> = Arc::new(MemoryMetaStore::new());
    let blobs = Arc::new(MemoryBlobStore::new());
    let server = |name: &str| {
        Repo::new(blobs.clone(), meta.clone()).with_land_coordinator(LandCoordinator::new(
            meta.clone(),
            CoordinatorConfig::new(name, name),
        ))
    };
    let (leader, follower) = (server("a"), server("b"));
    let s = split(&leader).await;
    // The leader's own land takes the lease.
    let c = commit(&leader, &[s.b], &[("c", Some("c\n"))], "c").await;
    leader
        .land_coordinated::<()>(c, "main", None, false, None, false, &Never)
        .await
        .unwrap();
    assert!(leader
        .land_coordinator()
        .unwrap()
        .held_epoch("main")
        .is_some());

    struct ToLeader(Repo, ChangesetId, ChangesetId);
    #[async_trait]
    impl LandForward<Result<RebaseOntoResponse>> for ToLeader {
        async fn forward(&self, _: &Lease) -> Forwarded<Result<RebaseOntoResponse>> {
            match self
                .0
                .rebase_onto_coordinated::<()>("main", self.1, self.2, None, None, true, &Never)
                .await
            {
                Ok(Coordinated::Landed(r)) => Forwarded::Answered(Ok(r)),
                Ok(Coordinated::NotLeader) => Forwarded::NotLeader,
                Ok(Coordinated::Forwarded(_)) => unreachable!("Never forwards"),
                Err(e) => Forwarded::Answered(Err(e)),
            }
        }

        fn after_unanswered(
            &self,
            answer: Result<RebaseOntoResponse>,
        ) -> Result<RebaseOntoResponse> {
            answer.map_err(Error::after_unanswered)
        }
    }
    let r = follower
        .rebase_onto_coordinated(
            "main",
            s.t,
            s.base,
            None,
            None,
            false,
            &ToLeader(leader.clone(), s.t, s.base),
        )
        .await
        .unwrap();
    let Coordinated::Forwarded(Ok(RebaseOntoResponse::Moved { head, rebased })) = r else {
        panic!("expected the leader's answer")
    };
    assert_eq!(rebased.len(), 3, "a, b and the leader's land c");
    assert_eq!(leader.resolve("main").await.unwrap(), head);
    assert_eq!(
        follower.land_coordinator().unwrap().held_epoch("main"),
        None
    );
}

struct Never;

#[async_trait]
impl<A: Send> LandForward<A> for Never {
    async fn forward(&self, _: &Lease) -> Forwarded<A> {
        panic!("nothing is forwarded from here")
    }

    fn after_unanswered(&self, answer: A) -> A {
        answer
    }
}

/// How many changesets on `head`'s first-parent history carry `message`.
async fn on_main(r: &Repo, head: ChangesetId, message: &str) -> usize {
    let mut n = 0;
    let mut cur = Some(head);
    while let Some(id) = cur {
        let c = r.get_changeset(id).await.unwrap();
        n += usize::from(c.message == message);
        cur = c.parents.first().copied();
    }
    n
}

/// A change the mirror replayed twice, because the push of its first
/// replay lost to a person's push and git moved on, still counts as landed
/// for a stack built on the original: its copy's copy names only the first
/// copy as its origin, and the land must follow that chain, not land the
/// change again.
#[tokio::test]
async fn a_change_replayed_twice_is_not_landed_again() {
    let r = repo();
    let s = split(&r).await;
    // git gained t1; the mirror replays a and b onto it.
    let RebaseOntoResponse::Moved { head: once, .. } = r
        .rebase_onto("main", s.t1, s.base, Some("mirror"), None)
        .await
        .unwrap()
    else {
        panic!("expected a move")
    };
    // Its push lost to git's t: replayed again, onto t.
    let RebaseOntoResponse::Moved { head: twice, .. } = r
        .rebase_onto("main", s.t, s.t1, Some("mirror"), None)
        .await
        .unwrap()
    else {
        panic!("expected a move")
    };
    assert_ne!(once, twice);
    // b landed again (an answer lost) is found, through two copies.
    let LandResponse::Landed {
        landed, rebased, ..
    } = r.land(s.b, "main").await.unwrap()
    else {
        panic!("expected a land")
    };
    assert_eq!((landed, rebased), (twice, true));
    assert_eq!(r.resolve("main").await.unwrap(), twice);
    // The agent that landed b goes on from it.
    let c = commit(&r, &[s.b], &[("c", Some("c\n"))], "c").await;
    let LandResponse::Landed { landed, .. } = r.land(c, "main").await.unwrap() else {
        panic!("expected a land")
    };
    for m in ["a", "b", "c"] {
        assert_eq!(on_main(&r, landed, m).await, 1, "{m} on main once");
    }
}

/// The git mirror's replay leaves members out by the land's rule: the ref
/// holds a pick of `a`, made on a base without it, and git gained `a`
/// itself. Replayed onto git's side, the pick is left out and the member
/// above it replays, so `a`'s change is there once.
#[tokio::test]
async fn a_pick_of_a_changeset_git_gained_is_left_out_of_the_replay() {
    let r = repo();
    let base = commit(&r, &[], &[("f", Some("1\n"))], "base").await;
    r.land(base, "main").await.unwrap();
    let t1 = commit(&r, &[base], &[("t1", Some("t1\n"))], "t1").await;
    let a = commit(&r, &[t1], &[("f", Some("A\n"))], "a").await;
    let leep_core::api::RebaseResponse::Rebased { id: c } = r.rebase(a, base).await.unwrap() else {
        panic!("a copy")
    };
    assert_ne!(c, a);
    let x = commit(&r, &[c], &[("x", Some("x\n"))], "x").await;
    r.land(x, "main").await.unwrap();
    let RebaseOntoResponse::Moved { head, rebased } = r
        .rebase_onto("main", a, base, Some("mirror"), None)
        .await
        .unwrap()
    else {
        panic!("expected a move")
    };
    assert_eq!(
        rebased.iter().map(|p| p.0).collect::<Vec<_>>(),
        vec![x],
        "only the member above the pick replays"
    );
    assert_eq!(
        crate::tests::text(&r, head, "f").await.as_deref(),
        Some("A\n")
    );
    assert_eq!(
        crate::tests::text(&r, head, "x").await.as_deref(),
        Some("x\n")
    );
    assert_eq!(r.get_changeset(head).await.unwrap().parents, vec![a]);
}

/// Git gained a change and its revert; the ref holds a pick of the change
/// and a member that clashes with git's side. The conflict answer leaves
/// the skipped pick's change out of `clean`.
#[tokio::test]
async fn a_conflict_answer_leaves_out_a_skipped_pick() {
    let r = repo();
    let base = commit(
        &r,
        &[],
        &[("f", Some("1\n2\n3\n")), ("g", Some("1\n"))],
        "base",
    )
    .await;
    r.land(base, "main").await.unwrap();
    let y = commit(&r, &[base], &[("y", Some("y\n"))], "y").await;
    let a = commit(&r, &[y], &[("f", Some("A\n2\n3\n"))], "a").await;
    let u = commit(&r, &[a], &[("f", Some("1\n2\n3\n"))], "revert a").await;
    let t = commit(&r, &[u], &[("g", Some("H\n"))], "h").await;
    let leep_core::api::RebaseResponse::Rebased { id: m1 } = r.rebase(a, base).await.unwrap()
    else {
        panic!("a copy")
    };
    let m2 = commit(&r, &[m1], &[("g", Some("M\n"))], "clash").await;
    r.land(m2, "main").await.unwrap();
    let RebaseOntoResponse::Conflicts {
        conflicts, clean, ..
    } = r
        .rebase_onto("main", t, base, Some("mirror"), None)
        .await
        .unwrap()
    else {
        panic!("expected conflicts")
    };
    let paths: Vec<String> = conflicts.iter().map(|c| c.path.to_string()).collect();
    assert_eq!(paths, ["g"]);
    assert!(
        !clean.contains_key(&leep_core::RepoPath::new("f").unwrap()),
        "{clean:?}"
    );
}
