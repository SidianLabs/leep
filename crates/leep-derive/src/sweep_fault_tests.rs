//! The changeset sweep (ADR 0059 phase 2) under faults and kills: condemn
//! and collect never delete what a root reaches, never leave a stored
//! changeset without its parent, and finish what a killed run left.

use leep_core::api::{LandResponse, RebaseResponse};
use leep_core::Hash;

use super::*;
use crate::changeset_gc::{
    condemn_for_test, fence_log, is_condemned_for_test, CS_CONDEMNED, CS_DOOM, CS_RESCUE,
    GC_FENCE_ACTIVE,
};
use crate::changeset_sweep::{self, SweepOptions, CS_TOMBSTONE};

const DAY: i64 = 86_400;

/// Well past any grace for what a test stores now.
fn later() -> i64 {
    leep_core::store::unix_now() + 10 * DAY
}

fn opts() -> SweepOptions {
    SweepOptions {
        grace: Duration::from_secs(DAY as u64),
        fence: Duration::from_secs(15 * 60),
        batch: 3,
        rate: 0,
        max_delete: u64::MAX,
        index_fence: Duration::from_secs(60),
        tombstone_retention: Duration::from_secs(DAY as u64),
        ..SweepOptions::default()
    }
}

/// Condemn at `t`, collect a fence later; returns the collect's report.
async fn sweep(r: &Repo, o: &SweepOptions, t: i64) -> changeset_sweep::SweepCollectReport {
    changeset_sweep::condemn(r, o, &TestClock::at(t))
        .await
        .unwrap();
    changeset_sweep::collect(r, o, &TestClock::at(t + o.fence.as_secs() as i64 + 1))
        .await
        .unwrap()
}

async fn stored(w: &World, id: ChangesetId) -> bool {
    w.meta.get_changeset(&id).await.unwrap().is_some()
}

/// Every stored changeset's parents are stored.
async fn assert_closed(seed: u64, w: &World) {
    for id in w.meta.list_changesets(None, usize::MAX).await.unwrap() {
        let cs = w.meta.get_changeset(&id).await.unwrap().unwrap();
        for p in cs.parents {
            assert!(
                stored(w, p).await,
                "seed {seed}: stored {id} names {p}, which was deleted"
            );
        }
    }
}

/// Every root is stored with its whole ancestry and readable trees: every
/// ref, and both targets of every ref log entry.
async fn assert_roots_kept(seed: u64, w: &World) {
    for name in w.meta.list_refs().await.unwrap().keys() {
        assert_ref_sound(seed, &w.clean, name).await;
    }
    for e in w.meta.ref_log(None, None, usize::MAX).await.unwrap() {
        for id in [e.old, e.new].into_iter().flatten() {
            assert!(
                stored(w, id).await,
                "seed {seed}: ref log entry {} names {id}, which was deleted",
                e.seq
            );
            history(&w.clean, id).await;
        }
    }
}

/// A commit through `repo` that may be refused because its parent was
/// condemned or deleted under it, as a client sees.
async fn try_commit(
    repo: &Repo,
    parent: Option<ChangesetId>,
    path: &str,
    body: &str,
    extra: Option<(&str, &str)>,
) -> Option<ChangesetId> {
    for _ in 0..40 {
        let content = match repo.put_blob(Bytes::from(body.to_string())).await {
            Ok(h) => h,
            Err(e) if is_injected(&e) || matches!(e, Error::Conflict(_)) => continue,
            Err(e) => panic!("upload: {e}"),
        };
        let mut cs = Changeset {
            parents: parent.into_iter().collect(),
            author: "agent".into(),
            timestamp: 7,
            message: path.into(),
            changes: BTreeMap::from([(
                rp(path),
                FileChange::Modify {
                    content,
                    kind: FileKind::Regular,
                    size: body.len() as u64,
                },
            )]),
            extra: BTreeMap::new(),
        };
        if let Some((k, v)) = extra {
            cs.extra.insert(k.into(), v.into());
        }
        match repo.create_changeset(cs).await {
            Ok(id) => return Some(id),
            Err(e) if is_injected(&e) || matches!(e, Error::Conflict(_)) => continue,
            // The parent was deleted: the client starts again elsewhere.
            Err(Error::Invalid(m)) if m.contains("missing") || m.contains("unknown parent") => {
                return None
            }
            Err(Error::NotFound(_)) => return None,
            Err(e) => panic!("create: {e}"),
        }
    }
    None
}

/// Land `cs` on `main` until it is answered; `None` if it is refused for
/// good (its changeset was deleted, a conflict).
async fn try_land(repo: &Repo, cs: ChangesetId, id: Option<LandId>) -> Option<ChangesetId> {
    for _ in 0..40 {
        match repo.land_keyed(cs, "main", None, true, id.clone()).await {
            Ok(LandResponse::Landed { landed, .. }) => return Some(landed),
            Ok(_) => return None,
            Err(e) if is_injected(&e) || matches!(e, Error::Conflict(_)) => continue,
            Err(Error::NotFound(_) | Error::Invalid(_)) => return None,
            Err(e) => panic!("land: {e}"),
        }
    }
    None
}

/// What clients do between sweeps: land on `main` (keyed and not, so
/// rebased originals pile up), abandon work, build on abandoned work,
/// snapshot, and make, move back and delete a branch.
async fn client_round(seed: u64, repo: Repo, round: usize, rng_seed: u64) {
    let mut rng = Rng::new(rng_seed);
    let head = repo.meta().get_ref("main").await.ok().flatten();
    let mut made: Vec<ChangesetId> = Vec::new();
    for k in 0..3 {
        let path = format!("r{round}/k{k}.txt");
        let body = format!("seed {seed} round {round} op {k}\n");
        match rng.below(6) {
            0 | 1 => {
                if let Some(c) = try_commit(&repo, head, &path, &body, None).await {
                    let id = (rng.below(2) == 0).then(|| {
                        let mut b = [7u8; 16];
                        b[..4].copy_from_slice(&[
                            seed as u8,
                            (seed >> 8) as u8,
                            round as u8,
                            k as u8,
                        ]);
                        LandId::from_bytes(&b).unwrap()
                    });
                    try_land(&repo, c, id).await;
                    made.push(c);
                }
            }
            2 => {
                // Abandoned, or built on something abandoned before.
                let parent = made.last().copied().or(head);
                if let Some(c) = try_commit(&repo, parent, &path, &body, None).await {
                    made.push(c);
                }
            }
            3 => {
                let snap = Some((leep_core::changeset::EXTRA_SNAPSHOT, "1"));
                try_commit(&repo, head, &path, &body, snap).await;
            }
            4 => {
                if let Some(&c) = made.first() {
                    let ctx = leep_core::RefUpdateContext::new("cas");
                    let name = format!("b{round}");
                    for _ in 0..40 {
                        match repo.cas_ref_checked(&name, None, Some(c), &ctx).await {
                            Ok(_) => break,
                            Err(e) if is_injected(&e) || matches!(e, Error::Conflict(_)) => {}
                            Err(_) => break,
                        }
                    }
                    if rng.below(2) == 0 {
                        let now = repo.meta().get_ref(&name).await.ok().flatten();
                        let _ = repo.cas_ref_checked(&name, now, None, &ctx).await;
                    }
                }
            }
            _ => {
                // Build on a changeset made earlier in the round and land it:
                // the land rescues the stack under it.
                if let Some(&p) = made.first() {
                    if let Some(c) = try_commit(&repo, Some(p), &path, &body, None).await {
                        try_land(&repo, c, None).await;
                    }
                }
            }
        }
    }
}

