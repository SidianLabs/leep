//! `leep-server verify` and `leep-server repair`: offline checks of a store
//! and repair of derived data (ADR 0025). Like `gc` they open the stores
//! directly, never through the HTTP API, and are safe beside running servers:
//! `verify` writes nothing, and `repair` writes only derived rows, which are
//! pure functions of content.
//!
//! Exit codes: 0 clean, 1 problems found (or, for `repair --dry-run`, rows
//! that need repair), 2 could not run (bad arguments, a refusal, an
//! unreachable store). Progress goes to stderr; the report goes to stdout.

use std::sync::Arc;

use anyhow::Context;
use clap::{Args, Subcommand, ValueEnum};
use ed25519_dalek::{Signature as DalekSignature, VerifyingKey};
use leep_core::outln;
use leep_core::signature::signing_message;
use leep_derive::integrity::{
    self, kinds, BlameRecompute, DropReport, Problem, Progress, RederiveOptions, RederiveReport,
    Scope, VerifyOptions, VerifyReport, BLAME_RECOMPUTE_BUDGET,
};
use leep_derive::search::retention;
use leep_derive::Repo;
use serde::Serialize;

/// The index-lease fence of tools that delete or rebuild index rows (ADR
/// 0058 section 6).
#[derive(Args, Clone)]
pub struct IndexFenceArgs {
    /// Go ahead although a server holds the lease of an index this touches
    /// (duplicate work, correct rows). Without it the tool refuses. Not
    /// allowed with `repair drop` or `upgrade-index --drop-first`: a drop
    /// beside a deriving server is the race the lease and fence prevent.
    #[arg(long)]
    pub ignore_lease: bool,
    /// After taking the index leases, wait this long before touching rows,
    /// so a former holder's write still in flight lands first (0, 30s, 2m).
    /// Must exceed the stale time (6 s) plus the longest staged write. A
    /// drop of search kinds waits it for the search retention's lease too.
    #[arg(long, default_value = "60s", value_parser = crate::parse_grace)]
    pub index_fence: std::time::Duration,
}

/// Take the index leases of the groups `kinds` belong to, for a tool, and
/// wait the fence. `None` when no kind is an index or the store has no
/// leases (servers on it run in `local` mode, which takes none).
pub(crate) async fn fence_indexes(
    repo: &Repo,
    kinds: &[&str],
    fence: &IndexFenceArgs,
    tool: &str,
) -> anyhow::Result<Option<leep_derive::indexing::ToolLease>> {
    use leep_derive::indexing::IndexGroup;
    let mut groups: Vec<IndexGroup> = kinds
        .iter()
        .filter_map(|k| IndexGroup::of_kind(k))
        .collect();
    groups.sort();
    groups.dedup();
    if groups.is_empty() || !repo.meta().supports_leases() {
        return Ok(None);
    }
    let mut id = [0u8; 8];
    getrandom::fill(&mut id).map_err(|e| anyhow::anyhow!("random holder id: {e}"))?;
    let holder = format!("{tool}-{}", hex::encode(id));
    let say = |m: &str| eprintln!("{tool}: {m}");
    let lease = leep_derive::indexing::ToolLease::take(
        repo.meta().clone(),
        &holder,
        &groups,
        fence.ignore_lease,
        fence.index_fence,
        &say,
    )
    .await?;
    Ok(Some(lease))
}

/// Give a tool's index leases up, saying so if one was lost meanwhile.
pub(crate) async fn release_fence(lease: Option<leep_derive::indexing::ToolLease>, tool: &str) {
    if let Some(l) = lease {
        if !l.still_held().await {
            eprintln!(
                "{tool}: warning: lost an index lease while running; another server may have \
                 derived beside it (rows stay correct)"
            );
        }
        l.release().await;
    }
}

pub const EXIT_CLEAN: i32 = 0;
pub const EXIT_PROBLEMS: i32 = 1;
pub const EXIT_COULD_NOT_RUN: i32 = 2;

