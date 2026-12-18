//! Command line.

use std::path::PathBuf;
use std::time::Duration;

use clap::Parser;

use crate::util::parse_duration;

fn dur(s: &str) -> Result<Duration, String> {
    parse_duration(s)
}

fn seed(s: &str) -> Result<u64, String> {
    match s.strip_prefix("0x") {
        Some(h) => u64::from_str_radix(h, 16).map_err(|e| e.to_string()),
        None => s
            .parse()
            .map_err(|e: std::num::ParseIntError| e.to_string()),
    }
}

/// Soak test for leep-server: an agent swarm lands changes against a real
/// server while operators run GC and index warmups, invariants are checked
/// continuously, and performance and resource trends are recorded.
#[derive(Parser, Debug, Clone)]
#[command(name = "leep-soak", version, about)]
pub struct Args {
    /// How long the swarm runs (`90s`, `2m`, `1h`, `8h`). Setup and the final
    /// checks come on top.
    #[arg(long, default_value = "2m", value_parser = dur)]
    pub duration: Duration,
    /// Simulated agents that use the HTTP API directly.
    #[arg(long, default_value_t = 50)]
    pub agents: usize,
    /// Agents that drive real `leep` processes (init, sync, commit, land,
    /// branch, merge, revert, cherry-pick, rebase).
    #[arg(long, default_value_t = 2)]
    pub cli_agents: usize,
    /// Seed of the workload plan (decimal or 0x hex). The plan is
    /// reproducible; thread and process scheduling is not.
    #[arg(long, default_value = "1", value_parser = seed)]
    pub seed: u64,
    /// Report directory (default: soak-out/<time>).
    #[arg(long)]
    pub out: Option<PathBuf>,
    /// Keep the database, blobs and working copies after the run.
    #[arg(long)]
    pub keep_data: bool,
    /// Directory holding `leep` and `leep-server` (default: next to this
    /// binary).
    #[arg(long)]
    pub bin_dir: Option<PathBuf>,

    /// Postgres admin URL; a throwaway database is created in it and dropped
    /// at the end. Falls back to LEEP_TEST_POSTGRES_URL.
    #[arg(long, env = "LEEP_SOAK_POSTGRES_URL", hide_env_values = true)]
    pub postgres_url: Option<String>,
    /// Use SQLite metadata even when a Postgres URL is available.
    #[arg(long)]
    pub sqlite: bool,

    /// Connect to a running server instead of starting one. Without
    /// --meta/--blobs there is no GC, and without --pid and --metrics-url
    /// no resource trends; the release flow and chaos need an owned server.
    #[arg(long)]
    pub server: Option<String>,
    /// With --server whose `main` already exists (say, an imported git
    /// history), land the synthetic files on top of it so the swarm runs
    /// against that history. Their paths are `src/`, `docs/` and `assets/`.
    #[arg(long, requires = "server")]
    pub seed_on_existing: bool,
    /// Bearer token for --server (write role).
    #[arg(long, env = "LEEP_TOKEN", hide_env_values = true)]
    pub token: Option<String>,
    /// Prometheus URL of --server (for example http://127.0.0.1:9187/metrics).
    #[arg(long)]
    pub metrics_url: Option<String>,
    /// Process id of --server, for RSS and CPU trends.
    #[arg(long)]
    pub pid: Option<u32>,
    /// Metadata store URL of --server, for GC, derive-search and DB size.
    #[arg(long)]
    pub meta: Option<String>,
    /// Blob store URL of --server, for GC; a file:// URL also gives blob size.
    #[arg(long)]
    pub blobs: Option<String>,

