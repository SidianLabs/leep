//! A tree node missing below a changeset that exists is a 500 with a WARN
//! line naming the request id, not a 404 that reads as "no such
//! changeset". Alone in its test binary: `tracing` caches callsite interest
//! per process (see `request_log.rs`).

use std::collections::BTreeMap;
use std::sync::Arc;

use axum::body::Body;
use axum::http::{Request, StatusCode};
use http_body_util::BodyExt;
use leep_core::memory::{MemoryBlobStore, MemoryMetaStore};
use leep_core::{BlobStore, Changeset, FileChange, FileKind, Hash, RepoPath, TreeEntry};
use leep_derive::Repo;
use tower::ServiceExt;

#[derive(Clone, Default)]
struct Captured(Arc<std::sync::Mutex<Vec<u8>>>);

impl std::io::Write for Captured {
    fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
        self.0.lock().unwrap().extend_from_slice(buf);
        Ok(buf.len())
    }

    fn flush(&mut self) -> std::io::Result<()> {
        Ok(())
    }
}

#[test]
fn a_missing_tree_node_is_a_500_and_a_missing_changeset_or_path_a_404() {
    let out = Captured::default();
    let writer = out.clone();
    let subscriber = tracing_subscriber::fmt()
        .with_ansi(false)
        .with_writer(move || writer.clone())
        .finish();
    let answers = tracing::subscriber::with_default(subscriber, || {
        tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap()
            .block_on(async {
                let blobs = Arc::new(MemoryBlobStore::new());
                let repo = Repo::new(blobs.clone(), Arc::new(MemoryMetaStore::new()));
                let content = repo.put_blob(bytes::Bytes::from("x\n")).await.unwrap();
                let mut changes = BTreeMap::new();
                changes.insert(
                    RepoPath::new("a/b/f").unwrap(),
                    FileChange::Modify {
                        content,
                        kind: FileKind::Regular,
                        size: 2,
                    },
                );
                let cs = Changeset {
                    parents: vec![],
                    changes,
                    author: "t".into(),
                    timestamp: 1,
                    message: "base".into(),
                    extra: BTreeMap::new(),
                };
                let id = repo.create_changeset(cs).await.unwrap();
                // Lose the directory `a`.
                let root = repo.root_tree(id).await.unwrap();
                let a = match repo.read_tree(root).await.unwrap().entries["a"] {
                    TreeEntry::Dir { tree } => tree,
                    ref e => panic!("{e:?}"),
                };
                blobs.delete(&a).await.unwrap();
                let app = leep_server::router(Repo::new(blobs, repo.meta().clone()));
                let missing = leep_core::ChangesetId(Hash([7; 32]));
                let mut answers = Vec::new();
                for (rid, uri) in [
                    ("lost-1", format!("/v1/tree/{id}?path=a/b")),
                    ("gone-1", format!("/v1/tree/{missing}")),
                    ("path-1", format!("/v1/file/{id}?path=c")),
                ] {
                    let req = Request::builder()
                        .uri(uri)
                        .header(leep_core::api::REQUEST_ID_HEADER, rid)
                        .body(Body::empty())
                        .unwrap();
                    let resp = app.clone().oneshot(req).await.unwrap();
                    let status = resp.status();
                    let body = resp.into_body().collect().await.unwrap().to_bytes();
                    let body: serde_json::Value = serde_json::from_slice(&body).unwrap();
                    answers.push((status, body));
                }
                answers
            })
    });
    let (status, body) = &answers[0];
    assert_eq!(*status, StatusCode::INTERNAL_SERVER_ERROR, "{body}");
    assert_eq!(body["code"], "internal", "{body}");
    assert_eq!(body["request_id"], "lost-1", "{body}");
    assert_eq!(answers[1].0, StatusCode::NOT_FOUND, "{}", answers[1].1);
    assert_eq!(answers[2].0, StatusCode::NOT_FOUND, "{}", answers[2].1);
    let text = String::from_utf8(out.0.lock().unwrap().clone()).unwrap();
    let warn = text
        .lines()
        .find(|l| l.contains(" WARN ") && l.contains("is missing"))
        .unwrap_or_else(|| panic!("no WARN line: {text}"));
    assert!(warn.contains("request_id=\"lost-1\""), "{warn}");
    assert!(
        !text
            .lines()
            .any(|l| l.contains(" ERROR ") && l.contains("lost-1")),
        "{text}"
    );
}
