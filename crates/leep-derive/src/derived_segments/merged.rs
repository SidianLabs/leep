//! One merged in-memory index over a family's live segments, so a lookup
//! costs about the same at 10,000 segments as at 10 instead of one binary
//! search per segment. Nothing here is persisted: it is rebuilt from the
//! segment indexes a view already holds.
//!
//! Shape: a few *loose* segments (the ones published since the last fold),
//! searched one by one, and *levels* of sorted runs of 16-byte entries
//! (the key's first 8 bytes, a slot, the key's place in its segment).
//! Level `j` holds at most one run of up to `unit * growth^j` entries. When
//! the loose segments pass `loose_max` (or `unit` keys) they are sorted
//! into a run and merged into level 0; a level past its size is merged into
//! the next. Entries of retired segments are dropped by those merges, or by
//! rewriting a run once half its entries are dead.
//!
//! Which copy wins is decided at lookup, not stored: each slot has a rank
//! (its place in the manifest, newest highest), recomputed on every
//! update, so a merged segment the compactor puts in the middle of the
//! order needs no rewrite of the runs. A lookup takes the highest-ranked
//! live slot that has the key and the column, the same answer as walking
//! the segments newest first.
//!
//! Bounds aimed at, with `N` keys over all live segments, `s` the keys of
//! one new segment, and `L = log_growth(N / unit)` levels (about 4 for 160
//! million keys with the defaults):
//! - publish: `O(s log s)` to sort, plus `O(s * growth * L)` entry moves
//!   amortized; the worst single publish rewrites the largest level, `O(N)`,
//!   off the async workers, while readers keep the previous snapshot;
//! - retire or broken slot: `O(segments)`, plus a run rewrite once half its
//!   entries are dead, amortized against those retirements and done off the
//!   async workers like a fold;
//! - lookup: at most `loose_max` binary searches over loose segments plus
//!   one bucket probe per level, whatever the number of segments.
//!
//! An update never changes a snapshot in place: runs are shared between
//! snapshots and never written after they are built, so a reader holding
//! the old one keeps getting the old manifest's answers.

use std::cmp::Reverse;
use std::collections::{BinaryHeap, HashMap, HashSet};
use std::sync::Arc;

use leep_core::Hash;

use super::codec::Loc;
use super::view::Live;

/// Loose segments searched one by one before a fold.
pub const LOOSE_MAX: usize = 8;
/// Entries of level 0; also the loose keys that force a fold.
pub const LEVEL_UNIT: usize = 1 << 16;
/// How much bigger each level is than the one before.
pub const GROWTH: usize = 8;

/// One key of one segment: 16 bytes.
#[derive(Clone, Copy, Debug)]
struct Entry {
    prefix: u64,
    slot: u32,
    pos: u32,
}

/// A sorted run of entries, never changed once built.
#[derive(Debug)]
struct Run {
    /// Ascending by prefix.
    entries: Vec<Entry>,
    /// `buckets[i]..buckets[i + 1]` holds the entries whose prefix's top
    /// `bits` bits are `i`: a lookup touches a few entries, not a binary
    /// search's worth of cache misses.
    buckets: Vec<u32>,
    bits: u32,
    /// The slots with entries here and how many, ascending by slot.
    slots: Vec<(u32, u32)>,
}

impl Run {
    fn new(entries: Vec<Entry>) -> Run {
        let mut counts: HashMap<u32, u32> = HashMap::new();
        for e in &entries {
            *counts.entry(e.slot).or_default() += 1;
        }
        let mut slots: Vec<(u32, u32)> = counts.into_iter().collect();
        slots.sort_unstable();
        // About four entries a bucket.
        debug_assert!(
            u32::try_from(entries.len()).is_ok(),
            "a run past 2^32 entries"
        );
        let bits = (usize::BITS - (entries.len() / 4).leading_zeros()).min(32);
        let n = 1usize << bits;
        let mut buckets = Vec::with_capacity(n + 1);
        let mut i = 0;
        for b in 0..n as u64 {
            while i < entries.len() && top(entries[i].prefix, bits) < b {
                i += 1;
            }
            buckets.push(i as u32);
        }
        buckets.push(entries.len() as u32);
        Run {
            entries,
            buckets,
            bits,
            slots,
        }
    }

