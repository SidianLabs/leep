//! Overlap notices between open review refs (ADR 0140).

use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::time::Duration;

use leep_core::api::{Notice, REVIEW_REF_NOTICE};
use leep_core::{ChangesetId, Hash, RefUpdateContext};

use crate::tests::{commit, repo};
use crate::Repo;

pub(crate) async fn put_ref(r: &Repo, name: &str, to: ChangesetId, who: &str) {
    let old = r.meta().get_ref(name).await.unwrap();
    let ctx = RefUpdateContext::new("land").actor(Some(who));
    assert!(r
        .meta()
        .cas_ref_logged(name, old, Some(to), &ctx)
        .await
        .unwrap());
}

/// A repository whose lands may compare for 8 s (four fifths of a 10 s
/// budget), so a loaded machine cannot cut short what a test checks; the
/// tests of the limit itself set their own.
pub(crate) fn roomy() -> Repo {
    repo().with_review_overlap_budget(Duration::from_secs(10))
}

/// `main` at a base with `a`, `b` and `c`.
pub(crate) async fn base(r: &Repo) -> ChangesetId {
    let b = commit(
        r,
        &[],
        &[("a", Some("0\n")), ("b", Some("0\n")), ("c", Some("0\n"))],
        "base",
    )
    .await;
    put_ref(r, "main", b, "ada").await;
    b
}

/// A review ref `name` one commit on `parent`, changing `files`.
pub(crate) async fn review(
    r: &Repo,
    name: &str,
    parent: ChangesetId,
    files: &[&str],
    who: &str,
) -> ChangesetId {
    let edits: Vec<(&str, Option<&str>)> = files.iter().map(|f| (*f, Some("x\n"))).collect();
    let id = commit(r, &[parent], &edits, name).await;
    put_ref(r, name, id, who).await;
    id
}

/// Wait until no background worker runs.
pub(crate) async fn settle(r: &Repo) {
    for _ in 0..500 {
        // A worker ends with the queue empty, or stopped (busy, shutdown)
        // leaving it for a later command.
        if r.review_overlaps.state.lock().unwrap().workers == 0 {
            return;
        }
        tokio::time::sleep(Duration::from_millis(2)).await;
    }
    panic!("background did not settle");
}

fn names(n: &[Notice]) -> Vec<(String, Vec<String>)> {
    n.iter()
        .map(|n| {
            assert_eq!(n.level, REVIEW_REF_NOTICE);
            (n.untrusted.title.clone(), n.untrusted.paths.clone())
        })
        .collect()
}

/// The first land after the other ref is known names it, with who moved it
/// and the shared files; a ref changing other files is not named.
#[tokio::test]
async fn a_land_hears_of_another_review_ref_on_its_files() {
    let r = repo();
    let m = base(&r).await;
    review(&r, "review/one", m, &["a", "b"], "bea").await;
    review(&r, "review/far", m, &["c"], "cy").await;
    let two = review(&r, "review/two", m, &["b"], "dan").await;
    // Neither other ref is known yet: nothing, and the background starts.
    let first = r
        .review_overlap_notices("review/two", two, Some("dan"))
        .await;
    assert!(first.is_empty());
    settle(&r).await;
    let two = review(&r, "review/two", two, &["a"], "dan").await;
    let found = r
        .review_overlap_notices("review/two", two, Some("dan"))
        .await;
    assert_eq!(
        names(&found),
        vec![("review/one".into(), vec!["a".into(), "b".into()])]
    );
    assert_eq!(found[0].principal.as_deref(), Some("bea"));
    assert_eq!(found[0].untrusted.path.as_deref(), Some("a"));
    assert_eq!(found[0].session, None);
    assert_eq!(found[0].changeset, None);
    assert_eq!(found[0].count, Some(2), "every shared file is counted");
}

/// More shared files than a notice names: `count` holds them all, `paths`
/// the first five.
#[tokio::test]
async fn the_count_holds_every_shared_file() {
    let r = repo();
    let m = base(&r).await;
    let files = ["f1", "f2", "f3", "f4", "f5", "f6", "f7"];
    review(&r, "review/one", m, &files, "bea").await;
    r.review_overlaps_for("review/one", None).await.unwrap();
    let two = review(&r, "review/two", m, &files, "dan").await;
    let found = r
        .review_overlaps_for("review/two", None)
        .await
        .unwrap()
        .notices;
    assert_eq!(found.len(), 1, "{found:?}");
    assert_eq!(found[0].count, Some(7));
    assert_eq!(found[0].untrusted.paths, ["f1", "f2", "f3", "f4", "f5"]);
    let told = r
        .review_overlap_notices("review/two", two, Some("dan"))
        .await;
    assert_eq!(told[0].count, Some(7));
}

