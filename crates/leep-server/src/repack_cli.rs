//! `leep-server repack` (ADR 0029, ADR 0039, ADR 0040): pack the loose
//! objects of a filesystem blob store, and the packs written whole by land
//! batches and imports, into a new pack, merging small packs
//! so their count stays low, or with `--full` pack every live object into
//! one pack. An object store (`s3://`) is always packed in full for now.
//! Each file version is compressed against the previous one at its path and
//! each tree node against the same directory in the first parent. Safe
//! beside running servers: the old layout stays readable until a fence after
//! the new pack is published.

use std::sync::Arc;
use std::time::{Duration, Instant};

use anyhow::Context;
use clap::Args;
use leep_core::outln;
use leep_core::BlobStore;
use leep_derive::Repo;
use leep_store::{
    FsBlobStore, ObjectBlobStore, PublishedObjectPack, PublishedPack, RepackMode, RepackOptions,
    RepackReport,
};

#[derive(Args)]
pub struct RepackArgs {
    /// Pack every live object, loose and packed, into one pack, walking all
    /// of history for delta bases. Drops objects GC deleted from packs.
    /// Without it, only loose objects and packs written whole (by land
    /// batches and imports) are packed, and the walk covers only the
    /// history they belong to. Object stores always pack in full.
    #[arg(long)]
    full: bool,
    /// Merge packs until each is at least this many times the size (in
    /// objects) of the next smaller one, like `git repack --geometric`.
    #[arg(long, default_value_t = 2, value_parser = clap::value_parser!(u64).range(2..), conflicts_with = "full")]
    geometric: u64,
    /// Then merge the smallest packs until at most this many remain.
    #[arg(long, default_value_t = 8, value_parser = clap::value_parser!(u64).range(1..), conflicts_with = "full")]
    max_packs: u64,
    /// zstd compression level, 1 (fast) to 22 (small).
    #[arg(long, default_value_t = 9, value_parser = clap::value_parser!(i32).range(1..=22))]
    level: i32,
    /// Wait this long after publishing the new pack before deleting the loose
    /// copies and old packs it replaces. Must exceed the servers'
    /// --request-timeout plus clock skew, like `gc --fence`.
    #[arg(long, default_value = "10m", value_parser = super::parse_grace)]
    fence: Duration,
    /// Allow --fence 0. Only safe while no server is running.
    #[arg(long)]
    unsafe_no_fence: bool,
    /// Threads compressing the pack; 0 for one per CPU. The pack's bytes
    /// are the same for any value.
    #[arg(long, default_value_t = 0)]
    threads: usize,
    /// Print the report as one JSON object.
    #[arg(long)]
    json: bool,
    /// Leave derived-data and GC mark segment blobs loose (ADR 0108), as
    /// the server's background repack does; `off` packs them too.
    #[arg(long, env = "LEEP_REPACK_LEAVE_SEGMENTS_LOOSE", value_enum, default_value_t = super::Switch::On)]
    repack_leave_segments_loose: super::Switch,
}

/// How long the command waits for the store's repack lock (or lease). A
/// running server's sweep holds it a moment at each tick of its background
/// repack (every 5 s by default; on an object store, the sweep at the
/// server's start always takes it, and the periodic one only when a
/// retired pack is due); a repack or merge of its own holds it far longer,
/// and is then reported as before.
const LOCK_WAIT: Duration = Duration::from_secs(5);

/// The blob stores that can hold packs.
enum Target {
    Fs(FsBlobStore),
    Object(ObjectBlobStore),
}

enum Published {
    Fs(PublishedPack),
    Object(PublishedObjectPack),
}

impl Target {
    fn open(blobs: &str) -> anyhow::Result<Target> {
        if let Some(root) = leep_store::fs_blob_root(blobs) {
            return Ok(Target::Fs(FsBlobStore::new(root)));
        }
        if let Some(store) = leep_store::open_object_blob_store(blobs)? {
            return Ok(Target::Object(store));
        }
        anyhow::bail!(
            "repack works on filesystem (file:// or a path) and object store (s3://) \
             blob stores; {:?} is neither",
            leep_core::redact::url(blobs)
        )
    }

