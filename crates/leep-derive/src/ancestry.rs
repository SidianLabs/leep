//! Ancestry queries: `is_ancestor`, `merge_base` and `merge_bases`.

use std::collections::{BinaryHeap, HashMap, HashSet};
use std::sync::Arc;

use leep_core::squash_of::{SquashHeld, SquashOf, SQUASH_HELD_KIND, SQUASH_OF_KIND};
use leep_core::{Changeset, ChangesetId, Result};

use crate::derived::{self, DerivedKind, LastMerge, SkipEntry};
use crate::prefetch::{ReadAhead, MAX_BATCH};
use crate::repo::{ByKey, SkiplistCache};
use crate::Repo;

tokio::task_local! {
    /// Skiplist rows read by ancestry queries during one derivation that
    /// asks many of them (path history at merges: a `merge_base` per merge,
    /// riding the same first-parent chains). Kept for that derivation only:
    /// `SkiplistCache` keeps no rows read by queries, so a row repaired
    /// later is read again, and a derivation reads each row once anyway.
    pub(crate) static SKIPLIST_READS: Option<Arc<SkiplistCache>>;
}

#[cfg(test)]
tokio::task_local! {
    /// Calls of [`Repo::merge_bases`] in the scope, for tests that bound them.
    pub(crate) static MERGE_BASES_CALLS: std::cell::Cell<usize>;
    /// Changesets [`Repo::newest_common_ancestor`] walked in the scope.
    pub(crate) static WALKED: std::cell::Cell<usize>;
    /// A side budget for [`Repo::merge_bases`] in the scope, so a test can
    /// make it walk both sides.
    pub(crate) static MERGE_BASES_SIDE_BUDGET_FOR_TEST: usize;
}

/// [`MERGE_BASES_SIDE_BUDGET`], unless a test scope sets another.
fn side_budget() -> usize {
    #[cfg(test)]
    if let Ok(b) = MERGE_BASES_SIDE_BUDGET_FOR_TEST.try_with(|b| *b) {
        return b;
    }
    MERGE_BASES_SIDE_BUDGET
}

/// What a derivation scopes [`SKIPLIST_READS`] to: the enclosing
/// derivation's cache, else a new one if `keep`.
pub(crate) fn skiplist_reads_for(keep: bool) -> Option<Arc<SkiplistCache>> {
    match SKIPLIST_READS.try_with(|c| c.clone()) {
        Ok(Some(c)) => Some(c),
        _ => keep.then(Arc::default),
    }
}

const P1: u8 = 1;
const P2: u8 = 2;
const BOTH: u8 = P1 | P2;
const STALE: u8 = 4;

/// Changesets [`Repo::merge_bases`] walks on one side to show that the
/// side holds nothing behind `merge_base`'s answer that it lacks. Past it,
/// the walk of both sides decides.
const MERGE_BASES_SIDE_BUDGET: usize = 10_000;

/// Skiplist reads `first_parent_lca` may make. Reaching a first-parent
/// ancestor takes at most two per bit of the distance, so 64 covers any
/// history; only parallel stretches run out.
const FIRST_PARENT_STEPS: usize = 64;

/// Generations between two changesets up to which `is_ancestor` walks
/// without asking first where the nearest merge is: a read, against a walk
/// the ancestry cache answers.
const PLAIN_WALK: u64 = if cfg!(test) { 4 } else { 64 };

impl Repo {
    /// True if `ancestor` is reachable from `descendant` (inclusive).
    pub async fn is_ancestor(
        &self,
        ancestor: ChangesetId,
        descendant: ChangesetId,
    ) -> Result<bool> {
        if ancestor == descendant {
            return Ok(true);
        }
        let target = self.generation(ancestor).await?;
        let from = self.generation(descendant).await?;
        if from <= target {
            return Ok(false);
        }
        if self
            .on_first_parent_chain(ancestor, target, descendant)
            .await?
        {
            return Ok(true);
        }
        // The walk below visits everything between the two. A land asks this
        // of its changeset and the ref's head, so agents that all started
        // from one head would pay for every land since, each.
        let mut top = descendant;
        if from - target > PLAIN_WALK {
            if let Some(merge) = self.newest_merge(descendant).await? {
                match merge {
                    // Every ancestor above it is on the first-parent chain,
                    // where `ancestor` is not.
                    None => return Ok(false),
                    Some((g, _)) if g <= target => return Ok(false),
                    // Only behind the merge is there anything else.
                    Some((_, id)) => top = id,
                }
            }
        }
        // Full search over all parents. Nothing at or above `ancestor` can be
        // a common ancestor except `ancestor` itself.
        let floor = (target, ancestor);
        Ok(self
            .newest_common_ancestor(top, ancestor, Some(floor))
            .await?
            .is_some())
    }

    /// Best common ancestor of `a` and `b`, or `None` for unrelated histories:
    /// the common ancestor with the highest generation, ties going to the
    /// highest id. No other common ancestor can descend from it, since a
    /// descendant has a higher generation.
    pub async fn merge_base(&self, a: ChangesetId, b: ChangesetId) -> Result<Option<ChangesetId>> {
        if a == b {
            return Ok(Some(a));
        }
        // The deepest common node of the two first-parent chains, found with
        // skiplist jumps, is a common ancestor, so the answer is at or above
        // it. Without one (unrelated chains, or long parallel stretches), the
        // walk alone decides.
        let Some(c) = self.first_parent_lca(a, b, FIRST_PARENT_STEPS).await? else {
            return self.newest_common_ancestor(a, b, None).await;
        };
        // One side is a first-parent ancestor of the other. Every common
        // ancestor is an ancestor of that side, so it is the best one.
        if c == a || c == b {
            return Ok(Some(c));
        }
        // If neither chain has a merge above `c`, every ancestor of `a` or
        // `b` above it lies on those chains, so nothing above it is common.
        let gc = self.generation(c).await?;
        if self.last_merge(a).await? <= gc && self.last_merge(b).await? <= gc {
            return Ok(Some(c));
        }
        Ok(Some(
            self.newest_common_ancestor(a, b, Some((gc, c)))
                .await?
                .unwrap_or(c),
        ))
    }

    /// Every best common ancestor of `a` and `b`, counting what squashes
    /// hold (ADR 0129): the common ancestors of which none is behind
    /// another, newest first, and [`Repo::merge_base`]'s answer first where
    /// no squash row applies. Empty for unrelated histories. More than one
    /// means a criss-cross, where a three-way merge against any single one
    /// of them can take a side's change without the conflict another would
    /// raise (ADR 0071).
    ///
    /// Once `squash-held-complete-v1` is set, a changeset in the
    /// `squash-of-v1` row of a squash that only one side holds counts as
    /// common if only the other side holds it, and a base is dropped if it
    /// is in another's history or in the row of a squash in another's
    /// history. Before, no squash row counts.
    pub async fn merge_bases(&self, a: ChangesetId, b: ChangesetId) -> Result<Vec<ChangesetId>> {
        #[cfg(test)]
        let _ = MERGE_BASES_CALLS.try_with(|c| c.set(c.get() + 1));
        let Some(best) = self.merge_base(a, b).await? else {
            return Ok(Vec::new());
        };
        // One side holds the other: no squash can make anything newer
        // common.
        if best == a || best == b {
            return Ok(vec![best]);
        }
        let squashes = self.squash_held_complete().await?;
        // Usually one side is a short branch with nothing behind it that
        // `best` lacks; then `best` is the only common head, and the walk
        // is all that side holds alone.
        let key = (self.generation(best).await?, best);
        let (ga, gb) = (self.generation(a).await?, self.generation(b).await?);
        let sides = if gb <= ga {
            [(b, a), (a, b)]
        } else {
            [(a, b), (b, a)]
        };
        for (tip, other) in sides {
            let Some(walked) = self.clear_side(tip, key, side_budget()).await? else {
                continue;
            };
            if !squashes {
                return Ok(vec![best]);
            }
            // The ancestry tests below ride the same first-parent chains
            // many times: read each skiplist row once.
            let reads = skiplist_reads_for(true);
            return SKIPLIST_READS
                .scope(reads, async {
                    let extra = self.one_side_extras(other, key, walked).await?;
                    self.drop_behind(vec![best], extra).await
                })
                .await;
        }
        let walk = self.paint_down(a, b).await?;
        let mut heads = walk.heads;
        heads.retain(|&h| h != best);
        heads.insert(0, best);
        if !squashes {
            return Ok(heads);
        }
        let extra = self.squash_bases(&walk.only).await?;
        SKIPLIST_READS
            .scope(skiplist_reads_for(true), self.drop_behind(heads, extra))
            .await
    }

