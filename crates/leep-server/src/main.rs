//! `leep-server` binary: wires stores from URLs and serves the HTTP API.

// Output goes through `leep_core::outln!`, which exits quietly when the
// reader of stdout has gone instead of panicking like `println!`.
#![warn(clippy::print_stdout)]

use std::net::SocketAddr;
use std::sync::Arc;

use anyhow::Context;
use clap::{Parser, Subcommand};
use leep_core::outln;
use leep_core::BlobStore;
use leep_derive::Repo;
use leep_server::auth::{self, Role};
use leep_server::limits::Defaults as LimitDefaults;
use leep_server::reload::{ConfigHandle, ReloadSources, RuntimeConfig};
use leep_store::CachedBlobStore;
use tracing_subscriber::fmt::writer::BoxMakeWriter;
use tracing_subscriber::EnvFilter;

mod backup_cli;
mod index_reviews_cli;
mod index_squash_holds_cli;
mod repack_cli;
mod repair;
mod sweep_cli;
mod upgrade_cli;

/// The base of the checkout this is built in (`build.rs`). Read in the
/// binary and not the library, so a commit, which moves it, relinks only
/// this binary.
#[cfg(leep_checkout)]
const CHECKOUT: Option<[u8; 12]> = leep_core::build::checkout_base(include_bytes!(
    // Not found? The checkout is gone: `touch crates/leep-server/build.rs`.
    concat!(env!("CARGO_MANIFEST_DIR"), "/../../.leep/state.json")
));
#[cfg(not(leep_checkout))]
const CHECKOUT: Option<[u8; 12]> = None;

/// `--version`, as `leep --version` says it: the build's source label, or
/// else the base of the checkout it was built in, so an operator can tell
/// which build runs. The metric, the version header and backups never show
/// a checkout: it is a weaker claim than a source (`leep_core::build`).
fn version() -> &'static str {
    static VERSION: std::sync::OnceLock<String> = std::sync::OnceLock::new();
    VERSION.get_or_init(|| {
        leep_core::build::describe(
            env!("CARGO_PKG_VERSION"),
            option_env!("LEEP_BUILD_SOURCE"),
            option_env!("LEEP_BUILD_DATE"),
            CHECKOUT.as_ref().and_then(|c| std::str::from_utf8(c).ok()),
        )
    })
}

/// Which store settings came from neither a flag nor the environment.
#[derive(Clone, Copy, Debug, Default)]
struct DefaultStores {
    meta: bool,
    blobs: bool,
}

