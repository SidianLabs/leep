//! Blame walked in stretches (`Repo::blame_stretches`) against the reference
//! walk over every first-parent ancestor.

use std::collections::BTreeMap;
use std::sync::atomic::{AtomicU64, AtomicUsize, Ordering};
use std::sync::Arc;
use std::time::Duration;

use bytes::Bytes;
use leep_core::memory::{MemoryBlobStore, MemoryMetaStore};
use leep_core::{
    Changeset, ChangesetId, Error, FileChange, FileKind, Hash, MetaStore, RefLogEntry,
    RefUpdateContext, RepoPath,
};

use crate::blame::Cuts;
use crate::Repo;

fn rp(s: &str) -> RepoPath {
    RepoPath::new(s).unwrap()
}

/// Counts reads, and can delay each one or fail one in so many.
#[derive(Default)]
struct Slow {
    inner: MemoryMetaStore,
    latency_us: AtomicU64,
    reads: AtomicUsize,
    /// Fail every read whose number is a multiple of this (0: none).
    fail_every: AtomicUsize,
    /// Reads of skiplist rows, single or batched.
    skip_reads: AtomicUsize,
    /// Writes of cached blames.
    blame_puts: AtomicUsize,
    /// Reads of cached blames, single or batched.
    blame_reads: AtomicUsize,
    /// The write of a cached blame with this number (0: none) is stored,
    /// says so on `stalled`, and never returns.
    stall_at_blame_put: AtomicUsize,
    stalled: tokio::sync::Notify,
    /// While set, every read says so on `entered` and waits for the
    /// semaphore, which never has permits, to close.
    gate: std::sync::Mutex<Option<Arc<tokio::sync::Semaphore>>>,
    entered: tokio::sync::Notify,
}

impl Slow {
    fn note_kind(&self, kind: &str) {
        if kind == <crate::derived::Skiplist as crate::derived::DerivedKind>::NAME {
            self.skip_reads.fetch_add(1, Ordering::Relaxed);
        }
        if kind == crate::blame::KIND {
            self.blame_reads.fetch_add(1, Ordering::Relaxed);
        }
    }

    fn counts(&self) -> (usize, usize) {
        (
            self.reads.load(Ordering::Relaxed),
            self.skip_reads.load(Ordering::Relaxed),
        )
    }

    fn close_gate(&self) {
        *self.gate.lock().unwrap() = Some(Arc::new(tokio::sync::Semaphore::new(0)));
    }

    fn open_gate(&self) {
        if let Some(g) = self.gate.lock().unwrap().take() {
            g.close();
        }
    }

    async fn read(&self) -> leep_core::Result<()> {
        let gate = self.gate.lock().unwrap().clone();
        if let Some(g) = gate {
            self.entered.notify_one();
            let _ = g.acquire().await;
        }
        let n = self.reads.fetch_add(1, Ordering::Relaxed) + 1;
        let us = self.latency_us.load(Ordering::Relaxed);
        if us > 0 {
            tokio::time::sleep(Duration::from_micros(us)).await;
        }
        let every = self.fail_every.load(Ordering::Relaxed);
        if every > 0 && n.is_multiple_of(every) {
            return Err(Error::Storage(format!("read {n} failed")));
        }
        Ok(())
    }
}