    /// The entries whose prefix is `p`.
    fn equal(&self, p: u64) -> &[Entry] {
        let b = top(p, self.bits) as usize;
        let span = &self.entries[self.buckets[b] as usize..self.buckets[b + 1] as usize];
        let from = span.partition_point(|e| e.prefix < p);
        let to = from + span[from..].partition_point(|e| e.prefix == p);
        &span[from..to]
    }

    fn len(&self) -> usize {
        self.entries.len()
    }

    fn dead(&self, slots: &[Option<Slot>]) -> usize {
        self.slots
            .iter()
            .filter(|(s, _)| slots[*s as usize].is_none())
            .map(|(_, n)| *n as usize)
            .sum()
    }

    fn memory(&self) -> usize {
        self.entries.len() * size_of::<Entry>() + self.buckets.len() * 4 + self.slots.len() * 8
    }
}

/// The top `bits` bits of `p`.
fn top(p: u64, bits: u32) -> u64 {
    if bits == 0 {
        0
    } else {
        p >> (64 - bits)
    }
}

fn prefix(k: &Hash) -> u64 {
    u64::from_be_bytes(k.0[..8].try_into().expect("8 bytes"))
}

#[derive(Clone, Debug)]
struct Slot {
    live: Arc<Live>,
    /// Higher is newer.
    rank: u32,
}

/// A snapshot of the merged index of one family's live segments.
#[derive(Clone, Debug)]
pub struct MergedIndex {
    /// By slot number; `None`: retired or broken. A slot any run still
    /// names is never reused (`settle` leaves it out of `free`, and
    /// `alloc` takes only from `free`), so an entry never points into
    /// another segment; the full-key check in `find` is a guard on top.
    slots: Vec<Option<Slot>>,
    /// Live slots by segment index blob.
    by_index: HashMap<Hash, u32>,
    loose: Vec<u32>,
    levels: Vec<Option<Arc<Run>>>,
    free: Vec<u32>,
    loose_max: usize,
    unit: usize,
    growth: usize,
}

impl Default for MergedIndex {
    fn default() -> Self {
        MergedIndex::with_shape(LOOSE_MAX, LEVEL_UNIT, GROWTH)
    }
}

impl MergedIndex {
    /// An empty index of another shape: tests use tiny levels so every
    /// path runs on small inputs.
    pub fn with_shape(loose_max: usize, unit: usize, growth: usize) -> Self {
        MergedIndex {
            slots: Vec::new(),
            by_index: HashMap::new(),
            loose: Vec::new(),
            levels: Vec::new(),
            free: Vec::new(),
            loose_max: loose_max.max(1),
            unit: unit.max(1),
            growth: growth.max(2),
        }
    }

    /// Whether updating to `segs` is cheap enough to run inline: the same
    /// live segments, so nothing folds, and no run is due a rewrite (a
    /// broken segment, dropped by [`Self::without`], leaves its entries
    /// dead until the next update, which may rewrite a whole run).
    pub fn cheap_update(&self, segs: &[Arc<Live>]) -> bool {
        segs.len() == self.by_index.len()
            && segs.iter().all(|l| self.by_index.contains_key(&l.r.index))
            && !self
                .levels
                .iter()
                .flatten()
                .any(|r| r.dead(&self.slots) * 2 > r.len())
    }

    /// The index of `segs` (the live segments, newest first), reusing this
    /// one's runs.
    pub fn update(&self, segs: &[Arc<Live>]) -> MergedIndex {
        let mut m = self.clone();
        let n = segs.len() as u32;
        let mut by_index: HashMap<Hash, u32> = HashMap::with_capacity(segs.len());
        for (i, l) in segs.iter().enumerate() {
            if by_index.contains_key(&l.r.index) {
                continue;
            }
            let slot = Slot {
                live: l.clone(),
                rank: n - i as u32,
            };
            let s = match m.by_index.get(&l.r.index) {
                Some(&s) => s,
                None => {
                    let s = m.alloc();
                    m.loose.push(s);
                    s
                }
            };
            m.slots[s as usize] = Some(slot);
            by_index.insert(l.r.index, s);
        }
        for (h, s) in &m.by_index {
            if !by_index.contains_key(h) {
                m.slots[*s as usize] = None;
            }
        }
        m.by_index = by_index;
        m.settle();
        m
    }

