//! `leep-soak`: a soak test for `leep-server` (ADR 0022).
//!
//! Starts (or connects to) a server, runs an agent swarm against it for a set
//! duration while operators garbage-collect, warm indexes and optionally
//! restart the server, checks invariants throughout, records performance and
//! resource trends, and exits non-zero if anything broke.

mod agent;
mod api;
mod cli_agent;
mod config;
mod evidence;
mod final_limit;
mod invariants;
mod metrics;
mod ops;
mod pg;
mod repo;
mod report;
mod shared;
mod util;

use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;

use anyhow::{bail, Context, Result};
use ed25519_dalek::SigningKey;
use leep_core::signature::format_public_key;

use crate::agent::{Agent, Env};
use crate::api::Api;
use crate::cli_agent::{CliAgent, CliEnv};
use crate::config::Args;
use crate::invariants::Checker;
use crate::metrics::{SamplerCfg, Trends};
use crate::ops::{Server, ServerConfig, Stores};
use crate::shared::Shared;

/// Tokens and keys of an owned server with policy on.
struct Identity {
    ops: String,
    reviewer: String,
    agents: Vec<String>,
    clis: Vec<String>,
    signers: Vec<SigningKey>,
    key_files: Vec<PathBuf>,
}

/// Key the run's tokens and signing keys are derived from. It is random
/// for each run (or `LEEP_SOAK_TOKEN_SECRET`, to reproduce a run's tokens),
/// never the workload seed, which is printed in reports and, in CI, is the
/// public run number: anyone who can reach the server could otherwise
/// compute a write token.
fn run_secret() -> Result<[u8; 32]> {
    if let Ok(s) = std::env::var("LEEP_SOAK_TOKEN_SECRET") {
        if !s.is_empty() {
            return Ok(blake3::derive_key("leep-soak token secret", s.as_bytes()));
        }
    }
    let mut b = [0u8; 32];
    getrandom::fill(&mut b).map_err(|e| anyhow::anyhow!("no OS random source: {e}"))?;
    Ok(b)
}

fn token_for(secret: &[u8; 32], name: &str) -> String {
    blake3::keyed_hash(secret, format!("leep-soak:token:{name}").as_bytes())
        .to_hex()
        .to_string()
}

fn digest(token: &str) -> String {
    format!("blake3:{}", blake3::hash(token.trim().as_bytes()).to_hex())
}

fn write_private(path: &Path, text: &str) -> Result<()> {
    use std::io::Write;
    let mut opts = std::fs::OpenOptions::new();
    opts.write(true).create(true).truncate(true);
    #[cfg(unix)]
    std::os::unix::fs::OpenOptionsExt::mode(&mut opts, 0o600);
    let mut f = opts.open(path)?;
    f.write_all(text.as_bytes())?;
    Ok(())
}