#[async_trait::async_trait]
impl MetaStore for Slow {
    async fn put_changeset(&self, cs: &Changeset) -> leep_core::Result<ChangesetId> {
        self.inner.put_changeset(cs).await
    }
    async fn get_changeset(&self, id: &ChangesetId) -> leep_core::Result<Option<Changeset>> {
        self.read().await?;
        self.inner.get_changeset(id).await
    }
    async fn get_changesets(
        &self,
        ids: &[ChangesetId],
    ) -> leep_core::Result<Vec<Option<Changeset>>> {
        self.read().await?;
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
        self.read().await?;
        self.note_kind(kind);
        self.inner.get_derived(kind, key).await
    }
    async fn get_derived_many(
        &self,
        kind: &str,
        keys: &[Hash],
    ) -> leep_core::Result<Vec<Option<Bytes>>> {
        self.read().await?;
        self.note_kind(kind);
        self.inner.get_derived_many(kind, keys).await
    }
    async fn put_derived(&self, kind: &str, key: &Hash, value: Bytes) -> leep_core::Result<()> {
        if kind != crate::blame::KIND {
            return self.inner.put_derived(kind, key, value).await;
        }
        let n = self.blame_puts.fetch_add(1, Ordering::Relaxed) + 1;
        self.inner.put_derived(kind, key, value).await?;
        if n == self.stall_at_blame_put.load(Ordering::Relaxed) {
            self.stalled.notify_one();
            std::future::pending::<()>().await;
        }
        Ok(())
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

fn slow_repo() -> (Repo, Arc<Slow>) {
    let meta = Arc::new(Slow::default());
    (
        Repo::new(Arc::new(MemoryBlobStore::new()), meta.clone()),
        meta,
    )
}

/// `Some(bytes)` writes a file, `None` deletes it.
async fn commit_bytes(
    r: &Repo,
    parents: &[ChangesetId],
    files: &[(&str, Option<&[u8]>)],
) -> ChangesetId {
    let mut changes = BTreeMap::new();
    for (p, data) in files {
        let ch = match data {
            Some(d) => FileChange::Modify {
                content: r.blobs().put(Bytes::copy_from_slice(d)).await.unwrap(),
                kind: FileKind::Regular,
                size: d.len() as u64,
            },
            None => FileChange::Delete,
        };
        changes.insert(rp(p), ch);
    }
    r.create_changeset(Changeset {
        parents: parents.to_vec(),
        author: "t".into(),
        timestamp: 1,
        message: "m".into(),
        changes,
        extra: BTreeMap::new(),
    })
    .await
    .unwrap()
}

async fn commit(r: &Repo, parents: &[ChangesetId], files: &[(&str, Option<&str>)]) -> ChangesetId {
    let files: Vec<(&str, Option<&[u8]>)> = files
        .iter()
        .map(|(p, t)| (*p, t.map(str::as_bytes)))
        .collect();
    commit_bytes(r, parents, &files).await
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

/// The same answer, or the same kind of error, from the reference walk and
/// from stretches of at least `span` generations below `span` steps from
/// the tip (at least one).
async fn agree(r: &Repo, tip: ChangesetId, path: &str, span: u64, cache: bool) -> bool {
    let cuts = Cuts {
        head: span as usize,
        min_span: span,
        linear_jumps: true,
    };
    let full = r.blame_walk_in(tip, &rp(path), None, false).await;
    let fast = r.blame_walk_in(tip, &rp(path), Some(cuts), cache).await;
    match (full, fast) {
        (Ok(a), Ok(b)) => {
            assert_eq!(a.0, b.0, "{path} at {tip}, stretches of {span}");
            true
        }
        (Err(Error::NotFound(_)), Err(Error::NotFound(_)))
        | (Err(Error::Invalid(_)), Err(Error::Invalid(_))) => false,
        (a, b) => panic!("{path} at {tip}, stretches of {span}: {a:?} vs {b:?}"),
    }
}

/// Many short stretches give the reference walk's answer over histories with
/// edits, reverts, deletes and re-creations, renames, binary versions, and
/// merges that bring a side branch's version of a file, delete it or keep
/// the first parent's.
#[tokio::test]
async fn stretches_agree_with_a_full_walk() {
    let text = |tag: usize| -> String { (0..6).map(|i| format!("line {i} v{tag}\n")).collect() };
    let names = ["a", "b", "c", "dir/d", "dir/sub/e"];
    for seed in 1..=5u64 {
        let r = Repo::new(
            Arc::new(MemoryBlobStore::new()),
            Arc::new(MemoryMetaStore::new()),
        );
        let mut rng = Lcg(seed);
        let mut live: BTreeMap<&str, Vec<u8>> = BTreeMap::new();
        let mut files: Vec<(&str, Option<&[u8]>)> = Vec::new();
        let t0 = text(0);
        for n in names {
            live.insert(n, t0.clone().into_bytes());
            files.push((n, Some(t0.as_bytes())));
        }
        let mut main = commit_bytes(&r, &[], &files).await;
        let mut all = vec![main];
        for step in 1..=160usize {
            let n = names[rng.below(names.len())];
            match rng.below(14) {
                0..=4 => {
                    // Edit (or create again) the file, keeping most lines.
                    let old = live
                        .get(n)
                        .map(|t| String::from_utf8_lossy(t).into_owned())
                        .unwrap_or_default();
                    let mut lines: Vec<&str> = old.split_inclusive('\n').collect();
                    let edit = format!("edit {step}\n");
                    lines.insert(rng.below(lines.len() + 1), &edit);
                    let t: String = lines.concat();
                    live.insert(n, t.clone().into_bytes());
                    main = commit(&r, &[main], &[(n, Some(&t))]).await;
                }
                5 => {
                    let gone = live.remove(n).is_some();
                    let new = (!gone).then(|| text(step));
                    if let Some(t) = &new {
                        live.insert(n, t.clone().into_bytes());
                    }
                    main = commit(&r, &[main], &[(n, new.as_deref())]).await;
                }
                6 => {
                    // Rename `n` to another name, replacing what was there.
                    let to = names[rng.below(names.len())];
                    if let (Some(t), true) = (live.get(n).cloned(), to != n) {
                        live.remove(n);
                        live.insert(to, t.clone());
                        main = commit_bytes(&r, &[main], &[(n, None), (to, Some(&t))]).await;
                    }
                }
                7 => {
                    // A binary version, later replaced by text again.
                    let bin = [0xff, 0xfe, step as u8, 0];
                    live.insert(n, bin.to_vec());
                    main = commit_bytes(&r, &[main], &[(n, Some(&bin))]).await;
                }
                8..=10 => {
                    // A side branch from an earlier changeset, merged back
                    // with its version of a file, a deletion, or nothing.
                    let base = all[rng.below(all.len())];
                    let mut side = base;
                    for k in 0..1 + rng.below(4) {
                        let m = names[rng.below(names.len())];
                        side = commit(&r, &[side], &[(m, Some(&text(1000 + step * 10 + k)))]).await;
                        all.push(side);
                    }
                    let m = names[rng.below(names.len())];
                    let change: Option<String> = match rng.below(3) {
                        0 => r
                            .read_file(side, &rp(m))
                            .await
                            .unwrap()
                            .map(|(_, d)| String::from_utf8_lossy(&d).into_owned()),
                        1 => None,
                        _ => Some(text(2000 + step)),
                    };
                    let absent = r.read_file(main, &rp(m)).await.unwrap().is_none();
                    let files: Vec<(&str, Option<&str>)> =
                        if rng.below(4) == 0 || (change.is_none() && absent) {
                            Vec::new()
                        } else {
                            vec![(m, change.as_deref())]
                        };
                    main = commit(&r, &[main, side], &files).await;
                    // Keep `live` in step with what the merge holds.
                    for n in names {
                        match r.read_file(main, &rp(n)).await.unwrap() {
                            Some((_, d)) => {
                                live.insert(n, d.to_vec());
                            }
                            None => {
                                live.remove(n);
                            }
                        }
                    }
                }
                _ => {
                    main = commit(&r, &[main], &[(&format!("e{}", step % 7), Some("x\n"))]).await;
                }
            }
            all.push(main);
        }
        let mut compared = 0;
        for (i, tip) in all.iter().enumerate() {
            if i % 5 != 0 && *tip != main {
                continue;
            }
            for n in names {
                for span in [1, 3, 8] {
                    if agree(&r, *tip, n, span, false).await {
                        compared += 1;
                    }
                }
            }
        }
        assert!(compared > 150, "seed {seed} compared only {compared}");
        // With cached blames at some earlier changesets, the walk stops at
        // the newest cached changer, in whichever stretch it lies.
        for round in 0..6 {
            r.meta()
                .delete_derived_kind(crate::blame::KIND)
                .await
                .unwrap();
            for _ in 0..1 + round {
                let at = all[rng.below(all.len())];
                for n in names {
                    let _ = r.blame(at, &rp(n)).await;
                }
            }
            for n in names {
                agree(&r, main, n, 1 + round as u64, true).await;
            }
        }
    }
}

/// A file deleted and created again between two stretch cuts: the walk
/// ends at the re-creation, and the stretches below, whose tops are before
/// the file first existed, end at once (`absent`) or meet only the old
/// file's history, which must not reach the answer. Every cut placement
/// from one-generation stretches up agrees with the reference walk, and no
/// line is blamed on a changeset before the re-creation.
#[tokio::test]
async fn a_file_recreated_between_cuts_agrees_with_a_full_walk() {
    for same_text in [false, true] {
        let r = Repo::new(
            Arc::new(MemoryBlobStore::new()),
            Arc::new(MemoryMetaStore::new()),
        );
        let mut tip = commit(&r, &[], &[("other", Some("0\n"))]).await;
        let mut ids = vec![tip];
        let step = |r: Repo, tip: ChangesetId, files: Vec<(String, Option<String>)>| async move {
            let files: Vec<(&str, Option<&str>)> = files
                .iter()
                .map(|(p, t)| (p.as_str(), t.as_deref()))
                .collect();
            commit(&r, &[tip], &files).await
        };
        let other = |i: usize| vec![("other".to_string(), Some(format!("{i}\n")))];
        let f = |t: &str| vec![("f".to_string(), Some(t.to_string()))];
        for i in 1..10 {
            tip = step(r.clone(), tip, other(i)).await;
            ids.push(tip);
        }
        let old = "a\nb\nc\n";
        tip = step(r.clone(), tip, f(old)).await;
        ids.push(tip);
        tip = step(r.clone(), tip, f("a\nb\nc\nd\n")).await;
        ids.push(tip);
        for i in 12..17 {
            tip = step(r.clone(), tip, other(i)).await;
            ids.push(tip);
        }
        tip = step(r.clone(), tip, vec![("f".to_string(), None)]).await;
        ids.push(tip);
        for i in 18..21 {
            tip = step(r.clone(), tip, other(i)).await;
            ids.push(tip);
        }
        let again = if same_text {
            "a\nb\nc\nd\n"
        } else {
            "a\nx\nc\n"
        };
        tip = step(r.clone(), tip, f(again)).await;
        let recreated = ids.len();
        ids.push(tip);
        tip = step(r.clone(), tip, f(&format!("{again}e\n"))).await;
        ids.push(tip);
        for i in 23..40 {
            tip = step(r.clone(), tip, other(i)).await;
            ids.push(tip);
        }
        let mut compared = 0;
        for at in [tip, ids[recreated + 1], ids[recreated]] {
            for span in [1, 2, 3, 4, 5, 7, 9, 13] {
                assert!(agree(&r, at, "f", span, false).await);
                compared += 1;
            }
            let (b, _) = r.blame_walk(at, &rp("f"), false, false).await.unwrap();
            let before: Vec<ChangesetId> = ids[..recreated].to_vec();
            assert!(
                b.1.iter().all(|l| !before.contains(&l.changeset)),
                "same text {same_text}: blamed before the re-creation"
            );
        }
        // While it is deleted, there is nothing to blame either way.
        for span in [1, 3] {
            assert!(!agree(&r, ids[recreated - 1], "f", span, false).await);
        }
        assert_eq!(compared, 24);
    }
}

/// The first blame of a file changed on most of a long history walks the
/// stretches at once and gathers their reads: it makes fewer reads than
/// there are changes, and with every read delayed it waits a fraction of
/// the time one read per change, in sequence, would. Short cuts stand in
/// for a long history's (a 32-step head is most of this one).
#[tokio::test(start_paused = true)]
async fn first_blame_of_a_busy_file_is_not_one_read_per_change() {
    let (r, meta) = slow_repo();
    let mut text = String::new();
    let mut tip = commit(&r, &[], &[("f", Some("0\n")), ("g", Some("0\n"))]).await;
    for i in 0..1200 {
        if i % 3 == 0 {
            tip = commit(&r, &[tip], &[("g", Some(&format!("{i}\n")))]).await;
            continue;
        }
        text.push_str(&format!("line {i}\n"));
        tip = commit(&r, &[tip], &[("f", Some(&text))]).await;
    }
    crate::derived::derive::<crate::derived::HistoryTree>(&r, tip)
        .await
        .unwrap();
    let full = r.blame_walk_in(tip, &rp("f"), None, false).await.unwrap();
    let cuts = Some(Cuts {
        head: 4,
        min_span: 8,
        linear_jumps: true,
    });
    let cold = Repo::new(r.blobs().clone(), meta.clone());
    let (fast, _) = cold
        .blame_walk_in(tip, &rp("f"), cuts, false)
        .await
        .unwrap();
    assert_eq!(fast, full.0);
    let latency = Duration::from_millis(2);
    meta.latency_us
        .store(latency.as_micros() as u64, Ordering::Relaxed);
    meta.reads.store(0, Ordering::Relaxed);
    // The runtime's clock is paused and advances only when every task waits
    // on a delay, so `took` is the delays along the longest chain of reads:
    // exact, whatever the machine's load.
    let started = tokio::time::Instant::now();
    let cold = Repo::new(r.blobs().clone(), meta.clone());
    let (fast, _) = cold
        .blame_walk_in(tip, &rp("f"), cuts, false)
        .await
        .unwrap();
    let took = started.elapsed();
    meta.latency_us.store(0, Ordering::Relaxed);
    assert_eq!(fast, full.0);
    let reads = meta.reads.load(Ordering::Relaxed);
    assert!(reads < 800, "{reads} reads for about 800 changes");
    // One read per change, in sequence, would add 1.6 s.
    assert!(
        took < latency * 400,
        "the first blame waited {took:?} on {reads} reads"
    );
}

/// A first blame of a file nobody has changed for most of a long history
/// makes a bounded number of reads, not some per changeset of history.
#[tokio::test]
async fn first_blame_of_an_old_file_reads_little() {
    let mut reads = Vec::new();
    for len in [600, 2400] {
        let (r, meta) = slow_repo();
        let mut tip = commit(&r, &[], &[("old", Some("a\nb\n")), ("hot", Some("0\n"))]).await;
        tip = commit(&r, &[tip], &[("old", Some("a\nb\nc\n"))]).await;
        for i in 0..len {
            tip = commit(&r, &[tip], &[("hot", Some(&format!("{i}\n")))]).await;
        }
        crate::derived::derive::<crate::derived::HistoryTree>(&r, tip)
            .await
            .unwrap();
        let cold = Repo::new(r.blobs().clone(), meta.clone());
        meta.reads.store(0, Ordering::Relaxed);
        let (b, examined) = cold.blame_walk(tip, &rp("old"), true, false).await.unwrap();
        assert_eq!(b.1.len(), 3);
        assert!(examined <= 3, "examined {examined}");
        reads.push(meta.reads.load(Ordering::Relaxed));
    }
    // Four times the history: the stretches are longer, not more numerous.
    assert!(
        reads[1] < reads[0] * 2,
        "reads grew with history: {reads:?}"
    );
    assert!(reads[1] < 600, "{reads:?}");
}

/// The replay's line diffs are those of `similar`'s `TextDiff` over the same
/// lines (split at `\n` only, see `split_lines`), over texts with every kind
/// of line end, a last line without one, empty texts and multi-byte
/// characters.
#[tokio::test]
async fn replay_diffs_are_those_of_text_diff() {
    use similar::TextDiff;
    let pieces = [
        "a\n", "b\n", "c\r\n", "d\r", "\r", "\n", "é\n", "x", "a\r\n", "", "b", "ü\r",
    ];
    let mut rng = Lcg(7);
    for _ in 0..60 {
        let versions: Vec<String> = (0..2 + rng.below(6))
            .map(|_| {
                let most = if rng.below(4) == 0 { 300 } else { 30 };
                (0..rng.below(most))
                    .map(|_| pieces[rng.below(pieces.len())])
                    .collect()
            })
            .collect();
        let (ops, back) = crate::blame::diff_versions(versions.clone()).await.unwrap();
        assert_eq!(back, versions);
        for (i, ops) in ops.iter().enumerate() {
            let old: Vec<&str> = crate::blame::split_lines(&versions[i]).collect();
            let new: Vec<&str> = crate::blame::split_lines(&versions[i + 1]).collect();
            let want: crate::blame::Ops = TextDiff::configure()
                .diff_slices(&old, &new)
                .ops()
                .iter()
                .map(|op| op.as_tag_tuple())
                .collect();
            assert_eq!(*ops, want, "{:?} -> {:?}", versions[i], versions[i + 1]);
        }
    }
}

/// A store that fails reads gives an error, never a different answer, a
/// hang or a panic, wherever among the gathered reads of the stretches the
/// failure falls.
#[tokio::test]
async fn failed_reads_fail_the_blame() {
    let (r, meta) = slow_repo();
    let mut text = String::new();
    let mut tip = commit(&r, &[], &[("f", Some("0\n")), ("g", Some("0\n"))]).await;
    for i in 0..300 {
        if i % 4 == 0 {
            tip = commit(&r, &[tip], &[("g", Some(&format!("{i}\n")))]).await;
            continue;
        }
        text.push_str(&format!("line {i}\n"));
        tip = commit(&r, &[tip], &[("f", Some(&text))]).await;
    }
    crate::derived::derive::<crate::derived::HistoryTree>(&r, tip)
        .await
        .unwrap();
    let full = r.blame_walk_in(tip, &rp("f"), None, false).await.unwrap();
    let cuts = Cuts {
        head: 2,
        min_span: 4,
        linear_jumps: true,
    };
    let (mut failed, mut answered) = (0, 0);
    for every in [7, 13, 50, 97, 211, 400, 1000] {
        meta.fail_every.store(every, Ordering::Relaxed);
        let cold = Repo::new(r.blobs().clone(), meta.clone());
        let got = tokio::time::timeout(
            Duration::from_secs(60),
            cold.blame_walk_in(tip, &rp("f"), Some(cuts), true),
        )
        .await
        .expect("a blame with failing reads must not hang");
        match got {
            Ok((b, _)) => {
                assert_eq!(b, full.0);
                answered += 1;
            }
            Err(Error::Storage(_)) | Err(Error::Other(_)) => failed += 1,
            Err(e) => panic!("unexpected error {e:?}"),
        }
        meta.fail_every.store(0, Ordering::Relaxed);
        r.meta()
            .delete_derived_kind(crate::blame::KIND)
            .await
            .unwrap();
    }
    assert!(failed > 0, "no failure was injected");
    let cold = Repo::new(r.blobs().clone(), meta.clone());
    let (b, _) = cold
        .blame_walk_in(tip, &rp("f"), Some(cuts), true)
        .await
        .unwrap();
    assert_eq!(b, full.0);
    let _ = answered;
}

/// Blame's lines are `\n`-terminated, as everywhere else Leep reads a file
/// (`\r\n` is just `\n` after a `\r`). A `\r` alone is part of its line.
#[tokio::test]
async fn a_lone_cr_is_part_of_its_line() {
    for (content, want) in [
        ("a\r\rb\n", vec!["a\r\rb"]),
        ("a\r\r\n", vec!["a\r"]),
        ("a\rb\n", vec!["a\rb"]),
        ("a\rb\nc\r", vec!["a\rb", "c\r"]),
        ("\r\n\r\r\n", vec!["", "\r"]),
        ("\r", vec!["\r"]),
    ] {
        let (r, _) = slow_repo();
        let tip = commit(&r, &[], &[("f", Some(content))]).await;
        for span in [1, 4] {
            assert!(agree(&r, tip, "f", span, false).await, "{content:?}");
        }
        let lines = r.blame(tip, &rp("f")).await.unwrap().lines;
        let got: Vec<&str> = lines.iter().map(|l| l.text.as_str()).collect();
        assert_eq!(got, want, "{content:?}");
        for (i, l) in lines.iter().enumerate() {
            assert_eq!((l.changeset, l.origin_line), (tip, i as u32 + 1));
        }
    }
}

/// A lone CR that appears in one version and is gone in the next changes the
/// line it is in, no more: the line after it keeps its credit.
#[tokio::test]
async fn a_lone_cr_that_comes_and_goes_blames_by_lines() {
    let (r, _) = slow_repo();
    let c1 = commit(&r, &[], &[("f", Some("x\ny\nz\n"))]).await;
    let c2 = commit(&r, &[c1], &[("f", Some("x\ry\nz\n"))]).await;
    let c3 = commit(&r, &[c2], &[("f", Some("x\ny\nz\n"))]).await;
    let c4 = commit(&r, &[c3], &[("f", Some("x\ny\nz\nw\r"))]).await;
    let c5 = commit(&r, &[c4], &[("f", Some("x\ny\nz\nw\n"))]).await;
    for (tip, want) in [
        (c2, vec![("x\ry", c2, 1), ("z", c1, 3)]),
        (c3, vec![("x", c3, 1), ("y", c3, 2), ("z", c1, 3)]),
        (
            c4,
            vec![("x", c3, 1), ("y", c3, 2), ("z", c1, 3), ("w\r", c4, 4)],
        ),
        (
            c5,
            vec![("x", c3, 1), ("y", c3, 2), ("z", c1, 3), ("w", c5, 4)],
        ),
    ] {
        for span in [1, 2, 8] {
            assert!(agree(&r, tip, "f", span, false).await);
        }
        let lines = r.blame(tip, &rp("f")).await.unwrap().lines;
        let got: Vec<(&str, ChangesetId, u32)> = lines
            .iter()
            .map(|l| (l.text.as_str(), l.changeset, l.origin_line))
            .collect();
        assert_eq!(got, want, "at {tip}");
    }
}

/// Over random versions with every kind of line end, blame has a line for
/// each `\n`-terminated line of the file, and each line is the one of the
/// version it credits, at the line number it gives.
#[tokio::test]
async fn blame_of_versions_with_every_line_end_is_consistent() {
    let pieces = [
        "a\n", "b\n", "c\r\n", "d\r", "\r", "\n", "é\n", "x", "a\r\n", "", "b", "ü\r",
    ];
    let strip = |l: &str| {
        let stripped = l.strip_suffix("\r\n").or_else(|| l.strip_suffix('\n'));
        stripped.unwrap_or(l).to_string()
    };
    let mut rng = Lcg(11);
    for _ in 0..25 {
        let (r, _) = slow_repo();
        let mut texts: BTreeMap<ChangesetId, String> = BTreeMap::new();
        let mut tip: Option<ChangesetId> = None;
        let mut last = String::new();
        for _ in 0..2 + rng.below(8) {
            let most = if rng.below(4) == 0 { 60 } else { 12 };
            let text: String = (0..1 + rng.below(most))
                .map(|_| pieces[rng.below(pieces.len())])
                .collect();
            if text == last {
                continue;
            }
            let parents: Vec<ChangesetId> = tip.into_iter().collect();
            let id = commit(&r, &parents, &[("f", Some(&text))]).await;
            texts.insert(id, text.clone());
            (tip, last) = (Some(id), text);
        }
        let tip = tip.unwrap();
        for span in [1, 3] {
            assert!(agree(&r, tip, "f", span, false).await, "{last:?}");
        }
        let lines = r.blame(tip, &rp("f")).await.unwrap().lines;
        let want: Vec<String> = last.split_inclusive('\n').map(strip).collect();
        let got: Vec<&String> = lines.iter().map(|l| &l.text).collect();
        assert_eq!(got, want.iter().collect::<Vec<_>>(), "{last:?}");
        for l in &lines {
            let origin: Vec<String> = texts[&l.changeset]
                .split_inclusive('\n')
                .map(strip)
                .collect();
            assert_eq!(
                origin.get(l.origin_line as usize - 1),
                Some(&l.text),
                "{l:?} of {:?}",
                texts[&l.changeset]
            );
        }
    }
}

/// Who blame credits each line of `path` at `tip` with, as (text,
/// changeset), the same from the reference walk, the walk in stretches and
/// a cached `blame`; and every line's `origin_line` names that line in the
/// crediting changeset's version of the file, under some name.
async fn credits(r: &Repo, tip: ChangesetId, path: &str) -> Vec<(String, ChangesetId)> {
    let (full, _) = r.blame_walk(tip, &rp(path), false, false).await.unwrap();
    let (fast, _) = r.blame_walk(tip, &rp(path), true, false).await.unwrap();
    assert_eq!(full, fast, "{path} at {tip}");
    let b = r.blame(tip, &rp(path)).await.unwrap();
    assert_eq!(b.lines, full.1, "{path} at {tip}, cached");
    assert_eq!(r.blame(tip, &rp(path)).await.unwrap().lines, full.1);
    for l in &full.1 {
        let files = r.list_files(l.changeset, "").await.unwrap();
        let mut found = false;
        for f in files {
            let Some((_, d)) = r.read_file(l.changeset, &f.path).await.unwrap() else {
                continue;
            };
            let text = String::from_utf8_lossy(&d).into_owned();
            if text.split('\n').nth(l.origin_line as usize - 1) == Some(l.text.as_str()) {
                found = true;
            }
        }
        assert!(found, "{l:?}: no file of {} has it there", l.changeset);
    }
    full.1.into_iter().map(|l| (l.text, l.changeset)).collect()
}

fn numbered(n: usize, tag: &str) -> String {
    (1..=n).map(|i| format!("{tag} line {i}\n")).collect()
}

/// A file renamed whole, exactly or with some lines dropped (similar enough
/// for `log --follow`), keeps the credit of the changesets that wrote its
/// lines under the old name; the rename itself is credited with nothing.
#[tokio::test]
async fn blame_follows_a_file_across_a_rename() {
    for drop_lines in [0usize, 3] {
        let r = Repo::new(
            Arc::new(MemoryBlobStore::new()),
            Arc::new(MemoryMetaStore::new()),
        );
        let first = numbered(10, "c1");
        let c0 = commit(&r, &[], &[("other", Some("x\n"))]).await;
        let c1 = commit(&r, &[c0], &[("src/old.rs", Some(&first))]).await;
        let second = format!("{first}c2 line a\nc2 line b\n");
        let c2 = commit(&r, &[c1], &[("src/old.rs", Some(&second))]).await;
        let mut lines: Vec<&str> = second.split_inclusive('\n').collect();
        for _ in 0..drop_lines {
            lines.remove(4);
        }
        let moved = lines.concat();
        let c3 = commit(
            &r,
            &[c2],
            &[("src/old.rs", None), ("crates/core/new.rs", Some(&moved))],
        )
        .await;
        let fourth = moved.replace("c1 line 2\n", "c4 line 2\n");
        let c4 = commit(&r, &[c3], &[("crates/core/new.rs", Some(&fourth))]).await;
        let got = credits(&r, c4, "crates/core/new.rs").await;
        let by: Vec<ChangesetId> = got.iter().map(|(_, c)| *c).collect();
        assert!(!by.contains(&c3), "dropping {drop_lines}: {got:?}");
        for (text, c) in &got {
            let want = match &text[..2] {
                "c1" => c1,
                "c2" => c2,
                "c4" => c4,
                _ => unreachable!(),
            };
            assert_eq!(*c, want, "dropping {drop_lines}: {text}");
        }
        assert_eq!(got.len(), 12 - drop_lines);
    }
}

/// A merge credits a line it took unchanged from its second parent to the
/// side branch's changeset that wrote it, a line from its first parent to
/// the main line's, and only lines it wrote itself (a conflict resolution)
/// to the merge. A file created on a side branch and merged in is credited
/// to the side branch too.
#[tokio::test]
async fn blame_credits_lines_merged_from_a_side_branch() {
    let r = Repo::new(
        Arc::new(MemoryBlobStore::new()),
        Arc::new(MemoryMetaStore::new()),
    );
    let base = commit(&r, &[], &[("f", Some("a\nb\nc\n"))]).await;
    let side = commit(
        &r,
        &[base],
        &[("f", Some("a\nside\nb\nc\n")), ("new", Some("s1\ns2\n"))],
    )
    .await;
    let side2 = commit(&r, &[side], &[("other", Some("o\n"))]).await;
    let main = commit(&r, &[base], &[("f", Some("a\nb\nc\nmain\n"))]).await;
    let merge = commit(
        &r,
        &[main, side2],
        &[
            ("f", Some("a\nside\nb\nc\nmain\n")),
            ("new", Some("s1\ns2\n")),
        ],
    )
    .await;
    let got = credits(&r, merge, "f").await;
    let want = [
        ("a", base),
        ("side", side),
        ("b", base),
        ("c", base),
        ("main", main),
    ];
    let want: Vec<(String, ChangesetId)> = want.iter().map(|(t, c)| (t.to_string(), *c)).collect();
    assert_eq!(got, want);
    let got = credits(&r, merge, "new").await;
    assert_eq!(got, [("s1".to_string(), side), ("s2".to_string(), side)]);

    // A resolution written in the merge is the merge's; the rest is not.
    let resolved = commit(
        &r,
        &[main, side2],
        &[("f", Some("a\nside\nb\nresolved\nc\nmain\n"))],
    )
    .await;
    let got = credits(&r, resolved, "f").await;
    let want = [
        ("a", base),
        ("side", side),
        ("b", base),
        ("resolved", resolved),
        ("c", base),
        ("main", main),
    ];
    let want: Vec<(String, ChangesetId)> = want.iter().map(|(t, c)| (t.to_string(), *c)).collect();
    assert_eq!(got, want);

    // Later main-line changes on top keep the side's credit, and a line the
    // side branch and the main line both wrote is the first parent's.
    let both = commit(&r, &[main], &[("f", Some("a\nb\nc\nmain\nboth\n"))]).await;
    let side3 = commit(&r, &[side2], &[("f", Some("a\nside\nb\nc\nboth\n"))]).await;
    let merge2 = commit(
        &r,
        &[both, side3],
        &[("f", Some("a\nside\nb\nc\nmain\nboth\n"))],
    )
    .await;
    let tip = commit(
        &r,
        &[merge2],
        &[("f", Some("top\na\nside\nb\nc\nmain\nboth\n"))],
    )
    .await;
    let got = credits(&r, tip, "f").await;
    let want = [
        ("top", tip),
        ("a", base),
        ("side", side),
        ("b", base),
        ("c", base),
        ("main", main),
        ("both", both),
    ];
    let want: Vec<(String, ChangesetId)> = want.iter().map(|(t, c)| (t.to_string(), *c)).collect();
    assert_eq!(got, want);
}

/// A branch that merged main and is merged back can hold the newest changer
/// of a file that is on main as it was, off main's first-parent chain: its
/// merge, which brought the file's last change over, or an edit after it
/// that it took back or that the merge back left out. The walk down main
/// must not take that changer's ancestors for main's: whatever the distances
/// between them, only changesets that changed the file are credited.
#[tokio::test]
async fn a_merged_branchs_ancestors_are_not_taken_for_the_chains() {
    let lines = |b: &str| format!("one\ntwo {b}\nthree\n");
    for before in [0usize, 1, 2, 5, 11] {
        for on_branch in 1..=20usize {
            let r = repo_in_memory();
            let fill = |at: ChangesetId, name: &'static str, n: usize| {
                let r = r.clone();
                async move {
                    let mut at = at;
                    for i in 0..n {
                        at = commit(&r, &[at], &[(name, Some(&format!("{i}\n")))]).await;
                    }
                    at
                }
            };
            let root = commit(&r, &[], &[("f", Some(&lines("old")))]).await;
            let fork = fill(root, "main", before).await;
            let changed = commit(&r, &[fork], &[("f", Some(&lines("new")))]).await;
            // A merge above the change: without one the walk goes straight
            // to the change, as every ancestor is then on the chain.
            let other = fill(changed, "other", 1).await;
            let main = fill(changed, "main", 2).await;
            let main = commit(&r, &[main, other], &[]).await;
            let branch = fill(fork, "branch", on_branch).await;
            let update = commit(&r, &[branch, main], &[("f", Some(&lines("new")))]).await;
            let quiet = fill(update, "branch", 1).await;
            let edit = commit(&r, &[update], &[("f", Some(&lines("edited")))]).await;
            let undone = commit(&r, &[edit], &[("f", Some(&lines("new")))]).await;
            let want: Vec<(String, ChangesetId)> =
                [("one", root), ("two new", changed), ("three", root)]
                    .map(|(t, c)| (t.to_string(), c))
                    .to_vec();
            for (branch, what) in [(quiet, "merge"), (edit, "edit"), (undone, "undone edit")] {
                // `f` stays what it was on main.
                let back = commit(&r, &[main, branch], &[]).await;
                for after in [0, 1, 2, 3] {
                    let tip = fill(back, "main", after).await;
                    let got = credits(&r, tip, "f").await;
                    assert_eq!(got, want, "{what}: {before} before, {on_branch} on it");
                }
            }
        }
    }
}

/// A blame an earlier version cached under the retired kind is not served.
#[tokio::test]
async fn a_blame_cached_by_an_earlier_version_is_not_served() {
    let r = repo_in_memory();
    let a = commit(&r, &[], &[("f", Some("one\n"))]).await;
    let b = commit(&r, &[a], &[("other", Some("x\n"))]).await;
    let mut old = r.blame_walk(b, &rp("f"), true, false).await.unwrap().0;
    old.1[0].changeset = b;
    let old = Bytes::from(postcard::to_stdvec(&old).unwrap());
    for at in [a, b] {
        for kind in ["blame", "blame-v2"] {
            let key = crate::blame::cache_key(at, &rp("f"));
            r.meta().put_derived(kind, &key, old.clone()).await.unwrap();
        }
    }
    assert_eq!(credits(&r, b, "f").await, [("one".to_string(), a)]);
}

/// Blame by the definition, over every changeset of a history oldest first
/// (`order`), for every file: a version the same as its first parent's has
/// its blame; otherwise its lines take the credit of the first parent's
/// version (or, for a path new there and not merged in from another parent,
/// of the file it was renamed from there) where a diff keeps them, then of each other parent's differing version in
/// order, and the rest are its own.
async fn reference_blames(
    r: &Repo,
    order: &[ChangesetId],
) -> BTreeMap<(ChangesetId, String), Vec<(ChangesetId, u32)>> {
    use leep_core::rename::RenameOptions;
    use similar::DiffTag;
    type Blames = BTreeMap<(ChangesetId, String), Vec<(ChangesetId, u32)>>;
    async fn text(r: &Repo, c: ChangesetId, p: &str) -> Option<String> {
        r.read_file(c, &rp(p))
            .await
            .unwrap()
            .map(|(_, d)| String::from_utf8(d.to_vec()).unwrap())
    }
    async fn ops(old: &str, new: &str) -> crate::blame::Ops {
        let (mut ops, _) = crate::blame::diff_versions(vec![old.to_string(), new.to_string()])
            .await
            .unwrap();
        ops.remove(0)
    }
    let mut out: Blames = BTreeMap::new();
    for &c in order {
        let parents = r.get_changeset(c).await.unwrap().parents;
        for f in r.list_files(c, "").await.unwrap() {
            let p = f.path.as_str().to_string();
            let own = text(r, c, &p).await.unwrap();
            let p1 = parents.first().copied();
            let mut base: Option<(String, Vec<(ChangesetId, u32)>)> = None;
            if let Some(p1) = p1 {
                match text(r, p1, &p).await {
                    Some(t) if t == own => {
                        let b = out[&(p1, p.clone())].clone();
                        out.insert((c, p), b);
                        continue;
                    }
                    Some(t) => base = Some((t, out[&(p1, p.clone())].clone())),
                    None => {
                        // A merge that took the file from another parent is
                        // not searched for a rename.
                        let mut merged_in = false;
                        for &pk in parents.iter().skip(1) {
                            merged_in |= text(r, pk, &p).await.is_some();
                        }
                        let found = match merged_in {
                            true => Vec::new(),
                            false => {
                                let entries = r.diff(Some(p1), c, "").await.unwrap();
                                r.detect_renames(&entries, &RenameOptions::default())
                                    .await
                                    .unwrap()
                                    .renames
                            }
                        };
                        if let Some(rn) = found.iter().find(|rn| rn.to == f.path) {
                            let from = rn.from.as_str().to_string();
                            let t = text(r, p1, &from).await.unwrap();
                            base = Some((t, out[&(p1, from)].clone()));
                        }
                    }
                }
            }
            let n = crate::blame::split_lines(&own).count();
            let mut lines: Vec<Option<(ChangesetId, u32)>> = vec![None; n];
            if let Some((t, b)) = &base {
                for (tag, old, new) in ops(t, &own).await {
                    if tag == DiffTag::Equal {
                        for (o, l) in old.zip(new) {
                            lines[l] = Some(b[o]);
                        }
                    }
                }
            }
            for &pk in parents.iter().skip(1) {
                let Some(t) = text(r, pk, &p).await else {
                    continue;
                };
                if base.as_ref().is_some_and(|(b, _)| *b == t) {
                    continue;
                }
                let b = &out[&(pk, p.clone())];
                for (tag, old, new) in ops(&t, &own).await {
                    if tag == DiffTag::Equal {
                        for (o, l) in old.zip(new) {
                            if lines[l].is_none() {
                                lines[l] = Some(b[o]);
                            }
                        }
                    }
                }
            }
            let lines = lines
                .into_iter()
                .enumerate()
                .map(|(l, x)| x.unwrap_or((c, l as u32 + 1)))
                .collect();
            out.insert((c, p), lines);
        }
    }
    out
}

/// Over random histories of edits, deletes, renames (exact and similar),
/// side branches merged back with a mix of both sides' lines, files created
/// on a side branch, and octopus merges, blame of every file at many
/// changesets is the definition's (`reference_blames`), from the reference
/// walk, from short stretches, and with blames and checkpoints cached at
/// random changesets.
#[tokio::test]
async fn blame_matches_the_definition_across_merges_and_renames() {
    let names = ["a", "b", "dir/c", "dir/sub/d", "e"];
    for seed in 1..=6u64 {
        let mut r = Repo::new(
            Arc::new(MemoryBlobStore::new()),
            Arc::new(MemoryMetaStore::new()),
        );
        // Checkpoints (ADR 0078) every one to three versions, so the cached
        // rounds below start walks and replays at many of them.
        r.blame_checkpoint_every = 1 + seed as usize % 3;
        let mut rng = Lcg(seed * 31 + 7);
        let mut tag = 0usize;
        let fresh = |rng: &mut Lcg, tag: &mut usize| -> String {
            *tag += 1;
            (0..2 + rng.below(6))
                .map(|i| format!("w{tag} {i}\n"))
                .collect()
        };
        let read = |r: Repo, c: ChangesetId, p: &'static str| async move {
            r.read_file(c, &rp(p))
                .await
                .unwrap()
                .map(|(_, d)| String::from_utf8(d.to_vec()).unwrap())
        };
        let (t0, t1) = (fresh(&mut rng, &mut tag), fresh(&mut rng, &mut tag));
        let root = commit(&r, &[], &[("a", Some(&t0)), ("dir/c", Some(&t1))]).await;
        let mut all = vec![root];
        let mut heads = vec![root];
        let (mut merges, mut renames) = (0, 0);
        for _ in 0..120 {
            let h = rng.below(heads.len());
            let at = heads[h];
            let n = names[rng.below(names.len())];
            let cur = read(r.clone(), at, n).await;
            let next = match rng.below(12) {
                0..=4 => {
                    // Edit: insert, replace or drop a line, or create.
                    let t = match &cur {
                        Some(t) => {
                            let mut lines: Vec<String> =
                                t.split_inclusive('\n').map(str::to_string).collect();
                            let i = rng.below(lines.len() + 1);
                            tag += 1;
                            match rng.below(3) {
                                0 if i < lines.len() => lines[i] = format!("x{tag}\n"),
                                1 if i < lines.len() && lines.len() > 1 => {
                                    lines.remove(i);
                                }
                                _ => lines.insert(i, format!("x{tag}\n")),
                            }
                            lines.concat()
                        }
                        None => fresh(&mut rng, &mut tag),
                    };
                    commit(&r, &[at], &[(n, Some(&t))]).await
                }
                5 if cur.is_some() => commit(&r, &[at], &[(n, None)]).await,
                5 => continue,
                6 | 7 => {
                    // Rename to a free name, exactly or with an edit.
                    let mut to = n;
                    for _ in 0..8 {
                        let o = names[rng.below(names.len())];
                        if read(r.clone(), at, o).await.is_none() {
                            to = o;
                        }
                    }
                    match &cur {
                        Some(t) if to != n => {
                            let mut t = t.clone();
                            if rng.below(2) == 0 {
                                tag += 1;
                                t.push_str(&format!("r{tag}\n"));
                            }
                            renames += 1;
                            commit(&r, &[at], &[(n, None), (to, Some(&t))]).await
                        }
                        _ => continue,
                    }
                }
                8 | 9 => {
                    // Branch off.
                    heads.push(at);
                    continue;
                }
                _ => {
                    // Merge another head (or two) into this one.
                    let others: Vec<ChangesetId> = heads
                        .iter()
                        .copied()
                        .filter(|o| *o != at)
                        .take(1 + rng.below(2))
                        .collect();
                    if others.is_empty() {
                        continue;
                    }
                    let mut parents = vec![at];
                    parents.extend(&others);
                    // Mostly a file the branches disagree on.
                    let mut n = n;
                    for o in names {
                        let differ =
                            read(r.clone(), at, o).await != read(r.clone(), others[0], o).await;
                        if differ && rng.below(3) > 0 {
                            n = o;
                        }
                    }
                    let cur = read(r.clone(), at, n).await;
                    let theirs = read(r.clone(), others[0], n).await;
                    let t: Option<String> = match (rng.below(4), &cur, &theirs) {
                        (0, _, _) => theirs.clone(),
                        (1, Some(a), Some(b)) | (2, Some(a), Some(b)) => {
                            // Ours, then their lines we lack, maybe with a
                            // line of the merge's own.
                            let mut t = a.clone();
                            for l in b.split_inclusive('\n') {
                                if !a.split_inclusive('\n').any(|x| x == l) {
                                    t.push_str(l);
                                }
                            }
                            if rng.below(2) == 0 {
                                tag += 1;
                                t.insert_str(0, &format!("m{tag}\n"));
                            }
                            Some(t)
                        }
                        _ => cur.clone(),
                    };
                    let files: Vec<(&str, Option<&str>)> = match (&t, &cur) {
                        (a, b) if a == b => Vec::new(),
                        _ => vec![(n, t.as_deref())],
                    };
                    let id = commit(&r, &parents, &files).await;
                    merges += usize::from(!files.is_empty());
                    heads.retain(|o| !others.contains(o));
                    let h = heads.iter().position(|o| *o == at).unwrap();
                    heads[h] = id;
                    all.push(id);
                    continue;
                }
            };
            heads[h] = next;
            all.push(next);
        }
        let want = reference_blames(&r, &all).await;
        let mut compared = 0;
        let check = |got: &crate::blame::CachedBlame, c: ChangesetId, p: &str| {
            let lines: Vec<(ChangesetId, u32)> =
                got.1.iter().map(|l| (l.changeset, l.origin_line)).collect();
            assert_eq!(lines, want[&(c, p.to_string())], "seed {seed}: {p} at {c}");
        };
        for (i, &c) in all.iter().enumerate() {
            if i % 3 != 0 && !heads.contains(&c) {
                continue;
            }
            for f in r.list_files(c, "").await.unwrap() {
                let p = f.path.as_str();
                let (full, _) = r.blame_walk_in(c, &f.path, None, false).await.unwrap();
                check(&full, c, p);
                for span in [1, 4] {
                    let cuts = Cuts {
                        head: span,
                        min_span: span as u64,
                        linear_jumps: true,
                    };
                    let (fast, _) = r
                        .blame_walk_in(c, &f.path, Some(cuts), false)
                        .await
                        .unwrap();
                    check(&fast, c, p);
                }
                compared += 1;
            }
        }
        assert!(compared > 25, "seed {seed} compared only {compared}");
        assert!(
            merges >= 3 && renames >= 2,
            "seed {seed}: {merges} merges changing a file, {renames} renames"
        );
        for round in 0..3 {
            r.meta()
                .delete_derived_kind(crate::blame::KIND)
                .await
                .unwrap();
            for _ in 0..3 + round * 4 {
                let at = all[rng.below(all.len())];
                for n in names {
                    let _ = r.blame(at, &rp(n)).await;
                }
            }
            for &h in &heads {
                for f in r.list_files(h, "").await.unwrap() {
                    let (got, _) = r.blame_walk(h, &f.path, true, true).await.unwrap();
                    check(&got, h, f.path.as_str());
                }
            }
        }
    }
}

/// A blame that needs more walks below merges than it may start leaves the
/// merges it did not follow their lines and is not cached, but caches the
/// complete blames at the starts of the (oldest) walks it did, so each
/// repeated request starts its walks above them and the answer becomes
/// complete, and then cached, after a few requests.
#[tokio::test]
async fn repeated_blames_past_the_walk_limit_make_progress() {
    let (r, _) = slow_repo();
    let mut text = String::from("a\n");
    let mut main = commit(&r, &[], &[("f", Some(&text)), ("g", Some("0\n"))]).await;
    for k in 0..12 {
        let mine = format!("{text}side {k}\n");
        let side = commit(&r, &[main], &[("f", Some(&mine))]).await;
        let other = commit(&r, &[main], &[("g", Some(&format!("{k}\n")))]).await;
        main = commit(&r, &[other, side], &[("f", Some(&mine))]).await;
        text = mine;
    }
    let path = rp("f");
    let (want, _) = r.blame_walk_in(main, &path, None, false).await.unwrap();
    let merges: usize = want.1.iter().filter(|l| l.text.starts_with("side")).count();
    assert_eq!(merges, 12);
    let cuts = Some(Cuts {
        head: 32,
        min_span: 32,
        linear_jumps: true,
    });
    let on_merges = |b: &crate::blame::CachedBlame| {
        let mut n = 0;
        for (got, want) in b.1.iter().zip(&want.1) {
            if got != want {
                n += 1;
            }
        }
        n
    };
    let mut left = usize::MAX;
    let mut rounds = 0;
    loop {
        rounds += 1;
        assert!(rounds <= 6, "no progress after {rounds} requests");
        let run = r.blame_run(main, &path, cuts, true, 3).await.unwrap();
        assert!(run.walks <= 3, "{} walks", run.walks);
        let stored = r
            .meta()
            .get_derived(crate::blame::KIND, &crate::blame::cache_key(main, &path))
            .await
            .unwrap();
        if run.complete {
            assert_eq!(run.blame, want);
            assert_eq!(run.cut, None);
            assert!(stored.is_some());
            break;
        }
        let cut = run.cut.as_ref().expect("an incomplete blame says where");
        assert_eq!(cut.reason, "walk_limit");
        assert!(!cut.at.is_empty() && cut.at.windows(2).all(|w| w[0] < w[1]));
        assert!(stored.is_none(), "an incomplete blame was cached");
        let wrong = on_merges(&run.blame);
        assert!(
            wrong < left,
            "request {rounds}: {wrong} lines still wrong, {left} before"
        );
        left = wrong;
    }
    assert_eq!(rounds, 4, "12 merges, 3 walks a request");
    let again = r.blame_run(main, &path, cuts, true, 3).await.unwrap();
    assert_eq!((again.walks, again.examined, again.complete), (0, 0, true));
}

/// A linear history of `len` changesets, each changing one file: `tracked`
/// files changed 6 to 25 times each at random points (each change appends
/// a line), the rest changing one of a few busy files. Returns the tip.
async fn swarm(r: &Repo, len: usize, tracked: usize, seed: u64) -> (ChangesetId, Vec<String>) {
    let mut rng = Lcg(seed);
    let names: Vec<String> = (0..tracked).map(|i| format!("src/m{i}.rs")).collect();
    let mut at: Vec<(usize, usize)> = Vec::new();
    for f in 0..tracked {
        for _ in 0..6 + rng.below(20) {
            at.push((1 + rng.below(len - 1), f));
        }
    }
    at.sort_unstable();
    let mut texts: Vec<String> = names.iter().map(|n| format!("// {n}\n")).collect();
    let first: Vec<(&str, Option<&str>)> = names
        .iter()
        .zip(&texts)
        .map(|(n, t)| (n.as_str(), Some(t.as_str())))
        .collect();
    let mut tip = commit(r, &[], &first).await;
    let mut next = at.iter().peekable();
    for i in 1..len {
        let mut f = None;
        while let Some(&&(j, g)) = next.peek() {
            if j > i {
                break;
            }
            next.next();
            f = Some(g);
        }
        tip = match f {
            Some(f) => {
                texts[f].push_str(&format!("line {i}\n"));
                commit(r, &[tip], &[(&names[f], Some(&texts[f]))]).await
            }
            None => {
                let busy = format!("busy/{}", rng.below(4));
                commit(r, &[tip], &[(&busy, Some(&format!("{i}\n")))]).await
            }
        };
    }
    (tip, names)
}

/// A blame at a head whose answer is the cached blame of the file's newest
/// changer stores it at the head, once and as the same bytes, so the next
/// blame there is a lookup.
#[tokio::test]
async fn a_blame_answered_by_a_changers_cached_blame_is_kept_at_the_head() {
    let (r, meta) = slow_repo();
    let mut text = String::new();
    let mut tip = commit(&r, &[], &[("f", Some("0\n")), ("g", Some("0\n"))]).await;
    for i in 0..5 {
        text.push_str(&format!("line {i}\n"));
        tip = commit(&r, &[tip], &[("f", Some(&text))]).await;
    }
    let latest = tip;
    for i in 0..40 {
        tip = commit(&r, &[tip], &[("g", Some(&format!("{i}\n")))]).await;
    }
    let path = rp("f");
    r.blame_walk(tip, &path, true, true).await.unwrap();
    for i in 0..40 {
        tip = commit(&r, &[tip], &[("g", Some(&format!("again {i}\n")))]).await;
    }
    crate::derived::derive::<crate::derived::HistoryTree>(&r, tip)
        .await
        .unwrap();
    let (want, _) = r.blame_walk_in(tip, &path, None, false).await.unwrap();

    let blame_at = |id: ChangesetId| {
        let meta = meta.clone();
        let key = crate::blame::cache_key(id, &path);
        async move {
            meta.inner
                .get_derived(crate::blame::KIND, &key)
                .await
                .unwrap()
        }
    };
    assert!(blame_at(tip).await.is_none());
    let puts = meta.blame_puts.load(Ordering::Relaxed);
    meta.reads.store(0, Ordering::Relaxed);
    let cold = Repo::new(r.blobs().clone(), meta.clone());
    let (got, examined) = cold.blame_walk(tip, &path, true, true).await.unwrap();
    let walked = meta.reads.load(Ordering::Relaxed);
    assert_eq!(got, want);
    assert!(
        examined > 0,
        "the newest changer's blame was found by a walk"
    );
    assert_eq!(meta.blame_puts.load(Ordering::Relaxed), puts + 1);
    assert_eq!(blame_at(tip).await, blame_at(latest).await);

    meta.reads.store(0, Ordering::Relaxed);
    let cold = Repo::new(r.blobs().clone(), meta.clone());
    let (again, examined) = cold.blame_walk(tip, &path, true, true).await.unwrap();
    let looked_up = meta.reads.load(Ordering::Relaxed);
    assert_eq!(again, want);
    assert_eq!(examined, 0);
    assert_eq!(meta.blame_puts.load(Ordering::Relaxed), puts + 1);
    assert!(
        looked_up <= walked && looked_up <= 6,
        "{looked_up} reads at the head, {walked} for the walk"
    );
}

/// Skiplists kept by queries are the stored ones, are found again without
/// a read, and stay within the cache's budget.
#[tokio::test]
async fn kept_skiplists_are_the_stored_ones_within_the_budget() {
    let (r, meta) = slow_repo();
    let mut ids = vec![commit(&r, &[], &[("f", Some("0\n"))]).await];
    for i in 0..400 {
        let p = ids[ids.len() - 1];
        ids.push(commit(&r, &[p], &[("f", Some(&format!("{i}\n")))]).await);
    }
    let small = Repo::new(r.blobs().clone(), meta.clone())
        .with_cache_budget(crate::DEFAULT_CACHE_BYTES >> 8);
    for &id in &ids {
        let stored = crate::derived::Skiplist::decode(
            &meta
                .inner
                .get_derived("skiplist", &id.0)
                .await
                .unwrap()
                .unwrap(),
        )
        .unwrap();
        assert_eq!(&small.query_skiplist(id).await.unwrap()[..], &stored[..]);
    }
    let held = small.skip_reads.held_bytes();
    assert!(held <= small.skip_reads.budget(), "{held} bytes held");
    assert!(
        small.cached_skips(ids[0]).is_none(),
        "the oldest list is evicted"
    );
    let before = meta.counts().1;
    for &id in &ids[ids.len() - 20..] {
        let kept = small.query_skiplist(id).await.unwrap();
        assert_eq!(kept, r.skiplist(id).await.unwrap());
    }
    assert_eq!(meta.counts().1, before, "kept lists are read again");
}

/// A first blame in a process that blamed other files before reads far
/// fewer skiplists than the first blame in a new one, and answers the same.
#[tokio::test]
async fn a_warm_process_reads_few_skiplists_for_a_new_blame() {
    let (r, meta) = slow_repo();
    let (tip, names) = swarm(&r, 1500, 8, 7).await;
    crate::derived::derive::<crate::derived::HistoryTree>(&r, tip)
        .await
        .unwrap();
    let server = Repo::new(r.blobs().clone(), meta.clone());
    let mut first = 0;
    for n in &names {
        let before = meta.counts().1;
        let (b, _) = server.blame_walk(tip, &rp(n), true, false).await.unwrap();
        first += meta.counts().1 - before;
        let (want, _) = r.blame_walk_in(tip, &rp(n), None, false).await.unwrap();
        assert_eq!(b, want, "{n}");
    }
    // Uncached blames again, at the same head: every list the walks step
    // down is kept.
    let mut warm = 0;
    for n in &names {
        let before = meta.counts().1;
        let (b, _) = server.blame_walk(tip, &rp(n), true, false).await.unwrap();
        warm += meta.counts().1 - before;
        let fresh = Repo::new(r.blobs().clone(), meta.clone());
        assert_eq!(
            b,
            fresh.blame_walk(tip, &rp(n), true, false).await.unwrap().0
        );
    }
    assert!(first > 40, "{first} skiplist reads cold");
    assert!(
        warm * 10 <= first,
        "{warm} skiplist reads warm, {first} cold"
    );
}

/// Metadata calls per blame on a swarm-like history (`cargo test -p
/// leep-derive blame_calls_on_a_swarm_history -- --ignored --nocapture`).
#[tokio::test]
#[ignore]
async fn blame_calls_on_a_swarm_history() {
    let (r, meta) = slow_repo();
    let (mut tip, names) = swarm(&r, 4100, 40, 11).await;
    crate::derived::derive::<crate::derived::HistoryTree>(&r, tip)
        .await
        .unwrap();
    let server = Repo::new(r.blobs().clone(), meta.clone());
    let report = |label: &str, calls: &[(usize, usize)]| {
        let mut all: Vec<usize> = calls.iter().map(|c| c.0).collect();
        all.sort_unstable();
        let skips: usize = calls.iter().map(|c| c.1).sum();
        println!(
            "{label}: calls per blame mean {:.1} median {} max {}, skiplist reads mean {:.1}",
            all.iter().sum::<usize>() as f64 / all.len() as f64,
            all[all.len() / 2],
            all[all.len() - 1],
            skips as f64 / all.len() as f64
        );
    };
    let run = |label: &'static str, tip: ChangesetId, names: &[String]| {
        let (server, meta, names) = (server.clone(), meta.clone(), names.to_vec());
        async move {
            let mut calls = Vec::new();
            for n in &names {
                let before = meta.counts();
                server.blame_walk(tip, &rp(n), true, true).await.unwrap();
                let after = meta.counts();
                calls.push((after.0 - before.0, after.1 - before.1));
            }
            report(label, &calls);
        }
    };
    run("first blames at head 1, files 0-19", tip, &names[..20]).await;
    run("first blames at head 1, files 20-39", tip, &names[20..]).await;
    for i in 0..40 {
        let f = &names[i % 4];
        let t = format!("moved {i}\n");
        tip = match i % 5 {
            0 => {
                let info = r.lookup_file(tip, &rp(f)).await.unwrap().unwrap();
                let old = r.blobs().get(&info.content).await.unwrap().unwrap();
                let new = format!("{}{t}", String::from_utf8(old.to_vec()).unwrap());
                commit(&r, &[tip], &[(f, Some(&new))]).await
            }
            _ => commit(&r, &[tip], &[("busy/0", Some(&t))]).await,
        };
    }
    crate::derived::derive::<crate::derived::HistoryTree>(&r, tip)
        .await
        .unwrap();
    run("blames at head 2 (40 lands later)", tip, &names).await;
    run("again at head 2", tip, &names).await;
}