/// The same overlap is told once; a changed one again.
#[tokio::test]
async fn the_same_overlap_is_told_once() {
    let r = repo();
    let m = base(&r).await;
    review(&r, "review/one", m, &["a", "b"], "bea").await;
    r.review_overlaps_for("review/one", None).await.unwrap();
    let mut two = review(&r, "review/two", m, &["a"], "dan").await;
    assert_eq!(
        r.review_overlap_notices("review/two", two, None)
            .await
            .len(),
        1
    );
    two = review(&r, "review/two", two, &["a"], "dan").await;
    assert!(r
        .review_overlap_notices("review/two", two, None)
        .await
        .is_empty());
    two = review(&r, "review/two", two, &["b"], "dan").await;
    let again = r.review_overlap_notices("review/two", two, None).await;
    assert_eq!(names(&again)[0].1, vec!["a".to_string(), "b".into()]);
    // The listing has no such memory.
    let listed = r.review_overlaps_for("review/two", None).await.unwrap();
    assert_eq!(listed.notices.len(), 1);
    assert_eq!(listed.head, Some(two));
    assert!(!listed.pending);
}

/// Lands on the default ref, or on a ref outside `review/`, hear nothing.
#[tokio::test]
async fn only_review_refs_hear_of_overlaps() {
    let r = repo();
    let m = base(&r).await;
    review(&r, "review/one", m, &["a"], "bea").await;
    r.review_overlaps_for("review/one", None).await.unwrap();
    let t = review(&r, "topic", m, &["a"], "dan").await;
    assert!(r.review_overlap_notices("topic", t, None).await.is_empty());
    let n = commit(&r, &[m], &[("a", Some("y\n"))], "main").await;
    put_ref(&r, "main", n, "ada").await;
    assert!(r.review_overlap_notices("main", n, None).await.is_empty());
    let r2 = r.clone().with_default_ref("review/main");
    put_ref(&r2, "review/main", n, "ada").await;
    assert!(r2
        .review_overlap_notices("review/main", n, None)
        .await
        .is_empty());
}

/// A ref below or above this one in a stack, or one the default ref holds,
/// is not named.
#[tokio::test]
async fn a_stack_and_landed_work_are_left_out() {
    let r = repo();
    let m = base(&r).await;
    let low = review(&r, "review/low", m, &["a"], "bea").await;
    let done = review(&r, "review/done", m, &["a"], "cy").await;
    r.review_overlaps_for("review/low", None).await.unwrap();
    r.review_overlaps_for("review/done", None).await.unwrap();
    // `done` is now on main, after it was worked out.
    put_ref(&r, "main", done, "ada").await;
    let high = review(&r, "review/high", low, &["a"], "dan").await;
    assert!(r
        .review_overlap_notices("review/high", high, None)
        .await
        .is_empty());
    let r = r.clone();
    let listed = r.review_overlaps_for("review/low", None).await.unwrap();
    assert!(listed.notices.is_empty(), "{:?}", listed.notices);
}

/// A ref whose history cannot be read drops out alone.
#[tokio::test]
async fn a_damaged_ref_drops_only_itself() {
    let r = repo();
    let m = base(&r).await;
    put_ref(
        &r,
        "review/bad",
        ChangesetId(Hash::of_blob(b"nowhere")),
        "eve",
    )
    .await;
    review(&r, "review/one", m, &["a"], "bea").await;
    let two = review(&r, "review/two", m, &["a"], "dan").await;
    r.review_overlaps_for("review/two", None).await.unwrap();
    settle(&r).await;
    let listed = r.review_overlaps_for("review/two", None).await.unwrap();
    assert_eq!(
        names(&listed.notices),
        vec![("review/one".into(), vec!["a".into()])]
    );
    assert!(!listed.pending);
    // And as the landing ref itself: no notices, no error.
    assert!(r
        .review_overlaps_for("review/bad", None)
        .await
        .unwrap()
        .notices
        .is_empty());
    let _ = two;
}

/// The cache keeps to its byte limit, dropping the least recently used.
#[tokio::test]
async fn the_cache_keeps_to_its_limit() {
    let r = repo().with_review_overlap_cache(700);
    let m = base(&r).await;
    for i in 0..6 {
        let name = format!("review/r{i}");
        review(&r, &name, m, &["a", "b", "c"], "bea").await;
        r.review_overlaps_for(&name, None).await.unwrap();
        settle(&r).await;
    }
    let (entries, bytes) = r.review_overlaps().held();
    assert!(bytes <= 700, "{bytes}");
    assert!(entries > 0 && entries < 6, "{entries}");
}

