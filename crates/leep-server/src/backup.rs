//! Backup, restore and backup verification (ADR 0026).
//!
//! A backup directory holds one shared pool of blobs and any number of
//! snapshots:
//!
//! ```text
//! <out>/blobs/<2 hex>/<62 hex>          every blob any snapshot needs (loose)
//! <out>/blobs/packs/<id>.pack, .idx     packs copied whole from a packed source
//! <out>/snapshots/<UTC stamp>/meta.db   metadata as of one instant
//! <out>/snapshots/<UTC stamp>/manifest.json   written last: the snapshot exists
//! ```
//!
//! The metadata is read first, in one transaction. Blobs are copied second,
//! so every blob the snapshot references was already stored when the snapshot
//! was taken and is still there (a blob that a stored changeset references is
//! never deleted: ADR 0012). The closure check then proves it for this run by
//! walking every changeset of the snapshot against the copied blobs, and a
//! snapshot is sealed with its result.
//!
//! The pool only grows. Nothing the source deletes is deleted or hidden in
//! it (the source's pack tombstones are not copied), because since the
//! changeset sweep (ADR 0059) an older snapshot can name an object the
//! source no longer has. A pool pack the source merged away goes once its
//! objects are in other pool packs; those only it holds are first copied
//! into a pool pack of their own (ADR 0107), so repacks that drop deleted
//! objects do not keep whole old packs in the pool.

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Instant;

use async_trait::async_trait;
use leep_core::{BlobStore, Error, Result};
use leep_derive::integrity::{self, Problem, Progress, VerifyOptions};
use leep_derive::Repo;
use leep_meta::snapshot::{self, SnapshotInfo};
use leep_meta::SchemaMode;
use leep_store::sync::{
    copy_named, sync_blobs, sync_packs, PackSyncMode, PackSyncReport, SyncOptions, SyncReport,
};
use leep_store::PackFiles;
use serde::{Deserialize, Serialize};

/// Manifest layout version. A reader refuses a larger one.
pub const MANIFEST_FORMAT: u32 = 1;
pub const MANIFEST_FILE: &str = "manifest.json";
pub const META_FILE: &str = "meta.db";
pub const SNAPSHOTS_DIR: &str = "snapshots";
pub const BLOBS_DIR: &str = "blobs";

fn storage(e: impl std::fmt::Display) -> Error {
    Error::Storage(e.to_string())
}

/// What a snapshot holds, recorded when it is sealed.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Manifest {
    pub format: u32,
    pub leep_version: String,
    /// Directory name, a UTC timestamp.
    pub name: String,
    /// Unix seconds when the snapshot was sealed.
    pub created_at: i64,
    /// Unix seconds of the metadata read transaction.
    pub snapshot_taken_at: i64,
    /// `sqlite` or `postgres`: what the metadata came from.
    pub source_backend: String,
    /// Metadata schema version (ADR 0023).
    pub schema_version: u64,
    pub meta_file: String,
    /// BLAKE3 of `meta.db`, checked before a restore reads it.
    pub meta_blake3: String,
    pub meta_bytes: u64,
    pub counts: Counts,
    pub ref_log_last_seq: u64,
    /// Ref tips at the snapshot instant.
    pub refs: BTreeMap<String, String>,
    pub blobs: BlobSection,
    pub check: CheckSection,
    pub elapsed_secs: f64,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Counts {
    pub changesets: u64,
    pub refs: u64,
    pub derived: u64,
    pub ref_log: u64,
}

#[derive(Debug, Clone, PartialEq, Default, Serialize, Deserialize)]
pub struct BlobSection {
    /// False for `--no-blobs`: blobs are protected some other way.
    pub included: bool,
    /// Where the blobs were copied, as given (a path or URL).
    #[serde(default)]
    pub location: String,
    #[serde(default)]
    pub listed: u64,
    #[serde(default)]
    pub already_present: u64,
    #[serde(default)]
    pub copied: u64,
    #[serde(default)]
    pub bytes_copied: u64,
    #[serde(default)]
    pub replaced: u64,
    /// Deleted by GC between listing and reading; unreferenced by definition.
    #[serde(default)]
    pub vanished: u64,
    /// Held by earlier snapshots or deleted from the source since.
    #[serde(default)]
    pub only_in_backup: u64,
    #[serde(default)]
    pub corrupt: Vec<String>,
    /// Packs copied whole (ADR 0039); zero when either side keeps none.
    #[serde(default)]
    pub packs_listed: u64,
    #[serde(default)]
    pub packs_already_present: u64,
    #[serde(default)]
    pub packs_copied: u64,
    #[serde(default)]
    pub pack_bytes_copied: u64,
    /// Pool packs a source repack merged away, deleted because other pool
    /// packs hold all they held.
    #[serde(default)]
    pub packs_pruned: u64,
    /// Always 0 since issue #155: the pool keeps objects the source deleted,
    /// because older snapshots may need them. Kept for older manifests.
    #[serde(default)]
    pub tombstones_copied: u64,
    #[serde(default)]
    pub corrupt_packs: Vec<String>,
    /// Live derived and GC mark segment blobs the metadata snapshot names,
    /// copied right after it, before the listing copy: GC may collect a
    /// segment a later merge retired before a long listing reaches it.
    #[serde(default)]
    pub segments_named: u64,
    #[serde(default)]
    pub segments_copied: u64,
    /// Named segments already gone from the source when copied.
    #[serde(default)]
    pub segments_vanished: u64,
}

#[derive(Debug, Clone, PartialEq, Default, Serialize, Deserialize)]
pub struct CheckSection {
    /// `closure`, `closure+rehash` or `skipped`.
    pub mode: String,
    /// The closure check found nothing wrong (false when it was skipped).
    pub ok: bool,
    #[serde(default)]
    pub changesets: u64,
    #[serde(default)]
    pub tree_nodes: u64,
    #[serde(default)]
    pub blobs_checked: u64,
    #[serde(default)]
    pub blobs_rehashed: u64,
    #[serde(default)]
    pub problems: u64,
    /// Blobs the check needed that the blob copy lacked, if the check ran
    /// against it.
    #[serde(default)]
    pub first_problems: Vec<String>,
}

/// Points in `backup` that tests (and only tests) hook into.
#[async_trait]
pub trait Hooks: Send + Sync {
    /// The metadata snapshot is written; blobs are not copied yet. Anything
    /// that happens here is what happens "between the two halves" of a backup.
    async fn after_meta_snapshot(&self, _info: &SnapshotInfo) {}
    /// The live segments the snapshot names are copied; the listing copy
    /// has not started.
    async fn after_segments_copied(&self) {}
}

pub struct NoHooks;

impl Hooks for NoHooks {}

pub struct BackupOptions {
    pub meta_url: String,
    pub source_blobs: Arc<dyn BlobStore>,
    /// The source's pack files, copied whole when the destination has a
    /// place for them too.
    pub source_packs: Option<Arc<dyn PackFiles>>,
    pub out: PathBuf,
    /// Where blobs go; `None` for `--no-blobs`.
    pub dest_blobs: Option<Arc<dyn BlobStore>>,
    pub dest_packs: Option<Arc<dyn PackFiles>>,
    pub dest_blobs_location: String,
    /// Run the closure check (against the copied blobs, or the source's when
    /// there are none).
    pub check: bool,
    /// The check also re-hashes every reachable blob.
    pub rehash: bool,
    pub concurrency: usize,
    pub max_problems: usize,
    /// Snapshot directory name; default the current UTC time.
    pub name: Option<String>,
}

pub struct BackupOutcome {
    pub manifest: Manifest,
    pub snapshot_dir: PathBuf,
    pub problems: Vec<Problem>,
    pub problems_total: u64,
}

impl BackupOutcome {
    /// Sealed and the closure check found nothing.
    pub fn ok(&self) -> bool {
        self.manifest.check.ok
    }
}

/// `YYYYMMDDTHHMMSSZ` for unix seconds.
pub fn utc_stamp(secs: i64) -> String {
    let days = secs.div_euclid(86_400);
    let rem = secs.rem_euclid(86_400);
    // Civil date from days since 1970-01-01 (Howard Hinnant's algorithm).
    let z = days + 719_468;
    let era = z.div_euclid(146_097);
    let doe = z.rem_euclid(146_097);
    let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let day = doy - (153 * mp + 2) / 5 + 1;
    let month = if mp < 10 { mp + 3 } else { mp - 9 };
    let year = yoe + era * 400 + i64::from(month <= 2);
    format!(
        "{year:04}{month:02}{day:02}T{:02}{:02}{:02}Z",
        rem / 3600,
        rem % 3600 / 60,
        rem % 60
    )
}