/// A linear history in which every other changeset or so edits `hot`
/// (replacing, inserting or dropping a line), `versions` versions in all.
async fn hot_file(r: &Repo, versions: usize, seed: u64) -> ChangesetId {
    let mut rng = Lcg(seed);
    let mut lines: Vec<String> = (0..200).map(|i| format!("base {i}\n")).collect();
    let mut tip = commit(
        r,
        &[],
        &[("hot", Some(&lines.concat())), ("other", Some("0\n"))],
    )
    .await;
    for v in 1..versions {
        let i = rng.below(lines.len());
        match rng.below(3) {
            0 => lines[i] = format!("edit {v}\n"),
            2 if lines.len() > 100 => {
                lines.remove(i);
            }
            _ => lines.insert(i, format!("add {v}\n")),
        }
        if v % 3 == 0 {
            tip = commit(r, &[tip], &[("other", Some(&format!("{v}\n")))]).await;
        }
        tip = commit(r, &[tip], &[("hot", Some(&lines.concat()))]).await;
    }
    crate::derived::derive::<crate::derived::HistoryTree>(r, tip)
        .await
        .unwrap();
    tip
}

fn production_cuts() -> Option<Cuts> {
    Some(Cuts {
        head: crate::blame::HEAD_STEPS,
        min_span: crate::blame::MIN_STRETCH_SPAN,
        linear_jumps: true,
    })
}

