//! Consistent logical snapshots of a metadata store, and their restore
//! (ADR 0026).
//!
//! A snapshot is a SQLite database file with the normal schema, written from
//! one read transaction on the source: `REPEATABLE READ` on Postgres, a WAL
//! read transaction on SQLite. Every row in it was committed at one instant,
//! whichever backend it came from, so a ref log entry and the ref it moved
//! always appear together. Because it is an ordinary Leep metadata database,
//! `verify` and the server open it unchanged, and it restores into either
//! backend. Leases and sessions (ADR 0095) are left out: both describe the
//! live servers and agents of the old store, not its history; so are
//! events (ADR 0099), which only point at sessions and notes. Notes (ADR
//! 0098) are kept: an endorsed note is long-lived shared memory.

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};

use async_trait::async_trait;
use leep_core::{ChangesetId, Error, Result};
use sqlx::{AssertSqlSafe, PgPool, Postgres, QueryBuilder, Row, Sqlite, SqlitePool, Transaction};

use crate::sqlite::{begin_deferred, begin_immediate};
use crate::transaction::{begin, begin_with};
use crate::{
    migrate, storage, to_id, PostgresMetaStore, SchemaMode, SqliteMetaStore, POSTGRES_MIGRATIONS,
    SQLITE_MIGRATIONS,
};

/// Rows read or written per statement. Changeset rows can be large, so the
/// batch is modest.
const PAGE: usize = 500;

/// What a snapshot holds.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SnapshotInfo {
    /// Newest schema migration applied to the source (and to the snapshot).
    pub schema_version: u64,
    /// Unix seconds when the read transaction took its snapshot. Every blob
    /// the snapshot references was in the blob store at this time.
    pub taken_at: i64,
    pub changesets: u64,
    /// Changeset compression dictionaries (ADR 0053), which the rows that
    /// use them cannot be read without.
    pub changeset_dicts: u64,
    /// Ref tips at the snapshot.
    pub refs: BTreeMap<String, ChangesetId>,
    pub derived: u64,
    pub ref_log: u64,
    /// Highest ref log `seq` ever issued, which can exceed the highest entry
    /// that still exists.
    pub ref_log_last_seq: u64,
    /// Notes (ADR 0098), every state.
    pub notes: u64,
}

/// Say which step failed: "database is locked" alone does not.
fn at<T>(stage: &str, r: Result<T>) -> Result<T> {
    r.map_err(|e| match e {
        Error::Storage(m) => Error::Storage(format!("{stage}: {m}")),
        Error::Other(m) => Error::Other(format!("{stage}: {m}")),
        other => other,
    })
}

/// Newest schema version this binary knows, for checking a backup against it.
pub fn latest_schema_version() -> u64 {
    // Both lists are kept in step; a divergence is a bug the migrate tests catch.
    migrate::latest(SQLITE_MIGRATIONS).max(migrate::latest(POSTGRES_MIGRATIONS))
}

/// `sqlite://` URL for a file, with the characters that mean something in a
/// URL escaped.
pub fn sqlite_file_url(path: &Path, create: bool) -> String {
    let mut out = String::from("sqlite://");
    for b in path.to_string_lossy().bytes() {
        if b.is_ascii_alphanumeric() || matches!(b, b'/' | b'.' | b'_' | b'-') {
            out.push(b as char);
        } else {
            out.push_str(&format!("%{b:02X}"));
        }
    }
    out.push_str(if create { "?mode=rwc" } else { "?mode=rw" });
    out
}

fn is_sqlite(url: &str) -> bool {
    url.starts_with("sqlite:")
}

fn is_postgres(url: &str) -> bool {
    url.starts_with("postgres://") || url.starts_with("postgresql://")
}

/// `changesets`: id, data, stored_at (ADR 0059). A row from before
/// migration 0007 is read with the migration's `applied_at`, so its age
/// survives a restore, whose own migrations run at another time.
type ChangesetRow = (Vec<u8>, Vec<u8>, Option<i64>);
type DerivedRow = (String, Vec<u8>, Vec<u8>);
/// `changeset_dicts`: id, created_at, data.
type DictRow = (i64, i64, Vec<u8>);
/// `store_features`: name, added_at.
type FeatureRow = (String, i64);
/// A `ref_log` row with every column, land ids included (ADR 0057).
type SnapLogRow = (
    i64,
    String,
    Option<Vec<u8>>,
    Option<Vec<u8>>,
    i64,
    Option<String>,
    String,
    Option<String>,
    Option<Vec<u8>>,
    Option<Vec<u8>>,
);

/// A `review_requests` row with every column (ADR 0086).
type RequestRow = (
    i64,
    i64,
    Vec<u8>,
    String,
    String,
    String,
    i64,
    String,
    Option<i64>,
    Option<Vec<u8>>,
);
/// A `review_request_reviewers` row: request id, reviewer.
type ReviewerRow = (i64, String);

const REQUEST_COLUMNS: &str =
    "id, repo_id, changeset, target_ref, requester, message, created, state, closed, landed_as";

/// A `notes` row with every column (ADR 0098), as stored.
#[derive(Debug, Clone)]
struct NoteRow {
    id: i64,
    repo_id: i64,
    kind: String,
    anchor_type: String,
    anchor: String,
    at_changeset: Option<Vec<u8>>,
    at_blob: Option<Vec<u8>>,
    line_start: Option<i32>,
    line_end: Option<i32>,
    title: String,
    body: String,
    principal: String,
    agent_model: Option<String>,
    session_id: Option<i64>,
    trust: String,
    endorsed_by: Option<String>,
    endorsed_at: Option<i64>,
    state: String,
    superseded_by: Option<i64>,
    reported_by: Option<String>,
    reported_at: Option<i64>,
    created: i64,
    expires: Option<i64>,
}

const NOTE_COLUMNS: &str = "id, repo_id, kind, anchor_type, anchor, at_changeset, at_blob, \
     line_start, line_end, title, body, principal, agent_model, session_id, trust, endorsed_by, \
     endorsed_at, state, superseded_by, reported_by, reported_at, created, expires";

/// Read a `notes` row of either backend, columns in [`NOTE_COLUMNS`] order.
macro_rules! note_row {
    ($r:expr) => {{
        let r = $r;
        NoteRow {
            id: r.try_get(0).map_err(storage)?,
            repo_id: r.try_get(1).map_err(storage)?,
            kind: r.try_get(2).map_err(storage)?,
            anchor_type: r.try_get(3).map_err(storage)?,
            anchor: r.try_get(4).map_err(storage)?,
            at_changeset: r.try_get(5).map_err(storage)?,
            at_blob: r.try_get(6).map_err(storage)?,
            line_start: r.try_get(7).map_err(storage)?,
            line_end: r.try_get(8).map_err(storage)?,
            title: r.try_get(9).map_err(storage)?,
            body: r.try_get(10).map_err(storage)?,
            principal: r.try_get(11).map_err(storage)?,
            agent_model: r.try_get(12).map_err(storage)?,
            session_id: r.try_get(13).map_err(storage)?,
            trust: r.try_get(14).map_err(storage)?,
            endorsed_by: r.try_get(15).map_err(storage)?,
            endorsed_at: r.try_get(16).map_err(storage)?,
            state: r.try_get(17).map_err(storage)?,
            superseded_by: r.try_get(18).map_err(storage)?,
            reported_by: r.try_get(19).map_err(storage)?,
            reported_at: r.try_get(20).map_err(storage)?,
            created: r.try_get(21).map_err(storage)?,
            expires: r.try_get(22).map_err(storage)?,
        }
    }};
}

