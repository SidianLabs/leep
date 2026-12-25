//! An ancestry row (`skiplist`, `generation`) that does not decode is
//! computed from the parents for the read, so it fails no land or ancestry
//! query (ADR 0003, amendment of 2026-12-25). Only repair writes the row.

use bytes::Bytes;
use std::collections::BTreeMap;
use std::time::Instant;

use leep_core::api::LandResponse;
use leep_core::{Changeset, ChangesetId};

use crate::derived::{DerivedKind, Generation, Skiplist};
use crate::tests::{commit, repo};
use crate::Repo;

fn landed(resp: leep_core::Result<LandResponse>) -> ChangesetId {
    match resp {
        Ok(LandResponse::Landed { landed, .. }) => landed,
        other => panic!("expected a land: {other:?}"),
    }
}

/// A handle on the same stores with nothing cached: a new process.
fn fresh(r: &Repo) -> Repo {
    Repo::new(r.blobs().clone(), r.meta().clone())
}

const SHORT: &[u8] = b"bad";

/// Rows that do not decode: too short, generations that do not descend,
/// and a list naming its own changeset.
fn damaged(id: ChangesetId) -> [Bytes; 3] {
    let e = |b: u8, g: u64| crate::derived::SkipEntry {
        id: ChangesetId(leep_core::Hash([b; 32])),
        generation: g,
    };
    let mut own = Skiplist::encode(&[e(1, 3)]).to_vec();
    own[..32].copy_from_slice(id.0.as_bytes());
    [
        Bytes::from_static(SHORT),
        Skiplist::encode(&[e(1, 3), e(2, 5)]),
        Bytes::from(own),
    ]
}

async fn damage(r: &Repo, id: ChangesetId, row: Bytes) {
    r.meta()
        .put_derived(Skiplist::NAME, &id.0, row)
        .await
        .unwrap();
}

async fn empty_chain(r: &Repo, parent: Option<ChangesetId>, n: usize) -> Vec<ChangesetId> {
    let mut out = Vec::with_capacity(n);
    let mut at = parent;
    for i in 0..n {
        let id = r
            .create_changeset(Changeset {
                parents: at.into_iter().collect(),
                author: "t".into(),
                timestamp: 1_700_000_000,
                message: format!("c{i}"),
                changes: BTreeMap::new(),
                extra: BTreeMap::new(),
            })
            .await
            .unwrap();
        out.push(id);
        at = Some(id);
    }
    out
}

/// `main`: base, y, a copy c of o, z. A land of x from base replays onto
/// it; with the row of y, c or z damaged in any of the three ways, it lands
/// as it does with good rows, and the row is noted once.
#[tokio::test]
async fn a_land_goes_past_a_damaged_skiplist_row() {
    for victim in 0..3 {
        for way in 0..3 {
            let r = repo();
            let base = commit(&r, &[], &[("base", Some("0\n"))], "base").await;
            r.land(base, "main").await.unwrap();
            let y = commit(&r, &[base], &[("y", Some("y\n"))], "y").await;
            r.land(y, "main").await.unwrap();
            let o = commit(&r, &[base], &[("o", Some("o\n"))], "o").await;
            let c = landed(r.land(o, "main").await);
            let z = commit(&r, &[c], &[("z", Some("z\n"))], "z").await;
            r.land(z, "main").await.unwrap();
            let x = commit(&r, &[base], &[("x", Some("x\n"))], "x").await;
            let good = fresh(&r);
            let want = landed(good.land(x, "main").await);
            // Undo: the same land again on the damaged store.
            let head = r.meta().get_ref("main").await.unwrap();
            assert!(r.meta().cas_ref("main", head, Some(z)).await.unwrap());
            let id = [y, c, z][victim];
            damage(&r, id, damaged(id)[way].clone()).await;
            let r = fresh(&r);
            assert_eq!(
                landed(r.land(x, "main").await),
                want,
                "victim {victim} way {way}"
            );
            assert!(
                crate::derived::noted_damaged(Skiplist::NAME, id),
                "{id} noted"
            );
        }
    }
}

