//! The merged segment index against the walk over every segment it
//! replaces (see docs/PERFORMANCE.md, "Merged segment index").
//!
//! A family of 10, 100, 1,000 or 10,000 live segments of
//! `LEEP_BENCH_SEGMENT_KEYS` keys each (default 256: 10,000 segments of
//! 16,384 keys would not fit in memory here). Measured: a lookup that hits
//! and one that misses; one publish of a 16,384-key segment, amortized
//! over a stream of them; retiring one such segment; marking one broken;
//! and the cold build. Each size also prints the bytes per key of the
//! segment indexes and of the merged index. `LEEP_BENCH_SEGMENT_COUNTS`
//! (comma-separated) picks the sizes, for instance `10` with 262,144 keys a
//! segment: as many keys as 10,000 segments of 256, to tell the cost of the
//! segment count from that of the memory touched. `LEEP_BENCH_LARGE=1` adds
//! the walk at 10,000 segments.

use std::hint::black_box;
use std::sync::Arc;
use std::time::{Duration, Instant};

use bytes::Bytes;
use criterion::{criterion_group, criterion_main, BatchSize, Criterion};
use leep_core::Hash;
use leep_derive::derived_segments::codec::{
    self, SealRow, COL_GENERATION, COL_LAST_MERGE, FAMILY_CHANGESET_V2,
};
use leep_derive::derived_segments::merged::MergedIndex;
use leep_derive::derived_segments::view::Live;

const SIZES: [usize; 4] = [10, 100, 1_000, 10_000];
const PUBLISH_KEYS: usize = 16_384;
/// New segments kept live in the publish stream before the oldest retires.
const STREAM: usize = 16;

struct Lcg(u64);

impl Lcg {
    fn next(&mut self) -> u64 {
        self.0 = self
            .0
            .wrapping_mul(6364136223846793005)
            .wrapping_add(1442695040888963407);
        self.0
    }

    fn key(&mut self) -> Hash {
        let mut b = [0u8; 32];
        for c in b.chunks_mut(8) {
            c.copy_from_slice(&self.next().to_be_bytes());
        }
        Hash(b)
    }
}

fn segment_counts() -> Vec<usize> {
    std::env::var("LEEP_BENCH_SEGMENT_COUNTS")
        .ok()
        .map(|v| v.split(',').filter_map(|n| n.trim().parse().ok()).collect())
        .unwrap_or_else(|| SIZES.to_vec())
}

fn segment_keys() -> usize {
    std::env::var("LEEP_BENCH_SEGMENT_KEYS")
        .ok()
        .and_then(|v| v.parse().ok())
        .unwrap_or(256)
}

/// A segment of `keys`, every key with a generation and one in four with
/// a last merge too.
fn segment(keys: &[Hash], nonce: u64) -> Arc<Live> {
    let rows: Vec<SealRow> = keys
        .iter()
        .enumerate()
        .map(|(i, k)| {
            let v = Bytes::copy_from_slice(&(i as u64).to_be_bytes());
            let mut values = vec![(COL_GENERATION, v.clone())];
            if i % 4 == 0 {
                values.push((COL_LAST_MERGE, v));
            }
            SealRow {
                key: *k,
                order: i as u64,
                values,
            }
        })
        .collect();
    let (enc, _) = codec::encode(FAMILY_CHANGESET_V2, &rows, nonce).unwrap();
    let idx = codec::decode_index(&enc.index.0, &enc.index.1).unwrap();
    Arc::new(Live {
        r: enc.seg,
        idx: Arc::new(idx),
    })
}

/// `n` segments, newest first, and every key they hold.
fn family(rng: &mut Lcg, n: usize, per: usize) -> (Vec<Arc<Live>>, Vec<Hash>) {
    let mut all = Vec::with_capacity(n * per);
    let segs = (0..n)
        .map(|i| {
            let keys: Vec<Hash> = (0..per).map(|_| rng.key()).collect();
            all.extend_from_slice(&keys);
            segment(&keys, i as u64 + 1)
        })
        .collect();
    (segs, all)
}

/// What `SegmentView::find` did before the merged index.
fn walk(segs: &[Arc<Live>], key: &Hash, col: u8) -> bool {
    segs.iter()
        .filter(|l| l.r.has(col))
        .find_map(|l| l.idx.locate(key, col))
        .is_some()
}

