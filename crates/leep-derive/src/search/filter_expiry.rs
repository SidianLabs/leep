//! Which dead directory filters go, and in what order (ADR 0109, section
//! 3).
//!
//! A stored filter must mean its whole subtree's filters are stored: the
//! warmer's derivation stops at one, and the bounded queries' checks and
//! `stale-ok` trust one. Every directory above a dead one is dead too (a
//! live tree's subtree is live), so removing the dead filters parents
//! first keeps that, whatever order the rest of the store changes in.
//!
//! A filter is held by a row, by a value in a live `content-v1` segment,
//! or both. Rows are deleted one at a time; segment values all go at once,
//! with the one manifest swap that replaces every segment holding them.
//! So each dead filter goes at one of three times: with the row deletes
//! before the swap, with the swap, or not this round. It may go no earlier
//! than any of its parents:
//!
//! - one held by a row only goes with the row deletes when every parent
//!   does, else it is kept (its rows are deleted by a later round, once the
//!   parents are gone);
//! - one held by a segment (and maybe a row, which is deleted before the
//!   swap: the segment still holds it until then) goes with the swap when
//!   no parent is kept and every segment holding it can be rewritten, else
//!   it is kept.
//!
//! The row deletes run by depth, parents first, so every prefix of them is
//! closed upwards too, and a crash anywhere leaves the rule standing. A
//! node whose tree is not stored (collected, or a lazy tree only its
//! changeset's root derives) has no known children: no reader that cannot
//! derive it reaches below it, and one that can derives what is missing.

use std::collections::{BTreeMap, HashMap, HashSet, VecDeque};

use leep_core::{Hash, Result, TreeEntry};

use super::tree_reads::TreeReads;
use crate::Repo;

/// Where a dead filter is stored.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(crate) struct Held {
    pub row: bool,
    pub seg: bool,
    /// A segment holding it cannot be rewritten this round.
    pub pinned: bool,
}

/// When a dead filter goes this round.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub(crate) enum When {
    Rows,
    Swap,
    Kept,
}

/// A round's removals.
#[derive(Debug, Default)]
pub(crate) struct Plan {
    /// Rows deleted before the swap, by depth below the dead roots, parents
    /// first: the filters that go with the row deletes, and the rows of
    /// those that go with the swap.
    pub rows: Vec<Vec<Hash>>,
    /// Filters the swap removes from every segment holding them.
    pub swap: HashSet<Hash>,
    /// Dead filters kept this round.
    pub kept: usize,
}

impl Plan {
    pub fn is_empty(&self) -> bool {
        self.rows.is_empty() && self.swap.is_empty()
    }
}

/// Each of `dead`'s subdirectories that are in `dead`, from its tree node
/// read without filling the node cache; a node not stored has no entry.
/// A read error fails the call.
pub(crate) async fn children(
    repo: &Repo,
    dead: &HashSet<Hash>,
) -> Result<HashMap<Hash, Vec<Hash>>> {
    let walker = repo.without_node_caching();
    let keys: Vec<Hash> = dead.iter().copied().collect();
    let mut out = HashMap::new();
    let mut reads = TreeReads::new(&keys);
    while let Some(trees) = reads.ask() {
        // Nodes in memory are read without waiting: do not hold the worker.
        tokio::task::yield_now().await;
        let nodes = walker.read_trees_stored(trees).await?;
        reads.found(nodes.values());
        for (tree, node) in nodes {
            let mut dirs: Vec<Hash> = node
                .entries
                .values()
                .filter_map(|e| match e {
                    TreeEntry::Dir { tree: d } if *d != tree && dead.contains(d) => Some(*d),
                    _ => None,
                })
                .collect();
            dirs.sort_unstable();
            dirs.dedup();
            out.insert(tree, dirs);
        }
    }
    Ok(out)
}

