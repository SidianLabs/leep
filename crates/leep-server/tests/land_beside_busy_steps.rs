//! A land does not queue behind other requests' CPU steps. Its own steps (a
//! large merge, decoding the changesets its batch reads, hashing and
//! compressing the copies it writes) run while its batch holds the ref, so
//! they never wait long for the shared permits of `leep_core::cpu_step`,
//! which a large body or answer may hold. Its own test binary: it takes every
//! permit of the process.

use std::collections::BTreeMap;
use std::sync::Arc;
use std::time::{Duration, Instant};

use bytes::Bytes;
use leep_core::memory::MemoryBlobStore;
use leep_core::{Changeset, ChangesetId, FileChange, FileKind, MetaStore, RepoPath};
use leep_derive::Repo;
use leep_meta::compact::{compact_changesets, CompactOptions, MIN_TRAINING_ROWS};
use leep_meta::{SchemaMode, SqliteMetaStore};

fn modify(repo_blob: leep_core::Hash, size: usize) -> FileChange {
    FileChange::Modify {
        content: repo_blob,
        kind: FileKind::Regular,
        size: size as u64,
    }
}

async fn commit(
    repo: &Repo,
    parents: Vec<ChangesetId>,
    message: &str,
    changes: BTreeMap<RepoPath, FileChange>,
) -> ChangesetId {
    repo.create_changeset(Changeset {
        parents,
        author: "t".into(),
        timestamp: 1,
        message: message.into(),
        changes,
        extra: BTreeMap::new(),
    })
    .await
    .unwrap()
}

/// A text of `n` lines, with line `at` replaced by `with`.
fn text(n: usize, at: Option<(usize, &str)>) -> Bytes {
    let body: String = (0..n)
        .map(|l| match at {
            Some((a, w)) if a == l => format!("{w}\n"),
            _ => format!("line {l} of a file long enough to merge off the worker\n"),
        })
        .collect();
    Bytes::from(body)
}

async fn file(repo: &Repo, path: &str, body: Bytes) -> BTreeMap<RepoPath, FileChange> {
    let size = body.len();
    let h = repo.put_blob(body).await.unwrap();
    BTreeMap::from([(RepoPath::new(path).unwrap(), modify(h, size))])
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_land_finishes_while_every_shared_permit_is_held() {
    let dir = tempfile::tempdir().unwrap();
    let url = format!("sqlite://{}?mode=rwc", dir.path().join("meta.db").display());
    // Enough changesets to train a dictionary on, so rows are compressed.
    {
        let meta = SqliteMetaStore::connect(&url).await.unwrap();
        for i in 0..(MIN_TRAINING_ROWS + 100) {
            let c = Changeset {
                parents: vec![],
                author: format!("Dev {} <dev@example.com>", i % 3),
                timestamp: i as i64,
                message: format!("sample {i}"),
                changes: BTreeMap::new(),
                extra: BTreeMap::new(),
            };
            meta.put_changeset(&c).await.unwrap();
        }
    }
    let report = compact_changesets(
        &url,
        SchemaMode::Migrate,
        &CompactOptions::default(),
        &mut |_| {},
    )
    .await
    .unwrap();
    assert!(report.trained, "{report:?}");
    let meta = Arc::new(SqliteMetaStore::connect(&url).await.unwrap());
    let repo = Repo::new(Arc::new(MemoryBlobStore::new()), meta);

    // A base with a file large enough that merging it leaves the worker.
    let base = commit(
        &repo,
        vec![],
        "base",
        file(&repo, "big.txt", text(5000, None)).await,
    )
    .await;
    repo.land(base, "main").await.unwrap();
    let moved = commit(
        &repo,
        vec![base],
        "main moves",
        file(&repo, "big.txt", text(5000, Some((4900, "main")))).await,
    )
    .await;
    repo.land(moved, "main").await.unwrap();
    // The change to land: the same file changed elsewhere, and 20,000 new
    // paths, so it decodes to over 1 MiB, is hashed off the worker, and its
    // copy is compressed off the worker.
    let mut changes = file(&repo, "big.txt", text(5000, Some((10, "side")))).await;
    let one = repo.put_blob(Bytes::from_static(b"x\n")).await.unwrap();
    for i in 0..20_000 {
        changes.insert(
            RepoPath::new(format!("wide/d{:02}/file{i:05}.txt", i / 1000)).unwrap(),
            modify(one, 2),
        );
    }
    let side = commit(&repo, vec![base], "side", changes).await;
    assert!(
        repo.get_changeset(side).await.unwrap().encode().len() > 1 << 20,
        "the change decodes to less than 1 MiB"
    );

    // Every shared permit is taken, as by other requests' large steps.
    let permits = leep_core::cpu_step::permits();
    let n = permits.available_permits() as u32;
    let all = permits.acquire_many_owned(n).await.unwrap();
    let started = Instant::now();
    let landed = tokio::time::timeout(Duration::from_secs(60), repo.land(side, "main"))
        .await
        .expect("the land waits for permits other requests hold")
        .unwrap();
    drop(all);
    let head = match landed {
        leep_core::api::LandResponse::Landed {
            landed, rebased, ..
        } => {
            assert!(rebased);
            landed
        }
        other => panic!("{other:?}"),
    };
    assert!(
        started.elapsed() < Duration::from_secs(30),
        "the land took {:?}",
        started.elapsed()
    );
    assert_eq!(repo.meta().get_ref("main").await.unwrap(), Some(head));
    let (_, merged) = repo
        .read_file(head, &RepoPath::new("big.txt").unwrap())
        .await
        .unwrap()
        .unwrap();
    let merged = String::from_utf8(merged.to_vec()).unwrap();
    assert!(merged.contains("side\n") && merged.contains("main\n"));
}
