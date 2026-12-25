//! Squash claims (ADR 0129): `POST /v1/changesets?squash_of=T` stores a
//! squash S with a `squash-of-v1` row naming what it holds, after the server
//! checked the claim.

use std::collections::{BinaryHeap, HashMap, HashSet};

use bytes::Bytes;
use leep_core::squash_of::{
    changeset_look, squash_held_complete_key, SquashHeld, SquashLooks, SquashOf, MAX_SQUASH_HOLDS,
    SQUASH_HELD_COMPLETE_KIND, SQUASH_HELD_KIND, SQUASH_LOOKS_KIND, SQUASH_OF_KIND,
};
use leep_core::{
    Changeset, ChangesetId, DerivedRow, DerivedSwap, Error, Result, CAS_DERIVED_BATCH,
};

use crate::changeset_gc::RescueBy;
use crate::repo::Repo;
use crate::review_requests::created_by_row;
use crate::tree_ops::{build_tree, Reads};

impl Repo {
    /// Store `cs` as a squash of `tip`, with its `squash-of-v1` row and,
    /// when every look can be had, its `squash-looks-v1` row (ADR 0138),
    /// written only by the store write that inserts it (and `principal`'s
    /// `created-by-v1` row, as [`Repo::create_changeset_by`]). A claim that
    /// does not hold is refused before anything is stored. Answers the row
    /// stored for the id, which is not this claim's when the changeset was
    /// stored before.
    pub async fn create_squash(
        &self,
        cs: Changeset,
        tip: ChangesetId,
        principal: Option<&str>,
    ) -> Result<(ChangesetId, Option<SquashOf>)> {
        let id = cs.id();
        // As a merge rescues its parents: a sweep must not remove T between
        // the check and the write.
        self.rescue_changesets(&[tip], RescueBy::Create).await?;
        let row = self.check_squash_claim(&cs, tip).await?;
        let mut if_new = vec![squash_row(id, &row)];
        if let Some(looks) = self.looks_of(&row).await? {
            if_new.push(looks_row(id, &looks));
        }
        if let Some(p) = principal {
            if_new.push(created_by_row(id, p));
        }
        self.store_changeset(cs, true, Vec::new(), if_new).await?;
        Ok((id, self.squash_of(id).await?))
    }

    /// The `squash-of-v1` row of `id`, if one was stored. A row that does
    /// not decode counts as absent.
    pub async fn squash_of(&self, id: ChangesetId) -> Result<Option<SquashOf>> {
        let row = self.meta().get_derived(SQUASH_OF_KIND, &id.0).await?;
        Ok(row.and_then(|b| SquashOf::decode(&b).ok()))
    }

    /// A squash in `a`'s or `b`'s history, above generation `floor`, whose
    /// row holds `held`: what made `held` a common ancestor in
    /// [`Repo::merge_bases`]. Reads `held`'s `squash-held-v1` row, then
    /// costs one row read and up to two ancestry tests for each of at most
    /// `most` squashes it names; `None` if none of them is one. The row is
    /// in id order, so these are the first `most` by id, not the newest.
    /// Only the squash named in `/v1/merge-base`'s answer (and so in `leep
    /// land --squash`'s refusal) depends on which; the bases do not.
    pub async fn squash_holding(
        &self,
        a: ChangesetId,
        b: ChangesetId,
        floor: u64,
        held: ChangesetId,
        most: usize,
    ) -> Result<Option<ChangesetId>> {
        let Some(row) = self.meta().get_derived(SQUASH_HELD_KIND, &held.0).await? else {
            return Ok(None);
        };
        let Ok(row) = SquashHeld::decode(&row) else {
            return Ok(None);
        };
        for squash in row.squashes.into_iter().take(most) {
            // An entry whose squash row does not name `held` is stale.
            match self.squash_of(squash).await? {
                Some(of) if of.holds.contains(&held) => {}
                _ => continue,
            }
            if self.generation(squash).await? <= floor {
                continue;
            }
            if self.is_ancestor(squash, b).await? || self.is_ancestor(squash, a).await? {
                return Ok(Some(squash));
            }
        }
        Ok(None)
    }

