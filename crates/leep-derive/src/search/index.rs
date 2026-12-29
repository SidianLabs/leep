//! Deriving the index kinds. A blob's row and a keyframe are pure functions
//! of content-addressed inputs (a blob; a tree node and the rows below it),
//! so they are written idempotently and shared by every revision that
//! contains the same bytes. A directory's row may instead be a patch on the
//! keyframe its predecessor's row is on (ADR 0094): the same filter, written
//! in fewer bytes, and also shared by content.

use std::collections::{btree_map, HashMap, HashSet};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::Arc;

use bytes::Bytes;
use futures_util::{stream, StreamExt};
use leep_core::{ChangesetId, DerivedRow, Error, FileKind, Hash, Result, TreeEntry, TreeNode};

use super::trigram::{
    blob_patch_on, is_dense, row_of, BlobEncoding, BlobRow, Bloom, Skip, StoredBlob, TreeRow,
    Union, MAX_INDEXED_BYTES,
};
use crate::indexing::bounded::SearchScan;
use crate::Repo;

/// Per-blob trigram set, keyed by blob hash: whole, or a patch on a
/// keyframe (ADR 0102).
pub const BLOB_KIND: &str = "blob-trigrams-v2";
/// The keyframes blob patches are written on, keyed by the blob whose whole
/// set they hold, in that set's one encoding: like
/// [`KEYFRAME_KIND`], a row never changes once written.
pub const BLOB_KEYFRAME_KIND: &str = "blob-trigrams-keyframe-v2";
/// Blob rows before ADR 0102, always whole. Read where a blob has no
/// `blob-trigrams-v2` row, so an upgraded server uses what an older one
/// wrote; never written.
pub const RETIRED_BLOB_KIND: &str = "blob-trigrams-v1";
/// Per-directory filter over every trigram below it, keyed by tree node hash:
/// whole, saturated, or a patch on a keyframe (ADR 0094).
pub const TREE_KIND: &str = "tree-trigrams-v2";
/// The keyframes patches are written on, keyed by the tree node whose whole
/// filter they hold. A keyframe is written only with that filter's one
/// encoding, so a row never changes once written, which is what a patch
/// written on it relies on; a `tree-trigrams-v2` row itself may be
/// rewritten by a concurrent derivation from another predecessor.
pub const KEYFRAME_KIND: &str = "tree-trigrams-keyframe-v2";
/// Directory filters before ADR 0094, always whole.
pub const RETIRED_TREE_KIND: &str = "tree-trigrams-v1";

/// First-parent steps a derivation looks back for a predecessor whose tree
/// has a row, when the first parent's has none: the warmer skips heads
/// when lands outrun it.
const PRED_STEPS: usize = 8;

/// Where keyframes sit in the search filter cache, apart from the row of
/// the same tree.
pub(crate) fn keyframe_cache_key(tree: &Hash) -> Hash {
    Hash::of_object(KEYFRAME_KIND, tree.as_bytes())
}

/// How long a process trusts what it last found about `blob-trigrams-v1`
/// rows: an older server of a rolling upgrade may still write them, and
/// `repair drop` removes them.
const RETIRED_RECHECK: std::time::Duration = std::time::Duration::from_secs(600);

/// Whether the store may hold `blob-trigrams-v1` rows (ADR 0102), as last
/// counted. A store that never had them, or whose rows were dropped, then
/// pays no fallback read for a blob without a `blob-trigrams-v2` row.
#[derive(Default)]
pub(crate) struct RetiredBlobRows {
    last: std::sync::Mutex<Option<(bool, std::time::Instant)>>,
    counting: tokio::sync::Mutex<()>,
}

/// Where blob keyframes sit in the search filter cache.
pub(crate) fn blob_keyframe_cache_key(blob: &Hash) -> Hash {
    Hash::of_object(BLOB_KEYFRAME_KIND, blob.as_bytes())
}

/// A blob's stored row and, for a patch, its keyframe row (ADR 0102).
#[derive(Clone, Debug)]
pub(crate) struct StoredBlobRow {
    pub row: Bytes,
    pub keyframe: Option<Bytes>,
}

impl StoredBlobRow {
    pub(crate) fn whole(row: Bytes) -> Self {
        StoredBlobRow {
            row,
            keyframe: None,
        }
    }

    /// The set it stands for.
    pub(crate) fn set(&self) -> Result<BlobRow> {
        BlobRow::of_stored(&self.row, self.keyframe.as_deref())
    }

    /// The whole row it stands for: the row itself unless it is a patch.
    pub(crate) fn whole_row(&self) -> Result<Bytes> {
        match self.keyframe {
            None => Ok(self.row.clone()),
            Some(_) => Ok(Bytes::from(self.set()?.encode())),
        }
    }
}

/// A directory's stored filter row and, for a patch, its keyframe row.
#[derive(Clone, Debug)]
pub(crate) struct StoredFilter {
    pub row: Bytes,
    pub keyframe: Option<Bytes>,
}

impl StoredFilter {
    fn whole(row: Bytes) -> Self {
        StoredFilter {
            row,
            keyframe: None,
        }
    }

    /// `row` with the keyframe it needs, from those `keyframe` finds, both
    /// as stored. `None` for a patch whose keyframe is not there.
    fn of(row: &Bytes, keyframe: impl FnOnce(&Hash) -> Option<Bytes>) -> Result<Option<Self>> {
        let keyframe = match TreeRow::parse(row)? {
            TreeRow::Patch(p) => match keyframe(&p.base) {
                Some(k) => Some(k),
                None => return Ok(None),
            },
            _ => None,
        };
        Ok(Some(StoredFilter {
            row: row.clone(),
            keyframe,
        }))
    }

    /// The whole row it stands for: the row itself unless it is a patch.
    fn whole_row(&self) -> Result<Bytes> {
        match &self.keyframe {
            None => Ok(self.row.clone()),
            Some(k) => {
                let f = Bloom::of_row(&self.row, Some(k))?;
                Ok(Bytes::from(row_of(f.as_ref())))
            }
        }
    }

    /// The error a patch that does not fit its keyframe is (ADR 0094),
    /// without making it whole. Returns the bytes decoded.
    fn check(&self) -> Result<usize> {
        match TreeRow::parse(&self.row)? {
            TreeRow::Patch(p) => p.check_on(self.keyframe.as_deref()),
            _ => Ok(0),
        }
    }

    /// Whether it is a patch on a dense keyframe, whose bits can be looked
    /// up as they are.
    fn is_on_dense(&self) -> bool {
        self.keyframe.as_deref().is_some_and(is_dense)
    }

    fn or_into(&self, union: &mut Union) -> Result<()> {
        union.or_row(&self.row, self.keyframe.as_deref())
    }
}

/// The keyframes the patches among `rows` stand on, each once, in order.
/// A row that does not parse names none.
fn bases_of<'a>(rows: impl IntoIterator<Item = &'a Bytes>) -> Vec<Hash> {
    let mut seen = HashSet::new();
    let mut bases = Vec::new();
    for row in rows {
        if let Ok(TreeRow::Patch(p)) = TreeRow::parse(row) {
            if seen.insert(p.base) {
                bases.push(p.base);
            }
        }
    }
    bases
}

/// The tree a derivation diffs a directory's filter against: the same path
/// in the first parent.
#[derive(Clone, Copy, Debug)]
pub(crate) struct Pred {
    pub tree: Hash,
    /// The first parent, whose ancestors stand in when its tree has no
    /// row; `None` to not look for them.
    pub parent: Option<ChangesetId>,
    /// The changeset whose tree `tree` is (or is in): what a derivation
    /// that reads `tree` reads under ([`Repo::reading_under`]).
    pub of: Option<ChangesetId>,
}

/// What a derivation of `id`'s filters reads under
/// ([`Repo::reading_under`]): `id`, whose tree it indexes, and its first
/// parent, whose tree it reads for the predecessors. A stand-in ancestor's
/// tree is read under that ancestor ([`Repo::tree_row_unstored`]).
pub(crate) fn pred_scope(id: ChangesetId, parent: Option<ChangesetId>) -> Arc<[ChangesetId]> {
    std::iter::once(id).chain(parent).collect()
}

/// Row lookups and blob fetches in flight at once.
pub(crate) const CONCURRENCY: usize = 16;

/// Most rows (each directory's filter and its files' rows) one batch of a
/// level derives before it writes them, as a staged derivation holds back
/// (ADR 0058 section 6).
pub(super) const BATCH_ROWS: usize = 4096;
/// Most bytes of rows a batch keeps from its reads, and holds for one write:
/// dense filters are 64 KiB, so 4,096 of them would be 256 MiB.
pub(super) const BATCH_BYTES: usize = 16 << 20;
/// Rows one write carries, as a staged derivation's writes do.
pub(super) const WRITE_ROWS: usize = 1024;
/// Keys one batched read asks for.
const READ_KEYS: usize = 1024;
/// Runs of files [`Repo::recompute_tree_row`] reads the rows of at once:
/// about 256 files. Small, as rows can be large and all of a batch is held.
const RECOMPUTE_RUNS: usize = 16;
/// Bytes of filters a derivation keeps for the parents still to derive;
/// past it, a parent reads its children's filters again.
const KNOWN_BYTES: usize = 32 << 20;
/// Bytes of rows a derivation goes through between yields to the runtime:
/// four dense filters, about 0.1 ms. When one file changes, every filter in
/// the directories above it is merged again, and a directory may have
/// thousands of subdirectories, all of whose rows are at hand.
const YIELD_BYTES: usize = 256 << 10;
/// What a row costs beside its own bytes, counted as bytes: a pass over the
/// 64 KiB of the filter it is merged into.
const ROW_COST: usize = 4 << 10;