#[derive(Parser)]
#[command(version = leep_core::build_version!(), about = "Leep HTTP server")]
// `small` and `quick` may be given together; `retire_after` needs either.
#[command(group(clap::ArgGroup::new("debug_segments_limits").multiple(true)))]
struct Args {
    /// Address to listen on.
    #[arg(long, env = "LEEP_LISTEN", default_value = "127.0.0.1:7070")]
    listen: SocketAddr,
    /// Metadata store URL (sqlite:, postgres://, mem://).
    #[arg(
        long,
        global = true,
        env = "LEEP_META",
        default_value = "sqlite://./leep-data/meta.db?mode=rwc"
    )]
    meta: String,
    /// Blob store URL (file://, s3://, mem://).
    #[arg(
        long,
        global = true,
        env = "LEEP_BLOBS",
        default_value = "file://./leep-data/blobs"
    )]
    blobs: String,
    /// Whether `meta` and `blobs` are the built-in defaults, set by nobody.
    #[arg(skip)]
    default_stores: DefaultStores,
    /// Refuse to start (or run gc, derive-search) when schema migrations are
    /// pending, instead of applying them; run `leep-server migrate` first. A
    /// database newer than this binary is refused either way.
    #[arg(
        long,
        global = true,
        env = "LEEP_NO_MIGRATE",
        value_parser = clap::builder::BoolishValueParser::new(),
    )]
    no_migrate: bool,
    /// In-memory blob cache size in bytes; 0 disables it.
    #[arg(long, default_value_t = 256 * 1024 * 1024)]
    cache_bytes: usize,
    /// Bytes of zstd frames kept in memory for blob batches (ADR 0148), so
    /// clones after the first are not compressed again. Least recently
    /// used first, but entries used in the last 5 minutes stay; a frame
    /// over an eighth of it is not kept. 0 turns it off.
    #[arg(
        long,
        env = "LEEP_BATCH_FRAME_CACHE_BYTES",
        default_value_t = leep_server::DEFAULT_FRAME_CACHE_BYTES
    )]
    batch_frame_cache_bytes: usize,
    /// Most connections this process opens to a Postgres metadata store
    /// (SQLite ignores it). Every server and tool has its own pool, so keep
    /// their sum under the database's max_connections.
    #[arg(
        long,
        global = true,
        env = "LEEP_META_POOL_SIZE",
        default_value_t = leep_meta::DEFAULT_POSTGRES_POOL_SIZE,
        value_parser = clap::value_parser!(u32).range(1..=10_000),
    )]
    meta_pool_size: u32,
    /// Postgres connections reserved, beyond --meta-pool-size, for land
    /// leaders and their ref moves (ADR 0067), so request handlers holding
    /// every connection of the shared pool cannot queue the lands they wait
    /// for. Default: an eighth of --meta-pool-size, at least 4. 0 reserves
    /// none (leaders share the pool). Opened on first use beyond
    /// --meta-pool-min; SQLite ignores it.
    #[arg(
        long,
        global = true,
        env = "LEEP_META_LAND_POOL_SIZE",
        value_parser = clap::value_parser!(u32).range(0..=10_000),
    )]
    meta_land_pool_size: Option<u32>,
    /// Postgres connections reserved, beyond --meta-pool-size, for the
    /// index warmer (ADR 0073), so queries scanning past a lagging index
    /// cannot starve the passes that close the lag. Default: a sixteenth of
    /// --meta-pool-size, at least 4. 0 reserves none (the warmer shares the
    /// pool). Opened on first use beyond the one of --meta-pool-min;
    /// SQLite ignores it.
    #[arg(
        long,
        global = true,
        env = "LEEP_META_INDEX_POOL_SIZE",
        value_parser = clap::value_parser!(u32).range(0..=10_000),
    )]
    meta_index_pool_size: Option<u32>,
    /// Postgres connections the server opens at startup and keeps open
    /// (ADR 0084), so its first requests, and the first after a quiet
    /// spell, do not wait for connections: this many of --meta-pool-size
    /// and of the land reserve, and one each of the index and lease pools.
    /// Every server holds them, idle or not. 0 opens connections on first
    /// use. Commands such as gc and migrate always do; SQLite ignores it.
    #[arg(
        long,
        env = "LEEP_META_POOL_MIN",
        default_value_t = leep_meta::DEFAULT_SERVER_POOL_MIN,
        value_parser = clap::value_parser!(u32).range(0..=10_000),
    )]
    meta_pool_min: u32,
    /// Bytes the in-memory caches of derived indexes (path history, trees,
    /// search's directory filters, filtered log) may hold; the ancestry and
    /// skiplist caches scale with it. Separate from --cache-bytes, which
    /// caches blobs.
    #[arg(
        long,
        global = true,
        env = "LEEP_DERIVE_CACHE_BYTES",
        default_value_t = leep_derive::DEFAULT_CACHE_BYTES
    )]
    derive_cache_bytes: usize,
    /// Give memory malloc keeps after it was freed back to the kernel once
    /// more than this many bytes of it are resident, looked at every 10 s; 0
    /// leaves it to malloc. Linux with glibc only.
    #[arg(long, env = "LEEP_MALLOC_TRIM_BYTES", default_value_t = 64 << 20)]
    malloc_trim_bytes: u64,
    /// Abort requests that run longer than this (0, 90s, 5m); 0 disables the
    /// bound. `gc --fence` must exceed it plus --meta-statement-timeout; `gc`
    /// warns when the values it is given do not.
    #[arg(long, global = true, env = "LEEP_REQUEST_TIMEOUT", default_value = "5m", value_parser = parse_grace)]
    request_timeout: std::time::Duration,
    /// Time a client has to send a complete request head, counted from when
    /// its connection opens and, on HTTP/1.1, from the end of its previous
    /// request, so it also closes keep-alive connections idle that long
    /// (0, 10s, 30s); 0 turns it off.
    #[arg(long, env = "LEEP_HEADER_READ_TIMEOUT", default_value = "30s", value_parser = parse_grace)]
    header_read_timeout: std::time::Duration,
    /// Close a connection that has had no request in progress for this long
    /// (HTTP/2 gets a GOAWAY; HTTP/1.1 connections already close after
    /// --header-read-timeout without a new request); 0 turns it off.
    #[arg(long, env = "LEEP_IDLE_TIMEOUT", default_value = "2m", value_parser = parse_grace)]
    idle_timeout: std::time::Duration,
    /// Time a request body may deliver nothing, or a client may read nothing
    /// of a response, before the request fails and its connection closes.
    /// This releases what the request holds (a read-class permit, a token's
    /// concurrency slot) when a client stops reading; 0 turns it off.
    #[arg(long, env = "LEEP_BODY_IDLE_TIMEOUT", default_value = "60s", value_parser = parse_grace)]
    body_idle_timeout: std::time::Duration,
    /// Most connections served at once, or off. A further one takes the slot
    /// of a connection idle for 5 s, or waits in the listen backlog.
    #[arg(long, env = "LEEP_MAX_CONNECTIONS", default_value = "10000", value_parser = parse_count_or_off)]
    max_connections: CountOrOff,
    /// Bound on each statement the server sends to a Postgres metadata store
    /// (its `statement_timeout`), so a query whose request was cut off by
    /// --request-timeout does not run on in the database (0, 30s, 5m). Lease
    /// calls and migrations are not bounded; SQLite ignores it. Default:
    /// --request-timeout plus 5s, none when that is 0; 0 turns it off.
    #[arg(long, global = true, env = "LEEP_META_STATEMENT_TIMEOUT", value_parser = parse_grace)]
    meta_statement_timeout: Option<std::time::Duration>,
    /// How long `GET /v1/ready` waits for each store (metadata and blobs,
    /// checked concurrently) before reporting it down (500ms, 2s).
    #[arg(long, env = "LEEP_READY_TIMEOUT", default_value = "2s", value_parser = parse_ready_timeout)]
    ready_timeout: std::time::Duration,
    /// How often to read the ref log for moved refs and derive their indexes
    /// in the background (ADR 0028, ADR 0058), so queries find them ready;
    /// every ref is also listed every 5 s. 0 turns warming off and indexes
    /// are derived by the first query that needs them.
    #[arg(long, env = "LEEP_WARM_INTERVAL", default_value = "250ms", value_parser = parse_interval)]
    warm_interval: std::time::Duration,
    /// Also warm the code-search index of each ref head.
    #[arg(
        long,
        env = "LEEP_WARM_SEARCH",
        default_value_t = true,
        action = clap::ArgAction::Set,
        value_parser = clap::builder::BoolishValueParser::new(),
    )]
    warm_search: bool,
    /// Files whose blames are kept current as changes land (ADR 0083):
    /// those blamed most recently, up to this many, each forgotten after 30
    /// minutes without a blame. For each landed changeset that writes one,
    /// a background loop extends its cached blame by one line diff, so the
    /// next blame of it answers from the cache. 0 turns it off. Runs every
    /// --warm-interval, in every --indexing mode (the rows are caches of this
    /// server's own blames), and takes a `blame` read permit per pass.
    #[arg(long, env = "LEEP_WARM_BLAME_PATHS", default_value_t = leep_derive::blame_warm::TRACKED_PATHS)]
    warm_blame_paths: usize,
    /// Largest version of a file, in bytes, that a blame compares. A blame
    /// of a larger file is refused (400) unless its blame is cached; a blame
    /// that meets one further down its history credits that version's
    /// lines to the version made from it and says so in `cut` (ADR 0065).
    #[arg(long, env = "LEEP_BLAME_MAX_BYTES", default_value_t = leep_derive::BlameLimits::BYTES)]
    blame_max_bytes: u64,
    /// Largest version of a file, in lines, that a blame compares; as
    /// --blame-max-bytes.
    #[arg(long, env = "LEEP_BLAME_MAX_LINES", default_value_t = leep_derive::BlameLimits::LINES)]
    blame_max_lines: usize,
    /// Memory blame replays may reserve at once, in bytes (ADR 0065); 0
    /// turns the budget off. A replay estimated past 16 MiB reserves its
    /// estimate first: a detached blame waits for it (giving its `blame`
    /// read permit back meanwhile), one run in its request is refused with
    /// 503, and the warmer skips the file.
    #[arg(long, env = "LEEP_BLAME_MEMORY", default_value_t = 1 << 30)]
    blame_memory: u64,
    /// Bytes of open review refs' changed paths kept in memory for overlap
    /// notices (ADR 0140): a land on a `review/` ref hears of others that
    /// change its files. Least recently used refs go first; a ref not held
    /// is worked out again in the background. 0 turns the notices off.
    #[arg(long, env = "LEEP_REVIEW_OVERLAP_CACHE_BYTES", default_value_t = leep_derive::review_overlaps::DEFAULT_CACHE_BYTES)]
    review_overlap_cache_bytes: usize,
    /// Changesets a derivation of a missing range (the warmer's catch-up, or
    /// the first query over un-derived history) works on at once (ADR 0050).
    /// Default: the cores, up to 8.
    #[arg(long, env = "LEEP_DERIVE_JOBS", value_parser = clap::value_parser!(u32).range(1..=256))]
    derive_jobs: Option<u32>,
    /// Ceiling on every request body, in bytes; --max-blob-bytes and
    /// --max-json-body-bytes are lower and apply first.
    #[arg(long, env = "LEEP_MAX_BODY_BYTES", default_value_t = leep_server::DEFAULT_MAX_BODY_BYTES)]
    max_body_bytes: usize,
    /// Largest blob upload (`PUT /v1/blobs/{hash}`, one file's contents) in
    /// bytes; larger is 413.
    #[arg(long, env = "LEEP_MAX_BLOB_BYTES", default_value_t = leep_server::limits::DEFAULT_MAX_BLOB_BYTES)]
    max_blob_bytes: usize,
    /// Largest body of every other request (JSON: changesets, lands, ref
    /// updates) in bytes; larger is 413.
    #[arg(long, env = "LEEP_MAX_JSON_BODY_BYTES", default_value_t = leep_server::limits::DEFAULT_MAX_JSON_BODY_BYTES)]
    max_json_body_bytes: usize,
    /// Bytes of request body all requests in flight may hold together; a
    /// request that would go over is refused with 503 and Retry-After. A
    /// request counts its Content-Length, or its route's cap without one.
    #[arg(long, env = "LEEP_MAX_INFLIGHT_BYTES", default_value_t = leep_server::limits::DEFAULT_MAX_INFLIGHT_BYTES)]
    max_inflight_bytes: usize,
    /// Requests per second each token may make, counted separately for reads
    /// and writes (anonymous mode: per client address). Off when unset; a
    /// token entry's `rate` overrides it.
    #[arg(long, env = "LEEP_RATE_LIMIT")]
    rate_limit: Option<f64>,
    /// Requests a token may make at once before --rate-limit applies.
    /// Defaults to the rate rounded up. Needs --rate-limit.
    #[arg(long, env = "LEEP_RATE_BURST")]
    rate_burst: Option<u32>,
    /// Requests each token may have in flight; more get 429. Off when unset;
    /// a token entry's `concurrency` overrides it.
    #[arg(long, env = "LEEP_MAX_CONCURRENT_PER_TOKEN")]
    max_concurrent_per_token: Option<usize>,
    /// What all the agents spawned below one token may use together, in
    /// multiples of --rate-limit, --rate-burst and
    /// --max-concurrent-per-token, or `unlimited`; a token entry's
    /// `agents_limit_factor` overrides it. Default 10.
    #[arg(long, env = "LEEP_AGENTS_LIMIT_FACTOR")]
    agents_limit_factor: Option<leep_server::limits::Quota>,
    /// Maximum request body size in bytes for `read` tokens, which should not
    /// upload; a token entry's `max_body` overrides it. Needs --tokens-file.
    /// Defaults to 1 MiB when there is one.
    #[arg(long, env = "LEEP_READ_MAX_BODY_BYTES")]
    read_max_body_bytes: Option<usize>,
    /// JSON file of `blake3:` token digests; enables authentication. Read at
    /// startup and again on SIGHUP.
    #[arg(long, env = "LEEP_TOKENS_FILE")]
    tokens_file: Option<std::path::PathBuf>,
    /// Serve without authentication on an address other hosts can reach.
    /// Without it, a non-loopback --listen needs --tokens-file.
    #[arg(
        long,
        env = "LEEP_INSECURE_NO_AUTH",
        value_parser = clap::builder::BoolishValueParser::new(),
    )]
    insecure_no_auth: bool,
    /// JSON file of trusted Ed25519 author keys (`ed25519:<hex>`); enables
    /// `POST /v1/changesets/{id}/signatures`. Read at startup and on SIGHUP.
    #[arg(long, env = "LEEP_SIGNING_KEYS_FILE")]
    signing_keys_file: Option<std::path::PathBuf>,
    /// Refuse to land onto this ref unless every changeset it would add is
    /// signed by a trusted key. Repeatable; the environment variable takes a
    /// comma-separated list. Needs --signing-keys-file.
    #[arg(long, env = "LEEP_REQUIRE_SIGNATURES", value_delimiter = ',')]
    require_signatures: Vec<String>,
    /// JSON review policy: refs that require review and the auto-approval
    /// rules (`comment_only`, `whitespace_only`, `docs_only`). Its `refs` are
    /// protected as if listed in --require-review. Needs --tokens-file. Read
    /// at startup and on SIGHUP.
    #[arg(long, env = "LEEP_REVIEW_POLICY_FILE")]
    review_policy_file: Option<std::path::PathBuf>,
    /// JSON checks policy: per ref, the checks (CI) that must all pass
    /// before the server moves the ref's known-good `green/<ref>` there
    /// (ADR 0091); `patterns` (such as `review/*`) only report missing
    /// checks. Needs --tokens-file, whose `checks` say which tokens may
    /// post which results. Read at startup and on SIGHUP.
    #[arg(long, env = "LEEP_CHECKS_POLICY_FILE")]
    checks_policy_file: Option<std::path::PathBuf>,
    /// Refuse to land onto this ref unless every changeset it would add is
    /// approved by the owners of the paths it changes. Repeatable; the
    /// environment variable takes a comma-separated list. Needs --tokens-file.
    #[arg(long, env = "LEEP_REQUIRE_REVIEW", value_delimiter = ',')]
    require_review: Vec<String>,
    /// Protect this ref without requiring signatures or review: it only
    /// moves forward (a land, or a fast-forward through `POST /v1/refs`)
    /// and cannot be deleted through the API. Refs listed in
    /// --require-signatures, --require-review or the review policy are
    /// already protected. Repeatable; the environment variable takes a
    /// comma-separated list.
    #[arg(long = "protect-ref", env = "LEEP_PROTECT_REFS", value_delimiter = ',')]
    protect_refs: Vec<String>,
    /// Without --tokens-file, requests must name `localhost` or an IP
    /// address as their host; this accepts another name too, such as the
    /// service name other containers reach the server by. Repeatable; the
    /// environment variable takes a comma-separated list.
    #[arg(long = "allow-host", env = "LEEP_ALLOW_HOSTS", value_delimiter = ',')]
    allow_hosts: Vec<String>,
    /// Serve Prometheus metrics on this address (`GET /metrics`, no auth, keep
    /// it private), and the health checks. Off when unset.
    #[arg(long, env = "LEEP_METRICS_LISTEN")]
    metrics_listen: Option<SocketAddr>,
    /// Log output format.
    #[arg(long, env = "LEEP_LOG_FORMAT", value_enum, default_value_t = LogFormat::Text)]
    log_format: LogFormat,
    /// Batch the lands of each ref on one server across every server that
    /// shares this metadata store (ADR 0056): `on` takes a per-ref lease in
    /// the store and forwards lands to the ref's lease holder. Turn it on for
    /// every server of a multi-server Postgres deployment; needs
    /// --advertise-url and --peer-url-prefix or --peer-cidr.
    #[arg(long, env = "LEEP_LAND_COORDINATION", value_enum, default_value_t = Coordination::Off)]
    land_coordination: Coordination,
    /// URL other servers reach this one at directly (not through the load
    /// balancer), e.g. `http://10.0.3.7:7070`. Checked at startup.
    #[arg(long, env = "LEEP_ADVERTISE_URL")]
    advertise_url: Option<String>,
    /// Servers' origins, e.g. `https://leep-1.internal:7070/`; lands, with
    /// their client's token, are forwarded only to an address on one of
    /// these (scheme, host and port equal, path under the prefix's; `host:`
    /// with no port allows any port) or whose IP address is in a
    /// --peer-cidr. Repeatable; the environment variable takes a
    /// comma-separated list.
    #[arg(long, env = "LEEP_PEER_URL_PREFIX", value_delimiter = ',')]
    peer_url_prefix: Vec<String>,
    /// Networks the servers are in, e.g. `10.0.0.0/16`. Requests from these
    /// addresses may carry forwarded lands. Repeatable.
    #[arg(long, env = "LEEP_PEER_CIDR", value_delimiter = ',')]
    peer_cidr: Vec<leep_server::coord::Cidr>,
    /// Allow forwarding over plain http to hosts that are not loopback or
    /// private addresses (a client's token crosses that network).
    #[arg(long, env = "LEEP_PEER_ALLOW_PLAIN_HTTP")]
    peer_allow_plain_http: bool,
    /// Another server takes over a land lease not renewed for this long;
    /// the holder stops trusting it one renew interval earlier.
    #[arg(long, env = "LEEP_LAND_LEASE_TTL", default_value = "2s", value_parser = parse_ready_timeout)]
    land_lease_ttl: std::time::Duration,
    /// How often held land leases are renewed.
    #[arg(long, env = "LEEP_LAND_LEASE_RENEW", default_value = "500ms", value_parser = parse_ready_timeout)]
    land_lease_renew: std::time::Duration,
    /// Who builds the indexes (ADR 0058). `local`: this server warms every
    /// index and queries derive what they miss. `lease`: one server per
    /// index group, the holder of the group's lease in the metadata store,
    /// warms it. `off`: never warm. In `lease` and `off` modes queries never
    /// derive an index while a lease lives: they scan a bounded amount of
    /// un-indexed history and otherwise answer 503 with Retry-After.
    #[arg(long, env = "LEEP_INDEXING", value_enum, default_value_t = Indexing::Local)]
    indexing: Indexing,
    /// Index groups this server competes for in `lease` mode: `history`,
    /// `log-filter`, `search` or their lease names. Default: all.
    #[arg(long, env = "LEEP_INDEX_KINDS", value_delimiter = ',')]
    index_kinds: Vec<String>,
    /// Un-indexed changesets a path log, last-change or filtered log examines
    /// before answering that its index is behind (`lease` and `off` modes).
    #[arg(long, env = "LEEP_QUERY_SCAN_BUDGET", default_value_t = 1024)]
    query_scan_budget: usize,
    /// Un-indexed first-parent steps (file reads) a blame walks.
    #[arg(long, env = "LEEP_BLAME_SCAN_BUDGET", default_value_t = 128)]
    blame_scan_budget: usize,
    /// Files without a code-search row a search fetches.
    #[arg(long, env = "LEEP_SEARCH_SCAN_BUDGET", default_value_t = 512)]
    search_scan_budget: usize,
    /// Bytes of files without a code-search row a search fetches.
    #[arg(long, env = "LEEP_SEARCH_SCAN_BYTES", default_value_t = 16 << 20)]
    search_scan_bytes: u64,
    /// Requests without a `Leep-Indexing` header scan this many times the
    /// budgets once their wait for the indexer is over.
    #[arg(long, env = "LEEP_LEGACY_SCAN_FACTOR", default_value_t = 8, value_parser = clap::value_parser!(u32).range(1..=1024))]
    legacy_scan_factor: u32,
    /// How long a request without a `Leep-Indexing` header waits for the
    /// indexer to catch up, at most (also bounded by its remaining time).
    #[arg(long, env = "LEEP_INDEX_WAIT", default_value = "10s", value_parser = parse_grace)]
    index_wait: std::time::Duration,
    /// Requests that may wait for the indexer at once; others do not wait.
    #[arg(long, env = "LEEP_INDEX_WAITERS", default_value_t = 64)]
    index_waiters: usize,
    /// Most expensive reads of one class this server runs at once (ADR
    /// 0060, ADR 0074), as CLASS=N or CLASS=off. Repeatable; the environment
    /// variable takes a comma-separated list. A request over the limit is
    /// refused at once with 503, Retry-After and `Leep-Refused: read-class`.
    /// Defaults: `search` and `land_check` (`POST /v1/land/check`) half the
    /// cores, at least 1; `blame` one per core, at least 2; `log_filtered`
    /// (path, author or extra log, last-change) twice blame. `diff_large`
    /// takes only off.
    #[arg(long, env = "LEEP_READ_CONCURRENCY", value_delimiter = ',')]
    read_concurrency: Vec<String>,
    /// Directory opens of all searches that may read the metadata store at
    /// once, or off; each holds up to two connections. Default: a quarter
    /// of --meta-pool-size, at least 1, so searches hold at most half of
    /// the pool and lands and ref reads keep the rest.
    #[arg(long, env = "LEEP_SEARCH_POOL_PERMITS", value_parser = parse_count_or_off)]
    search_pool_permits: Option<CountOrOff>,
    /// Batches a ref's land queue may hold before this server refuses new
    /// lands onto it (ADR 0060), or off. The queue counts the lands waiting
    /// in batches of --land-max-batch, rounded up, plus the batch being
    /// replayed; a land waits about one batch time per batch ahead of it,
    /// so this bounds the wait. A refused land gets 503 at once with
    /// Retry-After and `Leep-Refused: admission`, before its changeset is
    /// read, and clients send it again; queued lands are never dropped.
    /// When given, it replaces --land-queue-seconds (ADR 0068), which bounds
    /// the same wait in seconds and is the default; the two cannot both be
    /// given. Set off while clients that do not resend a refused land
    /// remain.
    #[arg(long, env = "LEEP_LAND_QUEUE_BATCHES", value_parser = parse_count_or_off)]
    land_queue_batches: Option<CountOrOff>,
    /// How long a land may wait in its ref's queue before this server
    /// refuses new lands onto it (ADR 0068), or off: the batches that fit
    /// in it at the ref's moving batch time, at least 2. Refused lands are
    /// answered as with --land-queue-batches. Should be about half of the
    /// shortest land timeout among the clients (15 s by default).
    #[arg(long, env = "LEEP_LAND_QUEUE_SECONDS", value_parser = parse_duration_or_off)]
    land_queue_seconds: Option<DurationOrOff>,
    /// Lands one batch takes at most (ADR 0032, ADR 0068). Larger batches
    /// commit more lands per ref move and per pack, and make each land wait
    /// longer behind the batch before it.
    #[arg(long, env = "LEEP_LAND_MAX_BATCH", default_value_t = leep_derive::MAX_BATCH, value_parser = clap::builder::RangedU64ValueParser::<usize>::new().range(1..=4096))]
    land_max_batch: usize,
    /// Milliseconds of replay after which a batch takes no more lands
    /// (ADR 0072), or off: the lands left go to the next batch, so slow
    /// replays close a batch before --land-max-batch.
    #[arg(long, env = "LEEP_LAND_BATCH_REPLAY_MS", value_parser = parse_count_or_off)]
    land_batch_replay_ms: Option<CountOrOff>,
    /// Pipeline land batches (ADR 0072): the next batch replays onto the
    /// head a committing batch will leave while its commit runs, and is
    /// redone from the ref if that commit fails. The answers are the same
    /// either way. Off by default: with 256 agents landing at once it saved
    /// about 9% on eight CPUs (three runs), and nothing on two.
    #[arg(long, env = "LEEP_LAND_PIPELINE", value_enum, default_value_t = Switch::Off)]
    land_pipeline: Switch,
    /// Write the new objects of a land batch (and any other batched server
    /// write of at least --land-pack-min-objects objects) as one pack
    /// instead of a file or object each (ADR 0068). Filesystem and object
    /// store blob stores only.
    #[arg(long, env = "LEEP_LAND_PACKS", value_enum, default_value_t = Switch::On)]
    land_packs: Switch,
    /// Fewest new objects written as a pack; fewer are written loose.
    #[arg(long, env = "LEEP_LAND_PACK_MIN_OBJECTS", default_value_t = leep_store::DEFAULT_PACK_MIN_OBJECTS, value_parser = clap::builder::RangedU64ValueParser::<usize>::new().range(1..))]
    land_pack_min_objects: usize,
    /// How long a blob upload to a filesystem store waits for concurrent
    /// uploads to share one sync of their files with (group commit, ADR
    /// 0076), in ms or s; `0` syncs each file on its own, as before.
    /// An upload with no other in flight never waits. At most 100ms.
    #[arg(long, env = "LEEP_BLOB_FSYNC_WINDOW", default_value = "2ms", value_parser = parse_fsync_window)]
    blob_fsync_window: std::time::Duration,
    /// Merge packs in the background as land batches write them (ADR
    /// 0068), so reads search few. Filesystem and object store blob stores
    /// only. Off leaves merging to `leep-server repack`.
    #[arg(long, env = "LEEP_BACKGROUND_REPACK", value_enum, default_value_t = Switch::On)]
    background_repack: Switch,
    /// The background repack merges when reads search more packs than
    /// this.
    #[arg(long, env = "LEEP_BACKGROUND_REPACK_PACKS", default_value_t = 32, value_parser = clap::builder::RangedU64ValueParser::<usize>::new().range(2..))]
    background_repack_packs: usize,
    /// How long packs the background repack merged stay on disk after the
    /// merged pack is published, for readers in other processes. Must
    /// exceed the servers' --request-timeout plus clock skew, like
    /// `leep-server repack --fence`. Default: --request-timeout plus 1m
    /// (10m with no request timeout).
    #[arg(long, env = "LEEP_BACKGROUND_REPACK_FENCE", value_parser = parse_grace)]
    background_repack_fence: Option<std::time::Duration>,
    /// How often the background repack looks at the pack count.
    #[arg(long, env = "LEEP_BACKGROUND_REPACK_INTERVAL", default_value = "5s", value_parser = parse_grace)]
    background_repack_interval: std::time::Duration,
    /// zstd level of the packs the background repack writes, 1 to 22.
    #[arg(long, env = "LEEP_BACKGROUND_REPACK_LEVEL", default_value_t = 3, value_parser = clap::value_parser!(i32).range(1..=22))]
    background_repack_level: i32,
    /// Compress new file versions and tree nodes against their previous
    /// versions in the background (ADR 0100), as `leep-server repack` does,
    /// once enough loose objects and whole-frame land or import packs wait.
    /// Runs inside the background repack (off with it too), at the lowest
    /// CPU priority; lands never wait for it. On an object store it runs a
    /// full repack, at most once per --auto-repack-object-store-interval.
    #[arg(long, env = "LEEP_AUTO_REPACK", value_enum, default_value_t = Switch::On)]
    auto_repack: Switch,
    /// The automatic repack runs once this many objects wait (loose, or in
    /// packs written whole).
    #[arg(long, env = "LEEP_AUTO_REPACK_OBJECTS", default_value_t = 1024, value_parser = clap::value_parser!(u64).range(1..))]
    auto_repack_objects: u64,
    /// The automatic repack runs once the objects waiting take this many
    /// bytes on disk (K, M, G suffixes are powers of 1024).
    #[arg(long, env = "LEEP_AUTO_REPACK_BYTES", default_value = "32M", value_parser = parse_byte_size)]
    auto_repack_bytes: u64,
    /// The automatic repack runs once any object has waited this long,
    /// below both thresholds; `off` waits for a threshold.
    #[arg(long, env = "LEEP_AUTO_REPACK_MAX_AGE", default_value = "30m", value_parser = parse_duration_or_off)]
    auto_repack_max_age: DurationOrOff,
    /// How often the automatic repack counts what waits (a listing of the
    /// loose objects).
    #[arg(long, env = "LEEP_AUTO_REPACK_CHECK_INTERVAL", default_value = "1m", value_parser = parse_interval)]
    auto_repack_check_interval: std::time::Duration,
    /// Bytes one automatic repack takes at most (whole packs, oldest first,
    /// then loose objects); the rest runs as further batches, one a tick,
    /// so merges and cleanups go on between them and a restart keeps the
    /// batches done.
    #[arg(long, env = "LEEP_AUTO_REPACK_BATCH_BYTES", default_value = "1G", value_parser = parse_byte_size)]
    auto_repack_batch_bytes: u64,
    /// zstd level of the packs the automatic repack writes, 1 to 22.
    #[arg(long, env = "LEEP_AUTO_REPACK_LEVEL", default_value_t = 9, value_parser = clap::value_parser!(i32).range(1..=22))]
    auto_repack_level: i32,
    /// On an object store, the shortest time between two automatic full
    /// repacks, kept in the bucket (`packs/.last-full`) so restarts and
    /// replicas share it. A full repack also waits until the bytes waiting
    /// reach a quarter of the store (at least 64 MiB), whatever their age.
    #[arg(long, env = "LEEP_AUTO_REPACK_OBJECT_STORE_INTERVAL", default_value = "24h", value_parser = parse_grace)]
    auto_repack_object_store_interval: std::time::Duration,
    /// Consolidate the delta packs the automatic repack wrote (ADR 0107):
    /// merge them into one and compress each frame a run had to store
    /// whole (its previous version was in an older pack) against that
    /// version. Filesystem stores, at the lowest CPU priority, when no
    /// delta run is due. The largest pack's history is walked once per
    /// process, so frames left whole by older merges or servers are
    /// compressed after an upgrade with no manual step.
    #[arg(long, env = "LEEP_AUTO_REPACK_CONSOLIDATE", value_enum, default_value_t = Switch::On)]
    auto_repack_consolidate: Switch,
    /// Leave derived-data and GC mark segment blobs loose instead of
    /// packing them (ADR 0108): GC then deletes their bytes at once, and
    /// they never count as waiting. `off` packs them like any loose object.
    #[arg(long, env = "LEEP_REPACK_LEAVE_SEGMENTS_LOOSE", value_enum, default_value_t = Switch::On)]
    repack_leave_segments_loose: Switch,
    /// A consolidation runs once it would save this fraction (1/N) of the
    /// pack bytes it rewrites.
    #[arg(long, env = "LEEP_AUTO_REPACK_CONSOLIDATE_RATIO", default_value_t = 8, value_parser = clap::value_parser!(u64).range(1..))]
    auto_repack_consolidate_ratio: u64,
    /// A consolidation also runs once it would save 1/64 of those bytes (at
    /// least 64 KiB) and the packs holding that saving are this old (their
    /// files' and records' times, so restarts keep the clock), or this
    /// process has seen it this long; `off` leaves only the ratio.
    #[arg(long, env = "LEEP_AUTO_REPACK_CONSOLIDATE_AGE", default_value = "24h", value_parser = parse_duration_or_off)]
    auto_repack_consolidate_age: DurationOrOff,
    /// Delta packs larger than this are never rewritten by a consolidation
    /// (logged once, left to `leep-server repack --full`). Bounds the time
    /// of one consolidation and the disk it holds twice for the fence.
    #[arg(long, env = "LEEP_AUTO_REPACK_CONSOLIDATE_MAX_BYTES", default_value = "2G", value_parser = parse_byte_size)]
    auto_repack_consolidate_max_bytes: u64,
    /// Compress changeset rows with a dictionary trained on the store's own
    /// history in the background (ADR 0101), as `leep-server
    /// compact-changesets` does: a small dictionary from
    /// --auto-compact-min-rows changesets, larger ones at 1,000 and 10,000.
    /// Runs on a thread of its own at the lowest CPU priority, with one
    /// database connection of its own; lands never wait for it. Once it
    /// stores a dictionary, servers older than ADR 0053 cannot read the
    /// store (servers since ADR 0055 refuse it at startup instead).
    #[arg(long, env = "LEEP_AUTO_COMPACT", value_enum, default_value_t = Switch::On)]
    auto_compact: Switch,
    /// How often the automatic changeset compaction looks for work.
    #[arg(long, env = "LEEP_AUTO_COMPACT_INTERVAL", default_value = "10m", value_parser = parse_interval)]
    auto_compact_interval: std::time::Duration,
    /// Fewest changesets the automatic compaction trains a dictionary on.
    #[arg(long, env = "LEEP_AUTO_COMPACT_MIN_ROWS", default_value_t = leep_meta::auto_compact::TIERS[0].rows, value_parser = clap::value_parser!(u64).range(2..))]
    auto_compact_min_rows: u64,
    /// Changeset rows the automatic compaction reads and rewrites per
    /// statement.
    #[arg(long, env = "LEEP_AUTO_COMPACT_BATCH", default_value_t = 250, value_parser = clap::value_parser!(u64).range(1..=10_000))]
    auto_compact_batch: u64,
    /// Keep the code-search rows of a blob (ADR 0102) this long after the
    /// last ref head that held it moved on or was deleted, then delete them:
    /// a search that needs one again derives it on its first probe, and the
    /// rows of every current head are always kept. Passes run under a
    /// store-wide lease, one server at a time, in the index lane; lands never
    /// wait for them. `off` keeps every row.
    #[arg(long, env = "LEEP_SEARCH_RETENTION", default_value = "14d", value_parser = parse_duration_or_off)]
    search_retention: DurationOrOff,
    /// How often the search row retention runs (ADR 0102).
    #[arg(long, env = "LEEP_SEARCH_RETENTION_INTERVAL", default_value = "1h", value_parser = parse_interval)]
    search_retention_interval: std::time::Duration,
    /// Testing only: how long a changeset create waits for its session
    /// update before it answers without it (default 250ms). The end-to-end
    /// tests raise it, so a loaded machine cannot drop the update a test
    /// reads next.
    #[arg(long, hide = true, value_parser = parse_nonzero_interval)]
    debug_session_create_bound: Option<std::time::Duration>,
    /// Testing only: when the first search row retention pass runs after
    /// start (default 10 minutes, plus up to 5 of jitter).
    #[arg(long, hide = true, value_parser = parse_interval)]
    debug_search_retention_first: Option<std::time::Duration>,
    /// How far early a ref log entry may be stamped and still count for
    /// search row retention and the `content-v1` segment seal (ADR 0102):
    /// servers stamp entries by their own clocks. Keep it above the real
    /// clock skew between servers; lower it only for tests. The old name
    /// `--debug-search-retention-skew` still works.
    #[arg(
        long,
        env = "LEEP_SEARCH_RETENTION_SKEW",
        default_value = "5m",
        value_parser = parse_interval,
        alias = "debug-search-retention-skew"
    )]
    search_retention_skew: std::time::Duration,
    /// Derived segments (ADR 0104 to 0106): `build` seals `skiplist`,
    /// `history-tree-v4` (family `changeset-v1`), `generation`,
    /// `last_merge-v1`, `root_tree` and `log-filter-v1` (family
    /// `changeset-v2`) rows, and the code search rows retention keeps with
    /// their keyframes (family `content-v1`), into immutable segments in the
    /// blob store in the background and keeps the rows; `retire` also
    /// deletes rows a live segment holds the same value for. `retire` is the
    /// one-way door: it records the store feature of each family
    /// (`derived-segments`, `derived-segments-2`, `derived-segments-3`) before the family's first
    /// delete, and binaries older than this release then refuse the store.
    /// `off` runs no passes; existing segments are still read. Passes run
    /// under a store-wide lease, one server at a time, in the index lane.
    #[arg(long, env = "LEEP_DERIVED_SEGMENTS", default_value = "build", value_parser = parse_derived_segments)]
    derived_segments: leep_derive::derived_segments::Mode,
    /// In `--derived-segments retire`, the segment families whose one-way
    /// door this server may pass (ADR 0105): record the family's store
    /// feature and delete its rows. Comma-separated names (`changeset-v2`, `content-v1`),
    /// or `all`; `changeset-v1` (ADR 0104's) is always included. A family
    /// not named deletes rows only once its feature is already recorded in
    /// the store, so a fleet in `retire` does not pass a new family's door
    /// by upgrading; name a family once every binary runs this release.
    #[arg(long, env = "LEEP_DERIVED_SEGMENTS_RETIRE_FAMILIES", default_value = "", value_parser = parse_retire_families)]
    derived_segments_retire_families: String,
    /// How often a derived segments pass runs (ADR 0104, 0105).
    #[arg(long, env = "LEEP_DERIVED_SEGMENTS_INTERVAL", default_value = "5m", value_parser = parse_interval)]
    derived_segments_interval: std::time::Duration,
    /// A live derived segment whose blobs fail to read (an I/O error, a
    /// failing object store key, not "not stored" or damage) while another
    /// segment of its family reads whole is dropped once it failed three
    /// passes in a row over at least this long; its keys then seal again
    /// from rows or, after `retire`, derive again. `off` never drops one for
    /// that (repair the store, or `repair drop` the family).
    #[arg(long, env = "LEEP_DERIVED_SEGMENTS_DROP_FAILING_AFTER", default_value = "1d", value_parser = parse_duration_or_off)]
    derived_segments_drop_failing_after: DurationOrOff,
    /// A `content-v1` segment whose dead values (search rows retention no
    /// longer keeps) are under a third of its bytes is rewritten without
    /// them once they reach 64 KiB and 5% of it and stayed so this long
    /// (a third or more is rewritten at once). At most a rewrite a day per
    /// segment by default. Also the delay before a keyframe no stored patch
    /// names is left out, and the interval of directory filter expiry
    /// rounds. `off` leaves only the third rule: no keyframe or directory
    /// filter expires (ADR 0109).
    #[arg(long, env = "LEEP_DERIVED_SEGMENTS_EXPIRE_AFTER", default_value = "1d", value_parser = parse_duration_or_off)]
    derived_segments_expire_after: DurationOrOff,
    /// Testing only: the least dead bytes an expiry rewrites a
    /// `content-v1` segment for (default 64 KiB, and 5% of it).
    #[arg(long, hide = true, value_parser = parse_byte_size)]
    debug_derived_segments_expire_floor: Option<u64>,
    /// Testing only: when the first derived segments pass runs after start
    /// (default 2 minutes, plus up to 1 of jitter).
    #[arg(long, hide = true, value_parser = parse_interval)]
    debug_derived_segments_first: Option<std::time::Duration>,
    /// Testing only: small limits (seal at 4 changesets, segments of at
    /// most 64, rows retired at once) so small histories seal, merge and
    /// retire.
    #[arg(long, hide = true, group = "debug_segments_limits")]
    debug_derived_segments_small: bool,
    /// Testing only: the default limits, without the waits (seal whatever
    /// is unsealed, retire rows at once), so a measurement settles in
    /// seconds. With `small`, the small limits without the waits.
    #[arg(long, hide = true, group = "debug_segments_limits")]
    debug_derived_segments_quick: bool,
    /// Testing only: how long a segment is live before the rows it holds
    /// are deleted, over what `small` or `quick` set (at once). A reader in
    /// another process decides a miss against a manifest up to a minute old,
    /// so one that runs beside the server (the soak's gc) needs more. Only
    /// with one of those: alone it would replace the production delay.
    #[arg(long, hide = true, value_parser = parse_grace, requires = "debug_segments_limits")]
    debug_derived_segments_retire_after: Option<std::time::Duration>,
    /// Testing only: stop the derived segments task for good at a point of
    /// a pass (`seal-stored`, `seal-swapped`, `merge-stored`,
    /// `retire-deleted`; `changeset-v2:` or `content-v1:` before one of those families), printing
    /// `leep-derived-segments: paused at <point>`, so a crash test can kill
    /// the server there.
    #[arg(long, hide = true)]
    debug_derived_segments_pause_at: Option<String>,
    /// Testing only: stop the automatic compaction for good after this many
    /// batches of rows were rewritten, printing `leep-compact: paused at
    /// batch N`, so a crash test can kill the server inside a pass.
    #[arg(long, hide = true)]
    debug_compact_pause_after: Option<u64>,
    /// Copy a land onto the ref without a three-way merge when nothing the
    /// ref changed since the land's base touches its paths (ADR 0066). The
    /// answers are the same either way; `off` replays every land in full,
    /// for comparison.
    #[arg(long, env = "LEEP_LAND_FAST_PATH", value_enum, default_value_t = Switch::On)]
    land_fast_path: Switch,
    /// Keep sessions (ADR 0095): who is working on what before it lands,
    /// declared through `/v1/sessions` and inferred from changesets that
    /// carry `agent.session`. Advisory: no land answer depends on them.
    /// `off` keeps none and answers `/v1/sessions` with 404.
    #[arg(long, env = "LEEP_SESSIONS", value_enum, default_value_t = Switch::On)]
    sessions: Switch,
    /// Put overlap notices and duplicate flags in answers (ADR 0096): at
    /// most three per answer, for the caller's session. `off` leaves them
    /// out (overlaps are still listed when asked for), for comparing land
    /// conflicts per 1,000 lands with and without them.
    #[arg(long, env = "LEEP_NOTICES", value_enum, default_value_t = Switch::On)]
    notices: Switch,
    /// How long coordination events (`GET /v1/events`, ADR 0099) are kept
    /// before the sweep deletes them. A reader further behind is answered
    /// 410 and resyncs from state.
    #[arg(long, env = "LEEP_EVENTS_RETENTION", default_value = "24h", value_parser = parse_grace)]
    events_retention: std::time::Duration,
    /// How long a review request stays open before it is closed as
    /// expired (shown as withdrawn, reason expired) and leaves every inbox:
    /// requests nobody answers otherwise wait forever and count toward their
    /// requester's open limit. `off` keeps them open until they land or are
    /// withdrawn.
    #[arg(long, env = "LEEP_REVIEW_REQUEST_EXPIRY", default_value = "3d", value_parser = parse_duration_or_off)]
    review_request_expiry: DurationOrOff,
    /// The ref work lands on when it names none: a session that never said
    /// its target ref (an inferred session from an older client) hears of
    /// lands here (ADR 0096).
    #[arg(long, env = "LEEP_DEFAULT_REF", default_value = "main")]
    default_ref: String,
    /// How long an idle session may stay quiet before it is stale: `leep
    /// who` lists it as stale, and it raises no path notices (its claims
    /// included), though it lives until it expires (24h). Sessions of agents
    /// that died or moved on otherwise warn everyone near their claims for
    /// a day. `off` keeps idle sessions warning until they expire.
    #[arg(long, env = "LEEP_SESSION_STALE_AFTER", default_value = "2h", value_parser = parse_duration_or_off)]
    session_stale_after: DurationOrOff,
    /// Leave a create's tree nodes out of the blob store and derive them
    /// when read (ADR 0069): a create then writes no tree node, and a land
    /// stores the tree of a changeset the ref moves to as it is. The answers
    /// are the same either way; `off` stores every create's tree, as before.
    #[arg(long, env = "LEEP_LAZY_CREATE_TREES", value_enum, default_value_t = Switch::On)]
    lazy_create_trees: Switch,
    /// What a land replayed with a merge makes of a file the ref also
    /// changed since the land's base (ADR 0066): `merge` merges it three
    /// ways and conflicts only where the changes clash; `strict` answers
    /// every such file as a conflict, for the client to redo on the new
    /// head.
    #[arg(long, env = "LEEP_LAND_CONFLICTS", value_enum, default_value_t = LandConflictsArg::Merge)]
    land_conflicts: LandConflictsArg,
    /// A ref whose lands follow `strict` whatever --land-conflicts says.
    /// Repeatable; the environment variable takes a comma-separated list.
    #[arg(
        long = "strict-land-ref",
        env = "LEEP_STRICT_LAND_REFS",
        value_delimiter = ','
    )]
    strict_land_refs: Vec<String>,
    #[command(subcommand)]
    command: Option<Cmd>,
}