/// 2,000 damaged rows in a line on the first-parent chain: answered with a
/// stack on the heap, each list computed once. Prints what it costs.
#[tokio::test]
async fn a_run_of_damaged_rows_is_computed_without_recursion() {
    let r = repo();
    let ids = empty_chain(&r, None, 2_100).await;
    // The newest damaged row: reading it needs every list below it.
    let tip = ids[2_059];
    let side = empty_chain(&r, Some(ids[20]), 1).await[0];
    let good = fresh(&r);
    let want = (
        good.is_ancestor(ids[3], tip).await.unwrap(),
        good.merge_base(side, tip).await.unwrap(),
        good.skiplist(tip).await.unwrap(),
    );
    for &id in &ids[60..2_060] {
        damage(&r, id, Bytes::from_static(SHORT)).await;
    }
    let r = fresh(&r);
    let started = Instant::now();
    let got = (
        r.is_ancestor(ids[3], tip).await.unwrap(),
        r.merge_base(side, tip).await.unwrap(),
        r.skiplist(tip).await.unwrap(),
    );
    let took = started.elapsed();
    eprintln!(
        "2,000 damaged rows: is_ancestor, merge_base and the tip's list in {took:?}; \
         {} lists computed",
        (60..2_060)
            .filter(|&i| crate::derived::noted_damaged(Skiplist::NAME, ids[i]))
            .count()
    );
    assert_eq!(got, want);
    // Nothing was written.
    assert_eq!(
        r.meta()
            .get_derived(Skiplist::NAME, &ids[100].0)
            .await
            .unwrap(),
        Some(Bytes::from_static(SHORT))
    );
}

/// A child created on a parent whose row does not decode stores the row it
/// would store with a good parent row.
#[tokio::test]
async fn a_child_of_a_damaged_row_stores_its_true_row() {
    for way in 0..3 {
        let (good, bad) = (repo(), repo());
        let a = empty_chain(&good, None, 40).await;
        let b = empty_chain(&bad, None, 40).await;
        assert_eq!(a, b);
        for &i in &[39usize, 38, 31] {
            damage(&bad, b[i], damaged(b[i])[way].clone()).await;
        }
        let bad = fresh(&bad);
        let x = empty_chain(&good, Some(a[39]), 1).await[0];
        let y = empty_chain(&bad, Some(b[39]), 1).await[0];
        assert_eq!(x, y);
        assert_eq!(
            bad.meta().get_derived(Skiplist::NAME, &y.0).await.unwrap(),
            good.meta().get_derived(Skiplist::NAME, &x.0).await.unwrap(),
            "way {way}"
        );
    }
}

/// Every kind of row a land reads in its window, damaged on each changeset
/// of `main` that has one: an unrelated land that replays lands as with
/// good rows. `main`: base, y, a copy c of o, a squash landed as q, z.
#[tokio::test]
async fn a_land_goes_past_any_damaged_row_in_its_window() {
    use leep_core::squash_of::{SQUASH_LOOKS_KIND, SQUASH_OF_KIND};
    let kinds = [
        Skiplist::NAME,
        "generation",
        crate::REBASED_ORIGIN_KIND,
        SQUASH_OF_KIND,
        SQUASH_LOOKS_KIND,
    ];
    let mut damaged_rows = 0;
    for victim in 0..4 {
        for kind in kinds {
            let r = repo();
            let base = commit(&r, &[], &[("base", Some("0\n"))], "base").await;
            r.land(base, "main").await.unwrap();
            let y = commit(&r, &[base], &[("y", Some("y\n"))], "y").await;
            r.land(y, "main").await.unwrap();
            let o = commit(&r, &[base], &[("o", Some("o\n"))], "o").await;
            let c = landed(r.land(o, "main").await);
            let s1 = commit(&r, &[base], &[("s1", Some("1\n"))], "s1").await;
            let s2 = commit(&r, &[s1], &[("s2", Some("2\n"))], "s2").await;
            let mut changes = r.get_changeset(s1).await.unwrap().changes;
            changes.extend(r.get_changeset(s2).await.unwrap().changes);
            let (sq, row) = r
                .create_squash(
                    Changeset {
                        parents: vec![base],
                        author: "t".into(),
                        timestamp: 9,
                        message: "squash".into(),
                        changes,
                        extra: BTreeMap::new(),
                    },
                    s2,
                    None,
                )
                .await
                .unwrap();
            assert!(row.is_some());
            let q = landed(r.land(sq, "main").await);
            let z = commit(&r, &[q], &[("z", Some("z\n"))], "z").await;
            r.land(z, "main").await.unwrap();
            let x = commit(&r, &[base], &[("x", Some("x\n"))], "x").await;
            let id = [y, c, q, z][victim];
            if r.meta().get_derived(kind, &id.0).await.unwrap().is_none() {
                continue;
            }
            let want = landed(fresh(&r).land(x, "main").await);
            let head = r.meta().get_ref("main").await.unwrap();
            assert!(r.meta().cas_ref("main", head, Some(z)).await.unwrap());
            damage_kind(&r, kind, id).await;
            damaged_rows += 1;
            let got = fresh(&r).land(x, "main").await;
            assert_eq!(landed(got), want, "{kind} of victim {victim}");
        }
    }
    // Skiplist and generation on all four, the copies' links, q's squash rows.
    assert!(damaged_rows >= 12, "{damaged_rows}");
}

