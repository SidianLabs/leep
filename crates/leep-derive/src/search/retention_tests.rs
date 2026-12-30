//! Retention of blob trigram rows (ADR 0102).

use std::collections::{BTreeMap, HashSet};
use std::future::Future;
use std::sync::{Arc, Mutex};

use bytes::Bytes;
use leep_core::memory::{MemoryBlobStore, MemoryMetaStore};
use leep_core::{
    BlobStore, Changeset, ChangesetId, FileKind, Hash, MetaStore, Result, TreeEntry, TreeNode,
};

use super::index::{BLOB_KIND, KEYFRAME_KIND, RETIRED_BLOB_KIND, TREE_KIND};
use super::retention::{RetentionOptions, RetentionState};
use super::tests::{assert_closed, commit_files, Files};
use super::tree_reads::{READ, READ_GROWN};
use super::trigram::TreeRow;
use super::SearchQuery;
use crate::Repo;

fn now() -> i64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap()
        .as_secs() as i64
}

/// A time past every ref log entry.
fn later() -> i64 {
    now() + 10
}

/// Retire everything no current head holds: a window of zero, at
/// [`later`].
fn at_once() -> RetentionOptions {
    RetentionOptions {
        keep: std::time::Duration::ZERO,
        batch: 7,
        rest_factor: 0,
        skew: std::time::Duration::ZERO,
        ..RetentionOptions::default()
    }
}

fn ok() -> Result<()> {
    Ok(())
}

fn file(body: &str) -> (Vec<u8>, FileKind) {
    (body.as_bytes().to_vec(), FileKind::Regular)
}

async fn blob_rows(r: &Repo) -> HashSet<Hash> {
    let mut out = HashSet::new();
    for kind in [BLOB_KIND, RETIRED_BLOB_KIND] {
        for (k, _) in r.meta().list_derived(kind, None, usize::MAX).await.unwrap() {
            out.insert(k);
        }
    }
    out
}

/// Every blob below `id`'s tree.
async fn blobs_of(r: &Repo, id: ChangesetId) -> HashSet<Hash> {
    r.list_files(id, "")
        .await
        .unwrap()
        .into_iter()
        .map(|f| f.content)
        .collect()
}

/// A base of many files and `lands` edits of one file on `main`, each
/// derived as the warmer derives it.
async fn chain(r: &Repo, lands: usize) -> Vec<ChangesetId> {
    let mut files = Files::new();
    for d in 0..4 {
        for f in 0..5 {
            files.insert(
                format!("src/d{d}/f{f}.rs"),
                file(&format!("fn d{d}_f{f}() {{ needle_{d}_{f} }}\n").repeat(20)),
            );
        }
    }
    let base = commit_files(r, &[], &files).await;
    r.meta().cas_ref("main", None, Some(base)).await.unwrap();
    r.derive_search(base).await.unwrap();
    let mut ids = vec![base];
    let mut body = files["src/d1/f1.rs"].0.clone();
    for i in 0..lands {
        body.extend(format!("fn v{i}() {{ edit_{i} }}\n").as_bytes());
        let one = Files::from([("src/d1/f1.rs".into(), (body.clone(), FileKind::Regular))]);
        let id = commit_files(r, &[*ids.last().unwrap()], &one).await;
        r.meta()
            .cas_ref("main", ids.last().copied(), Some(id))
            .await
            .unwrap();
        r.derive_search(id).await.unwrap();
        ids.push(id);
    }
    ids
}

/// Past the window, the rows of blobs no head holds are deleted and those
/// of every head's blobs are kept; an old revision still searches right,
/// deriving what it lacks, and the head derives nothing.
#[tokio::test]
async fn rows_no_head_holds_are_deleted_after_the_window() {
    let r = Repo::new(
        Arc::new(MemoryBlobStore::new()),
        Arc::new(MemoryMetaStore::new()),
    );
    let ids = chain(&r, 12).await;
    let head = *ids.last().unwrap();
    let before = blob_rows(&r).await;
    assert_eq!(before.len(), 20 + 12);

    // Inside the window: nothing goes.
    let kept = r
        .retire_search_rows(
            &RetentionOptions::default(),
            now(),
            &mut RetentionState::default(),
            ok,
        )
        .await
        .unwrap();
    assert_eq!(kept.deleted, 0);
    assert_eq!(blob_rows(&r).await, before);

    // A pass a day later with a window of an hour: only the head's rows stay.
    let opts = RetentionOptions {
        keep: std::time::Duration::from_secs(3600),
        ..at_once()
    };
    let report = r
        .retire_search_rows(&opts, now() + 86_400, &mut RetentionState::default(), ok)
        .await
        .unwrap();
    let live = blobs_of(&r, head).await;
    assert_eq!(report.deleted, 12);
    assert_eq!(report.examined, 32);
    assert_eq!(report.restored, 0);
    assert_eq!(blob_rows(&r).await, live);
    assert_closed(&r, r.root_tree(head).await.unwrap(), "head").await;

    let fresh = Repo::new(r.blobs().clone(), r.meta().clone());
    let at_head = fresh
        .search(head, &SearchQuery::new("edit_3"))
        .await
        .unwrap();
    assert_eq!(at_head.matches.len(), 1);
    assert_eq!(at_head.stats.blob_rows_derived, 0);
    let old = fresh
        .search(ids[5], &SearchQuery::new("edit_3"))
        .await
        .unwrap();
    assert_eq!(old.matches.len(), 1);
    assert_eq!(old.stats.blob_rows_derived, 1, "derived again on demand");
    let again = fresh
        .search(ids[5], &SearchQuery::new("edit_3"))
        .await
        .unwrap();
    assert_eq!(again.stats.blob_rows_derived, 0, "and stored");
}

/// The skew reaches back past the window's edge: with a window of a
/// second, the default (5 minutes) still counts heads superseded just now
/// and deletes nothing, while a skew of a second (what a test sets with
/// `--search-retention-skew`) retires their rows.
#[tokio::test]
async fn a_small_skew_retires_rows_of_heads_superseded_just_now() {
    let r = Repo::new(
        Arc::new(MemoryBlobStore::new()),
        Arc::new(MemoryMetaStore::new()),
    );
    let ids = chain(&r, 3).await;
    let head = *ids.last().unwrap();
    let before = blob_rows(&r).await;
    let at = now() + 3;
    let opts = RetentionOptions {
        keep: std::time::Duration::from_secs(1),
        ..at_once()
    };
    let default = RetentionOptions {
        skew: super::retention::DEFAULT_SKEW,
        ..opts.clone()
    };
    assert_eq!(default.skew, RetentionOptions::default().skew);
    let kept = r
        .retire_search_rows(&default, at, &mut RetentionState::default(), ok)
        .await
        .unwrap();
    assert_eq!(kept.deleted, 0);
    assert_eq!(blob_rows(&r).await, before);

    let small = RetentionOptions {
        skew: std::time::Duration::from_secs(1),
        ..opts
    };
    let report = r
        .retire_search_rows(&small, at, &mut RetentionState::default(), ok)
        .await
        .unwrap();
    assert_eq!(report.deleted, 3, "the superseded versions of one file");
    assert_eq!(blob_rows(&r).await, blobs_of(&r, head).await);
    assert_closed(&r, r.root_tree(head).await.unwrap(), "head").await;
}

/// Heads current at any time within the window keep their rows: those the
/// ref log names as a move's old head, and those of deleted refs.
#[tokio::test]
async fn heads_inside_the_window_keep_their_rows() {
    let r = Repo::new(
        Arc::new(MemoryBlobStore::new()),
        Arc::new(MemoryMetaStore::new()),
    );
    let ids = chain(&r, 4).await;
    // A branch at ids[2], deleted again.
    r.meta().cas_ref("topic", None, Some(ids[2])).await.unwrap();
    r.meta().cas_ref("topic", Some(ids[2]), None).await.unwrap();
    let report = r
        .retire_search_rows(
            &RetentionOptions::default(),
            now(),
            &mut RetentionState::default(),
            ok,
        )
        .await
        .unwrap();
    assert_eq!(report.deleted, 0);
    assert_eq!(report.heads, 5, "every head main held, and topic's");
}

/// The retired kind's rows are retired by the same rule.
#[tokio::test]
async fn retired_v1_rows_are_retired_too() {
    let r = Repo::new(
        Arc::new(MemoryBlobStore::new()),
        Arc::new(MemoryMetaStore::new()),
    );
    let ids = chain(&r, 3).await;
    let head = *ids.last().unwrap();
    let stray = Hash::of_blob(b"a blob only an old server indexed");
    r.meta()
        .put_derived(RETIRED_BLOB_KIND, &stray, Bytes::from_static(&[1]))
        .await
        .unwrap();
    for b in blobs_of(&r, head).await {
        r.meta()
            .put_derived(RETIRED_BLOB_KIND, &b, Bytes::from_static(&[1]))
            .await
            .unwrap();
    }
    r.retire_search_rows(&at_once(), later(), &mut RetentionState::default(), ok)
        .await
        .unwrap();
    let v1: HashSet<Hash> = r
        .meta()
        .list_derived(RETIRED_BLOB_KIND, None, usize::MAX)
        .await
        .unwrap()
        .into_iter()
        .map(|(k, _)| k)
        .collect();
    assert_eq!(v1, blobs_of(&r, head).await);
}

/// A check that fails stops the pass before it deletes anything.
#[tokio::test]
async fn a_failed_check_deletes_nothing() {
    let r = Repo::new(
        Arc::new(MemoryBlobStore::new()),
        Arc::new(MemoryMetaStore::new()),
    );
    chain(&r, 3).await;
    let before = blob_rows(&r).await;
    let lost = || Err(leep_core::Error::Conflict("lost the lease".into()));
    assert!(r
        .retire_search_rows(&at_once(), later(), &mut RetentionState::default(), lost)
        .await
        .is_err());
    assert_eq!(blob_rows(&r).await, before);
}

/// When the hook runs, relative to a pass's delete.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum When {
    /// While the pass lists the keys it may delete.
    Listing,
    /// Inside the delete, just before it takes effect.
    Deleting,
}

/// A store that moves `main` back to `revert` once, at `when`: a land of
/// old content racing the pass.
struct Racing {
    inner: Arc<MemoryMetaStore>,
    when: When,
    revert: Mutex<Option<(ChangesetId, ChangesetId)>>,
    /// A delete fires the hook only if it names this blob.
    target: Mutex<Option<Hash>>,
    /// Writes of directory filters fail (a derivation that cannot finish).
    fail_filters: std::sync::atomic::AtomicBool,
}