/// Random swarms of keyed and unkeyed lands, stacks, branch moves and
/// deletes and snapshots, with condemn and collect killed at random points
/// and every store call liable to fail before or after it applies. After
/// every round every root is stored with its ancestry and every stored
/// changeset's parents are stored; a clean sweep at the end leaves nothing
/// condemned and the flag down.
#[tokio::test(start_paused = true)]
async fn unreachable_sweep_never_deletes_a_reachable_changeset() {
    let mut deleted_under_faults = 0u64;
    for seed in seeds() {
        let w = World::new(seed);
        let base = commit_file(seed, &w.clean, None, "base.txt", "base\n", "base").await;
        w.meta.cas_ref("main", None, Some(base)).await.unwrap();
        let gc_plan = FaultPlan::new(seed ^ 0x5EE9);
        gc_plan
            .jitter(2)
            .rate(Op::WRITES, 30, Fault::FailAfter)
            .rate(Op::WRITES, 30, Fault::Fail)
            .rate(&[Op::DeleteChangesets], 60, Fault::FailAfter)
            .rate(&[Op::DeleteChangesets], 60, Fault::Fail)
            .rate(Op::META, 3, Fault::Fail)
            .rate(&[Op::GetDerived], 3, Fault::Corrupt);
        let client_plan = FaultPlan::new(seed ^ 0xC1);
        client_plan
            .jitter(2)
            .rate(Op::WRITES, 20, Fault::FailAfter)
            .rate(Op::WRITES, 20, Fault::Fail)
            .rate(Op::META, 5, Fault::Fail);
        let (gc_repo, client_repo) = (w.server_with(&gc_plan), w.server_with(&client_plan));
        let mut rng = Rng::new(seed ^ 0x77);
        let o = opts();
        let mut t = later();
        for round in 0..8 {
            let clients: Vec<_> = (0..1 + rng.below(3))
                .map(|c| {
                    tokio::spawn(client_round(
                        seed,
                        client_repo.clone(),
                        round * 4 + c,
                        seed ^ (round * 4 + c) as u64,
                    ))
                })
                .collect();
            let kill_after = if rng.below(3) == 0 {
                rng.below(200)
            } else {
                usize::MAX
            };
            let (r, oo) = (gc_repo.clone(), o.clone());
            let condemn = rng.below(2) == 0;
            let clock = TestClock::at(t);
            tokio::spawn(async move {
                if condemn {
                    let _ = leep_testkit::cancel_after_polls(
                        changeset_sweep::condemn(&r, &oo, &clock),
                        kill_after,
                    )
                    .await;
                } else {
                    let _ = leep_testkit::cancel_after_polls(
                        changeset_sweep::collect(&r, &oo, &clock),
                        kill_after,
                    )
                    .await;
                }
            })
            .await
            .unwrap();
            for c in clients {
                c.await.unwrap();
            }
            t += o.fence.as_secs() as i64 + 1;
            assert_closed(seed, &w).await;
            assert_roots_kept(seed, &w).await;
        }
        // Clean runs finish what the killed ones left. A run killed in its
        // last moments may hold the lease; a fresh process would wait it out.
        t += 3600;
        let stones_before = w.meta.count_derived(CS_TOMBSTONE).await.unwrap();
        sweep(&w.clean, &o, t).await;
        let last = sweep(&w.clean, &o, t + 3600).await;
        // Deletes made by the faulty, killed runs themselves.
        deleted_under_faults += stones_before;
        assert_closed(seed, &w).await;
        assert_roots_kept(seed, &w).await;
        assert_ref_log_replays(seed, &*w.meta).await;
        assert_eq!(last.condemned_pending, 0, "seed {seed}: {last:?}");
        assert!(last.flag_cleared, "seed {seed}: flag left up");
        assert_eq!(last.deleted, 0, "seed {seed}: garbage survived: {last:?}");
    }
    if seeds().count() >= 10 {
        assert!(
            deleted_under_faults > 0,
            "the faulty runs never deleted anything"
        );
    }
}

/// A raw ref move to an abandoned changeset (one no ref or ref log entry
/// names, such as a mirror's stale map can hold) while collect deletes it,
/// the two interleaved at random: the move rescues it and wins, and collect then
/// keeps it; or the delete wins, and the move is refused with a 404 that
/// names it and moves nothing. A ref never points at a deleted changeset.
#[tokio::test(start_paused = true)]
async fn a_ref_move_racing_collect_never_points_at_a_deleted_changeset() {
    let (mut won, mut refused) = (0, 0);
    for seed in seeds() {
        let w = World::new(seed);
        let base = commit_file(seed, &w.clean, None, "base.txt", "base\n", "base").await;
        w.meta.cas_ref("main", None, Some(base)).await.unwrap();
        let x = commit_file(seed, &w.clean, Some(base), "x.txt", "x\n", "x").await;
        let o = opts();
        let t = later();
        changeset_sweep::condemn(&w.clean, &o, &TestClock::at(t))
            .await
            .unwrap();
        assert!(is_condemned_for_test(&w.clean, x).await, "seed {seed}");
        w.plan.jitter(3);
        let (gc, oo) = (w.server(), o.clone());
        let at = TestClock::at(t + o.fence.as_secs() as i64 + 1);
        let collect = tokio::spawn(async move { changeset_sweep::collect(&gc, &oo, &at).await });
        let mut rng = Rng::new(seed ^ 0x2ef);
        for _ in 0..rng.below(60) {
            tokio::task::yield_now().await;
        }
        let mover = w.server();
        let ctx = leep_core::RefUpdateContext::new("undo");
        let mut moved = Err(Error::Other("never tried".into()));
        for _ in 0..10 {
            moved = mover
                .cas_ref_checked("main", Some(base), Some(x), &ctx)
                .await;
            // A delete in progress was waited out and is still going.
            if !matches!(moved, Err(Error::Conflict(_))) {
                break;
            }
        }
        collect.await.unwrap().unwrap();
        let main = w.meta.get_ref("main").await.unwrap();
        match moved {
            Ok(true) => {
                won += 1;
                assert_eq!(main, Some(x), "seed {seed}");
                assert!(
                    stored(&w, x).await,
                    "seed {seed}: main points at a deleted {x}"
                );
            }
            Err(Error::NotFound(m)) => {
                refused += 1;
                assert!(m.contains(&x.to_string()), "seed {seed}: {m}");
                assert_eq!(main, Some(base), "seed {seed}: the refused move moved main");
                assert!(!stored(&w, x).await, "seed {seed}");
            }
            other => panic!("seed {seed}: {other:?}"),
        }
        assert_roots_kept(seed, &w).await;
    }
    if seeds().count() >= 20 {
        assert!(won > 0 && refused > 0, "won {won}, refused {refused}");
    }
}

/// A changeset collect skips (rescued, too young, kept) keeps every
/// condemned ancestor, and a later collect deletes the lot once nothing
/// keeps them.
#[tokio::test(start_paused = true)]
async fn collect_keeps_ancestors_of_every_changeset_it_skips() {
    let w = World::new(1);
    let base = commit_file(1, &w.clean, None, "base.txt", "b\n", "base").await;
    w.meta.cas_ref("main", None, Some(base)).await.unwrap();
    let a = commit_file(1, &w.clean, Some(base), "a", "a\n", "a").await;
    let b = commit_file(1, &w.clean, Some(a), "b", "b\n", "b").await;
    let c = commit_file(1, &w.clean, Some(b), "c", "c\n", "c").await;
    let o = opts();
    let t = later();
    changeset_sweep::condemn(&w.clean, &o, &TestClock::at(t))
        .await
        .unwrap();
    // A writer answers the condemnation of the tip only: as a crashed
    // rescue that wrote its last row first would have.
    let ct = w
        .meta
        .get_derived(CS_CONDEMNED, &c.0)
        .await
        .unwrap()
        .unwrap();
    w.meta.put_derived(CS_RESCUE, &c.0, ct).await.unwrap();
    let r = changeset_sweep::collect(&w.clean, &o, &TestClock::at(t + 901))
        .await
        .unwrap();
    assert_eq!(r.deleted, 0, "{r:?}");
    assert_eq!(r.kept_by_descendant, 2, "{r:?}");
    for id in [a, b, c] {
        assert!(stored(&w, id).await);
    }
    // The tip condemned again later than its ancestors: still too young
    // when they are due, so it keeps them.
    condemn_for_test(&w.clean, &[c], t + 600).await;
    // As a condemn that ended at `t` would have left the flag.
    w.meta
        .put_derived(
            GC_FENCE_ACTIVE,
            &crate::changeset_gc::fence_flag_key(),
            Bytes::copy_from_slice(&t.to_be_bytes()),
        )
        .await
        .unwrap();
    let r = changeset_sweep::collect(&w.clean, &o, &TestClock::at(t + 1000))
        .await
        .unwrap();
    assert_eq!((r.deleted, r.fence_pending), (0, 1), "{r:?}");
    assert_closed(1, &w).await;
    // Once due, all three go, children first.
    let r = changeset_sweep::collect(&w.clean, &o, &TestClock::at(t + 2000))
        .await
        .unwrap();
    assert_eq!(r.deleted, 3, "{r:?}");
    assert!(r.flag_cleared);
    assert_closed(1, &w).await;
    assert!(stored(&w, base).await);
}

/// A chain of unreachable changesets, collected with `max_delete` of every
/// size from 1: each partial run leaves only ancestors of what it kept, so
/// every intermediate state is closed under ancestry, and the next run
/// finishes. Also with a batch of one, so each delete is its own
/// transaction.
#[tokio::test(start_paused = true)]
async fn collect_stopped_by_max_delete_is_closed_under_ancestry() {
    for cap in 1..=7u64 {
        let w = World::new(cap);
        let base = commit_file(cap, &w.clean, None, "base.txt", "b\n", "base").await;
        w.meta.cas_ref("main", None, Some(base)).await.unwrap();
        let mut chain = Vec::new();
        let mut p = base;
        for i in 0..6 {
            p = commit_file(cap, &w.clean, Some(p), &format!("f{i}"), "x\n", "c").await;
            chain.push(p);
        }
        // A side branch off the middle of the chain.
        let side = commit_file(cap, &w.clean, Some(chain[2]), "side", "s\n", "s").await;
        let o = SweepOptions {
            max_delete: cap,
            batch: 1,
            ..opts()
        };
        let t = later();
        let r = sweep(&w.clean, &o, t).await;
        assert_eq!(r.deleted, cap.min(7), "cap {cap}: {r:?}");
        assert_eq!(r.left_by_cap, 7u64.saturating_sub(cap), "cap {cap}");
        assert_closed(cap, &w).await;
        assert!(
            !r.flag_cleared || cap >= 7,
            "cap {cap}: flag cleared with work left"
        );
        let r = sweep(&w.clean, &opts(), t + 3600).await;
        assert_closed(cap, &w).await;
        for id in chain.iter().chain([&side]) {
            assert!(!stored(&w, *id).await, "cap {cap}: {id} left after {r:?}");
        }
    }
}