    /// With `only` all that one side holds and `other` does not (its walk
    /// down to `best`, the merge base), the changesets a squash row makes
    /// common: those that only one side holds and the row of a squash only
    /// the other side holds names. A pair has the squash or the changeset
    /// in `only`, so the forward rows of `only` find the first kind and its
    /// reverse rows the second. The ids the rows name are checked for being
    /// stored and their generations read in batches; then each distinct
    /// one costs one ancestry test against `other`, and a second against
    /// `best` only if it does not rank above `best`.
    async fn one_side_extras(
        &self,
        other: ChangesetId,
        best: (u64, ChangesetId),
        only: Vec<ChangesetId>,
    ) -> Result<HashSet<ChangesetId, ByKey>> {
        let mine: HashSet<ChangesetId, ByKey> = only.iter().copied().collect();
        let mut extra: HashSet<ChangesetId, ByKey> = HashSet::default();
        // Held by the other side alone, named by a squash on this side.
        let mut asked: HashSet<ChangesetId, ByKey> = HashSet::default();
        let mut named: Vec<ChangesetId> = Vec::new();
        for (_, holds) in self.squash_rows_of(&only).await? {
            named.extend(
                holds
                    .into_iter()
                    .filter(|x| !mine.contains(x) && asked.insert(*x)),
            );
        }
        let stored = self.stored_generations(&named).await?;
        // Their ancestry tests ride chains through them: one batched read
        // of their skiplists instead of one read each.
        let rides: Vec<ChangesetId> = stored.keys().copied().collect();
        for part in rides.chunks(MAX_BATCH) {
            self.prefetch_skiplists(part).await;
        }
        for x in named {
            if let Some(&g) = stored.get(&x) {
                if self.only_theirs((g, x), other, best).await? {
                    extra.insert(x);
                }
            }
        }
        // Held by this side alone, named by a squash on the other side.
        let mut known: HashMap<ChangesetId, bool, ByKey> = HashMap::default();
        for (x, squashes) in self.squashes_naming(&only).await? {
            for s in squashes {
                if mine.contains(&s) {
                    continue;
                }
                let theirs = match known.get(&s) {
                    Some(&v) => v,
                    None => {
                        let v = self
                            .only_theirs((self.generation(s).await?, s), other, best)
                            .await?;
                        known.insert(s, v);
                        v
                    }
                };
                if theirs {
                    extra.insert(x);
                    break;
                }
            }
        }
        Ok(extra)
    }

    /// For `x` outside the walked side's `only`: whether only `other` holds
    /// it. The walked side holds, besides `only`, just `best`'s history, so
    /// that is the one to rule out, and nothing ranking above `best` is in
    /// it.
    async fn only_theirs(
        &self,
        x: (u64, ChangesetId),
        other: ChangesetId,
        best: (u64, ChangesetId),
    ) -> Result<bool> {
        if x <= best && self.is_ancestor(x.1, best.1).await? {
            return Ok(false);
        }
        self.is_ancestor(x.1, other).await
    }

    /// Of `ids`, those stored, with their generations, read in batches. A
    /// changeset a squash row names may have been swept: it is then in no
    /// stored history (a history is kept whole), so the row adds nothing
    /// through it, and it must not be asked for its generation.
    async fn stored_generations(
        &self,
        ids: &[ChangesetId],
    ) -> Result<HashMap<ChangesetId, u64, ByKey>> {
        let mut stored = Vec::new();
        for part in ids.chunks(MAX_BATCH) {
            let got = self.meta().get_changesets(part).await?;
            stored.extend(
                part.iter()
                    .zip(got)
                    .filter(|(_, c)| c.is_some())
                    .map(|(&id, _)| id),
            );
        }
        let mut reader = Reader::default();
        let gens = reader.generations(self, &stored, u64::MAX).await?;
        Ok(stored.into_iter().zip(gens).collect())
    }

    /// For each of `ids` some squash holds, the squashes whose
    /// `squash-of-v1` row names it, from its `squash-held-v1` row. An entry
    /// whose squash's row is gone or does not name it is stale, and left
    /// out, as is a squash that is not stored. The squashes left have their
    /// generations remembered.
    async fn squashes_naming(
        &self,
        ids: &[ChangesetId],
    ) -> Result<Vec<(ChangesetId, Vec<ChangesetId>)>> {
        let mut named = Vec::new();
        for part in ids.chunks(MAX_BATCH) {
            let keys: Vec<_> = part.iter().map(|c| c.0).collect();
            let got = self
                .meta()
                .get_derived_many(SQUASH_HELD_KIND, &keys)
                .await?;
            for (&x, row) in part.iter().zip(got) {
                if let Some(row) = row.and_then(|b| SquashHeld::decode(&b).ok()) {
                    named.push((x, row.squashes));
                }
            }
        }
        let squashes: Vec<ChangesetId> = {
            let mut all: HashSet<ChangesetId, ByKey> = HashSet::default();
            named
                .iter()
                .flat_map(|(_, s)| s.iter().copied())
                .filter(|s| all.insert(*s))
                .collect()
        };
        let rows: HashMap<ChangesetId, HashSet<ChangesetId, ByKey>, ByKey> =
            self.squash_rows_of(&squashes).await?.into_iter().collect();
        let with_rows: Vec<ChangesetId> = squashes
            .into_iter()
            .filter(|s| rows.contains_key(s))
            .collect();
        let stored = self.stored_generations(&with_rows).await?;
        for (x, squashes) in &mut named {
            squashes.retain(|s| {
                stored.contains_key(s) && rows.get(s).is_some_and(|holds| holds.contains(x))
            });
        }
        named.retain(|(_, s)| !s.is_empty());
        Ok(named)
    }

    /// `heads` and `extra` without any that is behind another: in its
    /// history, or in the row of a squash in its history. Newest first.
    ///
    /// "Behind" is transitive for true rows (a row holds what the rows of
    /// the squashes it holds hold), so the candidates are taken newest
    /// first, each tested only against those kept so far, and a kept one
    /// behind a newcomer is let go. That is candidates times bases kept
    /// tests, and the bases kept are few. Two candidates behind each other
    /// would need each in a row of a squash in the other's history, which
    /// true rows cannot give; then the newer is kept. The first candidate
    /// is always kept, so the answer is never empty.
    async fn drop_behind(
        &self,
        heads: Vec<ChangesetId>,
        extra: HashSet<ChangesetId, ByKey>,
    ) -> Result<Vec<ChangesetId>> {
        if heads.len() < 2 && extra.is_empty() {
            return Ok(heads);
        }
        let mut cands: Vec<(u64, ChangesetId)> = Vec::with_capacity(heads.len() + extra.len());
        let mut seen: HashSet<ChangesetId, ByKey> = HashSet::default();
        for c in heads.into_iter().chain(extra) {
            if seen.insert(c) {
                cands.push((self.generation(c).await?, c));
            }
        }
        cands.sort_unstable_by(|x, y| y.cmp(x));
        let ids: Vec<ChangesetId> = cands.iter().map(|&(_, c)| c).collect();
        let named: HashMap<ChangesetId, Vec<ChangesetId>, ByKey> =
            self.squashes_naming(&ids).await?.into_iter().collect();
        let mut kept: Vec<(u64, ChangesetId)> = Vec::new();
        for c in cands {
            let mut behind = false;
            for &d in &kept {
                if self.behind(c, d, &named).await? {
                    behind = true;
                    break;
                }
            }
            if behind {
                continue;
            }
            let mut stay = Vec::with_capacity(kept.len() + 1);
            for d in kept {
                if !self.behind(d, c, &named).await? {
                    stay.push(d);
                }
            }
            stay.push(c);
            kept = stay;
        }
        kept.sort_unstable_by(|x, y| y.cmp(x));
        Ok(kept.into_iter().map(|(_, c)| c).collect())
    }

    /// Whether candidate `c` is behind `d` (each with its generation): in
    /// its history, which only a newer one can hold, or named by a squash
    /// in its history, which can be older than `c`.
    async fn behind(
        &self,
        c: (u64, ChangesetId),
        d: (u64, ChangesetId),
        named: &HashMap<ChangesetId, Vec<ChangesetId>, ByKey>,
    ) -> Result<bool> {
        if d.0 > c.0 && self.is_ancestor(c.1, d.1).await? {
            return Ok(true);
        }
        for &s in named.get(&c.1).map_or(&[][..], |v| &v[..]) {
            if self.is_ancestor(s, d.1).await? {
                return Ok(true);
            }
        }
        Ok(false)
    }

    /// The changesets the `squash-of-v1` rows of each side's `only` name
    /// that only the other side holds.
    async fn squash_bases(
        &self,
        only: &[Vec<ChangesetId>; 2],
    ) -> Result<HashSet<ChangesetId, ByKey>> {
        let mut extra: HashSet<ChangesetId, ByKey> = HashSet::default();
        for side in 0..2 {
            let read = self.squash_rows_of(&only[side]).await?;
            if read.is_empty() {
                continue;
            }
            let other: HashSet<ChangesetId, ByKey> = only[1 - side].iter().copied().collect();
            for (_, holds) in read {
                extra.extend(holds.into_iter().filter(|id| other.contains(id)));
            }
        }
        Ok(extra)
    }

    /// The `squash-of-v1` rows of `ids` that decode, as (squash, holds).
    async fn squash_rows_of(
        &self,
        ids: &[ChangesetId],
    ) -> Result<Vec<(ChangesetId, HashSet<ChangesetId, ByKey>)>> {
        let mut out = Vec::new();
        for ids in ids.chunks(MAX_BATCH) {
            let keys: Vec<_> = ids.iter().map(|c| c.0).collect();
            let got = self.meta().get_derived_many(SQUASH_OF_KIND, &keys).await?;
            for (&s, row) in ids.iter().zip(got) {
                if let Some(row) = row.and_then(|b| SquashOf::decode(&b).ok()) {
                    out.push((s, row.holds.into_iter().collect()));
                }
            }
        }
        Ok(out)
    }

