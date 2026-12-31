//! A dry-run handle (`Repo::dry_run`): the same stores and caches, with
//! every write held in memory. Derived rows and blobs a read derives on
//! the way (a missing `root_tree` row, the nodes of a tree created without
//! them, ADR 0069) are kept here and read back, so the reads go on as they
//! would; nothing reaches the stores. A write that is not a cache of
//! history (a changeset, a ref, a lease, a deletion) is refused: a dry run
//! that tried one has a bug.

use std::collections::{BTreeMap, HashMap};
use std::sync::{Arc, Mutex, MutexGuard};

use async_trait::async_trait;
use bytes::Bytes;
use leep_core::prefix::IdPrefix;
use leep_core::review_request::{
    NewReviewRequest, ReviewRequest, ReviewRequestFilter, ReviewRequestState,
};
use leep_core::store::*;
use leep_core::*;

fn refused(op: &str) -> Error {
    Error::Other(format!("a dry run writes nothing, and was asked to {op}"))
}

/// Derived rows a dry run held back, by kind and then key. A row is never
/// taken out, only replaced.
type Rows = HashMap<String, HashMap<Hash, Bytes>>;

/// The metadata store of a dry run: point reads fall through to `inner`
/// after the derived rows written here. Scans and counts
/// (`list_derived`, `list_derived_keys`, `count_derived`,
/// `estimate_derived`) read `inner` only: they answer what is stored, which
/// is what a report counts.
pub(crate) struct DryRunMeta {
    inner: Arc<dyn MetaStore>,
    rows: Arc<Mutex<Rows>>,
}

impl DryRunMeta {
    pub(crate) fn new(inner: Arc<dyn MetaStore>) -> Self {
        DryRunMeta {
            inner,
            rows: Arc::default(),
        }
    }

    /// A dry run over `inner` holding its rows with `other`'s, so a row
    /// either one writes is read back through both: the row store under a
    /// view (`Repo::row_meta`) and the view.
    pub(crate) fn sharing(inner: Arc<dyn MetaStore>, other: &DryRunMeta) -> Self {
        DryRunMeta {
            inner,
            rows: Arc::clone(&other.rows),
        }
    }

    fn lock(&self) -> MutexGuard<'_, Rows> {
        self.rows.lock().unwrap_or_else(|e| e.into_inner())
    }

    /// The row written here, if any: `Some(Some(v))`.
    fn overlay(&self, kind: &str, key: &Hash) -> Option<Option<Bytes>> {
        let rows = self.lock();
        if rows.is_empty() {
            return None;
        }
        rows.get(kind)?.get(key).cloned().map(Some)
    }

    fn keep(&self, kind: &str, key: &Hash, value: Bytes) {
        keep_in(&mut self.lock(), kind, key, value);
    }

    /// The row of `key` as the dry run sees it, with the lock held, so a
    /// swap decided on it cannot overwrite a row another writer of the same
    /// dry run held meanwhile. `inner` is read first, without the lock;
    /// rows held here are never taken out, so a key the overlay lacks
    /// under the lock still has the row read from `inner`.
    async fn read_locked(
        &self,
        kind: &str,
        key: &Hash,
    ) -> Result<(MutexGuard<'_, Rows>, Option<Bytes>)> {
        let stored = match self.overlay(kind, key) {
            Some(_) => None,
            None => self.inner.get_derived(kind, key).await?,
        };
        let rows = self.lock();
        let now = match rows.get(kind).and_then(|m| m.get(key)) {
            Some(v) => Some(v.clone()),
            None => stored,
        };
        Ok((rows, now))
    }

    /// How many rows the dry run held back instead of storing.
    #[cfg(test)]
    pub(crate) fn held(&self) -> usize {
        self.lock().values().map(HashMap::len).sum()
    }
}

fn keep_in(rows: &mut Rows, kind: &str, key: &Hash, value: Bytes) {
    match rows.get_mut(kind) {
        Some(m) => {
            m.insert(*key, value);
        }
        None => {
            rows.insert(kind.to_string(), HashMap::from([(*key, value)]));
        }
    }
}

#[async_trait]
impl MetaStore for DryRunMeta {
    async fn put_changeset(&self, cs: &Changeset) -> Result<ChangesetId> {
        let _ = (cs,);
        Err(refused("put changeset"))
    }