/// Counts the rows a derivation goes through, and yields to the runtime
/// every [`YIELD_BYTES`].
#[derive(Default)]
struct Pace(usize);

impl Pace {
    async fn merged(&mut self, row: &StoredFilter) {
        let keyframe = row.keyframe.as_ref().map_or(0, |k| k.len());
        self.bytes(row.row.len() + keyframe).await;
    }

    async fn bytes(&mut self, n: usize) {
        self.0 += n + ROW_COST;
        if self.0 >= YIELD_BYTES {
            self.0 = 0;
            tokio::task::yield_now().await;
        }
    }
}

/// Rows computed (not read) during one operation.
#[derive(Default)]
pub(crate) struct Counters {
    pub blob_rows: AtomicU64,
    pub tree_rows: AtomicU64,
    /// A bounded query (ADR 0058): rows are computed into this, never
    /// stored, within its budget.
    pub(crate) scan: Option<Arc<SearchScan>>,
}

impl Counters {
    /// Counters for a bounded query that computes missing rows into `scan`.
    pub(crate) fn scanning(scan: Arc<SearchScan>) -> Self {
        Counters {
            scan: Some(scan),
            ..Counters::default()
        }
    }

    pub fn blob_rows(&self) -> u64 {
        self.blob_rows.load(Ordering::Relaxed)
    }

    pub fn tree_rows(&self) -> u64 {
        self.tree_rows.load(Ordering::Relaxed)
    }
}

struct Frame {
    hash: Hash,
    entries: btree_map::IntoIter<String, TreeEntry>,
    files: Vec<(Hash, u64)>,
    union: Union,
}

impl Repo {
    /// The stored row of a blob of `size` bytes, computed (whole) and
    /// stored if missing. An oversize blob is recorded without being
    /// fetched. A bounded query keeps what it computes in its own memory,
    /// and also stores the blob row: a pure function of the blob, safe to
    /// write from any server, so a search whose rows retention removed
    /// (ADR 0102) derives each of them once, not on every retry.
    pub(crate) async fn blob_row_stored(
        &self,
        hash: Hash,
        size: u64,
        c: &Counters,
    ) -> Result<StoredBlobRow> {
        if let Some(Some(s)) = self.stored_blob_rows(&[hash], c).await?.pop() {
            return Ok(s);
        }
        let row = Bytes::from(self.fresh_blob_row(hash, size, c).await?.encode());
        if let Some(scan) = &c.scan {
            scan.put(false, hash, row.clone());
            let kept = self
                .meta()
                .put_derived_if_absent(BLOB_KIND, &hash, row.clone())
                .await?;
            // The row there was not readable (a patch whose keyframe a
            // drop deleted): replace it, or nothing ever would.
            if kept != row {
                if let Ok(StoredBlob::Patch(p)) = StoredBlob::parse(&kept) {
                    if !self
                        .blob_keyframe_rows(&[p.base])
                        .await?
                        .contains_key(&p.base)
                    {
                        self.meta()
                            .put_derived(BLOB_KIND, &hash, row.clone())
                            .await?;
                    }
                }
            }
            return Ok(StoredBlobRow::whole(row));
        }
        // A derivation under a write guard (the warmer's index lease, the
        // search retention's lease and budget) asks it before this write
        // too, as before each flush.
        if !self.write_allowed().await {
            return Err(Error::Other(
                "stopped deriving: the index lease was lost".into(),
            ));
        }
        self.meta()
            .put_derived(BLOB_KIND, &hash, row.clone())
            .await?;
        c.blob_rows.fetch_add(1, Ordering::Relaxed);
        metrics::counter!("leep_derive_total", "kind" => BLOB_KIND).increment(1);
        Ok(StoredBlobRow::whole(row))
    }

    /// The row of a blob that has none, computed. An oversize blob is
    /// recorded without being fetched; a bounded query counts the bytes it
    /// fetches against its budget and stops past it.
    pub(crate) async fn fresh_blob_row(
        &self,
        hash: Hash,
        size: u64,
        c: &Counters,
    ) -> Result<BlobRow> {
        if size > MAX_INDEXED_BYTES {
            return Ok(BlobRow::NotIndexed(Skip::TooLarge));
        }
        let data = self
            .read_content(&hash)
            .await?
            .ok_or_else(|| Error::Storage(format!("blob {hash} missing while indexing")))?;
        if let Some(scan) = &c.scan {
            scan.fetched(data.len() as u64)?;
        }
        Ok(BlobRow::of(&data))
    }

    /// The set of a blob, from its row, computed if missing.
    pub(super) async fn blob_row(&self, hash: Hash, size: u64, c: &Counters) -> Result<BlobRow> {
        self.blob_row_stored(hash, size, c).await?.set()
    }

    /// The stored rows of the blobs `keys`, in order, with the keyframes
    /// their patches need (ADR 0102): `blob-trigrams-v2` rows (or a bounded
    /// query's own), then, for blobs without one, the `blob-trigrams-v1` row
    /// an older server wrote, then the keyframes through the shared filter
    /// cache. One batched read when every row is there and its keyframe
    /// cached; at most three. `None` for a blob without a row, and for a
    /// patch whose keyframe is not stored (a `repair drop` racing a
    /// derivation), which is then derived again and overwritten.
    pub(crate) async fn stored_blob_rows(
        &self,
        keys: &[Hash],
        c: &Counters,
    ) -> Result<Vec<Option<StoredBlobRow>>> {
        if keys.is_empty() {
            return Ok(Vec::new());
        }
        let mut rows = self.rows_of(false, keys, c).await?;
        let missing: Vec<usize> = (0..keys.len()).filter(|&i| rows[i].is_none()).collect();
        if !missing.is_empty() && self.may_have_retired_blob_rows().await? {
            let ask: Vec<Hash> = missing.iter().map(|&i| keys[i]).collect();
            let old = self
                .meta()
                .get_derived_many(RETIRED_BLOB_KIND, &ask)
                .await?;
            if old.len() != ask.len() {
                return Err(Error::Storage(format!(
                    "get_derived_many answered {} of {} {RETIRED_BLOB_KIND} rows",
                    old.len(),
                    ask.len()
                )));
            }
            for (i, row) in missing.into_iter().zip(old) {
                rows[i] = row;
            }
        }
        let mut bases: Vec<Hash> = Vec::new();
        for row in rows.iter().flatten() {
            if let Ok(StoredBlob::Patch(p)) = StoredBlob::parse(row) {
                if !bases.contains(&p.base) {
                    bases.push(p.base);
                }
            }
        }
        let keyframes = self.blob_keyframe_rows(&bases).await?;
        Ok(rows
            .into_iter()
            .zip(keys)
            .map(|(row, key)| {
                let row = row?;
                let keyframe = match StoredBlob::parse(&row).ok().and_then(|b| b.base()) {
                    None => None,
                    Some(base) => match keyframes.get(&base) {
                        Some(k) => Some(k.clone()),
                        None => {
                            tracing::debug!(blob = %key, %base, "blob patch without its keyframe");
                            return None;
                        }
                    },
                };
                Some(StoredBlobRow { row, keyframe })
            })
            .collect())
    }

    /// Whether `blob-trigrams-v1` rows may be stored: counted (whether any
    /// exist is exact) at most every [`RETIRED_RECHECK`].
    async fn may_have_retired_blob_rows(&self) -> Result<bool> {
        let fresh = |r: &RetiredBlobRows| {
            let known = *r.last.lock().unwrap_or_else(|e| e.into_inner());
            known.filter(|(_, at)| at.elapsed() < RETIRED_RECHECK)
        };
        if let Some((any, _)) = fresh(&self.retired_blob_rows) {
            return Ok(any);
        }
        // One count at a time: the others wait for it and use its answer.
        let _counting = self.retired_blob_rows.counting.lock().await;
        if let Some((any, _)) = fresh(&self.retired_blob_rows) {
            return Ok(any);
        }
        // A store that cannot count is read as if it had some.
        let any = match self.meta().estimate_derived(RETIRED_BLOB_KIND).await {
            Ok(n) => n.rows > 0,
            Err(_) => true,
        };
        *self
            .retired_blob_rows
            .last
            .lock()
            .unwrap_or_else(|e| e.into_inner()) = Some((any, std::time::Instant::now()));
        Ok(any)
    }

    /// The blob keyframe rows of `blobs` that are stored, through the
    /// shared filter cache: the versions of a busy file share one.
    pub(crate) async fn blob_keyframe_rows(&self, blobs: &[Hash]) -> Result<HashMap<Hash, Bytes>> {
        if blobs.is_empty() {
            return Ok(HashMap::new());
        }
        let rows = self
            .cached_rows(BLOB_KEYFRAME_KIND, blobs, blob_keyframe_cache_key)
            .await?;
        Ok(blobs
            .iter()
            .zip(rows)
            .filter_map(|(h, r)| Some((*h, r?)))
            .collect())
    }

    /// Whole rows of blobs this derivation stored or found stored, read
    /// again because they did not fit in memory. One deleted since (search
    /// row retention, a `repair drop`, ADR 0102) is computed and stored
    /// again.
    async fn blob_rows_present(&self, files: &[(Hash, u64)], c: &Counters) -> Result<Vec<Bytes>> {
        let keys: Vec<Hash> = files.iter().map(|f| f.0).collect();
        let rows = self.stored_blob_rows(&keys, c).await?;
        let mut out = Vec::with_capacity(files.len());
        for (&(h, size), row) in files.iter().zip(rows) {
            out.push(match row {
                Some(row) => row.whole_row()?,
                None => self.blob_row_stored(h, size, c).await?.whole_row()?,
            });
        }
        Ok(out)
    }