/// Collect orders deletes by parent edges: with the `generation` and
/// `root_tree` rows of the condemned chain gone, it still deletes children
/// before parents.
#[tokio::test(start_paused = true)]
async fn collect_orders_without_generation_rows() {
    for cap in 1..=4u64 {
        let w = World::new(cap);
        let base = commit_file(cap, &w.clean, None, "base.txt", "b\n", "base").await;
        w.meta.cas_ref("main", None, Some(base)).await.unwrap();
        let a = commit_file(cap, &w.clean, Some(base), "a", "a\n", "a").await;
        let b = commit_file(cap, &w.clean, Some(a), "b", "b\n", "b").await;
        let c = commit_file(cap, &w.clean, Some(b), "c", "c\n", "c").await;
        let keys: Vec<leep_core::Hash> = [a, b, c].iter().map(|id| id.0).collect();
        w.meta
            .delete_derived_keys(&["generation", "root_tree", "skiplist"], &keys)
            .await
            .unwrap();
        let o = SweepOptions {
            max_delete: cap,
            batch: 1,
            ..opts()
        };
        let r = sweep(&w.clean, &o, later()).await;
        assert_eq!(r.deleted, cap.min(3), "cap {cap}: {r:?}");
        assert_closed(cap, &w).await;
        let left: Vec<ChangesetId> = {
            let mut v = Vec::new();
            for id in [a, b, c] {
                if stored(&w, id).await {
                    v.push(id);
                }
            }
            v
        };
        // Only a prefix of the chain from its root is left.
        assert_eq!(left, [a, b, c][..left.len()].to_vec(), "cap {cap}");
    }
}

/// Past its copy's scan window and grace, the original of a rebased land
/// is deleted: reading it is 404, the copy still names it as `via`
/// (`rebased_origin`, `rebase_chain`), and a keyed retry of the land is
/// answered from its record.
#[tokio::test(start_paused = true)]
async fn get_of_deleted_original_is_404_and_copy_via_answers() {
    let w = World::new(3);
    let base = commit_file(3, &w.clean, None, "base.txt", "b\n", "base").await;
    w.meta.cas_ref("main", None, Some(base)).await.unwrap();
    let feature = commit_file(3, &w.clean, Some(base), "f.txt", "f\n", "feature").await;
    let other = commit_file(3, &w.clean, Some(base), "o.txt", "o\n", "other").await;
    w.meta
        .cas_ref("main", Some(base), Some(other))
        .await
        .unwrap();
    let id = LandId::from_bytes(&[3; 16]).unwrap();
    let LandResponse::Landed { landed: copy, .. } = w
        .clean
        .land_keyed(feature, "main", None, true, Some(id.clone()))
        .await
        .unwrap()
    else {
        panic!("not landed");
    };
    assert_ne!(copy, feature);
    let mut head = copy;
    for i in 0..crate::land::LANDED_COPY_SCAN {
        let next = commit_file(3, &w.clean, Some(head), "n.txt", &format!("{i}\n"), "n").await;
        w.meta
            .cas_ref("main", Some(head), Some(next))
            .await
            .unwrap();
        head = next;
    }
    let r = sweep(&w.clean, &opts(), later()).await;
    assert_eq!(r.deleted, 1, "{r:?}");
    assert!(matches!(
        w.clean.get_changeset(feature).await,
        Err(Error::NotFound(_))
    ));
    assert_eq!(w.clean.rebased_origin(copy).await.unwrap(), Some(feature));
    assert_eq!(w.clean.rebase_chain(copy).await.unwrap(), vec![feature]);
    let again = w
        .clean
        .land_keyed(feature, "main", None, true, Some(id))
        .await
        .unwrap();
    assert!(
        matches!(again, LandResponse::Landed { landed, .. } if landed == copy),
        "{again:?}"
    );
    assert_eq!(w.meta.get_ref("main").await.unwrap(), Some(head));
    assert_closed(3, &w).await;
    // The tombstone keeps the deleted root tree for gc --full, and the
    // tombstone pass removed the rest of its rows.
    let stone = w.meta.get_derived(CS_TOMBSTONE, &feature.0).await.unwrap();
    let (_, root) = changeset_sweep::decode_tombstone(&stone.unwrap()).unwrap();
    assert!(root.is_some());
    for kind in crate::gc_unreachable::PER_CHANGESET_KINDS {
        assert!(w
            .meta
            .get_derived(kind, &feature.0)
            .await
            .unwrap()
            .is_none());
    }
}

/// The copy's `rebased-origin-v1` row outlives its deleted original (ADR
/// 0059, "Kept"), so `verify` must accept a row whose original is gone.
#[tokio::test(start_paused = true)]
async fn verify_accepts_a_copy_whose_original_was_swept() {
    let w = World::new(5);
    let base = commit_file(5, &w.clean, None, "base.txt", "b\n", "base").await;
    w.meta.cas_ref("main", None, Some(base)).await.unwrap();
    let feature = commit_file(5, &w.clean, Some(base), "f.txt", "f\n", "feature").await;
    let other = commit_file(5, &w.clean, Some(base), "o.txt", "o\n", "other").await;
    w.meta
        .cas_ref("main", Some(base), Some(other))
        .await
        .unwrap();
    let Some(copy) = try_land(&w.clean, feature, None).await else {
        panic!("not landed");
    };
    assert_ne!(copy, feature);
    let mut head = copy;
    for i in 0..crate::land::LANDED_COPY_SCAN {
        let next = commit_file(5, &w.clean, Some(head), "n.txt", &format!("{i}\n"), "n").await;
        w.meta
            .cas_ref("main", Some(head), Some(next))
            .await
            .unwrap();
        head = next;
    }
    let r = sweep(&w.clean, &opts(), later()).await;
    assert_eq!(r.deleted, 1, "{r:?}");
    assert!(!stored(&w, feature).await);
    assert_eq!(w.clean.rebased_origin(copy).await.unwrap(), Some(feature));
    let full = crate::integrity::VerifyOptions {
        full: true,
        ..crate::integrity::VerifyOptions::default()
    };
    let v = crate::integrity::verify(&w.clean, &full, &crate::integrity::Quiet)
        .await
        .unwrap();
    assert!(v.ok(), "{:#?}", v.problems);
}

/// A backup restored after a sweep brings deleted changesets back with the
/// fence rows they had when it was taken. Nothing reaches them, so the next
/// sweep condemns and deletes them again; their deleted state and
/// tombstones are only bookkeeping.
#[tokio::test(start_paused = true)]
async fn restored_backup_recondemns() {
    let w = World::new(4);
    let base = commit_file(4, &w.clean, None, "base.txt", "b\n", "base").await;
    w.meta.cas_ref("main", None, Some(base)).await.unwrap();
    let a = commit_file(4, &w.clean, Some(base), "a", "a\n", "a").await;
    let b = commit_file(4, &w.clean, Some(a), "b", "b\n", "b").await;
    let saved = [
        w.meta.get_changeset(&a).await.unwrap().unwrap(),
        w.meta.get_changeset(&b).await.unwrap().unwrap(),
    ];
    let t = later();
    let r = sweep(&w.clean, &opts(), t).await;
    assert_eq!(r.deleted, 2);
    // The restore: the changesets as they were before the condemnation.
    for cs in &saved {
        w.meta.put_changeset(cs).await.unwrap();
    }
    assert_closed(4, &w).await;
    let r = sweep(&w.clean, &opts(), t + 2 * DAY).await;
    assert_eq!(r.deleted, 2, "{r:?}");
    assert!(!stored(&w, a).await && !stored(&w, b).await);
    // Restored once more, now with a doom left announced: a writer that
    // names it rescues it and the next sweep keeps it.
    for cs in &saved {
        w.meta.put_changeset(cs).await.unwrap();
    }
    changeset_sweep::condemn(&w.clean, &opts(), &TestClock::at(t + 4 * DAY))
        .await
        .unwrap();
    assert!(is_condemned_for_test(&w.clean, b).await);
    let child = commit_file(4, &w.clean, Some(b), "c", "c\n", "c").await;
    w.meta.cas_ref("keep", None, Some(child)).await.unwrap();
    let r = changeset_sweep::collect(&w.clean, &opts(), &TestClock::at(t + 5 * DAY))
        .await
        .unwrap();
    assert_eq!(r.deleted, 0, "{r:?}");
    assert_roots_kept(4, &w).await;
}

