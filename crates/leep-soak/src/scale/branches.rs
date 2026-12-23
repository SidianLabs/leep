//! Many real `leep` processes, each agent with its own folder, object cache,
//! session and branch, editing, committing and landing in a loop; or the
//! same agents all landing on one shared branch. Reports lands per second,
//! land and commit latency, errors by kind, the server's CPU and memory and
//! the whole machine's CPU (to tell a client-bound run from a server-bound
//! one). Then proves every branch holds exactly its agent's commits, lands
//! every branch on a target ref with `land --squash`, and checks that real
//! conflicts between branches are refused, not merged.

use std::collections::{BTreeMap, HashMap};
use std::path::{Path, PathBuf};
use std::process::{Command, Output};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use anyhow::{bail, Context, Result};
use serde::Serialize;

use super::measure::{proc_cpu_s, proc_mem_mb, scrape};
use super::pct;

#[derive(clap::Args, Clone)]
pub struct Args {
    /// Server URL the agents use.
    #[arg(long)]
    server: String,
    /// Server metrics address, host:port.
    #[arg(long)]
    metrics: Option<String>,
    #[arg(long)]
    server_pid: Option<u32>,
    /// The `leep` binary.
    #[arg(long, default_value = "leep")]
    leep: PathBuf,
    /// Scratch directory; one folder and one cache per agent go here.
    #[arg(long)]
    work: PathBuf,
    #[arg(long)]
    agents: usize,
    /// `separate`: agent i lands on `scale/<run>/a<i>`. `shared`: all land
    /// on `scale/<run>/shared`.
    #[arg(long, default_value = "separate")]
    mode: String,
    /// Run name; branch names start with `scale/<run>/`.
    #[arg(long)]
    run: String,
    /// Ref the branches start from (and, with --merge-into, land on).
    #[arg(long, default_value = "main")]
    base: String,
    #[arg(long, default_value_t = 60)]
    seconds: u64,
    /// Land every branch on this ref afterwards with `land --squash`,
    /// all agents at once (separate mode only).
    #[arg(long)]
    merge_into: Option<String>,
    /// Agents whose final squash also edits one shared line of
    /// `scale/<run>/overlap.txt`, each differently: one may land, the
    /// others must be refused as conflicts.
    #[arg(long, default_value_t = 0)]
    overlap: usize,
    /// The next agents after the overlapping ones each edit their own line
    /// of `scale/near.txt` (which must be on the base, lines `line K`, at
    /// least 3 per agent): every one must land and all edits survive.
    #[arg(long, default_value_t = 0)]
    near: usize,
    /// Where to write the JSON report.
    #[arg(long)]
    out: PathBuf,
    /// Pass the run even if a commit or land failed during it. Without it
    /// any error fails the run, as does an agent that never landed.
    #[arg(long)]
    allow_errors: bool,
}

#[derive(Serialize, Default, Clone)]
struct Lat {
    count: usize,
    p50_s: f64,
    p95_s: f64,
    p99_s: f64,
    max_s: f64,
}

fn lat(mut v: Vec<f64>) -> Lat {
    v.sort_by(|a, b| a.total_cmp(b));
    Lat {
        count: v.len(),
        p50_s: pct(&v, 50.0),
        p95_s: pct(&v, 95.0),
        p99_s: pct(&v, 99.0),
        max_s: v.last().copied().unwrap_or(f64::NAN),
    }
}

#[derive(Default)]
struct AgentLog {
    commits: usize,
    lands_ok: usize,
    land_s: Vec<f64>,
    commit_s: Vec<f64>,
    attempts: Vec<u32>,
    errors: BTreeMap<String, usize>,
}

#[derive(Serialize, Default)]
struct Report {
    run: String,
    mode: String,
    agents: usize,
    seconds: f64,
    commits: usize,
    lands: usize,
    lands_per_s: f64,
    land: Lat,
    commit: Lat,
    cycle_per_agent_s: f64,
    land_attempts_max: u32,
    lands_with_retries: usize,
    errors: BTreeMap<String, usize>,
    server_cpu_cores_mean: Option<f64>,
    server_cpu_cores_max: Option<f64>,
    server_rss_mb_max: Option<f64>,
    /// From /proc/stat; absent where there is none (macOS).
    machine_cpu_busy_mean: Option<f64>,
    client_cpu_cores_mean: f64,
    requests: u64,
    by_route: BTreeMap<String, u64>,
    setup_s: f64,
    verify: Vec<String>,
    verify_ok: bool,
    merge: Option<MergeReport>,
}