fn backend_of(meta_url: &str) -> &'static str {
    if meta_url.starts_with("sqlite:") {
        "sqlite"
    } else {
        "postgres"
    }
}

/// Fail early, and without creating anything, when the source is not there:
/// a mistyped path must not "back up" a fresh empty database.
pub fn check_source_exists(meta: &str, blobs: &str) -> Result<()> {
    if let Some(rest) = meta.strip_prefix("sqlite:") {
        let path = rest.trim_start_matches("//");
        let path = path.split('?').next().unwrap_or(path);
        let path = percent_decode(path);
        if path != ":memory:" && !path.is_empty() && !Path::new(&path).exists() {
            return Err(Error::Invalid(format!(
                "metadata database {path} does not exist (backup never creates one)"
            )));
        }
    } else if meta.starts_with("mem://") {
        return Err(Error::Invalid(
            "a mem:// store lives in one process, so there is nothing to back up".into(),
        ));
    }
    if let Some(dir) = blobs.strip_prefix("file://") {
        if !Path::new(dir).is_dir() {
            return Err(Error::Invalid(format!(
                "blob directory {dir} does not exist (backup never creates one)"
            )));
        }
    } else if blobs.starts_with("mem://") {
        return Err(Error::Invalid(
            "a mem:// store lives in one process, so there is nothing to back up".into(),
        ));
    }
    Ok(())
}

fn percent_decode(s: &str) -> String {
    let b = s.as_bytes();
    let mut out = Vec::with_capacity(b.len());
    let mut i = 0;
    while i < b.len() {
        if b[i] == b'%' && i + 2 < b.len() {
            if let Ok(v) = u8::from_str_radix(&s[i + 1..i + 3], 16) {
                out.push(v);
                i += 3;
                continue;
            }
        }
        out.push(b[i]);
        i += 1;
    }
    String::from_utf8_lossy(&out).into_owned()
}

fn blake3_file(path: &Path) -> Result<(String, u64)> {
    use std::io::Read;
    let mut f = std::fs::File::open(path).map_err(storage)?;
    let mut h = blake3::Hasher::new();
    let mut buf = vec![0u8; 1 << 20];
    let mut n = 0u64;
    loop {
        let k = f.read(&mut buf).map_err(storage)?;
        if k == 0 {
            break;
        }
        h.update(&buf[..k]);
        n += k as u64;
    }
    Ok((h.finalize().to_hex().to_string(), n))
}

fn write_atomically(path: &Path, bytes: &[u8]) -> Result<()> {
    use std::io::Write;
    let mut tmp = path.as_os_str().to_owned();
    tmp.push(".tmp");
    let tmp = PathBuf::from(tmp);
    let mut f = std::fs::File::create(&tmp).map_err(storage)?;
    f.write_all(bytes).map_err(storage)?;
    f.sync_all().map_err(storage)?;
    drop(f);
    std::fs::rename(&tmp, path).map_err(storage)?;
    if let Some(dir) = path.parent() {
        leep_core::fsync::sync_dir(dir).map_err(storage)?;
    }
    Ok(())
}

/// Fail when `path` could not be written: its directory is missing or
/// refuses a new file. A backup asks before it starts, so a wrong metrics
/// path costs nothing.
pub fn check_metrics_path(path: &Path) -> std::io::Result<()> {
    let mut probe = path.as_os_str().to_owned();
    probe.push(format!(".probe-{}", std::process::id()));
    std::fs::File::create(&probe)?;
    std::fs::remove_file(&probe)
}

/// Walk every changeset in the snapshot at `meta_file` and check that its
/// trees and blobs exist in `blobs`: the property a restore needs. Derived
/// rows are not recomputed; `leep-server verify` does that on the restored
/// store.
pub async fn closure_check(
    meta_file: &Path,
    blobs: Arc<dyn BlobStore>,
    rehash: bool,
    max_problems: usize,
    progress: &dyn Progress,
) -> Result<integrity::VerifyReport> {
    let snap = snapshot::open_snapshot_store(meta_file).await?;
    let repo = Repo::new(blobs, snap.meta());
    let opts = VerifyOptions {
        full: true,
        rehash,
        derived: Vec::new(),
        max_problems,
        ..VerifyOptions::default()
    };
    let checked = async {
        let mut report = integrity::verify(&repo, &opts, progress).await?;
        check_named_segments(snap.url(), &repo, max_problems, &mut report).await?;
        Ok(report)
    }
    .await;
    // Closed before the copy is removed, after an error too: on Windows an
    // open file keeps the copy, a whole copy of the metadata.
    drop(repo);
    snap.close().await;
    checked
}

/// The live segments the snapshot's manifests name are in the copy. A
/// missing derived segment of a family whose store feature is recorded is
/// a problem: rows may have been retired, so it may hold the only copy of
/// them, and a restore would derive them all again (from the root for
/// the changeset families). Otherwise, and for GC mark segments, a note.
async fn check_named_segments(
    url: &str,
    repo: &Repo,
    max_problems: usize,
    report: &mut integrity::VerifyReport,
) -> Result<()> {
    let named = leep_derive::derived_segments::named_segments(&**repo.row_meta()).await?;
    for (family, feature, hashes) in &named.derived {
        let mut missing = Vec::new();
        for h in hashes {
            if !repo.blobs().contains(h).await? {
                missing.push(*h);
            }
        }
        if missing.is_empty() {
            continue;
        }
        if leep_meta::features::has_store_feature(url, SchemaMode::RequireCurrent, feature).await? {
            for h in missing {
                report.problems_total += 1;
                if report.problems.len() < max_problems {
                    report.problems.push(
                        Problem::new(
                            "derived",
                            "missing_derived_segment",
                            format!(
                                "a live segment blob of derived segment family {family} is not \
                                 in the copy; the store feature {feature} is recorded, so it \
                                 may hold the only copy of retired rows, which a restore would \
                                 derive again"
                            ),
                        )
                        .kind(leep_derive::derived_segments::MANIFEST_KIND)
                        .key(&h),
                    );
                }
            }
        } else {
            report.notes.push(format!(
                "{} live segment blob(s) of derived segment family {family} are not in the \
                 copy; every row is still stored, so they seal again",
                missing.len()
            ));
        }
    }
    let mut gone = 0;
    for h in &named.gc_marks {
        if !repo.blobs().contains(h).await? {
            gone += 1;
        }
    }
    if gone > 0 {
        report.notes.push(format!(
            "{gone} live GC mark segment(s) are not in the copy; the first gc after a restore \
             walks every changeset"
        ));
    }
    Ok(())
}

fn check_section(r: Option<&integrity::VerifyReport>, rehash: bool) -> CheckSection {
    match r {
        None => CheckSection {
            mode: "skipped".into(),
            ..CheckSection::default()
        },
        Some(r) => CheckSection {
            mode: if rehash { "closure+rehash" } else { "closure" }.into(),
            ok: r.ok(),
            changesets: r.stats.changesets_reachable + r.stats.changesets_other,
            tree_nodes: r.stats.tree_nodes,
            blobs_checked: r.stats.blobs_checked,
            blobs_rehashed: r.stats.blobs_rehashed,
            problems: r.problems_total,
            first_problems: r.problems.iter().take(10).map(|p| p.to_string()).collect(),
        },
    }
}

fn blob_section(location: &str, r: &SyncReport, p: Option<&PackSyncReport>) -> BlobSection {
    let p = p.cloned().unwrap_or_default();
    BlobSection {
        packs_listed: p.listed,
        packs_already_present: p.present,
        packs_copied: p.copied,
        pack_bytes_copied: p.bytes_copied,
        packs_pruned: p.pruned,
        tombstones_copied: p.tombstones_added,
        corrupt_packs: p.corrupt,
        included: true,
        location: location.to_string(),
        listed: r.listed,
        already_present: r.present,
        copied: r.copied,
        bytes_copied: r.bytes_copied,
        replaced: r.replaced,
        vanished: r.vanished,
        only_in_backup: r.only_in_destination,
        corrupt: r.corrupt.iter().map(|h| h.to_hex()).collect(),
        ..BlobSection::default()
    }
}