/// The handshake: a writer that rescues while collect is between announcing
/// and deleting makes collect abandon that changeset and keep its
/// ancestors; one that comes after the delete finds it missing.
#[tokio::test(start_paused = true)]
async fn collect_killed_between_doom_and_delete_resumes() {
    for seed in seeds() {
        let w = World::new(seed);
        let base = commit_file(seed, &w.clean, None, "base.txt", "b\n", "base").await;
        w.meta.cas_ref("main", None, Some(base)).await.unwrap();
        let a = commit_file(seed, &w.clean, Some(base), "a", "a\n", "a").await;
        let b = commit_file(seed, &w.clean, Some(a), "b", "b\n", "b").await;
        let o = opts();
        let t = later();
        changeset_sweep::condemn(&w.clean, &o, &TestClock::at(t))
            .await
            .unwrap();
        // Kill a collect at every early point of its run.
        let kill = 1 + (seed as usize % 120);
        let _ = leep_testkit::cancel_after_polls(
            changeset_sweep::collect(&w.clean, &o, &TestClock::at(t + 901)),
            kill,
        )
        .await;
        assert_closed(seed, &w).await;
        // A writer naming `b` now either rescues it or finds it gone.
        let child = try_commit(&w.clean, Some(b), "c", "c\n", None).await;
        if let Some(c) = child {
            w.meta.cas_ref("keep", None, Some(c)).await.unwrap();
        }
        let r = changeset_sweep::collect(&w.clean, &o, &TestClock::at(t + 2000))
            .await
            .unwrap();
        assert_closed(seed, &w).await;
        assert_roots_kept(seed, &w).await;
        if child.is_some() {
            assert!(stored(&w, a).await && stored(&w, b).await, "seed {seed}");
        } else {
            assert!(!stored(&w, b).await, "seed {seed}: {r:?}");
        }
        // No delete is left announced.
        for id in [a, b] {
            if let Some(v) = w.meta.get_derived(CS_DOOM, &id.0).await.unwrap() {
                assert_ne!(v.last(), Some(&0), "seed {seed}: {id} still deleting");
            }
        }
    }
}

type Meanwhile = std::pin::Pin<Box<dyn Future<Output = ()> + Send>>;

/// Runs `meanwhile` once, after the tombstone pass has read which changesets
/// are stored and before it deletes rows.
struct BeforeRowDelete {
    inner: Arc<MemoryMetaStore>,
    meanwhile: std::sync::Mutex<Option<Meanwhile>>,
}

#[async_trait::async_trait]
impl MetaStore for BeforeRowDelete {
    async fn delete_derived_keys(&self, kinds: &[&str], keys: &[Hash]) -> Result<u64> {
        let meanwhile = self.meanwhile.lock().unwrap().take();
        if let Some(f) = meanwhile {
            f.await;
        }
        self.inner.delete_derived_keys(kinds, keys).await
    }
    async fn put_changeset(&self, cs: &Changeset) -> Result<ChangesetId> {
        self.inner.put_changeset(cs).await
    }
    async fn get_changeset(&self, id: &ChangesetId) -> Result<Option<Changeset>> {
        self.inner.get_changeset(id).await
    }
    async fn list_changesets(
        &self,
        after: Option<ChangesetId>,
        limit: usize,
    ) -> Result<Vec<ChangesetId>> {
        self.inner.list_changesets(after, limit).await
    }
    async fn get_ref(&self, name: &str) -> Result<Option<ChangesetId>> {
        self.inner.get_ref(name).await
    }
    async fn cas_ref_logged(
        &self,
        name: &str,
        expected: Option<ChangesetId>,
        new: Option<ChangesetId>,
        ctx: &leep_core::RefUpdateContext,
    ) -> Result<bool> {
        self.inner.cas_ref_logged(name, expected, new, ctx).await
    }
    async fn ref_log(
        &self,
        name: Option<&str>,
        before_seq: Option<u64>,
        limit: usize,
    ) -> Result<Vec<leep_core::RefLogEntry>> {
        self.inner.ref_log(name, before_seq, limit).await
    }
    async fn list_refs(&self) -> Result<BTreeMap<String, ChangesetId>> {
        self.inner.list_refs().await
    }
    async fn get_derived(&self, kind: &str, key: &Hash) -> Result<Option<Bytes>> {
        self.inner.get_derived(kind, key).await
    }
    async fn put_derived(&self, kind: &str, key: &Hash, value: Bytes) -> Result<()> {
        self.inner.put_derived(kind, key, value).await
    }
    async fn cas_derived(
        &self,
        kind: &str,
        key: &Hash,
        expected: Option<&[u8]>,
        new: Bytes,
    ) -> Result<bool> {
        self.inner.cas_derived(kind, key, expected, new).await
    }
    async fn list_derived(
        &self,
        kind: &str,
        after: Option<Hash>,
        limit: usize,
    ) -> Result<Vec<(Hash, Bytes)>> {
        self.inner.list_derived(kind, after, limit).await
    }
    async fn find_lands(
        &self,
        name: &str,
        ids: &[LandId],
    ) -> Result<Vec<Option<leep_core::LandRecord>>> {
        self.inner.find_lands(name, ids).await
    }
    fn supports_stored_at(&self) -> bool {
        self.inner.supports_stored_at()
    }

    async fn changesets_stored_at(&self, ids: &[ChangesetId]) -> Result<Vec<Option<u64>>> {
        self.inner.changesets_stored_at(ids).await
    }
    async fn delete_changesets(&self, ids: &[ChangesetId], kinds: &[&str]) -> Result<u64> {
        self.inner.delete_changesets(ids, kinds).await
    }
}

/// What is written with a changeset goes with it. Stored again while the
/// tombstone pass runs, a changeset keeps the rows that do not derive again.
#[tokio::test(start_paused = true)]
async fn a_changeset_stored_again_during_the_tombstone_pass_keeps_its_rows() {
    let w = World::new(5);
    let base = commit_file(5, &w.clean, None, "base.txt", "b\n", "base").await;
    w.meta.cas_ref("main", None, Some(base)).await.unwrap();
    // A commit and the server's copy of it, as a client asks for them.
    let post = {
        let repo = w.clean.clone();
        move || {
            let repo = repo.clone();
            async move {
                let body = Bytes::from_static(b"a\n");
                let cs = |parents: Vec<ChangesetId>, path: &str, content| Changeset {
                    parents,
                    author: "agent".into(),
                    timestamp: 7,
                    message: path.into(),
                    changes: BTreeMap::from([(
                        rp(path),
                        FileChange::Modify {
                            content,
                            kind: FileKind::Regular,
                            size: 2,
                        },
                    )]),
                    extra: BTreeMap::new(),
                };
                let content = repo.put_blob(body).await.unwrap();
                let onto = cs(vec![base], "onto", content);
                let onto = repo.create_changeset_by(onto, Some("w")).await.unwrap();
                // `made` is a squash of `tip` (ADR 0129): its row and its
                // copy's are written with them too.
                let tip = Changeset {
                    author: "tip".into(),
                    ..cs(vec![base], "made", content)
                };
                let tip = repo.create_changeset(tip).await.unwrap();
                let made = cs(vec![base], "made", content);
                let (made, _) = repo.create_squash(made, tip, Some("w")).await.unwrap();
                match repo.rebase(made, onto).await.unwrap() {
                    leep_core::api::RebaseResponse::Rebased { id } => (made, id, tip),
                    r => panic!("{r:?}"),
                }
            }
        }
    };
    let (made, copy, tip) = post().await;
    let rows = || async {
        let by = w.clean.created_by(made).await.unwrap().map(|c| c.principal);
        let squash = |row: Option<leep_core::squash_of::SquashOf>| row.map(|r| r.tip);
        (
            by,
            w.clean.rebased_origin(copy).await.unwrap(),
            squash(w.clean.squash_of(made).await.unwrap()),
            squash(w.clean.squash_of(copy).await.unwrap()),
        )
    };
    let written = (Some("w".to_string()), Some(made), Some(tip), Some(tip));
    assert_eq!(rows().await, written);
    let t = later();
    sweep(&w.clean, &opts(), t).await;
    assert!(!stored(&w, made).await && !stored(&w, copy).await);
    assert_eq!(rows().await, (None, None, None, None));

    let meta = Arc::new(BeforeRowDelete {
        inner: w.meta.clone(),
        meanwhile: std::sync::Mutex::new(Some(Box::pin(async move {
            assert_eq!(post().await, (made, copy, tip));
        }))),
    });
    let repo = w.clean.with_stores(w.blobs.clone(), meta.clone());
    changeset_sweep::collect(&repo, &opts(), &TestClock::at(t + 3600))
        .await
        .unwrap();
    assert!(meta.meanwhile.lock().unwrap().is_none());
    assert!(stored(&w, made).await && stored(&w, copy).await);
    assert_eq!(rows().await, written);
}

/// Per-changeset rows written for a changeset after it was deleted (a late
/// index write) are removed by the tombstone pass, and tombstones are
/// dropped once past their retention.
#[tokio::test(start_paused = true)]
async fn indexer_write_after_delete_is_removed_by_the_tombstone_pass() {
    let w = World::new(5);
    let base = commit_file(5, &w.clean, None, "base.txt", "b\n", "base").await;
    w.meta.cas_ref("main", None, Some(base)).await.unwrap();
    let a = commit_file(5, &w.clean, Some(base), "a", "a\n", "a").await;
    let t = later();
    sweep(&w.clean, &opts(), t).await;
    assert!(!stored(&w, a).await);
    w.meta
        .put_derived("history-tree-v4", &a.0, Bytes::from_static(b"late"))
        .await
        .unwrap();
    let r = sweep(&w.clean, &opts(), t + 3600).await;
    assert!(r.tombstone_rows_deleted >= 1, "{r:?}");
    assert!(w
        .meta
        .get_derived("history-tree-v4", &a.0)
        .await
        .unwrap()
        .is_none());
    assert!(w
        .meta
        .get_derived(CS_TOMBSTONE, &a.0)
        .await
        .unwrap()
        .is_some());
    let r = sweep(&w.clean, &opts(), t + 3 * DAY).await;
    assert_eq!(r.tombstones_dropped, 1, "{r:?}");
    assert!(w
        .meta
        .get_derived(CS_TOMBSTONE, &a.0)
        .await
        .unwrap()
        .is_none());
    assert!(w
        .meta
        .get_derived(GC_FENCE_ACTIVE, &crate::changeset_gc::fence_flag_key())
        .await
        .unwrap()
        .is_some_and(|v| v.as_ref() == 0i64.to_be_bytes()));
}