#[derive(Args)]
pub struct VerifyArgs {
    /// Check the history of this ref (repeatable); every ref by default.
    #[arg(long = "ref", value_name = "REF")]
    refs: Vec<String>,
    /// Check every stored changeset, not only those reachable from refs, and
    /// recompute every derived row instead of a sample.
    #[arg(long)]
    full: bool,
    /// Re-hash the bytes of every reachable blob and compare them with the
    /// blob's address, not only check that it exists. Reads all file content.
    /// (Named `--rehash` because `--blobs` is the blob store URL.)
    #[arg(long)]
    rehash: bool,
    /// Derived kinds to check (`all`, `none`, or names such as `generation`
    /// `skiplist` `root_tree`); kinds they depend on are checked too.
    /// Default: all.
    #[arg(long, num_args = 1.., value_name = "KIND")]
    derived: Vec<String>,
    /// Rows per kind (and changesets) recomputed when not --full.
    #[arg(long, default_value_t = 256)]
    sample: usize,
    /// Problems listed in the report; the rest are only counted.
    #[arg(long, default_value_t = 1000)]
    max_problems: usize,
    /// Print the report as one JSON object.
    #[arg(long)]
    json: bool,
    /// Blame rows recomputed: `budget` (as many as 30 s allows, at least
    /// one) or `all`. Every row's lines and credits are checked either way;
    /// a recomputation that differs only adds a note.
    #[arg(long, value_enum, default_value_t = BlameRecomputeArg::Budget)]
    blame_recompute: BlameRecomputeArg,
    /// Where in the blame rows the recomputation starts (a run prints the
    /// one it took); by default one taken from the clock.
    #[arg(long, value_name = "N")]
    blame_offset: Option<u64>,
}

#[derive(Clone, Copy, PartialEq, Eq, ValueEnum)]
enum BlameRecomputeArg {
    Budget,
    All,
}

#[derive(Args)]
pub struct RepairArgs {
    #[command(subcommand)]
    cmd: RepairCmd,
}

#[derive(Subcommand)]
enum RepairCmd {
    /// Recompute derived rows of a kind and write the ones that are missing or
    /// wrong. Safe to repeat and to run beside servers.
    Rederive {
        /// Kind to recompute (repeatable, or `all`); kinds it depends on are
        /// recomputed too. `verify --help` lists them.
        #[arg(long = "kind", required = true, num_args = 1.., value_name = "KIND")]
        kinds: Vec<String>,
        /// Every stored changeset (the default).
        #[arg(long, conflicts_with = "refs")]
        all: bool,
        /// Only the history of this ref (repeatable).
        #[arg(long = "ref", value_name = "REF")]
        refs: Vec<String>,
        /// Report what would change and write nothing (one changeset at a
        /// time).
        #[arg(long)]
        dry_run: bool,
        /// Changesets recomputed at once (ADR 0050). Default: the cores, up
        /// to 8.
        #[arg(long, value_parser = clap::value_parser!(u32).range(1..=256))]
        jobs: Option<u32>,
        /// Only derive rows that are missing, as the warmer would, without
        /// checking stored ones: an initial build that resumes where a
        /// stopped run left off.
        #[arg(long, conflicts_with = "dry_run")]
        missing: bool,
        #[arg(long)]
        json: bool,
        #[command(flatten)]
        fence: IndexFenceArgs,
    },
    /// Rewrite rebased-origin-v1 rows that do not decode from their copies'
    /// leep.rebased_from. Rows that decode are left alone. Safe beside
    /// servers and to repeat.
    RebasedOrigin {
        /// Report what would be rewritten and write nothing.
        #[arg(long)]
        dry_run: bool,
        #[arg(long)]
        json: bool,
    },
    /// Delete every row of a kind so it derives again on demand. Refused for
    /// kinds that history cannot regenerate.
    Drop {
        #[arg(long = "kind", required = true, num_args = 1.., value_name = "KIND")]
        kinds: Vec<String>,
        /// Count the rows and delete nothing.
        #[arg(long)]
        dry_run: bool,
        #[arg(long)]
        json: bool,
        #[command(flatten)]
        fence: IndexFenceArgs,
    },
}

pub(crate) struct Stderr;

impl Progress for Stderr {
    fn info(&self, message: &str) {
        eprintln!("{message}");
    }
}