fn sync_options(
    concurrency: usize,
    progress: &Arc<dyn Progress>,
    what: &'static str,
) -> SyncOptions {
    let progress = progress.clone();
    SyncOptions {
        concurrency,
        progress: Some(Arc::new(move |r: &SyncReport| {
            progress.info(&format!(
                "{what}: {} blobs listed, {} copied ({} bytes), {} already there",
                r.listed, r.copied, r.bytes_copied, r.present
            ));
        })),
    }
}

/// Copy whole packs when both sides keep them, before the object copy: a
/// destination that reads packs then lists their objects as present.
async fn copy_packs(
    src: Option<&dyn PackFiles>,
    dst: Option<&dyn PackFiles>,
    mode: PackSyncMode,
    progress: &dyn Progress,
    what: &str,
) -> Result<Option<PackSyncReport>> {
    let (Some(src), Some(dst)) = (src, dst) else {
        return Ok(None);
    };
    let r = sync_packs(src, dst, mode).await?;
    if r.listed > 0 || r.pruned > 0 {
        progress.info(&format!(
            "{what}: packs: {} in the source, {} already there, {} copied ({} bytes), {} merged away and pruned, {} tombstones copied",
            r.listed, r.present, r.copied, r.bytes_copied, r.pruned, r.tombstones_added
        ));
    }
    if r.rescued_objects > 0 {
        progress.info(&format!(
            "{what}: packs: {} objects only merged-away packs held (deleted in the source) kept in {} new pool pack(s)",
            r.rescued_objects, r.rescue_packs
        ));
    }
    for id in &r.corrupt {
        progress.info(&format!(
            "{what}: WARNING: pack {id} in the source does not match its index; not copied (its objects are copied one by one if they read)"
        ));
    }
    Ok(Some(r))
}

/// Take a backup: snapshot the metadata, copy the blobs the destination
/// lacks, check the result, and seal it with a manifest.
///
/// The manifest is written last and atomically, so a snapshot directory
/// without one is an interrupted run and is ignored (and safe to delete). A
/// run whose closure check found problems is still sealed, with the problems
/// recorded: the data is worth keeping and the operator needs to be told.
pub async fn backup(
    opts: BackupOptions,
    hooks: &dyn Hooks,
    progress: Arc<dyn Progress>,
) -> Result<BackupOutcome> {
    let started = Instant::now();
    if opts.concurrency == 0 {
        return Err(Error::Invalid("--concurrency must be at least 1".into()));
    }
    let name = opts
        .name
        .clone()
        .unwrap_or_else(|| utc_stamp(leep_core::store::unix_now()));
    if name.is_empty() || name.contains(['/', '\\']) || name.starts_with('.') {
        return Err(Error::Invalid(format!("bad snapshot name {name:?}")));
    }
    let snapshot_dir = opts.out.join(SNAPSHOTS_DIR).join(&name);
    if snapshot_dir.exists() {
        return Err(Error::Invalid(format!(
            "{} already exists; wait a second or pass --name",
            snapshot_dir.display()
        )));
    }
    std::fs::create_dir_all(&snapshot_dir).map_err(storage)?;
    let meta_path = snapshot_dir.join(META_FILE);

    // 1. Metadata first. Its instant is the backup's point in time.
    progress.info("backup: reading a consistent metadata snapshot");
    let info = snapshot::export_snapshot(&opts.meta_url, &meta_path).await?;
    progress.info(&format!(
        "backup: metadata at schema v{}: {} changesets, {} refs, {} derived rows, {} ref log entries",
        info.schema_version,
        info.changesets,
        info.refs.len(),
        info.derived,
        info.ref_log
    ));
    hooks.after_meta_snapshot(&info).await;

    // 2. Blobs second: everything the snapshot references is already stored.
    // The live segments its manifests name first: they are referenced by a
    // row, not a changeset, and blob GC may collect one a later merge
    // retired while a long listing copy is still on its way to it.
    let segments = match &opts.dest_blobs {
        Some(dest) => {
            let snap = snapshot::open_snapshot_store(&meta_path).await?;
            let named = leep_derive::derived_segments::named_segments(&*snap.meta()).await;
            // Closed before the copy is removed, as in `closure_check`.
            snap.close().await;
            let named = named?;
            let r =
                copy_named(&*opts.source_blobs, &**dest, &named.all(), opts.concurrency).await?;
            progress.info(&format!(
                "backup: segments the snapshot names: {}, {} already in the backup, {} copied, {} \
                 already gone",
                named.len(),
                r.present,
                r.copied,
                r.vanished
            ));
            if r.vanished > 0 {
                progress.info(&format!(
                    "backup: WARNING: {} segment blob(s) the snapshot names were already gone \
                     from the source; the check says whether the snapshot needs them",
                    r.vanished
                ));
            }
            for h in &r.corrupt {
                progress.info(&format!(
                    "backup: WARNING: segment blob {h} in the source does not hash to its name; \
                     not copied"
                ));
            }
            Some((named.len() as u64, r))
        }
        None => None,
    };
    hooks.after_segments_copied().await;
    let blobs = match &opts.dest_blobs {
        Some(dest) => {
            let packs = copy_packs(
                opts.source_packs.as_deref(),
                opts.dest_packs.as_deref(),
                PackSyncMode::Pool,
                &*progress,
                "backup",
            )
            .await?;
            progress.info("backup: copying blobs the backup lacks");
            let r = sync_blobs(
                &*opts.source_blobs,
                &**dest,
                &sync_options(opts.concurrency, &progress, "backup"),
            )
            .await?;
            progress.info(&format!(
                "backup: blobs: {} listed, {} already in the backup, {} copied ({} bytes), {} deleted by gc meanwhile",
                r.listed, r.present, r.copied, r.bytes_copied, r.vanished
            ));
            for h in &r.corrupt {
                progress.info(&format!(
                    "backup: WARNING: blob {h} in the source does not hash to its name; not copied"
                ));
            }
            let mut section = blob_section(&opts.dest_blobs_location, &r, packs.as_ref());
            if let Some((named, r)) = &segments {
                section.segments_named = *named;
                section.segments_copied = r.copied;
                section.segments_vanished = r.vanished;
            }
            section
        }
        None => BlobSection::default(),
    };

    // 3. Prove the snapshot is restorable from what was copied.
    let report = if opts.check {
        progress.info("backup: checking that every blob the snapshot references was copied");
        let against = opts
            .dest_blobs
            .clone()
            .unwrap_or_else(|| opts.source_blobs.clone());
        Some(
            closure_check(
                &meta_path,
                against,
                opts.rehash,
                opts.max_problems,
                &*progress,
            )
            .await?,
        )
    } else {
        None
    };

    let (meta_blake3, meta_bytes) = blake3_file(&meta_path)?;
    let manifest = Manifest {
        format: MANIFEST_FORMAT,
        leep_version: env!("CARGO_PKG_VERSION").to_string(),
        name,
        created_at: leep_core::store::unix_now(),
        snapshot_taken_at: info.taken_at,
        source_backend: backend_of(&opts.meta_url).to_string(),
        schema_version: info.schema_version,
        meta_file: META_FILE.to_string(),
        meta_blake3,
        meta_bytes,
        counts: Counts {
            changesets: info.changesets,
            refs: info.refs.len() as u64,
            derived: info.derived,
            ref_log: info.ref_log,
        },
        ref_log_last_seq: info.ref_log_last_seq,
        refs: info
            .refs
            .iter()
            .map(|(n, id)| (n.clone(), id.0.to_hex()))
            .collect(),
        blobs,
        check: check_section(report.as_ref(), opts.rehash),
        elapsed_secs: started.elapsed().as_secs_f64(),
    };
    let json = serde_json::to_vec_pretty(&manifest).map_err(storage)?;
    write_atomically(&snapshot_dir.join(MANIFEST_FILE), &json)?;
    let (problems, problems_total) = report
        .map(|r| (r.problems, r.problems_total))
        .unwrap_or_default();
    Ok(BackupOutcome {
        manifest,
        snapshot_dir,
        problems,
        problems_total,
    })
}