    /// Files in the synthetic repository (a tenth are docs, some binary).
    #[arg(long, default_value_t = 3000)]
    pub files: usize,
    /// Mean think time between an agent's iterations. Lands to one ref are
    /// serialized, so N agents with a shorter think time than N times the
    /// cost of one land only queue; see docs/OPERATIONS.md for sizing.
    #[arg(long, default_value = "6s", value_parser = dur)]
    pub think: Duration,
    /// Server blob cache (`--cache-bytes`) in MiB. Small on purpose: a cache
    /// that is still filling looks like a leak, so it should be full early.
    #[arg(long, default_value_t = 32)]
    pub cache_mib: u64,
    /// The server's `--derive-cache-bytes`, in MiB. Small, as the blob
    /// cache is, so the run spends most of its time with full caches that
    /// evict, which is where reads of an evicted tree break.
    #[arg(long, default_value_t = 64)]
    pub derive_cache_mib: u64,
    /// Server --request-timeout.
    #[arg(long, default_value = "8s", value_parser = dur)]
    pub request_timeout: Duration,
    /// Interval between fenced GCs (0 disables; default scales with the
    /// duration).
    #[arg(long, value_parser = dur)]
    pub gc_interval: Option<Duration>,
    /// After every blob GC, also run the changeset sweep
    /// (`gc --unreachable`, ADR 0059) with the soak's grace and fence, and
    /// check nothing reachable went.
    #[arg(long)]
    pub sweep_changesets: bool,
    /// Interval between `derive-search main` warmups (0 disables).
    #[arg(long, value_parser = dur)]
    pub derive_interval: Option<Duration>,
    /// Interval between `leep-server backup` runs beside the swarm (0 or
    /// unset: none). With any backups, the run ends with a quiet backup that is
    /// restored into scratch SQLite and file stores and verified (ADR 0026).
    #[arg(long, value_parser = dur)]
    pub backup_interval: Option<Duration>,
    /// Keep the swarm running past --duration until this many backups
    /// beside it have sealed, for at most --max-overrun: on a slow machine a
    /// short run may otherwise end before its first one.
    #[arg(long, default_value_t = 0)]
    pub min_backups: u64,
    /// The longest --min-backups may extend the run.
    #[arg(long, default_value = "2m", value_parser = dur)]
    pub max_overrun: Duration,
    /// Restart the server during the run: graceful SIGTERM, and now and then
    /// SIGKILL. 5xx and dropped connections inside a restart are attributed.
    #[arg(long)]
    pub chaos: bool,
    /// Restarts when --chaos is set.
    #[arg(long, default_value_t = 4)]
    pub chaos_restarts: usize,
    /// Server --rate-limit (requests per second per token); pressure test.
    #[arg(long)]
    pub rate_limit: Option<f64>,
    /// Server --rate-burst.
    #[arg(long)]
    pub rate_burst: Option<f64>,
    /// Server --max-concurrent-per-token.
    #[arg(long)]
    pub max_concurrent: Option<u32>,
    /// No signing, review or release flow (an owned server then also has no
    /// token per agent, so request limits apply per address).
    #[arg(long)]
    pub no_policy: bool,

    /// Seconds between invariant checks.
    #[arg(long, default_value = "20s", value_parser = dur)]
    pub check_interval: Duration,
    /// Seconds between metric and resource samples.
    #[arg(long, default_value = "10s", value_parser = dur)]
    pub sample_interval: Duration,
    /// An agent that makes no progress for this long is a deadlock.
    #[arg(long, default_value = "120s", value_parser = dur)]
    pub stall_timeout: Duration,