#[derive(Clone, Copy, PartialEq, Eq, clap::ValueEnum)]
enum Coordination {
    On,
    Off,
}

/// The prefixes of the segment blobs repacks leave loose (ADR 0108), or
/// none when turned off.
fn leave_segments_loose(s: Switch) -> leep_store::LeaveLoose {
    match s {
        Switch::On => leep_store::LeaveLoose::new(leep_derive::segment_blob_prefixes()),
        Switch::Off => leep_store::LeaveLoose::default(),
    }
}

#[derive(Clone, Copy, PartialEq, Eq, clap::ValueEnum)]
enum Switch {
    On,
    Off,
}

#[derive(Clone, Copy, PartialEq, Eq, clap::ValueEnum)]
enum LandConflictsArg {
    Merge,
    Strict,
}

#[derive(Clone, Copy, PartialEq, Eq, clap::ValueEnum)]
enum Indexing {
    Local,
    Lease,
    Off,
}

#[derive(Clone, Copy, clap::ValueEnum)]
enum LogFormat {
    Text,
    Json,
}

#[derive(Subcommand)]
enum NotesCmd {
    /// Retract every open note of one principal (a token name), whoever
    /// reads them: the response to a token found writing hostile notes.
    /// Prints how many. The notes stay listable as `retracted` for 30 days.
    Revoke {
        #[arg(long)]
        principal: String,
    },
    /// Undo reports: open again one reported note (`--id`), or every note
    /// one principal hid by reporting it (`--reporter`, a token found
    /// reporting to silence others). Prints how many.
    Unreport {
        #[arg(
            long,
            required_unless_present = "reporter",
            conflicts_with = "reporter"
        )]
        id: Option<u64>,
        #[arg(long)]
        reporter: Option<String>,
    },
    /// Undo endorsements: of one note (`--id`), or every note one person's
    /// token endorsed (`--by`: a token removed, re-kinded, leaked or
    /// dropped from OWNERS). Each open note gets its unendorsed life back
    /// from its creation. Prints how many.
    Unendorse {
        #[arg(long, required_unless_present = "by", conflicts_with = "by")]
        id: Option<u64>,
        #[arg(long)]
        by: Option<String>,
    },
}

#[derive(Subcommand)]
enum Cmd {
    /// Read a token from stdin and print its `blake3:` digest.
    HashToken,
    /// Create the key pair that signs login tokens (ADR 0117): writes the
    /// private key to FILE (owner-only, never overwritten) and prints the
    /// public key for the tokens file's `signed.keys`.
    GenSigningKey {
        /// Where to write the private key, e.g. beside the tokens file.
        file: std::path::PathBuf,
    },
    /// Print a fresh random token (once) and its tokens-file entry.
    GenToken {
        /// Name recorded in the file and in logs.
        #[arg(long)]
        name: String,
        /// `read` or `write`.
        #[arg(long)]
        role: Role,
        /// Author for changesets made with this token when the client names
        /// none, e.g. "Name <email>".
        #[arg(long)]
        author: Option<String>,
        /// Make the token stop working this long from now (30m, 24h, 90d);
        /// the entry gets an `expires` time. Never expires when unset.
        #[arg(long, value_parser = parse_expires_in)]
        expires_in: Option<std::time::Duration>,
        /// Keep this token from posting reviews (`"review": false`); its
        /// reviews never count. For agent tokens.
        #[arg(long)]
        no_review: bool,
        /// Who holds the token: `human` marks a person's (`"kind":
        /// "human"`), so its notes are trusted as a person's (ADR 0098).
        /// Unset, the entry has no `kind` and counts as an agent's. Every
        /// server must be upgraded before a tokens file uses it.
        #[arg(long)]
        kind: Option<auth::TokenKind>,
    },
    /// Delete blobs no changeset references (uses --meta and --blobs; safe
    /// beside running servers). Without a phase: condemn, wait --fence, then
    /// collect. With --unreachable: delete changesets nothing reaches
    /// instead (ADR 0059), or with --dry-run count them.
    Gc {
        #[command(subcommand)]
        phase: Option<GcPhase>,
        /// Report what would be condemned or deleted without writing anything.
        #[arg(long, global = true)]
        dry_run: bool,
        /// Do not condemn unreferenced blobs written or claimed within this
        /// long (0, 30m, 24h, 7d). Must exceed the time clients take from
        /// upload to commit, and the hour a derived segment pass may hold a
        /// stored blob before its manifest names it (ADR 0109): under two
        /// hours (that hour with a margin for the swap's write and clock
        /// skew) `gc` warns, as it is then safe only while no server runs a
        /// derived segment pass.
        #[arg(long, global = true, default_value = "24h", value_parser = parse_grace)]
        grace: std::time::Duration,
        /// Delete only what was condemned at least this long ago. Must exceed
        /// the servers' --request-timeout plus their --meta-statement-timeout
        /// (Postgres) plus clock skew, and for --unreachable also a land
        /// batch's 60 s with the 60 s of its ref move, and the index fence;
        /// give `gc` the servers' values of those flags (or their LEEP_
        /// variables). It refuses a fence that does not, unless
        /// --unsafe-fence.
        #[arg(long, global = true, default_value = "15m", value_parser = parse_grace)]
        fence: std::time::Duration,
        /// Allow --fence 0. Only safe while no server is running.
        #[arg(long, global = true)]
        unsafe_no_fence: bool,
        /// Run with a --fence shorter than the servers' bounds require. Only
        /// safe while no server runs with those bounds (tests, a stopped
        /// fleet).
        #[arg(long, global = true)]
        unsafe_fence: bool,
        /// Walk all of history and every tree instead of only what earlier
        /// runs did not mark (ADR 0033), and rewrite their record. Needs
        /// --backups or --backup-fence (ADR 0059 section 6).
        #[arg(long, global = true)]
        full: bool,
        /// Keep the trees of changesets the changeset sweep deleted within
        /// this long, for backups still copying them (required with --full;
        /// at most --tombstone-retention).
        #[arg(long, global = true, value_parser = parse_grace)]
        backup_fence: Option<std::time::Duration>,
        /// Derive --backup-fence from the sealed backups in this directory:
        /// three times the longest of the last 30 days, at least an hour.
        #[arg(long, global = true, conflicts_with = "backup_fence")]
        backups: Option<std::path::PathBuf>,
        /// Garbage-collect changesets nothing reaches (ADR 0059): refs, every
        /// ref log entry, the landed-copy scan window of every head,
        /// attestations, mirror maps and --changeset-grace. With --dry-run,
        /// count what it would delete, strictly read-only (Postgres sessions
        /// are read-only, SQLite opens with mode=ro), with --grace as the
        /// grace. Without it: condemn, wait --fence, collect.
        #[arg(long, conflicts_with = "full")]
        unreachable: bool,
        /// With --unreachable: only condemn (a cron job).
        #[arg(long, requires = "unreachable", conflicts_with_all = ["collect_only", "dry_run"])]
        condemn_only: bool,
        /// With --unreachable: only collect what was condemned a --fence ago
        /// (a cron job).
        #[arg(long, requires = "unreachable", conflicts_with = "dry_run")]
        collect_only: bool,
        /// With --unreachable: changesets stored less than this long ago are
        /// kept, with their ancestry.
        #[arg(long, default_value = "7d", value_parser = parse_grace, requires = "unreachable")]
        changeset_grace: std::time::Duration,
        /// With --unreachable: changesets per delete transaction.
        #[arg(long, default_value_t = 500, requires = "unreachable")]
        batch: usize,
        /// With --unreachable: changesets deleted per second at most (0: no
        /// limit).
        #[arg(long, default_value_t = 500, requires = "unreachable")]
        rate: u64,
        /// With --unreachable: changesets one collect deletes at most; the
        /// rest wait for the next run.
        #[arg(long, default_value_t = 100_000, requires = "unreachable")]
        max_delete: u64,
        /// With --unreachable: how long the tombstone pass waits for index
        /// writes in flight (ADR 0058).
        #[arg(long, default_value = "60s", value_parser = parse_grace, requires = "unreachable")]
        index_fence: std::time::Duration,
        /// How long the sweep keeps tombstones of deleted changesets (with
        /// --unreachable), and the longest --backup-fence any gc accepts:
        /// past it, the root trees a backup needs are no longer known.
        #[arg(long, default_value = "7d", value_parser = parse_grace)]
        tombstone_retention: std::time::Duration,
        /// With --unreachable: walk reachability from every root instead of
        /// trusting `cs-reach-v1` rows, and write them again (ADR 0059
        /// section 4). Slower; for a store whose rows are in doubt.
        #[arg(long, requires = "unreachable")]
        reach_full: bool,
        /// With --unreachable: write the run's numbers to this Prometheus
        /// textfile (atomically).
        #[arg(long, requires = "unreachable")]
        metrics_file: Option<std::path::PathBuf>,
        /// Crash-test hook: stop a collect for good at `doom`, `batch` or
        /// `tombstone`, the Nth time it gets there (`batch:2`), and say so on
        /// stderr.
        #[arg(long, hide = true, requires = "unreachable", value_parser = parse_pause)]
        debug_pause_at: Option<(leep_derive::changeset_sweep::PausePoint, u32)>,
        /// With --unreachable: ref log retention to compare against keeping
        /// it forever (sizes the follow-up ADR on ref log retention).
        #[arg(long, default_value = "30d", value_parser = parse_grace, requires = "unreachable")]
        ref_log_retention: std::time::Duration,
        /// With --unreachable: walk every reachable tree, so tree counts are
        /// exact rather than an upper bound. Costs a full GC mark: not on a
        /// small host beside live servers.
        #[arg(long, requires = "unreachable")]
        exact_trees: bool,
        /// Copy the `gc-mark-v1` rows of a store upgraded from before mark
        /// segments into one segment, record the store feature
        /// `gc-mark-segments`, and delete the rows (ADR 0103). One-way:
        /// afterwards servers and `gc` binaries older than this one refuse
        /// the store. Run it once every server and cron job is upgraded.
        #[arg(long, conflicts_with_all = ["unreachable", "full", "dry_run"])]
        retire_mark_rows: bool,
    },
    /// Pack every live blob and tree node of a filesystem or s3:// blob store
    /// into one delta-compressed pack (ADR 0029, ADR 0040; uses --meta and
    /// --blobs; safe beside
    /// running servers): write and publish the pack, wait --fence, then
    /// delete the loose copies and old packs it replaces.
    Repack(repack_cli::RepackArgs),
    /// Apply pending metadata schema migrations (uses --meta). Safe beside
    /// running servers of the same version; take a backup first.
    Migrate {
        /// Print the SQL that would run, and change nothing.
        #[arg(long, conflicts_with = "status")]
        dry_run: bool,
        /// Print the schema version and migration history, and change nothing.
        #[arg(long)]
        status: bool,
    },
    /// Compress stored changesets with a dictionary trained on this store's
    /// own history (ADR 0053; uses --meta). The first run trains and stores
    /// the dictionary, then rewrites every plain row; later runs compress
    /// rows written plain since. Safe beside running servers of this version
    /// or newer, never beside older ones (they cannot read compressed rows).
    CompactChangesets {
        /// Report the sizes before and after, and write nothing.
        #[arg(long)]
        dry_run: bool,
        /// Train a new dictionary even if one exists and recompress every
        /// row with it (old dictionaries stay; nothing deletes one).
        #[arg(long)]
        retrain: bool,
        /// Largest dictionary to train, in bytes.
        #[arg(long, default_value_t = leep_meta::compact::CompactOptions::default().dict_size)]
        dict_size: usize,
        /// Changesets to train on: the first ones by id, a uniform sample.
        #[arg(long, default_value_t = leep_meta::compact::CompactOptions::default().samples)]
        samples: usize,
    },
    /// Compute the code search index (trigram rows) for a revision, so the
    /// first `leep search` on it is fast. Uses --meta and --blobs; safe beside
    /// running servers, and cheap to repeat: only missing rows are computed.
    DeriveSearch {
        /// Ref name or full changeset id.
        rev: String,
    },
    /// Operate on notes (ADR 0098). Uses --meta; safe beside running
    /// servers.
    Notes {
        #[command(subcommand)]
        cmd: NotesCmd,
    },
    /// Check a store without writing to it: every ref's history, tree nodes
    /// and blobs exist and match their addresses, the ref log replays to the
    /// refs, and derived rows equal a recomputation. Uses --meta and --blobs.
    /// Exit status 0 clean, 1 problems found, 2 could not run.
    Verify(repair::VerifyArgs),
    /// Rewrite or drop derived data (uses --meta and --blobs; safe beside
    /// running servers): `rederive` recomputes rows of a kind and writes the
    /// wrong ones, `drop` deletes a kind so it derives again on demand.
    Repair(repair::RepairArgs),
    /// Back up metadata and blobs consistently while servers run: a metadata
    /// snapshot first, then the blobs the backup lacks, then a check that
    /// every blob the snapshot needs was copied (ADR 0026). Uses --meta and
    /// --blobs as the source. Exit status 0 sealed and clean, 1 sealed but
    /// the check found problems, 2 could not run (nothing sealed), 3 sealed
    /// and clean but --metrics-file could not be written.
    Backup(backup_cli::BackupArgs),
    /// Restore a backup into empty stores (--meta and --blobs); refuses a
    /// non-empty target unless --force, and a backup from a newer schema.
    /// Exit status 0 restored and clean, 1 restored but the check found
    /// problems, 2 could not run.
    Restore(backup_cli::RestoreArgs),
    /// Check a backup without restoring it: its metadata file matches the
    /// manifest and every blob it references is present. Exit status 0 clean,
    /// 1 problems, 2 could not run.
    BackupVerify(backup_cli::VerifyBackupArgs),
    /// Bring the derived indexes up to this version in one resumable command
    /// (uses --meta and --blobs; safe beside running servers): plan from
    /// counts, derive what is missing, drop retired kinds only with
    /// --drop-retired --old-servers-stopped, and print how to reclaim space.
    /// Without --yes it only plans. Exit status 0 done or nothing to do, 1
    /// work to do, 2 could not run.
    UpgradeIndex(upgrade_cli::UpgradeIndexArgs),
    /// Index the stored reviews by changeset, so a land reads the reviews
    /// that exist and not every possible reviewer (ADR 0128; uses --meta and
    /// --blobs). Once, after every server is upgraded: from then on an older
    /// server cannot post a review here, and on SQLite cannot write at all.
    /// Safe beside servers of this version, and safe to repeat. Exit status
    /// 0 done; 1 not complete (index rows written stay, unused; marker,
    /// feature and guard as before this run); 2 could not run. After 1 or 2:
    /// run it again, or --undo.
    IndexReviews(index_reviews_cli::IndexReviewsArgs),
    /// Give every stored squash its `squash-held-v1` entries, so merges
    /// find a squash from the side that holds what it squashed (ADR 0129;
    /// uses --meta and --blobs). Once, after every server is upgraded; safe
    /// beside servers of this version, and safe to repeat. A squash an
    /// older server stores later lacks its entries, which `verify` reports;
    /// run it again then. Exit status 0 done; 2 could not run (run it
    /// again). --undo stops merges reading the rows.
    IndexSquashHolds(index_squash_holds_cli::IndexSquashHoldsArgs),
}

#[derive(Subcommand, Clone, Copy)]
enum GcPhase {
    /// Mark unreferenced blobs condemned; deletes nothing.
    Condemn,
    /// Delete blobs whose condemnation is at least --fence old and unrescued.
    Collect,
}

/// Set once from `--no-migrate`; read by [`open_meta`].
static NO_MIGRATE: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);

/// Set once from `--meta-pool-size`; read by [`open_meta`].
static META_POOL_SIZE: std::sync::atomic::AtomicU32 =
    std::sync::atomic::AtomicU32::new(leep_meta::DEFAULT_POSTGRES_POOL_SIZE);

/// Set once from `--meta-land-pool-size`; read by [`open_meta`]. `u32::MAX`
/// until set: the default for the pool size.
static META_LAND_POOL_SIZE: std::sync::atomic::AtomicU32 =
    std::sync::atomic::AtomicU32::new(u32::MAX);

/// Set once from `--meta-index-pool-size`; read by [`open_meta`].
/// `u32::MAX` until set: the default for the pool size.
static META_INDEX_POOL_SIZE: std::sync::atomic::AtomicU32 =
    std::sync::atomic::AtomicU32::new(u32::MAX);

/// Set once from `--derive-cache-bytes`; read by [`new_repo`].
static DERIVE_CACHE_BYTES: std::sync::atomic::AtomicUsize =
    std::sync::atomic::AtomicUsize::new(leep_derive::DEFAULT_CACHE_BYTES);

/// A repository handle with the derive cache budget from the flags.
fn new_repo(blobs: Arc<dyn BlobStore>, meta: Arc<dyn leep_core::MetaStore>) -> Repo {
    let budget = DERIVE_CACHE_BYTES.load(std::sync::atomic::Ordering::Relaxed);
    if budget == leep_derive::DEFAULT_CACHE_BYTES {
        Repo::new(blobs, meta)
    } else {
        Repo::new(blobs, meta).with_cache_budget(budget)
    }
}

/// Open the metadata store, applying pending migrations unless `--no-migrate`.
async fn open_meta(url: &str) -> leep_core::Result<Arc<dyn leep_core::MetaStore>> {
    open_meta_bounded(url, None, 0).await
}

/// [`open_meta`], with each Postgres data statement bounded by
/// `statement_timeout` and a warm floor of `min` connections (ADR 0084).
async fn open_meta_bounded(
    url: &str,
    statement_timeout: Option<std::time::Duration>,
    min: u32,
) -> leep_core::Result<Arc<dyn leep_core::MetaStore>> {
    let mode = if NO_MIGRATE.load(std::sync::atomic::Ordering::Relaxed) {
        leep_meta::SchemaMode::RequireCurrent
    } else {
        leep_meta::SchemaMode::Migrate
    };
    let pool = META_POOL_SIZE.load(std::sync::atomic::Ordering::Relaxed);
    let set = |n: &std::sync::atomic::AtomicU32| {
        Some(n.load(std::sync::atomic::Ordering::Relaxed)).filter(|&n| n != u32::MAX)
    };
    let lanes = leep_meta::LanePools {
        land: set(&META_LAND_POOL_SIZE),
        index: set(&META_INDEX_POOL_SIZE),
        min,
    };
    leep_meta::open_meta_store_with_pools(url, mode, pool, lanes, statement_timeout).await
}

/// Added to --request-timeout for the default statement bound, so a request
/// that runs out of time is ended by its own timeout (408), not by a
/// statement failing first.
const STATEMENT_TIMEOUT_MARGIN: std::time::Duration = std::time::Duration::from_secs(5);

/// `doom`, `batch:2`: a point of `--debug-pause-at`, and how many times to
/// pass it first.
fn parse_pause(s: &str) -> Result<(leep_derive::changeset_sweep::PausePoint, u32), String> {
    let (p, n) = s.split_once(':').unwrap_or((s, "0"));
    Ok((p.parse()?, n.parse().map_err(|e| format!("{n:?}: {e}"))?))
}

/// The `--meta-statement-timeout` in force: the flag, or the request
/// timeout plus [`STATEMENT_TIMEOUT_MARGIN`]; `None` for no bound.
fn statement_timeout(
    flag: Option<std::time::Duration>,
    request_timeout: std::time::Duration,
) -> Option<std::time::Duration> {
    match flag {
        Some(d) => (!d.is_zero()).then_some(d),
        None => (!request_timeout.is_zero()).then(|| request_timeout + STATEMENT_TIMEOUT_MARGIN),
    }
}

async fn run_migrate(meta: &str, dry_run: bool, status: bool) -> anyhow::Result<()> {
    if !dry_run && !status {
        ensure_local_dirs(meta, "")?;
    }
    let r = leep_meta::migrate_meta_store(meta, dry_run || status)
        .await
        .context("migrating meta store")?;
    if status {
        outln!("schema version: {} (this server: {})", r.from, r.latest);
        for a in &r.applied {
            outln!(
                "applied  v{:04} {} (unix {}, checksum {})",
                a.version,
                a.name,
                a.applied_at,
                &a.checksum[..12]
            );
        }
    }
    let verb = if r.performed { "applied" } else { "pending" };
    for m in &r.adopted {
        let verb = if r.performed { "adopted" } else { "to adopt" };
        outln!("{verb:<8} v{:04} {} (already in place)", m.version, m.name);
    }
    for m in &r.pending {
        outln!("{verb:<8} v{:04} {}", m.version, m.name);
        if dry_run {
            outln!("{}", m.sql.trim_end());
        }
    }
    // Made at run time, not by migrations, so not in the history above
    // (ADR 0128).
    if status && r.is_current() {
        // Only read: a status never migrates.
        let store = leep_meta::open_meta_store_with(meta, leep_meta::SchemaMode::RequireCurrent)
            .await
            .context("opening meta store")?;
        for (kind, name) in leep_core::store::GUARDED_KINDS {
            let state = match store.write_guard(kind).await? {
                leep_core::WriteGuard::Set => "set",
                leep_core::WriteGuard::Unset => "not set",
                leep_core::WriteGuard::Unsupported => "not supported by this database",
            };
            outln!("write guard {name} ({kind}): {state}");
        }
    }
    if r.is_current() && !r.performed {
        outln!("schema is up to date at v{}", r.from);
    } else if r.performed {
        outln!("schema migrated from v{} to v{}", r.from, r.to);
    } else {
        outln!(
            "{} change(s) to apply to reach v{}; run `leep-server migrate`",
            r.adopted.len() + r.pending.len(),
            r.latest
        );
    }
    Ok(())
}