impl Racing {
    async fn fire(&self, at: When) {
        if at != self.when {
            return;
        }
        let Some((from, to)) = self.revert.lock().unwrap().take() else {
            return;
        };
        assert!(self
            .inner
            .cas_ref("main", Some(from), Some(to))
            .await
            .unwrap());
    }
}

#[async_trait::async_trait]
impl MetaStore for Racing {
    async fn put_changeset(&self, cs: &Changeset) -> Result<ChangesetId> {
        self.inner.put_changeset(cs).await
    }
    async fn get_changeset(&self, id: &ChangesetId) -> Result<Option<Changeset>> {
        self.inner.get_changeset(id).await
    }
    async fn list_changesets(
        &self,
        after: Option<ChangesetId>,
        limit: usize,
    ) -> Result<Vec<ChangesetId>> {
        self.inner.list_changesets(after, limit).await
    }
    async fn get_ref(&self, name: &str) -> Result<Option<ChangesetId>> {
        self.inner.get_ref(name).await
    }
    async fn cas_ref_logged(
        &self,
        name: &str,
        expected: Option<ChangesetId>,
        new: Option<ChangesetId>,
        ctx: &leep_core::RefUpdateContext,
    ) -> Result<bool> {
        self.inner.cas_ref_logged(name, expected, new, ctx).await
    }
    async fn ref_log(
        &self,
        name: Option<&str>,
        before_seq: Option<u64>,
        limit: usize,
    ) -> Result<Vec<leep_core::RefLogEntry>> {
        self.inner.ref_log(name, before_seq, limit).await
    }
    async fn list_refs(&self) -> Result<BTreeMap<String, ChangesetId>> {
        self.inner.list_refs().await
    }
    async fn get_derived(&self, kind: &str, key: &Hash) -> Result<Option<Bytes>> {
        self.inner.get_derived(kind, key).await
    }
    async fn get_derived_many(&self, kind: &str, keys: &[Hash]) -> Result<Vec<Option<Bytes>>> {
        self.inner.get_derived_many(kind, keys).await
    }
    async fn put_derived(&self, kind: &str, key: &Hash, value: Bytes) -> Result<()> {
        self.inner.put_derived(kind, key, value).await
    }
    async fn put_derived_if_absent(&self, kind: &str, key: &Hash, value: Bytes) -> Result<Bytes> {
        self.inner.put_derived_if_absent(kind, key, value).await
    }
    async fn put_derived_many(&self, rows: &[leep_core::DerivedRow]) -> Result<()> {
        if self.fail_filters.load(std::sync::atomic::Ordering::Relaxed)
            && rows.iter().any(|r| r.kind == TREE_KIND)
        {
            return Err(leep_core::Error::Storage(
                "filters cannot be written".into(),
            ));
        }
        self.inner.put_derived_many(rows).await
    }
    async fn list_derived(
        &self,
        kind: &str,
        after: Option<Hash>,
        limit: usize,
    ) -> Result<Vec<(Hash, Bytes)>> {
        self.inner.list_derived(kind, after, limit).await
    }
    async fn list_derived_keys(
        &self,
        kind: &str,
        after: Option<Hash>,
        limit: usize,
    ) -> Result<Vec<Hash>> {
        let keys = self.inner.list_derived_keys(kind, after, limit).await?;
        self.fire(When::Listing).await;
        Ok(keys)
    }
    async fn estimate_derived(&self, kind: &str) -> Result<leep_core::RowCount> {
        self.inner.estimate_derived(kind).await
    }
    async fn delete_derived_keys(&self, kinds: &[&str], keys: &[Hash]) -> Result<u64> {
        let target = *self.target.lock().unwrap();
        if target.is_some_and(|t| keys.contains(&t)) {
            self.fire(When::Deleting).await;
        }
        self.inner.delete_derived_keys(kinds, keys).await
    }

    async fn cas_derived(
        &self,
        kind: &str,
        key: &Hash,
        expected: Option<&[u8]>,
        new: Bytes,
    ) -> Result<bool> {
        self.inner.cas_derived(kind, key, expected, new).await
    }
}

/// A land of old content racing a pass, before it deletes or during the
/// delete, never leaves the new head without a row: the pass reads the refs
/// before and after each delete, keeps what a new head holds, and derives
/// again what it deleted that one holds.
#[tokio::test]
async fn a_head_that_appears_during_a_pass_keeps_every_row() {
    for when in [When::Listing, When::Deleting] {
        let meta = Arc::new(MemoryMetaStore::new());
        let racing = Arc::new(Racing {
            inner: meta.clone(),
            when,
            revert: Mutex::new(None),
            target: Mutex::new(None),
            fail_filters: Default::default(),
        });
        let r = Repo::new(Arc::new(MemoryBlobStore::new()), racing.clone());
        let ids = chain(&r, 8).await;
        let head = *ids.last().unwrap();
        // The revert: ids[2]'s content as a new changeset on the head.
        let mut old = Files::new();
        for f in r.list_files(ids[2], "").await.unwrap() {
            let data = r.blobs().get(&f.content).await.unwrap().unwrap();
            old.insert(f.path.as_str().to_string(), (data.to_vec(), f.kind));
        }
        let revert = commit_files(&r, &[head], &old).await;
        *racing.revert.lock().unwrap() = Some((head, revert));
        // The one blob the revert brings back that the head lacks.
        let back: Vec<Hash> = blobs_of(&r, revert)
            .await
            .difference(&blobs_of(&r, head).await)
            .copied()
            .collect();
        assert_eq!(back.len(), 1);
        *racing.target.lock().unwrap() = Some(back[0]);
        let report = r
            .retire_search_rows(&at_once(), later(), &mut RetentionState::default(), ok)
            .await
            .unwrap();
        assert_eq!(
            meta.get_ref("main").await.unwrap(),
            Some(revert),
            "{when:?}"
        );
        let stored = blob_rows(&r).await;
        for b in blobs_of(&r, revert).await {
            assert!(stored.contains(&b), "{when:?}: a row the new head holds");
        }
        match when {
            When::Listing => assert_eq!(report.restored, 0, "kept, not deleted"),
            When::Deleting => assert_eq!(report.restored, 1, "derived again: {report:?}"),
        }
        // The warmer then derives the new head as usual.
        r.derive_search(revert).await.unwrap();
        assert_closed(&r, r.root_tree(revert).await.unwrap(), "revert").await;
    }
}

/// A restore asks the pass's lease too: a pass that lost it after a delete
/// writes no restore, leaves the row pending, and the next pass restores
/// it first.
#[tokio::test]
async fn a_lost_lease_leaves_the_restore_to_the_next_pass() {
    let meta = Arc::new(MemoryMetaStore::new());
    let racing = Arc::new(Racing {
        inner: meta.clone(),
        when: When::Deleting,
        revert: Mutex::new(None),
        target: Mutex::new(None),
        fail_filters: Default::default(),
    });
    let r = Repo::new(Arc::new(MemoryBlobStore::new()), racing.clone());
    let ids = chain(&r, 8).await;
    let head = *ids.last().unwrap();
    let mut old = Files::new();
    for f in r.list_files(ids[2], "").await.unwrap() {
        let data = r.blobs().get(&f.content).await.unwrap().unwrap();
        old.insert(f.path.as_str().to_string(), (data.to_vec(), f.kind));
    }
    let revert = commit_files(&r, &[head], &old).await;
    *racing.revert.lock().unwrap() = Some((head, revert));
    let back: Vec<Hash> = blobs_of(&r, revert)
        .await
        .difference(&blobs_of(&r, head).await)
        .copied()
        .collect();
    assert_eq!(back.len(), 1);
    *racing.target.lock().unwrap() = Some(back[0]);
    // Lost once the revert raced the delete.
    let check = {
        let racing = racing.clone();
        move || {
            if racing.revert.lock().unwrap().is_none() {
                Err(leep_core::Error::Conflict("lost the lease".into()))
            } else {
                Ok(())
            }
        }
    };
    let mut state = RetentionState::default();
    let got = r
        .retire_search_rows(&at_once(), later(), &mut state, check)
        .await;
    assert!(
        matches!(&got, Err(e) if e.to_string().contains("lost the lease")),
        "{got:?}"
    );
    assert!(!blob_rows(&r).await.contains(&back[0]), "restored unasked");
    let next = r
        .retire_search_rows(&at_once(), later(), &mut state, ok)
        .await
        .unwrap();
    assert_eq!(next.restored, 1, "{next:?}");
    assert!(blob_rows(&r).await.contains(&back[0]));
}

/// A head whose directory filters are stored but whose blob rows are not
/// (a branch from content older than the window, a rollback, a dropped
/// kind) gets its rows back from the backfill, a bounded number a pass,
/// and a pass with nothing new to do is skipped.
#[tokio::test]
async fn the_backfill_restores_rows_under_stored_filters() {
    let r = Repo::new(
        Arc::new(MemoryBlobStore::new()),
        Arc::new(MemoryMetaStore::new()),
    );
    let ids = chain(&r, 3).await;
    let head = *ids.last().unwrap();
    let all: Vec<Hash> = blob_rows(&r).await.into_iter().collect();
    r.meta()
        .delete_derived_keys(&[BLOB_KIND], &all)
        .await
        .unwrap();
    // The warmer finds the root's filter stored and derives nothing.
    assert_eq!(r.derive_search(head).await.unwrap().blob_rows, 0);
    assert!(blob_rows(&r).await.is_empty());
    let opts = RetentionOptions {
        backfill_rows: 8,
        ..RetentionOptions::default()
    };
    let mut state = RetentionState::default();
    let first = r
        .retire_search_rows(&opts, now(), &mut state, ok)
        .await
        .unwrap();
    assert_eq!(first.backfilled, 8, "bounded: {first:?}");
    let mut passes = 1;
    loop {
        let rep = r
            .retire_search_rows(&opts, now(), &mut state, ok)
            .await
            .unwrap();
        passes += 1;
        if rep.backfilled == 0 {
            break;
        }
        assert!(passes < 10);
    }
    assert_eq!(blob_rows(&r).await, blobs_of(&r, head).await);
    assert_closed(&r, r.root_tree(head).await.unwrap(), "backfilled").await;
    let quiet = r
        .retire_search_rows(&opts, now(), &mut state, ok)
        .await
        .unwrap();
    assert!(quiet.skipped, "{quiet:?}");
    // A land wakes it up again.
    let one = Files::from([("new.rs".to_string(), file("fn x() {}\n"))]);
    let next = commit_files(&r, &[head], &one).await;
    r.meta()
        .cas_ref("main", Some(head), Some(next))
        .await
        .unwrap();
    let woke = r
        .retire_search_rows(&opts, now(), &mut state, ok)
        .await
        .unwrap();
    assert!(!woke.skipped);
}

