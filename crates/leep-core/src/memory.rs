//! In-memory stores for tests and single-process use.

use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::ops::Bound;
use std::sync::{Arc, Mutex};

use async_trait::async_trait;
use bytes::Bytes;

use crate::prefix::IdPrefix;
use crate::review_index::{complete_key, Complete, REVIEW_INDEX_COMPLETE_KIND};
use crate::review_request::{
    NewReviewRequest, ReviewRequest, ReviewRequestFilter, ReviewRequestState,
};
use crate::store::{
    check_close_state, check_land_key, check_ref_chain, land_id_taken, lease_remaining_ms,
    unix_now, BlobMeta, DeleteStep, DerivedRow, LandId, LandRecord, Lease, LeaseClaim, LeaseKey,
    LeaseTiming, RefLogEntry, RefStep, RefUpdateContext, WriteGuard,
};
use crate::{BlobStore, Changeset, ChangesetId, Error, Hash, MetaStore, Result};

pub use crate::coord_memory::{
    check_coord_contract, check_events_contract, check_notes_contract, CoordFaults,
    MemoryCoordStore,
};

/// Unix seconds now, for blob modification times.
fn now_secs() -> i64 {
    unix_now()
}

struct Entry {
    data: Bytes,
    modified: Option<i64>,
}

#[derive(Default)]
pub struct MemoryBlobStore {
    blobs: Mutex<BTreeMap<Hash, Entry>>,
}

impl MemoryBlobStore {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn len(&self) -> usize {
        self.blobs.lock().unwrap().len()
    }

    pub fn is_empty(&self) -> bool {
        self.len() == 0
    }

    /// Override a blob's modification time (`None` = unknown), for tests of
    /// age-based behaviour. Returns false if the blob is absent.
    pub fn set_modified(&self, hash: &Hash, modified: Option<i64>) -> bool {
        match self.blobs.lock().unwrap().get_mut(hash) {
            Some(e) => {
                e.modified = modified;
                true
            }
            None => false,
        }
    }
}

#[async_trait]
impl BlobStore for MemoryBlobStore {
    async fn put_with_hash(&self, hash: Hash, data: Bytes) -> Result<()> {
        let now = Some(now_secs());
        self.blobs
            .lock()
            .unwrap()
            .entry(hash)
            .and_modify(|e| e.modified = now)
            .or_insert(Entry {
                data,
                modified: now,
            });
        Ok(())
    }

    async fn get(&self, hash: &Hash) -> Result<Option<Bytes>> {
        Ok(self.blobs.lock().unwrap().get(hash).map(|e| e.data.clone()))
    }

    async fn get_stored(&self, hash: &Hash) -> Result<Option<Bytes>> {
        self.get(hash).await
    }

    async fn list_page(&self, after: Option<Hash>, limit: usize) -> Result<Vec<BlobMeta>> {
        let lower = after.map_or(Bound::Unbounded, Bound::Excluded);
        Ok(self
            .blobs
            .lock()
            .unwrap()
            .range((lower, Bound::Unbounded))
            .take(limit)
            .map(|(h, e)| BlobMeta {
                hash: *h,
                size: e.data.len() as u64,
                modified: e.modified,
            })
            .collect())
    }

    async fn delete(&self, hash: &Hash) -> Result<()> {
        self.blobs.lock().unwrap().remove(hash);
        Ok(())
    }
}

pub struct MemoryMetaStore {
    changesets: Mutex<BTreeMap<ChangesetId, Changeset>>,
    /// When each changeset was first stored; written under the
    /// `changesets` lock.
    stored_at: Mutex<HashMap<ChangesetId, u64>>,
    refs: Mutex<Refs>,
    derived: Mutex<BTreeMap<(String, Hash), Bytes>>,
    leases: Mutex<BTreeMap<LeaseKey, LeaseRow>>,
    lease_clock: LeaseClock,
    review_requests: Mutex<BTreeMap<u64, ReviewRequest>>,
    /// Sessions (ADR 0095), handed out by `coord_store`.
    coord: Arc<MemoryCoordStore>,
    /// Delegated identities (ADR 0112), handed out by `identity_store`.
    identities: Arc<crate::agent::MemoryIdentityStore>,
    /// The kinds whose write guard was removed. Guards start set and refuse
    /// nothing: no older process can write to this store (ADR 0128).
    unguarded: Mutex<BTreeSet<String>>,
}

/// Empty, but for the marker of the review index (ADR 0128): every review
/// stored here comes from this version, so its row is never missing.
impl Default for MemoryMetaStore {
    fn default() -> Self {
        let marker = (REVIEW_INDEX_COMPLETE_KIND.to_string(), complete_key());
        let complete = Bytes::from(Complete::default().encode());
        MemoryMetaStore {
            changesets: Default::default(),
            stored_at: Default::default(),
            refs: Default::default(),
            derived: Mutex::new(BTreeMap::from([(marker, complete)])),
            leases: Default::default(),
            lease_clock: Default::default(),
            review_requests: Default::default(),
            coord: Default::default(),
            identities: Default::default(),
            unguarded: Default::default(),
        }
    }
}

/// The clock land leases are judged by, in milliseconds. The system clock
/// unless a test supplies one (for example tokio's, so a paused runtime
/// moves leases along with its timers).
#[derive(Clone, Default)]
struct LeaseClock(Option<Arc<dyn Fn() -> i64 + Send + Sync>>);

impl LeaseClock {
    fn now(&self) -> i64 {
        match &self.0 {
            Some(f) => f(),
            None => std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map_or(0, |d| d.as_millis() as i64),
        }
    }
}

#[derive(Clone)]
struct LeaseRow {
    holder: String,
    address: String,
    protocol: u32,
    meta: String,
    epoch: u64,
    renewed_at: i64,
    expires_at: i64,
}

impl LeaseRow {
    fn lease(&self, key: &LeaseKey, now: i64, timing: LeaseTiming) -> Lease {
        let left = lease_remaining_ms(now, self.renewed_at, self.expires_at, timing);
        Lease {
            key: key.clone(),
            holder: self.holder.clone(),
            address: self.address.clone(),
            protocol: self.protocol,
            meta: self.meta.clone(),
            epoch: self.epoch,
            remaining: std::time::Duration::from_millis(left as u64),
        }
    }
}

fn ms(d: std::time::Duration) -> i64 {
    i64::try_from(d.as_millis()).unwrap_or(i64::MAX)
}

/// Refs and their log share one lock, so a move and its entry are one step.
#[derive(Default)]
struct Refs {
    heads: BTreeMap<String, ChangesetId>,
    /// Ascending by `seq`.
    log: Vec<RefLogEntry>,
    /// The land keys of log entries, as the databases keep them in the row.
    lands: HashMap<(String, LandId), LandRecord>,
}

impl Refs {
    /// Append the entry for one move, with its land key.
    fn log(
        &mut self,
        name: &str,
        old: Option<ChangesetId>,
        new: Option<ChangesetId>,
        ctx: &RefUpdateContext,
    ) {
        let seq = self.log.last().map_or(0, |e| e.seq) + 1;
        self.log.push(RefLogEntry {
            seq,
            name: name.to_string(),
            old,
            new,
            time: unix_now(),
            actor: ctx.actor.clone(),
            operation: ctx.operation.clone(),
            message: ctx.message.clone(),
            land_id: ctx.land.as_ref().map(|l| l.id.clone()),
            land_changeset: ctx.land.as_ref().map(|l| l.changeset),
        });
        if let (Some(land), Some(landed)) = (&ctx.land, new) {
            self.lands.insert(
                (name.to_string(), land.id.clone()),
                LandRecord {
                    changeset: land.changeset,
                    landed,
                    seq,
                },
            );
        }
    }

    fn land_taken<'a>(
        &self,
        name: &str,
        mut ctxs: impl Iterator<Item = &'a RefUpdateContext>,
    ) -> Result<()> {
        match ctxs.find_map(|c| {
            c.land
                .as_ref()
                .filter(|l| self.lands.contains_key(&(name.to_string(), l.id.clone())))
        }) {
            Some(l) => Err(land_id_taken(name, &l.id)),
            None => Ok(()),
        }
    }
}

impl MemoryMetaStore {
    pub fn new() -> Self {
        Self::default()
    }

    /// Judge land leases by `now` (milliseconds) instead of the system clock.
    pub fn with_lease_clock(mut self, now: Arc<dyn Fn() -> i64 + Send + Sync>) -> Self {
        self.lease_clock = LeaseClock(Some(now));
        self
    }

    /// Set a ref without logging the move, as a damaged database would show
    /// it. For tests of verification and repair only.
    #[doc(hidden)]
    pub fn set_ref_unlogged(&self, name: &str, target: Option<ChangesetId>) {
        let mut refs = self.refs.lock().unwrap();
        match target {
            Some(id) => refs.heads.insert(name.to_string(), id),
            None => refs.heads.remove(name),
        };
    }

    /// Remove one ref log entry. Later moves keep their `seq`, so the log has
    /// a hole. For tests of verification and repair only.
    #[doc(hidden)]
    pub fn remove_log_entry(&self, seq: u64) -> bool {
        let mut refs = self.refs.lock().unwrap();
        let before = refs.log.len();
        refs.log.retain(|e| e.seq != seq);
        refs.lands.retain(|_, r| r.seq != seq);
        refs.log.len() != before
    }

    /// Delete a stored changeset, which the real stores never do. For tests
    /// of verification and repair only.
    #[doc(hidden)]
    pub fn remove_changeset(&self, id: &ChangesetId) -> bool {
        let mut changesets = self.changesets.lock().unwrap();
        self.stored_at.lock().unwrap().remove(id);
        changesets.remove(id).is_some()
    }

    /// Set when a stored changeset reads as stored (unix seconds), for tests
    /// of age-based behaviour. Returns false if the changeset is absent.
    #[doc(hidden)]
    pub fn set_stored_at(&self, id: &ChangesetId, at: u64) -> bool {
        let changesets = self.changesets.lock().unwrap();
        if !changesets.contains_key(id) {
            return false;
        }
        self.stored_at.lock().unwrap().insert(*id, at);
        true
    }

    /// Store `cs` unless it is stored, recording the time on the first store.
    /// The caller holds the `changesets` lock.
    fn insert_changeset(
        &self,
        changesets: &mut BTreeMap<ChangesetId, Changeset>,
        cs: &Changeset,
    ) -> bool {
        let id = cs.id();
        if let std::collections::btree_map::Entry::Vacant(v) = changesets.entry(id) {
            v.insert(cs.clone());
            self.stored_at
                .lock()
                .unwrap()
                .insert(id, unix_now().max(0) as u64);
            return true;
        }
        false
    }
}

#[async_trait]
impl MetaStore for MemoryMetaStore {
    fn supports_leases(&self) -> bool {
        true
    }

    async fn lease(&self, key: &LeaseKey, timing: LeaseTiming) -> Result<Option<Lease>> {
        let now = self.lease_clock.now();
        let leases = self.leases.lock().unwrap();
        Ok(leases.get(key).map(|r| r.lease(key, now, timing)))
    }

    async fn acquire_lease(&self, claim: &LeaseClaim<'_>, timing: LeaseTiming) -> Result<Lease> {
        let now = self.lease_clock.now();
        let mut leases = self.leases.lock().unwrap();
        let fresh = |epoch| LeaseRow {
            holder: claim.holder.to_string(),
            address: claim.address.to_string(),
            protocol: claim.protocol,
            meta: claim.meta.to_string(),
            epoch,
            renewed_at: now,
            expires_at: now.saturating_add(ms(timing.ttl)),
        };
        match leases.get_mut(claim.key) {
            None => {
                leases.insert(claim.key.clone(), fresh(1));
            }
            Some(row) if row.holder == claim.holder => *row = fresh(row.epoch),
            Some(row) if lease_remaining_ms(now, row.renewed_at, row.expires_at, timing) == 0 => {
                *row = fresh(row.epoch + 1)
            }
            Some(_) => {}
        }
        Ok(leases[claim.key].lease(claim.key, now, timing))
    }

    async fn renew_leases(
        &self,
        holder: &str,
        held: &[(LeaseKey, u64)],
        timing: LeaseTiming,
    ) -> Result<Vec<Option<std::time::Duration>>> {
        let now = self.lease_clock.now();
        let mut leases = self.leases.lock().unwrap();
        Ok(held
            .iter()
            .map(|(key, epoch)| match leases.get_mut(key) {
                Some(row) if row.holder == holder && row.epoch == *epoch => {
                    row.renewed_at = now;
                    row.expires_at = now.saturating_add(ms(timing.ttl));
                    Some(row.lease(key, now, timing).remaining)
                }
                _ => None,
            })
            .collect())
    }

    async fn release_lease(&self, key: &LeaseKey, holder: &str, epoch: u64) -> Result<bool> {
        let mut leases = self.leases.lock().unwrap();
        match leases.get_mut(key) {
            Some(row) if row.holder == holder && row.epoch == epoch => {
                row.renewed_at = 0;
                row.expires_at = 0;
                Ok(true)
            }
            _ => Ok(false),
        }
    }

    fn coord_store(&self) -> Option<Arc<dyn crate::coord::CoordStore>> {
        Some(self.coord.clone())
    }

    fn identity_store(&self) -> Option<Arc<dyn crate::agent::IdentityStore>> {
        Some(self.identities.clone())
    }

    fn supports_review_requests(&self) -> bool {
        true
    }

    async fn put_review_request(&self, req: &NewReviewRequest) -> Result<ReviewRequest> {
        let mut all = self.review_requests.lock().unwrap();
        let id = all.keys().next_back().map_or(1, |k| k + 1);
        let row = ReviewRequest {
            id,
            changeset: req.changeset,
            target_ref: req.target_ref.clone(),
            requester: req.requester.clone(),
            reviewers: req.reviewers.clone(),
            message: req.message.clone(),
            created: req.created,
            state: ReviewRequestState::Open,
            closed: None,
            landed_as: None,
        };
        all.insert(id, row.clone());
        Ok(row)
    }

    async fn get_review_request(&self, id: u64) -> Result<Option<ReviewRequest>> {
        Ok(self.review_requests.lock().unwrap().get(&id).cloned())
    }

    async fn list_review_requests(
        &self,
        filter: &ReviewRequestFilter,
    ) -> Result<Vec<ReviewRequest>> {
        Ok(self
            .review_requests
            .lock()
            .unwrap()
            .values()
            .rev()
            .filter(|r| filter.matches(r))
            .take(filter.limit)
            .cloned()
            .collect())
    }

    async fn close_review_request(
        &self,
        id: u64,
        state: ReviewRequestState,
        landed_as: Option<ChangesetId>,
        closed: i64,
    ) -> Result<bool> {
        check_close_state(state)?;
        let mut all = self.review_requests.lock().unwrap();
        match all.get_mut(&id) {
            Some(r) if r.state == ReviewRequestState::Open => {
                r.state = state;
                r.closed = Some(closed);
                r.landed_as = landed_as;
                Ok(true)
            }
            _ => Ok(false),
        }
    }

    async fn put_changeset(&self, cs: &Changeset) -> Result<ChangesetId> {
        self.insert_changeset(&mut self.changesets.lock().unwrap(), cs);
        Ok(cs.id())
    }

    async fn delete_changesets(&self, ids: &[ChangesetId], kinds: &[&str]) -> Result<u64> {
        let mut changesets = self.changesets.lock().unwrap();
        let mut at = self.stored_at.lock().unwrap();
        let mut derived = self.derived.lock().unwrap();
        let mut n = 0;
        for id in ids {
            if changesets.remove(id).is_some() {
                n += 1;
            }
            at.remove(id);
            for kind in kinds {
                derived.remove(&(kind.to_string(), id.0));
            }
        }
        Ok(n)
    }

    async fn delete_derived_keys(&self, kinds: &[&str], keys: &[Hash]) -> Result<u64> {
        let mut derived = self.derived.lock().unwrap();
        let mut n = 0;
        for key in keys {
            for kind in kinds {
                n += u64::from(derived.remove(&(kind.to_string(), *key)).is_some());
            }
        }
        Ok(n)
    }

    async fn delete_derived_values(&self, kind: &str, rows: &[(Hash, Bytes)]) -> Result<u64> {
        let mut derived = self.derived.lock().unwrap();
        let mut n = 0;
        for (key, value) in rows {
            let k = (kind.to_string(), *key);
            if derived.get(&k) == Some(value) {
                derived.remove(&k);
                n += 1;
            }
        }
        Ok(n)
    }

    fn supports_stored_at(&self) -> bool {
        true
    }

    async fn changesets_stored_at(&self, ids: &[ChangesetId]) -> Result<Vec<Option<u64>>> {
        let _changesets = self.changesets.lock().unwrap();
        let at = self.stored_at.lock().unwrap();
        Ok(ids.iter().map(|id| at.get(id).copied()).collect())
    }

    async fn get_changeset(&self, id: &ChangesetId) -> Result<Option<Changeset>> {
        Ok(self.changesets.lock().unwrap().get(id).cloned())
    }

    async fn get_changesets(&self, ids: &[ChangesetId]) -> Result<Vec<Option<Changeset>>> {
        let all = self.changesets.lock().unwrap();
        Ok(ids.iter().map(|id| all.get(id).cloned()).collect())
    }