    /// git's paint-down walk (each changeset marked with the sides reaching
    /// it; one both reach marks everything behind it stale): the maximal
    /// common ancestors of `a` and `b`, newest first, and the changesets
    /// only one side holds. Iterative, with batched reads.
    async fn paint_down(&self, a: ChangesetId, b: ChangesetId) -> Result<Walked> {
        let mut reader = Reader::default();
        let tips = reader.generations(self, &[a, b], u64::MAX).await?;
        let mut marks: HashMap<ChangesetId, u8, ByKey> = HashMap::default();
        let mut gens: HashMap<ChangesetId, u64, ByKey> = HashMap::default();
        let mut heap: BinaryHeap<(u64, ChangesetId)> = BinaryHeap::new();
        for (id, g, m) in [(a, tips[0], P1), (b, tips[1], P2)] {
            *marks.entry(id).or_default() |= m;
            if gens.insert(id, g).is_none() {
                heap.push((g, id));
            }
        }
        // Queued changesets not (yet) marked stale; the walk ends at none.
        let mut live = heap.len();
        let mut candidates: Vec<(u64, ChangesetId)> = Vec::new();
        let mut only: [Vec<ChangesetId>; 2] = [Vec::new(), Vec::new()];
        while live > 0 {
            let Some((g, id)) = heap.pop() else { break };
            let mut m = marks[&id];
            if m & STALE == 0 {
                live -= 1;
            }
            // Every child that can mark it has popped: its marks are final.
            if m & BOTH != BOTH {
                only[usize::from(m & BOTH == P2)].push(id);
            }
            if m & BOTH == BOTH && m & STALE == 0 {
                candidates.push((g, id));
                m |= STALE;
                marks.insert(id, m);
            }
            let parents = reader.parents(self, id, g).await?;
            let new: Vec<ChangesetId> = parents
                .iter()
                .copied()
                .filter(|p| !gens.contains_key(p))
                .collect();
            let new_gens = reader.generations(self, &new, g).await?;
            gens.extend(new.into_iter().zip(new_gens));
            for &p in parents.iter() {
                let old = marks.get(&p).copied().unwrap_or(0);
                let next = old | m;
                if next == old {
                    continue;
                }
                marks.insert(p, next);
                if old == 0 {
                    // First reached now. Parents rank below `id`, so it pops
                    // after every changeset that can still mark it.
                    heap.push((gens[&p], p));
                    if next & STALE == 0 {
                        live += 1;
                    }
                } else if old & STALE == 0 && next & STALE != 0 {
                    live -= 1;
                }
            }
        }
        candidates.sort_unstable_by(|x, y| y.cmp(x));
        let mut heads = Vec::new();
        for (i, &(_, c)) in candidates.iter().enumerate() {
            // Only a newer candidate can descend from `c`.
            let mut behind = false;
            for &(_, o) in &candidates[..i] {
                if self.is_ancestor(c, o).await? {
                    behind = true;
                    break;
                }
            }
            if !behind {
                heads.push(c);
            }
        }
        Ok(Walked { heads, only })
    }

    /// Whether `ancestor`, of generation `target`, is on the first-parent
    /// chain of `descendant`: rides it down via skip pointers, so the cost is
    /// logarithmic in the distance.
    pub(crate) async fn on_first_parent_chain(
        &self,
        ancestor: ChangesetId,
        target: u64,
        descendant: ChangesetId,
    ) -> Result<bool> {
        let mut x = descendant;
        loop {
            if x == ancestor {
                return Ok(true);
            }
            match self
                .skiplist_noting_generations(x)
                .await?
                .iter()
                .rev()
                .find(|e| e.generation >= target)
            {
                Some(e) => x = e.id,
                None => return Ok(false),
            }
        }
    }

    /// Whether every ancestor of `tip` that ranks below `base` (by
    /// generation, then id) is an ancestor of `base`; `false` also when that
    /// takes more than `budget` changesets, or an ancestor below `base` is
    /// off its first-parent chain, to tell.
    ///
    /// With `base` the merge base of `tip` and another changeset, `true`
    /// means they have no common ancestor outside `base`'s ancestors: one
    /// would rank below `base`, the best common ancestor. Walks only `tip`'s
    /// ancestors outside `base`'s, so a branch of a few changesets forked
    /// from `base` costs a few steps however old `base` is.
    pub(crate) async fn side_is_clear(
        &self,
        tip: ChangesetId,
        base: (u64, ChangesetId),
        budget: usize,
    ) -> Result<bool> {
        Ok(self.clear_side(tip, base, budget).await?.is_some())
    }

    /// [`Repo::side_is_clear`], answering what it walked when the side is
    /// clear: every ancestor of `tip` that is not one of `base`, which,
    /// with `base` the merge base, is all that `tip` holds and the other
    /// side does not.
    pub(crate) async fn clear_side(
        &self,
        tip: ChangesetId,
        base: (u64, ChangesetId),
        budget: usize,
    ) -> Result<Option<Vec<ChangesetId>>> {
        let mut reader = Reader::default();
        let gt = reader.generations(self, &[tip], u64::MAX).await?[0];
        let mut seen: HashSet<ChangesetId, ByKey> = HashSet::default();
        seen.insert(tip);
        let mut heap = BinaryHeap::from([(gt, tip)]);
        let mut walked = Vec::new();
        while let Some((g, id)) = heap.pop() {
            if id == base.1 {
                continue;
            }
            if (g, id) < base {
                // Ancestors of `base` have only ancestors of `base` behind
                // them; anything else is what this rules out.
                if self.on_first_parent_chain(id, g, base.1).await? {
                    continue;
                }
                return Ok(None);
            }
            // Ranks above `base`, so not behind it.
            walked.push(id);
            if walked.len() > budget {
                return Ok(None);
            }
            let parents = reader.parents(self, id, g).await?;
            let new: Vec<ChangesetId> = parents
                .iter()
                .copied()
                .filter(|p| seen.insert(*p))
                .collect();
            let gens = reader.generations(self, &new, g).await?;
            heap.extend(gens.into_iter().zip(new));
        }
        Ok(Some(walked))
    }

    async fn last_merge(&self, id: ChangesetId) -> Result<u64> {
        derived::decode_u64(&derived::derive::<LastMerge>(self, id).await?)
    }

    /// The newest merge on `tip`'s first-parent chain, itself included, with
    /// its generation: `Some(None)` when the chain has none, `None` when that
    /// is not known without deriving it.
    async fn newest_merge(&self, tip: ChangesetId) -> Result<Option<Option<(u64, ChangesetId)>>> {
        let at = match self.cached_last_merge(tip) {
            Some(at) => at,
            None => {
                let row = derived::peek::<LastMerge>(self, tip).await;
                let Some(at) = row.and_then(|v| derived::decode_u64(&v).ok()) else {
                    return Ok(None);
                };
                self.remember_last_merge(tip, at);
                at
            }
        };
        if at == 0 {
            return Ok(Some(None));
        }
        let (mut x, mut gx) = (tip, self.generation(tip).await?);
        while gx > at {
            let list = self.skiplist_noting_generations(x).await?;
            match list.iter().rev().find(|e| e.generation >= at) {
                Some(e) => (x, gx) = (e.id, e.generation),
                None => return Ok(None),
            }
        }
        Ok((gx == at).then_some(Some((at, x))))
    }

    /// Skiplist of `id`. The generations it names are kept, so riding it
    /// down does not read them again.
    pub(crate) async fn skiplist_noting_generations(
        &self,
        id: ChangesetId,
    ) -> Result<Arc<[SkipEntry]>> {
        let reads = SKIPLIST_READS.try_with(|c| c.clone()).ok().flatten();
        let list = match reads.as_ref().and_then(|c| c.get(&id)) {
            Some(list) => list,
            None => {
                let list = self.skiplist(id).await?;
                if let Some(c) = &reads {
                    c.insert(id, list.clone());
                }
                list
            }
        };
        for e in list.iter() {
            self.remember_generation(e.id, e.generation);
        }
        Ok(list)
    }

    /// Read the stored skiplists of `ids` in one round trip into the
    /// enclosing derivation's [`SKIPLIST_READS`], for
    /// [`Repo::skiplist_noting_generations`]. Without one, or for rows a
    /// batch misses, nothing is kept and those are read singly as before.
    pub(crate) async fn prefetch_skiplists(&self, ids: &[ChangesetId]) {
        let Some(reads) = SKIPLIST_READS.try_with(|c| c.clone()).ok().flatten() else {
            return;
        };
        let missing: Vec<ChangesetId> = ids
            .iter()
            .copied()
            .filter(|id| reads.get(id).is_none() && self.skiplists.get(id).is_none())
            .collect();
        if missing.is_empty() {
            return;
        }
        let keys: Vec<leep_core::Hash> = missing.iter().map(|id| id.0).collect();
        let Ok(rows) = self
            .meta()
            .get_derived_many(derived::Skiplist::NAME, &keys)
            .await
        else {
            return;
        };
        if rows.len() != keys.len() {
            return;
        }
        for (id, row) in missing.into_iter().zip(rows) {
            if let Some(list) = row.and_then(|b| derived::Skiplist::decode_of(id, &b).ok()) {
                reads.insert(id, list.into());
            }
        }
    }