    /// This index without the segment `index` (its data cannot be read):
    /// lookups fall through to an older copy.
    pub fn without(&self, index: &Hash) -> MergedIndex {
        let mut m = self.clone();
        if let Some(s) = m.by_index.remove(index) {
            m.slots[s as usize] = None;
            m.loose.retain(|&l| l != s);
        }
        m
    }

    /// The newest live segment holding `key`'s value of `col`, and where.
    pub fn find(&self, key: &Hash, col: u8) -> Option<(Arc<Live>, Loc)> {
        let mut best: Option<(u32, &Arc<Live>, Loc)> = None;
        let beats = |best: &Option<(u32, &Arc<Live>, Loc)>, rank: u32| {
            best.as_ref().is_none_or(|b| rank > b.0)
        };
        for &s in &self.loose {
            let Some(sl) = &self.slots[s as usize] else {
                continue;
            };
            if !beats(&best, sl.rank) || !sl.live.r.has(col) {
                continue;
            }
            if let Some(loc) = sl.live.idx.locate(key, col) {
                best = Some((sl.rank, &sl.live, loc));
            }
        }
        let p = prefix(key);
        for run in self.levels.iter().flatten() {
            for e in run.equal(p) {
                let Some(sl) = &self.slots[e.slot as usize] else {
                    continue;
                };
                if !beats(&best, sl.rank) || !sl.live.r.has(col) {
                    continue;
                }
                if sl.live.idx.keys().get(e.pos as usize) != Some(key) {
                    continue;
                }
                if let Some(loc) = sl.live.idx.locate_pos(e.pos, col) {
                    best = Some((sl.rank, &sl.live, loc));
                }
            }
        }
        best.map(|(_, l, loc)| (l.clone(), loc))
    }

