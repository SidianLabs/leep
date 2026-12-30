//! Recomputing derived rows: the part verification and repair share.

use bytes::Bytes;
use leep_core::{Changeset, ChangesetId, Error, Hash, MetaStore, Result};

use crate::derived::{
    self, DerivedKind, Generation, HistoryTree, LastMerge, LogFilterIndex, RootTree, Skiplist,
};
use crate::git_map::{GitCommit, GIT_BLOB_KIND, GIT_COMMIT_KIND, GIT_TREE_KIND};
use crate::search::trigram::BlobRow;
use crate::Repo;

/// Rows fetched per listing call.
pub(crate) const PAGE: usize = 500;

async fn recompute_with<K: DerivedKind>(
    repo: &Repo,
    id: ChangesetId,
    cs: &Changeset,
) -> Result<Bytes> {
    // The parents' rows are the stored ones (or the verifier's substitutes for
    // damaged ones): the same inputs derivation uses.
    let mut parents = Vec::with_capacity(cs.parents.len());
    for p in &cs.parents {
        parents.push(derived::derive::<K>(repo, *p).await?);
    }
    K::derive(repo, id, cs, &parents).await
}

/// The row `kind` holds for `id`, computed by the code that derives it.
pub(crate) async fn recompute(
    kind: &str,
    repo: &Repo,
    id: ChangesetId,
    cs: &Changeset,
) -> Result<Bytes> {
    if kind == Generation::NAME {
        recompute_with::<Generation>(repo, id, cs).await
    } else if kind == Skiplist::NAME {
        recompute_with::<Skiplist>(repo, id, cs).await
    } else if kind == LastMerge::NAME {
        recompute_with::<LastMerge>(repo, id, cs).await
    } else if kind == RootTree::NAME {
        recompute_with::<RootTree>(repo, id, cs).await
    } else if kind == HistoryTree::NAME {
        recompute_with::<HistoryTree>(repo, id, cs).await
    } else if kind == LogFilterIndex::NAME {
        recompute_with::<LogFilterIndex>(repo, id, cs).await
    } else if kind == GitCommit::NAME {
        recompute_with::<GitCommit>(repo, id, cs).await
    } else {
        Err(Error::Other(format!("{kind} is not a per-changeset kind")))
    }
}

/// Make `value`, the `kind` row just recomputed for `id`, what later kinds
/// and changesets read of it through `repo`'s ancestry cache. [`prepare`]'s
/// batched reads fill that cache with the stored rows before the window's
/// changesets are recomputed, so a damaged generation or root tree would
/// otherwise reach the skiplists, last merges and history built on it.
pub(crate) fn remember_recomputed(repo: &Repo, kind: &str, id: ChangesetId, value: &[u8]) {
    if kind == Generation::NAME {
        if let Ok(g) = derived::decode_u64(value) {
            repo.remember_generation(id, g);
        }
    } else if kind == RootTree::NAME {
        if let Ok(root) = derived::decode_hash(value) {
            repo.replace_root(id, root);
        }
    }
}

/// Read ahead what recomputing `kinds` for `window` (oldest first) needs:
/// the kinds' own [`DerivedKind::prepare`], unless one of them is
/// `last_merge-v1`, which those would store ahead of its recomputation (and
/// its report); then only the parents, generations and root trees.
pub(crate) async fn prepare(kinds: &[&str], repo: &Repo, window: &[(ChangesetId, &Changeset)]) {
    if kinds.contains(&LastMerge::NAME) {
        let mut ids: Vec<ChangesetId> = Vec::with_capacity(window.len() * 2);
        for (id, cs) in window {
            repo.remember_parents(*id, cs.parents.as_slice().into());
            ids.push(*id);
            ids.extend(cs.parents.first());
        }
        ids.sort();
        ids.dedup();
        repo.prefetch_generations(&ids).await;
        repo.prefetch_root_trees(&ids).await;
        return;
    }
    for kind in kinds {
        if *kind == HistoryTree::NAME {
            HistoryTree::prepare(repo, window).await
        } else if *kind == LogFilterIndex::NAME {
            LogFilterIndex::prepare(repo, window).await
        }
    }
}

/// Derive `kind` for `id` and its ancestors where missing, as a query would.
pub(crate) async fn derive_kind(kind: &str, repo: &Repo, id: ChangesetId) -> Result<Bytes> {
    if kind == Generation::NAME {
        derived::derive::<Generation>(repo, id).await
    } else if kind == Skiplist::NAME {
        derived::derive::<Skiplist>(repo, id).await
    } else if kind == LastMerge::NAME {
        derived::derive::<LastMerge>(repo, id).await
    } else if kind == RootTree::NAME {
        derived::derive::<RootTree>(repo, id).await
    } else if kind == HistoryTree::NAME {
        derived::derive::<HistoryTree>(repo, id).await
    } else if kind == LogFilterIndex::NAME {
        derived::derive::<LogFilterIndex>(repo, id).await
    } else if kind == GitCommit::NAME {
        derived::derive::<GitCommit>(repo, id).await
    } else {
        Err(Error::Other(format!("{kind} is not a per-changeset kind")))
    }
}

