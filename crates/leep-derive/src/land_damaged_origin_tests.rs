//! A `rebased-origin-v1` row that does not decode in the land's scan window
//! fails only the lands whose chain its copy's claim reaches.

use bytes::Bytes;
use std::collections::BTreeMap;

use leep_core::api::LandResponse;
use leep_core::changeset::EXTRA_REBASED_FROM;
use leep_core::{ChangesetId, Error, Result};

use crate::land_batch_tests::{gated_repo, queue_in_order, release};
use crate::land_damaged_origin::REPAIR_COMMAND;
use crate::tests::{commit, repo};
use crate::Repo;

fn landed(resp: Result<LandResponse>) -> ChangesetId {
    match resp {
        Ok(LandResponse::Landed { landed, .. }) => landed,
        other => panic!("expected a land: {other:?}"),
    }
}

/// Refused for the damaged row of `copy`, naming it and the repair.
fn refused_for(resp: Result<LandResponse>, copy: ChangesetId) {
    match resp {
        Err(Error::Invalid(m)) => {
            assert!(m.contains(&copy.to_string()), "{m}");
            assert!(m.contains(REPAIR_COMMAND), "{m}");
        }
        other => panic!("expected a refusal for {copy}: {other:?}"),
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
}

async fn head(r: &Repo) -> ChangesetId {
    r.meta().get_ref("main").await.unwrap().unwrap()
}

/// `base` on main, then `y`, then `o` landed as the copy `c`.
struct Main {
    base: ChangesetId,
    o: ChangesetId,
    c: ChangesetId,
}

async fn main_with_a_copy(r: &Repo) -> Main {
    let base = commit(r, &[], &[("base", Some("0\n"))], "base").await;
    r.land(base, "main").await.unwrap();
    let o = commit(r, &[base], &[("o", Some("o\n"))], "o").await;
    let y = commit(r, &[base], &[("y", Some("y\n"))], "y").await;
    r.land(y, "main").await.unwrap();
    let c = landed(r.land(o, "main").await);
    assert_ne!(c, o, "o lands as a copy");
    Main { base, o, c }
}

/// The damaged row of a copy no land here is related to: lands go on, and
/// the row is counted once, not once per land.
#[tokio::test]
async fn an_unrelated_damaged_row_lets_lands_through_and_is_counted_once() {
    let r = repo();
    let m = main_with_a_copy(&r).await;
    damage(&r, m.c).await;
    let r = Repo::new(r.blobs().clone(), r.meta().clone());
    for name in ["d", "e"] {
        let x = commit(&r, &[m.base], &[(name, Some("x\n"))], name).await;
        let got = landed(r.land(x, "main").await);
        assert_eq!(head(&r).await, got);
        assert_ne!(got, x, "{name} is replayed onto the head");
    }
    let seen = r.land_queues.damaged_origins.lock().unwrap().clone();
    assert_eq!(seen.into_iter().collect::<Vec<_>>(), vec![m.c]);
}

/// The damaged row is the copy of the changeset landing again (a retry):
/// skipping it would land `o` twice.
#[tokio::test]
async fn a_damaged_row_on_the_copy_of_the_landed_changeset_refuses_it() {
    let r = repo();
    let m = main_with_a_copy(&r).await;
    // Undamaged, the retry is answered with the copy.
    assert_eq!(landed(r.land(m.o, "main").await), m.c);
    damage(&r, m.c).await;
    let r = Repo::new(r.blobs().clone(), r.meta().clone());
    refused_for(r.land(m.o, "main").await, m.c);
    assert_eq!(head(&r).await, m.c, "nothing moved");
}

/// The damaged row is the copy of a member of the landing stack: skipping
/// it would replay `o` under `q`.
#[tokio::test]
async fn a_damaged_row_on_the_copy_of_a_stack_member_refuses_the_land() {
    let r = repo();
    let m = main_with_a_copy(&r).await;
    let q = commit(&r, &[m.o], &[("q", Some("q\n"))], "q").await;
    damage(&r, m.c).await;
    let r = Repo::new(r.blobs().clone(), r.meta().clone());
    refused_for(r.land(q, "main").await, m.c);
    assert_eq!(head(&r).await, m.c, "nothing moved");
}

/// A copy of a copy: the damaged row is the middle copy's, so its claim
/// is all that leads from the ref back to `o`.
#[tokio::test]
async fn a_damaged_row_on_a_chain_back_to_the_landed_changeset_refuses_it() {
    let r = repo();
    let base = commit(&r, &[], &[("base", Some("0\n"))], "base").await;
    r.land(base, "main").await.unwrap();
    r.land(base, "review/x").await.unwrap();
    let x = commit(&r, &[base], &[("x", Some("x\n"))], "x").await;
    r.land(x, "review/x").await.unwrap();
    let o = commit(&r, &[base], &[("o", Some("o\n"))], "o").await;
    let c1 = landed(r.land(o, "review/x").await);
    let y = commit(&r, &[base], &[("y", Some("y\n"))], "y").await;
    r.land(y, "main").await.unwrap();
    let c2 = landed(r.land(c1, "main").await);
    assert_eq!(landed(r.land(o, "main").await), c2, "found through c1");
    damage(&r, c1).await;
    let r = Repo::new(r.blobs().clone(), r.meta().clone());
    refused_for(r.land(o, "main").await, c1);
    assert_eq!(head(&r).await, c2);
}

/// In one batch, only the land the damaged row is related to is refused.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn in_a_batch_only_the_related_land_is_refused() {
    let (r, gate) = gated_repo();
    let m = main_with_a_copy(&r).await;
    let q = commit(&r, &[m.o], &[("q", Some("q\n"))], "q").await;
    let d = commit(&r, &[m.base], &[("d", Some("d\n"))], "d").await;
    damage(&r, m.c).await;
    let (blocker, tasks) = queue_in_order(&r, &gate, m.base, &[(q, None), (d, None)]).await;
    release(&gate);
    blocker.await.unwrap().unwrap();
    let mut got = Vec::new();
    for t in tasks {
        got.push(t.await.unwrap());
    }
    let mut got = got.into_iter();
    refused_for(got.next().unwrap(), m.c);
    let d2 = landed(got.next().unwrap());
    assert_eq!(head(&r).await, d2);
    let cs = r.meta().get_changeset(&d2).await.unwrap().unwrap();
    assert_eq!(cs.parents, vec![m.c], "d alone, onto the copy");
}