/// Every directory filter row in the store.
async fn filter_rows(r: &Repo) -> Vec<Hash> {
    r.meta()
        .list_derived(TREE_KIND, None, usize::MAX)
        .await
        .unwrap()
        .into_iter()
        .map(|(k, _)| k)
        .collect()
}

/// A head whose directory filters are gone (removed at rest) gets them
/// back from the backfill, whole subtrees closed, only when the pass is
/// asked to derive filters; a pass without filters leaves them missing.
#[tokio::test]
async fn the_backfill_derives_missing_directory_filters() {
    let r = Repo::new(
        Arc::new(MemoryBlobStore::new()),
        Arc::new(MemoryMetaStore::new()),
    );
    let ids = chain(&r, 3).await;
    let head = *ids.last().unwrap();
    let root = r.root_tree(head).await.unwrap();
    let all = filter_rows(&r).await;
    r.meta()
        .delete_derived_keys(&[TREE_KIND], &all)
        .await
        .unwrap();

    let without = r
        .retire_search_rows(
            &RetentionOptions::default(),
            now(),
            &mut RetentionState::default(),
            ok,
        )
        .await
        .unwrap();
    assert_eq!(without.filters, 0, "{without:?}");
    assert!(filter_rows(&r).await.is_empty());

    let opts = RetentionOptions {
        filters: true,
        ..RetentionOptions::default()
    };
    let mut state = RetentionState::default();
    let with = r
        .retire_search_rows(&opts, now(), &mut state, ok)
        .await
        .unwrap();
    // The root, `src` and its four directories.
    assert_eq!(with.filters, 6, "{with:?}");
    assert_eq!(with.backfill_failed, 0, "{with:?}");
    assert_eq!(assert_closed(&r, root, "filters backfilled").await, 6);
    // Every filter is there, so the warmer has nothing left to derive.
    assert_eq!(r.derive_search(head).await.unwrap().tree_rows, 0);
    let quiet = r
        .retire_search_rows(&opts, now(), &mut state, ok)
        .await
        .unwrap();
    assert!(quiet.skipped, "{quiet:?}");
}

/// A head with a blob that cannot be read (its bytes lost, its row and
/// the filters above it gone) neither stops the pass nor its deletes: the
/// directories beside it get their filters, the failures are counted, and
/// once the blob is back the next pass finishes. The warning is checked in
/// `tests/retention_warning.rs`, alone in its process.
#[tokio::test]
async fn an_unreadable_blob_does_not_stop_the_pass() {
    let blobs = Arc::new(MemoryBlobStore::new());
    let r = Repo::new(blobs.clone(), Arc::new(MemoryMetaStore::new()));
    let ids = chain(&r, 3).await;
    let head = *ids.last().unwrap();
    let root = r.root_tree(head).await.unwrap();
    let lost = r
        .list_files(head, "")
        .await
        .unwrap()
        .into_iter()
        .find(|f| f.path.as_str() == "src/d2/f0.rs")
        .unwrap()
        .content;
    let bytes = r.blobs().get(&lost).await.unwrap().unwrap();
    leep_core::BlobStore::delete(&*blobs, &lost).await.unwrap();
    r.meta()
        .delete_derived_keys(&[BLOB_KIND], &[lost])
        .await
        .unwrap();
    let all = filter_rows(&r).await;
    r.meta()
        .delete_derived_keys(&[TREE_KIND], &all)
        .await
        .unwrap();

    let opts = RetentionOptions {
        filters: true,
        ..at_once()
    };
    let mut state = RetentionState::default();
    let first = r
        .retire_search_rows(&opts, later(), &mut state, ok)
        .await
        .unwrap();
    // The rows of the three versions no head holds.
    assert_eq!(first.deleted, 3, "{first:?}");
    // The root, `src` and `src/d2` above the blob, and the blob itself.
    assert_eq!(first.backfill_failed, 4, "{first:?}");
    // `src/d0`, `src/d1` and `src/d3`.
    assert_eq!(first.filters, 3, "{first:?}");
    assert_eq!(assert_closed(&r, root, "beside the lost blob").await, 3);

    leep_core::BlobStore::put(&*blobs, bytes).await.unwrap();
    let second = r
        .retire_search_rows(&opts, later(), &mut state, ok)
        .await
        .unwrap();
    assert!(!second.skipped, "an unfinished backfill runs again");
    assert_eq!(second.backfill_failed, 0, "{second:?}");
    assert_eq!(second.filters, 3, "{second:?}");
    assert_eq!(assert_closed(&r, root, "blob back").await, 6);
    assert_eq!(blob_rows(&r).await, blobs_of(&r, head).await);
}

/// A pass whose backfill could not derive a blob's row leaves it
/// unfinished: the next pass runs although nothing moved and nothing was
/// deleted, and tries again.
#[tokio::test]
async fn a_failed_blob_row_keeps_the_next_pass_running() {
    let blobs = Arc::new(MemoryBlobStore::new());
    let r = Repo::new(blobs.clone(), Arc::new(MemoryMetaStore::new()));
    let ids = chain(&r, 3).await;
    let head = *ids.last().unwrap();
    let lost = r
        .list_files(head, "")
        .await
        .unwrap()
        .into_iter()
        .find(|f| f.path.as_str() == "src/d2/f0.rs")
        .unwrap()
        .content;
    leep_core::BlobStore::delete(&*blobs, &lost).await.unwrap();
    r.meta()
        .delete_derived_keys(&[BLOB_KIND], &[lost])
        .await
        .unwrap();
    let opts = RetentionOptions::default();
    let mut state = RetentionState::default();
    for pass in 0..3 {
        let rep = r
            .retire_search_rows(&opts, now(), &mut state, ok)
            .await
            .unwrap();
        assert!(!rep.skipped, "pass {pass}: {rep:?}");
        assert_eq!(rep.deleted, 0, "pass {pass}: {rep:?}");
        assert_eq!(rep.backfill_failed, 1, "pass {pass}: {rep:?}");
    }
}

/// The same for directory filters that cannot be written: every pass
/// runs and counts them until they are stored.
#[tokio::test]
async fn failed_filters_keep_the_next_pass_running() {
    let meta = Arc::new(MemoryMetaStore::new());
    let racing = Arc::new(Racing {
        inner: meta.clone(),
        when: When::Listing,
        revert: Mutex::new(None),
        target: Mutex::new(None),
        fail_filters: Default::default(),
    });
    let r = Repo::new(Arc::new(MemoryBlobStore::new()), racing.clone());
    let ids = chain(&r, 3).await;
    let root = r.root_tree(*ids.last().unwrap()).await.unwrap();
    let all = filter_rows(&r).await;
    r.meta()
        .delete_derived_keys(&[TREE_KIND], &all)
        .await
        .unwrap();
    racing
        .fail_filters
        .store(true, std::sync::atomic::Ordering::Relaxed);
    let opts = RetentionOptions {
        filters: true,
        ..RetentionOptions::default()
    };
    let mut state = RetentionState::default();
    for pass in 0..3 {
        let rep = r
            .retire_search_rows(&opts, now(), &mut state, ok)
            .await
            .unwrap();
        assert!(!rep.skipped, "pass {pass}: {rep:?}");
        assert_eq!(rep.deleted, 0, "pass {pass}: {rep:?}");
        // The root, `src` and its four directories.
        assert_eq!(rep.backfill_failed, 6, "pass {pass}: {rep:?}");
        assert!(!state.backfilled(), "pass {pass}: a failed filter finished");
    }
    racing
        .fail_filters
        .store(false, std::sync::atomic::Ordering::Relaxed);
    let done = r
        .retire_search_rows(&opts, now(), &mut state, ok)
        .await
        .unwrap();
    assert_eq!(done.filters, 6, "{done:?}");
    assert!(state.backfilled());
    assert_eq!(assert_closed(&r, root, "filters written").await, 6);
    let quiet = r
        .retire_search_rows(&opts, now(), &mut state, ok)
        .await
        .unwrap();
    assert!(quiet.skipped, "{quiet:?}");
}

/// A root the backfill checked before, whose filters went while it was
/// not a head (an expiry, a `repair drop`), is asked about again when it
/// is a head again, and its filters derived.
#[tokio::test]
async fn a_checked_root_whose_filters_went_is_derived_again() {
    let r = Repo::new(
        Arc::new(MemoryBlobStore::new()),
        Arc::new(MemoryMetaStore::new()),
    );
    let ids = chain(&r, 3).await;
    let head = *ids.last().unwrap();
    let root = r.root_tree(head).await.unwrap();
    let opts = RetentionOptions {
        filters: true,
        ..RetentionOptions::default()
    };
    let mut state = RetentionState::default();
    let first = r
        .retire_search_rows(&opts, now(), &mut state, ok)
        .await
        .unwrap();
    assert_eq!(first.filters, 0, "{first:?}");
    assert!(r
        .meta()
        .cas_ref("main", Some(head), Some(ids[0]))
        .await
        .unwrap());
    r.retire_search_rows(&opts, now(), &mut state, ok)
        .await
        .unwrap();
    let all = filter_rows(&r).await;
    r.meta()
        .delete_derived_keys(&[TREE_KIND], &all)
        .await
        .unwrap();
    assert!(r
        .meta()
        .cas_ref("main", Some(ids[0]), Some(head))
        .await
        .unwrap());
    let back = r
        .retire_search_rows(&opts, now(), &mut state, ok)
        .await
        .unwrap();
    assert_eq!(back.filters, 6, "{back:?}");
    assert_eq!(assert_closed(&r, root, "head again").await, 6);
}

/// A root filter stored as a patch on a keyframe that is gone (keyframes
/// expire at rest, ADR 0109) counts as missing, even while this process
/// still caches the keyframe: the backfill derives the root again, and
/// the quiet check finds nothing missing after.
#[tokio::test]
async fn a_root_patched_on_a_gone_keyframe_is_derived_again() {
    let r = Repo::new(
        Arc::new(MemoryBlobStore::new()),
        Arc::new(MemoryMetaStore::new()),
    );
    let ids = chain(&r, 3).await;
    let head = *ids.last().unwrap();
    let root = r.root_tree(head).await.unwrap();
    let row = r
        .meta()
        .get_derived(TREE_KIND, &root)
        .await
        .unwrap()
        .unwrap();
    let TreeRow::Patch(p) = TreeRow::parse(&row).unwrap() else {
        panic!("the head's root filter is not a patch")
    };
    // A search caches the root's filter and its keyframe.
    let found = r.search(head, &SearchQuery::new("edit_2")).await.unwrap();
    assert_eq!(found.matches.len(), 1);
    let opts = RetentionOptions {
        filters: true,
        ..RetentionOptions::default()
    };
    let mut state = RetentionState::default();
    let first = r
        .retire_search_rows(&opts, now(), &mut state, ok)
        .await
        .unwrap();
    assert_eq!(first.filters, 0, "{first:?}");
    r.meta()
        .delete_derived_keys(&[KEYFRAME_KIND], &[p.base])
        .await
        .unwrap();
    let back = r
        .retire_search_rows(&opts, now(), &mut state, ok)
        .await
        .unwrap();
    assert!(!back.skipped, "{back:?}");
    assert!(back.filters >= 1, "{back:?}");
    assert_eq!(back.backfill_failed, 0, "{back:?}");
    assert_closed(&r, root, "root derived again").await;
    let quiet = r
        .retire_search_rows(&opts, now(), &mut state, ok)
        .await
        .unwrap();
    assert!(quiet.skipped, "{quiet:?}");
    let found = r.search(head, &SearchQuery::new("edit_2")).await.unwrap();
    assert_eq!(found.matches.len(), 1);
}