    async fn frame(&self, hash: Hash) -> Result<Frame> {
        Ok(Frame {
            hash,
            entries: self.read_tree(hash).await?.entries.into_iter(),
            files: Vec::new(),
            union: Union::default(),
        })
    }

    /// The filter row of the tree node `root` as stored, or as derived
    /// (whole) if it was missing. Missing rows below it are derived a level
    /// at a time ([`Repo::tree_row_unstored`]), and existing rows stop the
    /// descent: a revision that changed one file derives one row per
    /// directory on its path. Without a predecessor every row derived is
    /// whole.
    pub(crate) async fn tree_row(&self, root: Hash, c: &Counters) -> Result<Bytes> {
        self.tree_row_after(root, None, c).await
    }

    /// [`Repo::tree_row`] for a tree whose predecessor is `pred`: each
    /// directory derived is patched on the keyframe of the row of the same
    /// path in `pred`'s tree, where the keyframe rule allows.
    pub(crate) async fn tree_row_after(
        &self,
        root: Hash,
        pred: Option<Pred>,
        c: &Counters,
    ) -> Result<Bytes> {
        // The predecessor's row is read with the root's: without one, a
        // nearer indexed ancestor stands in.
        let rows = match pred {
            Some(p) if p.tree != root => {
                self.meta()
                    .get_derived_many(TREE_KIND, &[root, p.tree])
                    .await?
            }
            _ => vec![self.meta().get_derived(TREE_KIND, &root).await?],
        };
        if let Some(Some(v)) = rows.first() {
            if let Ok(TreeRow::Patch(p)) = TreeRow::parse(v) {
                // A patch whose keyframe was deleted (a `repair drop`
                // racing a derivation) is derived again, below.
                if self.keyframe_rows(&[p.base]).await?.contains_key(&p.base) {
                    return Ok(v.clone());
                }
            } else {
                return Ok(v.clone());
            }
        }
        let pred = match (pred, rows.get(1)) {
            (Some(p), Some(None)) => self.indexed_ancestor(root, p).await?,
            _ => pred,
        };
        self.tree_row_unstored(root, pred, c, &mut PoolSlot::none())
            .await
    }

    /// When the first parent's tree has no filter (the warmer skipped it
    /// because lands outran it), the tree of the nearest of the next
    /// [`PRED_STEPS`] first-parent ancestors that has one, if any.
    async fn indexed_ancestor(&self, root: Hash, pred: Pred) -> Result<Option<Pred>> {
        let Some(mut at) = pred.parent else {
            return Ok(None);
        };
        let mut ids = Vec::with_capacity(PRED_STEPS);
        for _ in 0..PRED_STEPS {
            let Some(&p) = self.parents(at).await?.first() else {
                break;
            };
            ids.push(p);
            at = p;
        }
        if ids.is_empty() {
            return Ok(None);
        }
        let trees = self.root_trees(&ids).await?;
        let rows = self.meta().get_derived_many(TREE_KIND, &trees).await?;
        Ok(ids
            .into_iter()
            .zip(trees)
            .zip(rows)
            .find(|(_, r)| r.is_some())
            .filter(|((_, t), _)| *t != root)
            .map(|((of, tree), _)| Pred {
                tree,
                parent: None,
                of: Some(of),
            }))
    }

    /// The first parent of `id`, read if this process does not hold it:
    /// the one read both a derivation's scope and its predecessor come
    /// from, so they name the same changeset.
    pub(crate) async fn search_parent(&self, id: ChangesetId) -> Result<Option<ChangesetId>> {
        Ok(self.parents(id).await?.first().copied())
    }

    /// The predecessor for deriving the filters of a tree whose first
    /// parent is `parent`: that parent's tree. `None` for a root changeset.
    pub(crate) async fn search_pred(&self, parent: Option<ChangesetId>) -> Result<Option<Pred>> {
        let Some(parent) = parent else {
            return Ok(None);
        };
        Ok(Some(Pred {
            tree: self.root_tree(parent).await?,
            parent: Some(parent),
            of: Some(parent),
        }))
    }

    /// [`Repo::search_pred`] if this process holds `parent`'s tree, else
    /// `None`: for a search, which must not pay a read for it.
    pub(crate) fn search_pred_cached(&self, parent: Option<ChangesetId>) -> Option<Pred> {
        let parent = parent?;
        Some(Pred {
            tree: self.cached_root(parent)?,
            parent: None,
            of: Some(parent),
        })
    }

    /// A predecessor's tree that did not read, for a derivation that only
    /// patches on it: a server derives the rows whole, which is always
    /// valid, rather than fail on a healthy changeset (ADR 0069 section 5).
    /// With the scope check on, a test build fails instead, so that a
    /// predecessor read under the wrong changesets is not hidden.
    /// Logged once per searched tree (`root`), naming the predecessor's
    /// changeset (`of`), so that a burst of searches of one tree logs once;
    /// the remembered trees are forgotten all at once at 4096, after which
    /// one may log again.
    fn pred_unreadable(&self, e: Error, root: Hash, of: Option<ChangesetId>) -> Result<()> {
        if self.scope_required() {
            return Err(e);
        }
        metrics::counter!("leep_search_pred_unreadable_total").increment(1);
        static LOGGED: std::sync::Mutex<Option<HashSet<Hash>>> = std::sync::Mutex::new(None);
        let first = {
            let mut l = LOGGED.lock().unwrap();
            let l = l.get_or_insert_with(HashSet::new);
            if l.len() >= 4096 {
                l.clear();
            }
            l.insert(root)
        };
        if first {
            let of = of.map(|id| id.to_string()).unwrap_or_default();
            tracing::warn!(
                error = %e, %root, predecessor = %of,
                "search: the predecessor's tree does not derive; deriving whole rows"
            );
        }
        Ok(())
    }

    /// The filter of `tree` for a search that found it missing from the
    /// cache and the store ([`Repo::search_tree_rows`]): computed by
    /// [`Repo::tree_row`]'s rules after `pred`, whole. It is not cached:
    /// under a bounded query it lives only in that query's [`SearchScan`].
    /// `pool` is the search's pool permit, given back while it waits for
    /// another derivation of `tree`.
    pub(crate) async fn search_tree_row_missing(
        &self,
        tree: Hash,
        pred: Option<Pred>,
        c: &Counters,
        pool: &mut PoolSlot<'_>,
    ) -> Result<StoredFilter> {
        self.tree_row_unstored(tree, pred, c, pool)
            .await
            .map(StoredFilter::whole)
    }

    /// The stored filters of `trees`, in order, with the keyframes their
    /// patches need, reading from the store only what the shared cache does
    /// not hold (a batch for the rows, and one for their keyframes if any is
    /// missing) and caching what it returns. `None` for a row not stored.
    pub(crate) async fn search_tree_rows(
        &self,
        trees: &[Hash],
    ) -> Result<Vec<Option<StoredFilter>>> {
        let rows = self.cached_rows(TREE_KIND, trees, |h| *h).await?;
        let keyframes = self.keyframe_rows(&bases_of(rows.iter().flatten())).await?;
        rows.into_iter()
            .zip(trees)
            .map(|(row, tree)| {
                let Some(row) = row else {
                    return Ok(None);
                };
                let keyframe = match TreeRow::parse(&row) {
                    Ok(TreeRow::Patch(p)) => match keyframes.get(&p.base) {
                        Some(k) => Some(k.clone()),
                        // Its keyframe was deleted (a `repair drop` racing
                        // a derivation): not stored, so derived again and
                        // overwritten.
                        None => {
                            tracing::debug!(%tree, base = %p.base, "patch without its keyframe");
                            return Ok(None);
                        }
                    },
                    _ => None,
                };
                Ok(Some(StoredFilter { row, keyframe }))
            })
            .collect()
    }

    /// The keyframe rows of `trees` that are stored, through the shared
    /// cache: most patches of a busy directory share one keyframe.
    pub(crate) async fn keyframe_rows(&self, trees: &[Hash]) -> Result<HashMap<Hash, Bytes>> {
        let rows = self
            .cached_rows(KEYFRAME_KIND, trees, keyframe_cache_key)
            .await?;
        Ok(trees
            .iter()
            .zip(rows)
            .filter_map(|(h, r)| Some((*h, r?)))
            .collect())
    }

    /// Rows of `kind` for `keys`, in order, from the shared filter cache
    /// (under `cache_key`) or, for those it lacks, from one batched read,
    /// whose rows are then cached.
    async fn cached_rows(
        &self,
        kind: &str,
        keys: &[Hash],
        cache_key: impl Fn(&Hash) -> Hash,
    ) -> Result<Vec<Option<Bytes>>> {
        let mut rows: Vec<Option<Bytes>> = keys
            .iter()
            .map(|h| {
                self.search_trees
                    .get(&cache_key(h))
                    .map(|b| Bytes::clone(&b))
            })
            .collect();
        let missing: Vec<Hash> = keys
            .iter()
            .zip(&rows)
            .filter(|(_, r)| r.is_none())
            .map(|(h, _)| *h)
            .collect();
        if missing.is_empty() {
            return Ok(rows);
        }
        let read = self.meta().get_derived_many(kind, &missing).await?;
        if read.len() != missing.len() {
            return Err(Error::Storage(format!(
                "get_derived_many answered {} of {} {kind} rows",
                read.len(),
                missing.len()
            )));
        }
        let mut read = read.into_iter();
        for (h, slot) in keys.iter().zip(&mut rows) {
            if slot.is_some() {
                continue;
            }
            *slot = read.next().expect("one row per missing key");
            if let Some(row) = slot {
                // A copy, so the entry holds exactly the bytes it counts
                // even if the store answered with a slice of a larger
                // buffer.
                let owned = Bytes::copy_from_slice(row);
                self.search_trees
                    .insert_if_fits(cache_key(h), Arc::new(owned));
            }
        }
        Ok(rows)
    }