/// Fail early, and without creating anything, when the stores are not there:
/// a mistyped path must not "verify clean" against a fresh empty database.
fn check_exists(meta: &str, blobs: Option<&str>) -> anyhow::Result<()> {
    if let Some(rest) = meta.strip_prefix("sqlite:") {
        let path = rest.trim_start_matches("//");
        let path = path.split('?').next().unwrap_or(path);
        if path != ":memory:" && !path.is_empty() && !std::path::Path::new(path).exists() {
            anyhow::bail!(
                "metadata database {path} does not exist (this command never creates one)"
            );
        }
    } else if meta.starts_with("mem://") {
        anyhow::bail!("a mem:// store lives in one process, so there is nothing to check");
    }
    if let Some(blobs) = blobs {
        if let Some(dir) = blobs.strip_prefix("file://") {
            if !std::path::Path::new(dir).is_dir() {
                anyhow::bail!(
                    "blob directory {dir} does not exist (this command never creates one)"
                );
            }
        } else if blobs.starts_with("mem://") {
            anyhow::bail!("a mem:// store lives in one process, so there is nothing to check");
        }
    }
    Ok(())
}

pub(crate) async fn open(meta: &str, blobs: &str) -> anyhow::Result<Repo> {
    check_exists(meta, Some(blobs))?;
    let blobs = leep_store::open_blob_store(blobs).context("opening blob store")?;
    let meta = crate::open_meta(meta).await.context("opening meta store")?;
    Ok(crate::new_repo(blobs, meta))
}

/// A repo on the metadata store alone, for a command that reads no blobs
/// (`index-reviews`, `index-squash-holds`), so it asks for no `LEEP_BLOBS`.
/// Its blob store refuses every call: a read no one foresaw fails plainly,
/// as the bug it is, instead of going somewhere unexpected. These commands
/// set each marker only after the step it covers ends, so a step that
/// fails this way has marked nothing complete.
pub(crate) async fn open_meta_only(meta: &str, command: &'static str) -> anyhow::Result<Repo> {
    check_exists(meta, None)?;
    let meta = crate::open_meta(meta).await.context("opening meta store")?;
    Ok(crate::new_repo(no_blobs(command), meta))
}

/// The blob store of [`open_meta_only`], which refuses every call.
pub(crate) fn no_blobs(command: &'static str) -> Arc<dyn leep_core::BlobStore> {
    Arc::new(NoBlobs { command })
}

/// The blob store of [`open_meta_only`].
struct NoBlobs {
    command: &'static str,
}

impl NoBlobs {
    fn refuse(&self) -> leep_core::Error {
        leep_core::Error::Storage(format!(
            "{} reads only the metadata store, yet it asked for a blob: this is a bug in \
             leep-server, please report it with this message. The step that failed marked \
             nothing complete",
            self.command
        ))
    }
}

#[async_trait::async_trait]
impl leep_core::BlobStore for NoBlobs {
    async fn put_with_hash(&self, _: leep_core::Hash, _: bytes::Bytes) -> leep_core::Result<()> {
        Err(self.refuse())
    }
    async fn get(&self, _: &leep_core::Hash) -> leep_core::Result<Option<bytes::Bytes>> {
        Err(self.refuse())
    }
    async fn list_page(
        &self,
        _: Option<leep_core::Hash>,
        _: usize,
    ) -> leep_core::Result<Vec<leep_core::store::BlobMeta>> {
        Err(self.refuse())
    }
    async fn delete(&self, _: &leep_core::Hash) -> leep_core::Result<()> {
        Err(self.refuse())
    }
}

/// Kind names from the command line: `all`, `none`, or names from the table.
fn parse_kinds(names: &[String], what: Which) -> anyhow::Result<Vec<&'static str>> {
    let mut out: Vec<&'static str> = Vec::new();
    for name in names {
        match name.as_str() {
            "all" if what == Which::Verifiable => out.extend(kinds::kinds().iter().map(|k| k.name)),
            "all" => out.extend(
                kinds::kinds()
                    .iter()
                    .filter(|k| kinds::check_rederivable(k.name).is_ok())
                    .map(|k| k.name),
            ),
            "none" if what == Which::Verifiable => {}
            other => match kinds::lookup(other) {
                Some(k) => out.push(k.name),
                None => anyhow::bail!("unknown kind {other:?}; known kinds: {}", kinds::names()),
            },
        }
    }
    out.dedup();
    Ok(out)
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Which {
    Verifiable,
    Rederivable,
}

