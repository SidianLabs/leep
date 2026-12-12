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

use crate::Repo;

/// Tree nodes one read asks for.
const TREE_BATCH: usize = 1024;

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
    for chunk in keys.chunks(TREE_BATCH) {
        for (tree, node) in walker.read_trees_stored(chunk).await? {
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