/// Without a free permit, or once the server shuts down, the background
/// works out nothing; the refs stay pending.
#[tokio::test]
async fn the_background_yields_and_stops() {
    let r = repo();
    let m = base(&r).await;
    review(&r, "review/one", m, &["a"], "bea").await;
    let two = review(&r, "review/two", m, &["a"], "dan").await;
    let open = Arc::new(AtomicBool::new(false));
    let o = open.clone();
    r.set_review_overlap_gate(Arc::new(move || {
        o.load(Ordering::SeqCst)
            .then(|| Box::new(()) as crate::BlameHold)
    }));
    assert!(
        r.review_overlaps_for("review/two", None)
            .await
            .unwrap()
            .pending
    );
    settle(&r).await;
    assert!(
        r.review_overlaps_for("review/two", None)
            .await
            .unwrap()
            .pending
    );
    settle(&r).await;
    r.events_shutdown();
    open.store(true, Ordering::SeqCst);
    assert!(
        r.review_overlaps_for("review/two", None)
            .await
            .unwrap()
            .pending
    );
    settle(&r).await;
    let listed = r.review_overlaps_for("review/two", None).await.unwrap();
    assert!(listed.pending && listed.notices.is_empty());
    let _ = two;
}

/// Turned off, nothing is compared or kept.
#[tokio::test]
async fn zero_bytes_turns_it_off() {
    let r = repo().with_review_overlap_cache(0);
    let m = base(&r).await;
    review(&r, "review/one", m, &["a"], "bea").await;
    let two = review(&r, "review/two", m, &["a"], "dan").await;
    let listed = r.review_overlaps_for("review/two", None).await.unwrap();
    assert!(listed.notices.is_empty() && !listed.pending);
    assert!(r
        .review_overlap_notices("review/two", two, None)
        .await
        .is_empty());
    assert_eq!(r.review_overlaps().held(), (0, 0));
}

/// A memory store whose ref log can be slow, and which can move a ref just
/// after a listing of refs answered.
#[derive(Default)]
pub(crate) struct Hooked {
    inner: leep_core::memory::MemoryMetaStore,
    slow_ref_log_ms: std::sync::atomic::AtomicU64,
    fail_ref_log: std::sync::Mutex<Option<String>>,
    pub(crate) after_list: std::sync::Mutex<Option<(String, ChangesetId)>>,
    /// Reading this ref's head fails.
    pub(crate) fail_get_ref: std::sync::Mutex<Option<String>>,
}

#[async_trait::async_trait]
impl leep_core::MetaStore for Hooked {
    async fn put_changeset(&self, cs: &leep_core::Changeset) -> leep_core::Result<ChangesetId> {
        self.inner.put_changeset(cs).await
    }
    async fn get_changeset(
        &self,
        id: &ChangesetId,
    ) -> leep_core::Result<Option<leep_core::Changeset>> {
        self.inner.get_changeset(id).await
    }
    async fn list_changesets(
        &self,
        after: Option<ChangesetId>,
        limit: usize,
    ) -> leep_core::Result<Vec<ChangesetId>> {
        self.inner.list_changesets(after, limit).await
    }
    async fn get_ref(&self, name: &str) -> leep_core::Result<Option<ChangesetId>> {
        if self.fail_get_ref.lock().unwrap().as_deref() == Some(name) {
            return Err(leep_core::Error::Storage("unreadable for the test".into()));
        }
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
    ) -> leep_core::Result<Vec<leep_core::RefLogEntry>> {
        if name.is_some() && self.fail_ref_log.lock().unwrap().as_deref() == name {
            return Err(leep_core::Error::Storage("unreadable for the test".into()));
        }
        let ms = self.slow_ref_log_ms.load(Ordering::SeqCst);
        if ms > 0 {
            tokio::time::sleep(Duration::from_millis(ms)).await;
        }
        self.inner.ref_log(name, before_seq, limit).await
    }
    async fn list_refs(
        &self,
    ) -> leep_core::Result<std::collections::BTreeMap<String, ChangesetId>> {
        let refs = self.inner.list_refs().await?;
        let moved = self.after_list.lock().unwrap().take();
        if let Some((name, to)) = moved {
            let old = refs.get(&name).copied();
            assert!(self.inner.cas_ref(&name, old, Some(to)).await?);
        }
        Ok(refs)
    }
    async fn get_derived(&self, kind: &str, key: &Hash) -> leep_core::Result<Option<bytes::Bytes>> {
        self.inner.get_derived(kind, key).await
    }
    async fn put_derived(
        &self,
        kind: &str,
        key: &Hash,
        value: bytes::Bytes,
    ) -> leep_core::Result<()> {
        self.inner.put_derived(kind, key, value).await
    }
    async fn cas_derived(
        &self,
        kind: &str,
        key: &Hash,
        expected: Option<&[u8]>,
        new: bytes::Bytes,
    ) -> leep_core::Result<bool> {
        self.inner.cas_derived(kind, key, expected, new).await
    }
}