/// Find a sealed snapshot. `from` is a backup directory (the newest sealed
/// snapshot, or `name`) or one snapshot directory.
///
/// The newest is the one whose manifest records the latest snapshot time,
/// the name breaking ties: `--name` takes any name, so the names need not
/// sort by time (`pre-upgrade` sorts after every stamp). A manifest that
/// cannot be read leaves the order unknown, so it is named and only an
/// explicit `name` goes on.
pub fn find_snapshot(from: &Path, name: Option<&str>) -> Result<(PathBuf, Manifest)> {
    let direct = from.join(MANIFEST_FILE);
    let dir = if direct.is_file() {
        if name.is_some_and(|n| from.file_name().is_none_or(|f| f != n)) {
            return Err(Error::Invalid(format!(
                "{} is a snapshot directory; --snapshot only applies to a backup directory",
                from.display()
            )));
        }
        from.to_path_buf()
    } else {
        let snaps = from.join(SNAPSHOTS_DIR);
        let rd = std::fs::read_dir(&snaps).map_err(|e| not_a_backup_dir(from, &snaps, &e))?;
        let sealed = sealed_snapshots(&snaps, rd);
        match name {
            Some(n) if sealed.iter().any(|s| s.name == n) => snaps.join(n),
            Some(n) => {
                let mut names: Vec<&str> = sealed.iter().map(|s| s.name.as_str()).collect();
                names.sort_unstable();
                return Err(Error::NotFound(format!(
                    "no sealed snapshot {n:?} in {}; sealed: {}",
                    snaps.display(),
                    if names.is_empty() {
                        "none".to_string()
                    } else {
                        names.join(", ")
                    }
                )));
            }
            None => {
                let (good, damaged) = newest_first(sealed);
                if !damaged.is_empty() {
                    return Err(Error::Invalid(unreadable_manifests(
                        &snaps, &good, &damaged,
                    )));
                }
                let Some((newest, _)) = good.into_iter().next() else {
                    return Err(Error::NotFound(format!(
                        "no sealed snapshot in {}",
                        snaps.display()
                    )));
                };
                snaps.join(newest)
            }
        }
    };
    let manifest = read_manifest(&dir).map_err(Error::Invalid)?;
    if manifest.format > MANIFEST_FORMAT {
        return Err(Error::Invalid(format!(
            "{} has manifest format {}, newer than this server understands ({MANIFEST_FORMAT}); \
             upgrade leep-server",
            dir.display(),
            manifest.format
        )));
    }
    Ok((dir, manifest))
}

/// Which snapshot `find_snapshot` gave and when it was taken, for the log:
/// a restore of the wrong recovery point must be visible before it runs.
fn chosen(dir: &Path, m: &Manifest, named: bool) -> String {
    let name = dir
        .file_name()
        .map_or_else(|| m.name.clone(), |n| n.to_string_lossy().into_owned());
    let taken = utc_stamp(m.snapshot_taken_at);
    if named {
        format!("snapshot {name} (taken {taken})")
    } else {
        format!("snapshot {name}, the newest by the time its manifest records (taken {taken})")
    }
}

/// A snapshot directory with a manifest, and what reading the manifest gave.
struct Sealed {
    name: String,
    manifest: std::result::Result<Manifest, String>,
}

/// The sealed snapshots among the entries of `snaps`: those with a manifest
/// file. A directory without one is an interrupted run.
fn sealed_snapshots(snaps: &Path, rd: std::fs::ReadDir) -> Vec<Sealed> {
    rd.flatten()
        .filter(|e| e.path().join(MANIFEST_FILE).is_file())
        .filter_map(|e| e.file_name().into_string().ok())
        .map(|name| {
            let manifest = read_manifest(&snaps.join(&name));
            Sealed { name, manifest }
        })
        .collect()
}

fn read_manifest(dir: &Path) -> std::result::Result<Manifest, String> {
    let path = dir.join(MANIFEST_FILE);
    let text = std::fs::read_to_string(&path)
        .map_err(|e| format!("cannot read {}: {e}", path.display()))?;
    serde_json::from_str(&text).map_err(|e| format!("bad manifest in {}: {e}", dir.display()))
}

/// Snapshot names with their manifests.
type Readable = Vec<(String, Manifest)>;
/// Snapshot names with why their manifests cannot be read.
type Unreadable = Vec<(String, String)>;

/// The readable snapshots newest first (by recorded snapshot time, then
/// name), and the unreadable ones with why, by name.
fn newest_first(sealed: Vec<Sealed>) -> (Readable, Unreadable) {
    let (mut good, mut damaged) = (Vec::new(), Vec::new());
    for s in sealed {
        match s.manifest {
            Ok(m) => good.push((s.name, m)),
            Err(why) => damaged.push((s.name, why)),
        }
    }
    good.sort_by(|a, b| (b.1.snapshot_taken_at, &b.0).cmp(&(a.1.snapshot_taken_at, &a.0)));
    damaged.sort();
    (good, damaged)
}

fn unreadable_manifests(
    snaps: &Path,
    good: &[(String, Manifest)],
    damaged: &[(String, String)],
) -> String {
    let bad: Vec<String> = damaged
        .iter()
        .map(|(n, why)| format!("{n} ({why})"))
        .collect();
    let readable = match good.first() {
        Some((n, m)) => format!(
            "; the newest readable one is {n}, taken {}",
            utc_stamp(m.snapshot_taken_at)
        ),
        None => String::new(),
    };
    format!(
        "{} holds snapshot manifest{} that cannot be read, so which snapshot is newest is not \
         known: {}{readable}. Pass --snapshot with the one to use",
        snaps.display(),
        if damaged.len() == 1 { "" } else { "s" },
        bad.join(", "),
    )
}

/// How many backup runs the "not a backup directory" error names.
const RUNS_LISTED: usize = 5;

/// The error for a `--from` without `snapshots/`. `backup --out
/// /backup/<stamp>` run nightly leaves one backup directory per run under
/// `/backup`, and that root is the natural thing to pass; name the runs found
/// there and suggest the newest rather than pick one, since which run to
/// restore is the operator's call.
fn not_a_backup_dir(from: &Path, snaps: &Path, e: &std::io::Error) -> Error {
    let runs = backup_runs_under(from);
    let Some(first) = runs.first() else {
        return Error::Invalid(format!(
            "{} is not a backup directory (no {}): {e}",
            from.display(),
            snaps.display()
        ));
    };
    // A run is named by its folder; its newest snapshot is shown only when
    // that name says something the folder's does not.
    let shown: Vec<String> = runs
        .iter()
        .take(RUNS_LISTED)
        .map(|r| {
            let dir = &r.dir;
            let unreadable = match r.unreadable {
                0 => String::new(),
                1 => "1 unreadable manifest".into(),
                n => format!("{n} unreadable manifests"),
            };
            match (&r.newest, unreadable.is_empty()) {
                (Some((_, s)), true) if s == dir => dir.clone(),
                (Some((_, s)), true) => format!("{dir} (newest snapshot {s})"),
                (Some((_, s)), false) => format!("{dir} (newest snapshot {s}, {unreadable})"),
                (None, true) => format!("{dir} (no sealed snapshot)"),
                (None, false) => format!("{dir} ({unreadable})"),
            }
        })
        .collect();
    let more = match runs.len().saturating_sub(RUNS_LISTED) {
        0 => String::new(),
        n => format!(" and {n} more"),
    };
    let hint = match first.newest {
        Some(_) => format!(
            "; pass --from {} for the newest",
            from.join(&first.dir).display()
        ),
        None => String::new(),
    };
    Error::Invalid(format!(
        "{} is not a backup directory (no {}) but holds {} backup run{}, newest first: {}{more}{hint}",
        from.display(),
        snaps.display(),
        runs.len(),
        if runs.len() == 1 { "" } else { "s" },
        shown.join(", "),
    ))
}

/// A backup run under a root of runs: its folder name, its newest readable
/// snapshot with that snapshot's recorded time, and how many of its
/// manifests cannot be read.
struct Run {
    dir: String,
    newest: Option<(i64, String)>,
    unreadable: usize,
}