/// A long blame leaves checkpoints as it replays (ADR 0078). Cut short, the
/// next blame, in a new process, walks and replays only the versions above
/// the newest one and answers the same; uninterrupted, a blame writes about
/// one checkpoint per spacing of versions.
#[tokio::test]
async fn an_interrupted_blame_resumes_from_its_checkpoints() {
    const VERSIONS: usize = 600;
    const EVERY: usize = 64;
    let (mut r, meta) = slow_repo();
    r.blame_checkpoint_every = EVERY;
    let tip = hot_file(&r, VERSIONS, 5).await;
    let path = rp("hot");
    let (want, _) = r.blame_walk_in(tip, &path, None, false).await.unwrap();
    let process = || {
        let mut p = Repo::new(r.blobs().clone(), meta.clone());
        p.blame_checkpoint_every = EVERY;
        p
    };
    let run = |p: Repo| {
        let path = path.clone();
        async move {
            p.blame_run(
                tip,
                &path,
                production_cuts(),
                true,
                crate::blame_follow::FOLLOW_WALKS,
            )
            .await
        }
    };

    // Cut short at its fourth checkpoint, as by a dropped request.
    meta.stall_at_blame_put.store(4, Ordering::Relaxed);
    tokio::select! {
        _ = run(process()) => panic!("the stalled blame finished"),
        _ = meta.stalled.notified() => {}
    }
    meta.stall_at_blame_put.store(0, Ordering::Relaxed);
    assert_eq!(meta.blame_puts.load(Ordering::Relaxed), 4);
    let at_tip = meta
        .inner
        .get_derived(crate::blame::KIND, &crate::blame::cache_key(tip, &path))
        .await
        .unwrap();
    assert!(at_tip.is_none(), "the cut blame cached its answer");

    meta.reads.store(0, Ordering::Relaxed);
    let resumed = run(process()).await.unwrap();
    let resumed_reads = meta.reads.load(Ordering::Relaxed);
    assert_eq!(resumed.blame, want);
    assert!(
        resumed.replayed <= VERSIONS - 4 * EVERY,
        "{} versions replayed after 4 checkpoints",
        resumed.replayed
    );

    // From nothing: every version, and a checkpoint per spacing.
    meta.inner
        .delete_derived_kind(crate::blame::KIND)
        .await
        .unwrap();
    meta.reads.store(0, Ordering::Relaxed);
    let scratch = run(process()).await.unwrap();
    let scratch_reads = meta.reads.load(Ordering::Relaxed);
    assert_eq!(scratch.blame, want);
    assert_eq!(scratch.replayed, VERSIONS);
    assert_eq!(scratch.checkpoints, (VERSIONS - 1) / EVERY);
    assert!(
        resumed_reads < scratch_reads,
        "{resumed_reads} reads resumed, {scratch_reads} from nothing"
    );

    // Uncheckpointed, the same answer and no rows but the blame's own.
    meta.inner
        .delete_derived_kind(crate::blame::KIND)
        .await
        .unwrap();
    let puts = meta.blame_puts.load(Ordering::Relaxed);
    let mut none = process();
    none.blame_checkpoint_every = 0;
    let plain = run(none).await.unwrap();
    assert_eq!((plain.blame, plain.checkpoints), (want, 0));
    assert_eq!(meta.blame_puts.load(Ordering::Relaxed), puts + 2);
}

/// Waits up to a minute for `cond`.
async fn until(what: &str, cond: impl Fn() -> bool) {
    let deadline = std::time::Instant::now() + Duration::from_secs(60);
    while !cond() {
        assert!(std::time::Instant::now() < deadline, "{what}");
        tokio::time::sleep(Duration::from_millis(5)).await;
    }
}

/// Concurrent requests for one blame share one computation, which goes on
/// after the request that started it is dropped, keeps that request's hold
/// to its end, and caches its answer (ADR 0078). With every detached slot
/// taken, a blame runs inline and ends with its caller.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn concurrent_blames_share_one_computation_that_outlives_its_callers() {
    let (r, meta) = slow_repo();
    let tip = hot_file(&r, 300, 9).await;
    let path = rp("hot");
    let (want, _) = r.blame_walk_in(tip, &path, None, false).await.unwrap();
    let mut server = Repo::new(r.blobs().clone(), meta.clone());
    server.blame_checkpoint_every = 0;
    server.blame_flights = Arc::new(crate::blame_flight::BlameFlights::new(1));
    let puts = meta.blame_puts.load(Ordering::Relaxed);

    meta.close_gate();
    let hold = Arc::new(());
    let first = {
        let (s, p, h) = (server.clone(), path.clone(), hold.clone());
        tokio::spawn(async move { s.blame_held(tip, &p, Some(Box::new(h))).await })
    };
    tokio::time::timeout(Duration::from_secs(10), meta.entered.notified())
        .await
        .expect("the blame reads");
    let joiners: Vec<_> = (0..7)
        .map(|_| {
            let (s, p) = (server.clone(), path.clone());
            tokio::spawn(async move { s.blame(tip, &p).await })
        })
        .collect();
    until("seven requests join", || server.blame_flights.joins() == 7).await;
    assert_eq!(server.blame_flights.running(), 1);
    first.abort();
    assert!(first.await.unwrap_err().is_cancelled());

    // The one slot is taken: a blame of another file runs inline, and its
    // caller's going away ends it.
    let other = rp("other");
    let inline = {
        let (s, p) = (server.clone(), other.clone());
        tokio::spawn(async move { s.blame(tip, &p).await })
    };
    // It has started once it reads: the flight is held at the gate, so no
    // other read can.
    tokio::time::timeout(Duration::from_secs(60), meta.entered.notified())
        .await
        .expect("the inline blame reads");
    until("one flight runs", || server.blame_flights.running() == 1).await;
    inline.abort();
    let _ = inline.await;

    meta.open_gate();
    for j in joiners {
        assert_eq!(j.await.unwrap().unwrap().lines, want.1);
    }
    until("the blame lets its hold go", || {
        Arc::strong_count(&hold) == 1
    })
    .await;
    until("the flight ends", || server.blame_flights.running() == 0).await;
    assert_eq!(
        meta.blame_puts.load(Ordering::Relaxed),
        puts + 2,
        "one computation cached its answer"
    );
    let stored = |id: ChangesetId, p: RepoPath| {
        let meta = meta.clone();
        async move {
            meta.inner
                .get_derived(crate::blame::KIND, &crate::blame::cache_key(id, &p))
                .await
                .unwrap()
        }
    };
    assert!(stored(tip, path.clone()).await.is_some());
    assert!(
        stored(tip, other.clone()).await.is_none(),
        "the inline blame ended with its caller"
    );

    // Alone and dropped at once, a detached blame still finishes and
    // caches its answer.
    meta.close_gate();
    let dropped = {
        let (s, p) = (server.clone(), other.clone());
        tokio::spawn(async move { s.blame(tip, &p).await })
    };
    until("the blame starts", || server.blame_flights.running() == 1).await;
    dropped.abort();
    let _ = dropped.await;
    meta.open_gate();
    until("the flight ends", || server.blame_flights.running() == 0).await;
    assert!(stored(tip, other.clone()).await.is_some());
    assert_eq!(server.blame(tip, &other).await.unwrap().lines.len(), 1);
}

/// One pass of the index warmers, then one of the blame warmer, as a
/// server runs them: the blame warmer reads the index only where it is
/// derived.
async fn warm_pass(
    w: &mut crate::warm::Warmer,
    b: &mut crate::blame_warm::BlameWarmer,
) -> crate::blame_warm::BlameWarmReport {
    w.pass().await.unwrap();
    b.pass().await.unwrap()
}

/// A pass budget a stalled test machine cannot spend: the tests that
/// expect one pass to do everything are not about the budget.
const UNHURRIED: Duration = Duration::from_secs(3600);

fn warmers(r: &Repo) -> (crate::warm::Warmer, crate::blame_warm::BlameWarmer) {
    (
        crate::warm::Warmer::new(r.clone(), false),
        crate::blame_warm::BlameWarmer::new(r.clone()).with_pass_budget(UNHURRIED),
    )
}

/// Blames the warmer extended (ADR 0083) are byte for byte the blames a
/// cold request computes, over random histories of one ref with edits,
/// creations, deletes, renames, binary versions and merged side branches,
/// warmed a few lands at a time, with occasional request blames seeding
/// the tracked files as clients would.
#[tokio::test]
async fn warm_extended_blames_match_cold_blames() {
    use crate::blame::{cache_key, KIND};
    let names = ["a", "b", "dir/c", "dir/sub/d", "e"];
    let mut total_extended = 0;
    for seed in 1..=4u64 {
        let r = Repo::new(
            Arc::new(MemoryBlobStore::new()),
            Arc::new(MemoryMetaStore::new()),
        );
        let mut rng = Lcg(seed * 17 + 3);
        let mut tag = 0usize;
        let read = |r: Repo, c: ChangesetId, p: &'static str| async move {
            r.read_file(c, &rp(p))
                .await
                .unwrap()
                .map(|(_, d)| d.to_vec())
        };
        let edit = |rng: &mut Lcg, tag: &mut usize, cur: Option<Vec<u8>>| -> Vec<u8> {
            *tag += 1;
            let t = cur
                .and_then(|c| String::from_utf8(c).ok())
                .unwrap_or_default();
            let mut lines: Vec<String> = t.split_inclusive('\n').map(str::to_string).collect();
            let i = rng.below(lines.len() + 1);
            match rng.below(4) {
                0 if i < lines.len() => lines[i] = format!("x{tag}\n"),
                1 if i < lines.len() && lines.len() > 1 => {
                    lines.remove(i);
                }
                // A last line without its newline, or with a `\r`.
                2 if i == lines.len() => lines.push(format!("x{tag}\r\ny{tag}")),
                _ => lines.insert(i, format!("x{tag}\n")),
            }
            lines.concat().into_bytes()
        };
        let root = commit(&r, &[], &[("a", Some("a0\n")), ("b", Some("b0\n"))]).await;
        r.meta().cas_ref("main", None, Some(root)).await.unwrap();
        let (mut w, mut b) = warmers(&r);
        warm_pass(&mut w, &mut b).await;
        let mut head = root;
        let mut mains = vec![root];
        let mut all = vec![root];
        let mut side: Option<ChangesetId> = None;
        let (mut merges, mut renames) = (0, 0);
        for step in 0..150 {
            let n = names[rng.below(names.len())];
            let next = match rng.below(14) {
                0..=5 | 12 => {
                    // A land touching one to three files.
                    let mut files: Vec<(&str, Vec<u8>)> = Vec::new();
                    for k in 0..1 + rng.below(3) {
                        let n = if k == 0 {
                            n
                        } else {
                            names[rng.below(names.len())]
                        };
                        if files.iter().any(|(f, _)| *f == n) {
                            continue;
                        }
                        let cur = read(r.clone(), head, n).await;
                        files.push((n, edit(&mut rng, &mut tag, cur)));
                    }
                    let files: Vec<(&str, Option<&[u8]>)> =
                        files.iter().map(|(f, t)| (*f, Some(&t[..]))).collect();
                    commit_bytes(&r, &[head], &files).await
                }
                6 if read(r.clone(), head, n).await.is_some() => {
                    commit(&r, &[head], &[(n, None)]).await
                }
                7 => {
                    // A binary version, which blame refuses.
                    commit_bytes(&r, &[head], &[(n, Some(&[0xff, 0xfe, b'\n'][..]))]).await
                }
                8 | 9 => {
                    let Some(cur) = read(r.clone(), head, n).await else {
                        continue;
                    };
                    // To a free name, or out of the tracked set.
                    let mut to = format!("old/{tag}");
                    tag += 1;
                    for o in names {
                        if read(r.clone(), head, o).await.is_none() && rng.below(2) == 0 {
                            to = o.to_string();
                        }
                    }
                    renames += 1;
                    commit_bytes(&r, &[head], &[(n, None), (&to, Some(&cur[..]))]).await
                }
                10 | 11 => {
                    // Work on a side branch, merged later.
                    let base = side.unwrap_or(head);
                    let cur = read(r.clone(), base, n).await;
                    let t = edit(&mut rng, &mut tag, cur);
                    let s = commit_bytes(&r, &[base], &[(n, Some(&t[..]))]).await;
                    all.push(s);
                    side = Some(s);
                    continue;
                }
                _ => {
                    let Some(s) = side.take() else {
                        continue;
                    };
                    // Theirs, ours, or both for one file they disagree on.
                    let mut files: Vec<(&str, Option<Vec<u8>>)> = Vec::new();
                    for o in names {
                        let (ours, theirs) =
                            (read(r.clone(), head, o).await, read(r.clone(), s, o).await);
                        if ours == theirs || !files.is_empty() {
                            continue;
                        }
                        let t = match (rng.below(3), &ours, &theirs) {
                            (0, _, _) => theirs.clone(),
                            (1, Some(a), Some(b)) => Some([&a[..], &b[..]].concat()),
                            _ => continue,
                        };
                        files.push((o, t));
                    }
                    merges += 1;
                    let files: Vec<(&str, Option<&[u8]>)> =
                        files.iter().map(|(f, t)| (*f, t.as_deref())).collect();
                    commit_bytes(&r, &[head, s], &files).await
                }
            };
            r.meta()
                .cas_ref("main", Some(head), Some(next))
                .await
                .unwrap();
            head = next;
            mains.push(next);
            all.push(next);
            if rng.below(3) == 0 {
                let _ = r.blame(head, &rp(names[rng.below(names.len())])).await;
            }
            if step % 3 == 0 {
                warm_pass(&mut w, &mut b).await;
            }
        }
        warm_pass(&mut w, &mut b).await;
        assert!(
            merges >= 3 && renames >= 2,
            "seed {seed}: {merges} merges, {renames} renames"
        );

        // Lands whose files' blames are cached there: blamed before, since
        // the last merge, rename or binary version of the file.
        let mut warm = 0;
        for &c in &mains {
            let cs = r.get_changeset(c).await.unwrap();
            for (p, ch) in &cs.changes {
                if matches!(ch, FileChange::Modify { .. }) {
                    let row = r.meta().get_derived(KIND, &cache_key(c, p)).await.unwrap();
                    warm += usize::from(row.is_some());
                }
            }
        }
        assert!(warm >= 10, "seed {seed}: {warm} warm");

        // Every blame cached, by the warmer or a request, is the cold one,
        // and so is every request answered from them.
        let mut extended = 0;
        for &c in &all {
            for f in r.list_files(c, "").await.unwrap() {
                let cold = r.blame_walk_in(c, &f.path, None, false).await;
                let row = r
                    .meta()
                    .get_derived(KIND, &cache_key(c, &f.path))
                    .await
                    .unwrap();
                let answer = r.blame_walk(c, &f.path, true, true).await;
                match (cold, answer) {
                    (Ok((cold, _)), Ok((answer, _))) => {
                        let bytes = postcard::to_stdvec(&cold).unwrap();
                        if let Some(row) = row {
                            assert_eq!(
                                &row[..],
                                &bytes[..],
                                "seed {seed}: row of {} at {c}",
                                f.path
                            );
                            extended += 1;
                        }
                        assert_eq!(answer, cold, "seed {seed}: {} at {c}", f.path);
                    }
                    (Err(Error::Invalid(_)), Err(Error::Invalid(_))) => {
                        assert!(row.is_none());
                    }
                    (a, b) => panic!("seed {seed}: {} at {c}: {a:?} vs {b:?}", f.path),
                }
            }
        }
        assert!(extended >= warm, "seed {seed}: {extended} rows compared");
        total_extended += extended;
    }
    assert!(total_extended >= 100, "{total_extended} rows compared");
}