/// Write the tokens, trusted keys and review policy; return the server flags
/// and who holds which token.
fn write_policy(args: &Args, dir: &Path) -> Result<(Identity, Vec<String>)> {
    std::fs::create_dir_all(dir.join("keys"))?;
    let limited = args.rate_limit.is_some() || args.max_concurrent.is_some();
    let entry = |name: &str, token: &str, unlimited: bool| {
        let mut e = serde_json::json!({ "name": name, "role": "write", "hash": digest(token) });
        if unlimited && limited {
            e["rate"] = "unlimited".into();
            e["concurrency"] = "unlimited".into();
        }
        e
    };
    let secret = run_secret()?;
    let ops = token_for(&secret, "ops");
    let reviewer = token_for(&secret, "reviewer");
    let mut tokens = vec![
        entry("soak-ops", &ops, true),
        entry("soak-reviewer", &reviewer, true),
    ];
    let agents: Vec<String> = (0..args.agents)
        .map(|i| token_for(&secret, &format!("agent-{i}")))
        .collect();
    for (i, t) in agents.iter().enumerate() {
        tokens.push(entry(&format!("soak-agent-{i}"), t, false));
    }
    let clis: Vec<String> = (0..args.cli_agents)
        .map(|i| token_for(&secret, &format!("cli-{i}")))
        .collect();
    // A checkout is thousands of reads (docs/OPERATIONS.md, request limits), so
    // the `leep` agents get their own unlimited entries, as a merge bot would.
    for (i, t) in clis.iter().enumerate() {
        tokens.push(entry(&format!("soak-cli-{i}"), t, true));
    }
    std::fs::write(
        dir.join("tokens.json"),
        serde_json::to_string_pretty(&serde_json::json!({ "tokens": tokens }))?,
    )?;

    let keys: Vec<SigningKey> = (0..4 + args.cli_agents)
        .map(|i| {
            let seed = blake3::keyed_hash(&secret, format!("leep-soak:signer:{i}").as_bytes());
            SigningKey::from_bytes(seed.as_bytes())
        })
        .collect();
    let entries: Vec<_> = keys
        .iter()
        .enumerate()
        .map(|(i, k)| {
            serde_json::json!({
                "name": format!("author-{i}"),
                "public_key": format_public_key(k.verifying_key().as_bytes())
            })
        })
        .collect();
    std::fs::write(
        dir.join("signing-keys.json"),
        serde_json::to_string_pretty(&serde_json::json!({ "keys": entries }))?,
    )?;
    let mut key_files = Vec::new();
    for (i, k) in keys.iter().enumerate().skip(4) {
        let p = dir.join("keys").join(format!("cli-{}.key", i - 4));
        write_private(
            &p,
            &format!("leep-ed25519-secret:{}\n", hex::encode(k.to_bytes())),
        )?;
        key_files.push(p);
    }
    std::fs::write(
        dir.join("review-policy.json"),
        r#"{ "refs": ["release"], "auto_approve": [], "docs_globs": [] }"#,
    )?;
    let flags = vec![
        "--tokens-file".to_string(),
        dir.join("tokens.json").display().to_string(),
        "--signing-keys-file".into(),
        dir.join("signing-keys.json").display().to_string(),
        "--require-signatures".into(),
        "release".into(),
        "--review-policy-file".into(),
        dir.join("review-policy.json").display().to_string(),
    ];
    Ok((
        Identity {
            ops,
            reviewer,
            agents,
            clis,
            signers: keys[..4].to_vec(),
            key_files,
        },
        flags,
    ))
}

fn locate_bins(args: &Args) -> Result<PathBuf> {
    let dir = match &args.bin_dir {
        Some(d) => d.clone(),
        None => std::env::current_exe()?
            .parent()
            .context("no executable directory")?
            .to_path_buf(),
    };
    for b in ["leep", "leep-server"] {
        if !dir
            .join(format!("{b}{}", std::env::consts::EXE_SUFFIX))
            .is_file()
        {
            bail!(
                "{} not found in {}; run `cargo build --workspace` (same profile) first, or pass --bin-dir",
                b,
                dir.display()
            );
        }
    }
    Ok(dir)
}

#[tokio::main]
async fn main() {
    let args: Args = leep_core::help_env::parse();
    match run(args).await {
        Ok(true) => {}
        Ok(false) => std::process::exit(1),
        Err(e) => {
            eprintln!("leep-soak: {e:#}");
            std::process::exit(2);
        }
    }
}