#[derive(Serialize, Default)]
struct MergeReport {
    target: String,
    landed: usize,
    refused_conflict: usize,
    other_failures: BTreeMap<String, usize>,
    wall_s: f64,
    land: Lat,
    overlap_agents: usize,
    overlap_landed: usize,
    overlap_refused: usize,
    near_agents: usize,
    near_landed: usize,
    refusals: Vec<String>,
    checks: Vec<String>,
    ok: bool,
}

struct Agent {
    i: usize,
    dir: PathBuf,
    cache: PathBuf,
    session: String,
    branch: String,
}

impl Agent {
    fn leep(&self, a: &Args, args: &[&str]) -> Result<Output> {
        Command::new(&a.leep)
            .args(args)
            .current_dir(&self.dir)
            .env("LEEP_CACHE_DIR", &self.cache)
            .env("LEEP_AGENT_SESSION", &self.session)
            .env("NO_COLOR", "1")
            .env_remove("LEEP_TOKEN")
            .env_remove("LEEP_SERVER")
            .output()
            .context("running leep")
    }
    fn file(&self, run: &str) -> String {
        format!("scale/{run}/a{}.txt", self.i)
    }
}

/// An error's kind: exit code and the first message line without ids,
/// numbers and paths that differ per agent.
fn kind(o: &Output) -> String {
    let err = String::from_utf8_lossy(&o.stderr);
    let line = err
        .lines()
        .find(|l| l.starts_with("leep:"))
        .or_else(|| err.lines().next())
        .unwrap_or("");
    let mut norm = String::new();
    let mut digits = false;
    for c in line.chars().take(120) {
        if c.is_ascii_hexdigit() && (c.is_ascii_digit() || digits) {
            if !digits {
                norm.push('N');
            }
            digits = true;
        } else {
            digits = false;
            norm.push(c);
        }
    }
    format!("exit {}: {}", o.status.code().unwrap_or(-1), norm)
}

fn ok(o: &Output, what: &str) -> Result<()> {
    if !o.status.success() {
        bail!(
            "{what}: exit {:?}: {}",
            o.status.code(),
            String::from_utf8_lossy(&o.stderr).trim()
        );
    }
    Ok(())
}

fn attempts(o: &Output) -> u32 {
    let all = format!(
        "{}{}",
        String::from_utf8_lossy(&o.stdout),
        String::from_utf8_lossy(&o.stderr)
    );
    all.split('(')
        .filter_map(|s| s.split_once(" attempt"))
        .filter_map(|(n, _)| n.trim().parse().ok())
        .next_back()
        .unwrap_or(1)
}

/// Run `f` for each item on `width` threads.
fn par<T: Sync, R: Send>(items: &[T], width: usize, f: impl Fn(&T) -> R + Sync) -> Vec<R> {
    let next = std::sync::atomic::AtomicUsize::new(0);
    let out: Mutex<Vec<(usize, R)>> = Mutex::new(Vec::new());
    std::thread::scope(|s| {
        for _ in 0..width.max(1) {
            s.spawn(|| loop {
                let k = next.fetch_add(1, Ordering::Relaxed);
                if k >= items.len() {
                    break;
                }
                let r = f(&items[k]);
                out.lock().unwrap().push((k, r));
            });
        }
    });
    let mut v = out.into_inner().unwrap();
    v.sort_by_key(|(k, _)| *k);
    v.into_iter().map(|(_, r)| r).collect()
}

/// Busy and total jiffies of the whole machine, from /proc/stat (Linux).
fn machine_cpu() -> Option<(u64, u64)> {
    let s = std::fs::read_to_string("/proc/stat").ok()?;
    let f: Vec<u64> = s
        .lines()
        .next()
        .unwrap_or("")
        .split_whitespace()
        .skip(1)
        .filter_map(|x| x.parse().ok())
        .collect();
    let total: u64 = f.iter().sum();
    let idle = f.get(3).copied().unwrap_or(0) + f.get(4).copied().unwrap_or(0);
    Some((total.checked_sub(idle)?, total))
}