/// Nodes checked before are checked again a day later: a blob row
/// removed under a stored filter since is found and derived.
#[tokio::test]
async fn a_day_later_checked_nodes_are_checked_again() {
    let r = Repo::new(
        Arc::new(MemoryBlobStore::new()),
        Arc::new(MemoryMetaStore::new()),
    );
    let ids = chain(&r, 3).await;
    let head = *ids.last().unwrap();
    let opts = RetentionOptions::default();
    let mut state = RetentionState::default();
    r.retire_search_rows(&opts, now(), &mut state, ok)
        .await
        .unwrap();
    let gone = *blobs_of(&r, head).await.iter().next().unwrap();
    r.meta()
        .delete_derived_keys(&[BLOB_KIND], &[gone])
        .await
        .unwrap();
    let quiet = r
        .retire_search_rows(&opts, now(), &mut state, ok)
        .await
        .unwrap();
    assert!(quiet.skipped, "{quiet:?}");
    state.as_if_a_day_passed();
    let later = r
        .retire_search_rows(&opts, now(), &mut state, ok)
        .await
        .unwrap();
    assert!(!later.skipped, "{later:?}");
    assert_eq!(later.backfilled, 1, "{later:?}");
    assert!(blob_rows(&r).await.contains(&gone));
}

/// Filter derivations count against the row budget: past it the pass
/// leaves the other heads' filters to the next pass, and still deletes.
#[tokio::test]
async fn the_backfill_yields_past_its_row_budget() {
    let r = Repo::new(
        Arc::new(MemoryBlobStore::new()),
        Arc::new(MemoryMetaStore::new()),
    );
    let ids = chain(&r, 3).await;
    let head = *ids.last().unwrap();
    r.meta().cas_ref("old", None, Some(ids[0])).await.unwrap();
    let all = filter_rows(&r).await;
    r.meta()
        .delete_derived_keys(&[TREE_KIND], &all)
        .await
        .unwrap();
    let opts = RetentionOptions {
        filters: true,
        backfill_rows: 1,
        ..at_once()
    };
    let mut state = RetentionState::default();
    let first = r
        .retire_search_rows(&opts, later(), &mut state, ok)
        .await
        .unwrap();
    // Some of the 9 filters (6 for the head, and the 3 above `src/d1`
    // that differ for the other head): a derivation stops at its first
    // write past the budget, leaving whole subtrees stored.
    assert!(first.filters > 0 && first.filters < 9, "{first:?}");
    assert_eq!(first.backfill_failed, 0, "{first:?}");
    // The two versions of `src/d1/f1.rs` between them.
    assert_eq!(first.deleted, 2, "{first:?}");
    assert!(
        !state.backfilled(),
        "a deferred filter finished the backfill"
    );
    let mut filters = first.filters;
    for pass in 1.. {
        let rep = r
            .retire_search_rows(&opts, later(), &mut state, ok)
            .await
            .unwrap();
        if filters == 9 {
            assert!(rep.skipped, "{rep:?}");
            break;
        }
        assert!(!rep.skipped && rep.filters > 0, "pass {pass}: {rep:?}");
        filters += rep.filters;
        assert_eq!(state.backfilled(), filters == 9, "pass {pass}: {rep:?}");
        assert!(pass < 9, "{rep:?}");
    }
    assert_eq!(filters, 9);
    for id in [head, ids[0]] {
        let root = r.root_tree(id).await.unwrap();
        assert_eq!(assert_closed(&r, root, "both heads").await, 6);
    }
}

/// A pass that loses its lease while a filter derivation runs stops before
/// that derivation's next write: nothing is written over rows a `repair
/// drop` that took the lease may be removing, and the pass fails instead
/// of counting every directory below as a failure.
#[tokio::test]
async fn a_lost_lease_stops_the_next_filter_write() {
    let r = Repo::new(
        Arc::new(MemoryBlobStore::new()),
        Arc::new(MemoryMetaStore::new()),
    );
    let ids = chain(&r, 3).await;
    let all = filter_rows(&r).await;
    r.meta()
        .delete_derived_keys(&[TREE_KIND], &all)
        .await
        .unwrap();
    let opts = RetentionOptions {
        filters: true,
        ..RetentionOptions::default()
    };
    // Held when the derivation starts, lost by its first write.
    let left = Arc::new(std::sync::atomic::AtomicUsize::new(1));
    let check = {
        let left = left.clone();
        move || {
            use std::sync::atomic::Ordering::SeqCst;
            match left.fetch_update(SeqCst, SeqCst, |n| n.checked_sub(1)) {
                Ok(_) => Ok(()),
                Err(_) => Err(leep_core::Error::Conflict("lost the lease".into())),
            }
        }
    };
    let err = r
        .retire_search_rows(&opts, now(), &mut RetentionState::default(), check)
        .await
        .unwrap_err();
    assert!(err.to_string().contains("lost the lease"), "{err}");
    assert!(filter_rows(&r).await.is_empty());
    let root = r.root_tree(*ids.last().unwrap()).await.unwrap();
    assert_eq!(assert_closed(&r, root, "lease lost").await, 0);
}

/// Filters dropped with no ref moving (a `repair drop`): the next pass,
/// with the same state, is not skipped and derives them again.
#[tokio::test]
async fn filters_dropped_under_a_quiet_store_are_derived_again() {
    let r = Repo::new(
        Arc::new(MemoryBlobStore::new()),
        Arc::new(MemoryMetaStore::new()),
    );
    let ids = chain(&r, 3).await;
    let root = r.root_tree(*ids.last().unwrap()).await.unwrap();
    let opts = RetentionOptions {
        filters: true,
        ..RetentionOptions::default()
    };
    let mut state = RetentionState::default();
    r.retire_search_rows(&opts, now(), &mut state, ok)
        .await
        .unwrap();
    let quiet = r
        .retire_search_rows(&opts, now(), &mut state, ok)
        .await
        .unwrap();
    assert!(quiet.skipped, "{quiet:?}");
    let all = filter_rows(&r).await;
    r.meta()
        .delete_derived_keys(&[TREE_KIND], &all)
        .await
        .unwrap();
    let woke = r
        .retire_search_rows(&opts, now(), &mut state, ok)
        .await
        .unwrap();
    assert!(!woke.skipped, "{woke:?}");
    assert_eq!(woke.filters, 6, "{woke:?}");
    assert_eq!(assert_closed(&r, root, "dropped and back").await, 6);
}

/// A lease lost during a root's filter derivation fails the pass, even
/// with nothing below the root to ask about: not counted as a derivation
/// that failed and left to the deletes.
#[tokio::test]
async fn a_lost_lease_fails_the_pass_rather_than_the_derivation() {
    let r = Repo::new(
        Arc::new(MemoryBlobStore::new()),
        Arc::new(MemoryMetaStore::new()),
    );
    let flat = Files::from([
        ("a.rs".into(), file("fn a() { needle_a }\n")),
        ("b.rs".into(), file("fn b() { needle_b }\n")),
    ]);
    let id = commit_files(&r, &[], &flat).await;
    r.meta().cas_ref("main", None, Some(id)).await.unwrap();
    r.derive_search(id).await.unwrap();
    let all = filter_rows(&r).await;
    r.meta()
        .delete_derived_keys(&[TREE_KIND], &all)
        .await
        .unwrap();
    let opts = RetentionOptions {
        filters: true,
        ..RetentionOptions::default()
    };
    let left = Arc::new(std::sync::atomic::AtomicUsize::new(1));
    let check = move || {
        use std::sync::atomic::Ordering::SeqCst;
        match left.fetch_update(SeqCst, SeqCst, |n| n.checked_sub(1)) {
            Ok(_) => Ok(()),
            Err(_) => Err(leep_core::Error::Conflict("lost the lease".into())),
        }
    };
    let got = r
        .retire_search_rows(&opts, now(), &mut RetentionState::default(), check)
        .await;
    assert!(
        matches!(&got, Err(e) if e.to_string().contains("lost the lease")),
        "{got:?}"
    );
    assert!(filter_rows(&r).await.is_empty());
}

/// Below a root whose filter cannot be derived, directories checked by an
/// earlier pass are asked again: their filters may have gone with the
/// root's, and those that can be derived are.
#[tokio::test]
async fn directories_below_a_failed_root_are_asked_again() {
    let blobs = Arc::new(MemoryBlobStore::new());
    let r = Repo::new(blobs.clone(), Arc::new(MemoryMetaStore::new()));
    let ids = chain(&r, 3).await;
    let head = *ids.last().unwrap();
    let root = r.root_tree(head).await.unwrap();
    let opts = RetentionOptions {
        filters: true,
        ..RetentionOptions::default()
    };
    let mut state = RetentionState::default();
    r.retire_search_rows(&opts, now(), &mut state, ok)
        .await
        .unwrap();
    let lost = r
        .list_files(head, "")
        .await
        .unwrap()
        .into_iter()
        .find(|f| f.path.as_str() == "src/d2/f0.rs")
        .unwrap()
        .content;
    leep_core::BlobStore::delete(&*blobs, &lost).await.unwrap();
    r.meta()
        .delete_derived_keys(&[BLOB_KIND], &[lost])
        .await
        .unwrap();
    let all = filter_rows(&r).await;
    r.meta()
        .delete_derived_keys(&[TREE_KIND], &all)
        .await
        .unwrap();
    let rep = r
        .retire_search_rows(&opts, now(), &mut state, ok)
        .await
        .unwrap();
    // `src/d0`, `src/d1` and `src/d3`; the root, `src`, `src/d2` and the
    // blob fail.
    assert_eq!(rep.filters, 3, "{rep:?}");
    assert_eq!(rep.backfill_failed, 4, "{rep:?}");
    assert_eq!(assert_closed(&r, root, "below a failed root").await, 3);
}