/// Child directories of `from` that are backup directories (hold
/// `snapshots/`), newest first, in the order `find_snapshot` picks the
/// newest snapshot by: each run's newest readable snapshot's recorded time,
/// then that snapshot's name, then the run folder's name, which the operator
/// chose. Runs with no readable sealed snapshot go last.
fn backup_runs_under(from: &Path) -> Vec<Run> {
    let Ok(rd) = std::fs::read_dir(from) else {
        return Vec::new();
    };
    let mut runs: Vec<Run> = rd
        .flatten()
        .filter_map(|e| {
            let dir = e.file_name().into_string().ok()?;
            let snaps = e.path().join(SNAPSHOTS_DIR);
            let rd = std::fs::read_dir(&snaps).ok()?;
            let (good, damaged) = newest_first(sealed_snapshots(&snaps, rd));
            let newest = good
                .into_iter()
                .next()
                .map(|(n, m)| (m.snapshot_taken_at, n));
            Some(Run {
                dir,
                newest,
                unreadable: damaged.len(),
            })
        })
        .collect();
    // `None` sorts below any `Some`, so reversing puts sealed runs first.
    runs.sort_by(|a, b| (&b.newest, &b.dir).cmp(&(&a.newest, &a.dir)));
    runs
}

/// What a snapshot's manifest and file must satisfy before anything reads it.
async fn check_snapshot_file(dir: &Path, m: &Manifest) -> Result<PathBuf> {
    let latest = snapshot::latest_schema_version();
    let newer = |v: u64| {
        Error::Invalid(format!(
            "this backup has metadata schema v{v}, newer than this server (v{latest}); \
             restore it with a newer leep-server (ADR 0023)"
        ))
    };
    if m.schema_version > latest {
        return Err(newer(m.schema_version));
    }
    let file = dir.join(&m.meta_file);
    let (digest, bytes) = blake3_file(&file)
        .map_err(|e| Error::Invalid(format!("cannot read {}: {e}", file.display())))?;
    if digest != m.meta_blake3 || bytes != m.meta_bytes {
        return Err(Error::Invalid(format!(
            "{} does not match its manifest (BLAKE3 {digest}, {bytes} bytes; expected {}, {} \
             bytes): the file was damaged or replaced after the backup",
            file.display(),
            m.meta_blake3,
            m.meta_bytes
        )));
    }
    // The manifest is trusted for nothing the file can say itself.
    let actual = snapshot::snapshot_schema_version(&file).await?;
    if actual > latest {
        return Err(newer(actual));
    }
    if actual != m.schema_version {
        return Err(Error::Invalid(format!(
            "{} is at schema v{actual} but its manifest says v{}",
            file.display(),
            m.schema_version
        )));
    }
    Ok(file)
}

/// Where a snapshot's blobs are when the backup directory holds them.
pub fn pool_dir(snapshot_dir: &Path) -> PathBuf {
    // <out>/snapshots/<name> -> <out>/blobs
    snapshot_dir
        .parent()
        .and_then(Path::parent)
        .map_or_else(|| PathBuf::from(BLOBS_DIR), |p| p.join(BLOBS_DIR))
}

/// A passed `backup-verify`, kept beside the manifest (which is sealed and
/// never rewritten), so `restore` accepts a snapshot whose own check was
/// skipped or failed.
pub const VERIFIED_FILE: &str = "verified.json";
pub const VERIFIED_FORMAT: u32 = 1;
/// Far more than a record takes.
const VERIFIED_MAX_BYTES: u64 = 64 << 10;
/// [`Verified::blobs_location`] of the backup's own pool, wherever the
/// backup directory is copied to.
pub const POOL_LOCATION: &str = "pool";

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Verified {
    pub format: u32,
    pub leep_version: String,
    /// Unix seconds when the check passed.
    pub verified_at: i64,
    /// The metadata file that was checked; a record of another is ignored.
    pub meta_blake3: String,
    /// The blobs it was checked against: proof for these only.
    pub blobs_location: String,
    pub rehash: bool,
}

/// How a blob store URL is named in [`Verified`].
pub fn blobs_location(snapshot_dir: &Path, url: &str) -> String {
    let url = url.trim_end_matches('/');
    if url == format!("file://{}", pool_dir(snapshot_dir).display()) {
        POOL_LOCATION.into()
    } else {
        url.into()
    }
}

/// The record of a passed `backup-verify` of exactly this snapshot, if one
/// is readable. Anything else counts as none: `restore` then asks for one.
fn read_verified(dir: &Path, m: &Manifest) -> Option<Verified> {
    use std::io::Read;
    let file = std::fs::File::open(dir.join(VERIFIED_FILE)).ok()?;
    let mut text = String::new();
    file.take(VERIFIED_MAX_BYTES + 1)
        .read_to_string(&mut text)
        .ok()?;
    if text.len() as u64 > VERIFIED_MAX_BYTES {
        return None;
    }
    let v: Verified = serde_json::from_str(&text).ok()?;
    (v.format == VERIFIED_FORMAT && v.meta_blake3 == m.meta_blake3).then_some(v)
}

/// Remove the record of an earlier pass, if there is one.
fn withdraw_verified(dir: &Path) -> Result<()> {
    let path = dir.join(VERIFIED_FILE);
    match std::fs::remove_file(&path) {
        Ok(()) => leep_core::fsync::sync_dir(dir).map_err(storage),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(()),
        Err(e) => Err(Error::Storage(format!(
            "cannot remove the earlier pass recorded in {}: {e}. Nothing was checked: `restore` \
             would go on accepting the snapshot by that record if this check failed",
            path.display()
        ))),
    }
}

pub struct VerifyBackupOptions {
    pub from: PathBuf,
    pub snapshot: Option<String>,
    /// Blobs to check against, normally the backup's pool.
    pub blobs: Arc<dyn BlobStore>,
    /// Their name in the record ([`blobs_location`]).
    pub blobs_location: String,
    pub rehash: bool,
    pub max_problems: usize,
}

pub struct VerifyBackupOutcome {
    pub manifest: Manifest,
    pub report: integrity::VerifyReport,
    /// Why a pass could not be recorded (a read-only medium, say). The
    /// backup is good all the same.
    pub not_recorded: Option<String>,
}

/// Check a sealed snapshot without restoring it: the metadata file matches
/// its manifest and every blob it references is in `blobs` (and, with
/// `rehash`, holds the right bytes). A pass is recorded for `restore`. The
/// record of an earlier one goes before the check starts, so neither a
/// failure nor a run that is killed leaves it standing.
pub async fn verify_backup(
    opts: VerifyBackupOptions,
    progress: &dyn Progress,
) -> Result<VerifyBackupOutcome> {
    let (dir, manifest) = find_snapshot(&opts.from, opts.snapshot.as_deref())?;
    progress.info(&format!(
        "backup-verify: {}",
        chosen(&dir, &manifest, opts.snapshot.is_some())
    ));
    let file = check_snapshot_file(&dir, &manifest).await?;
    withdraw_verified(&dir)?;
    let report = closure_check(&file, opts.blobs, opts.rehash, opts.max_problems, progress).await?;
    let mut not_recorded = None;
    if report.ok() {
        let v = Verified {
            format: VERIFIED_FORMAT,
            leep_version: env!("CARGO_PKG_VERSION").into(),
            verified_at: leep_core::store::unix_now(),
            meta_blake3: manifest.meta_blake3.clone(),
            blobs_location: opts.blobs_location,
            rehash: opts.rehash,
        };
        let json = serde_json::to_vec_pretty(&v).map_err(storage)?;
        not_recorded = write_atomically(&dir.join(VERIFIED_FILE), &json)
            .err()
            .map(|e| e.to_string());
    }
    Ok(VerifyBackupOutcome {
        manifest,
        report,
        not_recorded,
    })
}

