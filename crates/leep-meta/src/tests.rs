use std::collections::{BTreeMap, HashSet};
use std::sync::Arc;

use bytes::Bytes;

use leep_core::memory::{check_lease_contract, check_meta_store_contract};
use leep_core::{Changeset, ChangesetId, Hash, MetaStore, RefUpdateContext};

use super::*;
use crate::drop::{Cursor, KEY_BATCH};
use crate::pg_test::{replace_db, TestDb, TestSchema};

pub(crate) fn cs(n: i64) -> Changeset {
    Changeset {
        parents: vec![],
        author: "t".into(),
        timestamp: n,
        message: format!("m{n}"),
        changes: BTreeMap::new(),
        extra: BTreeMap::new(),
    }
}

/// 32 tasks race a CAS from the same expected value; exactly one wins.
async fn check_cas_race(store: Arc<dyn MetaStore>) {
    let base = store.put_changeset(&cs(0)).await.unwrap();
    assert!(store.cas_ref("main", None, Some(base)).await.unwrap());
    let mut tasks = Vec::new();
    for i in 1..=32 {
        let store = store.clone();
        tasks.push(tokio::spawn(async move {
            let id = store.put_changeset(&cs(i)).await.unwrap();
            store.cas_ref("main", Some(base), Some(id)).await.unwrap()
        }));
    }
    let mut wins = 0;
    for t in tasks {
        wins += t.await.unwrap() as usize;
    }
    assert_eq!(wins, 1);
    // Same race for creation of an absent ref.
    let mut tasks = Vec::new();
    for i in 1..=32 {
        let store = store.clone();
        tasks.push(tokio::spawn(async move {
            let id = store.put_changeset(&cs(i)).await.unwrap();
            store.cas_ref("new", None, Some(id)).await.unwrap()
        }));
    }
    let mut wins = 0;
    for t in tasks {
        wins += t.await.unwrap() as usize;
    }
    assert_eq!(wins, 1);
}

