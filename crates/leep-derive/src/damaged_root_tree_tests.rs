//! A `root_tree` row that does not decode is computed for the read from
//! the changeset and its first parent's tree, in memory: reads and lands go
//! past it and write nothing they would not write with a good row (ADR
//! 0003, amendment of 2026-12-25). Only repair writes the row.

use bytes::Bytes;
use std::collections::BTreeMap;
use std::time::Instant;

use leep_core::api::LandResponse;
use leep_core::{Changeset, ChangesetId, Hash};

use crate::derived::{DerivedKind, RootTree};
use crate::tests::{commit, repo, text};
use crate::Repo;

fn landed(resp: &leep_core::Result<LandResponse>) -> Option<ChangesetId> {
    match resp {
        Ok(LandResponse::Landed { landed, .. }) => Some(*landed),
        _ => None,
    }
}

/// A handle on the same stores with nothing cached: a new process.
fn fresh(r: &Repo) -> Repo {
    Repo::new(r.blobs().clone(), r.meta().clone())
}

const BAD: &[u8] = b"bad";

async fn damage(r: &Repo, kind: &str, key: &Hash) {
    r.meta()
        .put_derived(kind, key, Bytes::from_static(BAD))
        .await
        .unwrap();
}

/// Every kind of row a changeset or tree may have.
fn all_kinds() -> Vec<&'static str> {
    let mut kinds: Vec<&'static str> = crate::integrity::kinds::kinds()
        .iter()
        .map(|k| k.name)
        .collect();
    kinds.push("created-by-v1");
    kinds
}