    /// Clones only the prefix it answers.
    async fn get_changesets_within(
        &self,
        ids: &[ChangesetId],
        budget: usize,
    ) -> Result<Vec<Option<Changeset>>> {
        let all = self.changesets.lock().unwrap();
        let k = crate::store::within_prefix(ids.iter().map(|id| all.get(id)), budget);
        Ok(ids[..k].iter().map(|id| all.get(id).cloned()).collect())
    }

    async fn get_parents(&self, ids: &[ChangesetId]) -> Result<Vec<Option<Vec<ChangesetId>>>> {
        let all = self.changesets.lock().unwrap();
        Ok(ids
            .iter()
            .map(|id| all.get(id).map(|c| c.parents.clone()))
            .collect())
    }

    async fn list_changesets(
        &self,
        after: Option<ChangesetId>,
        limit: usize,
    ) -> Result<Vec<ChangesetId>> {
        let lower = after.map_or(Bound::Unbounded, Bound::Excluded);
        Ok(self
            .changesets
            .lock()
            .unwrap()
            .range((lower, Bound::Unbounded))
            .take(limit)
            .map(|(id, _)| *id)
            .collect())
    }

    async fn changesets_with_prefix(
        &self,
        prefix: &IdPrefix,
        limit: usize,
    ) -> Result<Vec<ChangesetId>> {
        Ok(self
            .changesets
            .lock()
            .unwrap()
            .range(prefix.lower()..=prefix.upper())
            .take(limit)
            .map(|(id, _)| *id)
            .collect())
    }

    async fn get_ref(&self, name: &str) -> Result<Option<ChangesetId>> {
        Ok(self.refs.lock().unwrap().heads.get(name).copied())
    }

    async fn cas_ref_logged(
        &self,
        name: &str,
        expected: Option<ChangesetId>,
        new: Option<ChangesetId>,
        ctx: &RefUpdateContext,
    ) -> Result<bool> {
        check_land_key(new, ctx)?;
        let mut refs = self.refs.lock().unwrap();
        if refs.heads.get(name).copied() != expected {
            return Ok(false);
        }
        if expected == new {
            return Ok(true);
        }
        refs.land_taken(name, std::iter::once(ctx))?;
        match new {
            Some(id) => refs.heads.insert(name.to_string(), id),
            None => refs.heads.remove(name),
        };
        refs.log(name, expected, new, ctx);
        Ok(true)
    }

    async fn cas_ref_logged_chain(
        &self,
        name: &str,
        expected: Option<ChangesetId>,
        steps: &[RefStep],
    ) -> Result<usize> {
        check_ref_chain(expected, steps)?;
        let mut refs = self.refs.lock().unwrap();
        if refs.heads.get(name).copied() != expected {
            return Ok(0);
        }
        refs.land_taken(name, steps.iter().map(|s| &s.ctx))?;
        let mut old = expected;
        for step in steps {
            refs.log(name, old, step.new, &step.ctx);
            old = step.new;
        }
        match old {
            Some(id) => refs.heads.insert(name.to_string(), id),
            None => refs.heads.remove(name),
        };
        Ok(steps.len())
    }

    async fn find_lands(&self, name: &str, ids: &[LandId]) -> Result<Vec<Option<LandRecord>>> {
        let refs = self.refs.lock().unwrap();
        Ok(ids
            .iter()
            .map(|id| refs.lands.get(&(name.to_string(), id.clone())).copied())
            .collect())
    }

    async fn ref_log(
        &self,
        name: Option<&str>,
        before_seq: Option<u64>,
        limit: usize,
    ) -> Result<Vec<RefLogEntry>> {
        let refs = self.refs.lock().unwrap();
        Ok(refs
            .log
            .iter()
            .rev()
            .filter(|e| before_seq.is_none_or(|b| e.seq < b))
            .filter(|e| name.is_none_or(|n| e.name == n))
            .take(limit)
            .cloned()
            .collect())
    }

    async fn list_refs(&self) -> Result<BTreeMap<String, ChangesetId>> {
        Ok(self.refs.lock().unwrap().heads.clone())
    }

    async fn get_derived(&self, kind: &str, key: &Hash) -> Result<Option<Bytes>> {
        Ok(self
            .derived
            .lock()
            .unwrap()
            .get(&(kind.to_string(), *key))
            .cloned())
    }

    async fn get_derived_many(&self, kind: &str, keys: &[Hash]) -> Result<Vec<Option<Bytes>>> {
        let rows = self.derived.lock().unwrap();
        let mut k = (kind.to_string(), Hash([0; 32]));
        Ok(keys
            .iter()
            .map(|key| {
                k.1 = *key;
                rows.get(&k).cloned()
            })
            .collect())
    }

    async fn list_derived(
        &self,
        kind: &str,
        after: Option<Hash>,
        limit: usize,
    ) -> Result<Vec<(Hash, Bytes)>> {
        let lower = match after {
            Some(a) => Bound::Excluded((kind.to_string(), a)),
            None => Bound::Included((kind.to_string(), Hash([0; 32]))),
        };
        Ok(self
            .derived
            .lock()
            .unwrap()
            .range((lower, Bound::Unbounded))
            .take_while(|((k, _), _)| k == kind)
            .take(limit)
            .map(|((_, key), v)| (*key, v.clone()))
            .collect())
    }

    async fn count_derived(&self, kind: &str) -> Result<u64> {
        let rows = self.derived.lock().unwrap();
        Ok(rows.keys().filter(|(k, _)| k == kind).count() as u64)
    }

    /// One step: nothing is held long enough to need more.
    async fn delete_derived_step(
        &self,
        kinds: &[&str],
        _cursor: Option<&[u8]>,
    ) -> Result<DeleteStep> {
        let mut rows = self.derived.lock().unwrap();
        let mut deleted = vec![0; kinds.len()];
        rows.retain(|(k, _), _| match kinds.iter().position(|w| w == k) {
            Some(i) => {
                deleted[i] += 1;
                false
            }
            None => true,
        });
        let n = deleted.iter().sum();
        Ok(DeleteStep {
            deleted,
            next: None,
            done: n,
            total: n,
            unit: "rows",
        })
    }

    async fn put_derived(&self, kind: &str, key: &Hash, value: Bytes) -> Result<()> {
        self.derived
            .lock()
            .unwrap()
            .insert((kind.to_string(), *key), value);
        Ok(())
    }

    async fn put_derived_if_absent(&self, kind: &str, key: &Hash, value: Bytes) -> Result<Bytes> {
        Ok(self
            .derived
            .lock()
            .unwrap()
            .entry((kind.to_string(), *key))
            .or_insert(value)
            .clone())
    }

    async fn cas_derived(
        &self,
        kind: &str,
        key: &Hash,
        expected: Option<&[u8]>,
        new: Bytes,
    ) -> Result<bool> {
        let mut all = self.derived.lock().unwrap();
        let k = (kind.to_string(), *key);
        if all.get(&k).map(|v| v.as_ref()) != expected {
            return Ok(false);
        }
        all.insert(k, new);
        Ok(true)
    }

    /// Under one lock, so the batch is atomic here, which the trait does
    /// not promise.
    async fn cas_derived_many(
        &self,
        kind: &str,
        swaps: &[crate::store::DerivedSwap],
    ) -> Result<Vec<bool>> {
        crate::store::check_derived_swaps(swaps)?;
        let mut all = self.derived.lock().unwrap();
        Ok(swaps
            .iter()
            .map(|s| {
                let k = (kind.to_string(), s.key);
                if all.get(&k).map(|v| v.as_ref()) != s.expected.as_deref() {
                    return false;
                }
                all.insert(k, s.new.clone());
                true
            })
            .collect())
    }

    async fn put_derived_many(&self, rows: &[DerivedRow]) -> Result<()> {
        let mut all = self.derived.lock().unwrap();
        for r in rows {
            all.insert((r.kind.clone(), r.key), r.value.clone());
        }
        Ok(())
    }

    async fn set_write_guard(&self, kind: &str, on: bool) -> Result<WriteGuard> {
        crate::store::guard_name(kind)?;
        {
            let mut unguarded = self.unguarded.lock().unwrap();
            if on {
                unguarded.remove(kind);
            } else {
                unguarded.insert(kind.to_string());
            }
        }
        self.write_guard(kind).await
    }

    async fn write_guard(&self, kind: &str) -> Result<WriteGuard> {
        crate::store::guard_name(kind)?;
        Ok(if self.unguarded.lock().unwrap().contains(kind) {
            WriteGuard::Unset
        } else {
            WriteGuard::Set
        })
    }

    async fn put_derived_declared(&self, kind: &str, rows: &[DerivedRow]) -> Result<()> {
        crate::store::guard_name(kind)?;
        self.put_derived_many(rows).await
    }

    /// Both maps are locked together, so no reader sees the changeset
    /// without its rows.
    async fn put_changeset_with_derived(
        &self,
        cs: &Changeset,
        rows: &[DerivedRow],
    ) -> Result<ChangesetId> {
        let id = cs.id();
        let mut changesets = self.changesets.lock().unwrap();
        let mut all = self.derived.lock().unwrap();
        self.insert_changeset(&mut changesets, cs);
        for r in rows {
            all.insert((r.kind.clone(), r.key), r.value.clone());
        }
        Ok(id)
    }

    async fn put_changeset_with_derived_if_new(
        &self,
        cs: &Changeset,
        rows: &[DerivedRow],
        if_new: &[DerivedRow],
    ) -> Result<bool> {
        let mut changesets = self.changesets.lock().unwrap();
        let mut all = self.derived.lock().unwrap();
        let inserted = self.insert_changeset(&mut changesets, cs);
        for r in rows {
            all.insert((r.kind.clone(), r.key), r.value.clone());
        }
        if inserted {
            for r in if_new {
                all.insert((r.kind.clone(), r.key), r.value.clone());
            }
        }
        Ok(inserted)
    }

    async fn put_changesets_with_derived(
        &self,
        changesets: &[Changeset],
        rows: &[DerivedRow],
    ) -> Result<()> {
        let mut stored = self.changesets.lock().unwrap();
        let mut all = self.derived.lock().unwrap();
        for cs in changesets {
            self.insert_changeset(&mut stored, cs);
        }
        for r in rows {
            all.insert((r.kind.clone(), r.key), r.value.clone());
        }
        Ok(())
    }

    async fn put_changesets_with_derived_if_new(
        &self,
        changesets: &[Changeset],
        rows: &[DerivedRow],
        if_new: &[(ChangesetId, DerivedRow)],
    ) -> Result<Vec<ChangesetId>> {
        let mut stored = self.changesets.lock().unwrap();
        let mut all = self.derived.lock().unwrap();
        let mut inserted = Vec::new();
        for cs in changesets {
            if self.insert_changeset(&mut stored, cs) {
                inserted.push(cs.id());
            }
        }
        for r in rows {
            all.insert((r.kind.clone(), r.key), r.value.clone());
        }
        for (id, r) in if_new {
            if inserted.contains(id) {
                all.insert((r.kind.clone(), r.key), r.value.clone());
            }
        }
        Ok(inserted)
    }
}

/// Checks that [`MetaStore::put_changeset_with_derived_if_new`] writes its
/// `if_new` rows with exactly one of several concurrent stores of a new
/// changeset, and never for one already stored (ADR 0086).
/// [`check_meta_store_contract`] runs it.
pub async fn check_insert_once_contract(store: &dyn MetaStore) {
    use std::sync::atomic::{AtomicU64, Ordering};
    static RUN: AtomicU64 = AtomicU64::new(0);
    let run = format!(
        "{}-{}-{}",
        std::process::id(),
        RUN.fetch_add(1, Ordering::Relaxed),
        unix_now()
    );
    let cs = Changeset {
        parents: vec![],
        author: "insert-once".into(),
        timestamp: 1,
        message: run,
        changes: BTreeMap::new(),
        extra: BTreeMap::new(),
    };
    let id = cs.id();
    let always = |i: u8| {
        vec![DerivedRow::new(
            "insert-once-always",
            id.0,
            Bytes::from(vec![i]),
        )]
    };
    let once = |i: u8| {
        vec![DerivedRow::new(
            "insert-once-new",
            id.0,
            Bytes::from(vec![i]),
        )]
    };
    let calls: Vec<(Vec<DerivedRow>, Vec<DerivedRow>)> =
        (0..8).map(|i| (always(i), once(i))).collect();
    let got = futures_util::future::join_all(
        calls
            .iter()
            .map(|(a, o)| store.put_changeset_with_derived_if_new(&cs, a, o)),
    )
    .await;
    let winners: Vec<usize> = got
        .into_iter()
        .enumerate()
        .filter_map(|(i, r)| r.unwrap().then_some(i))
        .collect();
    assert_eq!(winners.len(), 1, "exactly one insert");
    let row = store.get_derived("insert-once-new", &id.0).await.unwrap();
    assert_eq!(row.as_deref(), Some(&[winners[0] as u8][..]));
    assert!(store
        .get_derived("insert-once-always", &id.0)
        .await
        .unwrap()
        .is_some());
    assert_eq!(store.get_changeset(&id).await.unwrap(), Some(cs.clone()));
    // Already stored: the rows that always go are written, `if_new` is not.
    assert!(!store
        .put_changeset_with_derived_if_new(&cs, &always(42), &once(42))
        .await
        .unwrap());
    assert_eq!(
        store.get_derived("insert-once-new", &id.0).await.unwrap(),
        row
    );
    assert_eq!(
        store
            .get_derived("insert-once-always", &id.0)
            .await
            .unwrap()
            .as_deref(),
        Some(&[42u8][..])
    );
    check_batch_insert_once(store).await;
}

/// [`MetaStore::put_changesets_with_derived_if_new`]: each `if_new` row is
/// written by exactly one of several concurrent batches that store its
/// changeset, never for one already stored, and only with its own
/// changeset (ADR 0129).
async fn check_batch_insert_once(store: &dyn MetaStore) {
    use std::sync::atomic::{AtomicU64, Ordering};
    static RUN: AtomicU64 = AtomicU64::new(0);
    let run = format!(
        "{}-{}-{}",
        std::process::id(),
        RUN.fetch_add(1, Ordering::Relaxed),
        unix_now()
    );
    let cs = |n: u8| Changeset {
        parents: vec![],
        author: "batch-insert-once".into(),
        timestamp: n as i64,
        message: run.clone(),
        changes: BTreeMap::new(),
        extra: BTreeMap::new(),
    };
    let (a, b) = (cs(1), cs(2));
    let (ida, idb) = (a.id(), b.id());
    // `b` is stored first: no batch inserts it, so its row is never written.
    store.put_changeset(&b).await.unwrap();
    let once = |id: ChangesetId, i: u8| {
        (
            id,
            DerivedRow::new("batch-once", id.0, Bytes::from(vec![i])),
        )
    };
    let always = |i: u8| vec![DerivedRow::new("batch-always", ida.0, Bytes::from(vec![i]))];
    let batch = vec![a.clone(), b.clone()];
    let calls: Vec<_> = (0..8u8)
        .map(|i| (always(i), vec![once(ida, i), once(idb, i)]))
        .collect();
    let got = futures_util::future::join_all(
        calls
            .iter()
            .map(|(r, o)| store.put_changesets_with_derived_if_new(&batch, r, o)),
    )
    .await;
    let got: Vec<Vec<ChangesetId>> = got.into_iter().map(|r| r.unwrap()).collect();
    let winners: Vec<usize> = (0..got.len()).filter(|&i| got[i].contains(&ida)).collect();
    assert_eq!(winners.len(), 1, "exactly one batch inserts a: {got:?}");
    assert!(got.iter().all(|g| !g.contains(&idb)), "b was stored before");
    let row = store.get_derived("batch-once", &ida.0).await.unwrap();
    assert_eq!(row.as_deref(), Some(&[winners[0] as u8][..]));
    assert_eq!(store.get_derived("batch-once", &idb.0).await.unwrap(), None);
    assert!(store
        .get_derived("batch-always", &ida.0)
        .await
        .unwrap()
        .is_some());
    // Again: both stored now, nothing `if_new` is written.
    let again = store
        .put_changesets_with_derived_if_new(&batch, &always(42), &[once(ida, 42), once(idb, 42)])
        .await
        .unwrap();
    assert!(again.is_empty(), "{again:?}");
    assert_eq!(store.get_derived("batch-once", &ida.0).await.unwrap(), row);
    assert_eq!(store.get_derived("batch-once", &idb.0).await.unwrap(), None);
    assert_eq!(
        store
            .get_derived("batch-always", &ida.0)
            .await
            .unwrap()
            .as_deref(),
        Some(&[42u8][..])
    );
    // A row already there before its changeset is inserted was left by a
    // deleted changeset: the write that inserts it replaces the row, in the
    // single and the batch call. A row repeated in one batch is fine.
    let (c, d) = (cs(3), cs(4));
    let (idc, idd) = (c.id(), d.id());
    for id in [idc, idd] {
        store
            .put_derived("batch-once", &id.0, Bytes::from_static(&[7]))
            .await
            .unwrap();
    }
    assert!(store
        .put_changeset_with_derived_if_new(&c, &[], &[once(idc, 9).1])
        .await
        .unwrap());
    let dup = [once(idd, 9), once(idd, 9)];
    assert_eq!(
        store
            .put_changesets_with_derived_if_new(std::slice::from_ref(&d), &[], &dup)
            .await
            .unwrap(),
        vec![idd]
    );
    for id in [idc, idd] {
        assert_eq!(
            store
                .get_derived("batch-once", &id.0)
                .await
                .unwrap()
                .as_deref(),
            Some(&[9u8][..]),
            "the write that inserts the changeset replaces a row left before it"
        );
    }
    // Posted again, both stored: nothing is written, the rows keep values.
    assert!(!store
        .put_changeset_with_derived_if_new(&c, &[], &[once(idc, 5).1])
        .await
        .unwrap());
    assert!(store
        .put_changesets_with_derived_if_new(std::slice::from_ref(&d), &[], &[once(idd, 5)])
        .await
        .unwrap()
        .is_empty());
    for id in [idc, idd] {
        assert_eq!(
            store
                .get_derived("batch-once", &id.0)
                .await
                .unwrap()
                .as_deref(),
            Some(&[9u8][..]),
            "a stored changeset's row never changes"
        );
    }
    let (e, ide) = (cs(5), cs(5).id());
    let dup = [once(ide, 9), once(ide, 9)];
    store
        .put_changesets_with_derived_if_new(std::slice::from_ref(&e), &[], &dup)
        .await
        .unwrap();
    assert_eq!(
        store
            .get_derived("batch-once", &ide.0)
            .await
            .unwrap()
            .as_deref(),
        Some(&[9u8][..])
    );
}