/// One GC at a time, the other way round from blob GC's test: a changeset
/// condemn or collect refuses while blob collect holds the lease.
#[tokio::test(start_paused = true)]
async fn changeset_sweep_refuses_during_blob_collect() {
    let w = World::new(6);
    let held = crate::gc_lease::GcLease::acquire(w.clean.meta(), "blob-collect")
        .await
        .unwrap()
        .unwrap();
    let clock = TestClock::at(later());
    for e in [
        changeset_sweep::condemn(&w.clean, &opts(), &clock)
            .await
            .unwrap_err(),
        changeset_sweep::collect(&w.clean, &opts(), &clock)
            .await
            .unwrap_err(),
    ] {
        assert!(e.to_string().contains("blob-collect"), "{e}");
    }
    held.release().await.unwrap();
    changeset_sweep::condemn(&w.clean, &opts(), &clock)
        .await
        .unwrap();
}

/// `gc --full` keeps the tree nodes and contents of changesets the sweep
/// deleted within `--backup-fence`, so a backup that snapshotted them
/// before the delete still finds them; past the fence it frees them.
#[tokio::test(start_paused = true)]
async fn gc_full_keeps_trees_of_changesets_deleted_within_the_backup_fence() {
    use crate::gc::{self, GcOptions, Mark};
    let w = World::new(7);
    let base = commit_file(7, &w.clean, None, "base.txt", "b\n", "base").await;
    w.meta.cas_ref("main", None, Some(base)).await.unwrap();
    let gone = commit_file(7, &w.clean, Some(base), "only/here.txt", "unique\n", "g").await;
    let root = w.clean.root_tree(gone).await.unwrap();
    let t = later();
    let r = sweep(&w.clean, &opts(), t).await;
    assert_eq!(r.deleted, 1);
    age_all(&w.blobs).await;
    let full = |fence: Option<Duration>| GcOptions {
        grace: Duration::from_secs(3600),
        fence: Duration::from_secs(600),
        backup_fence: fence,
        ..GcOptions::default()
    };
    let day = Duration::from_secs(DAY as u64);
    // Without the fence a full mark would condemn the deleted tree.
    let dry = GcOptions {
        dry_run: true,
        ..full(None)
    };
    let would = gc::condemn_with(&w.clean, &dry, Mark::Full, &TestClock::at(t + 3600))
        .await
        .unwrap();
    assert!(would.condemned >= 2, "{would:?}");
    // Within the fence: a full condemn and collect keep the deleted tree.
    gc::condemn_with(
        &w.clean,
        &full(Some(day)),
        Mark::Full,
        &TestClock::at(t + 3600),
    )
    .await
    .unwrap();
    gc::collect_with(
        &w.clean,
        &full(Some(day)),
        Mark::Full,
        &TestClock::at(t + 7200),
    )
    .await
    .unwrap();
    assert!(w.blobs.contains(&root).await.unwrap(), "kept for a backup");
    // Past it, they are freed.
    let late = t + 3 * DAY;
    gc::condemn_with(&w.clean, &full(Some(day)), Mark::Full, &TestClock::at(late))
        .await
        .unwrap();
    gc::collect_with(
        &w.clean,
        &full(Some(day)),
        Mark::Full,
        &TestClock::at(late + 3600),
    )
    .await
    .unwrap();
    assert!(
        !w.blobs.contains(&root).await.unwrap(),
        "freed past the fence"
    );
    assert_ref_sound(7, &w.clean, "main").await;
}

/// A clock for a slow condemn: the first reading is when the run started,
/// every later one is `then` (the mark took `then - start`).
struct SlowMarkClock {
    first: std::sync::Mutex<Option<i64>>,
    then: i64,
}

#[async_trait::async_trait]
impl crate::gc::Clock for SlowMarkClock {
    fn now(&self) -> i64 {
        self.first.lock().unwrap().take().unwrap_or(self.then)
    }

    async fn sleep(&self, _: Duration) {}
}

/// Review blocking item 1: condemn stamped its rows with the time the run
/// *started*, before its long mark. With condemn at 02:13, a 25-minute
/// mark, and collect at 02:43 (fence 15m), a request at 02:37 found no
/// condemnation of X, condemn wrote X's row at 02:38 stamped 02:13, and
/// collect deleted X under the request's ref move. The condemnation must
/// carry the time it was written, so the fence runs from then.
#[tokio::test(start_paused = true)]
async fn condemnation_is_stamped_when_written_not_when_condemn_started() {
    let w = World::new(8);
    let base = commit_file(8, &w.clean, None, "base.txt", "b\n", "base").await;
    w.meta.cas_ref("main", None, Some(base)).await.unwrap();
    let x = commit_file(8, &w.clean, Some(base), "x", "x\n", "x").await;
    let o = opts();
    let t = later();
    // 02:13 start, the rows written at 02:38.
    let clock = SlowMarkClock {
        first: std::sync::Mutex::new(Some(t)),
        then: t + 25 * 60,
    };
    changeset_sweep::condemn(&w.clean, &o, &clock)
        .await
        .unwrap();
    // 02:37: a request read X's fence state and saw nothing; at 02:43
    // collect runs; at 02:47 the request moves a ref to X.
    let collected = changeset_sweep::collect(&w.clean, &o, &TestClock::at(t + 30 * 60)).await;
    let ctx = leep_core::RefUpdateContext::new("cas");
    w.meta
        .cas_ref_logged("keep", None, Some(x), &ctx)
        .await
        .unwrap();
    assert!(
        stored(&w, x).await,
        "X deleted within a fence of its condemnation row being written: {collected:?}"
    );
    assert_roots_kept(8, &w).await;
}

/// Collect refuses to start within a fence of the end of the last condemn,
/// recorded in the flag row, whatever times the rows carry.
#[tokio::test(start_paused = true)]
async fn collect_refuses_within_a_fence_of_the_last_condemn() {
    let w = World::new(9);
    let base = commit_file(9, &w.clean, None, "base.txt", "b\n", "base").await;
    w.meta.cas_ref("main", None, Some(base)).await.unwrap();
    let x = commit_file(9, &w.clean, Some(base), "x", "x\n", "x").await;
    let o = opts();
    let t = later();
    changeset_sweep::condemn(&w.clean, &o, &TestClock::at(t))
        .await
        .unwrap();
    let e = changeset_sweep::collect(&w.clean, &o, &TestClock::at(t + 899))
        .await
        .unwrap_err();
    assert!(
        matches!(e, Error::Conflict(_)) && e.to_string().contains("--fence"),
        "{e}"
    );
    assert!(stored(&w, x).await);
    let r = changeset_sweep::collect(&w.clean, &o, &TestClock::at(t + 900))
        .await
        .unwrap();
    assert_eq!(r.deleted, 1, "{r:?}");
}

/// Review item 3: a client that posts a condemned changeset again (the
/// same body, so the same id) inside the fence was answered 200, but only
/// its parents were rescued, so collect deleted it and a later read was
/// 404. Storing it again must rescue the changeset itself.
#[tokio::test(start_paused = true)]
async fn reposting_a_condemned_changeset_rescues_it() {
    let w = World::new(10);
    let base = commit_file(10, &w.clean, None, "base.txt", "b\n", "base").await;
    w.meta.cas_ref("main", None, Some(base)).await.unwrap();
    let x = commit_file(10, &w.clean, Some(base), "x", "x\n", "x").await;
    let body = w.meta.get_changeset(&x).await.unwrap().unwrap();
    let o = opts();
    let t = later();
    changeset_sweep::condemn(&w.clean, &o, &TestClock::at(t))
        .await
        .unwrap();
    assert!(is_condemned_for_test(&w.clean, x).await);
    // A server whose cached flag is fresh, as after the 10 s TTL.
    let server = w.server_with(&FaultPlan::new(10));
    assert_eq!(server.create_changeset(body).await.unwrap(), x);
    let r = changeset_sweep::collect(&w.clean, &o, &TestClock::at(t + 901))
        .await
        .unwrap();
    assert!(stored(&w, x).await, "re-posted changeset deleted: {r:?}");
    w.clean.get_changeset(x).await.unwrap();
}

