//! `leep-server backup`, `restore` and `backup-verify` (ADR 0026): the command
//! line over `leep_server::backup`. Like `verify` they open the stores
//! directly and print progress on stderr and the report on stdout.
//!
//! Exit codes: 0 done and clean, 1 done but the check found problems (a
//! backup is still sealed; a restore is still loaded), 2 could not run.

use std::path::PathBuf;
use std::sync::Arc;

use anyhow::Context;
use clap::Args;
use leep_core::outln;
use leep_derive::integrity::{Problem, Progress, VerifyReport};
use leep_server::backup::{
    self, BackupOptions, BackupOutcome, Manifest, NoHooks, RestoreOptions, VerifyBackupOptions,
};
use serde::Serialize;

pub const EXIT_CLEAN: i32 = 0;
pub const EXIT_PROBLEMS: i32 = 1;
pub const EXIT_COULD_NOT_RUN: i32 = 2;
/// The snapshot is sealed and good; only the metrics file was not written.
pub const EXIT_METRICS_NOT_WRITTEN: i32 = 3;

#[derive(Args)]
pub struct BackupArgs {
    /// Backup directory. Holds `blobs/` (shared by every snapshot, grown
    /// incrementally) and `snapshots/<UTC time>/` (one per run). Created if
    /// missing. Uses --meta and --blobs as the source.
    #[arg(long, value_name = "DIR")]
    out: PathBuf,
    /// Copy blobs to this store instead of `<out>/blobs` (a directory,
    /// `file://` or `s3://` URL). Keep it the same for every run: only blobs
    /// it lacks are copied.
    #[arg(long, value_name = "URL", conflicts_with = "no_blobs")]
    blobs_to: Option<String>,
    /// Back up metadata only; the blobs are protected some other way (bucket
    /// replication or versioning, `aws s3 sync`). Run `backup-verify` against
    /// them afterwards: it is the only proof the two halves match.
    #[arg(long)]
    no_blobs: bool,
    /// Skip the closure check (walk every changeset of the snapshot and
    /// confirm each blob and tree it names was copied). The snapshot is then
    /// sealed unchecked and `restore` refuses it unless told otherwise.
    #[arg(long)]
    no_check: bool,
    /// Also re-hash the bytes of every referenced blob in the check.
    #[arg(long, conflicts_with = "no_check")]
    rehash: bool,
    /// Blobs copied at once; each is held in memory while copied.
    #[arg(long, default_value_t = 8)]
    concurrency: usize,
    /// Name of the snapshot directory; default the current UTC time.
    #[arg(long)]
    name: Option<String>,
    /// Problems listed in the report; the rest are only counted.
    #[arg(long, default_value_t = 1000)]
    max_problems: usize,
    /// Write Prometheus text-file metrics here (node_exporter's textfile
    /// directory), including the time of the last successful backup.
    #[arg(long, value_name = "FILE")]
    metrics_file: Option<PathBuf>,
    /// Print the report as one JSON object.
    #[arg(long)]
    json: bool,
    /// Wait this long between the metadata snapshot and the blob copy (10s,
    /// 2m). For drills only: it widens the window in which garbage collection
    /// and new uploads can interleave, so a drill proves the order is safe.
    #[arg(long, hide = true, value_parser = parse_pause, value_name = "DURATION")]
    pause_after_snapshot: Option<std::time::Duration>,
}

fn parse_pause(s: &str) -> Result<std::time::Duration, String> {
    leep_derive::gc::parse_duration(s).map_err(|e| e.to_string())
}

/// Sleeps between the two halves of a backup (`--pause-after-snapshot`).
struct Pause(std::time::Duration);

#[async_trait::async_trait]
impl backup::Hooks for Pause {
    async fn after_meta_snapshot(&self, _: &leep_meta::snapshot::SnapshotInfo) {
        eprintln!("backup: pausing {:?} between the halves", self.0);
        tokio::time::sleep(self.0).await;
    }
}