    /// The row `cs` gets as a squash of `tip`, or why the claim is refused
    /// (`Invalid`, a 400): `cs` has one parent P, the tree of `tip`, and P
    /// is an ancestor of `tip`.
    pub(crate) async fn check_squash_claim(
        &self,
        cs: &Changeset,
        tip: ChangesetId,
    ) -> Result<SquashOf> {
        let refuse = |why: String| Err(Error::Invalid(format!("squash_of={tip}: {why}")));
        let [parent] = cs.parents[..] else {
            return refuse(format!(
                "a squash has one parent, this changeset has {}",
                cs.parents.len()
            ));
        };
        if self.meta().get_changeset(&tip).await?.is_none() {
            return refuse("no such changeset".into());
        }
        if self.meta().get_changeset(&parent).await?.is_none() {
            return Err(Error::Invalid(format!("unknown parent {parent}")));
        }
        let base = self.root_tree(parent).await?;
        // Under the parent, whose tree this one is built on, which may be
        // unstored (ADR 0069), as `store_changeset` builds it.
        let tree = Repo::under(
            &[parent],
            Box::pin(build_tree(self, Reads::Repo, base, &cs.changes)),
        )
        .await?
        .root;
        if tree != self.root_tree(tip).await? {
            return refuse("the changeset's tree is not the tree of the tip".into());
        }
        if parent == tip {
            return refuse("the tip is the squash's parent; there is nothing to squash".into());
        }
        if !self.is_ancestor(parent, tip).await? {
            return refuse(format!("the parent {parent} is not in the tip's history"));
        }
        let holds = self.squash_holds(parent, tip).await?;
        Ok(SquashOf { tip, holds })
    }

    /// The tip `id` squashes and the changesets landing that tip on `id`'s
    /// parent would add, nearest the tip first, for judging `id` by their
    /// reviews (ADR 0129, amendment of 2026-12-20). Read from the
    /// `squash-of-v1` row, which only a checked claim writes, and checked
    /// again here: `id` has one parent P, P is in the tip's history and `id`
    /// has the tip's tree, so `id` changes exactly what those changesets
    /// change together. A rebased copy of a squash fails that unless its new
    /// parent is in the tip's history too. `None` when any of it fails, or
    /// past `limit` changesets.
    pub async fn squash_stack(
        &self,
        id: ChangesetId,
        limit: usize,
    ) -> Result<Option<(ChangesetId, Vec<ChangesetId>)>> {
        let Some(row) = self.squash_of(id).await? else {
            return Ok(None);
        };
        let tip = row.tip;
        let [parent] = self.get_changeset(id).await?.parents[..] else {
            return Ok(None);
        };
        if parent == tip
            || !self.is_ancestor(parent, tip).await?
            || self.root_tree(id).await? != self.root_tree(tip).await?
        {
            return Ok(None);
        }
        let mut out = Vec::new();
        let mut seen = HashSet::from([tip]);
        let mut queue = std::collections::VecDeque::from([tip]);
        while let Some(c) = queue.pop_front() {
            if c == parent || self.is_ancestor(c, parent).await? {
                continue;
            }
            if out.len() == limit {
                return Ok(None);
            }
            out.push(c);
            for p in self.get_changeset(c).await?.parents {
                if seen.insert(p) {
                    queue.push_back(p);
                }
            }
        }
        Ok(Some((tip, out)))
    }

    /// The looks of what `row` holds, in its order: from the
    /// `squash-looks-v1` rows of squashes among them (what an inner squash
    /// holds may be swept already), else from the changesets. `None` when
    /// one can be had from neither: the squash then gets no looks row.
    pub(crate) async fn looks_of(&self, row: &SquashOf) -> Result<Option<SquashLooks>> {
        let mut known: HashMap<ChangesetId, [u8; 8]> = HashMap::new();
        for ids in row.holds.chunks(crate::prefetch::MAX_BATCH) {
            let keys: Vec<_> = ids.iter().map(|c| c.0).collect();
            let reads = [(SQUASH_OF_KIND, &keys[..]), (SQUASH_LOOKS_KIND, &keys[..])];
            let mut got = self.meta().get_derived_kinds(&reads).await?;
            let (Some(looks), Some(rows)) = (got.pop(), got.pop()) else {
                return Err(Error::Storage(
                    "get_derived_kinds answered fewer kinds than asked".into(),
                ));
            };
            for (inner, l) in rows.into_iter().zip(looks) {
                let (Some(inner), Some(l)) = (inner, l) else {
                    continue;
                };
                let (Ok(inner), Ok(l)) = (SquashOf::decode(&inner), SquashLooks::decode(&l)) else {
                    continue;
                };
                let pairs: Vec<(ChangesetId, u64)> = l.of(&inner).into_iter().flatten().collect();
                known.extend(pairs.into_iter().map(|(h, l)| (h, l.to_le_bytes())));
            }
        }
        let want: Vec<ChangesetId> = row
            .holds
            .iter()
            .filter(|h| !known.contains_key(h))
            .copied()
            .collect();
        for ids in want.chunks(crate::prefetch::MAX_BATCH) {
            let found = self.meta().get_changesets(ids).await?;
            for (&id, c) in ids.iter().zip(found) {
                let Some(c) = c else {
                    return Ok(None);
                };
                known.insert(
                    id,
                    changeset_look(&c.author, c.timestamp, &c.message).to_le_bytes(),
                );
            }
        }
        Ok(Some(SquashLooks {
            looks: row.holds.iter().map(|h| known[h]).collect(),
        }))
    }

