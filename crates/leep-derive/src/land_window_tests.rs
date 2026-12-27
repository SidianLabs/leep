//! The window answers what the full scan answers, for any head and however
//! it moved there, and `is_ancestor`, which stops at the newest merge, what
//! the ancestor sets say (ADR 0152).

use std::collections::HashSet;

use bytes::Bytes;
use leep_core::api::{LandResponse, MergeResponse, RebaseResponse};
use leep_core::ChangesetId;

use crate::land::LANDED_COPY_SCAN;
use crate::land_batch_tests::{gated_repo, queue_in_order, release};
use crate::land_damaged_origin::Origins;
use crate::landed_copy_tests::on_ref;
use crate::tests::{commit, merge_req, repo};
use crate::Repo;

struct Rng(u64);

impl Rng {
    fn below(&mut self, n: usize) -> usize {
        self.0 ^= self.0 << 13;
        self.0 ^= self.0 >> 7;
        self.0 ^= self.0 << 17;
        (self.0 % n as u64) as usize
    }
}

async fn row(r: &Repo, id: ChangesetId, value: &[u8]) {
    let value = Bytes::copy_from_slice(value);
    r.meta()
        .put_derived(crate::REBASED_ORIGIN_KIND, &id.0, value)
        .await
        .unwrap();
}

/// How many random histories to try; more with `LEEP_LAND_WINDOW_SEEDS`.
fn seeds() -> u64 {
    std::env::var("LEEP_LAND_WINDOW_SEEDS")
        .ok()
        .and_then(|v| v.parse().ok())
        .unwrap_or(60)
}

/// The server's copy of `cs` onto `onto`.
async fn copy(r: &Repo, cs: ChangesetId, onto: ChangesetId) -> ChangesetId {
    match r.rebase(cs, onto).await.unwrap() {
        RebaseResponse::Rebased { id } => id,
        other => panic!("{other:?}"),
    }
}

/// Both answers for `cs` below `head`; whether the window gave one, and
/// whether it was a copy.
async fn agree(
    r: &Repo,
    cs: ChangesetId,
    head: ChangesetId,
    kept: &mut Origins,
    what: &str,
) -> (bool, bool) {
    let floor = r.generation(cs).await.unwrap();
    let got = r.window_copy(cs, floor, head, kept).await;
    let want = r
        .scan_for_copy(cs, Some(floor), head, &mut Origins::default())
        .await;
    if let Some(got) = got {
        assert_eq!(Some(got), want.ok(), "{what}: {cs} below {head}");
    }
    (got.is_some(), got.flatten().is_some())
}

#[tokio::test]
async fn the_window_agrees_with_the_scan_on_random_histories() {
    let (mut told, mut copies, mut untold) = (0, 0, 0);
    for seed in 0..seeds() {
        let r = repo();
        let mut g = Rng(seed.wrapping_mul(0x9e37_79b9_7f4a_7c15) | 1);
        let base = commit(&r, &[], &[("f", Some("0\n"))], "base").await;
        r.land(base, "main").await.unwrap();
        let (mut nodes, mut heads) = (vec![base], vec![base]);
        // Some histories hold no merge and no damage, as most stretches do.
        let kinds = if seed % 3 == 0 { 7 } else { 10 };
        for n in 0..70 {
            let at = nodes[g.below(nodes.len())];
            let other = nodes[g.below(nodes.len())];
            let made = match g.below(kinds) {
                0..=2 => {
                    let file = format!("p{n}");
                    Some(commit(&r, &[at], &[(&file, Some("x\n"))], &format!("c{n}")).await)
                }
                3..=6 => match r.land(at, "main").await {
                    Ok(LandResponse::Landed { landed, .. }) => {
                        heads.push(landed);
                        Some(landed)
                    }
                    _ => None,
                },
                7 => match r.merge(merge_req(at, other)).await {
                    Ok(MergeResponse::Merged { id }) => Some(id),
                    _ => None,
                },
                8 => match r.rebase(at, other).await {
                    Ok(RebaseResponse::Rebased { id }) => Some(id),
                    _ => None,
                },
                _ => {
                    if g.below(4) == 0 {
                        row(&r, at, b"bad").await;
                    }
                    None
                }
            };
            nodes.extend(made.filter(|id| !nodes.contains(id)));
        }
        let mut kept = Origins::default();
        // The ref's heads in order, as a batch meets them, then any others.
        let anywhere: Vec<_> = (0..20).map(|_| nodes[g.below(nodes.len())]).collect();
        for h in heads.into_iter().chain(anywhere) {
            for _ in 0..3 {
                let cs = nodes[g.below(nodes.len())];
                let (t, c) = agree(&r, cs, h, &mut kept, &format!("seed {seed}")).await;
                told += usize::from(t);
                copies += usize::from(c);
                untold += usize::from(!t);
            }
        }
    }
    assert!(
        told > 1_000 && copies > 100 && untold > 100,
        "{told} {copies} {untold}"
    );
}