fn signature_check() -> integrity::SignatureCheck {
    Arc::new(|sig, id| {
        let key = VerifyingKey::from_bytes(&sig.public_key)
            .map_err(|_| "not a valid Ed25519 public key".to_string())?;
        key.verify_strict(&signing_message(id), &DalekSignature::from_bytes(&sig.sig))
            .map_err(|_| "signature does not verify".to_string())
    })
}

pub(crate) fn bytes_human(n: u64) -> String {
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
    if (problems.len() as u64) < total {
        outln!(
            "PROBLEMS: {total} found, the first {} are listed (--max-problems)",
            problems.len()
        );
    } else {
        outln!("PROBLEMS: {total}");
    }
    for p in problems {
        outln!("  [{}] {}", p.code, p.message);
        let mut ctx = Vec::new();
        for (k, v) in [
            ("kind", &p.kind),
            ("key", &p.key),
            ("changeset", &p.changeset),
            ("path", &p.path),
            ("ref", &p.name),
        ] {
            if let Some(v) = v {
                ctx.push(format!("{k}={v}"));
            }
        }
        if !ctx.is_empty() {
            outln!("      {}", ctx.join(" "));
        }
    }
}

#[derive(Serialize)]
struct Envelope<'a, T: Serialize> {
    ok: bool,
    exit_code: i32,
    #[serde(flatten)]
    report: &'a T,
}

pub(crate) fn print_json<T: Serialize>(ok: bool, exit_code: i32, report: &T) -> anyhow::Result<()> {
    outln!(
        "{}",
        serde_json::to_string_pretty(&Envelope {
            ok,
            exit_code,
            report
        })?
    );
    Ok(())
}

/// One kind's line of the human report. A changeset with no row is "not
/// indexed", not "missing": rows derive on demand, and an absent row that is
/// damage (a review index, a squash hold) is also counted as mismatched with
/// a problem of its own. The JSON keeps the field `missing`.
fn derived_line(kind: &str, s: &leep_derive::integrity::KindStats, unreachable: &str) -> String {
    format!(
        "{kind:<18} checked {}, not indexed {}, mismatched {}, unverifiable {}, skipped {}{unreachable}",
        s.checked, s.missing, s.mismatched, s.unverifiable, s.skipped
    )
}

fn print_verify(r: &VerifyReport) {
    outln!("verify: {} mode, {:.1}s", r.mode, r.elapsed_secs);
    outln!("refs checked: {} ({})", r.stats.refs, r.refs.join(", "));
    outln!(
        "changesets: {} reachable from the refs, {} others",
        r.stats.changesets_reachable,
        r.stats.changesets_other
    );
    outln!("tree nodes: {}", r.stats.tree_nodes);
    outln!(
        "blobs: {} checked, {} re-hashed ({})",
        r.stats.blobs_checked,
        r.stats.blobs_rehashed,
        bytes_human(r.stats.bytes_rehashed)
    );
    outln!(
        "ref log: {} entries, {} refs with none",
        r.stats.reflog_entries,
        r.stats.reflog_refs_without_entries
    );
    if !r.derived.is_empty() {
        outln!("derived rows:");
        for (kind, s) in &r.derived {
            let unreachable = if s.unreachable > 0 {
                format!(" ({} unreachable)", s.unreachable)
            } else {
                String::new()
            };
            outln!("  {}", derived_line(kind, s, &unreachable));
        }
        if r.derived.values().any(|s| s.missing > 0) {
            outln!("  (not indexed: no row stored yet, derived when a query needs it; not damage)");
        }
    }
    if r.stats.blame_rows_to_recompute > 0 {
        outln!(
            "blame rows recomputed: {} of {} (offset {}, {} gone meanwhile)",
            r.stats.blame_rows_recomputed,
            r.stats.blame_rows_to_recompute,
            r.stats.blame_offset,
            r.stats.blame_rows_vanished
        );
    }
    if r.stats.blame_rows_of_no_tip > 0 {
        outln!(
            "blame rows of no ref tip, not checked: {}",
            r.stats.blame_rows_of_no_tip
        );
    }
    if !r.notes.is_empty() {
        outln!("notes:");
        for n in r.notes.iter().take(20) {
            outln!("  {n}");
        }
        if r.notes.len() > 20 {
            outln!("  ... and {} more", r.notes.len() - 20);
        }
    }
    print_problems(&r.problems, r.problems_total);
    if r.ok() {
        outln!("result: clean");
    } else {
        outln!("result: {} problem(s) found", r.problems_total);
    }
}