async fn run(args: Args) -> Result<bool> {
    let unix = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)?
        .as_secs();
    let out = args
        .out
        .clone()
        .unwrap_or_else(|| PathBuf::from(format!("soak-out/{unix}")));
    let out = std::fs::canonicalize({
        std::fs::create_dir_all(&out)?;
        &out
    })?;
    // Windows canonicalizes to a `\\?\` path, whose `?` breaks the sqlite URL.
    let out = match out.to_str().and_then(|p| p.strip_prefix(r"\\?\")) {
        Some(plain) => PathBuf::from(plain),
        None => out,
    };
    // Scratch space of an earlier run in the same directory (kept after a
    // failure) would hand the `leep` agents working copies that exist already.
    let work = out.join("work");
    let _ = std::fs::remove_dir_all(&work);
    std::fs::create_dir_all(&work)?;
    let run_id = format!("{:x}{:x}", args.seed & 0xfff, unix % 0xfffff);
    let n_beats = args.agents + args.cli_agents;
    let sh = Arc::new(Shared::new(args.clone(), run_id.clone(), n_beats));
    if let Some(t) = &args.token {
        sh.keep_secret(t);
    }

    // ---- stores and server ----
    let external = args.server.is_some();
    let mut pg: Option<pg::PgDb> = None;
    let mut server: Option<Arc<Server>> = None;
    let mut identity: Option<Identity> = None;
    let (base_url, stores, bin_dir);
    if let Some(url) = &args.server {
        base_url = url.clone();
        bin_dir = locate_bins(&args).ok();
        stores = match (&args.meta, &args.blobs) {
            (Some(m), Some(b)) => Some(Stores {
                meta: m.clone(),
                blobs: b.clone(),
                blob_dir: b.strip_prefix("file://").map(PathBuf::from),
            }),
            _ => None,
        };
    } else {
        let bins = locate_bins(&args)?;
        let admin = args
            .postgres_url
            .clone()
            .or_else(|| std::env::var("LEEP_TEST_POSTGRES_URL").ok())
            .filter(|_| !args.sqlite);
        let blob_dir = work.join("blobs");
        std::fs::create_dir_all(&blob_dir)?;
        let meta = match &admin {
            Some(u) => {
                let db = pg::PgDb::create_in(u, &format!("leep_soak_{unix}"))
                    .context("creating the soak database")?;
                let url = db.url.clone();
                pg = Some(db);
                url
            }
            None => format!("sqlite://{}?mode=rwc", work.join("meta.db").display()),
        };
        let st = Stores {
            meta,
            blobs: format!("file://{}", blob_dir.display()),
            blob_dir: Some(blob_dir),
        };
        let mut extra = Vec::new();
        if !args.no_policy {
            let (id, flags) = write_policy(&args, &work)?;
            sh.keep_secret(&id.ops);
            sh.keep_secret(&id.reviewer);
            for t in id.agents.iter().chain(&id.clis) {
                sh.keep_secret(t);
            }
            identity = Some(id);
            extra.extend(flags);
        }
        // What a server for evidence runs with: the same sign-in, and no
        // background worker, so it reads the stores without changing them.
        let mut quiet = extra.clone();
        quiet.extend(ops::QUIET_FLAGS.map(String::from));
        extra.extend([
            "--cache-bytes".to_string(),
            (args.cache_mib * 1024 * 1024).to_string(),
            "--derive-cache-bytes".to_string(),
            (args.derive_cache_mib * 1024 * 1024).to_string(),
            "--auto-repack-max-age".to_string(),
            args.auto_repack_max_age.clone(),
            "--derived-segments".to_string(),
            args.derived_segments.clone(),
        ]);
        if args.derived_segments != "off" {
            extra.extend([
                "--debug-derived-segments-retire-after".to_string(),
                format!("{}s", report::RETIRE_AFTER_SECS),
            ]);
            extra.extend(
                [
                    "--debug-derived-segments-small",
                    "--debug-derived-segments-first",
                    "5s",
                    "--derived-segments-interval",
                    "5s",
                    // Every family passes its door (ADR 0105): a soak's
                    // store is its own.
                    "--derived-segments-retire-families",
                    "all",
                ]
                .map(String::from),
            );
        }
        if let Some(r) = args.rate_limit {
            extra.extend(["--rate-limit".to_string(), r.to_string()]);
        }
        if let Some(b) = args.rate_burst {
            extra.extend(["--rate-burst".to_string(), b.to_string()]);
        }
        if let Some(c) = args.max_concurrent {
            extra.extend(["--max-concurrent-per-token".to_string(), c.to_string()]);
        }
        let s = Arc::new(Server::new(ServerConfig {
            bin_dir: bins.clone(),
            stores: st.clone(),
            port: 0,
            metrics_port: 0,
            log: out.join("server.log"),
            extra,
            quiet,
            request_timeout: args.request_timeout,
        }));
        s.start().await?;
        // A server for evidence must start, or every capture would read as
        // a failed read: try one now, with its flags, and stop it.
        let probe = s.fresh(out.join("evidence-probe-server.log"));
        probe
            .start()
            .await
            .context("a server with the evidence flags (ops::QUIET_FLAGS) did not start")?;
        probe.stop(true).await;
        let _ = std::fs::remove_file(out.join("evidence-probe-server.log"));
        base_url = s.url();
        server = Some(s);
        stores = Some(st);
        bin_dir = Some(bins);
    }
    eprintln!(
        "soak {run_id}: {} agents + {} cli agents for {:?} against {base_url} ({}), seed {}",
        args.agents,
        args.cli_agents,
        args.duration,
        match (&pg, external) {
            (Some(_), _) => "postgres",
            (None, true) => "external server",
            _ => "sqlite",
        },
        args.seed
    );

    let result = drive(
        &args,
        &sh,
        &out,
        &work,
        &base_url,
        &stores,
        bin_dir.as_deref(),
        server.clone(),
        identity,
        pg.as_ref(),
    )
    .await;

    // ---- shutdown and cleanup ----
    let mut clean_exit = None;
    if let Some(s) = &server {
        let how = s.stop(true).await;
        clean_exit = Some(how);
    }
    let failed = result.as_ref().map_or(true, |ok| !*ok);
    if let Some(mut db) = pg {
        if args.keep_data || failed {
            db.keep();
            eprintln!(
                "kept database {} ({})",
                db.name,
                leep_core::redact::url(&db.url)
            );
        } else {
            db.close().context("dropping the soak database")?;
        }
    }
    if !args.keep_data && !failed {
        let _ = std::fs::remove_dir_all(&work);
    } else {
        eprintln!("kept data under {}", work.display());
    }
    if let Some(how) = clean_exit {
        eprintln!("server stopped: {how}");
    }
    result
}

