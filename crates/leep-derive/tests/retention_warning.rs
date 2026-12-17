//! The warning of a search retention pass that could not derive everything.
//! Alone in its test binary: `tracing` caches per process whether a log call
//! is enabled, so a test beside it that reaches the same call first, on a
//! thread without a subscriber, turns the warning off for this one too.

use std::collections::BTreeMap;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::Arc;

use bytes::Bytes;
use leep_core::memory::{MemoryBlobStore, MemoryMetaStore};
use leep_core::{BlobStore, Changeset, FileChange, FileKind, RepoPath};
use leep_derive::search::retention::{RetentionOptions, RetentionState};
use leep_derive::Repo;

/// Counts the warnings `leep_derive::search::retention` logs.
struct Warnings(Arc<AtomicUsize>);

impl tracing::Subscriber for Warnings {
    fn enabled(&self, _: &tracing::Metadata<'_>) -> bool {
        true
    }
    fn new_span(&self, _: &tracing::span::Attributes<'_>) -> tracing::span::Id {
        tracing::span::Id::from_u64(1)
    }
    fn record(&self, _: &tracing::span::Id, _: &tracing::span::Record<'_>) {}
    fn record_follows_from(&self, _: &tracing::span::Id, _: &tracing::span::Id) {}
    fn event(&self, e: &tracing::Event<'_>) {
        let m = e.metadata();
        if *m.level() == tracing::Level::WARN && m.target() == "leep_derive::search::retention" {
            self.0.fetch_add(1, Ordering::Relaxed);
        }
    }
    fn enter(&self, _: &tracing::span::Id) {}
    fn exit(&self, _: &tracing::span::Id) {}
}

/// A pass over a head with a blob that cannot be read warns once, however
/// many rows and filters it could not derive; a pass that finishes is quiet.
#[tokio::test]
async fn a_pass_with_failures_warns_once() {
    let blobs = Arc::new(MemoryBlobStore::new());
    let r = Repo::new(blobs.clone(), Arc::new(MemoryMetaStore::new()));
    let mut changes = BTreeMap::new();
    let mut lost = None;
    for path in ["src/a/lost.rs", "src/b/kept.rs"] {
        let data = Bytes::from(format!("fn f() {{ \"{path}\" }}\n").repeat(20));
        let size = data.len() as u64;
        let content = r.blobs().put(data.clone()).await.unwrap();
        lost.get_or_insert((content, data));
        changes.insert(
            RepoPath::new(path).unwrap(),
            FileChange::Modify {
                content,
                kind: FileKind::Regular,
                size,
            },
        );
    }
    let head = r
        .create_changeset(Changeset {
            parents: vec![],
            author: "t".into(),
            timestamp: 1,
            message: "base".into(),
            changes,
            extra: BTreeMap::new(),
        })
        .await
        .unwrap();
    r.meta().cas_ref("main", None, Some(head)).await.unwrap();
    let (id, data) = lost.unwrap();
    blobs.delete(&id).await.unwrap();

    let opts = RetentionOptions {
        filters: true,
        rest_factor: 0,
        ..RetentionOptions::default()
    };
    let now = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap()
        .as_secs() as i64;
    let mut state = RetentionState::default();
    let warned = Arc::new(AtomicUsize::new(0));
    let _log = tracing::subscriber::set_default(Warnings(warned.clone()));

    let first = r
        .retire_search_rows(&opts, now, &mut state, || Ok(()))
        .await
        .unwrap();
    assert!(first.backfill_failed > 1, "{first:?}");
    assert_eq!(warned.load(Ordering::Relaxed), 1, "{first:?}");

    blobs.put(data).await.unwrap();
    let second = r
        .retire_search_rows(&opts, now, &mut state, || Ok(()))
        .await
        .unwrap();
    assert!(!second.skipped, "{second:?}");
    assert_eq!(second.backfill_failed, 0, "{second:?}");
    assert_eq!(warned.load(Ordering::Relaxed), 1, "{second:?}");
}