    /// The `squash-looks-v1` row of `id` when it decodes and matches `row`,
    /// its `squash-of-v1` row: what a copy of the squash takes with it.
    pub(crate) async fn squash_looks(
        &self,
        id: ChangesetId,
        row: &SquashOf,
    ) -> Result<Option<SquashLooks>> {
        let got = self.meta().get_derived(SQUASH_LOOKS_KIND, &id.0).await?;
        Ok(got
            .and_then(|b| SquashLooks::decode(&b).ok())
            .filter(|l| l.of(row).is_some()))
    }

    /// `tip` and its ancestors that `parent` lacks, newest first, then the
    /// ids in the rows of squashes among them. More than
    /// [`MAX_SQUASH_HOLDS`] is refused, never shortened.
    async fn squash_holds(
        &self,
        parent: ChangesetId,
        tip: ChangesetId,
    ) -> Result<Vec<ChangesetId>> {
        let too_many = || {
            Error::Invalid(format!(
                "squash_of={tip}: the squash would hold more than {MAX_SQUASH_HOLDS} \
                 changesets; land it without the claim, or in parts"
            ))
        };
        let mut holds = Vec::new();
        let mut seen = HashSet::from([tip]);
        // Newest first: by generation, ties by id. Iterative; histories are
        // deep, but the walk stops at the parent's history.
        let mut heap = BinaryHeap::from([(self.generation(tip).await?, tip)]);
        while let Some((_, id)) = heap.pop() {
            if self.is_ancestor(id, parent).await? {
                continue;
            }
            if holds.len() == MAX_SQUASH_HOLDS {
                return Err(too_many());
            }
            holds.push(id);
            for &p in self.parents(id).await?.iter() {
                if seen.insert(p) {
                    heap.push((self.generation(p).await?, p));
                }
            }
        }
        let keys: Vec<_> = holds.iter().map(|id| id.0).collect();
        let rows = self.meta().get_derived_many(SQUASH_OF_KIND, &keys).await?;
        let mut inner = Vec::new();
        for row in rows.into_iter().flatten() {
            if let Ok(row) = SquashOf::decode(&row) {
                inner.extend(row.holds);
            }
        }
        let mut listed: HashSet<ChangesetId> = holds.iter().copied().collect();
        for id in inner {
            if listed.insert(id) {
                if holds.len() == MAX_SQUASH_HOLDS {
                    return Err(too_many());
                }
                holds.push(id);
            }
        }
        Ok(holds)
    }
}

/// What [`Repo::index_squash_looks`] did.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct LooksBackfill {
    /// Looks rows written.
    pub written: u64,
    /// Squashes left without one: a changeset they hold is not stored and
    /// is in no inner squash's looks row.
    pub held_swept: u64,
    /// `squash-of-v1` rows that do not decode, passed over (verify reports
    /// them).
    pub undecodable: u64,
    /// Looks rows removed because their squash is not stored.
    pub removed: u64,
}

/// The `squash-of-v1` rows of the changesets a land copies, read in one
/// batch when the first copy is made, so a land of k changesets does not
/// make k reads (the copy of a squash gets its row, ADR 0129).
pub(crate) struct StackSquashes<'a> {
    ids: &'a [ChangesetId],
    /// Read at the first ask; `Some(None)` when the store refused a batch.
    rows: Option<Option<HashMap<ChangesetId, SquashOf>>>,
}

impl<'a> StackSquashes<'a> {
    pub(crate) fn new(ids: &'a [ChangesetId]) -> Self {
        StackSquashes { ids, rows: None }
    }