    /// [`Repo::tree_row`] for a row the store does not hold.
    ///
    /// The missing directories below `root` are found a level at a time, a
    /// level costing one batch of tree reads and one batched read of its
    /// subdirectories' filters. They are then derived by height, lowest
    /// first, in batches of at most [`BATCH_ROWS`] rows: a batch's missing
    /// blob rows are computed side by side and written, then its filters,
    /// and a height is written whole before the next starts. So a stored
    /// filter always means its whole subtree is stored, which `stale_target`
    /// and the bounded queries' checks rely on, and a gap of many lands
    /// costs a few round trips per level instead of a few per directory.
    /// Memory follows the missing directories' entries, plus one batch.
    ///
    /// With `pred`, each missing directory's predecessor (the directory at
    /// the same path in `pred`'s tree) is read alongside it, its node with
    /// the level's nodes and its row with the level's rows, and the filter
    /// is written as a patch on the keyframe that row is on, or starts a new
    /// keyframe (ADR 0094). The row returned is always whole.
    ///
    /// One derivation of a root runs at a time in this process: a search
    /// arriving while the warmer (or another search) derives the same root
    /// waits for it, without its pool permit, then finds the row stored. If
    /// that derivation stopped (cancelled, or failed), the next in line
    /// derives instead; it never sees the other's error. A bounded scan
    /// stores nothing, so it neither waits nor makes anyone wait.
    async fn tree_row_unstored(
        &self,
        root: Hash,
        pred: Option<Pred>,
        c: &Counters,
        pool: &mut PoolSlot<'_>,
    ) -> Result<Bytes> {
        // The predecessor's tree is read under the changeset it is of,
        // which a stand-in ancestor's is not in the caller's scope.
        match pred.and_then(|p| p.of) {
            Some(of) => {
                Repo::reading_under(
                    &[of],
                    Box::pin(self.tree_row_unstored_in(root, pred, c, pool)),
                )
                .await
            }
            None => self.tree_row_unstored_in(root, pred, c, pool).await,
        }
    }

    async fn tree_row_unstored_in(
        &self,
        root: Hash,
        pred: Option<Pred>,
        c: &Counters,
        pool: &mut PoolSlot<'_>,
    ) -> Result<Bytes> {
        if let Some(v) = c.scan.as_ref().and_then(|s| s.get(true, &root)) {
            return Ok(v);
        }
        let _flight = match c.scan {
            Some(_) => None,
            None => {
                let mut flight = Flight::join(&self.search_flights, root);
                if !flight.try_lead() {
                    // Waiters hold no pool permit, or searches waiting on
                    // one derivation would starve every other search.
                    pool.release();
                    flight.wait().await;
                    pool.reacquire().await?;
                }
                Some(flight)
            }
        };
        // Finds the root's row stored if a derivation just finished it.
        let mut known = Held::new(KNOWN_BYTES);
        let mut preds = Preds::default();
        // A bounded query writes nothing, so nothing to patch.
        let pred = pred.filter(|_| c.scan.is_none());
        let dirs = match self
            .missing_dirs(root, pred, c, &mut known, &mut preds)
            .await?
        {
            Missing::Stored(row) => return Ok(row),
            Missing::Dirs(dirs) => dirs,
        };
        let mut root_row = None;
        for level in by_height(&dirs) {
            let mut rest = level.as_slice();
            while !rest.is_empty() {
                let (mut n, mut rows) = (0, 0);
                while n < rest.len() {
                    let more = dirs[rest[n]].files.len() + 1;
                    if n > 0 && rows + more > BATCH_ROWS {
                        break;
                    }
                    rows += more;
                    n += 1;
                }
                let (batch, next) = rest.split_at(n);
                let batch: Vec<&Dir> = batch.iter().map(|&i| &dirs[i]).collect();
                if let Some(row) = self
                    .derive_batch(root, &batch, c, &mut known, &preds)
                    .await?
                {
                    root_row = Some(row);
                }
                rest = next;
            }
        }
        root_row.ok_or_else(|| Error::Storage(format!("no {TREE_KIND} row derived for {root}")))
    }

    /// The directories at and below `root` without a filter, parents before
    /// their children, or `root`'s own filter (whole) if it is stored after
    /// all (another derivation finished it). Stored filters read on the way
    /// are kept in `known` for the parents, as they are stored; the
    /// predecessors of the missing directories, their rows, and every
    /// keyframe read go in `preds`.
    async fn missing_dirs(
        &self,
        root: Hash,
        pred: Option<Pred>,
        c: &Counters,
        known: &mut Held,
        preds: &mut Preds,
    ) -> Result<Missing> {
        let mut out: Vec<Dir> = Vec::new();
        let mut seen: HashSet<Hash> = HashSet::from([root]);
        let mut level = vec![root];
        let mut lookup = vec![root];
        if let Some(p) = pred.filter(|p| p.tree != root) {
            preds.of.insert(root, p.tree);
        }
        let mut pace = Pace::default();
        // A bounded scan's searchable files found so far, and their bytes.
        let (mut files, mut bytes) = (0u64, 0u64);
        while !level.is_empty() {
            for chunk in level.chunks(READ_KEYS) {
                // The level's nodes and their predecessors' in one read.
                let mut keys = chunk.to_vec();
                let mut asked: HashSet<Hash> = chunk.iter().copied().collect();
                for h in chunk {
                    if let Some(&p) = preds.of.get(h) {
                        if asked.insert(p) {
                            keys.push(p);
                        }
                    }
                }
                let mut nodes = match self.read_trees_shared(&keys).await {
                    Ok(nodes) => nodes,
                    // A predecessor is only a base to patch on. A tree that
                    // does not derive is answered with whole rows if the
                    // level reads without the predecessors (else the error
                    // is the level's own); any other error, such as a
                    // corrupt node or a failing store, is not absorbed.
                    Err(e) if keys.len() > chunk.len() && underivable(&e) => {
                        keys.truncate(chunk.len());
                        let nodes = self.read_trees_shared(&keys).await?;
                        self.pred_unreadable(e, root, pred.and_then(|p| p.of))?;
                        for h in chunk {
                            preds.of.remove(h);
                        }
                        nodes
                    }
                    Err(e) => return Err(e),
                };
                let pred_nodes: HashMap<Hash, Arc<TreeNode>> = keys[chunk.len()..]
                    .iter()
                    .copied()
                    .zip(nodes.split_off(chunk.len()))
                    .collect();
                for (&hash, node) in chunk.iter().zip(nodes) {
                    let before = preds.of.get(&hash).and_then(|p| pred_nodes.get(p));
                    let mut dir = Dir {
                        hash,
                        dirs: Vec::new(),
                        files: Vec::new(),
                    };
                    for (name, entry) in &node.entries {
                        match *entry {
                            TreeEntry::Dir { tree } => {
                                dir.dirs.push(tree);
                                if seen.insert(tree) {
                                    lookup.push(tree);
                                    if let Some(TreeEntry::Dir { tree: was }) =
                                        before.and_then(|n| n.entries.get(name))
                                    {
                                        if *was != tree {
                                            preds.of.insert(tree, *was);
                                        }
                                    }
                                }
                            }
                            TreeEntry::File {
                                content,
                                kind,
                                size,
                            } if kind != FileKind::Symlink => {
                                dir.files.push((content, size));
                                // The file at the same path in the
                                // predecessor, for its row to patch on.
                                if let Some(TreeEntry::File {
                                    content: was,
                                    kind: was_kind,
                                    ..
                                }) = before.and_then(|n| n.entries.get(name))
                                {
                                    if *was != content && *was_kind != FileKind::Symlink {
                                        preds.files.entry(content).or_insert(*was);
                                    }
                                }
                            }
                            TreeEntry::File { .. } => {}
                        }
                    }
                    for &(_, size) in &dir.files {
                        if size <= MAX_INDEXED_BYTES {
                            files += 1;
                            bytes += size;
                        }
                    }
                    out.push(dir);
                }
                // A bounded scan gives up here, before reading the rest of
                // a cold tree, once it has found far more than it may fetch.
                if let Some(scan) = &c.scan {
                    scan.discovered(files, bytes)?;
                }
            }
            // The rows of the next level and of their predecessors in one
            // read.
            let mut ask = lookup.clone();
            let mut asked: HashSet<Hash> = lookup.iter().copied().collect();
            for h in &lookup {
                if let Some(&p) = preds.of.get(h) {
                    if asked.insert(p) {
                        ask.push(p);
                    }
                }
            }
            let rows: HashMap<Hash, Option<Bytes>> = ask
                .iter()
                .copied()
                .zip(self.rows_of(true, &ask, c).await?)
                .collect();
            for h in &lookup {
                if let Some(p) = preds.of.get(h) {
                    if let Some(row) = &rows[p] {
                        preds.rows.insert(*p, row.clone());
                    }
                }
            }
            // Keyframes of the patches read: those of the next level, to
            // know their filters, and those of their predecessors, to patch.
            let pred_rows = lookup
                .iter()
                .filter_map(|h| preds.of.get(h))
                .filter_map(|p| preds.rows.get(p));
            let bases = bases_of(
                lookup
                    .iter()
                    .filter_map(|h| rows[h].as_ref())
                    .chain(pred_rows),
            );
            let keyframes = self.keyframe_rows(&bases).await?;
            for (h, row) in &keyframes {
                preds.keyframes.insert(*h, row.clone());
            }
            level = Vec::new();
            for h in lookup.drain(..) {
                // A patch whose keyframe is gone counts as not stored: it
                // is derived again and overwritten.
                let stored = match &rows[&h] {
                    Some(row) => StoredFilter::of(row, |base| keyframes.get(base).cloned())?,
                    None => None,
                };
                match stored {
                    Some(stored) => {
                        if h == root {
                            return Ok(Missing::Stored(stored.whole_row()?));
                        }
                        let kept =
                            known.insert(h, stored.row.clone()) && preds.keeps_base_of(&stored.row);
                        // The parent checks the patches it merges and those
                        // at hand. Another is checked here if that takes no
                        // decoding of its keyframe, else by a parent that
                        // turns out not to merge it.
                        if !kept && stored.keyframe.is_some() {
                            if stored.is_on_dense() {
                                pace.bytes(stored.check()?).await;
                            } else {
                                preds.unchecked.insert(h);
                            }
                        }
                    }
                    None if h == root => {}
                    None => level.push(h),
                }
            }
        }
        Ok(Missing::Dirs(out))
    }