/// Stacks off old bases, of which the server copied a member here and there
/// onto the ref: its head is then often lower than what is asked about, and
/// may itself be the copy. Each head is asked several questions, the first
/// low, on one window.
#[tokio::test]
async fn the_window_agrees_with_the_scan_below_low_heads() {
    let (mut told, mut head_is_copy, mut after_another) = (0, 0, 0);
    for seed in 0..seeds() {
        let r = repo();
        let mut g = Rng(seed.wrapping_mul(0x9e37_79b9_7f4a_7c15) | 1);
        let base = commit(&r, &[], &[("f", Some("0\n"))], "base").await;
        let (mut nodes, mut heads) = (vec![base], vec![base]);
        for n in 0..8 {
            let mut stack = Vec::new();
            let mut at = nodes[g.below(nodes.len())];
            for m in 0..1 + g.below(5) {
                let file = format!("p{n}.{m}");
                at = commit(&r, &[at], &[(&file, Some("x\n"))], &file).await;
                stack.push(at);
            }
            nodes.extend(&stack);
            // The ref goes on from its head, or back to an older one.
            let mut head = heads[heads.len() - 1 - g.below(2.min(heads.len()))];
            for &cs in &stack {
                if g.below(3) == 0 {
                    head = copy(&r, cs, head).await;
                    heads.push(head);
                    nodes.push(head);
                }
            }
        }
        let mut kept = Origins::default();
        for h in heads {
            let mut ask = vec![base, nodes[g.below(nodes.len())]];
            // What the head and its parent copy, among the rest.
            let mut near = Some(h);
            for _ in 0..2 {
                if let Some(id) = near {
                    ask.extend(r.rebased_origin(id).await.unwrap());
                    ask.push(nodes[g.below(nodes.len())]);
                    near = r.parents(id).await.unwrap().first().copied();
                }
            }
            let high = r.generation(h).await.unwrap();
            for (i, cs) in ask.into_iter().enumerate() {
                let (t, _) = agree(&r, cs, h, &mut kept, &format!("seed {seed}")).await;
                told += usize::from(t);
                if r.rebased_origin(h).await.unwrap() == Some(cs)
                    && r.generation(cs).await.unwrap() >= high
                {
                    head_is_copy += 1;
                    after_another += usize::from(i > 0);
                }
            }
        }
    }
    assert!(
        told > 500 && head_is_copy > 50 && after_another > 50,
        "{told} {head_is_copy} {after_another}"
    );
}

/// `main` at a copy of the third of a stack whose first two it left out, no
/// higher than the original: `[q1, q2, p, copy of p, x]`, where the copy's
/// parent is a copy of `x`.
async fn picked_from_a_stack(r: &Repo) -> [ChangesetId; 5] {
    let base = commit(r, &[], &[("f", Some("0\n"))], "base").await;
    let n = commit(r, &[base], &[("n", Some("n\n"))], "n").await;
    let x = commit(r, &[base], &[("x", Some("x\n"))], "x").await;
    let q1 = commit(r, &[base], &[("q1", Some("1\n"))], "q1").await;
    let q2 = commit(r, &[q1], &[("q2", Some("2\n"))], "q2").await;
    let p = commit(r, &[q2], &[("p", Some("p\n"))], "p").await;
    let m = copy(r, x, n).await;
    let head = copy(r, p, m).await;
    assert_eq!(
        r.generation(head).await.unwrap(),
        r.generation(p).await.unwrap()
    );
    assert!(r.meta().cas_ref("main", None, Some(head)).await.unwrap());
    [q1, q2, p, head, x]
}