    /// Deepest changeset on both first-parent chains, or `None` if they share
    /// no root or finding it takes more than `max_steps` skiplist reads. Jumps the chain with the higher generation down to the other's
    /// generation via the skiplist; equal generations step one at a time, so
    /// cost is logarithmic in history plus the length of genuinely parallel
    /// stretches. Those are read one round trip per step, so long ones are
    /// left to the batched walk.
    pub(crate) async fn first_parent_lca(
        &self,
        a: ChangesetId,
        b: ChangesetId,
        max_steps: usize,
    ) -> Result<Option<ChangesetId>> {
        let (mut x, mut y) = (a, b);
        for _ in 0..max_steps {
            if x == y {
                return Ok(Some(x));
            }
            let (mut gx, gy) = (self.generation(x).await?, self.generation(y).await?);
            if gx < gy {
                std::mem::swap(&mut x, &mut y);
                gx = gy;
            }
            let target = self.generation(y).await?;
            let list = self.skiplist_noting_generations(x).await?;
            let Some(parent) = list.first() else {
                return Ok(None);
            };
            x = if gx > target {
                // Farthest jump that stays at or above `y`'s generation; if
                // even the parent is below it, step to the parent anyway.
                list.iter()
                    .rev()
                    .find(|e| e.generation >= target)
                    .map_or(parent.id, |e| e.id)
            } else {
                parent.id
            };
        }
        Ok(None)
    }

    /// The common ancestor of `a` and `b` with the highest (generation, id)
    /// among those at or above `floor`, or `None`.
    ///
    /// Walks both histories newest first by (generation, id), marking each
    /// changeset with the sides that reach it. Parents rank below their
    /// children, so a changeset pops only after all its walked children and
    /// its marks are final then: the first one marked by both sides is the
    /// answer. Once either side has nothing left on the heap, nothing popped
    /// later can gain its mark, and the walk stops. Changesets below `floor`
    /// are never queued; their ancestors rank lower still.
    ///
    /// This returns what painting the whole history down and then dropping
    /// redundant candidates (git's approach, kept as `merge_base_walk` in
    /// tests) returns, without walking past the answer.
    async fn newest_common_ancestor(
        &self,
        a: ChangesetId,
        b: ChangesetId,
        floor: Option<(u64, ChangesetId)>,
    ) -> Result<Option<ChangesetId>> {
        let below = |key: (u64, ChangesetId)| floor.is_some_and(|f| key < f);
        let mut reader = Reader::default();
        let tips = reader.generations(self, &[a, b], u64::MAX).await?;
        if a == b {
            return Ok((!below((tips[0], a))).then_some(a));
        }
        let mut marks: HashMap<ChangesetId, u8, ByKey> = HashMap::default();
        let mut pruned: HashSet<ChangesetId, ByKey> = HashSet::default();
        let mut heap: BinaryHeap<(u64, ChangesetId)> = BinaryHeap::new();
        // Queued changesets carrying each side's mark.
        let mut queued = [0usize; 2];
        let count = |queued: &mut [usize; 2], m: u8, add: bool| {
            for (i, side) in [P1, P2].into_iter().enumerate() {
                if m & side != 0 {
                    if add {
                        queued[i] += 1;
                    } else {
                        queued[i] -= 1;
                    }
                }
            }
        };
        for (id, g, m) in [(a, tips[0], P1), (b, tips[1], P2)] {
            if !below((g, id)) {
                marks.insert(id, m);
                heap.push((g, id));
                count(&mut queued, m, true);
            }
        }
        while queued[0] > 0 && queued[1] > 0 {
            let (g, id) = heap.pop().expect("queued changesets are on the heap");
            #[cfg(test)]
            let _ = WALKED.try_with(|c| c.set(c.get() + 1));
            let m = marks[&id];
            count(&mut queued, m, false);
            if m == BOTH {
                return Ok(Some(id));
            }
            let parents = reader.parents(self, id, g).await?;
            let new: Vec<ChangesetId> = parents
                .iter()
                .copied()
                .filter(|p| !marks.contains_key(p) && !pruned.contains(p))
                .collect();
            let gens: HashMap<ChangesetId, u64, ByKey> = new
                .iter()
                .copied()
                .zip(reader.generations(self, &new, g).await?)
                .collect();
            for p in parents.iter() {
                if let Some(old) = marks.get_mut(p) {
                    // Still queued: it ranks below `id`.
                    let added = m & !*old;
                    *old |= added;
                    count(&mut queued, added, true);
                } else if let Some(&gp) = gens.get(p) {
                    if below((gp, *p)) {
                        pruned.insert(*p);
                    } else {
                        marks.insert(*p, m);
                        heap.push((gp, *p));
                        count(&mut queued, m, true);
                    }
                }
            }
        }
        Ok(None)
    }
}

/// The ancestors of one changeset down to a generation that only moves
/// down, so many ancestry questions against the same descendant share one
/// walk instead of making one each (`is_ancestor` walks from the descendant
/// to the other side's generation every time it is asked).
pub(crate) struct Ancestors {
    reader: Reader,
    /// Every changeset reached, all ancestors (inclusive).
    seen: HashSet<ChangesetId, ByKey>,
    /// Reached but not yet expanded, newest first.
    heap: BinaryHeap<(u64, ChangesetId)>,
}

impl Ancestors {
    pub(crate) fn new(tip: ChangesetId, generation: u64) -> Self {
        Ancestors {
            reader: Reader::default(),
            seen: HashSet::from_iter([tip]),
            heap: BinaryHeap::from([(generation, tip)]),
        }
    }

    /// Whether `id`, of generation `generation`, is an ancestor of the tip.
    /// Every ancestor at or above that generation is reached through
    /// changesets above it, so expanding down to it settles the answer.
    pub(crate) async fn contains(
        &mut self,
        repo: &Repo,
        id: ChangesetId,
        generation: u64,
    ) -> Result<bool> {
        Ok(self
            .contains_by(repo, id, generation, None)
            .await?
            .unwrap_or(false))
    }

    /// [`Ancestors::contains`], or `None` once `until` has passed, checked
    /// before each changeset it expands: an in-memory store never makes a
    /// read wait, so a timeout around the walk would not stop it.
    pub(crate) async fn contains_by(
        &mut self,
        repo: &Repo,
        id: ChangesetId,
        generation: u64,
        until: Option<tokio::time::Instant>,
    ) -> Result<Option<bool>> {
        while let Some(&(g, top)) = self.heap.peek() {
            if self.seen.contains(&id) || g <= generation {
                break;
            }
            if until.is_some_and(|at| tokio::time::Instant::now() >= at) {
                return Ok(None);
            }
            self.heap.pop();
            let parents = self.reader.parents(repo, top, g).await?;
            let new: Vec<ChangesetId> = parents
                .iter()
                .copied()
                .filter(|p| !self.seen.contains(p))
                .collect();
            let gens = self.reader.generations(repo, &new, g).await?;
            for (p, gp) in new.into_iter().zip(gens) {
                if self.seen.insert(p) {
                    self.heap.push((gp, p));
                }
            }
        }
        Ok(Some(self.seen.contains(&id)))
    }
}

/// Parents and generations for a newest-first walk: from `Repo`'s ancestry
/// cache if seen before, else read ahead in batches (see [`ReadAhead`]) and
/// kept in that cache. What a batch misses is read singly, as before.
pub(crate) struct Reader {
    ahead: ReadAhead,
    /// Changesets not worth reading ahead: the walk has all it needs of them.
    skip: fn(&Repo, ChangesetId) -> bool,
}

/// What a walk of parents needs of a changeset, kept once read: one let go
/// and guessed again is not read again for it.
fn parents_known(repo: &Repo, id: ChangesetId) -> bool {
    repo.cached_parents(id).is_some() && repo.cached_generation(id).is_some()
}

impl Default for Reader {
    /// For a walk in generation order, newest first.
    fn default() -> Self {
        Reader {
            ahead: ReadAhead::new(false).walking_down(),
            skip: parents_known,
        }
    }
}

impl Reader {
    /// For a walk whose `at` may rise again, such as one level of parents
    /// at a time: nothing is let go for being above it.
    pub(crate) fn any_order() -> Self {
        Reader {
            ahead: ReadAhead::new(false),
            skip: parents_known,
        }
    }

    /// Let go of what was read ahead for `id`, for a walk that has what it
    /// needs of it from elsewhere.
    pub(crate) fn release(&mut self, id: ChangesetId) {
        self.ahead.release(id);
    }

    /// A reader that does not read ahead changesets for which `skip` holds,
    /// for a walk that needs more of them than their parents.
    pub(crate) fn skipping(skip: fn(&Repo, ChangesetId) -> bool) -> Self {
        Reader {
            skip,
            ..Reader::default()
        }
    }

    async fn ensure(&mut self, repo: &Repo, ids: &[ChangesetId], at: u64) {
        let skip = self.skip;
        self.ahead
            .ensure_skipping(repo, ids, at, MAX_BATCH, |id| skip(repo, id))
            .await
    }

    /// A changeset already read ahead, without reading it.
    pub(crate) fn take_read(&mut self, id: ChangesetId) -> Option<Changeset> {
        self.ahead.take(id).0
    }

    /// `at`: the generation the walk has reached, which bounds read-ahead.
    pub(crate) async fn parents(
        &mut self,
        repo: &Repo,
        id: ChangesetId,
        at: u64,
    ) -> Result<Arc<[ChangesetId]>> {
        if let Some(p) = repo.cached_parents(id) {
            // Reading ahead filled the cache: let its copy go, or it stays
            // held and soon stops the guessing.
            self.ahead.release(id);
            return Ok(p);
        }
        self.ensure(repo, &[id], at).await;
        match self.ahead.take(id).0 {
            Some(cs) => {
                let p: Arc<[ChangesetId]> = cs.parents.into();
                repo.remember_parents(id, p.clone());
                Ok(p)
            }
            None => repo.parents(id).await,
        }
    }