pub(crate) fn hooked() -> (Repo, Arc<Hooked>) {
    let meta = Arc::new(Hooked::default());
    let r = Repo::new(
        Arc::new(leep_core::memory::MemoryBlobStore::new()),
        meta.clone(),
    );
    (r, meta)
}

/// A land whose own paths take longer than the budget answers without
/// notices, in about the budget; the background finishes them, and the
/// overlap shows on the next look.
#[tokio::test]
async fn a_land_waits_for_overlaps_no_longer_than_its_budget() {
    let (r, meta) = hooked();
    let m = base(&r).await;
    review(&r, "review/one", m, &["a"], "bea").await;
    r.review_overlaps_for("review/one", None).await.unwrap();
    let two = review(&r, "review/two", m, &["a"], "dan").await;
    meta.slow_ref_log_ms.store(400, Ordering::SeqCst);
    let started = std::time::Instant::now();
    let told = r.review_overlap_notices("review/two", two, None).await;
    let took = started.elapsed();
    assert!(told.is_empty());
    assert!(took < Duration::from_millis(300), "{took:?}");
    settle(&r).await;
    meta.slow_ref_log_ms.store(0, Ordering::SeqCst);
    let listed = r.review_overlaps_for("review/two", None).await.unwrap();
    assert_eq!(
        names(&listed.notices),
        vec![("review/one".into(), vec!["a".into()])]
    );
}

/// A ref that moved after it was worked out is not named at its old head:
/// its head is read again first, and it is queued for its new one.
#[tokio::test]
async fn a_ref_that_moved_since_is_not_named() {
    let (r, meta) = hooked();
    let m = base(&r).await;
    let one = review(&r, "review/one", m, &["a"], "bea").await;
    r.review_overlaps_for("review/one", None).await.unwrap();
    let elsewhere = commit(&r, &[one], &[("a", Some("0\n"))], "back").await;
    let two = review(&r, "review/two", m, &["a"], "dan").await;
    r.review_overlaps_for("review/two", None).await.unwrap();
    *meta.after_list.lock().unwrap() = Some(("review/one".into(), elsewhere));
    let listed = r.review_overlaps_for("review/two", None).await.unwrap();
    assert!(listed.notices.is_empty(), "{:?}", listed.notices);
    // At its new head `one` changes nothing against main.
    settle(&r).await;
    let listed = r.review_overlaps_for("review/two", None).await.unwrap();
    assert!(listed.notices.is_empty() && !listed.pending, "{listed:?}");
    let _ = two;
}

/// A worker that panics gives its place back: the background starts again
/// and works the ref out.
#[tokio::test]
async fn a_worker_that_panics_leaves_the_background_working() {
    let r = repo();
    let m = base(&r).await;
    review(&r, "review/one", m, &["a"], "bea").await;
    review(&r, "review/two", m, &["a"], "dan").await;
    let calls = Arc::new(std::sync::atomic::AtomicUsize::new(0));
    let c = calls.clone();
    r.set_review_overlap_gate(Arc::new(move || {
        if c.fetch_add(1, Ordering::SeqCst) < crate::review_overlaps::WORKERS {
            panic!("a worker fails");
        }
        Some(Box::new(()) as crate::BlameHold)
    }));
    for _ in 0..crate::review_overlaps::WORKERS {
        assert!(
            r.review_overlaps_for("review/two", None)
                .await
                .unwrap()
                .pending
        );
        settle(&r).await;
    }
    r.review_overlaps_for("review/two", None).await.unwrap();
    settle(&r).await;
    let listed = r.review_overlaps_for("review/two", None).await.unwrap();
    assert_eq!(
        names(&listed.notices),
        vec![("review/one".into(), vec!["a".into()])]
    );
}

/// A ref whose history failed to read is left out for a while, then tried
/// again.
#[tokio::test]
async fn an_unreadable_ref_is_tried_again_after_its_time() {
    let (r, meta) = hooked();
    let m = base(&r).await;
    review(&r, "review/one", m, &["a"], "bea").await;
    review(&r, "review/two", m, &["a"], "dan").await;
    *meta.fail_ref_log.lock().unwrap() = Some("review/one".into());
    r.review_overlaps_for("review/two", None).await.unwrap();
    settle(&r).await;
    *meta.fail_ref_log.lock().unwrap() = None;
    // Within its time it stays out, and is not counted as pending.
    let listed = r.review_overlaps_for("review/two", None).await.unwrap();
    assert!(listed.notices.is_empty() && !listed.pending, "{listed:?}");
    {
        let mut st = r.review_overlaps.state.lock().unwrap();
        let e = st.entries.get_mut("review/one").unwrap();
        assert!(matches!(e.view, crate::review_overlaps::View::Unknown));
        e.until = Some(0);
    }
    assert!(
        r.review_overlaps_for("review/two", None)
            .await
            .unwrap()
            .pending
    );
    settle(&r).await;
    let listed = r.review_overlaps_for("review/two", None).await.unwrap();
    assert_eq!(
        names(&listed.notices),
        vec![("review/one".into(), vec!["a".into()])]
    );
}