/// A tracked hot file's blame is extended at every land, so a request at
/// the head is a few reads; files nobody blamed cost the warmer no blame
/// reads. A merge that changes the file breaks its chain: the warmer stops
/// on that ref without reading, until a request blames it again.
#[tokio::test]
async fn the_warmer_extends_a_tracked_file_land_by_land() {
    use crate::blame::{cache_key, KIND};
    let (r, meta) = slow_repo();
    let path = rp("hot");
    let mut text = String::from("0\n");
    let root = commit(&r, &[], &[("hot", Some(&text)), ("cold", Some("c\n"))]).await;
    r.meta().cas_ref("main", None, Some(root)).await.unwrap();
    let (mut w, mut b) = warmers(&r);
    warm_pass(&mut w, &mut b).await;
    let cached = |c: ChangesetId| {
        let r = r.clone();
        let path = path.clone();
        async move {
            r.meta()
                .get_derived(KIND, &cache_key(c, &path))
                .await
                .unwrap()
                .is_some()
        }
    };
    let land = |head: ChangesetId, files: Vec<(String, String)>| {
        let r = r.clone();
        async move {
            let files: Vec<(&str, Option<&str>)> = files
                .iter()
                .map(|(p, t)| (p.as_str(), Some(t.as_str())))
                .collect();
            let next = commit(&r, &[head], &files).await;
            r.meta()
                .cas_ref("main", Some(head), Some(next))
                .await
                .unwrap();
            next
        }
    };
    // Nobody blamed it yet: lands cost no blame reads.
    let mut head = root;
    for k in 1..=8 {
        text.push_str(&format!("{k}\n"));
        head = land(head, vec![("hot".into(), text.clone())]).await;
    }
    let before = meta.blame_reads.load(Ordering::Relaxed);
    let report = warm_pass(&mut w, &mut b).await;
    assert_eq!(report.written + report.missed, 0);
    assert_eq!(meta.blame_reads.load(Ordering::Relaxed), before);
    assert!(!cached(head).await);

    r.blame(head, &path).await.unwrap();
    let mut changers = Vec::new();
    for k in 9..=48 {
        text.push_str(&format!("{k}\n"));
        head = land(head, vec![("hot".into(), text.clone())]).await;
        changers.push(head);
        if k % 4 == 0 {
            // Several lands in one pass, still in order.
            warm_pass(&mut w, &mut b).await;
        }
    }
    for &c in &changers {
        assert!(cached(c).await);
    }
    // Lands of another file, then a request at the head: the newest
    // changer's row in a few reads, with nothing examined.
    for k in 0..3 {
        head = land(head, vec![("cold".into(), format!("{k}\n"))]).await;
    }
    warm_pass(&mut w, &mut b).await;
    let before = meta.reads.load(Ordering::Relaxed);
    let (got, examined) = r.blame_walk(head, &path, true, true).await.unwrap();
    let reads = meta.reads.load(Ordering::Relaxed) - before;
    assert_eq!(examined, 1);
    assert!(reads <= 12, "{reads} reads for a warm blame");
    assert_eq!(
        got,
        r.blame_walk_in(head, &path, None, false).await.unwrap().0
    );

    // A merge that changes the file: not extended, and neither is the
    // next change, whose blame would follow the merged branch.
    let s = commit(&r, &[head], &[("hot", Some(&format!("side\n{text}")))]).await;
    text = format!("side\n{text}merged\n");
    let m = commit(&r, &[head, s], &[("hot", Some(&text))]).await;
    r.meta().cas_ref("main", Some(head), Some(m)).await.unwrap();
    head = m;
    text.push_str("after\n");
    head = land(head, vec![("hot".into(), text.clone())]).await;
    let report = warm_pass(&mut w, &mut b).await;
    assert_eq!(report.written, 0);
    assert!(!cached(m).await && !cached(head).await);
    // Cold on this ref now: the next land costs no blame read.
    text.push_str("again\n");
    head = land(head, vec![("hot".into(), text.clone())]).await;
    w.pass().await.unwrap();
    let before = meta.blame_reads.load(Ordering::Relaxed);
    let report = b.pass().await.unwrap();
    assert_eq!((report.written, report.missed), (0, 0));
    assert_eq!(meta.blame_reads.load(Ordering::Relaxed), before);
    // A request caches through the merge and tracks the file again; the
    // warmer extends from there.
    r.blame(head, &path).await.unwrap();
    text.push_str("later\n");
    head = land(head, vec![("hot".into(), text.clone())]).await;
    let report = warm_pass(&mut w, &mut b).await;
    assert_eq!(report.written, 1);
    assert!(cached(head).await);
    let (row, _) = r.blame_walk_in(head, &path, None, false).await.unwrap();
    let stored = r
        .meta()
        .get_derived(KIND, &cache_key(head, &path))
        .await
        .unwrap()
        .unwrap();
    assert_eq!(&stored[..], &postcard::to_stdvec(&row).unwrap()[..]);
}

/// The warmer takes the gate's permit before working and does nothing
/// while the gate refuses: the lands wait for a pass it admits, which
/// catches up in order.
#[tokio::test]
async fn the_blame_warmer_waits_for_its_gate() {
    use std::sync::atomic::AtomicBool;
    let r = Repo::new(
        Arc::new(MemoryBlobStore::new()),
        Arc::new(MemoryMetaStore::new()),
    );
    let path = rp("f");
    let mut text = String::from("0\n");
    let mut head = commit(&r, &[], &[("f", Some(&text))]).await;
    r.meta().cas_ref("main", None, Some(head)).await.unwrap();
    let open = Arc::new(AtomicBool::new(false));
    let taken = Arc::new(AtomicUsize::new(0));
    let gate: crate::blame_warm::WarmGate = {
        let (open, taken) = (open.clone(), taken.clone());
        Arc::new(move || {
            open.load(Ordering::Relaxed).then(|| {
                taken.fetch_add(1, Ordering::Relaxed);
                Box::new(()) as crate::BlameHold
            })
        })
    };
    let mut w = crate::warm::Warmer::new(r.clone(), false);
    let mut b = crate::blame_warm::BlameWarmer::new(r.clone())
        .with_gate(gate)
        .with_pass_budget(UNHURRIED);
    warm_pass(&mut w, &mut b).await;
    r.blame(head, &path).await.unwrap();
    for k in 1..=5 {
        text.push_str(&format!("{k}\n"));
        let next = commit(&r, &[head], &[("f", Some(&text))]).await;
        r.meta()
            .cas_ref("main", Some(head), Some(next))
            .await
            .unwrap();
        head = next;
    }
    let report = warm_pass(&mut w, &mut b).await;
    assert!(report.shed);
    assert_eq!(report.written, 0);
    open.store(true, Ordering::Relaxed);
    let report = warm_pass(&mut w, &mut b).await;
    assert_eq!((report.shed, report.written), (false, 5));
    assert_eq!(taken.load(Ordering::Relaxed), 1);
    // Nothing new: no permit taken.
    warm_pass(&mut w, &mut b).await;
    assert_eq!(taken.load(Ordering::Relaxed), 1);
}

/// A pass stops once its budget is spent and leaves the rest to the next:
/// with none, it extends nothing and the ref stays where it was; the next
/// pass with time extends every land, each from the one before.
#[tokio::test]
async fn a_blame_warmer_pass_out_of_budget_leaves_the_rest_to_the_next() {
    use crate::blame::{cache_key, KIND};
    let r = Repo::new(
        Arc::new(MemoryBlobStore::new()),
        Arc::new(MemoryMetaStore::new()),
    );
    let path = rp("f");
    let mut text = String::from("0\n");
    let mut head = commit(&r, &[], &[("f", Some(&text))]).await;
    r.meta().cas_ref("main", None, Some(head)).await.unwrap();
    let mut w = crate::warm::Warmer::new(r.clone(), false);
    let mut b = crate::blame_warm::BlameWarmer::new(r.clone()).with_pass_budget(Duration::ZERO);
    warm_pass(&mut w, &mut b).await;
    r.blame(head, &path).await.unwrap();
    let mut lands = Vec::new();
    for k in 1..=5 {
        text.push_str(&format!("{k}\n"));
        let next = commit(&r, &[head], &[("f", Some(&text))]).await;
        r.meta()
            .cas_ref("main", Some(head), Some(next))
            .await
            .unwrap();
        lands.push(next);
        head = next;
    }
    let cached = |c: ChangesetId| {
        let (r, path) = (r.clone(), path.clone());
        async move {
            r.meta()
                .get_derived(KIND, &cache_key(c, &path))
                .await
                .unwrap()
                .is_some()
        }
    };
    for _ in 0..2 {
        let report = warm_pass(&mut w, &mut b).await;
        assert_eq!((report.changesets, report.written), (0, 0));
    }
    for &c in &lands {
        assert!(!cached(c).await);
    }
    let mut b = b.with_pass_budget(UNHURRIED);
    let report = warm_pass(&mut w, &mut b).await;
    assert_eq!((report.changesets, report.written), (5, 5));
    for &c in &lands {
        assert!(cached(c).await);
    }
    // Each line is credited to the land that wrote it.
    let blame = r.blame(head, &path).await.unwrap();
    let by: Vec<ChangesetId> = blame.lines.iter().map(|l| l.changeset).collect();
    assert_eq!(by[1..], lands[..]);
}

/// The tracked set is bounded, forgets the least recently blamed first,
/// and forgets files nobody blamed for a while; a blame warms a file again
/// on every ref.
#[test]
fn the_tracked_files_are_bounded_and_expire() {
    use crate::blame_warm::BlameTracker;
    let t = BlameTracker::new(2, Duration::from_secs(3600));
    t.track(&rp("a"));
    t.track(&rp("b"));
    t.track(&rp("c"));
    assert_eq!(t.len(), 2);
    assert!(!t.wants_for_tests(&rp("a"), "main"));
    assert!(t.wants_for_tests(&rp("c"), "main"));
    t.cool_for_tests(&rp("c"), "main");
    assert!(!t.wants_for_tests(&rp("c"), "main"));
    assert!(t.wants_for_tests(&rp("c"), "review/x"));
    t.track(&rp("c"));
    assert!(t.wants_for_tests(&rp("c"), "main"));
    let off = BlameTracker::new(0, Duration::from_secs(3600));
    off.track(&rp("a"));
    assert_eq!(off.len(), 0);
    let brief = BlameTracker::new(4, Duration::ZERO);
    brief.track(&rp("a"));
    assert!(!brief.wants_for_tests(&rp("a"), "main"));
    assert!(!brief.any_for_tests());
    assert_eq!(brief.len(), 0);
}

/// Limits that cut a replay into windows of a few versions and keep no
/// merge's version between them, so every fold reads its merge again; and
/// limits in between. The answers must not depend on them.
fn replay_limits() -> [crate::blame_follow::ReplayLimits; 3] {
    use crate::blame_follow::ReplayLimits;
    [
        ReplayLimits::default(),
        ReplayLimits {
            versions: 3,
            bytes: 64,
            texts: 0,
        },
        ReplayLimits {
            versions: 5,
            bytes: 1 << 20,
            texts: 200,
        },
    ]
}

async fn text_at(r: &Repo, c: ChangesetId, p: &str) -> Option<String> {
    r.read_file(c, &rp(p))
        .await
        .unwrap()
        .map(|(_, d)| String::from_utf8(d.to_vec()).unwrap())
}

/// `a`, then each of `more`'s lines that `a` lacks, in order.
fn union(a: &str, more: &[&str]) -> String {
    let mut t = a.to_string();
    for b in more {
        for l in b.split_inclusive('\n') {
            if !t.split_inclusive('\n').any(|x| x == l) {
                t.push_str(l);
            }
        }
    }
    t
}

/// Merges of 2 to 64 other parents, whose branches have random lengths so
/// they are replayed out of parent order, several of which add the same
/// line in changesets of their own (the lowest-numbered parent keeping a
/// line must win), some with the same version as another, some renamed
/// on the way; and 10 branches merged one at a time. Blame of every
/// version is the definition's (`reference_blames`), with every replay
/// limit, walked fresh and with the sides' blames cached.
#[tokio::test]
async fn many_sided_merges_match_the_definition() {
    for seed in 1..=6u64 {
        let r = Repo::new(
            Arc::new(MemoryBlobStore::new()),
            Arc::new(MemoryMetaStore::new()),
        );
        let mut rng = Lcg(seed * 97 + 3);
        let mut tag = 0usize;
        let mut fresh = |n: usize| -> String {
            (0..n)
                .map(|_| {
                    tag += 1;
                    format!("l{tag}\n")
                })
                .collect()
        };
        let root = commit(&r, &[], &[("f", Some(&fresh(6)))]).await;
        let mut all = vec![root];
        // Changesets that have `f`, to branch from.
        let mut with_f = vec![root];
        let mut main = root;
        let mut side_tips = Vec::new();
        for round in 0..3 {
            let k = 2 + rng.below(if seed % 2 == 0 { 63 } else { 12 });
            let mut sides: Vec<(ChangesetId, String)> = Vec::new();
            for s in 0..k {
                let from = match rng.below(3) {
                    0 => root,
                    1 => main,
                    _ => with_f[rng.below(with_f.len())],
                };
                let mut at = from;
                let mut t = text_at(&r, at, "f").await.unwrap();
                for step in 0..1 + rng.below(5) {
                    let mut lines: Vec<String> =
                        t.split_inclusive('\n').map(str::to_string).collect();
                    if step == 0 && rng.below(3) == 0 {
                        // The same line, added by several sides.
                        lines.insert(0, format!("dup{round}\n"));
                    } else {
                        let i = rng.below(lines.len() + 1);
                        lines.insert(i, fresh(1));
                    }
                    t = lines.concat();
                    at = if rng.below(8) == 0 {
                        // Away and back under another name.
                        let away = commit(&r, &[at], &[("f", None), ("g", Some(&t))]).await;
                        all.push(away);
                        t.push_str(&fresh(1));
                        commit(&r, &[away], &[("g", None), ("f", Some(&t))]).await
                    } else {
                        commit(&r, &[at], &[("f", Some(&t))]).await
                    };
                    all.push(at);
                    with_f.push(at);
                }
                if s > 0 && rng.below(6) == 0 {
                    // The same version as an earlier side.
                    t = sides[rng.below(s)].1.clone();
                    at = commit(&r, &[at], &[("f", Some(&t))]).await;
                    all.push(at);
                    with_f.push(at);
                }
                sides.push((at, t));
            }
            // Parent order unrelated to the branches' lengths.
            for i in (1..sides.len()).rev() {
                sides.swap(i, rng.below(i + 1));
            }
            let ours = text_at(&r, main, "f").await.unwrap();
            let theirs: Vec<&str> = sides.iter().map(|(_, t)| t.as_str()).collect();
            let mut merged = union(&ours, &theirs);
            if rng.below(2) == 0 {
                merged.insert_str(0, &fresh(1));
            }
            let mut parents = vec![main];
            parents.extend(sides.iter().map(|(c, _)| *c));
            main = commit(&r, &parents, &[("f", Some(&merged))]).await;
            all.push(main);
            side_tips.extend(sides.iter().map(|(c, _)| *c));
            let t = format!("{}{merged}", fresh(1));
            main = commit(&r, &[main], &[("f", Some(&t))]).await;
            all.push(main);
        }
        // Branches forked together and merged one at a time.
        let fork = main;
        let mut tips = Vec::new();
        for _ in 0..10 {
            let mut at = fork;
            let mut t = text_at(&r, at, "f").await.unwrap();
            for _ in 0..1 + rng.below(3) {
                t = format!("{t}{}", fresh(1));
                at = commit(&r, &[at], &[("f", Some(&t))]).await;
                all.push(at);
            }
            tips.push((at, t));
        }
        for (tip, t) in &tips {
            let ours = text_at(&r, main, "f").await.unwrap();
            let merged = union(&ours, &[t]);
            main = commit(&r, &[main, *tip], &[("f", Some(&merged))]).await;
            all.push(main);
        }
        let want = reference_blames(&r, &all).await;
        let p = rp("f");
        let mut asked: Vec<ChangesetId> = Vec::new();
        for &c in &all {
            if r.get_changeset(c).await.unwrap().parents.len() > 1 || c == main {
                asked.push(c);
            }
        }
        for limits in replay_limits() {
            let mut lr = r.clone();
            lr.blame_replay = limits;
            for &c in &asked {
                let (got, _) = lr.blame_walk_in(c, &p, None, false).await.unwrap();
                let lines: Vec<(ChangesetId, u32)> =
                    got.1.iter().map(|l| (l.changeset, l.origin_line)).collect();
                assert_eq!(
                    lines,
                    want[&(c, "f".to_string())],
                    "seed {seed}, {limits:?}, at {c}"
                );
            }
            // With the sides' blames cached, they are replayed as cached
            // versions and folded the same way.
            lr.meta()
                .delete_derived_kind(crate::blame::KIND)
                .await
                .unwrap();
            for &s in side_tips.iter().step_by(2) {
                let _ = lr.blame(s, &p).await.unwrap();
            }
            for &c in &asked {
                let (got, _) = lr.blame_walk(c, &p, true, true).await.unwrap();
                let lines: Vec<(ChangesetId, u32)> =
                    got.1.iter().map(|l| (l.changeset, l.origin_line)).collect();
                assert_eq!(
                    lines,
                    want[&(c, "f".to_string())],
                    "seed {seed}, {limits:?}, cached, at {c}"
                );
            }
            lr.meta()
                .delete_derived_kind(crate::blame::KIND)
                .await
                .unwrap();
        }
    }
}