async fn run_compact(meta: &str, opts: leep_meta::compact::CompactOptions) -> anyhow::Result<()> {
    let mode = if NO_MIGRATE.load(std::sync::atomic::Ordering::Relaxed) {
        leep_meta::SchemaMode::RequireCurrent
    } else {
        leep_meta::SchemaMode::Migrate
    };
    let start = std::time::Instant::now();
    let mut last = std::time::Instant::now();
    let mut progress = |r: &leep_meta::compact::CompactReport| {
        if last.elapsed() >= std::time::Duration::from_secs(10) {
            last = std::time::Instant::now();
            outln!(
                "{:>8.0} s  {} rows, {} rewritten, {} -> {} bytes",
                start.elapsed().as_secs_f64(),
                r.rows,
                r.rewritten,
                r.bytes_before,
                r.bytes_after
            );
        }
    };
    let r = leep_meta::compact::compact_changesets(meta, mode, &opts, &mut progress)
        .await
        .context("compacting changesets")?;
    if r.dictionary == 0 {
        outln!(
            "fewer than {} changesets: nothing to train a dictionary on, nothing changed",
            leep_meta::compact::MIN_TRAINING_ROWS
        );
        return Ok(());
    }
    if r.trained {
        let verb = if opts.dry_run {
            "would store"
        } else {
            "stored"
        };
        outln!(
            "{verb} dictionary {} ({} bytes) trained on {} changesets",
            r.dictionary,
            r.dictionary_bytes,
            r.samples
        );
    }
    let verb = if opts.dry_run {
        "would rewrite"
    } else {
        "rewrote"
    };
    outln!(
        "{verb} {} of {} changeset rows in {:.1} s: {} -> {} bytes ({:.2}x)",
        r.rewritten,
        r.rows,
        start.elapsed().as_secs_f64(),
        r.bytes_before,
        r.bytes_after,
        r.bytes_before as f64 / r.bytes_after.max(1) as f64
    );
    if !opts.dry_run && r.rewritten > 0 && meta.starts_with("postgres") {
        outln!(
            "the old row versions are free space now; `VACUUM FULL changesets` returns it to the \
             filesystem (it locks the table)"
        );
    }
    Ok(())
}

/// `500ms`, `2s`, `1m`; a bare number is seconds. Zero would fail every probe.
/// A duration that may be given in milliseconds (250ms) as well as the
/// units of [`parse_grace`].
fn parse_interval(s: &str) -> Result<std::time::Duration, String> {
    match s.trim().strip_suffix("ms") {
        Some(n) => Ok(std::time::Duration::from_millis(
            n.parse()
                .map_err(|_| format!("bad duration {s:?}; use e.g. 500ms, 2s"))?,
        )),
        None => parse_grace(s),
    }
}

/// [`parse_interval`], refusing zero: for a bound that zero would turn into
/// "give up at once".
fn parse_nonzero_interval(s: &str) -> Result<std::time::Duration, String> {
    let d = parse_interval(s)?;
    if d.is_zero() {
        return Err(format!(
            "{s:?} is zero, which would drop every update; use e.g. 10s"
        ));
    }
    Ok(d)
}

/// `--blob-fsync-window`: every upload with company may wait this long.
fn parse_fsync_window(s: &str) -> Result<std::time::Duration, String> {
    let d = parse_interval(s)?;
    if d > std::time::Duration::from_millis(100) {
        return Err("at most 100ms; uploads wait up to this long".into());
    }
    Ok(d)
}

/// `--search-pool-permits` and `--land-queue-batches`: a number, or no
/// bound.
#[derive(Clone, Copy, Debug)]
enum CountOrOff {
    Off,
    Count(usize),
}

/// `--land-queue-seconds`: a duration, or no bound.
#[derive(Clone, Copy, Debug)]
enum DurationOrOff {
    Off,
    For(std::time::Duration),
}

fn parse_duration_or_off(s: &str) -> Result<DurationOrOff, String> {
    match s.trim() {
        "off" => Ok(DurationOrOff::Off),
        d => match leep_derive::gc::parse_duration(d) {
            Ok(d) if !d.is_zero() => Ok(DurationOrOff::For(d)),
            Ok(_) => Err("expected a positive duration, or off; got 0".into()),
            Err(e) => Err(e.to_string()),
        },
    }
}

/// A byte count: digits, optionally followed by K, M or G (powers of 1024,
/// with or without a trailing `B` or `iB`).
fn parse_byte_size(s: &str) -> Result<u64, String> {
    let t = s.trim();
    let digits = t.find(|c: char| !c.is_ascii_digit()).unwrap_or(t.len());
    let (n, unit) = t.split_at(digits);
    let n: u64 = n
        .parse()
        .map_err(|_| format!("expected a byte count like 32M, got {s:?}"))?;
    let shift = match unit.trim().to_ascii_uppercase().as_str() {
        "" | "B" => 0,
        "K" | "KB" | "KIB" => 10,
        "M" | "MB" | "MIB" => 20,
        "G" | "GB" | "GIB" => 30,
        "T" | "TB" | "TIB" => 40,
        _ => return Err(format!("expected a byte count like 32M, got {s:?}")),
    };
    n.checked_mul(1 << shift)
        .filter(|&b| b > 0)
        .ok_or_else(|| format!("expected a positive byte count, got {s:?}"))
}

/// `--background-repack-fence`, or by default the request timeout plus a
/// minute of clock skew and margin (10 minutes with no request timeout).
fn background_repack_fence(args: &Args) -> std::time::Duration {
    args.background_repack_fence
        .unwrap_or(if args.request_timeout.is_zero() {
            std::time::Duration::from_secs(600)
        } else {
            args.request_timeout + std::time::Duration::from_secs(60)
        })
}

/// The default of `--land-queue-seconds` (ADR 0068): half of the 30 s after
/// which a client with a common request timeout gives up, so a land that
/// waits it out still answers in time (ADR 0156). `leep` waits 300 s.
const DEFAULT_LAND_QUEUE_SECONDS: std::time::Duration = std::time::Duration::from_secs(15);

/// The land admission bound the flags ask for: `--land-queue-batches` when
/// given, else `--land-queue-seconds` (by default 15 s).
fn land_queue_bound(args: &Args) -> anyhow::Result<Option<leep_derive::LandQueueBound>> {
    use leep_derive::LandQueueBound;
    Ok(match (args.land_queue_batches, args.land_queue_seconds) {
        (Some(_), Some(_)) => anyhow::bail!(
            "--land-queue-batches and --land-queue-seconds bound the same queue; give one"
        ),
        (Some(CountOrOff::Off), None) | (None, Some(DurationOrOff::Off)) => None,
        (Some(CountOrOff::Count(n)), None) => Some(LandQueueBound::Batches(n)),
        (None, Some(DurationOrOff::For(d))) => Some(LandQueueBound::Seconds(d)),
        (None, None) => Some(LandQueueBound::Seconds(DEFAULT_LAND_QUEUE_SECONDS)),
    })
}

fn parse_count_or_off(s: &str) -> Result<CountOrOff, String> {
    match s.trim() {
        "off" => Ok(CountOrOff::Off),
        n => match n.parse::<usize>() {
            Ok(n) if n >= 1 => Ok(CountOrOff::Count(n)),
            _ => Err(format!(
                "expected a number of at least 1, or off; got {s:?}"
            )),
        },
    }
}

fn parse_ready_timeout(s: &str) -> Result<std::time::Duration, String> {
    let d = parse_interval(s)?;
    if d.is_zero() {
        return Err("must be greater than zero".into());
    }
    Ok(d)
}

/// `gen-token --expires-in`: a lifetime, so zero (expired at birth) is refused.
fn parse_expires_in(s: &str) -> Result<std::time::Duration, String> {
    let d = parse_grace(s)?;
    if d.is_zero() {
        return Err("must be greater than zero, e.g. 30d".into());
    }
    Ok(d)
}

fn parse_derived_segments(s: &str) -> Result<leep_derive::derived_segments::Mode, String> {
    s.parse().map_err(|e: leep_core::Error| e.to_string())
}

fn parse_retire_families(s: &str) -> Result<String, String> {
    leep_derive::derived_segments::CompactOptions::parse_retire_families(s)
        .map(|_| s.to_string())
        .map_err(|e| e.to_string())
}

/// `--events-retention` is at most a day: an event names paths of a
/// session, which are deleted a day after it ends
/// (`PATHS_RETENTION_SECS`), so an older event would point a reader at
/// state that is gone; and at least a minute, the sweep's period.
fn check_events_retention(d: std::time::Duration) -> Result<(), String> {
    let most = leep_core::coord::PATHS_RETENTION_SECS as u64;
    if d.as_secs() > most || d.as_secs() < 60 {
        return Err(format!(
            "--events-retention must be between 1m and {}h (got {}s)",
            most / 3600,
            d.as_secs()
        ));
    }
    Ok(())
}

fn parse_grace(s: &str) -> Result<std::time::Duration, String> {
    leep_derive::gc::parse_duration(s).map_err(|e| e.to_string())
}

async fn run_gc(
    meta: &str,
    blobs: &str,
    phase: Option<GcPhase>,
    opts: leep_derive::gc::GcOptions,
    mark: leep_derive::gc::Mark,
) -> anyhow::Result<()> {
    use leep_derive::gc;
    let blobs = leep_store::open_blob_store(blobs).context("opening blob store")?;
    let meta = open_meta(meta).await.context("opening meta store")?;
    let repo = new_repo(blobs, meta);
    let clock = gc::SystemClock;
    let dry = opts.dry_run;
    let (condemn, collect) = match phase {
        Some(GcPhase::Condemn) => (
            Some(gc::condemn_with(&repo, &opts, mark, &clock).await?),
            None,
        ),
        Some(GcPhase::Collect) => (
            None,
            Some(gc::collect_with(&repo, &opts, mark, &clock).await?),
        ),
        None => {
            if !dry {
                tracing::info!(fence = ?opts.fence, "condemning, then waiting out the fence");
            }
            let r = gc::run_with(&repo, &opts, mark, &clock).await?;
            (Some(r.condemn), (!dry).then_some(r.collect))
        }
    };
    if let Some(r) = condemn {
        let verb = if dry { "would condemn" } else { "condemned" };
        outln!("changesets scanned: {}", r.changesets_scanned);
        outln!("changesets walked: {}", r.changesets_walked);
        outln!(
            "referenced blobs and trees marked by this run: {}",
            r.marked
        );
        outln!(
            "referenced blobs marked by earlier runs: {}",
            r.marked_earlier
        );
        if r.kept_tree_nodes_missing > 0 {
            outln!(
                "kept-tree nodes not found: {} (blobs only they reach are not marked)",
                r.kept_tree_nodes_missing
            );
        }
        if r.roots_computed > 0 {
            outln!(
                "root trees computed (no stored row): {} (`repair rederive --kind root_tree \
                 --missing` stores them)",
                r.roots_computed
            );
        }
        outln!("blobs scanned: {}", r.blobs_scanned);
        outln!("{verb}: {} blobs, {} bytes", r.condemned, r.condemned_bytes);
        outln!("already condemned: {}", r.already_condemned);
        outln!("kept (within grace): {}", r.kept_by_grace);
        outln!("kept (unknown age): {}", r.kept_unknown_mtime);
        outln!("kept (recently claimed): {}", r.kept_by_claim);
        outln!("expired claims pruned: {}", r.claims_pruned);
        outln!("mark segments: {}", r.mark_segments);
        outln!("retired mark segments condemned: {}", r.segments_condemned);
        outln!("derived segments: {}", r.derived_segments);
        outln!(
            "retired derived segment blobs condemned: {}",
            r.derived_segments_condemned
        );
        if !r.damaged_derived_manifests.is_empty() {
            outln!(
                "derived segment manifests that do not decode: {} (every derived segment blob \
                 kept: {})",
                r.damaged_derived_manifests.join(", "),
                r.kept_derived_unknown
            );
        }
    }
    if let Some(r) = collect {
        let verb = if dry { "would delete" } else { "deleted" };
        outln!("collect: condemnations examined: {}", r.condemned);
        if r.roots_computed > 0 {
            outln!(
                "collect: root trees computed (no stored row): {}",
                r.roots_computed
            );
        }
        outln!("collect: newer than fence, left alone: {}", r.fence_pending);
        outln!("collect: rescued by upload claim: {}", r.rescued_by_claim);
        outln!("collect: rescued by reference: {}", r.rescued_by_reference);
        outln!("collect: rescued by newer write: {}", r.rescued_by_upload);
        outln!("{verb}: {} blobs, {} bytes", r.deleted, r.deleted_bytes);
        outln!(
            "collect: retired mark segments deleted: {}",
            r.segments_deleted
        );
        outln!(
            "collect: retired derived segment blobs deleted: {}",
            r.derived_segments_deleted
        );
        outln!(
            "collect: fence rows of long-deleted blobs pruned: {}",
            r.fence_rows_pruned
        );
        if r.finished_from_earlier > 0 {
            outln!(
                "collect: deletes an earlier run left unsettled, finished: {}",
                r.finished_from_earlier
            );
        }
        if r.kept_derived_unknown > 0 {
            outln!(
                "collect: kept as possibly live derived segments (a manifest does not \
                 decode): {}",
                r.kept_derived_unknown
            );
        }
    }
    Ok(())
}

/// Start the derived segments task (ADR 0104, 0105) as the flags say. The
/// server stops it before it ends.
fn start_derived_segments(
    args: &Args,
    repo: &Repo,
) -> Option<leep_server::derived_segments::Passes> {
    use leep_derive::derived_segments::{self as ds, CompactOptions, Mode, PauseHook};
    let mode = args.derived_segments;
    // Load the live segments' indexes now, not on the first miss.
    let warm = repo.clone();
    tokio::spawn(async move {
        match ds::warm(&warm).await {
            Ok(n) => tracing::info!(
                segments = n,
                index_bytes = warm.segments().index_memory(),
                "derived segment indexes loaded"
            ),
            Err(e) => {
                tracing::warn!(error = %e, "loading derived segment indexes failed; reads load them")
            }
        }
    });
    let mut pass = if args.debug_derived_segments_small {
        CompactOptions::small(mode)
    } else {
        CompactOptions {
            mode,
            ..CompactOptions::default()
        }
    };
    if args.debug_derived_segments_quick {
        pass.idle_rows = 1;
        pass.idle = std::time::Duration::ZERO;
        pass.lone_wait = std::time::Duration::ZERO;
        pass.retire_after = std::time::Duration::ZERO;
    }
    if let Some(d) = args.debug_derived_segments_retire_after {
        pass.retire_after = d;
    }
    if !args.debug_derived_segments_small {
        pass.drop_failing_after = match args.derived_segments_drop_failing_after {
            DurationOrOff::For(d) => Some(d),
            DurationOrOff::Off => None,
        };
    }
    pass.content_expire_after = match args.derived_segments_expire_after {
        DurationOrOff::For(d) => Some(d),
        DurationOrOff::Off => None,
    };
    if let DurationOrOff::For(d) = args.derived_segments_expire_after {
        // Not refused: liveness comes from the search window, this only
        // paces; but a keyframe delay this short can drop one a slow
        // derivation is still patching on, which then derives again.
        if d < std::time::Duration::from_secs(300) {
            tracing::warn!(
                expire_after = ?d,
                "--derived-segments-expire-after under 5 minutes: keyframes may be dropped \
                 under derivations still writing patches on them (ADR 0109)"
            );
        }
    }
    if let Some(floor) = args.debug_derived_segments_expire_floor {
        pass.content_expire_floor = floor as usize;
    }
    // A failing segment's streak survives about two missed passes.
    pass.failing_gap = args
        .derived_segments_interval
        .saturating_mul(2)
        .max(pass.failing_gap);
    // `content-v1` seals only the search rows retention keeps (ADR 0106),
    // with this server's window.
    pass.content_keep = match args.search_retention {
        DurationOrOff::For(keep) => Some(keep),
        DurationOrOff::Off => None,
    };
    pass.content_skew = args.search_retention_skew;
    // Checked by the flag's parser; an empty list would drop `changeset-v1`.
    pass.retire_families =
        CompactOptions::parse_retire_families(&args.derived_segments_retire_families)
            .expect("--derived-segments-retire-families was checked when parsed");
    if let Some(at) = args.debug_derived_segments_pause_at.clone() {
        pass.pause = Some(PauseHook(Arc::new(move |point| {
            let stop = point == at;
            Box::pin(async move {
                if stop {
                    outln!("leep-derived-segments: paused at {point}");
                    // Stretches of work without an await, as a pass has, so
                    // a server told to stop meets one.
                    loop {
                        std::thread::sleep(std::time::Duration::from_millis(500));
                        tokio::time::sleep(std::time::Duration::from_millis(1)).await;
                    }
                }
            })
        })));
    }
    let url = args.meta.clone();
    let schema = if NO_MIGRATE.load(std::sync::atomic::Ordering::Relaxed) {
        leep_meta::SchemaMode::RequireCurrent
    } else {
        leep_meta::SchemaMode::Migrate
    };
    let record_url = url.clone();
    let record: ds::FeatureHook = Arc::new(move |name| {
        let url = record_url.clone();
        Box::pin(async move {
            leep_meta::features::add_store_feature(&url, schema, name).await?;
            tracing::warn!(
                "recorded the store feature {name}: binaries older than this release now refuse \
                 this store (ADR 0104, 0105, 0106)"
            );
            Ok(())
        })
    });
    let recorded: ds::FeatureProbe = Arc::new(move |name| {
        let url = url.clone();
        Box::pin(async move { leep_meta::features::has_store_feature(&url, schema, name).await })
    });
    let feature = ds::Features { record, recorded };
    let mut schedule = leep_server::derived_segments::Schedule {
        interval: args.derived_segments_interval,
        pass,
        feature: Some(feature),
        ..Default::default()
    };
    if let Some(first) = args.debug_derived_segments_first {
        schedule.first = first;
        schedule.jitter = std::time::Duration::ZERO;
    }
    let passes = leep_server::derived_segments::spawn(repo.clone(), schedule);
    match &passes {
        Some(_) => tracing::info!(
            mode = %mode,
            interval_s = args.derived_segments_interval.as_secs_f64(),
            "sealing pure-function derived rows into derived segments (ADR 0104, 0105, 0106)"
        ),
        None if mode == Mode::Off => {
            tracing::info!("derived segments off (--derived-segments off); segments still read")
        }
        None => {}
    }
    passes
}

/// `gc --retire-mark-rows` (ADR 0103): import the rows into a segment, then
/// record the feature that makes older binaries refuse the store, and only
/// then delete the rows, so no older `gc` ever reads half of them.
async fn run_retire_mark_rows(meta_url: &str, blobs: &str) -> anyhow::Result<()> {
    use leep_derive::gc_segments;
    let blobs = leep_store::open_blob_store(blobs).context("opening blob store")?;
    let meta = open_meta(meta_url).await.context("opening meta store")?;
    let repo = new_repo(blobs, meta);
    let r = gc_segments::import_mark_rows(&repo).await?;
    if r.already_retired {
        outln!("gc-mark-v1 rows: already retired into segments");
    } else {
        outln!("gc-mark-v1 rows copied into a segment: {}", r.imported);
    }
    let mode = if NO_MIGRATE.load(std::sync::atomic::Ordering::Relaxed) {
        leep_meta::SchemaMode::RequireCurrent
    } else {
        leep_meta::SchemaMode::Migrate
    };
    leep_meta::features::add_store_feature(meta_url, mode, gc_segments::MARK_ROWS_RETIRED_FEATURE)
        .await
        .context("recording the gc-mark-segments store feature")?;
    outln!(
        "store feature recorded: {}",
        gc_segments::MARK_ROWS_RETIRED_FEATURE
    );
    let start = std::time::Instant::now();
    let mut last = std::time::Instant::now();
    let mut rows = 0u64;
    let deleted = gc_segments::delete_mark_rows(&repo, &mut |s| {
        rows += s.deleted.iter().sum::<u64>();
        if last.elapsed() >= std::time::Duration::from_secs(10) {
            last = std::time::Instant::now();
            outln!(
                "{:>8.0} s  {rows} rows deleted, {} of {} {}",
                start.elapsed().as_secs_f64(),
                s.done,
                s.total,
                s.unit
            );
        }
    })
    .await?;
    outln!("gc-mark-v1 rows deleted: {deleted}");
    Ok(())
}

/// The store URL opened so that the database itself refuses writes, so the
/// dry run cannot change the store whatever it calls: Postgres sessions with
/// `default_transaction_read_only`, SQLite with `mode=ro`. A URL that
/// already sets the parameter is refused rather than given a second one.
fn read_only_meta_url(url: &str) -> anyhow::Result<String> {
    let sep = if url.contains('?') { '&' } else { '?' };
    let has = |param: &str| {
        url.split_once('?').is_some_and(|(_, q)| {
            q.split('&').any(|kv| {
                kv.split('=').next() == Some(param) || kv.starts_with(&format!("{param}["))
            })
        })
    };
    if url.starts_with("postgres://") || url.starts_with("postgresql://") {
        if has("options") {
            anyhow::bail!(
                "--unreachable opens Postgres read-only with its own options=; \
                 remove options= from the --meta URL"
            );
        }
        Ok(format!(
            "{url}{sep}options=-c%20default_transaction_read_only%3Don"
        ))
    } else if url.starts_with("sqlite:") {
        if has("mode") {
            anyhow::bail!(
                "--unreachable opens SQLite with mode=ro; remove mode= from the --meta URL"
            );
        }
        Ok(format!("{url}{sep}mode=ro"))
    } else {
        anyhow::bail!("--unreachable needs a postgres:// or sqlite: --meta URL")
    }
}

