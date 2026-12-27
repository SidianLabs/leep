//! The answer to `POST /v1/blobs/batch` (ADR 0111), with its blobs as zstd
//! frames when the client asked for them (ADR 0148).

use std::sync::{Arc, OnceLock};

use bytes::Bytes;
use leep_core::blob_batch::{pack, Encoder};
use leep_core::{Error, Hash, Result};
use leep_derive::Repo;
use tokio::sync::Semaphore;

/// Batches being compressed at once, across all requests: half the cores,
/// so a crowd of clones cannot take the whole machine. A batch that finds
/// none free goes raw, which costs bytes, never a wait or a refusal.
pub(crate) fn packers() -> &'static Arc<Semaphore> {
    static P: OnceLock<Arc<Semaphore>> = OnceLock::new();
    P.get_or_init(|| {
        let cores = std::thread::available_parallelism().map_or(2, |n| n.get());
        Arc::new(Semaphore::new((cores / 2).max(1)))
    })
}

/// The framed answer for `hashes` (distinct), stopping before the blob that
/// would take the blob bytes past `budget`, unless it is the first blob.
/// The budget counts raw bytes, compressed or not, so what the server holds
/// per request is bounded as before. With `packers`, the answer is version
/// 2 and each read of [`leep_core::store::GET_IN_FLIGHT`] blobs is packed
/// off the async workers under one permit, if one is free.
pub(crate) async fn answer(
    repo: &Repo,
    hashes: &[Hash],
    budget: u64,
    packers: Option<&Arc<Semaphore>>,
) -> Result<Vec<u8>> {
    let mut out = match packers {
        Some(_) => Encoder::with_zstd(),
        None => Encoder::new(),
    };
    let mut spent = 0u64;
    let mut any_blob = false;
    for chunk in hashes.chunks(leep_core::store::GET_IN_FLIGHT) {
        let found = repo.read_contents(chunk).await?;
        let mut records: Vec<(&Hash, Option<Bytes>)> = Vec::with_capacity(chunk.len());
        let mut full = false;
        for (h, data) in chunk.iter().zip(found) {
            if let Some(d) = &data {
                let size = d.len() as u64;
                if any_blob && spent.saturating_add(size) > budget {
                    full = true;
                    break;
                }
                spent += size;
                any_blob = true;
            }
            records.push((h, data));
        }
        let permit = packers.and_then(|p| p.clone().try_acquire_owned().ok());
        let frames = match permit {
            Some(permit) => {
                let blobs: Vec<Bytes> = records
                    .iter()
                    .map(|(_, d)| d.clone().unwrap_or_default())
                    .collect();
                tokio::task::spawn_blocking(move || {
                    let _permit = permit;
                    blobs.iter().map(|b| pack(b)).collect::<Vec<_>>()
                })
                .await
                .map_err(|e| Error::Other(format!("packing a blob batch: {e}")))?
            }
            None => vec![None; records.len()],
        };
        for ((h, data), frame) in records.iter().zip(frames) {
            match (data, frame) {
                (None, _) => out.missing(h),
                (Some(d), Some(f)) => out.zstd(h, d.len() as u64, &f),
                (Some(d), None) => out.blob(h, d),
            }
        }
        if full || spent >= budget {
            break;
        }
    }
    Ok(out.finish())
}

#[cfg(test)]
mod tests {
    use super::*;
    use leep_core::blob_batch::{decode, Entry, VERSION, VERSION_ZSTD};
    use leep_core::memory::{MemoryBlobStore, MemoryMetaStore};

    fn text(n: usize) -> Vec<u8> {
        b"let x = compress(me);\n"
            .iter()
            .copied()
            .cycle()
            .take(n)
            .collect()
    }

    async fn repo_with(blobs: &[Vec<u8>]) -> (Repo, Vec<Hash>) {
        let repo = Repo::new(
            Arc::new(MemoryBlobStore::new()),
            Arc::new(MemoryMetaStore::new()),
        );
        let mut hashes = Vec::new();
        for b in blobs {
            hashes.push(Hash::of_blob(b));
            repo.put_blob(Bytes::from(b.clone())).await.unwrap();
        }
        (repo, hashes)
    }

    #[tokio::test]
    async fn packs_what_shrinks_and_sends_the_rest_raw() {
        let big = text(20_000);
        let (repo, mut hashes) = repo_with(&[big.clone(), b"tiny".to_vec(), Vec::new()]).await;
        hashes.push(Hash::of_blob(b"absent"));
        let free = Arc::new(Semaphore::new(1));
        let bytes = answer(&repo, &hashes, 1 << 20, Some(&free)).await.unwrap();
        assert_eq!(bytes[0], VERSION_ZSTD);
        assert!(bytes.len() < 2_000, "{}", bytes.len());
        let got = decode(&bytes).unwrap();
        assert!(matches!(got[0], Entry::Zstd(h, 20_000, _) if h == hashes[0]));
        assert_eq!(got[1], Entry::Blob(hashes[1], b"tiny"));
        assert_eq!(got[2], Entry::Blob(hashes[2], b""));
        assert_eq!(got[3], Entry::Missing(hashes[3]));
        assert_eq!(free.available_permits(), 1, "the permit is given back");
        // Not asked: version 1, every blob raw, as before.
        let plain = answer(&repo, &hashes, 1 << 20, None).await.unwrap();
        assert_eq!(plain[0], VERSION);
        assert!(matches!(decode(&plain).unwrap()[0], Entry::Blob(_, d) if d == big));
    }

    #[tokio::test]
    async fn with_no_packer_free_the_answer_goes_raw() {
        let big = text(20_000);
        let (repo, hashes) = repo_with(std::slice::from_ref(&big)).await;
        let none = Arc::new(Semaphore::new(0));
        let bytes = answer(&repo, &hashes, 1 << 20, Some(&none)).await.unwrap();
        assert_eq!(bytes[0], VERSION_ZSTD);
        assert_eq!(decode(&bytes).unwrap(), [Entry::Blob(hashes[0], &big[..])]);
    }

    #[tokio::test]
    async fn the_budget_counts_raw_bytes() {
        let blobs: Vec<Vec<u8>> = (0..3)
            .map(|i| {
                let mut t = text(10_000);
                t[0] = b'0' + i;
                t
            })
            .collect();
        let (repo, hashes) = repo_with(&blobs).await;
        let free = Arc::new(Semaphore::new(1));
        // Two 10,000-byte blobs fit 25,000 raw bytes, though all three
        // would fit packed.
        let bytes = answer(&repo, &hashes, 25_000, Some(&free)).await.unwrap();
        let got = decode(&bytes).unwrap();
        assert_eq!(got.len(), 2);
        assert!(got.iter().all(|e| matches!(e, Entry::Zstd(..))));
    }
}
