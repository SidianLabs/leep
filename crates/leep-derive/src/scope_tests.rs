//! Every read of an unstored tree names its changeset (ADR 0069): each
//! entry point that turns a changeset into its tree reads under it. Each
//! test reads from a cold handle whose caches are emptied before every read
//! of a stored node, single and batched, and that refuses a derived node
//! read under no changeset ([`Repo::check_read_scope`]), so it fails on the
//! first unscoped read rather than when a busy server's caches drop the
//! right entry.

use std::sync::Arc;

use leep_core::{BlobStore, ChangesetId};

use crate::lazy_tree_tests::{
    between_repo, changes, cold, cold_forgetting, copy_on_unstored_parent, cs, rp,
    unstored_parent_and_other, Between,
};
use crate::Repo;

/// [`cold_forgetting`] that also refuses unscoped reads of derived nodes.
pub(crate) fn strict(blobs: &Between, r: &Repo) -> Repo {
    let f = cold_forgetting(blobs, r, |_| {});
    f.lazy
        .require_scope
        .store(true, std::sync::atomic::Ordering::Relaxed);
    f
}

/// A client commit on the landed base, its tree not stored, with
/// `a/b/c/g` added.
async fn unstored(blobs: &Arc<Between>, r: &Repo, base: ChangesetId) -> ChangesetId {
    let _ = blobs;
    let (parent, _) = unstored_parent_and_other(r, base).await;
    let root = r.root_tree(parent).await.unwrap();
    assert!(r.read_tree_stored_opt(root).await.unwrap().is_none());
    parent
}

/// Site 1: GET file reads one path of an unstored tree.
#[tokio::test]
async fn reading_a_file_of_an_unstored_tree_past_the_caches() {
    let (blobs, r, base) = between_repo().await;
    let id = unstored(&blobs, &r, base).await;
    let f = strict(&blobs, &r);
    let (info, data) = f.read_file(id, &rp("a/b/c/g")).await.unwrap().unwrap();
    assert_eq!(&data[..], b"line g\n");
    assert_eq!(info.size, 7);
    f.forget_lazy_trees();
    let dir = f.list_dir(id, "a/b/c").await.unwrap();
    assert_eq!(dir.entries.keys().collect::<Vec<_>>(), ["f", "g"]);
}

/// A client commit on `parent` writing `files`, its tree not stored.
pub(crate) async fn commit(
    r: &Repo,
    parent: ChangesetId,
    files: &[(&str, Option<&str>)],
) -> ChangesetId {
    let id = r
        .create_changeset(cs(&[parent], changes(r, files).await, "c"))
        .await
        .unwrap();
    let root = r.root_tree(id).await.unwrap();
    assert!(r.read_tree_stored_opt(root).await.unwrap().is_none());
    id
}

/// Site 3: blame walks a chain of unstored trees, one batch of steps at a
/// time.
#[tokio::test]
async fn blaming_a_file_down_unstored_trees_past_the_caches() {
    let (blobs, r, base) = between_repo().await;
    let c1 = commit(&r, base, &[("a/b/c/f", Some("line f\nline 2\n"))]).await;
    let c2 = commit(&r, c1, &[("a/b/c/f", Some("line f\nline 2\nline 3\n"))]).await;
    let f = strict(&blobs, &r);
    let b = f.blame(c2, &rp("a/b/c/f")).await.unwrap();
    let by: Vec<ChangesetId> = b.lines.iter().map(|l| l.changeset).collect();
    assert_eq!(by, [base, c1, c2]);
}

/// A squash claim (ADR 0129) builds the squash's tree on its parent's,
/// which may be unstored, to compare it with the tip's.
#[tokio::test]
async fn claiming_a_squash_on_an_unstored_parent_past_the_caches() {
    let (blobs, r, base) = between_repo().await;
    let parent = commit(&r, base, &[("a/b/c/f", Some("p\n"))]).await;
    let t1 = commit(&r, parent, &[("a/b/c/g", Some("t1\n"))]).await;
    let t2 = commit(&r, t1, &[("a/x", Some("t2\n"))]).await;
    let files = [("a/b/c/g", Some("t1\n")), ("a/x", Some("t2\n"))];
    let squash = cs(&[parent], changes(&r, &files).await, "squash");
    let f = strict(&blobs, &r);
    let (s, row) = f.create_squash(squash, t2, None).await.unwrap();
    assert_eq!(row.unwrap().holds, [t2, t1]);
    assert_eq!(
        f.root_tree(s).await.unwrap(),
        f.root_tree(t2).await.unwrap()
    );
}