    async fn get_changeset(&self, id: &ChangesetId) -> Result<Option<Changeset>> {
        self.inner.get_changeset(id).await
    }

    async fn get_changesets(&self, ids: &[ChangesetId]) -> Result<Vec<Option<Changeset>>> {
        self.inner.get_changesets(ids).await
    }

    async fn get_parents(&self, ids: &[ChangesetId]) -> Result<Vec<Option<Vec<ChangesetId>>>> {
        self.inner.get_parents(ids).await
    }

    async fn get_changesets_within(
        &self,
        ids: &[ChangesetId],
        budget: usize,
    ) -> Result<Vec<Option<Changeset>>> {
        self.inner.get_changesets_within(ids, budget).await
    }

    async fn list_changesets(
        &self,
        after: Option<ChangesetId>,
        limit: usize,
    ) -> Result<Vec<ChangesetId>> {
        self.inner.list_changesets(after, limit).await
    }

    async fn changesets_with_prefix(
        &self,
        prefix: &IdPrefix,
        limit: usize,
    ) -> Result<Vec<ChangesetId>> {
        self.inner.changesets_with_prefix(prefix, limit).await
    }

    async fn changesets_stored_at(&self, ids: &[ChangesetId]) -> Result<Vec<Option<u64>>> {
        self.inner.changesets_stored_at(ids).await
    }

    async fn get_ref(&self, name: &str) -> Result<Option<ChangesetId>> {
        self.inner.get_ref(name).await
    }

    async fn cas_ref(
        &self,
        name: &str,
        expected: Option<ChangesetId>,
        new: Option<ChangesetId>,
    ) -> Result<bool> {
        let _ = (name, expected, new);
        Err(refused("cas ref"))
    }

    async fn cas_ref_logged(
        &self,
        name: &str,
        expected: Option<ChangesetId>,
        new: Option<ChangesetId>,
        ctx: &RefUpdateContext,
    ) -> Result<bool> {
        let _ = (name, expected, new, ctx);
        Err(refused("cas ref logged"))
    }

    async fn cas_ref_logged_chain(
        &self,
        name: &str,
        expected: Option<ChangesetId>,
        steps: &[RefStep],
    ) -> Result<usize> {
        let _ = (name, expected, steps);
        Err(refused("cas ref logged chain"))
    }

    async fn find_lands(&self, name: &str, ids: &[LandId]) -> Result<Vec<Option<LandRecord>>> {
        self.inner.find_lands(name, ids).await
    }

    async fn delete_changesets(&self, ids: &[ChangesetId], kinds: &[&str]) -> Result<u64> {
        let _ = (ids, kinds);
        Err(refused("delete changesets"))
    }

    async fn delete_derived_keys(&self, kinds: &[&str], keys: &[Hash]) -> Result<u64> {
        let _ = (kinds, keys);
        Err(refused("delete derived keys"))
    }

    async fn delete_derived_values(&self, kind: &str, rows: &[(Hash, Bytes)]) -> Result<u64> {
        let _ = (kind, rows);
        Err(refused("delete derived values"))
    }

    async fn ref_log(
        &self,
        name: Option<&str>,
        before_seq: Option<u64>,
        limit: usize,
    ) -> Result<Vec<RefLogEntry>> {
        self.inner.ref_log(name, before_seq, limit).await
    }

    async fn list_refs(&self) -> Result<BTreeMap<String, ChangesetId>> {
        self.inner.list_refs().await
    }

    async fn list_derived(
        &self,
        kind: &str,
        after: Option<Hash>,
        limit: usize,
    ) -> Result<Vec<(Hash, Bytes)>> {
        self.inner.list_derived(kind, after, limit).await
    }

    async fn list_derived_keys(
        &self,
        kind: &str,
        after: Option<Hash>,
        limit: usize,
    ) -> Result<Vec<Hash>> {
        self.inner.list_derived_keys(kind, after, limit).await
    }

    async fn count_derived(&self, kind: &str) -> Result<u64> {
        self.inner.count_derived(kind).await
    }

    async fn estimate_derived(&self, kind: &str) -> Result<RowCount> {
        self.inner.estimate_derived(kind).await
    }

    async fn delete_derived_step(
        &self,
        kinds: &[&str],
        cursor: Option<&[u8]>,
    ) -> Result<DeleteStep> {
        let _ = (kinds, cursor);
        Err(refused("delete derived step"))
    }

