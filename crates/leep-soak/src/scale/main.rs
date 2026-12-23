//! Scale tests driven with the real `leep` and `leep-server` binaries: a
//! large synthetic tree for full-checkout timings, a TCP proxy that adds
//! latency, a measuring wrapper (wall time, peak memory, requests), and many
//! agents landing on their own branches. See "Full checkout at 100,000
//! files" and "Agents on separate branches" in docs/PERFORMANCE.md;
//! `scripts/scale-checkout.sh` and `scripts/scale-branches.sh` run them.

mod branches;
mod measure;
mod proxy;
mod tree;

use anyhow::Result;
use clap::{Parser, Subcommand};

#[derive(Parser)]
#[command(about = "Scale tests with the real leep binaries")]
struct Args {
    #[command(subcommand)]
    cmd: Cmd,
}

#[derive(Subcommand)]
enum Cmd {
    /// Write a deterministic synthetic repository tree.
    Tree(tree::Args),
    /// Forward TCP to a server, delaying every chunk each way.
    Proxy(proxy::Args),
    /// Run one command; print wall time, peak memory and requests as JSON.
    Measure(measure::Args),
    /// Many real `leep` agents committing and landing, each on its branch.
    Branches(branches::Args),
}

fn main() -> Result<()> {
    match Args::parse().cmd {
        Cmd::Tree(a) => tree::run(a),
        Cmd::Proxy(a) => proxy::run(a),
        Cmd::Measure(a) => measure::run(a),
        Cmd::Branches(a) => branches::run(a),
    }
}

/// xorshift64*: deterministic, dependency free; quality is not a concern.
pub(crate) struct Rng(u64);

impl Rng {
    pub(crate) fn new(seed: u64) -> Self {
        Rng(seed.wrapping_mul(0x9E37_79B9_7F4A_7C15) | 1)
    }
    pub(crate) fn next(&mut self) -> u64 {
        let mut x = self.0;
        x ^= x >> 12;
        x ^= x << 25;
        x ^= x >> 27;
        self.0 = x;
        x.wrapping_mul(0x2545_F491_4F6C_DD1D)
    }
    pub(crate) fn below(&mut self, n: u64) -> u64 {
        self.next() % n.max(1)
    }
    /// Uniform in [0, 1).
    pub(crate) fn unit(&mut self) -> f64 {
        (self.next() >> 11) as f64 / (1u64 << 53) as f64
    }
    /// Standard normal (Box-Muller).
    pub(crate) fn normal(&mut self) -> f64 {
        let u1 = self.unit().max(1e-12);
        let u2 = self.unit();
        (-2.0 * u1.ln()).sqrt() * (std::f64::consts::TAU * u2).cos()
    }
}

/// Nearest-rank percentile of sorted values.
pub(crate) fn pct(sorted: &[f64], p: f64) -> f64 {
    if sorted.is_empty() {
        return f64::NAN;
    }
    let i = ((p / 100.0) * sorted.len() as f64).ceil() as usize;
    sorted[i.clamp(1, sorted.len()) - 1]
}