pub async fn run_verify(meta: &str, blobs: &str, args: VerifyArgs) -> i32 {
    match verify_inner(meta, blobs, args).await {
        Ok(code) => code,
        Err(e) => {
            eprintln!("error: {e:#}");
            EXIT_COULD_NOT_RUN
        }
    }
}

async fn verify_inner(meta: &str, blobs: &str, args: VerifyArgs) -> anyhow::Result<i32> {
    let derived = if args.derived.is_empty() {
        parse_kinds(&["all".to_string()], Which::Verifiable)?
    } else {
        parse_kinds(&args.derived, Which::Verifiable)?
    };
    let repo = open(meta, blobs).await?;
    let opts = VerifyOptions {
        refs: args.refs,
        full: args.full,
        rehash: args.rehash,
        derived,
        sample: args.sample,
        max_problems: args.max_problems,
        signature_check: Some(signature_check()),
        blame_recompute: match args.blame_recompute {
            BlameRecomputeArg::Budget => BlameRecompute::Budget(BLAME_RECOMPUTE_BUDGET),
            BlameRecomputeArg::All => BlameRecompute::All,
        },
        blame_offset: args.blame_offset,
    };
    let report = integrity::verify(&repo, &opts, &Stderr).await?;
    let code = if report.ok() {
        EXIT_CLEAN
    } else {
        EXIT_PROBLEMS
    };
    if args.json {
        print_json(report.ok(), code, &report)?;
    } else {
        print_verify(&report);
    }
    Ok(code)
}

pub async fn run_repair(meta: &str, blobs: &str, args: RepairArgs) -> i32 {
    match repair_inner(meta, blobs, args).await {
        Ok(code) => code,
        Err(e) => {
            eprintln!("error: {e:#}");
            EXIT_COULD_NOT_RUN
        }
    }
}

fn print_rederive(r: &RederiveReport) {
    let verb = if r.dry_run { "would write" } else { "wrote" };
    outln!(
        "rederive{}: {} ({:.1}s)",
        if r.dry_run { " (dry run)" } else { "" },
        r.kinds.join(" "),
        r.elapsed_secs
    );
    for (kind, k) in &r.kind_reports {
        outln!(
            "  {kind:<18} examined {}, already right {}, {verb} {} missing and {} wrong, \
             could not recompute {}, subject gone {}",
            k.examined,
            k.matched,
            k.filled,
            k.overwritten,
            k.failed,
            k.skipped
        );
    }
    for n in &r.notes {
        outln!("note: {n}");
    }
    print_problems(&r.problems, r.problems_total);
    outln!(
        "result: {} row(s) {}, {} could not be recomputed",
        r.changed(),
        if r.dry_run { "to write" } else { "written" },
        r.failed()
    );
}

fn print_origin_repair(r: &integrity::OriginRepairReport) {
    let verb = if r.dry_run {
        "would rewrite"
    } else {
        "rewrote"
    };
    outln!(
        "rebased-origin-v1: {} rows, {} decode, {verb} {}, {} could not be repaired",
        r.examined,
        r.decoded,
        r.rewritten,
        r.failed.len()
    );
    for f in &r.failed {
        outln!("  {}: {}", f.copy, f.why);
    }
}

fn print_drop(r: &DropReport) {
    outln!(
        "drop{}: ({:.1}s)",
        if r.dry_run { " (dry run)" } else { "" },
        r.elapsed_secs
    );
    if r.copied > 0 {
        outln!(
            "  copied {} blob-trigrams-v1 row(s) to blob-trigrams-v2 first (ADR 0102)",
            r.copied
        );
    }
    for (kind, n) in &r.rows {
        outln!(
            "  {kind:<18} {n} row(s) {}",
            if r.dry_run {
                "would be deleted"
            } else {
                "deleted"
            }
        );
    }
    outln!("they derive again on demand");
}