/// An `INSERT` of `rows` into `notes`, keeping their ids.
macro_rules! insert_notes {
    ($db:ty, $rows:expr) => {{
        let mut q = QueryBuilder::<$db>::new(format!("INSERT INTO notes ({NOTE_COLUMNS}) "));
        q.push_values($rows, |mut b, r: &NoteRow| {
            b.push_bind(r.id)
                .push_bind(r.repo_id)
                .push_bind(r.kind.clone())
                .push_bind(r.anchor_type.clone())
                .push_bind(r.anchor.clone())
                .push_bind(r.at_changeset.clone())
                .push_bind(r.at_blob.clone())
                .push_bind(r.line_start)
                .push_bind(r.line_end)
                .push_bind(r.title.clone())
                .push_bind(r.body.clone())
                .push_bind(r.principal.clone())
                .push_bind(r.agent_model.clone())
                .push_bind(r.session_id)
                .push_bind(r.trust.clone())
                .push_bind(r.endorsed_by.clone())
                .push_bind(r.endorsed_at)
                .push_bind(r.state.clone())
                .push_bind(r.superseded_by)
                .push_bind(r.reported_by.clone())
                .push_bind(r.reported_at)
                .push_bind(r.created)
                .push_bind(r.expires);
        });
        q
    }};
}

/// Rows of one read transaction on the source.
#[async_trait]
trait Source: Send {
    async fn schema_version(&mut self) -> Result<u64>;
    async fn changesets(&mut self, after: &[u8], limit: usize) -> Result<Vec<ChangesetRow>>;
    async fn changeset_dicts(&mut self) -> Result<Vec<DictRow>>;
    async fn store_features(&mut self) -> Result<Vec<FeatureRow>>;
    async fn refs(&mut self) -> Result<Vec<(String, Vec<u8>)>>;
    async fn derived(&mut self, after: &(String, Vec<u8>), limit: usize)
        -> Result<Vec<DerivedRow>>;
    async fn ref_log(&mut self, after_seq: i64, limit: usize) -> Result<Vec<SnapLogRow>>;
    async fn ref_log_last_seq(&mut self) -> Result<i64>;
    async fn review_requests(&mut self, after: i64, limit: usize) -> Result<Vec<RequestRow>>;
    async fn review_request_reviewers(
        &mut self,
        after: &ReviewerRow,
        limit: usize,
    ) -> Result<Vec<ReviewerRow>>;
    /// `notes` rows with ids above `after`, in id order (ADR 0098).
    async fn notes(&mut self, after: i64, limit: usize) -> Result<Vec<NoteRow>>;
}

/// One write transaction on the destination.
#[async_trait]
trait Sink: Send {
    async fn is_empty(&mut self) -> Result<bool>;
    async fn clear(&mut self) -> Result<()>;
    async fn put_changesets(&mut self, rows: &[ChangesetRow]) -> Result<()>;
    async fn put_changeset_dicts(&mut self, rows: &[DictRow]) -> Result<()>;
    async fn put_store_features(&mut self, rows: &[FeatureRow]) -> Result<()>;
    async fn put_refs(&mut self, rows: &[(String, Vec<u8>)]) -> Result<()>;
    async fn put_derived(&mut self, rows: &[DerivedRow]) -> Result<()>;
    async fn put_ref_log(&mut self, rows: &[SnapLogRow]) -> Result<()>;
    async fn set_ref_log_last_seq(&mut self, seq: i64) -> Result<()>;
    /// Rows keep their ids; later requests get higher ones.
    async fn put_review_requests(&mut self, rows: &[RequestRow]) -> Result<()>;
    async fn put_review_request_reviewers(&mut self, rows: &[ReviewerRow]) -> Result<()>;
    /// Rows keep their ids; later notes get higher ones.
    async fn put_notes(&mut self, rows: &[NoteRow]) -> Result<()>;
    /// The write guard of the reviews (ADR 0128).
    async fn set_review_guard(&mut self, on: bool) -> Result<()>;
    async fn commit(self: Box<Self>) -> Result<()>;
}

fn review_guard() -> Result<(&'static str, &'static str)> {
    let kind = leep_core::review::REVIEW_KIND;
    Ok((kind, leep_core::store::guard_name(kind)?))
}

/// Stream everything from `src` into `dst`, in a stable order, and report it.
async fn copy(src: &mut dyn Source, dst: &mut dyn Sink) -> Result<SnapshotInfo> {
    let mut info = SnapshotInfo {
        schema_version: src.schema_version().await?,
        taken_at: leep_core::store::unix_now(),
        changesets: 0,
        changeset_dicts: 0,
        refs: BTreeMap::new(),
        derived: 0,
        ref_log: 0,
        ref_log_last_seq: 0,
        notes: 0,
    };
    // The rows go in undeclared, and clearing a store leaves its guard.
    dst.set_review_guard(false).await?;
    // Features first: they say how to read the rows that follow.
    let features = src.store_features().await?;
    dst.put_store_features(&features).await?;
    let dicts = src.changeset_dicts().await?;
    info.changeset_dicts = dicts.len() as u64;
    dst.put_changeset_dicts(&dicts).await?;
    let mut after = Vec::new();
    loop {
        let page = src.changesets(&after, PAGE).await?;
        let Some(last) = page.last() else { break };
        after = last.0.clone();
        info.changesets += page.len() as u64;
        dst.put_changesets(&page).await?;
    }
    let refs = src.refs().await?;
    for (name, target) in &refs {
        info.refs.insert(name.clone(), to_id(target)?);
    }
    dst.put_refs(&refs).await?;
    let mut after = (String::new(), Vec::new());
    loop {
        let page = src.derived(&after, PAGE).await?;
        let Some(last) = page.last() else { break };
        after = (last.0.clone(), last.1.clone());
        info.derived += page.len() as u64;
        dst.put_derived(&page).await?;
    }
    let mut after = 0i64;
    loop {
        let page = src.ref_log(after, PAGE).await?;
        let Some(last) = page.last() else { break };
        after = last.0;
        info.ref_log += page.len() as u64;
        dst.put_ref_log(&page).await?;
    }
    let last_seq = src.ref_log_last_seq().await?.max(after);
    info.ref_log_last_seq = u64::try_from(last_seq).map_err(|_| storage("negative ref log seq"))?;
    dst.set_ref_log_last_seq(last_seq).await?;
    let mut after = 0i64;
    loop {
        let page = src.review_requests(after, PAGE).await?;
        let Some(last) = page.last() else { break };
        after = last.0;
        dst.put_review_requests(&page).await?;
    }
    let mut after = (0i64, String::new());
    loop {
        let page = src.review_request_reviewers(&after, PAGE).await?;
        let Some(last) = page.last() else { break };
        after = last.clone();
        dst.put_review_request_reviewers(&page).await?;
    }
    let mut after = 0i64;
    loop {
        let page = src.notes(after, PAGE).await?;
        let Some(last) = page.last() else { break };
        after = last.id;
        info.notes += page.len() as u64;
        dst.put_notes(&page).await?;
    }
    // The index's marker came with the rows, and is trusted only with it.
    let indexed = |(name, _): &FeatureRow| name == crate::features::REVIEW_BY_CHANGESET;
    if features.iter().any(indexed) {
        dst.set_review_guard(true).await?;
    }
    Ok(info)
}

/// Write a consistent snapshot of the metadata store at `src_url` to the new
/// SQLite file `dest`. The source is only read, and never migrated: a source
/// with pending migrations is refused (run `leep-server migrate` first), as is
/// one newer than this binary. `dest` must not exist; it is written under a
/// temporary name and renamed into place when complete and durable, as one
/// self-contained file (no `-wal` file belongs to it).
pub async fn export_snapshot(src_url: &str, dest: &Path) -> Result<SnapshotInfo> {
    if dest.exists() {
        return Err(Error::Invalid(format!("{} already exists", dest.display())));
    }
    let mut partial = dest.as_os_str().to_owned();
    partial.push(".partial");
    let partial = PathBuf::from(partial);
    remove_sqlite_files(&partial);
    let res = export_to(src_url, &partial).await;
    let info = match res {
        Ok(i) => i,
        Err(e) => {
            remove_sqlite_files(&partial);
            return Err(e);
        }
    };
    let sync = (|| -> std::io::Result<()> {
        // Windows refuses to flush a handle opened read-only.
        std::fs::OpenOptions::new()
            .write(true)
            .open(&partial)?
            .sync_all()?;
        std::fs::rename(&partial, dest)?;
        if let Some(dir) = dest.parent().filter(|d| !d.as_os_str().is_empty()) {
            leep_core::fsync::sync_dir(dir)?;
        }
        Ok(())
    })();
    sync.map_err(storage)?;
    Ok(info)
}