/// A drop of search kinds holds the retention's lease: refused while a
/// pass holds it, and no pass runs while the drop holds it. A drop of
/// other kinds does not need it.
#[tokio::test]
async fn a_drop_of_search_kinds_holds_the_retention_lease() {
    use super::retention::{lease_key, retention_pass, DropFence};
    use crate::integrity::{drop_kinds, drop_kinds_holding, Quiet};
    let meta: Arc<dyn MetaStore> = Arc::new(MemoryMetaStore::new());
    let r = Repo::new(Arc::new(MemoryBlobStore::new()), meta.clone());
    chain(&r, 3).await;
    let held = crate::gc_lease::GcLease::acquire_key(&meta, lease_key(), "search-retention")
        .await
        .unwrap()
        .expect("memory store has leases");
    let err = drop_kinds(&r, &[TREE_KIND], false, &Quiet)
        .await
        .unwrap_err();
    assert!(
        matches!(err, leep_core::Error::Conflict(_))
            && err.to_string().contains("search retention"),
        "{err}"
    );
    assert!(!filter_rows(&r).await.is_empty(), "nothing dropped");
    drop_kinds(&r, &["blame-v3"], false, &Quiet).await.unwrap();
    held.release().await.unwrap();

    // Another drop holding it is named as such.
    let other = DropFence::take(&r, super::retention::DROP_JOB)
        .await
        .unwrap();
    let err = drop_kinds(&r, &[TREE_KIND], false, &Quiet)
        .await
        .unwrap_err();
    assert!(err.to_string().contains("another repair drop"), "{err}");
    other.release().await.unwrap();

    let fence = DropFence::take(&r, "repair-drop").await.unwrap();
    let mut state = RetentionState::default();
    let busy = retention_pass(&r, &at_once(), later(), &mut state)
        .await
        .unwrap();
    assert!(busy.is_none(), "a pass runs beside the drop");
    drop_kinds_holding(&r, &[TREE_KIND], false, &Quiet, Some(fence))
        .await
        .unwrap();
    assert!(filter_rows(&r).await.is_empty());
    // Released when the drop ends.
    let ran = retention_pass(&r, &at_once(), later(), &mut state)
        .await
        .unwrap();
    assert!(ran.is_some());
}

/// One server at a time runs a pass: while another holds the lease, a
/// pass deletes nothing and says so; once it is released, the pass runs.
#[tokio::test]
async fn a_pass_waits_for_the_lease_another_server_holds() {
    let meta: Arc<dyn MetaStore> = Arc::new(MemoryMetaStore::new());
    let blobs = Arc::new(MemoryBlobStore::new());
    let one = Repo::new(blobs.clone(), meta.clone());
    let other = Repo::new(blobs, meta.clone());
    chain(&one, 3).await;
    let before = blob_rows(&one).await;
    let held = crate::gc_lease::GcLease::acquire_key(
        &meta,
        super::retention::lease_key(),
        "search-retention",
    )
    .await
    .unwrap()
    .expect("memory store has leases");
    let mut state = RetentionState::default();
    let busy = super::retention::retention_pass(&other, &at_once(), later(), &mut state)
        .await
        .unwrap();
    assert!(busy.is_none());
    assert_eq!(blob_rows(&one).await, before);
    held.release().await.unwrap();
    let ran = super::retention::retention_pass(&other, &at_once(), later(), &mut state)
        .await
        .unwrap()
        .expect("the lease is free");
    assert_eq!(ran.deleted, 3);
}

/// Dropping the retired kind copies its rows to `blob-trigrams-v2` first:
/// a file unchanged since the upgrade has only its v1 row, and the
/// directory filters above it stay, so nothing would derive it again.
#[tokio::test]
async fn dropping_v1_rows_copies_them_to_v2_first() {
    let r = Repo::new(
        Arc::new(MemoryBlobStore::new()),
        Arc::new(MemoryMetaStore::new()),
    );
    let ids = chain(&r, 2).await;
    let head = *ids.last().unwrap();
    // What an older server left: v1 rows only.
    let v2 = r
        .meta()
        .list_derived(BLOB_KIND, None, usize::MAX)
        .await
        .unwrap();
    for (k, v) in &v2 {
        r.meta()
            .put_derived(RETIRED_BLOB_KIND, k, v.clone())
            .await
            .unwrap();
    }
    let keys: Vec<Hash> = v2.iter().map(|(k, _)| *k).collect();
    r.meta()
        .delete_derived_keys(&[BLOB_KIND], &keys)
        .await
        .unwrap();
    let report =
        crate::integrity::drop_kinds(&r, &[RETIRED_BLOB_KIND], false, &crate::integrity::Quiet)
            .await
            .unwrap();
    assert_eq!(report.copied, v2.len() as u64);
    assert_eq!(report.rows[RETIRED_BLOB_KIND], v2.len() as u64);
    let after: Vec<(Hash, Bytes)> = r
        .meta()
        .list_derived(BLOB_KIND, None, usize::MAX)
        .await
        .unwrap();
    assert_eq!(after, v2, "the same bytes, as v2 rows");
    let fresh = Repo::new(r.blobs().clone(), r.meta().clone());
    let got = fresh
        .search(head, &SearchQuery::new("needle_2_3"))
        .await
        .unwrap();
    assert_eq!(got.matches.len(), 20);
    assert_eq!(got.stats.blob_rows_derived, 0);
}

/// One head of a flat directory of more files than two budgets, with no
/// blob rows and no filters: the backfill converges over passes. Each pass
/// derives some rows, no row is derived twice (the rows a refused flush
/// computed are dropped and computed again, never written twice), every
/// stored filter's subtree is stored after every pass, the root's filter
/// comes with the last pass, and the pass after it is skipped.
#[tokio::test]
async fn a_head_larger_than_the_budget_converges_over_passes() {
    let r = Repo::new(
        Arc::new(MemoryBlobStore::new()),
        Arc::new(MemoryMetaStore::new()),
    );
    const FILES: usize = 2 * 1024 + 77;
    let mut flat = Files::new();
    for i in 0..FILES {
        flat.insert(
            format!("f{i:05}.rs"),
            file(&format!("fn f{i}() {{ n{i} }}\n")),
        );
    }
    let id = commit_files(&r, &[], &flat).await;
    r.meta().cas_ref("main", None, Some(id)).await.unwrap();
    r.derive_search(id).await.unwrap();
    let root = r.root_tree(id).await.unwrap();
    let rows: Vec<Hash> = blob_rows(&r).await.into_iter().collect();
    assert_eq!(rows.len(), FILES);
    r.meta()
        .delete_derived_keys(&[BLOB_KIND], &rows)
        .await
        .unwrap();
    let all = filter_rows(&r).await;
    r.meta()
        .delete_derived_keys(&[TREE_KIND], &all)
        .await
        .unwrap();
    let opts = RetentionOptions {
        filters: true,
        backfill_rows: 1024,
        ..RetentionOptions::default()
    };
    let mut state = RetentionState::default();
    let mut backfilled = 0;
    for pass in 0.. {
        assert!(pass < 10, "no convergence");
        let rep = r
            .retire_search_rows(&opts, now(), &mut state, ok)
            .await
            .unwrap();
        assert!(!rep.skipped, "pass {pass}: {rep:?}");
        assert!(rep.backfilled > 0, "pass {pass}: {rep:?}");
        assert_eq!(rep.backfill_failed, 0, "pass {pass}: {rep:?}");
        backfilled += rep.backfilled;
        assert_eq!(blob_rows(&r).await.len() as u64, backfilled, "pass {pass}");
        let closed = assert_closed(&r, root, &format!("pass {pass}")).await;
        assert_eq!(closed, rep.filters as usize, "pass {pass}: {rep:?}");
        if rep.filters > 0 {
            assert_eq!(rep.filters, 1, "pass {pass}: {rep:?}");
            assert!(state.backfilled(), "pass {pass}");
            break;
        }
        assert!(!state.backfilled(), "pass {pass}");
    }
    assert_eq!(backfilled, FILES as u64);
    let quiet = r
        .retire_search_rows(&opts, now(), &mut state, ok)
        .await
        .unwrap();
    assert!(quiet.skipped, "{quiet:?}");
}

/// The backfill's own blob rows ask the pass's lease before each write:
/// a pass that lost it writes none.
#[tokio::test]
async fn a_lost_lease_stops_the_backfills_own_rows() {
    let r = Repo::new(
        Arc::new(MemoryBlobStore::new()),
        Arc::new(MemoryMetaStore::new()),
    );
    chain(&r, 3).await;
    let all: Vec<Hash> = blob_rows(&r).await.into_iter().collect();
    r.meta()
        .delete_derived_keys(&[BLOB_KIND], &all)
        .await
        .unwrap();
    let lost = || Err(leep_core::Error::Conflict("lost the lease".into()));
    let got = r
        .retire_search_rows(
            &RetentionOptions::default(),
            now(),
            &mut RetentionState::default(),
            lost,
        )
        .await;
    assert!(
        matches!(&got, Err(e) if e.to_string().contains("lost the lease")),
        "{got:?}"
    );
    assert!(blob_rows(&r).await.is_empty());
}

/// A guard that refuses every write.
struct Refuse;

#[async_trait::async_trait]
impl crate::repo::WriteGuard for Refuse {
    async fn allowed(&self) -> bool {
        false
    }
}

/// A blob row computed by a derivation under a write guard (a directory
/// whose rows did not fit in memory reads them again) asks it first.
#[tokio::test]
async fn a_blob_row_stored_by_a_derivation_asks_its_guard() {
    let r = Repo::new(
        Arc::new(MemoryBlobStore::new()),
        Arc::new(MemoryMetaStore::new()),
    );
    let data = b"fn guarded() { needle }\n".repeat(8);
    let blob = r.blobs().put(Bytes::from(data.clone())).await.unwrap();
    let c = super::index::Counters::default();
    let guarded = r.with_write_guard(Arc::new(Refuse));
    assert!(guarded
        .blob_row_stored(blob, data.len() as u64, &c)
        .await
        .is_err());
    assert!(blob_rows(&r).await.is_empty());
    r.blob_row_stored(blob, data.len() as u64, &c)
        .await
        .unwrap();
    assert!(blob_rows(&r).await.contains(&blob));
}

/// A memory store with leases whose deletes of derived rows can fail.
struct Leased {
    inner: Arc<MemoryMetaStore>,
    fail_deletes: std::sync::atomic::AtomicBool,
}