pub struct RestoreOptions {
    pub from: PathBuf,
    pub snapshot: Option<String>,
    pub meta_url: String,
    /// What opening the target metadata store does about migrations.
    pub meta_mode: SchemaMode,
    pub target_blobs: Arc<dyn BlobStore>,
    pub target_packs: Option<Arc<dyn PackFiles>>,
    /// Blobs to restore from, normally the backup's pool; `None` when the
    /// backup holds none (`--no-blobs`) and the caller gave no source.
    pub source_blobs: Option<Arc<dyn BlobStore>>,
    /// Their name in a `backup-verify` record ([`blobs_location`]).
    pub source_location: String,
    /// Packs in the backup, copied whole when the target keeps packs too.
    /// A backup taken before packs were copied holds none; its objects are
    /// all loose and restore as before.
    pub source_packs: Option<Arc<dyn PackFiles>>,
    /// Allow a non-empty target: delete the metadata that is there, and
    /// accept blobs that are there.
    pub force: bool,
    /// Allow a non-empty blob store when the metadata store is empty, to
    /// continue a restore that was interrupted.
    pub resume: bool,
    /// Restore a snapshot whose closure check failed or was skipped, and
    /// that no `backup-verify` passed since, or from a pool that holds fewer
    /// objects than the snapshot found in it.
    pub accept_failed_check: bool,
    /// Run the closure check on the restored stores.
    pub check: bool,
    pub rehash: bool,
    pub concurrency: usize,
    pub max_problems: usize,
}

pub struct RestoreOutcome {
    pub manifest: Manifest,
    pub blobs: Option<SyncReport>,
    pub packs: Option<PackSyncReport>,
    pub imported: snapshot::ImportInfo,
    pub report: Option<integrity::VerifyReport>,
    pub elapsed_secs: f64,
}

/// Why `restore` refuses a snapshot nothing proves complete, and the ways on.
fn unproven(m: &Manifest, v: Option<&Verified>, source: &str) -> String {
    let why = if m.check.mode == "skipped" {
        "this snapshot's closure check was skipped (backup --no-check), so nothing shows that a \
         restore from it would verify"
            .to_string()
    } else {
        format!(
            "this snapshot's closure check failed ({} problem(s){}); a restore from it would not \
             verify",
            m.check.problems,
            m.check
                .first_problems
                .first()
                .map(|p| format!(": {p}"))
                .unwrap_or_default()
        )
    };
    let elsewhere = v.map_or_else(String::new, |v| {
        format!(
            " backup-verify passed against other blobs ({}, not {source}; the two are compared as \
             text, so run it again with the same --blobs-from as restore).",
            v.blobs_location
        )
    });
    format!(
        "{why}.{elsewhere} Run `leep-server backup-verify` with the same --from, --snapshot and \
         --blobs-from, which lets restore accept the snapshot if it passes; restore an earlier \
         snapshot; or pass --accept-failed-check"
    )
}

/// Restore a snapshot into empty stores.
///
/// Order matters for a restore that dies halfway: blobs first (idempotent,
/// whole objects only), the metadata last and in one transaction. A target
/// whose metadata is empty is therefore not a repository yet, and the same
/// command can be run again (with `--resume` if blobs are already there).
pub async fn restore(opts: RestoreOptions, progress: Arc<dyn Progress>) -> Result<RestoreOutcome> {
    let started = Instant::now();
    let (dir, manifest) = find_snapshot(&opts.from, opts.snapshot.as_deref())?;
    progress.info(&format!(
        "restore: {}, schema v{}, {} changesets, {} refs",
        chosen(&dir, &manifest, opts.snapshot.is_some()),
        manifest.schema_version,
        manifest.counts.changesets,
        manifest.counts.refs
    ));
    if !manifest.check.ok && !opts.accept_failed_check {
        match read_verified(&dir, &manifest) {
            // The record says what the blobs held then, not now, and nothing
            // before the check of the restored stores looks for a missing one.
            Some(v) if v.blobs_location == opts.source_location && !opts.check => {
                return Err(Error::Invalid(format!(
                    "this snapshot's own closure check was skipped or failed, and the \
                     backup-verify that passed at {} says nothing about blobs lost since, so \
                     --no-check would leave that unseen. Restore without --no-check, or pass \
                     --accept-failed-check too",
                    utc_stamp(v.verified_at)
                )))
            }
            Some(v) if v.blobs_location == opts.source_location => progress.info(&format!(
                "restore: this snapshot passed backup-verify at {}; the restored stores are \
                 checked again",
                utc_stamp(v.verified_at)
            )),
            other => {
                return Err(Error::Invalid(unproven(
                    &manifest,
                    other.as_ref(),
                    &opts.source_location,
                )))
            }
        }
    }
    let file = check_snapshot_file(&dir, &manifest).await?;
    if opts.concurrency == 0 {
        return Err(Error::Invalid("--concurrency must be at least 1".into()));
    }

    // Refuse before writing anything.
    let meta_empty = snapshot::destination_is_empty(&opts.meta_url, opts.meta_mode).await?;
    if !meta_empty && !opts.force {
        return Err(Error::Invalid(
            "the destination metadata store is not empty; restore into a fresh database, or \
             pass --force to delete what is there (stop every server that uses it first)"
                .into(),
        ));
    }
    let blobs_empty = opts.target_blobs.list_page(None, 1).await?.is_empty();
    if !blobs_empty && !(opts.force || (opts.resume && meta_empty)) {
        return Err(Error::Invalid(
            "the destination blob store is not empty; restore into an empty one, pass --resume \
             to continue an interrupted restore (the metadata store must still be empty), or \
             --force"
                .into(),
        ));
    }

    let src = match (&opts.source_blobs, manifest.blobs.included) {
        (Some(src), _) => src,
        (None, true) => {
            return Err(Error::Invalid(
                "no blob source given for this backup".into(),
            ))
        }
        (None, false) => {
            return Err(Error::Invalid(
                "this backup was taken with --no-blobs; pass --blobs-from with the store that \
                 holds its blobs"
                    .into(),
            ))
        }
    };
    let recorded = manifest.blobs.listed.max(manifest.blobs.packs_listed);
    if recorded > 0 && src.list_page(None, 1).await?.is_empty() {
        return Err(Error::Invalid(format!(
            "the blob source {} holds no blobs (it is empty or does not exist), but the backup \
             listed {recorded} when this snapshot was taken; nothing was restored. Pass \
             --blobs-from with the store that holds them",
            opts.source_location
        )));
    }
    let pack_report = copy_packs(
        opts.source_packs.as_deref(),
        opts.target_packs.as_deref(),
        PackSyncMode::Restore,
        &*progress,
        "restore",
    )
    .await?;
    if let Some(p) = pack_report.as_ref().filter(|p| !p.corrupt.is_empty()) {
        return Err(Error::Storage(format!(
            "{} pack(s) in the backup do not match their indexes (first: {}); the backup is damaged",
            p.corrupt.len(),
            p.corrupt[0]
        )));
    }
    let blob_report = Some(
        sync_blobs(
            &**src,
            &*opts.target_blobs,
            &sync_options(opts.concurrency, &progress, "restore"),
        )
        .await?,
    );
    if let Some(r) = &blob_report {
        progress.info(&format!(
            "restore: blobs: {} in the backup, {} already there, {} copied ({} bytes)",
            r.listed, r.present, r.copied, r.bytes_copied
        ));
        if !r.corrupt.is_empty() {
            return Err(Error::Storage(format!(
                "{} blob(s) in the backup do not hash to their names (first: {}); the backup is damaged",
                r.corrupt.len(),
                r.corrupt[0]
            )));
        }
        // The pool keeps every object it was given (#155; a pruned pack's
        // objects are in other packs), so it still holds every object this
        // snapshot found in it or copied to it.
        let held = manifest
            .blobs
            .already_present
            .saturating_add(manifest.blobs.copied);
        if opts.source_location == POOL_LOCATION && r.listed < held && !opts.accept_failed_check {
            return Err(Error::Storage(format!(
                "the backup's pool lists {} blobs, fewer than the {held} it held when this \
                 snapshot was taken, so objects were lost from it; the metadata was not loaded. \
                 Pass --blobs-from with another copy of the blobs, or --accept-failed-check to \
                 load the metadata anyway",
                r.listed
            )));
        }
    }

    progress.info("restore: loading metadata in one transaction");
    let c = &manifest.counts;
    let listed = snapshot::ImportInfo {
        changesets: c.changesets,
        refs: c.refs,
        derived: c.derived,
        ref_log: c.ref_log,
    };
    // Cannot differ with an intact file (the digest matched); a mismatch
    // means the manifest and the file disagree, and nothing is committed.
    let imported = snapshot::import_snapshot_expecting(
        &file,
        &opts.meta_url,
        opts.force,
        opts.meta_mode,
        Some(&listed),
    )
    .await?;
    progress.info(&format!(
        "restore: metadata loaded: {} changesets, {} refs, {} derived rows, {} ref log entries",
        imported.changesets, imported.refs, imported.derived, imported.ref_log
    ));

    let report = if opts.check {
        progress.info("restore: checking the restored stores");
        let meta = leep_meta::open_meta_store_with(&opts.meta_url, opts.meta_mode).await?;
        let repo = Repo::new(opts.target_blobs.clone(), meta);
        let vopts = VerifyOptions {
            full: true,
            rehash: opts.rehash,
            derived: Vec::new(),
            max_problems: opts.max_problems,
            ..VerifyOptions::default()
        };
        Some(integrity::verify(&repo, &vopts, &*progress).await?)
    } else {
        None
    };
    Ok(RestoreOutcome {
        manifest,
        blobs: blob_report,
        packs: pack_report,
        imported,
        report,
        elapsed_secs: started.elapsed().as_secs_f64(),
    })
}