/// Site 15: the warmer derives the history tree of a head whose parent's
/// tree is not stored; the wave reads both trees with no walk around it.
#[tokio::test]
async fn the_warmer_derives_a_heads_history_after_its_unstored_parent() {
    let (blobs, r, base) = between_repo().await;
    let c1 = commit(&r, base, &[("a/b/c/f", Some("line f\nline 2\n"))]).await;
    let c2 = commit(&r, c1, &[("a/k/m/n", Some("line n\nline 2\n"))]).await;
    r.meta().cas_ref("work", None, Some(c2)).await.unwrap();
    let f = strict(&blobs, &r);
    let mut w = crate::warm::Warmer::new(f.clone(), true);
    w.pass().await.unwrap();
    use crate::derived::DerivedKind;
    let kind = crate::derived::HistoryTree::NAME;
    for id in [c1, c2] {
        assert!(r.meta().get_derived(kind, &id.0).await.unwrap().is_some());
    }
}

/// Site 4: the path log, its reference scan, and the follow walk across a
/// rename compare each changeset's entry with its first parent's, down
/// unstored trees.
#[tokio::test]
async fn a_path_log_down_unstored_trees_past_the_caches() {
    let (blobs, r, base) = between_repo().await;
    let c1 = commit(&r, base, &[("a/b/c/f", Some("line f\nline 2\n"))]).await;
    let c2 = commit(&r, c1, &[("a/k/m/n", Some("line n\nline 2\n"))]).await;
    let c3 = commit(
        &r,
        c2,
        &[("a/b/c/f", None), ("a/b/c/moved", Some("line f\nline 2\n"))],
    )
    .await;
    let ids =
        |v: Vec<leep_core::api::ChangesetInfo>| v.into_iter().map(|i| i.id).collect::<Vec<_>>();
    let f = strict(&blobs, &r);
    let filter = crate::LogFilter::default();
    assert_eq!(
        ids(f.log_scan(c3, Some("a/b/c/f"), 10, &filter).await.unwrap()),
        [c3, c1, base]
    );
    f.forget_lazy_trees();
    assert_eq!(
        ids(f.log(c3, Some("a/b/c/f"), 10).await.unwrap()),
        [c3, c1, base]
    );
    f.forget_lazy_trees();
    let followed = f.log_follow(c3, "a/b/c/moved", 10, &filter).await.unwrap();
    assert_eq!(ids(followed), [c3, c1, base]);
}

/// Site 5: the owners a review status names, read from a head whose tree
/// is not stored.
#[tokio::test]
async fn owners_of_an_unstored_head_past_the_caches() {
    let (blobs, r, base) = between_repo().await;
    let c1 = commit(&r, base, &[("a/b/OWNERS", Some("alice\n"))]).await;
    let c2 = commit(&r, c1, &[("a/b/c/f", Some("line f\nline 2\n"))]).await;
    let f = strict(&blobs, &r);
    let mut o = crate::owners::OwnersResolver::new(&f, Some(c2))
        .await
        .unwrap();
    let owners = o.owners_of(&rp("a/b/c/f")).await.unwrap();
    assert_eq!(owners.into_iter().collect::<Vec<_>>(), ["alice"]);
}

/// Deriving a changeset's root tree row reads its parent's tree, and only
/// under the parent: under a scope that names the changeset itself, a lost
/// node of the parent's tree sent the read to derive the very row being
/// derived, again in each new wave, without end. A GET of a file whose
/// root row a process has not seen (retired into a segment it has not
/// loaded, or dropped) reads under the changeset.
#[tokio::test]
async fn deriving_a_root_row_reads_only_under_the_parent() {
    let (blobs, r, base) = between_repo().await;
    let c1 = commit(&r, base, &[("a/b/c/f", Some("line f\nline 2\n"))]).await;
    let c2 = commit(&r, c1, &[("a/k/m/n", Some("line n\nline 2\n"))]).await;
    use crate::derived::DerivedKind;
    r.meta()
        .delete_derived_keys(&[crate::derived::RootTree::NAME], &[c2.0])
        .await
        .unwrap();
    let f = strict(&blobs, &r);
    let path = rp("a/k/m/n");
    let read = f.read_file(c2, &path);
    let (_, data) = tokio::time::timeout(std::time::Duration::from_secs(10), read)
        .await
        .expect("the read ends")
        .unwrap()
        .unwrap();
    assert_eq!(&data[..], b"line n\nline 2\n");
}

/// Site 6: a create on a parent whose tree is not stored builds on that
/// tree, stored (an eager create, and the changesets a rebase makes) or
/// not (a lazy one).
#[tokio::test]
async fn creating_on_an_unstored_parent_past_the_caches() {
    for lazy in [false, true] {
        let (blobs, r, base) = between_repo().await;
        let (parent, other) = unstored_parent_and_other(&r, base).await;
        let f = strict(&blobs, &r).with_lazy_create_trees(lazy);
        let files = changes(&f, &[("a/b/c/h", Some("line h\n"))]).await;
        let id = f
            .create_changeset(cs(&[parent], files, "on"))
            .await
            .unwrap();
        f.forget_lazy_trees();
        let names: Vec<String> = f
            .list_dir(id, "a/b/c")
            .await
            .unwrap()
            .entries
            .into_keys()
            .collect();
        assert_eq!(names, ["f", "g", "h"], "lazy {lazy}");
        f.forget_lazy_trees();
        match f.rebase(other, parent).await.unwrap() {
            leep_core::api::RebaseResponse::Rebased { .. } => {}
            x => panic!("{x:?}"),
        }
    }
}