    /// Keys a live segment holds a value of `col` for, each once: the keys
    /// [`Self::find`] finds for `col`. One pass over the runs and the loose
    /// segments in key-prefix order. It holds a cursor per run and loose
    /// segment and the keys of one prefix at a time, not a set of keys.
    pub fn distinct(&self, col: u8) -> u64 {
        enum Source<'a> {
            Run(&'a [Entry]),
            Loose(&'a Live),
        }
        let prefix_at = |src: &Source<'_>, at: usize| match src {
            Source::Run(entries) => entries.get(at).map(|e| e.prefix),
            Source::Loose(l) => l.idx.keys().get(at).map(prefix),
        };
        let mut sources: Vec<(Source<'_>, usize)> = Vec::new();
        for run in self.levels.iter().flatten() {
            sources.push((Source::Run(&run.entries), 0));
        }
        for &s in &self.loose {
            if let Some(sl) = &self.slots[s as usize] {
                if sl.live.r.has(col) {
                    sources.push((Source::Loose(&sl.live), 0));
                }
            }
        }
        let mut next: BinaryHeap<Reverse<(u64, usize)>> = sources
            .iter()
            .enumerate()
            .filter_map(|(i, (src, at))| prefix_at(src, *at).map(|p| Reverse((p, i))))
            .collect();
        // The keys with the current prefix: different keys can share one.
        let mut keys: Vec<Hash> = Vec::new();
        let mut n = 0u64;
        while let Some(&Reverse((p, _))) = next.peek() {
            while let Some(&Reverse((q, i))) = next.peek() {
                if q != p {
                    break;
                }
                next.pop();
                let (src, at) = &mut sources[i];
                match src {
                    Source::Run(entries) => {
                        while let Some(e) = entries.get(*at).filter(|e| e.prefix == p) {
                            *at += 1;
                            let Some(sl) = &self.slots[e.slot as usize] else {
                                continue;
                            };
                            if !sl.live.r.has(col) || !sl.live.idx.has_pos(e.pos, col) {
                                continue;
                            }
                            if let Some(k) = sl.live.idx.keys().get(e.pos as usize) {
                                keys.push(*k);
                            }
                        }
                    }
                    Source::Loose(l) => {
                        let all = l.idx.keys();
                        while let Some(k) = all.get(*at).filter(|k| prefix(k) == p) {
                            if l.idx.has_pos(*at as u32, col) {
                                keys.push(*k);
                            }
                            *at += 1;
                        }
                    }
                }
                if let Some(q) = prefix_at(src, *at) {
                    next.push(Reverse((q, i)));
                }
            }
            keys.sort_unstable();
            keys.dedup();
            n += keys.len() as u64;
            keys.clear();
        }
        n
    }

    /// Bytes this snapshot holds beyond the segment indexes, about.
    pub fn memory(&self) -> usize {
        self.levels
            .iter()
            .flatten()
            .map(|r| r.memory())
            .sum::<usize>()
            + self.slots.len() * size_of::<Option<Slot>>()
            + self.by_index.len() * (size_of::<(Hash, u32)>() + 8)
            + (self.loose.len() + self.free.len()) * 4
    }

    /// Entries in the runs, live or not.
    pub fn entries(&self) -> usize {
        self.levels.iter().flatten().map(|r| r.len()).sum()
    }

    /// Runs, for tests and benches.
    pub fn runs(&self) -> usize {
        self.levels.iter().flatten().count()
    }

    fn alloc(&mut self) -> u32 {
        match self.free.pop() {
            Some(s) => {
                debug_assert!(
                    !self
                        .levels
                        .iter()
                        .flatten()
                        .any(|r| r.slots.binary_search_by_key(&s, |(x, _)| *x).is_ok()),
                    "slot {s} reused while a run names it"
                );
                s
            }
            None => {
                self.slots.push(None);
                u32::try_from(self.slots.len() - 1).expect("under 2^32 slots")
            }
        }
    }

    /// After slots changed: fold the loose segments if due, drop runs that
    /// are mostly dead, and free the dead slots no run names.
    fn settle(&mut self) {
        self.loose.retain(|&s| self.slots[s as usize].is_some());
        let loose_keys: usize = self
            .loose
            .iter()
            .filter_map(|&s| self.slots[s as usize].as_ref())
            .map(|sl| sl.live.idx.len())
            .sum();
        if self.loose.len() > self.loose_max || loose_keys >= self.unit {
            self.fold();
        }
        for j in 0..self.levels.len() {
            let Some(run) = &self.levels[j] else {
                continue;
            };
            let dead = run.dead(&self.slots);
            if dead * 2 > run.len() {
                let kept: Vec<Entry> = run
                    .entries
                    .iter()
                    .filter(|e| self.slots[e.slot as usize].is_some())
                    .copied()
                    .collect();
                self.levels[j] = (!kept.is_empty()).then(|| Arc::new(Run::new(kept)));
            }
        }
        while self.levels.last().is_some_and(|l| l.is_none()) {
            self.levels.pop();
        }
        let named: HashSet<u32> = self
            .levels
            .iter()
            .flatten()
            .flat_map(|r| r.slots.iter().map(|(s, _)| *s))
            .collect();
        self.free = (0..self.slots.len() as u32)
            .filter(|s| self.slots[*s as usize].is_none() && !named.contains(s))
            .collect();
        // Trailing free slots go, so the table shrinks with the segments.
        while self.slots.len() as u32 > 0
            && self.free.last() == Some(&(self.slots.len() as u32 - 1))
        {
            self.free.pop();
            self.slots.pop();
        }
    }

    /// Sort the loose segments into a run and merge it down the levels.
    fn fold(&mut self) {
        let mut entries = Vec::new();
        for &s in &self.loose {
            let Some(sl) = &self.slots[s as usize] else {
                continue;
            };
            debug_assert!(u32::try_from(sl.live.idx.len()).is_ok());
            entries.extend(sl.live.idx.keys().iter().enumerate().map(|(pos, k)| Entry {
                prefix: prefix(k),
                slot: s,
                pos: pos as u32,
            }));
        }
        self.loose.clear();
        entries.sort_unstable_by_key(|e| e.prefix);
        if entries.is_empty() {
            return;
        }
        let mut cur = Arc::new(Run::new(entries));
        let mut j = 0;
        let mut cap = self.unit;
        loop {
            if self.levels.len() <= j {
                self.levels.push(None);
            }
            let merged = match self.levels[j].take() {
                None => cur,
                Some(old) => Arc::new(self.merge(&old, &cur)),
            };
            if merged.len() > cap {
                cur = merged;
                j += 1;
                cap = cap.saturating_mul(self.growth);
                continue;
            }
            if !merged.entries.is_empty() {
                self.levels[j] = Some(merged);
            }
            return;
        }
    }

    /// The live entries of `a` and `b`, in order.
    fn merge(&self, a: &Run, b: &Run) -> Run {
        let live = |e: &&Entry| self.slots[e.slot as usize].is_some();
        let mut out = Vec::with_capacity(a.len() + b.len());
        let mut x = a.entries.iter().filter(live).peekable();
        let mut y = b.entries.iter().filter(live).peekable();
        loop {
            let e = match (x.peek(), y.peek()) {
                (Some(p), Some(q)) => {
                    if p.prefix <= q.prefix {
                        x.next()
                    } else {
                        y.next()
                    }
                }
                (Some(_), None) => x.next(),
                (None, Some(_)) => y.next(),
                (None, None) => break,
            };
            out.push(*e.expect("peeked"));
        }
        Run::new(out)
    }
}

#[cfg(test)]
mod tests {
    use std::collections::BTreeMap;