    fn blob_store(&self) -> Arc<dyn BlobStore> {
        match self {
            Target::Fs(s) => Arc::new(s.clone()),
            Target::Object(s) => Arc::new(s.clone()),
        }
    }

    /// Garbage and the packs earlier repacks retired at least `fence` ago
    /// (ADR 0080); `None` while another repack holds the store.
    async fn sweep(&self, fence: Duration) -> leep_core::Result<Option<leep_store::SweepReport>> {
        match self {
            Target::Fs(s) => s.retire_sweep(fence).await,
            Target::Object(s) => s.retire_sweep(fence).await,
        }
    }

    async fn publish(
        &self,
        hints: leep_core::intern::PackHints,
        opts: RepackOptions,
    ) -> leep_core::Result<Published> {
        Ok(match self {
            Target::Fs(s) => Published::Fs(s.repack_publish(hints, opts).await?),
            Target::Object(s) => Published::Object(s.repack_publish(hints, opts).await?),
        })
    }
}

impl Published {
    async fn finish(self) -> leep_core::Result<RepackReport> {
        match self {
            Published::Fs(p) => p.finish().await,
            Published::Object(p) => p.finish().await,
        }
    }
}

pub async fn run_repack(meta: &str, blobs: &str, args: RepackArgs) -> anyhow::Result<()> {
    let target = Target::open(blobs)?;
    if args.fence.is_zero() && !args.unsafe_no_fence {
        anyhow::bail!(
            "a zero fence can fail reads of running servers; pass a positive fence \
             (longer than the servers' request timeout) or --unsafe-no-fence"
        );
    }
    let started = Instant::now();
    // What earlier runs left: temp files, packs without an index, and packs
    // retired by a repack (or a server's background merge) that stopped
    // before deleting them. A store held by another repack is refused by
    // the publish below.
    let swept = match target.sweep(args.fence).await? {
        Some(r) => r,
        None => {
            eprintln!(
                "repack: skipped the clean-up of what earlier runs left: the store's repack \
                 lock was taken (a running server's sweep, or another repack), and its holder \
                 or a later sweep does it"
            );
            Default::default()
        }
    };
    if swept.retired_waiting > 0 {
        tracing::info!(
            waiting = swept.retired_waiting,
            "retired packs inside their fence left for a later sweep"
        );
    }
    let meta = super::open_meta(meta).await.context("opening meta store")?;
    let repo = Repo::new(target.blob_store(), meta);
    let mode = match &target {
        Target::Fs(_) if !args.full => RepackMode::Incremental {
            factor: args.geometric,
            max_packs: args.max_packs as usize,
        },
        _ => RepackMode::Full,
    };
    tracing::info!(?mode, "walking history for delta bases");
    // Packs written whole (land batches, imports: ADR 0068) are compressed
    // again with deltas, like the loose objects (ADR 0100).
    let mut whole: Vec<String> = Vec::new();
    let order = match &target {
        Target::Fs(s) if mode != RepackMode::Full => {
            let ids = s.pack_sizes()?.into_iter().map(|p| p.id).collect();
            // Packs a delta repack already wrote with no delta stay as they
            // are (`packs/considered`).
            let considered = s.considered_packs()?;
            whole = s
                .pack_details(&ids)?
                .into_iter()
                .filter(|d| d.whole() && !considered.contains(&d.id))
                .map(|d| d.id)
                .collect();
            let in_whole = s.packed_in(&whole.iter().cloned().collect())?;
            let s = s.clone();
            let wanted = move |h: &leep_core::Hash| s.is_loose(h) || in_whole(h);
            leep_derive::pack_order::pack_order_where(&repo, &wanted, &wanted, usize::MAX).await?
        }
        _ => leep_derive::pack_order::pack_order(&repo).await?,
    };
    let walked = started.elapsed();
    if order.truncated || order.limited {
        tracing::warn!(
            changesets = order.changesets,
            "the walk for delta bases was cut short; the objects it missed are packed whole"
        );
    }
    tracing::info!(
        changesets = order.changesets,
        objects = order.objects.len(),
        "writing the pack"
    );
    let full = mode == RepackMode::Full;
    let opts = RepackOptions {
        level: args.level,
        mode,
        threads: args.threads,
        packs: whole,
        mark: true,
        // Segment blobs stay loose, where GC deletes them outright (ADR 0108).
        leave_loose: super::leave_segments_loose(args.repack_leave_segments_loose),
        lock_wait: LOCK_WAIT,
        ..RepackOptions::default()
    };
    let walk = Walk {
        changesets: order.changesets,
        truncated: order.truncated || order.limited,
    };
    let published = target.publish(order.objects, opts).await?;
    let written = started.elapsed();
    tracing::info!(fence = ?args.fence, "published; waiting out the fence before cleanup");
    if !args.fence.is_zero() {
        eprintln!(
            "repack: the new pack is in use; waiting {} before deleting the files it replaces, \
             which running servers may still be reading. With every server stopped, \
             `--fence 0 --unsafe-no-fence` skips the wait.",
            jiff::SignedDuration::try_from(args.fence)
                .map_or_else(|_| format!("{:?}", args.fence), |d| format!("{d:#}"))
        );
    }
    tokio::time::sleep(args.fence).await;
    let fenced = started.elapsed();
    let mut report = published.finish().await?;
    report.garbage_removed += swept.garbage_removed;
    report.retired_removed += swept.retired_removed;
    let total = started.elapsed();
    let timing = Timing {
        walk: walked,
        write: written - walked,
        fence: fenced - written,
        cleanup: total - fenced,
        total,
    };
    if args.json {
        outln!("{}", json(&report, full, &walk, &timing));
    } else {
        print_report(&report, full, &walk, &timing);
    }
    Ok(())
}