/// `repair drop`'s fences around [`integrity::drop_kinds_holding`]: the
/// search retention's lease first (for search kinds), then the index
/// leases with their fence, then what is left of the fence for the
/// retention's former holder, and one more check of both. Every lease
/// taken is released, awaited, on every path, so a refused drop leaves
/// nothing for a server to wait out.
async fn drop_fenced(
    repo: &Repo,
    names: &[&str],
    dry_run: bool,
    fence: &IndexFenceArgs,
) -> anyhow::Result<DropReport> {
    // A drop racing derivation could leave rows whose ancestors' nodes
    // are gone: hold the index leases, after the fence.
    if fence.ignore_lease && !dry_run {
        anyhow::bail!(
            "--ignore-lease is not allowed with repair drop: dropping rows while a \
             server derives them can leave rows whose parents' rows are gone; stop the \
             server or switch it to --indexing off"
        );
    }
    // The search retention derives filters and rows too, under its own
    // lease, in any `--indexing` mode: exclude it as well, taken first so
    // the index fence counts towards its own.
    let retention = if !dry_run && retention::drop_excludes_retention(names) {
        Some(retention::DropFence::take(repo, retention::DROP_JOB).await?)
    } else {
        None
    };
    let release_retention = |r: Option<retention::DropFence>| async move {
        if let Some(r) = r {
            if let Err(e) = r.release().await {
                eprintln!("repair drop: warning: releasing the search retention lease: {e}");
            }
        }
    };
    let lease = if dry_run {
        None
    } else {
        match fence_indexes(repo, names, fence, "repair drop").await {
            Ok(l) => l,
            Err(e) => {
                release_retention(retention).await;
                return Err(e);
            }
        }
    };
    if let Some(r) = &retention {
        r.wait(fence.index_fence, &|m| eprintln!("repair drop: {m}"))
            .await;
    }
    let lost = match &lease {
        Some(l) => !l.still_held().await,
        None => false,
    } || retention.as_ref().is_some_and(|r| r.check().is_err());
    if lost {
        release_fence(lease, "repair drop").await;
        release_retention(retention).await;
        anyhow::bail!(
            "lost an index lease or the search retention lease before dropping; \
             nothing was deleted"
        );
    }
    // The library releases the retention lease however the drop ends.
    let report = integrity::drop_kinds_holding(repo, names, dry_run, &Stderr, retention).await;
    release_fence(lease, "repair drop").await;
    Ok(report?)
}

