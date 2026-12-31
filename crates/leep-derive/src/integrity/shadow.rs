//! Read-only views of the stores, so verification can run the real derivation
//! code without writing anything.
//!
//! Derivation writes as it goes (tree nodes, history nodes, missing rows). A
//! shadow lets those writes land in memory instead, and lets the verifier
//! substitute a recomputed row for a damaged one so that later checks are made
//! against the truth, not against the damage they would otherwise inherit.

use std::collections::{BTreeMap, HashMap};
use std::sync::{Arc, Mutex};

use async_trait::async_trait;
use bytes::Bytes;
use leep_core::store::WriteGuard;
use leep_core::{
    BlobMeta, BlobStore, Changeset, ChangesetId, DeleteStep, DerivedRow, Error, Hash, MetaStore,
    RefLogEntry, RefUpdateContext, Result,
};

fn read_only() -> Error {
    Error::Other("read-only store".into())
}

/// A meta store whose derived rows can be overridden and whose derived writes
/// stay in memory. Changesets and refs cannot be written at all.
pub(crate) struct ShadowMeta {
    inner: Arc<dyn MetaStore>,
    over: Mutex<HashMap<(String, Hash), Bytes>>,
    /// A kind whose rows are read by key only from what was written here,
    /// never from `inner`.
    own: Option<&'static str>,
}

impl ShadowMeta {
    pub fn new(inner: Arc<dyn MetaStore>) -> Arc<Self> {
        Arc::new(ShadowMeta {
            inner,
            over: Mutex::default(),
            own: None,
        })
    }

    /// A shadow whose rows of `kind` are only those written to it: a
    /// derivation through it starts from none of the store's, and can still
    /// go on from what it wrote itself.
    pub fn owning(inner: Arc<dyn MetaStore>, kind: &'static str) -> Arc<Self> {
        Arc::new(ShadowMeta {
            inner,
            over: Mutex::default(),
            own: Some(kind),
        })
    }

    /// Forget every row written or set here.
    pub fn clear(&self) {
        self.over.lock().unwrap().clear();
    }

    /// How many rows were written or set here.
    pub fn rows(&self) -> usize {
        self.over.lock().unwrap().len()
    }

    /// Make reads of `(kind, key)` return `value` from now on.
    pub fn set(&self, kind: &str, key: &Hash, value: Bytes) {
        self.over
            .lock()
            .unwrap()
            .insert((kind.to_string(), *key), value);
    }

    /// The overriding row of each key, and the keys without one.
    fn overrides(&self, kind: &str, keys: &[Hash]) -> (Vec<Option<Bytes>>, Vec<Hash>) {
        let over = self.over.lock().unwrap();
        if self.own == Some(kind) {
            let rows = keys
                .iter()
                .map(|key| over.get(&(kind.to_string(), *key)).cloned())
                .collect();
            return (rows, Vec::new());
        }
        if over.is_empty() {
            return (vec![None; keys.len()], keys.to_vec());
        }
        let mut probe = (kind.to_string(), Hash([0; 32]));
        let mut rest = Vec::new();
        let rows = keys
            .iter()
            .map(|key| {
                probe.1 = *key;
                let row = over.get(&probe).cloned();
                if row.is_none() {
                    rest.push(*key);
                }
                row
            })
            .collect();
        (rows, rest)
    }
}

/// Put `got`, the answers for the slots of `rows` still empty, in their
/// places, in order.
fn fill<T>(rows: &mut [Option<T>], got: Vec<Option<T>>, asked: usize) -> Result<()> {
    if got.len() != asked {
        return Err(Error::Storage(format!(
            "a batched read answered {} of {asked} keys",
            got.len()
        )));
    }
    let empty = rows.iter_mut().filter(|r| r.is_none());
    for (slot, row) in empty.zip(got) {
        *slot = row;
    }
    Ok(())
}