/// What the walk for delta bases did.
struct Walk {
    changesets: u64,
    /// `PackOrder::truncated` or `limited`: fewer objects got a base than could.
    truncated: bool,
}

struct Timing {
    walk: Duration,
    write: Duration,
    fence: Duration,
    cleanup: Duration,
    total: Duration,
}

fn json(r: &RepackReport, full: bool, w: &Walk, t: &Timing) -> serde_json::Value {
    serde_json::json!({
        "mode": if full { "full" } else { "incremental" },
        "changesets": w.changesets,
        "walk_truncated": w.truncated,
        "loose_before": r.loose_before,
        "loose_bytes_before": r.loose_bytes_before,
        "packs_before": r.packs_before,
        "packed_before": r.packed_before,
        "pack_bytes_before": r.pack_bytes_before,
        "packs_merged": r.packs_merged,
        "pack_id": r.pack_id,
        "objects": r.objects,
        "logical_bytes": r.logical_bytes,
        "deltas": r.deltas,
        "whole": r.whole,
        "frames_reused": r.frames_reused,
        "pack_bytes": r.pack_bytes,
        "index_bytes": r.index_bytes,
        "dropped_tombstoned": r.dropped_tombstoned,
        "corrupt": r.corrupt.iter().map(|h| h.to_hex()).collect::<Vec<_>>(),
        "left_loose": r.left_loose.len(),
        "vanished": r.vanished,
        "late_tombstones": r.late_tombstones,
        "garbage_removed": r.garbage_removed,
        "leftovers_restored": r.leftovers_restored,
        "loose_removed": r.loose_removed,
        "loose_kept": r.loose_kept,
        "old_packs_removed": r.old_packs_removed,
        "retired_removed": r.retired_removed,
        "packs_after": r.packs_after,
        "loose_after": r.loose_after,
        "loose_bytes_after": r.loose_bytes_after,
        "seconds": {
            "walk": t.walk.as_secs_f64(),
            "write": t.write.as_secs_f64(),
            "fence": t.fence.as_secs_f64(),
            "cleanup": t.cleanup.as_secs_f64(),
            "total": t.total.as_secs_f64(),
        },
    })
}