async fn repair_inner(meta: &str, blobs: &str, args: RepairArgs) -> anyhow::Result<i32> {
    match args.cmd {
        RepairCmd::Rederive {
            kinds: names,
            all: _,
            refs,
            dry_run,
            jobs,
            missing,
            json,
            fence,
        } => {
            let kinds = parse_kinds(&names, Which::Rederivable)?;
            let repo = open(meta, blobs).await?;
            // `--missing` derives what a lease holder would: take its
            // lease, so the two do not derive the same rows (ADR 0058).
            let lease = if missing {
                fence_indexes(&repo, &kinds, &fence, "repair rederive").await?
            } else {
                None
            };
            let opts = RederiveOptions {
                kinds,
                scope: if refs.is_empty() {
                    Scope::All
                } else {
                    Scope::Refs(refs)
                },
                dry_run,
                max_problems: 1000,
                jobs: jobs.map_or_else(leep_derive::default_derive_jobs, |j| j as usize),
                missing_only: missing,
            };
            let report = integrity::rederive(&repo, &opts, &Stderr).await;
            release_fence(lease, "repair rederive").await;
            let report = report?;
            let bad = report.failed() > 0 || (dry_run && report.changed() > 0);
            let code = if bad { EXIT_PROBLEMS } else { EXIT_CLEAN };
            if json {
                print_json(!bad, code, &report)?;
            } else {
                print_rederive(&report);
            }
            Ok(code)
        }
        RepairCmd::RebasedOrigin { dry_run, json } => {
            // Only metadata: the blob store is never read.
            check_exists(meta, None)?;
            let meta = crate::open_meta(meta).await.context("opening meta store")?;
            let repo = Repo::new(Arc::new(leep_core::memory::MemoryBlobStore::new()), meta);
            let report = integrity::repair_rebased_origins(&repo, dry_run).await?;
            let bad = !report.failed.is_empty() || (dry_run && report.rewritten > 0);
            let code = if bad { EXIT_PROBLEMS } else { EXIT_CLEAN };
            if json {
                print_json(!bad, code, &report)?;
            } else {
                print_origin_repair(&report);
            }
            Ok(code)
        }
        RepairCmd::Drop {
            kinds: names,
            dry_run,
            json,
            fence,
        } => {
            // Dropping needs only metadata; the blob store is never read.
            check_exists(meta, None)?;
            let meta = crate::open_meta(meta).await.context("opening meta store")?;
            let repo = Repo::new(Arc::new(leep_core::memory::MemoryBlobStore::new()), meta);
            let names: Vec<&str> = names.iter().map(String::as_str).collect();
            let report = drop_fenced(&repo, &names, dry_run, &fence).await?;
            if json {
                print_json(true, EXIT_CLEAN, &report)?;
            } else {
                print_drop(&report);
            }
            Ok(EXIT_CLEAN)
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use leep_core::{LeaseClaim, LeaseKey, LeaseTiming, MetaStore};
    use leep_derive::gc_lease::GcLease;
    use leep_derive::search::TREE_KIND;
    use std::time::Duration;

    /// A kind's absent rows read "not indexed", never "missing", which
    /// operators took for store damage.
    #[test]
    fn absent_derived_rows_read_as_not_indexed() {
        let s = leep_derive::integrity::KindStats {
            checked: 2637,
            missing: 1922,
            ..Default::default()
        };
        let line = derived_line("history-tree-v4", &s, "");
        assert!(line.contains("not indexed 1922"), "{line}");
        assert!(!line.contains("missing"), "{line}");
    }

    fn timing() -> LeaseTiming {
        LeaseTiming {
            ttl: Duration::from_secs(60),
            stale_after: Duration::from_secs(60),
        }
    }

    fn repo() -> (Repo, Arc<dyn MetaStore>) {
        let meta: Arc<dyn MetaStore> = Arc::new(leep_core::memory::MemoryMetaStore::new());
        let repo = Repo::new(
            Arc::new(leep_core::memory::MemoryBlobStore::new()),
            meta.clone(),
        );
        (repo, meta)
    }

    fn fence(index_fence: Duration) -> IndexFenceArgs {
        IndexFenceArgs {
            ignore_lease: false,
            index_fence,
        }
    }

    fn search_key() -> LeaseKey {
        LeaseKey::index(TREE_KIND)
    }

    /// The lease row of `key`, read at once: `None` if never taken.
    async fn row(meta: &Arc<dyn MetaStore>, key: &LeaseKey) -> Option<leep_core::Lease> {
        meta.lease(key, timing()).await.unwrap()
    }

    async fn live(meta: &Arc<dyn MetaStore>, key: &LeaseKey) -> bool {
        row(meta, key).await.is_some_and(|l| l.is_live())
    }

    /// Leave a released row behind, as a holder that ran once does.
    async fn ran_once(meta: &Arc<dyn MetaStore>, key: &LeaseKey) {
        let claim = LeaseClaim {
            key,
            holder: "former",
            address: "",
            protocol: 1,
            meta: "former",
        };
        let l = meta.acquire_lease(&claim, timing()).await.unwrap();
        assert!(meta.release_lease(key, "former", l.epoch).await.unwrap());
    }

    /// The retention lease is taken first: refused by a running pass, the
    /// drop never touches the index leases.
    #[tokio::test]
    async fn a_drop_refused_by_a_retention_pass_takes_no_index_lease() {
        let (repo, meta) = repo();
        let pass = GcLease::acquire_key(&meta, retention::lease_key(), "search-retention")
            .await
            .unwrap()
            .unwrap();
        let err = drop_fenced(&repo, &[TREE_KIND], false, &fence(Duration::ZERO))
            .await
            .unwrap_err();
        assert!(
            err.to_string().contains("search retention pass is running"),
            "{err}"
        );
        assert!(row(&meta, &search_key()).await.is_none());
        pass.release().await.unwrap();
    }

    /// Refused by a server's index lease, the drop gives the retention
    /// lease back before it returns.
    #[tokio::test]
    async fn a_drop_refused_by_an_index_lease_releases_the_retention_lease() {
        let (repo, meta) = repo();
        let claim = LeaseClaim {
            key: &search_key(),
            holder: "server",
            address: "http://server",
            protocol: 1,
            meta: "",
        };
        meta.acquire_lease(&claim, timing()).await.unwrap();
        let err = drop_fenced(&repo, &[TREE_KIND], false, &fence(Duration::ZERO))
            .await
            .unwrap_err();
        assert!(err.to_string().contains("index lease is held"), "{err}");
        assert!(row(&meta, &retention::lease_key()).await.is_some());
        assert!(!live(&meta, &retention::lease_key()).await);
    }

    /// A drop the library refuses (a kind that cannot be dropped) gives
    /// both leases back before it returns.
    #[tokio::test]
    async fn a_drop_the_library_refuses_releases_every_lease() {
        let (repo, meta) = repo();
        let err = drop_fenced(
            &repo,
            &[TREE_KIND, "no-such-kind"],
            false,
            &fence(Duration::ZERO),
        )
        .await
        .unwrap_err();
        assert!(err.to_string().contains("no-such-kind"), "{err}");
        assert!(row(&meta, &retention::lease_key()).await.is_some());
        assert!(!live(&meta, &retention::lease_key()).await);
        assert!(row(&meta, &search_key()).await.is_some());
        assert!(!live(&meta, &search_key()).await);
    }

    /// Both leases had a former holder: the retention fence counts from
    /// when its lease was taken, before the index fence, so the drop waits
    /// one fence in all, not two.
    #[tokio::test(start_paused = true)]
    async fn the_retention_fence_overlaps_the_index_fence() {
        let (repo, meta) = repo();
        ran_once(&meta, &retention::lease_key()).await;
        ran_once(&meta, &search_key()).await;
        let f = Duration::from_secs(30);
        let started = tokio::time::Instant::now();
        drop_fenced(&repo, &[TREE_KIND], false, &fence(f))
            .await
            .unwrap();
        let took = started.elapsed();
        assert!(took >= f && took < 2 * f, "{took:?}");
        assert!(!live(&meta, &retention::lease_key()).await);
        assert!(!live(&meta, &search_key()).await);
    }

    /// With no former index holder the index lease waits nothing, and the
    /// retention lease, which had one, waits the whole fence.
    #[tokio::test(start_paused = true)]
    async fn the_retention_fence_waits_for_its_former_holder() {
        let (repo, meta) = repo();
        ran_once(&meta, &retention::lease_key()).await;
        let f = Duration::from_secs(30);
        let started = tokio::time::Instant::now();
        drop_fenced(&repo, &[TREE_KIND], false, &fence(f))
            .await
            .unwrap();
        assert!(started.elapsed() >= f, "{:?}", started.elapsed());
        // Neither ever held: no wait at all.
        let (repo, _) = self::repo();
        let started = tokio::time::Instant::now();
        drop_fenced(&repo, &[TREE_KIND], false, &fence(f))
            .await
            .unwrap();
        assert!(started.elapsed() < Duration::from_secs(1));
    }

    /// The retention lease lost during the fence (taken over by another
    /// holder): the drop deletes nothing and gives the index lease back.
    #[tokio::test(start_paused = true)]
    async fn a_retention_lease_lost_during_the_fence_drops_nothing() {
        let (repo, meta) = repo();
        ran_once(&meta, &retention::lease_key()).await;
        let thief = {
            let meta = meta.clone();
            tokio::spawn(async move {
                let key = retention::lease_key();
                loop {
                    if let Some(l) = meta.lease(&key, timing()).await.unwrap() {
                        if l.is_live() && l.meta == retention::DROP_JOB {
                            meta.release_lease(&key, &l.holder, l.epoch).await.unwrap();
                            let claim = LeaseClaim {
                                key: &key,
                                holder: "thief",
                                address: "",
                                protocol: 1,
                                meta: "search-retention",
                            };
                            meta.acquire_lease(&claim, timing()).await.unwrap();
                            return;
                        }
                    }
                    tokio::time::sleep(Duration::from_millis(1)).await;
                }
            })
        };
        let err = drop_fenced(&repo, &[TREE_KIND], false, &fence(Duration::from_secs(30)))
            .await
            .unwrap_err();
        thief.await.unwrap();
        assert!(err.to_string().contains("nothing was deleted"), "{err}");
        assert!(!live(&meta, &search_key()).await);
        let held = row(&meta, &retention::lease_key()).await.unwrap();
        assert_eq!(held.holder, "thief");
        assert!(held.is_live());
    }
}