/// When each filter of `held` goes, given the parent edges `children`
/// (within `held`). With `delete_rows` false no row may be deleted: a filter with
/// a row is kept, but its segment values, copies of the row, still go with
/// the swap where they can.
pub(crate) fn plan(
    held: &HashMap<Hash, Held>,
    children: &HashMap<Hash, Vec<Hash>>,
    delete_rows: bool,
) -> Plan {
    let mut parents: HashMap<Hash, usize> = HashMap::new();
    for (n, kids) in children {
        if !held.contains_key(n) {
            continue;
        }
        for c in kids {
            if held.contains_key(c) {
                *parents.entry(*c).or_default() += 1;
            }
        }
    }
    // The latest time among each node's parents, and its depth.
    let mut lower: HashMap<Hash, When> = HashMap::new();
    let mut depth: HashMap<Hash, usize> = HashMap::new();
    let mut when: HashMap<Hash, When> = HashMap::with_capacity(held.len());
    let mut queue: VecDeque<Hash> = held
        .keys()
        .filter(|n| !parents.contains_key(*n))
        .copied()
        .collect();
    while let Some(n) = queue.pop_front() {
        let h = held[&n];
        let lo = lower.get(&n).copied().unwrap_or(When::Rows);
        let t = if h.row && !delete_rows {
            When::Kept
        } else if h.seg {
            if h.pinned || lo == When::Kept {
                When::Kept
            } else {
                When::Swap
            }
        } else if h.row && lo == When::Rows {
            When::Rows
        } else {
            When::Kept
        };
        when.insert(n, t);
        let d = depth.get(&n).copied().unwrap_or(0);
        for c in children.get(&n).into_iter().flatten() {
            if !held.contains_key(c) {
                continue;
            }
            let l = lower.entry(*c).or_insert(When::Rows);
            *l = (*l).max(t);
            let cd = depth.entry(*c).or_insert(0);
            *cd = (*cd).max(d + 1);
            let left = parents.get_mut(c).expect("counted");
            *left -= 1;
            if *left == 0 {
                queue.push_back(*c);
            }
        }
    }
    let mut out = Plan::default();
    let mut rows: BTreeMap<usize, Vec<Hash>> = BTreeMap::new();
    for (n, h) in held {
        // A node on a cycle (impossible for tree nodes) is never reached.
        let t = when.get(n).copied().unwrap_or(When::Kept);
        match t {
            When::Kept => {
                out.kept += 1;
                // Its row stays, so its values are copies.
                if h.row && !delete_rows && h.seg && !h.pinned {
                    out.swap.insert(*n);
                }
            }
            When::Swap => {
                out.swap.insert(*n);
            }
            When::Rows => {}
        }
        if h.row && t != When::Kept {
            rows.entry(depth.get(n).copied().unwrap_or(0))
                .or_default()
                .push(*n);
        }
    }
    out.rows = rows.into_values().collect();
    for level in &mut out.rows {
        level.sort_unstable();
    }
    out
}

/// A live segment holding dead filters, as a round judges it.
#[derive(Clone, Debug, Default)]
pub(crate) struct Cand {
    /// Its data blob's bytes: what rewriting it costs.
    pub len: u64,
    /// The least bytes it is rewritten for on its own account.
    pub floor: u64,
    /// Its dead filters, with the data blob bytes each takes.
    pub dead: Vec<(Hash, u64)>,
    /// Whether it can be rewritten at all (readable, every column known).
    pub eligible: bool,
    /// Whether it stood under its floor over dead filters with dead
    /// filters below them for enough rounds in a row to go regardless.
    pub overdue: bool,
}

/// A round's choice of segments to rewrite, and its plan.
#[derive(Debug, Default)]
pub(crate) struct Choice {
    pub plan: Plan,
    /// Per candidate: rewritten this round.
    pub chosen: Vec<bool>,
    /// Per candidate: eligible, not chosen, under its floor, and over dead
    /// filters with dead filters below them (it holds them back).
    pub blocking_under_floor: Vec<bool>,
}