/// A create on a run of unstored trees as long as one may be: the next
/// stores its tree, built on the whole run's.
#[tokio::test]
async fn creating_at_the_end_of_the_longest_unstored_run_past_the_caches() {
    let (blobs, r, base) = between_repo().await;
    let mut tip = base;
    for i in 0..crate::lazy_tree::MAX_LAZY_DEPTH {
        let line = format!("line {i}\n");
        tip = commit(&r, tip, &[("a/b/c/f", Some(line.as_str()))]).await;
    }
    let f = strict(&blobs, &r).with_lazy_create_trees(true);
    let files = changes(&f, &[("s/t/u/w", Some("line w\n"))]).await;
    let id = f.create_changeset(cs(&[tip], files, "on")).await.unwrap();
    let root = f.root_tree(id).await.unwrap();
    assert!(f.read_tree_stored_opt(root).await.unwrap().is_some());
    f.forget_lazy_trees();
    let (_, data) = f.read_file(id, &rp("a/b/c/f")).await.unwrap().unwrap();
    let last = format!("line {}\n", crate::lazy_tree::MAX_LAZY_DEPTH - 1);
    assert_eq!(&data[..], last.as_bytes());
}

/// Site 16: a search the index does not cover yet, bounded while another
/// process holds the index lease, scans the filters of an unstored tree,
/// and a later page resumes at a changeset whose root row this process
/// has not seen.
#[tokio::test]
async fn a_bounded_search_of_an_unstored_tree_past_the_caches() {
    let (blobs, r, base) = between_repo().await;
    let c1 = commit(&r, base, &[("a/b/c/f", Some("line f\nline 2\n"))]).await;
    let c2 = commit(&r, c1, &[("a/k/m/n", Some("line n\nline 2\n"))]).await;
    crate::bounded_tests::hold_leases(r.meta().as_ref()).await;
    let f = strict(&blobs, &r);
    let budgets = crate::indexing::Budgets {
        search_files: 10_000,
        ..Default::default()
    };
    let q = crate::bounded_tests::bounded(&f, budgets);
    let mut query = crate::SearchQuery::new("line");
    query.limit = 2;
    let rev = c2.to_string();
    let first = q
        .search_page_indexed(&rev, &query, None, crate::indexing::Freshness::Retry)
        .await
        .unwrap();
    assert!(first.scanned > 0, "the search scanned unindexed files");
    let first = first.value;
    assert_eq!(first.matches.len(), 2);
    use crate::derived::DerivedKind;
    r.meta()
        .delete_derived_keys(&[crate::derived::RootTree::NAME], &[c2.0])
        .await
        .unwrap();
    f.forget_lazy_trees();
    let next = first.next.expect("a next page");
    let rest = q
        .search_page_indexed(&rev, &query, Some(&next), crate::indexing::Freshness::Retry)
        .await
        .unwrap()
        .value;
    assert!(!rest.matches.is_empty());
}

/// A search filter derivation patches on its first parent's tree, which it
/// does not need: when that tree does not derive (here a stored directory
/// it is built on was lost), a server derives the rows whole. With the
/// scope check on, as in the scope tests, it fails instead, so a
/// predecessor read under the wrong changesets does not hide behind it. A
/// corrupt node is not absorbed: the derivation fails.
#[tokio::test]
async fn an_unreadable_predecessor_gives_whole_rows_in_a_server_only() {
    for (corrupt, check) in [(false, false), (false, true), (true, false)] {
        let (blobs, r, base) = between_repo().await;
        let (parent, copy) = copy_on_unstored_parent(&r, base).await;
        r.derive_search(parent).await.unwrap();
        let root = r.root_tree(copy).await.unwrap();
        assert!(r.read_tree_stored_opt(root).await.unwrap().is_some());
        // The stored directory the parent's tree is built on: its tree no
        // longer derives, the copy's (stored) still reads.
        let base_root = r.root_tree(base).await.unwrap();
        let Some(leep_core::TreeEntry::Dir { tree: lost }) =
            r.entry_at(base_root, "a/b/c").await.unwrap()
        else {
            panic!("a/b/c is a directory");
        };
        blobs.inner.delete(&lost).await.unwrap();
        if corrupt {
            let junk = bytes::Bytes::from_static(b"not a tree node");
            blobs.inner.put_with_hash(lost, junk).await.unwrap();
        }
        let f = cold(&r);
        let proot = f.root_tree(parent).await.unwrap();
        let err = crate::Repo::under(&[parent], f.read_tree(proot)).await;
        assert!(err.is_err(), "the parent's tree does not read: {err:?}");
        f.lazy
            .require_scope
            .store(check, std::sync::atomic::Ordering::Relaxed);
        let got = f.derive_search(copy).await;
        let case = format!("corrupt {corrupt}, check {check}");
        if check || corrupt {
            let e = got.expect_err(&case);
            let corrupt_error = matches!(&e, leep_core::Error::Storage(m) if m.contains("corrupt"));
            assert_eq!(corrupt_error, corrupt, "{case}: {e}");
            continue;
        }
        got.unwrap();
        let found = f.search(copy, &crate::SearchQuery::new("line")).await;
        assert_eq!(found.unwrap().matches.len(), 5);
        let row = r
            .meta()
            .get_derived(crate::search::TREE_KIND, &root)
            .await
            .unwrap();
        assert!(row.is_some());
    }
}

