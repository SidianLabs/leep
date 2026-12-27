//! Delegated agent identities on Postgres and SQLite (ADR 0112): one
//! `agent_identities` row per spawn. A spawn is one transaction that counts
//! the parent's live children and inserts; a revoke is one conditional
//! update over the name and its descendants' key range, so two revokers
//! never both claim a row and a spawn racing a revoke of its parent either
//! lands before (and is revoked with it) or finds its parent revoked when
//! it next authenticates.

use leep_core::agent::{
    name_taken, too_many_children, Grants, Identity, IdentityStore, NewIdentity, MAX_LIVE_CHILDREN,
};
use leep_core::{Error, Result};
use sqlx::{PgPool, Row, SqlitePool};

use crate::storage;
use crate::transaction::begin;

/// The schema version that added the table.
pub(crate) const IDENTITIES_SCHEMA_VERSION: i64 = 12;

const COLUMNS: &str = "name, parent, root, digest, role, refs, paths, checks, review, spawn, \
                       review_for, author, github, created, expires, revoked, revoked_by";

fn join(v: &[String]) -> String {
    v.join("\n")
}

fn split(s: &str) -> Vec<String> {
    if s.is_empty() {
        Vec::new()
    } else {
        s.split('\n').map(str::to_string).collect()
    }
}

/// `[lo, hi)`: every name strictly below `ancestor` (`'0'` follows `'/'`).
fn below(ancestor: &str) -> (String, String) {
    (format!("{ancestor}/"), format!("{ancestor}0"))
}

fn check_lists(g: &Grants) -> Result<()> {
    if g.refs
        .iter()
        .chain(&g.paths)
        .chain(&g.checks)
        .any(|s| s.contains('\n'))
    {
        return Err(Error::Invalid(
            "grant items may not contain newlines".into(),
        ));
    }
    Ok(())
}

fn is_unique_violation(e: &sqlx::Error) -> bool {
    matches!(e, sqlx::Error::Database(d) if d.is_unique_violation())
}

trait IdentityRow {
    fn identity(&self) -> Result<(Identity, [u8; 32])>;
}

macro_rules! identity_row {
    ($row:ty, $flag:ty) => {
        impl IdentityRow for $row {
            fn identity(&self) -> Result<(Identity, [u8; 32])> {
                let digest: Vec<u8> = self.try_get("digest").map_err(storage)?;
                let digest: [u8; 32] = digest
                    .try_into()
                    .map_err(|_| storage("identity digest is not 32 bytes"))?;
                let flag = |c: &str| -> Result<bool> {
                    let v: $flag = self.try_get(c).map_err(storage)?;
                    Ok(v != <$flag>::default())
                };
                let list = |c: &str| -> Result<Vec<String>> {
                    Ok(split(&self.try_get::<String, _>(c).map_err(storage)?))
                };
                Ok((
                    Identity {
                        name: self.try_get("name").map_err(storage)?,
                        parent: self.try_get("parent").map_err(storage)?,
                        root: self.try_get("root").map_err(storage)?,
                        grants: Grants {
                            role: self.try_get("role").map_err(storage)?,
                            refs: list("refs")?,
                            paths: list("paths")?,
                            checks: list("checks")?,
                            review: flag("review")?,
                            spawn: flag("spawn")?,
                            review_for: flag("review_for")?,
                        },
                        author: self.try_get("author").map_err(storage)?,
                        github: self.try_get("github").map_err(storage)?,
                        created: self.try_get("created").map_err(storage)?,
                        expires: self.try_get("expires").map_err(storage)?,
                        revoked: self.try_get("revoked").map_err(storage)?,
                        revoked_by: self.try_get("revoked_by").map_err(storage)?,
                    },
                    digest,
                ))
            }
        }
    };
}
identity_row!(sqlx::postgres::PgRow, bool);
identity_row!(sqlx::sqlite::SqliteRow, i64);

fn insert_sql(p: &dyn Fn(usize) -> String) -> String {
    let marks: Vec<String> = (1..=17).map(p).collect();
    format!(
        "INSERT INTO agent_identities ({COLUMNS}) VALUES ({})",
        marks.join(", ")
    )
}

pub struct SqliteIdentityStore {
    pub(crate) pool: SqlitePool,
    /// The meta store's turns at the write lock.
    pub(crate) writer: std::sync::Arc<crate::sqlite_writer::Writer>,
}

pub struct PgIdentityStore {
    pub(crate) pool: PgPool,
}