/// Two other parents keep the same line, each from a changeset of its own:
/// the lower-numbered one's credit wins, whichever is replayed first.
#[tokio::test]
async fn the_lowest_numbered_parent_wins_whatever_the_replay_order() {
    let r = repo_in_memory();
    let base = commit(&r, &[], &[("f", Some("a\n"))]).await;
    // `long` adds x at its third changeset, `short` at its first, so
    // `short` is replayed first.
    let l1 = commit(&r, &[base], &[("f", Some("a\nl1\n"))]).await;
    let l2 = commit(&r, &[l1], &[("f", Some("a\nl1\nl2\n"))]).await;
    let long = commit(&r, &[l2], &[("f", Some("a\nl1\nl2\nx\n"))]).await;
    let short = commit(&r, &[base], &[("f", Some("a\nx\n"))]).await;
    for (parents, x_from) in [([base, long, short], long), ([base, short, long], short)] {
        let m = commit(&r, &parents, &[("f", Some("a\nx\n"))]).await;
        for limits in replay_limits() {
            let mut lr = r.clone();
            lr.blame_replay = limits;
            let (got, _) = lr.blame_walk_in(m, &rp("f"), None, false).await.unwrap();
            let lines: Vec<(ChangesetId, u32)> =
                got.1.iter().map(|l| (l.changeset, l.origin_line)).collect();
            let x_line = if x_from == long { 4 } else { 2 };
            assert_eq!(lines, [(base, 1), (x_from, x_line)], "{limits:?}");
        }
    }
}

/// A side that is not UTF-8 is not followed: the merge keeps its lines,
/// and the other sides are folded in as before.
#[tokio::test]
async fn a_side_that_is_not_text_is_not_followed() {
    let r = repo_in_memory();
    let base = commit(&r, &[], &[("f", Some("a\nb\n"))]).await;
    let binary = commit_bytes(&r, &[base], &[("f", Some(&b"a\n\xff\xfe\n"[..]))]).await;
    let text = commit(&r, &[base], &[("f", Some("a\nb\nc\n"))]).await;
    let m = commit(&r, &[base, binary, text], &[("f", Some("a\nb\nc\nd\n"))]).await;
    for limits in replay_limits() {
        let mut lr = r.clone();
        lr.blame_replay = limits;
        let (got, _) = lr.blame_walk_in(m, &rp("f"), None, false).await.unwrap();
        let lines: Vec<(ChangesetId, u32)> =
            got.1.iter().map(|l| (l.changeset, l.origin_line)).collect();
        assert_eq!(
            lines,
            [(base, 1), (base, 2), (text, 3), (m, 4)],
            "{limits:?}"
        );
    }
}

/// The blame of `path` at each of `ats` is the reference walk's, with
/// stretches of one to three generations under each replay limit, and with
/// cached rows and checkpoints after every version, whichever of `ats` a
/// blame started at: each is cached and its row is the reference answer.
/// `ats` go oldest first, each below the next (by first parent or as a
/// side), so a blame at one writes the rows of those before it, as
/// checkpoints or walk starts, before any blame there. `bad` versions,
/// which are not UTF-8, have no row. Returns the reference answers'
/// credits.
async fn same_everywhere(
    r: &Repo,
    ats: &[ChangesetId],
    bad: &[ChangesetId],
    path: &str,
) -> Vec<Vec<(ChangesetId, u32)>> {
    use crate::blame::{cache_key, KIND};
    let f = rp(path);
    let mut cold = Vec::new();
    for &at in ats {
        let (b, _) = r.blame_walk_in(at, &f, None, false).await.unwrap();
        cold.push(b);
    }
    for limits in replay_limits() {
        let mut lr = r.clone();
        lr.blame_replay = limits;
        for &at in ats {
            for span in [1, 2, 3] {
                assert!(agree(&lr, at, path, span, false).await, "{at} {limits:?}");
            }
        }
    }
    let mut cr = r.clone();
    cr.blame_checkpoint_every = 1;
    let row = |at: ChangesetId| {
        let (cr, key) = (cr.clone(), cache_key(at, &f));
        async move { cr.meta().get_derived(KIND, &key).await.unwrap() }
    };
    for (k, &start) in ats.iter().enumerate() {
        cr.meta().delete_derived_kind(KIND).await.unwrap();
        cr.blame_walk(start, &f, true, true).await.unwrap();
        for &at in &ats[..=k] {
            assert!(row(at).await.is_some(), "no row at {at} after {start}");
        }
        for (&at, cold) in ats.iter().zip(&cold) {
            let (warm, _) = cr.blame_walk(at, &f, true, true).await.unwrap();
            assert_eq!(&warm, cold, "{at} after {start}");
            let got = row(at).await.expect("a complete blame is cached");
            let want = postcard::to_stdvec(cold).unwrap();
            assert_eq!(&got[..], &want[..], "row at {at} after {start}");
        }
        for &at in bad {
            assert!(row(at).await.is_none(), "a row at {at}, not UTF-8");
        }
    }
    cr.meta().delete_derived_kind(KIND).await.unwrap();
    cold.iter()
        .map(|b| b.1.iter().map(|l| (l.changeset, l.origin_line)).collect())
        .collect()
}

/// A version on the first-parent line that is not UTF-8 is not followed,
/// as a rename source or a side is not: the version made from it owns its
/// lines, wherever a blame starts or is cut, and the line log ends the same
/// lines at the same version. A top version that is not UTF-8 still fails,
/// and has no row.
#[tokio::test]
async fn a_base_that_is_not_text_is_not_followed() {
    use crate::blame::{cache_key, KIND};
    use crate::line_log::LineLogQuery;
    let r = repo_in_memory();
    let f = rp("f");
    let c0 = commit(&r, &[], &[("f", Some("a\nb\n"))]).await;
    let c1 = commit_bytes(&r, &[c0], &[("f", Some(&b"a\n\xff\xfe\n"[..]))]).await;
    let c2 = commit(&r, &[c1], &[("f", Some("a\nb\nc\n"))]).await;
    let c3 = commit(&r, &[c2], &[("g", Some("g\n"))]).await;
    let c4 = commit(&r, &[c3], &[("f", Some("a\nb\nc\nd\n"))]).await;
    let c5 = commit(&r, &[c4], &[("f", Some("a\nB\nc\nd\n"))]).await;
    let got = same_everywhere(&r, &[c2, c4, c5], &[c1], "f").await;
    assert_eq!(got[1], [(c2, 1), (c2, 2), (c2, 3), (c4, 4)]);
    for limits in replay_limits() {
        let mut lr = r.clone();
        lr.blame_replay = limits;
        let top = lr.blame_walk_in(c1, &f, None, false).await;
        assert!(matches!(top, Err(Error::Invalid(_))), "{:?}", top.err());
    }
    let _ = r.blame_walk(c1, &f, true, true).await;
    let row = r
        .meta()
        .get_derived(KIND, &cache_key(c1, &f))
        .await
        .unwrap();
    assert!(row.is_none());

    // The line log of the same lines goes back to c2 and stops at c1.
    let q = LineLogQuery {
        path: &f,
        start: 1,
        end: 4,
        limit: None,
        cursor: None,
        principal: None,
    };
    let log = r.line_log(c4, &q).await.unwrap();
    let ids: Vec<ChangesetId> = log.entries.iter().map(|e| e.changeset.id).collect();
    assert_eq!(ids, [c4, c2]);
    assert_eq!(log.stops.len(), 1);
    assert_eq!(log.stops[0].changeset, c1);
}

/// A merge whose first parent is not UTF-8: the lines a good side keeps are
/// credited there, the rest to the merge. A merge that is itself not UTF-8
/// is a base like any other: the version made from it owns its lines.
#[tokio::test]
async fn merges_and_bases_that_are_not_text() {
    let r = repo_in_memory();
    let c0 = commit(&r, &[], &[("f", Some("a\nb\n"))]).await;
    let bad = commit_bytes(&r, &[c0], &[("f", Some(&b"a\n\xff\xfe\n"[..]))]).await;
    let side = commit(&r, &[c0], &[("f", Some("a\nb\nc\n"))]).await;
    let m = commit(&r, &[bad, side], &[("f", Some("a\nb\nc\nd\n"))]).await;
    let got = same_everywhere(&r, &[side, m], &[bad], "f").await;
    assert_eq!(got[1], [(c0, 1), (c0, 2), (side, 3), (m, 4)]);

    let bad_merge = commit_bytes(&r, &[c0, side], &[("f", Some(&b"\xff\n"[..]))]).await;
    let above = commit(&r, &[bad_merge], &[("f", Some("a\nb\nc\ne\n"))]).await;
    let got = same_everywhere(&r, &[above], &[bad_merge], "f").await;
    assert_eq!(got[0], [(above, 1), (above, 2), (above, 3), (above, 4)]);
    let f = rp("f");
    let top = r.blame_walk_in(bad_merge, &f, None, false).await;
    assert!(matches!(top, Err(Error::Invalid(_))), "{:?}", top.err());
}

/// The two cases whose credits change, not only blames that used to fail:
/// a merge's side, and a rename's source, whose last version is good and an
/// older one is not UTF-8. Their good version is followed and owns the
/// lines from there; it used to fail, so the merge or the renamed file
/// kept them.
#[tokio::test]
async fn a_good_side_or_rename_source_above_one_that_is_not_text_is_followed() {
    let r = repo_in_memory();
    let c0 = commit(&r, &[], &[("f", Some("a\nb\n")), ("g", Some("x\ny\n"))]).await;
    let s1 = commit_bytes(&r, &[c0], &[("f", Some(&b"a\n\xff\xfe\n"[..]))]).await;
    let s2 = commit(&r, &[s1], &[("f", Some("a\nb\ns\n"))]).await;
    let m = commit(&r, &[c0, s2], &[("f", Some("a\nb\ns\nm\n"))]).await;
    let got = same_everywhere(&r, &[s2, m], &[s1], "f").await;
    assert_eq!(got[1], [(c0, 1), (c0, 2), (s2, 3), (m, 4)]);

    let g1 = commit_bytes(&r, &[c0], &[("g", Some(&b"x\n\xff\n"[..]))]).await;
    let g2 = commit(&r, &[g1], &[("g", Some("x\ny\nz\n"))]).await;
    let mv = commit(&r, &[g2], &[("g", None), ("h", Some("x\ny\nz\n"))]).await;
    let h = commit(&r, &[mv], &[("h", Some("x\ny\nz\nw\n"))]).await;
    let got = same_everywhere(&r, &[mv, h], &[g1], "h").await;
    assert_eq!(got[1], [(g2, 1), (g2, 2), (g2, 3), (h, 4)]);
}

/// A version past the limits and one that is not UTF-8, in both orders.
/// Below the bad one, the large one costs no line: the blame is complete,
/// cached and has no cut. Above it, it is a real cut: `too_large`, named,
/// not cached.
#[tokio::test]
async fn versions_past_the_limits_and_not_text_in_both_orders() {
    use crate::blame_follow::FOLLOW_WALKS;
    use leep_core::api::BlameCut;
    for limit in [Limit::Bytes, Limit::Lines] {
        let r = with_limits(&repo_in_memory(), limit);
        let f = rp("f");
        let large = commit(&r, &[], &[("f", Some(&deep(limit, true)))]).await;
        let bad = commit_bytes(&r, &[large], &[("f", Some(&b"\xff\n"[..]))]).await;
        let good = commit(&r, &[bad], &[("f", Some(&above()))]).await;
        let run = r
            .blame_run(good, &f, None, true, FOLLOW_WALKS)
            .await
            .unwrap();
        assert!(run.complete, "{limit:?}");
        assert_eq!(run.cut, None, "{limit:?}");
        assert!(run.blame.1.iter().all(|l| l.changeset == good));
        assert!(has_row(&r, good, "f").await, "{limit:?}");

        let r = with_limits(&repo_in_memory(), limit);
        let bad = commit_bytes(&r, &[], &[("f", Some(&b"\xff\n"[..]))]).await;
        let large = commit(&r, &[bad], &[("f", Some(&deep(limit, true)))]).await;
        let good = commit(&r, &[large], &[("f", Some(&above()))]).await;
        let run = r
            .blame_run(good, &f, None, true, FOLLOW_WALKS)
            .await
            .unwrap();
        assert!(!run.complete, "{limit:?}");
        let cut = run.cut.expect("a cut");
        assert_eq!(cut.reason, BlameCut::TOO_LARGE, "{limit:?}");
        assert_eq!(cut.at, [large], "{limit:?}");
        assert!(!has_row(&r, good, "f").await, "{limit:?}");
    }
}

/// A walk limit met below a version that is not UTF-8 costs no line: the
/// blame is complete and cached. One met beside it is a real cut and is
/// reported.
#[tokio::test]
async fn a_walk_limit_below_a_version_that_is_not_text_is_no_cut() {
    use crate::blame_follow::FOLLOW_WALKS;
    use leep_core::api::BlameCut;
    let r = repo_in_memory();
    let f = rp("f");
    let c0 = commit(&r, &[], &[("f", Some("a\nb\n"))]).await;
    let x = commit(&r, &[c0], &[("f", Some("a\nb\nx\n"))]).await;
    let sm = commit(&r, &[c0, x], &[("f", Some("a\nb\nx\n"))]).await;
    let sbad = commit_bytes(&r, &[sm], &[("f", Some(&b"\xff\n"[..]))]).await;
    let sgood = commit(&r, &[sbad], &[("f", Some("a\nb\nx\ns\n"))]).await;
    let g = commit(&r, &[c0], &[("f", Some("a\nb\ng\n"))]).await;
    let m = commit(&r, &[g, sgood], &[("f", Some("a\nb\ng\ns\nm\n"))]).await;
    let full = r.blame_run(m, &f, None, false, FOLLOW_WALKS).await.unwrap();
    let lines: Vec<(ChangesetId, u32)> = full
        .blame
        .1
        .iter()
        .map(|l| (l.changeset, l.origin_line))
        .collect();
    assert_eq!(lines, [(c0, 1), (c0, 2), (g, 3), (sgood, 4), (m, 5)]);
    // One walk: the side's, oldest first; the walk below `sm` is not made.
    let one = r.blame_run(m, &f, None, true, 1).await.unwrap();
    assert_eq!(one.walks, 1);
    assert!(one.complete);
    assert_eq!(one.cut, None);
    assert_eq!(one.blame, full.blame);
    assert!(has_row(&r, m, "f").await);
    // None: the side itself is not followed, which is a real cut (without
    // the cache, whose row at `m` would answer).
    let none = r.blame_run(m, &f, None, false, 0).await.unwrap();
    assert!(!none.complete);
    let cut = none.cut.expect("a cut");
    assert_eq!(cut.reason, BlameCut::WALK_LIMIT);
    assert_eq!(cut.at, [sgood]);
}

/// A merge of 200 other parents, replayed in windows of 8 in an order
/// unlike their parent order: each is folded in its own window, so few
/// versions are kept from one window to the next, and each parent's line
/// is credited to it.
#[tokio::test]
async fn sides_are_folded_as_they_are_replayed() {
    let r = repo_in_memory();
    let body: String = (0..50).map(|i| format!("base {i}\n")).collect();
    let base = commit(&r, &[], &[("f", Some(&body))]).await;
    // Changesets that leave `f` alone, so sides made on them have the same
    // first parent's version and different generations.
    let mut chain = vec![base];
    for i in 0..3 {
        let next = commit(&r, &[chain[i]], &[("g", Some(&format!("{i}\n")))]).await;
        chain.push(next);
    }
    let mut parents = vec![chain[3]];
    let mut merged = body.clone();
    for s in 0..200 {
        let line = format!("side {s}\n");
        let from = chain[3 - s % 4];
        let side = commit(&r, &[from], &[("f", Some(&format!("{body}{line}")))]).await;
        parents.push(side);
        merged.push_str(&line);
    }
    let m = commit(&r, &parents, &[("f", Some(&merged))]).await;
    for (versions, texts) in [(8, crate::blame_follow::HELD_TEXTS), (8, 0)] {
        let mut lr = r.clone();
        lr.blame_replay.versions = versions;
        lr.blame_replay.texts = texts;
        let run = lr
            .blame_run(m, &rp("f"), None, false, crate::blame_follow::FOLLOW_WALKS)
            .await
            .unwrap();
        assert!(run.complete);
        // The first parent's credits and text, the merge's text and its
        // accumulator.
        assert!(
            run.most_held <= 4,
            "held {} versions at once",
            run.most_held
        );
        for (s, l) in run.blame.1[50..].iter().enumerate() {
            assert_eq!(l.changeset, parents[s + 1], "line of side {s}");
        }
    }
}

fn repo_in_memory() -> Repo {
    Repo::new(
        Arc::new(MemoryBlobStore::new()),
        Arc::new(MemoryMetaStore::new()),
    )
}

/// Which of the blame limits a test is at or past.
#[derive(Clone, Copy, Debug)]
enum Limit {
    Bytes,
    Lines,
}

/// The first version in the limit tests: three lines, two of them long so
/// a rename of a version made from it is found by similarity.
const ORIGIN: &str =
    "x\nshared line alpha, long enough to matter\nshared line beta, long as well\n";

/// Limits for `limit`: the other one far away. A version of [`deep`] is
/// exactly at them, or one past.
fn small_limits(limit: Limit) -> crate::blame::BlameLimits {
    match limit {
        Limit::Bytes => crate::blame::BlameLimits {
            bytes: ORIGIN.len() as u64 + 12,
            lines: 1 << 20,
        },
        Limit::Lines => crate::blame::BlameLimits {
            bytes: 1 << 20,
            lines: 5,
        },
    }
}

/// [`ORIGIN`] and a line `z` (the version made from it in the tests), and
/// padding to exactly at the limit, or one past it.
fn deep(limit: Limit, past: bool) -> String {
    let pad = match (limit, past) {
        (Limit::Bytes, false) => format!("{}\n", "d".repeat(9)),
        (Limit::Bytes, true) => format!("{}\n", "d".repeat(10)),
        (Limit::Lines, false) => "d\n".to_string(),
        (Limit::Lines, true) => "d\nd\n".to_string(),
    };
    format!("{ORIGIN}z\n{pad}")
}

/// Within the limits, made from [`deep`] by dropping its padding.
fn above() -> String {
    format!("{ORIGIN}z\n")
}

fn with_limits(r: &Repo, limit: Limit) -> Repo {
    let mut r = r.clone();
    r.blame_limits = small_limits(limit);
    r.blame_checkpoint_every = 1;
    r
}

async fn has_row(r: &Repo, at: ChangesetId, path: &str) -> bool {
    r.meta()
        .get_derived(crate::blame::KIND, &crate::blame::cache_key(at, &rp(path)))
        .await
        .unwrap()
        .is_some()
}

/// The test limits hold exactly: a version at them is blamed, one past
/// them is refused with a message naming the file, how large it is and
/// the limit.
#[tokio::test]
async fn a_version_past_the_limits_is_refused_at_the_top() {
    for limit in [Limit::Bytes, Limit::Lines] {
        for past in [false, true] {
            let r = with_limits(&repo_in_memory(), limit);
            let c0 = commit(&r, &[], &[("f", Some(ORIGIN))]).await;
            let text = deep(limit, past);
            let c1 = commit(&r, &[c0], &[("f", Some(&text))]).await;
            let got = r.blame(c1, &rp("f")).await;
            if !past {
                let b = got.unwrap();
                assert_eq!(b.lines.len(), text.lines().count(), "{limit:?}");
                assert_eq!(b.cut, None);
                continue;
            }
            let Err(Error::Invalid(m)) = got else {
                panic!("{limit:?}: {got:?}");
            };
            let l = small_limits(limit);
            let want = match limit {
                Limit::Bytes => format!(
                    "is {} bytes, past the blame limit of {} bytes",
                    text.len(),
                    l.bytes
                ),
                Limit::Lines => format!(
                    "has {} lines, past the blame limit of {} lines",
                    text.lines().count(),
                    l.lines
                ),
            };
            assert!(m.starts_with("f at ") && m.ends_with(&want), "{m}");
            assert!(!has_row(&r, c1, "f").await);
        }
    }
}