    /// The row of `id`: one of the stack's from the batch, any other read
    /// singly, as all are when the store refuses the batch. A row that does
    /// not decode counts as absent.
    pub(crate) async fn get(&mut self, repo: &Repo, id: ChangesetId) -> Result<Option<SquashOf>> {
        if self.ids.len() < 2 || !self.ids.contains(&id) {
            return repo.squash_of(id).await;
        }
        if self.rows.is_none() {
            self.rows = Some(Self::read(repo, self.ids).await);
        }
        match &self.rows {
            Some(Some(rows)) => Ok(rows.get(&id).cloned()),
            _ => repo.squash_of(id).await,
        }
    }

    /// The rows of `ids`, in batches; `None` if the store refuses one.
    async fn read(repo: &Repo, ids: &[ChangesetId]) -> Option<HashMap<ChangesetId, SquashOf>> {
        let mut rows = HashMap::new();
        for ids in ids.chunks(crate::prefetch::MAX_BATCH) {
            let keys: Vec<_> = ids.iter().map(|c| c.0).collect();
            let got = repo
                .meta()
                .get_derived_many(SQUASH_OF_KIND, &keys)
                .await
                .ok()?;
            for (&c, row) in ids.iter().zip(got) {
                if let Some(row) = row.and_then(|b| SquashOf::decode(&b).ok()) {
                    rows.insert(c, row);
                }
            }
        }
        Some(rows)
    }
}

/// What [`Repo::mark_new_store_squash_held`] found.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum NewStoreMark {
    /// The store was new; the marker is set now.
    Set,
    /// The marker was there already.
    AlreadySet,
    /// The store holds changesets, refs or a ref log, and no marker: its
    /// squashes need `leep-server index-squash-holds`.
    NotNew,
}

/// Rounds of swaps a `squash-held-v1` append tries before it gives up. A
/// swap loses only to another writer of the same row, so this many losses
/// in a row means a store that never takes the swap, not contention.
const HELD_APPEND_TRIES: usize = 64;

impl Repo {
    /// Add each squash among `rows` (its `squash-of-v1` row, paired with its
    /// id) to the `squash-held-v1` row of every changeset the row names
    /// (ADR 0129, "The reverse row"). Runs before the write that stores the
    /// squash, against the store itself, so a squash is never visible
    /// without its entries; a write that then fails leaves entries naming a
    /// squash that is not stored, which readers skip.
    pub(crate) async fn append_squash_held(
        &self,
        rows: Vec<(ChangesetId, DerivedRow)>,
    ) -> Result<()> {
        for (squash, row) in rows {
            if row.kind != SQUASH_OF_KIND {
                continue;
            }
            let Ok(of) = SquashOf::decode(&row.value) else {
                continue;
            };
            self.append_held_by(squash, of.holds).await?;
        }
        Ok(())
    }

    /// The `squash-held-v1` rows [`Self::append_held_by`] would write for
    /// `squash` with the row `of`, as rows to put, not to swap: for a land
    /// check's staging, which cannot swap a row and is never written.
    pub(crate) async fn held_rows_for(
        &self,
        squash: ChangesetId,
        of: &SquashOf,
    ) -> Result<Vec<DerivedRow>> {
        let mut seen = HashSet::with_capacity(of.holds.len());
        let holds: Vec<ChangesetId> = of
            .holds
            .iter()
            .copied()
            .filter(|h| seen.insert(*h))
            .collect();
        let mut out = Vec::new();
        for ids in holds.chunks(crate::prefetch::MAX_BATCH) {
            let keys: Vec<_> = ids.iter().map(|c| c.0).collect();
            let got = self
                .meta()
                .get_derived_many(SQUASH_HELD_KIND, &keys)
                .await?;
            for (&id, now) in ids.iter().zip(got) {
                let (next, _) = held_with(squash, now.as_deref());
                if now.as_deref() != Some(&next[..]) {
                    out.push(DerivedRow::new(SQUASH_HELD_KIND, id.0, next.into()));
                }
            }
        }
        Ok(out)
    }