async fn run_unreachable_report(
    meta: &str,
    blobs: &str,
    opts: leep_derive::gc_unreachable::UnreachableOptions,
) -> anyhow::Result<()> {
    use leep_derive::gc_unreachable::{report, PolicyReport, AGE_BUCKETS_DAYS, WRITE_PATH_KINDS};
    let url = read_only_meta_url(meta)?;
    let blobs = leep_store::open_blob_store(blobs).context("opening blob store")?;
    let pool = META_POOL_SIZE.load(std::sync::atomic::Ordering::Relaxed);
    let meta =
        leep_meta::open_meta_store_with_pool(&url, leep_meta::SchemaMode::RequireCurrent, pool)
            .await
            .context("opening meta store")?;
    let repo = new_repo(blobs, meta);
    let started = std::time::Instant::now();
    let r = report(&repo, &opts).await?;
    let sizes = leep_meta::space::logical_sizes(&url)
        .await
        .context("reading logical sizes")?;
    let per = |b: u64| {
        if r.lands == 0 {
            "-".to_string()
        } else {
            format!("{:.0}", b as f64 / r.lands as f64)
        }
    };
    outln!("changesets stored: {}", r.changesets);
    outln!("parents named but not stored: {}", r.missing_parents);
    outln!("refs: {}", r.refs);
    outln!("ref log entries: {} ({} lands)", r.ref_log_entries, r.lands);
    outln!("rebased-origin links: {}", r.rebased_links);
    if r.bad_origin_rows > 0 {
        outln!(
            "rebased-origin rows in the store that do not decode (see verify): {}",
            r.bad_origin_rows
        );
    }
    outln!(
        "originals kept by a scan window, chains included: {}",
        r.window_originals
    );
    outln!("unreachable but attested: {}", r.attested);
    outln!("unreachable but mirrored: {}", r.mirrored);
    outln!(
        "ref log entries older than {}s (kept: each ref's newest): {} entries, ~{} bytes, ~{} per land",
        opts.ref_log_retention.as_secs(),
        r.ref_log_prunable_entries,
        r.ref_log_prunable_bytes,
        per(r.ref_log_prunable_bytes)
    );
    let show = |name: &str, p: &PolicyReport| {
        let t = &p.reclaimable;
        outln!("[{name}]");
        outln!("  reachable: {}", p.reachable);
        outln!("  unreachable before grace: {}", p.unreachable);
        outln!(
            "  by age (<{}d, <{}d, <{}d, older): {:?}",
            AGE_BUCKETS_DAYS[0],
            AGE_BUCKETS_DAYS[1],
            AGE_BUCKETS_DAYS[2],
            p.by_age
        );
        outln!(
            "  reclaimable changesets (older than {}s): {} (originals {}, snapshots {}, other {})",
            opts.grace.as_secs(),
            t.changesets,
            t.originals,
            t.snapshots,
            t.other
        );
        outln!(
            "  changeset bytes (uncompressed encoding): {} ({} per land)",
            t.changeset_bytes,
            per(t.changeset_bytes)
        );
        for (kind, (rows, bytes)) in &t.rows {
            outln!("  rows {kind}: {rows} rows, {bytes} bytes");
        }
        outln!(
            "  metadata bytes (logical): {} ({} per land)",
            t.meta_bytes(),
            per(t.meta_bytes())
        );
        let bound = if p.exact_trees {
            "exact"
        } else {
            "upper bound"
        };
        outln!(
            "  tree nodes ({bound}): {} nodes, {} bytes ({} per land)",
            t.tree_nodes,
            t.tree_node_bytes,
            per(t.tree_node_bytes)
        );
        outln!(
            "  file contents ({bound}): {} blobs, {} bytes ({} per land)",
            t.contents,
            t.content_bytes,
            per(t.content_bytes)
        );
    };
    show("as designed: ref log kept forever", &r.log_kept);
    show(
        "ref log kept for --ref-log-retention (follow-up ADR)",
        &r.log_pruned,
    );
    let mut index_bytes = None;
    if let Some(z) = &sizes {
        outln!("[store, logical: keys and values, not pages]");
        outln!(
            "  changesets: {} rows, {} bytes (as stored)",
            z.changesets.0,
            z.changesets.1
        );
        outln!("  ref log: {} rows, {} bytes", z.ref_log.0, z.ref_log.1);
        outln!("  refs: {} rows, {} bytes", z.refs.0, z.refs.1);
        let mut index = 0;
        for (kind, rows, bytes) in &z.derived {
            let class = if WRITE_PATH_KINDS.contains(&kind.as_str()) {
                "write path"
            } else {
                index += bytes;
                "index"
            };
            outln!("  derived {kind} ({class}): {rows} rows, {bytes} bytes");
        }
        index_bytes = Some(index);
        if let Some(p) = z.physical_bytes {
            outln!(
                "  physical database size: {p} bytes (pages, not logical bytes; on \
                 Postgres pg_database_size runs 2.5 to 3.5 times the logical bytes)"
            );
        }
    }
    outln!("[per land, logical bytes, side by side]");
    outln!(
        "  write path (the lands' copies, originals, their {} rows and log entries): {}",
        WRITE_PATH_KINDS.join(", "),
        per(r.land_write.bytes())
    );
    outln!(
        "  of which their ref log entries: {}",
        per(r.land_write.log_bytes)
    );
    outln!(
        "  index rows (all non-write-path derived rows in the store / lands; \
         includes any imported history's): {}",
        index_bytes.map_or("-".to_string(), per)
    );
    outln!(
        "  unreachable, reclaimable as designed: {}",
        per(r.log_kept.reclaimable.meta_bytes())
    );
    outln!(
        "  unreachable, reclaimable with ref log retention (follow-up ADR): {} (+{} of log entries)",
        per(r.log_pruned.reclaimable.meta_bytes()),
        per(r.ref_log_prunable_bytes)
    );
    outln!("  (changesets count by their canonical encoding; stored rows may be compressed)");
    if let Some(l) = &r.live_trees {
        let t = &r.log_kept.reclaimable;
        outln!(
            "  blob store, live tree nodes and contents (all of them / lands; \
             includes any imported history's): {} nodes {}, contents {}",
            l.tree_nodes,
            per(l.tree_node_bytes),
            per(l.content_bytes)
        );
        outln!(
            "  blob store, reclaimable as designed by gc --full after the sweep (exact): \
             tree nodes {}, contents {}",
            per(t.tree_node_bytes),
            per(t.content_bytes)
        );
    }
    outln!(
        "reclaimable without a root_tree row (trees not counted): {}",
        r.without_root_tree
    );
    outln!(
        "tree nodes missing from the blob store: {}",
        r.missing_nodes
    );
    outln!("elapsed: {:.1}s", started.elapsed().as_secs_f64());
    Ok(())
}

/// `notes revoke --principal P` (ADR 0098): one conditional statement.
async fn run_revoke_notes(meta: &str, principal: &str) -> anyhow::Result<()> {
    let meta = open_meta(meta).await.context("opening meta store")?;
    let coord = meta
        .coord_store()
        .context("this metadata store keeps no notes (its schema is older than migration 10)")?;
    let n = coord
        .revoke_notes(principal, leep_core::store::unix_now())
        .await?;
    outln!("revoked {n} open notes of {principal:?}");
    Ok(())
}

/// `notes unreport --id N | --reporter P` (ADR 0098): one statement.
async fn run_unreport_notes(
    meta: &str,
    id: Option<u64>,
    reporter: Option<&str>,
) -> anyhow::Result<()> {
    let meta = open_meta(meta).await.context("opening meta store")?;
    let coord = meta
        .coord_store()
        .context("this metadata store keeps no notes (its schema is older than migration 10)")?;
    let n = coord.unreport_notes(id, reporter).await?;
    outln!("opened {n} reported notes again");
    Ok(())
}

/// `notes unendorse --id N | --by P` (ADR 0098): one statement.
async fn run_unendorse_notes(meta: &str, id: Option<u64>, by: Option<&str>) -> anyhow::Result<()> {
    let meta = open_meta(meta).await.context("opening meta store")?;
    let coord = meta
        .coord_store()
        .context("this metadata store keeps no notes (its schema is older than migration 10)")?;
    let n = coord.unendorse_notes(id, by).await?;
    outln!("cleared {n} endorsements");
    Ok(())
}

async fn run_derive_search(meta: &str, blobs: &str, rev: &str) -> anyhow::Result<()> {
    let blobs = leep_store::open_blob_store(blobs).context("opening blob store")?;
    let meta = open_meta(meta).await.context("opening meta store")?;
    let repo = new_repo(blobs, meta);
    let id = repo.resolve(rev).await?;
    let started = std::time::Instant::now();
    let r = repo.derive_search(id).await?;
    outln!("changeset: {id}");
    outln!("blob rows derived: {}", r.blob_rows);
    outln!("tree rows derived: {}", r.tree_rows);
    outln!("elapsed: {:.1}s", started.elapsed().as_secs_f64());
    Ok(())
}

fn run_command(cmd: Cmd) -> anyhow::Result<()> {
    match cmd {
        Cmd::HashToken => {
            let mut token = String::new();
            std::io::Read::read_to_string(&mut std::io::stdin(), &mut token)?;
            if token.trim().is_empty() {
                anyhow::bail!("no token on stdin");
            }
            outln!("{}", auth::hash_token(&token));
        }
        Cmd::Gc { .. }
        | Cmd::Repack(_)
        | Cmd::DeriveSearch { .. }
        | Cmd::Notes { .. }
        | Cmd::Migrate { .. }
        | Cmd::CompactChangesets { .. }
        | Cmd::Verify(_)
        | Cmd::Repair(_)
        | Cmd::Backup(_)
        | Cmd::Restore(_)
        | Cmd::BackupVerify(_)
        | Cmd::UpgradeIndex(_)
        | Cmd::IndexReviews(_)
        | Cmd::IndexSquashHolds(_) => {
            unreachable!("handled in main")
        }
        Cmd::GenSigningKey { file } => {
            let (secret, public) =
                leep_server::signed::generate_key().map_err(anyhow::Error::msg)?;
            let mut opts = std::fs::OpenOptions::new();
            opts.write(true).create_new(true);
            #[cfg(unix)]
            std::os::unix::fs::OpenOptionsExt::mode(&mut opts, 0o600);
            let mut f = opts
                .open(&file)
                .with_context(|| format!("creating {} (it must not exist)", file.display()))?;
            std::io::Write::write_all(&mut f, format!("{secret}\n").as_bytes())?;
            outln!("{public}");
            eprintln!(
                "Wrote the private key to {}. Add the public key above to `signed.keys` in the tokens file of every server.",
                file.display()
            );
        }
        Cmd::GenToken {
            name,
            role,
            author,
            expires_in,
            no_review,
            kind,
        } => {
            let (token, mut entry) = auth::generate(&name, role).map_err(anyhow::Error::msg)?;
            entry.author = author;
            entry.review = no_review.then_some(false);
            entry.kind = kind;
            if let Some(d) = expires_in {
                let at = jiff::Timestamp::now()
                    .checked_add(d)
                    .context("--expires-in is too far in the future")?;
                // Whole seconds read better in the file and lose nothing.
                let at = jiff::Timestamp::from_second(at.as_second())
                    .context("--expires-in is too far in the future")?;
                entry.expires = Some(at.to_string());
            }
            outln!("token: {token}");
            outln!("entry: {}", serde_json::to_string(&entry)?);
            eprintln!("Store the token now; it cannot be recovered. Add the entry to the `tokens` array of your tokens file.");
        }
    }
    Ok(())
}

/// Create the parent directory a local `sqlite:` or `file://` URL points into.
fn ensure_local_dirs(meta: &str, blobs: &str) -> anyhow::Result<()> {
    if blobs.starts_with("file://") {
        if let Some(dir) = leep_store::fs_blob_root(blobs) {
            std::fs::create_dir_all(&dir).with_context(|| format!("creating {}", dir.display()))?;
        }
    }
    if let Some(rest) = meta.strip_prefix("sqlite:") {
        let path = rest.trim_start_matches("//");
        let path = path.split('?').next().unwrap_or(path);
        // `sqlite:///C:/x` names `C:/x`, as `file:///C:/x` does.
        let path = leep_store::file_url_path(path);
        if path.as_os_str() != ":memory:" && !path.as_os_str().is_empty() {
            if let Some(dir) = path.parent() {
                std::fs::create_dir_all(dir).with_context(|| format!("creating {dir:?}"))?;
            }
        }
    }
    Ok(())
}

#[cfg(test)]
mod version_tests {
    use super::*;

    /// `--version` names the build as `leep --version` does: its source
    /// label, else the checkout it was built in, else the bare version.
    #[test]
    fn version_names_the_build() {
        let expected = leep_core::build::describe(
            env!("CARGO_PKG_VERSION"),
            option_env!("LEEP_BUILD_SOURCE"),
            option_env!("LEEP_BUILD_DATE"),
            CHECKOUT.as_ref().and_then(|c| std::str::from_utf8(c).ok()),
        );
        let printed = cli().render_version();
        assert_eq!(printed.trim_end(), format!("leep-server {expected}"));
        if cfg!(leep_checkout)
            && leep_core::build::label(option_env!("LEEP_BUILD_SOURCE")).is_none()
        {
            assert!(printed.contains("(checkout "), "{printed}");
        }
    }
}

#[cfg(test)]
mod feature_name_tests {
    /// `leep-derive` names the feature without depending on `leep-meta`.
    #[test]
    fn mark_segment_feature_names_agree() {
        assert_eq!(
            leep_derive::gc_segments::MARK_ROWS_RETIRED_FEATURE,
            leep_meta::features::GC_MARK_SEGMENTS
        );
        assert_eq!(
            leep_derive::derived_segments::FEATURE,
            leep_meta::features::DERIVED_SEGMENTS
        );
        assert_eq!(
            leep_derive::derived_segments::FEATURE_2,
            leep_meta::features::DERIVED_SEGMENTS_2
        );
        assert_eq!(
            leep_derive::derived_segments::FEATURE_3,
            leep_meta::features::DERIVED_SEGMENTS_3
        );
        for fam in leep_derive::derived_segments::FAMILIES {
            assert!(leep_meta::features::KNOWN.contains(&fam.feature));
        }
    }
}

#[cfg(test)]
mod local_dirs_tests {
    use super::ensure_local_dirs;

    /// Drive-letter URLs name the same directories as their plain forms.
    #[test]
    fn drive_letter_urls_create_the_right_directories() {
        let d = tempfile::tempdir().unwrap();
        let root = d.path().to_string_lossy().replace('\\', "/");
        // Both spellings of a drive letter are accepted; a Unix path has
        // no drive letter and is passed through unchanged.
        let (meta, blobs) = if root.as_bytes().get(1) == Some(&b':') {
            (
                format!("sqlite:///{root}/a/meta.db?mode=rwc"),
                format!("file:///{root}/b/blobs"),
            )
        } else {
            (
                format!("sqlite://{root}/a/meta.db?mode=rwc"),
                format!("file://{root}/b/blobs"),
            )
        };
        ensure_local_dirs(&meta, &blobs).unwrap();
        assert!(d.path().join("a").is_dir());
        assert!(d.path().join("b").join("blobs").is_dir());
        ensure_local_dirs("sqlite::memory:", "mem://").unwrap();
    }
}

/// `--land-conflicts` and `--strict-land-ref` as the repository takes them.
fn land_conflicts(args: &Args) -> leep_derive::LandConflicts {
    let default = match args.land_conflicts {
        LandConflictsArg::Merge => leep_derive::ConflictPolicy::Merge,
        LandConflictsArg::Strict => leep_derive::ConflictPolicy::Strict,
    };
    leep_derive::LandConflicts::new(default, args.strict_land_refs.iter().cloned())
}

/// Install the global Prometheus recorder; returns the `/metrics` app.
fn install_metrics() -> anyhow::Result<axum::Router> {
    use metrics_exporter_prometheus::{Matcher, PrometheusBuilder};
    let handle = PrometheusBuilder::new()
        .set_buckets_for_metric(Matcher::Suffix("_seconds".into()), SECONDS_BUCKETS)?
        .set_buckets_for_metric(Matcher::Full("leep_land_attempts".into()), ATTEMPT_BUCKETS)?
        .set_buckets_for_metric(Matcher::Full("leep_land_batch_size".into()), BATCH_BUCKETS)?
        .set_buckets_for_metric(
            Matcher::Full("leep_meta_sqlite_joined_writes".into()),
            JOINED_BUCKETS,
        )?
        .set_buckets_for_metric(
            Matcher::Full("leep_blob_miss_seconds".into()),
            MISS_SECONDS_BUCKETS,
        )?
        .set_buckets_for_metric(
            Matcher::Full("leep_tick_lateness_seconds".into()),
            LATENESS_BUCKETS,
        )?
        .install_recorder()
        .context("installing metrics recorder")?;
    leep_server::observe::record_build_info();
    let upkeep = handle.clone();
    tokio::spawn(async move {
        loop {
            tokio::time::sleep(std::time::Duration::from_secs(5)).await;
            upkeep.run_upkeep();
        }
    });
    Ok(leep_server::observe::metrics_app(move || handle.render()))
}

/// A tick is due every 100 ms and is normally late by under a millisecond;
/// a stall can last minutes.
const LATENESS_BUCKETS: &[f64] = &[
    0.001, 0.005, 0.025, 0.1, 0.25, 0.5, 1.0, 2.5, 5.0, 10.0, 30.0, 60.0, 300.0,
];
const SECONDS_BUCKETS: &[f64] = &[
    0.001, 0.0025, 0.005, 0.01, 0.025, 0.05, 0.1, 0.25, 0.5, 1.0, 2.5, 5.0, 10.0,
];
/// A pack view miss takes microseconds when its stamp is unchanged and up
/// to a pack listing when it is not (ADR 0070).
const MISS_SECONDS_BUCKETS: &[f64] = &[
    0.00001, 0.000025, 0.00005, 0.0001, 0.00025, 0.0005, 0.001, 0.0025, 0.005, 0.01, 0.025, 0.1,
    1.0,
];
const ATTEMPT_BUCKETS: &[f64] = &[1.0, 2.0, 3.0, 4.0, 6.0, 8.0, 12.0, 16.0, 24.0, 32.0];
/// Lands per group commit; a batch holds at most 64.
const BATCH_BUCKETS: &[f64] = &[1.0, 2.0, 4.0, 8.0, 16.0, 32.0, 64.0];
/// Plain writes per SQLite commit, which holds at most 256.
const JOINED_BUCKETS: &[f64] = &[1.0, 2.0, 4.0, 8.0, 16.0, 32.0, 64.0, 128.0, 256.0];

async fn shutdown_signal() {
    let ctrl_c = async {
        let _ = tokio::signal::ctrl_c().await;
    };
    #[cfg(unix)]
    let term = async {
        match tokio::signal::unix::signal(tokio::signal::unix::SignalKind::terminate()) {
            Ok(mut s) => {
                s.recv().await;
            }
            Err(_) => std::future::pending::<()>().await,
        }
    };
    #[cfg(not(unix))]
    let term = std::future::pending::<()>();
    tokio::select! {
        _ = ctrl_c => {},
        _ = term => {},
    }
    tracing::info!("shutting down");
}

/// Subcommands that open no store, so the store and server flags every
/// subcommand inherits (`global = true`) mean nothing to them.
const STORELESS_SUBCOMMANDS: [&str; 4] = [
    "hash-token",
    "gen-token",
    "gen-signing-key",
    "backup-verify",
];

/// [`Args`]'s command, with the inherited flags left out of the help of
/// [`STORELESS_SUBCOMMANDS`]. They stay accepted there (in either position,
/// and from the environment), so no existing invocation breaks: each
/// subcommand gets its own hidden copy of every global flag, which clap
/// then treats exactly like the copy it would have propagated. No
/// option's environment value shows in help (`leep_core::help_env`).
fn cli() -> clap::Command {
    let cmd = leep_core::help_env::hide_env_values(<Args as clap::CommandFactory>::command())
        .version(version());
    let globals: Vec<clap::Arg> = cmd
        .get_arguments()
        .filter(|a| a.is_global_set())
        .cloned()
        .collect();
    STORELESS_SUBCOMMANDS.iter().fold(cmd, |cmd, name| {
        cmd.mut_subcommand(name, |sc| {
            globals
                .iter()
                .fold(sc, |sc, a| sc.arg(a.clone().hide(true)))
        })
    })
}

fn parse_args<I, T>(argv: I) -> Result<Args, clap::Error>
where
    I: IntoIterator<Item = T>,
    T: Into<std::ffi::OsString> + Clone,
{
    let mut cmd = cli();
    let matches = cmd.try_get_matches_from_mut(argv)?;
    let unset = |id| matches.value_source(id) == Some(clap::parser::ValueSource::DefaultValue);
    let default_stores = DefaultStores {
        meta: unset("meta"),
        blobs: unset("blobs"),
    };
    let mut args = <Args as clap::FromArgMatches>::from_arg_matches(&matches)
        .map_err(|e| e.format(&mut cmd))?;
    args.default_stores = default_stores;
    Ok(args)
}

/// Fail when a subcommand would open a default store that is not here. The
/// defaults suit a server tried out in a directory; a command run without
/// the server's settings (from cron, say) would name a path nobody chose.
fn check_settings(args: &Args) -> anyhow::Result<()> {
    let needs_blobs = match &args.command {
        // The server creates its stores, `restore` fills new ones, and the
        // others open none.
        None | Some(Cmd::Restore(_) | Cmd::BackupVerify(_)) => return Ok(()),
        Some(Cmd::HashToken | Cmd::GenToken { .. } | Cmd::GenSigningKey { .. }) => return Ok(()),
        // `migrate` may create the database, in a directory that exists.
        Some(Cmd::Migrate { .. }) => {
            if args.default_stores.meta && !std::path::Path::new("./leep-data").is_dir() {
                anyhow::bail!(missing_settings("LEEP_META is"));
            }
            return Ok(());
        }
        // These two read only metadata (`repair::open_meta_only`).
        Some(
            Cmd::CompactChangesets { .. }
            | Cmd::Notes { .. }
            | Cmd::IndexReviews(_)
            | Cmd::IndexSquashHolds(_),
        ) => false,
        Some(
            Cmd::Gc { .. }
            | Cmd::Repack(_)
            | Cmd::DeriveSearch { .. }
            | Cmd::Verify(_)
            | Cmd::Repair(_)
            | Cmd::Backup(_)
            | Cmd::UpgradeIndex(_),
        ) => true,
    };
    let meta = args.default_stores.meta && !std::path::Path::new("./leep-data/meta.db").exists();
    let blobs = needs_blobs
        && args.default_stores.blobs
        && !std::path::Path::new("./leep-data/blobs").is_dir();
    match (meta, blobs) {
        (false, false) => Ok(()),
        (true, false) => anyhow::bail!(missing_settings("LEEP_META is")),
        (false, true) => anyhow::bail!(missing_settings("LEEP_BLOBS is")),
        (true, true) => anyhow::bail!(missing_settings("LEEP_META and LEEP_BLOBS are")),
    }
}

fn missing_settings(which: &str) -> String {
    format!(
        "{which} not set, and there is no default store (./leep-data) in this directory; run \
         this with the server's settings (its environment file), or pass --meta and --blobs"
    )
}

/// Colour text logs only on a terminal: escapes in a log file or a
/// journal are noise to every reader and grep. A non-empty `NO_COLOR`
/// (no-color.org) turns them off on a terminal too.
fn log_colours(terminal: bool, no_color: Option<std::ffi::OsString>) -> bool {
    terminal && no_color.is_none_or(|v| v.is_empty())
}

/// Main thread stack on Linux; Windows gives 1 MiB, which the debug build's
/// large subcommand futures overflow.
const MAIN_STACK_BYTES: usize = 8 * 1024 * 1024;

/// glibc gives each thread that contends for the heap an arena of its own, up
/// to eight per CPU, and each keeps what is freed in it. A server whose
/// requests free buffers on other threads than allocated them kept 2.7 GB
/// resident with 1.19 GB in use over 32 arenas at 1M changesets. Two arenas
/// cap that, as for the importer (`leep-git`). Must run before any thread
/// starts; an operator's `MALLOC_ARENA_MAX` (which glibc reads itself) wins.
#[cfg(all(target_os = "linux", target_env = "gnu"))]
fn limit_malloc_arenas() {
    if std::env::var_os("MALLOC_ARENA_MAX").is_some() {
        return;
    }
    // SAFETY: mallopt only sets an allocator parameter; no other thread exists yet.
    unsafe {
        libc::mallopt(libc::M_ARENA_MAX, 2);
    }
}

#[cfg(not(all(target_os = "linux", target_env = "gnu")))]
fn limit_malloc_arenas() {}

/// On Linux, jemalloc: each thread keeps a cache of small allocations and
/// takes them without a lock, where glibc's two arenas made every worker
/// wait for the others (ADR 0159). C code the server links (zstd, SQLite)
/// still allocates with the system's malloc. macOS and Windows keep the
/// system's allocator, where it was not measured.
#[cfg(target_os = "linux")]
#[global_allocator]
static ALLOCATOR: tikv_jemallocator::Jemalloc = tikv_jemallocator::Jemalloc;

/// jemalloc's settings, read before its first allocation. Four arenas: its
/// default, four per CPU, kept more memory in partly used pages in soaks,
/// and was no faster with many clients landing at once (ADR 0159). An
/// operator's `_RJEM_MALLOC_CONF` is read after this and wins.
#[cfg(target_os = "linux")]
#[unsafe(export_name = "_rjem_malloc_conf")]
#[used]
static JEMALLOC_CONF: JemallocConf = JemallocConf(c"narenas:4".as_ptr());

/// A C string jemalloc reads as `const char *malloc_conf`.
#[cfg(target_os = "linux")]
#[repr(transparent)]
struct JemallocConf(*const std::ffi::c_char);

// SAFETY: it points at a constant string that nothing writes.
#[cfg(target_os = "linux")]
unsafe impl Sync for JemallocConf {}