/// The scan looks at the head however low it is; a window left by an
/// earlier question must not hide it.
#[tokio::test]
async fn a_low_head_is_found_to_be_the_copy_after_other_questions() {
    let r = repo();
    let [q1, q2, p, head, _] = picked_from_a_stack(&r).await;
    let got = r.landed_copies(head, &[q1, q2, p]).await.unwrap();
    assert_eq!(got, [None, None, Some(head)]);
}

/// A batch whose first land looks for a copy low in the history, and whose
/// second is built on what the head copies: it brings in itself alone, not
/// the rest of a stack the ref had left out.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_batch_stops_at_a_low_head_that_copies_a_stacks_member() {
    let (r, gate) = gated_repo();
    let [_, _, p, head, x] = picked_from_a_stack(&r).await;
    let c = commit(&r, &[p], &[("c", Some("c\n"))], "c").await;
    let (blocker, tasks) = queue_in_order(&r, &gate, head, &[(x, None), (c, None)]).await;
    release(&gate);
    blocker.await.unwrap().unwrap();
    for t in tasks {
        let got = t.await.unwrap().unwrap();
        assert!(matches!(got, LandResponse::Landed { .. }), "{got:?}");
    }
    let batches = r.land_queues.batches.lock().unwrap().clone();
    assert_eq!(batches, vec![vec![head], vec![x, c]]);
    let main = r.meta().get_ref("main").await.unwrap().unwrap();
    assert_eq!(r.parents(main).await.unwrap().first(), Some(&head));
    for (message, times) in [("c", 1), ("p", 1), ("x", 1), ("q1", 0), ("q2", 0)] {
        assert_eq!(on_ref(&r, main, message).await, times, "{message}");
    }
}

/// Past [`LANDED_COPY_SCAN`] changesets the scan stops looking, and so must
/// a window that grew as the head moved.
#[tokio::test]
async fn the_window_ends_where_the_scan_does() {
    let r = repo();
    let base = commit(&r, &[], &[("f", Some("0\n"))], "base").await;
    let o = commit(&r, &[base], &[("o", Some("o\n"))], "o").await;
    let mut line = vec![base];
    for n in 0..LANDED_COPY_SCAN + 12 {
        let at = *line.last().unwrap();
        line.push(commit(&r, &[at], &[], &format!("c{n}")).await);
    }
    let copy = line[4];
    row(&r, copy, &o.0 .0).await;
    let mut kept = Origins::default();
    let mut found = Vec::new();
    for h in &line[LANDED_COPY_SCAN - 4..] {
        let (told, copy) = agree(&r, o, *h, &mut kept, "long line").await;
        assert!(told);
        found.push(copy);
    }
    assert!(found[0] && !found[found.len() - 1], "{found:?}");
}