#[derive(Args)]
pub struct RestoreArgs {
    /// Backup directory (its newest sealed snapshot is restored) or one
    /// snapshot directory. Restores into --meta and --blobs.
    #[arg(long, value_name = "DIR")]
    from: PathBuf,
    /// Restore this snapshot (a name under `snapshots/`) instead of the newest.
    #[arg(long)]
    snapshot: Option<String>,
    /// Read blobs from this store instead of `<from>/blobs`.
    #[arg(long, value_name = "URL")]
    blobs_from: Option<String>,
    /// Allow non-empty targets: delete the metadata that is there first, and
    /// accept blobs that are there. Stop every server using the target first.
    #[arg(long)]
    force: bool,
    /// Continue an interrupted restore: allow a non-empty blob store while the
    /// metadata store is still empty.
    #[arg(long)]
    resume: bool,
    /// Restore a snapshot whose backup-time check found problems or was
    /// skipped, without a `backup-verify` that passed since, or from a pool
    /// that holds fewer objects than the snapshot found in it.
    #[arg(long)]
    accept_failed_check: bool,
    /// Skip the check of the restored stores. Refused for a snapshot that only
    /// a `backup-verify` vouches for, unless given --accept-failed-check.
    #[arg(long)]
    no_check: bool,
    /// Also re-hash the bytes of every referenced blob in the check.
    #[arg(long, conflicts_with = "no_check")]
    rehash: bool,
    #[arg(long, default_value_t = 8)]
    concurrency: usize,
    #[arg(long, default_value_t = 1000)]
    max_problems: usize,
    #[arg(long)]
    json: bool,
}

#[derive(Args)]
pub struct VerifyBackupArgs {
    /// Backup directory (its newest sealed snapshot is checked) or one
    /// snapshot directory.
    #[arg(long, value_name = "DIR")]
    from: PathBuf,
    #[arg(long)]
    snapshot: Option<String>,
    /// Blobs to check against instead of `<from>/blobs`.
    #[arg(long, value_name = "URL")]
    blobs_from: Option<String>,
    /// Re-hash the bytes of every referenced blob.
    #[arg(long)]
    rehash: bool,
    #[arg(long, default_value_t = 1000)]
    max_problems: usize,
    #[arg(long)]
    json: bool,
}

struct Stderr;

impl Progress for Stderr {
    fn info(&self, message: &str) {
        eprintln!("{message}");
    }
}

fn pool_url(dir: &std::path::Path) -> String {
    format!("file://{}", dir.display())
}

fn bytes_human(n: u64) -> String {
    const UNITS: [&str; 4] = ["B", "KiB", "MiB", "GiB"];
    let mut v = n as f64;
    let mut u = 0;
    while v >= 1024.0 && u < UNITS.len() - 1 {
        v /= 1024.0;
        u += 1;
    }
    if u == 0 {
        format!("{n} B")
    } else {
        format!("{v:.1} {}", UNITS[u])
    }
}

fn print_problems(problems: &[Problem], total: u64) {
    if total == 0 {
        return;
    }
    outln!();
    outln!(
        "PROBLEMS: {total}{}",
        if (problems.len() as u64) < total {
            format!(", the first {} are listed (--max-problems)", problems.len())
        } else {
            String::new()
        }
    );
    for p in problems {
        outln!("  {p}");
    }
}

fn print_check(r: &VerifyReport) {
    outln!(
        "check: {} changesets, {} tree nodes, {} blobs checked, {} re-hashed ({})",
        r.stats.changesets_reachable + r.stats.changesets_other,
        r.stats.tree_nodes,
        r.stats.blobs_checked,
        r.stats.blobs_rehashed,
        bytes_human(r.stats.bytes_rehashed)
    );
}

fn print_manifest(m: &Manifest) {
    outln!("snapshot: {}", m.name);
    outln!(
        "taken at: {} (unix {}), schema v{}, from {}",
        backup::utc_stamp(m.snapshot_taken_at),
        m.snapshot_taken_at,
        m.schema_version,
        m.source_backend
    );
    outln!(
        "metadata: {} changesets, {} refs, {} derived rows, {} ref log entries ({})",
        m.counts.changesets,
        m.counts.refs,
        m.counts.derived,
        m.counts.ref_log,
        bytes_human(m.meta_bytes)
    );
    for (name, tip) in &m.refs {
        outln!("  ref {name} -> {tip}");
    }
}