/// The predecessor fallback for a tree past the chain limit: no tree on
/// the predecessor's first-parent line within [`MAX_LAZY_CHAIN`] is stored
/// (their roots lost), so its tree does not derive, and a server derives
/// the copy's rows whole.
///
/// [`MAX_LAZY_CHAIN`]: crate::lazy_tree::MAX_LAZY_CHAIN
#[tokio::test]
async fn a_predecessor_past_the_chain_limit_gives_whole_rows() {
    let (blobs, r, base) = between_repo().await;
    let mut line = vec![base];
    for i in 0..crate::lazy_tree::MAX_LAZY_CHAIN + 2 {
        let path = format!("x/{i}");
        let c = cs(
            &[*line.last().unwrap()],
            changes(&r, &[(&path, Some("line x\n"))]).await,
            "c",
        );
        line.push(r.create_changeset(c).await.unwrap());
    }
    let tip = *line.last().unwrap();
    r.derive_search(tip).await.unwrap();
    let other = cs(
        &[base],
        changes(&r, &[("a/b/c/h", Some("line h\n"))]).await,
        "other",
    );
    let other = r.create_changeset(other).await.unwrap();
    let copy = match r.rebase(other, tip).await.unwrap() {
        leep_core::api::RebaseResponse::Rebased { id } => id,
        x => panic!("{x:?}"),
    };
    let root = r.root_tree(copy).await.unwrap();
    assert!(r.read_tree_stored_opt(root).await.unwrap().is_some());
    for &id in &line[1..] {
        let h = r.root_tree(id).await.unwrap();
        blobs.inner.delete(&h).await.unwrap();
    }
    let f = cold(&r);
    let proot = f.root_tree(tip).await.unwrap();
    let err = crate::Repo::under(&[tip], f.read_tree(proot))
        .await
        .unwrap_err();
    assert!(err.is_no_stored_tree(), "{err:?}");
    f.derive_search(copy).await.unwrap();
    let found = f
        .search(copy, &crate::SearchQuery::new("line"))
        .await
        .unwrap();
    assert_eq!(
        found.matches.len(),
        crate::lazy_tree::MAX_LAZY_CHAIN + 2 + 4
    );
}

/// Site 4 in a bounded query: while another process holds the index lease,
/// the path log and the follow walk examine the changesets without rows
/// directly, each against its first parent's tree.
#[tokio::test]
async fn a_bounded_path_log_examines_unstored_trees_past_the_caches() {
    let (blobs, r, base) = between_repo().await;
    let c1 = commit(&r, base, &[("a/b/c/f", Some("line f\nline 2\n"))]).await;
    let c2 = commit(&r, c1, &[("a/k/m/n", Some("line n\nline 2\n"))]).await;
    let c3 = commit(
        &r,
        c2,
        &[("a/b/c/f", None), ("a/b/c/moved", Some("line f\nline 2\n"))],
    )
    .await;
    crate::bounded_tests::hold_leases(r.meta().as_ref()).await;
    let f = strict(&blobs, &r);
    let q = crate::bounded_tests::bounded(&f, crate::indexing::Budgets::default());
    let ids = |p: crate::LogPage| p.entries.into_iter().map(|i| i.id).collect::<Vec<_>>();
    for (path, follow) in [("a/b/c/f", false), ("a/b/c/moved", true)] {
        let params = crate::LogParams {
            path: Some(path.into()),
            follow,
            ..Default::default()
        };
        f.forget_lazy_trees();
        let got = q
            .log_page_indexed(c3, &params, 10, None, crate::indexing::Freshness::Retry)
            .await
            .unwrap();
        assert!(
            got.scanned > 0,
            "{path}: the log examined changesets without rows"
        );
        assert_eq!(ids(got.value), [c3, c1, base], "{path}");
    }
}