    use bytes::Bytes;

    use super::super::codec::{
        self, SealRow, SegmentRef, COL_GENERATION, COL_LAST_MERGE, FAMILY_CHANGESET_V2,
    };
    use super::*;
    use crate::derived_segments::tests::Rng;

    const COLS: [u8; 2] = [COL_GENERATION, COL_LAST_MERGE];

    /// A segment of `rows`: key and the columns it has (at least one).
    fn segment(rows: &[(Hash, Vec<u8>)], nonce: u64) -> Arc<Live> {
        let rows: Vec<SealRow> = rows
            .iter()
            .enumerate()
            .map(|(i, (k, cols))| SealRow {
                key: *k,
                order: i as u64,
                values: cols
                    .iter()
                    .map(|c| (*c, Bytes::copy_from_slice(&nonce.to_be_bytes())))
                    .collect(),
            })
            .collect();
        let (enc, bad) = codec::encode(FAMILY_CHANGESET_V2, &rows, nonce).unwrap();
        assert!(bad.is_empty());
        let idx = codec::decode_index(&enc.index.0, &enc.index.1).unwrap();
        Arc::new(Live {
            r: enc.seg,
            idx: Arc::new(idx),
        })
    }

    /// What `SegmentView::find` did before: the first segment, newest
    /// first, whose columns allow `col` and that holds the key.
    fn walk(segs: &[Arc<Live>], key: &Hash, col: u8) -> Option<(Hash, Loc)> {
        segs.iter()
            .filter(|l| l.r.has(col))
            .find_map(|l| l.idx.locate(key, col).map(|loc| (l.r.index, loc)))
    }

    /// What `SegmentView::sealed_distinct` did before: each key with `col`
    /// counted in the newest segment, of those whose columns allow `col`,
    /// that holds it with `col`.
    fn distinct_walk(segs: &[Arc<Live>], col: u8) -> u64 {
        let segs: Vec<&Arc<Live>> = segs.iter().filter(|l| l.r.has(col)).collect();
        let mut n = 0;
        for (i, l) in segs.iter().enumerate() {
            n += l
                .idx
                .keys_with(col)
                .filter(|k| !segs[..i].iter().any(|newer| newer.idx.has(k, col)))
                .count() as u64;
        }
        n
    }

    fn check(m: &MergedIndex, segs: &[Arc<Live>], keys: &[Hash], what: &str) {
        for col in [COL_GENERATION, COL_LAST_MERGE, 9] {
            for k in keys {
                let got = m.find(k, col).map(|(l, loc)| (l.r.index, loc));
                assert_eq!(got, walk(segs, k, col), "{what}: key {k} column {col}");
            }
            assert_eq!(
                m.distinct(col),
                distinct_walk(segs, col),
                "{what}: distinct, column {col}"
            );
        }
    }