fn children_cpu_s() -> f64 {
    // SAFETY: an all-zero rusage is valid; getrusage fills it.
    let mut u: libc::rusage = unsafe { std::mem::zeroed() };
    unsafe { libc::getrusage(libc::RUSAGE_CHILDREN, &mut u) };
    let tv = |t: libc::timeval| t.tv_sec as f64 + t.tv_usec as f64 / 1e6;
    tv(u.ru_utime) + tv(u.ru_stime)
}

pub fn run(a: Args) -> Result<()> {
    refuse_remote(&a.server)?;
    let shared = match a.mode.as_str() {
        "separate" => false,
        "shared" => true,
        m => bail!("--mode {m}: separate or shared"),
    };
    std::fs::create_dir_all(&a.work)?;
    let agents: Vec<Agent> = (0..a.agents)
        .map(|i| Agent {
            i,
            dir: a.work.join(format!("a{i}")),
            cache: a.work.join(format!("cache/a{i}")),
            session: format!("scale-{}-a{i}", a.run),
            branch: if shared {
                format!("scale/{}/shared", a.run)
            } else {
                format!("scale/{}/a{i}", a.run)
            },
        })
        .collect();
    let width = std::thread::available_parallelism().map_or(8, |n| n.get());
    let setup = Instant::now();
    // Each agent: its own checkout of the base, its own branch with its
    // file on it, and a session.
    if shared {
        let a0 = &agents[0];
        setup_agent(&a, a0, true)?;
    }
    let results = par(&agents, width, |ag| {
        setup_agent(&a, ag, !shared || ag.i == 0)
    });
    for r in results {
        r?;
    }
    let setup_s = setup.elapsed().as_secs_f64();
    eprintln!("setup of {} agents: {setup_s:.1}s", a.agents);

    let before = a.metrics.as_deref().map(scrape).transpose()?;
    if let Some(pid) = a.server_pid {
        let _ = std::fs::write(format!("/proc/{pid}/clear_refs"), "5");
    }
    let stop = Arc::new(AtomicBool::new(false));
    let samples: Arc<Mutex<Vec<(f64, f64)>>> = Arc::default();
    let sampler = {
        let stop = stop.clone();
        let samples = samples.clone();
        let pid = a.server_pid;
        std::thread::spawn(move || {
            let mut last = (Instant::now(), pid.and_then(proc_cpu_s), machine_cpu());
            let mut machine = Vec::new();
            while !stop.load(Ordering::Relaxed) {
                std::thread::sleep(Duration::from_secs(1));
                let now = (Instant::now(), pid.and_then(proc_cpu_s), machine_cpu());
                let dt = now.0.duration_since(last.0).as_secs_f64();
                let srv = match (last.1, now.1) {
                    (Some(b), Some(x)) => (x - b) / dt,
                    _ => f64::NAN,
                };
                let busy = match (last.2, now.2) {
                    (Some(b), Some(x)) => (x.0 - b.0) as f64 / (x.1 - b.1).max(1) as f64,
                    _ => f64::NAN,
                };
                samples.lock().unwrap().push((srv, busy));
                machine.push(busy);
                last = now;
            }
        })
    };
    let cpu0 = children_cpu_s();
    let started = Instant::now();
    let deadline = started + Duration::from_secs(a.seconds);
    let logs = par(&agents, agents.len(), |ag| work(&a, ag, deadline));
    let elapsed = started.elapsed().as_secs_f64();
    let client_cpu = children_cpu_s() - cpu0;
    stop.store(true, Ordering::Relaxed);
    let _ = sampler.join();
    let server_rss = a.server_pid.and_then(|p| proc_mem_mb(p, "VmHWM"));
    let mut by_route = BTreeMap::new();
    if let (Some(b), Some(m)) = (before, a.metrics.as_deref()) {
        for (k, v) in scrape(m)? {
            let d = v.saturating_sub(b.get(&k).copied().unwrap_or(0));
            if d > 0 {
                by_route.insert(k, d);
            }
        }
    }
    let mut r = Report {
        run: a.run.clone(),
        mode: a.mode.clone(),
        agents: a.agents,
        seconds: elapsed,
        setup_s,
        requests: by_route.values().sum(),
        by_route,
        server_rss_mb_max: server_rss,
        client_cpu_cores_mean: client_cpu / elapsed,
        ..Default::default()
    };
    let mut land_s = Vec::new();
    let mut commit_s = Vec::new();
    let logs: Vec<AgentLog> = logs.into_iter().collect::<Result<_>>()?;
    for l in &logs {
        r.commits += l.commits;
        r.lands += l.lands_ok;
        land_s.extend(&l.land_s);
        commit_s.extend(&l.commit_s);
        r.land_attempts_max = r
            .land_attempts_max
            .max(l.attempts.iter().copied().max().unwrap_or(0));
        r.lands_with_retries += l.attempts.iter().filter(|n| **n > 1).count();
        for (k, n) in &l.errors {
            *r.errors.entry(k.clone()).or_default() += n;
        }
    }
    r.lands_per_s = r.lands as f64 / elapsed;
    r.cycle_per_agent_s = elapsed * a.agents as f64 / r.commits.max(1) as f64;
    r.land = lat(land_s);
    r.commit = lat(commit_s);
    {
        let s = samples.lock().unwrap();
        let srv: Vec<f64> = s.iter().map(|x| x.0).filter(|x| x.is_finite()).collect();
        if !srv.is_empty() {
            r.server_cpu_cores_mean = Some(srv.iter().sum::<f64>() / srv.len() as f64);
            r.server_cpu_cores_max = srv.iter().copied().reduce(f64::max);
        }
        let busy: Vec<f64> = s.iter().map(|x| x.1).filter(|x| x.is_finite()).collect();
        r.machine_cpu_busy_mean =
            (!busy.is_empty()).then(|| busy.iter().sum::<f64>() / busy.len() as f64);
    }
    eprintln!(
        "{} lands in {elapsed:.1}s ({:.1}/s), land p50 {:.3}s p95 {:.3}s",
        r.lands, r.lands_per_s, r.land.p50_s, r.land.p95_s
    );

    // Unlanded commits (a land that failed last) land now, so every branch
    // should end holding every commit its agent made.
    let finals = par(&agents, width, |ag| -> Result<()> {
        if logs[ag.i].commits == 0 {
            return Ok(());
        }
        for _ in 0..20 {
            let o = ag.leep(&a, &["land"])?;
            let out = String::from_utf8_lossy(&o.stdout);
            if o.status.success() || out.contains("othing to land") {
                return Ok(());
            }
            std::thread::sleep(Duration::from_millis(200));
        }
        bail!("a{}: final land kept failing", ag.i)
    });
    for f in finals {
        if let Err(e) = f {
            r.verify.push(format!("FAIL {e:#}"));
        }
    }
    verify(&a, &agents, &logs, shared, &mut r)?;
    if let Some(target) = a.merge_into.clone() {
        if shared {
            bail!("--merge-into needs --mode separate");
        }
        r.merge = Some(merge(&a, &agents, &logs, &target)?);
    }
    std::fs::write(&a.out, serde_json::to_string_pretty(&r)?)?;
    println!("{}", serde_json::to_string(&r)?);
    let merge_ok = r.merge.as_ref().is_none_or(|m| m.ok);
    if !r.verify_ok || !merge_ok {
        bail!("verification failed; see {}", a.out.display());
    }
    Ok(())
}