fn remove_sqlite_files(path: &Path) {
    for suffix in ["", "-wal", "-shm", "-journal"] {
        let mut p = path.as_os_str().to_owned();
        p.push(suffix);
        let _ = std::fs::remove_file(PathBuf::from(p));
    }
}

async fn export_to(src_url: &str, partial: &Path) -> Result<SnapshotInfo> {
    // The destination is created first: if it cannot be, nothing has been
    // read, and the snapshot instant is as late as possible.
    let dest_url = sqlite_file_url(partial, true);
    let dest = at(
        "creating the snapshot file",
        SqliteMetaStore::create_single(&dest_url).await,
    )?;
    // Closed on every path: Windows cannot delete a file a pool holds open,
    // and a failed export removes its partial file.
    let res = copy_into(src_url, &dest).await;
    dest.pool.close().await;
    res
}

async fn copy_into(src_url: &str, dest: &SqliteMetaStore) -> Result<SnapshotInfo> {
    let mut sink = at(
        "creating the snapshot file",
        SqliteSink::begin(&dest.pool).await,
    )?;
    let info = if is_sqlite(src_url) {
        let store = at(
            "opening the source metadata store",
            SqliteMetaStore::connect_with(src_url, SchemaMode::RequireCurrent).await,
        )?;
        let mut src = at(
            "starting the snapshot read",
            SqliteSource::begin(&store.pool).await,
        )?;
        at("copying rows", copy(&mut src, &mut sink).await)?
    } else if is_postgres(src_url) {
        let store = at(
            "opening the source metadata store",
            PostgresMetaStore::connect_with(src_url, SchemaMode::RequireCurrent).await,
        )?;
        let mut src = at(
            "starting the snapshot read",
            PgSource::begin(&store.pool).await,
        )?;
        at("copying rows", copy(&mut src, &mut sink).await)?
    } else {
        return Err(Error::Invalid(format!(
            "cannot snapshot a metadata store at {:?}: only sqlite: and postgres:// are supported",
            leep_core::redact::url(src_url)
        )));
    };
    at(
        "committing the snapshot file",
        Box::new(sink).commit().await,
    )?;
    Ok(info)
}

/// Schema version recorded in a snapshot file, without changing the file.
pub async fn snapshot_schema_version(file: &Path) -> Result<u64> {
    use sqlx::sqlite::SqliteConnectOptions;
    use sqlx::ConnectOptions;
    let mut conn = SqliteConnectOptions::new()
        .filename(file)
        .read_only(true)
        .immutable(true)
        .connect()
        .await
        .map_err(storage)?;
    let v: Option<i64> = sqlx::query_scalar("SELECT MAX(version) FROM schema_migrations")
        .fetch_one(&mut conn)
        .await
        .map_err(|e| Error::Invalid(format!("{} is not a Leep snapshot: {e}", file.display())))?;
    Ok(v.unwrap_or(0) as u64)
}

/// What an import wrote.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ImportInfo {
    pub changesets: u64,
    pub refs: u64,
    pub derived: u64,
    pub ref_log: u64,
}

/// A scratch copy of a snapshot file that is deleted when dropped, so the
/// original is never opened for writing (the media may be read-only, and
/// opening would change the file the manifest hashed).
pub(crate) struct Scratch(PathBuf);

impl Scratch {
    /// The copy. Its folder is removed with the guard.
    pub(crate) fn path(&self) -> &Path {
        &self.0
    }
}

impl Drop for Scratch {
    fn drop(&mut self) {
        if let Some(dir) = self.0.parent() {
            let _ = std::fs::remove_dir_all(dir);
        }
    }
}

fn scratch_copy(src: &Path) -> Result<Scratch> {
    let dir = leep_core::scratch::create_scratch_dir(&std::env::temp_dir(), "leep-snapshot")
        .map_err(storage)?;
    scratch_copy_into(src, dir)
}

/// [`scratch_copy`] with the clock value given, for tests.
#[cfg(test)]
pub(crate) fn scratch_copy_at(src: &Path, nanos: u128) -> Result<Scratch> {
    let dir =
        leep_core::scratch::create_scratch_dir_at(&std::env::temp_dir(), "leep-snapshot", nanos)
            .map_err(storage)?;
    scratch_copy_into(src, dir)
}

/// Copy `src` into `dir`, a new folder of the caller's own, which the
/// returned guard removes.
fn scratch_copy_into(src: &Path, dir: PathBuf) -> Result<Scratch> {
    let path = dir.join("meta.db");
    let scratch = Scratch(path.clone());
    std::fs::copy(src, &path).map_err(|e| {
        Error::Storage(format!(
            "copying {} to {}: {e}",
            src.display(),
            path.display()
        ))
    })?;
    // The copy takes the source's permissions; a read-only snapshot would
    // give a copy an older schema cannot be migrated in.
    let mut perms = std::fs::metadata(&path).map_err(storage)?.permissions();
    #[cfg(unix)]
    std::os::unix::fs::PermissionsExt::set_mode(&mut perms, 0o600);
    #[cfg(not(unix))]
    perms.set_readonly(false);
    std::fs::set_permissions(&path, perms).map_err(storage)?;
    Ok(scratch)
}

/// Open a snapshot file for reading as a metadata store URL, through a scratch
/// copy that is migrated if older (ADR 0023) and refused if newer. The URL is
/// valid while the returned guard lives.
pub struct OpenedSnapshot {
    _scratch: Scratch,
    pub url: String,
}

pub async fn open_snapshot(file: &Path) -> Result<OpenedSnapshot> {
    let scratch = scratch_copy(file)?;
    let url = sqlite_file_url(scratch.path(), false);
    SqliteMetaStore::connect_with(&url, SchemaMode::Migrate)
        .await
        .map_err(|e| match e {
            Error::Other(m) | Error::Storage(m) => Error::Other(format!("snapshot: {m}")),
            other => other,
        })?
        .pool
        .close()
        .await;
    Ok(OpenedSnapshot {
        _scratch: scratch,
        url,
    })
}

/// A snapshot opened as a store through its scratch copy
/// ([`open_snapshot`]). [`SnapshotStore::close`] closes the store's
/// connections, then removes the copy; dropping it removes the copy without
/// closing them first, and on Windows an open file keeps the copy.
pub struct SnapshotStore {
    store: std::sync::Arc<SqliteMetaStore>,
    opened: OpenedSnapshot,
}

/// [`open_snapshot`], read as a store at the current schema.
pub async fn open_snapshot_store(file: &Path) -> Result<SnapshotStore> {
    let opened = open_snapshot(file).await?;
    let store = SqliteMetaStore::connect_with(&opened.url, SchemaMode::RequireCurrent).await?;
    Ok(SnapshotStore {
        store: std::sync::Arc::new(store),
        opened,
    })
}

impl SnapshotStore {
    pub fn meta(&self) -> std::sync::Arc<dyn crate::MetaStore> {
        self.store.clone()
    }

    /// The scratch copy's URL, for what opens it again by itself.
    pub fn url(&self) -> &str {
        &self.opened.url
    }

    /// Close the connections, then remove the copy. A connection a clone of
    /// [`SnapshotStore::meta`] has in use is waited for.
    pub async fn close(self) {
        self.store.pool.close().await;
        drop(self.opened);
    }
}

/// Tables whose rows make a destination not empty: what the sinks'
/// `is_empty` counts.
const RESTORED_TABLES: &[&str] = &[
    "changesets",
    "refs",
    "derived",
    "ref_log",
    "changeset_dicts",
    "store_features",
    "review_requests",
    "notes",
];