    /// Add `squash` to the `squash-held-v1` rows of `holds`: one batched
    /// read per [`MAX_BATCH`](crate::prefetch::MAX_BATCH) ids, then one
    /// batched compare-and-swap per [`CAS_DERIVED_BATCH`] rows that lack it
    /// ([`Self::append_rows`]). A row that does not decode is replaced, as
    /// if empty, and one out of order is put in order, so the backfill run
    /// again mends both.
    async fn append_held_by(&self, squash: ChangesetId, holds: Vec<ChangesetId>) -> Result<()> {
        let mut seen = HashSet::with_capacity(holds.len());
        let holds: Vec<ChangesetId> = holds.into_iter().filter(|h| seen.insert(*h)).collect();
        let mut todo: Vec<(ChangesetId, Option<Bytes>)> = Vec::new();
        for ids in holds.chunks(crate::prefetch::MAX_BATCH) {
            let keys: Vec<_> = ids.iter().map(|c| c.0).collect();
            let got = self
                .meta()
                .get_derived_many(SQUASH_HELD_KIND, &keys)
                .await?;
            for (&id, now) in ids.iter().zip(got) {
                let listed = now
                    .as_deref()
                    .and_then(|b| SquashHeld::decode(b).ok())
                    .is_some_and(|h| h.is_ordered() && h.squashes.binary_search(&squash).is_ok());
                if !listed {
                    todo.push((id, now));
                }
            }
        }
        metrics::counter!("leep_squash_held_appends_total").increment(todo.len() as u64);
        self.append_rows(squash, todo).await?;
        Ok(())
    }

    /// Whether every `squash-of-v1` row has its `squash-held-v1` entries
    /// (the backfill's marker). Until it is set no squash row counts in a
    /// merge.
    pub async fn squash_held_complete(&self) -> Result<bool> {
        Ok(self
            .meta()
            .get_derived(SQUASH_HELD_COMPLETE_KIND, &squash_held_complete_key())
            .await?
            .is_some())
    }

    /// Give every stored `squash-of-v1` row its `squash-held-v1` entries,
    /// then set the marker (`leep-server index-squash-holds`). Rows are
    /// paged, so a store of any size is covered; running it again appends
    /// nothing. Answers the squashes and held ids it went through.
    pub async fn index_squash_holds(&self) -> Result<(u64, u64)> {
        let counts = self.index_squash_rows().await?;
        self.put_squash_held_marker().await?;
        Ok(counts)
    }

    /// Set `squash-held-complete-v1` on a new store
    /// ([`leep_core::squash_of::is_new_store`]) when a server starts on it,
    /// so its merges count squashes from the first one (ADR 0129, amendment
    /// of 2026-12-25, "A new store"). A store that held anything before is
    /// left alone: its older squash rows may lack their entries, and
    /// `leep-server index-squash-holds` is what indexes them.
    ///
    /// In this order: the store is checked new; every `squash-of-v1` row is
    /// indexed (none, unless a squash landed since the check, and a land
    /// writes the entries before its squash); the marker is set; the rows
    /// are indexed again, for a row stored between that listing and the
    /// marker by a server that does not write the entries. Two servers
    /// starting at once both run it, to the same end.
    pub async fn mark_new_store_squash_held(&self) -> Result<NewStoreMark> {
        if self.squash_held_complete().await? {
            return Ok(NewStoreMark::AlreadySet);
        }
        if !leep_core::squash_of::is_new_store(&**self.meta()).await? {
            // Another server starting at once may have marked it and landed
            // since the first look.
            if self.squash_held_complete().await? {
                return Ok(NewStoreMark::AlreadySet);
            }
            return Ok(NewStoreMark::NotNew);
        }
        self.index_squash_rows().await?;
        self.put_squash_held_marker().await?;
        self.index_squash_rows().await?;
        Ok(NewStoreMark::Set)
    }

    async fn put_squash_held_marker(&self) -> Result<()> {
        self.meta()
            .put_derived(
                SQUASH_HELD_COMPLETE_KIND,
                &squash_held_complete_key(),
                Bytes::from_static(b"complete"),
            )
            .await
    }

    /// Give every stored `squash-of-v1` row its `squash-held-v1` entries,
    /// in pages; answers the squashes and held ids it went through.
    async fn index_squash_rows(&self) -> Result<(u64, u64)> {
        let (mut squashes, mut held) = (0u64, 0u64);
        let mut after = None;
        loop {
            let page = self
                .meta()
                .list_derived(SQUASH_OF_KIND, after, crate::prefetch::MAX_BATCH)
                .await?;
            let Some((last, _)) = page.last() else { break };
            after = Some(*last);
            for (key, value) in page {
                // verify reports a row that does not decode; it names nothing.
                let Ok(row) = SquashOf::decode(&value) else {
                    continue;
                };
                squashes += 1;
                held += row.holds.len() as u64;
                self.append_held_by(ChangesetId(key), row.holds).await?;
            }
        }
        Ok((squashes, held))
    }