macro_rules! bind_new {
    ($q:expr, $new:expr, $flag:expr) => {{
        let i = &$new.identity;
        let g = &i.grants;
        $q.bind(&i.name)
            .bind(&i.parent)
            .bind(&i.root)
            .bind(&$new.digest[..])
            .bind(&g.role)
            .bind(join(&g.refs))
            .bind(join(&g.paths))
            .bind(join(&g.checks))
            .bind($flag(g.review))
            .bind($flag(g.spawn))
            .bind($flag(g.review_for))
            .bind(&i.author)
            .bind(&i.github)
            .bind(i.created)
            .bind(i.expires)
            .bind(i.revoked)
            .bind(&i.revoked_by)
    }};
}

fn check_new(new: &NewIdentity) -> Result<()> {
    let i = &new.identity;
    let tail = i.name.strip_prefix(&format!("{}/", i.parent));
    if tail.is_none_or(|t| t.is_empty() || t.contains('/')) {
        return Err(Error::Invalid(format!(
            "identity {:?} is not a child of {:?}",
            i.name, i.parent
        )));
    }
    check_lists(&i.grants)
}

#[async_trait::async_trait]
impl IdentityStore for SqliteIdentityStore {
    async fn live_reviewers(&self, now: i64, limit: usize) -> Result<Vec<String>> {
        sqlx::query_scalar(
            "SELECT name FROM agent_identities \
             WHERE review = 1 AND revoked IS NULL AND expires > ? ORDER BY name LIMIT ?",
        )
        .bind(now)
        .bind(i64::try_from(limit).unwrap_or(i64::MAX))
        .fetch_all(&self.pool)
        .await
        .map_err(storage)
    }

    async fn create_identity(&self, new: &NewIdentity) -> Result<Identity> {
        check_new(new)?;
        let i = &new.identity;
        // BEGIN IMMEDIATE: the count and the insert see no other writer.
        let _turn = self.writer.turn().await?;
        // A transaction of sqlx's, which rolls back when it is dropped: a
        // caller may go away, or the commit fail, at any step.
        #[allow(clippy::disallowed_methods)] // SQLite's own begin (transaction.rs)
        let mut tx = self
            .pool
            .begin_with("BEGIN IMMEDIATE")
            .await
            .map_err(storage)?;
        let live: i64 = sqlx::query_scalar(
            "SELECT COUNT(*) FROM agent_identities \
             WHERE parent = ? AND expires > ? AND revoked IS NULL",
        )
        .bind(&i.parent)
        .bind(i.created)
        .fetch_one(&mut *tx)
        .await
        .map_err(storage)?;
        if live as u64 >= MAX_LIVE_CHILDREN {
            return Err(too_many_children(&i.parent));
        }
        let sql: String = insert_sql(&|_| "?".to_string());
        let q = sqlx::query(sqlx::AssertSqlSafe(sql));
        bind_new!(q, new, |b: bool| b as i64)
            .execute(&mut *tx)
            .await
            .map_err(|e| {
                if is_unique_violation(&e) {
                    name_taken(&i.name)
                } else {
                    storage(e)
                }
            })?;
        tx.commit().await.map_err(storage)?;
        Ok(i.clone())
    }

    async fn identity_by_digest(&self, digest: &[u8; 32]) -> Result<Option<(Identity, [u8; 32])>> {
        sqlx::query(sqlx::AssertSqlSafe(format!(
            "SELECT {COLUMNS} FROM agent_identities WHERE digest = ?"
        )))
        .bind(&digest[..])
        .fetch_optional(&self.pool)
        .await
        .map_err(storage)?
        .map(|r| r.identity())
        .transpose()
    }

    async fn get_identity(&self, name: &str) -> Result<Option<Identity>> {
        sqlx::query(sqlx::AssertSqlSafe(format!(
            "SELECT {COLUMNS} FROM agent_identities WHERE name = ?"
        )))
        .bind(name)
        .fetch_optional(&self.pool)
        .await
        .map_err(storage)?
        .map(|r| r.identity().map(|(i, _)| i))
        .transpose()
    }

    async fn list_descendants(
        &self,
        ancestor: &str,
        after: Option<&str>,
        limit: usize,
    ) -> Result<Vec<Identity>> {
        let (lo, hi) = below(ancestor);
        let lo_after = after.map_or(String::new(), str::to_string);
        sqlx::query(sqlx::AssertSqlSafe(format!(
            "SELECT {COLUMNS} FROM agent_identities \
             WHERE name >= ? AND name < ? AND name > ? ORDER BY name LIMIT ?"
        )))
        .bind(lo)
        .bind(hi)
        .bind(lo_after)
        .bind(i64::try_from(limit).unwrap_or(i64::MAX))
        .fetch_all(&self.pool)
        .await
        .map_err(storage)?
        .iter()
        .map(|r| r.identity().map(|(i, _)| i))
        .collect()
    }

