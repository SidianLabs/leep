//! `leep-server index-reviews` (ADR 0128) on the databases: what an older
//! server stored is indexed, it is locked out afterwards and let in by
//! `--undo`, and a backup takes the index and its guard along.

use std::path::Path;
use std::process::{Command, Output};
use std::sync::Arc;

use bytes::Bytes;
use leep_core::review::{review_key, Review, Verdict, REVIEW_KIND};
use leep_core::review_index::{Posted, REVIEW_INDEX_KIND};
use leep_core::store::WriteGuard;
use leep_core::{Changeset, ChangesetId, Hash, MetaStore};
use leep_derive::Repo;
use leep_meta::features::{has_store_feature, REVIEW_BY_CHANGESET};
use leep_meta::pg_test::TestDb;
use leep_meta::{PostgresMetaStore, SchemaMode, SqliteMetaStore};
use leep_store::FsBlobStore;

fn run(dir: &Path, meta: &str, args: &[&str]) -> Output {
    Command::new(env!("CARGO_BIN_EXE_leep-server"))
        .args(args)
        .current_dir(dir)
        .env("LEEP_META", meta)
        .env("LEEP_BLOBS", format!("file://{}/blobs", dir.display()))
        .env_remove("RUST_LOG")
        .output()
        .unwrap()
}

/// [`run`] with `LEEP_META` alone, as `index-reviews` needs (it reads no
/// blobs), from a directory without `./leep-data`.
fn ok_meta_only(dir: &Path, meta: &str, args: &[&str]) -> String {
    let o = Command::new(env!("CARGO_BIN_EXE_leep-server"))
        .args(args)
        .current_dir(dir)
        .env("LEEP_META", meta)
        .env_remove("LEEP_BLOBS")
        .env_remove("RUST_LOG")
        .output()
        .unwrap();
    assert!(o.status.success(), "{args:?}: {}", text(&o));
    text(&o)
}

fn text(o: &Output) -> String {
    format!(
        "{}\n{}",
        String::from_utf8_lossy(&o.stdout),
        String::from_utf8_lossy(&o.stderr)
    )
}

fn ok(dir: &Path, meta: &str, args: &[&str]) -> String {
    let o = run(dir, meta, args);
    assert!(o.status.success(), "{args:?}: {}", text(&o));
    text(&o)
}

async fn open(url: &str) -> Arc<dyn MetaStore> {
    if url.starts_with("sqlite:") {
        Arc::new(SqliteMetaStore::connect(url).await.unwrap())
    } else {
        Arc::new(PostgresMetaStore::connect(url).await.unwrap())
    }
}

/// A verdict as a server from before the index stores it.
async fn old_server(
    meta: &dyn MetaStore,
    id: ChangesetId,
    verdict: Verdict,
) -> leep_core::Result<()> {
    let review = Review {
        reviewer: "ann".into(),
        verdict,
        comment: String::new(),
        timestamp: 7,
    };
    let value = Bytes::from(review.encode());
    meta.put_derived(REVIEW_KIND, &review_key(id, "ann"), value)
        .await
}

/// (trusted, guarded, recorded)
async fn state(repo: &Repo, url: &str) -> (bool, bool, bool) {
    let mode = SchemaMode::RequireCurrent;
    (
        repo.review_index_complete().await.unwrap().is_some(),
        repo.meta().write_guard(REVIEW_KIND).await.unwrap() == WriteGuard::Set,
        has_store_feature(url, mode, REVIEW_BY_CHANGESET)
            .await
            .unwrap(),
    )
}