#[derive(Serialize)]
struct BackupJson<'a> {
    ok: bool,
    exit_code: i32,
    snapshot_dir: String,
    manifest: &'a Manifest,
    problems: &'a [Problem],
    problems_total: u64,
}

pub async fn run_backup(meta: &str, blobs: &str, args: BackupArgs) -> i32 {
    match backup_inner(meta, blobs, args).await {
        Ok(code) => code,
        Err(e) => {
            eprintln!("error: {e:#}");
            EXIT_COULD_NOT_RUN
        }
    }
}

async fn backup_inner(meta: &str, blobs: &str, args: BackupArgs) -> anyhow::Result<i32> {
    backup::check_source_exists(meta, blobs)?;
    if let Some(path) = &args.metrics_file {
        backup::check_metrics_path(path).with_context(|| {
            format!(
                "cannot write --metrics-file {}, so nothing was backed up",
                path.display()
            )
        })?;
    }
    let source = leep_store::open_blob_store(blobs).context("opening the source blob store")?;
    let source_packs = leep_store::open_pack_files(blobs)?;
    let (dest, dest_packs, location) = if args.no_blobs {
        (None, None, String::new())
    } else {
        let url = args
            .blobs_to
            .clone()
            .unwrap_or_else(|| pool_url(&args.out.join(backup::BLOBS_DIR)));
        if let Some(dir) = url.strip_prefix("file://") {
            std::fs::create_dir_all(dir).with_context(|| format!("creating {dir}"))?;
        }
        if url == blobs {
            anyhow::bail!("the backup's blob store is the source blob store; refusing");
        }
        (
            Some(leep_store::open_blob_store(&url).context("opening the backup blob store")?),
            leep_store::open_pack_files(&url)?,
            url,
        )
    };
    let pause = args.pause_after_snapshot.map(Pause);
    let outcome = backup::backup(
        BackupOptions {
            meta_url: meta.to_string(),
            source_blobs: source,
            source_packs,
            out: args.out.clone(),
            dest_blobs: dest,
            dest_packs,
            dest_blobs_location: location,
            check: !args.no_check,
            rehash: args.rehash,
            concurrency: args.concurrency,
            max_problems: args.max_problems,
            name: args.name,
        },
        match &pause {
            Some(p) => p,
            None => &NoHooks,
        },
        Arc::new(Stderr),
    )
    .await?;
    let good = outcome.ok() || args.no_check;
    let mut code = if good { EXIT_CLEAN } else { EXIT_PROBLEMS };
    if let Some(path) = &args.metrics_file {
        if let Err(e) = backup::write_textfile_metrics(path, &outcome) {
            eprintln!(
                "error: snapshot {} is sealed, but its metrics could not be written to {}: {e}",
                outcome.manifest.name,
                path.display()
            );
            // A failed check is the worse news and keeps its code.
            if good {
                code = EXIT_METRICS_NOT_WRITTEN;
            }
        }
    }
    if args.json {
        outln!(
            "{}",
            serde_json::to_string_pretty(&BackupJson {
                ok: good,
                exit_code: code,
                snapshot_dir: outcome.snapshot_dir.display().to_string(),
                manifest: &outcome.manifest,
                problems: &outcome.problems,
                problems_total: outcome.problems_total,
            })?
        );
    } else {
        print_backup(&outcome, good);
    }
    Ok(code)
}