/// A read that fails in the store is not a damaged row: the land fails.
#[tokio::test]
async fn a_store_error_on_a_row_in_the_window_fails_the_land() {
    let (r, gate) = gated_repo();
    let m = main_with_a_copy(&r).await;
    *gate.origin_fail.lock().unwrap() = Some(m.c.0);
    let r = Repo::new(r.blobs().clone(), r.meta().clone());
    let d = commit(&r, &[m.base], &[("d", Some("d\n"))], "d").await;
    match r.land(d, "main").await {
        Err(Error::Storage(_)) => {}
        other => panic!("expected the store's error: {other:?}"),
    }
    assert_eq!(head(&r).await, m.c);
}

/// A changeset like `like` (its author, timestamp and message, or another
/// message), on `parent`, writing `path`, with `claim` as its
/// `leep.rebased_from`.
async fn alike(
    r: &Repo,
    like: ChangesetId,
    parent: ChangesetId,
    path: &str,
    same: bool,
    claim: Option<ChangesetId>,
) -> ChangesetId {
    let mut cs = r.get_changeset(like).await.unwrap();
    let change = cs.changes.values().next().unwrap().clone();
    cs.parents = vec![parent];
    cs.changes = BTreeMap::from([(leep_core::RepoPath::new(path).unwrap(), change)]);
    cs.extra = BTreeMap::new();
    if let Some(c) = claim {
        cs.extra.insert(EXTRA_REBASED_FROM.into(), c.to_string());
    }
    if !same {
        cs.message = format!("not {}", cs.message);
    }
    r.create_changeset(cs).await.unwrap()
}

/// A damaged row on a changeset with no claim to read: refused when it
/// looks like the changeset landing (a copy keeps its author, timestamp
/// and message), let through when it does not.
#[tokio::test]
async fn a_damaged_row_without_a_claim_refuses_a_land_it_looks_like() {
    for same in [true, false] {
        let r = repo();
        let m = main_with_a_copy(&r).await;
        let d = alike(&r, m.o, m.c, "d", same, None).await;
        assert_eq!(landed(r.land(d, "main").await), d, "a fast-forward");
        damage(&r, d).await;
        let r = Repo::new(r.blobs().clone(), r.meta().clone());
        let p = commit(&r, &[m.base], &[("p", Some("p\n"))], "p").await;
        let got = r.land(p, "main").await;
        if same {
            // `p` does not look like `d`: it lands.
            landed(got);
            // `o` does.
            let r2 = Repo::new(r.blobs().clone(), r.meta().clone());
            let o2 = alike(&r2, m.o, m.base, "o2", true, None).await;
            refused_for(r2.land(o2, "main").await, d);
        } else {
            landed(got);
            let r2 = Repo::new(r.blobs().clone(), r.meta().clone());
            let o2 = alike(&r2, m.o, m.base, "o2", true, None).await;
            landed(r2.land(o2, "main").await);
        }
    }
}

