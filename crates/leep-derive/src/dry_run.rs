//! A dry-run handle (`Repo::dry_run`): the same stores and caches, with
//! every write held in memory. Derived rows and blobs a read derives on
//! the way (a missing `root_tree` row, the nodes of a tree created without
//! them, ADR 0069) are kept here and read back, so the reads go on as they
//! would; nothing reaches the stores. A write that is not a cache of
//! history (a changeset, a ref, a lease, a deletion) is refused: a dry run
//! that tried one has a bug.

use std::collections::{BTreeMap, HashMap};
use std::sync::{Arc, Mutex};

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

/// The metadata store of a dry run: reads fall through to `inner` after the
/// derived rows written here.
pub(crate) struct DryRunMeta {
    inner: Arc<dyn MetaStore>,
    rows: Mutex<HashMap<(String, Hash), Bytes>>,
}

impl DryRunMeta {
    pub(crate) fn new(inner: Arc<dyn MetaStore>) -> Self {
        DryRunMeta {
            inner,
            rows: Mutex::new(HashMap::new()),
        }
    }

    /// The row written here, if any: `Some(Some(v))`.
    fn overlay(&self, kind: &str, key: &Hash) -> Option<Option<Bytes>> {
        let rows = self.rows.lock().unwrap_or_else(|e| e.into_inner());
        rows.get(&(kind.to_string(), *key)).cloned().map(Some)
    }

    fn keep(&self, kind: &str, key: &Hash, value: Bytes) {
        let mut rows = self.rows.lock().unwrap_or_else(|e| e.into_inner());
        rows.insert((kind.to_string(), *key), value);
    }

    /// How many rows the dry run held back instead of storing.
    #[cfg(test)]
    pub(crate) fn held(&self) -> usize {
        self.rows.lock().unwrap_or_else(|e| e.into_inner()).len()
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
        match self.get_derived(kind, key).await? {
            Some(v) => Ok(v),
            None => {
                self.keep(kind, key, value.clone());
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
        let now = self.get_derived(kind, key).await?;
        if now.as_deref() != expected {
            return Ok(false);
        }
        self.keep(kind, key, new);
        Ok(true)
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
/// stored.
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
        self.keep(hash, data);
        Ok(hash)
    }

    async fn put_with_hash(&self, hash: Hash, data: Bytes) -> Result<()> {
        self.keep(hash, data);
        Ok(())
    }

    async fn put_many(&self, items: Vec<(Hash, Bytes)>) -> Result<Vec<Hash>> {
        let mut out = Vec::with_capacity(items.len());
        for (h, d) in items {
            self.keep(h, d);
            out.push(h);
        }
        Ok(out)
    }

    async fn get(&self, hash: &Hash) -> Result<Option<Bytes>> {
        match self.held(hash) {
            Some(b) => Ok(Some(b)),
            None => self.inner.get(hash).await,
        }
    }

    async fn get_many(&self, hashes: &[Hash]) -> Result<Vec<Option<Bytes>>> {
        let mut out = self.inner.get_many(hashes).await?;
        for (h, v) in hashes.iter().zip(out.iter_mut()) {
            if v.is_none() {
                *v = self.held(h);
            }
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