/// Whether the metadata store at `url` holds none of what a restore loads.
/// Found without migrating it or creating its schema, so a destination that
/// is refused is not migrated (an SQLite file in WAL mode may still get its
/// side files, or a checkpoint, from being opened). A table an older schema
/// lacks holds nothing.
///
/// A schema that opening the store with `mode` would refuse (newer than this
/// binary, or not current under [`SchemaMode::RequireCurrent`]) or features
/// it does not know are refused here with the same errors, so a restore
/// finds out before it copies anything.
pub async fn destination_is_empty(url: &str, mode: SchemaMode) -> Result<bool> {
    use sqlx::{ConnectOptions, Connection};
    if is_sqlite(url) {
        let mut conn = crate::sqlite::connect_options(url)?
            .connect()
            .await
            .map_err(storage)?;
        let empty = probe_sqlite(&mut conn, mode).await;
        conn.close().await.map_err(storage)?;
        empty
    } else if is_postgres(url) {
        let opts = <sqlx::postgres::PgConnectOptions as std::str::FromStr>::from_str(url)
            .map_err(storage)?;
        let mut conn = opts.connect().await.map_err(storage)?;
        let empty = probe_postgres(&mut conn, mode).await;
        conn.close().await.map_err(storage)?;
        empty
    } else {
        Err(Error::Invalid(format!(
            "cannot restore into a metadata store at {:?}: only sqlite: and postgres:// are supported",
            leep_core::redact::url(url)
        )))
    }
}

async fn probe_sqlite(conn: &mut sqlx::SqliteConnection, mode: SchemaMode) -> Result<bool> {
    schema_fits(mode, &crate::sqlite::schema_report(conn).await?)?;
    let mut has = Vec::new();
    for t in RESTORED_TABLES {
        let n: i64 = sqlx::query_scalar(
            "SELECT EXISTS (SELECT 1 FROM sqlite_master WHERE type = 'table' AND name = ?)",
        )
        .bind(t)
        .fetch_one(&mut *conn)
        .await
        .map_err(storage)?;
        if n != 0 {
            has.push(*t);
        }
    }
    if has.contains(&"store_features") {
        let names: Vec<String> =
            sqlx::query_scalar("SELECT name FROM store_features ORDER BY name")
                .fetch_all(&mut *conn)
                .await
                .map_err(storage)?;
        crate::features::check(&names)?;
    }
    for t in has {
        let rows: i64 =
            sqlx::query_scalar(AssertSqlSafe(format!("SELECT EXISTS (SELECT 1 FROM {t})")))
                .fetch_one(&mut *conn)
                .await
                .map_err(storage)?;
        if rows != 0 {
            return Ok(false);
        }
    }
    Ok(true)
}

async fn probe_postgres(conn: &mut sqlx::PgConnection, mode: SchemaMode) -> Result<bool> {
    schema_fits(mode, &crate::postgres::schema_report(conn).await?)?;
    let mut has = Vec::new();
    for t in RESTORED_TABLES {
        let exists: bool = sqlx::query_scalar("SELECT to_regclass($1) IS NOT NULL")
            .bind(t)
            .fetch_one(&mut *conn)
            .await
            .map_err(storage)?;
        if exists {
            has.push(*t);
        }
    }
    if has.contains(&"store_features") {
        let names: Vec<String> =
            sqlx::query_scalar("SELECT name FROM store_features ORDER BY name")
                .fetch_all(&mut *conn)
                .await
                .map_err(storage)?;
        crate::features::check(&names)?;
    }
    for t in has {
        let rows: bool =
            sqlx::query_scalar(AssertSqlSafe(format!("SELECT EXISTS (SELECT 1 FROM {t})")))
                .fetch_one(&mut *conn)
                .await
                .map_err(storage)?;
        if rows {
            return Ok(false);
        }
    }
    Ok(true)
}

/// Refuse what opening a store with `mode` refuses once the migrations are
/// read: `drive` has already refused a newer or unknown schema.
fn schema_fits(mode: SchemaMode, report: &crate::MigrationReport) -> Result<()> {
    match mode {
        SchemaMode::RequireCurrent => migrate::require_current(report),
        SchemaMode::Migrate => Ok(()),
    }
}

/// Load the snapshot file `src` into the metadata store at `dest_url`, in one
/// transaction: either every row arrives or none does. The destination must
/// hold no changesets, refs, derived rows or ref log entries unless `force`,
/// which deletes them first (inside the same transaction). The destination
/// schema is created or migrated as usual (`mode`); a snapshot from a newer
/// schema is refused and an older one is migrated first.
pub async fn import_snapshot(
    src: &Path,
    dest_url: &str,
    force: bool,
    mode: SchemaMode,
) -> Result<ImportInfo> {
    import_snapshot_expecting(src, dest_url, force, mode, None).await
}

/// [`import_snapshot`] that commits only if it copied the rows `expect`
/// lists (a backup's manifest), so rows the manifest does not account for
/// never reach the destination.
pub async fn import_snapshot_expecting(
    src: &Path,
    dest_url: &str,
    force: bool,
    mode: SchemaMode,
    expect: Option<&ImportInfo>,
) -> Result<ImportInfo> {
    let opened = open_snapshot(src).await?;
    let source_store =
        SqliteMetaStore::connect_with(&opened.url, SchemaMode::RequireCurrent).await?;
    let done = import_from(&source_store, dest_url, force, mode, expect).await;
    // Closed before the scratch folder is removed, also after an error: on
    // Windows an open file keeps the folder, a whole copy of the metadata.
    source_store.pool.close().await;
    drop(opened);
    done
}

fn not_empty() -> Error {
    Error::Invalid(
        "the destination metadata store is not empty (it has changesets, refs, derived data or \
         ref log entries); restore into a fresh database, or pass --force to delete what is there"
            .into(),
    )
}

async fn import_from(
    source_store: &SqliteMetaStore,
    dest_url: &str,
    force: bool,
    mode: SchemaMode,
    expect: Option<&ImportInfo>,
) -> Result<ImportInfo> {
    // Before the destination is opened as a store, which migrates it: one
    // refused is not migrated.
    if !force && !destination_is_empty(dest_url, mode).await? {
        return Err(not_empty());
    }
    let mut source = SqliteSource::begin(&source_store.pool).await?;
    let mut pg = None;
    let mut sink: Box<dyn Sink> = if is_sqlite(dest_url) {
        let store = SqliteMetaStore::connect_with(dest_url, mode).await?;
        Box::new(SqliteSink::begin(&store.pool).await?)
    } else if is_postgres(dest_url) {
        let store = pg.insert(PostgresMetaStore::connect_with(dest_url, mode).await?);
        Box::new(PgSink::begin(&store.pool).await?)
    } else {
        return Err(Error::Invalid(format!(
            "cannot restore into a metadata store at {dest_url:?}: only sqlite: and postgres:// are supported"
        )));
    };
    if !sink.is_empty().await? {
        if !force {
            return Err(not_empty());
        }
        sink.clear().await?;
    }
    let info = copy(&mut source, &mut *sink).await?;
    let copied = ImportInfo {
        changesets: info.changesets,
        refs: info.refs.len() as u64,
        derived: info.derived,
        ref_log: info.ref_log,
    };
    if let Some(want) = expect.filter(|&w| *w != copied) {
        // Dropping the transaction rolls back the copy, and the clearing
        // with it.
        return Err(Error::Storage(format!(
            "the snapshot holds {}/{}/{}/{} changesets/refs/derived/ref log rows but the \
             manifest lists {}/{}/{}/{}; no metadata was restored",
            copied.changesets,
            copied.refs,
            copied.derived,
            copied.ref_log,
            want.changesets,
            want.refs,
            want.derived,
            want.ref_log
        )));
    }
    sink.commit().await?;
    // Every row arrived after the tables were last analyzed (ADR 0042). The
    // restore has committed, so a failure here is only worth a warning.
    if let Some(store) = pg {
        if let Err(e) = store.analyze().await {
            tracing::warn!(error = %e, "restore: ANALYZE after loading failed");
        }
    }
    Ok(copied)
}