    /// Derive one batch of directories of one height: their missing blob
    /// rows, all written first, then their filters, each keyframe before
    /// the patch on it. Returns `root`'s filter, whole, if it is in the
    /// batch.
    async fn derive_batch(
        &self,
        root: Hash,
        batch: &[&Dir],
        c: &Counters,
        known: &mut Held,
        preds: &Preds,
    ) -> Result<Option<Bytes>> {
        let mut distinct = HashSet::new();
        let files: Vec<(Hash, u64)> = batch
            .iter()
            .flat_map(|d| d.files.iter().copied())
            .filter(|f| distinct.insert(f.0))
            .collect();
        let mut blobs = Held::new(BATCH_BYTES);
        let mut writes = Writes::new(self, c);
        let mut pace = Pace::default();
        for chunk in files.chunks(READ_KEYS) {
            // The files' rows, and those of their predecessors (to patch on,
            // if a file's is missing) in the same read.
            let mut keys: Vec<Hash> = chunk.iter().map(|f| f.0).collect();
            let mut asked: HashSet<Hash> = keys.iter().copied().collect();
            for f in chunk {
                if let Some(&p) = preds.files.get(&f.0) {
                    if asked.insert(p) {
                        keys.push(p);
                    }
                }
            }
            let mut rows = self.stored_blob_rows(&keys, c).await?;
            let pred_rows: HashMap<Hash, StoredBlobRow> = keys
                .split_off(chunk.len())
                .into_iter()
                .zip(rows.split_off(chunk.len()))
                .filter_map(|(h, r)| Some((h, r?)))
                .collect();
            let mut missing = Vec::new();
            for (f, row) in chunk.iter().zip(rows) {
                match row {
                    Some(row) => {
                        let row = row.whole_row()?;
                        pace.bytes(row.len()).await;
                        blobs.insert(f.0, row);
                    }
                    None => missing.push(*f),
                }
            }
            let mut computed = stream::iter(missing)
                .map(|(h, size)| async move {
                    let row = self.fresh_blob_row(h, size, c).await?;
                    Ok::<_, Error>((h, row))
                })
                .buffered(CONCURRENCY);
            while let Some(r) = computed.next().await {
                let (h, row) = r?;
                let whole = Bytes::from(row.encode());
                pace.bytes(whole.len()).await;
                blobs.insert(h, whole.clone());
                let chain = preds
                    .files
                    .get(&h)
                    .and_then(|p| Some((*p, pred_rows.get(p)?)))
                    .map(|(p, stored)| BlobChain::of(p, stored))
                    .unwrap_or(BlobChain::None);
                let base = match &chain {
                    BlobChain::On(key, set) | BlobChain::Promote(key, set) => {
                        Some((key, set.as_slice()))
                    }
                    BlobChain::None => None,
                };
                match (row.encode_after(base), &chain, &row) {
                    (BlobEncoding::Patch(patch), BlobChain::On(..), _) => {
                        writes.push(BLOB_KIND, h, Bytes::from(patch)).await?;
                    }
                    // The predecessor's whole row becomes its keyframe: the
                    // same set in its one encoding, so writing it again
                    // changes nothing.
                    (BlobEncoding::Patch(patch), BlobChain::Promote(key, set), _) => {
                        let keyframe = BlobRow::Trigrams(set.clone()).encode();
                        writes
                            .push(BLOB_KEYFRAME_KIND, *key, Bytes::from(keyframe))
                            .await?;
                        writes.push(BLOB_KIND, h, Bytes::from(patch)).await?;
                    }
                    // Too far from the predecessor's keyframe: a new one.
                    (BlobEncoding::Keyframe, _, BlobRow::Trigrams(set)) => {
                        writes.push(BLOB_KEYFRAME_KIND, h, whole.clone()).await?;
                        writes
                            .push(BLOB_KIND, h, Bytes::from(blob_patch_on(set, &h, set)))
                            .await?;
                    }
                    _ => writes.push(BLOB_KIND, h, whole).await?,
                }
            }
        }
        writes.flush().await?;

        let mut root_row = None;
        for dir in batch {
            // A saturated child makes the directory saturated, so once one
            // is found nothing more is merged, and only patches nobody has
            // checked are read.
            let mut union = Union::default();
            let mut absent = Vec::new();
            for t in &dir.dirs {
                // A patch whose keyframe was not kept is read again too.
                let stored = match known.get(t) {
                    Some(row) => StoredFilter::of(row, |base| preds.keyframes.get(base).cloned())?,
                    None => None,
                };
                match stored {
                    Some(f) if !union.is_saturated() => {
                        f.or_into(&mut union)?;
                        pace.merged(&f).await;
                    }
                    // It adds nothing, but one that does not fit is an
                    // error here too.
                    Some(f) => pace.bytes(f.check()?).await,
                    None => absent.push(*t),
                }
            }
            if !union.is_saturated() {
                for f in self.filters_present(&absent, c).await? {
                    f.or_into(&mut union)?;
                    pace.merged(&f).await;
                }
            } else {
                absent.retain(|t| preds.unchecked.contains(t));
                for f in self.filters_present(&absent, c).await? {
                    pace.bytes(f.check()?).await;
                }
            }
            if !union.is_saturated() {
                let mut absent = Vec::new();
                for &(h, size) in &dir.files {
                    match blobs.get(&h) {
                        Some(row) => {
                            add_blob_row(&mut union, row)?;
                            pace.bytes(row.len()).await;
                        }
                        None => absent.push((h, size)),
                    }
                }
                for row in self.blob_rows_present(&absent, c).await? {
                    add_blob_row(&mut union, &row)?;
                    pace.bytes(row.len()).await;
                }
            }
            let filter = union.finish();
            let whole_row = Bytes::from(row_of(filter.as_ref()));
            let row = match &filter {
                Some(f) => {
                    let chain = preds.chain(dir.hash);
                    let patch = match &chain {
                        Chain::On(key, base) | Chain::Promote(key, base) => {
                            f.encode_after(Some((key, base)))
                        }
                        Chain::None | Chain::Own => None,
                    };
                    match (chain, patch) {
                        (Chain::None, _) => whole_row.clone(),
                        (Chain::On(..), Some(patch)) => Bytes::from(patch),
                        // The predecessor's whole row becomes its keyframe:
                        // the same filter in its one encoding, so writing it
                        // again changes nothing.
                        (Chain::Promote(key, base), Some(patch)) => {
                            writes
                                .push(KEYFRAME_KIND, key, Bytes::from(base.encode()))
                                .await?;
                            Bytes::from(patch)
                        }
                        // Too far from the predecessor's keyframe: a new one.
                        _ => {
                            writes
                                .push(KEYFRAME_KIND, dir.hash, whole_row.clone())
                                .await?;
                            Bytes::from(f.patch_on(&dir.hash, f))
                        }
                    }
                }
                None => whole_row.clone(),
            };
            pace.bytes(whole_row.len()).await;
            known.insert(dir.hash, whole_row.clone());
            if dir.hash == root {
                root_row = Some(whole_row);
            }
            writes.push(TREE_KIND, dir.hash, row).await?;
        }
        writes.flush().await?;
        Ok(root_row)
    }

    /// Filters of stored directories as they are stored, patches with their
    /// keyframes. One whose keyframe was deleted since the walk read it is
    /// recomputed from its tree.
    async fn filters_present(&self, keys: &[Hash], c: &Counters) -> Result<Vec<StoredFilter>> {
        let rows = self.rows_present(true, keys, c).await?;
        let keyframes = self.keyframe_rows(&bases_of(&rows)).await?;
        let mut out = Vec::with_capacity(rows.len());
        let mut memo = None;
        for (key, row) in keys.iter().zip(&rows) {
            let stored = StoredFilter::of(row, |base| keyframes.get(base).cloned())?;
            out.push(match stored {
                Some(f) => f,
                None => {
                    let memo = memo.get_or_insert_with(TreeRowMemo::new);
                    StoredFilter::whole(self.recompute_tree_row(*key, memo).await?)
                }
            });
        }
        Ok(out)
    }