    async fn revoke_identity(&self, name: &str, by: &str, at: i64) -> Result<Vec<String>> {
        let (lo, hi) = below(name);
        let _turn = self.writer.turn().await?;
        let mut names: Vec<String> = sqlx::query_scalar(
            "UPDATE agent_identities SET revoked = ?, revoked_by = ? \
             WHERE revoked IS NULL AND (name = ? OR (name >= ? AND name < ?)) \
             RETURNING name",
        )
        .bind(at)
        .bind(by)
        .bind(name)
        .bind(lo)
        .bind(hi)
        .fetch_all(&self.pool)
        .await
        .map_err(storage)?;
        names.sort();
        Ok(names)
    }
}

#[async_trait::async_trait]
impl IdentityStore for PgIdentityStore {
    async fn live_reviewers(&self, now: i64, limit: usize) -> Result<Vec<String>> {
        sqlx::query_scalar(
            "SELECT name FROM agent_identities \
             WHERE review AND revoked IS NULL AND expires > $1 ORDER BY name LIMIT $2",
        )
        .bind(now)
        .bind(i64::try_from(limit).unwrap_or(i64::MAX))
        .fetch_all(&self.pool)
        .await
        .map_err(storage)
    }

    async fn create_identity(&self, new: &NewIdentity) -> Result<Identity> {
        check_new(new)?;
        let i = &new.identity;
        let mut tx = begin(&self.pool).await.map_err(storage)?;
        // Serialize spawns under one parent, so the count below holds until
        // the insert commits.
        sqlx::query("SELECT pg_advisory_xact_lock(hashtextextended($1, 112))")
            .bind(&i.parent)
            .execute(&mut *tx)
            .await
            .map_err(storage)?;
        let live: i64 = sqlx::query_scalar(
            "SELECT COUNT(*) FROM agent_identities \
             WHERE parent = $1 AND expires > $2 AND revoked IS NULL",
        )
        .bind(&i.parent)
        .bind(i.created)
        .fetch_one(&mut *tx)
        .await
        .map_err(storage)?;
        if live as u64 >= MAX_LIVE_CHILDREN {
            return Err(too_many_children(&i.parent));
        }
        let sql: String = insert_sql(&|n| format!("${n}"));
        let q = sqlx::query(sqlx::AssertSqlSafe(sql));
        bind_new!(q, new, |b: bool| b)
            .execute(&mut *tx)
            .await
            .map_err(|e| {
                if is_unique_violation(&e) {
                    name_taken(&i.name)
                } else {
                    storage(e)
                }
            })?;
        tx.commit().await.map_err(storage)?;
        Ok(i.clone())
    }

    async fn identity_by_digest(&self, digest: &[u8; 32]) -> Result<Option<(Identity, [u8; 32])>> {
        sqlx::query(sqlx::AssertSqlSafe(format!(
            "SELECT {COLUMNS} FROM agent_identities WHERE digest = $1"
        )))
        .bind(&digest[..])
        .fetch_optional(&self.pool)
        .await
        .map_err(storage)?
        .map(|r| r.identity())
        .transpose()
    }

    async fn get_identity(&self, name: &str) -> Result<Option<Identity>> {
        sqlx::query(sqlx::AssertSqlSafe(format!(
            "SELECT {COLUMNS} FROM agent_identities WHERE name = $1"
        )))
        .bind(name)
        .fetch_optional(&self.pool)
        .await
        .map_err(storage)?
        .map(|r| r.identity().map(|(i, _)| i))
        .transpose()
    }

    async fn list_descendants(
        &self,
        ancestor: &str,
        after: Option<&str>,
        limit: usize,
    ) -> Result<Vec<Identity>> {
        let (lo, hi) = below(ancestor);
        let lo_after = after.map_or(String::new(), str::to_string);
        sqlx::query(sqlx::AssertSqlSafe(format!(
            "SELECT {COLUMNS} FROM agent_identities \
             WHERE name >= $1 AND name < $2 AND name > $3 ORDER BY name LIMIT $4"
        )))
        .bind(lo)
        .bind(hi)
        .bind(lo_after)
        .bind(i64::try_from(limit).unwrap_or(i64::MAX))
        .fetch_all(&self.pool)
        .await
        .map_err(storage)?
        .iter()
        .map(|r| r.identity().map(|(i, _)| i))
        .collect()
    }

    async fn revoke_identity(&self, name: &str, by: &str, at: i64) -> Result<Vec<String>> {
        let (lo, hi) = below(name);
        let mut names: Vec<String> = sqlx::query_scalar(
            "UPDATE agent_identities SET revoked = $1, revoked_by = $2 \
             WHERE revoked IS NULL AND (name = $3 OR (name >= $4 AND name < $5)) \
             RETURNING name",
        )
        .bind(at)
        .bind(by)
        .bind(name)
        .bind(lo)
        .bind(hi)
        .fetch_all(&self.pool)
        .await
        .map_err(storage)?;
        names.sort();
        Ok(names)
    }
}