/// Review item 4: the backup fence held only for `gc --full`. An
/// incremental blob GC trusts its mark rows, but the trees of a changeset
/// that no blob GC ever marked have none, so once the sweep deleted it an
/// incremental collect freed them under a backup in flight. With a backup
/// fence, both marks keep them.
#[tokio::test(start_paused = true)]
async fn incremental_gc_keeps_trees_of_changesets_deleted_within_the_backup_fence() {
    use crate::gc::{self, GcOptions, Mark};
    let w = World::new(11);
    let base = commit_file(11, &w.clean, None, "base.txt", "b\n", "base").await;
    w.meta.cas_ref("main", None, Some(base)).await.unwrap();
    let gone = commit_file(11, &w.clean, Some(base), "only/here.txt", "unique\n", "g").await;
    let root = w.clean.root_tree(gone).await.unwrap();
    let t = later();
    assert_eq!(sweep(&w.clean, &opts(), t).await.deleted, 1);
    age_all(&w.blobs).await;
    let o = GcOptions {
        grace: Duration::from_secs(3600),
        fence: Duration::from_secs(600),
        backup_fence: Some(Duration::from_secs(DAY as u64)),
        ..GcOptions::default()
    };
    gc::condemn_with(&w.clean, &o, Mark::Incremental, &TestClock::at(t + 3600))
        .await
        .unwrap();
    gc::collect_with(&w.clean, &o, Mark::Incremental, &TestClock::at(t + 7200))
        .await
        .unwrap();
    assert!(
        w.blobs.contains(&root).await.unwrap(),
        "freed within the backup fence"
    );
    let late = t + 3 * DAY;
    gc::condemn_with(&w.clean, &o, Mark::Incremental, &TestClock::at(late))
        .await
        .unwrap();
    gc::collect_with(&w.clean, &o, Mark::Incremental, &TestClock::at(late + 3600))
        .await
        .unwrap();
    assert!(
        !w.blobs.contains(&root).await.unwrap(),
        "freed past the fence"
    );
}

/// A damaged flag value (a far-future time) must not hold collect off for
/// good: the next condemn writes its own end time, not the maximum with
/// what it read. Found by the 300-seed sweep, where damaged reads are
/// injected.
#[tokio::test(start_paused = true)]
async fn a_damaged_fence_flag_does_not_block_collect_for_good() {
    let w = World::new(12);
    let base = commit_file(12, &w.clean, None, "base.txt", "b\n", "base").await;
    w.meta.cas_ref("main", None, Some(base)).await.unwrap();
    let x = commit_file(12, &w.clean, Some(base), "x", "x\n", "x").await;
    let t = later();
    w.meta
        .put_derived(
            GC_FENCE_ACTIVE,
            &crate::changeset_gc::fence_flag_key(),
            Bytes::copy_from_slice(&(t + 100 * DAY).to_be_bytes()),
        )
        .await
        .unwrap();
    let r = sweep(&w.clean, &opts(), t).await;
    assert_eq!(r.deleted, 1, "{r:?}");
    assert!(!stored(&w, x).await);
}

/// The row stamp alone, without the end-time guard: the same slow condemn
/// as `condemnation_is_stamped_when_written_not_when_condemn_started`,
/// with the flag's end time cleared before collect (as a flag lost or
/// overwritten would leave it). Only the condemnation row's own write time
/// keeps X past collect.
#[tokio::test(start_paused = true)]
async fn the_row_stamp_alone_keeps_a_changeset_condemned_during_a_slow_mark() {
    let w = World::new(13);
    let base = commit_file(13, &w.clean, None, "base.txt", "b\n", "base").await;
    w.meta.cas_ref("main", None, Some(base)).await.unwrap();
    let x = commit_file(13, &w.clean, Some(base), "x", "x\n", "x").await;
    let o = opts();
    let t = later();
    let clock = SlowMarkClock {
        first: std::sync::Mutex::new(Some(t)),
        then: t + 25 * 60,
    };
    changeset_sweep::condemn(&w.clean, &o, &clock)
        .await
        .unwrap();
    w.meta
        .put_derived(
            GC_FENCE_ACTIVE,
            &crate::changeset_gc::fence_flag_key(),
            Bytes::copy_from_slice(&1i64.to_be_bytes()),
        )
        .await
        .unwrap();
    let r = changeset_sweep::collect(&w.clean, &o, &TestClock::at(t + 30 * 60))
        .await
        .unwrap();
    assert_eq!((r.deleted, r.fence_pending), (0, 1), "{r:?}");
    assert!(stored(&w, x).await);
}

/// A land whose blob writes, or whose ref move, stall past the sweep's
/// fence: a sweep that started after the batch had looked for one deletes
/// the changeset, which no ref reaches yet. The ref must not move at all
/// then. `Fault::Delay` sleeps before the call, so a move given up on is
/// never made here; one that applies after it was given up on is
/// `fault_tests::a_move_answered_too_late_is_found_by_its_land_id`.
#[tokio::test(start_paused = true)]
async fn a_land_that_outlasts_the_fence_does_not_move_the_ref() {
    for op in [Op::Put, Op::CasRef] {
        for rebase_onto in [false, true] {
            outlast_the_fence(op, rebase_onto).await;
        }
    }
}

async fn outlast_the_fence(op: Op, rebase_onto: bool) {
    let meta: Arc<dyn MetaStore> = Arc::new(leep_core::memory::MemoryMetaStore::new());
    let blobs: Arc<dyn BlobStore> = Arc::new(leep_core::memory::MemoryBlobStore::new());
    // As the server creates them: a land stores the trees.
    let r = Repo::new(blobs.clone(), meta.clone()).with_lazy_create_trees(true);
    let base = try_commit(&r, None, "base", "0", None).await.unwrap();
    assert_eq!(try_land(&r, base, None).await, Some(base));
    let cs = try_commit(&r, Some(base), "a", "1", None).await.unwrap();
    let o = opts();
    let plan = FaultPlan::new(1);
    plan.script(op, 1, Fault::Delay(o.fence * 2));
    let stalled = Repo::new(
        Arc::new(FaultyBlobStore::new(blobs, plan.clone())),
        Arc::new(FaultyMetaStore::new(meta.clone(), plan.clone())),
    )
    .with_lazy_create_trees(true);
    if rebase_onto {
        // Work of its own on the ref, to copy onto `cs`.
        let own = try_commit(&r, Some(base), "own", "2", None).await.unwrap();
        assert_eq!(try_land(&r, own, None).await, Some(own));
    }
    let before = meta.get_ref("main").await.unwrap();
    let land = tokio::spawn(async move {
        if rebase_onto {
            let moved = stalled.rebase_onto("main", cs, base, None, None).await;
            moved.map(|m| format!("{m:?}"))
        } else {
            stalled.land(cs, "main").await.map(|l| format!("{l:?}"))
        }
    });
    tokio::time::sleep(Duration::from_secs(1)).await;
    assert_eq!(
        plan.calls(op),
        1,
        "{op:?} {rebase_onto}: the land is under way"
    );
    let t = later();
    changeset_sweep::condemn(&r, &o, &TestClock::at(t))
        .await
        .unwrap();
    tokio::time::sleep(o.fence).await;
    let swept = changeset_sweep::collect(&r, &o, &TestClock::at(t + o.fence.as_secs() as i64 + 1))
        .await
        .unwrap();
    assert!(
        meta.get_changeset(&cs).await.unwrap().is_none(),
        "{swept:?}"
    );
    let answer = land.await.unwrap();
    assert_eq!(
        meta.get_ref("main").await.unwrap(),
        before,
        "main moved; answered {answer:?}"
    );
    for id in history(&r, before.unwrap()).await {
        assert!(
            meta.get_changeset(&id).await.unwrap().is_some(),
            "main reaches {id}, which the sweep deleted; answered {answer:?}"
        );
    }
    match op {
        // Its outcome is unknown to the land, so not "nothing moved".
        Op::CasRef => assert!(matches!(answer, Err(Error::Storage(_))), "{answer:?}"),
        _ => assert!(matches!(answer, Err(Error::Conflict(_))), "{answer:?}"),
    }
}

/// A clock that starts at `.0` and follows tokio's.
struct Ticking(i64, tokio::time::Instant);

#[async_trait::async_trait]
impl crate::gc::Clock for Ticking {
    fn now(&self) -> i64 {
        self.0 + self.1.elapsed().as_secs() as i64
    }
    async fn sleep(&self, d: Duration) {
        tokio::time::sleep(d).await;
    }
}

/// A sweep whose delete stalls past its lease, a writer that waits to build
/// on the changeset, and the next sweep, which lets the writer go on: the
/// stalled delete must not take the changeset then.
#[tokio::test(start_paused = true)]
async fn a_changeset_delete_held_past_the_lease_spares_a_later_child() {
    for sent in [false, true] {
        held_changeset_delete(sent).await;
    }
}

