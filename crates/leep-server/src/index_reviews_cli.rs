//! `leep-server index-reviews` (ADR 0128): give every stored review its
//! index row, then let decisions trust the index. `--undo` goes back to what
//! older servers can share.
//!
//! Exit codes: 0 done, 1 the index cannot be trusted yet (the store works as
//! before), 2 could not run.

use std::sync::atomic::Ordering;

use clap::Args;
use leep_core::outln;
use leep_core::review::REVIEW_KIND;
use leep_core::review_index::MAX_ORPHANS;
use leep_core::store::WriteGuard;
use leep_derive::{FillReport, Repo};
use leep_meta::features::{add_store_feature, remove_store_feature, REVIEW_BY_CHANGESET};
use leep_meta::SchemaMode;

use crate::repair::{open, EXIT_COULD_NOT_RUN};

const EXIT_DONE: i32 = 0;
const EXIT_NOT_TRUSTED: i32 = 1;

#[derive(Args)]
pub struct IndexReviewsArgs {
    /// Go back: decisions stop using the index, and older servers may start
    /// on the store and post reviews again.
    #[arg(long, conflicts_with = "old_servers_stopped")]
    undo: bool,
    /// Acknowledge that no older server runs against this store any more.
    /// Needed only where the database cannot refuse their reviews itself;
    /// Postgres and SQLite can.
    #[arg(long)]
    old_servers_stopped: bool,
}

pub async fn run_index_reviews(meta: &str, blobs: &str, args: IndexReviewsArgs) -> i32 {
    match inner(meta, blobs, args).await {
        Ok(code) => code,
        Err(e) => {
            eprintln!("error: {e:#}");
            EXIT_COULD_NOT_RUN
        }
    }
}

async fn inner(meta: &str, blobs: &str, args: IndexReviewsArgs) -> anyhow::Result<i32> {
    let repo = open(meta, blobs).await?;
    let mode = if crate::NO_MIGRATE.load(Ordering::Relaxed) {
        SchemaMode::RequireCurrent
    } else {
        SchemaMode::Migrate
    };
    if args.undo {
        // The marker first: nothing may trust the rows once an older server
        // can write a review without one.
        repo.unmark_review_index().await?;
        repo.meta().set_write_guard(REVIEW_KIND, false).await?;
        remove_store_feature(meta, mode, REVIEW_BY_CHANGESET).await?;
        outln!(
            "index-reviews: undone; older servers may use this store again, and decisions look \
             every reviewer up"
        );
        return Ok(EXIT_DONE);
    }
    add_store_feature(meta, mode, REVIEW_BY_CHANGESET).await?;
    index(&repo, args.old_servers_stopped).await
}

/// Everything after the store feature.
async fn index(repo: &Repo, old_servers_stopped: bool) -> anyhow::Result<i32> {
    let guard = repo.meta().set_write_guard(REVIEW_KIND, true).await?;
    if guard != WriteGuard::Set && !old_servers_stopped {
        eprintln!(
            "index-reviews: this database cannot refuse a review that an older server stores \
             without its index row, and a rejection would be missed. Stop every older server, \
             then run this again with --old-servers-stopped (or --undo it)"
        );
        return Ok(EXIT_NOT_TRUSTED);
    }
    let report = repo
        .fill_review_index(&|left| eprintln!("index-reviews: {left} review(s) left to match"))
        .await?;
    // Asked again, not remembered: a store handle that does not pass the
    // guard on must not end in success.
    if guard == WriteGuard::Set && repo.meta().write_guard(REVIEW_KIND).await? != WriteGuard::Set {
        anyhow::bail!("the guard against older servers was removed meanwhile; run this again");
    }
    print_fill(&report);
    if report.orphans.len() > MAX_ORPHANS {
        eprintln!(
            "index-reviews: {} reviews are of changesets that are not stored, and at most \
             {MAX_ORPHANS} can be kept apart, so decisions go on looking every reviewer up. \
             Restore those changesets and run this again, or --undo it to let older servers in",
            report.orphans.len()
        );
        return Ok(EXIT_NOT_TRUSTED);
    }
    repo.mark_review_index_complete(report.orphans).await?;
    outln!("index-reviews: complete; decisions read only the reviews that exist");
    Ok(EXIT_DONE)
}

fn print_fill(r: &FillReport) {
    outln!(
        "index-reviews: {} review(s), {} row(s) added, {} replaced",
        r.reviews,
        r.written,
        r.replaced
    );
    for key in &r.undecodable {
        outln!("  skipped {REVIEW_KIND} {key}: it does not decode, and counts for nobody");
    }
    for o in &r.orphans {
        outln!(
            "  {REVIEW_KIND} {} by {} is of a changeset that is not stored",
            o.review_key,
            o.reviewer
        );
    }
}
