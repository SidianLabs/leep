//! Run one command and print, as one JSON line: its wall time, exit code and
//! peak resident memory (from `wait4`), the server's peak memory over the
//! run (its high-water mark is reset first) and CPU time, the server's
//! requests by method and route (from its `--metrics-listen`), and the bytes
//! a proxy carried each way. The server's figures come from /proc, so on
//! macOS only the command's own are given.

use std::collections::BTreeMap;
use std::io::{Read, Write};
use std::net::TcpStream;
use std::path::PathBuf;
use std::process::Command;
use std::time::{Duration, Instant};

use anyhow::{bail, Context, Result};
use serde::Serialize;

#[derive(clap::Args)]
pub struct Args {
    /// Label copied into the output.
    #[arg(long, default_value = "")]
    label: String,
    /// The server's metrics address, host:port.
    #[arg(long)]
    metrics: Option<String>,
    #[arg(long)]
    server_pid: Option<u32>,
    /// The proxy's `--stats` file.
    #[arg(long)]
    proxy_stats: Option<PathBuf>,
    /// Kill the command (SIGKILL) after this many seconds.
    #[arg(long)]
    kill_after: Option<f64>,
    #[arg(trailing_var_arg = true, required = true)]
    cmd: Vec<String>,
}

#[derive(Serialize)]
struct Out {
    label: String,
    exit: i32,
    killed: bool,
    wall_s: f64,
    cli_peak_rss_mb: f64,
    cli_cpu_s: f64,
    server_rss_before_mb: Option<f64>,
    server_peak_rss_mb: Option<f64>,
    server_cpu_s: Option<f64>,
    requests: u64,
    by_route: BTreeMap<String, u64>,
    proxy_down_bytes: Option<u64>,
    proxy_up_bytes: Option<u64>,
}

pub(crate) fn scrape(addr: &str) -> Result<BTreeMap<String, u64>> {
    let mut s = TcpStream::connect(addr).with_context(|| format!("metrics at {addr}"))?;
    s.set_read_timeout(Some(Duration::from_secs(10)))?;
    write!(s, "GET /metrics HTTP/1.0\r\nHost: {addr}\r\n\r\n")?;
    let mut body = String::new();
    s.read_to_string(&mut body)?;
    let mut out = BTreeMap::new();
    for line in body.lines() {
        let Some(rest) = line.strip_prefix("leep_http_requests_total{") else {
            continue;
        };
        let Some((labels, value)) = rest.rsplit_once("} ") else {
            continue;
        };
        let mut method = "";
        let mut route = "";
        for kv in labels.split("\",") {
            let kv = kv.trim_end_matches('"');
            if let Some(v) = kv.strip_prefix("method=\"") {
                method = v;
            } else if let Some(v) = kv.strip_prefix("route=\"") {
                route = v;
            }
        }
        let v: f64 = value.trim().parse().unwrap_or(0.0);
        *out.entry(format!("{method} {route}")).or_default() += v as u64;
    }
    Ok(out)
}

pub(crate) fn proc_cpu_s(pid: u32) -> Option<f64> {
    let stat = std::fs::read_to_string(format!("/proc/{pid}/stat")).ok()?;
    let after = stat.rsplit_once(") ")?.1;
    let f: Vec<&str> = after.split_whitespace().collect();
    let ticks: f64 = f.get(11)?.parse::<f64>().ok()? + f.get(12)?.parse::<f64>().ok()?;
    // SAFETY: sysconf has no preconditions.
    let hz = unsafe { libc::sysconf(libc::_SC_CLK_TCK) } as f64;
    Some(ticks / hz)
}

/// `VmHWM` or `VmRSS` of a process, in MB.
pub(crate) fn proc_mem_mb(pid: u32, key: &str) -> Option<f64> {
    let status = std::fs::read_to_string(format!("/proc/{pid}/status")).ok()?;
    let line = status.lines().find(|l| l.starts_with(key))?;
    let kb: f64 = line.split_whitespace().nth(1)?.parse().ok()?;
    Some(kb / 1024.0)
}

/// `ru_maxrss` in MB: Linux counts it in KiB, macOS in bytes.
pub(crate) fn maxrss_mb(u: &libc::rusage) -> f64 {
    let raw = u.ru_maxrss as f64;
    if cfg!(target_os = "macos") {
        raw / (1024.0 * 1024.0)
    } else {
        raw / 1024.0
    }
}