/// Every stored object and every row of [`all_kinds`], but the rows of
/// `skip` (the damaged ones).
async fn snapshot(r: &Repo, skip: &[ChangesetId]) -> (Vec<Hash>, Vec<(&'static str, Hash, Bytes)>) {
    let mut objects: Vec<Hash> = r
        .blobs()
        .list_page(None, usize::MAX)
        .await
        .unwrap()
        .into_iter()
        .map(|m| m.hash)
        .collect();
    objects.sort_unstable();
    let mut rows = Vec::new();
    for kind in all_kinds() {
        for (k, v) in r.meta().list_derived(kind, None, usize::MAX).await.unwrap() {
            if kind == RootTree::NAME && skip.iter().any(|s| s.0 == k) {
                continue;
            }
            rows.push((kind, k, v));
        }
    }
    (objects, rows)
}

/// `main`: base, y, a copy c of o, a squash landed as q, z. x is on base,
/// so its land replays onto z.
struct World {
    r: Repo,
    base: ChangesetId,
    y: ChangesetId,
    c: ChangesetId,
    q: ChangesetId,
    z: ChangesetId,
    x: ChangesetId,
}

async fn world() -> World {
    let r = repo();
    let base = commit(
        &r,
        &[],
        &[("base", Some("0\n")), ("d/k", Some("k\n"))],
        "base",
    )
    .await;
    r.land(base, "main").await.unwrap();
    let y = commit(&r, &[base], &[("y", Some("y\n"))], "y").await;
    r.land(y, "main").await.unwrap();
    let o = commit(&r, &[base], &[("o", Some("o\n"))], "o").await;
    let c = landed(&r.land(o, "main").await).unwrap();
    let s1 = commit(&r, &[base], &[("s1", Some("1\n"))], "s1").await;
    let s2 = commit(&r, &[s1], &[("d/s2", Some("2\n"))], "s2").await;
    let mut changes = r.get_changeset(s1).await.unwrap().changes;
    changes.extend(r.get_changeset(s2).await.unwrap().changes);
    let (sq, _) = r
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
    let q = landed(&r.land(sq, "main").await).unwrap();
    let z = commit(&r, &[q], &[("z", Some("z\n"))], "z").await;
    r.land(z, "main").await.unwrap();
    let x = commit(&r, &[base], &[("d/x", Some("x\n"))], "x").await;
    World {
        r,
        base,
        y,
        c,
        q,
        z,
        x,
    }
}

/// The land of x with good rows: what it lands, and its tree's files.
async fn good_land() -> (ChangesetId, Hash) {
    let w = world().await;
    let l = landed(&fresh(&w.r).land(w.x, "main").await).unwrap();
    (l, w.r.root_tree(l).await.unwrap())
}

/// Every stored row damaged alone, one at a time, of every kind: the land
/// of x, which replays onto `main`, lands the changeset and tree it lands
/// with good rows. Only rows that cannot be computed (changesets, tree
/// nodes, objects, refs, the ref log, land records) are not rows here.
#[tokio::test]
async fn a_land_goes_past_any_one_damaged_row() {
    let (want, want_root) = good_land().await;
    let mut tried = 0;
    for kind in all_kinds() {
        let w = world().await;
        let keys: Vec<Hash> =
            w.r.meta()
                .list_derived_keys(kind, None, usize::MAX)
                .await
                .unwrap();
        for key in keys {
            let w = world().await;
            damage(&w.r, kind, &key).await;
            let r = fresh(&w.r);
            let got = r.land(w.x, "main").await;
            assert_eq!(landed(&got), Some(want), "{kind} {key}: {got:?}");
            assert_eq!(
                fresh(&w.r).root_tree(want).await.unwrap(),
                want_root,
                "{kind} {key}"
            );
            tried += 1;
        }
    }
    eprintln!("{tried} rows damaged one at a time");
    assert!(tried >= 40, "{tried}");
}

/// The head of `main`, its first parent and the merge base damaged
/// together, and x itself: the land is the one with good rows, its files
/// are right, and every row and object it wrote is the good land's.
#[tokio::test]
async fn a_land_goes_past_damaged_root_tree_rows_of_the_head_and_its_parents() {
    let (want, want_root) = good_land().await;
    let good = world().await;
    landed(&good.r.land(good.x, "main").await).unwrap();
    for victims in 0..3 {
        let w = world().await;
        let bad: Vec<ChangesetId> = match victims {
            0 => vec![w.z, w.q],
            1 => vec![w.z, w.q, w.base],
            _ => vec![w.z, w.q, w.c, w.y, w.base, w.x],
        };
        for id in &bad {
            damage(&w.r, RootTree::NAME, &id.0).await;
        }
        let r = fresh(&w.r);
        assert_eq!(landed(&r.land(w.x, "main").await), Some(want), "{victims}");
        assert_eq!(r.root_tree(want).await.unwrap(), want_root);
        for (path, t) in [
            ("d/x", "x\n"),
            ("d/s2", "2\n"),
            ("z", "z\n"),
            ("d/k", "k\n"),
        ] {
            assert_eq!(text(&r, want, path).await.as_deref(), Some(t), "{path}");
        }
        assert_eq!(
            snapshot(&w.r, &bad).await,
            snapshot(&good.r, &bad).await,
            "{victims}: the same rows and objects"
        );
        for id in &bad {
            assert!(crate::derived::noted_damaged(RootTree::NAME, *id), "{id}");
            assert_eq!(
                w.r.meta().get_derived(RootTree::NAME, &id.0).await.unwrap(),
                Some(Bytes::from_static(BAD)),
                "a read wrote no row"
            );
        }
    }
}

/// A line of `n` changesets each changing a file; created lazily, most of
/// their trees are not stored (ADR 0069).
async fn line(r: &Repo, parent: Option<ChangesetId>, n: usize) -> Vec<ChangesetId> {
    let mut out = Vec::with_capacity(n);
    let mut at = parent;
    for i in 0..n {
        let f = format!("d{}/f{}", i % 7, i % 13);
        let body = format!("{i}\n");
        let id = commit(
            r,
            &at.into_iter().collect::<Vec<_>>(),
            &[(&f, Some(&body))],
            "c",
        )
        .await;
        out.push(id);
        at = Some(id);
    }
    out
}

/// 2,000 damaged rows in a line, the newest read: computed with a stack on
/// the heap, each root once, and nothing written. Prints what it costs.
#[tokio::test]
async fn a_run_of_damaged_root_tree_rows_is_computed_without_recursion() {
    let r = repo();
    let ids = line(&r, None, 2_100).await;
    let top = ids[2_059];
    let good = fresh(&r);
    let want = (
        good.root_tree(top).await.unwrap(),
        text(&good, top, "d1/f6").await,
        good.list_files(top, "").await.unwrap().len(),
    );
    for &id in &ids[60..2_060] {
        damage(&r, RootTree::NAME, &id.0).await;
    }
    let before = snapshot(&r, &[]).await;
    let bad = fresh(&r);
    let started = Instant::now();
    let root = bad.root_tree(top).await.unwrap();
    let took = started.elapsed();
    let got = (
        root,
        text(&bad, top, "d1/f6").await,
        bad.list_files(top, "").await.unwrap().len(),
    );
    eprintln!(
        "2,000 damaged root_tree rows: the newest computed in {took:?}; {} noted",
        (60..2_060)
            .filter(|&i| crate::derived::noted_damaged(RootTree::NAME, ids[i]))
            .count()
    );
    assert_eq!(got, want);
    assert_eq!(snapshot(&r, &[]).await, before, "reads wrote nothing");
    // A fresh handle reading the oldest damaged row's tree, too.
    let mid = ids[61];
    assert_eq!(
        fresh(&r).root_tree(mid).await.unwrap(),
        good.root_tree(mid).await.unwrap()
    );
}

/// A child created on a parent whose `root_tree` row (and its parent's)
/// does not decode, and a fast-forward of a ref to that parent, leave the
/// same rows and objects as with good rows.
#[tokio::test]
async fn a_child_or_fast_forward_of_a_damaged_root_tree_row_stores_what_a_good_one_does() {
    for ff in [false, true] {
        let (good, bad) = (repo(), repo());
        let a = line(&good, None, 20).await;
        let b = line(&bad, None, 20).await;
        assert_eq!(a, b);
        good.land(a[0], "main").await.unwrap();
        bad.land(b[0], "main").await.unwrap();
        let hit = [b[19], b[18]];
        for id in &hit {
            damage(&bad, RootTree::NAME, &id.0).await;
        }
        let bad = fresh(&bad);
        if ff {
            let l = landed(&good.land(a[19], "main").await).unwrap();
            assert_eq!(landed(&bad.land(b[19], "main").await), Some(l));
        } else {
            let x = commit(&good, &[a[19]], &[("d3/new", Some("n\n"))], "x").await;
            let y = commit(&bad, &[b[19]], &[("d3/new", Some("n\n"))], "x").await;
            assert_eq!(x, y);
            assert_eq!(
                fresh(&bad).root_tree(y).await.unwrap(),
                good.root_tree(x).await.unwrap()
            );
        }
        assert_eq!(
            snapshot(&bad, &hit).await,
            snapshot(&good, &hit).await,
            "ff {ff}"
        );
    }
}

/// 2,000 rows of one kind in a line, damaged and missing in turn: a missing
/// row is derived (and stored, as before), a damaged one computed, and the
/// two never nest one call in another per row, so the depth does not grow
/// with the run. For each of skiplist, generation and root_tree, on a
/// thread with a 1 MiB stack: a debug build needs 512 KiB for runs of 200
/// and of 2,000 alike, with or without the alternation (measured
/// 2026-12-25), so a depth that grew with the run would overflow it.
#[test]
fn alternating_damaged_and_missing_rows_are_read_without_deep_calls() {
    std::thread::Builder::new()
        .stack_size(1 << 20)
        .spawn(|| {
            tokio::runtime::Builder::new_current_thread()
                .enable_all()
                .build()
                .unwrap()
                .block_on(alternating_rows())
        })
        .unwrap()
        .join()
        .unwrap();
}

async fn alternating_rows() {
    use crate::derived::{Generation, Skiplist};
    for kind in [Skiplist::NAME, Generation::NAME, RootTree::NAME] {
        let r = repo();
        let ids = line(&r, None, 2_100).await;
        let top = ids[2_059];
        let side = commit(&r, &[ids[20]], &[("side", Some("s\n"))], "side").await;
        let good = fresh(&r);
        let want = (
            good.root_tree(top).await.unwrap(),
            good.generation(top).await.unwrap(),
            good.skiplist(top).await.unwrap(),
            good.merge_base(side, top).await.unwrap(),
        );
        for (n, &id) in ids[60..2_060].iter().enumerate() {
            if n % 2 == 0 {
                damage(&r, kind, &id.0).await;
            } else {
                r.meta()
                    .delete_derived_keys(&[kind], &[id.0])
                    .await
                    .unwrap();
            }
        }
        let bad = fresh(&r);
        let started = Instant::now();
        let got = (
            bad.root_tree(top).await.unwrap(),
            bad.generation(top).await.unwrap(),
            bad.skiplist(top).await.unwrap(),
            bad.merge_base(side, top).await.unwrap(),
        );
        eprintln!(
            "{kind}: 1,000 damaged and 1,000 missing rows read in {:?}",
            started.elapsed()
        );
        assert_eq!(got, want, "{kind}");
    }
}