/// `sent`: the stalled delete had left the first sweep, and takes effect as
/// late as the next one waits for. The writer is then told that the parent
/// is gone, never that its child is stored.
async fn held_changeset_delete(sent: bool) {
    let origin = tokio::time::Instant::now();
    let shared: Arc<dyn MetaStore> = Arc::new(
        leep_core::memory::MemoryMetaStore::new()
            .with_lease_clock(Arc::new(move || origin.elapsed().as_millis() as i64)),
    );
    let blobs: Arc<dyn BlobStore> = Arc::new(leep_core::memory::MemoryBlobStore::new());
    let plan = FaultPlan::new(1);
    for call in 2..100 {
        plan.script(Op::Lease, call, Fault::Fail);
    }
    plan.script(
        Op::DeleteChangesets,
        1,
        Fault::Delay(Duration::from_secs(90)),
    );
    let stalled = Repo::new(
        blobs.clone(),
        Arc::new(FaultyMetaStore::new(shared.clone(), plan)),
    );
    let r = Repo::new(blobs, shared.clone());
    let victim = try_commit(&r, None, "a", "1", None).await.unwrap();
    let (t, o) = (later(), opts());
    let fence = o.fence.as_secs() as i64;
    changeset_sweep::condemn(&r, &o, &TestClock::at(t))
        .await
        .unwrap();
    // Writers know of the sweep by the time a collect may run.
    tokio::time::sleep(o.fence).await;
    let first = tokio::spawn({
        let o = o.clone();
        async move { changeset_sweep::collect(&stalled, &o, &TestClock::at(t + fence + 1)).await }
    });
    while shared
        .get_derived(CS_DOOM, &victim.0)
        .await
        .unwrap()
        .is_none()
    {
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    let child = tokio::spawn({
        let r = r.clone();
        async move {
            // Each gives up after 40 refusals, sooner than collect settles.
            for _ in 0..5 {
                if let Some(id) = try_commit(&r, Some(victim), "b", "2", None).await {
                    return Some(id);
                }
            }
            None
        }
    });
    tokio::time::sleep(crate::gc_lease::GC_LEASE_TTL + Duration::from_secs(1)).await;
    let clock = Ticking(t + fence + 62, tokio::time::Instant::now());
    changeset_sweep::condemn(&r, &o, &clock).await.unwrap();
    tokio::time::sleep(o.fence + Duration::from_secs(1)).await;
    let late = tokio::spawn({
        let (shared, wait) = (shared.clone(), o.fence - Duration::from_secs(1));
        async move {
            if sent {
                tokio::time::sleep(wait).await;
                let n = shared
                    .delete_changesets(&[victim], crate::gc_unreachable::PER_CHANGESET_KINDS)
                    .await
                    .unwrap();
                assert_eq!(n, 1, "it had something to take");
            }
        }
    });
    changeset_sweep::collect(&r, &o, &clock).await.unwrap();
    late.await.unwrap();
    assert!(first.await.unwrap().is_err());
    let child = child.await.unwrap();
    if sent {
        assert_eq!(child, None, "stored on a deleted parent");
        return;
    }
    let child = child.expect("the parent is kept");
    for id in [victim, child] {
        assert!(
            shared.get_changeset(&id).await.unwrap().is_some(),
            "{id} was deleted after its child was stored"
        );
    }
}

/// A sweep killed after it announced a delete and before it made it leaves
/// the changeset refusing writers, on its own and as a parent. The next
/// collect, with no condemn before it (`--collect-only`), lets them go on.
/// The sweep always did this; the test pins it beside the blob side, whose
/// collect did not.
#[tokio::test(start_paused = true)]
async fn a_collect_alone_clears_the_delete_of_a_killed_sweep() {
    for child in [false, true] {
        let origin = tokio::time::Instant::now();
        let shared: Arc<dyn MetaStore> = Arc::new(
            leep_core::memory::MemoryMetaStore::new()
                .with_lease_clock(Arc::new(move || origin.elapsed().as_millis() as i64)),
        );
        let blobs: Arc<dyn BlobStore> = Arc::new(leep_core::memory::MemoryBlobStore::new());
        let plan = FaultPlan::new(1);
        plan.script(
            Op::DeleteChangesets,
            1,
            Fault::Delay(Duration::from_secs(40)),
        );
        let killed = Repo::new(
            blobs.clone(),
            Arc::new(FaultyMetaStore::new(shared.clone(), plan)),
        );
        let r = Repo::new(blobs, shared.clone());
        let victim = try_commit(&r, None, "a", "1", None).await.unwrap();
        let write = || async {
            match child {
                true => try_commit(&r, Some(victim), "b", "2", None).await,
                false => try_commit(&r, None, "a", "1", None).await,
            }
        };
        let (t, o) = (later(), opts());
        let fence = o.fence.as_secs() as i64;
        changeset_sweep::condemn(&r, &o, &TestClock::at(t))
            .await
            .unwrap();
        tokio::time::sleep(o.fence).await;
        let run = tokio::spawn({
            let o = o.clone();
            async move { changeset_sweep::collect(&killed, &o, &TestClock::at(t + fence + 1)).await }
        });
        let doom = || async { shared.get_derived(CS_DOOM, &victim.0).await.unwrap() };
        while doom().await.is_none() {
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        run.abort();
        assert!(run.await.unwrap_err().is_cancelled());
        assert_eq!(doom().await.unwrap().last(), Some(&0), "still announced");
        assert!(shared.get_changeset(&victim).await.unwrap().is_some());

        assert_eq!(write().await, None, "child {child}: refused until settled");

        tokio::time::sleep(crate::gc_lease::GC_LEASE_TTL + Duration::from_secs(1)).await;
        let clock = Ticking(t + fence + 62, tokio::time::Instant::now());
        let report = changeset_sweep::collect(&r, &o, &clock).await.unwrap();
        assert_eq!(report.deleted, 0, "child {child}: {report:?}");
        assert_eq!(doom().await.unwrap().last(), Some(&1), "abandoned");
        let id = write().await.expect("the writer goes on");
        for id in [victim, id] {
            assert!(shared.get_changeset(&id).await.unwrap().is_some());
        }
    }
}

/// A land's copy is not always new: an attempt that stored it and moved
/// nothing leaves it behind, and the land sent again makes the same one. A
/// sweep that is deleting it then must not take it from under the ref, nor
/// the copies below it when a stack of two lands.
#[tokio::test(start_paused = true)]
async fn a_copy_left_by_an_earlier_attempt_is_kept_when_the_ref_moves_to_it() {
    for (rebase_onto, stack) in [(false, 1), (false, 2), (true, 1)] {
        let origin = tokio::time::Instant::now();
        let meta: Arc<dyn MetaStore> = Arc::new(
            leep_core::memory::MemoryMetaStore::new()
                .with_lease_clock(Arc::new(move || origin.elapsed().as_millis() as i64)),
        );
        let blobs: Arc<dyn BlobStore> = Arc::new(leep_core::memory::MemoryBlobStore::new());
        let r = Repo::new(blobs.clone(), meta.clone());
        let base = try_commit(&r, None, "base", "0", None).await.unwrap();
        assert_eq!(try_land(&r, base, None).await, Some(base));
        let head = try_commit(&r, Some(base), "head", "1", None).await.unwrap();
        assert_eq!(try_land(&r, head, None).await, Some(head));
        let mut stacked = vec![try_commit(&r, Some(base), "a", "2", None).await.unwrap()];
        if stack == 2 {
            stacked.push(
                try_commit(&r, Some(stacked[0]), "b", "3", None)
                    .await
                    .unwrap(),
            );
        }
        let cs = *stacked.last().unwrap();
        // Another ref keeps the change itself.
        meta.cas_ref("work", None, Some(cs)).await.unwrap();
        // The copies, stored and named by no ref: each changeset of the
        // stack onto the copy below it, as the land makes them.
        let rebase = |from, onto| {
            let r = &r;
            async move {
                let leep_core::api::RebaseResponse::Rebased { id } =
                    r.rebase(from, onto).await.unwrap()
                else {
                    panic!("conflicts")
                };
                id
            }
        };
        let mut copies = Vec::new();
        if rebase_onto {
            copies.push(rebase(head, cs).await);
        } else {
            let mut onto = head;
            for c in &stacked {
                onto = rebase(*c, onto).await;
                copies.push(onto);
            }
        }
        let copy = *copies.last().unwrap();

        let (o, t) = (opts(), later());
        changeset_sweep::condemn(&r, &o, &TestClock::at(t))
            .await
            .unwrap();
        for c in &copies {
            assert!(is_condemned_for_test(&r, *c).await, "stack {stack}");
        }
        tokio::time::sleep(o.fence).await;
        let plan = FaultPlan::new(1);
        plan.script(
            Op::DeleteChangesets,
            1,
            Fault::Delay(Duration::from_secs(5)),
        );
        let sweeper = Repo::new(
            blobs.clone(),
            Arc::new(FaultyMetaStore::new(meta.clone(), plan.clone())),
        );
        let collect = tokio::spawn({
            let (o, at) = (o.clone(), t + o.fence.as_secs() as i64 + 1);
            async move { changeset_sweep::collect(&sweeper, &o, &TestClock::at(at)).await }
        });
        while plan.calls(Op::DeleteChangesets) == 0 {
            assert!(!collect.is_finished());
            tokio::time::sleep(Duration::from_millis(1)).await;
        }
        let answer = if rebase_onto {
            let moved = r.rebase_onto("main", cs, base, None, None).await;
            format!("{moved:?}")
        } else {
            format!("{:?}", r.land(cs, "main").await)
        };
        collect.await.unwrap().unwrap();
        assert_eq!(meta.get_ref("main").await.unwrap(), Some(copy), "{answer}");
        for c in copies {
            assert!(
                meta.get_changeset(&c).await.unwrap().is_some(),
                "rebase_onto {rebase_onto}, stack {stack}: main reaches {c}, \
                 which the sweep deleted; {answer}"
            );
        }
    }
}

/// `o`, its copy `m` from `/v1/rebase`, which no ref holds, and `x` the
/// copy of `m` a land made on `review/r`, which then moved on, so only its
/// log keeps `x`; `main` moved too. Condemned: `m`, not `x`.
struct Chain {
    o: ChangesetId,
    o_body: Changeset,
    m: ChangesetId,
    x: ChangesetId,
    head: ChangesetId,
}

async fn condemned_chain(seed: u64, w: &World, t: i64) -> Chain {
    let cl = &w.clean;
    let base = commit_file(seed, cl, None, "base.txt", "b\n", "base").await;
    cl.land(base, "main").await.unwrap();
    cl.land(base, "review/r").await.unwrap();
    let r1 = commit_file(seed, cl, Some(base), "r1.txt", "r1\n", "r1").await;
    cl.land(r1, "review/r").await.unwrap();
    let o = commit_file(seed, cl, Some(base), "o.txt", "o\n", "o").await;
    let o_body = w.meta.get_changeset(&o).await.unwrap().unwrap();
    let RebaseResponse::Rebased { id: m } = cl.rebase(o, r1).await.unwrap() else {
        panic!("seed {seed}: rebase");
    };
    let r2 = commit_file(seed, cl, Some(r1), "r2.txt", "r2\n", "r2").await;
    cl.land(r2, "review/r").await.unwrap();
    let LandResponse::Landed { landed: x, .. } = cl.land(m, "review/r").await.unwrap() else {
        panic!("seed {seed}: land m");
    };
    assert_eq!(cl.rebased_origin(x).await.unwrap(), Some(m));
    assert_eq!(cl.rebased_origin(m).await.unwrap(), Some(o));
    w.meta.cas_ref("review/r", Some(x), Some(r2)).await.unwrap();
    let m1 = commit_file(seed, cl, Some(base), "m1.txt", "m1\n", "m1").await;
    cl.land(m1, "main").await.unwrap();
    changeset_sweep::condemn(cl, &opts(), &TestClock::at(t))
        .await
        .unwrap();
    assert!(
        is_condemned_for_test(cl, m).await,
        "seed {seed}: m is unreachable"
    );
    assert!(
        !is_condemned_for_test(cl, x).await,
        "seed {seed}: the log keeps x"
    );
    fence_log::take();
    Chain {
        o,
        o_body,
        m,
        x,
        head: m1,
    }
}

/// A collect at once eligible, spawned on `w`'s faults with jitter, after
/// fewer than `yields` yields of the caller's.
async fn racing_collect(
    seed: u64,
    w: &World,
    t: i64,
    salt: u64,
    yields: usize,
) -> tokio::task::JoinHandle<Result<changeset_sweep::SweepCollectReport>> {
    let o = opts();
    w.plan.jitter(3);
    let gc = w.server();
    let at = TestClock::at(t + o.fence.as_secs() as i64 + 1);
    let collect = tokio::spawn(async move { changeset_sweep::collect(&gc, &o, &at).await });
    let mut rng = Rng::new(seed ^ salt);
    for _ in 0..rng.below(yields) {
        tokio::task::yield_now().await;
    }
    collect
}

/// Whether collect deleted `m`, from the fence log. Collect announces a
/// delete, then reads the fence rows (its look) and deletes only what no
/// rescue reached by then; a writer rescues, then looks for an
/// announcement and waits it out. So a rescue of `m`, or the writer's use
/// of the chain (`began`, which a correct writer rescues before), that came
/// before collect's look must keep `m`: a delete then is the loss this
/// guards against and fails the test. A look first overtook the writer,
/// which then did what it does after the deletes.
fn overtaken(seed: u64, m: ChangesetId, began: Option<fence_log::Event>) -> bool {
    let events = fence_log::take();
    let at = |want: &dyn Fn(&fence_log::Event) -> bool| events.iter().position(want);
    if at(&|e| *e == fence_log::Event::Deleted(m)).is_none() {
        return false;
    }
    let looked = at(&|e| *e == fence_log::Event::Looked(m))
        .unwrap_or_else(|| panic!("seed {seed}: {m} deleted without a look: {events:?}"));
    if let Some(g) = at(&|e| *e == fence_log::Event::Rescued(m) || Some(*e) == began) {
        assert!(
            looked < g,
            "seed {seed}: {m} was deleted after the writer rescued or used it: {events:?}"
        );
    }
    true
}

/// `o` sent again, as a client that kept its body would, is answered
/// `copy`, through the chain: it does not land a second time.
async fn o_lands_once(seed: u64, w: &World, chain: &Chain, copy: ChangesetId) {
    assert!(
        stored(w, chain.m).await,
        "seed {seed}: the middle copy was deleted"
    );
    let server = w.server_with(&FaultPlan::new(seed));
    server.create_changeset(chain.o_body.clone()).await.unwrap();
    let again = server.land(chain.o, "main").await.unwrap();
    assert!(
        matches!(again, LandResponse::Landed { landed, .. } if landed == copy),
        "seed {seed}: o landed again: {again:?}"
    );
    assert_eq!(
        w.meta.get_ref("main").await.unwrap(),
        Some(copy),
        "seed {seed}"
    );
    assert_roots_kept(seed, w).await;
}

/// Most seeds must exercise the guarded case; the rest may not hide it.
fn mostly_kept(what: &str, kept: u32, overtook: u32, conflicts: u32) {
    eprintln!("{what}: kept {kept}, overtaken {overtook}, conflicts {conflicts}");
    if seeds().count() >= 20 {
        assert!(kept > 0, "{what}: no seed kept the chain");
        assert!(
            overtook + conflicts < kept,
            "{what}: kept {kept}, overtaken {overtook}, conflicts {conflicts}"
        );
    }
}

/// A land racing collect keeps its subject's chain of originals (ADR 0059
/// root 3). Landing `x` makes `c` on main, found from `o` only through
/// `x`'s row and then `m`'s. A collect whose own mark ran before the land
/// must not then delete `m`, or `o` lands a second time. The land and the
/// collect are interleaved at random.
#[tokio::test(start_paused = true)]
async fn a_land_racing_collect_keeps_the_chain_of_its_copy() {
    let (mut kept, mut overtook, mut conflicts) = (0, 0, 0);
    for seed in seeds() {
        let w = World::new(seed);
        let t = later();
        let chain = condemned_chain(seed, &w, t).await;
        let collect = racing_collect(seed, &w, t, 0x51c, 4).await;
        let server = w.server();
        let mut landed = Err(Error::Other("never tried".into()));
        for _ in 0..10 {
            landed = server.land(chain.x, "main").await;
            if !matches!(landed, Err(Error::Conflict(_))) {
                break;
            }
        }
        collect.await.unwrap().unwrap();
        let c = match landed {
            Ok(LandResponse::Landed { landed: c, .. }) => c,
            // Nothing landed; a 404 (for `x` or its chain) is a failure.
            Err(Error::Conflict(_)) => {
                conflicts += 1;
                fence_log::take();
                continue;
            }
            other => panic!("seed {seed}: {other:?}"),
        };
        if overtaken(seed, chain.m, Some(fence_log::Event::Replayed(chain.x))) {
            overtook += 1;
            continue;
        }
        kept += 1;
        o_lands_once(seed, &w, &chain, c).await;
    }
    mostly_kept("land", kept, overtook, conflicts);
}

const REF_MOVE_YIELDS: usize = 40;

/// A ref move onto `x` racing collect keeps its chain the same way: the
/// move brings `x` into main's scan window, and `o` landed later is found
/// through it.
#[tokio::test(start_paused = true)]
async fn a_ref_move_racing_collect_keeps_the_chain_of_its_target() {
    let (mut kept, mut overtook, mut conflicts) = (0, 0, 0);
    for seed in seeds() {
        let w = World::new(seed);
        let t = later();
        let chain = condemned_chain(seed, &w, t).await;
        let collect = racing_collect(seed, &w, t, 0x2e5, REF_MOVE_YIELDS).await;
        let mover = w.server();
        let ctx = leep_core::RefUpdateContext::new("undo");
        let mut moved = Err(Error::Other("never tried".into()));
        for _ in 0..10 {
            moved = mover
                .cas_ref_checked("main", Some(chain.head), Some(chain.x), &ctx)
                .await;
            if !matches!(moved, Err(Error::Conflict(_))) {
                break;
            }
        }
        collect.await.unwrap().unwrap();
        match moved {
            Ok(true) => {}
            Err(Error::Conflict(_)) => {
                conflicts += 1;
                fence_log::take();
                continue;
            }
            other => panic!("seed {seed}: {other:?}"),
        }
        if overtaken(seed, chain.m, Some(fence_log::Event::Moving(chain.x))) {
            overtook += 1;
            continue;
        }
        kept += 1;
        o_lands_once(seed, &w, &chain, chain.x).await;
    }
    mostly_kept("ref move", kept, overtook, conflicts);
}