fn proxy_bytes(path: &PathBuf) -> Option<(u64, u64)> {
    let v: serde_json::Value = serde_json::from_str(&std::fs::read_to_string(path).ok()?).ok()?;
    Some((v["up"].as_u64()?, v["down"].as_u64()?))
}

pub fn run(a: Args) -> Result<()> {
    // "5" resets the peak RSS to the current RSS (proc(5), clear_refs). Linux
    // only: elsewhere the server's peak and CPU are left out.
    let reset = a
        .server_pid
        .is_some_and(|pid| std::fs::write(format!("/proc/{pid}/clear_refs"), "5").is_ok());
    let rss_before = a.server_pid.and_then(|p| proc_mem_mb(p, "VmRSS"));
    let before = a.metrics.as_deref().map(scrape).transpose()?;
    let cpu_before = a.server_pid.and_then(proc_cpu_s);
    let proxy_before = a.proxy_stats.as_ref().and_then(proxy_bytes);
    let started = Instant::now();
    let child = Command::new(&a.cmd[0])
        .args(&a.cmd[1..])
        // Our stdout carries only the JSON line.
        .stdout(std::io::stderr())
        .spawn()
        .with_context(|| format!("running {}", a.cmd[0]))?;
    let pid = child.id() as libc::pid_t;
    let mut killed = false;
    let mut status: libc::c_int = 0;
    // SAFETY: an all-zero rusage is a valid value.
    let mut usage: libc::rusage = unsafe { std::mem::zeroed() };
    loop {
        // SAFETY: valid pointers to locals; pid is our own child.
        let r = unsafe { libc::wait4(pid, &mut status, libc::WNOHANG, &mut usage) };
        if r == pid {
            break;
        }
        if r < 0 {
            bail!("wait4: {}", std::io::Error::last_os_error());
        }
        if let Some(k) = a.kill_after {
            if !killed && started.elapsed().as_secs_f64() >= k {
                // SAFETY: signalling our own child.
                unsafe { libc::kill(pid, libc::SIGKILL) };
                killed = true;
            }
        }
        std::thread::sleep(Duration::from_millis(5));
    }
    let wall_s = started.elapsed().as_secs_f64();
    // Let the proxy write its counters once more.
    if a.proxy_stats.is_some() {
        std::thread::sleep(Duration::from_millis(450));
    }
    let exit = if libc::WIFEXITED(status) {
        libc::WEXITSTATUS(status)
    } else {
        128 + libc::WTERMSIG(status)
    };
    let mut by_route = BTreeMap::new();
    if let (Some(b), Some(addr)) = (before, a.metrics.as_deref()) {
        for (k, v) in scrape(addr)? {
            let d = v.saturating_sub(b.get(&k).copied().unwrap_or(0));
            if d > 0 {
                by_route.insert(k, d);
            }
        }
    }
    let proxy_after = a.proxy_stats.as_ref().and_then(proxy_bytes);
    let delta = |f: fn((u64, u64)) -> u64| match (proxy_before, proxy_after) {
        (Some(b), Some(x)) => Some(f(x) - f(b)),
        _ => None,
    };
    let tv = |t: libc::timeval| t.tv_sec as f64 + t.tv_usec as f64 / 1e6;
    let out = Out {
        label: a.label,
        exit,
        killed,
        wall_s,
        cli_peak_rss_mb: maxrss_mb(&usage),
        cli_cpu_s: tv(usage.ru_utime) + tv(usage.ru_stime),
        server_rss_before_mb: rss_before,
        server_peak_rss_mb: a
            .server_pid
            .filter(|_| reset)
            .and_then(|p| proc_mem_mb(p, "VmHWM")),
        server_cpu_s: match (cpu_before, a.server_pid.and_then(proc_cpu_s)) {
            (Some(b), Some(x)) => Some(x - b),
            _ => None,
        },
        requests: by_route.values().sum(),
        by_route,
        proxy_down_bytes: delta(|p| p.1),
        proxy_up_bytes: delta(|p| p.0),
    };
    println!("{}", serde_json::to_string(&out)?);
    Ok(())
}