    /// Rows of `keys`, filters if `tree` else blob rows, in order: from a
    /// bounded query's memory, else from the store, a batch per round trip.
    async fn rows_of(&self, tree: bool, keys: &[Hash], c: &Counters) -> Result<Vec<Option<Bytes>>> {
        let kind = if tree { TREE_KIND } else { BLOB_KIND };
        let mut out: Vec<Option<Bytes>> = keys
            .iter()
            .map(|h| c.scan.as_ref().and_then(|s| s.get(tree, h)))
            .collect();
        let ask: Vec<usize> = (0..keys.len()).filter(|&i| out[i].is_none()).collect();
        for chunk in ask.chunks(READ_KEYS) {
            let batch: Vec<Hash> = chunk.iter().map(|&i| keys[i]).collect();
            let rows = self.meta().get_derived_many(kind, &batch).await?;
            if rows.len() != batch.len() {
                return Err(Error::Storage(format!(
                    "get_derived_many answered {} of {} {kind} rows",
                    rows.len(),
                    batch.len()
                )));
            }
            for (&i, row) in chunk.iter().zip(rows) {
                out[i] = row;
            }
        }
        Ok(out)
    }

    /// [`Repo::rows_of`] for rows this derivation stored or found stored,
    /// read again because they did not fit in memory.
    async fn rows_present(&self, tree: bool, keys: &[Hash], c: &Counters) -> Result<Vec<Bytes>> {
        if keys.is_empty() {
            return Ok(Vec::new());
        }
        let rows = self.rows_of(tree, keys, c).await?;
        keys.iter()
            .zip(rows)
            .map(|(h, row)| {
                row.ok_or_else(|| {
                    let kind = if tree { TREE_KIND } else { BLOB_KIND };
                    Error::Storage(format!("{kind} row of {h} vanished while deriving"))
                })
            })
            .collect()
    }
}

/// A search's pool permit ([`Repo::with_search_pool_permits`]), which it
/// gives back while it waits for another derivation of the same tree.
pub(crate) struct PoolSlot<'a> {
    pool: Option<&'a tokio::sync::Semaphore>,
    permit: Option<tokio::sync::SemaphorePermit<'a>>,
}

impl<'a> PoolSlot<'a> {
    /// No pool: the warmer, `derive-search` and bounded scans.
    pub(crate) fn none() -> Self {
        PoolSlot {
            pool: None,
            permit: None,
        }
    }

    /// A permit of `pool`, when there is a pool.
    pub(crate) async fn acquire(pool: Option<&'a tokio::sync::Semaphore>) -> Result<Self> {
        let mut slot = PoolSlot { pool, permit: None };
        slot.reacquire().await?;
        Ok(slot)
    }

    fn release(&mut self) {
        self.permit = None;
    }

    async fn reacquire(&mut self) -> Result<()> {
        if let (Some(pool), None) = (self.pool, &self.permit) {
            let permit = pool
                .acquire()
                .await
                .map_err(|e| Error::Other(format!("search pool: {e}")))?;
            self.permit = Some(permit);
        }
        Ok(())
    }
}

/// Search derivations in flight in this process, by tree root (see
/// [`Repo::tree_row_unstored`]).
pub(crate) type Flights = std::sync::Mutex<HashMap<Hash, Arc<tokio::sync::Mutex<()>>>>;

/// A place in line to derive one root's rows.
struct Flight<'a> {
    flights: &'a Flights,
    key: Hash,
    lock: Option<Arc<tokio::sync::Mutex<()>>>,
    guard: Option<tokio::sync::OwnedMutexGuard<()>>,
}

impl<'a> Flight<'a> {
    fn join(flights: &'a Flights, key: Hash) -> Self {
        let lock = flights
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .entry(key)
            .or_default()
            .clone();
        Flight {
            flights,
            key,
            lock: Some(lock),
            guard: None,
        }
    }

    /// Lead, if no one else derives this root now.
    fn try_lead(&mut self) -> bool {
        let lock = self.lock.clone().expect("joined");
        match lock.try_lock_owned() {
            Ok(guard) => {
                self.guard = Some(guard);
                true
            }
            Err(_) => false,
        }
    }

    /// Wait until the derivation ahead ends, finished or not, then lead.
    async fn wait(&mut self) {
        let lock = self.lock.clone().expect("joined");
        self.guard = Some(lock.lock_owned().await);
    }
}

/// The last one out removes the root's entry, so the map holds only roots
/// being derived or waited for. Done under the map's lock, which every
/// newcomer takes to join.
impl Drop for Flight<'_> {
    fn drop(&mut self) {
        let mut flights = self.flights.lock().unwrap_or_else(|e| e.into_inner());
        self.guard = None;
        self.lock = None;
        if flights
            .get(&self.key)
            .is_some_and(|l| Arc::strong_count(l) == 1)
        {
            flights.remove(&self.key);
        }
    }
}

/// What a derivation knows of the predecessors of the directories it
/// derives (ADR 0094).
struct Preds {
    /// A missing directory's predecessor, where it has one that differs.
    of: HashMap<Hash, Hash>,
    /// The predecessors' rows, as stored.
    rows: Held,
    /// Keyframe rows, by tree.
    keyframes: Held,
    /// Trees whose stored patch was read, but neither kept with its keyframe
    /// nor checked against it.
    unchecked: HashSet<Hash>,
    /// A changed file's content at the same path in its directory's
    /// predecessor, whose row its own is patched on (ADR 0102).
    files: HashMap<Hash, Hash>,
}

impl Default for Preds {
    fn default() -> Self {
        Preds {
            of: HashMap::new(),
            rows: Held::new(KNOWN_BYTES),
            keyframes: Held::new(KNOWN_BYTES),
            unchecked: HashSet::new(),
            files: HashMap::new(),
        }
    }
}

impl Preds {
    /// Whether the keyframe `row` needs, if it is a patch, is kept.
    fn keeps_base_of(&self, row: &[u8]) -> bool {
        match TreeRow::parse(row) {
            Ok(TreeRow::Patch(p)) => self.keyframes.get(&p.base).is_some(),
            _ => true,
        }
    }
}

/// How a blob's row is written given its predecessor's row (ADR 0102).
enum BlobChain {
    /// Whole: no predecessor, or one not indexed or unreadable.
    None,
    /// A patch on this keyframe, whose set is given, if the keyframe rule
    /// allows; else a new keyframe.
    On(Hash, Vec<u32>),
    /// The predecessor's row is whole: it becomes a keyframe and the blob a
    /// patch on it if the rule allows; else the blob starts a keyframe.
    Promote(Hash, Vec<u32>),
}

impl BlobChain {
    fn of(pred: Hash, stored: &StoredBlobRow) -> Self {
        // Damaged rows and keyframes are for verify to find; the blob is
        // then written whole.
        match StoredBlob::parse(&stored.row) {
            Ok(StoredBlob::Patch(p)) => {
                match BlobRow::decode(stored.keyframe.as_deref().unwrap_or_default()) {
                    Ok(BlobRow::Trigrams(set)) => BlobChain::On(p.base, set),
                    _ => BlobChain::None,
                }
            }
            Ok(StoredBlob::Whole(row)) => match BlobRow::decode(row) {
                Ok(BlobRow::Trigrams(set)) => BlobChain::Promote(pred, set),
                _ => BlobChain::None,
            },
            Err(_) => BlobChain::None,
        }
    }
}

/// How a directory's filter is written given its predecessor's row.
enum Chain {
    /// Whole: no predecessor, or a saturated one, or one whose row or
    /// keyframe was not kept.
    None,
    /// A patch on this keyframe if the keyframe rule allows, else a new
    /// keyframe.
    On(Hash, Bloom),
    /// The predecessor's row is whole: it becomes a keyframe and the
    /// directory a patch on it if the keyframe rule allows, else the
    /// directory starts a new keyframe.
    Promote(Hash, Bloom),
    /// A new keyframe of the directory's own.
    Own,
}

impl Preds {
    fn chain(&self, dir: Hash) -> Chain {
        let Some((&pred, row)) = self.of.get(&dir).and_then(|p| Some((p, self.rows.get(p)?)))
        else {
            return Chain::None;
        };
        match TreeRow::parse(row) {
            Ok(TreeRow::Keyframe(k)) => match Bloom::decode(k) {
                Ok(bits) => Chain::Promote(pred, bits),
                Err(_) => Chain::Own,
            },
            Ok(TreeRow::Patch(p)) => {
                match self.keyframes.get(&p.base).map(|k| Bloom::decode(k)) {
                    Some(Ok(bits)) => Chain::On(p.base, bits),
                    // A damaged keyframe is for verify to find; this
                    // directory starts a new one.
                    Some(Err(_)) => Chain::Own,
                    None => Chain::None,
                }
            }
            Ok(TreeRow::Saturated) | Err(_) => Chain::None,
        }
    }
}

/// A directory without a filter, as [`Repo::missing_dirs`] found it.
struct Dir {
    hash: Hash,
    /// Every subdirectory, with a filter or not.
    dirs: Vec<Hash>,
    /// Searchable files: content and size.
    files: Vec<(Hash, u64)>,
}

enum Missing {
    Stored(Bytes),
    Dirs(Vec<Dir>),
}

/// Indices of `dirs` by height, lowest first: 0 for a directory without a
/// missing subdirectory, else one more than its highest missing one. A
/// missing subdirectory is always lower than its parent, wherever else in
/// the tree the same subtree appears.
fn by_height(dirs: &[Dir]) -> Vec<Vec<usize>> {
    let index: HashMap<Hash, usize> = dirs.iter().enumerate().map(|(i, d)| (d.hash, i)).collect();
    let kids: Vec<Vec<usize>> = dirs
        .iter()
        .map(|d| {
            d.dirs
                .iter()
                .filter_map(|t| index.get(t).copied())
                .collect()
        })
        .collect();
    let mut height: Vec<Option<usize>> = vec![None; dirs.len()];
    for start in 0..dirs.len() {
        if height[start].is_some() {
            continue;
        }
        let mut stack = vec![(start, 0usize)];
        while let Some((i, next)) = stack.last_mut() {
            let i = *i;
            match kids[i].get(*next) {
                Some(&k) => {
                    *next += 1;
                    if height[k].is_none() {
                        stack.push((k, 0));
                    }
                }
                None => {
                    let below = kids[i].iter().map(|&k| height[k].expect("derived lower"));
                    height[i] = Some(below.map(|h| h + 1).max().unwrap_or(0));
                    stack.pop();
                }
            }
        }
    }
    let mut levels: Vec<Vec<usize>> = Vec::new();
    for (i, h) in height.into_iter().enumerate() {
        let h = h.expect("every directory has a height");
        if levels.len() <= h {
            levels.resize_with(h + 1, Vec::new);
        }
        levels[h].push(i);
    }
    levels
}