/// Conformance checks for the review request methods (ADR 0086), for every
/// `MetaStore` whose `supports_review_requests` is true. Names are unique
/// per call, so it may run again on a store that already has requests.
pub async fn check_review_request_contract(store: &dyn MetaStore) {
    use std::sync::atomic::{AtomicU64, Ordering};
    static RUN: AtomicU64 = AtomicU64::new(0);

    assert!(store.supports_review_requests());
    let run = format!(
        "{}-{}-{}",
        std::process::id(),
        RUN.fetch_add(1, Ordering::Relaxed),
        unix_now()
    );
    let name = |n: &str| format!("rr-{n}-{run}");
    let cs = |n: &str| ChangesetId(Hash::of_blob(name(n).as_bytes()));
    let (a, b, c) = (name("a"), name("b"), name("c"));
    let (r1, r2) = (name("ref1"), name("ref2"));
    let new = |changeset: ChangesetId, target: &str, requester: &str, reviewers: &[&String]| {
        NewReviewRequest {
            changeset,
            target_ref: target.to_string(),
            requester: requester.to_string(),
            reviewers: reviewers.iter().map(|s| s.to_string()).collect(),
            message: "please review\nline two \u{e9}".into(),
            created: 1_700_000_000,
        }
    };
    let first = store
        .put_review_request(&new(cs("1"), &r1, &a, &[&b]))
        .await
        .unwrap();
    let second = store
        .put_review_request(&new(cs("2"), &r1, &a, &[]))
        .await
        .unwrap();
    let third = store
        .put_review_request(&new(cs("1"), &r2, &b, &[&a, &c]))
        .await
        .unwrap();
    assert!(first.id < second.id && second.id < third.id, "ids grow");
    assert_eq!(
        first,
        ReviewRequest {
            id: first.id,
            changeset: cs("1"),
            target_ref: r1.clone(),
            requester: a.clone(),
            reviewers: vec![b.clone()],
            message: "please review\nline two \u{e9}".into(),
            created: 1_700_000_000,
            state: ReviewRequestState::Open,
            closed: None,
            landed_as: None,
        }
    );
    assert_eq!(third.reviewers, [a.clone(), c.clone()]);
    assert_eq!(
        store.get_review_request(first.id).await.unwrap(),
        Some(first.clone())
    );
    assert_eq!(store.get_review_request(u64::MAX / 2).await.unwrap(), None);

    let list = |f: ReviewRequestFilter| async move {
        store
            .list_review_requests(&ReviewRequestFilter { limit: 10, ..f })
            .await
            .unwrap()
            .into_iter()
            .map(|r| r.id)
            .collect::<Vec<_>>()
    };
    let by = |requester: &str| ReviewRequestFilter {
        requester: Some(requester.to_string()),
        ..Default::default()
    };
    let to = |reviewer: &str, target: &str| ReviewRequestFilter {
        reviewer: Some(reviewer.to_string()),
        target_ref: Some(target.to_string()),
        ..Default::default()
    };
    assert_eq!(list(by(&a)).await, [second.id, first.id], "newest first");
    assert_eq!(list(by(&b)).await, [third.id]);
    // Named, or open to any reviewer and made by someone else.
    assert_eq!(list(to(&b, &r1)).await, [second.id, first.id]);
    assert_eq!(list(to(&a, &r1)).await, Vec::<u64>::new(), "not your own");
    assert_eq!(list(to(&a, &r2)).await, [third.id]);
    assert_eq!(list(to(&c, &r2)).await, [third.id]);
    assert_eq!(list(to(&b, &r2)).await, Vec::<u64>::new());
    let of = ReviewRequestFilter {
        changeset: Some(cs("1")),
        ..Default::default()
    };
    assert_eq!(list(of).await, [third.id, first.id]);
    let one = store
        .list_review_requests(&ReviewRequestFilter { limit: 1, ..by(&a) })
        .await
        .unwrap();
    assert_eq!(one, std::slice::from_ref(&second));
    let page = ReviewRequestFilter {
        before: Some(second.id),
        ..by(&a)
    };
    assert_eq!(list(page).await, [first.id]);
    let none = store
        .list_review_requests(&ReviewRequestFilter { limit: 0, ..by(&a) })
        .await
        .unwrap();
    assert!(none.is_empty());

    // Closing is one conditional step from open.
    let landed_as = Some(cs("copy"));
    assert!(store
        .close_review_request(first.id, ReviewRequestState::Landed, landed_as, 99)
        .await
        .unwrap());
    assert!(!store
        .close_review_request(first.id, ReviewRequestState::Withdrawn, None, 100)
        .await
        .unwrap());
    assert!(store
        .close_review_request(second.id, ReviewRequestState::Open, None, 100)
        .await
        .is_err());
    assert!(!store
        .close_review_request(u64::MAX / 2, ReviewRequestState::Withdrawn, None, 100)
        .await
        .unwrap());
    let closed = store.get_review_request(first.id).await.unwrap().unwrap();
    assert_eq!(
        (closed.state, closed.closed, closed.landed_as),
        (ReviewRequestState::Landed, Some(99), landed_as)
    );
    assert!(store
        .close_review_request(third.id, ReviewRequestState::Withdrawn, None, 101)
        .await
        .unwrap());
    let withdrawn = store.get_review_request(third.id).await.unwrap().unwrap();
    assert_eq!(
        (withdrawn.state, withdrawn.closed, withdrawn.landed_as),
        (ReviewRequestState::Withdrawn, Some(101), None)
    );
    let state = |states: &[ReviewRequestState]| ReviewRequestFilter {
        states: states.to_vec(),
        ..by(&a)
    };
    assert_eq!(list(state(&[ReviewRequestState::Open])).await, [second.id]);
    assert_eq!(list(state(&[ReviewRequestState::Landed])).await, [first.id]);
    assert_eq!(
        list(state(&[
            ReviewRequestState::Landed,
            ReviewRequestState::Withdrawn
        ]))
        .await,
        [first.id]
    );
    assert_eq!(list(to(&a, &r2)).await, [third.id], "closed still listed");
    let open_to_a = ReviewRequestFilter {
        states: vec![ReviewRequestState::Open],
        ..to(&a, &r2)
    };
    assert_eq!(list(open_to_a).await, Vec::<u64>::new());

    // Concurrent requests are all kept, each with its own id.
    let d = name("d");
    let reqs: Vec<NewReviewRequest> = (0..16)
        .map(|i| NewReviewRequest {
            changeset: cs(&i.to_string()),
            ..new(cs("x"), &r1, &d, &[])
        })
        .collect();
    let made =
        futures_util::future::join_all(reqs.iter().map(|r| store.put_review_request(r))).await;
    let mut ids: Vec<u64> = made.into_iter().map(|r| r.unwrap().id).collect();
    ids.sort_unstable();
    ids.dedup();
    assert_eq!(ids.len(), 16);
    let all = store
        .list_review_requests(&ReviewRequestFilter {
            limit: 100,
            ..by(&d)
        })
        .await
        .unwrap();
    assert_eq!(all.len(), 16);
}

/// Conformance checks for the lease methods (ADR 0056), for every
/// `MetaStore` whose `supports_leases` is true: land coordination's scope and
/// a sharded scope of another kind, and their independence. Sleeps for real
/// (a few tenths of a second), so the store's clock must be the system's.
pub async fn check_lease_contract(store: &dyn MetaStore) {
    assert!(store.supports_leases());
    let land = LeaseKey::land("lease-contract/a");
    check_one_lease_scope(store, &land, "").await;
    let other = LeaseKey::new("lease-contract-indexer", "lease-contract/a").with_shard(3);
    check_one_lease_scope(store, &other, "{\"part\":3}").await;
    // The index scope of ADR 0058: repository 0, a kind as name, JSON meta.
    let index = LeaseKey::index("lease-contract-history-tree-v4");
    assert_eq!((index.repo_id, index.shard), (0, 0));
    check_one_lease_scope(store, &index, "{\"rate\":12.5,\"backlog\":40}").await;
    check_index_timing(store).await;

    // Keys differ in scope, repository, name or shard: independent leases.
    use std::time::Duration;
    let timing = LeaseTiming {
        ttl: Duration::from_millis(600),
        stale_after: Duration::from_millis(600),
    };
    let base = LeaseKey::new("lease-contract-iso", "x");
    let keys = [
        base.clone(),
        LeaseKey::new("lease-contract-iso2", "x"),
        LeaseKey {
            repo_id: 2,
            ..base.clone()
        },
        LeaseKey::new("lease-contract-iso", "y"),
        base.clone().with_shard(1),
    ];
    for (i, key) in keys.iter().enumerate() {
        let holder = format!("iso-{i}");
        let got = store
            .acquire_lease(
                &LeaseClaim {
                    key,
                    holder: &holder,
                    address: "http://10.0.0.1:7070",
                    protocol: 1,
                    meta: "",
                },
                timing,
            )
            .await
            .unwrap();
        assert_eq!(
            (got.holder.as_str(), got.epoch),
            (holder.as_str(), 1),
            "{key:?}"
        );
        assert_eq!(&got.key, key);
    }
}

/// The index scope's own timing (ADR 0058: 15 s TTL, taken once its
/// renewal is 6 s old): the time left is the stale bound, a repository-1
/// key of the same name is another lease, and the holder's meta is
/// replaced by its renewals' claims.
async fn check_index_timing(store: &dyn MetaStore) {
    use std::time::Duration;
    let timing = LeaseTiming {
        ttl: Duration::from_secs(15),
        stale_after: Duration::from_secs(6),
    };
    let key = LeaseKey::index("lease-contract-timing");
    let claim = |key, holder, meta| LeaseClaim {
        key,
        holder,
        address: "",
        protocol: 1,
        meta,
    };
    let got = store
        .acquire_lease(&claim(&key, "ix1", "{\"rate\":1}"), timing)
        .await
        .unwrap();
    assert_eq!((got.holder.as_str(), got.epoch), ("ix1", 1));
    assert!(
        got.remaining <= Duration::from_secs(6) && got.remaining > Duration::from_secs(4),
        "{got:?}"
    );
    let refused = store
        .acquire_lease(&claim(&key, "ix2", ""), timing)
        .await
        .unwrap();
    assert_eq!(
        (refused.holder.as_str(), refused.meta.as_str()),
        ("ix1", "{\"rate\":1}")
    );
    // The holder publishes new meta by claiming its own lease again.
    let kept = store
        .acquire_lease(&claim(&key, "ix1", "{\"rate\":2}"), timing)
        .await
        .unwrap();
    assert_eq!((kept.epoch, kept.meta.as_str()), (1, "{\"rate\":2}"));
    let same_name = LeaseKey {
        repo_id: 1,
        ..key.clone()
    };
    let other = store
        .acquire_lease(&claim(&same_name, "ix2", ""), timing)
        .await
        .unwrap();
    assert_eq!((other.holder.as_str(), other.epoch), ("ix2", 1));
    assert!(store.release_lease(&key, "ix1", 1).await.unwrap());
}

/// The rules of one lease, under `key`.
///
/// Liveness is asserted only under `timing`, whose bounds no loaded machine
/// stretches a step past; the lease goes stale under `short`, whose bound a
/// sleep outlasts. Asserting both under one sub-second bound assumed the
/// steps between them took less than it, which fails under load.
async fn check_one_lease_scope(store: &dyn MetaStore, key: &LeaseKey, meta: &str) {
    use std::time::Duration;
    let timing = LeaseTiming {
        ttl: Duration::from_secs(120),
        stale_after: Duration::from_secs(60),
    };
    let short = LeaseTiming {
        stale_after: Duration::from_millis(50),
        ..timing
    };
    let claim = |key, holder| LeaseClaim {
        key,
        holder,
        address: "http://10.0.0.1:7070",
        protocol: 1,
        meta,
    };
    let a = key;
    assert_eq!(store.lease(a, timing).await.unwrap(), None);

    let got = store.acquire_lease(&claim(a, "h1"), timing).await.unwrap();
    assert_eq!((got.holder.as_str(), got.epoch), ("h1", 1));
    assert_eq!(&got.key, a);
    assert_eq!(got.address, "http://10.0.0.1:7070");
    assert_eq!(got.protocol, 1);
    assert_eq!(got.meta, meta);
    // Counted from the claim's own stamp, however long the call took.
    assert_eq!(got.remaining, timing.stale_after, "{got:?}");

    // A live lease of another holder is never taken; its own holder keeps it.
    let other = store.acquire_lease(&claim(a, "h2"), timing).await.unwrap();
    assert_eq!((other.holder.as_str(), other.epoch), ("h1", 1));
    assert!(other.is_live(), "{other:?}");
    let again = store.acquire_lease(&claim(a, "h1"), timing).await.unwrap();
    assert_eq!((again.holder.as_str(), again.epoch), ("h1", 1));
    let read = store.lease(a, timing).await.unwrap().unwrap();
    assert_eq!((read.holder.as_str(), read.epoch), ("h1", 1));
    assert_eq!(read.meta, meta);

    // Only the holder at its epoch renews.
    let renewed = store
        .renew_leases("h1", &[(a.clone(), 1)], timing)
        .await
        .unwrap();
    assert!(renewed[0].is_some_and(|d| !d.is_zero() && d <= timing.stale_after));
    assert_eq!(
        store
            .renew_leases("h2", &[(a.clone(), 1)], timing)
            .await
            .unwrap(),
        vec![None]
    );
    assert_eq!(
        store
            .renew_leases("h1", &[(a.clone(), 2)], timing)
            .await
            .unwrap(),
        vec![None]
    );

    // Not renewed for longer than `stale_after`, though its ttl has not run
    // out: another holder takes it, at the next epoch.
    std::thread::sleep(short.stale_after * 2);
    let read = store.lease(a, short).await.unwrap().unwrap();
    assert!(!read.is_live(), "{read:?}");
    let taken = store.acquire_lease(&claim(a, "h2"), short).await.unwrap();
    assert_eq!((taken.holder.as_str(), taken.epoch), ("h2", 2));
    assert_eq!(taken.remaining, short.stale_after, "{taken:?}");
    assert_eq!(
        store
            .renew_leases("h1", &[(a.clone(), 1)], timing)
            .await
            .unwrap(),
        vec![None],
        "the old holder learns it lost the lease"
    );
    assert!(!store.release_lease(a, "h1", 1).await.unwrap());
    let read = store.lease(a, timing).await.unwrap().unwrap();
    assert!(read.is_live(), "{read:?}");

    // A released lease can be taken at once, and its epoch keeps growing.
    assert!(store.release_lease(a, "h2", 2).await.unwrap());
    assert!(!store.lease(a, timing).await.unwrap().unwrap().is_live());
    let next = store.acquire_lease(&claim(a, "h3"), timing).await.unwrap();
    assert_eq!((next.holder.as_str(), next.epoch), ("h3", 3));

    // One renewal covers every lease of a holder, slot by slot.
    let b = LeaseKey {
        name: format!("{}-b", a.name),
        ..a.clone()
    };
    let got = store.acquire_lease(&claim(&b, "h3"), timing).await.unwrap();
    assert_eq!((got.holder.as_str(), got.epoch), ("h3", 1));
    let none = LeaseKey {
        name: format!("{}-none", a.name),
        ..a.clone()
    };
    let renewed = store
        .renew_leases("h3", &[(a.clone(), 3), (b.clone(), 1), (none, 1)], timing)
        .await
        .unwrap();
    assert!(renewed[0].is_some() && renewed[1].is_some(), "{renewed:?}");
    assert_eq!(renewed[2], None);

    // Racing claimants on a free lease: exactly one holds it afterwards.
    let c = LeaseKey {
        name: format!("{}-c", a.name),
        ..a.clone()
    };
    let (h4, h5) = (claim(&c, "h4"), claim(&c, "h5"));
    let (x, y) = futures_util::join!(
        store.acquire_lease(&h4, timing),
        store.acquire_lease(&h5, timing)
    );
    let (x, y) = (x.unwrap(), y.unwrap());
    assert_eq!(x.holder, y.holder, "{x:?} {y:?}");
    assert_eq!((x.epoch, y.epoch), (1, 1));
}