static OPEN_FILE_LIMIT: std::sync::OnceLock<Option<(u64, u64)>> = std::sync::OnceLock::new();

fn main() -> anyhow::Result<()> {
    #[cfg(target_os = "linux")]
    leep_server::observe::heap_is_jemalloc();
    limit_malloc_arenas();
    // The file store keeps every pack open (see leep_store::fdlimit).
    let _ = OPEN_FILE_LIMIT.set(leep_store::raise_open_file_limit());
    // Built here, on the thread that holds the main arena, before any
    // other thread allocates (`spread_workers_over_arenas`).
    let starts = Arc::new(ThreadStarts::default());
    let rt = spread_workers_over_arenas(build_runtime(&starts)?, &starts, ARENA_SPREAD_WAIT);
    std::thread::Builder::new()
        .name("main".into())
        .stack_size(MAIN_STACK_BYTES)
        .spawn(move || rt.block_on(run()))
        .context("spawning main thread")?
        .join()
        .unwrap_or_else(|panic| std::panic::resume_unwind(panic))
}

/// Runtime threads started so far, counted by `on_thread_start`.
#[derive(Default)]
struct ThreadStarts {
    n: std::sync::Mutex<usize>,
    started: std::sync::Condvar,
}

impl ThreadStarts {
    fn count(&self) {
        *self.n.lock().unwrap_or_else(|e| e.into_inner()) += 1;
        self.started.notify_all();
    }

    /// Wait, allocating nothing, until `n` threads have started or `limit`
    /// has passed. Whether they all started.
    fn wait_for(&self, n: usize, limit: std::time::Duration) -> bool {
        let count = self.n.lock().unwrap_or_else(|e| e.into_inner());
        let (count, _) = self
            .started
            .wait_timeout_while(count, limit, |c| *c < n)
            .unwrap_or_else(|e| e.into_inner());
        *count >= n
    }
}

fn build_runtime(starts: &Arc<ThreadStarts>) -> anyhow::Result<tokio::runtime::Runtime> {
    let starts = Arc::clone(starts);
    tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .on_thread_start(move || {
            // A thread takes its arena at its first allocation. Workers
            // allocate before this hook today, but that is std's and
            // tokio's doing; this one makes sure the arena is taken before
            // the count lets the waiting thread go on.
            drop(std::hint::black_box(Box::new(0u64)));
            starts.count()
        })
        .build()
        .context("building tokio runtime")
}

/// How long [`spread_workers_over_arenas`] waits for the workers: only
/// glibc hands out arenas this way.
const ARENA_SPREAD_WAIT: std::time::Duration = if cfg!(all(target_os = "linux", target_env = "gnu"))
{
    std::time::Duration::from_secs(1)
} else {
    std::time::Duration::ZERO
};

/// glibc gives a thread its arena at its first allocation: a new one while
/// fewer than the limit exist (`limit_malloc_arenas`), else the next in a
/// ring that starts at the main arena, the first whose lock it gets at
/// once. A thread keeps its arena for life. The workers allocate as they
/// start, and `on_thread_start` allocates before it counts (`build_runtime`).
/// When another thread built the
/// runtime, it took an arena of its own and went on allocating in it, so a
/// worker that found that arena busy took the next, and two workers shared
/// one: 10 starts in 40 served about half the pages a second on two CPUs.
/// Here the runtime is built on the thread that holds the main arena, which
/// waits, allocating nothing, until every worker has started: the first
/// workers get arenas of their own and the last the main arena, so with as
/// many arenas as workers each has its own, and with fewer they share
/// about evenly. A worker that has not started within `limit` is not
/// waited for.
fn spread_workers_over_arenas(
    rt: tokio::runtime::Runtime,
    starts: &ThreadStarts,
    limit: std::time::Duration,
) -> tokio::runtime::Runtime {
    if !limit.is_zero() {
        starts.wait_for(rt.metrics().num_workers(), limit);
    }
    rt
}

async fn run() -> anyhow::Result<()> {
    let args = parse_args(std::env::args_os()).unwrap_or_else(|e| e.exit());
    let filter = EnvFilter::try_from_default_env().unwrap_or_else(|_| "info".into());
    // These print their report on stdout, so logs go to stderr.
    let (writer, terminal) = if matches!(
        args.command,
        Some(
            Cmd::Verify(_)
                | Cmd::Repair(_)
                | Cmd::Backup(_)
                | Cmd::Restore(_)
                | Cmd::BackupVerify(_)
                | Cmd::UpgradeIndex(_)
                | Cmd::IndexReviews(_)
                | Cmd::IndexSquashHolds(_)
        )
    ) {
        (
            BoxMakeWriter::new(std::io::stderr),
            std::io::IsTerminal::is_terminal(&std::io::stderr()),
        )
    } else if args.command.is_some() {
        // A one-shot command whose reader went away (`gc | head`) ends
        // quietly, as its own output does.
        (
            BoxMakeWriter::new(|| leep_core::stdout::Stdout),
            std::io::IsTerminal::is_terminal(&std::io::stdout()),
        )
    } else {
        // The server outlives whoever reads its logs.
        (
            BoxMakeWriter::new(std::io::stdout),
            std::io::IsTerminal::is_terminal(&std::io::stdout()),
        )
    };
    match args.log_format {
        LogFormat::Text => tracing_subscriber::fmt()
            .with_ansi(log_colours(terminal, std::env::var_os("NO_COLOR")))
            .with_env_filter(filter)
            .with_writer(writer)
            .init(),
        LogFormat::Json => tracing_subscriber::fmt()
            .json()
            .with_ansi(false)
            .with_env_filter(filter)
            .with_writer(writer)
            .init(),
    }
    if let Some(Some((before, after))) = OPEN_FILE_LIMIT.get() {
        tracing::debug!(before, after, "open file limit");
    }
    NO_MIGRATE.store(args.no_migrate, std::sync::atomic::Ordering::Relaxed);
    META_POOL_SIZE.store(args.meta_pool_size, std::sync::atomic::Ordering::Relaxed);
    if let Some(n) = args.meta_land_pool_size {
        META_LAND_POOL_SIZE.store(n, std::sync::atomic::Ordering::Relaxed);
    }
    if let Some(n) = args.meta_index_pool_size {
        META_INDEX_POOL_SIZE.store(n, std::sync::atomic::Ordering::Relaxed);
    }
    DERIVE_CACHE_BYTES.store(
        args.derive_cache_bytes,
        std::sync::atomic::Ordering::Relaxed,
    );
    if let Err(e) = check_settings(&args) {
        // These report "could not run" as 2.
        if matches!(
            args.command,
            Some(
                Cmd::Verify(_)
                    | Cmd::Repair(_)
                    | Cmd::Backup(_)
                    | Cmd::UpgradeIndex(_)
                    | Cmd::IndexReviews(_)
                    | Cmd::IndexSquashHolds(_)
            )
        ) {
            eprintln!("error: {e:#}");
            std::process::exit(backup_cli::EXIT_COULD_NOT_RUN);
        }
        return Err(e);
    }
    match args.command {
        Some(Cmd::Migrate { dry_run, status }) => {
            return run_migrate(&args.meta, dry_run, status).await
        }
        Some(Cmd::Gc {
            phase,
            retire_mark_rows: true,
            ..
        }) => {
            if phase.is_some() {
                anyhow::bail!("--retire-mark-rows takes no phase");
            }
            return run_retire_mark_rows(&args.meta, &args.blobs).await;
        }
        Some(Cmd::Gc {
            phase,
            dry_run: false,
            fence,
            unsafe_no_fence,
            unsafe_fence,
            unreachable: true,
            condemn_only,
            collect_only,
            changeset_grace,
            batch,
            rate,
            max_delete,
            index_fence,
            tombstone_retention,
            metrics_file,
            debug_pause_at,
            reach_full,
            ..
        }) => {
            if phase.is_some() {
                anyhow::bail!("--unreachable takes no phase; use --condemn-only or --collect-only");
            }
            let bounds = sweep_cli::ServerBounds {
                request_timeout: args.request_timeout,
                statement_timeout: statement_timeout(
                    args.meta_statement_timeout,
                    args.request_timeout,
                ),
                postgres: args.meta.starts_with("postgres"),
            };
            if !(unsafe_fence || unsafe_no_fence || fence.is_zero()) {
                if let Some(why) = sweep_cli::changeset_fence_shortfall(fence, &bounds, index_fence)
                {
                    anyhow::bail!(
                        "{why}, or pass --unsafe-fence if no server runs with these bounds"
                    );
                }
            }
            let blobs = leep_store::open_blob_store(&args.blobs).context("opening blob store")?;
            let meta = open_meta(&args.meta).await.context("opening meta store")?;
            let repo = new_repo(blobs, meta);
            let opts = leep_derive::changeset_sweep::SweepOptions {
                grace: changeset_grace,
                fence,
                unsafe_no_fence,
                batch,
                rate,
                max_delete,
                index_fence,
                tombstone_retention,
                full: reach_full,
                pause_at: debug_pause_at,
            };
            let phase = match (condemn_only, collect_only) {
                (true, _) => sweep_cli::SweepPhase::Condemn,
                (_, true) => sweep_cli::SweepPhase::Collect,
                _ => sweep_cli::SweepPhase::Both,
            };
            return sweep_cli::run_sweep(&repo, phase, &opts, metrics_file.as_deref()).await;
        }
        Some(Cmd::Gc {
            phase,
            grace,
            unreachable: true,
            ref_log_retention,
            exact_trees,
            ..
        }) => {
            if phase.is_some() {
                anyhow::bail!("--unreachable takes no phase");
            }
            return run_unreachable_report(
                &args.meta,
                &args.blobs,
                leep_derive::gc_unreachable::UnreachableOptions {
                    now: std::time::SystemTime::now()
                        .duration_since(std::time::UNIX_EPOCH)
                        .map_or(0, |d| d.as_secs() as i64),
                    grace,
                    ref_log_retention,
                    exact_trees,
                },
            )
            .await;
        }
        Some(Cmd::Gc {
            phase,
            dry_run,
            grace,
            fence,
            unsafe_no_fence,
            unsafe_fence,
            full,
            backup_fence,
            backups,
            tombstone_retention,
            ..
        }) => {
            let mark = if full {
                leep_derive::gc::Mark::Full
            } else {
                leep_derive::gc::Mark::Incremental
            };
            // A zero fence is refused below unless --unsafe-no-fence.
            if !unsafe_no_fence && !fence.is_zero() {
                let bounds = sweep_cli::ServerBounds {
                    request_timeout: args.request_timeout,
                    statement_timeout: statement_timeout(
                        args.meta_statement_timeout,
                        args.request_timeout,
                    ),
                    postgres: args.meta.starts_with("postgres"),
                };
                if let Some(why) = sweep_cli::blob_fence_shortfall(fence, &bounds) {
                    if dry_run || unsafe_fence {
                        tracing::warn!("{why}");
                    } else {
                        anyhow::bail!(
                            "{why}, or pass --unsafe-fence if no server runs with these bounds"
                        );
                    }
                }
            }
            if grace < leep_derive::derived_segments::FILTER_ROUND_MAX * 2 {
                tracing::warn!(
                    grace = ?grace,
                    "--grace is under twice the hour a derived segment pass may hold a stored \
                     blob before its manifest names it (ADR 0109): a blob such a pass is about \
                     to name can be condemned and collected; safe only while no server runs a \
                     derived segment pass"
                );
            }
            let backup_fence = match (full, backup_fence, backups) {
                (_, Some(f), _) => Some(f),
                (_, None, Some(dir)) => {
                    let now = std::time::SystemTime::now()
                        .duration_since(std::time::UNIX_EPOCH)
                        .map_or(0, |d| d.as_secs() as i64);
                    let f = sweep_cli::backup_fence_from(&dir, now)?;
                    tracing::info!(backup_fence = ?f, "backup fence from sealed backups");
                    Some(f)
                }
                (false, None, None) => None,
                (true, None, None) if dry_run => None,
                (true, None, None) => anyhow::bail!(
                    "gc --full frees the trees of deleted changesets, which a backup in flight \
                     may still need: pass --backups DIR or --backup-fence (ADR 0059 section 6)"
                ),
            };
            if let Some(f) = backup_fence {
                sweep_cli::check_backup_fence(f, tombstone_retention)?;
            }
            return run_gc(
                &args.meta,
                &args.blobs,
                phase,
                leep_derive::gc::GcOptions {
                    grace,
                    fence,
                    unsafe_no_fence,
                    dry_run,
                    backup_fence,
                },
                mark,
            )
            .await;
        }
        Some(Cmd::Repack(r)) => return repack_cli::run_repack(&args.meta, &args.blobs, r).await,
        Some(Cmd::CompactChangesets {
            dry_run,
            retrain,
            dict_size,
            samples,
        }) => {
            let opts = leep_meta::compact::CompactOptions {
                dict_size,
                samples,
                retrain,
                dry_run,
                ..Default::default()
            };
            return run_compact(&args.meta, opts).await;
        }
        Some(Cmd::DeriveSearch { rev }) => {
            return run_derive_search(&args.meta, &args.blobs, &rev).await
        }
        Some(Cmd::Notes {
            cmd: NotesCmd::Revoke { principal },
        }) => return run_revoke_notes(&args.meta, &principal).await,
        Some(Cmd::Notes {
            cmd: NotesCmd::Unreport { id, reporter },
        }) => return run_unreport_notes(&args.meta, id, reporter.as_deref()).await,
        Some(Cmd::Notes {
            cmd: NotesCmd::Unendorse { id, by },
        }) => return run_unendorse_notes(&args.meta, id, by.as_deref()).await,
        Some(Cmd::Verify(v)) => {
            std::process::exit(repair::run_verify(&args.meta, &args.blobs, v).await)
        }
        Some(Cmd::Repair(r)) => {
            std::process::exit(repair::run_repair(&args.meta, &args.blobs, r).await)
        }
        Some(Cmd::Backup(b)) => {
            std::process::exit(backup_cli::run_backup(&args.meta, &args.blobs, b).await)
        }
        Some(Cmd::Restore(r)) => std::process::exit(
            backup_cli::run_restore(&args.meta, &args.blobs, args.no_migrate, r).await,
        ),
        Some(Cmd::BackupVerify(v)) => std::process::exit(backup_cli::run_verify_backup(v).await),
        Some(Cmd::UpgradeIndex(u)) => {
            std::process::exit(upgrade_cli::run_upgrade_index(&args.meta, &args.blobs, u).await)
        }
        Some(Cmd::IndexReviews(a)) => {
            std::process::exit(index_reviews_cli::run_index_reviews(&args.meta, a).await)
        }
        Some(Cmd::IndexSquashHolds(a)) => {
            std::process::exit(index_squash_holds_cli::run_index_squash_holds(&args.meta, a).await)
        }
        Some(cmd) => return run_command(cmd),
        None => {}
    }
    check_open_listen(
        args.listen,
        args.tokens_file.is_some(),
        args.insecure_no_auth,
    )?;
    if let Some(addr) = args.metrics_listen {
        warn_open_metrics(addr);
    }
    let metrics_app = args.metrics_listen.map(|_| install_metrics()).transpose()?;
    let read_concurrency = leep_server::read_limits::ReadConcurrency::parse(&args.read_concurrency)
        .map_err(anyhow::Error::msg)?;
    let search_pool = match args.search_pool_permits {
        Some(CountOrOff::Off) => None,
        Some(CountOrOff::Count(n)) => Some(n),
        None => Some(leep_server::read_limits::default_search_pool_permits(
            args.meta_pool_size,
        )),
    };
    let body_limits = leep_server::limits::BodyLimits {
        max_blob_bytes: args.max_blob_bytes.min(args.max_body_bytes),
        max_json_bytes: args.max_json_body_bytes.min(args.max_body_bytes),
        max_inflight_bytes: args.max_inflight_bytes,
    };
    body_limits.validate().map_err(anyhow::Error::msg)?;
    let read_max_body = match (args.read_max_body_bytes, &args.tokens_file) {
        (Some(n), _) => Some(n),
        (None, Some(_)) => Some(leep_server::DEFAULT_READ_MAX_BODY_BYTES),
        (None, None) => None,
    };
    let config = ConfigHandle::load(ReloadSources {
        tokens_file: args.tokens_file.clone(),
        signing_keys_file: args.signing_keys_file.clone(),
        review_policy_file: args.review_policy_file.clone(),
        checks_policy_file: args.checks_policy_file.clone(),
        limit_defaults: LimitDefaults {
            rate: args.rate_limit,
            burst: args.rate_burst,
            concurrency: args.max_concurrent_per_token,
            read_max_body,
            agents_factor: args.agents_limit_factor,
        },
        require_signatures: args.require_signatures.clone(),
        require_review: args.require_review.clone(),
        protect_refs: args.protect_refs.clone(),
    })
    .map_err(anyhow::Error::msg)?;
    log_config(&config.current());
    ensure_local_dirs(&args.meta, &args.blobs)?;

    let (mut blobs, pack_store) = open_server_blobs(&args)?;
    leep_server::set_frame_cache_bytes(args.batch_frame_cache_bytes);
    if args.cache_bytes > 0 {
        blobs =
            Arc::new(CachedBlobStore::new(ArcBlobs(blobs), args.cache_bytes)) as Arc<dyn BlobStore>;
    }
    let bound = statement_timeout(args.meta_statement_timeout, args.request_timeout);
    if args.meta.starts_with("postgres") {
        match bound {
            Some(t) => tracing::info!(
                statement_timeout_s = t.as_secs_f64(),
                "metadata statements are bounded"
            ),
            None => tracing::warn!(
                "metadata statements are unbounded: a query whose request timed out runs on in \
                 Postgres until it ends"
            ),
        }
    }
    let meta = open_meta_bounded(&args.meta, bound, args.meta_pool_min)
        .await
        .context("opening meta store")?;
    if let Some(v) = meta.schema_version().await? {
        metrics::gauge!("leep_schema_version").set(v as f64);
    }
    // The land policy comes from the reloadable config, not from the repo.
    let mut repo = new_repo(blobs, meta);
    if let Some(jobs) = args.derive_jobs {
        repo = repo.with_derive_jobs(jobs as usize);
    }
    repo = repo.with_search_pool_permits(search_pool);
    repo = match land_queue_bound(&args)? {
        Some(leep_derive::LandQueueBound::Batches(n)) => repo.with_land_queue_batches(Some(n)),
        Some(leep_derive::LandQueueBound::Seconds(d)) => repo.with_land_queue_seconds(Some(d)),
        None => repo.with_land_queue_batches(None),
    };
    repo = repo
        .with_land_max_batch(args.land_max_batch)
        .with_land_pipeline(args.land_pipeline == Switch::On)
        .with_land_batch_replay_limit(match args.land_batch_replay_ms {
            None => Some(leep_derive::MAX_BATCH_REPLAY),
            Some(CountOrOff::Off) => None,
            Some(CountOrOff::Count(ms)) => Some(std::time::Duration::from_millis(ms as u64)),
        });
    repo = repo
        .with_land_fast_path(args.land_fast_path == Switch::On)
        .with_land_conflicts(land_conflicts(&args))
        .with_lazy_create_trees(args.lazy_create_trees == Switch::On)
        .with_blame_tracking(args.warm_blame_paths)
        .with_blame_limits(args.blame_max_bytes, args.blame_max_lines)
        .with_blame_memory(args.blame_memory);
    if args.sessions == Switch::Off {
        repo = repo.with_coord(None);
    }
    check_events_retention(args.events_retention).map_err(anyhow::Error::msg)?;
    repo = repo
        .with_notices(args.notices == Switch::On)
        .with_events_retention(args.events_retention.as_secs() as i64)
        .with_review_request_expiry(match args.review_request_expiry {
            DurationOrOff::Off => None,
            DurationOrOff::For(d) => Some(d.as_secs().max(1) as i64),
        });
    leep_core::refname::validate(&args.default_ref)
        .map_err(|e| anyhow::anyhow!("--default-ref: {e}"))?;
    repo = repo.with_default_ref(&args.default_ref);
    repo = repo.with_review_overlap_cache(args.review_overlap_cache_bytes);
    repo = repo.with_session_stale_after(match args.session_stale_after {
        DurationOrOff::Off => 0,
        DurationOrOff::For(d) => d.as_secs().max(1) as i64,
    });
    if repo.coord().is_some() {
        tracing::info!(
            notices = args.notices == Switch::On,
            "overlap notices in answers (ADR 0096)"
        );
    }
    match repo.coord() {
        Some(_) => tracing::info!("keeping sessions (ADR 0095)"),
        None => tracing::info!("keeping no sessions: /v1/sessions answers 404"),
    }
    if let Some(bound) = args.debug_session_create_bound {
        tracing::warn!(
            ?bound,
            "testing only: session update bound of a create changed"
        );
        leep_server::sessions::set_create_hook_bound(bound);
    }
    leep_server::sessions::spawn_session_tasks(repo.clone());
    let read_limits = leep_server::read_limits::ReadLimits::new(&read_concurrency);
    leep_server::reload::warn_missing_refs(repo.meta().as_ref(), &config.current()).await;
    leep_server::checks::catch_up(&repo, &config.current()).await;
    if args.request_timeout.is_zero() {
        tracing::warn!("request timeout disabled: gc --fence cannot be guaranteed safe");
    }
    #[cfg(unix)]
    leep_server::reload::spawn_sighup_reload(config.clone(), repo.clone())
        .context("installing the SIGHUP handler")?;
    leep_server::reload::spawn_token_expiry_gauges(
        config.clone(),
        std::time::Duration::from_secs(60),
    );
    leep_server::observe::spawn_memory_upkeep(repo.clone(), args.malloc_trim_bytes);
    leep_server::stall::spawn_stall_watch();
    let index_leases = index_policy(&args, &mut repo)?;
    // The same gates as the lease candidates and the search retention's
    // filter backfill (`warms_indexes`, `warms_search`).
    let warm = match (args.indexing, &index_leases) {
        _ if !warms_indexes(&args) => {
            if args.indexing == Indexing::Off {
                tracing::info!(
                    "index warming off (--indexing off): the index lease holders build the indexes"
                );
            } else {
                tracing::info!(
                    "index warming off: the first query on new history derives its indexes"
                );
            }
            None
        }
        (Indexing::Lease, Some(leases)) => {
            tracing::info!(
                interval_s = args.warm_interval.as_secs_f64(),
                kinds = ?leases.config().candidate,
                "warming the indexes whose lease this server holds"
            );
            Some(
                leep_derive::warm::Warmer::new(repo.clone(), warms_search(&args))
                    .with_leases(leases.clone()),
            )
        }
        _ => {
            tracing::info!(
                interval_s = args.warm_interval.as_secs_f64(),
                search = warms_search(&args),
                "warming indexes of moved refs in the background"
            );
            Some(leep_derive::warm::Warmer::new(
                repo.clone(),
                warms_search(&args),
            ))
        }
    };
    if let (Indexing::Lease, Some(leases)) = (args.indexing, &index_leases) {
        leases.start();
    }
    if let Some(w) = warm {
        w.spawn(args.warm_interval);
    }
    if args.warm_blame_paths > 0 && !args.warm_interval.is_zero() {
        tracing::info!(
            paths = args.warm_blame_paths,
            "keeping blames of recently blamed files current (ADR 0083)"
        );
        let mut b = leep_derive::blame_warm::BlameWarmer::new(repo.clone());
        if let Some(gate) = read_limits.blame_gate() {
            b = b.with_gate(gate);
        }
        b.spawn(args.warm_interval);
    }
    match (args.background_repack, pack_store) {
        (Switch::On, Some(store)) => {
            let auto = (args.auto_repack == Switch::On).then(|| {
                leep_server::background_repack::AutoRepackOptions {
                    objects: args.auto_repack_objects,
                    bytes: args.auto_repack_bytes,
                    max_age: match args.auto_repack_max_age {
                        DurationOrOff::For(d) => Some(d),
                        DurationOrOff::Off => None,
                    },
                    check_interval: args.auto_repack_check_interval,
                    max_batch_bytes: args.auto_repack_batch_bytes,
                    level: args.auto_repack_level,
                    object_store_interval: args.auto_repack_object_store_interval,
                    leave_loose: leave_segments_loose(args.repack_leave_segments_loose),
                    consolidate: (args.auto_repack_consolidate == Switch::On).then(|| {
                        leep_server::background_repack::ConsolidateOptions {
                            ratio: args.auto_repack_consolidate_ratio,
                            age: match args.auto_repack_consolidate_age {
                                DurationOrOff::For(d) => Some(d),
                                DurationOrOff::Off => None,
                            },
                            max_bytes: args.auto_repack_consolidate_max_bytes,
                            ..Default::default()
                        }
                    }),
                    ..Default::default()
                }
            });
            let opts = leep_server::background_repack::BackgroundRepackOptions {
                interval: args.background_repack_interval,
                trigger_packs: args.background_repack_packs,
                fence: background_repack_fence(&args),
                level: args.background_repack_level,
                auto,
                ..Default::default()
            };
            if !args.request_timeout.is_zero() && opts.fence <= args.request_timeout {
                tracing::warn!(
                    fence_s = opts.fence.as_secs_f64(),
                    request_timeout_s = args.request_timeout.as_secs_f64(),
                    "--background-repack-fence does not exceed --request-timeout: \
                     a read in another process may miss a merged pack's objects"
                );
            }
            tracing::info!(
                trigger_packs = opts.trigger_packs,
                fence_s = opts.fence.as_secs_f64(),
                level = opts.level,
                "merging packs in the background (ADR 0068)"
            );
            if let Some(a) = &opts.auto {
                tracing::info!(
                    objects = a.objects,
                    bytes = a.bytes,
                    max_age_s = a.max_age.map(|d| d.as_secs_f64()),
                    check_interval_s = a.check_interval.as_secs_f64(),
                    "compressing new objects against their previous versions in the background \
                     (ADR 0100)"
                );
                if let Some(c) = &a.consolidate {
                    tracing::info!(
                        ratio = c.ratio,
                        age_s = c.age.map(|d| d.as_secs_f64()),
                        max_bytes = c.max_bytes,
                        "consolidating delta packs in the background (ADR 0107)"
                    );
                }
            }
            let bg = leep_server::background_repack::BackgroundRepack::new(store, opts);
            let walk = bg.walk_repo_beside(&repo);
            bg.with_repo(walk).spawn();
        }
        (Switch::On, None) => {
            tracing::info!("background repack off: the blob store keeps no packs")
        }
        (Switch::Off, store) => {
            tracing::info!("background repack off (--background-repack off)");
            // What a killed repack or pack write left is swept anyway.
            if let Some(store) = store {
                let fence = background_repack_fence(&args);
                tokio::spawn(async move {
                    leep_server::background_repack::sweep_at_start(&store, fence).await
                });
            }
        }
    }
    if args.auto_compact == Switch::On {
        let schedule = leep_server::auto_compact::AutoCompactSchedule {
            interval: args.auto_compact_interval,
            step: leep_meta::auto_compact::AutoCompactOptions {
                min_rows: args.auto_compact_min_rows,
                batch: args.auto_compact_batch as usize,
                debug_pause_after: args.debug_compact_pause_after,
                ..Default::default()
            },
            ..Default::default()
        };
        if leep_server::auto_compact::spawn(&args.meta, schedule).is_some() {
            tracing::info!(
                interval_s = args.auto_compact_interval.as_secs_f64(),
                min_rows = args.auto_compact_min_rows,
                "compressing changeset rows in the background (ADR 0101)"
            );
        }
    } else {
        tracing::info!("automatic changeset compaction off (--auto-compact off)");
    }
    match args.search_retention {
        DurationOrOff::For(keep) => {
            let mut schedule = leep_server::search_retention::RetentionSchedule {
                interval: args.search_retention_interval,
                pass: leep_derive::search::retention::RetentionOptions {
                    keep,
                    filters: warms_search(&args),
                    // Where no derived segment pass expires directory
                    // filters at rest, retention deletes their rows (ADR
                    // 0109).
                    expire_filters: match (
                        args.derived_segments,
                        args.derived_segments_expire_after,
                    ) {
                        (leep_derive::derived_segments::Mode::Off, DurationOrOff::For(d)) => {
                            Some(d)
                        }
                        _ => None,
                    },
                    ..Default::default()
                },
                ..Default::default()
            };
            schedule.pass.skew = args.search_retention_skew;
            if let Some(first) = args.debug_search_retention_first {
                schedule.first = first;
                schedule.jitter = std::time::Duration::ZERO;
            }
            leep_server::search_retention::spawn(repo.clone(), schedule);
            tracing::info!(
                keep_s = keep.as_secs(),
                interval_s = args.search_retention_interval.as_secs_f64(),
                "retiring search rows of blobs no head has held for the retention (ADR 0102)"
            );
        }
        DurationOrOff::Off => {
            tracing::info!("search row retention off (--search-retention off)")
        }
    }
    let segment_passes = start_derived_segments(&args, &repo);
    // Every return from here, an error too, stops the passes and waits for
    // them: one left running as the runtime goes panics at its next timer.
    let served = async move {
        let coordination = match args.land_coordination {
            Coordination::Off => None,
            Coordination::On => Some(land_coordination(&args, repo.meta().clone())?),
        };
        if let Some((coordinator, _)) = &coordination {
            repo = repo.with_land_coordinator(coordinator.clone());
        }
        tracing::info!(
            max_blob_bytes = body_limits.max_blob_bytes,
            max_json_body_bytes = body_limits.max_json_bytes,
            max_inflight_bytes = body_limits.max_inflight_bytes,
            "request body limits"
        );
        tracing::info!(
            read_concurrency = %read_concurrency.describe(),
            search_pool_permits = ?search_pool,
            land_queue = ?repo.land_queue_bound(),
            land_max_batch = repo.land_max_batch(),
            "expensive read and land admission limits (ADR 0060, ADR 0068)"
        );
        tracing::info!(
            land_pipeline = repo.land_pipeline(),
            land_batch_replay = ?repo.land_batch_replay_limit(),
            "land batches (ADR 0072)"
        );
        tracing::info!(
            land_fast_path = repo.land_fast_path(),
            land_conflicts = repo.land_conflicts().for_ref("").name(),
            strict_land_refs = ?args.strict_land_refs,
            "land replay (ADR 0066)"
        );
        tracing::info!(
            lazy_create_trees = repo.lazy_create_trees(),
            "creates' tree nodes (ADR 0069)"
        );
        let events = repo.clone();
        let blames = repo.clone();
        let mut app = leep_server::router_with_read_classes(
            repo,
            args.max_body_bytes,
            body_limits,
            args.request_timeout,
            config,
            leep_server::ReadyOptions {
                timeout: args.ready_timeout,
                ..Default::default()
            },
            read_limits,
        );
        if let Some((_, http)) = &coordination {
            app = leep_server::coord::layer(app, http.clone());
        }
        app = app.layer(axum::Extension(leep_server::guard::AllowedHosts::new(
            &args.allow_hosts,
        )));

        let serve_options = serve_options(&args);
        let listener =
            leep_server::conn::bind(args.listen).with_context(|| format!("binding {}", args.listen))?;
        // Its own target, so a test harness can show just this line, and read
        // the address a server told to listen on port 0 got. Under
        // `leep_server`, so a `leep_server=info` filter still shows it.
        tracing::info!(target: "leep_server::listening", addr = %listener.local_addr()?, "leep-server listening");
        // Set as shutdown starts, for the readiness check of the metrics listener.
        let stopping = Arc::new(std::sync::atomic::AtomicBool::new(false));
        if let (Some(addr), Some(metrics_app)) = (args.metrics_listen, metrics_app) {
            // The health checks too: on the main port they can wait behind a crowd.
            let metrics_app = leep_server::observe::with_health_checks(
                metrics_app,
                app.clone(),
                stopping.clone(),
            );
            let l = tokio::net::TcpListener::bind(addr)
                .await
                .with_context(|| format!("binding metrics {addr}"))?;
            tracing::info!(target: "leep_server::listening", addr = %l.local_addr()?, "metrics listening on /metrics");
            tokio::spawn(async move {
                if let Err(e) = leep_server::serve(l, metrics_app, std::future::pending()).await {
                    tracing::error!(error = %e, "metrics listener stopped");
                }
            });
        }
        // Index leases are given up as soon as shutdown starts, so another
        // server takes the groups at once.
        let releasing = index_leases.clone();
        let Some((coordinator, http)) = coordination else {
            let served = leep_server::conn::serve_with(
                listener,
                app,
                async move {
                    shutdown_signal().await;
                    stopping.store(true, std::sync::atomic::Ordering::Relaxed);
                    // Blames waiting for memory end, so their connections close.
                    blames.stop_blame_waits();
                    leep_server::sessions::stop_events(&events).await;
                    if let Some(l) = releasing {
                        l.shutdown().await;
                    }
                },
                serve_options,
            )
            .await;
            return Ok(served?);
        };
        // Leases are given up as soon as shutdown starts, so another server
        // takes the refs at once; lands still in flight here are handed back.
        let leases = coordinator.clone();
        let server = tokio::spawn(leep_server::conn::serve_with(
            listener,
            app,
            async move {
                shutdown_signal().await;
                stopping.store(true, std::sync::atomic::Ordering::Relaxed);
                blames.stop_blame_waits();
                leep_server::sessions::stop_events(&events).await;
                leases.shutdown().await;
                if let Some(l) = releasing {
                    l.shutdown().await;
                }
            },
            serve_options,
        ));
        let address = coordinator.config().address.clone();
        if let Err(e) = http.check_self(&address).await {
            coordinator.shutdown().await;
            return Err(e);
        }
        coordinator.start();
        tracing::info!(
            advertise = %address,
            holder = %coordinator.config().holder,
            "coordinating lands with other servers"
        );
        let served = server.await;
        served.context("server task")??;
        Ok::<(), anyhow::Error>(())
    }
    .await;
    if let Some(passes) = segment_passes {
        passes.stop().await;
    }
    served
}