async fn index_undo_and_restore(url: &str, into: &str) {
    let d = tempfile::tempdir().unwrap();
    let d = d.path();
    std::fs::create_dir(d.join("blobs")).unwrap();
    let meta = open(url).await;
    let repo = Repo::new(Arc::new(FsBlobStore::new(d.join("blobs"))), meta.clone());
    let cs = Changeset {
        parents: vec![],
        author: "t".into(),
        timestamp: 0,
        message: "a".into(),
        changes: Default::default(),
        extra: Default::default(),
    };
    let id = repo.create_changeset(cs).await.unwrap();
    old_server(&*meta, id, Verdict::Approve).await.unwrap();
    let gone = ChangesetId(Hash::of_blob(b"gone"));
    old_server(&*meta, gone, Verdict::Reject).await.unwrap();
    assert_eq!(state(&repo, url).await, (false, false, false));

    let out = ok_meta_only(d, url, &["index-reviews"]);
    assert!(out.contains("2 review(s), 1 row(s) added"), "{out}");
    // index-squash-holds reads no blobs either.
    let out = ok_meta_only(d, url, &["index-squash-holds"]);
    assert!(out.contains("index-squash-holds: complete"), "{out}");
    assert_eq!(state(&repo, url).await, (true, true, true));
    let status = ok(d, url, &["migrate", "--status"]);
    assert!(
        status.contains("write guard review_index (review-v1): set"),
        "{status}"
    );
    let complete = repo.review_index_complete().await.unwrap().unwrap();
    let found = repo
        .indexed_reviewers(&complete, &[id, gone])
        .await
        .unwrap();
    assert!([id, gone].iter().all(|i| found[i].contains("ann")));
    // SQLite's guard passes this process, which has the collation.
    if url.starts_with("postgres") {
        let e = old_server(&*meta, id, Verdict::Reject).await.unwrap_err();
        assert!(e.to_string().contains("newer leep-server"), "{e}");
    }
    // This version posts through the guard, and the index sees it.
    let mut review = Review {
        reviewer: "bob".into(),
        verdict: Verdict::Reject,
        comment: String::new(),
        timestamp: 8,
    };
    repo.put_review(id, &review, Posted::Listed).await.unwrap();
    review.verdict = Verdict::Approve;
    repo.put_review(id, &review, Posted::Listed).await.unwrap();
    let found = repo.indexed_reviewers(&complete, &[id]).await.unwrap();
    assert!(found[&id].contains("bob"), "{found:?}");
    let stored = repo.get_review(id, "bob").await.unwrap().unwrap();
    assert_eq!(stored.verdict, Verdict::Approve);

    // The guard goes with the index into a store that had none, and out of
    // one whose backup has none.
    let clean = |out: String| assert!(!out.contains("problem(s) found"), "{out}");
    clean(ok(d, url, &["backup", "--out", "with"]));
    let restore = |from| ["restore", "--force", "--from", from];
    clean(ok(d, into, &restore("with")));
    let restored = Repo::new(
        Arc::new(FsBlobStore::new(d.join("blobs"))),
        open(into).await,
    );
    assert_eq!(state(&restored, into).await, (true, true, true));

    ok_meta_only(d, url, &["index-reviews", "--undo"]);
    ok_meta_only(d, url, &["index-reviews", "--undo"]);
    assert_eq!(state(&repo, url).await, (false, false, false));
    let status = ok(d, url, &["migrate", "--status"]);
    assert!(status.contains("(review-v1): not set"), "{status}");
    old_server(&*meta, id, Verdict::Reject).await.unwrap();
    clean(ok(d, url, &["backup", "--out", "without"]));
    clean(ok(d, into, &restore("without")));
    assert_eq!(state(&restored, into).await, (false, false, false));

    // The verdict stored meanwhile takes its row over.
    let out = ok_meta_only(d, url, &["index-reviews"]);
    assert!(out.contains("0 row(s) added, 1 replaced"), "{out}");
    let rows = meta
        .list_derived(REVIEW_INDEX_KIND, None, 10)
        .await
        .unwrap();
    // Ann's, replaced, and bob's.
    assert_eq!(rows.len(), 2);
    ok(d, url, &["verify", "--derived", "none"]);
}

#[tokio::test(flavor = "multi_thread")]
async fn reviews_are_indexed_undone_and_restored_on_sqlite() {
    let d = tempfile::tempdir().unwrap();
    let url = |name| format!("sqlite://{}?mode=rwc", d.path().join(name).display());
    index_undo_and_restore(&url("a.db"), &url("b.db")).await;
}

#[tokio::test(flavor = "multi_thread")]
async fn reviews_are_indexed_undone_and_restored_on_postgres() {
    let Some(a) = TestDb::create("leep_test_index_reviews_a") else {
        return;
    };
    let b = TestDb::create("leep_test_index_reviews_b").unwrap();
    index_undo_and_restore(&a.url, &b.url).await;
}