    /// The changeset `id` itself, for a walk that needs more than its
    /// parents; read ahead like [`Reader::parents`], whose cache it fills.
    pub(crate) async fn changeset(
        &mut self,
        repo: &Repo,
        id: ChangesetId,
        at: u64,
    ) -> Result<Changeset> {
        self.ensure(repo, &[id], at).await;
        let cs = match self.ahead.take(id).0 {
            Some(cs) => cs,
            None => repo.get_changeset(id).await?,
        };
        repo.remember_parents(id, cs.parents.as_slice().into());
        Ok(cs)
    }

    pub(crate) async fn generations(
        &mut self,
        repo: &Repo,
        ids: &[ChangesetId],
        at: u64,
    ) -> Result<Vec<u64>> {
        // Known without a read, also to the read-ahead: one it let go is not
        // asked for again before the walk is near it.
        let cached: Vec<Option<u64>> = ids
            .iter()
            .map(|&id| self.ahead.known_generation(repo, id))
            .collect();
        if cached.iter().all(Option::is_some) {
            let out: Vec<u64> = cached.into_iter().flatten().collect();
            for (&id, &g) in ids.iter().zip(&out) {
                self.ahead.found_generation(id, g);
            }
            return Ok(out);
        }
        let missing: Vec<ChangesetId> = ids
            .iter()
            .zip(&cached)
            .filter(|(_, g)| g.is_none())
            .map(|(id, _)| *id)
            .collect();
        self.ensure(repo, &missing, at).await;
        let mut out = Vec::with_capacity(ids.len());
        for (&id, g) in ids.iter().zip(cached) {
            let g = match g.or_else(|| repo.cached_generation(id)) {
                Some(g) => {
                    self.ahead.found_generation(id, g);
                    g
                }
                None => {
                    let g = self.ahead.generation(repo, id).await?;
                    repo.remember_generation(id, g);
                    g
                }
            };
            out.push(g);
        }
        Ok(out)
    }
}

#[cfg(test)]
impl Repo {
    /// `merge_base` as it was before it stopped at the first common
    /// ancestor, for tests and measurements.
    pub(crate) async fn merge_base_reference(
        &self,
        a: ChangesetId,
        b: ChangesetId,
    ) -> Result<Option<ChangesetId>> {
        if a == b {
            return Ok(Some(a));
        }
        if let Some(c) = self.first_parent_lca(a, b, usize::MAX).await? {
            let gc = self.generation(c).await?;
            if self.last_merge(a).await? <= gc && self.last_merge(b).await? <= gc {
                return Ok(Some(c));
            }
        }
        self.merge_base_walk(a, b).await
    }

    /// `is_ancestor` as it was before batched reads, for tests.
    pub(crate) async fn is_ancestor_reference(
        &self,
        ancestor: ChangesetId,
        descendant: ChangesetId,
    ) -> Result<bool> {
        if ancestor == descendant {
            return Ok(true);
        }
        let target = self.generation(ancestor).await?;
        if self.generation(descendant).await? <= target {
            return Ok(false);
        }
        // Fast path: ride the first-parent chain down via skip pointers.
        let mut x = descendant;
        loop {
            if x == ancestor {
                return Ok(true);
            }
            let list = derived::Skiplist::decode_of(
                x,
                &derived::derive::<derived::Skiplist>(self, x).await?,
            )?;
            match list.iter().rev().find(|e| e.generation >= target) {
                Some(e) => x = e.id,
                None => break,
            }
        }
        // Full search over all parents, pruned by generation.
        let mut seen = HashSet::from([descendant]);
        let mut stack = vec![descendant];
        while let Some(c) = stack.pop() {
            for &p in self.parents(c).await?.iter() {
                if p == ancestor {
                    return Ok(true);
                }
                if seen.insert(p) && self.generation(p).await? > target {
                    stack.push(p);
                }
            }
        }
        Ok(false)
    }

    /// `merge_base` as it was before it stopped at the first common ancestor:
    /// paint both histories down by generation until no live entry is left,
    /// then drop candidates that are ancestors of others. Tests check the
    /// current algorithm against it.
    pub(crate) async fn merge_base_walk(
        &self,
        a: ChangesetId,
        b: ChangesetId,
    ) -> Result<Option<ChangesetId>> {
        let mut flags: HashMap<ChangesetId, u8> = HashMap::new();
        let mut gens: HashMap<ChangesetId, u64> = HashMap::new();
        let mut heap: BinaryHeap<(u64, ChangesetId, bool)> = BinaryHeap::new();
        let mut live = 0usize; // heap entries pushed without STALE
        for (id, f) in [(a, P1), (b, P2)] {
            let g = self.generation(id).await?;
            gens.insert(id, g);
            *flags.entry(id).or_default() |= f;
            heap.push((g, id, false));
            live += 1;
        }
        let mut candidates = Vec::new();
        let mut result: HashSet<ChangesetId> = HashSet::new();
        while live > 0 {
            let Some((_, id, stale_at_push)) = heap.pop() else {
                break;
            };
            if !stale_at_push {
                live -= 1;
            }
            let mut f = flags[&id];
            if f & (P1 | P2) == (P1 | P2) && f & STALE == 0 && result.insert(id) {
                candidates.push(id);
                f |= STALE;
                flags.insert(id, f);
            }
            for &p in self.parents(id).await?.iter() {
                let old = flags.get(&p).copied().unwrap_or(0);
                let new = old | f;
                if new == old {
                    continue;
                }
                flags.insert(p, new);
                let g = match gens.get(&p) {
                    Some(g) => *g,
                    None => {
                        let g = self.generation(p).await?;
                        gens.insert(p, g);
                        g
                    }
                };
                heap.push((g, p, new & STALE != 0));
                if new & STALE == 0 {
                    live += 1;
                }
            }
        }
        // Drop candidates that are ancestors of other candidates.
        let mut best: Option<(u64, ChangesetId)> = None;
        'outer: for &c in &candidates {
            for &o in &candidates {
                if o != c && self.is_ancestor_reference(c, o).await? {
                    continue 'outer;
                }
            }
            let key = (gens[&c], c);
            if best.is_none_or(|b| key > b) {
                best = Some(key);
            }
        }
        Ok(best.map(|(_, id)| id))
    }
}

/// What [`Repo::paint_down`] found.
struct Walked {
    /// The maximal common ancestors, newest first.
    heads: Vec<ChangesetId>,
    /// The changesets only the first side holds, then only the second.
    only: [Vec<ChangesetId>; 2],
}

#[cfg(test)]
mod tests {
    use std::collections::BTreeMap;
    use std::sync::atomic::{AtomicU64, AtomicUsize, Ordering};
    use std::time::{Duration, Instant};

    use bytes::Bytes;
    use leep_core::memory::{MemoryBlobStore, MemoryMetaStore};
    use leep_core::{BlobStore, Changeset, Error, Hash, MetaStore, RefLogEntry, RefUpdateContext};

    use super::*;

    /// A walk through `Reader` on a cold cache reads in batches all the way
    /// down, well past what a read-ahead may hold. Each changeset read ahead
    /// puts its parents in the ancestry cache, where the walk then finds
    /// them; before, the read-ahead's copies stayed held, and past its limit
    /// the walk read one changeset per round trip.
    #[tokio::test]
    async fn a_cold_walk_of_wide_changesets_keeps_reading_in_batches() {
        let meta = Arc::new(Counter::default());
        let r = Repo::new(Arc::new(MemoryBlobStore::new()), meta.clone());
        let wide = "w".repeat(64 << 10);
        let mut tips = Vec::new();
        for side in 0..2 {
            let mut tip: Option<ChangesetId> = None;
            for n in 0..300 {
                let ps: Vec<ChangesetId> = tip.into_iter().collect();
                let body = format!("{side} {n}");
                let msg = format!("{body} {wide}");
                tip = Some(crate::tests::commit(&r, &ps, &[("f", Some(&*body))], &msg).await);
            }
            tips.push(tip.unwrap());
        }
        let cold = Repo::new(r.blobs().clone(), r.meta().clone());
        meta.cs_singles.store(0, Ordering::Relaxed);
        meta.cs_batches.store(0, Ordering::Relaxed);
        assert_eq!(cold.merge_base(tips[0], tips[1]).await.unwrap(), None);
        let singles = meta.cs_singles.load(Ordering::Relaxed);
        let batches = meta.cs_batches.load(Ordering::Relaxed);
        assert!(singles < 10, "{singles} single reads, {batches} batched");
        assert!(batches < 60, "{batches} batched reads");
    }

    /// What a land asks of its head for a base far behind: nothing between
    /// the two is walked above the newest merge.
    #[tokio::test]
    async fn is_ancestor_walks_only_below_the_newest_merge() {
        use crate::tests::{commit, repo};
        async fn walked(r: &Repo, a: ChangesetId, d: ChangesetId) -> (bool, usize) {
            let ask = async {
                let held = r.is_ancestor(a, d).await.unwrap();
                (held, WALKED.with(|c| c.get()))
            };
            WALKED.scope(std::cell::Cell::new(0), ask).await
        }
        async fn grow(r: &Repo, line: &mut Vec<ChangesetId>, n: usize) {
            for _ in 0..n {
                let at = *line.last().unwrap();
                line.push(commit(r, &[at], &[], &format!("c{}", line.len())).await);
            }
        }
        let r = repo();
        let mut line = vec![commit(&r, &[], &[("f", Some("0\n"))], "base").await];
        let side = commit(&r, &[line[0]], &[("s", Some("s\n"))], "side").await;
        let merged = commit(&r, &[line[0]], &[("m", Some("m\n"))], "merged").await;
        grow(&r, &mut line, 200).await;
        assert_eq!(walked(&r, side, line[200]).await, (false, 0));
        assert_eq!(walked(&r, line[0], line[200]).await, (true, 0));

        let files = [("m", Some("m\n"))];
        line.push(commit(&r, &[line[200], merged], &files, "merge").await);
        grow(&r, &mut line, 200).await;
        let head = line[401];
        let late = commit(&r, &[line[250]], &[("l", Some("l\n"))], "late").await;
        assert_eq!(walked(&r, late, head).await, (false, 0));
        // Behind the merge the walk is still needed: it starts at the merge.
        let (held, n) = walked(&r, merged, head).await;
        assert!(held && n < 210, "{n}");
        let (held, n) = walked(&r, side, head).await;
        assert!(!held && (200..210).contains(&n), "{n}");
    }