/// Write the Prometheus text-file metrics `node_exporter` serves from its
/// textfile directory. A run is ok when it sealed and its check, if it ran,
/// found nothing: `--no-check` is a choice, not a failure, so it is reported
/// by `leep_backup_last_run_checked` instead (a nightly `--no-check` job would
/// otherwise alert every night). Two success times are kept, each carried
/// over from the previous file when this run does not advance it, so an alert
/// on its age fires: the last ok run, and the last run whose check ran and
/// passed (the newest snapshot `restore` accepts without
/// `--accept-failed-check`).
pub fn write_textfile_metrics(path: &Path, o: &BackupOutcome) -> Result<()> {
    let m = &o.manifest;
    let checked = m.check.mode != "skipped";
    let run_ok = !checked || o.ok();
    let old = std::fs::read_to_string(path).unwrap_or_default();
    let mut out = String::new();
    let mut gauge = |name: &str, help: &str, v: String| {
        out.push_str(&format!(
            "# HELP {name} {help}\n# TYPE {name} gauge\n{name} {v}\n"
        ));
    };
    gauge(
        "leep_backup_last_run_timestamp_seconds",
        "Unix time the last backup was sealed.",
        m.created_at.to_string(),
    );
    gauge(
        "leep_backup_last_run_ok",
        "1 when the last backup was sealed and its closure check, if it ran, found nothing wrong.",
        u8::from(run_ok).to_string(),
    );
    gauge(
        "leep_backup_last_run_checked",
        "1 when the last backup ran its closure check, 0 when it was skipped (--no-check).",
        u8::from(checked).to_string(),
    );
    gauge(
        "leep_backup_snapshot_timestamp_seconds",
        "Unix time of the metadata snapshot in the last backup (its recovery point).",
        m.snapshot_taken_at.to_string(),
    );
    gauge(
        "leep_backup_duration_seconds",
        "How long the last backup took.",
        format!("{:.1}", m.elapsed_secs),
    );
    gauge(
        "leep_backup_check_problems",
        "Problems the last backup's closure check found.",
        m.check.problems.to_string(),
    );
    gauge(
        "leep_backup_changesets",
        "Changesets in the last snapshot.",
        m.counts.changesets.to_string(),
    );
    gauge(
        "leep_backup_blobs_copied",
        "Blobs the last backup copied.",
        m.blobs.copied.to_string(),
    );
    gauge(
        "leep_backup_blob_bytes_copied",
        "Bytes of blobs the last backup copied.",
        m.blobs.bytes_copied.to_string(),
    );
    // (name, help, whether this run advances it)
    let stamps = [
        (
            "leep_backup_last_success_timestamp_seconds",
            "Unix time of the last backup that sealed with no check problems, checked or not (--no-check).",
            run_ok,
        ),
        (
            "leep_backup_last_checked_success_timestamp_seconds",
            "Unix time of the last backup whose closure check ran and passed (restore accepts it by default).",
            checked && o.ok(),
        ),
    ];
    for (name, help, advance) in stamps {
        let value = if advance {
            Some(m.created_at.to_string())
        } else {
            old.lines()
                .find_map(|l| l.strip_prefix(name)?.strip_prefix(' '))
                .map(str::to_string)
        };
        if let Some(v) = value {
            out.push_str(&format!(
                "# HELP {name} {help}\n# TYPE {name} gauge\n{name} {v}\n"
            ));
        }
    }
    write_atomically(path, out.as_bytes())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn stamps_are_utc_and_sortable() {
        assert_eq!(utc_stamp(0), "19700101T000000Z");
        assert_eq!(utc_stamp(951_782_400), "20000229T000000Z"); // leap day
        assert_eq!(utc_stamp(1_760_611_845), "20251016T105045Z");
        assert!(utc_stamp(1_000_000_000) < utc_stamp(1_000_000_001));
    }

    #[test]
    fn percent_decoding_handles_escapes_and_stray_percents() {
        assert_eq!(percent_decode("/a%20b/c%2Fd"), "/a b/c/d");
        assert_eq!(percent_decode("100%"), "100%");
        assert_eq!(percent_decode("%zz"), "%zz");
    }

    /// A manifest for `name` taken at `taken` (Unix seconds), as `backup`
    /// seals one.
    fn manifest_at(name: &str, taken: i64) -> Vec<u8> {
        let m = Manifest {
            format: MANIFEST_FORMAT,
            leep_version: "0.0.0".into(),
            name: name.into(),
            created_at: taken + 1,
            snapshot_taken_at: taken,
            source_backend: "sqlite".into(),
            schema_version: 1,
            meta_file: META_FILE.into(),
            meta_blake3: String::new(),
            meta_bytes: 0,
            counts: Counts {
                changesets: 0,
                refs: 0,
                derived: 0,
                ref_log: 0,
            },
            ref_log_last_seq: 0,
            refs: BTreeMap::new(),
            blobs: BlobSection::default(),
            check: CheckSection::default(),
            elapsed_secs: 0.0,
        };
        serde_json::to_vec(&m).unwrap()
    }

    /// Unix seconds of a `YYYYMMDDTHHMMSSZ` stamp, for manifests whose time
    /// matches their name.
    fn stamp_secs(stamp: &str) -> i64 {
        let n = |r: std::ops::Range<usize>| stamp[r].parse::<i64>().unwrap();
        let (y, mo, d) = (n(0..4), n(4..6), n(6..8));
        let (h, mi, sec) = (n(9..11), n(11..13), n(13..15));
        // Days from civil (Howard Hinnant), the inverse of `utc_stamp`.
        let y = if mo <= 2 { y - 1 } else { y };
        let era = y.div_euclid(400);
        let yoe = y - era * 400;
        let doy = (153 * (mo + if mo > 2 { -3 } else { 9 }) + 2) / 5 + d - 1;
        let doe = yoe * 365 + yoe / 4 - yoe / 100 + doy;
        let days = era * 146_097 + doe - 719_468;
        days * 86_400 + h * 3600 + mi * 60 + sec
    }

    #[test]
    fn stamp_secs_inverts_utc_stamp() {
        for t in [0, 1_700_000_000, 1_798_000_000, 951_782_400] {
            assert_eq!(stamp_secs(&utc_stamp(t)), t);
        }
    }

    fn seal_in(snaps: &Path, name: &str, taken: i64) {
        let d = snaps.join(name);
        std::fs::create_dir_all(&d).unwrap();
        std::fs::write(d.join(MANIFEST_FILE), manifest_at(name, taken)).unwrap();
    }

    /// `--name` takes any name, so the names need not sort by time: the
    /// newest is the latest recorded snapshot time, the name only breaking
    /// a tie, and the choice is said.
    #[test]
    fn the_newest_snapshot_is_the_latest_taken_not_the_last_name() {
        let out = tempfile::tempdir().unwrap();
        let snaps = out.path().join(SNAPSHOTS_DIR);
        let day = stamp_secs("20261212T020000Z");
        seal_in(&snaps, "20261211T020000Z", day - 86_400);
        seal_in(&snaps, "pre-upgrade", day - 3600);
        seal_in(&snaps, "20261212T020000Z", day);
        let (dir, m) = find_snapshot(out.path(), None).unwrap();
        assert_eq!(m.name, "20261212T020000Z");
        assert_eq!(
            chosen(&dir, &m, false),
            "snapshot 20261212T020000Z, the newest by the time its manifest records \
             (taken 20261212T020000Z)"
        );
        // Named, it is used whatever its time.
        let (dir, m) = find_snapshot(out.path(), Some("pre-upgrade")).unwrap();
        assert_eq!(
            chosen(&dir, &m, true),
            "snapshot pre-upgrade (taken 20261212T010000Z)"
        );

        // Taken later than every stamp, a named one is the newest.
        seal_in(&snaps, "after-fix", day + 60);
        assert_eq!(find_snapshot(out.path(), None).unwrap().1.name, "after-fix");
        // The same time: the name breaks the tie.
        seal_in(&snaps, "b-same", day + 60);
        assert_eq!(find_snapshot(out.path(), None).unwrap().1.name, "b-same");
    }

    /// A manifest that cannot be read leaves the newest unknown: it is named,
    /// and only an explicit --snapshot goes on.
    #[test]
    fn an_unreadable_manifest_beside_good_ones_is_named_not_skipped() {
        let out = tempfile::tempdir().unwrap();
        let snaps = out.path().join(SNAPSHOTS_DIR);
        let day = stamp_secs("20261212T020000Z");
        seal_in(&snaps, "20261211T020000Z", day - 86_400);
        seal_in(&snaps, "20261212T020000Z", day);
        let torn = snaps.join("20261213T020000Z");
        std::fs::create_dir_all(&torn).unwrap();
        std::fs::write(torn.join(MANIFEST_FILE), b"{\"format\": 1, \"na").unwrap();

        let Err(Error::Invalid(msg)) = find_snapshot(out.path(), None) else {
            panic!("an unreadable manifest must stop the default choice");
        };
        assert!(msg.contains("20261213T020000Z (bad manifest in "), "{msg}");
        assert!(
            msg.contains("the newest readable one is 20261212T020000Z, taken 20261212T020000Z"),
            "{msg}"
        );
        assert!(msg.contains("Pass --snapshot"), "{msg}");

        let (_, m) = find_snapshot(out.path(), Some("20261212T020000Z")).unwrap();
        assert_eq!(m.name, "20261212T020000Z");
        let e = find_snapshot(out.path(), Some("20261213T020000Z"))
            .unwrap_err()
            .to_string();
        assert!(e.contains("bad manifest"), "{e}");

        // Only unreadable ones: still named, not "no sealed snapshot".
        let lone = tempfile::tempdir().unwrap();
        let d = lone.path().join(SNAPSHOTS_DIR).join("x");
        std::fs::create_dir_all(&d).unwrap();
        std::fs::write(d.join(MANIFEST_FILE), b"{}").unwrap();
        let Err(Error::Invalid(msg)) = find_snapshot(lone.path(), None) else {
            panic!("refused");
        };
        assert!(
            msg.contains("x (bad manifest in ") && !msg.contains("newest readable"),
            "{msg}"
        );
    }

    /// The run hint orders runs as `find_snapshot` picks a run's newest
    /// snapshot: by recorded time, not by name.
    #[test]
    fn backup_runs_are_ordered_by_their_newest_snapshot_time() {
        let root = tempfile::tempdir().unwrap();
        let day = stamp_secs("20261212T020000Z");
        let snaps = |run: &str| root.path().join(run).join(SNAPSHOTS_DIR);
        seal_in(&snaps("a-run"), "pre-upgrade", day - 3600);
        seal_in(&snaps("b-run"), "20261212T020000Z", day);
        seal_in(&snaps("c-run"), "20261211T020000Z", day - 86_400);
        let torn = snaps("c-run").join("20261213T020000Z");
        std::fs::create_dir_all(&torn).unwrap();
        std::fs::write(torn.join(MANIFEST_FILE), b"not json").unwrap();

        let Err(Error::Invalid(msg)) = find_snapshot(root.path(), None) else {
            panic!("refused");
        };
        assert!(
            msg.contains(
                "newest first: b-run (newest snapshot 20261212T020000Z), \
                 a-run (newest snapshot pre-upgrade), \
                 c-run (newest snapshot 20261211T020000Z, 1 unreadable manifest)"
            ),
            "{msg}"
        );
        let want = format!(
            "; pass --from {} for the newest",
            root.path().join("b-run").display()
        );
        assert!(msg.ends_with(&want), "{msg}");
    }

    /// `--from` given the folder that holds one backup directory per run.
    #[test]
    fn a_root_of_backup_runs_is_refused_naming_the_newest_runs() {
        let root = tempfile::tempdir().unwrap();
        let seal = |run: &str, snap: &str| {
            seal_in(
                &root.path().join(run).join(SNAPSHOTS_DIR),
                snap,
                stamp_secs(snap),
            );
        };
        // Run folder names that sort differently from their snapshots: the
        // snapshot stamp decides which run is newest.
        seal("b-mon", "20261207T020000Z");
        seal("a-tue", "20261208T020000Z");
        seal("a-tue", "20261201T020000Z");
        seal("z-wed", "20261209T020000Z");
        seal("c-thu", "20261210T020000Z");
        seal("d-fri", "20261211T020000Z");
        seal("e-sat", "20261212T020000Z");
        // Interrupted: a snapshot without a manifest.
        std::fs::create_dir_all(root.path().join("f-sun/snapshots/20261213T020000Z")).unwrap();
        // Not backup runs.
        std::fs::create_dir_all(root.path().join("lost+found")).unwrap();
        std::fs::write(root.path().join("README"), b"x").unwrap();

        let Err(Error::Invalid(msg)) = find_snapshot(root.path(), None) else {
            panic!("a root of runs must be refused, not resolved to one run");
        };
        assert!(msg.contains("is not a backup directory"), "{msg}");
        assert!(msg.contains("holds 7 backup runs, newest first: e-sat (newest snapshot 20261212T020000Z), d-fri"), "{msg}");
        let order = ["e-sat", "d-fri", "c-thu", "z-wed", "a-tue"];
        let at: Vec<usize> = order.iter().map(|r| msg.find(r).unwrap()).collect();
        assert!(at.windows(2).all(|w| w[0] < w[1]), "{msg}");
        assert!(msg.contains(" and 2 more"), "{msg}");
        assert!(!msg.contains("b-mon") && !msg.contains("f-sun"), "{msg}");
        assert!(!msg.contains("lost+found"), "{msg}");
        let want = format!(
            "; pass --from {} for the newest",
            root.path().join("e-sat").display()
        );
        assert!(msg.ends_with(&want), "{msg}");

        // The same with --snapshot: still refused, still pointed at a run.
        assert!(matches!(
            find_snapshot(root.path(), Some("20261212T020000Z")),
            Err(Error::Invalid(m)) if m.contains("e-sat")
        ));
        // The suggested folder resolves to its newest snapshot.
        let (_, m) = find_snapshot(&root.path().join("e-sat"), None).unwrap();
        assert_eq!(m.name, "20261212T020000Z");

        // A run with only failed snapshots is listed, last, never suggested.
        let lone = tempfile::tempdir().unwrap();
        std::fs::create_dir_all(lone.path().join("only/snapshots/20261213T020000Z")).unwrap();
        let Err(Error::Invalid(msg)) = find_snapshot(lone.path(), None) else {
            panic!("refused");
        };
        assert!(
            msg.contains("1 backup run, newest first: only (no sealed snapshot)"),
            "{msg}"
        );
        assert!(!msg.contains("--from"), "{msg}");

        // `backup --out /backup/<stamp> --name <stamp>`: the stamp once.
        let s = "20261214T020000Z";
        seal_in(&lone.path().join(s).join(SNAPSHOTS_DIR), s, stamp_secs(s));
        let Err(Error::Invalid(msg)) = find_snapshot(lone.path(), None) else {
            panic!("refused");
        };
        let want = format!(
            "holds 2 backup runs, newest first: {s}, only (no sealed snapshot); \
             pass --from {} for the newest",
            lone.path().join(s).display()
        );
        assert!(msg.ends_with(&want), "{msg}");

        // A folder with no runs keeps the plain error.
        let empty = tempfile::tempdir().unwrap();
        let Err(Error::Invalid(msg)) = find_snapshot(empty.path(), None) else {
            panic!("refused");
        };
        assert!(!msg.contains("backup run"), "{msg}");
    }
}