/// `is_ancestor` against each changeset's ancestors worked out by hand, on
/// random histories of 160 changesets with merges of two and three parents
/// and first parents now and then far back, asked mostly from near the top,
/// where the answer comes from above the newest merge.
#[tokio::test]
async fn is_ancestor_agrees_with_the_ancestor_sets() {
    let mut far = 0usize;
    for seed in 0..seeds().div_ceil(6) {
        let r = repo();
        let mut rng = Rng(seed.wrapping_mul(0x9e37_79b9_7f4a_7c15) | 1);
        let root = commit(&r, &[], &[("f", Some("0\n"))], "root").await;
        let mut nodes = vec![root];
        let mut parents: Vec<Vec<usize>> = vec![vec![]];
        let merge_every = 3 + rng.below(30);
        for n in 0..160 {
            let k = nodes.len();
            let first = if rng.below(5) == 0 {
                rng.below(k)
            } else {
                k - 1
            };
            let mut ps = vec![first];
            if rng.below(merge_every) == 0 {
                for _ in 0..1 + usize::from(rng.below(3) == 0) {
                    let other = rng.below(k);
                    if !ps.contains(&other) {
                        ps.push(other);
                    }
                }
            }
            let ids: Vec<_> = ps.iter().map(|&i| nodes[i]).collect();
            let file = format!("p{n}");
            nodes.push(commit(&r, &ids, &[(&file, Some("x\n"))], &format!("c{n}")).await);
            parents.push(ps);
        }
        let k = nodes.len();
        let mut ancestors: Vec<HashSet<usize>> = Vec::with_capacity(k);
        for ps in &parents {
            let mut set = HashSet::from([ancestors.len()]);
            for &p in ps {
                set.extend(ancestors[p].iter().copied());
            }
            ancestors.push(set);
        }
        for _ in 0..400 {
            let d = if rng.below(2) == 0 {
                k - 1 - rng.below(10)
            } else {
                rng.below(k)
            };
            let a = rng.below(k);
            let (ga, gd) = (
                r.generation(nodes[a]).await.unwrap(),
                r.generation(nodes[d]).await.unwrap(),
            );
            far += usize::from(gd > ga + 4);
            let got = r.is_ancestor(nodes[a], nodes[d]).await.unwrap();
            assert_eq!(got, ancestors[d].contains(&a), "seed {seed}: {a} under {d}");
        }
    }
    assert!(far > 1000, "{far} questions more than 4 generations apart");
}

/// A line longer than the scan with copies of a few originals on it (some
/// copied twice), in some histories a damaged row and a copy of a copy;
/// heads climb one at a time, with jumps up and back, and the window is
/// asked at each, from the original's own generation, about originals and
/// line changesets.
#[tokio::test]
async fn the_window_agrees_with_the_scan_on_a_line_past_its_end() {
    let (mut told, mut found) = (0usize, 0usize);
    for seed in 0..seeds().div_ceil(15) {
        let r = repo();
        let mut rng = Rng(seed.wrapping_mul(0x9e37_79b9_7f4a_7c15) | 1);
        let base = commit(&r, &[], &[("f", Some("0\n"))], "base").await;
        let mut line = vec![base];
        let mut originals = Vec::new();
        for i in 0..LANDED_COPY_SCAN + 150 {
            let at = *line.last().unwrap();
            line.push(commit(&r, &[at], &[], &format!("c{i}")).await);
            if rng.below(90) == 0 {
                let file = format!("o{i}");
                originals.push(commit(&r, &[at], &[(&file, Some("o\n"))], &file).await);
            }
        }
        if originals.len() < 3 {
            originals = vec![
                commit(&r, &[base], &[("oa", Some("a\n"))], "oa").await,
                commit(&r, &[line[5]], &[("ob", Some("b\n"))], "ob").await,
                commit(&r, &[line[700]], &[("oc", Some("c\n"))], "oc").await,
            ];
        }
        for _ in 0..12 {
            let o = originals[rng.below(originals.len())];
            let go = r.generation(o).await.unwrap() as usize;
            if go + 2 >= line.len() {
                continue;
            }
            let at = go + 1 + rng.below(line.len() - go - 1);
            row(&r, line[at], &o.0 .0).await;
        }
        if seed % 2 == 0 {
            row(&r, line[300 + rng.below(600)], b"bad").await;
        }
        if seed % 3 == 0 {
            let first = line[200 + rng.below(100)];
            row(&r, first, &originals[0].0 .0).await;
            row(&r, line[600 + rng.below(400)], &first.0 .0).await;
        }
        let mut kept = Origins::default();
        let mut h = 900;
        for _ in 0..250 {
            h = match rng.below(10) {
                0 => 900 + rng.below(line.len() - 900),
                1 => h.saturating_sub(rng.below(40)).max(1),
                _ => (h + 1 + rng.below(3)).min(line.len() - 1),
            };
            for _ in 0..3 {
                let cs = if rng.below(3) == 0 {
                    line[rng.below(line.len())]
                } else {
                    originals[rng.below(originals.len())]
                };
                let what = format!("seed {seed}, head {h}");
                let (t, copy) = agree(&r, cs, line[h], &mut kept, &what).await;
                told += usize::from(t);
                found += usize::from(copy);
            }
        }
    }
    assert!(told > 100 && found > 20, "told {told}, found {found}");
}