/// The write guard of every guarded kind can be set, read and removed, and a
/// declared write passes it. `refuses` says whether the store then refuses a
/// write that does not declare the kind: Postgres does. SQLite's guard stops
/// older processes only, and no older process reaches the in-memory store.
/// [`check_meta_store_contract`] runs it, without `refuses`, for every store
/// that has guards. It leaves the guards removed.
///
/// That `put_derived_declared` stores a first part of its rows when it fails
/// is checked through a wrapper that fails part way, on the trait's default.
/// Postgres writes all the rows in one statement or none, which is such a
/// first part.
pub async fn check_write_guard_contract(store: &dyn MetaStore, refuses: bool) {
    let value = |v: &DerivedRow| v.value.clone();
    for (kind, _) in crate::store::GUARDED_KINDS {
        let row = |kind: &str, key: &[u8], value: &'static [u8]| DerivedRow {
            kind: kind.into(),
            key: Hash::of_blob(key),
            value: Bytes::from_static(value),
        };
        let off = store.set_write_guard(kind, false).await.unwrap();
        assert_eq!(off, WriteGuard::Unset);
        assert_eq!(store.write_guard(kind).await.unwrap(), WriteGuard::Unset);
        let before = row(kind, b"guard-before", b"1");
        store
            .put_derived(kind, &before.key, value(&before))
            .await
            .unwrap();
        // A declared write needs no guard.
        let early = row(kind, b"guard-early", b"1");
        store
            .put_derived_declared(kind, std::slice::from_ref(&early))
            .await
            .unwrap();

        for _ in 0..2 {
            let on = store.set_write_guard(kind, true).await.unwrap();
            assert_eq!(on, WriteGuard::Set);
            assert_eq!(store.write_guard(kind).await.unwrap(), WriteGuard::Set);
        }

        // Many of each, interleaved: a declaration must not stay behind on a
        // pooled connection for the next writer to pass with.
        for i in 0..24u8 {
            let rows = [
                row("guard-index", &[i, 1], b"index"),
                row(kind, &[i, 2], b"declared"),
            ];
            store.put_derived_declared(kind, &rows).await.unwrap();
            for r in &rows {
                let got = store.get_derived(&r.kind, &r.key).await.unwrap();
                assert_eq!(got, Some(value(r)), "{}", r.kind);
            }
            if !refuses {
                continue;
            }
            let other = row("guard-index", &[i, 3], b"other");
            let sneaked = row(kind, &[i, 3], b"undeclared");
            let both = [other.clone(), sneaked.clone()];
            let cs = Changeset {
                message: format!("guard {kind} {i}"),
                ..blank_changeset()
            };
            let failed = [
                store
                    .put_derived(kind, &sneaked.key, value(&sneaked))
                    .await
                    .is_err(),
                store.put_derived_many(&both).await.is_err(),
                store.put_changeset_with_derived(&cs, &both).await.is_err(),
                store
                    .put_derived_if_absent(kind, &sneaked.key, value(&sneaked))
                    .await
                    .is_err(),
                store
                    .cas_derived(kind, &sneaked.key, None, value(&sneaked))
                    .await
                    .is_err(),
                store
                    .cas_derived(kind, &rows[1].key, Some(b"declared"), value(&sneaked))
                    .await
                    .is_err(),
            ];
            assert_eq!(failed, [true; 6], "an undeclared write passed");
            assert_eq!(
                store.get_derived(kind, &sneaked.key).await.unwrap(),
                None,
                "a refused write stored its row"
            );
            assert_eq!(
                store.get_derived(&other.kind, &other.key).await.unwrap(),
                None,
                "a refused write stored another row"
            );
        }

        // A declared write replaces, other kinds need no declaration, and
        // what is stored can be read and deleted.
        let again = row(kind, b"guard-before", b"2");
        store
            .put_derived_declared(kind, std::slice::from_ref(&again))
            .await
            .unwrap();
        assert_eq!(
            store.get_derived(kind, &again.key).await.unwrap(),
            Some(value(&again))
        );
        let free = row("guard-free", b"guard-free", b"1");
        store
            .put_derived_many(std::slice::from_ref(&free))
            .await
            .unwrap();
        assert_eq!(
            store
                .delete_derived_values(kind, &[(again.key, value(&again))])
                .await
                .unwrap(),
            1
        );

        for _ in 0..2 {
            let off = store.set_write_guard(kind, false).await.unwrap();
            assert_eq!(off, WriteGuard::Unset);
        }
        store
            .put_derived(kind, &before.key, value(&before))
            .await
            .unwrap();
    }
    let unknown = "no-such-guarded-kind";
    for r in [
        store.set_write_guard(unknown, true).await.map(drop),
        store.write_guard(unknown).await.map(drop),
        store.put_derived_declared(unknown, &[]).await,
    ] {
        assert!(matches!(r, Err(Error::Invalid(_))), "{r:?}");
    }
}

fn blank_changeset() -> Changeset {
    Changeset {
        parents: vec![],
        author: "guard".into(),
        message: String::new(),
        timestamp: 0,
        changes: Default::default(),
        extra: Default::default(),
    }
}

/// `cas_derived` swaps only from the exact expected row (`None` = none),
/// and of concurrent swaps from one value, or from no row, exactly one wins.
pub async fn check_cas_derived_contract(store: &dyn MetaStore) {
    // A value-conditional delete removes only rows still holding the value.
    let (ka, kb) = (Hash([0xD1; 32]), Hash([0xD2; 32]));
    store
        .put_derived("cdv", &ka, Bytes::from_static(b"a"))
        .await
        .unwrap();
    store
        .put_derived("cdv", &kb, Bytes::from_static(b"b"))
        .await
        .unwrap();
    let n = store
        .delete_derived_values(
            "cdv",
            &[
                (ka, Bytes::from_static(b"a")),
                (kb, Bytes::from_static(b"stale")),
                (Hash([0xD3; 32]), Bytes::from_static(b"c")),
            ],
        )
        .await
        .unwrap();
    assert_eq!(n, 1);
    assert_eq!(store.get_derived("cdv", &ka).await.unwrap(), None);
    assert_eq!(
        store.get_derived("cdv", &kb).await.unwrap(),
        Some(Bytes::from_static(b"b"))
    );
    assert_eq!(store.delete_derived_values("cdv", &[]).await.unwrap(), 0);

    let key = Hash::of_blob(b"cas-derived");
    let kind = "cas";
    let cas = |e: Option<&'static [u8]>, n: &'static [u8]| {
        store.cas_derived(kind, &key, e, Bytes::from_static(n))
    };
    assert!(!cas(Some(b"a"), b"b").await.unwrap(), "no row is not `a`");
    assert!(store.get_derived(kind, &key).await.unwrap().is_none());
    assert!(cas(None, b"a").await.unwrap());
    assert!(!cas(None, b"x").await.unwrap(), "a row is there");
    assert!(!cas(Some(b"b"), b"x").await.unwrap());
    assert!(!cas(Some(b"a\0"), b"x").await.unwrap(), "exact bytes only");
    assert_eq!(
        store.get_derived(kind, &key).await.unwrap().unwrap(),
        &b"a"[..]
    );
    // Swapping to the same bytes succeeds and changes nothing.
    assert!(cas(Some(b"a"), b"a").await.unwrap());
    assert!(cas(Some(b"a"), b"b").await.unwrap());
    assert_eq!(
        store.get_derived(kind, &key).await.unwrap().unwrap(),
        &b"b"[..]
    );
    // Other keys and kinds are untouched.
    assert!(store.get_derived("other", &key).await.unwrap().is_none());

    let key = Hash::of_blob(b"cas-derived-raced");
    store
        .put_derived(kind, &key, Bytes::from_static(b"start"))
        .await
        .unwrap();
    let racers =
        (0..16u8).map(|i| store.cas_derived(kind, &key, Some(b"start"), Bytes::from(vec![i])));
    let won: Vec<bool> = futures_util::future::join_all(racers)
        .await
        .into_iter()
        .map(|r| r.unwrap())
        .collect();
    assert_eq!(won.iter().filter(|w| **w).count(), 1, "{won:?}");
    let stored = store.get_derived(kind, &key).await.unwrap().unwrap();
    let winner = won.iter().position(|w| *w).unwrap() as u8;
    assert_eq!(stored, Bytes::from(vec![winner]));

    // Racing first writers: from no row, too, exactly one wins.
    let key = Hash::of_blob(b"cas-derived-raced-absent");
    let racers = (0..16u8).map(|i| store.cas_derived(kind, &key, None, Bytes::from(vec![i])));
    let won: Vec<bool> = futures_util::future::join_all(racers)
        .await
        .into_iter()
        .map(|r| r.unwrap())
        .collect();
    assert_eq!(won.iter().filter(|w| **w).count(), 1, "{won:?}");
    let stored = store.get_derived(kind, &key).await.unwrap().unwrap();
    let winner = won.iter().position(|w| *w).unwrap() as u8;
    assert_eq!(stored, Bytes::from(vec![winner]));
}

/// `cas_derived_many` answers each swap as `cas_derived` would, in order;
/// refuses more than [`crate::CAS_DERIVED_BATCH`] swaps or a key given
/// twice, writing nothing; and of concurrent batches swapping one key from
/// one value, or from no row, exactly one wins that key.
pub async fn check_cas_derived_many_contract(store: &dyn MetaStore) {
    use crate::store::DerivedSwap;
    let kind = "casm";
    let key = |i: u8| Hash([0xE0 ^ i; 32]);
    let swap = |k: Hash, e: Option<&'static [u8]>, n: &'static [u8]| DerivedSwap {
        key: k,
        expected: e.map(Bytes::from_static),
        new: Bytes::from_static(n),
    };
    assert!(store.cas_derived_many(kind, &[]).await.unwrap().is_empty());
    for (i, v) in [(1u8, &b"b"[..]), (2, b"c"), (4, b"e")] {
        store
            .put_derived(kind, &key(i), Bytes::from_static(v))
            .await
            .unwrap();
    }
    let won = store
        .cas_derived_many(
            kind,
            &[
                swap(key(0), None, b"a1"),
                swap(key(1), Some(b"b"), b"b1"),
                swap(key(2), Some(b"x"), b"c1"),
                swap(key(3), Some(b"y"), b"d1"),
                swap(key(4), None, b"e1"),
                swap(key(5), Some(b"b"), b"f1"),
            ],
        )
        .await
        .unwrap();
    assert_eq!(won, [true, true, false, false, false, false]);
    let rows = store
        .get_derived_many(kind, &(0..6).map(key).collect::<Vec<_>>())
        .await
        .unwrap();
    let rows: Vec<Option<&[u8]>> = rows.iter().map(|r| r.as_deref()).collect();
    assert_eq!(
        rows,
        [
            Some(&b"a1"[..]),
            Some(b"b1"),
            Some(b"c"),
            None,
            Some(b"e"),
            None
        ]
    );
    // Another kind's row under the same key is neither read nor written.
    assert!(store.get_derived("other", &key(0)).await.unwrap().is_none());

    // Refused whole: a key given twice, and one swap too many.
    let twice = [swap(key(6), None, b"1"), swap(key(6), None, b"2")];
    let e = store.cas_derived_many(kind, &twice).await.unwrap_err();
    assert!(matches!(e, crate::Error::Invalid(_)), "{e}");
    let many: Vec<DerivedSwap> = (0..=crate::CAS_DERIVED_BATCH as u32)
        .map(|i| DerivedSwap {
            key: Hash::of_blob(&i.to_be_bytes()),
            expected: None,
            new: Bytes::from_static(b"n"),
        })
        .collect();
    let e = store.cas_derived_many(kind, &many).await.unwrap_err();
    assert!(matches!(e, crate::Error::Invalid(_)), "{e}");
    assert!(store.get_derived(kind, &key(6)).await.unwrap().is_none());
    assert!(store
        .get_derived(kind, &many[0].key)
        .await
        .unwrap()
        .is_none());
    // The most a call takes is taken.
    let full = &many[..crate::CAS_DERIVED_BATCH];
    let won = store.cas_derived_many(kind, full).await.unwrap();
    assert!(won.iter().all(|w| *w));

    // Racing batches over the same keys, half of them from a stored row and
    // half from none, every other batch in reverse order (a backend that
    // locks rows in the order given would deadlock): each key has exactly
    // one winner, whose value it holds.
    let raced: Vec<Hash> = (0..8u8).map(|i| Hash([0xA0 + i; 32])).collect();
    for k in &raced[..4] {
        store
            .put_derived(kind, k, Bytes::from_static(b"start"))
            .await
            .unwrap();
    }
    let batches: Vec<Vec<DerivedSwap>> = (0..16u8)
        .map(|r| {
            let mut b: Vec<DerivedSwap> = raced
                .iter()
                .enumerate()
                .map(|(i, k)| DerivedSwap {
                    key: *k,
                    expected: (i < 4).then(|| Bytes::from_static(b"start")),
                    new: Bytes::from(vec![r]),
                })
                .collect();
            if r % 2 == 1 {
                b.reverse();
            }
            b
        })
        .collect();
    let racers = batches.iter().map(|b| store.cas_derived_many(kind, b));
    let won: Vec<Vec<bool>> = futures_util::future::join_all(racers)
        .await
        .into_iter()
        .map(|r| r.unwrap())
        .collect();
    for (i, k) in raced.iter().enumerate() {
        let at = |r: u8| if r % 2 == 1 { raced.len() - 1 - i } else { i };
        let winners: Vec<u8> = (0..16u8).filter(|&r| won[r as usize][at(r)]).collect();
        assert_eq!(winners.len(), 1, "key {i}: {won:?}");
        let stored = store.get_derived(kind, k).await.unwrap().unwrap();
        assert_eq!(stored, Bytes::from(vec![winners[0]]), "key {i}");
    }
}

/// Conformance checks every `MetaStore` implementation should pass. Backend
/// crates call this from their own tests.
/// `put_derived_if_absent` keeps the first row and gives every caller,
/// concurrent ones included, the row that won.
async fn check_put_derived_if_absent(store: &dyn MetaStore) {
    let key = Hash::of_blob(b"once");
    let first = store
        .put_derived_if_absent("once", &key, Bytes::from_static(b"a"))
        .await
        .unwrap();
    assert_eq!(first, &b"a"[..]);
    let again = store
        .put_derived_if_absent("once", &key, Bytes::from_static(b"b"))
        .await
        .unwrap();
    assert_eq!(again, &b"a"[..]);
    assert_eq!(
        store.get_derived("once", &key).await.unwrap().unwrap(),
        &b"a"[..]
    );

    let key = Hash::of_blob(b"once-raced");
    let racers = (0..16u8).map(|i| store.put_derived_if_absent("once", &key, Bytes::from(vec![i])));
    let got = futures_util::future::join_all(racers).await;
    let stored = store.get_derived("once", &key).await.unwrap().unwrap();
    for g in got {
        assert_eq!(g.unwrap(), stored, "every racer gets the row that won");
    }
}