fn print_backup(o: &BackupOutcome, good: bool) {
    let m = &o.manifest;
    print_manifest(m);
    if m.blobs.included {
        outln!(
            "blobs: {} listed, {} already in the backup, {} copied ({}), {} deleted by gc meanwhile, {} only in the backup",
            m.blobs.listed,
            m.blobs.already_present,
            m.blobs.copied,
            bytes_human(m.blobs.bytes_copied),
            m.blobs.vanished,
            m.blobs.only_in_backup
        );
        if m.blobs.packs_listed + m.blobs.packs_pruned > 0 {
            outln!(
                "packs: {} in the source, {} already in the backup, {} copied ({}), {} merged away and pruned",
                m.blobs.packs_listed,
                m.blobs.packs_already_present,
                m.blobs.packs_copied,
                bytes_human(m.blobs.pack_bytes_copied),
                m.blobs.packs_pruned
            );
        }
        for id in &m.blobs.corrupt_packs {
            outln!("WARNING: source pack {id} does not match its index; not copied");
        }
        outln!("blobs at: {}", m.blobs.location);
        for h in &m.blobs.corrupt {
            outln!("WARNING: source blob {h} does not hash to its name; not copied");
        }
    } else {
        outln!("blobs: not copied (--no-blobs); run backup-verify once they are in place");
    }
    outln!(
        "check: {}{}",
        m.check.mode,
        if m.check.mode == "skipped" {
            String::new()
        } else {
            format!(
                ": {} changesets, {} tree nodes, {} blobs checked, {} re-hashed",
                m.check.changesets,
                m.check.tree_nodes,
                m.check.blobs_checked,
                m.check.blobs_rehashed
            )
        }
    );
    print_problems(&o.problems, o.problems_total);
    outln!("directory: {}", o.snapshot_dir.display());
    outln!("elapsed: {:.1}s", m.elapsed_secs);
    outln!(
        "result: {}",
        if !good {
            format!(
                "sealed, but the check found {} problem(s): this snapshot is not safe to rely on",
                m.check.problems
            )
        } else if m.check.mode == "skipped" {
            "sealed, not checked".to_string()
        } else {
            "sealed and checked".to_string()
        }
    );
}

pub async fn run_restore(meta: &str, blobs: &str, no_migrate: bool, args: RestoreArgs) -> i32 {
    match restore_inner(meta, blobs, no_migrate, args).await {
        Ok(code) => code,
        Err(e) => {
            eprintln!("error: {e:#}");
            EXIT_COULD_NOT_RUN
        }
    }
}

#[derive(Serialize)]
struct RestoreJson<'a> {
    ok: bool,
    exit_code: i32,
    manifest: &'a Manifest,
    blobs_listed: u64,
    blobs_copied: u64,
    blob_bytes_copied: u64,
    packs_copied: u64,
    pack_bytes_copied: u64,
    changesets: u64,
    refs: u64,
    derived: u64,
    ref_log: u64,
    elapsed_secs: f64,
    check: Option<&'a VerifyReport>,
}

async fn restore_inner(
    meta: &str,
    blobs: &str,
    no_migrate: bool,
    args: RestoreArgs,
) -> anyhow::Result<i32> {
    crate::ensure_local_dirs(meta, blobs)?;
    let (dir, _) = backup::find_snapshot(&args.from, args.snapshot.as_deref())?;
    let source_url = args
        .blobs_from
        .clone()
        .unwrap_or_else(|| pool_url(&backup::pool_dir(&dir)));
    if source_url == blobs {
        anyhow::bail!("the backup's blob store is the destination blob store; refusing");
    }
    let source_location = backup::blobs_location(&dir, &source_url);
    let source = leep_store::open_blob_store(&source_url).context("opening the backup blobs")?;
    let target = leep_store::open_blob_store(blobs).context("opening the blob store")?;
    let source_packs = leep_store::open_pack_files(&source_url)?;
    let target_packs = leep_store::open_pack_files(blobs)?;
    let mode = if no_migrate {
        leep_meta::SchemaMode::RequireCurrent
    } else {
        leep_meta::SchemaMode::Migrate
    };
    let o = backup::restore(
        RestoreOptions {
            from: args.from,
            snapshot: args.snapshot,
            meta_url: meta.to_string(),
            meta_mode: mode,
            target_blobs: target,
            target_packs,
            source_blobs: Some(source),
            source_location,
            source_packs,
            force: args.force,
            resume: args.resume,
            accept_failed_check: args.accept_failed_check,
            check: !args.no_check,
            rehash: args.rehash,
            concurrency: args.concurrency,
            max_problems: args.max_problems,
        },
        Arc::new(Stderr),
    )
    .await?;
    let ok = o.report.as_ref().is_none_or(|r| r.ok());
    let code = if ok { EXIT_CLEAN } else { EXIT_PROBLEMS };
    let (listed, copied, bytes) = o
        .blobs
        .as_ref()
        .map_or((0, 0, 0), |b| (b.listed, b.copied, b.bytes_copied));
    if args.json {
        outln!(
            "{}",
            serde_json::to_string_pretty(&RestoreJson {
                ok,
                exit_code: code,
                manifest: &o.manifest,
                blobs_listed: listed,
                blobs_copied: copied,
                blob_bytes_copied: bytes,
                packs_copied: o.packs.as_ref().map_or(0, |p| p.copied),
                pack_bytes_copied: o.packs.as_ref().map_or(0, |p| p.bytes_copied),
                changesets: o.imported.changesets,
                refs: o.imported.refs,
                derived: o.imported.derived,
                ref_log: o.imported.ref_log,
                elapsed_secs: o.elapsed_secs,
                check: o.report.as_ref(),
            })?
        );
    } else {
        print_manifest(&o.manifest);
        outln!(
            "restored: {} changesets, {} refs, {} derived rows, {} ref log entries",
            o.imported.changesets,
            o.imported.refs,
            o.imported.derived,
            o.imported.ref_log
        );
        outln!(
            "blobs: {listed} in the backup, {copied} copied ({})",
            bytes_human(bytes)
        );
        if let Some(p) = o.packs.as_ref().filter(|p| p.listed > 0) {
            outln!(
                "packs: {} in the backup, {} copied whole ({})",
                p.listed,
                p.copied,
                bytes_human(p.bytes_copied)
            );
        }
        match &o.report {
            Some(r) => {
                print_check(r);
                print_problems(&r.problems, r.problems_total);
            }
            None => outln!("check: skipped"),
        }
        outln!("elapsed: {:.1}s", o.elapsed_secs);
        outln!(
            "result: {}",
            if ok {
                "restored; run `leep-server verify --full --rehash` before serving traffic"
            } else {
                "restored, but the check found problems"
            }
        );
    }
    Ok(code)
}