// --- SQLite -----------------------------------------------------------------

struct SqliteSource(Transaction<'static, Sqlite>);

impl SqliteSource {
    /// A deferred transaction takes its snapshot at its first read, so the
    /// first statement is the schema version.
    async fn begin(pool: &SqlitePool) -> Result<Self> {
        let mut s = SqliteSource(begin_deferred(pool).await.map_err(storage)?);
        s.schema_version().await?;
        Ok(s)
    }
}

#[async_trait]
impl Source for SqliteSource {
    async fn notes(&mut self, after: i64, limit: usize) -> Result<Vec<NoteRow>> {
        let rows = sqlx::query(AssertSqlSafe(format!(
            "SELECT {NOTE_COLUMNS} FROM notes WHERE id > ? ORDER BY id LIMIT ?"
        )))
        .bind(after)
        .bind(limit as i64)
        .fetch_all(&mut *self.0)
        .await
        .map_err(storage)?;
        let mut out = Vec::with_capacity(rows.len());
        for r in &rows {
            out.push(note_row!(r));
        }
        Ok(out)
    }

    async fn review_requests(&mut self, after: i64, limit: usize) -> Result<Vec<RequestRow>> {
        sqlx::query_as(AssertSqlSafe(format!(
            "SELECT {REQUEST_COLUMNS} FROM review_requests WHERE id > ? ORDER BY id LIMIT ?"
        )))
        .bind(after)
        .bind(limit as i64)
        .fetch_all(&mut *self.0)
        .await
        .map_err(storage)
    }

    async fn review_request_reviewers(
        &mut self,
        after: &ReviewerRow,
        limit: usize,
    ) -> Result<Vec<ReviewerRow>> {
        sqlx::query_as(
            "SELECT request_id, reviewer FROM review_request_reviewers \
             WHERE (request_id, reviewer) > (?, ?) ORDER BY request_id, reviewer LIMIT ?",
        )
        .bind(after.0)
        .bind(&after.1)
        .bind(limit as i64)
        .fetch_all(&mut *self.0)
        .await
        .map_err(storage)
    }

    async fn schema_version(&mut self) -> Result<u64> {
        let v: Option<i64> = sqlx::query_scalar("SELECT MAX(version) FROM schema_migrations")
            .fetch_one(&mut *self.0)
            .await
            .map_err(storage)?;
        Ok(v.unwrap_or(0) as u64)
    }

    async fn changeset_dicts(&mut self) -> Result<Vec<DictRow>> {
        sqlx::query_as("SELECT id, created_at, data FROM changeset_dicts ORDER BY id")
            .fetch_all(&mut *self.0)
            .await
            .map_err(storage)
    }

    async fn store_features(&mut self) -> Result<Vec<FeatureRow>> {
        sqlx::query_as("SELECT name, added_at FROM store_features ORDER BY name")
            .fetch_all(&mut *self.0)
            .await
            .map_err(storage)
    }

    async fn changesets(&mut self, after: &[u8], limit: usize) -> Result<Vec<ChangesetRow>> {
        let rows = sqlx::query(
            "SELECT id, data, CASE WHEN stored_at >= 0 THEN stored_at ELSE (SELECT applied_at \
             FROM schema_migrations WHERE version = ?) END FROM changesets WHERE id > ? ORDER BY id LIMIT ?",
        )
        .bind(crate::STORED_AT_SCHEMA_VERSION)
        .bind(after)
        .bind(limit as i64)
        .fetch_all(&mut *self.0)
        .await
        .map_err(storage)?;
        Ok(rows
            .into_iter()
            .map(|r| (r.get(0), r.get(1), r.get(2)))
            .collect())
    }

    async fn refs(&mut self) -> Result<Vec<(String, Vec<u8>)>> {
        let rows = sqlx::query("SELECT name, target FROM refs ORDER BY name")
            .fetch_all(&mut *self.0)
            .await
            .map_err(storage)?;
        Ok(rows.into_iter().map(|r| (r.get(0), r.get(1))).collect())
    }

    async fn derived(
        &mut self,
        after: &(String, Vec<u8>),
        limit: usize,
    ) -> Result<Vec<DerivedRow>> {
        let rows = sqlx::query(
            "SELECT kind, key, value FROM derived WHERE (kind, key) > (?, ?) \
             ORDER BY kind, key LIMIT ?",
        )
        .bind(&after.0)
        .bind(&after.1)
        .bind(limit as i64)
        .fetch_all(&mut *self.0)
        .await
        .map_err(storage)?;
        Ok(rows
            .into_iter()
            .map(|r| (r.get(0), r.get(1), r.get(2)))
            .collect())
    }

    async fn ref_log(&mut self, after_seq: i64, limit: usize) -> Result<Vec<SnapLogRow>> {
        sqlx::query_as(
            "SELECT seq, name, old_target, new_target, time, actor, operation, message, \
             land_id, land_changeset FROM ref_log WHERE seq > ? ORDER BY seq LIMIT ?",
        )
        .bind(after_seq)
        .bind(limit as i64)
        .fetch_all(&mut *self.0)
        .await
        .map_err(storage)
    }

    async fn ref_log_last_seq(&mut self) -> Result<i64> {
        let v: Option<i64> =
            sqlx::query_scalar("SELECT seq FROM sqlite_sequence WHERE name = 'ref_log'")
                .fetch_optional(&mut *self.0)
                .await
                .map_err(storage)?;
        Ok(v.unwrap_or(0))
    }
}

/// One transaction, and the turn at the database it writes.
struct SqliteSink(
    Transaction<'static, Sqlite>,
    #[allow(dead_code)] tokio::sync::OwnedMutexGuard<()>,
);

impl SqliteSink {
    async fn begin(pool: &SqlitePool) -> Result<Self> {
        // The write lock is taken now, so a destination another process is
        // writing to is reported before any row is read.
        let turn = crate::sqlite_writer::turn_of(pool);
        let turn = crate::sqlite_writer::take_owned(turn, crate::sqlite::BUSY_TIMEOUT).await?;
        let tx = begin_immediate(pool).await.map_err(storage)?;
        Ok(SqliteSink(tx, turn))
    }
}

#[async_trait]
impl Sink for SqliteSink {
    async fn put_notes(&mut self, rows: &[NoteRow]) -> Result<()> {
        insert_notes!(Sqlite, rows)
            .build()
            .execute(&mut *self.0)
            .await
            .map_err(storage)?;
        Ok(())
    }

    async fn put_review_requests(&mut self, rows: &[RequestRow]) -> Result<()> {
        let mut q = QueryBuilder::<Sqlite>::new(format!(
            "INSERT INTO review_requests ({REQUEST_COLUMNS}) "
        ));
        q.push_values(rows, |mut b, r| {
            b.push_bind(r.0)
                .push_bind(r.1)
                .push_bind(&r.2)
                .push_bind(&r.3)
                .push_bind(&r.4)
                .push_bind(&r.5)
                .push_bind(r.6)
                .push_bind(&r.7)
                .push_bind(r.8)
                .push_bind(&r.9);
        });
        q.build().execute(&mut *self.0).await.map_err(storage)?;
        Ok(())
    }

    async fn put_review_request_reviewers(&mut self, rows: &[ReviewerRow]) -> Result<()> {
        let mut q = QueryBuilder::<Sqlite>::new(
            "INSERT INTO review_request_reviewers (request_id, reviewer) ",
        );
        q.push_values(rows, |mut b, (id, name)| {
            b.push_bind(id).push_bind(name);
        });
        q.build().execute(&mut *self.0).await.map_err(storage)?;
        Ok(())
    }

    async fn is_empty(&mut self) -> Result<bool> {
        let n: i64 = sqlx::query_scalar(
            "SELECT (SELECT COUNT(*) FROM (SELECT 1 FROM changesets LIMIT 1)) \
             + (SELECT COUNT(*) FROM (SELECT 1 FROM refs LIMIT 1)) \
             + (SELECT COUNT(*) FROM (SELECT 1 FROM derived LIMIT 1)) \
             + (SELECT COUNT(*) FROM (SELECT 1 FROM ref_log LIMIT 1)) \
             + (SELECT COUNT(*) FROM (SELECT 1 FROM changeset_dicts LIMIT 1)) \
             + (SELECT COUNT(*) FROM (SELECT 1 FROM store_features LIMIT 1)) \
             + (SELECT COUNT(*) FROM (SELECT 1 FROM review_requests LIMIT 1)) \
             + (SELECT COUNT(*) FROM (SELECT 1 FROM notes LIMIT 1))",
        )
        .fetch_one(&mut *self.0)
        .await
        .map_err(storage)?;
        Ok(n == 0)
    }

    async fn clear(&mut self) -> Result<()> {
        for t in [
            "changesets",
            "changeset_dicts",
            "store_features",
            "refs",
            "derived",
            "ref_log",
            "review_requests",
            "review_request_reviewers",
            // Notes are shared memory (ADR 0098): backed up and restored.
            "notes",
            // Leases name servers of the old store; never restored.
            "leases",
            // Sessions are advisory and expiring (ADR 0095): never backed
            // up, and none of the old store's are kept.
            "sessions",
            "session_paths",
            "session_beats",
            // Events (ADR 0099) describe the old store's live agents too:
            // never backed up. The sequence goes on, so a cursor from
            // before the restore is answered as expired.
            "events",
            // Delegated identities (ADR 0112) are short-lived credentials:
            // never backed up, so a restore ends every delegated token.
            "agent_identities",
        ] {
            sqlx::query(AssertSqlSafe(format!("DELETE FROM {t}")))
                .execute(&mut *self.0)
                .await
                .map_err(storage)?;
        }
        // A new epoch: cursors from before the restore are answered 410.
        sqlx::query("UPDATE events_epoch SET epoch = lower(hex(randomblob(8))) WHERE id = 1")
            .execute(&mut *self.0)
            .await
            .map_err(storage)?;
        Ok(())
    }

    async fn put_changeset_dicts(&mut self, rows: &[DictRow]) -> Result<()> {
        if rows.is_empty() {
            return Ok(());
        }
        let mut q =
            QueryBuilder::<Sqlite>::new("INSERT INTO changeset_dicts (id, created_at, data) ");
        q.push_values(rows, |mut b, (id, at, data)| {
            b.push_bind(id).push_bind(at).push_bind(data);
        });
        q.build().execute(&mut *self.0).await.map_err(storage)?;
        Ok(())
    }

    async fn put_store_features(&mut self, rows: &[FeatureRow]) -> Result<()> {
        if rows.is_empty() {
            return Ok(());
        }
        let mut q = QueryBuilder::<Sqlite>::new("INSERT INTO store_features (name, added_at) ");
        q.push_values(rows, |mut b, (name, at)| {
            b.push_bind(name).push_bind(at);
        });
        q.build().execute(&mut *self.0).await.map_err(storage)?;
        Ok(())
    }

    async fn put_changesets(&mut self, rows: &[ChangesetRow]) -> Result<()> {
        let mut q = QueryBuilder::<Sqlite>::new("INSERT INTO changesets (id, data, stored_at) ");
        q.push_values(rows, |mut b, (id, data, at)| {
            b.push_bind(id).push_bind(data).push_bind(at);
        });
        q.build().execute(&mut *self.0).await.map_err(storage)?;
        Ok(())
    }

    async fn put_refs(&mut self, rows: &[(String, Vec<u8>)]) -> Result<()> {
        for chunk in rows.chunks(PAGE) {
            let mut q = QueryBuilder::<Sqlite>::new("INSERT INTO refs (name, target) ");
            q.push_values(chunk, |mut b, (n, t)| {
                b.push_bind(n).push_bind(t);
            });
            q.build().execute(&mut *self.0).await.map_err(storage)?;
        }
        Ok(())
    }

    async fn put_derived(&mut self, rows: &[DerivedRow]) -> Result<()> {
        let mut q = QueryBuilder::<Sqlite>::new("INSERT INTO derived (kind, key, value) ");
        q.push_values(rows, |mut b, (k, key, v)| {
            b.push_bind(k).push_bind(key).push_bind(v);
        });
        q.build().execute(&mut *self.0).await.map_err(storage)?;
        Ok(())
    }

    async fn put_ref_log(&mut self, rows: &[SnapLogRow]) -> Result<()> {
        let mut q = QueryBuilder::<Sqlite>::new(
            "INSERT INTO ref_log (seq, name, old_target, new_target, time, actor, operation, message, \
             land_id, land_changeset) ",
        );
        q.push_values(rows, |mut b, r| {
            b.push_bind(r.0)
                .push_bind(&r.1)
                .push_bind(&r.2)
                .push_bind(&r.3)
                .push_bind(r.4)
                .push_bind(&r.5)
                .push_bind(&r.6)
                .push_bind(&r.7)
                .push_bind(&r.8)
                .push_bind(&r.9);
        });
        q.build().execute(&mut *self.0).await.map_err(storage)?;
        Ok(())
    }

    async fn set_ref_log_last_seq(&mut self, seq: i64) -> Result<()> {
        // Never lowered, as on PostgreSQL: a forced restore over a store with
        // a longer log would give out that store's sequence numbers again.
        let n = sqlx::query("UPDATE sqlite_sequence SET seq = MAX(seq, ?) WHERE name = 'ref_log'")
            .bind(seq)
            .execute(&mut *self.0)
            .await
            .map_err(storage)?
            .rows_affected();
        if n == 0 && seq > 0 {
            sqlx::query("INSERT INTO sqlite_sequence (name, seq) VALUES ('ref_log', ?)")
                .bind(seq)
                .execute(&mut *self.0)
                .await
                .map_err(storage)?;
        }
        Ok(())
    }

    async fn set_review_guard(&mut self, on: bool) -> Result<()> {
        let (kind, name) = review_guard()?;
        for sql in crate::sqlite::guard_sql(kind, name, on) {
            sqlx::query(AssertSqlSafe(sql))
                .execute(&mut *self.0)
                .await
                .map_err(storage)?;
        }
        Ok(())
    }

    async fn commit(self: Box<Self>) -> Result<()> {
        let SqliteSink(tx, _turn) = *self;
        tx.commit().await.map_err(storage)
    }
}

// --- Postgres ---------------------------------------------------------------

struct PgSource(Transaction<'static, Postgres>);

impl PgSource {
    /// `REPEATABLE READ` takes its snapshot at the first statement, and every
    /// later read sees exactly that state.
    async fn begin(pool: &PgPool) -> Result<Self> {
        let mut tx = begin_with(pool, "BEGIN ISOLATION LEVEL REPEATABLE READ, READ ONLY")
            .await
            .map_err(storage)?;
        // A backup writes each batch out before it reads the next.
        sqlx::query(crate::session_limits::NO_IDLE_LIMIT)
            .execute(&mut *tx)
            .await
            .map_err(storage)?;
        let mut s = PgSource(tx);
        s.schema_version().await?;
        Ok(s)
    }
}

#[async_trait]
impl Source for PgSource {
    async fn notes(&mut self, after: i64, limit: usize) -> Result<Vec<NoteRow>> {
        let rows = sqlx::query(AssertSqlSafe(format!(
            "SELECT {NOTE_COLUMNS} FROM notes WHERE id > $1 ORDER BY id LIMIT $2"
        )))
        .bind(after)
        .bind(limit as i64)
        .fetch_all(&mut *self.0)
        .await
        .map_err(storage)?;
        let mut out = Vec::with_capacity(rows.len());
        for r in &rows {
            out.push(note_row!(r));
        }
        Ok(out)
    }

    async fn review_requests(&mut self, after: i64, limit: usize) -> Result<Vec<RequestRow>> {
        sqlx::query_as(AssertSqlSafe(format!(
            "SELECT {REQUEST_COLUMNS} FROM review_requests WHERE id > $1 ORDER BY id LIMIT $2"
        )))
        .bind(after)
        .bind(limit as i64)
        .fetch_all(&mut *self.0)
        .await
        .map_err(storage)
    }

    async fn review_request_reviewers(
        &mut self,
        after: &ReviewerRow,
        limit: usize,
    ) -> Result<Vec<ReviewerRow>> {
        sqlx::query_as(
            "SELECT request_id, reviewer FROM review_request_reviewers \
             WHERE (request_id, reviewer) > ($1, $2) ORDER BY request_id, reviewer LIMIT $3",
        )
        .bind(after.0)
        .bind(&after.1)
        .bind(limit as i64)
        .fetch_all(&mut *self.0)
        .await
        .map_err(storage)
    }

    async fn schema_version(&mut self) -> Result<u64> {
        let v: Option<i64> = sqlx::query_scalar("SELECT MAX(version) FROM schema_migrations")
            .fetch_one(&mut *self.0)
            .await
            .map_err(storage)?;
        Ok(v.unwrap_or(0) as u64)
    }

    async fn changeset_dicts(&mut self) -> Result<Vec<DictRow>> {
        sqlx::query_as("SELECT id, created_at, data FROM changeset_dicts ORDER BY id")
            .fetch_all(&mut *self.0)
            .await
            .map_err(storage)
    }

    async fn store_features(&mut self) -> Result<Vec<FeatureRow>> {
        sqlx::query_as("SELECT name, added_at FROM store_features ORDER BY name")
            .fetch_all(&mut *self.0)
            .await
            .map_err(storage)
    }

    async fn changesets(&mut self, after: &[u8], limit: usize) -> Result<Vec<ChangesetRow>> {
        let rows = sqlx::query(
            "SELECT id, data, CASE WHEN stored_at >= 0 THEN stored_at ELSE (SELECT applied_at \
             FROM schema_migrations WHERE version = $3) END FROM changesets WHERE id > $1 ORDER BY id LIMIT $2",
        )
        .bind(after)
        .bind(limit as i64)
        .bind(crate::STORED_AT_SCHEMA_VERSION)
        .fetch_all(&mut *self.0)
        .await
        .map_err(storage)?;
        Ok(rows
            .into_iter()
            .map(|r| (r.get(0), r.get(1), r.get(2)))
            .collect())
    }

    async fn refs(&mut self) -> Result<Vec<(String, Vec<u8>)>> {
        let rows = sqlx::query("SELECT name, target FROM refs ORDER BY name")
            .fetch_all(&mut *self.0)
            .await
            .map_err(storage)?;
        Ok(rows.into_iter().map(|r| (r.get(0), r.get(1))).collect())
    }

    async fn derived(
        &mut self,
        after: &(String, Vec<u8>),
        limit: usize,
    ) -> Result<Vec<DerivedRow>> {
        let rows = sqlx::query(
            "SELECT kind, key, value FROM derived WHERE (kind, key) > ($1, $2) \
             ORDER BY kind, key LIMIT $3",
        )
        .bind(&after.0)
        .bind(&after.1)
        .bind(limit as i64)
        .fetch_all(&mut *self.0)
        .await
        .map_err(storage)?;
        Ok(rows
            .into_iter()
            .map(|r| (r.get(0), r.get(1), r.get(2)))
            .collect())
    }

    async fn ref_log(&mut self, after_seq: i64, limit: usize) -> Result<Vec<SnapLogRow>> {
        sqlx::query_as(
            "SELECT seq, name, old_target, new_target, time, actor, operation, message, \
             land_id, land_changeset FROM ref_log WHERE seq > $1 ORDER BY seq LIMIT $2",
        )
        .bind(after_seq)
        .bind(limit as i64)
        .fetch_all(&mut *self.0)
        .await
        .map_err(storage)
    }

    async fn ref_log_last_seq(&mut self) -> Result<i64> {
        let seq: Option<String> =
            sqlx::query_scalar("SELECT pg_get_serial_sequence('ref_log', 'seq')")
                .fetch_one(&mut *self.0)
                .await
                .map_err(storage)?;
        let Some(seq) = seq else { return Ok(0) };
        // The name comes from the catalog, already quoted where it needs to be.
        let row = sqlx::query(AssertSqlSafe(format!(
            "SELECT last_value, is_called FROM {seq}"
        )))
        .fetch_one(&mut *self.0)
        .await
        .map_err(storage)?;
        let (last, called): (i64, bool) = (row.get(0), row.get(1));
        Ok(if called { last } else { 0 })
    }
}

struct PgSink(Transaction<'static, Postgres>);

/// Move `table`'s serial sequence of `column` up to the highest id in the
/// table, never down. A rollback does not undo `setval`, so a restore that
/// lowered it and then stopped (a forced one, over a store with more rows)
/// would leave the old rows back under a counter that hands out their ids
/// again. Skipped ids are harmless: a rolled-back insert skips some too.
async fn raise_sequence(
    tx: &mut Transaction<'static, Postgres>,
    table: &str,
    column: &str,
) -> Result<()> {
    sqlx::query(AssertSqlSafe(format!(
        "SELECT setval(s, GREATEST((SELECT MAX({column}) FROM {table}), \
         pg_sequence_last_value(s))) \
         FROM (SELECT pg_get_serial_sequence('{table}', '{column}')::regclass AS s) q"
    )))
    .execute(&mut **tx)
    .await
    .map_err(storage)?;
    Ok(())
}

impl PgSink {
    async fn begin(pool: &PgPool) -> Result<Self> {
        let mut tx = begin(pool).await.map_err(storage)?;
        // A restore reads each batch from the backup before it writes it.
        sqlx::query(crate::session_limits::NO_IDLE_LIMIT)
            .execute(&mut *tx)
            .await
            .map_err(storage)?;
        Ok(PgSink(tx))
    }
}

#[async_trait]
impl Sink for PgSink {
    async fn put_notes(&mut self, rows: &[NoteRow]) -> Result<()> {
        insert_notes!(Postgres, rows)
            .build()
            .execute(&mut *self.0)
            .await
            .map_err(storage)?;
        // Explicit ids do not move the sequence; the next note must get a
        // higher id than any restored one.
        raise_sequence(&mut self.0, "notes", "id").await
    }

    async fn put_review_requests(&mut self, rows: &[RequestRow]) -> Result<()> {
        let mut q = QueryBuilder::<Postgres>::new(format!(
            "INSERT INTO review_requests ({REQUEST_COLUMNS}) "
        ));
        q.push_values(rows, |mut b, r| {
            b.push_bind(r.0)
                .push_bind(r.1)
                .push_bind(&r.2)
                .push_bind(&r.3)
                .push_bind(&r.4)
                .push_bind(&r.5)
                .push_bind(r.6)
                .push_bind(&r.7)
                .push_bind(r.8)
                .push_bind(&r.9);
        });
        q.build().execute(&mut *self.0).await.map_err(storage)?;
        // Explicit ids do not move the sequence; the next request must get
        // a higher id than any restored one.
        raise_sequence(&mut self.0, "review_requests", "id").await
    }

    async fn put_review_request_reviewers(&mut self, rows: &[ReviewerRow]) -> Result<()> {
        let mut q = QueryBuilder::<Postgres>::new(
            "INSERT INTO review_request_reviewers (request_id, reviewer) ",
        );
        q.push_values(rows, |mut b, (id, name)| {
            b.push_bind(id).push_bind(name);
        });
        q.build().execute(&mut *self.0).await.map_err(storage)?;
        Ok(())
    }

    async fn is_empty(&mut self) -> Result<bool> {
        // Writers are excluded so that "empty" stays true until commit. A
        // concurrent server inserting meanwhile would be a deployment error;
        // the lock turns it into a wait, not a corrupt mix.
        sqlx::query(
            "LOCK TABLE changesets, changeset_dicts, store_features, refs, derived, ref_log, \
             review_requests, review_request_reviewers, notes IN ACCESS EXCLUSIVE MODE",
        )
        .execute(&mut *self.0)
        .await
        .map_err(storage)?;
        let n: i64 = sqlx::query_scalar(
            "SELECT (SELECT COUNT(*) FROM (SELECT 1 FROM changesets LIMIT 1) a) \
             + (SELECT COUNT(*) FROM (SELECT 1 FROM refs LIMIT 1) b) \
             + (SELECT COUNT(*) FROM (SELECT 1 FROM derived LIMIT 1) c) \
             + (SELECT COUNT(*) FROM (SELECT 1 FROM ref_log LIMIT 1) d) \
             + (SELECT COUNT(*) FROM (SELECT 1 FROM changeset_dicts LIMIT 1) e) \
             + (SELECT COUNT(*) FROM (SELECT 1 FROM store_features LIMIT 1) f) \
             + (SELECT COUNT(*) FROM (SELECT 1 FROM review_requests LIMIT 1) g) \
             + (SELECT COUNT(*) FROM (SELECT 1 FROM notes LIMIT 1) h)",
        )
        .fetch_one(&mut *self.0)
        .await
        .map_err(storage)?;
        Ok(n == 0)
    }

    async fn clear(&mut self) -> Result<()> {
        for t in [
            "changesets",
            "changeset_dicts",
            "store_features",
            "refs",
            "derived",
            "ref_log",
            "review_requests",
            "review_request_reviewers",
            // Notes are shared memory (ADR 0098): backed up and restored.
            "notes",
            // Leases name servers of the old store; never restored.
            "leases",
            // Sessions are advisory and expiring (ADR 0095): never backed
            // up, and none of the old store's are kept.
            "sessions",
            "session_paths",
            "session_beats",
            // Events (ADR 0099) describe the old store's live agents too:
            // never backed up. The sequence goes on, so a cursor from
            // before the restore is answered as expired.
            "events",
            // Delegated identities (ADR 0112) are short-lived credentials:
            // never backed up, so a restore ends every delegated token.
            "agent_identities",
        ] {
            sqlx::query(AssertSqlSafe(format!("DELETE FROM {t}")))
                .execute(&mut *self.0)
                .await
                .map_err(storage)?;
        }
        // A new epoch: cursors from before the restore are answered 410.
        sqlx::query("UPDATE events_epoch SET epoch = substr(md5(random()::text || clock_timestamp()::text), 1, 16) WHERE id = 1")
            .execute(&mut *self.0)
            .await
            .map_err(storage)?;
        Ok(())
    }

    async fn put_changeset_dicts(&mut self, rows: &[DictRow]) -> Result<()> {
        if rows.is_empty() {
            return Ok(());
        }
        let mut q =
            QueryBuilder::<Postgres>::new("INSERT INTO changeset_dicts (id, created_at, data) ");
        q.push_values(rows, |mut b, (id, at, data)| {
            b.push_bind(id).push_bind(at).push_bind(data);
        });
        q.build().execute(&mut *self.0).await.map_err(storage)?;
        Ok(())
    }

    async fn put_store_features(&mut self, rows: &[FeatureRow]) -> Result<()> {
        if rows.is_empty() {
            return Ok(());
        }
        let mut q = QueryBuilder::<Postgres>::new("INSERT INTO store_features (name, added_at) ");
        q.push_values(rows, |mut b, (name, at)| {
            b.push_bind(name).push_bind(at);
        });
        q.build().execute(&mut *self.0).await.map_err(storage)?;
        Ok(())
    }

    async fn put_changesets(&mut self, rows: &[ChangesetRow]) -> Result<()> {
        let mut q = QueryBuilder::<Postgres>::new("INSERT INTO changesets (id, data, stored_at) ");
        q.push_values(rows, |mut b, (id, data, at)| {
            b.push_bind(id).push_bind(data).push_bind(at);
        });
        q.build().execute(&mut *self.0).await.map_err(storage)?;
        Ok(())
    }

    async fn put_refs(&mut self, rows: &[(String, Vec<u8>)]) -> Result<()> {
        for chunk in rows.chunks(PAGE) {
            let mut q = QueryBuilder::<Postgres>::new("INSERT INTO refs (name, target) ");
            q.push_values(chunk, |mut b, (n, t)| {
                b.push_bind(n).push_bind(t);
            });
            q.build().execute(&mut *self.0).await.map_err(storage)?;
        }
        Ok(())
    }

    async fn put_derived(&mut self, rows: &[DerivedRow]) -> Result<()> {
        let mut q = QueryBuilder::<Postgres>::new("INSERT INTO derived (kind, key, value) ");
        q.push_values(rows, |mut b, (k, key, v)| {
            b.push_bind(k).push_bind(key).push_bind(v);
        });
        q.build().execute(&mut *self.0).await.map_err(storage)?;
        Ok(())
    }

    async fn put_ref_log(&mut self, rows: &[SnapLogRow]) -> Result<()> {
        let mut q = QueryBuilder::<Postgres>::new(
            "INSERT INTO ref_log (seq, name, old_target, new_target, time, actor, operation, message, \
             land_id, land_changeset) ",
        );
        q.push_values(rows, |mut b, r| {
            b.push_bind(r.0)
                .push_bind(&r.1)
                .push_bind(&r.2)
                .push_bind(&r.3)
                .push_bind(r.4)
                .push_bind(&r.5)
                .push_bind(&r.6)
                .push_bind(&r.7)
                .push_bind(&r.8)
                .push_bind(&r.9);
        });
        q.build().execute(&mut *self.0).await.map_err(storage)?;
        Ok(())
    }

    async fn set_ref_log_last_seq(&mut self, seq: i64) -> Result<()> {
        // Never lowered, as in `raise_sequence`. `is_called = false` makes
        // the next value `1` for a log that never had an entry.
        sqlx::query(
            "SELECT CASE WHEN v > 0 THEN setval(s, v, true) ELSE setval(s, 1, false) END \
             FROM (SELECT s, GREATEST($1, COALESCE(pg_sequence_last_value(s), 0)) AS v \
             FROM (SELECT pg_get_serial_sequence('ref_log', 'seq')::regclass AS s) q) r",
        )
        .bind(seq)
        .execute(&mut *self.0)
        .await
        .map_err(storage)?;
        Ok(())
    }

    /// As `set_write_guard` does it: after the lock every guard change
    /// takes, which the load then holds to its end, and waiting at most
    /// the same while for the table, behind writes of servers that should
    /// have been stopped.
    async fn set_review_guard(&mut self, on: bool) -> Result<()> {
        use crate::postgres::{guard_lock_error, GUARD_LOCK, GUARD_LOCK_TIMEOUT};
        let (kind, name) = review_guard()?;
        let before: String = sqlx::query_scalar("SELECT current_setting('lock_timeout')")
            .fetch_one(&mut *self.0)
            .await
            .map_err(storage)?;
        sqlx::query("SELECT set_config('lock_timeout', $1, true)")
            .bind(GUARD_LOCK_TIMEOUT)
            .execute(&mut *self.0)
            .await
            .map_err(storage)?;
        // The pair `set_write_guard` takes: `guard_sql` writes into the
        // current schema, so that schema names the lock too.
        sqlx::query("SELECT pg_advisory_xact_lock($1, hashtext(current_schema()::text))")
            .bind(GUARD_LOCK)
            .execute(&mut *self.0)
            .await
            .map_err(guard_lock_error(
                "the guard lock, held by a server setting or removing a guard on this store",
            ))?;
        for (waits_for, sql) in crate::postgres::guard_sql(kind, name, on) {
            sqlx::query(AssertSqlSafe(sql))
                .execute(&mut *self.0)
                .await
                .map_err(guard_lock_error(waits_for))?;
        }
        sqlx::query("SELECT set_config('lock_timeout', $1, true)")
            .bind(before)
            .execute(&mut *self.0)
            .await
            .map_err(storage)?;
        Ok(())
    }

    async fn commit(self: Box<Self>) -> Result<()> {
        self.0.commit().await.map_err(storage)
    }
}