pub async fn check_meta_store_contract(store: &dyn MetaStore) {
    use crate::{FileChange, FileKind, RepoPath};

    let mut changes = BTreeMap::new();
    changes.insert(
        RepoPath::new("x").unwrap(),
        FileChange::Modify {
            content: Hash::of_blob(b"x"),
            kind: FileKind::Regular,
            size: 1,
        },
    );
    let cs = Changeset {
        parents: vec![],
        author: "t".into(),
        timestamp: 1,
        message: "m".into(),
        changes,
        extra: BTreeMap::new(),
    };
    let id = store.put_changeset(&cs).await.unwrap();
    assert_eq!(id, cs.id());
    assert_eq!(
        store.put_changeset(&cs).await.unwrap(),
        id,
        "put is idempotent"
    );
    assert_eq!(store.get_changeset(&id).await.unwrap().as_ref(), Some(&cs));
    let missing = ChangesetId(Hash::of_blob(b"missing"));
    assert!(store.get_changeset(&missing).await.unwrap().is_none());

    assert!(store.get_ref("main").await.unwrap().is_none());
    assert!(
        !store.cas_ref("main", Some(id), Some(id)).await.unwrap(),
        "wrong expected"
    );
    assert!(store.cas_ref("main", None, Some(id)).await.unwrap());
    assert!(
        !store.cas_ref("main", None, Some(id)).await.unwrap(),
        "already exists"
    );
    assert_eq!(store.get_ref("main").await.unwrap(), Some(id));
    assert_eq!(store.list_refs().await.unwrap().get("main"), Some(&id));
    assert!(
        store.cas_ref("main", Some(id), None).await.unwrap(),
        "delete"
    );
    assert!(store.get_ref("main").await.unwrap().is_none());

    check_list_changesets(store).await;
    check_prefix_lookup(store).await;
    check_ref_log(store).await;
    check_ref_chain_log(store).await;
    check_land_ids(store).await;
    // Every backend records them on a current schema.
    assert!(
        store.supports_stored_at(),
        "a backend must report store times"
    );
    check_stored_at(store, &cs).await;
    check_delete_changesets(store).await;

    let key = Hash::of_blob(b"k");
    assert!(store.get_derived("kind", &key).await.unwrap().is_none());
    store
        .put_derived("kind", &key, Bytes::from_static(b"v"))
        .await
        .unwrap();
    store
        .put_derived("kind", &key, Bytes::from_static(b"v"))
        .await
        .unwrap();
    assert_eq!(
        store.get_derived("kind", &key).await.unwrap().unwrap(),
        &b"v"[..]
    );
    assert!(store.get_derived("other", &key).await.unwrap().is_none());

    check_put_derived_if_absent(store).await;
    check_cas_derived_contract(store).await;
    check_cas_derived_many_contract(store).await;
    check_insert_once_contract(store).await;
    // A store may have no guards (the operator then keeps older servers
    // away), but one that says it has them is held to them.
    if store.write_guard(crate::review::REVIEW_KIND).await.unwrap() != WriteGuard::Unsupported {
        check_write_guard_contract(store, false).await;
    }
    check_list_derived(store).await;
    check_delete_derived_steps(store).await;
    check_batched_reads(store).await;
    check_reads_within(store).await;
    check_batched_writes(store).await;
    check_rewrites(store).await;
    if store.supports_review_requests() {
        check_review_request_contract(store).await;
    }
}

/// Through every write path, an identical write leaves the row alone (same
/// value, no second row) and a different value replaces it. Derivation is
/// deterministic, so racing derivations write identical rows; review
/// verdicts rely on the last write winning. Backends that can skip the
/// identical write (Postgres, SQLite) also test that the row is not
/// rewritten.
async fn check_rewrites(store: &dyn MetaStore) {
    let key = |n: u32| Hash::of_blob(format!("rewrite {n}").as_bytes());
    let value = |tag: &str, n: u32| Bytes::from(format!("{tag} {n}"));
    let cs = |n: i64| Changeset {
        parents: vec![],
        author: "t".into(),
        timestamp: 5000 + n,
        message: format!("rewrite {n}"),
        changes: BTreeMap::new(),
        extra: BTreeMap::new(),
    };
    let write = |tag: &'static str| async move {
        let row = |n: u32| DerivedRow::new("rewrite", key(n), value(tag, n));
        store
            .put_derived("rewrite", &key(0), value(tag, 0))
            .await
            .unwrap();
        store.put_derived_many(&[row(1)]).await.unwrap();
        store
            .put_changeset_with_derived(&cs(1), &[row(2)])
            .await
            .unwrap();
        store
            .put_changesets_with_derived(&[cs(2)], &[row(3)])
            .await
            .unwrap();
    };
    let check = |tag: &'static str| async move {
        for n in 0..4 {
            assert_eq!(
                store.get_derived("rewrite", &key(n)).await.unwrap(),
                Some(value(tag, n)),
                "row {n} after writing {tag:?}"
            );
        }
        assert_eq!(
            store.list_derived("rewrite", None, 10).await.unwrap().len(),
            4,
            "one row per key"
        );
    };
    write("same").await;
    write("same").await;
    check("same").await;
    write("changed").await;
    check("changed").await;
}

/// The batched writes store what the single writes would, applied in order:
/// a key given twice keeps its last value, an empty batch writes nothing,
/// repeating a write is harmless, and rows reach exactly their kind. A
/// changeset written with its rows is readable with all of them, and writing
/// it again still writes the rows it comes with.
async fn check_batched_writes(store: &dyn MetaStore) {
    let key = |n: u32| Hash::of_blob(format!("batch write {n}").as_bytes());
    let row =
        |kind: &str, n: u32, v: &str| DerivedRow::new(kind, key(n), Bytes::from(v.to_string()));
    let get =
        |kind: &'static str, n: u32| async move { store.get_derived(kind, &key(n)).await.unwrap() };

    store.put_derived_many(&[]).await.unwrap();
    store
        .put_derived("bw-a", &key(0), Bytes::from_static(b"old"))
        .await
        .unwrap();
    let rows = [
        row("bw-a", 0, "new"),
        row("bw-a", 1, "first"),
        row("bw-b", 1, "other kind"),
        row("bw-a", 1, "last"),
        row("bw-a", 2, "two"),
    ];
    store.put_derived_many(&rows).await.unwrap();
    store.put_derived_many(&rows).await.unwrap();
    assert_eq!(get("bw-a", 0).await.unwrap(), &b"new"[..], "overwrites");
    assert_eq!(get("bw-a", 1).await.unwrap(), &b"last"[..], "last wins");
    assert_eq!(get("bw-b", 1).await.unwrap(), &b"other kind"[..]);
    assert_eq!(get("bw-a", 2).await.unwrap(), &b"two"[..]);
    assert!(get("bw-b", 0).await.is_none(), "kinds stay apart");
    assert_eq!(
        store.list_derived("bw-a", None, 10).await.unwrap().len(),
        3,
        "no stray rows"
    );
    // Larger than any reasonable statement parameter limit per batch.
    let many: Vec<DerivedRow> = (0..2500)
        .map(|n| row("bw-many", n % 2000, &format!("v{n}")))
        .collect();
    store.put_derived_many(&many).await.unwrap();
    let listed = store.list_derived("bw-many", None, 5000).await.unwrap();
    assert_eq!(listed.len(), 2000);
    for (k, v) in [(5, "v2005"), (1999, "v1999"), (0, "v2000")] {
        assert_eq!(get("bw-many", k).await.unwrap(), v.as_bytes(), "row {k}");
    }

    let cs = |n: i64| Changeset {
        parents: vec![],
        author: "t".into(),
        timestamp: 4000 + n,
        message: format!("with rows {n}"),
        changes: BTreeMap::new(),
        extra: BTreeMap::new(),
    };
    let one = cs(1);
    let rows = [row("bw-cs", 10, "ten"), row("bw-cs", 11, "eleven")];
    let id = store.put_changeset_with_derived(&one, &rows).await.unwrap();
    assert_eq!(id, one.id());
    assert_eq!(store.get_changeset(&id).await.unwrap().as_ref(), Some(&one));
    assert_eq!(get("bw-cs", 10).await.unwrap(), &b"ten"[..]);
    assert_eq!(get("bw-cs", 11).await.unwrap(), &b"eleven"[..]);
    assert_eq!(
        store.put_changeset_with_derived(&one, &rows).await.unwrap(),
        id,
        "idempotent"
    );
    // A stored changeset still gets the rows it comes with.
    store
        .put_changeset_with_derived(&one, &[row("bw-cs", 12, "twelve")])
        .await
        .unwrap();
    assert_eq!(get("bw-cs", 12).await.unwrap(), &b"twelve"[..]);
    let two = cs(2);
    let id2 = store.put_changeset_with_derived(&two, &[]).await.unwrap();
    assert_eq!(
        store.get_changeset(&id2).await.unwrap().as_ref(),
        Some(&two)
    );
    let three = cs(3);
    let id3 = store
        .put_changeset_with_derived(&three, &many)
        .await
        .unwrap();
    assert_eq!(
        store.get_changeset(&id3).await.unwrap().as_ref(),
        Some(&three)
    );
    // Many changesets and rows at once, a key given twice keeping its last
    // value, and already stored changesets accepted again.
    let (four, five) = (cs(4), cs(5));
    let batch_rows = [
        row("bw-css", 1, "first"),
        row("bw-css", 2, "two"),
        row("bw-css", 1, "last"),
    ];
    store
        .put_changesets_with_derived(&[four.clone(), five.clone(), one.clone()], &batch_rows)
        .await
        .unwrap();
    for c in [&four, &five, &one] {
        assert_eq!(
            store.get_changeset(&c.id()).await.unwrap().as_ref(),
            Some(c)
        );
    }
    assert_eq!(get("bw-css", 1).await.unwrap(), &b"last"[..]);
    assert_eq!(get("bw-css", 2).await.unwrap(), &b"two"[..]);
    store
        .put_changesets_with_derived(std::slice::from_ref(&four), &batch_rows)
        .await
        .unwrap();
    store.put_changesets_with_derived(&[], &[]).await.unwrap();
    for kind in ["bw-a", "bw-b", "bw-many", "bw-cs", "bw-css"] {
        store.delete_derived_kind(kind).await.unwrap();
    }
}

/// [`MetaStore::get_changesets_within`] answers a prefix of what
/// [`MetaStore::get_changesets`] does, and asking again from where it
/// stopped answers the rest: for every budget, whichever id the cut falls
/// on, absent and repeated ids before, at and after it. A `None` past the
/// cut would end a walk early without an error. Public so a backend can
/// run it again with its cut tuned tighter or looser than the budget.
pub async fn check_reads_within(store: &dyn MetaStore) {
    let mut ids: Vec<ChangesetId> = Vec::new();
    for n in 0..8i64 {
        let cs = Changeset {
            parents: ids.last().copied().into_iter().collect(),
            author: "t".into(),
            timestamp: 3200 + n,
            // Sizes that differ, so the cut falls on every position.
            message: format!("within {n} {}", "m".repeat((n as usize * 977) % 3000)),
            changes: BTreeMap::new(),
            extra: BTreeMap::new(),
        };
        ids.push(store.put_changeset(&cs).await.unwrap());
    }
    let absent = |n: u8| ChangesetId(Hash::of_blob(&[b'w', n]));
    let ask = [
        absent(0),
        ids[0],
        ids[1],
        absent(1),
        ids[2],
        ids[1],
        ids[3],
        absent(1),
        absent(2),
        ids[4],
        ids[0],
        ids[5],
        absent(3),
        ids[6],
        ids[7],
        ids[6],
        absent(4),
    ];
    assert!(store
        .get_changesets_within(&[], 0)
        .await
        .unwrap()
        .is_empty());
    let whole = store.get_changesets(&ask).await.unwrap();
    let sizes: Vec<usize> = whole
        .iter()
        .map(|c| c.as_ref().map_or(0, crate::heap_size::changeset_held))
        .collect();
    let total: usize = sizes.iter().sum();
    let mut budgets = vec![0, 1, total, total + 1, usize::MAX];
    let mut sum = 0;
    for s in &sizes {
        sum += s;
        budgets.extend([sum.saturating_sub(1), sum, sum + 1, sum / 2]);
    }
    for budget in budgets {
        let mut at = 0;
        while at < ask.len() {
            let got = store
                .get_changesets_within(&ask[at..], budget)
                .await
                .unwrap();
            let k = got.len();
            assert!(
                (1..=ask.len() - at).contains(&k),
                "{k} answered from {at} within {budget}"
            );
            assert_eq!(
                got[..],
                whole[at..at + k],
                "from {at} within {budget}: a prefix of get_changesets"
            );
            let before: usize = sizes[at..at + k - 1].iter().sum();
            assert!(
                k == 1 || before < budget,
                "from {at} within {budget}: read on past the budget ({before})"
            );
            if budget == usize::MAX {
                assert_eq!(k, ask.len(), "no budget answers every id");
            }
            at += k;
        }
    }
    let only_absent = [absent(5), absent(6), absent(5)];
    assert_eq!(
        store
            .get_changesets_within(&only_absent, usize::MAX)
            .await
            .unwrap(),
        vec![None, None, None]
    );
    assert_eq!(
        store.get_changesets_within(&only_absent, 0).await.unwrap()[..],
        [None],
        "an absent id is answered even within nothing"
    );
}

/// The batched reads answer exactly what the single reads do: one slot per
/// requested id in request order, `None` for absent ids, repeats answered at
/// every position, nothing for an empty request, and other kinds untouched.
async fn check_batched_reads(store: &dyn MetaStore) {
    let mut ids = Vec::new();
    let mut want = Vec::new();
    for n in 0..5 {
        let cs = Changeset {
            parents: ids.last().copied().into_iter().collect(),
            author: "t".into(),
            timestamp: 3000 + n,
            message: format!("batch {n}"),
            changes: BTreeMap::new(),
            extra: BTreeMap::from([("k".to_string(), n.to_string())]),
        };
        ids.push(store.put_changeset(&cs).await.unwrap());
        want.push(cs);
    }
    let absent = ChangesetId(Hash::of_blob(b"batch absent"));
    assert!(store.get_changesets(&[]).await.unwrap().is_empty());
    let ask = [ids[3], absent, ids[0], ids[3], ids[4], absent, ids[1]];
    let got = store.get_changesets(&ask).await.unwrap();
    assert_eq!(got.len(), ask.len(), "one slot per id");
    for (id, cs) in ask.iter().zip(&got) {
        assert_eq!(cs.as_ref(), store.get_changeset(id).await.unwrap().as_ref());
    }
    assert_eq!(got[0].as_ref(), Some(&want[3]));
    assert_eq!(got[1], None);
    assert_eq!(got[3], got[0], "a repeat is answered again");
    assert_eq!(
        store.get_changesets(&[absent]).await.unwrap(),
        vec![None],
        "only absent ids"
    );

    // Parents alone answer the same shape, from the same rows.
    let merge = store
        .put_changeset(&Changeset {
            parents: vec![ids[4], ids[2]],
            author: "t".into(),
            timestamp: 3100,
            message: "batch merge".into(),
            changes: BTreeMap::new(),
            extra: BTreeMap::new(),
        })
        .await
        .unwrap();
    assert!(store.get_parents(&[]).await.unwrap().is_empty());
    let ask = [merge, ids[3], absent, ids[0], ids[3], absent, ids[1], merge];
    let got = store.get_parents(&ask).await.unwrap();
    assert_eq!(got.len(), ask.len(), "one slot per id");
    for (id, parents) in ask.iter().zip(&got) {
        let whole = store.get_changeset(id).await.unwrap();
        assert_eq!(parents.as_ref(), whole.map(|c| c.parents).as_ref());
    }
    assert_eq!(
        got[0],
        Some(vec![ids[4], ids[2]]),
        "a merge keeps its order"
    );
    assert_eq!(got[1], Some(vec![ids[2]]));
    assert_eq!(got[2], None);
    assert_eq!(got[3], Some(vec![]), "a root has no parents");
    assert_eq!(got[4], got[1], "a repeat is answered again");
    assert_eq!(got[7], got[0]);
    assert_eq!(
        store.get_parents(&[absent, absent]).await.unwrap(),
        vec![None, None],
        "only absent ids"
    );

    let key = |n: u32| Hash::of_blob(format!("batch key {n}").as_bytes());
    for n in 0..4 {
        store
            .put_derived("bd-a", &key(n), Bytes::from(format!("a{n}")))
            .await
            .unwrap();
    }
    store
        .put_derived("bd-b", &key(9), Bytes::from_static(b"b9"))
        .await
        .unwrap();
    assert!(store
        .get_derived_many("bd-a", &[])
        .await
        .unwrap()
        .is_empty());
    let ask = [key(2), key(9), key(0), key(2), key(7), key(3)];
    let got = store.get_derived_many("bd-a", &ask).await.unwrap();
    let want: Vec<Option<Bytes>> = vec![
        Some(Bytes::from_static(b"a2")),
        None,
        Some(Bytes::from_static(b"a0")),
        Some(Bytes::from_static(b"a2")),
        None,
        Some(Bytes::from_static(b"a3")),
    ];
    assert_eq!(got, want, "in order, absent and other-kind keys are None");
    for (k, v) in ask.iter().zip(&got) {
        assert_eq!(v, &store.get_derived("bd-a", k).await.unwrap());
    }
    assert_eq!(
        store.get_derived_many("bd-b", &[key(9)]).await.unwrap(),
        vec![Some(Bytes::from_static(b"b9"))]
    );
    // Several kinds at once answer as `get_derived_many` per read, empty
    // and repeated reads included.
    let none: &[Hash] = &[];
    let b_keys = [key(9), key(2)];
    let reads: Vec<(&str, &[Hash])> = vec![
        ("bd-a", &ask),
        ("bd-b", &b_keys),
        ("bd-a", none),
        ("bd-missing", &ask[..2]),
        ("bd-a", &ask[1..3]),
    ];
    let got = store.get_derived_kinds(&reads).await.unwrap();
    assert_eq!(got.len(), reads.len(), "one answer per read");
    for ((kind, keys), answer) in reads.iter().zip(&got) {
        assert_eq!(
            answer,
            &store.get_derived_many(kind, keys).await.unwrap(),
            "get_derived_kinds read {kind} as get_derived_many"
        );
    }
    assert!(store.get_derived_kinds(&[]).await.unwrap().is_empty());
    assert_eq!(
        store.get_derived_kinds(&[("bd-a", none)]).await.unwrap(),
        vec![Vec::<Option<Bytes>>::new()]
    );
    // Larger than any reasonable statement parameter limit per batch.
    let many: Vec<Hash> = (0..2500).map(|n| key(n % 6)).collect();
    let got = store.get_derived_many("bd-a", &many).await.unwrap();
    assert_eq!(got.len(), many.len());
    assert!(got.iter().zip(&many).all(
        |(v, k)| v.is_some() == (*k == key(0) || *k == key(1) || *k == key(2) || *k == key(3))
    ));
    let many_ids: Vec<ChangesetId> = (0..2500)
        .map(|n| if n % 7 == 0 { absent } else { ids[n % 5] })
        .collect();
    let got = store.get_changesets(&many_ids).await.unwrap();
    assert!(got
        .iter()
        .zip(&many_ids)
        .all(|(cs, id)| cs.as_ref().map(Changeset::id) == (*id != absent).then_some(*id)));
    store.delete_derived_kind("bd-a").await.unwrap();
    store.delete_derived_kind("bd-b").await.unwrap();
}