#[allow(clippy::too_many_arguments)]
async fn drive(
    args: &Args,
    sh: &Arc<Shared>,
    out: &Path,
    work: &Path,
    base_url: &str,
    stores: &Option<Stores>,
    bin_dir: Option<&Path>,
    server: Option<Arc<Server>>,
    identity: Option<Identity>,
    pg: Option<&pg::PgDb>,
) -> Result<bool> {
    let backend = match stores.as_ref().map(|s| s.meta.as_str()) {
        Some(m) if m.starts_with("postgres") => "postgres",
        Some(m) if m.starts_with("sqlite") => "sqlite",
        Some(_) => "other",
        None => "external server",
    };
    let ops_token = identity
        .as_ref()
        .map(|i| i.ops.clone())
        .or(args.token.clone());
    let ops_api = Api::new(sh.clone(), base_url, ops_token.clone(), "ops");
    if let (Some(srv), Some(st)) = (&server, stores) {
        let _ = sh.evidence.set(Arc::new(evidence::Ctx {
            server: srv.clone(),
            stores: st.clone(),
            out: out.to_path_buf(),
            base: ops_api.base().to_string(),
            token: ops_token.clone(),
        }));
    }
    let layout = repo::Layout::new(args.files);

    // ---- setup: the repository and the release lineage ----
    let setup_started = std::time::Instant::now();
    let existing = ops_api.get_ref("main").await;
    let Ok(existing) = existing else {
        bail!("cannot reach the server at {base_url}");
    };
    if existing.is_none() || args.seed_on_existing {
        repo::import(&ops_api, layout, args.seed, existing)
            .await
            .map_err(|e| anyhow::anyhow!("importing the repository failed: {e:?}"))?;
    }
    let mut reviewer_api = None;
    if let Some(id) = &identity {
        let rapi = Api::new(sh.clone(), base_url, Some(id.reviewer.clone()), "reviewer");
        setup_release(sh, &ops_api, &rapi, &id.signers[0])
            .await
            .map_err(|e| anyhow::anyhow!("creating the release ref failed: {e:?}"))?;
        reviewer_api = Some(rapi);
    }
    eprintln!(
        "setup: {} files imported in {:.1}s",
        layout.total(),
        setup_started.elapsed().as_secs_f64()
    );
    sh.start_run();

    let checker = Arc::new(tokio::sync::Mutex::new(Checker::new(
        sh.clone(),
        ops_api.clone(),
    )));
    let trends = Arc::new(std::sync::Mutex::new(Trends::default()));
    let gc_runs = Arc::new(std::sync::Mutex::new(Vec::new()));
    let derive_runs = Arc::new(std::sync::Mutex::new(Vec::new()));

    // First check on the fresh repository, so a broken setup fails early.
    if checker.lock().await.tick(false).await.is_err() {
        return finish(
            args,
            sh,
            out,
            &trends,
            &gc_runs,
            &derive_runs,
            &checker,
            server.as_deref(),
            layout,
            base_url,
            backend,
            "skipped",
        )
        .await;
    }

    let env = Arc::new(Env {
        sh: sh.clone(),
        layout,
        signers: Arc::new(
            identity
                .as_ref()
                .map(|i| i.signers.clone())
                .unwrap_or_default(),
        ),
        reviewer: reviewer_api,
    });
    let mut tasks = Vec::new();
    for i in 0..args.agents {
        let token = identity
            .as_ref()
            .map(|id| id.agents[i].clone())
            .or(args.token.clone());
        let api = Api::new(sh.clone(), base_url, token, &format!("a{i:02}"));
        tasks.push(tokio::spawn(Agent::new(env.clone(), i, api).run()));
    }
    if args.cli_agents > 0 {
        let Some(bins) = bin_dir else {
            bail!("CLI agents need the `leep` binary; pass --bin-dir or --cli-agents 0");
        };
        let cenv = Arc::new(CliEnv {
            sh: sh.clone(),
            bin_dir: bins.to_path_buf(),
            url: base_url.to_string(),
            layout,
            work: work.to_path_buf(),
            key_files: identity
                .as_ref()
                .map(|i| i.key_files.clone())
                .unwrap_or_default(),
        });
        for i in 0..args.cli_agents {
            let token = identity
                .as_ref()
                .map(|id| id.clis[i].clone())
                .or(args.token.clone());
            let api = Api::new(sh.clone(), base_url, token.clone(), &format!("c{i:02}"));
            tasks.push(tokio::spawn(
                CliAgent::new(cenv.clone(), i, args.agents + i, api, token).run(),
            ));
        }
    }

    // ---- operators ----
    let mut ops_tasks = Vec::new();
    if let (Some(st), Some(bins)) = (stores.clone(), bin_dir) {
        if let Some(every) = args.gc_every() {
            ops_tasks.push(tokio::spawn(ops::gc_loop(
                bins.to_path_buf(),
                st.clone(),
                sh.clone(),
                checker.clone(),
                gc_runs.clone(),
                every,
                out.join("gc.log"),
            )));
        }
        if let Some(every) = args.backup_every() {
            ops_tasks.push(tokio::spawn(ops::backup_loop(
                bins.to_path_buf(),
                st.clone(),
                sh.clone(),
                out.join("backup"),
                every,
            )));
        }
        if let Some(every) = args.derive_every() {
            ops_tasks.push(tokio::spawn(ops::derive_loop(
                bins.to_path_buf(),
                st,
                sh.clone(),
                derive_runs.clone(),
                every,
            )));
        }
    }
    if args.chaos {
        match &server {
            Some(s) => ops_tasks.push(tokio::spawn(ops::chaos_loop(
                s.clone(),
                sh.clone(),
                args.chaos_restarts,
            ))),
            None => eprintln!("--chaos needs an owned server; ignored with --server"),
        }
    }
    let pg_url = pg.map(|d| d.url.clone()).or_else(|| {
        stores
            .as_ref()
            .map(|s| s.meta.clone())
            .filter(|m| m.starts_with("postgres"))
    });
    let metrics_url = server
        .as_ref()
        .map(|s| s.metrics_url())
        .or(args.metrics_url.clone());
    ops_tasks.push(tokio::spawn(metrics::sampler(SamplerCfg {
        sh: sh.clone(),
        trends: trends.clone(),
        server: server.clone(),
        pid: args.pid,
        metrics_url,
        pg_url,
        blob_dir: stores.as_ref().and_then(|s| s.blob_dir.clone()),
        every: args.sample_interval,
    })));
    // Invariant checks.
    {
        let (sh, checker, every) = (sh.clone(), checker.clone(), args.check_interval);
        ops_tasks.push(tokio::spawn(async move {
            let mut next = std::time::Instant::now() + every;
            while !sh.stopped() {
                tokio::time::sleep(Duration::from_millis(200)).await;
                if std::time::Instant::now() < next {
                    continue;
                }
                let mut c = checker.lock().await;
                if c.tick(false).await.is_err() && !sh.stopped() {
                    // The error is a violation already. Without
                    // --no-fail-fast it stops the run; with it, the checks
                    // go on, or the rest of the run would go unchecked.
                    eprintln!(
                        "[{:>6.0}s] a check failed{}",
                        sh.now_secs(),
                        if sh.args.no_fail_fast {
                            "; checking again next round"
                        } else {
                            "; no more checks"
                        }
                    );
                    if !sh.args.no_fail_fast {
                        break;
                    }
                }
                eprintln!(
                    "[{:>6.0}s] {} lands acked, {} changesets walked, check took {} ms, {} violations",
                    sh.now_secs(),
                    sh.ledger.len(),
                    c.nodes_known(),
                    c.last_tick_ms,
                    sh.violation_count()
                );
                drop(c);
                next = std::time::Instant::now() + every;
            }
        }));
    }
    // Watchdog: a deadlock shows as an agent that stops making progress.
    {
        let (sh, stall) = (sh.clone(), args.stall_timeout);
        ops_tasks.push(tokio::spawn(async move {
            while !sh.stopped() {
                tokio::time::sleep(Duration::from_secs(1)).await;
                let now = sh.start.elapsed().as_millis() as u64;
                for (i, b) in sh.beats.iter().enumerate() {
                    let last = b.load(std::sync::atomic::Ordering::Relaxed);
                    if now.saturating_sub(last) > stall.as_millis() as u64 && !sh.stopped() {
                        sh.violate(
                            "deadlock",
                            format!(
                                "agent {i} made no progress for {}s ({})",
                                (now - last) / 1000,
                                sh.doing_now(i)
                            ),
                        );
                        return;
                    }
                }
            }
        }));
    }

    // ---- run ----
    let deadline = args.duration.as_secs_f64();
    let min_backups = if args.backup_every().is_some() {
        args.min_backups
    } else {
        0
    };
    let overrun = deadline + args.max_overrun.as_secs_f64();
    while !sh.stopped() {
        let now = sh.now_secs();
        if now >= deadline && sh.stats.get("backup_runs") >= min_backups {
            break;
        }
        if now >= overrun {
            eprintln!("--min-backups {min_backups} not reached after {now:.0}s; stopping");
            break;
        }
        tokio::time::sleep(Duration::from_millis(200)).await;
    }
    let run_secs = sh.now_secs();
    // Said before the final checks, which take long.
    if let Some(line) = sh.note_stopped_early(run_secs, deadline) {
        eprintln!("{line}");
    }
    sh.stop.store(true, std::sync::atomic::Ordering::Relaxed);
    for t in tasks {
        let _ = tokio::time::timeout(Duration::from_secs(200), t).await;
    }
    for t in ops_tasks {
        let _ = tokio::time::timeout(Duration::from_secs(120), t).await;
    }
    sh.stats
        .0
        .lock()
        .unwrap()
        .counters
        .insert("run_secs_x1000", (run_secs * 1000.0) as u64);

    // ---- final checks, with the swarm stopped ----
    // Evidence for a tree violation is taken while the stores are as the run
    // left them, before the final steps change anything.
    // No capture starts from here on, and none outlives the wait: a capture
    // still running is aborted, which drops (and kills) its fresh server,
    // before the final steps begin.
    let mut pending: Vec<_> = {
        let mut tasks = sh.evidence_tasks.lock().unwrap();
        sh.evidence_closed
            .store(true, std::sync::atomic::Ordering::Relaxed);
        std::mem::take(&mut *tasks)
    };
    if !pending.is_empty() {
        eprintln!("waiting for {} evidence captures ...", pending.len());
        let deadline = tokio::time::Instant::now() + Duration::from_secs(600);
        for t in pending.iter_mut() {
            if tokio::time::timeout_at(deadline, &mut *t).await.is_err() {
                break;
            }
        }
        let late = pending.iter().filter(|t| !t.is_finished()).count();
        if late > 0 {
            eprintln!("{late} evidence captures still running after 10 minutes; aborting them");
        }
        // A handle already awaited to its end must not be awaited again.
        for t in pending.into_iter().filter(|t| !t.is_finished()) {
            t.abort();
            let _ = t.await;
        }
    }
    // The limit of each final step follows what they will read: the
    // changesets in the store now that the swarm has stopped. Counted when
    // a limit is given too, for the log.
    let count = match stores.as_ref() {
        Some(st) => match final_limit::count_changesets(&st.meta).await {
            Ok(n) => Some(n),
            Err(e) => {
                eprintln!("could not count the changesets: {e:#}");
                None
            }
        },
        None => None,
    };
    let limit = final_limit::choose(args.final_step_timeout, count);
    // Each step with its limit, so a run cut short by an outer timeout
    // shows in its log which step it was in and what that step was given.
    let mut steps = vec!["final check"];
    if stores.is_some() && bin_dir.is_some() {
        steps.push("final verify");
        if args.backup_every().is_some() {
            steps.extend([
                "final backup",
                "restore of the final backup",
                "verify of the restored stores",
            ]);
        }
    }
    for line in final_limit::plan(&limit, &steps) {
        eprintln!("{line}");
    }
    *sh.final_limit.lock().unwrap() = Some(limit);
    // Written now and again after the final steps: a job killed while they
    // run still leaves the swarm's report.
    finish(
        args,
        sh,
        out,
        &trends,
        &gc_runs,
        &derive_runs,
        &checker,
        server.as_deref(),
        layout,
        base_url,
        backend,
        "pending",
    )
    .await?;
    sh.finishing
        .store(true, std::sync::atomic::Ordering::Relaxed);
    sh.stop.store(false, std::sync::atomic::Ordering::Relaxed);
    eprintln!("final checks after {run_secs:.0}s ...");
    let progress = {
        let sh = sh.clone();
        tokio::spawn(async move {
            loop {
                tokio::time::sleep(Duration::from_secs(60)).await;
                if let Some((step, t0)) = sh.final_step.lock().unwrap().clone() {
                    eprintln!(
                        "[final] {step}: {:.0}s so far (limit {})",
                        t0.elapsed().as_secs_f64(),
                        util::fmt_secs(sh.final_step_limit())
                    );
                }
            }
        })
    };
    sh.final_step("final check");
    let limit = sh.final_step_limit();
    let before = sh.violation_count();
    let t0 = std::time::Instant::now();
    let fin = {
        let mut c = checker.lock().await;
        tokio::time::timeout(limit, c.tick(true)).await
    };
    sh.final_step_took("final check", t0.elapsed().as_secs_f64(), fin.is_err());
    match fin {
        Ok(Ok(())) => {}
        // A check that did not complete checked nothing, so the run cannot
        // pass. A violation rather than "incomplete": the swarm ran and its
        // numbers stand, only the end state went unchecked. When the check
        // stopped on a violation of its own, that one says it.
        Ok(Err(e)) if sh.violation_count() == before => sh.violate(
            "final_check",
            format!("the final check did not complete ({e:?}); the end state is unchecked"),
        ),
        Ok(Err(e)) => eprintln!("final check did not complete: {e:?}"),
        Err(_) => {
            // The check runs in this process; what it waits on is the server.
            eprintln!(
                "the final check passed {}; saving what the server is doing",
                util::fmt_secs(limit)
            );
            let saved = match (&server, stores.as_ref()) {
                (Some(s), Some(st)) => {
                    let pid = s.pid.load(std::sync::atomic::Ordering::Relaxed);
                    ops::hung_evidence((pid != 0).then_some(pid), "final check", st, out).await
                }
                _ => Vec::new(),
            };
            sh.violate(
                "final_step_timeout",
                format!(
                    "the final check did not finish within {}; saved: {}",
                    util::fmt_secs(limit),
                    if saved.is_empty() {
                        "nothing".to_string()
                    } else {
                        saved.join(", ")
                    }
                ),
            );
        }
    }
    if let (Some(st), Some(bins)) = (stores.as_ref(), bin_dir) {
        ops::final_verify(bins, st, sh, out, "final verify").await;
        if args.backup_every().is_some() {
            ops::final_restore_drill(bins, st, sh, &out.join("backup"), out).await;
        }
    }
    progress.abort();
    sh.stop.store(true, std::sync::atomic::Ordering::Relaxed);
    finish(
        args,
        sh,
        out,
        &trends,
        &gc_runs,
        &derive_runs,
        &checker,
        server.as_deref(),
        layout,
        base_url,
        backend,
        "done",
    )
    .await
}