#[async_trait]
impl MetaStore for ShadowMeta {
    async fn put_changeset(&self, _: &Changeset) -> Result<ChangesetId> {
        Err(read_only())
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

    async fn get_ref(&self, name: &str) -> Result<Option<ChangesetId>> {
        self.inner.get_ref(name).await
    }

    async fn cas_ref_logged(
        &self,
        _: &str,
        _: Option<ChangesetId>,
        _: Option<ChangesetId>,
        _: &RefUpdateContext,
    ) -> Result<bool> {
        Err(read_only())
    }

    async fn find_lands(
        &self,

        name: &str,

        ids: &[leep_core::LandId],
    ) -> Result<Vec<Option<leep_core::LandRecord>>> {
        self.inner.find_lands(name, ids).await
    }

    fn supports_stored_at(&self) -> bool {
        self.inner.supports_stored_at()
    }

    async fn changesets_stored_at(&self, ids: &[ChangesetId]) -> Result<Vec<Option<u64>>> {
        self.inner.changesets_stored_at(ids).await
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

    async fn get_derived(&self, kind: &str, key: &Hash) -> Result<Option<Bytes>> {
        if let Some(v) = self.over.lock().unwrap().get(&(kind.to_string(), *key)) {
            return Ok(Some(v.clone()));
        }
        if self.own == Some(kind) {
            return Ok(None);
        }
        self.inner.get_derived(kind, key).await
    }

    async fn get_derived_many(&self, kind: &str, keys: &[Hash]) -> Result<Vec<Option<Bytes>>> {
        let (mut rows, rest) = self.overrides(kind, keys);
        if !rest.is_empty() {
            let got = self.inner.get_derived_many(kind, &rest).await?;
            fill(&mut rows, got, rest.len())?;
        }
        Ok(rows)
    }

    async fn get_derived_kinds(
        &self,
        reads: &[(&str, &[Hash])],
    ) -> Result<Vec<Vec<Option<Bytes>>>> {
        let (mut out, rest): (Vec<_>, Vec<_>) = reads
            .iter()
            .map(|(kind, keys)| self.overrides(kind, keys))
            .unzip();
        let asked: Vec<(&str, &[Hash])> = reads
            .iter()
            .zip(&rest)
            .map(|((kind, _), keys)| (*kind, keys.as_slice()))
            .collect();
        let got = self.inner.get_derived_kinds(&asked).await?;
        if got.len() != reads.len() {
            return Err(Error::Storage("get_derived_kinds answered short".into()));
        }
        for ((rows, got), asked) in out.iter_mut().zip(got).zip(&rest) {
            fill(rows, got, asked.len())?;
        }
        Ok(out)
    }

    async fn put_derived(&self, kind: &str, key: &Hash, value: Bytes) -> Result<()> {
        self.set(kind, key, value);
        Ok(())
    }

    /// A swap coordinates writers of the real store; verification is not one.
    async fn cas_derived(&self, _: &str, _: &Hash, _: Option<&[u8]>, _: Bytes) -> Result<bool> {
        Err(read_only())
    }

    async fn delete_derived_step(&self, _: &[&str], _: Option<&[u8]>) -> Result<DeleteStep> {
        Err(read_only())
    }

    /// The real store's answer: the trait's default would claim no guard.
    async fn write_guard(&self, kind: &str) -> Result<WriteGuard> {
        self.inner.write_guard(kind).await
    }

    /// Setting a guard is a write to the real store, which verification never
    /// makes.
    async fn set_write_guard(&self, _: &str, _: bool) -> Result<WriteGuard> {
        Err(read_only())
    }

    /// In memory like any derived write; the declaration is for the real
    /// store's guard, which these rows never reach.
    async fn put_derived_declared(&self, _: &str, rows: &[DerivedRow]) -> Result<()> {
        for r in rows {
            self.set(&r.kind, &r.key, r.value.clone());
        }
        Ok(())
    }
}

/// A blob store whose writes stay in memory until [`ShadowBlobs::clear`].
pub(crate) struct ShadowBlobs {
    inner: Arc<dyn BlobStore>,
    writes: Mutex<HashMap<Hash, Bytes>>,
}

impl ShadowBlobs {
    pub fn new(inner: Arc<dyn BlobStore>) -> Arc<Self> {
        Arc::new(ShadowBlobs {
            inner,
            writes: Mutex::default(),
        })
    }

    /// Forget what was "written", which only recomputation produced.
    pub fn clear(&self) {
        self.writes.lock().unwrap().clear();
    }
}

#[async_trait]
impl BlobStore for ShadowBlobs {
    async fn put_with_hash(&self, hash: Hash, data: Bytes) -> Result<()> {
        self.writes.lock().unwrap().insert(hash, data);
        Ok(())
    }

    async fn get(&self, hash: &Hash) -> Result<Option<Bytes>> {
        if let Some(b) = self.writes.lock().unwrap().get(hash) {
            return Ok(Some(b.clone()));
        }
        self.inner.get(hash).await
    }

    async fn get_many(&self, hashes: &[Hash]) -> Result<Vec<Option<Bytes>>> {
        let (mut blobs, rest) = {
            let writes = self.writes.lock().unwrap();
            let blobs: Vec<Option<Bytes>> = hashes.iter().map(|h| writes.get(h).cloned()).collect();
            let rest: Vec<Hash> = (hashes.iter().zip(&blobs))
                .filter(|(_, b)| b.is_none())
                .map(|(h, _)| *h)
                .collect();
            (blobs, rest)
        };
        if !rest.is_empty() {
            let got = self.inner.get_many(&rest).await?;
            fill(&mut blobs, got, rest.len())?;
        }
        Ok(blobs)
    }

    async fn contains(&self, hash: &Hash) -> Result<bool> {
        if self.writes.lock().unwrap().contains_key(hash) {
            return Ok(true);
        }
        self.inner.contains(hash).await
    }

    async fn get_exact(&self, hash: &Hash) -> Result<Option<Bytes>> {
        if let Some(b) = self.writes.lock().unwrap().get(hash) {
            return Ok(Some(b.clone()));
        }
        self.inner.get_exact(hash).await
    }

    async fn list_page(&self, after: Option<Hash>, limit: usize) -> Result<Vec<BlobMeta>> {
        self.inner.list_page(after, limit).await
    }

    async fn delete(&self, _: &Hash) -> Result<()> {
        Err(read_only())
    }
}

#[cfg(test)]
mod tests {
    use leep_core::memory::{MemoryBlobStore, MemoryMetaStore};
    use leep_core::review::REVIEW_KIND;

    use super::*;

    /// The guard reads as the real store's; setting it and declared writes
    /// leave the real store alone.
    #[tokio::test]
    async fn guard_reads_pass_through_and_writes_stay_in_memory() {
        let inner = Arc::new(MemoryMetaStore::new());
        let shadow = ShadowMeta::new(inner.clone());
        let real = inner.write_guard(REVIEW_KIND).await.unwrap();
        assert_ne!(real, WriteGuard::Unsupported);
        assert_eq!(shadow.write_guard(REVIEW_KIND).await.unwrap(), real);
        assert!(shadow.set_write_guard(REVIEW_KIND, false).await.is_err());
        assert_eq!(inner.write_guard(REVIEW_KIND).await.unwrap(), real);

        let key = Hash([9; 32]);
        let row = DerivedRow {
            kind: REVIEW_KIND.into(),
            key,
            value: Bytes::from_static(b"r"),
        };
        shadow
            .put_derived_declared(REVIEW_KIND, &[row])
            .await
            .unwrap();
        assert_eq!(
            shadow
                .get_derived(REVIEW_KIND, &key)
                .await
                .unwrap()
                .as_deref(),
            Some(&b"r"[..])
        );
        assert_eq!(inner.get_derived(REVIEW_KIND, &key).await.unwrap(), None);
    }

    /// A batch answers as its single reads do, in order, with overriding
    /// and stored values, absent keys and repeats mixed.
    #[tokio::test]
    async fn batched_reads_answer_as_single_reads_do() {
        let key = |n: u8| Hash([n; 32]);
        let text = |s: &'static str| Bytes::from_static(s.as_bytes());
        let inner = Arc::new(MemoryMetaStore::new());
        for (n, v) in [(1, "stored 1"), (2, "stored 2"), (4, "stored 4")] {
            inner.put_derived("k", &key(n), text(v)).await.unwrap();
        }
        inner.put_derived("j", &key(1), text("j 1")).await.unwrap();
        let shadow = ShadowMeta::new(inner);
        let keys = [4, 2, 3, 1, 5, 2].map(key);
        for overridden in [false, true] {
            if overridden {
                shadow.set("k", &key(2), text("other 2"));
                shadow.set("k", &key(3), text("other 3"));
            }
            let mut single = Vec::new();
            for k in &keys {
                single.push(shadow.get_derived("k", k).await.unwrap());
            }
            assert_eq!(shadow.get_derived_many("k", &keys).await.unwrap(), single);
            let one = [key(1)];
            let reads: [(&str, &[Hash]); 3] = [("k", &keys), ("k", &[]), ("j", &one)];
            assert_eq!(
                shadow.get_derived_kinds(&reads).await.unwrap(),
                [single, vec![], vec![Some(text("j 1"))]]
            );
        }

        let blobs = Arc::new(MemoryBlobStore::new());
        let stored = blobs.put(text("stored")).await.unwrap();
        let shadow = ShadowBlobs::new(blobs);
        let written = shadow.put(text("written")).await.unwrap();
        assert_eq!(
            shadow
                .get_many(&[written, key(9), stored, written])
                .await
                .unwrap(),
            [
                Some(text("written")),
                None,
                Some(text("stored")),
                Some(text("written"))
            ]
        );
    }
}