    /// Counts reads and can delay each call or refuse batched ones.
    #[derive(Default)]
    struct Counter {
        inner: MemoryMetaStore,
        /// Microseconds each read waits.
        latency_us: AtomicU64,
        fail_batches: bool,
        singles: AtomicUsize,
        batches: AtomicUsize,
        cs_ids: AtomicUsize,
        /// `get_changeset` and `get_changesets` calls.
        cs_singles: AtomicUsize,
        cs_batches: AtomicUsize,
        /// The kind of each `get_derived_many` call.
        derived_many: std::sync::Mutex<Vec<String>>,
    }

    impl Counter {
        async fn call(&self, batch: bool) -> leep_core::Result<()> {
            let n = if batch { &self.batches } else { &self.singles };
            n.fetch_add(1, Ordering::Relaxed);
            let us = self.latency_us.load(Ordering::Relaxed);
            if us > 0 {
                tokio::time::sleep(Duration::from_micros(us)).await;
            }
            if batch && self.fail_batches {
                return Err(Error::Storage("no batches".into()));
            }
            Ok(())
        }

        fn take(&self) -> (usize, usize) {
            (
                self.singles.swap(0, Ordering::Relaxed),
                self.batches.swap(0, Ordering::Relaxed),
            )
        }
    }

    #[async_trait::async_trait]
    impl MetaStore for Counter {
        async fn put_changeset(&self, cs: &Changeset) -> leep_core::Result<ChangesetId> {
            self.inner.put_changeset(cs).await
        }
        async fn get_changeset(&self, id: &ChangesetId) -> leep_core::Result<Option<Changeset>> {
            self.call(false).await?;
            self.cs_singles.fetch_add(1, Ordering::Relaxed);
            self.inner.get_changeset(id).await
        }
        async fn get_changesets(
            &self,
            ids: &[ChangesetId],
        ) -> leep_core::Result<Vec<Option<Changeset>>> {
            self.call(true).await?;
            self.cs_batches.fetch_add(1, Ordering::Relaxed);
            self.cs_ids.fetch_add(ids.len(), Ordering::Relaxed);
            self.inner.get_changesets(ids).await
        }
        async fn list_changesets(
            &self,
            after: Option<ChangesetId>,
            limit: usize,
        ) -> leep_core::Result<Vec<ChangesetId>> {
            self.inner.list_changesets(after, limit).await
        }
        async fn get_ref(&self, name: &str) -> leep_core::Result<Option<ChangesetId>> {
            self.inner.get_ref(name).await
        }
        async fn cas_ref_logged(
            &self,
            name: &str,
            expected: Option<ChangesetId>,
            new: Option<ChangesetId>,
            ctx: &RefUpdateContext,
        ) -> leep_core::Result<bool> {
            self.inner.cas_ref_logged(name, expected, new, ctx).await
        }
        async fn ref_log(
            &self,
            name: Option<&str>,
            before_seq: Option<u64>,
            limit: usize,
        ) -> leep_core::Result<Vec<RefLogEntry>> {
            self.inner.ref_log(name, before_seq, limit).await
        }
        async fn list_refs(&self) -> leep_core::Result<BTreeMap<String, ChangesetId>> {
            self.inner.list_refs().await
        }
        async fn get_derived(&self, kind: &str, key: &Hash) -> leep_core::Result<Option<Bytes>> {
            self.call(false).await?;
            self.inner.get_derived(kind, key).await
        }
        async fn get_derived_many(
            &self,
            kind: &str,
            keys: &[Hash],
        ) -> leep_core::Result<Vec<Option<Bytes>>> {
            self.call(true).await?;
            self.derived_many.lock().unwrap().push(kind.to_string());
            self.inner.get_derived_many(kind, keys).await
        }
        async fn put_derived(&self, kind: &str, key: &Hash, value: Bytes) -> leep_core::Result<()> {
            self.inner.put_derived(kind, key, value).await
        }
        async fn delete_derived_kind(&self, kind: &str) -> leep_core::Result<u64> {
            self.inner.delete_derived_kind(kind).await
        }

        async fn cas_derived(
            &self,
            kind: &str,
            key: &Hash,
            expected: Option<&[u8]>,
            new: Bytes,
        ) -> leep_core::Result<bool> {
            self.inner.cas_derived(kind, key, expected, new).await
        }
    }

    /// A plain path log on a warm `Repo` makes no read per entry: the walk
    /// takes parents from the ancestry cache, and the page's changesets and
    /// root trees come in one batch each. A changeset the walk must examine
    /// (un-indexed in a bounded query) is still read on the way.
    #[tokio::test]
    async fn warm_path_log_reads_its_entries_in_one_batch() {
        use leep_core::{FileChange, FileKind, RepoPath};

        use crate::derived::RootTree;
        use crate::indexing::bounded::Bounded;

        let meta = Arc::new(Counter::default());
        let r = Repo::new(Arc::new(MemoryBlobStore::new()), meta.clone());
        let mut tip: Option<ChangesetId> = None;
        for i in 0..40 {
            let mut changes = BTreeMap::new();
            let touch = |path: &str, text: String| {
                let size = text.len() as u64;
                (path.to_string(), Bytes::from(text), size)
            };
            let mut files = vec![touch("b", format!("b{i}"))];
            if i % 3 == 0 {
                files.push(touch("a", format!("a{i}")));
            }
            for (path, data, size) in files {
                let content = r.put_blob(data).await.unwrap();
                changes.insert(
                    RepoPath::new(path).unwrap(),
                    FileChange::Modify {
                        content,
                        kind: FileKind::Regular,
                        size,
                    },
                );
            }
            let cs = Changeset {
                parents: tip.into_iter().collect(),
                author: "t".into(),
                timestamp: i,
                message: format!("c{i}"),
                changes,
                extra: BTreeMap::new(),
            };
            tip = Some(r.create_changeset(cs).await.unwrap());
        }
        let tip = tip.unwrap();
        let first = r.log(tip, Some("a"), 100).await.unwrap();
        assert_eq!(first.len(), 14);

        let reset = || {
            meta.cs_singles.store(0, Ordering::Relaxed);
            meta.cs_batches.store(0, Ordering::Relaxed);
            meta.derived_many.lock().unwrap().clear();
        };
        reset();
        let again = r.log(tip, Some("a"), 100).await.unwrap();
        assert_eq!(again, first);
        assert_eq!(meta.cs_singles.load(Ordering::Relaxed), 0);
        assert_eq!(meta.cs_batches.load(Ordering::Relaxed), 1);
        let kinds = meta.derived_many.lock().unwrap().clone();
        let roots = kinds.iter().filter(|k| *k == RootTree::NAME).count();
        assert_eq!(roots, 1, "{kinds:?}");

        // The tip as the un-indexed part of a bounded query: examined, so
        // read on the walk, with the same answer.
        let mut bounded = r.clone();
        bounded.bounded = Some(Arc::new(Bounded {
            unindexed: [tip].into(),
            ..Default::default()
        }));
        reset();
        let examined = bounded.log(tip, Some("a"), 100).await.unwrap();
        assert_eq!(examined, first);
        assert_eq!(meta.cs_singles.load(Ordering::Relaxed), 1);
    }

    struct Lcg(u64);

    impl Lcg {
        fn below(&mut self, n: usize) -> usize {
            self.0 = self
                .0
                .wrapping_mul(6364136223846793005)
                .wrapping_add(1442695040888963407);
            ((self.0 >> 33) as usize) % n
        }
    }

    struct Fixture {
        blobs: Arc<dyn BlobStore>,
        meta: Arc<Counter>,
        next: u64,
    }

    impl Fixture {
        fn new(counter: Counter) -> Self {
            Fixture {
                blobs: Arc::new(MemoryBlobStore::new()),
                meta: Arc::new(counter),
                next: 0,
            }
        }

        /// A handle with an empty ancestry cache, as in a fresh process.
        fn cold(&self) -> Repo {
            Repo::new(self.blobs.clone(), self.meta.clone())
        }

        async fn add(&mut self, r: &Repo, parents: Vec<ChangesetId>) -> ChangesetId {
            self.next += 1;
            r.create_changeset(Changeset {
                parents,
                author: "t".into(),
                timestamp: self.next as i64,
                message: format!("c{}", self.next),
                changes: BTreeMap::new(),
                extra: BTreeMap::new(),
            })
            .await
            .unwrap()
        }
    }