fn print_report(r: &RepackReport, full: bool, w: &Walk, t: &Timing) {
    outln!(
        "mode: {}",
        if full {
            "full"
        } else {
            "incremental (loose objects and whole packs, merging packs by the geometric rule)"
        }
    );
    outln!("changesets walked: {}", w.changesets);
    if w.truncated {
        outln!("walk cut short (see the warnings logged): the objects it missed were packed whole");
    }
    outln!(
        "before: {} loose objects ({} bytes), {} packs ({} objects, {} bytes)",
        r.loose_before,
        r.loose_bytes_before,
        r.packs_before,
        r.packed_before,
        r.pack_bytes_before
    );
    match &r.pack_id {
        Some(id) => outln!(
            "new pack: {id} ({} bytes, index {} bytes)",
            r.pack_bytes,
            r.index_bytes
        ),
        None => outln!("new pack: none (nothing to pack)"),
    }
    outln!(
        "objects packed: {} ({} bytes uncompressed): {} as delta, {} whole",
        r.objects,
        r.logical_bytes,
        r.deltas,
        r.whole
    );
    outln!(
        "packs merged into it: {}; packed objects copied without recompressing: {}",
        r.packs_merged,
        r.frames_reused
    );
    outln!("dropped (deleted by gc): {}", r.dropped_tombstoned);
    if r.late_tombstones > 0 {
        outln!("deleted by gc during the repack: {}", r.late_tombstones);
    }
    if r.vanished > 0 {
        outln!("deleted before they were read: {}", r.vanished);
    }
    if !r.corrupt.is_empty() {
        outln!(
            "corrupt loose objects left in place (run `leep-server verify --full --rehash`): {}",
            r.corrupt.len()
        );
        for h in &r.corrupt {
            outln!("  {h}");
        }
    }
    if r.garbage_removed + r.leftovers_restored > 0 {
        outln!(
            "left by an earlier killed repack: {} files deleted, {} loose copies put back",
            r.garbage_removed,
            r.leftovers_restored
        );
    }
    outln!(
        "loose copies deleted: {}, kept (written again meanwhile): {}",
        r.loose_removed,
        r.loose_kept
    );
    if r.retired_removed > 0 {
        outln!(
            "packs retired by earlier repacks and deleted past their fence: {}",
            r.retired_removed
        );
    }
    outln!(
        "old packs deleted: {}, packs now: {}",
        r.old_packs_removed,
        r.packs_after
    );
    outln!(
        "after: {} loose objects ({} bytes), pack {} bytes",
        r.loose_after,
        r.loose_bytes_after,
        r.pack_bytes
    );
    outln!(
        "elapsed: {:.1}s (walk {:.1}s, write {:.1}s, fence {:.1}s, cleanup {:.1}s)",
        t.total.as_secs_f64(),
        t.walk.as_secs_f64(),
        t.write.as_secs_f64(),
        t.fence.as_secs_f64(),
        t.cleanup.as_secs_f64()
    );
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_json_report_says_whether_the_walk_was_cut_short() {
        let t = Timing {
            walk: Duration::ZERO,
            write: Duration::ZERO,
            fence: Duration::ZERO,
            cleanup: Duration::ZERO,
            total: Duration::ZERO,
        };
        let r = RepackReport::default();
        for truncated in [false, true] {
            let w = Walk {
                changesets: 3,
                truncated,
            };
            let j = json(&r, false, &w, &t);
            assert_eq!(j["walk_truncated"], truncated, "{j}");
            assert_eq!(j["changesets"], 3, "{j}");
        }
    }
}
