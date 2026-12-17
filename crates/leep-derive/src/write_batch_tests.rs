//! Tests of batched changeset creation (ADR 0123).

use std::collections::BTreeMap;
use std::sync::Arc;

use bytes::Bytes;
use leep_core::memory::{MemoryBlobStore, MemoryMetaStore};
use leep_core::store::DerivedRow;
use leep_core::{Changeset, ChangesetId, Error, FileChange, FileKind, Hash, RepoPath};

use crate::changeset_gc::{condemn_for_test, doom_for_test, is_condemned_for_test};
use crate::derived::{DerivedKind, Generation, LastMerge, RootTree, Skiplist};
use crate::gc::Doom;
use crate::Repo;

fn repo() -> Repo {
    Repo::new(
        Arc::new(MemoryBlobStore::new()),
        Arc::new(MemoryMetaStore::new()),
    )
}

fn rp(s: &str) -> RepoPath {
    RepoPath::new(s).unwrap()
}

async fn changes(r: &Repo, files: &[(String, Option<String>)]) -> BTreeMap<RepoPath, FileChange> {
    let mut out = BTreeMap::new();
    for (p, c) in files {
        let ch = match c {
            Some(t) => {
                let content = r.blobs().put(Bytes::from(t.clone())).await.unwrap();
                FileChange::Modify {
                    content,
                    kind: FileKind::Regular,
                    size: t.len() as u64,
                }
            }
            None => FileChange::Delete,
        };
        out.insert(rp(p), ch);
    }
    out
}

fn cs(parents: &[ChangesetId], changes: BTreeMap<RepoPath, FileChange>, n: usize) -> Changeset {
    Changeset {
        parents: parents.to_vec(),
        author: "t".into(),
        timestamp: n as i64,
        message: format!("c{n}"),
        changes,
        extra: BTreeMap::new(),
    }
}

fn mapping(n: usize) -> Vec<DerivedRow> {
    vec![DerivedRow::new(
        "test-mapping",
        Hash::of_blob(format!("git {n}").as_bytes()),
        Bytes::from(format!("{n}")),
    )]
}

/// The files of step `n` of a history with nested directories, rewrites,
/// deletes and a side branch merged back every tenth step.
fn files(n: usize) -> Vec<(String, Option<String>)> {
    let mut f = vec![
        (format!("src/m{}.rs", n % 7), Some(format!("v{n}\n"))),
        (format!("docs/d/{}.md", n % 3), Some(format!("doc {n}\n"))),
        ("README".to_string(), Some(format!("readme {n}\n"))),
    ];
    if n % 5 == 4 {
        f.push((format!("src/m{}.rs", (n + 3) % 7), None));
    }
    f
}

/// Build the same history through `create`, returning its ids in order.
async fn history<F, Fut>(r: &Repo, len: usize, mut create: F) -> Vec<ChangesetId>
where
    F: FnMut(Changeset, Vec<DerivedRow>) -> Fut,
    Fut: std::future::Future<Output = leep_core::Result<ChangesetId>>,
{
    let mut ids: Vec<ChangesetId> = Vec::new();
    let mut side: Option<ChangesetId> = None;
    for n in 0..len {
        let parents: Vec<ChangesetId> = match (ids.last(), n % 10) {
            (None, _) => vec![],
            (Some(&head), 3) => {
                // Start a side branch here and carry on the main line.
                let c = changes(r, &[(format!("side/{n}"), Some(format!("s{n}\n")))]).await;
                side = Some(
                    create(cs(&[head], c, 10_000 + n), mapping(10_000 + n))
                        .await
                        .unwrap(),
                );
                vec![head]
            }
            (Some(&head), 9) => match side.take() {
                Some(s) => vec![head, s],
                None => vec![head],
            },
            (Some(&head), _) => vec![head],
        };
        let c = changes(r, &files(n)).await;
        ids.push(create(cs(&parents, c, n), mapping(n)).await.unwrap());
    }
    ids
}

async fn rows(r: &Repo, id: ChangesetId) -> Vec<Option<Bytes>> {
    let mut out = Vec::new();
    for kind in [
        RootTree::NAME,
        Generation::NAME,
        Skiplist::NAME,
        LastMerge::NAME,
    ] {
        out.push(r.meta().get_derived(kind, &id.0).await.unwrap());
    }
    out
}