/// The row a blob's bytes should have.
pub(crate) fn expected_blob_row(data: &[u8]) -> Bytes {
    Bytes::from(BlobRow::of(data).encode())
}

fn to_hex(b: &[u8]) -> String {
    b.iter().map(|x| format!("{x:02x}")).collect()
}

fn hex_prefix(b: &[u8]) -> String {
    let n = b.len().min(16);
    let mut s = to_hex(&b[..n]);
    if b.len() > n {
        s.push_str("...");
    }
    s
}

fn u64_of(b: &[u8]) -> Option<u64> {
    <[u8; 8]>::try_from(b).ok().map(u64::from_be_bytes)
}

fn shape(b: &[u8]) -> String {
    format!("{} bytes ({})", b.len(), hex_prefix(b))
}

/// Say how a stored row differs from the recomputed one, for a person.
pub(crate) fn describe(kind: &str, stored: &[u8], expected: &[u8]) -> String {
    if kind == Generation::NAME || kind == LastMerge::NAME {
        match (u64_of(stored), u64_of(expected)) {
            (Some(s), Some(e)) => format!("stored {s}, recomputed {e}"),
            _ => format!("stored {}, recomputed {}", shape(stored), shape(expected)),
        }
    } else if kind == RootTree::NAME || kind == HistoryTree::NAME {
        if stored.len() == 32 && expected.len() == 32 {
            format!("stored {}, recomputed {}", to_hex(stored), to_hex(expected))
        } else {
            format!("stored {}, recomputed {}", shape(stored), shape(expected))
        }
    } else if [GIT_COMMIT_KIND, GIT_TREE_KIND, GIT_BLOB_KIND].contains(&kind) {
        format!("stored {}, recomputed {}", to_hex(stored), to_hex(expected))
    } else if kind == Skiplist::NAME {
        match (Skiplist::decode(stored), Skiplist::decode(expected)) {
            (Ok(s), Ok(e)) => {
                let at = (0..s.len().max(e.len())).find(|&i| s.get(i) != e.get(i));
                match at {
                    Some(i) => format!(
                        "entry {i} differs: stored {}, recomputed {}",
                        s.get(i).map_or("none".into(), |x| format!(
                            "{} at generation {}",
                            x.id, x.generation
                        )),
                        e.get(i).map_or("none".into(), |x| format!(
                            "{} at generation {}",
                            x.id, x.generation
                        )),
                    ),
                    None => "entries are equal".into(),
                }
            }
            _ => format!("stored {}, recomputed {}", shape(stored), shape(expected)),
        }
    } else {
        format!("stored {}, recomputed {}", shape(stored), shape(expected))
    }
}

/// Which rows of a kind a scan visits: all of them, or a sample taken from
/// evenly spaced places in key order. Keys are hashes, so the places are
/// unbiased, and the same sample is taken every time. Made with
/// [`RowScan::of`], it also visits the keys only a live derived segment
/// holds (their rows retired, ADR 0104 to 0106), in the same key order:
/// listings stay rows, so a scan of rows alone would skip them.
pub(crate) struct RowScan {
    kind: &'static str,
    /// Keys live derived segments hold a value of `kind` for, ascending.
    sealed: Vec<Hash>,
    full: bool,
    windows: usize,
    per_window: usize,
    window: usize,
    taken: usize,
    cursor: Option<Hash>,
    done: bool,
}

const WINDOWS: usize = 8;

impl RowScan {
    pub fn new(kind: &'static str, full: bool, sample: usize) -> Self {
        RowScan {
            kind,
            sealed: Vec::new(),
            full,
            windows: WINDOWS,
            per_window: sample.div_ceil(WINDOWS).max(1),
            window: 0,
            taken: 0,
            cursor: None,
            done: sample == 0 && !full,
        }
    }

    /// [`RowScan::new`], visiting the keys live segments hold too (read
    /// through `repo`'s view, which a row still wins over).
    pub async fn of(repo: &Repo, kind: &'static str, full: bool, sample: usize) -> Result<Self> {
        let mut scan = RowScan::new(kind, full, sample);
        if let Some((family, col)) = crate::derived_segments::codec::kind_column(kind) {
            repo.segments().refresh(&**repo.row_meta()).await?;
            let mut keys: Vec<Hash> = repo
                .segments()
                .family(family)
                .keys_with(col)
                .into_iter()
                .collect();
            keys.sort_unstable();
            scan.sealed = keys;
        }
        Ok(scan)
    }