#[async_trait::async_trait]
impl MetaStore for Leased {
    async fn put_changeset(&self, cs: &Changeset) -> Result<ChangesetId> {
        self.inner.put_changeset(cs).await
    }
    async fn get_changeset(&self, id: &ChangesetId) -> Result<Option<Changeset>> {
        self.inner.get_changeset(id).await
    }
    async fn list_changesets(
        &self,
        after: Option<ChangesetId>,
        limit: usize,
    ) -> Result<Vec<ChangesetId>> {
        self.inner.list_changesets(after, limit).await
    }
    async fn get_ref(&self, name: &str) -> Result<Option<ChangesetId>> {
        self.inner.get_ref(name).await
    }
    async fn cas_ref_logged(
        &self,
        name: &str,
        expected: Option<ChangesetId>,
        new: Option<ChangesetId>,
        ctx: &leep_core::RefUpdateContext,
    ) -> Result<bool> {
        self.inner.cas_ref_logged(name, expected, new, ctx).await
    }
    async fn ref_log(
        &self,
        name: Option<&str>,
        before_seq: Option<u64>,
        limit: usize,
    ) -> Result<Vec<leep_core::RefLogEntry>> {
        self.inner.ref_log(name, before_seq, limit).await
    }
    async fn list_refs(&self) -> Result<BTreeMap<String, ChangesetId>> {
        self.inner.list_refs().await
    }
    async fn get_derived(&self, kind: &str, key: &Hash) -> Result<Option<Bytes>> {
        self.inner.get_derived(kind, key).await
    }
    async fn get_derived_many(&self, kind: &str, keys: &[Hash]) -> Result<Vec<Option<Bytes>>> {
        self.inner.get_derived_many(kind, keys).await
    }
    async fn put_derived(&self, kind: &str, key: &Hash, value: Bytes) -> Result<()> {
        self.inner.put_derived(kind, key, value).await
    }
    async fn put_derived_if_absent(&self, kind: &str, key: &Hash, value: Bytes) -> Result<Bytes> {
        self.inner.put_derived_if_absent(kind, key, value).await
    }
    async fn put_derived_many(&self, rows: &[leep_core::DerivedRow]) -> Result<()> {
        self.inner.put_derived_many(rows).await
    }
    async fn list_derived(
        &self,
        kind: &str,
        after: Option<Hash>,
        limit: usize,
    ) -> Result<Vec<(Hash, Bytes)>> {
        self.inner.list_derived(kind, after, limit).await
    }
    async fn delete_derived_step(
        &self,
        kinds: &[&str],
        cursor: Option<&[u8]>,
    ) -> Result<leep_core::DeleteStep> {
        if self.fail_deletes.load(std::sync::atomic::Ordering::Relaxed) {
            return Err(leep_core::Error::Storage("deletes fail".into()));
        }
        self.inner.delete_derived_step(kinds, cursor).await
    }
    async fn cas_derived(
        &self,
        kind: &str,
        key: &Hash,
        expected: Option<&[u8]>,
        new: Bytes,
    ) -> Result<bool> {
        self.inner.cas_derived(kind, key, expected, new).await
    }
    fn supports_leases(&self) -> bool {
        true
    }
    async fn lease(
        &self,
        key: &leep_core::LeaseKey,
        timing: leep_core::LeaseTiming,
    ) -> Result<Option<leep_core::Lease>> {
        self.inner.lease(key, timing).await
    }
    async fn acquire_lease(
        &self,
        claim: &leep_core::LeaseClaim<'_>,
        timing: leep_core::LeaseTiming,
    ) -> Result<leep_core::Lease> {
        self.inner.acquire_lease(claim, timing).await
    }
    async fn renew_leases(
        &self,
        holder: &str,
        held: &[(leep_core::LeaseKey, u64)],
        timing: leep_core::LeaseTiming,
    ) -> Result<Vec<Option<std::time::Duration>>> {
        self.inner.renew_leases(holder, held, timing).await
    }
    async fn release_lease(
        &self,
        key: &leep_core::LeaseKey,
        holder: &str,
        epoch: u64,
    ) -> Result<bool> {
        self.inner.release_lease(key, holder, epoch).await
    }
}

/// Whether the search retention's lease is live right now: read at once,
/// before a release spawned on drop could run.
async fn retention_lease_live(meta: &dyn MetaStore) -> bool {
    meta.lease(&super::retention::lease_key(), crate::gc_lease::timing())
        .await
        .unwrap()
        .is_some_and(|l| l.is_live())
}

/// A drop that fails, before or after it takes the search retention's
/// lease, gives the lease back before it returns: not left to a release
/// spawned on drop, which a process exiting at once never runs, nor to
/// the lease's TTL.
#[tokio::test]
async fn a_failed_drop_releases_the_retention_lease_at_once() {
    use super::retention::{DropFence, DROP_JOB};
    use crate::integrity::{drop_kinds, drop_kinds_holding, Quiet};
    let leased = Arc::new(Leased {
        inner: Arc::new(MemoryMetaStore::new()),
        fail_deletes: Default::default(),
    });
    let r = Repo::new(Arc::new(MemoryBlobStore::new()), leased.clone());
    chain(&r, 3).await;

    // A fence passed in, and a name refused before anything is deleted.
    let fence = DropFence::take(&r, DROP_JOB).await.unwrap();
    assert!(retention_lease_live(r.meta().as_ref()).await);
    let err = drop_kinds_holding(&r, &[TREE_KIND, "no-such-kind"], false, &Quiet, Some(fence))
        .await
        .unwrap_err();
    assert!(err.to_string().contains("no-such-kind"), "{err}");
    assert!(!retention_lease_live(r.meta().as_ref()).await);

    // The drop takes the lease itself, and a delete fails.
    leased
        .fail_deletes
        .store(true, std::sync::atomic::Ordering::Relaxed);
    let err = drop_kinds(&r, &[TREE_KIND], false, &Quiet)
        .await
        .unwrap_err();
    assert!(err.to_string().contains("deletes fail"), "{err}");
    assert!(!retention_lease_live(r.meta().as_ref()).await);
    assert!(!filter_rows(&r).await.is_empty(), "nothing dropped");
}

/// One seed of the retention fault sweep (`fault_tests`): a pass over a
/// store whose calls fail at random (deletes applied then failed among
/// them), with a land of old content racing its deletes and, now and then,
/// the server's state lost as by a restart, is retried until one pass
/// completes; then every blob of the current head has a row. Returns the
/// injected failures it met.
pub(crate) async fn retention_fault_sweep(seed: u64) -> u64 {
    use leep_testkit::{is_injected, Fault, FaultPlan, FaultyBlobStore, FaultyMetaStore, Op};
    let meta = Arc::new(MemoryMetaStore::new());
    let blobs: Arc<dyn leep_core::BlobStore> = Arc::new(MemoryBlobStore::new());
    let racing = Arc::new(Racing {
        inner: meta.clone(),
        when: When::Deleting,
        revert: Mutex::new(None),
        target: Mutex::new(None),
        fail_filters: Default::default(),
    });
    let clean = Repo::new(blobs.clone(), racing.clone());
    let ids = chain(&clean, 8).await;
    let head = *ids.last().unwrap();
    let mut old = Files::new();
    for f in clean.list_files(ids[2], "").await.unwrap() {
        let data = clean.blobs().get(&f.content).await.unwrap().unwrap();
        old.insert(f.path.as_str().to_string(), (data.to_vec(), f.kind));
    }
    let revert = commit_files(&clean, &[head], &old).await;
    let back: Vec<Hash> = blobs_of(&clean, revert)
        .await
        .difference(&blobs_of(&clean, head).await)
        .copied()
        .collect();
    *racing.revert.lock().unwrap() = Some((head, revert));
    *racing.target.lock().unwrap() = back.first().copied();

    let plan = FaultPlan::new(seed);
    plan.rate(Op::META, 60, Fault::Fail)
        .rate(&[Op::PutDerived], 80, Fault::FailAfter)
        .rate(&[Op::DeleteChangesets], 250, Fault::FailAfter)
        .rate(&[Op::DeleteChangesets], 100, Fault::Fail)
        .rate(Op::BLOB, 40, Fault::Fail);
    let faulty_blobs: Arc<dyn leep_core::BlobStore> =
        Arc::new(FaultyBlobStore::new(blobs.clone(), plan.clone()));
    let faulty_meta: Arc<dyn MetaStore> =
        Arc::new(FaultyMetaStore::new(racing.clone(), plan.clone()));
    let mut rng = leep_testkit::Rng::new(seed ^ 0x0102);
    let mut state = RetentionState::default();
    let mut failures = 0;
    // A pass whose backfill failed leaves it unfinished, so the next pass
    // runs: never skipped as if nothing were left.
    let mut must_run = false;
    // Derived segment passes beside it (ADR 0106), through faults of their
    // own and killed at random points: they seal the live search rows and
    // retire them, under their own lease; retention touches only rows.
    use crate::derived_segments::{compact_pass, CompactOptions, CompactState, Features, Mode};
    let cplan = FaultPlan::new(seed ^ 0x5EA1);
    cplan
        .rate(Op::META, 40, Fault::Fail)
        .rate(Op::WRITES, 30, Fault::FailAfter)
        .rate(Op::BLOB, 40, Fault::Fail);
    let compactor = Repo::new(
        Arc::new(FaultyBlobStore::new(blobs.clone(), cplan.clone())),
        Arc::new(FaultyMetaStore::new(meta.clone(), cplan.clone())),
    );
    let copts = CompactOptions {
        content_keep: Some(std::time::Duration::ZERO),
        content_skew: std::time::Duration::ZERO,
        content_now: Some(later()),
        ..CompactOptions::small(Mode::Retire)
    };
    let features = Features {
        record: Arc::new(|_| Box::pin(async { Ok(()) })),
        recorded: Arc::new(|_| Box::pin(async { Ok(true) })),
    };
    let mut cstate = CompactState::default();
    loop {
        if rng.below(2) == 0 {
            let kill = if rng.below(3) == 0 {
                rng.below(60)
            } else {
                usize::MAX
            };
            let _ = leep_testkit::cancel_after_polls(
                compact_pass(&compactor, &copts, &mut cstate, Some(&features)),
                kill,
            )
            .await;
        }
        // A process whose view of the derived segments is fresh: a pass
        // retires a row only once its segment was live far longer than a
        // reader's manifest may be old (ADR 0104), which these passes,
        // retiring at once, stand in for.
        let faulty = Repo::new(faulty_blobs.clone(), faulty_meta.clone());
        // Directory filters too, as the server derives them; a pass whose
        // backfill met a fault leaves it to the next pass.
        let opts = RetentionOptions {
            filters: true,
            ..at_once()
        };
        let result = faulty
            .retire_search_rows(&opts, later(), &mut state, ok)
            .await;
        if let Ok(rep) = &result {
            assert!(
                !(must_run && rep.skipped),
                "seed {seed}: a pass after a failed backfill was skipped"
            );
        }
        must_run = matches!(&result, Ok(rep) if rep.backfill_failed > 0);
        match result {
            Ok(rep) if rep.backfill_failed == 0 => break,
            Ok(_) => failures += 1,
            Err(e) if is_injected(&e) => {
                failures += 1;
                if rng.below(4) == 0 {
                    state = RetentionState::default();
                }
            }
            Err(e) => panic!("seed {seed}: {e}"),
        }
        assert!(failures < 500, "seed {seed}: no pass completes");
    }
    let now_head = meta.get_ref("main").await.unwrap().unwrap();
    let reader = Repo::new(blobs.clone(), meta.clone());
    // A row, or a live segment's value: retention never deletes a sealed
    // value, and a pass retires a row only once a segment holds it.
    let sealed = |r: Repo| async move {
        r.segments().refresh(&**r.row_meta()).await.unwrap();
        r.segments()
            .family(crate::derived_segments::FAMILY_CONTENT)
            .keys_with(crate::derived_segments::COL_BLOB_TRIGRAMS)
    };
    let mut stored = blob_rows(&reader).await;
    stored.extend(sealed(Repo::new(blobs.clone(), meta.clone())).await);
    for b in blobs_of(&reader, now_head).await {
        assert!(
            stored.contains(&b),
            "seed {seed}: the head's blob {b} lost its row after {failures} failures"
        );
    }
    // Fault-free passes settle, and the head's rows stay readable.
    let clean_passes = Repo::new(blobs.clone(), meta.clone());
    for _ in 0..20 {
        let p = compact_pass(&clean_passes, &copts, &mut cstate, Some(&features))
            .await
            .unwrap()
            .unwrap();
        if p.sealed_segments + p.merges + p.retired_rows + p.dropped == 0 {
            break;
        }
    }
    let mut stored = blob_rows(&reader).await;
    stored.extend(sealed(Repo::new(blobs.clone(), meta.clone())).await);
    for b in blobs_of(&reader, now_head).await {
        assert!(
            stored.contains(&b),
            "seed {seed}: the head's blob {b} lost its row"
        );
    }
    // The passes above retire rows at once, while `reader` may still hold
    // a manifest from before them (seed 60324): fresh, as a reader is
    // once a retired row's segment has been live for longer than
    // `REFRESH`, which the passes' zero keep time skips.
    reader
        .segments()
        .refresh(&**reader.row_meta())
        .await
        .unwrap();
    assert_closed(&reader, reader.root_tree(now_head).await.unwrap(), "sweep").await;
    failures
}

