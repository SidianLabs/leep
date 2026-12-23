//! `leep-server index-squash-holds` (ADR 0129): give every stored squash
//! its `squash-held-v1` entries, then let merges read them, and its
//! `squash-looks-v1` row where it can (ADR 0138). `--undo` takes
//! the marker away; the rows stay, unread.
//!
//! Exit codes: 0 done; 2 could not run. Entries written stay, unread
//! without the marker; looks rows written stay and are used. A failure in
//! the looks part comes after the marker is set, when every entry is
//! written, so merges are right; the squashes it did not reach only stay
//! without a looks row. After 2: run it again.

use clap::Args;
use leep_core::outln;
use leep_derive::Repo;

use crate::repair::{open, EXIT_COULD_NOT_RUN};

#[derive(Args)]
pub struct IndexSquashHoldsArgs {
    /// Go back: merges stop reading `squash-held-v1` rows.
    #[arg(long)]
    undo: bool,
}

pub async fn run_index_squash_holds(meta: &str, blobs: &str, args: IndexSquashHoldsArgs) -> i32 {
    let run = async {
        let repo = open(meta, blobs).await?;
        run(&repo, args.undo).await
    };
    match run.await {
        Ok(()) => 0,
        Err(e) => {
            eprintln!("error: {e:#}");
            EXIT_COULD_NOT_RUN
        }
    }
}

async fn run(repo: &Repo, undo: bool) -> anyhow::Result<()> {
    if undo {
        repo.unmark_squash_held().await?;
        outln!("index-squash-holds: undone; merges read no squash-held-v1 row");
        return Ok(());
    }
    let (squashes, held) = repo.index_squash_holds().await?;
    outln!(
        "index-squash-holds: complete; {squashes} squash(es), {held} held id(s); merges find \
         squashes from either side"
    );
    let b = repo.index_squash_looks().await?;
    outln!(
        "index-squash-holds: {} squash-looks-v1 row(s) written, {} removed (their squash is \
         gone); {} squash(es) hold a changeset that is swept and in no inner squash's looks \
         row, and stay without one; {} squash-of-v1 row(s) do not decode (verify reports them)",
        b.written,
        b.removed,
        b.held_swept,
        b.undecodable
    );
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use leep_core::memory::{MemoryBlobStore, MemoryMetaStore};
    use std::sync::Arc;

    #[tokio::test]
    async fn marks_and_undoes() {
        let repo = Repo::new(
            Arc::new(MemoryBlobStore::new()),
            Arc::new(MemoryMetaStore::new()),
        );
        assert!(!repo.squash_held_complete().await.unwrap());
        run(&repo, false).await.unwrap();
        assert!(repo.squash_held_complete().await.unwrap());
        run(&repo, true).await.unwrap();
        assert!(!repo.squash_held_complete().await.unwrap());
    }
}