    /// Random DAG: branches off recent and old changesets, two-parent
    /// merges (criss-crosses among them), octopus merges and extra roots.
    async fn random_dag(f: &mut Fixture, rng: &mut Lcg, n: usize) -> Vec<ChangesetId> {
        let r = f.cold();
        let mut ids: Vec<ChangesetId> = Vec::new();
        for i in 0..n {
            let len = ids.len();
            let pick = |rng: &mut Lcg, span: usize| ids[len - 1 - rng.below(len.min(span))];
            let parents = match (len, rng.below(100)) {
                (0, _) => vec![],
                (_, 0..=3) if i < n / 2 => vec![],
                (l, 4..=23) if l >= 2 => {
                    let mut ps = vec![pick(rng, 6)];
                    let extra = if rng.below(6) == 0 {
                        2 + rng.below(2)
                    } else {
                        1
                    };
                    for _ in 0..extra {
                        let p = if rng.below(2) == 0 {
                            pick(rng, 25)
                        } else {
                            ids[rng.below(len)]
                        };
                        if !ps.contains(&p) {
                            ps.push(p);
                        }
                    }
                    ps
                }
                (_, 24..=40) => vec![ids[rng.below(len)]],
                _ => vec![pick(rng, 4)],
            };
            ids.push(f.add(&r, parents).await);
        }
        ids
    }

    /// A ref move during a sweep reads its target's whole landed-copy window
    /// (ADR 0059) a batch at a time, not one changeset per read: on a cold
    /// handle, a linear history of 1,100 changesets costs a few dozen
    /// calls, and a warm one reads no changeset again.
    #[tokio::test]
    async fn a_ref_move_reads_its_rescue_window_in_batches() {
        let mut f = Fixture::new(Counter::default());
        let r = f.cold();
        let mut tip = f.add(&r, vec![]).await;
        for _ in 0..1_100 {
            tip = f.add(&r, vec![tip]).await;
        }
        crate::changeset_gc::condemn_for_test(&r, &[], 1_700_000_000).await;
        let counts = |m: &Counter| {
            let (singles, batches) = m.take();
            (
                singles,
                batches,
                m.cs_singles.swap(0, Ordering::Relaxed),
                m.cs_batches.swap(0, Ordering::Relaxed),
            )
        };
        let cold = f.cold();
        counts(&f.meta);
        cold.rescue_ref_target(tip, crate::changeset_gc::RescueBy::Ref)
            .await
            .unwrap();
        let (singles, batches, cs_singles, cs_batches) = counts(&f.meta);
        eprintln!(
            "cold: {singles} single reads ({cs_singles} changesets), {batches} batched \
             ({cs_batches} of changesets)"
        );
        assert!(
            singles + batches <= 60,
            "{singles} single, {batches} batched"
        );
        cold.rescue_ref_target(tip, crate::changeset_gc::RescueBy::Ref)
            .await
            .unwrap();
        let (singles, batches, cs_singles, cs_batches) = counts(&f.meta);
        eprintln!(
            "warm: {singles} single reads ({cs_singles} changesets), {batches} batched \
             ({cs_batches} of changesets)"
        );
        assert_eq!(
            cs_singles + cs_batches,
            0,
            "a warm window reads no changeset"
        );
    }

    /// The same with merges: a main line of 1,100 where every fifth
    /// changeset merges a side branch of 10 from 40 changesets back, so the
    /// window holds far more than 1,024 changesets.
    #[tokio::test]
    async fn a_ref_move_reads_a_window_of_merges_in_batches() {
        let mut f = Fixture::new(Counter::default());
        let r = f.cold();
        let mut line = vec![f.add(&r, vec![]).await];
        for i in 1..=1_100usize {
            let tip = *line.last().unwrap();
            let next = if i % 5 == 0 && line.len() > 40 {
                let mut side = line[line.len() - 40];
                for _ in 0..10 {
                    side = f.add(&r, vec![side]).await;
                }
                f.add(&r, vec![tip, side]).await
            } else {
                f.add(&r, vec![tip]).await
            };
            line.push(next);
        }
        let tip = *line.last().unwrap();
        crate::changeset_gc::condemn_for_test(&r, &[], 1_700_000_000).await;
        let window = f.cold().scan_window(tip).await.unwrap().len();
        let cold = f.cold();
        f.meta.take();
        f.meta.cs_singles.swap(0, Ordering::Relaxed);
        f.meta.cs_batches.swap(0, Ordering::Relaxed);
        cold.rescue_ref_target(tip, crate::changeset_gc::RescueBy::Ref)
            .await
            .unwrap();
        let (singles, batches) = f.meta.take();
        let cs_singles = f.meta.cs_singles.swap(0, Ordering::Relaxed);
        let cs_batches = f.meta.cs_batches.swap(0, Ordering::Relaxed);
        eprintln!(
            "merges: window of {window}; {singles} single reads ({cs_singles} changesets), \
             {batches} batched ({cs_batches} of changesets)"
        );
        assert!(window > crate::land::LANDED_COPY_SCAN);
        assert!(
            singles + batches <= 200,
            "{singles} single, {batches} batched"
        );
    }

    /// Skiplist and generation rows that do not decode, at random on random
    /// histories: is_ancestor, merge_base and lands answer as with good
    /// rows.
    #[tokio::test]
    async fn damaged_ancestry_rows_change_no_answer_on_random_dags() {
        use crate::derived::{DerivedKind, Generation, Skiplist};
        for seed in 1..=8u64 {
            let mut rng = Lcg(seed);
            let mut good = Fixture::new(Counter::default());
            let mut bad = Fixture::new(Counter::default());
            let n = 80 + rng.below(220);
            let ids = random_dag(&mut good, &mut Lcg(seed), n).await;
            assert_eq!(random_dag(&mut bad, &mut Lcg(seed), n).await, ids);
            let mut hit = 0;
            for &id in &ids {
                if rng.below(6) == 0 {
                    bad.meta
                        .put_derived(Generation::NAME, &id.0, Bytes::from_static(b"bad"))
                        .await
                        .unwrap();
                    hit += 1;
                }
                let row = match rng.below(8) {
                    0 => Bytes::from_static(b"bad"),
                    1 => {
                        let mut own = vec![0u8; 40];
                        own[..32].copy_from_slice(id.0.as_bytes());
                        own[39] = 1;
                        Bytes::from(own)
                    }
                    2 => {
                        let mut up = vec![0u8; 80];
                        up[39] = 1;
                        up[79] = 2;
                        Bytes::from(up)
                    }
                    _ => continue,
                };
                bad.meta
                    .put_derived(Skiplist::NAME, &id.0, row)
                    .await
                    .unwrap();
                hit += 1;
            }
            assert!(hit > 0, "seed {seed}");
            let (g, b) = (good.cold(), bad.cold());
            for _ in 0..300 {
                let (x, y) = (ids[rng.below(ids.len())], ids[rng.below(ids.len())]);
                assert_eq!(
                    b.is_ancestor(x, y).await.unwrap(),
                    g.is_ancestor(x, y).await.unwrap(),
                    "seed {seed}: is_ancestor({x}, {y})"
                );
                assert_eq!(
                    b.merge_base(x, y).await.unwrap(),
                    g.merge_base(x, y).await.unwrap(),
                    "seed {seed}: merge_base({x}, {y})"
                );
            }
            for k in 0..12 {
                let (at, cs) = (ids[rng.below(ids.len())], ids[rng.below(ids.len())]);
                let name = format!("r{k}");
                assert!(g.meta().cas_ref(&name, None, Some(at)).await.unwrap());
                assert!(b.meta().cas_ref(&name, None, Some(at)).await.unwrap());
                let show = |r: leep_core::Result<leep_core::api::LandResponse>| match r {
                    Ok(leep_core::api::LandResponse::Landed { landed, .. }) => {
                        format!("landed {landed}")
                    }
                    Ok(other) => format!("{other:?}"),
                    Err(e) => format!("error {e}"),
                };
                assert_eq!(
                    show(b.land(cs, &name).await),
                    show(g.land(cs, &name).await),
                    "seed {seed}: land {cs} on {at}"
                );
            }
        }
    }

    #[tokio::test]
    async fn merge_base_matches_the_reference_walk_on_random_dags() {
        for seed in 1..=12u64 {
            let mut rng = Lcg(seed);
            let mut f = Fixture::new(Counter {
                fail_batches: seed % 4 == 0,
                ..Default::default()
            });
            let n = 30 + rng.below(220);
            let ids = random_dag(&mut f, &mut rng, n).await;
            if seed % 3 == 0 {
                // Rows the read-ahead misses are derived again on demand.
                f.meta.delete_derived_kind("skiplist").await.unwrap();
                f.meta.delete_derived_kind("generation").await.unwrap();
            }
            let warm = f.cold();
            let reference = f.cold();
            for k in 0..400 {
                let (a, b) = (ids[rng.below(ids.len())], ids[rng.below(ids.len())]);
                let want = reference.merge_base_walk(a, b).await.unwrap();
                assert_eq!(
                    reference.merge_base_reference(a, b).await.unwrap(),
                    want,
                    "seed {seed}"
                );
                // Alternate a cache shared across queries with a fresh one.
                let r = if k % 2 == 0 { warm.clone() } else { f.cold() };
                assert_eq!(
                    r.merge_base(a, b).await.unwrap(),
                    want,
                    "merge_base({a}, {b}), seed {seed}"
                );
                assert_eq!(
                    f.cold().newest_common_ancestor(a, b, None).await.unwrap(),
                    want,
                    "seed {seed}"
                );
                assert_eq!(
                    r.is_ancestor(a, b).await.unwrap(),
                    reference.is_ancestor_reference(a, b).await.unwrap(),
                    "is_ancestor({a}, {b}), seed {seed}"
                );
            }
        }
    }