fn add_blob_row(union: &mut Union, row: &[u8]) -> Result<()> {
    if let BlobRow::Trigrams(set) = BlobRow::decode(row)? {
        union.insert_all(set);
    }
    Ok(())
}

/// Rows kept in memory up to a byte budget; one that does not fit is read
/// again when it is needed.
struct Held {
    rows: HashMap<Hash, Bytes>,
    bytes: usize,
    budget: usize,
}

impl Held {
    fn new(budget: usize) -> Self {
        Held {
            rows: HashMap::new(),
            bytes: 0,
            budget,
        }
    }

    fn get(&self, h: &Hash) -> Option<&Bytes> {
        self.rows.get(h)
    }

    /// Keeps `row` if it fits. Whether a row is kept for `h`.
    fn insert(&mut self, h: Hash, row: Bytes) -> bool {
        if self.rows.contains_key(&h) {
            return true;
        }
        let fits = self.bytes + row.len() <= self.budget;
        if fits {
            self.bytes += row.len();
            self.rows.insert(h, row);
        }
        fits
    }
}

/// Rows a batch computed and has not written: put in a bounded query's
/// memory at once, else written in order [`WRITE_ROWS`] or [`BATCH_BYTES`]
/// at a time, each write after the index lease check. Order matters: a
/// write that fails part way may leave any prefix of its rows, and a
/// keyframe goes before the patch on it.
struct Writes<'a> {
    repo: &'a Repo,
    c: &'a Counters,
    rows: Vec<DerivedRow>,
    bytes: usize,
}

impl<'a> Writes<'a> {
    fn new(repo: &'a Repo, c: &'a Counters) -> Self {
        Writes {
            repo,
            c,
            rows: Vec::new(),
            bytes: 0,
        }
    }

    async fn push(&mut self, kind: &'static str, key: Hash, row: Bytes) -> Result<()> {
        if let Some(scan) = &self.c.scan {
            // A bounded query has no predecessors, so it writes whole rows
            // only and no keyframes.
            debug_assert!(kind == TREE_KIND || kind == BLOB_KIND, "{kind} in a scan");
            if kind == TREE_KIND || kind == BLOB_KIND {
                scan.put(kind == TREE_KIND, key, row);
            }
            return Ok(());
        }
        self.bytes += row.len();
        self.rows.push(DerivedRow::new(kind, key, row));
        if self.rows.len() >= WRITE_ROWS || self.bytes >= BATCH_BYTES {
            self.flush().await?;
        }
        Ok(())
    }

    async fn flush(&mut self) -> Result<()> {
        if self.rows.is_empty() {
            return Ok(());
        }
        // The warmer's index lease (ADR 0058), asked before each write: a
        // holder that lost it stops before writing a filter whose blob rows
        // a drop may remove.
        if !self.repo.write_allowed().await {
            return Err(Error::Other(
                "stopped deriving: the index lease was lost".into(),
            ));
        }
        self.repo.meta().put_derived_many(&self.rows).await?;
        // A blob keyframe never changes once written, so the next version's
        // patch finds it in the cache instead of reading it (ADR 0102).
        for r in self.rows.iter().filter(|r| r.kind == BLOB_KEYFRAME_KIND) {
            let owned = Bytes::copy_from_slice(&r.value);
            self.repo
                .search_trees
                .insert_if_fits(blob_keyframe_cache_key(&r.key), Arc::new(owned));
        }
        for kind in [BLOB_KIND, TREE_KIND, KEYFRAME_KIND, BLOB_KEYFRAME_KIND] {
            let n = self.rows.iter().filter(|r| r.kind == kind).count() as u64;
            if n == 0 {
                continue;
            }
            match kind {
                BLOB_KIND => self.c.blob_rows.fetch_add(n, Ordering::Relaxed),
                TREE_KIND => self.c.tree_rows.fetch_add(n, Ordering::Relaxed),
                _ => 0,
            };
            metrics::counter!("leep_derive_total", "kind" => kind).increment(n);
        }
        self.rows.clear();
        self.bytes = 0;
        Ok(())
    }
}

/// Rows `recompute_tree_row` has computed, so a scan over many directories
/// computes each one once, and the unions of the runs of files they are made
/// of ([`file_runs`]), so the next version of a directory decodes only the
/// rows of the run that changed.
#[derive(Default)]
pub(crate) struct TreeRowMemo {
    trees: RowMemo,
    runs: RowMemo,
    /// Tree nodes read to recompute rows the memo did not hold.
    pub frames: u64,
}

impl TreeRowMemo {
    pub fn new() -> Self {
        Self::default()
    }

    /// A memo whose budget follows `repo`'s cache budget, so a smaller
    /// budget (`--cache-budget`, or a test) holds fewer rows.
    pub(crate) fn for_repo(repo: &Repo) -> Self {
        let budget = crate::repo::CacheScale::new(repo.cache_budget).of(MEMO_BUDGET);
        TreeRowMemo {
            trees: RowMemo::with_budget(budget),
            runs: RowMemo::with_budget(budget),
            frames: 0,
        }
    }

    /// Times either memo outgrew its budget and was emptied.
    pub fn clears(&self) -> u64 {
        self.trees.clears + self.runs.clears
    }
}

/// Filter rows by hash, in two generations of half the budget each: when
/// the newer is full it becomes the older and the older is dropped, and a
/// row read from the older moves to the newer. The rows a walk keeps using
/// (the directories that did not change) stay; a row dropped is computed
/// again, which costs time and not correctness.
#[derive(Default)]
struct RowMemo {
    rows: std::collections::HashMap<Hash, Bytes>,
    older: std::collections::HashMap<Hash, Bytes>,
    bytes: usize,
    clears: u64,
    /// Zero for [`MEMO_BUDGET`].
    budget: usize,
}

/// Bytes of filters each memo holds: a few hundred dense 64 KiB ones.
const MEMO_BUDGET: usize = 32 << 20;

impl RowMemo {
    fn with_budget(budget: usize) -> Self {
        RowMemo {
            budget: budget.max(1),
            ..RowMemo::default()
        }
    }

    fn get(&mut self, key: &Hash) -> Option<Bytes> {
        if let Some(row) = self.rows.get(key) {
            return Some(row.clone());
        }
        let row = self.older.remove(key)?;
        self.insert(*key, row.clone());
        Some(row)
    }

    fn insert(&mut self, key: Hash, row: Bytes) {
        let budget = if self.budget == 0 {
            MEMO_BUDGET
        } else {
            self.budget
        };
        if self.bytes + row.len() > budget / 2 {
            self.older = std::mem::take(&mut self.rows);
            self.bytes = 0;
            self.clears += 1;
        }
        self.bytes += row.len();
        self.rows.insert(key, row);
    }
}

/// The most files in a run, whatever their hashes.
const MAX_RUN: usize = 64;

/// A directory's files in runs of about 16, each with the hash of its
/// contents. A run ends where a content's hash says so, not at a count, so
/// adding, removing or changing a file changes one run or two and leaves
/// the rest of the directory's as they were.
fn file_runs(files: &[(Hash, u64)]) -> Vec<(Hash, &[(Hash, u64)])> {
    let mut runs = Vec::new();
    let mut rest = files;
    while !rest.is_empty() {
        let ends = rest
            .iter()
            .take(MAX_RUN)
            .position(|(h, _)| h.0[0] & 15 == 0);
        let len = ends.map_or(rest.len().min(MAX_RUN), |i| i + 1);
        let (run, after) = rest.split_at(len);
        let contents: Vec<u8> = run.iter().flat_map(|(h, _)| h.0).collect();
        runs.push((Hash::of_blob(&contents), run));
        rest = after;
    }
    runs
}

impl Repo {
    /// The whole row `tree_row` stores for `root` without a predecessor,
    /// recomputed from the tree itself: the filter over every searchable
    /// blob below it, taken from the blobs' own rows and the filters
    /// recomputed for the directories below, never from a stored directory
    /// filter, so damage in one cannot make another look wrong. For
    /// verification and repair, which compare the filters rows stand for
    /// ([`Repo::stored_filter`]), not their bytes; like derivation it writes
    /// only the blob rows it finds missing.
    pub(crate) async fn recompute_tree_row(
        &self,
        root: Hash,
        memo: &mut TreeRowMemo,
    ) -> Result<Bytes> {
        self.recompute_tree_rows(root, memo, &mut Vec::new()).await
    }