/// The notes paths: a note posted at a changeset whose tree is not stored,
/// and its staleness judged at such a head, from its own revision's tree
/// when the head no longer has the path.
#[tokio::test]
async fn notes_on_unstored_trees_past_the_caches() {
    use leep_core::api::{AddNoteRequest, NoteAnchor};
    let (blobs, r, base) = between_repo().await;
    let c1 = commit(&r, base, &[("a/b/c/f", Some("line f\nline 2\n"))]).await;
    let c2 = commit(&r, c1, &[("a/k/m/n", Some("line n\nline 2\n"))]).await;
    assert!(r
        .meta()
        .cas_ref("main", Some(base), Some(c2))
        .await
        .unwrap());
    let f = strict(&blobs, &r);
    let add = |anchor: &str| AddNoteRequest {
        kind: "gotcha".into(),
        anchor: NoteAnchor {
            kind: "path".into(),
            value: anchor.into(),
        },
        at: Some(c2.to_string()),
        at_candidates: vec![],
        lines: None,
        title: "t".into(),
        body: String::new(),
        supersedes: None,
        agent_model: None,
    };
    let agent = leep_core::coord::NoteTrust::Agent;
    let file = f
        .add_note("ada", agent, None, add("a/b/c/f"))
        .await
        .unwrap();
    let dir = f.add_note("ada", agent, None, add("a/k/m")).await.unwrap();
    let c3 = commit(&r, c2, &[("a/k/m/n", None)]).await;
    assert!(r.meta().cas_ref("main", Some(c2), Some(c3)).await.unwrap());
    f.forget_lazy_trees();
    let all = f.notes(&Default::default()).await.unwrap().notes;
    let stale = |id: u64| all.iter().find(|n| n.id == id).unwrap().stale;
    assert_eq!(stale(file.id), Some(false));
    assert_eq!(stale(dir.id), Some(true));
}

/// Commits c1, c2 and c3 on `base`, their trees not stored, and the root
/// rows of c1 and c3 deleted: c1's is missing above c2's, which is present.
async fn row_missing_above_a_present_one(r: &Repo, base: ChangesetId) -> [ChangesetId; 3] {
    let c1 = commit(r, base, &[("a/b/c/f", Some("line f\nline 2\n"))]).await;
    let c2 = commit(r, c1, &[("a/k/m/n", Some("line n\nline 2\n"))]).await;
    let c3 = commit(r, c2, &[("s/t/u/v", Some("line v\nline 2\n"))]).await;
    use crate::derived::DerivedKind;
    r.meta()
        .delete_derived_keys(&[crate::derived::RootTree::NAME], &[c1.0, c3.0])
        .await
        .unwrap();
    [c1, c2, c3]
}

/// Deriving c3's root row needs c2's tree; a lost node of it needs c1's
/// row, which the derivation's range does not reach (its walk down stops at
/// c2's row). It is derived one derivation deeper, and the read answers.
#[tokio::test]
async fn a_root_row_missing_above_a_present_one_is_derived_past_the_caches() {
    let (blobs, r, base) = between_repo().await;
    let [c1, _, c3] = row_missing_above_a_present_one(&r, base).await;
    let f = strict(&blobs, &r);
    let path = rp("a/b/c/f");
    let read = f.read_file(c3, &path);
    let (_, data) = tokio::time::timeout(std::time::Duration::from_secs(10), read)
        .await
        .expect("the read ends")
        .unwrap()
        .unwrap();
    assert_eq!(&data[..], b"line f\nline 2\n");
    use crate::derived::DerivedKind;
    for id in [c1, c3] {
        let row = r.meta().get_derived(crate::derived::RootTree::NAME, &id.0);
        assert!(row.await.unwrap().is_some(), "{id}'s row is stored again");
    }
}

/// The same read already as deep as root tree derivations may nest: the
/// row it would derive one deeper is refused, naming the repair, instead of
/// nesting further or answering that the changeset has no tree.
#[tokio::test]
async fn nested_root_derivations_stop_at_the_bound_naming_the_repair() {
    let (blobs, r, base) = between_repo().await;
    let [_, _, c3] = row_missing_above_a_present_one(&r, base).await;
    let f = strict(&blobs, &r);
    let path = rp("a/b/c/f");
    use crate::derived::DerivedKind;
    type Read<'a> = std::pin::Pin<
        Box<
            dyn std::future::Future<
                    Output = leep_core::Result<Option<(leep_core::api::FileInfo, bytes::Bytes)>>,
                > + Send
                + 'a,
        >,
    >;
    let mut read: Read<'_> = Box::pin(f.read_file(c3, &path));
    for _ in 0..crate::lazy_tree::MAX_ROOT_NESTING {
        read = Box::pin(crate::derived::nested(crate::derived::RootTree::NAME, read));
    }
    let err = tokio::time::timeout(std::time::Duration::from_secs(10), read)
        .await
        .expect("the read ends")
        .unwrap_err();
    assert!(
        matches!(&err, leep_core::Error::Other(m) if m.contains("repair rederive --kind root_tree")),
        "{err:?}"
    );
}