#[cfg(test)]
mod tests {
    use std::future::Future;

    use leep_core::agent::{check_identity_contract, Grants, Identity, NewIdentity};
    use leep_core::MetaStore;

    use crate::{SqliteMetaStore, SQLITE_MIGRATIONS};

    #[tokio::test]
    async fn sqlite_memory_passes_the_identity_contract() {
        let s = SqliteMetaStore::connect("sqlite::memory:").await.unwrap();
        check_identity_contract(&*s.identity_store().unwrap()).await;
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn postgres_passes_the_identity_contract() {
        let Some((s, _schema)) = crate::tests::pg_store("agents").await else {
            return;
        };
        check_identity_contract(&*s.identity_store().unwrap()).await;
    }

    /// A schema from before migration 0012 has no identity store, so a
    /// server on it authenticates tokens-file entries only.
    #[tokio::test]
    async fn an_older_schema_has_no_identity_store() {
        let migs = &SQLITE_MIGRATIONS[..11];
        let s = SqliteMetaStore::connect_with_migrations(
            "sqlite::memory:",
            crate::SchemaMode::Migrate,
            migs,
        )
        .await
        .unwrap();
        assert!(s.identity_store().is_none());
    }

    fn new_identity(name: &str) -> NewIdentity {
        NewIdentity {
            identity: Identity {
                name: format!("root/{name}"),
                parent: "root".into(),
                root: "root".into(),
                grants: Grants {
                    role: "read".into(),
                    ..Default::default()
                },
                author: None,
                github: None,
                created: 10,
                expires: 110,
                revoked: None,
                revoked_by: None,
            },
            digest: leep_core::Hash::of_blob(name.as_bytes()).0,
        }
    }

    /// A store with one connection, so a write gets the one a create left.
    async fn one_connection() -> (tempfile::TempDir, String, SqliteMetaStore) {
        let dir = tempfile::tempdir().unwrap();
        let url = format!("sqlite://{}?mode=rwc", dir.path().join("m.db").display());
        let mode = crate::SchemaMode::Migrate;
        let s = SqliteMetaStore::connect_with_max(&url, mode, SQLITE_MIGRATIONS, 1)
            .await
            .unwrap();
        (dir, url, s)
    }

    /// A write `s` answers is there for others: no transaction was open on
    /// its connection to swallow it.
    async fn check_writes_stay(s: &SqliteMetaStore, url: &str) {
        let key = leep_core::Hash::of_blob(b"k");
        let value = bytes::Bytes::from_static(b"v");
        assert!(s.cas_derived("k", &key, None, value.clone()).await.unwrap());
        let other = SqliteMetaStore::connect(url).await.unwrap();
        assert_eq!(other.get_derived("k", &key).await.unwrap(), Some(value));
    }

    #[tokio::test]
    async fn a_create_that_cannot_commit_leaves_no_transaction_open() {
        let (_dir, url, s) = one_connection().await;
        let turn = s.writer.turn().await.unwrap();
        // The insert breaks a foreign key that is checked at the commit.
        sqlx::raw_sql(
            "CREATE TABLE p (id INTEGER PRIMARY KEY); \
             CREATE TABLE c (id INTEGER REFERENCES p DEFERRABLE INITIALLY DEFERRED); \
             CREATE TRIGGER t AFTER INSERT ON agent_identities \
             BEGIN INSERT INTO c VALUES (1); END",
        )
        .execute(&s.pool)
        .await
        .unwrap();
        drop(turn);
        let ids = s.identity_store().unwrap();
        ids.create_identity(&new_identity("a")).await.unwrap_err();
        check_writes_stay(&s, &url).await;
    }

    /// Whatever step a create is at when its caller goes away.
    #[tokio::test]
    async fn an_abandoned_create_leaves_no_transaction_open() {
        let (_dir, url, s) = one_connection().await;
        let ids = s.identity_store().unwrap();
        for polls in 1..60 {
            let new = new_identity(&format!("a{polls}"));
            let mut create = std::pin::pin!(ids.create_identity(&new));
            let mut polled = 0;
            std::future::poll_fn(|cx| {
                polled += 1;
                match create.as_mut().poll(cx) {
                    std::task::Poll::Pending if polled < polls => std::task::Poll::Pending,
                    _ => std::task::Poll::Ready(()),
                }
            })
            .await;
        }
        check_writes_stay(&s, &url).await;
    }
}