/// Whether this server warms indexes in the background: `--indexing local`
/// or `lease` (as a candidate for each group's lease) with warming on. The
/// search group is among them when `--warm-search` is set too. Shared by
/// the warmer, the lease candidates and the search retention's filter
/// backfill, so they cannot disagree on where filters are built.
fn warms_indexes(args: &Args) -> bool {
    args.indexing != Indexing::Off && !args.warm_interval.is_zero()
}

/// Whether this server warms the code-search index, so the search row
/// retention's backfill checks the current heads' directory filters and
/// derives the missing ones: elsewhere a head is expected to lack them. In
/// `lease` mode only when the search group is among the groups it competes
/// for ([`index_groups`], what [`index_policy`] uses), so `--index-kinds
/// history` never derives search rows; `local` mode ignores the flag.
fn warms_search(args: &Args) -> bool {
    if !warms_indexes(args) {
        return false;
    }
    match args.indexing {
        Indexing::Lease => {
            index_groups(args).is_ok_and(|g| g.contains(&leep_derive::indexing::IndexGroup::Search))
        }
        _ => args.warm_search,
    }
}

/// The index groups `--index-kinds` names (every group when empty), less
/// the search group without `--warm-search`: those a `lease` server
/// competes for. The search group's lease name before ADR 0094 counts as
/// `search`.
fn index_groups(args: &Args) -> anyhow::Result<Vec<leep_derive::indexing::IndexGroup>> {
    use leep_derive::indexing::IndexGroup;
    let mut groups = Vec::new();
    for k in &args.index_kinds {
        let k = k.trim();
        let k = if k == leep_derive::search::RETIRED_TREE_KIND {
            "search"
        } else {
            k
        };
        let g = IndexGroup::parse(k).ok_or_else(|| {
            anyhow::anyhow!("--index-kinds: unknown index {k:?}; use history, log-filter or search")
        })?;
        if !groups.contains(&g) {
            groups.push(g);
        }
    }
    if groups.is_empty() {
        groups = IndexGroup::ALL.to_vec();
    }
    if !args.warm_search {
        groups.retain(|g| *g != IndexGroup::Search);
    }
    Ok(groups)
}

/// The index leases and query policy of `--indexing lease|off` (ADR 0058),
/// set on `repo`; `None` in `local` mode.
fn index_policy(
    args: &Args,
    repo: &mut Repo,
) -> anyhow::Result<Option<Arc<leep_derive::indexing::IndexLeases>>> {
    use leep_derive::indexing::{
        Budgets, IndexGroup, IndexLeaseConfig, IndexLeases, IndexMode, IndexPolicy,
    };
    let mode = match args.indexing {
        Indexing::Local => {
            if !args.index_kinds.is_empty() {
                tracing::warn!("--index-kinds has no effect in --indexing local");
            }
            return Ok(None);
        }
        Indexing::Lease => IndexMode::Lease,
        Indexing::Off => IndexMode::Off,
    };
    if !repo.meta().supports_leases() {
        anyhow::bail!(
            "--indexing lease and off need a metadata store with leases (Postgres, SQLite)"
        );
    }
    // The search group's lease name before ADR 0094, still accepted so a
    // configuration written for it keeps its meaning.
    for k in &args.index_kinds {
        let k = k.trim();
        if k == leep_derive::search::RETIRED_TREE_KIND {
            tracing::warn!(
                "--index-kinds {k} is deprecated: the search group is now {}; use `search`",
                IndexGroup::Search.lease_name()
            );
        }
    }
    let groups = index_groups(args)?;
    let mut id = [0u8; 16];
    getrandom::fill(&mut id).map_err(|e| anyhow::anyhow!("random holder id: {e}"))?;
    let cfg = IndexLeaseConfig::new(
        hex::encode(id),
        args.advertise_url.clone().unwrap_or_default(),
    )
    .with_candidates(
        // `mode` is `Lease` exactly when `--indexing` is not `off` here.
        if warms_indexes(args) {
            groups
        } else {
            Vec::new()
        },
    );
    let leases = IndexLeases::new(repo.meta().clone(), cfg);
    let budgets = Budgets {
        scan: args.query_scan_budget,
        blame: args.blame_scan_budget,
        search_files: args.search_scan_budget,
        search_bytes: args.search_scan_bytes,
        legacy_factor: args.legacy_scan_factor as usize,
    };
    let policy = IndexPolicy::new(mode, leases.clone())
        .with_budgets(budgets)
        .with_index_wait(args.index_wait, args.index_waiters)
        .with_request_timeout(args.request_timeout);
    *repo = repo.clone().with_index_policy(Arc::new(policy));
    tracing::info!(
        mode = if mode == IndexMode::Lease { "lease" } else { "off" },
        holder = %leases.config().holder,
        "queries never derive an index while its lease lives (ADR 0058)"
    );
    Ok(Some(leases))
}

/// The land coordinator and its HTTP side, from the flags (ADR 0056).
fn land_coordination(
    args: &Args,
    meta: Arc<dyn leep_core::MetaStore>,
) -> anyhow::Result<(
    Arc<leep_derive::land_coord::LandCoordinator>,
    Arc<leep_server::coord::Coordination>,
)> {
    let Some(address) = args.advertise_url.clone() else {
        anyhow::bail!("--land-coordination on needs --advertise-url");
    };
    if args.peer_url_prefix.is_empty() && args.peer_cidr.is_empty() {
        anyhow::bail!("--land-coordination on needs --peer-url-prefix or --peer-cidr");
    }
    if !meta.supports_leases() {
        anyhow::bail!("--land-coordination on needs a Postgres or SQLite metadata store");
    }
    if args.land_lease_renew.is_zero() || args.land_lease_ttl < args.land_lease_renew * 2 {
        anyhow::bail!("--land-lease-ttl must be at least twice --land-lease-renew");
    }
    let policy = leep_server::coord::PeerPolicy {
        prefixes: args.peer_url_prefix.clone(),
        cidrs: args.peer_cidr.clone(),
        allow_plain_http: args.peer_allow_plain_http,
    };
    // Before the advertise URL is checked against the prefixes, so a
    // malformed prefix is named as such.
    policy.validate().map_err(anyhow::Error::msg)?;
    policy
        .check_url(&address)
        .map_err(|e| anyhow::anyhow!("--advertise-url: {e}"))?;
    if !policy.recognises_peers() {
        tracing::warn!(
            "the peer allow-list names hosts only (no --peer-cidr, no IP address in \
             --peer-url-prefix): no request is recognised as a peer's, so forwarded lands \
             are charged the per-token concurrency limit again on the coordinating server, \
             and one that arrives at a server that no longer leads is forwarded again; \
             add --peer-cidr for the servers' network"
        );
    }
    let mut id = [0u8; 16];
    getrandom::fill(&mut id).map_err(|e| anyhow::anyhow!("random holder id: {e}"))?;
    let holder = hex::encode(id);
    let mut cfg = leep_derive::land_coord::CoordinatorConfig::new(holder.clone(), address);
    cfg.ttl = args.land_lease_ttl;
    cfg.renew = args.land_lease_renew;
    let coordinator = leep_derive::land_coord::LandCoordinator::new(meta, cfg);
    let http = leep_server::coord::Coordination::new(policy, holder)?;
    Ok((coordinator, http))
}

/// The metrics listener has no authentication and its labels name tokens
/// and routes, so a non-loopback address is worth a word at startup.
fn warn_open_metrics(addr: SocketAddr) {
    if !addr.ip().is_loopback() {
        tracing::warn!(
            %addr,
            "the metrics listener is on a non-loopback address; it needs no token \
             and its labels include token names, so keep the address on a private network"
        );
    }
}

/// The connection bounds of the flags; 0 or `off` turns one off.
fn serve_options(args: &Args) -> leep_server::conn::ServeOptions {
    let on = |d: std::time::Duration| (!d.is_zero()).then_some(d);
    leep_server::conn::ServeOptions {
        header_read_timeout: on(args.header_read_timeout),
        idle_timeout: on(args.idle_timeout),
        body_idle_timeout: on(args.body_idle_timeout),
        max_connections: match args.max_connections {
            CountOrOff::Off => None,
            CountOrOff::Count(n) => Some(n),
        },
    }
}

/// Without tokens anyone who reaches the server can read and rewrite every
/// ref, so only loopback may be served that way unless the operator says
/// otherwise (for example behind a proxy that authenticates).
fn check_open_listen(listen: SocketAddr, tokens: bool, insecure: bool) -> anyhow::Result<()> {
    if tokens || listen.ip().is_loopback() {
        return Ok(());
    }
    if insecure {
        tracing::warn!(%listen, "serving without authentication on a non-loopback address");
        return Ok(());
    }
    anyhow::bail!(
        "refusing to listen on {listen} without authentication: give --tokens-file \
         (LEEP_TOKENS_FILE), listen on a loopback address, or pass --insecure-no-auth \
         (LEEP_INSECURE_NO_AUTH=1) to serve anyone who can reach it"
    )
}

/// The startup summary of what the files configured. Counts only.
fn log_config(c: &RuntimeConfig) {
    tracing::info!(
        fingerprint = %c.fingerprint,
        "config loaded (servers that run the same config print the same fingerprint)"
    );
    leep_server::reload::record_token_expiry(c, true);
    match &c.auth {
        Some(a) => tracing::info!(tokens = a.len(), "authentication enabled"),
        None => tracing::warn!("authentication disabled: no --tokens-file; anyone who can reach this server can read and write"),
    }
    if let Some(l) = &c.limiter {
        tracing::info!(
            limited_tokens = l.limited_tokens(),
            anonymous = l.limits_anonymous(),
            "request limits enabled"
        );
    }
    if let Some(k) = &c.signing {
        tracing::info!(keys = k.len(), "signature verification enabled");
    }
    if !c.protected_refs().is_empty() {
        tracing::info!(refs = ?c.protected_refs(), "land policy protects refs");
    }
    if let Some(p) = &c.checks {
        tracing::info!(green = ?p.green_refs(), "known-good refs move on passing checks");
        if !p.patterns.is_empty() {
            tracing::info!(
                patterns = ?p.patterns.keys().collect::<Vec<_>>(),
                "refs matching these patterns report their missing required checks"
            );
        }
    }
}

/// The server's blob store, with pack writes as the flags ask (ADR 0068),
/// and the same store as a [`PackStore`] for the background repack when it
/// keeps packs.
fn open_server_blobs(
    args: &Args,
) -> anyhow::Result<(
    Arc<dyn BlobStore>,
    Option<leep_server::background_repack::PackStore>,
)> {
    use leep_server::background_repack::PackStore;
    let writes = match args.land_packs {
        Switch::On => leep_store::PackWrites {
            min_objects: args.land_pack_min_objects,
            ..Default::default()
        },
        Switch::Off => leep_store::PackWrites::off(),
    };
    if args.blobs != "mem://" && args.blobs != "mem:" {
        if let Some(store) =
            leep_store::open_object_blob_store(&args.blobs).context("opening blob store")?
        {
            let store = store.with_pack_writes(writes);
            return Ok((Arc::new(store.clone()), Some(PackStore::Object(store))));
        }
        if let Some(root) = leep_store::fs_blob_root(&args.blobs) {
            let store = leep_store::FsBlobStore::new(root)
                .with_pack_writes(writes)
                .with_fsync_window(args.blob_fsync_window);
            return Ok((Arc::new(store.clone()), Some(PackStore::Fs(store))));
        }
    }
    let blobs = leep_store::open_blob_store(&args.blobs).context("opening blob store")?;
    Ok((blobs, None))
}

/// Lets the cache wrap an already-boxed store.
struct ArcBlobs(Arc<dyn BlobStore>);

