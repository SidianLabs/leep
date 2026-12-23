//! Scale tests driven with the real `leep` and `leep-server` binaries: a
//! large synthetic tree for full-checkout timings, a TCP proxy that adds
//! latency, a measuring wrapper (wall time, peak memory, requests), and many
//! agents landing on their own branches. See "Full checkout at 100,000
//! files" and "Agents on separate branches" in docs/PERFORMANCE.md;
//! `scripts/scale-checkout.sh` and `scripts/scale-branches.sh` run them.

// The tool drives processes with wait4, getrusage and signals, and reads
// /proc where it can: Linux and macOS only.
#[cfg(unix)]
mod app;

#[cfg(unix)]
fn main() -> anyhow::Result<()> {
    app::main()
}

#[cfg(not(unix))]
fn main() {
    eprintln!("leep-scale runs on Linux and macOS only");
    std::process::exit(2);
}