    async fn delete_derived_kind(&self, kind: &str) -> Result<u64> {
        let _ = (kind,);
        Err(refused("delete derived kind"))
    }

    async fn get_derived(&self, kind: &str, key: &Hash) -> Result<Option<Bytes>> {
        if let Some(v) = self.overlay(kind, key) {
            return Ok(v);
        }
        self.inner.get_derived(kind, key).await
    }

    async fn get_derived_many(&self, kind: &str, keys: &[Hash]) -> Result<Vec<Option<Bytes>>> {
        let mut out = self.inner.get_derived_many(kind, keys).await?;
        for (k, v) in keys.iter().zip(out.iter_mut()) {
            if let Some(o) = self.overlay(kind, k) {
                *v = o;
            }
        }
        Ok(out)
    }

    async fn get_derived_kinds(
        &self,
        reads: &[(&str, &[Hash])],
    ) -> Result<Vec<Vec<Option<Bytes>>>> {
        let mut out = self.inner.get_derived_kinds(reads).await?;
        for ((kind, keys), vals) in reads.iter().zip(out.iter_mut()) {
            for (k, v) in keys.iter().zip(vals.iter_mut()) {
                if let Some(o) = self.overlay(kind, k) {
                    *v = o;
                }
            }
        }
        Ok(out)
    }

    async fn derived_present(&self, kind: &str, keys: &[Hash]) -> Result<Vec<bool>> {
        let mut out = self.inner.derived_present(kind, keys).await?;
        for (k, p) in keys.iter().zip(out.iter_mut()) {
            if let Some(o) = self.overlay(kind, k) {
                *p = o.is_some();
            }
        }
        Ok(out)
    }

    async fn put_derived(&self, kind: &str, key: &Hash, value: Bytes) -> Result<()> {
        self.keep(kind, key, value);
        Ok(())
    }

    async fn put_derived_if_absent(&self, kind: &str, key: &Hash, value: Bytes) -> Result<Bytes> {
        let (mut rows, now) = self.read_locked(kind, key).await?;
        match now {
            Some(v) => Ok(v),
            None => {
                keep_in(&mut rows, kind, key, value.clone());
                Ok(value)
            }
        }
    }

    async fn cas_derived(
        &self,
        kind: &str,
        key: &Hash,
        expected: Option<&[u8]>,
        new: Bytes,
    ) -> Result<bool> {
        let (mut rows, now) = self.read_locked(kind, key).await?;
        if now.as_deref() != expected {
            return Ok(false);
        }
        keep_in(&mut rows, kind, key, new);
        Ok(true)
    }

    /// Into the held rows, never forwarded: one read of the keys not held
    /// yet, then every swap decided under the lock, as
    /// [`cas_derived`](Self::cas_derived) decides one.
    async fn cas_derived_many(&self, kind: &str, swaps: &[DerivedSwap]) -> Result<Vec<bool>> {
        check_derived_swaps(swaps)?;
        let unheld: Vec<Hash> = swaps
            .iter()
            .filter(|s| self.overlay(kind, &s.key).is_none())
            .map(|s| s.key)
            .collect();
        let read = if unheld.is_empty() {
            Vec::new()
        } else {
            self.inner.get_derived_many(kind, &unheld).await?
        };
        let stored: HashMap<Hash, Option<Bytes>> = unheld.into_iter().zip(read).collect();
        let mut rows = self.lock();
        let mut won = Vec::with_capacity(swaps.len());
        for s in swaps {
            let now = match rows.get(kind).and_then(|m| m.get(&s.key)) {
                Some(v) => Some(v.clone()),
                None => stored.get(&s.key).cloned().flatten(),
            };
            let take = now == s.expected;
            if take {
                keep_in(&mut rows, kind, &s.key, s.new.clone());
            }
            won.push(take);
        }
        Ok(won)
    }

    async fn put_derived_many(&self, rows: &[DerivedRow]) -> Result<()> {
        for r in rows {
            self.keep(&r.kind, &r.key, r.value.clone());
        }
        Ok(())
    }

    async fn set_write_guard(&self, kind: &str, on: bool) -> Result<WriteGuard> {
        let _ = (kind, on);
        Err(refused("set write guard"))
    }

    async fn write_guard(&self, kind: &str) -> Result<WriteGuard> {
        self.inner.write_guard(kind).await
    }