    /// Give every squash whose `squash-looks-v1` row is missing or damaged
    /// one, where every look can still be had (ADR 0138): from the held
    /// changesets, or an inner squash's looks row. Then remove the looks
    /// rows whose squash is not stored: a sweep by a server older than ADR
    /// 0138, which does not know the kind, or one that deleted the squash
    /// between this listing it and writing its row.
    ///
    /// A pass goes on while the one before wrote a row and left a squash
    /// without one. A server's rows are flattened (an outer squash lists
    /// what its inner ones hold), so an outer squash reads every inner
    /// looks row it could use itself and a second pass writes nothing; it
    /// is there for rows written otherwise. Each pass that goes on wrote a
    /// row, so this ends.
    ///
    /// A squash stored again between the check that it is gone and the
    /// delete loses its new looks row: that only makes a land answer
    /// unknown through it, and the next run writes the row back.
    pub async fn index_squash_looks(&self) -> Result<LooksBackfill> {
        let mut out = LooksBackfill::default();
        loop {
            let (mut wrote, mut held_swept, mut undecodable) = (0u64, 0u64, 0u64);
            let mut after = None;
            loop {
                let page = self
                    .meta()
                    .list_derived(SQUASH_OF_KIND, after, crate::prefetch::MAX_BATCH)
                    .await?;
                let Some((last, _)) = page.last() else { break };
                after = Some(*last);
                for (key, value) in page {
                    let Ok(row) = SquashOf::decode(&value) else {
                        undecodable += 1;
                        continue;
                    };
                    let id = ChangesetId(key);
                    if self.squash_looks(id, &row).await?.is_some() {
                        continue;
                    }
                    match self.looks_of(&row).await? {
                        Some(looks) => {
                            let r = looks_row(id, &looks);
                            self.meta().put_derived(&r.kind, &r.key, r.value).await?;
                            wrote += 1;
                        }
                        None => held_swept += 1,
                    }
                }
            }
            out.written += wrote;
            out.held_swept = held_swept;
            out.undecodable = undecodable;
            if wrote == 0 || held_swept == 0 {
                break;
            }
        }
        out.removed = self.remove_stale_looks().await?;
        Ok(out)
    }

    /// Delete the `squash-looks-v1` rows whose squash is not stored.
    async fn remove_stale_looks(&self) -> Result<u64> {
        let mut removed = 0;
        let mut after = None;
        loop {
            let page = self
                .meta()
                .list_derived(SQUASH_LOOKS_KIND, after, crate::prefetch::MAX_BATCH)
                .await?;
            let Some((last, _)) = page.last() else { break };
            after = Some(*last);
            let ids: Vec<ChangesetId> = page.iter().map(|(k, _)| ChangesetId(*k)).collect();
            let found = self.meta().get_changesets(&ids).await?;
            let gone: Vec<leep_core::Hash> = ids
                .iter()
                .zip(found)
                .filter(|(_, c)| c.is_none())
                .map(|(id, _)| id.0)
                .collect();
            if !gone.is_empty() {
                self.meta()
                    .delete_derived_keys(&[SQUASH_LOOKS_KIND], &gone)
                    .await?;
                removed += gone.len() as u64;
            }
        }
        Ok(removed)
    }

    /// Take the marker away: merges stop counting squash rows.
    pub async fn unmark_squash_held(&self) -> Result<()> {
        self.meta()
            .delete_derived_keys(&[SQUASH_HELD_COMPLETE_KIND], &[squash_held_complete_key()])
            .await?;
        Ok(())
    }

    /// One append to the row of `id`, `now` being its bytes as last read.
    /// Answers the swaps it tried (0 when `squash` was there already).
    #[cfg(test)]
    pub(crate) async fn append_one(
        &self,
        squash: ChangesetId,
        id: ChangesetId,
        now: Option<Bytes>,
    ) -> Result<usize> {
        self.append_rows(squash, vec![(id, now)]).await
    }