/// A blame cached before the limits were lowered is still the answer, at
/// the changeset it was cached at and above its newest changer.
#[tokio::test]
async fn a_cached_blame_past_the_limits_is_served() {
    for limit in [Limit::Bytes, Limit::Lines] {
        let r = repo_in_memory();
        let c0 = commit(&r, &[], &[("f", Some(ORIGIN))]).await;
        let c1 = commit(&r, &[c0], &[("f", Some(&deep(limit, true)))]).await;
        let c2 = commit(&r, &[c1], &[("g", Some("g\n"))]).await;
        let want = r.blame(c1, &rp("f")).await.unwrap();
        assert_eq!(want.cut, None);
        let small = with_limits(&r, limit);
        assert_eq!(small.blame(c1, &rp("f")).await.unwrap(), want, "{limit:?}");
        let above = small.blame(c2, &rp("f")).await.unwrap();
        assert_eq!(above.lines, want.lines, "{limit:?}");
        // Not cached anywhere: refused.
        let c3 = commit(
            &r,
            &[c2],
            &[("f", Some(&format!("{}q\n", deep(limit, true))))],
        )
        .await;
        assert!(matches!(
            small.blame(c3, &rp("f")).await,
            Err(Error::Invalid(_))
        ));
    }
}

/// How the version at or past the limits is reached from the one blamed.
#[derive(Clone, Copy, Debug)]
enum Reach {
    FirstParent,
    Rename,
    MergeSide,
}

/// A version at the limits deeper in the history is followed; one past
/// them is not compared with anything, so the lines that came from it stay
/// credited to the version made from it, the answer says where it stopped,
/// and nothing that depends on it is cached: not the top, not the version
/// past the limits as a checkpoint or a walk's start.
#[tokio::test]
async fn a_version_past_the_limits_further_down_is_not_followed() {
    for limit in [Limit::Bytes, Limit::Lines] {
        for reach in [Reach::FirstParent, Reach::Rename, Reach::MergeSide] {
            for past in [false, true] {
                let what = format!("{limit:?} {reach:?} past {past}");
                let r = with_limits(&repo_in_memory(), limit);
                let big = deep(limit, past);
                let (c0, c1, top, path) = match reach {
                    Reach::FirstParent => {
                        let c0 = commit(&r, &[], &[("f", Some(ORIGIN))]).await;
                        let c1 = commit(&r, &[c0], &[("f", Some(&big))]).await;
                        let c2 = commit(&r, &[c1], &[("f", Some(&above()))]).await;
                        (c0, c1, c2, "f")
                    }
                    Reach::Rename => {
                        let c0 = commit(&r, &[], &[("old", Some(ORIGIN))]).await;
                        let c1 = commit(&r, &[c0], &[("old", Some(&big))]).await;
                        let c2 = commit(&r, &[c1], &[("old", None), ("new", Some(&above()))]).await;
                        (c0, c1, c2, "new")
                    }
                    Reach::MergeSide => {
                        let c0 = commit(&r, &[], &[("f", Some(ORIGIN))]).await;
                        let side = commit(&r, &[c0], &[("f", Some(&big))]).await;
                        let main = commit(&r, &[c0], &[("g", Some("g\n"))]).await;
                        let m = commit(&r, &[main, side], &[("f", Some(&above()))]).await;
                        (c0, side, m, "f")
                    }
                };
                let run = r
                    .blame_run(
                        top,
                        &rp(path),
                        None,
                        true,
                        crate::blame_follow::FOLLOW_WALKS,
                    )
                    .await
                    .unwrap();
                let lines: Vec<(&str, ChangesetId)> = run
                    .blame
                    .1
                    .iter()
                    .map(|l| (l.text.as_str(), l.changeset))
                    .collect();
                let first = if past && !matches!(reach, Reach::MergeSide) {
                    top
                } else {
                    c0
                };
                let z = if past { top } else { c1 };
                assert_eq!(lines[0], ("x", first), "{what}");
                assert_eq!(lines[3], ("z", z), "{what}");
                assert_eq!(run.complete, !past, "{what}");
                if past {
                    let cut = run.cut.expect(&what);
                    assert_eq!(cut.reason, "too_large", "{what}");
                    assert_eq!(cut.at, [c1], "{what}");
                    assert!(!has_row(&r, top, path).await, "{what}");
                    assert!(!has_row(&r, c1, "f").await, "{what}");
                    assert!(!has_row(&r, c1, "old").await, "{what}");
                    // The same answer again, and through the API.
                    let again = r.blame(top, &rp(path)).await.unwrap();
                    assert_eq!(again.lines, run.blame.1, "{what}");
                    assert_eq!(again.cut.as_ref().map(|c| &c.at), Some(&vec![c1]));
                } else {
                    assert_eq!(run.cut, None, "{what}");
                    assert!(has_row(&r, top, path).await, "{what}");
                }
            }
        }
    }
}

/// Several cuts report one reason, `too_large` over `walk_limit`, and its
/// changesets sorted, whatever the order of the walks and windows.
#[tokio::test]
async fn several_cuts_are_reported_the_same_on_every_run() {
    let r = repo_in_memory();
    let limit = Limit::Bytes;
    let c0 = commit(&r, &[], &[("f", Some(ORIGIN))]).await;
    let mut parents = vec![commit(&r, &[c0], &[("g", Some("g\n"))]).await];
    let mut large = Vec::new();
    for k in 0..6 {
        let text = if k % 2 == 0 {
            format!("{}{k}\n", deep(limit, true))
        } else {
            format!("{ORIGIN}side {k}\n")
        };
        let side = commit(&r, &[c0], &[("f", Some(&text))]).await;
        if k % 2 == 0 {
            large.push(side);
        }
        parents.push(side);
    }
    large.sort();
    let m = commit(&r, &parents, &[("f", Some(&above()))]).await;
    for limits in replay_limits() {
        let mut lr = with_limits(&r, limit);
        lr.blame_replay = limits;
        // One walk: two of the three small sides are not walked either.
        let run = lr.blame_run(m, &rp("f"), None, false, 1).await.unwrap();
        let cut = run.cut.unwrap();
        assert_eq!((cut.reason.as_str(), &cut.at), ("too_large", &large));
        // Without the large ones, the walk bound is reported.
        let mut lr = lr.clone();
        lr.blame_limits = crate::blame::BlameLimits::default();
        let run = lr.blame_run(m, &rp("f"), None, false, 1).await.unwrap();
        let cut = run.cut.unwrap();
        assert_eq!(cut.reason, "walk_limit");
        assert_eq!(cut.at.len(), 5);
        assert!(cut.at.windows(2).all(|w| w[0] < w[1]));
    }
}

/// The warmer leaves no row where a request would not: for a version past
/// the limits, or one made from such a version; and it extends through a
/// version at them as a request would.
#[tokio::test]
async fn the_warmer_follows_the_blame_limits() {
    for limit in [Limit::Bytes, Limit::Lines] {
        let r = with_limits(&repo_in_memory(), limit);
        let root = commit(&r, &[], &[("f", Some(ORIGIN)), ("g", Some("g\n"))]).await;
        r.meta().cas_ref("main", None, Some(root)).await.unwrap();
        let (mut w, mut b) = warmers(&r);
        warm_pass(&mut w, &mut b).await;
        r.blame(root, &rp("f")).await.unwrap();
        let mut head = root;
        for (text, written) in [
            (deep(limit, false), true),
            (deep(limit, true), false),
            (above(), false),
        ] {
            let next = commit(&r, &[head], &[("f", Some(&text))]).await;
            r.meta()
                .cas_ref("main", Some(head), Some(next))
                .await
                .unwrap();
            head = next;
            let report = warm_pass(&mut w, &mut b).await;
            assert_eq!(report.written, written as usize, "{limit:?} {text:?}");
            assert_eq!(has_row(&r, head, "f").await, written, "{limit:?}");
            if written {
                let (cold, _) = r.blame_walk_in(head, &rp("f"), None, false).await.unwrap();
                let row = r.blame(head, &rp("f")).await.unwrap();
                assert_eq!(row.lines, cold.1, "{limit:?}");
            }
        }
        let b = r.blame(head, &rp("f")).await.unwrap();
        assert_eq!(b.cut.map(|c| c.reason), Some("too_large".into()));
        assert!(!has_row(&r, head, "f").await);
    }
}

/// A version of `n` short lines tagged `tag`: few bytes, many lines, so a
/// replay of it is estimated past what small replays may hold.
fn short_lines(tag: &str, n: usize) -> String {
    (0..n).map(|i| format!("{tag}{}\n", i % 7)).collect()
}

/// Sets its flag when dropped: a read-class permit, as a blame holds it.
struct Hold(Arc<std::sync::atomic::AtomicBool>);

impl Drop for Hold {
    fn drop(&mut self) {
        self.0.store(true, Ordering::SeqCst);
    }
}

fn hold() -> (crate::BlameHold, Arc<std::sync::atomic::AtomicBool>) {
    let dropped = Arc::new(std::sync::atomic::AtomicBool::new(false));
    (Box::new(Hold(dropped.clone())), dropped)
}

/// A repository with a memory budget of 256 MiB, and a file `big` whose
/// replay is estimated past what small replays hold, and `small`.
async fn budget_repo() -> (Repo, ChangesetId) {
    let r = repo_in_memory().with_blame_memory(256 << 20);
    let c0 = commit(
        &r,
        &[],
        &[
            ("big", Some(&short_lines("a", 200_000))),
            ("small", Some("s\n")),
        ],
    )
    .await;
    let c1 = commit(&r, &[c0], &[("big", Some(&short_lines("b", 200_000)))]).await;
    (r, c1)
}

fn memory(r: &Repo) -> &crate::blame_flight::BlameMemory {
    r.blame_memory.as_deref().unwrap()
}

/// A small replay takes nothing from the budget, so it runs while a large
/// one waits; the large one takes its estimate and gives it back.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn small_replays_take_nothing_and_large_ones_wait_for_room() {
    let (r, top) = budget_repo().await;
    let all = memory(&r).try_reserve(256 << 20).unwrap();
    let small = r.blame(top, &rp("small")).await.unwrap();
    assert_eq!(small.lines.len(), 1);
    let large = tokio::spawn({
        let r = r.clone();
        async move { r.blame(top, &rp("big")).await }
    });
    until("the large blame waits", || r.blame_memory_queued() == 1).await;
    assert!(!large.is_finished());
    assert_eq!(memory(&r).reserved(), 256 << 20);
    drop(all);
    assert_eq!(large.await.unwrap().unwrap().lines.len(), 200_000);
    assert_eq!(memory(&r).reserved(), 0);
}

/// A detached blame that has to wait gives its read-class permit back
/// once it is queued; one that gets its memory at once keeps it to the end.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_waiting_blame_gives_its_permit_back() {
    let (r, top) = budget_repo().await;
    let all = memory(&r).try_reserve(256 << 20).unwrap();
    let (h, dropped) = hold();
    let waiting = tokio::spawn({
        let r = r.clone();
        async move { r.blame_held(top, &rp("big"), Some(h)).await }
    });
    until("the permit is given back", || {
        dropped.load(Ordering::SeqCst)
    })
    .await;
    assert!(!waiting.is_finished());
    drop(all);
    waiting.await.unwrap().unwrap();
    // With room, the permit is kept until the blame ends.
    // Held just after it reserved by the test's gate, so the check does
    // not race the blame's end.
    let (r, top) = budget_repo().await;
    let (h, dropped) = hold();
    let gate = memory(&r).after_reserve.lock().await;
    let run = tokio::spawn({
        let r = r.clone();
        async move { r.blame_held(top, &rp("big"), Some(h)).await }
    });
    until("the blame reserved its memory", || {
        memory(&r).reserved() > 0 || run.is_finished()
    })
    .await;
    assert!(!run.is_finished(), "the blame ended before it reserved");
    assert!(
        !dropped.load(Ordering::SeqCst),
        "the permit was held with the memory"
    );
    drop(gate);
    run.await.unwrap().unwrap();
    assert!(dropped.load(Ordering::SeqCst));
}

/// A second request for a blame that waits for memory joins it, taking no
/// other slot; the wait ends with a refusal when nobody waits any more, or
/// when the server stops, and none of it keeps memory.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_wait_for_memory_is_joined_and_ends_when_nobody_waits_or_on_stop() {
    let (r, top) = budget_repo().await;
    let all = memory(&r).try_reserve(256 << 20).unwrap();
    let ask = |r: &Repo| {
        let r = r.clone();
        tokio::spawn(async move { r.blame_held(top, &rp("big"), None).await })
    };
    let first = ask(&r);
    until("the blame waits", || r.blame_memory_queued() == 1).await;
    let second = ask(&r);
    until("the second joins", || r.blame_flights.joins() == 1).await;
    assert_eq!(r.blame_flights.running(), 1);
    first.abort();
    second.abort();
    until("the flight ends when nobody waits", || {
        r.blame_flights.running() == 0
    })
    .await;
    assert_eq!(r.blame_memory_queued(), 0);
    assert_eq!(memory(&r).reserved(), 256 << 20);
    // Stopping ends a wait somebody is still waiting on, with a 503.
    let third = ask(&r);
    until("the blame waits again", || r.blame_memory_queued() == 1).await;
    r.stop_blame_waits();
    let got = third.await.unwrap();
    assert!(matches!(got, Err(Error::Refused { .. })), "{got:?}");
    drop(all);
    assert_eq!(memory(&r).reserved(), 0);
}

/// With every flight slot taken, a large blame run in its request is
/// refused with the class's 503 rather than wait, before its walk when the
/// asked version alone says so; a small one still runs.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn an_inline_blame_is_refused_rather_than_wait() {
    let (r, top) = budget_repo().await;
    let r = r.with_detached_blames(1);
    let c2 = commit(&r, &[top], &[("big2", Some(&short_lines("c", 200_000)))]).await;
    let all = memory(&r).try_reserve(256 << 20).unwrap();
    let first = tokio::spawn({
        let r = r.clone();
        async move { r.blame_held(c2, &rp("big"), None).await }
    });
    until("the slot is taken", || r.blame_flights.running() == 1).await;
    let small = r.blame_held(c2, &rp("small"), None).await.unwrap();
    assert_eq!(small.lines.len(), 1);
    let refused_soon = |c: ChangesetId| {
        let r = r.clone();
        async move {
            tokio::time::timeout(Duration::from_secs(10), r.blame_held(c, &rp("big2"), None))
                .await
                .expect("refused, not left waiting")
        }
    };
    let got = refused_soon(c2).await;
    let Err(Error::Refused {
        refused, message, ..
    }) = got
    else {
        panic!("{got:?}");
    };
    assert_eq!(refused, leep_core::api::REFUSED_READ_CLASS);
    assert!(message.contains("--blame-memory"), "{message}");
    // A small file whose history is large: only the walk shows it.
    let c3 = commit(&r, &[c2], &[("big2", Some("x\n"))]).await;
    let got = refused_soon(c3).await;
    assert!(matches!(got, Err(Error::Refused { .. })), "{:?}", got.err());
    drop(all);
    first.await.unwrap().unwrap();
    assert_eq!(memory(&r).reserved(), 0);
}

/// Memory is given back when a replay fails, and when its caller drops it
/// while it holds memory.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn memory_is_given_back_on_failure_and_drop() {
    let r = repo_in_memory().with_blame_memory(256 << 20);
    // A top version that is not UTF-8 fails once its base is replayed.
    let c0 = commit(&r, &[], &[("f", Some(&short_lines("a", 200_000)))]).await;
    let c1 = commit_bytes(&r, &[c0], &[("f", Some(&b"\xff\xfe\n"[..]))]).await;
    let got = r
        .blame_run(c1, &rp("f"), None, false, crate::blame_follow::FOLLOW_WALKS)
        .await;
    assert!(matches!(got, Err(Error::Invalid(_))), "{:?}", got.err());
    assert_eq!(memory(&r).reserved(), 0);
    // Dropped while it holds memory: held there by the test's gate. The
    // file is another one, as a replay of `f` at `c1` fails.
    let g0 = commit(&r, &[c1], &[("g", Some(&short_lines("a", 200_000)))]).await;
    let g1 = commit(&r, &[g0], &[("g", Some(&short_lines("b", 200_000)))]).await;
    let gate = memory(&r).after_reserve.lock().await;
    let run = tokio::spawn({
        let r = r.clone();
        async move {
            r.blame_run(g1, &rp("g"), None, false, crate::blame_follow::FOLLOW_WALKS)
                .await
                .map(|_| ())
        }
    });
    until("the replay holds memory", || {
        memory(&r).reserved() > 0 || run.is_finished()
    })
    .await;
    if run.is_finished() {
        let got = run.await.unwrap();
        panic!("the replay ended before it could be dropped: {got:?}");
    }
    run.abort();
    let _ = run.await;
    drop(gate);
    assert_eq!(memory(&r).reserved(), 0);
}

/// The warmer takes memory only when it is free at once, and otherwise
/// skips the file; a line log page is refused rather than wait.
#[tokio::test]
async fn the_warmer_and_the_line_log_never_wait_for_memory() {
    let r = repo_in_memory().with_blame_memory(256 << 20);
    let root = commit(
        &r,
        &[],
        &[("f", Some(&short_lines("a", 200_000))), ("g", Some("g\n"))],
    )
    .await;
    r.meta().cas_ref("main", None, Some(root)).await.unwrap();
    let (mut w, mut b) = warmers(&r);
    warm_pass(&mut w, &mut b).await;
    r.blame(root, &rp("f")).await.unwrap();
    let all = memory(&r).try_reserve(256 << 20).unwrap();
    let next = commit(&r, &[root], &[("f", Some(&short_lines("b", 200_000)))]).await;
    r.meta()
        .cas_ref("main", Some(root), Some(next))
        .await
        .unwrap();
    let report = tokio::time::timeout(Duration::from_secs(10), warm_pass(&mut w, &mut b))
        .await
        .expect("the warmer does not wait");
    assert_eq!((report.written, report.skipped), (0, 1));
    let q = crate::line_log::LineLogQuery {
        path: &rp("f"),
        start: 1,
        end: 2,
        limit: None,
        cursor: None,
        principal: None,
    };
    let got = r.line_log(next, &q).await;
    assert!(matches!(got, Err(Error::Refused { .. })), "{:?}", got.err());
    drop(all);
    assert!(r.line_log(next, &q).await.is_ok());
}

