//! A long walk or a run of small merges gives the worker back as it goes,
//! so other requests on the same thread keep running. On a runtime of one
//! thread, a witness task counts how often it ran while the work did; the
//! memory stores never make the work wait, so only its own yields let the
//! witness in.

use std::collections::BTreeMap;
use std::future::Future;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::Arc;

use bytes::Bytes;
use leep_core::api::{Authorship, MergeRequest, MergeResponse};
use leep_core::memory::{MemoryBlobStore, MemoryMetaStore};
use leep_core::{Changeset, ChangesetId, FileChange, FileKind, RepoPath};
use leep_derive::Repo;

fn repo() -> Repo {
    Repo::new(
        Arc::new(MemoryBlobStore::new()),
        Arc::new(MemoryMetaStore::new()),
    )
}

async fn commit(repo: &Repo, parents: Vec<ChangesetId>, files: &[(String, String)]) -> ChangesetId {
    let mut changes = BTreeMap::new();
    for (path, body) in files {
        let body = Bytes::from(body.clone());
        let size = body.len() as u64;
        let content = repo.put_blob(body).await.unwrap();
        changes.insert(
            RepoPath::new(path.clone()).unwrap(),
            FileChange::Modify {
                content,
                kind: FileKind::Regular,
                size,
            },
        );
    }
    repo.create_changeset(Changeset {
        parents,
        author: "t".into(),
        timestamp: 1,
        message: "m".into(),
        changes,
        extra: BTreeMap::new(),
    })
    .await
    .unwrap()
}

/// Runs `work` beside a task that counts its own turns; returns the work's
/// output and the turns the task had while the work ran.
async fn witnessed<T>(work: impl Future<Output = T>) -> (T, usize) {
    let turns = Arc::new(AtomicUsize::new(0));
    let running = Arc::new(AtomicBool::new(true));
    let witness = tokio::spawn({
        let (turns, running) = (turns.clone(), running.clone());
        async move {
            while running.load(Ordering::Relaxed) {
                turns.fetch_add(1, Ordering::Relaxed);
                tokio::task::yield_now().await;
            }
        }
    });
    tokio::task::yield_now().await;
    let before = turns.load(Ordering::Relaxed);
    let out = work.await;
    let during = turns.load(Ordering::Relaxed) - before;
    running.store(false, Ordering::Relaxed);
    witness.await.unwrap();
    (out, during)
}

/// 300,000 paths in 300 directories, its tree nodes read once already, as
/// on a busy server: a walk over it takes about 1,200,000 steps, so several
/// yields.
async fn wide() -> (Repo, ChangesetId) {
    let r = repo();
    let files: Vec<(String, String)> = (0..300_000)
        .map(|i| (format!("d{:03}/f{i:06}.txt", i / 1000), "x\n".to_string()))
        .collect();
    let c = commit(&r, Vec::new(), &files).await;
    r.list_files_page(c, "", None, None).await.unwrap();
    (r, c)
}

#[tokio::test(flavor = "current_thread")]
async fn a_long_listing_gives_the_worker_back() {
    let (r, c) = wide().await;
    let (page, turns) = witnessed(r.list_files_page(c, "", None, None)).await;
    assert_eq!(page.unwrap().files.len(), 300_000);
    assert!(
        turns >= 4,
        "the witness ran {turns} times during a listing of 300,000 paths"
    );
}

#[tokio::test(flavor = "current_thread")]
async fn a_long_diff_gives_the_worker_back() {
    let (r, c) = wide().await;
    let (page, turns) = witnessed(r.diff_page(None, c, "", None, None, None)).await;
    assert_eq!(page.unwrap().entries.len(), 300_000);
    assert!(
        turns >= 4,
        "the witness ran {turns} times during a diff of 300,000 paths"
    );
}

#[tokio::test(flavor = "current_thread")]
async fn a_run_of_small_merges_gives_the_worker_back() {
    let r = repo();
    let base: Vec<(String, String)> = (0..1000)
        .map(|i| {
            let body: String = (0..60).map(|l| format!("line {l} of {i}\n")).collect();
            (format!("m/f{i:05}.txt"), body)
        })
        .collect();
    let c0 = commit(&r, Vec::new(), &base).await;
    // Each side edits another line of every file: 1,000 clean three-way
    // merges, each small enough to run inline.
    let side = |tag: &str, line: usize| -> Vec<(String, String)> {
        base.iter()
            .map(|(p, b)| {
                let body: String = b
                    .lines()
                    .enumerate()
                    .map(|(n, l)| {
                        if n == line {
                            format!("{tag}\n")
                        } else {
                            format!("{l}\n")
                        }
                    })
                    .collect();
                (p.clone(), body)
            })
            .collect()
    };
    let a = commit(&r, vec![c0], &side("ours", 5)).await;
    let b = commit(&r, vec![c0], &side("theirs", 50)).await;
    let req = MergeRequest {
        parents: [a, b],
        message: "merge".into(),
        authorship: Authorship {
            author: "m".into(),
            timestamp: Some(5),
        },
        extra: BTreeMap::new(),
    };
    let (merged, turns) = witnessed(r.merge(req)).await;
    assert!(matches!(merged.unwrap(), MergeResponse::Merged { .. }));
    // About 3 MB merged inline: a yield every 256 KiB, a few dozen in all,
    // not one per file.
    assert!(
        (5..=50).contains(&turns),
        "the witness ran {turns} times during 1,000 merges"
    );
}