fn benches(c: &mut Criterion) {
    let per = segment_keys();
    let mut rng = Lcg(0x5eed);
    let pool: Vec<Arc<Live>> = (0..STREAM * 2)
        .map(|i| {
            let keys: Vec<Hash> = (0..PUBLISH_KEYS).map(|_| rng.key()).collect();
            segment(&keys, 1_000_000 + i as u64)
        })
        .collect();
    for n in segment_counts() {
        let (segs, keys) = family(&mut rng, n, per);
        let t = Instant::now();
        let m = MergedIndex::default().update(&segs);
        let cold = t.elapsed();
        let idx_bytes: usize = segs.iter().map(|l| l.idx.memory()).sum();
        println!(
            "segments {n} x {per} keys: segment indexes {:.1} B/key, merged index {:.1} B/key \
             ({} runs), cold build {cold:?}",
            idx_bytes as f64 / keys.len() as f64,
            m.memory() as f64 / keys.len() as f64,
            m.runs(),
        );
        let hits: Vec<Hash> = (0..4096)
            .map(|_| keys[rng.next() as usize % keys.len()])
            .collect();
        let misses: Vec<Hash> = (0..4096).map(|_| rng.key()).collect();
        let mut g = c.benchmark_group(format!("segments/{n}x{per}"));
        g.sample_size(20).measurement_time(Duration::from_secs(3));
        for (what, probes) in [("hit", &hits), ("miss", &misses)] {
            let mut i = 0;
            g.bench_function(format!("find_{what}"), |b| {
                b.iter(|| {
                    i = (i + 1) % probes.len();
                    black_box(m.find(&probes[i], COL_GENERATION))
                })
            });
            if n <= 1_000 || std::env::var_os("LEEP_BENCH_LARGE").is_some() {
                let mut i = 0;
                g.bench_function(format!("walk_{what}"), |b| {
                    b.iter(|| {
                        i = (i + 1) % probes.len();
                        black_box(walk(&segs, &probes[i], COL_GENERATION))
                    })
                });
            }
        }
        // A stream of 16,384-key publishes: only the publish is timed; the
        // retirement keeping the stream at `STREAM` segments is not.
        let mut cur = m.clone();
        let mut live: Vec<Arc<Live>> = segs.clone();
        let mut next = 0;
        let mut publish = |cur: &mut MergedIndex, live: &mut Vec<Arc<Live>>| {
            if live.len() >= n + STREAM {
                // The oldest stream segment is the last one before the base.
                let at = live.len() - n - 1;
                live.remove(at);
                *cur = cur.update(live);
            }
            live.insert(0, pool[next % pool.len()].clone());
            next += 1;
            let t = Instant::now();
            *cur = cur.update(live);
            t.elapsed()
        };
        let mut worst = Duration::ZERO;
        let mut total = Duration::ZERO;
        let arrivals = 200;
        for _ in 0..arrivals {
            let d = publish(&mut cur, &mut live);
            worst = worst.max(d);
            total += d;
        }
        println!(
            "segments {n}: {arrivals} publishes of {PUBLISH_KEYS} keys: mean {:?}, worst {worst:?}",
            total / arrivals
        );
        g.bench_function("publish_16k", |b| {
            b.iter_custom(|iters| {
                (0..iters)
                    .map(|_| publish(&mut cur, &mut live))
                    .sum::<Duration>()
            })
        });
        // Retire one 16,384-key segment, and mark one broken.
        let with: Vec<Arc<Live>> = std::iter::once(pool[0].clone())
            .chain(segs.iter().cloned())
            .collect();
        let has = MergedIndex::default().update(&segs).update(&with);
        g.bench_function("retire_16k", |b| {
            b.iter_batched(
                || has.clone(),
                |m| black_box(m.update(&segs)),
                BatchSize::LargeInput,
            )
        });
        let gone = pool[0].r.index;
        g.bench_function("broken_16k", |b| {
            b.iter_batched(
                || has.clone(),
                |m| black_box(m.without(&gone)),
                BatchSize::LargeInput,
            )
        });
        if n >= 100 {
            g.sample_size(10);
        }
        g.bench_function("cold_build", |b| {
            b.iter(|| black_box(MergedIndex::default().update(&segs)))
        });
        g.finish();
    }
}

criterion_group!(group, benches);
criterion_main!(group);