/// This is a load test: it may only run against a server on this machine.
fn refuse_remote(url: &str) -> Result<()> {
    let rest = url
        .strip_prefix("http://")
        .with_context(|| format!("--server {url}: only http:// to this machine"))?;
    let host = rest.split(['/', '?']).next().unwrap_or("");
    let host = match host.rsplit_once(':') {
        Some((h, port)) if port.chars().all(|c| c.is_ascii_digit()) => h,
        _ => host,
    };
    let host = host.trim_start_matches('[').trim_end_matches(']');
    let loopback = match host.parse::<std::net::IpAddr>() {
        Ok(ip) => ip.is_loopback(),
        Err(_) => host.eq_ignore_ascii_case("localhost"),
    };
    if !loopback {
        bail!("--server {url}: refusing a server that is not on this machine's loopback");
    }
    Ok(())
}

fn setup_agent(a: &Args, ag: &Agent, create: bool) -> Result<()> {
    if ag.dir.join(".leep").exists() {
        return Ok(());
    }
    std::fs::create_dir_all(&ag.cache)?;
    let parent = ag.dir.parent().unwrap_or(Path::new("."));
    let o = Command::new(&a.leep)
        .args(["--server", &a.server, "init", "--ref", &a.base])
        .arg(&ag.dir)
        .current_dir(parent)
        .env("LEEP_CACHE_DIR", &ag.cache)
        .env_remove("LEEP_TOKEN")
        .env_remove("LEEP_SERVER")
        .output()?;
    ok(&o, &format!("a{} init", ag.i))?;
    let path = ag.dir.join(ag.file(&a.run));
    std::fs::create_dir_all(path.parent().unwrap())?;
    if create {
        ok(&ag.leep(a, &["switch", "-c", &ag.branch])?, "switch -c")?;
        std::fs::write(&path, format!("agent a{} of {}\n", ag.i, a.run))?;
        ok(
            &ag.leep(a, &["commit", "-m", &format!("scale a{} start", ag.i)])?,
            "commit",
        )?;
        ok(
            &ag.leep(a, &["land", "--create", "--ref", &ag.branch])?,
            "first land",
        )?;
    } else {
        ok(&ag.leep(a, &["switch", &ag.branch])?, "switch")?;
        std::fs::write(&path, format!("agent a{} of {}\n", ag.i, a.run))?;
        ok(
            &ag.leep(a, &["commit", "-m", &format!("scale a{} start", ag.i)])?,
            "commit",
        )?;
        let o = ag.leep(a, &["land"])?;
        ok(&o, "first land")?;
    }
    let title = format!("scale agent a{}", ag.i);
    let _ = ag.leep(
        a,
        &[
            "session",
            "start",
            "-t",
            &title,
            "--scope",
            &ag.file(&a.run),
        ],
    )?;
    Ok(())
}

