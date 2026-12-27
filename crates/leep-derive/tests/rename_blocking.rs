//! A detection past the small ones does its work on the blocking pool, and
//! gives its permits back when nobody waits for it. Its own test binary: the
//! permits are counted for the whole process.

use std::collections::BTreeMap;
use std::sync::Arc;
use std::time::Duration;

use bytes::Bytes;
use leep_core::api::DiffEntry;
use leep_core::memory::{MemoryBlobStore, MemoryMetaStore};
use leep_core::rename::RenameOptions;
use leep_core::{Changeset, ChangesetId, FileChange, FileKind, RepoPath};
use leep_derive::{rename_permits, rename_slots, Repo};

/// Every deleted file shares its 100 common lines with every added one, so
/// pairing them takes a while in a debug build.
async fn diff(repo: &Repo) -> Vec<DiffEntry> {
    let common: String = (0..100).map(|i| format!("c{i}\n")).collect();
    let create = |parents: Vec<ChangesetId>, changes: BTreeMap<RepoPath, FileChange>| Changeset {
        parents,
        author: "t".into(),
        timestamp: 1,
        message: "m".into(),
        changes,
        extra: BTreeMap::new(),
    };
    let mut side = BTreeMap::new();
    for i in 0..400 {
        let body = Bytes::from(format!("{common}old {i}\n"));
        let size = body.len() as u64;
        let content = repo.put_blob(body).await.unwrap();
        let kind = FileKind::Regular;
        side.insert(
            RepoPath::new(format!("old/f{i}")).unwrap(),
            FileChange::Modify {
                content,
                kind,
                size,
            },
        );
    }
    let c1 = repo
        .create_changeset(create(Vec::new(), side))
        .await
        .unwrap();
    let mut side = BTreeMap::new();
    for i in 0..400 {
        side.insert(
            RepoPath::new(format!("old/f{i}")).unwrap(),
            FileChange::Delete,
        );
        let body = Bytes::from(format!("{common}new {i}\n"));
        let size = body.len() as u64;
        let content = repo.put_blob(body).await.unwrap();
        let kind = FileKind::Regular;
        side.insert(
            RepoPath::new(format!("new/f{i}")).unwrap(),
            FileChange::Modify {
                content,
                kind,
                size,
            },
        );
    }
    let c2 = repo.create_changeset(create(vec![c1], side)).await.unwrap();
    repo.diff(Some(c1), c2, "").await.unwrap()
}

fn repo() -> Repo {
    Repo::new(
        Arc::new(MemoryBlobStore::new()),
        Arc::new(MemoryMetaStore::new()),
    )
}

/// On a runtime of one thread, this task keeps running while the detection
/// does: its work is elsewhere, under a permit this task sees taken. Then a
/// detection dropped while it works gives its permit and its slot back. One
/// test, so nothing else in the process takes the permits meanwhile.
#[tokio::test(flavor = "current_thread")]
async fn a_large_detection_works_beside_the_runtime_and_stops_when_dropped() {
    let r = repo();
    let entries = diff(&r).await;
    let (permits, slots) = (
        rename_permits().available_permits(),
        rename_slots().available_permits(),
    );
    let rr = r.clone();
    let e = entries.clone();
    let run = tokio::spawn(async move { rr.detect_renames(&e, &RenameOptions::default()).await });
    let mut seen = false;
    while !run.is_finished() {
        seen |= rename_permits().available_permits() < permits;
        tokio::task::yield_now().await;
    }
    let d = run.await.unwrap().unwrap();
    assert_eq!(d.renames.len(), 400);
    assert!(!d.truncated);
    assert!(
        seen,
        "the runtime's one thread never ran while a permit was held"
    );

    let rr = r.clone();
    let run =
        tokio::spawn(async move { rr.detect_renames(&entries, &RenameOptions::default()).await });
    while rename_permits().available_permits() == permits && !run.is_finished() {
        tokio::task::yield_now().await;
    }
    run.abort();
    let back = async {
        drop(rename_permits().acquire_many(permits as u32).await.unwrap());
        drop(rename_slots().acquire_many(slots as u32).await.unwrap());
    };
    tokio::time::timeout(Duration::from_secs(120), back)
        .await
        .expect("the permits came back");
}