    /// `side_is_clear` is only trusted when it says the merge base is the
    /// only maximal common ancestor; check that against every changeset.
    #[tokio::test]
    async fn a_clear_side_leaves_no_common_ancestor_outside_the_merge_base() {
        let mut cleared = 0;
        for seed in 1..=8u64 {
            let mut rng = Lcg(seed);
            let mut f = Fixture::new(Counter::default());
            let n = 30 + rng.below(90);
            let ids = random_dag(&mut f, &mut rng, n).await;
            let r = f.cold();
            for _ in 0..60 {
                let (a, b) = (ids[rng.below(ids.len())], ids[rng.below(ids.len())]);
                let Some(m) = r.merge_base(a, b).await.unwrap() else {
                    continue;
                };
                let gm = r.generation(m).await.unwrap();
                for tip in [a, b] {
                    if !r.side_is_clear(tip, (gm, m), usize::MAX).await.unwrap() {
                        continue;
                    }
                    cleared += 1;
                    for &c in &ids {
                        if r.is_ancestor_reference(c, a).await.unwrap()
                            && r.is_ancestor_reference(c, b).await.unwrap()
                        {
                            assert!(
                                r.is_ancestor_reference(c, m).await.unwrap(),
                                "{c} is common to {a} and {b} but not behind {m}, seed {seed}"
                            );
                        }
                    }
                }
            }
        }
        assert!(cleared > 50, "{cleared}");
    }

    struct GitLike {
        /// First-parent chain of the head, newest first: `main[k]` is
        /// `head~k`.
        main: Vec<ChangesetId>,
        /// Topic tips merged into main, with the `k` of their merge.
        merged: Vec<(ChangesetId, usize)>,
        /// A topic forked from `head~fork` and never merged.
        open_topic: (ChangesetId, usize),
        total: usize,
    }

    /// A history shaped like git/git: a long first-parent chain into which
    /// topic branches, forked from bases up to a few hundred changesets
    /// old, are merged; some topics merge main back in first.
    async fn git_like(f: &mut Fixture, merges: usize) -> GitLike {
        let r = f.cold();
        let mut rng = Lcg(99);
        let mut main = vec![f.add(&r, vec![]).await];
        let mut merged_at = Vec::new();
        let mut total = 1;
        for _ in 0..merges {
            for _ in 0..rng.below(3) {
                let tip = *main.last().unwrap();
                main.push(f.add(&r, vec![tip]).await);
                total += 1;
            }
            let len = main.len();
            let mut topic = main[len - 1 - rng.below(len.min(400))];
            for i in 0..1 + rng.below(6) {
                let mut ps = vec![topic];
                if i == 2 && rng.below(4) == 0 {
                    ps.push(main[len - 1 - rng.below(len.min(50))]);
                    ps.dedup();
                }
                topic = f.add(&r, ps).await;
                total += 1;
            }
            let tip = *main.last().unwrap();
            let m = f.add(&r, vec![tip, topic]).await;
            main.push(m);
            merged_at.push((topic, main.len() - 1));
            total += 1;
        }
        let fork = main.len() - 1 - 800;
        let mut topic = main[fork];
        for _ in 0..5 {
            topic = f.add(&r, vec![topic]).await;
            total += 1;
        }
        let len = main.len();
        main.reverse();
        GitLike {
            main,
            merged: merged_at
                .into_iter()
                .map(|(t, at)| (t, len - 1 - at))
                .collect(),
            open_topic: (topic, len - 1 - fork),
            total,
        }
    }

    /// The cases measured, with the answer each must give.
    fn cases(g: &GitLike) -> Vec<(&'static str, ChangesetId, ChangesetId, ChangesetId)> {
        let head = g.main[0];
        let (side, _) = *g
            .merged
            .iter()
            .filter(|(_, k)| *k >= 1000)
            .min_by_key(|(_, k)| *k)
            .expect("a topic merged 1000 back");
        let root = *g.main.last().unwrap();
        vec![
            ("head vs head~1000", head, g.main[1000], g.main[1000]),
            ("head vs root", head, root, root),
            ("head vs topic merged ~1000 back", head, side, side),
            (
                "head vs open topic forked at head~800",
                head,
                g.open_topic.0,
                g.main[g.open_topic.1],
            ),
        ]
    }

    #[tokio::test]
    async fn merge_base_on_a_git_like_history_reads_little() {
        let mut f = Fixture::new(Counter::default());
        let g = git_like(&mut f, 1500).await;
        assert!(g.main.len() > 2500, "{} on main", g.main.len());
        for (name, a, b, want) in cases(&g) {
            let r = f.cold();
            f.meta.take();
            assert_eq!(r.merge_base(a, b).await.unwrap(), Some(want), "{name}");
            let (singles, batches) = f.meta.take();
            // Asked again, the walk is answered from the ancestry cache; only
            // skiplist and `last_merge-v1` rows are read again.
            assert_eq!(r.merge_base(a, b).await.unwrap(), Some(want), "{name}");
            let (warm_singles, warm_batches) = f.meta.take();
            assert!(
                warm_batches == 0 && warm_singles <= 40,
                "{name}, warm: {warm_singles} + {warm_batches}"
            );
            let reference = f.cold();
            assert_eq!(
                reference.merge_base_reference(a, b).await.unwrap(),
                Some(want),
                "{name}"
            );
            let (old_singles, old_batches) = f.meta.take();
            eprintln!(
                "{name}: {singles} single + {batches} batched reads \
                 (before: {old_singles} + {old_batches}) of {} changesets",
                g.total
            );
            if name == "head vs head~1000" || name == "head vs root" {
                // Skiplist jumps only: logarithmic in history.
                assert!(singles + batches <= 40, "{name}: {singles} + {batches}");
            } else {
                assert!(
                    singles + batches < old_singles / 20,
                    "{name}: {singles} + {batches} against {old_singles}"
                );
            }
        }
    }

    /// Before/after cost with 1 ms per metadata call, as on a busy database
    /// host. `cargo test -p leep-derive --release merge_base_cold_cost -- \
    /// --ignored --nocapture`
    #[tokio::test]
    #[ignore = "measurement; prints a table"]
    async fn merge_base_cold_cost() {
        let mut f = Fixture::new(Counter::default());
        let g = git_like(&mut f, 3000).await;
        f.meta.latency_us.store(1000, Ordering::Relaxed);
        eprintln!(
            "{} changesets, {} on the first-parent chain",
            g.total,
            g.main.len()
        );
        for (name, a, b, want) in cases(&g) {
            for (label, new) in [("before", false), ("after", true)] {
                let r = f.cold();
                f.meta.take();
                let mut times = Vec::new();
                let mut reads = Vec::new();
                for _ in 0..2 {
                    let t = Instant::now();
                    let got = if new {
                        r.merge_base(a, b).await.unwrap()
                    } else {
                        r.merge_base_reference(a, b).await.unwrap()
                    };
                    times.push(t.elapsed());
                    let (singles, batches) = f.meta.take();
                    reads.push((singles, batches, f.meta.cs_ids.swap(0, Ordering::Relaxed)));
                    assert_eq!(got, Some(want), "{name}");
                }
                eprintln!(
                    "| {name} | {label} | {:.1?}, {} + {} reads ({} changesets batched) \
                     | {:.1?}, {} + {} reads |",
                    times[0], reads[0].0, reads[0].1, reads[0].2, times[1], reads[1].0, reads[1].1
                );
            }
        }
    }

    /// ADR 0129's measurement: a branch stacked on the first of N squashed
    /// review tips merges the trunk that took all N squashes, so the walk
    /// lists the N squashes and reads their rows. Both directions, cold and
    /// warm. `LEEP_MEASURE_SQUASHES` (default 10,000) and
    /// `LEEP_MEASURE_LATENCY_US` (default 1000, per metadata call).
    /// `cargo test -p leep-derive --release merge_bases_over_squashes -- \
    /// --ignored --nocapture`
    #[tokio::test]
    #[ignore = "measurement; prints a table"]
    async fn merge_bases_over_squashes() {
        let env = |k: &str, d: u64| {
            std::env::var(k)
                .ok()
                .and_then(|v| v.parse().ok())
                .unwrap_or(d)
        };
        let n = env("LEEP_MEASURE_SQUASHES", 10_000) as usize;
        let mut f = Fixture::new(Counter::default());
        let r = f.cold();
        let mut head = f.add(&r, vec![]).await;
        let mut first = None;
        for _ in 0..n {
            let tip = f.add(&r, vec![head]).await;
            first.get_or_insert(tip);
            let s = f.add(&r, vec![head]).await;
            let row = SquashOf {
                tip,
                holds: vec![tip],
            };
            f.meta
                .put_derived(SQUASH_OF_KIND, &s.0, Bytes::from(row.encode()))
                .await
                .unwrap();
            head = s;
        }
        let first = first.unwrap();
        let stacked = f.add(&r, vec![first]).await;
        f.meta
            .latency_us
            .store(env("LEEP_MEASURE_LATENCY_US", 1000), Ordering::Relaxed);
        eprintln!("{n} squashes on the trunk, branch stacked on the first tip");
        for (label, a, b) in [
            ("branch, trunk", stacked, head),
            ("trunk, branch", head, stacked),
        ] {
            let r = f.cold();
            f.meta.take();
            for run in ["cold", "warm"] {
                let t = Instant::now();
                let got = r.merge_bases(a, b).await.unwrap();
                let el = t.elapsed();
                let (singles, batches) = f.meta.take();
                assert_eq!(got, vec![first], "{label}");
                eprintln!(
                    "| {label} | {run} | {el:.1?} | {singles} single + {batches} batched reads |"
                );
            }
        }
    }
}
