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

use crate::repair::{open_meta_only, EXIT_COULD_NOT_RUN};

#[derive(Args)]
pub struct IndexSquashHoldsArgs {
    /// Go back: merges stop reading `squash-held-v1` rows.
    #[arg(long)]
    undo: bool,
}

pub async fn run_index_squash_holds(meta: &str, args: IndexSquashHoldsArgs) -> i32 {
    let run = async {
        let repo = open_meta_only(meta, "index-squash-holds").await?;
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
    use bytes::Bytes;
    use leep_core::memory::{MemoryBlobStore, MemoryMetaStore};
    use leep_core::squash_of::SQUASH_LOOKS_KIND;
    use leep_core::{Changeset, ChangesetId, FileChange, FileKind, MetaStore, RepoPath};
    use std::collections::BTreeMap;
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

    async fn commit(r: &Repo, parents: &[ChangesetId], text: &str, t: i64) -> Changeset {
        let content = r
            .blobs()
            .put(Bytes::copy_from_slice(text.as_bytes()))
            .await
            .unwrap();
        let mut changes = BTreeMap::new();
        changes.insert(
            RepoPath::new("f.txt").unwrap(),
            FileChange::Modify {
                content,
                kind: FileKind::Regular,
                size: text.len() as u64,
            },
        );
        Changeset {
            parents: parents.to_vec(),
            author: "t".into(),
            timestamp: t,
            message: format!("m{t}"),
            changes,
            extra: BTreeMap::new(),
        }
    }

    /// Squashes stored before are indexed, looks rows and all, from the
    /// metadata store alone: the blob store refuses every call, as
    /// `open_meta_only` opens it.
    #[tokio::test]
    async fn indexes_stored_squashes_reading_no_blob() {
        let meta: Arc<dyn MetaStore> = Arc::new(MemoryMetaStore::new());
        let full = Repo::new(Arc::new(MemoryBlobStore::new()), meta.clone());
        let base = full
            .create_changeset(commit(&full, &[], "a\n", 1).await)
            .await
            .unwrap();
        let one = full
            .create_changeset(commit(&full, &[base], "b\n", 2).await)
            .await
            .unwrap();
        let tip = full
            .create_changeset(commit(&full, &[one], "c\n", 3).await)
            .await
            .unwrap();
        let (squash, _) = full
            .create_squash(commit(&full, &[base], "c\n", 4).await, tip, None)
            .await
            .unwrap();
        // As an older server leaves it: no looks row, so one is made from
        // the held changesets.
        meta.delete_derived_keys(&[SQUASH_LOOKS_KIND], &[squash.0])
            .await
            .unwrap();

        let repo = Repo::new(crate::repair::no_blobs("index-squash-holds"), meta);
        assert_eq!(repo.index_squash_holds().await.unwrap(), (1, 2));
        let looks = repo.index_squash_looks().await.unwrap();
        assert_eq!((looks.written, looks.held_swept, looks.removed), (1, 0, 0));
        run(&repo, false).await.unwrap();
        assert!(repo.squash_held_complete().await.unwrap());
        // Had it asked for one, it would say that this is a bug, and not
        // send the operator to a setting the command never opens.
        let e = repo.blobs().get(&squash.0).await.unwrap_err().to_string();
        assert!(
            e.contains("index-squash-holds reads only the metadata store"),
            "{e}"
        );
        assert!(
            e.contains("this is a bug in leep-server, please report it"),
            "{e}"
        );
        assert!(e.contains("marked nothing complete"), "{e}");
        assert!(!e.contains("--blobs"), "{e}");
    }
}