    async fn put_derived_declared(&self, kind: &str, rows: &[DerivedRow]) -> Result<()> {
        let _ = kind;
        self.put_derived_many(rows).await
    }

    async fn put_changeset_with_derived(
        &self,
        cs: &Changeset,
        rows: &[DerivedRow],
    ) -> Result<ChangesetId> {
        let _ = (cs, rows);
        Err(refused("put changeset with derived"))
    }

    async fn put_changeset_with_derived_if_new(
        &self,
        cs: &Changeset,
        rows: &[DerivedRow],
        if_new: &[DerivedRow],
    ) -> Result<bool> {
        let _ = (cs, rows, if_new);
        Err(refused("put changeset with derived if new"))
    }

    async fn put_changesets_with_derived(
        &self,
        changesets: &[Changeset],
        rows: &[DerivedRow],
    ) -> Result<()> {
        let _ = (changesets, rows);
        Err(refused("put changesets with derived"))
    }

    async fn put_changesets_with_derived_if_new(
        &self,
        changesets: &[Changeset],
        rows: &[DerivedRow],
        if_new: &[(ChangesetId, DerivedRow)],
    ) -> Result<Vec<ChangesetId>> {
        let _ = (changesets, rows, if_new);
        Err(refused("put changesets with derived if new"))
    }

    fn supports_leases(&self) -> bool {
        self.inner.supports_leases()
    }

    fn view_base(&self) -> Option<Arc<dyn MetaStore>> {
        // A wrapper must not forward it (see the trait).
        None
    }

    async fn lease(&self, key: &LeaseKey, timing: LeaseTiming) -> Result<Option<Lease>> {
        self.inner.lease(key, timing).await
    }

    async fn acquire_lease(&self, claim: &LeaseClaim<'_>, timing: LeaseTiming) -> Result<Lease> {
        let _ = (claim, timing);
        Err(refused("acquire lease"))
    }

    async fn renew_leases(
        &self,
        holder: &str,
        held: &[(LeaseKey, u64)],
        timing: LeaseTiming,
    ) -> Result<Vec<Option<std::time::Duration>>> {
        let _ = (holder, held, timing);
        Err(refused("renew leases"))
    }

    async fn release_lease(&self, key: &LeaseKey, holder: &str, epoch: u64) -> Result<bool> {
        let _ = (key, holder, epoch);
        Err(refused("release lease"))
    }

    async fn schema_version(&self) -> Result<Option<u64>> {
        self.inner.schema_version().await
    }

    fn coord_store(&self) -> Option<Arc<dyn leep_core::coord::CoordStore>> {
        None
    }

    fn identity_store(&self) -> Option<Arc<dyn leep_core::agent::IdentityStore>> {
        None
    }

    fn supports_stored_at(&self) -> bool {
        self.inner.supports_stored_at()
    }

    fn supports_review_requests(&self) -> bool {
        self.inner.supports_review_requests()
    }

    async fn put_review_request(&self, req: &NewReviewRequest) -> Result<ReviewRequest> {
        let _ = (req,);
        Err(refused("put review request"))
    }

    async fn get_review_request(&self, id: u64) -> Result<Option<ReviewRequest>> {
        self.inner.get_review_request(id).await
    }

    async fn list_review_requests(
        &self,
        filter: &ReviewRequestFilter,
    ) -> Result<Vec<ReviewRequest>> {
        self.inner.list_review_requests(filter).await
    }

    async fn close_review_request(
        &self,
        id: u64,
        state: ReviewRequestState,
        landed_as: Option<ChangesetId>,
        closed: i64,
    ) -> Result<bool> {
        let _ = (id, state, landed_as, closed);
        Err(refused("close review request"))
    }
}

/// The blob store of a dry run: blobs written here are read back, never
/// stored. A blob `inner` already holds is not held again, so a derive
/// that rewrites stored nodes costs no memory; the rest are held for the
/// life of the handle, with no bound, so a dry run is for one operator
/// command, not a server's lifetime.
pub(crate) struct DryRunBlobs {
    inner: Arc<dyn BlobStore>,
    blobs: Mutex<HashMap<Hash, Bytes>>,
}

impl DryRunBlobs {
    pub(crate) fn new(inner: Arc<dyn BlobStore>) -> Self {
        DryRunBlobs {
            inner,
            blobs: Mutex::new(HashMap::new()),
        }
    }