pub async fn run_verify_backup(args: VerifyBackupArgs) -> i32 {
    match verify_backup_inner(args).await {
        Ok(code) => code,
        Err(e) => {
            eprintln!("error: {e:#}");
            EXIT_COULD_NOT_RUN
        }
    }
}

#[derive(Serialize)]
struct VerifyBackupJson<'a> {
    ok: bool,
    exit_code: i32,
    manifest: &'a Manifest,
    check: &'a VerifyReport,
}

async fn verify_backup_inner(args: VerifyBackupArgs) -> anyhow::Result<i32> {
    let (dir, _) = backup::find_snapshot(&args.from, args.snapshot.as_deref())?;
    let url = args
        .blobs_from
        .clone()
        .unwrap_or_else(|| pool_url(&backup::pool_dir(&dir)));
    if let Some(d) = url.strip_prefix("file://") {
        if !std::path::Path::new(d).is_dir() {
            anyhow::bail!("blob directory {d} does not exist");
        }
    }
    let blobs = leep_store::open_blob_store(&url).context("opening the backup blobs")?;
    let o = backup::verify_backup(
        VerifyBackupOptions {
            from: args.from,
            snapshot: args.snapshot,
            blobs,
            blobs_location: backup::blobs_location(&dir, &url),
            rehash: args.rehash,
            max_problems: args.max_problems,
        },
        &Stderr,
    )
    .await?;
    let code = if o.report.ok() {
        EXIT_CLEAN
    } else {
        EXIT_PROBLEMS
    };
    if let Some(e) = &o.not_recorded {
        eprintln!(
            "warning: the backup is good, but that could not be recorded in {}: {e}. `restore` \
             still needs --accept-failed-check if this snapshot was taken with --no-check",
            dir.display()
        );
    }
    if args.json {
        outln!(
            "{}",
            serde_json::to_string_pretty(&VerifyBackupJson {
                ok: o.report.ok(),
                exit_code: code,
                manifest: &o.manifest,
                check: &o.report,
            })?
        );
    } else {
        print_manifest(&o.manifest);
        print_check(&o.report);
        print_problems(&o.report.problems, o.report.problems_total);
        outln!(
            "result: {}",
            if o.report.ok() && args.rehash {
                "clean, every blob re-hashed".to_string()
            } else if o.report.ok() {
                "clean: every blob is there; their bytes were not read (--rehash does)".to_string()
            } else {
                format!("{} problem(s) found", o.report.problems_total)
            }
        );
    }
    Ok(code)
}