/// A ref the default ref took after it was worked out costs one
/// `merge_bases` over two lands, not one each.
#[tokio::test]
async fn a_ref_landed_after_it_was_cached_is_checked_once() {
    use crate::ancestry::MERGE_BASES_CALLS;
    let r = repo();
    let m = base(&r).await;
    let done = review(&r, "review/done", m, &["a"], "cy").await;
    r.review_overlaps_for("review/done", None).await.unwrap();
    put_ref(&r, "main", done, "ada").await;
    let mut two = review(&r, "review/two", m, &["a"], "dan").await;
    let mut calls = Vec::new();
    for _ in 0..2 {
        two = review(&r, "review/two", two, &["b"], "dan").await;
        let n = MERGE_BASES_CALLS
            .scope(std::cell::Cell::new(0), async {
                assert!(r
                    .review_overlap_notices("review/two", two, None)
                    .await
                    .is_empty());
                MERGE_BASES_CALLS.with(|c| c.get())
            })
            .await;
        calls.push(n);
    }
    // Each land works out its own paths once; only the first asks about
    // `done`.
    assert_eq!(calls, [2, 1]);
}

/// A ref changing more files than are kept reads only as many.
#[tokio::test]
async fn a_large_diff_is_read_only_as_far_as_kept() {
    let r = repo().with_review_overlap_max_paths(3);
    let m = base(&r).await;
    let many: Vec<String> = (0..10).map(|i| format!("f{i}")).collect();
    let files: Vec<&str> = many.iter().map(String::as_str).collect();
    review(&r, "review/big", m, &files, "bea").await;
    r.review_overlaps_for("review/big", None).await.unwrap();
    assert_eq!(r.review_overlaps.last_read.load(Ordering::SeqCst), 3);
    let st = r.review_overlaps.state.lock().unwrap();
    let crate::review_overlaps::View::Paths(p) = &st.entries["review/big"].view else {
        panic!("not paths");
    };
    assert_eq!(&p[..], ["f0", "f1", "f2"]);
}

/// Before the default ref exists, a ref's answer is used once and not
/// kept: the next look works it out again.
#[tokio::test]
async fn without_a_default_ref_nothing_is_kept() {
    let r = repo();
    let root = commit(&r, &[], &[("a", Some("0\n"))], "root").await;
    review(&r, "review/one", root, &["a"], "bea").await;
    let listed = r.review_overlaps_for("review/one", None).await.unwrap();
    assert!(listed.notices.is_empty());
    assert_eq!(r.review_overlaps().held(), (0, 0));
}

/// A ref whose files main already has as the ref has them (its work landed
/// some other way, as `leep_resolve_and_land` lands it: a new changeset,
/// neither its history nor a squash) is not named.
#[tokio::test]
async fn a_ref_whose_files_main_already_has_is_not_named() {
    let r = roomy();
    let m = base(&r).await;
    review(&r, "review/one", m, &["a", "b"], "bea").await;
    r.review_overlaps_for("review/one", None).await.unwrap();
    // The same edits, made again on main as a new changeset.
    let again = commit(&r, &[m], &[("a", Some("x\n")), ("b", Some("x\n"))], "again").await;
    put_ref(&r, "main", again, "ada").await;
    let two = review(&r, "review/two", m, &["a", "b"], "dan").await;
    assert!(r
        .review_overlaps_for("review/two", None)
        .await
        .unwrap()
        .notices
        .is_empty());
    assert!(r
        .review_overlap_notices("review/two", two, Some("dan"))
        .await
        .is_empty());
}

/// Of two shared files, the one main already has is left out: only the
/// other is named and counted.
#[tokio::test]
async fn only_the_files_main_lacks_are_named() {
    let r = roomy();
    let m = base(&r).await;
    review(&r, "review/one", m, &["a", "b"], "bea").await;
    r.review_overlaps_for("review/one", None).await.unwrap();
    let a_only = commit(&r, &[m], &[("a", Some("x\n"))], "a only").await;
    put_ref(&r, "main", a_only, "ada").await;
    let two = review(&r, "review/two", m, &["a", "b"], "dan").await;
    let found = r
        .review_overlap_notices("review/two", two, Some("dan"))
        .await;
    assert_eq!(names(&found), vec![("review/one".into(), vec!["b".into()])]);
    assert_eq!(found[0].count, Some(1));
}