/// The lands' answers, which must all be `Landed`, and whether each was
/// rebased.
fn landed(resp: leep_core::api::LandResponse) -> bool {
    match resp {
        leep_core::api::LandResponse::Landed { rebased, .. } => rebased,
        other => panic!("not landed: {other:?}"),
    }
}

/// Site 7: a land that moves a ref to a changeset as it is stores the tree
/// its create left out, reading it from the parent's.
#[tokio::test]
async fn a_fast_forward_stages_an_unstored_tree_past_the_caches() {
    let (blobs, r, base) = between_repo().await;
    let id = commit(&r, base, &[("a/b/c/g", Some("line g\n"))]).await;
    let f = strict(&blobs, &r);
    assert!(!landed(f.land(id, "main").await.unwrap()));
    let root = r.root_tree(id).await.unwrap();
    assert!(r.read_tree_stored_opt(root).await.unwrap().is_some());
}

/// Site 8: the fast path copies each member of a stack with its own
/// changes, less those its parent already had, read from the parent's
/// unstored tree.
#[tokio::test]
async fn a_fast_replay_reads_unstored_members_past_the_caches() {
    let (blobs, r, base) = between_repo().await;
    let other = commit(&r, base, &[("s/t/u/w", Some("line w\n"))]).await;
    // Stored, so its own land is site 7's and not this test's.
    assert!(r.materialize_tree(other).await.unwrap());
    let c1 = commit(&r, base, &[("a/b/c/f", Some("line f\nline 2\n"))]).await;
    // The second member repeats a file its parent has: a change of nothing.
    let c2 = commit(
        &r,
        c1,
        &[
            ("a/b/c/f", Some("line f\nline 2\n")),
            ("a/k/m/n", Some("line n\nline 2\n")),
        ],
    )
    .await;
    let f = strict(&blobs, &r);
    assert!(!landed(f.land(other, "main").await.unwrap()));
    assert!(landed(f.land(c2, "main").await.unwrap()));
    let lookups = f.land_queues.lookups.lock().unwrap().clone();
    assert_eq!(
        lookups.last().map(|(_, l)| *l),
        Some(crate::land_fast::Lookup::Hit),
        "{lookups:?}"
    );
    let head = r.meta().get_ref("main").await.unwrap().unwrap();
    let (_, data) = r.read_file(head, &rp("a/k/m/n")).await.unwrap().unwrap();
    assert_eq!(&data[..], b"line n\nline 2\n");
    let (_, data) = r.read_file(head, &rp("s/t/u/w")).await.unwrap().unwrap();
    assert_eq!(&data[..], b"line w\n");
}

/// Site 9: the slow path merges each member onto the head, reading the
/// head's tree only at the member's paths (the restricted merge).
#[tokio::test]
async fn a_slow_replay_merges_unstored_members_past_the_caches() {
    let (blobs, r, base) = between_repo().await;
    let other = commit(&r, base, &[("a/b/c/f", Some("line 0\nline f\n"))]).await;
    // Stored, so its own land is site 7's and not this test's.
    assert!(r.materialize_tree(other).await.unwrap());
    let c1 = commit(&r, base, &[("a/b/c/f", Some("line f\nline 2\n"))]).await;
    let c2 = commit(&r, c1, &[("a/k/m/n", Some("line n\nline 2\n"))]).await;
    let f = strict(&blobs, &r).with_land_fast_path(false);
    assert!(!landed(f.land(other, "main").await.unwrap()));
    assert!(landed(f.land(c2, "main").await.unwrap()));
    let head = r.meta().get_ref("main").await.unwrap().unwrap();
    let (_, data) = r.read_file(head, &rp("a/b/c/f")).await.unwrap().unwrap();
    assert_eq!(&data[..], b"line 0\nline f\nline 2\n");
}