/// Listing derived rows pages in key order without gaps or repeats, stays
/// within one kind, and deleting a kind removes exactly its rows.
async fn check_list_derived(store: &dyn MetaStore) {
    let row = |kind: &str, n: u32| {
        (
            Hash::of_blob(format!("{kind}/{n}").as_bytes()),
            Bytes::from(format!("{kind}:{n}")),
        )
    };
    assert!(store
        .list_derived("ld-none", None, 10)
        .await
        .unwrap()
        .is_empty());
    assert_eq!(store.delete_derived_kind("ld-none").await.unwrap(), 0);

    let mut want_a: Vec<_> = (0..7).map(|n| row("ld-a", n)).collect();
    for (k, v) in &want_a {
        store.put_derived("ld-a", k, v.clone()).await.unwrap();
    }
    for n in 0..3 {
        let (k, v) = row("ld-b", n);
        store.put_derived("ld-b", &k, v).await.unwrap();
    }
    want_a.sort_by_key(|(k, _)| *k);

    let mut got = Vec::new();
    let mut after = None;
    loop {
        let page = store.list_derived("ld-a", after, 3).await.unwrap();
        assert!(page.len() <= 3, "limit is honoured");
        let Some((last, _)) = page.last().cloned() else {
            break;
        };
        after = Some(last);
        got.extend(page);
    }
    assert_eq!(got, want_a, "ascending, complete, one kind only");
    // The keys alone, paged the same way.
    let mut keys = Vec::new();
    let mut after = None;
    loop {
        let page = store.list_derived_keys("ld-a", after, 3).await.unwrap();
        assert!(page.len() <= 3, "limit is honoured");
        let Some(&last) = page.last() else {
            break;
        };
        after = Some(last);
        keys.extend(page);
    }
    assert_eq!(
        keys,
        want_a.iter().map(|(k, _)| *k).collect::<Vec<_>>(),
        "list_derived_keys lists list_derived's keys"
    );
    // Presence by key, in order, duplicates and other kinds included.
    let absent = Hash::of_blob(b"ld-absent");
    let b0 = row("ld-b", 0).0;
    assert_eq!(
        store
            .derived_present("ld-a", &[want_a[2].0, absent, b0, want_a[2].0])
            .await
            .unwrap(),
        [true, false, false, true]
    );
    assert!(store.derived_present("ld-a", &[]).await.unwrap().is_empty());
    assert!(
        store
            .list_derived("ld-a", Some(want_a[6].0), 10)
            .await
            .unwrap()
            .is_empty(),
        "`after` is exclusive"
    );
    assert_eq!(
        store.list_derived("ld-a", None, 100).await.unwrap().len(),
        7
    );

    assert_eq!(store.delete_derived_kind("ld-a").await.unwrap(), 7);
    assert!(store
        .list_derived("ld-a", None, 100)
        .await
        .unwrap()
        .is_empty());
    for (k, _) in &want_a {
        assert!(store.get_derived("ld-a", k).await.unwrap().is_none());
    }
    assert_eq!(
        store.list_derived("ld-b", None, 100).await.unwrap().len(),
        3
    );
    assert_eq!(
        store.delete_derived_kind("ld-a").await.unwrap(),
        0,
        "idempotent"
    );
    assert_eq!(store.delete_derived_kind("ld-b").await.unwrap(), 3);
}

/// Dropping kinds step by step: counts are exact, the kinds asked for go
/// in one delete with a count per kind, other kinds are untouched, and a
/// delete abandoned part way (a killed `repair drop`) is finished by
/// starting again. Enough rows, with values of realistic size, that a
/// database backend takes several steps.
async fn check_delete_derived_steps(store: &dyn MetaStore) {
    let key = |kind: &str, n: u32| Hash::of_blob(format!("{kind}/{n}").as_bytes());
    let value = |n: u32| Bytes::from(vec![(n % 251) as u8; 700 + (n as usize % 600)]);
    let (a, b, keep) = ("dds-a", "dds-b", "dds-keep");
    let mut rows = Vec::new();
    for n in 0..3000 {
        rows.push(DerivedRow::new(a, key(a, n), value(n)));
        if n % 10 == 0 {
            rows.push(DerivedRow::new(keep, key(keep, n), value(n)));
        }
        if n % 1000 == 0 {
            rows.push(DerivedRow::new(b, key(b, n), value(n)));
        }
    }
    for chunk in rows.chunks(500) {
        store.put_derived_many(chunk).await.unwrap();
    }
    assert_eq!(store.count_derived(a).await.unwrap(), 3000);
    assert_eq!(store.count_derived(b).await.unwrap(), 3);
    assert_eq!(store.count_derived(keep).await.unwrap(), 300);
    assert_eq!(store.count_derived("dds-none").await.unwrap(), 0);

    // Killed after the first step that deleted anything.
    let kinds = [a, b];
    let mut first = [0u64; 2];
    let mut cursor: Option<Vec<u8>> = None;
    loop {
        let step = store
            .delete_derived_step(&kinds, cursor.as_deref())
            .await
            .unwrap();
        assert_eq!(step.deleted.len(), 2, "one count per kind");
        assert!(step.done <= step.total, "{step:?}");
        first[0] += step.deleted[0];
        first[1] += step.deleted[1];
        match step.next {
            Some(next) if first == [0, 0] => cursor = Some(next),
            _ => break,
        }
    }
    assert!(first[0] > 0, "the first steps deleted rows of the big kind");
    // Started again from scratch, as a re-run of the command would.
    let mut again = [0u64; 2];
    let mut cursor: Option<Vec<u8>> = None;
    let mut steps = 0;
    loop {
        let step = store
            .delete_derived_step(&kinds, cursor.as_deref())
            .await
            .unwrap();
        again[0] += step.deleted[0];
        again[1] += step.deleted[1];
        steps += 1;
        assert!(steps < 100_000, "the delete ends");
        match step.next {
            Some(next) => cursor = Some(next),
            None => break,
        }
    }
    assert_eq!(first[0] + again[0], 3000, "every row of a, once");
    assert_eq!(first[1] + again[1], 3, "every row of b, once");
    assert_eq!(store.count_derived(a).await.unwrap(), 0);
    assert_eq!(store.count_derived(b).await.unwrap(), 0);
    assert!(store.list_derived(a, None, 10).await.unwrap().is_empty());
    assert!(store.get_derived(b, &key(b, 0)).await.unwrap().is_none());
    assert_eq!(store.count_derived(keep).await.unwrap(), 300, "untouched");
    for n in (0..3000).step_by(10) {
        assert_eq!(
            store.get_derived(keep, &key(keep, n)).await.unwrap(),
            Some(value(n)),
            "other kinds keep their values"
        );
    }
    assert_eq!(store.delete_derived_kind(a).await.unwrap(), 0, "idempotent");
    assert_eq!(store.delete_derived_kind(keep).await.unwrap(), 300);
}

/// The ref log: one entry per change that happened, none for a lost or empty
/// swap, newest first, filterable by ref and pageable by `seq`.
async fn check_ref_log(store: &dyn MetaStore) {
    let mut ids = Vec::new();
    for n in 0..4 {
        let cs = Changeset {
            parents: vec![],
            author: "t".into(),
            timestamp: 2000 + n,
            message: format!("reflog {n}"),
            changes: BTreeMap::new(),
            extra: BTreeMap::new(),
        };
        ids.push(store.put_changeset(&cs).await.unwrap());
    }
    let (a, b, c, d) = (ids[0], ids[1], ids[2], ids[3]);
    let log =
        |name: &'static str| async move { store.ref_log(Some(name), None, 1000).await.unwrap() };

    assert!(log("rl/x").await.is_empty());
    let land = RefUpdateContext::new("land")
        .actor(Some("alice"))
        .message("landed a");
    let before = now_secs();
    assert!(store
        .cas_ref_logged("rl/x", None, Some(a), &land)
        .await
        .unwrap());
    let entries = log("rl/x").await;
    assert_eq!(entries.len(), 1, "create is logged");
    let e = &entries[0];
    assert_eq!((e.name.as_str(), e.old, e.new), ("rl/x", None, Some(a)));
    assert_eq!(e.actor.as_deref(), Some("alice"));
    assert_eq!(e.operation, "land");
    assert_eq!(e.message.as_deref(), Some("landed a"));
    assert!(
        (before - 5..=now_secs() + 5).contains(&e.time),
        "server clock time"
    );

    // Lost swaps and swaps that change nothing write nothing.
    assert!(!store.cas_ref("rl/x", None, Some(b)).await.unwrap());
    assert!(!store.cas_ref("rl/x", Some(b), Some(c)).await.unwrap());
    assert!(!store.cas_ref("rl/x", Some(b), None).await.unwrap());
    assert!(store.cas_ref("rl/x", Some(a), Some(a)).await.unwrap());
    assert!(store.cas_ref("rl/absent", None, None).await.unwrap());
    assert_eq!(log("rl/x").await.len(), 1, "no entry without a change");
    assert!(log("rl/absent").await.is_empty());

    // `cas_ref` logs with the default context.
    assert!(store.cas_ref("rl/x", Some(a), Some(b)).await.unwrap());
    assert!(store.cas_ref("rl/y", None, Some(c)).await.unwrap());
    let undo = RefUpdateContext::new("undo").actor(None::<String>);
    assert!(store
        .cas_ref_logged("rl/x", Some(b), None, &undo)
        .await
        .unwrap());
    assert!(store
        .cas_ref_logged("rl/x", None, Some(d), &RefUpdateContext::new("import"))
        .await
        .unwrap());
    // A name that merely starts with another is a different ref.
    assert!(store.cas_ref("rl/xy", None, Some(a)).await.unwrap());

    let entries = log("rl/x").await;
    assert_eq!(entries.len(), 4);
    assert!(
        entries.windows(2).all(|w| w[0].seq > w[1].seq),
        "newest first"
    );
    assert!(entries.iter().all(|e| e.name == "rl/x"), "per-ref filter");
    let steps: Vec<_> = entries.iter().rev().map(|e| (e.old, e.new)).collect();
    assert_eq!(
        steps,
        [
            (None, Some(a)),
            (Some(a), Some(b)),
            (Some(b), None),
            (None, Some(d))
        ],
        "create, move, delete and recreate replay to the head"
    );
    let ops: Vec<_> = entries.iter().rev().map(|e| e.operation.as_str()).collect();
    assert_eq!(ops, ["land", "cas", "undo", "import"]);
    assert_eq!(entries[0].actor, None);
    assert_eq!(entries[0].message, None);
    assert_eq!(store.get_ref("rl/x").await.unwrap(), Some(d));

    // Across refs: one sequence, in the order the moves happened.
    let all = store.ref_log(None, None, 1000).await.unwrap();
    assert!(all.windows(2).all(|w| w[0].seq > w[1].seq));
    let pos = |name: &str, new: Option<ChangesetId>| {
        all.iter()
            .position(|e| e.name == name && e.new == new)
            .unwrap()
    };
    assert!(pos("rl/xy", Some(a)) < pos("rl/x", Some(d)), "newest first");
    assert!(pos("rl/x", Some(d)) < pos("rl/y", Some(c)));
    assert!(pos("rl/y", Some(c)) < pos("rl/x", Some(b)));
    let ys = log("rl/y").await;
    assert_eq!((ys.len(), ys[0].old, ys[0].new), (1, None, Some(c)));

    // Paging by `before_seq` is complete, ordered and respects `limit`.
    let mut paged = Vec::new();
    let mut before = None;
    loop {
        let page = store.ref_log(Some("rl/x"), before, 3).await.unwrap();
        assert!(page.len() <= 3, "page exceeds limit");
        let Some(last) = page.last().map(|e| e.seq) else {
            break;
        };
        paged.extend(page);
        before = Some(last);
    }
    assert_eq!(paged, entries, "paging does not change the log");
    let mut paged_all = Vec::new();
    let mut before = None;
    loop {
        let page = store.ref_log(None, before, 2).await.unwrap();
        let Some(last) = page.last().map(|e| e.seq) else {
            break;
        };
        paged_all.extend(page);
        before = Some(last);
    }
    assert_eq!(paged_all, all);
    assert!(store.ref_log(None, None, 0).await.unwrap().is_empty());
    let first = store.ref_log(None, None, 1).await.unwrap();
    assert_eq!(first, all[..1]);
    let oldest = entries.last().unwrap().seq;
    assert!(store
        .ref_log(Some("rl/x"), Some(oldest), 10)
        .await
        .unwrap()
        .is_empty());
}

/// Land keys are stored with their move, atomically, found by id per ref,
/// and never recorded twice for one ref (ADR 0057).
async fn check_land_ids(store: &dyn MetaStore) {
    use crate::store::LandKey;
    use crate::Error;

    let mut ids = Vec::new();
    for n in 0..4 {
        let cs = Changeset {
            parents: vec![],
            author: "t".into(),
            timestamp: 4000 + n,
            message: format!("land ids {n}"),
            changes: BTreeMap::new(),
            extra: BTreeMap::new(),
        };
        ids.push(store.put_changeset(&cs).await.unwrap());
    }
    let (a, b, c, d) = (ids[0], ids[1], ids[2], ids[3]);
    let lid = |n: u8| LandId::from_bytes(&[n; 16]).unwrap();
    let ctx = |n: u8, cs: ChangesetId| {
        RefUpdateContext::new("land").land(Some(LandKey {
            id: lid(n),
            changeset: cs,
        }))
    };
    let find = |name: &'static str, ns: Vec<u8>| async move {
        let want: Vec<LandId> = ns.iter().map(|n| lid(*n)).collect();
        store.find_lands(name, &want).await.unwrap()
    };
    assert!(store.find_lands("li/x", &[]).await.unwrap().is_empty());
    assert_eq!(find("li/x", vec![1]).await, [None]);

    assert!(store
        .cas_ref_logged("li/x", None, Some(a), &ctx(1, a))
        .await
        .unwrap());
    let seq = store.ref_log(Some("li/x"), None, 1).await.unwrap()[0].seq;
    assert_eq!(
        find("li/x", vec![1, 2]).await,
        [
            Some(LandRecord {
                changeset: a,
                landed: a,
                seq
            }),
            None
        ]
    );

    // A chain records each step's key with that step's entry; a rebased land
    // records what was asked for and where it went.
    let chain = [
        RefStep {
            new: Some(b),
            ctx: ctx(2, c),
        },
        RefStep {
            new: Some(c),
            ctx: RefUpdateContext::new("land"),
        },
        RefStep {
            new: Some(d),
            ctx: ctx(3, d),
        },
    ];
    assert_eq!(
        store
            .cas_ref_logged_chain("li/x", Some(a), &chain)
            .await
            .unwrap(),
        3
    );
    let log = store.ref_log(Some("li/x"), None, 10).await.unwrap();
    let seq_of = |new| log.iter().find(|e| e.new == Some(new)).unwrap().seq;
    let found = find("li/x", vec![3, 2, 1, 4]).await;
    assert_eq!(
        found,
        [
            Some(LandRecord {
                changeset: d,
                landed: d,
                seq: seq_of(d)
            }),
            Some(LandRecord {
                changeset: c,
                landed: b,
                seq: seq_of(b)
            }),
            Some(LandRecord {
                changeset: a,
                landed: a,
                seq
            }),
            None
        ]
    );

    // Ids are per ref.
    assert_eq!(find("li/y", vec![1]).await, [None]);
    assert!(store
        .cas_ref_logged("li/y", None, Some(b), &ctx(1, b))
        .await
        .unwrap());
    assert_eq!(find("li/y", vec![1]).await[0].unwrap().landed, b);
    assert_eq!(find("li/x", vec![1]).await[0].unwrap().landed, a);

    // A recorded id is never recorded again: a swap that would happen fails
    // with Conflict and changes nothing; a lost swap is just lost.
    let entries = store.ref_log(Some("li/x"), None, 100).await.unwrap().len();
    assert!(matches!(
        store
            .cas_ref_logged("li/x", Some(d), Some(a), &ctx(2, a))
            .await,
        Err(Error::Conflict(_))
    ));
    assert!(!store
        .cas_ref_logged("li/x", Some(a), Some(b), &ctx(2, b))
        .await
        .unwrap());
    let taken = [
        RefStep {
            new: Some(a),
            ctx: ctx(9, a),
        },
        RefStep {
            new: Some(b),
            ctx: ctx(3, b),
        },
    ];
    assert!(matches!(
        store.cas_ref_logged_chain("li/x", Some(d), &taken).await,
        Err(Error::Conflict(_))
    ));
    assert_eq!(store.get_ref("li/x").await.unwrap(), Some(d));
    assert_eq!(
        store.ref_log(Some("li/x"), None, 100).await.unwrap().len(),
        entries
    );
    assert_eq!(find("li/x", vec![9]).await, [None], "nothing of it applied");

    // One id twice in a chain, or on a delete, is refused.
    let twice = [
        RefStep {
            new: Some(a),
            ctx: ctx(7, a),
        },
        RefStep {
            new: Some(b),
            ctx: ctx(7, b),
        },
    ];
    assert!(matches!(
        store.cas_ref_logged_chain("li/x", Some(d), &twice).await,
        Err(Error::Invalid(_))
    ));
    assert!(matches!(
        store
            .cas_ref_logged("li/x", Some(d), None, &ctx(8, d))
            .await,
        Err(Error::Invalid(_))
    ));
    assert_eq!(store.get_ref("li/x").await.unwrap(), Some(d));
    assert_eq!(find("li/x", vec![7, 8]).await, [None, None]);

    // Moves without a key record none, and the record outlives later moves
    // and even the ref.
    assert!(store.cas_ref("li/x", Some(d), None).await.unwrap());
    assert!(store.cas_ref("li/x", None, Some(c)).await.unwrap());
    assert_eq!(find("li/x", vec![1]).await[0].unwrap().landed, a);
}