    /// `page` (rows after the cursor, at most `limit`) with the sealed keys
    /// up to its last key (or to the end, for a short page) that it lacks,
    /// their values read through `meta`, in key order and cut to `limit`;
    /// and the last sealed key looked at, so a page whose sealed keys all
    /// read as missing (a segment unreadable, or left out since the scan
    /// began) moves the cursor past them instead of ending the scan.
    async fn with_sealed(
        &self,
        meta: &dyn MetaStore,
        page: Vec<(Hash, Bytes)>,
        limit: usize,
    ) -> Result<(Vec<(Hash, Bytes)>, Option<Hash>)> {
        let upper = (page.len() >= limit)
            .then(|| page.last().map(|(k, _)| *k))
            .flatten();
        let start = self.sealed.partition_point(|k| Some(*k) <= self.cursor);
        let have: std::collections::HashSet<Hash> = page.iter().map(|(k, _)| *k).collect();
        let extra: Vec<Hash> = self.sealed[start..]
            .iter()
            .take_while(|k| upper.is_none_or(|u| **k <= u))
            .filter(|k| !have.contains(k))
            .take(limit)
            .copied()
            .collect();
        let Some(&looked) = extra.last() else {
            return Ok((page, None));
        };
        let values = meta.get_derived_many(self.kind, &extra).await?;
        let mut all = page;
        all.extend(
            extra
                .into_iter()
                .zip(values)
                .filter_map(|(k, v)| Some((k, v?))),
        );
        all.sort_unstable_by_key(|(k, _)| *k);
        all.truncate(limit);
        Ok((all, Some(looked)))
    }

    fn window_start(&self) -> Option<Hash> {
        (self.window > 0).then(|| {
            let mut h = [0u8; 32];
            h[0] = (self.window * 256 / self.windows) as u8;
            Hash(h)
        })
    }

    /// The next page of rows, or `None` when the scan is over.
    pub async fn next(&mut self, meta: &dyn MetaStore) -> Result<Option<Vec<(Hash, Bytes)>>> {
        loop {
            if self.done {
                return Ok(None);
            }
            let limit = if self.full {
                PAGE
            } else {
                PAGE.min(self.per_window - self.taken)
            };
            let mut page = meta.list_derived(self.kind, self.cursor, limit).await?;
            let mut looked = None;
            if !self.sealed.is_empty() {
                (page, looked) = self.with_sealed(meta, page, limit).await?;
            }
            if page.is_empty() {
                match looked {
                    // Sealed keys were left, all read as missing: go on
                    // after them.
                    Some(k) => self.cursor = Some(k),
                    None => self.advance_window(),
                }
                continue;
            }
            self.cursor = page.last().map(|(k, _)| *k);
            if !self.full {
                self.taken += page.len();
                if self.taken >= self.per_window {
                    self.advance_window();
                }
            }
            return Ok(Some(page));
        }
    }

    fn advance_window(&mut self) {
        if self.full {
            self.done = true;
            return;
        }
        self.window += 1;
        self.taken = 0;
        if self.window >= self.windows {
            self.done = true;
            return;
        }
        // Never go backwards: windows over a sparse kind would overlap.
        // `after` is exclusive, so a start key itself is skipped; harmless
        // for a sample, and a hash is never all zeros but its first byte.
        let start = self.window_start();
        if start > self.cursor {
            self.cursor = start;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use leep_core::memory::MemoryMetaStore;

    async fn store(n: u32) -> MemoryMetaStore {
        let m = MemoryMetaStore::new();
        for i in 0..n {
            let key = Hash::of_blob(&i.to_be_bytes());
            m.put_derived("k", &key, Bytes::from(i.to_be_bytes().to_vec()))
                .await
                .unwrap();
        }
        m
    }

    async fn collect(m: &MemoryMetaStore, full: bool, sample: usize) -> Vec<Hash> {
        let mut scan = RowScan::new("k", full, sample);
        let mut keys = Vec::new();
        while let Some(page) = scan.next(m).await.unwrap() {
            keys.extend(page.into_iter().map(|(k, _)| k));
        }
        keys
    }

    #[tokio::test]
    async fn a_full_scan_returns_every_row_once_in_order() {
        let m = store(1234).await;
        let keys = collect(&m, true, 0).await;
        assert_eq!(keys.len(), 1234);
        assert!(keys.windows(2).all(|w| w[0] < w[1]));
    }

    #[tokio::test]
    async fn a_sample_is_small_spread_out_and_repeatable() {
        let m = store(5000).await;
        let a = collect(&m, false, 64).await;
        assert!(a.len() >= 64 && a.len() <= 64 + WINDOWS, "{}", a.len());
        assert!(a.windows(2).all(|w| w[0] < w[1]), "ascending, no repeats");
        let spread: std::collections::HashSet<u8> = a.iter().map(|k| k.0[0] / 32).collect();
        assert!(spread.len() >= 6, "{spread:?}");
        assert_eq!(a, collect(&m, false, 64).await);
        assert!(collect(&m, false, 0).await.is_empty());
    }

    #[tokio::test]
    async fn a_sample_of_a_small_kind_is_all_of_it_without_repeats() {
        let m = store(20).await;
        let keys = collect(&m, false, 256).await;
        assert_eq!(keys.len(), 20);
        assert!(keys.windows(2).all(|w| w[0] < w[1]));
        assert!(collect(&store(0).await, false, 10).await.is_empty());
    }
}