/// Site 7 in a batch: lands queued together replay and stage under the
/// batch's changesets, each its own first.
#[tokio::test]
async fn a_batch_of_unstored_lands_past_the_caches() {
    let (blobs, r, base) = between_repo().await;
    let ids = [
        commit(&r, base, &[("a/b/c/g", Some("line g\n"))]).await,
        commit(&r, base, &[("a/k/m/x", Some("line x\n"))]).await,
        commit(&r, base, &[("s/t/u/y", Some("line y\n"))]).await,
    ];
    let f = strict(&blobs, &r);
    // Spawned before the leader runs, so it takes them as one batch.
    let tasks: Vec<_> = ids
        .iter()
        .map(|&id| {
            let f = f.clone();
            tokio::spawn(async move { f.land(id, "main").await })
        })
        .collect();
    for t in tasks {
        landed(t.await.unwrap().unwrap());
    }
    let batches = f.land_queues.batches.lock().unwrap().clone();
    assert!(batches.iter().any(|b| b.len() > 1), "{batches:?}");
    let head = r.meta().get_ref("main").await.unwrap().unwrap();
    for p in ["a/b/c/g", "a/k/m/x", "s/t/u/y"] {
        assert!(r.read_file(head, &rp(p)).await.unwrap().is_some(), "{p}");
    }
}

/// Site 9 for a rebase: the merge reads the changeset, the head it goes
/// onto and the changeset's parent, both sides unstored.
#[tokio::test]
async fn a_rebase_onto_an_unstored_head_past_the_caches() {
    let (blobs, r, base) = between_repo().await;
    let onto = commit(&r, base, &[("a/b/c/f", Some("line 0\nline f\n"))]).await;
    let c = commit(
        &r,
        base,
        &[
            ("a/b/c/f", Some("line f\nline 2\n")),
            ("a/k/m/o", Some("line o\n")),
        ],
    )
    .await;
    let f = strict(&blobs, &r);
    let id = match f.rebase(c, onto).await.unwrap() {
        leep_core::api::RebaseResponse::Rebased { id } => id,
        other => panic!("{other:?}"),
    };
    let (_, data) = f.read_file(id, &rp("a/b/c/f")).await.unwrap().unwrap();
    assert_eq!(&data[..], b"line 0\nline f\nline 2\n");
    assert!(f.read_file(id, &rp("a/k/m/o")).await.unwrap().is_some());
}

/// Site 9 for `/v1/merge` of a criss-cross: two unstored bases, each
/// merged into the other's line, so the merge reconciles them.
#[tokio::test]
async fn a_criss_cross_merge_of_unstored_bases_past_the_caches() {
    use crate::lazy_tree_tests::{changes, cs};
    let (blobs, r, base) = between_repo().await;
    let x = commit(&r, base, &[("a/k/m/x", Some("line x\n"))]).await;
    let y = commit(&r, base, &[("s/t/u/y", Some("line y\n"))]).await;
    let m1 = cs(
        &[x, y],
        changes(&r, &[("s/t/u/y", Some("line y\n"))]).await,
        "m1",
    );
    let m1 = r.create_changeset(m1).await.unwrap();
    let m2 = cs(
        &[y, x],
        changes(&r, &[("a/k/m/x", Some("line x\n"))]).await,
        "m2",
    );
    let m2 = r.create_changeset(m2).await.unwrap();
    let ours = commit(&r, m1, &[("a/b/c/f", Some("line 0\nline f\n"))]).await;
    let theirs = commit(&r, m2, &[("a/b/c/f", Some("line f\nline 2\n"))]).await;
    let f = strict(&blobs, &r);
    let mut bases = f.merge_bases(ours, theirs).await.unwrap();
    bases.sort();
    let mut want = vec![x, y];
    want.sort();
    assert_eq!(bases, want);
    let req = leep_core::api::MergeRequest {
        parents: [ours, theirs],
        message: "merge".into(),
        authorship: leep_core::api::Authorship {
            author: "t".into(),
            timestamp: Some(1),
        },
        extra: Default::default(),
    };
    let id = match f.merge(req).await.unwrap() {
        leep_core::api::MergeResponse::Merged { id } => id,
        other => panic!("{other:?}"),
    };
    let (_, data) = f.read_file(id, &rp("a/b/c/f")).await.unwrap().unwrap();
    assert_eq!(&data[..], b"line 0\nline f\nline 2\n");
    for p in ["a/k/m/x", "s/t/u/y"] {
        assert!(f.read_file(id, &rp(p)).await.unwrap().is_some(), "{p}");
    }
}

/// `missing_dirs`: deriving the search rows of an unstored head reads its
/// tree and its first parent's, under both.
#[tokio::test]
async fn deriving_search_rows_of_an_unstored_head_past_the_caches() {
    let (blobs, r, base) = between_repo().await;
    let c1 = commit(&r, base, &[("a/b/c/g", Some("line g\n"))]).await;
    let c2 = commit(&r, c1, &[("a/k/m/o", Some("line o\n"))]).await;
    let f = strict(&blobs, &r);
    let report = f.derive_search(c2).await.unwrap();
    assert!(report.tree_rows > 0, "{report:?}");
    let root = r.root_tree(c2).await.unwrap();
    let kind = crate::search::TREE_KIND;
    assert!(r.meta().get_derived(kind, &root).await.unwrap().is_some());
}