/// Versions of mostly one-byte lines below a tip of long lines are
/// estimated from the tip's bytes per line, so their pairs are far past
/// the estimate: the diffs run a pair or so at a time within what the
/// replay may hold, and answer as one group does. An ordinary window, its
/// lines as estimated, is one group.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn short_lines_below_long_ones_are_diffed_in_groups() {
    let old = |k: usize| -> String {
        (0..300_000)
            .map(|i| {
                if i % 1000 == 0 {
                    format!("x{k}-{i}\n")
                } else {
                    "\n".to_string()
                }
            })
            .collect()
    };
    let tip: String = (0..200)
        .map(|i| format!("{i:02048}\n"))
        .chain((0..10).map(|i| format!("x2-{}\n", i * 1000)))
        .collect();
    let blobs = Arc::new(MemoryBlobStore::new());
    let meta = Arc::new(MemoryMetaStore::new());
    let r = Repo::new(blobs.clone(), meta.clone()).with_blame_memory(256 << 20);
    let mut c = commit(&r, &[], &[("f", Some(&old(0)))]).await;
    for k in 1..4 {
        c = commit(&r, &[c], &[("f", Some(&old(k)))]).await;
    }
    c = commit(&r, &[c], &[("f", Some(&tip))]).await;
    let run = |r: Repo| async move {
        r.blame_run(c, &rp("f"), None, false, crate::blame_follow::FOLLOW_WALKS)
            .await
            .unwrap()
    };
    let grouped = run(r.clone()).await;
    let whole = run(Repo::new(blobs, meta)).await;
    assert!(grouped.most_groups >= 4, "{} groups", grouped.most_groups);
    assert_eq!(whole.most_groups, 1);
    assert_eq!(grouped.blame, whole.blame);
    assert_eq!(memory(&r).reserved(), 0);

    // The same at a merge: each side's pair with the merge is folded in
    // whichever group it falls.
    let blobs = Arc::new(MemoryBlobStore::new());
    let meta = Arc::new(MemoryMetaStore::new());
    let r = Repo::new(blobs.clone(), meta.clone()).with_blame_memory(256 << 20);
    let base = commit(&r, &[], &[("f", Some(&old(0)))]).await;
    let mut parents = vec![base];
    for k in 1..4 {
        parents.push(commit(&r, &[base], &[("f", Some(&old(k)))]).await);
    }
    let merged: String = (0..200)
        .map(|i| format!("{i:02048}\n"))
        .chain((1..4).flat_map(|k| (0..3).map(move |i| format!("x{k}-{}\n", i * 1000))))
        .collect();
    let c = commit(&r, &parents, &[("f", Some(&merged))]).await;
    let run = |r: Repo| async move {
        r.blame_run(c, &rp("f"), None, false, crate::blame_follow::FOLLOW_WALKS)
            .await
            .unwrap()
    };
    let grouped = run(r.clone()).await;
    let whole = run(Repo::new(blobs, meta)).await;
    assert!(grouped.most_groups >= 4, "{} groups", grouped.most_groups);
    assert_eq!(whole.most_groups, 1);
    assert_eq!(grouped.blame, whole.blame);
    let credited: std::collections::HashSet<ChangesetId> =
        grouped.blame.1.iter().map(|l| l.changeset).collect();
    assert_eq!(credited.len(), 4, "the merge and its three sides");

    let (r, top) = budget_repo().await;
    for path in ["big", "small"] {
        let run = r
            .blame_run(
                top,
                &rp(path),
                None,
                false,
                crate::blame_follow::FOLLOW_WALKS,
            )
            .await
            .unwrap();
        assert_eq!(run.most_groups, 1, "{path}");
    }
}

/// A reservation queued for room takes whatever is free into the queue and
/// is served first as memory comes back (tokio's semaphore is fair), so a
/// smaller one asked for later, which would have fitted what was free,
/// cannot pass it.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_queued_replay_is_not_passed_by_a_smaller_one() {
    let r = repo_in_memory().with_blame_memory(256 << 20);
    let most = memory(&r).try_reserve(200 << 20).unwrap();
    assert!(memory(&r).has_room(50 << 20));
    let queued = tokio::spawn({
        let r = r.clone();
        async move { r.reserve_replay(100 << 20).await }
    });
    until("the larger one is queued", || r.blame_memory_queued() == 1).await;
    assert!(!memory(&r).has_room(50 << 20));
    assert!(memory(&r).try_reserve(50 << 20).is_none());
    assert!(memory(&r).try_reserve(1).is_none());
    drop(most);
    let weight = queued.await.unwrap().unwrap().expect("a budget");
    assert_eq!(memory(&r).reserved(), 100 << 20);
    let later = memory(&r).try_reserve(50 << 20).expect("room once served");
    drop((weight, later));
    assert_eq!(memory(&r).reserved(), 0);
}

/// Records which blobs a repo asks for.
#[derive(Default)]
struct AskedBlobs {
    inner: MemoryBlobStore,
    asked: std::sync::Mutex<std::collections::HashSet<leep_core::Hash>>,
}

#[async_trait::async_trait]
impl leep_core::BlobStore for AskedBlobs {
    async fn put_with_hash(&self, hash: leep_core::Hash, data: Bytes) -> leep_core::Result<()> {
        self.inner.put_with_hash(hash, data).await
    }
    async fn get(&self, hash: &leep_core::Hash) -> leep_core::Result<Option<Bytes>> {
        self.asked.lock().unwrap().insert(*hash);
        self.inner.get(hash).await
    }
    async fn get_many(&self, hashes: &[leep_core::Hash]) -> leep_core::Result<Vec<Option<Bytes>>> {
        self.asked.lock().unwrap().extend(hashes.iter().copied());
        self.inner.get_many(hashes).await
    }
    async fn list_page(
        &self,
        after: Option<leep_core::Hash>,
        limit: usize,
    ) -> leep_core::Result<Vec<leep_core::BlobMeta>> {
        self.inner.list_page(after, limit).await
    }
    async fn delete(&self, hash: &leep_core::Hash) -> leep_core::Result<()> {
        self.inner.delete(hash).await
    }
}

/// The warmer asks for room from the file sizes and the cached blame's
/// lines before it reads the texts: with no room, a pass skips the file
/// without reading either version. A pair estimated small but larger once
/// read takes the rest only if it is free.
#[tokio::test]
async fn the_warmer_reads_no_text_without_room() {
    let blobs = Arc::new(AskedBlobs::default());
    let r = Repo::new(blobs.clone(), Arc::new(MemoryMetaStore::new())).with_blame_memory(256 << 20);
    let old = short_lines("a", 200_000);
    let root = commit(&r, &[], &[("f", Some(&old)), ("g", Some("g\n"))]).await;
    r.meta().cas_ref("main", None, Some(root)).await.unwrap();
    let (mut w, mut b) = warmers(&r);
    warm_pass(&mut w, &mut b).await;
    r.blame(root, &rp("f")).await.unwrap();
    let all = memory(&r).try_reserve(256 << 20).unwrap();
    let new = short_lines("b", 200_000);
    let next = commit(&r, &[root], &[("f", Some(&new))]).await;
    r.meta()
        .cas_ref("main", Some(root), Some(next))
        .await
        .unwrap();
    blobs.asked.lock().unwrap().clear();
    let report = warm_pass(&mut w, &mut b).await;
    assert_eq!((report.written, report.skipped), (0, 1));
    let asked = blobs.asked.lock().unwrap().clone();
    for text in [&old, &new] {
        let h = leep_core::Hash::of_blob(text.as_bytes());
        assert!(!asked.contains(&h), "a text was read without room");
    }
    drop(all);

    // After an empty version the new one's lines are guessed at an
    // ordinary length, not one per byte: a megabyte of ordinary lines is a
    // small pair, extended with the whole budget taken.
    let root = commit(&r, &[next], &[("e", Some(""))]).await;
    r.meta()
        .cas_ref("main", Some(next), Some(root))
        .await
        .unwrap();
    warm_pass(&mut w, &mut b).await;
    r.blame(root, &rp("e")).await.unwrap();
    let all = memory(&r).try_reserve(256 << 20).unwrap();
    let filled: String = (0..25_000).map(|i| format!("line {i:034}\n")).collect();
    assert_eq!(filled.len(), 1_000_000);
    let next = commit(&r, &[root], &[("e", Some(&filled))]).await;
    r.meta()
        .cas_ref("main", Some(root), Some(next))
        .await
        .unwrap();
    let report = warm_pass(&mut w, &mut b).await;
    assert_eq!((report.written, report.skipped), (1, 0));
    drop(all);
    assert_eq!(r.blame(next, &rp("e")).await.unwrap().lines.len(), 25_000);

    // Room for the estimate, then the new version's lines are past it.
    let mem = memory(&r);
    let mut held = Vec::new();
    assert!(mem.top_up(1 << 20, &mut held), "small: nothing taken");
    assert!(held.is_empty());
    assert!(mem.top_up(64 << 20, &mut held));
    assert_eq!(mem.reserved(), 64 << 20);
    assert!(mem.top_up(64 << 20, &mut held), "covered");
    assert!(mem.top_up(100 << 20, &mut held));
    assert_eq!(mem.reserved(), 100 << 20);
    let rest = mem.try_reserve(156 << 20).unwrap();
    assert!(!mem.top_up(101 << 20, &mut held), "nothing free");
    assert_eq!(mem.reserved(), 256 << 20);
    drop((held, rest));
    let mut whole = Vec::new();
    assert!(
        mem.top_up(1 << 40, &mut whole),
        "past the budget: all of it"
    );
    assert!(
        mem.top_up(u64::MAX, &mut whole),
        "the whole budget covers all"
    );
    assert_eq!(mem.reserved(), 256 << 20);
}

/// The changers of `f`, oldest first: `n` versions, each changeset one.
/// With `turns`, it starts as `e`, renamed to `f` with an edit at version
/// 10, and a side branch that changes it is merged at version 25.
async fn changed_every_time(r: &Repo, n: usize, turns: bool) -> Vec<ChangesetId> {
    let mut text = String::new();
    let mut ids: Vec<ChangesetId> = Vec::new();
    for v in 0..n {
        text.push_str(&format!("version {v}\n"));
        let parents: Vec<ChangesetId> = ids.last().copied().into_iter().collect();
        let id = match v {
            _ if turns && v < 10 => commit(r, &parents, &[("e", Some(&text))]).await,
            10 if turns => commit(r, &parents, &[("e", None), ("f", Some(&text))]).await,
            25 if turns => {
                let side = commit(r, &parents, &[("f", Some(&format!("side\n{text}")))]).await;
                text = format!("side\n{text}");
                commit(r, &[parents[0], side], &[("f", Some(&text))]).await
            }
            _ => commit(r, &parents, &[("f", Some(&text))]).await,
        };
        ids.push(id);
    }
    ids
}

/// A blame finds the newest cached blame of the file below it as before
/// the cache was looked up in small batches first: the same bytes cold,
/// warm, and with a cached blame at any version back, across a rename and
/// a merge, in stretches and in the reference walk.
#[tokio::test]
async fn a_cached_blame_at_any_version_back_gives_the_same_answer() {
    let path = rp("f");
    for back in [None, Some(0)].into_iter().chain((1..30).map(Some)) {
        let r = Repo::new(
            Arc::new(MemoryBlobStore::new()),
            Arc::new(MemoryMetaStore::new()),
        );
        let ids = changed_every_time(&r, 40, true).await;
        let tip = ids[ids.len() - 1];
        let (want, _) = r.blame_walk_in(tip, &path, None, false).await.unwrap();
        if let Some(k) = back {
            r.blame_walk(ids[ids.len() - 1 - k], &path, true, true)
                .await
                .unwrap();
        }
        let want_bytes = postcard::to_stdvec(&want).unwrap();
        for cuts in [true, false] {
            let cold = Repo::new(r.blobs().clone(), r.meta().clone());
            let got = match cuts {
                true => cold.blame_walk(tip, &path, true, true).await.unwrap().0,
                false => cold.blame_walk_in(tip, &path, None, true).await.unwrap().0,
            };
            assert_eq!(
                postcard::to_stdvec(&got).unwrap(),
                want_bytes,
                "cached {back:?} versions back, stretches {cuts}"
            );
        }
    }
}

/// A first blame of a file whose blame is cached a few versions back looks
/// the cache up in batches of 4, 8, 16 and then 32 changers, so it ends a
/// few steps past the cached blame instead of a batch of 32 past it. With
/// nothing cached, the walk of 40 versions looks up the cache once per
/// batch.
#[tokio::test]
async fn a_blame_looks_up_a_cached_blame_a_few_versions_back_early() {
    let path = rp("f");
    // Versions back the blame is cached at, and the cache reads a blame at
    // the tip makes in stretches and in the reference walk: one at the tip,
    // then one per batch down to the batch holding the cached blame.
    let cases = [
        (Some(1), 2, 2),
        (Some(3), 2, 2),
        (Some(4), 3, 3),
        (Some(5), 3, 3),
        (Some(31), 5, 5),
        (None, 6, 5),
    ];
    let mut reads_by_back = Vec::new();
    for (back, in_stretches, in_reference) in cases {
        let mut reads_seen = Vec::new();
        for (cuts, want_reads) in [(true, in_stretches), (false, in_reference)] {
            let (r, meta) = slow_repo();
            let ids = changed_every_time(&r, 40, false).await;
            let tip = ids[ids.len() - 1];
            if let Some(k) = back {
                r.blame_walk(ids[ids.len() - 1 - k], &path, true, true)
                    .await
                    .unwrap();
            }
            let (want, _) = r.blame_walk_in(tip, &path, None, false).await.unwrap();
            let cold = Repo::new(r.blobs().clone(), meta.clone());
            let (reads, blame_reads) = (
                meta.reads.load(Ordering::Relaxed),
                meta.blame_reads.load(Ordering::Relaxed),
            );
            let got = match cuts {
                true => cold.blame_walk(tip, &path, true, true).await.unwrap().0,
                false => cold.blame_walk_in(tip, &path, None, true).await.unwrap().0,
            };
            assert_eq!(got, want, "cached {back:?} back, stretches {cuts}");
            assert_eq!(
                meta.blame_reads.load(Ordering::Relaxed) - blame_reads,
                want_reads,
                "cache reads, cached {back:?} back, stretches {cuts}"
            );
            reads_seen.push(meta.reads.load(Ordering::Relaxed) - reads);
        }
        // Ending in the first batch reads less than ending in the fourth.
        if back == Some(1) || back == Some(31) {
            reads_by_back.push(reads_seen);
        }
    }
    let [early, late] = &reads_by_back[..] else {
        unreachable!("two cases kept")
    };
    assert!(
        early[0] < late[0] && early[1] < late[1],
        "{early:?} vs {late:?}"
    );
}

/// A changeset of `files`: path, content and kind.
async fn commit_kinds(
    r: &Repo,
    parent: Option<ChangesetId>,
    files: &[(&str, &str, FileKind)],
) -> ChangesetId {
    let mut changes = BTreeMap::new();
    for (p, t, kind) in files {
        let content = r.blobs().put(Bytes::from(t.to_string())).await.unwrap();
        changes.insert(
            rp(p),
            FileChange::Modify {
                content,
                kind: *kind,
                size: t.len() as u64,
            },
        );
    }
    r.create_changeset(Changeset {
        parents: parent.into_iter().collect(),
        author: "t".into(),
        timestamp: 1,
        message: "m".into(),
        changes,
        extra: BTreeMap::new(),
    })
    .await
    .unwrap()
}

/// A cold blame of `f` at `tip` in stretches: the answer and the reads of
/// the files at the steps' parents (each one batched read of root trees).
/// `floor` bounds the blame (ADR 0058): first-parent ancestors above that
/// generation have no index row.
async fn blame_file_reads(
    r: &Repo,
    tip: ChangesetId,
    floor: Option<u64>,
    cache: bool,
) -> (crate::blame::CachedBlame, u64) {
    let budget = leep_testkit::budget::Budget::new(r.blobs().clone(), r.meta().clone());
    let mut cold = Repo::new(budget.clone(), budget.clone());
    if let Some(floor) = floor {
        cold = cold.with_bounded(Arc::new(crate::indexing::bounded::Bounded {
            floor: Some(floor),
            ..Default::default()
        }));
    }
    budget.start();
    let (b, _) = cold.blame_walk(tip, &rp("f"), true, cache).await.unwrap();
    let usage = budget.stop();
    (
        b,
        usage.kind_calls(<crate::derived::RootTree as crate::derived::DerivedKind>::NAME),
    )
}

/// Steps the head walk examines that do not change the file cost no reads
/// of files of their own: the head walk reads the files at 4, 12 and 28
/// steps examined and then as it does without the cache, so a blame with
/// the cache reads them at most three times more than one without. Above
/// the floor of a bounded blame every changeset is a step; here three
/// change `f` and the next 28 only `g`.
#[tokio::test]
async fn steps_above_a_bounded_blames_floor_cost_no_early_reads() {
    use FileKind::Regular;
    let r = Repo::new(
        Arc::new(MemoryBlobStore::new()),
        Arc::new(MemoryMetaStore::new()),
    );
    let mut text = "0\n".to_string();
    let mut tip = commit_kinds(&r, None, &[("f", &text, Regular), ("g", "0\n", Regular)]).await;
    for i in 1..10 {
        text.push_str(&format!("{i}\n"));
        tip = commit_kinds(&r, Some(tip), &[("f", &text, Regular)]).await;
    }
    crate::derived::derive::<crate::derived::HistoryTree>(&r, tip)
        .await
        .unwrap();
    let floor = r.generation(tip).await.unwrap();
    for i in 0..28 {
        tip = commit_kinds(&r, Some(tip), &[("g", &format!("g {i}\n"), Regular)]).await;
    }
    for i in 0..3 {
        text.push_str(&format!("top {i}\n"));
        tip = commit_kinds(&r, Some(tip), &[("f", &text, Regular)]).await;
    }
    let (want, without) = blame_file_reads(&r, tip, Some(floor), false).await;
    let (got, with) = blame_file_reads(&r, tip, Some(floor), true).await;
    assert_eq!(got, want);
    assert!(
        with <= without + 3,
        "{with} reads, {without} without the cache"
    );
}

/// As [`steps_above_a_bounded_blames_floor_cost_no_early_reads`], for
/// changes of the file's mode: the index names them changers, but the
/// content, which the blame follows, stays.
#[tokio::test]
async fn mode_changes_cost_no_early_reads() {
    use FileKind::{Executable, Regular};
    let r = Repo::new(
        Arc::new(MemoryBlobStore::new()),
        Arc::new(MemoryMetaStore::new()),
    );
    let mut text = "0\n".to_string();
    let mut tip = commit_kinds(&r, None, &[("f", &text, Regular)]).await;
    for i in 1..5 {
        text.push_str(&format!("{i}\n"));
        tip = commit_kinds(&r, Some(tip), &[("f", &text, Regular)]).await;
    }
    for i in 0..28 {
        let kind = if i % 2 == 0 { Executable } else { Regular };
        tip = commit_kinds(&r, Some(tip), &[("f", &text, kind)]).await;
    }
    for i in 0..3 {
        text.push_str(&format!("top {i}\n"));
        tip = commit_kinds(&r, Some(tip), &[("f", &text, Regular)]).await;
    }
    crate::derived::derive::<crate::derived::HistoryTree>(&r, tip)
        .await
        .unwrap();
    let (want, without) = blame_file_reads(&r, tip, None, false).await;
    let (got, with) = blame_file_reads(&r, tip, None, true).await;
    assert_eq!(got, want);
    assert!(
        with <= without + 3,
        "{with} reads, {without} without the cache"
    );
}