    /// Random keys, some sharing their first 8 bytes so a run holds
    /// different keys under one prefix.
    fn universe(rng: &mut Rng, n: usize) -> Vec<Hash> {
        let mut keys = Vec::with_capacity(n);
        for i in 0..n {
            let mut b = [0u8; 32];
            if i % 5 == 4 {
                b = keys[rng.below(i as u64) as usize];
                b[31] ^= 1 + rng.below(255) as u8;
            } else {
                for chunk in b.chunks_mut(8) {
                    chunk.copy_from_slice(&rng.next().to_be_bytes());
                }
            }
            keys.push(b);
        }
        keys.sort();
        keys.dedup();
        keys.into_iter().map(Hash).collect()
    }

    fn rows(rng: &mut Rng, keys: &[Hash], most: usize) -> Vec<(Hash, Vec<u8>)> {
        let n = 1 + rng.below(most as u64) as usize;
        let mut picked: BTreeMap<Hash, Vec<u8>> = BTreeMap::new();
        for _ in 0..n {
            let k = keys[rng.below(keys.len() as u64) as usize];
            let cols = match rng.below(3) {
                0 => vec![COL_GENERATION],
                1 => vec![COL_LAST_MERGE],
                _ => COLS.to_vec(),
            };
            picked.insert(k, cols);
        }
        picked.into_iter().collect()
    }

    /// The distinct count is the walk's over sets of segments where keys
    /// are in several segments, the newest segment holding a key may lack
    /// the column, segments are retired (their entries stay dead in a run
    /// until it is rewritten), broken, empty or without the column, and
    /// runs and loose segments are both searched. `check` compares it at
    /// every step of the other tests too.
    #[test]
    fn the_distinct_count_is_the_walks() {
        let (mut both, mut dead) = (0, 0);
        for seed in 1..=60u64 {
            let mut rng = Rng(seed.wrapping_mul(0x2545_f491_4f6c_dd1d));
            // Few keys, so most are in several segments.
            let n = 20 + rng.below(60) as usize;
            let keys = universe(&mut rng, n);
            let mut live: Vec<Arc<Live>> = Vec::new();
            let mut m = MergedIndex::with_shape(
                1 + rng.below(3) as usize,
                4 + rng.below(30) as usize,
                2 + rng.below(3) as usize,
            );
            for step in 0..60u64 {
                let nonce = (seed << 32) + step;
                match rng.below(8) {
                    0..=3 => live.push(segment(&rows(&mut rng, &keys, 25), nonce)),
                    4 => live.push(segment(&[], nonce)),
                    5 if !live.is_empty() => {
                        live.remove(rng.below(live.len() as u64) as usize);
                    }
                    6 if !live.is_empty() => {
                        let i = rng.below(live.len() as u64) as usize;
                        let r = SegmentRef {
                            columns: live[i].r.columns & !(1 << COLS[rng.below(2) as usize]),
                            ..live[i].r
                        };
                        live[i] = Arc::new(Live {
                            r,
                            idx: live[i].idx.clone(),
                        });
                    }
                    7 if !live.is_empty() => {
                        // Broken: out of the index until the next update.
                        let h = live[rng.below(live.len() as u64) as usize].r.index;
                        let left = m.without(&h);
                        let segs: Vec<Arc<Live>> = live
                            .iter()
                            .rev()
                            .filter(|l| l.r.index != h)
                            .cloned()
                            .collect();
                        for col in [COL_GENERATION, COL_LAST_MERGE, 9] {
                            assert_eq!(
                                left.distinct(col),
                                distinct_walk(&segs, col),
                                "seed {seed} step {step} broken, column {col}"
                            );
                        }
                        continue;
                    }
                    _ => live.push(segment(&rows(&mut rng, &keys, 4), nonce)),
                }
                let segs: Vec<Arc<Live>> = live.iter().rev().cloned().collect();
                m = m.update(&segs);
                both += usize::from(m.runs() > 0 && !m.loose.is_empty());
                dead += usize::from(m.levels.iter().flatten().any(|r| r.dead(&m.slots) > 0));
                for col in [COL_GENERATION, COL_LAST_MERGE, 9] {
                    assert_eq!(
                        m.distinct(col),
                        distinct_walk(&segs, col),
                        "seed {seed} step {step}, column {col}"
                    );
                }
            }
        }
        // The cases the test is for were met, not just possible.
        assert!(both > 100 && dead > 100, "{both} {dead}");
    }