    /// Append `squash` to the rows of `todo` (distinct ids, each with its
    /// bytes as last read), in rounds: the swaps of a round in batches of
    /// [`CAS_DERIVED_BATCH`], one call each, then one batched read of the
    /// rows that lost, which the next round swaps again. Each swap is atomic
    /// on its row, so a lost one only re-reads that row. Answers the swaps
    /// it tried.
    pub(crate) async fn append_rows(
        &self,
        squash: ChangesetId,
        mut todo: Vec<(ChangesetId, Option<Bytes>)>,
    ) -> Result<usize> {
        let mut tried = 0;
        for _ in 0..HELD_APPEND_TRIES {
            // Each swap with the error of the row it replaces, if that row
            // did not decode: reported only once the replacement is made.
            let (swaps, undecodable): (Vec<DerivedSwap>, Vec<Option<String>>) = todo
                .iter()
                .filter_map(|(id, now)| {
                    let (next, bad) = held_with(squash, now.as_deref());
                    (now.as_deref() != Some(&next[..])).then(|| {
                        let swap = DerivedSwap {
                            key: id.0,
                            expected: now.clone(),
                            new: next.into(),
                        };
                        (swap, bad)
                    })
                })
                .unzip();
            if swaps.is_empty() {
                return Ok(tried);
            }
            tried += swaps.len();
            let mut lost = Vec::new();
            for (part, bad) in swaps
                .chunks(CAS_DERIVED_BATCH)
                .zip(undecodable.chunks(CAS_DERIVED_BATCH))
            {
                let won = self.meta().cas_derived_many(SQUASH_HELD_KIND, part).await?;
                if won.len() != part.len() {
                    return Err(Error::Storage(format!(
                        "cas_derived_many answered {} of {} swaps",
                        won.len(),
                        part.len()
                    )));
                }
                for ((s, w), bad) in part.iter().zip(won).zip(bad) {
                    let id = ChangesetId(s.key);
                    if !w {
                        lost.push(id);
                    } else if let Some(e) = bad {
                        // What it named is lost until the backfill runs
                        // again; verify --full reports each entry missing
                        // meanwhile.
                        metrics::counter!("leep_squash_held_undecodable_total").increment(1);
                        tracing::warn!(
                            changeset = %id,
                            error = %e,
                            "replaced a squash-held-v1 row that did not decode; \
                             run `leep-server index-squash-holds` to restore its other entries"
                        );
                    }
                }
            }
            if lost.is_empty() {
                return Ok(tried);
            }
            metrics::counter!("leep_squash_held_append_retries_total").increment(lost.len() as u64);
            todo = Vec::with_capacity(lost.len());
            for ids in lost.chunks(crate::prefetch::MAX_BATCH) {
                let keys: Vec<_> = ids.iter().map(|c| c.0).collect();
                let got = self
                    .meta()
                    .get_derived_many(SQUASH_HELD_KIND, &keys)
                    .await?;
                todo.extend(ids.iter().copied().zip(got));
            }
        }
        let id = todo.first().map(|(id, _)| *id).unwrap_or(squash);
        Err(Error::Conflict(format!(
            "{} squash-held-v1 rows, {id} among them, changed under {HELD_APPEND_TRIES} \
             appends of squash {squash} in a row; the squash was not stored, try again",
            todo.len()
        )))
    }
}

/// The bytes of a `squash-held-v1` row with `squash` added to `now`, its
/// bytes as last read, and, for a row that does not decode, why: it is
/// replaced as if empty. A row out of order is put in order.
fn held_with(squash: ChangesetId, now: Option<&[u8]>) -> (Vec<u8>, Option<String>) {
    let (mut held, bad) = match now.map(SquashHeld::decode) {
        None => (SquashHeld::default(), None),
        Some(Ok(h)) => (h, None),
        Some(Err(e)) => (SquashHeld::default(), Some(e.to_string())),
    };
    if !held.is_ordered() {
        held.squashes.sort();
        held.squashes.dedup();
    }
    (held.with(squash).unwrap_or(held).encode(), bad)
}

/// The `squash-of-v1` row of squash `id`.
pub(crate) fn squash_row(id: ChangesetId, row: &SquashOf) -> DerivedRow {
    DerivedRow::new(SQUASH_OF_KIND, id.0, Bytes::from(row.encode()))
}

/// The `squash-looks-v1` row of squash `id`.
pub(crate) fn looks_row(id: ChangesetId, looks: &SquashLooks) -> DerivedRow {
    DerivedRow::new(SQUASH_LOOKS_KIND, id.0, Bytes::from(looks.encode()))
}