/// 32 tasks race read-then-CAS on one ref until each has won twice: every
/// win has exactly one log entry, losses have none, and the log replays to
/// the final value.
async fn check_ref_log_race(store: Arc<dyn MetaStore>) {
    let ctx = RefUpdateContext::new("race").actor(Some("racer"));
    let base = store.put_changeset(&cs(500)).await.unwrap();
    assert!(store
        .cas_ref_logged("race", None, Some(base), &ctx)
        .await
        .unwrap());
    let mut tasks = Vec::new();
    for i in 0..32i64 {
        let store = store.clone();
        let ctx = ctx.clone();
        tasks.push(tokio::spawn(async move {
            let mut wins = 0;
            let mut losses = 0;
            while wins < 2 {
                let cur = store.get_ref("race").await.unwrap();
                // Ids must not repeat across tasks: a CAS to the value the
                // ref already holds succeeds without a log entry.
                let id = store
                    .put_changeset(&cs(1000 + i * 1_000_000 + wins + losses))
                    .await
                    .unwrap();
                if store
                    .cas_ref_logged("race", cur, Some(id), &ctx)
                    .await
                    .unwrap()
                {
                    wins += 1;
                } else {
                    losses += 1;
                }
            }
            (wins, losses)
        }));
    }
    let mut wins = 1;
    for t in tasks {
        wins += t.await.unwrap().0;
    }
    let entries = store.ref_log(Some("race"), None, 10_000).await.unwrap();
    assert_eq!(entries.len() as i64, wins, "one entry per successful CAS");
    let mut prev = None;
    for e in entries.iter().rev() {
        assert_eq!(e.old, prev, "entry {} continues the previous one", e.seq);
        prev = e.new;
    }
    assert_eq!(
        prev,
        store.get_ref("race").await.unwrap(),
        "replays to head"
    );
    assert!(entries.windows(2).all(|w| w[0].seq > w[1].seq));
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn sqlite_memory() {
    let s = SqliteMetaStore::connect("sqlite::memory:").await.unwrap();
    check_meta_store_contract(&s).await;
    check_cas_race(Arc::new(s)).await;
    let s = SqliteMetaStore::connect("sqlite::memory:").await.unwrap();
    check_ref_log_race(Arc::new(s)).await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn memory_ref_log_race() {
    check_ref_log_race(open_meta_store("mem://").await.unwrap()).await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn sqlite_file_persists_and_races() {
    let dir = std::env::temp_dir().join(format!("leep-meta-{}", std::process::id()));
    std::fs::create_dir_all(&dir).unwrap();
    let url = format!("sqlite://{}?mode=rwc", dir.join("meta.db").display());
    let s = SqliteMetaStore::connect(&url).await.unwrap();
    check_meta_store_contract(&s).await;
    check_cas_race(Arc::new(SqliteMetaStore::connect(&url).await.unwrap())).await;
    let id = s.put_changeset(&cs(99)).await.unwrap();
    drop(s);
    // Reopen: idempotent migration, data survives.
    let s = SqliteMetaStore::connect(&url).await.unwrap();
    assert_eq!(s.get_changeset(&id).await.unwrap(), Some(cs(99)));
    std::fs::remove_dir_all(&dir).ok();
}

#[tokio::test]
async fn sqlite_detects_corruption() {
    let s = SqliteMetaStore::connect("sqlite::memory:").await.unwrap();
    let id = s.put_changeset(&cs(1)).await.unwrap();
    let other = cs(2).encode();
    sqlx::query("UPDATE changesets SET data = ?")
        .bind(other)
        .execute(&s.pool)
        .await
        .unwrap();
    assert!(matches!(
        s.get_changeset(&id).await,
        Err(leep_core::Error::Storage(_))
    ));
}

/// A damaged row fails `get_parents` and `get_changesets_within` with the
/// same kind of error as `get_changesets`. The damage: another changeset's bytes, bytes that do
/// not decode, both again large enough to decode off the worker, and a
/// frame naming a dictionary the store lacks. A good row asked for in the
/// same call does not hide the error, and still reads on its own after.
/// `damage(id, bytes)` overwrites the row of `id`.
async fn check_damaged_rows_fail_parents_reads(
    s: &dyn MetaStore,
    damage: &dyn Fn(ChangesetId, Vec<u8>) -> futures_util::future::BoxFuture<'static, ()>,
) {
    let wide = |n| Changeset {
        message: "w".repeat(2 << 20),
        ..cs(n)
    };
    let mut junk_frame = codec::ZSTD_MAGIC.to_vec();
    junk_frame.resize(3 << 20, 0x5a);
    // A frame of one raw block naming dictionary 127, which is never stored.
    let plain = cs(18).encode();
    let n = u8::try_from(plain.len()).unwrap();
    let mut no_dict = codec::ZSTD_MAGIC.to_vec();
    no_dict.extend([0x21, 127, n]);
    no_dict.extend_from_slice(&(1u32 | u32::from(n) << 3).to_le_bytes()[..3]);
    no_dict.extend_from_slice(&plain);
    assert_eq!(codec::frame_dict_id(&no_dict), Some(127));
    let good = s.put_changeset(&cs(10)).await.unwrap();
    let rows = [
        (cs(11), cs(12).encode()),
        (cs(13), b"not a changeset".to_vec()),
        (wide(14), wide(15).encode()),
        (wide(16), junk_frame),
        (cs(17), no_dict),
    ];
    for (n, (target, bytes)) in rows.into_iter().enumerate() {
        let id = s.put_changeset(&target).await.unwrap();
        damage(id, bytes).await;
        let whole = s.get_changesets(&[good, id]).await;
        let parents = s.get_parents(&[good, id]).await;
        let within = s.get_changesets_within(&[good, id], usize::MAX).await;
        let (Err(whole), Err(parents), Err(within)) = (whole, parents, within) else {
            panic!("row {n} read");
        };
        assert_eq!(
            std::mem::discriminant(&whole),
            std::mem::discriminant(&parents),
            "row {n}: {whole:?} against {parents:?}"
        );
        assert_eq!(
            std::mem::discriminant(&whole),
            std::mem::discriminant(&within),
            "row {n}: {whole:?} against {within:?}"
        );
        assert_eq!(s.get_parents(&[good]).await.unwrap(), vec![Some(vec![])]);
    }
}

/// Reads within a budget answer what `get_changesets` does, whether the
/// store's cut is looser than the budget (the client stops), as close as
/// it gets, or tighter (the server stops first and its answer says where):
/// the contract check at each, then a request of 300 ids, longer than one
/// SQLite query and large enough to decode in parts side by side, asked
/// again from each stop.
async fn check_reads_within_any_cut(s: &dyn MetaStore, ratio: &HeldPerSent) {
    let mut ids = Vec::new();
    for n in 0..40 {
        let c = Changeset {
            message: "r".repeat((n as usize * 40_009) % 120_000),
            ..cs(5000 + n)
        };
        ids.push(s.put_changeset(&c).await.unwrap());
    }
    let ask: Vec<ChangesetId> = (0..300u32)
        .map(|i| match i % 7 {
            3 => ChangesetId(Hash::of_blob(&i.to_le_bytes())),
            5 => ids[(i as usize / 3) % ids.len()],
            _ => ids[i as usize % ids.len()],
        })
        .collect();
    let whole = s.get_changesets(&ask).await.unwrap();
    for r in [RATIO_ONE, RATIO_FIRST, RATIO_MAX] {
        ratio.set(r);
        leep_core::memory::check_reads_within(s).await;
        for budget in [0, 300_000, 3_000_000, usize::MAX] {
            ratio.set(r);
            let (mut at, mut reads) = (0, 0);
            while at < ask.len() {
                let got = s.get_changesets_within(&ask[at..], budget).await.unwrap();
                assert!(!got.is_empty(), "ratio {r} budget {budget} at {at}");
                assert_eq!(
                    got[..],
                    whole[at..at + got.len()],
                    "ratio {r} budget {budget} at {at}"
                );
                at += got.len();
                reads += 1;
            }
            if budget == usize::MAX {
                assert_eq!(reads, 1, "ratio {r}");
            }
        }
    }
}

#[tokio::test]
async fn sqlite_reads_within_hold_with_any_cut() {
    let s = SqliteMetaStore::connect("sqlite::memory:").await.unwrap();
    check_reads_within_any_cut(&s, &s.held_per_sent).await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn postgres_reads_within_hold_with_any_cut() {
    let Some((s, _schema)) = pg_store("withincut").await else {
        return;
    };
    check_reads_within_any_cut(&s, &s.held_per_sent).await;
}

/// Answer `css` as a cut read would: the server sends rows while the stored
/// bytes before each are under the cut, then the store decodes. Gives the
/// answer, the held bytes decoded and the rows sent.
async fn cut_read(
    codec: &Arc<codec::Codec>,
    ratio: &HeldPerSent,
    css: &[Changeset],
    packed: bool,
    budget: usize,
) -> (Vec<Option<Changeset>>, usize, usize) {
    let ids: Vec<ChangesetId> = css.iter().map(Changeset::id).collect();
    let cut = ratio.cut(budget);
    let (mut before, mut rows) = (0i64, Vec::new());
    for (i, c) in css.iter().enumerate() {
        if i > 0 && before >= cut {
            break;
        }
        let plain = c.encode();
        let data = if packed {
            zstd::bulk::compress(&plain, 3).unwrap()
        } else {
            plain
        };
        before += data.len() as i64;
        rows.push((i, Some(data)));
    }
    let sent = rows.len();
    let (got, held) = within_decoding(codec, ratio, &ids, rows, budget)
        .await
        .unwrap();
    (got, held, sent)
}

/// A cut read decodes on the free CPU step permits but one, in parts of no
/// more than about `DECODE_PART`, so a read of the read-ahead's allowance
/// on a server with few permits runs as several parts in turn, not one long
/// step; a small read stays in parts of at least `WITHIN_PART`.
#[test]
fn a_cut_read_decodes_in_bounded_parts_on_all_permits_but_one() {
    let mib = 1usize << 20;
    assert_eq!(within_parts(22 * mib, 8), (7, 7));
    assert_eq!(within_parts(22 * mib, 1), (6, 1));
    assert_eq!(within_parts(22 * mib, 0), (6, 1));
    assert_eq!(within_parts(40 * mib, 4), (10, 3));
    assert_eq!(within_parts(mib, 8), (4, 7));
    assert_eq!(within_parts(mib, 2), (1, 1));
    for total in [mib, 5 * mib, 22 * mib, 90 * mib] {
        for free in 0..=16 {
            let (n, side) = within_parts(total, free);
            assert!(total.div_ceil(n) <= DECODE_PART, "{total} {free}");
            assert!((1..=free.max(1)).contains(&side));
            assert!(n == 1 || total / n >= WITHIN_PART.min(DECODE_PART / 2));
        }
    }
}

/// The bytes sent for a budget are the budget over the ratio, scaled
/// before dividing: at the largest ratio a small budget still sends
/// something, and none is off by a sixteenth's rounding.
#[test]
fn a_cut_is_scaled_before_it_is_divided() {
    let ratio = HeldPerSent::default();
    for r in [RATIO_ONE, RATIO_FIRST, 3 * RATIO_ONE + 5, RATIO_MAX] {
        ratio.set(r);
        for budget in [1usize, 100, 4095, 1 << 20, (1 << 20) + 7] {
            let want = (budget as u128 * RATIO_ONE as u128 / r as u128) as i64;
            assert_eq!(ratio.cut(budget), want, "ratio {r}, budget {budget}");
        }
    }
    ratio.set(RATIO_MAX);
    assert!(ratio.cut(4096) > 0);
}

/// Rows that hold far more per stored byte than the store has seen make
/// the cut send many budgets' worth; decoding stops at the budget, so one
/// read holds what was sent, twice the budget and at most one changeset
/// per part. The reverse sends too little, and the ratio comes back in a few
/// short reads.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_cut_read_decodes_only_up_to_its_budget() {
    let codec = Arc::new(codec::Codec::default());
    let ratio = HeldPerSent::default();
    let budget = 1 << 20;
    let make = |n: i64, len: usize| Changeset {
        message: format!("{n:08}{}", "ab".repeat(len / 2)),
        ..cs(9000 + n)
    };
    let plain: Vec<Changeset> = (0..1000).map(|n| make(n, 2_000)).collect();
    let wide: Vec<Changeset> = (1000..1200).map(|n| make(n, 200_000)).collect();
    let one = leep_core::heap_size::changeset_held(&wide[0]);
    let check = |css: &[Changeset], got: &[Option<Changeset>]| {
        assert!(!got.is_empty());
        for (c, g) in css.iter().zip(got) {
            assert_eq!(g.as_ref(), Some(c));
        }
        let before: usize = css[..got.len() - 1]
            .iter()
            .map(leep_core::heap_size::changeset_held)
            .sum();
        assert!(before < budget);
    };

    let (got, _, _) = cut_read(&codec, &ratio, &plain, false, budget).await;
    check(&plain, &got);
    let ordinary = ratio.cut(budget);

    let (got, held, sent) = cut_read(&codec, &ratio, &wide, true, budget).await;
    check(&wide, &got);
    let stored: usize = wide[..sent]
        .iter()
        .map(|c| zstd::bulk::compress(&c.encode(), 3).unwrap().len())
        .sum();
    let decoded: usize = wide[..sent]
        .iter()
        .map(leep_core::heap_size::changeset_held)
        .sum();
    assert!(
        decoded / stored >= 50,
        "{decoded} held from {stored} stored"
    );
    assert!(decoded > 10 * budget, "sent {sent} rows holding {decoded}");
    let parts = std::thread::available_parallelism().map_or(8, |n| n.get());
    assert!(
        held <= 2 * budget + parts * one,
        "decoded {held} for a budget of {budget}"
    );
    assert!(ratio.cut(budget) < ordinary / 10);

    let mut at = 0;
    for reads in 1.. {
        let (got, _, sent) = cut_read(&codec, &ratio, &plain[at..], false, budget).await;
        assert!(sent >= 1);
        check(&plain[at..], &got);
        at += got.len();
        if ratio.cut(budget) >= ordinary / 2 {
            assert!(reads <= 10, "{reads} reads to come back");
            break;
        }
        assert!(at < plain.len(), "the ratio did not come back");
    }
}

#[tokio::test]
async fn sqlite_damaged_rows_fail_parents_reads() {
    let s = SqliteMetaStore::connect("sqlite::memory:").await.unwrap();
    let pool = s.pool.clone();
    check_damaged_rows_fail_parents_reads(&s, &move |id, bytes| {
        let pool = pool.clone();
        Box::pin(async move {
            sqlx::query("UPDATE changesets SET data = ? WHERE id = ?")
                .bind(bytes)
                .bind(id.0.as_bytes().to_vec())
                .execute(&pool)
                .await
                .unwrap();
        })
    })
    .await;
}

#[tokio::test]
async fn sqlite_damaged_row_frees_its_only_connection() {
    // An in-memory database has one connection.
    let s = SqliteMetaStore::connect("sqlite::memory:").await.unwrap();
    let pool = s.pool.clone();
    check_damaged_row_frees_the_connection(&s, &move |id, bytes| {
        let pool = pool.clone();
        Box::pin(async move {
            sqlx::query("UPDATE changesets SET data = ? WHERE id = ?")
                .bind(bytes)
                .bind(id.0.as_bytes().to_vec())
                .execute(&pool)
                .await
                .unwrap();
        })
    })
    .await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn postgres_damaged_row_frees_its_only_connection() {
    let Some(schema) = TestSchema::create("leep_test_onepool") else {
        return;
    };
    let s = PostgresMetaStore::connect_with_schema_and_floor(&schema.url, &schema.name, 1, 0)
        .await
        .unwrap();
    let pool = s.pool.clone();
    check_damaged_row_frees_the_connection(&s, &move |id, bytes| {
        let pool = pool.clone();
        Box::pin(async move {
            sqlx::query("UPDATE changesets SET data = $1 WHERE id = $2")
                .bind(bytes)
                .bind(id.0.as_bytes().to_vec())
                .execute(&pool)
                .await
                .unwrap();
        })
    })
    .await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn postgres_damaged_rows_fail_parents_reads() {
    let Some((s, _schema)) = pg_store("damagedparents").await else {
        return;
    };
    let pool = s.pool.clone();
    check_damaged_rows_fail_parents_reads(&s, &move |id, bytes| {
        let pool = pool.clone();
        Box::pin(async move {
            sqlx::query("UPDATE changesets SET data = $1 WHERE id = $2")
                .bind(bytes)
                .bind(id.0.as_bytes().to_vec())
                .execute(&pool)
                .await
                .unwrap();
        })
    })
    .await;
}

/// A damaged row early in a call for many ids fails it, and the store's
/// only connection is free again at once for a good read: the dropped
/// stream does not keep it. The first row stored and the lowest id are
/// damaged, so one comes first in a scan and in an index. Each row has
/// parents of its own, so the good read is checked row by row against
/// `get_changesets`.
async fn check_damaged_row_frees_the_connection(
    s: &dyn MetaStore,
    damage: &dyn Fn(ChangesetId, Vec<u8>) -> futures_util::future::BoxFuture<'static, ()>,
) {
    let parent = |n: i64| ChangesetId(leep_core::Hash::of_blob(&n.to_be_bytes()));
    let row = |n: i64| Changeset {
        message: "r".repeat(40 << 10),
        parents: vec![parent(n), parent(-n)],
        ..cs(n)
    };
    let bad = s.put_changeset(&row(100)).await.unwrap();
    let mut ids = vec![bad];
    for n in 101..400 {
        ids.push(s.put_changeset(&row(n)).await.unwrap());
    }
    let lowest = *ids.iter().min().unwrap();
    damage(bad, row(99).encode()).await;
    damage(lowest, row(98).encode()).await;
    let fine: Vec<ChangesetId> = ids
        .iter()
        .copied()
        .filter(|id| *id != bad && *id != lowest)
        .collect();
    let want: Vec<Option<Vec<ChangesetId>>> = s
        .get_changesets(&fine)
        .await
        .unwrap()
        .into_iter()
        .map(|c| c.map(|c| c.parents))
        .collect();
    let distinct: HashSet<&Vec<ChangesetId>> = want.iter().flatten().collect();
    assert_eq!(distinct.len(), fine.len(), "every row's parents its own");
    for _ in 0..3 {
        assert!(s.get_parents(&ids).await.is_err());
        let good = tokio::time::timeout(std::time::Duration::from_secs(20), s.get_parents(&fine))
            .await
            .expect("the connection is free")
            .unwrap();
        assert_eq!(good, want);
    }
}

/// More rows than one delete batch, so dropping a kind takes several statements
/// and still removes exactly that kind's rows.
async fn check_delete_kind_spans_batches(store: &dyn MetaStore) {
    let n = crate::drop::KEY_BATCH as usize * 2 + 37;
    for i in 0..n {
        let key = leep_core::Hash::of_blob(&(i as u64).to_be_bytes());
        store
            .put_derived("batch-a", &key, bytes::Bytes::from_static(b"x"))
            .await
            .unwrap();
        if i < 5 {
            store
                .put_derived("batch-b", &key, bytes::Bytes::from_static(b"y"))
                .await
                .unwrap();
        }
    }
    assert_eq!(
        store.delete_derived_kind("batch-a").await.unwrap(),
        n as u64
    );
    assert!(store
        .list_derived("batch-a", None, 10)
        .await
        .unwrap()
        .is_empty());
    assert_eq!(
        store
            .list_derived("batch-b", None, 100)
            .await
            .unwrap()
            .len(),
        5
    );
    assert_eq!(store.delete_derived_kind("batch-b").await.unwrap(), 5);
}

#[tokio::test]
async fn sqlite_delete_kind_spans_batches() {
    let s = SqliteMetaStore::connect("sqlite::memory:").await.unwrap();
    check_delete_kind_spans_batches(&s).await;
}

#[tokio::test]
async fn postgres_delete_kind_spans_batches() {
    let Some((s, _schema)) = pg_store("batches").await else {
        return;
    };
    check_delete_kind_spans_batches(&s).await;
}

/// A batched write the database refuses part of leaves nothing behind. The
/// caller has installed a trigger that rejects rows of kind `boom`.
/// Run a drop of `kinds` to the end: (rows deleted per kind, steps, how the
/// first step said to go on).
async fn drop_all(store: &dyn MetaStore, kinds: &[&str]) -> (Vec<u64>, usize, Option<Cursor>) {
    let mut deleted = vec![0; kinds.len()];
    let mut cursor: Option<Vec<u8>> = None;
    let mut first = None;
    for steps in 1.. {
        let step = store
            .delete_derived_step(kinds, cursor.as_deref())
            .await
            .unwrap();
        for (n, d) in deleted.iter_mut().zip(&step.deleted) {
            *n += d;
        }
        assert!(step.done <= step.total, "{step:?}");
        if steps == 1 {
            first = step.next.as_deref().map(|c| Cursor::decode(c).unwrap());
        }
        match step.next {
            Some(next) => cursor = Some(next),
            None => return (deleted, steps, first),
        }
    }
    unreachable!()
}

/// A kind that is a small share of a large table is deleted in key-order
/// batches, never walking the table; one that is a large share is deleted
/// by walking the table. Both take several statements here and leave other
/// kinds alone.
async fn check_delete_paths(store: &dyn MetaStore) {
    let key = |kind: &str, n: u32| leep_core::Hash::of_blob(format!("{kind}/{n}").as_bytes());
    let big = bytes::Bytes::from(vec![7u8; 1000]);
    let mut rows = Vec::new();
    for n in 0..10_000 {
        rows.push(leep_core::DerivedRow::new(
            "dp-big",
            key("dp-big", n),
            big.clone(),
        ));
        if n % 40 == 0 {
            rows.push(leep_core::DerivedRow::new(
                "dp-small",
                key("dp-small", n),
                bytes::Bytes::from_static(b"s"),
            ));
        }
        if n % 100 == 0 {
            rows.push(leep_core::DerivedRow::new(
                "dp-keep",
                key("dp-keep", n),
                bytes::Bytes::from_static(b"k"),
            ));
        }
    }
    for chunk in rows.chunks(1000) {
        store.put_derived_many(chunk).await.unwrap();
    }

    let (deleted, steps, first) = drop_all(store, &["dp-small"]).await;
    assert_eq!(deleted, [250]);
    assert!(matches!(first, Some(Cursor::Keys { .. })), "{first:?}");
    assert!(
        steps >= 3,
        "250 rows in batches of {KEY_BATCH}: {steps} steps"
    );
    assert_eq!(store.count_derived("dp-big").await.unwrap(), 10_000);

    let (deleted, steps, first) = drop_all(store, &["dp-big", "dp-none"]).await;
    assert_eq!(deleted, [10_000, 0]);
    assert!(matches!(first, Some(Cursor::Walk { .. })), "{first:?}");
    assert!(steps >= 3, "{steps} steps");
    assert_eq!(store.count_derived("dp-keep").await.unwrap(), 100);
    assert_eq!(drop_all(store, &["dp-big"]).await.0, [0], "idempotent");
    assert_eq!(store.delete_derived_kind("dp-keep").await.unwrap(), 100);
}

#[tokio::test]
async fn sqlite_delete_paths() {
    let s = SqliteMetaStore::connect("sqlite::memory:").await.unwrap();
    check_delete_paths(&s).await;
}

#[tokio::test]
async fn postgres_delete_paths() {
    let Some((s, _schema)) = pg_store("delete_paths").await else {
        return;
    };
    check_delete_paths(&s).await;
}

/// With statistics from before a kind existed, Postgres estimates a row or
/// two for it and would delete a page range through the primary key, which
/// walks the whole kind every step (ADR 0042, ADR 0052). The walk statement
/// must stay a scan of the page range.
#[tokio::test]
async fn postgres_walk_plan_ignores_stale_estimates() {
    let Some((s, _schema)) = pg_store("walk_plan").await else {
        return;
    };
    let key = |kind: &str, n: u32| leep_core::Hash::of_blob(format!("{kind}/{n}").as_bytes());
    let rows: Vec<_> = (0..2000)
        .map(|n| {
            leep_core::DerivedRow::new("wp-old", key("wp-old", n), bytes::Bytes::from(vec![1; 300]))
        })
        .collect();
    s.put_derived_many(&rows).await.unwrap();
    sqlx::query("ANALYZE derived")
        .execute(&s.pool)
        .await
        .unwrap();
    let rows: Vec<_> = (0..5000)
        .map(|n| {
            leep_core::DerivedRow::new("wp-new", key("wp-new", n), bytes::Bytes::from(vec![2; 300]))
        })
        .collect();
    for chunk in rows.chunks(1000) {
        s.put_derived_many(chunk).await.unwrap();
    }
    let explain = |guarded: bool| {
        let pool = s.pool.clone();
        async move {
            let mut tx = pool.begin().await.unwrap();
            if guarded {
                sqlx::query(crate::postgres::NO_INDEX_PATHS)
                    .execute(&mut *tx)
                    .await
                    .unwrap();
            }
            let plan: Vec<String> = sqlx::query_scalar(sqlx::AssertSqlSafe(format!(
                "EXPLAIN {}",
                crate::postgres::WALK_DELETE
            )))
            .bind(vec!["wp-new"])
            .bind("(0,0)")
            .bind("(64,0)")
            .fetch_all(&mut *tx)
            .await
            .unwrap();
            tx.rollback().await.unwrap();
            plan.join("\n")
        }
    };
    let unguarded = explain(false).await;
    assert!(
        unguarded.contains("Index"),
        "the stale estimate is reproduced:\n{unguarded}"
    );
    let guarded = explain(true).await;
    assert!(guarded.contains("Tid Range Scan"), "{guarded}");
    assert!(!guarded.contains("Index"), "{guarded}");
    assert_eq!(s.delete_derived_kind("wp-new").await.unwrap(), 5000);
    assert_eq!(s.count_derived("wp-old").await.unwrap(), 2000);
}

/// Every pool plans each statement for its own parameters: a cached generic
/// plan turns `$1 IS NULL OR` filters into whole-table scans. A URL that sets
/// `plan_cache_mode`, in either spelling, keeps its own value.
#[tokio::test]
async fn postgres_connections_force_custom_plans() {
    let Some((_s, schema)) = pg_store("plan_mode").await else {
        return;
    };
    async fn modes(url: &str, schema: &str) -> Vec<String> {
        let s = PostgresMetaStore::connect_with_schema_and_pools(url, schema, 2, 1, 1)
            .await
            .unwrap();
        let mut modes = Vec::new();
        for pool in [
            Some(&s.pool),
            Some(&s.lease_pool),
            s.land_pool.as_ref(),
            s.index_pool.as_ref(),
        ] {
            modes.push(
                sqlx::query_scalar("SHOW plan_cache_mode")
                    .fetch_one(pool.expect("the store has this pool"))
                    .await
                    .unwrap(),
            );
        }
        modes
    }
    assert_eq!(
        modes(&schema.url, &schema.name).await,
        ["force_custom_plan"; 4]
    );
    let sep = if schema.url.contains('?') { '&' } else { '?' };
    for own in [
        "-c%20plan_cache_mode%3Dauto",
        "-c%20Plan_Cache_Mode%3Dauto",
        "--plan-cache-mode%3Dauto",
    ] {
        let url = format!("{}{sep}options={own}", schema.url);
        assert_eq!(modes(&url, &schema.name).await, ["auto"; 4], "{own}");
    }
}

/// Reading one ref's log uses the index by name even under a generic plan,
/// which an operator's own setting can bring back. The ref is a rare one with
/// old entries, where walking the log by `seq` reads nearly all of it.
#[tokio::test]
async fn postgres_ref_log_by_name_uses_its_index_under_a_generic_plan() {
    let Some((s, _schema)) = pg_store("ref_log_plan").await else {
        return;
    };
    let mut conn = s.pool.acquire().await.unwrap();
    for sql in [
        "INSERT INTO ref_log (name, time, operation) \
         SELECT CASE WHEN n <= 20 THEN 'rare' ELSE 'r' || (n % 50) END, 0, 'test' \
         FROM generate_series(1, 20000) n",
        "ANALYZE ref_log",
        "SET plan_cache_mode = force_generic_plan",
    ] {
        sqlx::query(sql).execute(&mut *conn).await.unwrap();
    }
    for (before, types, args) in [
        (false, "text, int8", "'rare', 5"),
        (true, "text, int8, int8", "'rare', 19000, 5"),
    ] {
        let sql = crate::postgres::ref_log_sql(true, before);
        sqlx::raw_sql(sqlx::AssertSqlSafe(format!(
            "PREPARE log_{before} ({types}) AS {sql}"
        )))
        .execute(&mut *conn)
        .await
        .unwrap();
        let plan: Vec<String> = sqlx::query_scalar(sqlx::AssertSqlSafe(format!(
            "EXPLAIN EXECUTE log_{before} ({args})"
        )))
        .fetch_all(&mut *conn)
        .await
        .unwrap();
        let plan = plan.join("\n");
        assert!(plan.contains("ref_log_name"), "{plan}");
        assert!(plan.contains("$1"), "the plan is generic:\n{plan}");
    }
}

async fn check_batched_writes_are_atomic(store: &dyn MetaStore) {
    use bytes::Bytes;
    use leep_core::{DerivedRow, Hash};

    let ok = |n: u32| {
        DerivedRow::new(
            "atomic",
            Hash::of_blob(&n.to_be_bytes()),
            Bytes::from_static(b"v"),
        )
    };
    let boom = DerivedRow::new("boom", Hash::of_blob(b"boom"), Bytes::from_static(b"x"));
    let c = cs(7_000);
    assert!(store
        .put_changeset_with_derived(&c, &[ok(1), boom.clone(), ok(2)])
        .await
        .is_err());
    assert_eq!(
        store.get_changeset(&c.id()).await.unwrap(),
        None,
        "no changeset"
    );
    assert!(store
        .get_derived("atomic", &ok(1).key)
        .await
        .unwrap()
        .is_none());
    assert!(store.put_derived_many(&[ok(3), boom, ok(4)]).await.is_err());
    assert!(store
        .list_derived("atomic", None, 10)
        .await
        .unwrap()
        .is_empty());
    // The same write without the refused row goes through whole.
    store
        .put_changeset_with_derived(&c, &[ok(1), ok(2)])
        .await
        .unwrap();
    assert_eq!(store.get_changeset(&c.id()).await.unwrap(), Some(c));
    assert_eq!(
        store.list_derived("atomic", None, 10).await.unwrap().len(),
        2
    );
}

/// Batches that share keys, written at once in opposite orders, all
/// succeed: a backend must not deadlock on its own row locks.
async fn check_overlapping_batches_do_not_deadlock(store: Arc<dyn MetaStore>) {
    use bytes::Bytes;
    use leep_core::{DerivedRow, Hash};

    let rows: Vec<DerivedRow> = (0..64u32)
        .map(|n| {
            DerivedRow::new(
                "overlap",
                Hash::of_blob(&n.to_be_bytes()),
                Bytes::from_static(b"v"),
            )
        })
        .collect();
    let mut tasks = Vec::new();
    for t in 0..16usize {
        let (store, mut mine) = (store.clone(), rows.clone());
        if t % 2 == 1 {
            mine.reverse();
        }
        mine.rotate_left(t * 4);
        tasks.push(tokio::spawn(async move {
            for round in 0..20 {
                if round % 2 == 0 {
                    store.put_derived_many(&mine).await.unwrap();
                } else {
                    store
                        .put_changeset_with_derived(&cs(9_000 + round), &mine)
                        .await
                        .unwrap();
                }
            }
        }));
    }
    for t in tasks {
        t.await.unwrap();
    }
    assert_eq!(
        store
            .list_derived("overlap", None, 100)
            .await
            .unwrap()
            .len(),
        64
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn overlapping_batches_do_not_deadlock() {
    check_overlapping_batches_do_not_deadlock(open_meta_store("mem://").await.unwrap()).await;
    let dir = std::env::temp_dir().join(format!("leep-meta-overlap-{}", std::process::id()));
    std::fs::create_dir_all(&dir).unwrap();
    let url = format!("sqlite://{}?mode=rwc", dir.join("meta.db").display());
    check_overlapping_batches_do_not_deadlock(open_meta_store(&url).await.unwrap()).await;
    std::fs::remove_dir_all(&dir).ok();
    if let Some((s, _schema)) = pg_store("overlap").await {
        check_overlapping_batches_do_not_deadlock(Arc::new(s)).await;
    }
}

/// `delete_changesets` deletes rows and changesets in one transaction: a
/// store that refuses the changeset delete (a trigger here) keeps the rows
/// too (ADR 0059).
async fn check_delete_changesets_is_atomic(store: &dyn MetaStore) {
    let cs = leep_core::Changeset {
        parents: vec![],
        author: "t".into(),
        timestamp: 0,
        message: "atomic delete".into(),
        changes: Default::default(),
        extra: Default::default(),
    };
    let id = store
        .put_changeset_with_derived(
            &cs,
            &[leep_core::DerivedRow::new(
                "del-atomic",
                cs.id().0,
                bytes::Bytes::from_static(b"v"),
            )],
        )
        .await
        .unwrap();
    assert!(store
        .delete_changesets(&[id], &["del-atomic"])
        .await
        .is_err());
    assert!(store.get_changeset(&id).await.unwrap().is_some());
    assert!(store
        .get_derived("del-atomic", &id.0)
        .await
        .unwrap()
        .is_some());
}

#[tokio::test]
async fn sqlite_delete_changesets_is_atomic() {
    let s = SqliteMetaStore::connect("sqlite::memory:").await.unwrap();
    sqlx::query(
        "CREATE TRIGGER keep BEFORE DELETE ON changesets \
         BEGIN SELECT RAISE(ABORT, 'keep'); END",
    )
    .execute(&s.pool)
    .await
    .unwrap();
    check_delete_changesets_is_atomic(&s).await;
}

#[tokio::test]
async fn postgres_delete_changesets_is_atomic() {
    let Some((s, _schema)) = pg_store("delatomic").await else {
        return;
    };
    sqlx::query(
        "CREATE FUNCTION keep() RETURNS trigger LANGUAGE plpgsql AS \
         $$ BEGIN RAISE EXCEPTION 'keep'; END $$",
    )
    .execute(&s.pool)
    .await
    .unwrap();
    sqlx::query(
        "CREATE TRIGGER keep BEFORE DELETE ON changesets FOR EACH ROW EXECUTE FUNCTION keep()",
    )
    .execute(&s.pool)
    .await
    .unwrap();
    check_delete_changesets_is_atomic(&s).await;
}

#[tokio::test]
async fn sqlite_batched_writes_are_atomic() {
    let s = SqliteMetaStore::connect("sqlite::memory:").await.unwrap();
    sqlx::query(
        "CREATE TRIGGER boom BEFORE INSERT ON derived WHEN NEW.kind = 'boom' \
         BEGIN SELECT RAISE(ABORT, 'boom'); END",
    )
    .execute(&s.pool)
    .await
    .unwrap();
    check_batched_writes_are_atomic(&s).await;
}

#[tokio::test]
async fn postgres_batched_writes_are_atomic() {
    let Some((s, _schema)) = pg_store("atomic").await else {
        return;
    };
    sqlx::query(
        "CREATE FUNCTION boom() RETURNS trigger LANGUAGE plpgsql AS \
         $$ BEGIN IF NEW.kind = 'boom' THEN RAISE EXCEPTION 'boom'; END IF; RETURN NEW; END $$",
    )
    .execute(&s.pool)
    .await
    .unwrap();
    sqlx::query(
        "CREATE TRIGGER boom BEFORE INSERT ON derived FOR EACH ROW EXECUTE FUNCTION boom()",
    )
    .execute(&s.pool)
    .await
    .unwrap();
    check_batched_writes_are_atomic(&s).await;
}

#[tokio::test]
async fn open_dispatch() {
    let m = open_meta_store("mem://").await.unwrap();
    check_meta_store_contract(&*m).await;
    let m = open_meta_store("sqlite::memory:").await.unwrap();
    check_meta_store_contract(&*m).await;
    assert!(open_meta_store("bogus://x").await.is_err());
}

/// A store in a schema of its own, dropped with the guard: bind the guard
/// to a name (`_schema`, not `_`) so it lives to the end of the test.
pub(crate) async fn pg_store(name: &str) -> Option<(PostgresMetaStore, TestSchema)> {
    let schema = TestSchema::create(&format!("leep_test_{name}"))?;
    let s = PostgresMetaStore::connect_with_schema(&schema.url, &schema.name)
        .await
        .unwrap();
    Some((s, schema))
}

/// The messages of a test failing on a lock wait, as they read: a store's
/// storage error from Postgres, and Leep's refusals after one.
#[test]
fn lock_waits_are_told_apart() {
    use crate::pg_test::is_lock_wait;
    assert!(is_lock_wait(
        "called `Result::unwrap()` on an `Err` value: Storage(\"error returned from \
         database: canceling statement due to lock timeout at line 3387\")"
    ));
    assert!(is_lock_wait(
        "Refused { refused: \"note-lock\", retry_after_ms: 1000, message: \"..\" }"
    ));
    assert!(is_lock_wait("Refused { refused: \"events-lock\" }"));
    assert!(!is_lock_wait("assertion `left == right` failed"));
}

/// A held advisory lock is listed with its key and the holder's
/// `application_name`, which for a test schema is the schema's name.
#[tokio::test]
async fn postgres_a_lock_holder_is_named_with_its_schema() {
    use sqlx::Connection;
    let Some(admin) = crate::pg_test::admin_url() else {
        return;
    };
    let sc = TestSchema::create("leep_test_holder").unwrap();
    let mut held = sqlx::PgConnection::connect(&sc.url).await.unwrap();
    sqlx::query("SELECT pg_advisory_lock($1, 7)")
        .bind(crate::coord::EVENTS_LOCK)
        .execute(&mut held)
        .await
        .unwrap();
    let out = crate::pg_test::lock_holders(&admin);
    let key = format!("advisory {}/7", crate::coord::EVENTS_LOCK);
    assert!(
        out.lines()
            .any(|l| l.contains(&sc.name) && l.contains(&key)),
        "{out}"
    );
    held.close().await.unwrap();
}

/// A test that fails on a lock timeout goes through the panic hook, which
/// reads the holders without panicking itself (that would abort the test
/// binary). Its output shows only when such a test fails.
#[tokio::test]
#[should_panic(expected = "lock timeout")]
async fn postgres_a_lock_timeout_panic_goes_through_the_hook() {
    use sqlx::Connection;
    let Some(_) = crate::pg_test::admin_url() else {
        panic!("lock timeout (skipped: no Postgres)");
    };
    let sc = TestSchema::create("leep_test_hook").unwrap();
    let mut held = sqlx::PgConnection::connect(&sc.url).await.unwrap();
    let mut waits = sqlx::PgConnection::connect(&sc.url).await.unwrap();
    sqlx::query("SELECT pg_advisory_lock(1, 1)")
        .execute(&mut held)
        .await
        .unwrap();
    sqlx::query("SET lock_timeout = '100ms'")
        .execute(&mut waits)
        .await
        .unwrap();
    sqlx::query("SELECT pg_advisory_lock(1, 1)")
        .execute(&mut waits)
        .await
        .unwrap();
}

/// Only names as the guards make them carry a minute: a database of the
/// operator's own, or one without the tag, is never taken for a leftover.
#[test]
fn test_database_names_carry_their_minute() {
    use crate::pg_test::made_minute;
    assert_eq!(
        made_minute("leep_test_x_4242_7_29511234_0a9f"),
        Some(29_511_234)
    );
    assert_eq!(
        made_minute("leep_test_mig_v7_1_0_29511234_beef"),
        Some(29_511_234)
    );
    for not in [
        "postgres",
        "leep",
        "leep_prod",
        "leep_test_x_4242_7",
        "leep_test_x_4242_7_29511234_xyz1",
        "leep_test_x_4242_7_123_0a9f",
        "other_test_x_4242_7_29511234_0a9f",
        // Not one of the test prefixes.
        "leep_x_1_2_29511234_abcd",
        "leep_prod_1_2_29511234_abcd",
        // Not a plain identifier, though it ends like one of ours.
        "leep_test_a\"; DROP TABLE x; --_1_2_29511234_abcd",
        "leep_test_A_1_2_29511234_abcd",
        // A date, not a minute: before the first minute.
        "leep_test_x_1_2_20261218_abcd",
        "leep_x_1_2_20261218_abcd",
        // After now.
        "leep_test_x_1_2_999999999_abcd",
    ] {
        assert_eq!(made_minute(not), None, "{not}");
    }
    assert_eq!(made_minute("leep_e2e_1_2_29511234_abcd"), Some(29_511_234));
    assert_eq!(
        made_minute("leep_measure_ds_backfill_1_2_29511234_abcd"),
        Some(29_511_234)
    );
}

/// A leftover older than the bound with nobody connected is dropped; a
/// recent one, and an old one in use, stay.
#[test]
fn postgres_old_leftover_test_databases_are_dropped() {
    use sqlx::Connection;
    let Some(admin) = crate::pg_test::admin_url() else {
        return;
    };
    let tag = std::process::id();
    let old = format!("leep_test_left_{tag}_0_29500000_0abc");
    let used = format!("leep_test_left_{tag}_1_29500000_0abc");
    let fresh = TestDb::create("leep_test_left").unwrap();
    let rt = tokio::runtime::Runtime::new().unwrap();
    let held = rt.block_on(async {
        let mut c = sqlx::PgConnection::connect(&admin).await.unwrap();
        for n in [&old, &used] {
            sqlx::query(sqlx::AssertSqlSafe(format!("CREATE DATABASE {n}")))
                .execute(&mut c)
                .await
                .unwrap();
        }
        c.close().await.unwrap();
        sqlx::PgConnection::connect(&replace_db(&admin, &used))
            .await
            .unwrap()
    });
    crate::pg_test::drop_leftovers(&admin).unwrap();
    assert!(!crate::pg_test::database_exists(&admin, &old));
    assert!(crate::pg_test::database_exists(&admin, &used));
    assert!(crate::pg_test::database_exists(&admin, &fresh.name));
    rt.block_on(async {
        held.close().await.unwrap();
        // Once let go it is an old leftover like any other, which another
        // test process's sweep may drop first.
        let mut c = sqlx::PgConnection::connect(&admin).await.unwrap();
        sqlx::query(sqlx::AssertSqlSafe(format!(
            "DROP DATABASE IF EXISTS {used}"
        )))
        .execute(&mut c)
        .await
        .unwrap();
    });
}

#[test]
fn replace_db_tcp() {
    assert_eq!(
        replace_db("postgres://leep@localhost:55432/postgres", "x"),
        "postgres://leep@localhost:55432/x"
    );
}

#[test]
fn replace_db_unix_socket_keeps_query() {
    assert_eq!(
        replace_db(
            "postgres://leep@localhost/postgres?host=/home/user/pgsock&port=55432",
            "x"
        ),
        "postgres://leep@localhost/x?host=/home/user/pgsock&port=55432"
    );
}

#[test]
fn replace_db_credentials() {
    assert_eq!(
        replace_db("postgresql://me:p%2Fw%40rd@db.example:5432/postgres", "x"),
        "postgresql://me:p%2Fw%40rd@db.example:5432/x"
    );
}

#[test]
fn replace_db_no_path() {
    assert_eq!(
        replace_db("postgres://leep@localhost:55432", "x"),
        "postgres://leep@localhost:55432/x"
    );
    assert_eq!(
        replace_db("postgres://leep@localhost/", "x"),
        "postgres://leep@localhost/x"
    );
    assert_eq!(
        replace_db("postgres://leep@localhost?host=/s&port=1", "x"),
        "postgres://leep@localhost/x?host=/s&port=1"
    );
}

#[test]
fn replace_db_percent_encoded_old_name() {
    assert_eq!(
        replace_db("postgres://leep@localhost/my%20db%2Fx", "x"),
        "postgres://leep@localhost/x"
    );
}

#[test]
fn replace_db_dbname_query() {
    assert_eq!(
        replace_db(
            "postgres://leep@localhost/postgres?dbname=other&port=1",
            "x"
        ),
        "postgres://leep@localhost/x?dbname=x&port=1"
    );
}

/// Runs `body` as a `#[tokio::test]` would, on a thread of its own, and
/// returns whether it panicked.
fn panics_like_a_test<F>(body: F) -> bool
where
    F: std::future::Future<Output = ()> + Send + 'static,
{
    std::thread::spawn(move || {
        tokio::runtime::Builder::new_multi_thread()
            .worker_threads(2)
            .enable_all()
            .build()
            .unwrap()
            .block_on(body)
    })
    .join()
    .is_err()
}

/// A failing test leaves no schema (nor its database) behind, though its
/// store is still open and one of its connections idles in a transaction
/// holding a lock on a table of the schema.
#[test]
fn postgres_test_schema_is_dropped_when_the_test_panics() {
    use crate::pg_test::database_exists;
    let Some(admin) = crate::pg_test::admin_url() else {
        return;
    };
    let (tx, rx) = std::sync::mpsc::channel();
    let panicked = panics_like_a_test(async move {
        let (s, schema) = pg_store("guard_panic").await.unwrap();
        tx.send(schema.name.clone()).unwrap();
        s.put_changeset(&cs(1)).await.unwrap();
        let mut held = s.pool.begin().await.unwrap();
        sqlx::query("LOCK TABLE changesets IN ACCESS SHARE MODE")
            .execute(&mut *held)
            .await
            .unwrap();
        panic!("a failing test");
    });
    assert!(panicked);
    let name = rx.recv().unwrap();
    assert!(!database_exists(&admin, &name), "{name} was left behind");

    // And a passing one, whose store outlives the guard.
    let rt = tokio::runtime::Runtime::new().unwrap();
    let (s, schema) = rt.block_on(pg_store("guard_pass")).unwrap();
    let name = schema.name.clone();
    assert!(database_exists(&admin, &name));
    drop(schema);
    assert!(!database_exists(&admin, &name), "{name} was left behind");
    drop(s);
}

/// Two test schemas share no advisory lock: each lives in a database of
/// its own, so tests that take the events or note locks never wait on one
/// another's keys in a full parallel run.
#[tokio::test]
async fn postgres_test_schemas_do_not_share_advisory_locks() {
    use sqlx::Connection;
    let Some(a) = TestSchema::create("leep_test_adv_a") else {
        return;
    };
    let b = TestSchema::create("leep_test_adv_b").unwrap();
    let mut ca = sqlx::PgConnection::connect(&a.url).await.unwrap();
    let mut cb = sqlx::PgConnection::connect(&b.url).await.unwrap();
    let take = "SELECT pg_try_advisory_lock($1, 1)";
    let key = crate::coord::EVENTS_LOCK;
    let got_a: bool = sqlx::query_scalar(take)
        .bind(key)
        .fetch_one(&mut ca)
        .await
        .unwrap();
    let got_b: bool = sqlx::query_scalar(take)
        .bind(key)
        .fetch_one(&mut cb)
        .await
        .unwrap();
    assert!(got_a && got_b, "both schemas take the same key at once");
    ca.close().await.unwrap();
    cb.close().await.unwrap();
}

/// The same for a database: a failing test's is dropped with its store
/// open, and one kept on purpose stays until it is dropped by hand.
#[test]
fn postgres_test_db_is_dropped_when_the_test_panics() {
    use crate::pg_test::database_exists;
    let Some(admin) = crate::pg_test::admin_url() else {
        return;
    };
    let (tx, rx) = std::sync::mpsc::channel();
    let panicked = panics_like_a_test(async move {
        let db = TestDb::create("leep_test_guard_panic").unwrap();
        tx.send(db.name.clone()).unwrap();
        let m = open_meta_store(&db.url).await.unwrap();
        m.list_refs().await.unwrap();
        panic!("a failing test");
    });
    assert!(panicked);
    let name = rx.recv().unwrap();
    assert!(!database_exists(&admin, &name), "{name} was left behind");

    let mut kept = TestDb::create("leep_test_guard_keep").unwrap();
    kept.keep();
    let name = kept.name.clone();
    drop(kept);
    assert!(database_exists(&admin, &name));
    tokio::runtime::Runtime::new().unwrap().block_on(async {
        use sqlx::Connection;
        let mut c = sqlx::PgConnection::connect(&admin).await.unwrap();
        sqlx::query(sqlx::AssertSqlSafe(format!("DROP DATABASE {name}")))
            .execute(&mut c)
            .await
            .unwrap();
    });
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn postgres_leases() {
    let Some((s, _schema)) = pg_store("leases").await else {
        return;
    };
    check_lease_contract(&s).await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn sqlite_leases() {
    let dir = std::env::temp_dir().join(format!("leep-meta-leases-{}", std::process::id()));
    std::fs::create_dir_all(&dir).unwrap();
    let url = format!("sqlite://{}?mode=rwc", dir.join("meta.db").display());
    let s = SqliteMetaStore::connect(&url).await.unwrap();
    check_lease_contract(&s).await;
    drop(s);
    let _ = std::fs::remove_dir_all(&dir);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn postgres_write_guard() {
    let Some((s, _schema)) = pg_store("write_guard").await else {
        return;
    };
    leep_core::memory::check_write_guard_contract(&s, true).await;
    // Kept in the database: a new connection finds it, and is refused.
    let kind = leep_core::review::REVIEW_KIND;
    s.set_write_guard(kind, true).await.unwrap();
    let again = PostgresMetaStore::connect_with_schema(&_schema.url, &_schema.name)
        .await
        .unwrap();
    assert_eq!(
        again.write_guard(kind).await.unwrap(),
        leep_core::WriteGuard::Set
    );
    let key = Hash::of_blob(b"guard-reopen");
    let value = Bytes::from_static(b"1");
    assert!(again.put_derived(kind, &key, value.clone()).await.is_err());
    let row = leep_core::DerivedRow::new(kind, key, value);
    again.put_derived_declared(kind, &[row]).await.unwrap();

    // Behind a write that does not end, removing the guard gives up and
    // changes nothing.
    let mut writer = again.pool.begin().await.unwrap();
    sqlx::query("INSERT INTO derived (kind, key, value) VALUES ('guard-free', $1, '\\x00')")
        .bind(vec![7u8; 32])
        .execute(&mut *writer)
        .await
        .unwrap();
    let e = s.set_write_guard(kind, false).await.unwrap_err();
    assert!(matches!(e, leep_core::Error::Conflict(_)), "{e}");
    writer.rollback().await.unwrap();
    assert_eq!(
        s.write_guard(kind).await.unwrap(),
        leep_core::WriteGuard::Set
    );
    s.set_write_guard(kind, false).await.unwrap();

    // A disabled trigger is removed too, so an ENABLE cannot arm it again,
    // and so is a function whose trigger is gone.
    s.set_write_guard(kind, true).await.unwrap();
    sqlx::query("ALTER TABLE derived DISABLE TRIGGER leep_guard_review_index")
        .execute(&s.pool)
        .await
        .unwrap();
    assert_eq!(
        s.write_guard(kind).await.unwrap(),
        leep_core::WriteGuard::Unset
    );
    s.set_write_guard(kind, false).await.unwrap();
    let left: i64 = sqlx::query_scalar(
        "SELECT (SELECT COUNT(*) FROM pg_trigger WHERE tgrelid = 'derived'::regclass \
           AND tgname = 'leep_guard_review_index') \
         + (SELECT COUNT(*) FROM pg_proc WHERE proname = 'leep_guard_review_index' \
           AND pronamespace = current_schema()::regnamespace)",
    )
    .fetch_one(&s.pool)
    .await
    .unwrap();
    assert_eq!(left, 0);
    s.set_write_guard(kind, true).await.unwrap();
    sqlx::query("DROP TRIGGER leep_guard_review_index ON derived")
        .execute(&s.pool)
        .await
        .unwrap();
    s.set_write_guard(kind, false).await.unwrap();
    let left: i64 = sqlx::query_scalar(
        "SELECT COUNT(*) FROM pg_proc WHERE proname = 'leep_guard_review_index' \
         AND pronamespace = current_schema()::regnamespace",
    )
    .fetch_one(&s.pool)
    .await
    .unwrap();
    assert_eq!(left, 0);
}

/// Two servers setting or removing the guard at once both succeed.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn postgres_write_guard_set_twice_at_once() {
    let Some((s, schema)) = pg_store("write_guard_twice").await else {
        return;
    };
    let t = PostgresMetaStore::connect_with_schema(&schema.url, &schema.name)
        .await
        .unwrap();
    let kind = leep_core::review::REVIEW_KIND;
    for on in [true, true, false, true, false] {
        let (a, b) = tokio::join!(s.set_write_guard(kind, on), t.set_write_guard(kind, on));
        let want = if on {
            leep_core::WriteGuard::Set
        } else {
            leep_core::WriteGuard::Unset
        };
        assert_eq!((a.unwrap(), b.unwrap()), (want, want), "{on}");
    }
}

/// Stores in different schemas of one database set their guards apart: one
/// waiting behind a long write of its own holds back no other.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn postgres_write_guard_waits_only_for_its_own_store() {
    let Some((a, a_schema)) = pg_store("guard_own_a").await else {
        return;
    };
    // In the same database: what the guard must not wait for is another
    // store beside it.
    let b_name = a_schema.sibling("b");
    let b = PostgresMetaStore::connect_with_schema(&a_schema.url, &b_name)
        .await
        .unwrap();
    let kind = leep_core::review::REVIEW_KIND;
    let mut writer = a.pool.begin().await.unwrap();
    sqlx::query("INSERT INTO derived (kind, key, value) VALUES ('guard-free', $1, '\\x00')")
        .bind(vec![7u8; 32])
        .execute(&mut *writer)
        .await
        .unwrap();
    let derived = format!("{}.derived", a_schema.name);
    let a = std::sync::Arc::new(a);
    let waiting = tokio::spawn({
        let a = a.clone();
        async move { a.set_write_guard(kind, true).await }
    });
    // Until `a` holds the guard lock and waits for `derived`.
    loop {
        let blocked: bool = sqlx::query_scalar(
            "SELECT EXISTS (SELECT 1 FROM pg_locks \
             WHERE NOT granted AND relation = $1::regclass)",
        )
        .bind(&derived)
        .fetch_one(&b.pool)
        .await
        .unwrap();
        if blocked {
            break;
        }
        assert!(!waiting.is_finished(), "{:?}", waiting.await);
        tokio::time::sleep(std::time::Duration::from_millis(20)).await;
    }
    // `a` is let go and joined before anything is asserted.
    let b_guard = b.set_write_guard(kind, true).await;
    writer.rollback().await.unwrap();
    let a_guard = waiting.await.unwrap();
    assert_eq!(b_guard.unwrap(), leep_core::WriteGuard::Set);
    assert_eq!(a_guard.unwrap(), leep_core::WriteGuard::Set);
}

/// A process that knows the guards passes them on every way into a store; one
/// from before them, which is a connection without the collation, cannot
/// insert at all, and still reads and deletes.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn sqlite_write_guard_stops_older_processes() {
    use sqlx::Connection;
    let dir = tempfile::tempdir().unwrap();
    let file = dir.path().join("meta.db");
    let url = format!("sqlite://{}?mode=rwc", file.display());
    let s = SqliteMetaStore::connect(&url).await.unwrap();
    leep_core::memory::check_write_guard_contract(&s, false).await;
    let m = SqliteMetaStore::connect("sqlite::memory:").await.unwrap();
    leep_core::memory::check_write_guard_contract(&m, false).await;

    let kind = leep_core::review::REVIEW_KIND;
    let mut old = sqlx::SqliteConnection::connect(&url).await.unwrap();
    let insert = |kind: &'static str, key: u8| {
        sqlx::query("INSERT INTO derived (kind, key, value) VALUES (?, ?, x'00')")
            .bind(kind)
            .bind(vec![key; 32])
    };
    insert(kind, 1).execute(&mut old).await.unwrap();
    s.set_write_guard(kind, true).await.unwrap();
    // The connection open before the guard and one opened after it.
    for mut c in [old, sqlx::SqliteConnection::connect(&url).await.unwrap()] {
        for k in [kind, "root_tree"] {
            let e = insert(k, 2).execute(&mut c).await.unwrap_err();
            assert!(e.to_string().contains("leep_review_index"), "{e}");
            // An older binary's swap is a plain update.
            let e = sqlx::query("UPDATE derived SET value = x'01' WHERE kind = ?")
                .bind(k)
                .execute(&mut c)
                .await
                .unwrap_err();
            assert!(e.to_string().contains("leep_review_index"), "{e}");
        }
        let n: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM derived")
            .fetch_one(&mut c)
            .await
            .unwrap();
        assert!(n > 0);
        sqlx::query("DELETE FROM derived WHERE kind = 'guard-free'")
            .execute(&mut c)
            .await
            .unwrap();
        c.close().await.unwrap();
    }
    // This version, opening the guarded store anew, still writes.
    let again = SqliteMetaStore::connect(&url).await.unwrap();
    assert_eq!(
        again.write_guard(kind).await.unwrap(),
        leep_core::WriteGuard::Set
    );
    again
        .put_derived("root_tree", &Hash::of_blob(b"k"), Bytes::from_static(b"v"))
        .await
        .unwrap();
    s.set_write_guard(kind, false).await.unwrap();
    let mut old = sqlx::SqliteConnection::connect(&url).await.unwrap();
    insert(kind, 3).execute(&mut old).await.unwrap();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn postgres_review_requests() {
    let Some((s, _schema)) = pg_store("review_requests").await else {
        return;
    };
    assert!(s.supports_review_requests());
    leep_core::memory::check_review_request_contract(&s).await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn sqlite_review_requests() {
    let dir = std::env::temp_dir().join(format!("leep-meta-rr-{}", std::process::id()));
    std::fs::create_dir_all(&dir).unwrap();
    let url = format!("sqlite://{}?mode=rwc", dir.join("meta.db").display());
    let s = SqliteMetaStore::connect(&url).await.unwrap();
    assert!(s.supports_review_requests());
    leep_core::memory::check_review_request_contract(&s).await;
    // A memory database too: one connection, so a transaction must not
    // wait for a second.
    let m = SqliteMetaStore::connect("sqlite::memory:").await.unwrap();
    leep_core::memory::check_review_request_contract(&m).await;
    drop(s);
    let _ = std::fs::remove_dir_all(&dir);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn postgres_contract() {
    let Some((s, schema)) = pg_store("contract").await else {
        return;
    };
    check_meta_store_contract(&s).await;
    // Re-running migrations is a no-op.
    PostgresMetaStore::connect_with_schema(&schema.url, &schema.name)
        .await
        .unwrap();
    let db = TestDb::create("leep_test_contract").unwrap();
    let m = open_meta_store(&db.url).await.unwrap();
    m.list_refs().await.unwrap();
    drop(m);
    drop(db);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn postgres_cas_race() {
    let Some((s, _schema)) = pg_store("race").await else {
        return;
    };
    check_cas_race(Arc::new(s)).await;
    let Some((s, _schema)) = pg_store("lograce").await else {
        return;
    };
    check_ref_log_race(Arc::new(s)).await;
}

/// Tasks start ref moves and abandon them after a seeded number of
/// suspensions (a request timeout, a dropped connection), over a few refs
/// including deletes. However far each got, a ref and its log agree: every
/// move has exactly one entry, no entry lacks its move, and the log replays
/// to the refs.
async fn check_cancelled_cas_keeps_ref_and_log_together(store: Arc<dyn MetaStore>) {
    use leep_testkit::{cancel_after_polls, Rng};

    let mut ids = Vec::new();
    for n in 0..40 {
        ids.push(store.put_changeset(&cs(7000 + n)).await.unwrap());
    }
    let refs = ["cx/a", "cx/b", "cx/c"];
    let mut tasks = Vec::new();
    for t in 0..12u64 {
        let (store, ids) = (store.clone(), ids.clone());
        tasks.push(tokio::spawn(async move {
            let mut rng = Rng::new(t + 1);
            let ctx = RefUpdateContext::new("cancel");
            for _ in 0..30 {
                let name = refs[rng.below(refs.len())];
                let cur = store.get_ref(name).await.unwrap();
                let new = (rng.below(8) != 0).then(|| ids[rng.below(ids.len())]);
                let call = store.cas_ref_logged(name, cur, new, &ctx);
                // 0 cancels before the first await; large lets it finish.
                let _ = cancel_after_polls(call, rng.below(14)).await;
            }
        }));
    }
    for t in tasks {
        t.await.unwrap();
    }
    let mut log = store.ref_log(None, None, usize::MAX >> 1).await.unwrap();
    assert!(!log.is_empty(), "some moves completed");
    log.reverse();
    let mut replay: BTreeMap<String, leep_core::ChangesetId> = BTreeMap::new();
    for e in &log {
        assert_eq!(
            replay.get(&e.name).copied(),
            e.old,
            "entry {} of {}",
            e.seq,
            e.name
        );
        match e.new {
            Some(n) => replay.insert(e.name.clone(), n),
            None => replay.remove(&e.name),
        };
    }
    let heads = store.list_refs().await.unwrap();
    let ours = |m: &BTreeMap<String, leep_core::ChangesetId>| {
        m.iter()
            .filter(|(k, _)| k.starts_with("cx/"))
            .map(|(k, v)| (k.clone(), *v))
            .collect::<BTreeMap<_, _>>()
    };
    assert_eq!(ours(&replay), ours(&heads), "log replays to the refs");
    assert!(
        log.windows(2).all(|w| w[0].seq < w[1].seq),
        "seq increases with every entry"
    );
    // The store still works after all the abandoned requests.
    let cur = store.get_ref("cx/a").await.unwrap();
    assert!(
        store
            .cas_ref("cx/a", cur, Some(ids[0]))
            .await
            .unwrap_or(false)
            || cur == Some(ids[0])
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn cancelled_ref_moves_never_split_ref_and_log() {
    check_cancelled_cas_keeps_ref_and_log_together(open_meta_store("mem://").await.unwrap()).await;
    // Not `sqlite::memory:`: sqlx discards a connection cancelled mid-query,
    // and a database that lives in that one connection goes with it.
    let dir = std::env::temp_dir().join(format!("leep-meta-cancel-{}", std::process::id()));
    std::fs::create_dir_all(&dir).unwrap();
    let url = format!("sqlite://{}?mode=rwc", dir.join("meta.db").display());
    let s = SqliteMetaStore::connect(&url).await.unwrap();
    check_cancelled_cas_keeps_ref_and_log_together(Arc::new(s)).await;
    std::fs::remove_dir_all(&dir).ok();
    if let Some((s, _schema)) = pg_store("cancel").await {
        check_cancelled_cas_keeps_ref_and_log_together(Arc::new(s)).await;
    }
}

#[tokio::test]
async fn quiet_fault_wrapper_passes_contract() {
    use leep_testkit::{FaultPlan, FaultyMetaStore};
    for url in ["mem://", "sqlite::memory:"] {
        let store = FaultyMetaStore::new(open_meta_store(url).await.unwrap(), FaultPlan::new(1));
        check_meta_store_contract(&store).await;
    }
}

/// Postgres counts small kinds and estimates large ones from the planner's
/// statistics, and counts a large kind the statistics do not know yet.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn postgres_estimates_large_kinds() {
    let Some((s, _schema)) = pg_store("estimate").await else {
        return;
    };
    let fill = |kind: &'static str, n: i64| {
        sqlx::query(
            "INSERT INTO derived (kind, key, value) \
             SELECT $1, decode(lpad(to_hex(i), 64, '0'), 'hex'), '\\x00'::bytea \
             FROM generate_series(1, $2) AS i",
        )
        .bind(kind)
        .bind(n)
        .execute(&s.pool)
    };
    fill("big", 150_000).await.unwrap();
    fill("small", 10).await.unwrap();
    sqlx::query("ANALYZE derived")
        .execute(&s.pool)
        .await
        .unwrap();
    let big = s.estimate_derived("big").await.unwrap();
    assert!(!big.exact);
    assert!(
        (120_000..=180_000).contains(&big.rows),
        "{big:?} for 150000"
    );
    let exact = |rows| leep_core::RowCount { rows, exact: true };
    assert_eq!(s.estimate_derived("small").await.unwrap(), exact(10));
    assert_eq!(s.estimate_derived("none").await.unwrap(), exact(0));
    // Added since the last ANALYZE: not in the statistics, so counted.
    fill("late", 120_000).await.unwrap();
    assert_eq!(s.estimate_derived("late").await.unwrap(), exact(120_000));
    assert_eq!(s.count_derived("big").await.unwrap(), 150_000);
}

/// Writes every derived row through each write path: once with `tag` in the
/// values, so a second call with the same `tag` repeats identical rows.
async fn write_rows_every_way(store: &dyn MetaStore, tag: &str) -> Vec<leep_core::Hash> {
    use leep_core::{DerivedRow, Hash};
    let keys: Vec<Hash> = (0..4u8).map(|i| Hash::of_blob(&[i])).collect();
    let row = |i: usize| {
        DerivedRow::new(
            "upsert",
            keys[i],
            bytes::Bytes::from(format!("{tag} {i}").into_bytes()),
        )
    };
    store
        .put_derived("upsert", &keys[0], row(0).value)
        .await
        .unwrap();
    store.put_derived_many(&[row(1)]).await.unwrap();
    store
        .put_changeset_with_derived(&cs(9001), &[row(2)])
        .await
        .unwrap();
    store
        .put_changesets_with_derived(&[cs(9002)], &[row(3)])
        .await
        .unwrap();
    keys
}

/// A row written again with the same bytes is left alone, so racing or
/// repeated derivations cost no row versions (ADR 0058); a different value
/// still replaces it (last write wins, as `review-v1` relies on).
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn postgres_identical_upserts_keep_row_versions() {
    let Some((s, _schema)) = pg_store("upsert").await else {
        return;
    };
    let versions = |keys: Vec<leep_core::Hash>| {
        let pool = s.pool.clone();
        async move {
            let mut out = Vec::new();
            for k in keys {
                let v: String = sqlx::query_scalar(
                    "SELECT xmin::text FROM derived WHERE kind = $1 AND key = $2",
                )
                .bind("upsert")
                .bind(k.as_bytes().as_slice())
                .fetch_one(&pool)
                .await
                .unwrap();
                out.push(v);
            }
            out
        }
    };
    let keys = write_rows_every_way(&s, "a").await;
    let before = versions(keys.clone()).await;
    write_rows_every_way(&s, "a").await;
    assert_eq!(versions(keys.clone()).await, before);
    write_rows_every_way(&s, "b").await;
    let after = versions(keys.clone()).await;
    for (b, a) in before.iter().zip(&after) {
        assert_ne!(b, a);
    }
    assert_eq!(
        s.get_derived("upsert", &keys[0]).await.unwrap().unwrap(),
        bytes::Bytes::from_static(b"b 0")
    );
}

#[tokio::test]
async fn sqlite_identical_upserts_do_not_update_rows() {
    let s = SqliteMetaStore::connect("sqlite::memory:").await.unwrap();
    for sql in [
        "CREATE TABLE upsert_updates (n INTEGER NOT NULL)",
        "INSERT INTO upsert_updates VALUES (0)",
        "CREATE TRIGGER upsert_count AFTER UPDATE ON derived \
         BEGIN UPDATE upsert_updates SET n = n + 1; END",
    ] {
        sqlx::query(sql).execute(&s.pool).await.unwrap();
    }
    let updates = || async {
        sqlx::query_scalar::<_, i64>("SELECT n FROM upsert_updates")
            .fetch_one(&s.pool)
            .await
            .unwrap()
    };
    let keys = write_rows_every_way(&s, "a").await;
    write_rows_every_way(&s, "a").await;
    assert_eq!(updates().await, 0);
    write_rows_every_way(&s, "b").await;
    assert_eq!(updates().await, 4);
    assert_eq!(
        s.get_derived("upsert", &keys[3]).await.unwrap().unwrap(),
        bytes::Bytes::from_static(b"b 3")
    );
}

/// Statements of `pool` whose text contains `tag` that Postgres is running.
async fn running(url: &str, tag: &str) -> i64 {
    let observer = sqlx::PgPool::connect(url).await.unwrap();
    let n: i64 = sqlx::query_scalar(
        "SELECT count(*) FROM pg_stat_activity WHERE state = 'active' AND query LIKE $1",
    )
    .bind(format!("%{tag}%"))
    .fetch_one(&observer)
    .await
    .unwrap();
    observer.close().await;
    n
}

async fn cancel(url: &str, tag: &str) {
    let observer = sqlx::PgPool::connect(url).await.unwrap();
    sqlx::query("SELECT pg_cancel_backend(pid) FROM pg_stat_activity WHERE query LIKE $1")
        .bind(format!("%{tag}%"))
        .execute(&observer)
        .await
        .unwrap();
    observer.close().await;
}

/// Why the data pool needs `statement_timeout`: sqlx sends no cancel request
/// when a query's future is dropped (as the server's request timeout does),
/// so Postgres runs the statement to its end.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn postgres_a_dropped_query_keeps_running_without_a_statement_timeout() {
    let Some((s, schema)) = pg_store("orphan").await else {
        return;
    };
    let url = schema.url.clone();
    let tag = format!("leep-orphan-{}", std::process::id());
    let q = format!("SELECT pg_sleep(20) /* {tag} */");
    let dropped = tokio::time::timeout(
        std::time::Duration::from_millis(300),
        sqlx::query(sqlx::AssertSqlSafe(q)).execute(&s.pool),
    )
    .await;
    assert!(dropped.is_err(), "the query should still be running");
    tokio::time::sleep(std::time::Duration::from_millis(700)).await;
    let n = running(&url, &tag).await;
    cancel(&url, &tag).await;
    assert_eq!(n, 1, "the dropped statement still runs in Postgres");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn postgres_statement_timeout_bounds_the_data_pool_only() {
    let Some(sc) = TestSchema::create("leep_test_stmt_timeout") else {
        return;
    };
    let url = sc.url.clone();
    let s = PostgresMetaStore::connect_with_schema_and_timeout(
        &url,
        &sc.name,
        std::time::Duration::from_millis(1500),
    )
    .await
    .unwrap();
    let show = |pool: &sqlx::PgPool| {
        let pool = pool.clone();
        async move {
            sqlx::query_scalar::<_, String>("SHOW statement_timeout")
                .fetch_one(&pool)
                .await
                .unwrap()
        }
    };
    assert_eq!(show(&s.pool).await, "1500ms");
    assert_eq!(
        show(&s.lease_pool).await,
        "0",
        "lease calls are never bounded"
    );

    // A statement over the bound fails instead of running on.
    let e = sqlx::query("SELECT pg_sleep(5)")
        .execute(&s.pool)
        .await
        .unwrap_err();
    assert!(e.to_string().contains("statement timeout"), "{e}");

    // One whose request was dropped is cancelled by Postgres at the bound.
    let tag = format!("leep-bounded-{}", std::process::id());
    let q = format!("SELECT pg_sleep(20) /* {tag} */");
    let dropped = tokio::time::timeout(
        std::time::Duration::from_millis(300),
        sqlx::query(sqlx::AssertSqlSafe(q)).execute(&s.pool),
    )
    .await;
    assert!(dropped.is_err());
    tokio::time::sleep(std::time::Duration::from_millis(2500)).await;
    let n = running(&url, &tag).await;
    cancel(&url, &tag).await;
    assert_eq!(n, 0, "Postgres ended the orphaned statement");

    // Ordinary work is unaffected, and reopening (migrations) still works.
    check_meta_store_contract(&s).await;
    PostgresMetaStore::connect_with_schema_and_timeout(
        &url,
        &sc.name,
        std::time::Duration::from_millis(1500),
    )
    .await
    .unwrap();
}

/// Request handlers holding every connection of the shared pool cannot queue
/// a land leader's reads and ref moves (ADR 0067): in the land lane they run
/// on the reserved pool, while the same call outside it waits.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn postgres_land_lane_survives_a_saturated_pool() {
    use leep_core::lane::{scope, Lane};
    use leep_core::RefStep;
    use std::time::Duration;
    let Some(sc) = TestSchema::create("leep_test_land_lane") else {
        return;
    };
    let url = sc.url.clone();
    let s = PostgresMetaStore::connect_with_schema_and_lanes(&url, &sc.name, 2, 2)
        .await
        .unwrap();
    assert_eq!(s.land_pool_size(), 2);
    let base = s.put_changeset(&cs(1)).await.unwrap();
    let next = s.put_changeset(&cs(2)).await.unwrap();
    let last = s.put_changeset(&cs(3)).await.unwrap();
    let ctx = RefUpdateContext::new("land");
    assert!(s
        .cas_ref_logged("main", None, Some(base), &ctx)
        .await
        .unwrap());

    let held = [
        s.pool.acquire().await.unwrap(),
        s.pool.acquire().await.unwrap(),
    ];
    assert!(
        tokio::time::timeout(Duration::from_millis(300), s.get_ref("main"))
            .await
            .is_err(),
        "the shared pool is saturated"
    );
    let leader = async {
        assert_eq!(s.get_ref("main").await.unwrap(), Some(base));
        let reads: [(&str, &[leep_core::Hash]); 1] = [("k", &[base.0])];
        assert_eq!(s.get_derived_kinds(&reads).await.unwrap(), vec![vec![None]]);
        assert!(s
            .cas_ref_logged("main", Some(base), Some(next), &ctx)
            .await
            .unwrap());
        let steps = [RefStep {
            new: Some(last),
            ctx: ctx.clone(),
        }];
        assert_eq!(
            s.cas_ref_logged_chain("main", Some(next), &steps)
                .await
                .unwrap(),
            1
        );
    };
    tokio::time::timeout(Duration::from_secs(10), scope(Lane::Land, leader))
        .await
        .expect("the land lane does not wait for the shared pool");
    drop(held);
    assert_eq!(s.get_ref("main").await.unwrap(), Some(last));
    assert_eq!(s.ref_log(Some("main"), None, 10).await.unwrap().len(), 3);
}

/// `--meta-land-pool-size 0` reserves nothing: the land lane shares the
/// data pool. The default reserves an eighth of it, at least 4.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn postgres_land_lane_sizes() {
    use leep_core::lane::{scope, Lane};
    use std::time::Duration;
    let Some(sc) = TestSchema::create("leep_test_land_sizes") else {
        return;
    };
    let url = sc.url.clone();
    assert_eq!(crate::default_land_pool_size(16), 4);
    assert_eq!(crate::default_land_pool_size(32), 4);
    assert_eq!(crate::default_land_pool_size(80), 10);
    let s = PostgresMetaStore::connect_with_schema(&url, &sc.name)
        .await
        .unwrap();
    assert_eq!(s.land_pool_size(), 4);
    drop(s);
    let s = PostgresMetaStore::connect_with_schema_and_lanes(&url, &sc.name, 1, 0)
        .await
        .unwrap();
    assert_eq!(s.land_pool_size(), 0);
    let held = s.pool.acquire().await.unwrap();
    assert!(
        tokio::time::timeout(
            Duration::from_millis(300),
            scope(Lane::Land, s.get_ref("main"))
        )
        .await
        .is_err(),
        "without a reserve the land lane waits like any request"
    );
    drop(held);
    assert_eq!(scope(Lane::Land, s.get_ref("main")).await.unwrap(), None);
}

/// Queries holding every connection of the shared pool cannot starve the
/// index warmer (ADR 0073): in the index lane its reads and row writes run
/// on the reserved pool, while the same calls outside it wait. The land
/// lane does not draw on the index pool.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn postgres_index_lane_survives_a_saturated_pool() {
    use leep_core::lane::{scope, Lane};
    use std::time::Duration;
    let Some(sc) = TestSchema::create("leep_test_index_lane") else {
        return;
    };
    let url = sc.url.clone();
    let s = PostgresMetaStore::connect_with_schema_and_pools(&url, &sc.name, 2, 0, 2)
        .await
        .unwrap();
    assert_eq!(s.index_pool_size(), 2);
    let base = s.put_changeset(&cs(1)).await.unwrap();
    assert!(s.cas_ref("main", None, Some(base)).await.unwrap());

    let held = s.hold_data_pool().await.unwrap();
    assert!(
        tokio::time::timeout(Duration::from_millis(300), s.get_ref("main"))
            .await
            .is_err(),
        "the shared pool is saturated"
    );
    assert!(
        tokio::time::timeout(
            Duration::from_millis(300),
            scope(Lane::Land, s.get_ref("main"))
        )
        .await
        .is_err(),
        "a land lane without a reserve shares the data pool, not the index pool"
    );
    let warmer = async {
        assert_eq!(s.list_refs().await.unwrap().len(), 1);
        assert_eq!(s.ref_log(None, None, 1).await.unwrap().len(), 1);
        assert!(s.get_changesets(&[base]).await.unwrap()[0].is_some());
        let row = bytes::Bytes::from_static(b"row");
        s.put_derived_many(&[leep_core::DerivedRow::new("k", base.0, row.clone())])
            .await
            .unwrap();
        assert_eq!(
            s.get_derived_many("k", &[base.0]).await.unwrap(),
            vec![Some(row)]
        );
    };
    tokio::time::timeout(Duration::from_secs(10), scope(Lane::Index, warmer))
        .await
        .expect("the index lane does not wait for the shared pool");
    drop(held);
    assert!(s.get_derived("k", &base.0).await.unwrap().is_some());
}

/// `--meta-index-pool-size 0` reserves nothing: the index lane shares the
/// data pool. The default reserves a sixteenth of it, at least 4.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn postgres_index_lane_sizes() {
    use leep_core::lane::{scope, Lane};
    use std::time::Duration;
    let Some(sc) = TestSchema::create("leep_test_index_sizes") else {
        return;
    };
    let url = sc.url.clone();
    assert_eq!(crate::default_index_pool_size(16), 4);
    assert_eq!(crate::default_index_pool_size(32), 4);
    assert_eq!(crate::default_index_pool_size(128), 8);
    let s = PostgresMetaStore::connect_with_schema(&url, &sc.name)
        .await
        .unwrap();
    assert_eq!(s.index_pool_size(), 4);
    drop(s);
    let s = PostgresMetaStore::connect_with_schema_and_pools(&url, &sc.name, 1, 4, 0)
        .await
        .unwrap();
    assert_eq!(s.index_pool_size(), 0);
    let held = s.hold_data_pool().await.unwrap();
    assert!(
        tokio::time::timeout(
            Duration::from_millis(300),
            scope(Lane::Index, s.get_ref("main"))
        )
        .await
        .is_err(),
        "without a reserve the index lane waits like any request"
    );
    drop(held);
    assert_eq!(scope(Lane::Index, s.get_ref("main")).await.unwrap(), None);
}

/// A store opened with a warm floor (ADR 0084) has its connections open
/// before its first query; one opened for a command keeps today's lazy
/// pools: one data connection from the open, the rest on first use.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn postgres_warm_floor_opens_with_the_store() {
    let Some(sc) = TestSchema::create("leep_test_floor") else {
        return;
    };
    let url = sc.url.clone();
    let s = PostgresMetaStore::connect_with_schema_and_floor(&url, &sc.name, 8, 3)
        .await
        .unwrap();
    assert_eq!(s.land_pool_size(), 4);
    // The open's own reads may have opened more data connections than the
    // floor; the floor is a minimum.
    let [data, land, index, lease] = s.open_connections();
    assert!(data >= 3, "data {data}");
    assert_eq!([land, index, lease], [3, 1, 1], "land, index, lease");
    assert_eq!(s.get_ref("main").await.unwrap(), None);
    assert_eq!(s.open_connections()[1..], [3, 1, 1]);
    drop(s);

    let s = PostgresMetaStore::connect_with_schema_and_floor(&url, &sc.name, 2, 9)
        .await
        .unwrap();
    assert_eq!(
        s.open_connections(),
        [2, 4, 1, 1],
        "a floor is capped by each pool's size"
    );
    assert_eq!(s.data_pool_floor(), 2);
    drop(s);

    let s = PostgresMetaStore::connect_with_schema(&url, &sc.name)
        .await
        .unwrap();
    assert_eq!(s.open_connections()[1..], [0, 0, 0], "a lazy store");
    assert_eq!(s.data_pool_floor(), 0);
    let s = PostgresMetaStore::connect_with_schema_and_floor(&url, &sc.name, 8, 0)
        .await
        .unwrap();
    assert_eq!(s.open_connections()[1..], [0, 0, 0], "a floor of 0 is lazy");
    assert_eq!(s.data_pool_floor(), 0);
}

/// A ref move given up on while it runs (ADR 0059, "A land's last step is
/// bounded"): one still waiting for a lock is rolled back, and one whose
/// commit was sent applies all the same, after the caller was told that it
/// failed. A land therefore may not say that nothing moved.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn postgres_move_given_up_on_applies_only_once_its_commit_is_sent() {
    let Some((s, schema)) = pg_store("given_up_move").await else {
        return;
    };
    let s = Arc::new(s);
    let cs = |n: i64| Changeset {
        parents: vec![],
        author: "t".into(),
        timestamp: n,
        message: String::new(),
        changes: BTreeMap::new(),
        extra: BTreeMap::new(),
    };
    let ids = [cs(1).id(), cs(2).id(), cs(3).id()];
    let ctx = RefUpdateContext::new("land");
    assert!(s
        .cas_ref_logged("main", None, Some(ids[0]), &ctx)
        .await
        .unwrap());
    // Starts a move to `to` and gives it up once `seen` finds it running.
    let give_up = |to, seen: &'static str| {
        let (s, ctx, name) = (s.clone(), ctx.clone(), schema.name.clone());
        async move {
            let moving = tokio::spawn({
                let s = s.clone();
                async move { s.cas_ref_logged("main", Some(ids[0]), Some(to), &ctx).await }
            });
            loop {
                let n: i64 = sqlx::query_scalar(seen)
                    .bind(&name)
                    .fetch_one(&s.pool)
                    .await
                    .unwrap();
                if n > 0 {
                    break;
                }
                assert!(!moving.is_finished(), "{:?}", moving.await);
                tokio::time::sleep(std::time::Duration::from_millis(10)).await;
            }
            moving.abort();
            assert!(moving.await.unwrap_err().is_cancelled());
        }
    };

    let mut held = s.pool.begin().await.unwrap();
    sqlx::query("SELECT 1 FROM refs WHERE name = 'main' FOR UPDATE")
        .execute(&mut *held)
        .await
        .unwrap();
    give_up(
        ids[1],
        "SELECT count(*) FROM pg_stat_activity \
         WHERE application_name = $1 AND wait_event_type = 'Lock'",
    )
    .await;
    held.rollback().await.unwrap();
    // Waits for the abandoned transaction, if it still holds the row.
    sqlx::query("SELECT 1 FROM refs WHERE name = 'main' FOR UPDATE")
        .execute(&s.pool)
        .await
        .unwrap();
    assert_eq!(s.get_ref("main").await.unwrap(), Some(ids[0]));

    // A commit that waits until the test lets it go: its deferred trigger
    // takes an advisory lock the test holds.
    const GATE: i64 = 5_901_396;
    let mut gate = s.pool.acquire().await.unwrap();
    sqlx::query("SELECT pg_advisory_lock($1)")
        .bind(GATE)
        .execute(&mut *gate)
        .await
        .unwrap();
    for sql in [
        "CREATE FUNCTION gated_commit() RETURNS trigger LANGUAGE plpgsql AS \
         $$ BEGIN PERFORM pg_advisory_xact_lock(5901396); RETURN NULL; END $$",
        "CREATE CONSTRAINT TRIGGER gated_commit AFTER INSERT ON ref_log \
         DEFERRABLE INITIALLY DEFERRED FOR EACH ROW EXECUTE FUNCTION gated_commit()",
    ] {
        sqlx::query(sql).execute(&s.pool).await.unwrap();
    }
    give_up(
        ids[2],
        "SELECT count(*) FROM pg_stat_activity \
         WHERE application_name = $1 AND state = 'active' AND query = 'COMMIT'",
    )
    .await;
    assert_eq!(
        s.get_ref("main").await.unwrap(),
        Some(ids[0]),
        "given up on before it applied"
    );
    sqlx::query("SELECT pg_advisory_unlock($1)")
        .bind(GATE)
        .execute(&mut *gate)
        .await
        .unwrap();
    // Waits for the abandoned commit, which still holds the row.
    sqlx::query("SELECT 1 FROM refs WHERE name = 'main' FOR UPDATE")
        .execute(&s.pool)
        .await
        .unwrap();
    assert_eq!(s.get_ref("main").await.unwrap(), Some(ids[2]));
    assert_eq!(s.ref_log(Some("main"), None, 10).await.unwrap().len(), 2);
}

/// A changeset whose stored row passes `DECODE_BLOCKING_FROM` is decoded on
/// a blocking thread; it reads back whole and in request order beside a
/// small one and a missing one.
async fn check_large_changeset_reads_back(store: &dyn MetaStore) {
    let mut big = cs(1);
    for i in 0..40_000u32 {
        big.changes.insert(
            leep_core::RepoPath::new(format!("d/f{i:05}")).unwrap(),
            leep_core::FileChange::Modify {
                content: Hash::of_blob(&i.to_le_bytes()),
                kind: leep_core::FileKind::Regular,
                size: u64::from(i),
            },
        );
    }
    let small = store.put_changeset(&cs(2)).await.unwrap();
    let id = store.put_changeset(&big).await.unwrap();
    let missing = cs(3).id();
    let got = store.get_changesets(&[id, missing, small]).await.unwrap();
    assert_eq!(got[0].as_ref(), Some(&big));
    assert!(got[1].is_none());
    assert_eq!(got[2].as_ref().map(|c| c.timestamp), Some(2));
    assert_eq!(store.get_changeset(&id).await.unwrap(), Some(big));
}

#[tokio::test]
async fn sqlite_large_changeset_reads_back() {
    let s = SqliteMetaStore::connect("sqlite::memory:").await.unwrap();
    check_large_changeset_reads_back(&s).await;
    let (len,): (i64,) = sqlx::query_as("SELECT max(length(data)) FROM changesets")
        .fetch_one(&s.pool)
        .await
        .unwrap();
    assert!(
        len as usize >= DECODE_BLOCKING_FROM,
        "the row is {len} bytes"
    );
}

#[tokio::test]
async fn postgres_large_changeset_reads_back() {
    let Some((s, _schema)) = pg_store("largecs").await else {
        return;
    };
    check_large_changeset_reads_back(&s).await;
}

/// A batch that decodes to more than one part reads back in request order,
/// a repeated id included.
#[tokio::test]
async fn sqlite_a_batch_of_several_parts_reads_back_in_order() {
    let s = SqliteMetaStore::connect("sqlite::memory:").await.unwrap();
    let mut ids = Vec::new();
    let mut wide = Vec::new();
    for n in 0..4u32 {
        let mut c = crate::codec::tests::deletions(40_000);
        c.timestamp = i64::from(n);
        ids.push(s.put_changeset(&c).await.unwrap());
        wide.push(c);
    }
    let rows: Vec<(Vec<u8>, Vec<u8>)> = sqlx::query_as("SELECT id, data FROM changesets")
        .fetch_all(&s.pool)
        .await
        .unwrap();
    assert!(decode_parts(rows).len() >= 2, "the batch is one part");
    let ask = [ids[3], ids[0], ids[2], ids[0], ids[1]];
    let got = s.get_changesets(&ask).await.unwrap();
    let stamps: Vec<i64> = got.iter().map(|c| c.as_ref().unwrap().timestamp).collect();
    assert_eq!(stamps, [3, 0, 2, 0, 1]);
    assert_eq!(got[4].as_ref(), Some(&wide[1]));
}

#[test]
fn parts_keep_the_order_and_a_large_row_alone() {
    let row = |n: usize| (vec![n as u8], vec![0u8; n]);
    let mib = 1 << 20;
    let parts = decode_parts(vec![
        row(mib),
        row(2 * mib),
        row(9 * mib),
        row(mib),
        row(10),
    ]);
    let sizes: Vec<Vec<usize>> = parts
        .iter()
        .map(|p| p.iter().map(|r| r.1.len()).collect())
        .collect();
    assert_eq!(sizes, [vec![mib, 2 * mib], vec![9 * mib], vec![mib, 10]]);
}

/// A changeset whose row is stored small but decodes large: plain bytes
/// that begin like a frame (40 parents, the first starting b5 2f fd) are
/// always compressed, and 40,000 deletions under one directory compress to
/// a few percent. Such a row is judged by what it decodes to, and reads
/// back whole. Returns the changeset.
async fn check_small_row_decoding_large_reads_back(store: &dyn MetaStore) -> Changeset {
    let mut first = [0u8; 32];
    first[..3].copy_from_slice(&[0xB5, 0x2F, 0xFD]);
    let mut parents = vec![leep_core::ChangesetId(Hash(first))];
    parents.extend((1..40u8).map(|i| leep_core::ChangesetId(Hash([i; 32]))));
    let mut big = crate::codec::tests::deletions(40_000);
    big.parents = parents;
    assert!(big.encode().starts_with(&crate::codec::ZSTD_MAGIC));
    let id = store.put_changeset(&big).await.unwrap();
    let small = store.put_changeset(&cs(2)).await.unwrap();
    let got = store.get_changesets(&[small, id]).await.unwrap();
    assert_eq!(got[1].as_ref(), Some(&big));
    assert_eq!(got[0].as_ref().map(|c| c.timestamp), Some(2));
    big
}

/// Whether the rows stored for `ids` go to a blocking thread, and their
/// largest stored length.
fn judged(rows: Vec<(Vec<u8>, Vec<u8>)>) -> (bool, usize) {
    let longest = rows.iter().map(|r| r.1.len()).max().unwrap_or(0);
    (decodes_off_the_worker(&rows), longest)
}

#[tokio::test]
async fn sqlite_small_row_decoding_large_reads_back() {
    let s = SqliteMetaStore::connect("sqlite::memory:").await.unwrap();
    let big = check_small_row_decoding_large_reads_back(&s).await;
    let rows: Vec<(Vec<u8>, Vec<u8>)> =
        sqlx::query_as("SELECT id, data FROM changesets WHERE id = ?")
            .bind(big.id().0.as_bytes().as_slice())
            .fetch_all(&s.pool)
            .await
            .unwrap();
    let (off, len) = judged(rows);
    assert!(len < DECODE_BLOCKING_FROM / 4, "the row is {len} bytes");
    assert!(
        off,
        "a row of {len} bytes decoding to {} is decoded inline",
        big.encode().len()
    );
}

#[tokio::test]
async fn postgres_small_row_decoding_large_reads_back() {
    let Some((s, _schema)) = pg_store("smallrow").await else {
        return;
    };
    check_small_row_decoding_large_reads_back(&s).await;
}

/// Errors that say Postgres could not be reached or gave no connection are
/// `DatabaseUnavailable`; a statement Postgres refused or failed, and every
/// error that is not the driver's, stays `Storage`, as SQLite's all do.
#[test]
fn an_unreachable_postgres_is_told_apart() {
    use std::io::ErrorKind as K;
    let io = |k: K| sqlx::Error::Io(std::io::Error::from(k));
    for e in [
        sqlx::Error::PoolTimedOut,
        io(K::ConnectionRefused),
        io(K::ConnectionReset),
        io(K::ConnectionAborted),
        io(K::UnexpectedEof),
        io(K::BrokenPipe),
        io(K::TimedOut),
    ] {
        let what = e.to_string();
        assert!(
            matches!(pg_storage(e), Error::DatabaseUnavailable(_)),
            "{what}"
        );
    }
    for e in [
        sqlx::Error::RowNotFound,
        sqlx::Error::PoolClosed,
        sqlx::Error::Protocol("unexpected message".into()),
        io(K::PermissionDenied),
        io(K::NotFound),
    ] {
        let what = e.to_string();
        assert!(matches!(pg_storage(e), Error::Storage(_)), "{what}");
    }
    assert!(matches!(
        pg_storage("bad id length in db"),
        Error::Storage(_)
    ));
    // SQLite's errors keep `storage`, whatever they are.
    assert!(matches!(
        storage(sqlx::Error::PoolTimedOut),
        Error::Storage(_)
    ));
    for c in [
        "08000", "08001", "08006", "25P03", "53300", "57P01", "57P02", "57P03",
    ] {
        assert!(unreachable_state(c), "{c}");
    }
    // A statement timeout, a lock timeout, a serialization failure, a full
    // disk, a unique violation, a missing table: the database answered.
    for c in ["57014", "55P03", "40001", "53100", "23505", "42P01"] {
        assert!(!unreachable_state(c), "{c}");
    }
}

/// Nothing listening where the store points: the driver's error is
/// `DatabaseUnavailable`, with no Postgres needed.
#[tokio::test]
async fn a_refused_connection_is_unavailable() {
    let port = std::net::TcpListener::bind("127.0.0.1:0")
        .unwrap()
        .local_addr()
        .unwrap()
        .port();
    let pool = sqlx::postgres::PgPoolOptions::new()
        .acquire_timeout(std::time::Duration::from_secs(2))
        .connect_lazy(&format!("postgres://leep@127.0.0.1:{port}/leep"))
        .unwrap();
    let e = sqlx::query("SELECT 1").execute(&pool).await.unwrap_err();
    let what = e.to_string();
    assert!(
        matches!(pg_storage(e), Error::DatabaseUnavailable(_)),
        "{what}"
    );
}

/// A connection Postgres ends under a statement (a restart, an operator's
/// `pg_terminate_backend`) is `DatabaseUnavailable`, and the store answers
/// again at once, without a restart.
#[tokio::test]
async fn postgres_a_terminated_connection_is_unavailable_and_passes() {
    use sqlx::Connection;
    let Some(admin) = crate::pg_test::admin_url() else {
        return;
    };
    let Some((s, _schema)) = pg_store("terminated").await else {
        return;
    };
    let id = ChangesetId(Hash([7; 32]));
    s.cas_ref("main", None, Some(id)).await.unwrap();
    let mut conn = s.pool.acquire().await.unwrap();
    let pid: i32 = sqlx::query_scalar("SELECT pg_backend_pid()")
        .fetch_one(&mut *conn)
        .await
        .unwrap();
    let killer = tokio::spawn(async move {
        tokio::time::sleep(std::time::Duration::from_millis(300)).await;
        let mut c = sqlx::PgConnection::connect(&admin).await.unwrap();
        sqlx::query("SELECT pg_terminate_backend($1)")
            .bind(pid)
            .execute(&mut c)
            .await
            .unwrap();
    });
    let e = sqlx::query("SELECT pg_sleep(30)")
        .execute(&mut *conn)
        .await
        .unwrap_err();
    killer.await.unwrap();
    drop(conn);
    let what = e.to_string();
    assert!(
        matches!(pg_storage(e), Error::DatabaseUnavailable(_)),
        "{what}"
    );
    assert_eq!(s.get_ref("main").await.unwrap(), Some(id));
}

/// Every pool's connections carry the session limits (ADR 0160).
#[tokio::test]
async fn postgres_connections_carry_the_session_limits() {
    let Some((s, _schema)) = pg_store("session_limits").await else {
        return;
    };
    for pool in [&s.pool, &s.lease_pool] {
        let idle: String = sqlx::query_scalar("SHOW idle_in_transaction_session_timeout")
            .fetch_one(pool)
            .await
            .unwrap();
        assert_eq!(idle, crate::session_limits::IDLE_IN_TRANSACTION);
    }
}

/// A lease call with no answer within its limit fails as the database's
/// 503 and closes its connection, and the next call is served at once.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn postgres_a_lease_call_past_its_limit_is_cut_off() {
    use leep_core::{LeaseClaim, LeaseKey, LeaseTiming};
    use sqlx::Connection;
    use std::time::{Duration, Instant};
    let Some((s, schema)) = pg_store("lease_limit").await else {
        return;
    };
    let timing = LeaseTiming {
        ttl: Duration::from_secs(60),
        stale_after: Duration::from_secs(60),
    };
    let key = LeaseKey::land("main");
    let claim = LeaseClaim {
        key: &key,
        holder: "a",
        address: "x",
        protocol: 1,
        meta: "",
    };
    let epoch = s.acquire_lease(&claim, timing).await.unwrap().epoch;
    // Another session holds the lease's row, so the renewal waits for it.
    let mut other = sqlx::PgConnection::connect(&schema.url).await.unwrap();
    sqlx::raw_sql(sqlx::AssertSqlSafe(format!(
        "SET search_path TO \"{}\"; BEGIN; SELECT 1 FROM leases FOR UPDATE",
        schema.name
    )))
    .execute(&mut other)
    .await
    .unwrap();
    let held = [(key.clone(), epoch)];
    let started = Instant::now();
    let e = s.renew_leases("a", &held, timing).await.unwrap_err();
    let took = started.elapsed();
    assert!(matches!(e, Error::DatabaseUnavailable(_)), "{e:?}");
    let limit = crate::leases::LEASE_CALL_LIMIT;
    assert!(
        took >= limit && took < limit + Duration::from_secs(2),
        "{took:?}"
    );
    sqlx::raw_sql("ROLLBACK").execute(&mut other).await.unwrap();
    let started = Instant::now();
    let left = s.renew_leases("a", &held, timing).await.unwrap();
    assert!(left[0].is_some());
    assert!(started.elapsed() < Duration::from_secs(2));
}