/// Create `release` with a root changeset that is signed and approved, which
/// is what its policy asks of every changeset it ever holds.
async fn setup_release(
    sh: &Arc<Shared>,
    ops: &Api,
    reviewer: &Api,
    key: &SigningKey,
) -> api::R<()> {
    use ed25519_dalek::Signer;
    use leep_core::api::{AddReviewRequest, AddSignatureRequest};
    use leep_core::review::Verdict;
    use leep_core::signature::signing_message;
    use leep_core::{Changeset, FileKind, RepoPath};
    use std::collections::BTreeMap;
    if ops.get_ref("release").await?.is_some() {
        return Ok(());
    }
    let body = b"# Releases\n".to_vec();
    let h = leep_core::Hash::of_blob(&body);
    ops.upload(&[(h, body.clone())]).await?;
    let cs = Changeset {
        parents: vec![],
        author: "soak-ops".into(),
        timestamp: 1_700_000_000,
        message: "release root".into(),
        changes: BTreeMap::from([(
            RepoPath::new("release/README.md").unwrap(),
            repo::change_of(&body, FileKind::Regular),
        )]),
        extra: BTreeMap::new(),
    };
    let id = ops
        .create_changeset(&cs)
        .await?
        .map_err(|_| api::Fail::Bad)?;
    let sig = key.sign(&signing_message(&id));
    let sb = serde_json::to_vec(&AddSignatureRequest {
        public_key: format_public_key(key.verifying_key().as_bytes()),
        signature: hex::encode(sig.to_bytes()),
    })
    .unwrap();
    let p = format!("/v1/changesets/{id}/signatures");
    let r = ops
        .call("sign", reqwest::Method::POST, &p, Some(&sb))
        .await?;
    ops.want("sign", &p, r, &[200])?;
    let rp = format!("/v1/changesets/{id}/reviews");
    let rb = serde_json::to_vec(&AddReviewRequest {
        verdict: Verdict::Approve,
        comment: "root".into(),
        reviewer: None,
        source: None,
    })
    .unwrap();
    let r = reviewer
        .call("review", reqwest::Method::POST, &rp, Some(&rb))
        .await?;
    reviewer.want("review", &rp, r, &[200])?;
    match ops.land(id, "release").await? {
        api::Landed::Landed { .. } => Ok(()),
        other => {
            sh.violate("setup", format!("release root did not land: {other:?}"));
            Err(api::Fail::Bad)
        }
    }
}

#[allow(clippy::too_many_arguments)]
async fn finish(
    args: &Args,
    sh: &Arc<Shared>,
    out: &Path,
    trends: &Arc<std::sync::Mutex<Trends>>,
    gc_runs: &Arc<std::sync::Mutex<Vec<ops::GcRun>>>,
    derive_runs: &Arc<std::sync::Mutex<Vec<ops::DeriveRun>>>,
    checker: &Arc<tokio::sync::Mutex<Checker>>,
    server: Option<&Server>,
    layout: repo::Layout,
    base_url: &str,
    backend: &str,
    final_steps: &str,
) -> Result<bool> {
    let _ = server;
    let c = checker.lock().await;
    let ok = report::write(report::Inputs {
        args,
        sh,
        out,
        trends,
        gc_runs,
        derive_runs,
        checker_counts: &c.counts,
        nodes_known: c.nodes_known(),
        layout,
        base_url,
        backend,
        final_steps,
    })?;
    Ok(ok)
}