/// A chained swap logs one entry per step, oldest first and replaying to the
/// head, or nothing when the ref is not where the caller expects.
async fn check_ref_chain_log(store: &dyn MetaStore) {
    let mut ids = Vec::new();
    for n in 0..4 {
        let cs = Changeset {
            parents: vec![],
            author: "t".into(),
            timestamp: 3000 + n,
            message: format!("chain {n}"),
            changes: BTreeMap::new(),
            extra: BTreeMap::new(),
        };
        ids.push(store.put_changeset(&cs).await.unwrap());
    }
    let (a, b, c, d) = (ids[0], ids[1], ids[2], ids[3]);
    let step = |new: ChangesetId, who: &str| RefStep {
        new: Some(new),
        ctx: RefUpdateContext::new("land")
            .actor(Some(who))
            .message(format!("landed by {who}")),
    };
    assert!(store.cas_ref("ch/x", None, Some(a)).await.unwrap());
    let chain = [step(b, "w1"), step(c, "w2"), step(d, "w3")];

    // Not where the caller expects: nothing moves, nothing is logged.
    assert_eq!(
        store
            .cas_ref_logged_chain("ch/x", Some(c), &chain)
            .await
            .unwrap(),
        0
    );
    assert_eq!(
        store
            .cas_ref_logged_chain("ch/x", None, &chain)
            .await
            .unwrap(),
        0
    );
    assert_eq!(store.get_ref("ch/x").await.unwrap(), Some(a));
    assert_eq!(
        store.ref_log(Some("ch/x"), None, 100).await.unwrap().len(),
        1
    );

    // Steps that do not move, or a chain back to the start, are refused.
    for bad in [
        vec![],
        vec![step(a, "w")],
        vec![step(b, "w"), step(b, "w")],
        vec![step(b, "w"), step(a, "w")],
    ] {
        assert!(matches!(
            store.cas_ref_logged_chain("ch/x", Some(a), &bad).await,
            Err(crate::Error::Invalid(_))
        ));
    }
    assert_eq!(store.get_ref("ch/x").await.unwrap(), Some(a));

    assert_eq!(
        store
            .cas_ref_logged_chain("ch/x", Some(a), &chain)
            .await
            .unwrap(),
        3
    );
    assert_eq!(store.get_ref("ch/x").await.unwrap(), Some(d));
    let entries = store.ref_log(Some("ch/x"), None, 100).await.unwrap();
    let got: Vec<_> = entries
        .iter()
        .rev()
        .map(|e| (e.old, e.new, e.actor.clone().unwrap_or_default()))
        .collect();
    assert_eq!(
        got,
        [
            (None, Some(a), String::new()),
            (Some(a), Some(b), "w1".into()),
            (Some(b), Some(c), "w2".into()),
            (Some(c), Some(d), "w3".into()),
        ],
        "one entry per step, in order"
    );
    assert_eq!(entries[0].message.as_deref(), Some("landed by w3"));
    assert_eq!(entries[0].operation, "land");

    // A chain may create the ref and may end by deleting it.
    let create = [step(a, "w1"), step(b, "w2")];
    assert_eq!(
        store
            .cas_ref_logged_chain("ch/new", None, &create)
            .await
            .unwrap(),
        2
    );
    assert_eq!(store.get_ref("ch/new").await.unwrap(), Some(b));
    let delete = [
        step(c, "w1"),
        RefStep {
            new: None,
            ctx: RefUpdateContext::new("cas"),
        },
    ];
    assert_eq!(
        store
            .cas_ref_logged_chain("ch/new", Some(b), &delete)
            .await
            .unwrap(),
        2
    );
    assert_eq!(store.get_ref("ch/new").await.unwrap(), None);
    let steps: Vec<_> = store
        .ref_log(Some("ch/new"), None, 100)
        .await
        .unwrap()
        .iter()
        .rev()
        .map(|e| (e.old, e.new))
        .collect();
    assert_eq!(
        steps,
        [
            (None, Some(a)),
            (Some(a), Some(b)),
            (Some(b), Some(c)),
            (Some(c), None)
        ]
    );
}

/// Store times (ADR 0059): recorded by every way of storing a changeset,
/// kept by a repeated store, `None` for an absent id, one slot per id in
/// order.
/// `delete_changesets` removes the changesets and exactly the listed kinds
/// of their rows, skips what is absent (so a repeat does nothing), and a
/// deleted changeset can be stored again; `delete_derived_keys` removes
/// exactly the named rows (ADR 0059).
async fn check_delete_changesets(store: &dyn MetaStore) {
    let cs = |n: u8| Changeset {
        parents: vec![],
        author: "delete".into(),
        timestamp: 0,
        message: format!("delete {n}"),
        changes: BTreeMap::new(),
        extra: BTreeMap::new(),
    };
    let row = |kind: &str, key: Hash| DerivedRow::new(kind, key, Bytes::from_static(b"v"));
    let (a, b) = (cs(1).id(), cs(2).id());
    let other = Hash::of_blob(b"delete: not a changeset");
    store
        .put_changesets_with_derived(
            &[cs(1), cs(2)],
            &[
                row("del-k1", a.0),
                row("del-k2", a.0),
                row("del-k3", a.0),
                row("del-k1", b.0),
                row("del-k1", other),
            ],
        )
        .await
        .unwrap();
    let missing = ChangesetId(Hash::of_blob(b"delete: never stored"));
    assert_eq!(
        store
            .delete_changesets(&[a, missing], &["del-k1", "del-k2"])
            .await
            .unwrap(),
        1
    );
    assert!(store.get_changeset(&a).await.unwrap().is_none());
    assert!(store.get_changeset(&b).await.unwrap().is_some());
    assert!(store.get_derived("del-k1", &a.0).await.unwrap().is_none());
    assert!(store.get_derived("del-k2", &a.0).await.unwrap().is_none());
    assert!(
        store.get_derived("del-k3", &a.0).await.unwrap().is_some(),
        "only the listed kinds are deleted"
    );
    assert!(store.get_derived("del-k1", &b.0).await.unwrap().is_some());
    assert!(store.get_derived("del-k1", &other).await.unwrap().is_some());
    assert!(!store
        .list_changesets(None, usize::MAX)
        .await
        .unwrap()
        .contains(&a));
    assert_eq!(
        store.changesets_stored_at(&[a]).await.unwrap(),
        vec![None],
        "a deleted changeset has no store time"
    );
    assert_eq!(
        store
            .delete_changesets(&[a, missing], &["del-k1", "del-k2"])
            .await
            .unwrap(),
        0,
        "a repeat is a no-op"
    );
    assert_eq!(store.delete_changesets(&[], &[]).await.unwrap(), 0);

    assert_eq!(
        store
            .delete_derived_keys(&["del-k3", "del-k1"], &[a.0, other])
            .await
            .unwrap(),
        2
    );
    assert!(store.get_derived("del-k3", &a.0).await.unwrap().is_none());
    assert!(store.get_derived("del-k1", &other).await.unwrap().is_none());
    assert!(store.get_derived("del-k1", &b.0).await.unwrap().is_some());
    assert_eq!(
        store
            .delete_derived_keys(&["del-k3", "del-k1"], &[a.0, other])
            .await
            .unwrap(),
        0
    );
    assert_eq!(store.delete_derived_keys(&[], &[]).await.unwrap(), 0);

    // Stored again, as a client that still has the body may.
    assert_eq!(store.put_changeset(&cs(1)).await.unwrap(), a);
    assert_eq!(store.get_changeset(&a).await.unwrap(), Some(cs(1)));
    assert!(store.changesets_stored_at(&[a]).await.unwrap()[0].is_some());
    store.delete_changesets(&[a, b], &["del-k1"]).await.unwrap();
}

async fn check_stored_at(store: &dyn MetaStore, first: &Changeset) {
    let before = unix_now() as u64;
    let cs = |n: u8| Changeset {
        parents: vec![],
        author: "stored-at".into(),
        timestamp: 0,
        message: format!("stored-at {n}"),
        changes: BTreeMap::new(),
        extra: BTreeMap::new(),
    };
    let row = |n: u8| {
        DerivedRow::new(
            "stored-at-kind",
            Hash::of_blob(&[n]),
            Bytes::from_static(b"v"),
        )
    };
    let one = store.put_changeset(&cs(1)).await.unwrap();
    let two = store
        .put_changeset_with_derived(&cs(2), &[row(2)])
        .await
        .unwrap();
    store
        .put_changesets_with_derived(&[cs(3), cs(4)], &[row(3)])
        .await
        .unwrap();
    let (three, four) = (cs(3).id(), cs(4).id());
    let missing = ChangesetId(Hash::of_blob(b"never stored"));
    let ids = [first.id(), one, missing, two, three, four, one];
    let got = store.changesets_stored_at(&ids).await.unwrap();
    assert_eq!(got.len(), ids.len(), "one slot per id");
    assert!(got[2].is_none(), "an absent changeset has no store time");
    let after = unix_now() as u64;
    for (id, at) in ids.iter().zip(&got) {
        if *id == missing {
            continue;
        }
        let at = at.unwrap_or_else(|| panic!("{id} has no store time"));
        // `first` was stored a little earlier in the contract run.
        assert!(at <= after, "{id} stored at {at}, after {after}");
        if *id != first.id() {
            assert!(at + 1 >= before, "{id} stored at {at}, before {before}");
        }
    }
    assert_eq!(got[1], got[6], "a repeated id gets the same answer");
    assert!(store.changesets_stored_at(&[]).await.unwrap().is_empty());

    // Storing again, by any path, keeps the first time.
    let earlier = got.clone();
    // Whole seconds: wait long enough for an overwrite to show.
    std::thread::sleep(std::time::Duration::from_millis(1100));
    store.put_changeset(&cs(1)).await.unwrap();
    store
        .put_changeset_with_derived(&cs(2), &[row(2)])
        .await
        .unwrap();
    store
        .put_changesets_with_derived(&[cs(3), cs(4)], &[])
        .await
        .unwrap();
    assert_eq!(store.changesets_stored_at(&ids).await.unwrap(), earlier);
}

/// Paging over changesets: ascending, exclusive cursor, complete, no overlap.
async fn check_list_changesets(store: &dyn MetaStore) {
    let mut added = Vec::new();
    for n in 0..7 {
        let cs = Changeset {
            parents: vec![],
            author: "t".into(),
            timestamp: 1000 + n,
            message: format!("list {n}"),
            changes: BTreeMap::new(),
            extra: BTreeMap::new(),
        };
        added.push(store.put_changeset(&cs).await.unwrap());
    }
    let mut all = Vec::new();
    let mut after = None;
    loop {
        let page = store.list_changesets(after, 3).await.unwrap();
        assert!(page.len() <= 3, "page exceeds limit");
        let Some(last) = page.last().copied() else {
            break;
        };
        all.extend(page);
        after = Some(last);
    }
    assert!(all.windows(2).all(|w| w[0] < w[1]), "ascending, no repeats");
    for id in &added {
        assert!(all.contains(id), "listing is complete");
    }
    let big = store.list_changesets(None, 1000).await.unwrap();
    assert_eq!(big, all, "page size does not change the listing");
    let last = *all.last().unwrap();
    assert!(store
        .list_changesets(Some(last), 10)
        .await
        .unwrap()
        .is_empty());
    let first = store.list_changesets(None, 1).await.unwrap();
    assert_eq!(first, vec![all[0]]);
}

/// Short id lookup: exactly the stored ids with the prefix, ascending, at
/// most `limit`, for even and odd lengths, at the edges of the id space, and
/// for a prefix two ids share.
async fn check_prefix_lookup(store: &dyn MetaStore) {
    let make = |n: i64| Changeset {
        parents: vec![],
        author: "t".into(),
        timestamp: n,
        message: format!("prefix {n}"),
        changes: BTreeMap::new(),
        extra: BTreeMap::new(),
    };
    // Changesets whose ids share their first four hex digits, found by
    // hashing locally (ids are deterministic), so the store holds a pair.
    let mut seen: BTreeMap<String, Changeset> = BTreeMap::new();
    let (a, b) = (0..)
        .find_map(|n| {
            let cs = make(n);
            let key = cs.id().to_string()[..4].to_string();
            seen.insert(key, cs.clone()).map(|other| (other, cs))
        })
        .unwrap();
    let a = store.put_changeset(&a).await.unwrap();
    let b = store.put_changeset(&b).await.unwrap();
    let extra = store.put_changeset(&make(-1)).await.unwrap();

    let all = store.list_changesets(None, 100_000).await.unwrap();
    let expect = |p: &IdPrefix, limit: usize| -> Vec<ChangesetId> {
        all.iter()
            .filter(|id| p.matches(id))
            .take(limit)
            .copied()
            .collect()
    };
    let lookup = |text: String, limit: usize| async move {
        let p = IdPrefix::parse(&text).unwrap();
        let got = store.changesets_with_prefix(&p, limit).await.unwrap();
        (p, got)
    };

    let shared = a.to_string()[..4].to_string();
    let (p, got) = lookup(shared.clone(), 10).await;
    assert!(got.contains(&a) && got.contains(&b), "{shared} is shared");
    assert_eq!(got, expect(&p, 10));
    assert!(got.windows(2).all(|w| w[0] < w[1]), "ascending");
    let (p, got) = lookup(shared.to_uppercase(), 1).await;
    assert_eq!(got, expect(&p, 1), "limit is respected");
    assert_eq!(got.len(), 1);
    let (_, got) = lookup(shared, 0).await;
    assert!(got.is_empty());

    for id in [a, b, extra] {
        let hex = id.to_string();
        for len in [5, 12, 63, 64] {
            let (p, got) = lookup(hex[..len].to_string(), 10).await;
            assert!(got.contains(&id), "{} finds {id}", &hex[..len]);
            assert_eq!(got, expect(&p, 10));
        }
        let (_, got) = lookup(hex[..12].to_string(), 2).await;
        assert_eq!(got, [id], "12 digits are unique here");
    }

    for edge in [
        "0000",
        "00000",
        "ffff",
        "fffff",
        &"f".repeat(64),
        &"0".repeat(64),
    ] {
        let (p, got) = lookup(edge.to_string(), 10).await;
        assert_eq!(got, expect(&p, 10), "{edge}");
    }
    // A prefix no stored id has.
    let absent = (0u32..)
        .map(|n| format!("{n:06x}"))
        .find(|p| !all.iter().any(|id| id.to_string().starts_with(p.as_str())))
        .unwrap();
    assert!(lookup(absent, 10).await.1.is_empty());
}