/// The kind counts as the content does, and a file both deleted is the
/// same on both.
#[tokio::test]
async fn kind_counts_and_a_file_gone_from_both_is_the_same() {
    use std::collections::BTreeMap;

    use leep_core::{FileChange, FileKind};

    use crate::tests::{changeset, rp};

    let r = roomy();
    let m = base(&r).await;
    // review/one deletes c and sets a to x.
    let one = commit(&r, &[m], &[("a", Some("x\n")), ("c", None)], "one").await;
    put_ref(&r, "review/one", one, "bea").await;
    r.review_overlaps_for("review/one", None).await.unwrap();
    // main deletes c too, and has a's content, but executable.
    let x = r
        .blobs()
        .put(bytes::Bytes::from_static(b"x\n"))
        .await
        .unwrap();
    let mut changes = BTreeMap::new();
    changes.insert(
        rp("a"),
        FileChange::Modify {
            content: x,
            kind: FileKind::Executable,
            size: 2,
        },
    );
    changes.insert(rp("c"), FileChange::Delete);
    let on_main = r
        .create_changeset(changeset(&[m], changes, "main"))
        .await
        .unwrap();
    put_ref(&r, "main", on_main, "ada").await;
    let two = commit(&r, &[m], &[("a", Some("y\n")), ("c", None)], "two").await;
    put_ref(&r, "review/two", two, "dan").await;
    let found = r
        .review_overlap_notices("review/two", two, Some("dan"))
        .await;
    assert_eq!(names(&found), vec![("review/one".into(), vec!["a".into()])]);
}

/// A ref left out because main has its files gives its place to the next
/// open ref: of four on `a`, main has the first one's, so the other three
/// are named, in order. With main lacking it, only the first three are.
#[tokio::test]
async fn a_ref_main_already_has_gives_its_place_to_the_next() {
    use crate::review_overlaps::MAX_NOTICES;

    for main_has_first in [true, false] {
        let r = roomy();
        let m = base(&r).await;
        // Made from the last to the first, so the newest-first order and
        // the name order agree whatever second each lands in.
        for i in (1..=4).rev() {
            let name = format!("review/r{i}");
            let body = format!("r{i}\n");
            let id = commit(&r, &[m], &[("a", Some(body.as_str()))], &name).await;
            put_ref(&r, &name, id, "bea").await;
            r.review_overlaps_for(&name, None).await.unwrap();
        }
        if main_has_first {
            let again = commit(&r, &[m], &[("a", Some("r1\n"))], "r1 again").await;
            put_ref(&r, "main", again, "ada").await;
        }
        let me = commit(&r, &[m], &[("a", Some("me\n"))], "me").await;
        put_ref(&r, "review/me", me, "dan").await;
        let found = r.review_overlap_notices("review/me", me, Some("dan")).await;
        let want: Vec<(String, Vec<String>)> = if main_has_first { 2..=4 } else { 1..=3 }
            .map(|i| (format!("review/r{i}"), vec!["a".to_string()]))
            .collect();
        assert_eq!(names(&found), want, "main has r1: {main_has_first}");
        assert_eq!(found.len(), MAX_NOTICES);
    }
}

/// At most `MAX_COMPARED` shared files are compared in one call; the rest
/// count as not on main, so the notice stays.
#[tokio::test]
async fn comparisons_stop_at_their_bound() {
    use crate::review_overlaps::MAX_COMPARED;

    let r = roomy();
    let m = base(&r).await;
    let files: Vec<String> = (0..MAX_COMPARED + 6).map(|i| format!("f{i:03}")).collect();
    let names_: Vec<&str> = files.iter().map(String::as_str).collect();
    review(&r, "review/one", m, &names_, "bea").await;
    r.review_overlaps_for("review/one", None).await.unwrap();
    let edits: Vec<(&str, Option<&str>)> = names_.iter().map(|f| (*f, Some("x\n"))).collect();
    let again = commit(&r, &[m], &edits, "all again").await;
    put_ref(&r, "main", again, "ada").await;
    let two = review(&r, "review/two", m, &names_, "dan").await;
    let found = r
        .review_overlap_notices("review/two", two, Some("dan"))
        .await;
    assert_eq!(found.len(), 1, "{found:?}");
    assert_eq!(found[0].count, Some(6));
    assert_eq!(found[0].untrusted.paths[0], files[MAX_COMPARED]);
}

/// Reads of one object, `target`, that wait for `delay` or fail while
/// `on`: what a cold cache on a slow or broken object store does to the
/// comparisons, and to nothing else.
#[derive(Default)]
struct SlowTrees {
    inner: leep_core::memory::MemoryBlobStore,
    target: std::sync::Mutex<Option<Hash>>,
    /// How long a read of `target` waits.
    delay: std::sync::Mutex<Duration>,
    on: AtomicBool,
    fail: AtomicBool,
}