    /// Fail when the client-side p99 of land requests exceeds this.
    #[arg(long, default_value = "5s", value_parser = dur)]
    pub max_land_p99: Duration,
    /// Fail when the server's RSS grows faster than this (MiB per hour,
    /// linear fit over the second half of the run, last server incarnation).
    /// Unset, the slope is reported but not judged: within hours it measures
    /// caches filling to their limits, not leaks. `--max-held-kib-per-land`
    /// and `--max-rss-over-bounds-mib` judge memory instead.
    #[arg(long)]
    pub max_rss_slope_mib_h: Option<f64>,
    /// Fail when the server's RSS at the end of the run exceeds what its
    /// bounded parts may take by more than this many MiB. The bounds are
    /// every derive cache's limit and the derived segment indexes, from the
    /// server's gauges, plus `--cache-mib`, the 64 MiB pack cache and the
    /// 64 MiB of freed memory the server's malloc trim leaves. The allowance
    /// covers the rest: request bodies, connections, the pack index, and
    /// what grows with history until its entry bounds fill. Hour-long runs
    /// with the trim on ended 20 MiB under (default caches) to 270 MiB over
    /// (`--derive-cache-mib 64`).
    #[arg(long, default_value_t = 384.0)]
    pub max_rss_over_bounds_mib: f64,
    /// Shortest second half (seconds) over which the RSS slope is judged;
    /// shorter runs only report it.
    #[arg(long, default_value_t = 300)]
    pub rss_min_window_secs: u64,
    /// Fail when the server's memory outside its bounded caches grows by
    /// more than this many KiB per acknowledged land over the second half of
    /// the run (`leep_malloc_bytes{state="used"}` less the derive, blob and
    /// pack caches). Not judged without that gauge, which only Linux with
    /// glibc has; the summary then says "not judged" and why.
    /// A 30-minute run reads 14 to 18 here while caches bounded by entries
    /// fill, an hour-long one 8 to 10.
    #[arg(long, default_value_t = 24.0)]
    pub max_held_kib_per_land: f64,
    /// Fail when that same memory grows faster than this many MiB per hour
    /// over the second half: per land, a steady leak hides behind a high
    /// land rate. Hour-long runs at 50 agents read 110 to 130 MiB/h, nearly
    /// all of it caches bounded by entries filling and indexes that grow
    /// with history (OPERATIONS, "Soak tests").
    #[arg(long, default_value_t = 160.0)]
    pub max_held_mib_h: f64,
    /// Shortest second half (seconds) over which `--max-held-mib-h` is
    /// judged: in a shorter run the caches bounded by entries are still
    /// filling fast (a 30-minute run reads about 200 MiB/h).
    #[arg(long, default_value_t = 1800)]
    pub held_slope_min_window_secs: u64,
    /// Fail when `leep_blob_store_size_ratio` (blob store bytes over the
    /// logical bytes they hold, ADR 0100) exceeds this in the second half of
    /// the run, once the automatic delta repack has run (ADR 0101): it
    /// stopped keeping up, or stopped compressing. Not judged if no
    /// automatic repack ran. The soak's files are small and its tree nodes
    /// mostly hashes, so it settles near 0.7; a store nothing compresses
    /// reads about 1.
    #[arg(long, default_value_t = 0.9)]
    pub max_blob_store_ratio: f64,
    /// The server's `--auto-repack-max-age`: shorter than its default (30
    /// minutes) so the automatic delta repack runs within a soak.
    #[arg(long, default_value = "2m")]
    pub auto_repack_max_age: String,
    /// The server's `--derived-segments` (ADR 0104). Not `off`, the harness
    /// also gives it small limits and passes every 5 s, so seals, merges and
    /// (in `retire`) row deletions happen under load; a run of a minute or
    /// more fails unless a pass sealed and, in `retire` and a run of four
    /// minutes or more, deleted rows (they are kept two minutes, see
    /// `report::RETIRE_AFTER_SECS`; shorter runs say retirement was not
    /// judged).
    #[arg(long, default_value = "retire")]
    pub derived_segments: String,
    /// An earlier report.json to compare against.
    #[arg(long)]
    pub baseline: Option<PathBuf>,
    /// With --baseline: tolerated factor for land p99 growth and throughput
    /// loss.
    #[arg(long, default_value_t = 1.5)]
    pub max_regression: f64,
    /// Keep running after the first violation instead of stopping at once.
    #[arg(long)]
    pub no_fail_fast: bool,
}

impl Args {
    pub fn gc_every(&self) -> Option<Duration> {
        interval(self.gc_interval, self.duration, 3, 60, 1800)
    }

    /// Off unless asked for: a backup copies the whole store each time.
    pub fn backup_every(&self) -> Option<Duration> {
        self.backup_interval.filter(|d| !d.is_zero())
    }

    pub fn derive_every(&self) -> Option<Duration> {
        interval(self.derive_interval, self.duration, 8, 30, 600)
    }
}

fn interval(
    set: Option<Duration>,
    total: Duration,
    parts: u32,
    lo: u64,
    hi: u64,
) -> Option<Duration> {
    match set {
        Some(d) if d.is_zero() => None,
        Some(d) => Some(d),
        None => Some((total / parts).clamp(Duration::from_secs(lo), Duration::from_secs(hi))),
    }
}

#[cfg(test)]
mod help_env_tests {
    use super::*;

    /// Every option whose environment variable can hold a credential hides
    /// its value in `--help` (clap prints it otherwise), in every
    /// subcommand; a new one fails here until it sets `hide_env_values` or
    /// `leep_core::help_env` lists it as no secret.
    #[test]
    fn options_reading_a_credential_hide_their_value_in_help() {
        fn walk(c: &clap::Command, path: &str, seen: &mut Vec<String>, bad: &mut Vec<String>) {
            for a in c.get_arguments() {
                let Some(env) = a.get_env() else { continue };
                let env = env.to_string_lossy();
                if leep_core::help_env::env_value_is_secret(&env) {
                    seen.push(env.to_string());
                    if !a.is_hide_env_values_set() {
                        bad.push(format!("{path} --{} ({env})", a.get_id()));
                    }
                }
            }
            for s in c.get_subcommands() {
                walk(s, &format!("{path} {}", s.get_name()), seen, bad);
            }
        }
        let (mut seen, mut bad) = (Vec::new(), Vec::new());
        walk(
            &<Args as clap::CommandFactory>::command(),
            "leep-soak",
            &mut seen,
            &mut bad,
        );
        assert!(
            bad.is_empty(),
            "options showing a credential in --help: {bad:?}"
        );
        seen.sort();
        seen.dedup();
        assert_eq!(
            seen,
            ["LEEP_SOAK_POSTGRES_URL", "LEEP_TOKEN"],
            "the credential options this binary has"
        );
    }
}