async fn damage_kind(r: &Repo, kind: &str, id: ChangesetId) {
    r.meta()
        .put_derived(kind, &id.0, Bytes::from_static(SHORT))
        .await
        .unwrap();
}

/// 2,000 damaged generation rows in a line: computed with a stack on the
/// heap, nothing written. Prints what it costs.
#[tokio::test]
async fn a_run_of_damaged_generation_rows_is_computed_without_recursion() {
    let r = repo();
    let ids = empty_chain(&r, None, 2_100).await;
    let top = ids[2_059];
    let side = empty_chain(&r, Some(ids[20]), 1).await[0];
    let good = fresh(&r);
    let want = (
        good.generation(top).await.unwrap(),
        good.is_ancestor(ids[3], top).await.unwrap(),
        good.merge_base(side, top).await.unwrap(),
    );
    for &id in &ids[60..2_060] {
        r.meta()
            .put_derived(Generation::NAME, &id.0, Bytes::from_static(SHORT))
            .await
            .unwrap();
    }
    let r = fresh(&r);
    let started = Instant::now();
    let got = (
        r.generation(top).await.unwrap(),
        r.is_ancestor(ids[3], top).await.unwrap(),
        r.merge_base(side, top).await.unwrap(),
    );
    let took = started.elapsed();
    eprintln!(
        "2,000 damaged generation rows: generation, is_ancestor and merge_base in {took:?}; \
         {} computed",
        (60..2_060)
            .filter(|&i| crate::derived::noted_damaged(Generation::NAME, ids[i]))
            .count()
    );
    assert_eq!(got, want);
    assert_eq!(want.0, 2_060);
    assert_eq!(
        r.meta()
            .get_derived(Generation::NAME, &ids[100].0)
            .await
            .unwrap(),
        Some(Bytes::from_static(SHORT))
    );
}

/// Every derived row a changeset has, byte for byte.
async fn rows_of(r: &Repo, id: ChangesetId) -> Vec<(&'static str, Option<Bytes>)> {
    let mut out = Vec::new();
    for k in crate::integrity::kinds::kinds() {
        out.push((k.name, r.meta().get_derived(k.name, &id.0).await.unwrap()));
    }
    out
}

/// A child created on a parent whose generation row (and its parent's)
/// does not decode is a write: it stores the rows it stores with good
/// parent rows, byte for byte.
#[tokio::test]
async fn a_child_of_a_damaged_generation_row_stores_its_true_rows() {
    let (good, bad) = (repo(), repo());
    let a = empty_chain(&good, None, 40).await;
    let b = empty_chain(&bad, None, 40).await;
    assert_eq!(a, b);
    for &i in &[39usize, 38] {
        bad.meta()
            .put_derived(Generation::NAME, &b[i].0, Bytes::from_static(SHORT))
            .await
            .unwrap();
    }
    let bad = fresh(&bad);
    let x = commit(&good, &[a[39]], &[("f", Some("1\n"))], "x").await;
    let y = commit(&bad, &[b[39]], &[("f", Some("1\n"))], "x").await;
    assert_eq!(x, y);
    assert_eq!(rows_of(&bad, y).await, rows_of(&good, x).await);
    assert_eq!(
        bad.meta()
            .get_derived(Generation::NAME, &y.0)
            .await
            .unwrap(),
        Some(Bytes::copy_from_slice(&41u64.to_be_bytes()))
    );
}