    /// The merged index answers like the linear walk through publishes
    /// (newer copies override older ones), compactor merges that put a
    /// segment mid-order, retirements, columns dropped from a segment,
    /// broken slots that fall through to an older copy and come back, and
    /// keys in several segments with the column in only some; and a
    /// snapshot taken before any of it keeps answering for its manifest.
    /// (Reusing a slot a run still names gives no wrong answer here, since
    /// the full-key check rejects the stale entries; the empty-index check
    /// at the end and the assertion in `alloc` are what catch it.)
    #[test]
    fn the_merged_index_answers_like_the_walk() {
        for seed in 1..=40u64 {
            let mut rng = Rng(seed.wrapping_mul(0x9e37_79b9_7f4a_7c15));
            let keys = universe(&mut rng, 120);
            let mut probes = keys.clone();
            probes.extend(universe(&mut rng, 20));
            // The manifest's live list, oldest first, and the broken ones.
            let mut live: Vec<Arc<Live>> = Vec::new();
            let mut broken: HashSet<Hash> = HashSet::new();
            let shape = (
                1 + rng.below(3) as usize,
                4 + rng.below(40) as usize,
                2 + rng.below(3) as usize,
            );
            let mut m = MergedIndex::with_shape(shape.0, shape.1, shape.2);
            let mut nonce = seed << 32;
            let mut held: Vec<(MergedIndex, Vec<Arc<Live>>)> = Vec::new();
            for step in 0..80 {
                nonce += 1;
                let newest_first = |live: &[Arc<Live>], broken: &HashSet<Hash>| {
                    live.iter()
                        .rev()
                        .filter(|l| !broken.contains(&l.r.index))
                        .cloned()
                        .collect::<Vec<_>>()
                };
                let op = rng.below(10);
                let what;
                match op {
                    0..=3 => {
                        what = "publish";
                        live.push(segment(&rows(&mut rng, &keys, 30), nonce));
                    }
                    4 if live.len() >= 2 => {
                        what = "merge";
                        let k = 2 + rng.below(live.len().min(4) as u64 - 1) as usize;
                        let k = k.min(live.len());
                        let at = rng.below((live.len() - k + 1) as u64) as usize;
                        let mut union: BTreeMap<Hash, Vec<u8>> = BTreeMap::new();
                        for l in &live[at..at + k] {
                            for key in l.idx.keys() {
                                let cols: Vec<u8> = COLS
                                    .iter()
                                    .copied()
                                    .filter(|c| l.idx.has(key, *c))
                                    .collect();
                                let e = union.entry(*key).or_default();
                                for c in cols {
                                    if !e.contains(&c) {
                                        e.push(c);
                                    }
                                }
                            }
                        }
                        let rows: Vec<(Hash, Vec<u8>)> = union.into_iter().collect();
                        let merged = segment(&rows, nonce);
                        live.splice(at..at + k, [merged]);
                    }
                    5 if !live.is_empty() => {
                        what = "retire";
                        let i = rng.below(live.len() as u64) as usize;
                        live.remove(i);
                    }
                    6 if !live.is_empty() => {
                        what = "drop a column";
                        let i = rng.below(live.len() as u64) as usize;
                        let c = COLS[rng.below(2) as usize];
                        let r = SegmentRef {
                            columns: live[i].r.columns & !(1 << c),
                            ..live[i].r
                        };
                        live[i] = Arc::new(Live {
                            r,
                            idx: live[i].idx.clone(),
                        });
                    }
                    7 if !live.is_empty() => {
                        // `mark_broken`: out of the view until the next update.
                        let i = rng.below(live.len() as u64) as usize;
                        let h = live[i].r.index;
                        broken.insert(h);
                        m = m.without(&h);
                        check(&m, &newest_first(&live, &broken), &probes, "broken");
                        continue;
                    }
                    8 => {
                        what = "retry broken";
                        broken.clear();
                    }
                    9 => {
                        what = "hold";
                        held.push((m.clone(), newest_first(&live, &broken)));
                    }
                    _ => {
                        what = "publish";
                        live.push(segment(&rows(&mut rng, &keys, 6), nonce));
                    }
                }
                let segs = newest_first(&live, &broken);
                m = m.update(&segs);
                check(
                    &m,
                    &segs,
                    &probes,
                    &format!("seed {seed} step {step} {what}"),
                );
            }
            // Nothing leaks: with every segment retired the index is empty.
            let empty = m.update(&[]);
            assert_eq!(
                (empty.slots.len(), empty.runs(), empty.loose.len()),
                (0, 0, 0),
                "seed {seed}"
            );
            // A reader holding an old snapshot still gets its manifest's
            // answers, whatever came after (slots reused, runs merged).
            for (i, (old, segs)) in held.iter().enumerate() {
                check(old, segs, &probes, &format!("seed {seed} held {i}"));
            }
        }
    }