fn work(a: &Args, ag: &Agent, deadline: Instant) -> Result<AgentLog> {
    let mut l = AgentLog::default();
    let path = ag.dir.join(ag.file(&a.run));
    while Instant::now() < deadline {
        // Numbered by commits that succeeded, so a failed one leaves no gap.
        let k = l.commits + 1;
        let before = std::fs::read_to_string(&path)?;
        std::fs::write(&path, format!("{before}a{} edit {k}\n", ag.i))?;
        let t = Instant::now();
        let o = ag.leep(a, &["commit", "-m", &format!("scale a{} #{k}", ag.i)])?;
        if !o.status.success() {
            *l.errors.entry(format!("commit {}", kind(&o))).or_default() += 1;
            // Put the file back, so the next try writes the same edit.
            std::fs::write(&path, before)?;
            continue;
        }
        l.commit_s.push(t.elapsed().as_secs_f64());
        l.commits += 1;
        let t = Instant::now();
        let o = ag.leep(a, &["land"])?;
        if o.status.success() {
            l.land_s.push(t.elapsed().as_secs_f64());
            l.lands_ok += 1;
            l.attempts.push(attempts(&o));
        } else {
            *l.errors.entry(format!("land {}", kind(&o))).or_default() += 1;
        }
    }
    Ok(l)
}

fn json(o: &Output, what: &str) -> Result<serde_json::Value> {
    ok(o, what)?;
    serde_json::from_slice(&o.stdout).with_context(|| format!("{what}: not JSON"))
}

/// Subjects of the changesets on `rev` above the base ref's head, newest
/// first.
fn subjects_above(a: &Args, ag: &Agent, rev: &str, base: &str, max: usize) -> Result<Vec<String>> {
    let o = ag.leep(a, &["--json", "log", "-n", &max.to_string(), rev])?;
    let v = json(&o, "log")?;
    let mut out = Vec::new();
    for e in v["entries"].as_array().context("entries")? {
        if e["id"].as_str() == Some(base) {
            return Ok(out);
        }
        let msg = e["changeset"]["message"].as_str().unwrap_or("");
        out.push(msg.lines().next().unwrap_or("").to_string());
    }
    bail!("{rev}: base {base} not within {max} entries")
}

fn ref_head(a: &Args, ag: &Agent, name: &str) -> Result<String> {
    let o = ag.leep(a, &["--json", "log", "-n", "1", name])?;
    let v = json(&o, "log -n 1")?;
    Ok(v["entries"][0]["id"]
        .as_str()
        .context("no head")?
        .to_string())
}

fn cat(a: &Args, ag: &Agent, rev: &str, path: &str) -> Result<Option<String>> {
    let o = ag.leep(a, &["cat", rev, path])?;
    if o.status.code() == Some(4) {
        return Ok(None);
    }
    ok(&o, "cat")?;
    Ok(Some(String::from_utf8_lossy(&o.stdout).into_owned()))
}

fn expected(a: &Args, ag: &Agent, commits: usize) -> String {
    let mut s = format!("agent a{} of {}\n", ag.i, a.run);
    for k in 1..=commits {
        s.push_str(&format!("a{} edit {k}\n", ag.i));
    }
    s
}