    fn held(&self, hash: &Hash) -> Option<Bytes> {
        self.blobs
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .get(hash)
            .cloned()
    }

    fn keep(&self, hash: Hash, data: Bytes) {
        self.blobs
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .insert(hash, data);
    }

    /// How many blobs the dry run held back instead of storing.
    #[cfg(test)]
    pub(crate) fn count(&self) -> usize {
        self.blobs.lock().unwrap_or_else(|e| e.into_inner()).len()
    }
}

#[async_trait]
impl BlobStore for DryRunBlobs {
    async fn put(&self, data: Bytes) -> Result<Hash> {
        let hash = Hash::of_blob(&data);
        self.put_with_hash(hash, data).await?;
        Ok(hash)
    }

    async fn put_with_hash(&self, hash: Hash, data: Bytes) -> Result<()> {
        if !self.inner.contains(&hash).await? {
            self.keep(hash, data);
        }
        Ok(())
    }

    async fn put_many(&self, items: Vec<(Hash, Bytes)>) -> Result<Vec<Hash>> {
        let hashes: Vec<Hash> = items.iter().map(|(h, _)| *h).collect();
        let stored = self.inner.contains_many(&hashes).await?;
        for ((h, d), s) in items.into_iter().zip(stored) {
            if !s {
                self.keep(h, d);
            }
        }
        Ok(hashes)
    }

    async fn get(&self, hash: &Hash) -> Result<Option<Bytes>> {
        match self.held(hash) {
            Some(b) => Ok(Some(b)),
            None => self.inner.get(hash).await,
        }
    }

    /// As [`get`](Self::get): what is held here first, then `inner` for the
    /// rest.
    async fn get_many(&self, hashes: &[Hash]) -> Result<Vec<Option<Bytes>>> {
        let mut out: Vec<Option<Bytes>> = hashes.iter().map(|h| self.held(h)).collect();
        let rest: Vec<Hash> = hashes
            .iter()
            .zip(&out)
            .filter(|(_, v)| v.is_none())
            .map(|(h, _)| *h)
            .collect();
        if rest.is_empty() {
            return Ok(out);
        }
        let mut got = self.inner.get_many(&rest).await?.into_iter();
        for v in out.iter_mut().filter(|v| v.is_none()) {
            *v = got.next().flatten();
        }
        Ok(out)
    }

    async fn contains(&self, hash: &Hash) -> Result<bool> {
        Ok(self.held(hash).is_some() || self.inner.contains(hash).await?)
    }

    async fn warm(&self) -> Result<()> {
        self.inner.warm().await
    }

    async fn get_stored(&self, hash: &Hash) -> Result<Option<Bytes>> {
        match self.held(hash) {
            Some(b) => Ok(Some(b)),
            None => self.inner.get_stored(hash).await,
        }
    }

    async fn get_exact(&self, hash: &Hash) -> Result<Option<Bytes>> {
        match self.held(hash) {
            Some(b) => Ok(Some(b)),
            None => self.inner.get_exact(hash).await,
        }
    }

    async fn contains_many(&self, hashes: &[Hash]) -> Result<Vec<bool>> {
        let mut out = self.inner.contains_many(hashes).await?;
        for (h, c) in hashes.iter().zip(out.iter_mut()) {
            *c = *c || self.held(h).is_some();
        }
        Ok(out)
    }

    async fn flush(&self, named: &[Hash]) -> Result<()> {
        let _ = named;
        Ok(())
    }

    async fn flush_blobs(&self, hashes: &[Hash]) -> Result<()> {
        let _ = hashes;
        Ok(())
    }

    async fn list_page(&self, after: Option<Hash>, limit: usize) -> Result<Vec<BlobMeta>> {
        self.inner.list_page(after, limit).await
    }