/// Conformance checks every `BlobStore` implementation should pass.
pub async fn check_blob_store_contract(store: &dyn BlobStore) {
    let data = Bytes::from_static(b"hello world");
    let h = store.put(data.clone()).await.unwrap();
    assert_eq!(h, Hash::of_blob(&data));
    assert_eq!(
        store.put(data.clone()).await.unwrap(),
        h,
        "put is idempotent"
    );
    assert_eq!(store.get(&h).await.unwrap().unwrap(), data);
    assert!(store.contains(&h).await.unwrap());
    let other = Hash::of_blob(b"absent");
    assert!(store.get(&other).await.unwrap().is_none());
    assert!(!store.contains(&other).await.unwrap());
    assert_eq!(store.get_stored(&h).await.unwrap(), Some(data.clone()));
    assert_eq!(store.get_stored(&other).await.unwrap(), None);
    assert_eq!(store.get_exact(&h).await.unwrap(), Some(data.clone()));
    assert_eq!(store.get_exact(&other).await.unwrap(), None);

    let custom = Hash::of_object("tree-v1", b"node");
    store
        .put_with_hash(custom, Bytes::from_static(b"node"))
        .await
        .unwrap();
    assert_eq!(store.get(&custom).await.unwrap().unwrap(), &b"node"[..]);

    let empty = store.put(Bytes::new()).await.unwrap();
    assert_eq!(store.get(&empty).await.unwrap().unwrap().len(), 0);

    let asked = [other, h, custom, other, empty];
    assert_eq!(
        store.contains_many(&asked).await.unwrap(),
        vec![false, true, true, false, true],
        "contains_many answers in order"
    );
    assert!(store.contains_many(&[]).await.unwrap().is_empty());
    let got = store.get_many(&asked).await.unwrap();
    assert_eq!(
        got,
        vec![
            None,
            Some(data.clone()),
            Some(Bytes::from_static(b"node")),
            None,
            Some(Bytes::new())
        ],
        "get_many answers in order"
    );
    assert!(store.get_many(&[]).await.unwrap().is_empty());
    assert_eq!(
        store.get_many_passing(&asked).await.unwrap(),
        got,
        "get_many_passing answers as get_many"
    );
    assert!(store.get_many_passing(&[]).await.unwrap().is_empty());
    // A hint, but always every position once: duplicates and absent
    // hashes included.
    let mut order = store.read_order(&asked).await.unwrap();
    order.sort_unstable();
    assert_eq!(
        order,
        (0..asked.len()).collect::<Vec<_>>(),
        "read_order is a permutation"
    );
    assert!(store.read_order(&[]).await.unwrap().is_empty());
    // A hint too: one answer per hash, the length read where known.
    let lens = store.read_lens(&asked).await.unwrap();
    assert_eq!(lens.len(), asked.len(), "read_lens answers each hash");
    for (i, len) in lens.iter().enumerate() {
        if let Some(len) = len {
            let read = got[i].as_ref().map(|b| b.len() as u64);
            assert_eq!(Some(*len), read, "read_lens of position {i}");
        }
    }
    assert!(store.read_lens(&[]).await.unwrap().is_empty());
    store.flush(&[]).await.unwrap();
    store.flush(&[h, other]).await.unwrap();
    store.flush_blobs(&[]).await.unwrap();
    store.flush_blobs(&[h, other]).await.unwrap();

    check_put_many(store).await;
    check_blob_list_and_delete(store).await;
}

/// `put_many` stores every item readable at once, whatever part of the
/// batch a backend packs, and says durable only of items it was given.
async fn check_put_many(store: &dyn BlobStore) {
    assert!(store.put_many(Vec::new()).await.unwrap().is_empty());
    for n in [3usize, 40] {
        let mut items: Vec<(Hash, Bytes)> = (0..n)
            .map(|i| {
                let data = Bytes::from(format!("put-many {n} item {i} ").repeat(i % 7 + 1));
                (Hash::of_blob(&data), data)
            })
            .collect();
        let node = Bytes::from(format!("put-many node {n}"));
        items.push((Hash::of_object("tree-v1", &node), node));
        // Given twice, and one stored before.
        items.push(items[1].clone());
        let before = Bytes::from(format!("put-many stored before {n}"));
        items.push((store.put(before.clone()).await.unwrap(), before));
        let durable = store.put_many(items.clone()).await.unwrap();
        for d in &durable {
            assert!(items.iter().any(|(h, _)| h == d), "durable names an item");
        }
        store.flush_blobs(&[]).await.unwrap();
        let hashes: Vec<Hash> = items.iter().map(|(h, _)| *h).collect();
        assert!(
            store
                .contains_many(&hashes)
                .await
                .unwrap()
                .iter()
                .all(|c| *c),
            "every item is stored"
        );
        let got = store.get_many(&hashes).await.unwrap();
        for ((h, data), got) in items.iter().zip(got) {
            assert_eq!(got.as_ref(), Some(data), "{h}");
            assert_eq!(store.get_stored(h).await.unwrap().as_ref(), Some(data));
            assert_eq!(store.get_exact(h).await.unwrap().as_ref(), Some(data));
        }
        let listed = list_all_blobs(store, 1000).await;
        let now = now_secs();
        for (h, data) in &items {
            let m = listed.iter().find(|m| m.hash == *h).expect("listed");
            assert_eq!(m.size, data.len() as u64, "listed size");
            if let Some(t) = m.modified {
                assert!((now - 3600..=now + 3600).contains(&t), "mtime near now");
            }
        }
        // Deleted, then stored again by a later batch: visible again.
        let (gone, data) = items[0].clone();
        store.delete(&gone).await.unwrap();
        assert!(!store.contains(&gone).await.unwrap());
        assert!(store.get(&gone).await.unwrap().is_none());
        assert!(store.get_exact(&gone).await.unwrap().is_none());
        let mut again = items[2..].to_vec();
        again.push((gone, data.clone()));
        store.put_many(again).await.unwrap();
        assert!(store.contains(&gone).await.unwrap());
        assert_eq!(store.get(&gone).await.unwrap(), Some(data));
    }
}

async fn list_all_blobs(store: &dyn BlobStore, page: usize) -> Vec<BlobMeta> {
    let mut all = Vec::new();
    let mut after = None;
    loop {
        let batch = store.list_page(after, page).await.unwrap();
        assert!(batch.len() <= page, "page exceeds limit");
        let Some(last) = batch.last().map(|m| m.hash) else {
            return all;
        };
        all.extend(batch);
        after = Some(last);
    }
}

/// Paging, sizes, mtimes and idempotent delete.
async fn check_blob_list_and_delete(store: &dyn BlobStore) {
    let mut ours = BTreeMap::new();
    for n in 0..20u32 {
        let data = Bytes::from(format!("list-delete blob {n}").repeat(n as usize + 1));
        ours.insert(store.put(data.clone()).await.unwrap(), data.len() as u64);
    }
    let all = list_all_blobs(store, 3).await;
    assert!(
        all.windows(2).all(|w| w[0].hash < w[1].hash),
        "ascending hash order, no repeats"
    );
    for (h, size) in &ours {
        let m = all
            .iter()
            .find(|m| m.hash == *h)
            .expect("listing is complete");
        assert_eq!(m.size, *size, "listed size");
    }
    let now = now_secs();
    for m in &all {
        if let Some(t) = m.modified {
            assert!((now - 3600..=now + 3600).contains(&t), "mtime near now");
        }
    }
    assert_eq!(
        list_all_blobs(store, 1000).await,
        all,
        "page size does not change the listing"
    );
    let first = store.list_page(None, 1).await.unwrap();
    assert_eq!(first.len(), 1);
    assert_eq!(first[0], all[0]);
    let past_end = all.last().unwrap().hash;
    assert!(store.list_page(Some(past_end), 5).await.unwrap().is_empty());

    let doomed: Vec<Hash> = ours.keys().step_by(2).copied().collect();
    for h in &doomed {
        store.delete(h).await.unwrap();
        store.delete(h).await.unwrap();
        assert!(store.get(h).await.unwrap().is_none());
        assert!(!store.contains(h).await.unwrap());
    }
    store.delete(&Hash::of_blob(b"never stored")).await.unwrap();
    let after = list_all_blobs(store, 4).await;
    for h in ours.keys() {
        let listed = after.iter().any(|m| m.hash == *h);
        assert_eq!(listed, !doomed.contains(h), "only deleted blobs vanish");
        assert_eq!(store.contains(h).await.unwrap(), !doomed.contains(h));
    }
    let again = store.put(Bytes::from("list-delete blob 0")).await.unwrap();
    assert_eq!(
        store.get(&again).await.unwrap().unwrap(),
        &b"list-delete blob 0"[..]
    );
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn memory_stores_pass_contract() {
        check_meta_store_contract(&MemoryMetaStore::new()).await;
        check_blob_store_contract(&MemoryBlobStore::new()).await;
    }

    #[tokio::test]
    async fn the_memory_store_is_guarded_from_the_start() {
        let s = MemoryMetaStore::new();
        for (kind, _) in crate::store::GUARDED_KINDS {
            assert_eq!(s.write_guard(kind).await.unwrap(), WriteGuard::Set);
        }
        check_write_guard_contract(&s, false).await;
    }

    /// A store that has no guards, or a wrapper that forgets to forward
    /// them, says so, and its declared writes still write, in order.
    #[tokio::test]
    async fn a_store_without_guards_says_so_and_writes_declared_rows() {
        let store = DefaultChain::new();
        let kind = crate::review::REVIEW_KIND;
        for on in [true, false] {
            let got = store.set_write_guard(kind, on).await.unwrap();
            assert_eq!(got, WriteGuard::Unsupported);
        }
        assert_eq!(
            store.write_guard(kind).await.unwrap(),
            WriteGuard::Unsupported
        );
        let row = |kind: &str| DerivedRow {
            kind: kind.into(),
            key: Hash::of_blob(b"k"),
            value: Bytes::from_static(b"v"),
        };
        let rows = [row("first"), row(FAILING_KIND), row(kind)];
        assert!(store.put_derived_declared(kind, &rows).await.is_err());
        let stored = |kind: &'static str| {
            let store = &store;
            async move { store.get_derived(kind, &Hash::of_blob(b"k")).await.unwrap() }
        };
        assert!(stored("first").await.is_some(), "the rows before the error");
        assert!(stored(kind).await.is_none(), "none after it");
        store
            .put_derived_declared(kind, &[row("first"), row(kind)])
            .await
            .unwrap();
        assert!(stored(kind).await.is_some());
    }

    #[tokio::test]
    async fn memory_review_requests_pass_contract() {
        check_review_request_contract(&MemoryMetaStore::new()).await;
    }

    /// A store without review requests says so, and its calls refuse.
    #[tokio::test]
    async fn stores_without_review_requests_refuse_them() {
        let store = DefaultChain::new();
        assert!(!store.supports_review_requests());
        let f = ReviewRequestFilter::default();
        assert!(store.list_review_requests(&f).await.is_err());
        assert!(store.get_review_request(1).await.is_err());
    }

    #[tokio::test]
    async fn memory_leases_pass_contract() {
        check_lease_contract(&MemoryMetaStore::new()).await;
    }

    /// A store without leases says so, and its lease calls refuse.
    #[tokio::test]
    async fn stores_without_leases_refuse_lease_calls() {
        let store = DefaultChain::new();
        assert!(!store.supports_leases());
        let timing = LeaseTiming {
            ttl: std::time::Duration::from_secs(2),
            stale_after: std::time::Duration::from_secs(1),
        };
        assert!(store.lease(&LeaseKey::land("main"), timing).await.is_err());
    }

    /// Forwards everything but `cas_ref_logged_chain`, so the trait's
    /// default (consecutive swaps) is what runs. `conflict_at` makes that
    /// call of `cas_ref_logged` (1-based) answer `Conflict` and move nothing.
    struct DefaultChain(MemoryMetaStore, ConflictAt);

    #[derive(Default)]
    struct ConflictAt {
        call: std::sync::atomic::AtomicUsize,
        at: usize,
    }

    impl DefaultChain {
        fn new() -> Self {
            Self(MemoryMetaStore::new(), ConflictAt::default())
        }

        fn conflict_at(at: usize) -> Self {
            Self(
                MemoryMetaStore::new(),
                ConflictAt {
                    at,
                    ..Default::default()
                },
            )
        }
    }

    /// `DefaultChain` refuses to write rows of this kind.
    const FAILING_KIND: &str = "failing";

    #[async_trait]
    impl MetaStore for DefaultChain {
        async fn put_changeset(&self, cs: &Changeset) -> Result<ChangesetId> {
            self.0.put_changeset(cs).await
        }
        async fn get_changeset(&self, id: &ChangesetId) -> Result<Option<Changeset>> {
            self.0.get_changeset(id).await
        }
        async fn list_changesets(
            &self,
            after: Option<ChangesetId>,
            limit: usize,
        ) -> Result<Vec<ChangesetId>> {
            self.0.list_changesets(after, limit).await
        }
        async fn get_ref(&self, name: &str) -> Result<Option<ChangesetId>> {
            self.0.get_ref(name).await
        }
        async fn cas_ref_logged(
            &self,
            name: &str,
            expected: Option<ChangesetId>,
            new: Option<ChangesetId>,
            ctx: &RefUpdateContext,
        ) -> Result<bool> {
            let call = self
                .1
                .call
                .fetch_add(1, std::sync::atomic::Ordering::SeqCst)
                + 1;
            if call == self.1.at {
                return Err(crate::Error::Conflict("injected".into()));
            }
            self.0.cas_ref_logged(name, expected, new, ctx).await
        }
        async fn find_lands(
            &self,
            name: &str,
            ids: &[crate::LandId],
        ) -> Result<Vec<Option<crate::LandRecord>>> {
            self.0.find_lands(name, ids).await
        }

        async fn ref_log(
            &self,
            name: Option<&str>,
            before_seq: Option<u64>,
            limit: usize,
        ) -> Result<Vec<RefLogEntry>> {
            self.0.ref_log(name, before_seq, limit).await
        }
        async fn list_refs(&self) -> Result<BTreeMap<String, ChangesetId>> {
            self.0.list_refs().await
        }
        async fn get_derived(&self, kind: &str, key: &Hash) -> Result<Option<Bytes>> {
            self.0.get_derived(kind, key).await
        }
        async fn put_derived(&self, kind: &str, key: &Hash, value: Bytes) -> Result<()> {
            if kind == FAILING_KIND {
                return Err(Error::Storage("refused".into()));
            }
            self.0.put_derived(kind, key, value).await
        }
        async fn cas_derived(
            &self,
            kind: &str,
            key: &Hash,
            expected: Option<&[u8]>,
            new: Bytes,
        ) -> Result<bool> {
            self.0.cas_derived(kind, key, expected, new).await
        }
    }

    /// A wrapper that does not forward the deletes refuses them, and
    /// deletes nothing.
    #[tokio::test]
    async fn a_wrapper_that_does_not_forward_deletes_refuses_them() {
        let store = DefaultChain::new();
        let cs = Changeset {
            parents: vec![],
            author: "t".into(),
            timestamp: 0,
            message: "kept".into(),
            changes: BTreeMap::new(),
            extra: BTreeMap::new(),
        };
        let id = store.put_changeset(&cs).await.unwrap();
        let e = store.delete_changesets(&[id], &[]).await.unwrap_err();
        assert!(matches!(e, crate::Error::Other(_)), "{e}");
        assert!(store.delete_derived_keys(&["k"], &[id.0]).await.is_err());
        assert!(store.get_changeset(&id).await.unwrap().is_some());
    }

    /// Without an atomic insert a store cannot say who was first, so it
    /// refuses such rows and stores nothing. It takes a changeset with none.
    #[tokio::test]
    async fn a_store_that_cannot_insert_once_refuses_such_rows() {
        let store = DefaultChain::new();
        let cs = Changeset {
            parents: vec![],
            author: "t".into(),
            timestamp: 0,
            message: "once".into(),
            changes: BTreeMap::new(),
            extra: BTreeMap::new(),
        };
        let (id, row) = (cs.id(), DerivedRow::new("k", cs.id().0, Bytes::new()));
        let e = store
            .put_changeset_with_derived_if_new(&cs, &[], &[row])
            .await
            .unwrap_err();
        assert!(matches!(e, crate::Error::Other(_)), "{e}");
        assert!(store.get_changeset(&id).await.unwrap().is_none());
        store
            .put_changeset_with_derived_if_new(&cs, &[], &[])
            .await
            .unwrap();
        assert!(store.get_changeset(&id).await.unwrap().is_some());
    }

    #[tokio::test]
    async fn the_default_ref_chain_meets_the_contract() {
        check_ref_chain_log(&DefaultChain::new()).await;
    }

    /// The default chain stops part way when a later step's swap conflicts:
    /// that is `Ok` with the steps that applied, never `Conflict`, which
    /// would tell a land that nothing moved. A conflict on the first step is
    /// still a conflict.
    #[tokio::test]
    async fn the_default_chain_reports_a_later_conflict_as_a_partial_move() {
        for (at, want) in [(2, Ok(1)), (1, Err(()))] {
            let store = DefaultChain::conflict_at(at);
            let mut ids = Vec::new();
            for n in 0..3 {
                let cs = Changeset {
                    parents: vec![],
                    author: "t".into(),
                    timestamp: n,
                    message: format!("step {n}"),
                    changes: BTreeMap::new(),
                    extra: BTreeMap::new(),
                };
                ids.push(store.put_changeset(&cs).await.unwrap());
            }
            // Past the counter, so call 1 is the chain's first step.
            assert!(store.0.cas_ref("x", None, Some(ids[0])).await.unwrap());
            let step = |new| RefStep {
                new: Some(new),
                ctx: RefUpdateContext::new("land"),
            };
            let chain = [step(ids[1]), step(ids[2])];
            let got = store.cas_ref_logged_chain("x", Some(ids[0]), &chain).await;
            match want {
                Ok(n) => {
                    assert_eq!(got.unwrap(), n, "conflict at call {at}");
                    assert_eq!(store.get_ref("x").await.unwrap(), Some(ids[n]));
                }
                Err(()) => {
                    let e = got.unwrap_err();
                    assert!(matches!(e, crate::Error::Conflict(_)), "{e}");
                    assert_eq!(store.get_ref("x").await.unwrap(), Some(ids[0]));
                }
            }
        }
    }
}