#[async_trait::async_trait]
impl leep_core::BlobStore for SlowTrees {
    async fn put_with_hash(&self, hash: Hash, data: bytes::Bytes) -> leep_core::Result<()> {
        self.inner.put_with_hash(hash, data).await
    }
    async fn get(&self, hash: &Hash) -> leep_core::Result<Option<bytes::Bytes>> {
        let hit = *self.target.lock().unwrap() == Some(*hash);
        if hit && self.on.load(Ordering::SeqCst) {
            if self.fail.load(Ordering::SeqCst) {
                return Err(leep_core::Error::Storage("injected".into()));
            }
            let delay = *self.delay.lock().unwrap();
            tokio::time::sleep(delay).await;
        }
        self.inner.get(hash).await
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

/// Two review refs on `a`, worked out by a second repository over the same
/// stores (its caches cold for what comes after), and then main moved to a
/// changeset with ref one's `a`: a comparison would leave ref one out, if
/// main's root tree, the store's target, could be read. Returns (writer, reader, ref two's head).
async fn compared_on_a_cold_store(budget: Duration) -> (Repo, Repo, Arc<SlowTrees>, ChangesetId) {
    let blobs = Arc::new(SlowTrees::default());
    let meta = Arc::new(leep_core::memory::MemoryMetaStore::new());
    let w = Repo::new(blobs.clone(), meta.clone());
    let reader = Repo::new(blobs.clone(), meta).with_review_overlap_budget(budget);
    let m = base(&w).await;
    review(&w, "review/one", m, &["a"], "bea").await;
    let two = review(&w, "review/two", m, &["a"], "dan").await;
    for _ in 0..2 {
        reader
            .review_overlaps_for("review/two", None)
            .await
            .unwrap();
        settle(&reader).await;
    }
    let before = reader
        .review_overlaps_for("review/two", None)
        .await
        .unwrap();
    assert_eq!(
        names(&before.notices),
        vec![("review/one".into(), vec!["a".into()])],
        "{before:?}"
    );
    let again = commit(
        &w,
        &[m],
        &[("a", Some("x\n")), ("c", Some("main\n"))],
        "again",
    )
    .await;
    put_ref(&w, "main", again, "ada").await;
    *blobs.target.lock().unwrap() = Some(w.root_tree(again).await.unwrap());
    *blobs.delay.lock().unwrap() = Duration::from_secs(60);
    blobs.on.store(true, Ordering::SeqCst);
    (w, reader, blobs, two)
}

/// Main's tree takes a minute to read: the comparisons stop at their own
/// limit, four fifths of the land's budget, and the notice goes out within the
/// budget with the file counted as before. The GET stops at its own limit
/// too. The budget here is 2 s so that only the store's delay, not the
/// machine's speed, decides.
#[tokio::test]
async fn a_slow_store_keeps_the_notice_within_the_budget() {
    use crate::review_overlaps::GET_COMPARE_WINDOW;

    let budget = Duration::from_secs(2);
    let (_w, r, _blobs, two) = compared_on_a_cold_store(budget).await;
    let started = std::time::Instant::now();
    let found = r
        .review_overlap_notices("review/two", two, Some("dan"))
        .await;
    let took = started.elapsed();
    assert_eq!(names(&found), vec![("review/one".into(), vec!["a".into()])]);
    assert!(took < budget, "{took:?}");
    let started = std::time::Instant::now();
    let listed = r.review_overlaps_for("review/two", None).await.unwrap();
    assert_eq!(names(&listed.notices), names(&found));
    assert!(
        started.elapsed() < GET_COMPARE_WINDOW * 4,
        "{:?}",
        started.elapsed()
    );
}

/// A read of main's tree fails: the notice stays.
#[tokio::test]
async fn a_failed_lookup_keeps_the_notice() {
    let (_w, r, blobs, two) = compared_on_a_cold_store(Duration::from_secs(30)).await;
    blobs.fail.store(true, Ordering::SeqCst);
    let found = r
        .review_overlap_notices("review/two", two, Some("dan"))
        .await;
    assert_eq!(names(&found), vec![("review/one".into(), vec!["a".into()])]);
}

/// The control for the two above: with the store fast again, the same
/// setup leaves ref one out.
#[tokio::test]
async fn a_cold_store_that_answers_leaves_the_ref_out() {
    let (_w, r, blobs, two) = compared_on_a_cold_store(Duration::from_secs(30)).await;
    blobs.on.store(false, Ordering::SeqCst);
    assert!(r
        .review_overlap_notices("review/two", two, Some("dan"))
        .await
        .is_empty());
}

/// A metadata store whose `get_ref` of one name waits, while set: the last
/// step of `still_open` for that ref, slow as on a busy database.
#[derive(Default)]
struct SlowRef {
    inner: leep_core::memory::MemoryMetaStore,
    slow: std::sync::Mutex<Option<(String, Duration)>>,
}

#[async_trait::async_trait]
impl leep_core::MetaStore for SlowRef {
    async fn put_changeset(&self, cs: &leep_core::Changeset) -> leep_core::Result<ChangesetId> {
        self.inner.put_changeset(cs).await
    }
    async fn get_changeset(
        &self,
        id: &ChangesetId,
    ) -> leep_core::Result<Option<leep_core::Changeset>> {
        self.inner.get_changeset(id).await
    }
    async fn list_changesets(
        &self,
        after: Option<ChangesetId>,
        limit: usize,
    ) -> leep_core::Result<Vec<ChangesetId>> {
        self.inner.list_changesets(after, limit).await
    }
    async fn get_ref(&self, name: &str) -> leep_core::Result<Option<ChangesetId>> {
        let wait = self
            .slow
            .lock()
            .unwrap()
            .as_ref()
            .filter(|(n, _)| n == name)
            .map(|(_, d)| *d);
        if let Some(d) = wait {
            tokio::time::sleep(d).await;
        }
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
    ) -> leep_core::Result<Vec<leep_core::RefLogEntry>> {
        self.inner.ref_log(name, before_seq, limit).await
    }
    async fn list_refs(
        &self,
    ) -> leep_core::Result<std::collections::BTreeMap<String, ChangesetId>> {
        self.inner.list_refs().await
    }
    async fn get_derived(&self, kind: &str, key: &Hash) -> leep_core::Result<Option<bytes::Bytes>> {
        self.inner.get_derived(kind, key).await
    }
    async fn put_derived(
        &self,
        kind: &str,
        key: &Hash,
        value: bytes::Bytes,
    ) -> leep_core::Result<()> {
        self.inner.put_derived(kind, key, value).await
    }
    async fn cas_derived(
        &self,
        kind: &str,
        key: &Hash,
        expected: Option<&[u8]>,
        new: bytes::Bytes,
    ) -> leep_core::Result<bool> {
        self.inner.cas_derived(kind, key, expected, new).await
    }
}

/// The notices are worked out first, as without comparisons; the
/// comparisons come after, only in the time left before their limit. Here
/// the second ref's `still_open` takes 90% of the budget and the first
/// ref's comparison would succeed, slowly: run in between, as they once
/// were, the two would pass the budget and lose both notices. Both still go
/// out, in time, uncompared. Budget 4 s, so that only the delays decide.
#[tokio::test]
async fn slow_checks_and_a_slow_comparison_keep_the_notices_in_time() {
    let budget = Duration::from_secs(4);
    let blobs = Arc::new(SlowTrees::default());
    let meta = Arc::new(SlowRef::default());
    let w = Repo::new(blobs.clone(), meta.clone());
    let r = Repo::new(blobs.clone(), meta.clone()).with_review_overlap_budget(budget);
    let m = base(&w).await;
    // Made first, so named second however the clock falls.
    review(&w, "review/three", m, &["a"], "cy").await;
    review(&w, "review/one", m, &["a"], "bea").await;
    let two = review(&w, "review/two", m, &["a"], "dan").await;
    for _ in 0..2 {
        r.review_overlaps_for("review/two", None).await.unwrap();
        settle(&r).await;
    }
    let both = || {
        vec![
            ("review/one".to_string(), vec!["a".to_string()]),
            ("review/three".to_string(), vec!["a".to_string()]),
        ]
    };
    let before = r.review_overlaps_for("review/two", None).await.unwrap();
    assert_eq!(names(&before.notices), both());
    // Main gets both refs' a.txt: a comparison that finished would leave
    // both out.
    let again = commit(
        &w,
        &[m],
        &[("a", Some("x\n")), ("c", Some("main\n"))],
        "again",
    )
    .await;
    put_ref(&w, "main", again, "ada").await;
    *blobs.target.lock().unwrap() = Some(w.root_tree(again).await.unwrap());
    *blobs.delay.lock().unwrap() = budget * 15 / 100;
    blobs.on.store(true, Ordering::SeqCst);
    *meta.slow.lock().unwrap() = Some(("review/three".into(), budget * 90 / 100));
    let started = std::time::Instant::now();
    let found = r
        .review_overlap_notices("review/two", two, Some("dan"))
        .await;
    let took = started.elapsed();
    assert_eq!(names(&found), both(), "{took:?}");
    assert!(took < budget, "{took:?}");
}