/// A filter missing below a stored one (a derivation that stored a parent
/// over a child an expiry at rest removed a moment later, ADR 0109): a
/// pass after an expiry checks every node again and derives it.
#[tokio::test]
async fn a_filter_missing_below_a_stored_one_is_derived_after_an_expiry() {
    let r = Repo::new(
        Arc::new(MemoryBlobStore::new()),
        Arc::new(MemoryMetaStore::new()),
    );
    let ids = chain(&r, 3).await;
    let head = *ids.last().unwrap();
    let root = r.root_tree(head).await.unwrap();
    let node = r.read_tree(root).await.unwrap();
    let Some(leep_core::TreeEntry::Dir { tree: src }) = node.entries.values().next().cloned()
    else {
        panic!("no subdirectory")
    };
    let opts = RetentionOptions {
        filters: true,
        ..RetentionOptions::default()
    };
    let mut state = RetentionState::default();
    r.retire_search_rows(&opts, now(), &mut state, ok)
        .await
        .unwrap();
    r.meta()
        .delete_derived_keys(&[TREE_KIND], &[src])
        .await
        .unwrap();
    // Roots are all stored: nothing to see.
    let quiet = r
        .retire_search_rows(&opts, now(), &mut state, ok)
        .await
        .unwrap();
    assert!(quiet.skipped, "{quiet:?}");
    r.filter_expiries
        .fetch_add(1, std::sync::atomic::Ordering::Relaxed);
    let back = r
        .retire_search_rows(&opts, now(), &mut state, ok)
        .await
        .unwrap();
    assert!(!back.skipped, "{back:?}");
    assert!(back.filters >= 1, "{back:?}");
    assert_closed(&r, root, "child derived again").await;
}

/// With no derived segment pass (`--derived-segments off`), retention
/// deletes the rows of directory filters no head in the window holds,
/// root first, keeps the heads', and old revisions still search right
/// (ADR 0109).
#[tokio::test]
async fn retention_expires_dead_filter_rows_where_segments_are_off() {
    let r = Repo::new(
        Arc::new(MemoryBlobStore::new()),
        Arc::new(MemoryMetaStore::new()),
    );
    let ids = chain(&r, 6).await;
    let head = *ids.last().unwrap();
    let old = r
        .search(ids[2], &SearchQuery::new("edit_1"))
        .await
        .unwrap()
        .matches
        .len();
    let before: HashSet<Hash> = r
        .meta()
        .list_derived_keys(TREE_KIND, None, usize::MAX)
        .await
        .unwrap()
        .into_iter()
        .collect();
    let opts = RetentionOptions {
        filters: true,
        expire_filters: Some(std::time::Duration::ZERO),
        ..at_once()
    };
    let mut state = RetentionState::default();
    let report = r
        .retire_search_rows(&opts, now() + 10, &mut state, ok)
        .await
        .unwrap();
    assert!(report.filters_expired > 0, "{report:?}");
    let after: HashSet<Hash> = r
        .meta()
        .list_derived_keys(TREE_KIND, None, usize::MAX)
        .await
        .unwrap()
        .into_iter()
        .collect();
    assert_eq!(
        before.len() - after.len(),
        report.filters_expired as usize,
        "{report:?}"
    );
    let root = r.root_tree(head).await.unwrap();
    let n = assert_closed(&r, root, "the head's filters").await;
    assert_eq!(n, after.len(), "only the head's filters stay");
    for id in &ids[..ids.len() - 1] {
        let old_root = r.root_tree(*id).await.unwrap();
        assert!(!after.contains(&old_root));
    }
    let again = r
        .search(ids[2], &SearchQuery::new("edit_1"))
        .await
        .unwrap()
        .matches
        .len();
    assert_eq!(again, old);
    assert_closed(&r, r.root_tree(ids[2]).await.unwrap(), "derived again").await;
}

/// The walks of the heads' trees and of dead filters give way before each
/// read, though the store is in memory and answers without waiting, as the
/// blob cache does: a walk that did not would hold its worker for as long as
/// it takes.
#[tokio::test]
async fn walks_that_wait_for_nothing_give_way() {
    let blobs = Arc::new(MemoryBlobStore::new());
    let r = Repo::new(blobs.clone(), Arc::new(MemoryMetaStore::new()));
    let dirs = 3000;
    let files: Files = (0..dirs)
        .map(|d| (format!("d{d}/f"), file(&d.to_string())))
        .collect();
    let head = commit_files(&r, &[], &files).await;
    r.meta().cas_ref("main", None, Some(head)).await.unwrap();
    async fn polls<T>(walk: impl Future<Output = T>) -> (T, usize) {
        let mut polls = 0;
        let mut walk = Box::pin(walk);
        let out = std::future::poll_fn(|cx| {
            polls += 1;
            walk.as_mut().poll(cx)
        })
        .await;
        (out, polls)
    }
    // The live walk's reads grow from 64 nodes to 1,024 over narrow ones:
    // one read of the root, then 64, 128, ... over the directories.
    let mut live_reads = 1;
    let (mut left, mut ask) = (dirs, READ);
    while left > 0 {
        left -= ask.min(left);
        ask = (ask * 2).min(READ_GROWN);
        live_reads += 1;
    }
    let (live, n) = polls(r.content_live(None, std::time::Duration::ZERO, 0)).await;
    assert!(live.unwrap().order(&Hash::of_blob(b"7")).is_some());
    assert!(
        n > live_reads,
        "live walk: {n} polls for {live_reads} reads"
    );
    // Filter expiry's: at most 64 nodes a read.
    let reads = dirs / READ;
    let mut dead = HashSet::new();
    for d in 0..dirs {
        let entry = TreeEntry::Dir {
            tree: Hash::of_blob(b"kept"),
        };
        let bytes = TreeNode {
            entries: BTreeMap::from([(format!("dead{d}"), entry)]),
        }
        .encode();
        let tree = Hash::of_object(TreeNode::KIND, &bytes);
        blobs.put_with_hash(tree, bytes.into()).await.unwrap();
        dead.insert(tree);
    }
    let (kids, n) = polls(super::filter_expiry::children(&r, &dead)).await;
    assert_eq!(kids.unwrap().len(), dirs);
    assert!(n > reads, "dead filters: {n} polls");
}

/// Counts which read the tree walks use.
struct ReadKinds {
    inner: MemoryBlobStore,
    many: std::sync::atomic::AtomicUsize,
    passing: std::sync::atomic::AtomicUsize,
}

#[async_trait::async_trait]
impl BlobStore for ReadKinds {
    async fn put_with_hash(&self, hash: Hash, data: Bytes) -> leep_core::Result<()> {
        self.inner.put_with_hash(hash, data).await
    }
    async fn get(&self, hash: &Hash) -> leep_core::Result<Option<Bytes>> {
        self.inner.get(hash).await
    }
    async fn get_many(&self, hashes: &[Hash]) -> leep_core::Result<Vec<Option<Bytes>>> {
        self.many
            .fetch_add(hashes.len(), std::sync::atomic::Ordering::Relaxed);
        self.inner.get_many(hashes).await
    }
    async fn get_many_passing(&self, hashes: &[Hash]) -> leep_core::Result<Vec<Option<Bytes>>> {
        self.passing
            .fetch_add(hashes.len(), std::sync::atomic::Ordering::Relaxed);
        self.inner.get_many(hashes).await
    }
    async fn list_page(
        &self,
        after: Option<Hash>,
        limit: usize,
    ) -> leep_core::Result<Vec<leep_core::BlobMeta>> {
        self.inner.list_page(after, limit).await
    }
    async fn delete(&self, hash: &Hash) -> leep_core::Result<()> {
        self.inner.delete(hash).await
    }
}