fn verify(
    a: &Args,
    agents: &[Agent],
    logs: &[AgentLog],
    shared: bool,
    r: &mut Report,
) -> Result<()> {
    let base = ref_head(a, &agents[0], &a.base)?;
    let width = std::thread::available_parallelism().map_or(8, |n| n.get());
    let total: usize = logs.iter().map(|l| l.commits + 1).sum();
    let mut fails = Vec::new();
    if shared {
        let branch = &agents[0].branch;
        let subs = subjects_above(a, &agents[0], branch, &base, total + 50)?;
        let mut seen: HashMap<String, usize> = HashMap::new();
        for s in &subs {
            *seen.entry(s.clone()).or_default() += 1;
        }
        for ag in agents {
            let mut want = vec![format!("scale a{} start", ag.i)];
            want.extend((1..=logs[ag.i].commits).map(|k| format!("scale a{} #{k}", ag.i)));
            for w in &want {
                match seen.remove(w) {
                    Some(1) => {}
                    Some(n) => fails.push(format!("{w}: {n} times on {branch}")),
                    None => fails.push(format!("{w}: missing on {branch}")),
                }
            }
            let got = cat(a, ag, branch, &ag.file(&a.run))?;
            if got.as_deref() != Some(expected(a, ag, logs[ag.i].commits).as_str()) {
                fails.push(format!(
                    "a{}: file on {branch} differs from its edits",
                    ag.i
                ));
            }
        }
        for (s, n) in seen {
            fails.push(format!("unexpected on {branch}: {s} ({n})"));
        }
        r.verify.push(format!(
            "{branch}: {} changesets above {}, every agent's commits exactly once",
            subs.len(),
            &base[..12]
        ));
    } else {
        let checks = par(agents, width, |ag| -> Result<Vec<String>> {
            let mut f = Vec::new();
            let n = logs[ag.i].commits;
            let subs = subjects_above(a, ag, &ag.branch, &base, n + 50)?;
            let mut want: Vec<String> = (1..=n)
                .rev()
                .map(|k| format!("scale a{} #{k}", ag.i))
                .collect();
            want.push(format!("scale a{} start", ag.i));
            if subs != want {
                f.push(format!(
                    "{}: {} changesets above base, want {} of a{} in order",
                    ag.branch,
                    subs.len(),
                    want.len(),
                    ag.i
                ));
            }
            // Only the agent's own file differs from the base.
            let o = ag.leep(a, &["--json", "diff", &base, &ag.branch])?;
            let v = json(&o, "diff")?;
            let paths: Vec<String> = v["entries"]
                .as_array()
                .map(|e| {
                    e.iter()
                        .filter_map(|x| x["path"].as_str().map(String::from))
                        .collect()
                })
                .unwrap_or_default();
            if paths != vec![ag.file(&a.run)] {
                f.push(format!("{}: diff from base touches {paths:?}", ag.branch));
            }
            let got = cat(a, ag, &ag.branch, &ag.file(&a.run))?;
            if got.as_deref() != Some(expected(a, ag, n).as_str()) {
                f.push(format!(
                    "{}: file differs from its agent's edits",
                    ag.branch
                ));
            }
            Ok(f)
        });
        for c in checks {
            fails.extend(c?);
        }
        r.verify.push(format!(
            "{} branches: each holds exactly its agent's commits in order, its own file only, content as written",
            agents.len()
        ));
    }
    for (ag, l) in agents.iter().zip(logs) {
        if l.lands_ok == 0 {
            fails.push(format!(
                "a{}: never landed during the run ({} commits)",
                ag.i, l.commits
            ));
        }
    }
    if !a.allow_errors && !r.errors.is_empty() {
        let n: usize = r.errors.values().sum();
        fails.push(format!(
            "{n} commands failed during the run (see errors; --allow-errors passes them)"
        ));
    }
    r.verify_ok = fails.is_empty();
    for f in fails.into_iter().take(50) {
        r.verify.push(format!("FAIL {f}"));
    }
    Ok(())
}

const NEAR: &str = "scale/near.txt";

