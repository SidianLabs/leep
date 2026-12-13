//! `leep cache`: the size of the machine-wide blob cache, and pruning it.
//! Needs no working copy and no server.

use std::time::Duration;

use clap::{Args, Subcommand};
use leep_core::outln;

use super::print_json;
use crate::cache::Cache;
use crate::cache_gc::{self, human_bytes, parse_size, PruneOptions};
use crate::cli::parse_secs;
use crate::error::Result;
use crate::fmt::plural;

#[derive(Subcommand, Debug)]
pub enum CacheCmd {
    /// Where the cache is, its size, and the working copies it serves.
    Status,
    /// Remove objects no working copy needs (by default those unused for 14 days).
    Prune(PruneArgs),
}

#[derive(Args, Debug)]
pub struct PruneArgs {
    /// Remove objects no known working copy has checked out that were last
    /// used at least this long ago: seconds, or a number with s, m, h or d.
    #[arg(long, value_name = "AGE", default_value = "14d", value_parser = parse_secs)]
    pub older_than: u64,
    /// Then, while the cache is larger than SIZE (500M, 10G), remove the
    /// least recently used objects no working copy needs, whatever their age.
    #[arg(long, value_name = "SIZE", value_parser = parse_size)]
    pub max_size: Option<u64>,
    /// Remove every object, even ones working copies have checked out
    /// (their files stay; commands download what they need again).
    #[arg(long, conflicts_with_all = ["older_than", "max_size"])]
    pub all: bool,
    /// Say what would be removed, and remove nothing.
    #[arg(long)]
    pub dry_run: bool,
    /// How long to wait for other leep commands using the cache to finish.
    #[arg(long, value_name = "SECS", default_value = "60s", value_parser = parse_secs)]
    pub wait: u64,
}

pub fn run(cmd: &CacheCmd, cache: &Cache, json: bool) -> Result<i32> {
    match cmd {
        CacheCmd::Status => status(cache, json),
        CacheCmd::Prune(a) => prune(cache, a, json),
    }
}

fn status(cache: &Cache, json: bool) -> Result<i32> {
    let s = cache_gc::status(cache)?;
    if json {
        print_json(&s)?;
        return Ok(0);
    }
    outln!("Cache: {}", s.dir.display());
    outln!(
        "Size: {} in {} and {}",
        human_bytes(s.bytes),
        plural(s.blobs, "blob"),
        plural(s.changesets, "changeset")
    );
    if s.temporary > 0 {
        outln!("Temporary files: {}", s.temporary);
    }
    let present = s
        .working_copies
        .iter()
        .filter(|w| w.status == "present")
        .count();
    outln!(
        "Working copies: {} known, {} present; they need {} ({})",
        s.working_copies.len(),
        present,
        plural(s.needed, "object"),
        human_bytes(s.needed_bytes)
    );
    for w in &s.working_copies {
        match w.files {
            Some(n) => outln!("  {}  {}", w.root.display(), plural(n, "file")),
            None => outln!("  {}  ({})", w.root.display(), w.status),
        }
    }
    Ok(0)
}

fn prune(cache: &Cache, a: &PruneArgs, json: bool) -> Result<i32> {
    let opts = PruneOptions {
        older_than: Duration::from_secs(a.older_than),
        max_size: a.max_size,
        all: a.all,
        dry_run: a.dry_run,
        wait: Duration::from_secs(a.wait),
    };
    let r = cache_gc::prune(cache, &opts)?;
    if json {
        print_json(&r)?;
        return Ok(0);
    }
    let verb = if r.dry_run { "Would remove" } else { "Removed" };
    outln!(
        "{verb} {} ({}); {} ({}) left, {} of them needed by working copies.",
        plural(r.removed, "object"),
        human_bytes(r.removed_bytes),
        plural(r.remaining, "object"),
        human_bytes(r.remaining_bytes),
        r.needed
    );
    if r.failed > 0 {
        outln!("Could not remove {}.", plural(r.failed, "object"));
    }
    if r.forgotten > 0 {
        let verb = if r.dry_run { "Would forget" } else { "Forgot" };
        let copies = if r.forgotten == 1 {
            "working copy that no longer exists"
        } else {
            "working copies that no longer exist"
        };
        outln!("{verb} {} {copies}.", r.forgotten);
    }
    for p in &r.unreadable {
        outln!(
            "Could not read the state of {}; its objects were not protected.",
            p.display()
        );
    }
    if r.over_max_size {
        outln!(
            "Still above --max-size: the rest is needed by working copies (--all removes it too)."
        );
    }
    Ok(0)
}