/// `git_tree_id`: a changeset's git commit id walks its whole unstored
/// tree for the tree's git id.
#[tokio::test]
async fn the_git_commit_of_an_unstored_changeset_past_the_caches() {
    let (blobs, r, base) = between_repo().await;
    let c = commit(&r, base, &[("a/b/c/g", Some("line g\n"))]).await;
    let f = strict(&blobs, &r);
    let oid = f.git_commit_id(c).await.unwrap();
    assert_eq!(
        f.git_object(&oid).await.unwrap(),
        Some(crate::git_map::GitObject::Commit(c))
    );
}

/// A land check (ADR 0060 section 3) replays unstored members as the land
/// does, on its dry-run handle.
#[tokio::test]
async fn a_land_check_replays_unstored_members_past_the_caches() {
    let (blobs, r, base) = between_repo().await;
    let other = commit(&r, base, &[("a/b/c/f", Some("line 0\nline f\n"))]).await;
    assert!(r.materialize_tree(other).await.unwrap());
    let c1 = commit(&r, base, &[("a/b/c/f", Some("line f\nline 2\n"))]).await;
    let c2 = commit(&r, c1, &[("a/k/m/n", Some("line n\nline 2\n"))]).await;
    let f = strict(&blobs, &r).with_land_fast_path(false);
    assert!(!landed(f.land(other, "main").await.unwrap()));
    let (checked, _) = f.land_check_facts(c2, "main", true, None).await;
    let landed_copy = match checked.unwrap() {
        leep_core::api::LandResponse::Landed {
            landed,
            rebased: true,
            attempts: 0,
        } => landed,
        other => panic!("{other:?}"),
    };
    match f.land(c2, "main").await.unwrap() {
        leep_core::api::LandResponse::Landed { landed, .. } => assert_eq!(landed, landed_copy),
        other => panic!("{other:?}"),
    }
}

/// Site 9 for a land that leaves a stack member out under the strict
/// policy: the stack is judged whole first without that member
/// (`whole_without`, land_split.rs), merging each member's tree and the
/// stack's on unstored trees. `a` landed on `main` and was reverted; a pick
/// of it, `c` (a server copy, so stored), under `x` and `z`, client commits
/// whose trees are not stored, is left out, and only `x` and `z` land.
/// The caches are emptied before every tree read, so only the land's
/// scope can derive the members' nodes.
#[tokio::test]
async fn a_strict_land_leaving_a_member_out_past_the_caches() {
    use leep_core::api::{LandResponse, LandSkip, LandSkipReason, RebaseResponse};
    let (blobs, r, base) = between_repo().await;
    // Landed, so whether their trees are stored is not this test's.
    let landed_on = |parent: ChangesetId,
                     files: &'static [(&'static str, Option<&'static str>)]| {
        let r = r.clone();
        async move {
            let id = r
                .create_changeset(cs(&[parent], changes(&r, files).await, "c"))
                .await
                .unwrap();
            r.land(id, "main").await.unwrap();
            id
        }
    };
    let y = landed_on(base, &[("a/k/m/y", Some("line y\n"))]).await;
    let a = landed_on(y, &[("a/b/c/f", Some("line A\n"))]).await;
    landed_on(a, &[("a/b/c/f", Some("line f\n"))]).await;
    let c = match r.rebase(a, base).await.unwrap() {
        RebaseResponse::Rebased { id } => id,
        other => panic!("expected a copy: {other:?}"),
    };
    let x = commit(&r, c, &[("s/t/u/x", Some("line x\n"))]).await;
    let z = commit(&r, x, &[("a/k/m/z", Some("line z\n"))]).await;

    let f = strict(&blobs, &r)
        .with_land_conflicts(crate::LandConflicts::strict())
        .with_land_fast_path(false);
    f.lazy
        .forget_always
        .store(true, std::sync::atomic::Ordering::Relaxed);
    let (resp, facts) = f.land_keyed_facts(z, "main", None, true, None).await;
    let got = match resp.unwrap() {
        LandResponse::Landed { landed, .. } => landed,
        other => panic!("not landed: {other:?}"),
    };
    assert_eq!(
        facts.skipped,
        Some(vec![LandSkip {
            changeset: c,
            reason: LandSkipReason::OriginalInHistory,
            evidence: Some(a),
        }])
    );
    let read = |p: &'static str| {
        let r = r.clone();
        async move { r.read_file(got, &rp(p)).await.unwrap().map(|(_, d)| d) }
    };
    assert_eq!(read("s/t/u/x").await.as_deref(), Some(&b"line x\n"[..]));
    assert_eq!(read("a/k/m/z").await.as_deref(), Some(&b"line z\n"[..]));
    assert_eq!(read("a/b/c/f").await.as_deref(), Some(&b"line f\n"[..]));
}