    /// The production shape (8 loose segments, 65,536-entry first level,
    /// growth 8): 16,384-key publishes fold into level 0 and spill into
    /// level 1, a retirement makes a run due a rewrite, and the answers
    /// stay the walk's on a sample of keys.
    #[test]
    fn the_default_shape_answers_like_the_walk() {
        let mut rng = Rng(11);
        let mut segs: Vec<Arc<Live>> = Vec::new();
        let mut keys: Vec<Hash> = Vec::new();
        let mut m = MergedIndex::default();
        for i in 0..10u64 {
            let rows: Vec<(Hash, Vec<u8>)> = (0..16_384)
                .map(|j| {
                    // One key in 8 repeats an earlier segment's: overrides.
                    let k = if j % 8 == 0 && !keys.is_empty() {
                        keys[rng.below(keys.len() as u64) as usize]
                    } else {
                        let mut b = [0u8; 32];
                        for c in b.chunks_mut(8) {
                            c.copy_from_slice(&rng.next().to_be_bytes());
                        }
                        Hash(b)
                    };
                    (
                        k,
                        if j % 3 == 0 {
                            COLS.to_vec()
                        } else {
                            vec![COL_GENERATION]
                        },
                    )
                })
                .collect::<BTreeMap<_, _>>()
                .into_iter()
                .collect();
            keys.extend(rows.iter().map(|(k, _)| *k));
            segs.insert(0, segment(&rows, i + 1));
            m = m.update(&segs);
        }
        assert!(
            m.levels.len() >= 2 && m.runs() >= 1,
            "levels {:?}",
            m.levels.len()
        );
        let mut sample: Vec<Hash> = (0..2_000)
            .map(|_| keys[rng.below(keys.len() as u64) as usize])
            .collect();
        sample.extend(universe(&mut rng, 200));
        check(&m, &segs, &sample, "after 10 publishes");
        // Break the oldest segments until a run is mostly dead: the next
        // update is not cheap, and rewrites it.
        let mut live = segs.clone();
        while m.cheap_update(&live) {
            let gone = live.pop().expect("a segment to break");
            m = m.without(&gone.r.index);
        }
        let before = m.entries();
        m = m.update(&live);
        assert!(m.entries() < before, "{} then {}", before, m.entries());
        assert!(m.cheap_update(&live));
        check(&m, &live, &sample, "after the rewrite");
    }

    /// Levels stay few and a fold keeps every key: a long run of
    /// publishes over the default shape ends with no more runs than levels.
    #[test]
    fn publishes_keep_few_runs() {
        let mut rng = Rng(7);
        let keys = universe(&mut rng, 4000);
        let mut segs: Vec<Arc<Live>> = Vec::new();
        let mut m = MergedIndex::with_shape(4, 64, 4);
        for i in 0..200u64 {
            segs.insert(0, segment(&rows(&mut rng, &keys, 40), i + 1));
            m = m.update(&segs);
            assert!(m.loose.len() <= 4);
        }
        // 200 segments of about 20 keys: about 4,000 entries, so levels of
        // 64, 256, 1,024, 4,096 at most.
        assert!(m.runs() <= 5, "{} runs", m.runs());
        check(&m, &segs, &keys, "after 200 publishes");
    }
}
