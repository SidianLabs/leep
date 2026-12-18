//! Squash claims (ADR 0129) on the database backends: a claim that holds
//! is kept, one that does not stores nothing, a second claim keeps the
//! first, and the copy a land rebases a squash into gets the same row, on
//! SQLite and, when `LEEP_TEST_POSTGRES_URL` is set, on Postgres.

use std::collections::BTreeMap;
use std::sync::Arc;

use bytes::Bytes;
use leep_core::api::LandResponse;
use leep_core::memory::MemoryBlobStore;
use leep_core::{Changeset, ChangesetId, FileChange, FileKind, MetaStore, RepoPath};
use leep_derive::Repo;

async fn changeset(r: &Repo, parents: &[ChangesetId], files: &[(&str, &str)]) -> Changeset {
    let mut changes = BTreeMap::new();
    for (path, body) in files {
        let content = r.put_blob(Bytes::from((*body).to_string())).await.unwrap();
        changes.insert(
            RepoPath::new(*path).unwrap(),
            FileChange::Modify {
                content,
                kind: FileKind::Regular,
                size: body.len() as u64,
            },
        );
    }
    Changeset {
        parents: parents.to_vec(),
        author: "agent".into(),
        timestamp: 1,
        message: format!("{files:?}"),
        changes,
        extra: BTreeMap::new(),
    }
}

async fn commit(r: &Repo, parents: &[ChangesetId], files: &[(&str, &str)]) -> ChangesetId {
    let cs = changeset(r, parents, files).await;
    r.create_changeset(cs).await.unwrap()
}

fn landed(r: LandResponse) -> ChangesetId {
    match r {
        LandResponse::Landed { landed, .. } => landed,
        other => panic!("{other:?}"),
    }
}

/// The whole story on one store.
async fn claims_on(meta: Arc<dyn MetaStore>, name: &str) {
    let r = Repo::new(Arc::new(MemoryBlobStore::new()), meta);
    let base = commit(&r, &[], &[("a", "a\n")]).await;
    let main = commit(&r, &[base], &[("m", "m\n")]).await;
    r.meta().cas_ref("main", None, Some(main)).await.unwrap();
    let t1 = commit(&r, &[base], &[("b", "b\n")]).await;
    let t2 = commit(&r, &[t1], &[("c", "c\n")]).await;

    // A claim that does not hold (not the tip's tree) stores nothing.
    let short = changeset(&r, &[base], &[("b", "b\n"), ("d", "d\n")]).await;
    assert!(r.create_squash(short.clone(), t2, None).await.is_err());
    assert!(
        r.meta().get_changeset(&short.id()).await.unwrap().is_none(),
        "{name}"
    );

    // One that holds is kept.
    let cs = changeset(&r, &[base], &[("b", "b\n"), ("c", "c\n")]).await;
    let (s, row) = r.create_squash(cs.clone(), t2, None).await.unwrap();
    let row = row.expect(name);
    assert_eq!((row.tip, row.holds.clone()), (t2, vec![t2, t1]), "{name}");

    // A second claim for the same squash keeps the first.
    let u1 = commit(&r, &[base], &[("c", "c\n")]).await;
    let u2 = commit(&r, &[u1], &[("b", "b\n")]).await;
    let (again, second) = r.create_squash(cs, u2, None).await.unwrap();
    assert_eq!((again, second.as_ref()), (s, Some(&row)), "{name}");

    // main moved, so the land rebases; the copy holds what the squash does.
    let copy = landed(r.land(s, "main").await.unwrap());
    assert_ne!(copy, s, "{name}");
    assert_eq!(
        r.squash_of(copy).await.unwrap().as_ref(),
        Some(&row),
        "{name}"
    );

    // A plain change landed the same way gets none.
    let plain = commit(&r, &[main], &[("p", "p\n")]).await;
    let plain_copy = landed(r.land(plain, "main").await.unwrap());
    assert_ne!(plain_copy, plain, "{name}");
    assert!(r.squash_of(plain_copy).await.unwrap().is_none(), "{name}");
}

#[tokio::test]
async fn squash_claims_on_sqlite() {
    let dir = tempfile::tempdir().unwrap();
    let url = format!("sqlite://{}?mode=rwc", dir.path().join("meta.db").display());
    let meta = leep_meta::SqliteMetaStore::connect(&url).await.unwrap();
    claims_on(Arc::new(meta), "sqlite").await;
}

#[tokio::test]
async fn squash_claims_on_postgres() {
    let Some(schema) = leep_meta::pg_test::TestSchema::create("leep_test_squash_of") else {
        return;
    };
    let meta = leep_meta::PostgresMetaStore::connect_with_schema(&schema.url, &schema.name)
        .await
        .unwrap();
    claims_on(Arc::new(meta), "postgres").await;
}