#[async_trait::async_trait]
impl BlobStore for ArcBlobs {
    async fn put_with_hash(
        &self,
        hash: leep_core::Hash,
        data: bytes::Bytes,
    ) -> leep_core::Result<()> {
        self.0.put_with_hash(hash, data).await
    }
    async fn put_many(
        &self,
        items: Vec<(leep_core::Hash, bytes::Bytes)>,
    ) -> leep_core::Result<Vec<leep_core::Hash>> {
        self.0.put_many(items).await
    }
    async fn get(&self, hash: &leep_core::Hash) -> leep_core::Result<Option<bytes::Bytes>> {
        self.0.get(hash).await
    }
    async fn get_many(
        &self,
        hashes: &[leep_core::Hash],
    ) -> leep_core::Result<Vec<Option<bytes::Bytes>>> {
        self.0.get_many(hashes).await
    }
    async fn contains(&self, hash: &leep_core::Hash) -> leep_core::Result<bool> {
        self.0.contains(hash).await
    }
    async fn warm(&self) -> leep_core::Result<()> {
        self.0.warm().await
    }
    async fn get_stored(&self, hash: &leep_core::Hash) -> leep_core::Result<Option<bytes::Bytes>> {
        self.0.get_stored(hash).await
    }
    async fn get_exact(&self, hash: &leep_core::Hash) -> leep_core::Result<Option<bytes::Bytes>> {
        self.0.get_exact(hash).await
    }
    async fn contains_many(&self, hashes: &[leep_core::Hash]) -> leep_core::Result<Vec<bool>> {
        self.0.contains_many(hashes).await
    }
    async fn flush(&self, named: &[leep_core::Hash]) -> leep_core::Result<()> {
        self.0.flush(named).await
    }
    async fn flush_blobs(&self, hashes: &[leep_core::Hash]) -> leep_core::Result<()> {
        self.0.flush_blobs(hashes).await
    }
    async fn list_page(
        &self,
        after: Option<leep_core::Hash>,
        limit: usize,
    ) -> leep_core::Result<Vec<leep_core::BlobMeta>> {
        self.0.list_page(after, limit).await
    }
    async fn delete(&self, hash: &leep_core::Hash) -> leep_core::Result<()> {
        self.0.delete(hash).await
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::Duration;

    /// A worker that starts late is not waited for past the limit, and the
    /// runtime serves all the same.
    #[test]
    fn the_wait_for_the_workers_ends_when_one_is_late() {
        let starts = Arc::new(ThreadStarts::default());
        let order = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let (s, o) = (Arc::clone(&starts), Arc::clone(&order));
        let rt = tokio::runtime::Builder::new_multi_thread()
            .worker_threads(2)
            .enable_all()
            .on_thread_start(move || {
                if o.fetch_add(1, std::sync::atomic::Ordering::SeqCst) == 1 {
                    std::thread::sleep(Duration::from_secs(3));
                }
                s.count();
            })
            .build()
            .unwrap();
        let t0 = std::time::Instant::now();
        let rt = spread_workers_over_arenas(rt, &starts, Duration::from_millis(200));
        let waited = t0.elapsed();
        assert!(waited >= Duration::from_millis(200), "waited {waited:?}");
        assert!(waited < Duration::from_secs(2), "waited {waited:?}");
        assert_eq!(rt.block_on(rt.spawn(async { 7 })).unwrap(), 7);
        rt.shutdown_background();
    }

    /// The wait ends as soon as every worker has started.
    #[test]
    fn the_wait_for_the_workers_ends_once_all_started() {
        let starts = Arc::new(ThreadStarts::default());
        let rt = build_runtime(&starts).unwrap();
        let workers = rt.metrics().num_workers();
        assert!(starts.wait_for(workers, Duration::from_secs(30)));
        let t0 = std::time::Instant::now();
        let rt = spread_workers_over_arenas(rt, &starts, Duration::from_secs(30));
        assert!(t0.elapsed() < Duration::from_secs(5));
        assert_eq!(rt.block_on(async { 7 }), 7);
    }

    #[test]
    fn cli_is_valid() {
        cli().debug_assert();
    }

    /// Every global flag, as `--flag value` (or `--flag` for switches).
    fn global_flags() -> Vec<Vec<&'static str>> {
        vec![
            vec!["--meta", "mem://m"],
            vec!["--blobs", "mem://b"],
            vec!["--no-migrate"],
            vec!["--meta-pool-size", "7"],
            vec!["--meta-land-pool-size", "3"],
            vec!["--meta-index-pool-size", "5"],
            vec!["--derive-cache-bytes", "1234"],
            vec!["--request-timeout", "90s"],
            vec!["--meta-statement-timeout", "30s"],
        ]
    }

    fn assert_globals_applied(a: &Args, argv: &[&str]) {
        assert_eq!(a.meta, "mem://m", "{argv:?}");
        assert_eq!(a.blobs, "mem://b", "{argv:?}");
        assert!(a.no_migrate, "{argv:?}");
        assert_eq!(a.meta_pool_size, 7, "{argv:?}");
        assert_eq!(a.meta_land_pool_size, Some(3), "{argv:?}");
        assert_eq!(a.meta_index_pool_size, Some(5), "{argv:?}");
        assert_eq!(a.derive_cache_bytes, 1234, "{argv:?}");
        assert_eq!(a.request_timeout, Duration::from_secs(90), "{argv:?}");
        assert_eq!(
            a.meta_statement_timeout,
            Some(Duration::from_secs(30)),
            "{argv:?}"
        );
    }

    #[test]
    fn global_flags_stay_accepted_before_and_after_every_subcommand() {
        let subcommands: &[&[&str]] = &[
            &["hash-token"],
            &["gen-token", "--name", "n", "--role", "read"],
            &["backup-verify", "--from", "/b"],
            &["gc", "--dry-run"],
            &["gc", "condemn"],
            &["migrate", "--status"],
            &["derive-search", "main"],
            &["notes", "revoke", "--principal", "p"],
            &["notes", "unreport", "--reporter", "p"],
            &["notes", "unreport", "--id", "3"],
            &["notes", "unendorse", "--by", "p"],
            &["notes", "unendorse", "--id", "3"],
            &[
                "gen-token",
                "--name",
                "n",
                "--role",
                "write",
                "--kind",
                "human",
            ],
        ];
        let flags: Vec<&str> = global_flags().concat();
        for sub in subcommands {
            let before: Vec<&str> = std::iter::once("leep-server")
                .chain(flags.iter().copied())
                .chain(sub.iter().copied())
                .collect();
            let after: Vec<&str> = std::iter::once("leep-server")
                .chain(sub.iter().copied())
                .chain(flags.iter().copied())
                .collect();
            for argv in [before, after] {
                let a = parse_args(&argv).unwrap_or_else(|e| panic!("{argv:?}: {e}"));
                assert!(a.command.is_some(), "{argv:?}");
                assert_globals_applied(&a, &argv);
            }
        }
    }

    #[test]
    fn storeless_subcommands_hide_the_store_flags_from_their_help() {
        let mut cmd = cli();
        for name in STORELESS_SUBCOMMANDS {
            let help = cmd
                .find_subcommand_mut(name)
                .unwrap()
                .render_long_help()
                .to_string();
            for flag in global_flags() {
                let shown =
                    |f: &str| help.contains(&format!("{f} ")) || help.contains(&format!("{f}\n"));
                assert!(!shown(flag[0]), "{name} --help shows {}", flag[0]);
            }
        }
        let gc = cmd
            .find_subcommand_mut("gc")
            .unwrap()
            .render_long_help()
            .to_string();
        assert!(gc.contains("--meta") && gc.contains("--request-timeout"));
        let top = cmd.render_long_help().to_string();
        assert!(top.contains("--meta") && top.contains("--listen"));
    }

    #[test]
    fn events_retention_is_a_minute_to_a_day() {
        use std::time::Duration;
        assert!(check_events_retention(Duration::from_secs(24 * 3600)).is_ok());
        assert!(check_events_retention(Duration::from_secs(3600)).is_ok());
        assert!(check_events_retention(Duration::from_secs(24 * 3600 + 1)).is_err());
        assert!(check_events_retention(Duration::from_secs(7 * 24 * 3600)).is_err());
        assert!(check_events_retention(Duration::from_secs(0)).is_err());
    }

    /// deploy/leep-server.env.example lists exactly the variables the
    /// server reads, so it cannot fall behind a new flag or keep a dead one.
    #[test]
    fn env_example_lists_every_variable() {
        let path = concat!(
            env!("CARGO_MANIFEST_DIR"),
            "/../../deploy/leep-server.env.example"
        );
        let text = std::fs::read_to_string(path).unwrap();
        let listed: std::collections::BTreeSet<String> = text
            .lines()
            .map(|l| l.trim_start_matches('#'))
            .filter_map(|l| l.split_once('=').map(|(k, _)| k))
            .filter(|k| k.starts_with("LEEP_") && !k.contains(' '))
            .map(String::from)
            .collect();
        let read: std::collections::BTreeSet<String> = cli()
            .get_arguments()
            .filter_map(|a| a.get_env())
            .map(|e| e.to_string_lossy().into_owned())
            .collect();
        assert_eq!(listed, read, "{path} and the flags' variables differ");
    }

    /// The session create bound takes any positive duration and refuses
    /// zero, which would drop every session update.
    #[test]
    fn debug_session_create_bound_refuses_zero() {
        let a = parse_args(["leep-server"]).unwrap();
        assert_eq!(a.debug_session_create_bound, None);
        let a = parse_args(["leep-server", "--debug-session-create-bound", "10s"]).unwrap();
        assert_eq!(
            a.debug_session_create_bound,
            Some(std::time::Duration::from_secs(10))
        );
        for zero in ["0", "0ms", "0s"] {
            let e = parse_args(["leep-server", "--debug-session-create-bound", zero])
                .err()
                .unwrap_or_else(|| panic!("{zero} accepted"));
            assert_eq!(e.kind(), clap::error::ErrorKind::ValueValidation, "{zero}");
        }
    }

    /// Unset, `small` and `quick` keep retiring at once; set, it wins, and
    /// it is refused without one of them.
    #[test]
    fn debug_retire_after_parses() {
        let a = parse_args(["leep-server"]).unwrap();
        assert_eq!(a.debug_derived_segments_retire_after, None);
        let a = parse_args([
            "leep-server",
            "--debug-derived-segments-small",
            "--debug-derived-segments-retire-after",
            "120s",
        ])
        .unwrap();
        assert_eq!(
            a.debug_derived_segments_retire_after,
            Some(std::time::Duration::from_secs(120))
        );
        // Without `small` or `quick` it would replace the production delay.
        let e = parse_args([
            "leep-server",
            "--derived-segments",
            "retire",
            "--debug-derived-segments-retire-after",
            "120s",
        ])
        .err()
        .expect("refused without a debug mode");
        assert_eq!(e.kind(), clap::error::ErrorKind::MissingRequiredArgument);
        // `small` and `quick` combine.
        let a = parse_args([
            "leep-server",
            "--debug-derived-segments-small",
            "--debug-derived-segments-quick",
            "--debug-derived-segments-retire-after",
            "120s",
        ])
        .unwrap();
        assert!(a.debug_derived_segments_small && a.debug_derived_segments_quick);
    }

    /// The search retention's skew defaults to the constant the passes
    /// used before it was a flag, and the old hidden name still sets it.
    #[test]
    fn search_retention_skew_parses() {
        let a = parse_args(["leep-server"]).unwrap();
        assert_eq!(
            a.search_retention_skew,
            leep_derive::search::retention::DEFAULT_SKEW
        );
        let a = parse_args(["leep-server", "--search-retention-skew", "1s"]).unwrap();
        assert_eq!(a.search_retention_skew, Duration::from_secs(1));
        let a = parse_args(["leep-server", "--debug-search-retention-skew", "0s"]).unwrap();
        assert_eq!(a.search_retention_skew, Duration::ZERO);
    }

    /// The search retention derives directory filters only where this
    /// server warms the search index: never with `--indexing off`, warming
    /// off or `--warm-search false`.
    #[test]
    fn retention_derives_filters_only_where_search_is_warmed() {
        let warms = |flags: &[&str]| {
            let mut argv = vec!["leep-server"];
            argv.extend_from_slice(flags);
            warms_search(&parse_args(argv).unwrap())
        };
        assert!(warms(&[]));
        assert!(warms(&["--indexing", "local"]));
        assert!(warms(&["--indexing", "lease"]));
        assert!(!warms(&["--indexing", "off"]));
        assert!(!warms(&["--warm-interval", "0s"]));
        assert!(!warms(&["--indexing", "lease", "--warm-interval", "0s"]));
        assert!(!warms(&["--warm-search", "false"]));
        // In `lease` mode only where the search group is a candidate.
        assert!(!warms(&["--indexing", "lease", "--index-kinds", "history"]));
        assert!(!warms(&[
            "--indexing",
            "lease",
            "--index-kinds",
            "history,log-filter"
        ]));
        assert!(warms(&["--indexing", "lease", "--index-kinds", "search"]));
        assert!(warms(&[
            "--indexing",
            "lease",
            "--index-kinds",
            leep_derive::search::RETIRED_TREE_KIND
        ]));
        assert!(!warms(&[
            "--indexing",
            "lease",
            "--index-kinds",
            "search",
            "--warm-search",
            "false"
        ]));
        // `local` mode ignores `--index-kinds`.
        assert!(warms(&["--indexing", "local", "--index-kinds", "history"]));
    }

    /// A server keeps a warm floor of 4 by default; 0 turns it off. Only
    /// the server takes the flag: commands open their stores lazily.
    #[test]
    fn meta_pool_min_parses() {
        let a = parse_args(["leep-server"]).unwrap();
        assert_eq!(a.meta_pool_min, leep_meta::DEFAULT_SERVER_POOL_MIN);
        assert_eq!(a.meta_pool_min, 4);
        let a = parse_args(["leep-server", "--meta-pool-min", "0"]).unwrap();
        assert_eq!(a.meta_pool_min, 0);
        let a = parse_args(["leep-server", "--meta-pool-min", "12"]).unwrap();
        assert_eq!(a.meta_pool_min, 12);
        assert!(parse_args(["leep-server", "--meta-pool-min", "-1"]).is_err());
        assert!(parse_args(["leep-server", "gc", "--dry-run", "--meta-pool-min", "2"]).is_err());
    }

    /// The fast path is on and same-file overlaps merge unless configured.
    #[test]
    fn land_replay_defaults_to_the_fast_path_and_merging() {
        let a = parse_args(["leep-server"]).unwrap();
        assert!(a.land_fast_path == Switch::On);
        assert!(a.lazy_create_trees == Switch::On);
        let c = land_conflicts(&a);
        assert_eq!(c.for_ref("main"), leep_derive::ConflictPolicy::Merge);
        let a = parse_args([
            "leep-server",
            "--land-fast-path",
            "off",
            "--strict-land-ref",
            "prod",
            "--lazy-create-trees",
            "off",
        ])
        .unwrap();
        assert!(a.land_fast_path == Switch::Off);
        assert!(a.lazy_create_trees == Switch::Off);
        let c = land_conflicts(&a);
        assert_eq!(c.for_ref("prod"), leep_derive::ConflictPolicy::Strict);
        assert_eq!(c.for_ref("main"), leep_derive::ConflictPolicy::Merge);
        let a = parse_args(["leep-server", "--land-conflicts", "strict"]).unwrap();
        assert_eq!(
            land_conflicts(&a).for_ref("main"),
            leep_derive::ConflictPolicy::Strict
        );
    }

    /// A full land queue is load, not a fault: the alerts on slow lands must
    /// start well above what the queue holds at the default (ADR 0156).
    #[test]
    fn a_full_land_queue_fires_no_alert() {
        let rules = include_str!("../../../deploy/prometheus/leep-alerts.yml");
        for (alert, metric) in [
            (
                "LeepLandAdmissionRefusing",
                "rate(leep_land_duration_seconds_count[15m])",
            ),
            (
                "LeepLandSlow",
                "rate(leep_land_lock_wait_seconds_count[10m])",
            ),
        ] {
            let rule = rules.split("- alert: ").find(|r| r.starts_with(alert));
            let line = rule
                .and_then(|r| r.lines().find(|l| l.contains(metric)))
                .unwrap_or_else(|| panic!("{alert} has no line with {metric}"));
            let over = line.rsplit("> ").next().unwrap().trim_end_matches(')');
            let over: u64 = over.parse().unwrap_or_else(|e| panic!("{line}: {e}"));
            assert!(
                Duration::from_secs(over) >= DEFAULT_LAND_QUEUE_SECONDS * 3 / 2,
                "{alert} fires at {over} s"
            );
        }
    }

    /// Admission is on by default (ADR 0060, E5c); `off` still turns it off.
    #[test]
    fn land_queue_defaults_to_fifteen_seconds() {
        use leep_derive::LandQueueBound;
        let a = parse_args(["leep-server"]).unwrap();
        assert!(a.land_queue_batches.is_none());
        assert_eq!(
            land_queue_bound(&a).unwrap(),
            Some(LandQueueBound::Seconds(Duration::from_secs(15)))
        );
        assert_eq!(a.land_max_batch, 64);
        let a = parse_args(["leep-server", "--land-queue-batches", "off"]).unwrap();
        assert!(matches!(a.land_queue_batches, Some(CountOrOff::Off)));
        assert_eq!(land_queue_bound(&a).unwrap(), None);
        // The batch count still works, and replaces the seconds.
        let a = parse_args(["leep-server", "--land-queue-batches", "4"]).unwrap();
        assert_eq!(
            land_queue_bound(&a).unwrap(),
            Some(LandQueueBound::Batches(4))
        );
        let a = parse_args(["leep-server", "--land-queue-seconds", "12s"]).unwrap();
        assert_eq!(
            land_queue_bound(&a).unwrap(),
            Some(LandQueueBound::Seconds(Duration::from_secs(12)))
        );
        let a = parse_args(["leep-server", "--land-queue-seconds", "off"]).unwrap();
        assert_eq!(land_queue_bound(&a).unwrap(), None);
        let a = parse_args([
            "leep-server",
            "--land-queue-seconds",
            "3s",
            "--land-queue-batches",
            "4",
        ])
        .unwrap();
        assert!(land_queue_bound(&a).is_err(), "one bound or the other");
        assert!(parse_args(["leep-server", "--land-queue-seconds", "0s"]).is_err());
        let a = parse_args(["leep-server", "--land-max-batch", "256"]).unwrap();
        assert_eq!(a.land_max_batch, 256);
        assert!(parse_args(["leep-server", "--land-max-batch", "0"]).is_err());
    }

    /// Batches run one at a time and close after 200 ms of replay unless
    /// told otherwise (ADR 0072).
    #[test]
    fn land_batches_do_not_pipeline_by_default() {
        let a = parse_args(["leep-server"]).unwrap();
        assert!(a.land_pipeline == Switch::Off);
        assert!(a.land_batch_replay_ms.is_none());
        let a = parse_args(["leep-server", "--land-pipeline", "on"]).unwrap();
        assert!(a.land_pipeline == Switch::On);
        let a = parse_args([
            "leep-server",
            "--land-pipeline",
            "off",
            "--land-batch-replay-ms",
            "off",
        ])
        .unwrap();
        assert!(a.land_pipeline == Switch::Off);
        assert!(matches!(a.land_batch_replay_ms, Some(CountOrOff::Off)));
        let a = parse_args(["leep-server", "--land-batch-replay-ms", "50"]).unwrap();
        assert!(matches!(
            a.land_batch_replay_ms,
            Some(CountOrOff::Count(50))
        ));
        assert!(parse_args(["leep-server", "--land-batch-replay-ms", "0"]).is_err());
    }

    /// Uploads share file syncs for up to 2 ms unless told otherwise (ADR
    /// 0076); 0 turns it off, and a long window is refused.
    #[test]
    fn blob_fsync_window_flag() {
        let ms = std::time::Duration::from_millis;
        assert_eq!(
            parse_args(["leep-server"]).unwrap().blob_fsync_window,
            ms(2)
        );
        let a = parse_args(["leep-server", "--blob-fsync-window", "0"]).unwrap();
        assert!(a.blob_fsync_window.is_zero());
        let a = parse_args(["leep-server", "--blob-fsync-window", "5ms"]).unwrap();
        assert_eq!(a.blob_fsync_window, ms(5));
        assert!(parse_args(["leep-server", "--blob-fsync-window", "1s"]).is_err());
    }

    #[test]
    fn pack_flags_default_on() {
        let a = parse_args(["leep-server"]).unwrap();
        assert!(a.land_packs == Switch::On && a.background_repack == Switch::On);
        assert_eq!(a.land_pack_min_objects, 16);
        assert_eq!(a.background_repack_packs, 32);
        assert_eq!(a.background_repack_fence, None);
        // The request timeout (5 min) plus a minute.
        assert_eq!(background_repack_fence(&a), Duration::from_secs(360));
        let a = parse_args(["leep-server", "--request-timeout", "0"]).unwrap();
        assert_eq!(background_repack_fence(&a), Duration::from_secs(600));
        let a = parse_args([
            "leep-server",
            "--land-packs",
            "off",
            "--background-repack",
            "off",
        ])
        .unwrap();
        assert!(a.land_packs == Switch::Off && a.background_repack == Switch::Off);
    }

    #[test]
    fn auto_repack_flags() {
        let a = parse_args(["leep-server"]).unwrap();
        assert!(a.auto_repack == Switch::On);
        assert_eq!(a.auto_repack_objects, 1024);
        assert_eq!(a.auto_repack_bytes, 32 << 20);
        assert!(matches!(
            a.auto_repack_max_age,
            DurationOrOff::For(d) if d == Duration::from_secs(1800)
        ));
        assert_eq!(a.auto_repack_check_interval, Duration::from_secs(60));
        assert_eq!(a.auto_repack_level, 9);
        assert_eq!(a.auto_repack_batch_bytes, 1 << 30);
        assert!(a.auto_repack_consolidate == Switch::On);
        assert_eq!(a.auto_repack_consolidate_ratio, 8);
        assert!(a.repack_leave_segments_loose == Switch::On);
        assert!(!leave_segments_loose(Switch::On).is_empty());
        assert!(leave_segments_loose(Switch::Off).is_empty());
        let off = parse_args(["leep-server", "--repack-leave-segments-loose", "off"]).unwrap();
        assert!(off.repack_leave_segments_loose == Switch::Off);
        assert!(matches!(
            a.auto_repack_consolidate_age,
            DurationOrOff::For(d) if d == Duration::from_secs(24 * 3600)
        ));
        assert_eq!(a.auto_repack_consolidate_max_bytes, 2 << 30);
        let c = parse_args([
            "leep-server",
            "--auto-repack-consolidate-age",
            "off",
            "--auto-repack-consolidate-max-bytes",
            "512M",
        ])
        .unwrap();
        assert!(matches!(c.auto_repack_consolidate_age, DurationOrOff::Off));
        assert_eq!(c.auto_repack_consolidate_max_bytes, 512 << 20);
        let a = parse_args([
            "leep-server",
            "--auto-repack",
            "off",
            "--auto-repack-bytes",
            "1G",
            "--auto-repack-max-age",
            "off",
        ])
        .unwrap();
        assert!(a.auto_repack == Switch::Off);
        assert_eq!(a.auto_repack_bytes, 1 << 30);
        assert!(matches!(a.auto_repack_max_age, DurationOrOff::Off));
        assert_eq!(parse_byte_size("512"), Ok(512));
        assert_eq!(parse_byte_size("4KiB"), Ok(4096));
        assert_eq!(parse_byte_size("2mb"), Ok(2 << 20));
        assert!(parse_byte_size("0").is_err());
        assert_eq!(parse_byte_size("3T"), Ok(3 << 40));
        assert!(parse_byte_size("3P").is_err());
        assert!(parse_byte_size("M").is_err());
    }

    #[test]
    fn log_colours_only_on_a_terminal_without_no_color() {
        assert!(log_colours(true, None));
        assert!(log_colours(true, Some("".into())));
        assert!(!log_colours(true, Some("1".into())));
        assert!(!log_colours(false, None));
        assert!(!log_colours(false, Some("1".into())));
    }

    #[test]
    fn the_statement_bound_follows_the_request_timeout_unless_set() {
        let m = Duration::from_secs(60);
        assert_eq!(
            statement_timeout(None, 5 * m),
            Some(5 * m + STATEMENT_TIMEOUT_MARGIN)
        );
        assert_eq!(statement_timeout(None, Duration::ZERO), None);
        assert_eq!(
            statement_timeout(Some(Duration::from_secs(30)), 5 * m),
            Some(Duration::from_secs(30))
        );
        assert_eq!(statement_timeout(Some(Duration::ZERO), 5 * m), None);
        assert_eq!(statement_timeout(Some(m), Duration::ZERO), Some(m));
    }
}