/// The content liveness walk of the derived segments pass reads stored
/// tree nodes with `get_many_passing`, so the blob store's caches keep none
/// of them; other tree reads still use `get_many`.
#[tokio::test]
async fn the_live_walk_reads_past_the_blob_caches() {
    let blobs = Arc::new(ReadKinds {
        inner: MemoryBlobStore::new(),
        many: Default::default(),
        passing: Default::default(),
    });
    let meta = Arc::new(MemoryMetaStore::new());
    let w = Repo::new(blobs.clone(), meta.clone());
    let files: Files = (0..200)
        .map(|d| (format!("d{d}/f"), file(&d.to_string())))
        .collect();
    let head = commit_files(&w, &[], &files).await;
    w.meta().cas_ref("main", None, Some(head)).await.unwrap();
    // A fresh handle: nothing held in memory, every node read from the store.
    let r = Repo::new(blobs.clone(), meta);
    let count = |c: &std::sync::atomic::AtomicUsize| c.load(std::sync::atomic::Ordering::Relaxed);
    let (many, passing) = (count(&blobs.many), count(&blobs.passing));
    let live = r
        .content_live(None, std::time::Duration::ZERO, 0)
        .await
        .unwrap();
    assert!(live.order(&Hash::of_blob(b"7")).is_some());
    assert_eq!(count(&blobs.many), many, "no tree read the caches keep");
    assert!(
        count(&blobs.passing) > passing + 200,
        "{} nodes read passing",
        count(&blobs.passing) - passing
    );
    // An ordinary read of the same tree, by a fresh handle, still uses
    // `get_many`.
    let root = r.root_tree(head).await.unwrap();
    let fresh = Repo::new(blobs.clone(), r.meta().clone());
    let many = count(&blobs.many);
    Repo::reading_under(&[head], fresh.read_trees_shared(&[root]))
        .await
        .unwrap();
    assert!(count(&blobs.many) > many);
}

/// A store that asks for its objects in an order unlike the walk's.
struct Reordered {
    inner: MemoryBlobStore,
    /// 0 reversed, [`SHORT`] one position short, [`REPEATED`] the first
    /// position twice in place of the last, otherwise the seed of a shuffle.
    seed: Mutex<u64>,
    asked: std::sync::atomic::AtomicUsize,
}

#[async_trait::async_trait]
impl BlobStore for Reordered {
    async fn put_with_hash(&self, hash: Hash, data: Bytes) -> leep_core::Result<()> {
        self.inner.put_with_hash(hash, data).await
    }
    async fn get(&self, hash: &Hash) -> leep_core::Result<Option<Bytes>> {
        self.inner.get(hash).await
    }
    async fn read_order(&self, hashes: &[Hash]) -> leep_core::Result<Vec<usize>> {
        self.asked
            .fetch_add(hashes.len(), std::sync::atomic::Ordering::Relaxed);
        let mut order: Vec<usize> = (0..hashes.len()).rev().collect();
        let mut x = *self.seed.lock().unwrap();
        if x == SHORT {
            order.pop();
            return Ok(order);
        }
        if x == REPEATED && order.len() > 1 {
            let first = order[0];
            *order.last_mut().unwrap() = first;
            return Ok(order);
        }
        if x != 0 {
            for i in (1..order.len()).rev() {
                x ^= x << 13;
                x ^= x >> 7;
                x ^= x << 17;
                order.swap(i, (x % (i as u64 + 1)) as usize);
            }
        }
        Ok(order)
    }
    async fn list_page(
        &self,
        after: Option<Hash>,
        limit: usize,
    ) -> leep_core::Result<Vec<leep_core::BlobMeta>> {
        self.inner.list_page(after, limit).await
    }
    async fn delete(&self, hash: &Hash) -> leep_core::Result<()> {
        self.inner.delete(hash).await
    }
}

const SHORT: u64 = u64::MAX;
const REPEATED: u64 = u64::MAX - 1;

/// The live walk reads each level in the store's order, yet numbers every
/// key as the walk reading in the level's own order does: over many
/// versions, subdirectories and files shared between directories and
/// versions, a subdirectory and a file reachable at two levels, the same
/// content twice in one directory, one hash both a file and a tree, and
/// several refs. A store whose order is not one of every node (short, or a
/// position repeated) is not followed, and changes nothing.
#[tokio::test]
async fn the_live_walk_numbers_keys_as_in_the_walks_order() {
    let blobs = Arc::new(Reordered {
        inner: MemoryBlobStore::new(),
        seed: Mutex::new(0),
        asked: Default::default(),
    });
    let meta = Arc::new(MemoryMetaStore::new());
    let w = Repo::new(blobs.clone(), meta.clone());
    let mut files = Files::new();
    for d in 0..6 {
        for s in 0..3 {
            for f in 0..4 {
                // Bodies repeat across directories: shared files.
                let body = format!("body {}\n", (d * 7 + s * 3 + f) % 11);
                files.insert(format!("d{d}/s{s}/f{f}"), file(&body));
            }
        }
        // The same subdirectory under every directory: a shared node.
        files.insert(format!("d{d}/lib/shared"), file("shared\n"));
    }
    // The same subdirectory one level deeper, and a file at the top whose
    // body a deep file has too.
    files.insert("x/deep/lib/shared".into(), file("shared\n"));
    files.insert("top".into(), file("body 3\n"));
    // A file found in a level whose body a deeper file in an earlier
    // directory has too: it stays where its level found it.
    files.insert("z/early".into(), file("met early\n"));
    files.insert("a/b/late".into(), file("met early\n"));
    // The same content twice in one directory.
    files.insert("d0/s0/twin_a".into(), file("twins\n"));
    files.insert("d0/s0/twin_b".into(), file("twins\n"));
    let first = commit_files(&w, &[], &files).await;
    async fn read(w: &Repo, under: ChangesetId, t: Hash) -> Arc<TreeNode> {
        let mut got = Repo::reading_under(&[under], w.read_trees_shared(&[t]))
            .await
            .unwrap();
        got.pop().unwrap()
    }
    // A file whose content is the hash of a tree the walk also reaches.
    let lib = {
        let root = w.root_tree(first).await.unwrap();
        let top = read(&w, first, root).await;
        let Some(TreeEntry::Dir { tree: d0 }) = top.entries.get("d0").cloned() else {
            panic!("d0 is a directory")
        };
        let d0 = read(&w, first, d0).await;
        let Some(TreeEntry::Dir { tree }) = d0.entries.get("lib").cloned() else {
            panic!("lib is a directory")
        };
        tree
    };
    // The lib node's bytes as a blob, stored here: a store whose creates
    // leave trees out (the lazy-read sweep) does not hold them.
    let lib_bytes = read(&w, first, lib).await.encode();
    assert_eq!(Hash::of_object(TreeNode::KIND, &lib_bytes), lib);
    blobs
        .put_with_hash(lib, Bytes::from(lib_bytes.clone()))
        .await
        .unwrap();
    let base = w
        .create_changeset(Changeset {
            parents: vec![first],
            author: "t".into(),
            timestamp: 1,
            message: "a tree as a file".into(),
            changes: BTreeMap::from([(
                leep_core::RepoPath::new("d5/tree_as_file").unwrap(),
                leep_core::FileChange::Modify {
                    content: lib,
                    kind: FileKind::Regular,
                    size: lib_bytes.len() as u64,
                },
            )]),
            extra: BTreeMap::new(),
        })
        .await
        .unwrap();
    meta.cas_ref("main", None, Some(base)).await.unwrap();
    let mut heads = vec![base];
    let (mut main, mut side, mut other) = (base, base, base);
    for i in 0..40u32 {
        let d = i % 6;
        let path = format!("d{d}/s{}/f{}", i % 3, i % 4);
        // Some edits bring back a body another version or directory held.
        let body = format!("body {}\n", (i * 5) % 13);
        let one = Files::from([(path, file(&body))]);
        main = commit_files(&w, &[main], &one).await;
        heads.push(main);
        if i % 3 == 0 {
            let path = format!("d{}/lib/side{}", (d + 1) % 6, i % 2);
            side = commit_files(&w, &[side], &Files::from([(path, file(&body))])).await;
            heads.push(side);
        }
        if i % 7 == 0 {
            other = commit_files(&w, &[main], &Files::from([("x/y/z".into(), file(&body))])).await;
            heads.push(other);
        }
    }
    meta.cas_ref("main", Some(base), Some(main)).await.unwrap();
    meta.cas_ref("side", None, Some(side)).await.unwrap();
    meta.cas_ref("other", None, Some(other)).await.unwrap();
    // Newest first, as a pass gives them.
    heads.reverse();
    let reference = Repo::new(blobs.clone(), meta.clone())
        .live_numbers(&heads, true)
        .await
        .unwrap();
    assert!(reference.len() > 150, "{} keys", reference.len());
    for seed in [0, 1, 7, 12345, SHORT, REPEATED] {
        *blobs.seed.lock().unwrap() = seed;
        let asked = blobs.asked.load(std::sync::atomic::Ordering::Relaxed);
        // A fresh handle: nothing held in memory, every node read.
        let got = Repo::new(blobs.clone(), meta.clone())
            .live_numbers(&heads, false)
            .await
            .unwrap();
        assert!(blobs.asked.load(std::sync::atomic::Ordering::Relaxed) > asked + 100);
        assert_eq!(got.len(), reference.len(), "seed {seed}");
        for (k, n) in &reference {
            assert_eq!(got.get(k), Some(n), "seed {seed}: key {k}");
        }
    }
}

/// Settling a level costs what the level found, not every file seen: a
/// wide level past the threshold of a listed level (scanned once), then a
/// deep chain with one new file a level (each looked up alone). The numbers
/// are those of the reference walk on both sides of the threshold.
#[tokio::test]
async fn settling_a_level_visits_its_new_files_not_all_seen() {
    let blobs = Arc::new(MemoryBlobStore::new());
    let meta = Arc::new(MemoryMetaStore::new());
    let w = Repo::new(blobs.clone(), meta.clone());
    let wide = 2 * super::retention::SORT_INLINE_FOR_TESTS + 4;
    let depth = 60;
    let mut files = Files::new();
    for f in 0..wide {
        files.insert(format!("w/f{f}"), file(&format!("wide {f}\n")));
    }
    // A level under the threshold beside it, with a file the wide level
    // also has.
    for f in 0..10 {
        files.insert(format!("v/f{f}"), file(&format!("v {f}\n")));
    }
    files.insert("v/again".into(), file("wide 3\n"));
    let mut dir = String::from("z");
    for l in 0..depth {
        files.insert(format!("{dir}/f"), file(&format!("deep {l}\n")));
        dir.push_str("/a");
    }
    let head = commit_files(&w, &[], &files).await;
    meta.cas_ref("main", None, Some(head)).await.unwrap();
    let r = Repo::new(blobs.clone(), meta.clone());
    let reference = r.live_numbers(&[head], true).await.unwrap();
    let (got, visited) = Repo::new(blobs, meta)
        .live_numbers_visits(&[head])
        .await
        .unwrap();
    assert_eq!(got, reference);
    let seen = wide + 10 + depth;
    // The wide level is scanned once (the files seen by then) and every
    // other new file looked up once: far from a scan of every file seen
    // at each of the chain's levels.
    assert!(
        visited <= 2 * seen,
        "visited {visited} of {seen} files seen"
    );
    assert!(visited >= seen, "every file settled: {visited}");
}