/// Which segments a round rewrites, and when each dead filter goes.
///
/// What could go with every eligible segment rewritten ranks them: a
/// segment is worth rewriting for what it would give back (at least its
/// floor, or anything when it is overdue). The most giving first, each is
/// taken with every segment holding its filters' dead ancestors (or the
/// filters themselves elsewhere), so the set taken is closed upwards and
/// what ranked it still goes; up to `budget` bytes, the first group
/// whatever its size. The others pin what they hold. A segment the final
/// plan would rewrite for nothing is dropped from the choice.
pub(crate) fn choose(
    cands: &[Cand],
    held: &HashMap<Hash, Held>,
    children: &HashMap<Hash, Vec<Hash>>,
    delete_rows: bool,
    budget: u64,
) -> Choice {
    let mut held = held.clone();
    for c in cands.iter().filter(|c| !c.eligible) {
        for (k, _) in &c.dead {
            if let Some(h) = held.get_mut(k) {
                h.pinned = true;
            }
        }
    }
    let best = plan(&held, children, delete_rows);
    let mut parents: HashMap<Hash, Vec<Hash>> = HashMap::new();
    for (n, kids) in children {
        if held.contains_key(n) {
            for c in kids.iter().filter(|c| held.contains_key(*c)) {
                parents.entry(*c).or_default().push(*n);
            }
        }
    }
    let mut holders: HashMap<Hash, Vec<usize>> = HashMap::new();
    for (i, c) in cands.iter().enumerate() {
        for (k, _) in &c.dead {
            holders.entry(*k).or_default().push(i);
        }
    }
    let gain: Vec<u64> = cands
        .iter()
        .map(|c| {
            c.dead
                .iter()
                .filter(|(k, _)| best.swap.contains(k))
                .map(|(_, b)| b)
                .sum()
        })
        .collect();
    let blocking: Vec<bool> = cands
        .iter()
        .map(|c| {
            c.dead.iter().any(|(k, _)| {
                children
                    .get(k)
                    .is_some_and(|ks| ks.iter().any(|d| held.contains_key(d)))
            })
        })
        .collect();
    let worth = |i: usize| {
        cands[i].eligible
            && gain[i] > 0
            && (gain[i] >= cands[i].floor || (cands[i].overdue && blocking[i]))
    };
    let mut order: Vec<usize> = (0..cands.len()).filter(|&i| worth(i)).collect();
    order.sort_by_key(|&i| std::cmp::Reverse(gain[i]));
    let mut chosen = vec![false; cands.len()];
    let mut any = false;
    let mut left = budget;
    for i in order {
        if chosen[i] {
            continue;
        }
        // The segments holding what goes from `i`, or a dead ancestor of it.
        let mut group: HashSet<usize> = HashSet::from([i]);
        let mut seen: HashSet<Hash> = HashSet::new();
        let mut stack: Vec<Hash> = cands[i]
            .dead
            .iter()
            .filter(|(k, _)| best.swap.contains(k))
            .map(|(k, _)| *k)
            .collect();
        while let Some(k) = stack.pop() {
            if !seen.insert(k) {
                continue;
            }
            group.extend(holders.get(&k).into_iter().flatten().copied());
            stack.extend(parents.get(&k).into_iter().flatten().copied());
        }
        if group.iter().any(|&j| !cands[j].eligible) {
            continue;
        }
        let cost: u64 = group
            .iter()
            .filter(|&&j| !chosen[j])
            .map(|&j| cands[j].len)
            .sum();
        if any && cost > left {
            continue;
        }
        any = true;
        left = left.saturating_sub(cost);
        for j in group {
            chosen[j] = true;
        }
    }
    let plan = loop {
        let mut pinned = held.clone();
        for (c, _) in cands.iter().zip(&chosen).filter(|(_, ch)| !**ch) {
            for (k, _) in &c.dead {
                if let Some(h) = pinned.get_mut(k) {
                    h.pinned = true;
                }
            }
        }
        let p = plan(&pinned, children, delete_rows);
        let mut dropped = false;
        for (i, c) in cands.iter().enumerate() {
            if chosen[i] && !c.dead.iter().any(|(k, _)| p.swap.contains(k)) {
                chosen[i] = false;
                dropped = true;
            }
        }
        if !dropped {
            break p;
        }
    };
    let blocking_under_floor = (0..cands.len())
        .map(|i| cands[i].eligible && !chosen[i] && blocking[i] && gain[i] < cands[i].floor)
        .collect();
    Choice {
        plan,
        chosen,
        blocking_under_floor,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn h(i: u8) -> Hash {
        Hash::of_blob(&[i])
    }

    fn held(row: bool, seg: bool) -> Held {
        Held {
            row,
            seg,
            pinned: false,
        }
    }

    /// The edges of more dead trees than one read asks for: every dead
    /// subdirectory once, none that is not dead, and no entry for a tree
    /// that is not stored.
    #[tokio::test]
    async fn children_of_more_trees_than_one_read_are_whole() {
        use leep_core::memory::{MemoryBlobStore, MemoryMetaStore};
        use leep_core::{BlobStore, TreeNode};
        use std::sync::Arc;

        let blobs = Arc::new(MemoryBlobStore::new());
        let (lost, live) = (h(1), h(2));
        let mut dead = HashSet::from([lost]);
        let mut want: HashMap<Hash, Vec<Hash>> = HashMap::new();
        let mut below = lost;
        for i in 0..200 {
            let mut node = TreeNode::default();
            for (name, tree) in [("a", below), ("b", below), ("c", live)] {
                node.entries
                    .insert(format!("{name}{i}"), TreeEntry::Dir { tree });
            }
            let bytes = node.encode();
            let tree = Hash::of_object(TreeNode::KIND, &bytes);
            blobs.put_with_hash(tree, bytes.into()).await.unwrap();
            dead.insert(tree);
            want.insert(tree, vec![below]);
            below = tree;
        }
        let repo = Repo::new(blobs, Arc::new(MemoryMetaStore::new()));
        assert_eq!(children(&repo, &dead).await.unwrap(), want);
    }

    /// Every removal order the plan allows keeps "a stored filter means its
    /// subtree is stored", for each prefix of the row deletes and after the
    /// swap.
    fn closed(held_: &HashMap<Hash, Held>, kids: &HashMap<Hash, Vec<Hash>>, p: &Plan) {
        let mut row: HashSet<Hash> = held_
            .iter()
            .filter(|(_, h)| h.row)
            .map(|(n, _)| *n)
            .collect();
        let mut seg: HashSet<Hash> = held_
            .iter()
            .filter(|(_, h)| h.seg)
            .map(|(n, _)| *n)
            .collect();
        let check = |row: &HashSet<Hash>, seg: &HashSet<Hash>| {
            for (n, ks) in kids {
                if row.contains(n) || seg.contains(n) {
                    for c in ks {
                        assert!(row.contains(c) || seg.contains(c), "{n} over a removed {c}");
                    }
                }
            }
        };
        check(&row, &seg);
        for level in &p.rows {
            for n in level {
                row.remove(n);
                check(&row, &seg);
            }
        }
        for n in &p.swap {
            seg.remove(n);
        }
        check(&row, &seg);
    }

    #[test]
    fn rows_under_a_segment_value_wait_for_the_swap() {
        // r (segment) -> a (row) -> b (row); r -> c (both) -> d (segment)
        let (r, a, b, c, d) = (h(0), h(1), h(2), h(3), h(4));
        let held_ = HashMap::from([
            (r, held(false, true)),
            (a, held(true, false)),
            (b, held(true, false)),
            (c, held(true, true)),
            (d, held(false, true)),
        ]);
        let kids = HashMap::from([(r, vec![a, c]), (a, vec![b]), (c, vec![d])]);
        let p = plan(&held_, &kids, true);
        assert_eq!(p.swap, HashSet::from([r, c, d]));
        assert_eq!(p.rows, vec![vec![c]]);
        assert_eq!(p.kept, 2);
        closed(&held_, &kids, &p);
        // The next round: r and c are gone, a and b go parents first.
        let held_ = HashMap::from([(a, held(true, false)), (b, held(true, false))]);
        let p = plan(&held_, &kids, true);
        assert_eq!(p.rows, vec![vec![a], vec![b]]);
        assert_eq!(p.kept, 0);
        closed(&held_, &kids, &p);
    }

    #[test]
    fn a_kept_parent_keeps_its_subtree() {
        // r (pinned segment) -> a (row) ; s (row) -> a ; a -> b (segment)
        let (r, s, a, b) = (h(0), h(1), h(2), h(3));
        let mut held_ = HashMap::from([
            (r, held(false, true)),
            (s, held(true, false)),
            (a, held(true, false)),
            (b, held(false, true)),
        ]);
        held_.get_mut(&r).unwrap().pinned = true;
        let kids = HashMap::from([(r, vec![a]), (s, vec![a]), (a, vec![b])]);
        let p = plan(&held_, &kids, true);
        assert_eq!(p.rows, vec![vec![s]]);
        assert!(p.swap.is_empty());
        assert_eq!(p.kept, 3);
        closed(&held_, &kids, &p);
    }

    #[test]
    fn rows_alone_go_parents_first_and_shared_children_after_every_parent() {
        // a -> c, b -> x -> c: c is deeper than x.
        let (a, b, x, c) = (h(0), h(1), h(2), h(3));
        let held_ = HashMap::from([
            (a, held(true, false)),
            (b, held(true, false)),
            (x, held(true, false)),
            (c, held(true, false)),
        ]);
        let kids = HashMap::from([(a, vec![c]), (b, vec![x]), (x, vec![c])]);
        let p = plan(&held_, &kids, true);
        let mut first = vec![a, b];
        first.sort_unstable();
        assert_eq!(p.rows, vec![first, vec![x], vec![c]]);
        closed(&held_, &kids, &p);
    }

    #[test]
    fn without_row_deletes_rows_stay_and_their_copies_go() {
        // r (both) -> a (segment) -> b (both)
        let (r, a, b) = (h(0), h(1), h(2));
        let held_ = HashMap::from([
            (r, held(true, true)),
            (a, held(false, true)),
            (b, held(true, true)),
        ]);
        let kids = HashMap::from([(r, vec![a]), (a, vec![b])]);
        let p = plan(&held_, &kids, false);
        assert!(p.rows.is_empty());
        assert_eq!(p.swap, HashSet::from([r, b]));
        assert_eq!(p.kept, 3);
        closed(&held_, &kids, &p);
    }

    fn cand(len: u64, floor: u64, dead: &[(Hash, u64)]) -> Cand {
        Cand {
            len,
            floor,
            dead: dead.to_vec(),
            eligible: true,
            overdue: false,
        }
    }

    /// Apply a round: the swap's values leave every segment, the rows go.
    fn apply(cands: &mut [Cand], held: &mut HashMap<Hash, Held>, c: &Choice) {
        for (i, ch) in c.chosen.iter().enumerate() {
            if *ch {
                cands[i].dead.retain(|(k, _)| !c.plan.swap.contains(k));
            }
        }
        for n in c.plan.rows.iter().flatten() {
            held.get_mut(n).unwrap().row = false;
        }
        for n in &c.plan.swap {
            held.get_mut(n).unwrap().seg = false;
        }
        held.retain(|_, h| h.row || h.seg);
    }

    /// The most giving segment holds children of filters held in a larger
    /// one: with a round's bytes for one segment, both go together (the
    /// set taken is closed upwards), and every dead filter goes in the
    /// end. Taking the most giving alone would pin its filters under the
    /// other's every round.
    #[test]
    fn a_segment_goes_with_those_holding_its_dead_parents() {
        // B (big, little dead): p1, p2. A (small, much dead): c1 under p1,
        // c2 under p2; r (a row) under c1.
        let (p1, p2, c1, c2, r) = (h(0), h(1), h(2), h(3), h(4));
        let mut held_ = HashMap::from([
            (p1, held(false, true)),
            (p2, held(false, true)),
            (c1, held(false, true)),
            (c2, held(false, true)),
            (r, held(true, false)),
        ]);
        let kids = HashMap::from([(p1, vec![c1]), (p2, vec![c2]), (c1, vec![r])]);
        let mut cands = vec![
            cand(1 << 20, 64 << 10, &[(c1, 60 << 10), (c2, 60 << 10)]),
            cand(8 << 20, 400 << 10, &[(p1, 100), (p2, 100)]),
        ];
        let c = choose(&cands, &held_, &kids, true, 1);
        assert_eq!(c.chosen, vec![true, true]);
        assert_eq!(c.plan.swap, HashSet::from([p1, p2, c1, c2]));
        closed(&held_, &kids, &c.plan);
        let mut rounds = 0;
        while !held_.is_empty() {
            rounds += 1;
            assert!(rounds < 5, "{held_:?}");
            let c = choose(&cands, &held_, &kids, true, 1);
            closed(&held_, &kids, &c.plan);
            apply(&mut cands, &mut held_, &c);
        }
    }

    /// A segment under its floor over dead filters with dead filters below
    /// is not rewritten until overdue; one with nothing below never is.
    #[test]
    fn a_segment_under_its_floor_goes_once_overdue_if_it_blocks() {
        let (p, q, lone) = (h(0), h(1), h(2));
        let held_ = HashMap::from([
            (p, held(false, true)),
            (q, held(true, false)),
            (lone, held(false, true)),
        ]);
        let kids = HashMap::from([(p, vec![q])]);
        let mut cands = vec![
            cand(1 << 20, 64 << 10, &[(p, 10)]),
            cand(1 << 20, 64 << 10, &[(lone, 10)]),
        ];
        let c = choose(&cands, &held_, &kids, true, u64::MAX);
        assert_eq!(c.chosen, vec![false, false]);
        assert_eq!(c.blocking_under_floor, vec![true, false]);
        assert!(c.plan.is_empty(), "the row under p waits: {:?}", c.plan);
        cands[0].overdue = true;
        cands[1].overdue = true;
        let c = choose(&cands, &held_, &kids, true, u64::MAX);
        assert_eq!(c.chosen, vec![true, false]);
        assert_eq!(c.plan.swap, HashSet::from([p]));
        closed(&held_, &kids, &c.plan);
        // The row below goes the round after.
        let mut held_ = held_;
        apply(&mut cands, &mut held_, &c);
        let c = choose(&cands, &held_, &kids, true, u64::MAX);
        assert_eq!(c.plan.rows, vec![vec![q]]);
    }

    /// Random dags of held filters: every plan keeps the rule at every
    /// step.
    #[test]
    fn random_plans_stay_closed() {
        let mut seed = 0x9E37_79B9_7F4A_7C15u64;
        let mut next = || {
            seed ^= seed << 13;
            seed ^= seed >> 7;
            seed ^= seed << 17;
            seed
        };
        for _ in 0..300 {
            let n = 2 + (next() % 30) as usize;
            let nodes: Vec<Hash> = (0..n)
                .map(|i| Hash::of_blob(&(i as u64).to_le_bytes()))
                .collect();
            let mut held_ = HashMap::new();
            for v in &nodes {
                let k = next() % 4;
                held_.insert(
                    *v,
                    Held {
                        row: k != 1,
                        seg: k != 0,
                        pinned: next() % 9 == 0,
                    },
                );
            }
            let mut kids: HashMap<Hash, Vec<Hash>> = HashMap::new();
            for i in 0..n {
                for j in i + 1..n {
                    if next() % 4 == 0 {
                        kids.entry(nodes[i]).or_default().push(nodes[j]);
                    }
                }
            }
            for rows in [true, false] {
                let p = plan(&held_, &kids, rows);
                closed(&held_, &kids, &p);
            }
        }
    }
}