#[tokio::test]
async fn batched_creates_store_what_lone_creates_store() {
    let lone = repo();
    let lone_ids = history(&lone, 47, |c, rows| {
        let r = lone.clone();
        async move { r.create_changeset_with_rows(c, rows).await }
    })
    .await;

    let batched = repo();
    let batch = Arc::new(tokio::sync::Mutex::new(batched.write_batch()));
    let batch_ids = history(&batched, 47, |c, rows| {
        let b = batch.clone();
        async move {
            let mut b = b.lock().await;
            let id = b.create_changeset_with_rows(c, rows).await?;
            // An odd batch size, so batches end mid-branch and mid-merge.
            if b.len() >= 7 {
                b.flush().await?;
            }
            Ok(id)
        }
    })
    .await;
    batch.lock().await.flush().await.unwrap();

    assert_eq!(lone_ids, batch_ids);
    for id in &lone_ids {
        assert_eq!(
            lone.meta().get_changeset(id).await.unwrap(),
            batched.meta().get_changeset(id).await.unwrap()
        );
        let want = rows(&lone, *id).await;
        assert!(want[0].is_some() && want[1].is_some() && want[2].is_some());
        assert_eq!(want, rows(&batched, *id).await, "rows of {id:?}");
        assert_eq!(
            lone.root_tree(*id).await.unwrap(),
            batched.root_tree(*id).await.unwrap()
        );
    }
    // The tree nodes were stored, not only staged: a fresh handle with no
    // caches reads every file of the head.
    let fresh = Repo::new(batched.blobs().clone(), batched.meta().clone());
    let head = *lone_ids.last().unwrap();
    for (path, _) in files(46) {
        assert_eq!(
            fresh.read_file(head, &rp(&path)).await.unwrap(),
            lone.read_file(head, &rp(&path)).await.unwrap()
        );
    }
    let key = Hash::of_blob(b"git 46");
    assert_eq!(
        batched
            .meta()
            .get_derived("test-mapping", &key)
            .await
            .unwrap()
            .unwrap(),
        &b"46"[..]
    );
}

#[tokio::test]
async fn nothing_is_stored_before_the_flush() {
    let r = repo();
    let mut b = r.write_batch();
    let first = changes(&r, &[("a/b".into(), Some("1\n".into()))]).await;
    let one = b
        .create_changeset_with_rows(cs(&[], first, 1), mapping(1))
        .await
        .unwrap();
    let second = changes(&r, &[("a/c".into(), Some("2\n".into()))]).await;
    let two = b
        .create_changeset_with_rows(cs(&[one], second, 2), mapping(2))
        .await
        .unwrap();
    assert_eq!(b.len(), 2);
    assert!(r.meta().get_changeset(&one).await.unwrap().is_none());
    assert!(r.meta().get_changeset(&two).await.unwrap().is_none());
    assert!(r
        .meta()
        .get_derived("test-mapping", &Hash::of_blob(b"git 2"))
        .await
        .unwrap()
        .is_none());
    b.flush().await.unwrap();
    assert!(b.is_empty());
    assert!(r.meta().get_changeset(&two).await.unwrap().is_some());
    assert_eq!(r.generation(two).await.unwrap(), 2);
    // A flush with nothing staged is a no-op.
    b.flush().await.unwrap();
}

#[tokio::test]
async fn a_parent_neither_stored_nor_staged_is_refused() {
    let r = repo();
    let mut b = r.write_batch();
    let c = changes(&r, &[("f".into(), Some("1\n".into()))]).await;
    let ghost = ChangesetId(Hash::of_blob(b"nope"));
    assert!(matches!(
        b.create_changeset_with_rows(cs(&[ghost], c, 1), mapping(1))
            .await,
        Err(Error::Invalid(_))
    ));
    assert!(b.is_empty());
}

#[tokio::test]
async fn a_missing_content_is_refused_when_staged() {
    let r = repo();
    let mut b = r.write_batch();
    let mut c = BTreeMap::new();
    c.insert(
        rp("f"),
        FileChange::Modify {
            content: Hash::of_blob(b"never uploaded"),
            kind: FileKind::Regular,
            size: 14,
        },
    );
    assert!(matches!(
        b.create_changeset_with_rows(cs(&[], c, 1), mapping(1))
            .await,
        Err(Error::Invalid(_))
    ));
}

/// A lone create rescues the changeset it stores as well as its parents: a
/// client may store again one a sweep has condemned, and success promises it
/// stays stored.
#[tokio::test]
async fn storing_a_condemned_changeset_again_rescues_it() {
    let r = repo();
    let c = changes(&r, &[("f".into(), Some("1\n".into()))]).await;
    let one = cs(&[], c, 1);
    let id = r
        .create_changeset_with_rows(one.clone(), mapping(1))
        .await
        .unwrap();
    condemn_for_test(&r, &[id], 100).await;
    let mut b = r.write_batch();
    b.create_changeset_with_rows(one, mapping(1)).await.unwrap();
    b.flush().await.unwrap();
    assert!(!is_condemned_for_test(&r, id).await);
}

/// The staged create saw the parent, and a sweep deleted it before the
/// flush: storing the child would leave a history with a hole.
#[tokio::test]
async fn a_parent_deleted_before_the_flush_is_refused() {
    let r = repo();
    let c = changes(&r, &[("f".into(), Some("1\n".into()))]).await;
    let parent = r
        .create_changeset_with_rows(cs(&[], c, 1), mapping(1))
        .await
        .unwrap();
    condemn_for_test(&r, &[parent], 100).await;
    let mut b = r.write_batch();
    let c = changes(&r, &[("f".into(), Some("2\n".into()))]).await;
    let child = b
        .create_changeset_with_rows(cs(&[parent], c, 2), mapping(2))
        .await
        .unwrap();
    doom_for_test(&r, parent, Doom::Deleted).await;
    r.meta().delete_changesets(&[parent], &[]).await.unwrap();
    assert!(matches!(b.flush().await, Err(Error::Invalid(_))));
    assert!(r.meta().get_changeset(&child).await.unwrap().is_none());
    assert!(b.is_empty(), "a failed flush starts over");
}