    /// [`Repo::recompute_tree_row`], also pushing to `fresh` the row of
    /// every node it computed rather than took from `memo`, the root's
    /// last: a caller that checks each of them checks every node of a
    /// history once if it goes through the roots in history order.
    pub(crate) async fn recompute_tree_rows(
        &self,
        root: Hash,
        memo: &mut TreeRowMemo,
        fresh: &mut Vec<(Hash, Bytes)>,
    ) -> Result<Bytes> {
        if let Some(row) = memo.trees.get(&root) {
            return Ok(row);
        }
        let c = Counters::default();
        memo.frames += 1;
        let mut stack = vec![self.frame(root).await?];
        loop {
            let top = stack.last_mut().expect("stack is non-empty");
            let mut missing = None;
            for (_, entry) in top.entries.by_ref() {
                match entry {
                    TreeEntry::Dir { tree } => match memo.trees.get(&tree) {
                        Some(row) => top.union.or_row(&row, None)?,
                        None => {
                            missing = Some(tree);
                            break;
                        }
                    },
                    TreeEntry::File {
                        content,
                        kind,
                        size,
                    } if kind != FileKind::Symlink => top.files.push((content, size)),
                    TreeEntry::File { .. } => {}
                }
            }
            if let Some(tree) = missing {
                memo.frames += 1;
                stack.push(self.frame(tree).await?);
                continue;
            }
            let mut done = stack.pop().expect("stack is non-empty");
            let files = std::mem::take(&mut done.files);
            let mut missing = Vec::new();
            for (key, run) in file_runs(&files) {
                match memo.runs.get(&key) {
                    Some(row) => done.union.or_row(&row, None)?,
                    None => missing.push((key, run)),
                }
            }
            // One read for many runs: a row at a time, checking a large
            // directory is a round trip per file.
            for batch in missing.chunks(RECOMPUTE_RUNS) {
                let keys: Vec<Hash> = (batch.iter())
                    .flat_map(|(_, run)| run.iter().map(|(h, _)| *h))
                    .collect();
                let mut stored = self.stored_blob_rows(&keys, &c).await?.into_iter();
                for (key, run) in batch {
                    let row = self
                        .run_row(run, stored.by_ref().take(run.len()), &c)
                        .await?;
                    done.union.or_row(&row, None)?;
                    memo.runs.insert(*key, row);
                }
            }
            let row = Bytes::from(row_of(done.union.finish().as_ref()));
            memo.trees.insert(done.hash, row.clone());
            fresh.push((done.hash, row.clone()));
            match stack.last_mut() {
                Some(parent) => parent.union.or_row(&row, None)?,
                None => return Ok(row),
            }
        }
    }
}

impl Repo {
    /// The filter row over `run`, whose stored blob rows are `stored`;
    /// those missing are derived.
    async fn run_row(
        &self,
        run: &[(Hash, u64)],
        stored: impl Iterator<Item = Option<StoredBlobRow>>,
        c: &Counters,
    ) -> Result<Bytes> {
        let mut union = Union::default();
        let mut missing = Vec::new();
        for (row, file) in stored.zip(run) {
            match row {
                Some(row) => {
                    if let BlobRow::Trigrams(set) = row.set()? {
                        union.insert_all(set);
                    }
                }
                None => missing.push(*file),
            }
        }
        let mut fresh = stream::iter(missing)
            .map(|(h, size)| self.blob_row(h, size, c))
            .buffered(CONCURRENCY);
        while let Some(row) = fresh.next().await {
            if let BlobRow::Trigrams(set) = row? {
                union.insert_all(set);
            }
        }
        Ok(Bytes::from(row_of(union.finish().as_ref())))
    }

    /// Whether the stored filter row `row` stands for the same filter as
    /// `expected`, a whole row: a patch is applied to its keyframe, read
    /// from the store. A row that cannot be read that way does not match.
    #[cfg(test)]
    pub(crate) async fn same_filter(&self, row: &[u8], expected: &[u8]) -> Result<bool> {
        Ok(self.same_filter_unless_gone(row, expected).await? == Some(true))
    }

    /// [`Repo::same_filter`], but `None` for a patch whose keyframe is not
    /// stored: a reader takes that row as no filter at all (keyframes
    /// expire, ADR 0109), so it is not a mismatch.
    pub(crate) async fn same_filter_unless_gone(
        &self,
        row: &[u8],
        expected: &[u8],
    ) -> Result<Option<bool>> {
        let keyframe = match TreeRow::parse(row) {
            Ok(TreeRow::Patch(p)) => match self.meta().get_derived(KEYFRAME_KIND, &p.base).await? {
                Some(k) => Some(k),
                None => return Ok(None),
            },
            Ok(_) => None,
            Err(_) => return Ok(Some(false)),
        };
        let (Ok(got), Ok(want)) = (
            Bloom::of_row(row, keyframe.as_deref()),
            Bloom::of_row(expected, None),
        ) else {
            return Ok(Some(false));
        };
        Ok(Some(got == want))
    }
}

impl Repo {
    /// The stored keyframe rows the patches among `rows` stand on, read
    /// from the store (not the cache) in one batch: for checking a page of
    /// rows (ADR 0102).
    pub(crate) async fn blob_keyframes_for<'a>(
        &self,
        rows: impl IntoIterator<Item = &'a [u8]>,
    ) -> Result<HashMap<Hash, Bytes>> {
        let mut bases: Vec<Hash> = rows
            .into_iter()
            .filter_map(|r| StoredBlob::parse(r).ok()?.base())
            .collect();
        bases.sort_unstable();
        bases.dedup();
        if bases.is_empty() {
            return Ok(HashMap::new());
        }
        let got = self
            .meta()
            .get_derived_many(BLOB_KEYFRAME_KIND, &bases)
            .await?;
        Ok(bases
            .into_iter()
            .zip(got)
            .filter_map(|(h, v)| Some((h, v?)))
            .collect())
    }

    /// Whether the stored blob row `row` stands for the same set as
    /// `expected`, a whole row, its patch applied to the keyframe in
    /// `keyframes` ([`Repo::blob_keyframes_for`]).
    pub(crate) fn same_blob_set_with(
        row: &[u8],
        expected: &[u8],
        keyframes: &HashMap<Hash, Bytes>,
    ) -> bool {
        let keyframe = match StoredBlob::parse(row) {
            Ok(StoredBlob::Patch(p)) => keyframes.get(&p.base).map(|b| b.as_ref()),
            Ok(_) => None,
            Err(_) => return false,
        };
        matches!(
            (BlobRow::of_stored(row, keyframe), BlobRow::decode(expected)),
            (Ok(a), Ok(b)) if a == b
        )
    }

    /// Whether the stored blob row `row` stands for the same set as
    /// `expected`, a whole row: a patch is applied to its keyframe, read
    /// from the store (ADR 0102). A row that cannot be read that way does
    /// not match.
    #[cfg(test)]
    pub(crate) async fn same_blob_set(&self, row: &[u8], expected: &[u8]) -> Result<bool> {
        let keyframe = match StoredBlob::parse(row) {
            Ok(StoredBlob::Patch(p)) => {
                self.meta().get_derived(BLOB_KEYFRAME_KIND, &p.base).await?
            }
            Ok(_) => None,
            Err(_) => return Ok(false),
        };
        let (Ok(got), Ok(want)) = (
            BlobRow::of_stored(row, keyframe.as_deref()),
            BlobRow::decode(expected),
        ) else {
            return Ok(false);
        };
        Ok(got == want)
    }
}

/// Whether a stored keyframe row is a whole (dense or sparse) filter equal
/// to `expected`'s, a whole row that is not saturated.
pub(crate) fn same_keyframe(row: &[u8], expected: &[u8]) -> bool {
    matches!(TreeRow::parse(row), Ok(TreeRow::Keyframe(_)))
        && matches!(
            (Bloom::of_row(row, None), Bloom::of_row(expected, None)),
            (Ok(Some(a)), Ok(Some(b))) if a == b
        )
}

/// Whether `e` says a tree does not derive (a node gone, no stored tree
/// within the chain limit, or a parent's row this process does not see
/// yet, which may clear on a later try), rather than that a read failed.
fn underivable(e: &Error) -> bool {
    e.is_internal_missing() || e.is_underivable()
}

#[cfg(test)]
mod height_tests {
    use super::*;

    fn h(n: u8) -> Hash {
        Hash::of_blob(&[n])
    }

    fn dir(hash: Hash, dirs: &[Hash]) -> Dir {
        Dir {
            hash,
            dirs: dirs.to_vec(),
            files: Vec::new(),
        }
    }

    /// A diamond: the root holds `a` and `s`, and `a` holds `s` again, so
    /// the same missing subtree sits at depths 1 and 2, under parents of
    /// different heights. In any order the walk could list them, every
    /// missing child is lower than its parent, and a stored child (not
    /// listed) is ignored.
    #[test]
    fn a_shared_subtree_is_lower_than_every_parent() {
        let (root, a, s, leaf, stored) = (h(0), h(1), h(2), h(3), h(4));
        let all = [
            dir(root, &[a, s, stored]),
            dir(a, &[s, stored]),
            dir(s, &[leaf]),
            dir(leaf, &[stored]),
        ];
        for order in [[0, 1, 2, 3], [0, 2, 1, 3], [3, 2, 1, 0], [2, 0, 3, 1]] {
            let dirs: Vec<Dir> = order
                .iter()
                .map(|&i| dir(all[i].hash, &all[i].dirs))
                .collect();
            let levels = by_height(&dirs);
            let height = |x: Hash| {
                levels
                    .iter()
                    .position(|l| l.iter().any(|&i| dirs[i].hash == x))
                    .expect("listed once")
            };
            assert_eq!(levels.iter().map(Vec::len).sum::<usize>(), 4);
            for d in &dirs {
                for &child in d.dirs.iter().filter(|&&c| c != stored) {
                    assert!(height(child) < height(d.hash), "{order:?}");
                }
            }
            assert_eq!(
                [height(leaf), height(s), height(a), height(root)],
                [0, 1, 2, 3],
                "{order:?}"
            );
        }
    }
}