fn merge(a: &Args, agents: &[Agent], logs: &[AgentLog], target: &str) -> Result<MergeReport> {
    let mut m = MergeReport {
        target: target.to_string(),
        overlap_agents: a.overlap.min(agents.len()),
        ..Default::default()
    };
    let hot = format!("scale/{}/overlap.txt", a.run);
    let before_head = ref_head(a, &agents[0], target)?;
    m.near_agents = a.near.min(agents.len() - m.overlap_agents);
    let near: Vec<&Agent> = agents
        .iter()
        .skip(m.overlap_agents)
        .take(m.near_agents)
        .collect();
    let near_base = if near.is_empty() {
        String::new()
    } else {
        cat(a, &agents[0], target, NEAR)?.context("scale/near.txt is not on the target")?
    };
    // Each near agent rewrites its own line, two untouched lines apart.
    let near_line = |j: usize| 3 * j + 1;
    for (j, ag) in near.iter().enumerate() {
        let p = ag.dir.join(NEAR);
        let mut lines: Vec<String> = std::fs::read_to_string(&p)?
            .lines()
            .map(String::from)
            .collect();
        if lines.len() <= near_line(j) {
            bail!(
                "{NEAR} has {} lines, too few for {} near agents",
                lines.len(),
                near.len()
            );
        }
        lines[near_line(j)] = format!("line {} edited by a{}", near_line(j), ag.i);
        std::fs::write(&p, lines.join("\n") + "\n")?;
        ok(
            &ag.leep(a, &["commit", "-m", &format!("scale a{} near", ag.i)])?,
            "near commit",
        )?;
        ok(&ag.leep(a, &["land"])?, "near land on branch")?;
    }
    // Overlapping agents edit one shared line, each its own way, as a last
    // commit on their branch.
    for ag in agents.iter().take(m.overlap_agents) {
        let p = ag.dir.join(&hot);
        std::fs::create_dir_all(p.parent().unwrap())?;
        std::fs::write(
            &p,
            format!("line 1\nshared line set by a{}\nline 3\n", ag.i),
        )?;
        ok(
            &ag.leep(a, &["commit", "-m", &format!("scale a{} overlap", ag.i)])?,
            "overlap commit",
        )?;
        ok(&ag.leep(a, &["land"])?, "overlap land on branch")?;
    }
    let t0 = Instant::now();
    let outcomes = par(agents, agents.len(), |ag| -> Result<(usize, Output, f64)> {
        let t = Instant::now();
        let msg = format!("scale a{}: land branch", ag.i);
        let o = ag.leep(a, &["land", "--squash", "--ref", target, "-m", &msg])?;
        Ok((ag.i, o, t.elapsed().as_secs_f64()))
    });
    m.wall_s = t0.elapsed().as_secs_f64();
    let mut landed = vec![false; agents.len()];
    let mut times = Vec::new();
    for oc in outcomes {
        let (i, o, s) = oc?;
        if o.status.success() {
            landed[i] = true;
            m.landed += 1;
            times.push(s);
        } else if o.status.code() == Some(5) {
            m.refused_conflict += 1;
            if m.refusals.len() < 3 {
                let err = String::from_utf8_lossy(&o.stderr);
                m.refusals.push(
                    err.lines()
                        .filter(|l| !l.starts_with("landing "))
                        .take(4)
                        .collect::<Vec<_>>()
                        .join(" | "),
                );
            }
        } else {
            *m.other_failures.entry(kind(&o)).or_default() += 1;
        }
    }
    m.land = lat(times);
    let overlap_landed: Vec<usize> = (0..m.overlap_agents).filter(|i| landed[*i]).collect();
    m.overlap_landed = overlap_landed.len();
    m.overlap_refused = m.overlap_agents - m.overlap_landed;
    let ag0 = &agents[0];
    let mut checks = Vec::new();
    let mut good = true;
    // Every agent outside the overlap lands; its file arrives as written.
    for ag in agents.iter().skip(m.overlap_agents) {
        if !landed[ag.i] {
            good = false;
            checks.push(format!("FAIL a{}: separate files but not landed", ag.i));
        }
    }
    let width = std::thread::available_parallelism().map_or(8, |n| n.get());
    let files = par(agents, width, |ag| -> Result<Option<String>> {
        let got = cat(a, ag0, target, &ag.file(&a.run))?;
        let want = expected(a, ag, logs[ag.i].commits);
        Ok(match (landed[ag.i], got) {
            (true, Some(g)) if g == want => None,
            (false, None) => None,
            (l, g) => Some(format!(
                "FAIL a{}: landed {l}, file on {target} {}",
                ag.i,
                if g.is_some() { "differs" } else { "missing" }
            )),
        })
    });
    for f in files {
        if let Some(f) = f? {
            good = false;
            checks.push(f);
        }
    }
    if m.overlap_agents > 0 {
        // Exactly one overlapping squash lands; the file is its version,
        // with no conflict markers.
        let got = cat(a, ag0, target, &hot)?;
        match (overlap_landed.as_slice(), got) {
            ([w], Some(g)) if g == format!("line 1\nshared line set by a{w}\nline 3\n") => {
                checks.push(format!(
                    "{hot}: a{w}'s version landed; the other {} were refused with exit 5",
                    m.overlap_refused
                ));
                if m.refused_conflict != m.overlap_refused || !m.other_failures.is_empty() {
                    good = false;
                    checks.push("FAIL refusals are not exactly the overlapping agents".into());
                }
            }
            (w, g) => {
                good = false;
                checks.push(format!(
                    "FAIL {hot}: {} overlapping squashes landed; file {:?}",
                    w.len(),
                    g.map(|s| s.chars().take(200).collect::<String>())
                ));
            }
        }
    }
    if !near.is_empty() {
        m.near_landed = near.iter().filter(|ag| landed[ag.i]).count();
        let mut want: Vec<String> = near_base.lines().map(String::from).collect();
        for (j, ag) in near.iter().enumerate() {
            want[near_line(j)] = format!("line {} edited by a{}", near_line(j), ag.i);
        }
        let want = want.join("\n") + "\n";
        let got = cat(a, ag0, target, NEAR)?;
        if m.near_landed == near.len() && got.as_deref() == Some(want.as_str()) {
            checks.push(format!(
                "{NEAR}: {} branches edited their own lines of it; all landed, every edit kept, no markers",
                near.len()
            ));
        } else {
            good = false;
            checks.push(format!(
                "FAIL {NEAR}: {} of {} near branches landed; file {}",
                m.near_landed,
                near.len(),
                if got.as_deref() == Some(want.as_str()) {
                    "as expected"
                } else {
                    "differs"
                }
            ));
        }
    }
    let subs = subjects_above(a, ag0, target, &before_head, agents.len() + 10)?;
    if subs.len() != m.landed {
        good = false;
        checks.push(format!(
            "FAIL {target}: {} changesets above the old head, {} lands",
            subs.len(),
            m.landed
        ));
    } else {
        checks.push(format!(
            "{target}: {} squashes landed, one changeset each, {} refused as conflicts",
            m.landed, m.refused_conflict
        ));
    }
    m.checks = checks;
    m.ok = good;
    Ok(m)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::os::unix::process::ExitStatusExt;

    fn out(code: i32, stdout: &str, stderr: &str) -> Output {
        Output {
            status: std::process::ExitStatus::from_raw(code << 8),
            stdout: stdout.as_bytes().to_vec(),
            stderr: stderr.as_bytes().to_vec(),
        }
    }

    #[test]
    fn only_a_server_on_this_machine_is_accepted() {
        for ok in [
            "http://127.0.0.1:7821",
            "http://localhost:80/",
            "http://[::1]:9/x",
        ] {
            assert!(refuse_remote(ok).is_ok(), "{ok}");
        }
        for bad in [
            "https://127.0.0.1:7821",
            "http://10.0.0.5:7821",
            "http://leep.example.com",
            "http://127.0.0.1.example.com:80",
        ] {
            assert!(refuse_remote(bad).is_err(), "{bad}");
        }
    }

    #[test]
    fn attempts_are_read_from_the_land_line() {
        let o = out(
            0,
            "Landed 3b4e on main (3 attempts)\n",
            "landing 3b4e on main\n",
        );
        assert_eq!(attempts(&o), 3);
        assert_eq!(attempts(&out(0, "Landed x on main (1 attempt)\n", "")), 1);
        assert_eq!(attempts(&out(0, "", "")), 1);
    }

    #[test]
    fn error_kinds_drop_ids_and_numbers() {
        let a = out(
            5,
            "",
            "landing 3b4e on x\nleep: ref moved to 9f00aa12 after 12 tries\n",
        );
        let b = out(5, "", "leep: ref moved to 00ffee99 after 3 tries\n");
        assert_eq!(kind(&a), kind(&b));
        assert_eq!(kind(&b), "exit 5: leep: ref moved to N after N tries");
    }
}