    async fn delete(&self, hash: &Hash) -> Result<()> {
        let _ = hash;
        Err(refused("delete a blob"))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use leep_core::memory::{MemoryBlobStore, MemoryMetaStore};

    fn key(n: u8) -> Hash {
        Hash([n; 32])
    }

    #[tokio::test]
    async fn derived_rows_and_blobs_are_read_back_and_never_stored() {
        let meta = Arc::new(MemoryMetaStore::new());
        meta.put_derived("k", &key(1), Bytes::from_static(b"stored"))
            .await
            .unwrap();
        let dry = DryRunMeta::new(meta.clone());
        dry.put_derived("k", &key(2), Bytes::from_static(b"held"))
            .await
            .unwrap();
        assert!(dry
            .cas_derived("k", &key(1), Some(b"stored"), Bytes::from_static(b"new"))
            .await
            .unwrap());
        assert!(!dry
            .cas_derived("k", &key(3), Some(b"x"), Bytes::from_static(b"y"))
            .await
            .unwrap());
        let got = dry
            .get_derived_many("k", &[key(1), key(2), key(3)])
            .await
            .unwrap();
        assert_eq!(
            got,
            vec![
                Some(Bytes::from_static(b"new")),
                Some(Bytes::from_static(b"held")),
                None
            ]
        );
        assert_eq!(
            dry.derived_present("k", &[key(2), key(3)]).await.unwrap(),
            vec![true, false]
        );
        assert_eq!(dry.held(), 2);
        // The store underneath is as it was.
        assert_eq!(
            meta.get_derived_many("k", &[key(1), key(2)]).await.unwrap(),
            vec![Some(Bytes::from_static(b"stored")), None]
        );

        let blobs = Arc::new(MemoryBlobStore::new());
        let dry = DryRunBlobs::new(blobs.clone());
        let h = dry.put(Bytes::from_static(b"node")).await.unwrap();
        assert_eq!(dry.get(&h).await.unwrap().as_deref(), Some(&b"node"[..]));
        assert_eq!(dry.contains_many(&[h]).await.unwrap(), vec![true]);
        assert_eq!(dry.count(), 1);
        assert!(blobs.get(&h).await.unwrap().is_none());
        assert!(dry.delete(&h).await.is_err());
    }

    /// Swaps racing on one key of a dry run, each reading the store first
    /// (the budget store yields before every call): one wins, as on a
    /// store, and every `put_derived_if_absent` answers the one row kept.
    #[tokio::test]
    async fn racing_swaps_have_one_winner() {
        let budget = leep_testkit::budget::Budget::new(
            Arc::new(MemoryBlobStore::new()),
            Arc::new(MemoryMetaStore::new()),
        );
        budget.start();
        let dry = DryRunMeta::new(budget.clone());
        let (k1, k2) = (key(1), key(2));
        let swaps = (0..8u8).map(|i| dry.cas_derived("k", &k1, None, Bytes::from(vec![i])));
        let won = futures_util::future::join_all(swaps).await;
        let winners: Vec<usize> = (0..8).filter(|&i| *won[i].as_ref().unwrap()).collect();
        assert_eq!(winners.len(), 1, "{won:?}");
        assert_eq!(
            dry.get_derived("k", &key(1)).await.unwrap(),
            Some(Bytes::from(vec![winners[0] as u8]))
        );
        let puts = (0..8u8).map(|i| dry.put_derived_if_absent("k", &k2, Bytes::from(vec![i])));
        let kept: Vec<Bytes> = futures_util::future::join_all(puts)
            .await
            .into_iter()
            .map(|r| r.unwrap())
            .collect();
        assert!(kept.iter().all(|v| *v == kept[0]), "{kept:?}");
        assert_eq!(
            dry.get_derived("k", &key(2)).await.unwrap(),
            Some(kept[0].clone())
        );
        budget.stop();
    }

    /// A batch of swaps lands in the held rows, each decided as
    /// `cas_derived` decides one, and the store underneath is not written;
    /// a key given twice is refused.
    #[tokio::test]
    async fn a_batch_of_swaps_is_held() {
        let meta = Arc::new(MemoryMetaStore::new());
        meta.put_derived("k", &key(1), Bytes::from_static(b"stored"))
            .await
            .unwrap();
        let dry = DryRunMeta::new(meta.clone());
        dry.put_derived("k", &key(2), Bytes::from_static(b"held"))
            .await
            .unwrap();
        let swap = |k: u8, e: Option<&'static [u8]>, n: &'static [u8]| DerivedSwap {
            key: key(k),
            expected: e.map(Bytes::from_static),
            new: Bytes::from_static(n),
        };
        let won = dry
            .cas_derived_many(
                "k",
                &[
                    swap(1, Some(b"stored"), b"1"),
                    swap(2, Some(b"held"), b"2"),
                    swap(3, None, b"3"),
                    swap(4, Some(b"x"), b"4"),
                    swap(5, None, b"5"),
                ],
            )
            .await
            .unwrap();
        assert_eq!(won, [true, true, true, false, true]);
        // From the stored row or from a held one: a stale expectation loses.
        let won = dry
            .cas_derived_many("k", &[swap(1, Some(b"stored"), b"x"), swap(3, None, b"x")])
            .await
            .unwrap();
        assert_eq!(won, [false, false]);
        let keys: Vec<Hash> = (1..=5).map(key).collect();
        assert_eq!(
            dry.get_derived_many("k", &keys).await.unwrap(),
            vec![
                Some(Bytes::from_static(b"1")),
                Some(Bytes::from_static(b"2")),
                Some(Bytes::from_static(b"3")),
                None,
                Some(Bytes::from_static(b"5")),
            ]
        );
        assert_eq!(
            meta.get_derived_many("k", &keys).await.unwrap(),
            vec![Some(Bytes::from_static(b"stored")), None, None, None, None]
        );
        let twice = [swap(6, None, b"a"), swap(6, None, b"b")];
        assert!(matches!(
            dry.cas_derived_many("k", &twice).await,
            Err(Error::Invalid(_))
        ));
        assert!(dry.get_derived("k", &key(6)).await.unwrap().is_none());
    }

    /// A blob the store underneath holds is not held again; one it lacks is.
    #[tokio::test]
    async fn a_stored_blob_is_not_held() {
        let blobs = Arc::new(MemoryBlobStore::new());
        let stored = blobs.put(Bytes::from_static(b"stored")).await.unwrap();
        let dry = DryRunBlobs::new(blobs.clone());
        assert_eq!(
            dry.put(Bytes::from_static(b"stored")).await.unwrap(),
            stored
        );
        let got = dry
            .put_many(vec![
                (stored, Bytes::from_static(b"stored")),
                (Hash::of_blob(b"new"), Bytes::from_static(b"new")),
            ])
            .await
            .unwrap();
        assert_eq!(got, vec![stored, Hash::of_blob(b"new")]);
        assert_eq!(dry.count(), 1);
        assert_eq!(
            dry.get_many(&[stored, Hash::of_blob(b"new"), key(9)])
                .await
                .unwrap(),
            vec![
                Some(Bytes::from_static(b"stored")),
                Some(Bytes::from_static(b"new")),
                None
            ]
        );
    }

    /// The row store under the view is a dry run too, holding its rows
    /// with the view's: a write through either reaches no store and is
    /// read back through both.
    #[tokio::test]
    async fn the_row_store_of_a_dry_run_stores_nothing() {
        let r = crate::tests::repo();
        let dry = r.dry_run();
        dry.row_meta()
            .put_derived("k", &key(1), Bytes::from_static(b"row"))
            .await
            .unwrap();
        dry.meta()
            .put_derived("k", &key(2), Bytes::from_static(b"view"))
            .await
            .unwrap();
        for m in [dry.meta(), dry.row_meta()] {
            assert_eq!(
                m.get_derived_many("k", &[key(1), key(2)]).await.unwrap(),
                vec![
                    Some(Bytes::from_static(b"row")),
                    Some(Bytes::from_static(b"view"))
                ]
            );
        }
        for m in [r.meta(), r.row_meta()] {
            assert_eq!(
                m.get_derived_many("k", &[key(1), key(2)]).await.unwrap(),
                vec![None, None]
            );
        }
    }

    #[tokio::test]
    async fn a_write_of_history_is_refused() {
        let meta = Arc::new(MemoryMetaStore::new());
        let dry = DryRunMeta::new(meta.clone());
        let cs = Changeset {
            parents: vec![],
            author: "t".into(),
            timestamp: 1,
            message: "m".into(),
            changes: BTreeMap::new(),
            extra: BTreeMap::new(),
        };
        let e = dry.put_changeset(&cs).await.unwrap_err().to_string();
        assert!(e.contains("a dry run writes nothing"), "{e}");
        assert!(dry.cas_ref("main", None, Some(cs.id())).await.is_err());
        assert!(dry.delete_derived_keys(&["k"], &[key(1)]).await.is_err());
        assert!(meta.list_changesets(None, 10).await.unwrap().is_empty());
        assert!(meta.get_ref("main").await.unwrap().is_none());
    }
}