/// A damaged row whose claim leads, past the chain's cap, to the changeset
/// landing: what lies past the cap is not read, so the land is refused
/// because the damaged row's changeset looks like it.
#[tokio::test]
async fn a_damaged_row_whose_chain_runs_past_the_cap_refuses_a_land_it_looks_like() {
    let r = repo();
    let m = main_with_a_copy(&r).await;
    let o2 = alike(&r, m.o, m.base, "o2", true, None).await;
    // A chain of rows longer than the cap, ending at `o2`.
    let n = crate::signatures::MAX_REBASE_CHAIN + 2;
    let mut links = Vec::new();
    for i in 0..n {
        let path = format!("l{i}");
        links.push(commit(&r, &[m.base], &[(&path, Some("l\n"))], "link").await);
    }
    let mut to: Vec<ChangesetId> = links[1..].to_vec();
    to.push(o2);
    for (from, to) in links.iter().zip(to) {
        r.meta()
            .put_derived(
                crate::REBASED_ORIGIN_KIND,
                &from.0,
                Bytes::copy_from_slice(&to.0 .0),
            )
            .await
            .unwrap();
    }
    let d = alike(&r, m.o, m.c, "d", true, Some(links[0])).await;
    assert_eq!(landed(r.land(d, "main").await), d);
    damage(&r, d).await;
    let r = Repo::new(r.blobs().clone(), r.meta().clone());
    refused_for(r.land(o2, "main").await, d);
}

/// A stack scans once per member; the damaged row, its changeset's claim
/// and the chain behind it are read once for the whole land.
#[tokio::test]
async fn a_stack_reads_a_damaged_row_once() {
    let (r, gate) = gated_repo();
    let m = main_with_a_copy(&r).await;
    damage(&r, m.c).await;
    let mut tip = m.base;
    for i in 0..50 {
        tip = commit(&r, &[tip], &[(&format!("s{i}"), Some("s\n"))], "s").await;
    }
    let r = Repo::new(r.blobs().clone(), r.meta().clone());
    gate.origin_reads.lock().unwrap().clear();
    landed(r.land(tip, "main").await);
    let reads = gate.origin_reads.lock().unwrap().clone();
    let of = |id: ChangesetId| reads.iter().filter(|k| **k == id.0).count();
    assert_eq!(of(m.c), 1, "the damaged row");
    assert!(of(m.o) <= 1, "its claim's row, read {} times", of(m.o));
}

/// A row that changes between the repair's read and its swap is left as
/// it is now and reported.
#[tokio::test]
async fn a_repair_that_loses_its_swap_leaves_the_new_row() {
    let (r, gate) = gated_repo();
    let m = main_with_a_copy(&r).await;
    damage(&r, m.c).await;
    let theirs = Bytes::copy_from_slice(&m.base.0 .0);
    *gate.origin_swap_race.lock().unwrap() = Some(theirs.clone());
    let report = crate::integrity::repair_rebased_origins(&r, false)
        .await
        .unwrap();
    assert_eq!(report.rewritten, 0, "{report:?}");
    assert_eq!(report.failed.len(), 1, "{report:?}");
    assert_eq!(report.failed[0].copy, m.c);
    let row = r
        .meta()
        .get_derived(crate::REBASED_ORIGIN_KIND, &m.c.0)
        .await;
    assert_eq!(row.unwrap(), Some(theirs));
}

/// The sync lookup has no batch staging to keep what it read: across 50
/// ids the damaged row is read from the store once.
#[tokio::test]
async fn a_sync_lookup_reads_a_damaged_row_once() {
    let (r, gate) = gated_repo();
    let m = main_with_a_copy(&r).await;
    damage(&r, m.c).await;
    let mut ids = Vec::new();
    let mut tip = m.base;
    for i in 0..50 {
        tip = commit(&r, &[tip], &[(&format!("s{i}"), Some("s\n"))], "s").await;
        ids.push(tip);
    }
    let r = Repo::new(r.blobs().clone(), r.meta().clone());
    gate.origin_reads.lock().unwrap().clear();
    let found = r.landed_copies(m.c, &ids).await.unwrap();
    assert!(found.iter().all(Option::is_none));
    let reads = gate.origin_reads.lock().unwrap().clone();
    let of = |id: ChangesetId| reads.iter().filter(|k| **k == id.0).count();
    assert_eq!(of(m.c), 1, "the damaged row");
    assert!(of(m.o) <= 1, "its claim's row, read {} times", of(m.o));
}
