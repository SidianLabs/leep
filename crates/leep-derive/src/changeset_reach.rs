//! Incremental reachability of changesets (ADR 0059 section 4): which
//! stored changesets no root reaches, for the changeset sweep to condemn.
//!
//! A `cs-reach-v1` row on *X* means: *X* is the target of a ref or of a ref
//! log entry, or an ancestor of one, and every parent of *X* has a row. The
//! ref log is never pruned, so a row's reason never goes away and rows are
//! never removed. Rows are written parents first, in batches, so a run
//! killed anywhere leaves only rows whose parents have rows. A run walks
//! from the ref heads and the log entries after the last run's, and stops
//! at rowed changesets, like the incremental blob mark (ADR 0033).
//!
//! The other roots change from run to run, so they get no rows: the
//! landed-copy scan window of every head, attestations, mirror maps and
//! grace. Each run walks them from scratch, through the few changesets
//! nothing rowed reaches.

use std::collections::{HashMap, HashSet};
use std::time::Duration;

use bytes::Bytes;
use leep_core::check::{Check, CHECK_KIND};
use leep_core::review::{Review, REVIEW_KIND};
use leep_core::signature::{Signature, SIGNATURE_KIND};
use leep_core::{ChangesetId, DerivedRow, Error, Hash, Result};

use crate::derived::decode_u64;
use crate::signatures::REBASED_ORIGIN_KIND;
use crate::Repo;

/// Derived kind recording reachability (see the module docs). Value: the
/// single byte `0x01`. A row counts whatever value it reads with (see
/// `is_row`).
pub const CS_REACH: &str = "cs-reach-v1";

/// The value of every [`CS_REACH`] row.
const REACHED: &[u8] = &[1];

/// The key of the progress row of [`CS_REACH`]: the `seq` of the newest ref
/// log entry whose targets' ancestries have rows (8 bytes, big-endian). No
/// changeset id is all zeros.
pub fn reach_progress_key() -> Hash {
    Hash([0; 32])
}

/// Check a [`CS_REACH`] row: the progress row holds a `seq`, every other
/// row the single byte `0x01`. For verification.
pub fn decode_reach_row(key: &Hash, v: &[u8]) -> Result<()> {
    let ok = if *key == reach_progress_key() {
        v.len() == 8
    } else {
        v == REACHED
    };
    if ok {
        Ok(())
    } else {
        Err(Error::Other(format!("corrupt {CS_REACH} row")))
    }
}

/// Rows per write and ids per batched read.
const BATCH: usize = 1000;

/// The git bridge's map from changeset to commit (`leep_git::LEEP_TO_GIT`),
/// which this crate cannot name.
const LEEP_TO_GIT: &str = "leep-to-git-v1";

#[derive(Clone, Debug)]
pub struct ReachOptions {
    /// Unix seconds that grace is measured back from.
    pub now: i64,
    /// Changesets stored less than this long ago are roots.
    pub grace: Duration,
    /// Ignore the rows and the progress: walk from every root and write
    /// every row again.
    pub full: bool,
}

/// What a run found.
#[derive(Clone, Debug, Default)]
pub struct Reach {
    /// Stored changesets no root reaches, in id order: what a condemn may
    /// condemn.
    pub unreachable: Vec<ChangesetId>,
    /// Rows this run wrote.
    pub rows_written: u64,
    /// Changesets the walk from refs and log entries visited without a row.
    pub walked: u64,
    /// Changesets kept only by a transient root (scan window, attestation,
    /// mirror map, grace).
    pub transient: u64,
    /// Ref log entries read.
    pub log_entries: u64,
    /// Changesets a root reaches that are not stored, so their descendants
    /// cannot get rows. A healthy store has none; `verify` reports them.
    pub missing: u64,
    /// Stored changesets listed.
    pub stored: u64,
    /// `rebased-origin-v1` rows met on the scan windows' chains that do not
    /// decode, each counted once however many windows meet it. Each ends
    /// what its chain keeps; `verify` reports the row. 0 when every stored
    /// changeset has a row: the windows are read only for a run with
    /// unmarked changesets.
    pub bad_origin_rows: u64,
}

/// Whether a row is there, whatever its value: only [`REACHED`] is ever
/// written, so a wrong value is a damaged read of a row, and reading it as
/// none would offer a reachable changeset to the sweep. `verify` reports
/// the bad value.
fn is_row(v: &Option<Bytes>) -> bool {
    v.is_some()
}

/// Every row of `kind`, paged.
async fn all_rows(repo: &Repo, kind: &str) -> Result<Vec<(Hash, Bytes)>> {
    let mut out = Vec::new();
    let mut after = None;
    loop {
        let page = repo.meta().list_derived(kind, after, BATCH).await?;
        let Some((last, _)) = page.last() else {
            return Ok(out);
        };
        after = Some(*last);
        out.extend(page);
    }
}

/// Which of `ids` have a [`CS_REACH`] row.
async fn rowed(repo: &Repo, ids: &[ChangesetId]) -> Result<Vec<bool>> {
    let mut out = Vec::with_capacity(ids.len());
    for chunk in ids.chunks(BATCH) {
        let keys: Vec<Hash> = chunk.iter().map(|id| id.0).collect();
        let rows = repo.meta().get_derived_many(CS_REACH, &keys).await?;
        out.extend(rows.iter().map(is_row));
    }
    Ok(out)
}

/// The parents of `ids`, `None` for one that is not stored.
async fn parents_of(repo: &Repo, ids: &[ChangesetId]) -> Result<Vec<Option<Vec<ChangesetId>>>> {
    let mut out = Vec::with_capacity(ids.len());
    for chunk in ids.chunks(BATCH) {
        let found = repo.meta().get_changesets(chunk).await?;
        out.extend(found.into_iter().map(|c| c.map(|c| c.parents)));
    }
    Ok(out)
}

/// The roots that get rows: ref heads and the targets of log entries newer
/// than `after` (all of them when `None`). Returns them, the newest `seq`
/// read and how many entries were read. `seq` follows commit order on every
/// backend (ARCHITECTURE §8, "Ref log"), so no entry commits later with a
/// `seq` at or below one already read.
async fn persistent_roots(
    repo: &Repo,
    after: Option<u64>,
) -> Result<(Vec<ChangesetId>, Option<u64>, u64)> {
    let mut roots: Vec<ChangesetId> = repo.meta().list_refs().await?.into_values().collect();
    let mut newest = after;
    let mut read = 0;
    let mut before = None;
    'pages: loop {
        let page = repo.meta().ref_log(None, before, BATCH).await?;
        let Some(last) = page.last() else {
            break;
        };
        before = Some(last.seq);
        for e in page {
            if after.is_some_and(|a| e.seq <= a) {
                break 'pages;
            }
            read += 1;
            newest = Some(newest.map_or(e.seq, |n| n.max(e.seq)));
            roots.extend(e.old);
            roots.extend(e.new);
        }
    }
    Ok((roots, newest, read))
}

/// Run the mark: write rows for what refs and log entries reach, then find
/// what no root reaches. Writes only [`CS_REACH`] rows.
pub async fn mark(repo: &Repo, opts: &ReachOptions) -> Result<Reach> {
    let mut reach = Reach::default();
    let progress = if opts.full {
        None
    } else {
        match repo
            .meta()
            .get_derived(CS_REACH, &reach_progress_key())
            .await?
        {
            Some(v) => Some(
                decode_u64(&v)
                    .map_err(|_| Error::Other(format!("corrupt {CS_REACH} progress row")))?,
            ),
            None => None,
        }
    };
    let (roots, newest, read) = persistent_roots(repo, progress).await?;
    reach.log_entries = read;

    // Walk from the roots through unrowed changesets, a level at a time.
    let mut parents: HashMap<ChangesetId, Vec<ChangesetId>> = HashMap::new();
    let mut missing: HashSet<ChangesetId> = HashSet::new();
    let mut seen: HashSet<ChangesetId> = HashSet::new();
    let mut frontier: Vec<ChangesetId> = roots.into_iter().filter(|r| seen.insert(*r)).collect();
    while !frontier.is_empty() {
        let has = if opts.full {
            vec![false; frontier.len()]
        } else {
            rowed(repo, &frontier).await?
        };
        let open: Vec<ChangesetId> = frontier
            .iter()
            .zip(has)
            .filter(|(_, r)| !r)
            .map(|(id, _)| *id)
            .collect();
        let mut next = Vec::new();
        for (id, ps) in open.iter().zip(parents_of(repo, &open).await?) {
            match ps {
                None => {
                    missing.insert(*id);
                }
                Some(ps) => {
                    next.extend(ps.iter().copied().filter(|p| seen.insert(*p)));
                    parents.insert(*id, ps);
                }
            }
        }
        frontier = next;
    }
    reach.walked = parents.len() as u64;
    reach.missing = missing.len() as u64;

    // Rows parents first. A changeset with an ancestor that is not stored
    // gets none (its row would claim a closure that does not exist), and
    // then the progress stays where it was, so the next run walks again
    // from the same entries.
    let mut blocked: HashSet<ChangesetId> = missing.clone();
    let mut done: HashSet<ChangesetId> = HashSet::new();
    let mut pending: Vec<DerivedRow> = Vec::new();
    let mut ids: Vec<ChangesetId> = parents.keys().copied().collect();
    ids.sort_unstable();
    for start in ids {
        if done.contains(&start) || blocked.contains(&start) {
            continue;
        }
        // (changeset, whether its parents were pushed)
        let mut stack = vec![(start, false)];
        while let Some((id, expanded)) = stack.pop() {
            if done.contains(&id) || blocked.contains(&id) {
                continue;
            }
            let Some(ps) = parents.get(&id) else {
                // Rowed before this run.
                done.insert(id);
                continue;
            };
            if !expanded {
                stack.push((id, true));
                for p in ps {
                    if !done.contains(p) && !blocked.contains(p) {
                        stack.push((*p, false));
                    }
                }
                continue;
            }
            if ps.iter().any(|p| blocked.contains(p)) {
                blocked.insert(id);
                continue;
            }
            done.insert(id);
            pending.push(DerivedRow::new(CS_REACH, id.0, Bytes::from_static(REACHED)));
            if pending.len() >= BATCH {
                repo.meta().put_derived_many(&pending).await?;
                reach.rows_written += pending.len() as u64;
                pending.clear();
            }
        }
    }
    if !pending.is_empty() {
        repo.meta().put_derived_many(&pending).await?;
        reach.rows_written += pending.len() as u64;
    }
    if let (Some(n), true) = (newest, blocked.is_empty()) {
        if Some(n) != progress {
            repo.meta()
                .put_derived(
                    CS_REACH,
                    &reach_progress_key(),
                    Bytes::copy_from_slice(&n.to_be_bytes()),
                )
                .await?;
        }
    }

    // Everything stored that has no row and was not walked: unreachable
    // unless a transient root reaches it.
    let walked: HashSet<ChangesetId> = parents.keys().copied().collect();
    let grace_cut = opts
        .now
        .saturating_sub(i64::try_from(opts.grace.as_secs()).unwrap_or(i64::MAX));
    let mut unmarked: HashMap<ChangesetId, Vec<ChangesetId>> = HashMap::new();
    let mut transient: Vec<ChangesetId> = Vec::new();
    let mut after = None;
    loop {
        let page = repo.meta().list_changesets(after, BATCH).await?;
        let Some(last) = page.last().copied() else {
            break;
        };
        after = Some(last);
        reach.stored += page.len() as u64;
        let page: Vec<ChangesetId> = page.into_iter().filter(|id| !walked.contains(id)).collect();
        let (has, stored_at) =
            tokio::join!(rowed(repo, &page), repo.meta().changesets_stored_at(&page));
        let open: Vec<(ChangesetId, Option<u64>)> = page
            .iter()
            .zip(has?)
            .zip(stored_at?)
            .filter(|((_, r), _)| !r)
            .map(|((id, _), at)| (*id, at))
            .collect();
        let ids: Vec<ChangesetId> = open.iter().map(|(id, _)| *id).collect();
        for ((id, at), ps) in open.into_iter().zip(parents_of(repo, &ids).await?) {
            // Listed but gone since: nothing to keep.
            let Some(ps) = ps else { continue };
            // Unknown age counts as young.
            if at.is_none_or(|t| i64::try_from(t).unwrap_or(i64::MAX) > grace_cut) {
                transient.push(id);
            }
            unmarked.insert(id, ps);
        }
    }
    if !unmarked.is_empty() {
        let mut ids: Vec<ChangesetId> = unmarked.keys().copied().collect();
        ids.sort_unstable();
        transient.extend(attested(repo, &ids).await?);
        transient.extend(mirrored(repo, &ids).await?);
        let (originals, bad) = window_originals(repo).await?;
        if bad > 0 {
            tracing::warn!(
                rows = bad,
                "{REBASED_ORIGIN_KIND} rows that do not decode end their chains in the scan window"
            );
        }
        reach.bad_origin_rows = bad;
        transient.extend(originals);
    }

    // Through unmarked changesets only: every other stored changeset has a
    // row or was walked, and so is kept with its ancestry already.
    let mut kept: HashSet<ChangesetId> = HashSet::new();
    let mut stack: Vec<ChangesetId> = transient
        .into_iter()
        .filter(|id| unmarked.contains_key(id))
        .collect();
    while let Some(id) = stack.pop() {
        if !kept.insert(id) {
            continue;
        }
        for p in &unmarked[&id] {
            if unmarked.contains_key(p) && !kept.contains(p) {
                stack.push(*p);
            }
        }
    }
    reach.transient = kept.len() as u64;
    let mut unreachable: Vec<ChangesetId> = unmarked
        .into_keys()
        .filter(|id| !kept.contains(id))
        .collect();
    unreachable.sort_unstable();
    reach.unreachable = unreachable;
    Ok(reach)
}

/// Those of `ids` some signature, review or check result names. Names are
/// taken in order, so a run's reads do not depend on a hash seed.
async fn attested(repo: &Repo, ids: &[ChangesetId]) -> Result<Vec<ChangesetId>> {
    let mut out = Vec::new();
    let mut signers = std::collections::BTreeSet::new();
    for (_, v) in all_rows(repo, SIGNATURE_KIND).await? {
        if let Ok(s) = Signature::decode(&v) {
            signers.insert(s.key_id);
        }
    }
    for k in &signers {
        out.extend(
            having(repo, SIGNATURE_KIND, ids, |id| {
                crate::signatures::storage_key(id, k)
            })
            .await?,
        );
    }
    let mut reviewers = std::collections::BTreeSet::new();
    for (_, v) in all_rows(repo, REVIEW_KIND).await? {
        if let Ok(r) = Review::decode(&v) {
            reviewers.insert(r.reviewer);
        }
    }
    for k in &reviewers {
        out.extend(
            having(repo, REVIEW_KIND, ids, |id| {
                leep_core::review::review_key(id, k)
            })
            .await?,
        );
    }
    let mut checks: Vec<String> = check_names(repo).await?.into_iter().collect();
    checks.sort_unstable();
    for k in &checks {
        out.extend(
            having(repo, CHECK_KIND, ids, |id| {
                crate::checks::storage_key(id, k)
            })
            .await?,
        );
    }
    Ok(out)
}

/// Every check name some `check-v1` row holds (ADR 0091): rows are keyed by
/// a hash of (changeset, name), so the names come from the values.
pub(crate) async fn check_names(repo: &Repo) -> Result<HashSet<String>> {
    let mut names = HashSet::new();
    for (_, v) in all_rows(repo, CHECK_KIND).await? {
        if let Ok(c) = Check::decode(&v) {
            names.insert(c.check);
        }
    }
    Ok(names)
}

/// Those of `ids` the git mirror maps to a commit.
async fn mirrored(repo: &Repo, ids: &[ChangesetId]) -> Result<Vec<ChangesetId>> {
    having(repo, LEEP_TO_GIT, ids, |id| id.0).await
}

/// Those of `ids` with a row of `kind` at `key(id)`.
async fn having(
    repo: &Repo,
    kind: &str,
    ids: &[ChangesetId],
    key: impl Fn(ChangesetId) -> Hash,
) -> Result<Vec<ChangesetId>> {
    let mut out = Vec::new();
    for chunk in ids.chunks(BATCH) {
        let keys: Vec<Hash> = chunk.iter().map(|id| key(*id)).collect();
        let rows = repo.meta().get_derived_many(kind, &keys).await?;
        out.extend(
            chunk
                .iter()
                .zip(rows)
                .filter(|(_, r)| r.is_some())
                .map(|(id, _)| *id),
        );
    }
    Ok(out)
}

/// The originals of every rebased copy in some head's landed-copy scan
/// window (ADR 0059 root 3): the copies among the changesets at most
/// `LANDED_COPY_SCAN - 1` parent hops from the head. `landed_copy` in
/// `land` visits at most `LANDED_COPY_SCAN` changesets by parent hops from
/// the head, so it reaches none farther; past a merge whose other parent is
/// many generations below, it reaches it all the same, which a band by
/// generation missed.
///
/// Each original's own original is kept too, along the chain as far as
/// `land` follows it ([`chain_closure`]): a copy of a copy is told from new
/// work only through every middle copy's row. A row that does not decode
/// ends its chain; they are counted, the second value.
///
/// It reads changesets and `rebased-origin-v1` rows only, never a
/// generation, and derives and writes nothing (ADR 0059, "The mark derives
/// nothing"): a damaged row cannot narrow it. Heads are walked in id order,
/// so a run's reads do not depend on a hash seed.
async fn window_originals(repo: &Repo) -> Result<(Vec<ChangesetId>, u64)> {
    let mut heads: Vec<ChangesetId> = repo.meta().list_refs().await?.into_values().collect();
    heads.sort_unstable();
    heads.dedup();
    let band = crate::land::LANDED_COPY_SCAN - 1;
    let bad = std::sync::Mutex::new(HashSet::new());
    let mut first = Vec::new();
    for head in heads {
        let mut seen = HashSet::from([head]);
        // Every changeset `hops` parent hops from the head (by its shortest
        // path), stored or not; one not stored has no row and no parents.
        let mut level = vec![head];
        let mut hops = 0;
        while !level.is_empty() {
            first.extend(origins_of(repo, &level, &bad).await?);
            if hops == band {
                break;
            }
            let mut next: Vec<ChangesetId> = Vec::new();
            for ps in parents_of(repo, &level).await?.into_iter().flatten() {
                next.extend(ps.into_iter().filter(|p| seen.insert(*p)));
            }
            level = next;
            hops += 1;
        }
    }
    let bad_ref = &bad;
    let out = chain_closure(first, move |level| async move {
        origins_of(repo, &level, bad_ref).await
    })
    .await?;
    let bad = bad.into_inner().unwrap_or_else(|e| e.into_inner()).len() as u64;
    Ok((out, bad))
}

/// The originals named by the `rebased-origin-v1` rows of `ids`, in
/// batches; the key of a row that does not decode goes into `bad`.
async fn origins_of(
    repo: &Repo,
    ids: &[ChangesetId],
    bad: &std::sync::Mutex<HashSet<Hash>>,
) -> Result<Vec<ChangesetId>> {
    let mut out = Vec::new();
    for chunk in ids.chunks(BATCH) {
        let keys: Vec<Hash> = chunk.iter().map(|id| id.0).collect();
        let rows = repo
            .meta()
            .get_derived_many(REBASED_ORIGIN_KIND, &keys)
            .await?;
        for (key, v) in keys.iter().zip(rows) {
            let Some(v) = v else { continue };
            match <[u8; 32]>::try_from(v.as_ref()) {
                Ok(a) => out.push(ChangesetId(Hash(a))),
                Err(_) => {
                    bad.lock().unwrap_or_else(|e| e.into_inner()).insert(*key);
                }
            }
        }
    }
    Ok(out)
}

/// `first` (the originals of the copies in the scan windows) and their own
/// originals, level by level, up to `MAX_REBASE_CHAIN` links from a
/// windowed copy, as `land`'s walk goes. Level by level so each id is met
/// at its shortest distance, and a shared seen set so each is read once.
/// The sweep and the `gc --unreachable` report both call it, so they keep
/// the same set.
pub(crate) async fn chain_closure<T, F, Fut>(first: Vec<T>, mut origins: F) -> Result<Vec<T>>
where
    T: Copy + Eq + std::hash::Hash,
    F: FnMut(Vec<T>) -> Fut,
    Fut: std::future::Future<Output = Result<Vec<T>>>,
{
    let mut seen: HashSet<T> = HashSet::new();
    let mut level: Vec<T> = first.into_iter().filter(|o| seen.insert(*o)).collect();
    let mut out = level.clone();
    for _ in 1..crate::signatures::MAX_REBASE_CHAIN {
        if level.is_empty() {
            break;
        }
        let next: Vec<T> = origins(std::mem::take(&mut level))
            .await?
            .into_iter()
            .filter(|o| seen.insert(*o))
            .collect();
        out.extend(&next);
        level = next;
    }
    Ok(out)
}

/// Every [`CS_REACH`] row's closure is stored: each rowed changeset's
/// parents have rows. What a run killed anywhere must leave; for tests and
/// `verify`.
pub async fn check_reach_rows(repo: &Repo) -> Result<()> {
    let rows = all_rows(repo, CS_REACH).await?;
    let ids: Vec<ChangesetId> = rows
        .iter()
        .filter(|(k, v)| *k != reach_progress_key() && v.as_ref() == REACHED)
        .map(|(k, _)| ChangesetId(*k))
        .collect();
    let have: HashSet<ChangesetId> = ids.iter().copied().collect();
    for (id, ps) in ids.iter().zip(parents_of(repo, &ids).await?) {
        let ps =
            ps.ok_or_else(|| Error::Other(format!("{CS_REACH} row on {id}, which is not stored")))?;
        if let Some(p) = ps.iter().find(|p| !have.contains(p)) {
            return Err(Error::Other(format!(
                "{CS_REACH} row on {id} but not on its parent {p}"
            )));
        }
    }
    Ok(())
}

/// Reachability from scratch, in memory, by the definitions alone: the
/// oracle the incremental mark is checked against.
#[cfg(test)]
pub(crate) async fn unreachable_oracle(repo: &Repo, opts: &ReachOptions) -> Vec<ChangesetId> {
    let all = repo.meta().list_changesets(None, usize::MAX).await.unwrap();
    let mut parents: HashMap<ChangesetId, Vec<ChangesetId>> = HashMap::new();
    for (id, ps) in all.iter().zip(parents_of(repo, &all).await.unwrap()) {
        parents.insert(*id, ps.unwrap());
    }
    let mut roots: Vec<ChangesetId> = repo
        .meta()
        .list_refs()
        .await
        .unwrap()
        .into_values()
        .collect();
    for e in repo.meta().ref_log(None, None, usize::MAX).await.unwrap() {
        roots.extend(e.old);
        roots.extend(e.new);
    }
    // Scan windows, by a breadth-first walk from every head to
    // `LANDED_COPY_SCAN - 1` hops, one row read at a time; it reads no
    // generation, so it writes nothing to the store the sweep reads. The
    // chains follow the same rule as `window_originals`, 64 links from each
    // windowed copy: this checks the batching, the level walk and the
    // bound, not the rule itself.
    for head in repo.meta().list_refs().await.unwrap().into_values() {
        let mut depth = HashMap::from([(head, 0usize)]);
        let mut queue = std::collections::VecDeque::from([head]);
        while let Some(id) = queue.pop_front() {
            let mut at = id;
            for _ in 0..crate::signatures::MAX_REBASE_CHAIN {
                let Some(o) = repo.rebased_origin(at).await.unwrap() else {
                    break;
                };
                roots.push(o);
                at = o;
            }
            let d = depth[&id];
            if d + 1 >= crate::land::LANDED_COPY_SCAN {
                continue;
            }
            for p in parents.get(&id).into_iter().flatten() {
                if !depth.contains_key(p) {
                    depth.insert(*p, d + 1);
                    queue.push_back(*p);
                }
            }
        }
    }
    let at = repo.meta().changesets_stored_at(&all).await.unwrap();
    let cut = opts.now - opts.grace.as_secs() as i64;
    for (id, t) in all.iter().zip(at) {
        if t.unwrap() as i64 > cut {
            roots.push(*id);
        }
    }
    roots.extend(attested(repo, &all).await.unwrap());
    roots.extend(mirrored(repo, &all).await.unwrap());
    let mut kept = HashSet::new();
    let mut stack: Vec<ChangesetId> = roots
        .into_iter()
        .filter(|r| parents.contains_key(r))
        .collect();
    while let Some(id) = stack.pop() {
        if kept.insert(id) {
            stack.extend(parents[&id].iter().copied());
        }
    }
    let mut out: Vec<ChangesetId> = all.into_iter().filter(|id| !kept.contains(id)).collect();
    out.sort_unstable();
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::derived::{DerivedKind, Generation};
    use crate::tests::{commit, repo};
    use leep_core::memory::{MemoryBlobStore, MemoryMetaStore};
    use leep_core::{MetaStore, RefUpdateContext};
    use std::sync::Arc;

    fn later() -> ReachOptions {
        ReachOptions {
            now: leep_core::store::unix_now() + 30 * 86_400,
            grace: Duration::from_secs(7 * 86_400),
            full: false,
        }
    }

    #[tokio::test]
    async fn refs_log_and_transient_roots_keep_what_they_reach() {
        let meta = Arc::new(MemoryMetaStore::new());
        let r = Repo::new(Arc::new(MemoryBlobStore::new()), meta.clone());
        let base = commit(&r, &[], &[("f", Some("0"))], "base").await;
        r.meta()
            .cas_ref_logged("main", None, Some(base), &RefUpdateContext::new("cas"))
            .await
            .unwrap();
        let one = commit(&r, &[base], &[("a", Some("1"))], "one").await;
        let two = commit(&r, &[base], &[("b", Some("2"))], "two").await;
        r.land(one, "main").await.unwrap();
        r.land(two, "main").await.unwrap();
        // Abandoned work; a young snapshot; a deleted branch's tip.
        let wip = commit(&r, &[base], &[("w", Some("1"))], "wip").await;
        let young = commit(&r, &[wip], &[("y", Some("1"))], "young").await;
        let gone = commit(&r, &[base], &[("g", Some("1"))], "gone").await;
        r.meta().cas_ref("tmp", None, Some(gone)).await.unwrap();
        r.meta().cas_ref("tmp", Some(gone), None).await.unwrap();
        let mirrored = commit(&r, &[base], &[("m", Some("1"))], "mirrored").await;
        r.meta()
            .put_derived(LEEP_TO_GIT, &mirrored.0, Bytes::from_static(&[9; 20]))
            .await
            .unwrap();
        let o = later();
        meta.set_stored_at(&young, o.now as u64);

        let first = mark(&r, &o).await.unwrap();
        check_reach_rows(&r).await.unwrap();
        // `wip` is kept by its young child; `two` by its copy's window;
        // `gone` by its log entries.
        assert!(first.unreachable.is_empty(), "{:?}", first.unreachable);
        assert_eq!(first.unreachable, unreachable_oracle(&r, &o).await);
        // Once `young` ages, `wip` and `young` go; nothing else does.
        meta.set_stored_at(&young, 0);
        let second = mark(&r, &o).await.unwrap();
        let mut want = vec![wip, young];
        want.sort_unstable();
        assert_eq!(second.unreachable, want);
        assert_eq!(second.unreachable, unreachable_oracle(&r, &o).await);
        assert_eq!(second.rows_written, 0, "nothing new to row");
        assert_eq!(second.log_entries, 0, "no new log entries");
        // `full` agrees, and rewrites every row.
        let full = mark(
            &r,
            &ReachOptions {
                full: true,
                ..o.clone()
            },
        )
        .await
        .unwrap();
        assert_eq!(full.unreachable, second.unreachable);
        assert_eq!(full.rows_written, first.rows_written);
        // A land of the abandoned work makes it reachable for good.
        r.land(young, "main").await.unwrap();
        let third = mark(&r, &o).await.unwrap();
        assert!(third.unreachable.is_empty(), "{:?}", third.unreachable);
        assert!(third.rows_written > 0);
        check_reach_rows(&r).await.unwrap();
    }

    /// A copy in a head's scan window keeps its whole chain of originals,
    /// so a chain of three copies stays walkable after the sweep.
    #[tokio::test]
    async fn a_chain_of_three_copies_stays_walkable() {
        use leep_core::api::RebaseResponse;
        let meta = Arc::new(MemoryMetaStore::new());
        let r = Repo::new(Arc::new(MemoryBlobStore::new()), meta.clone());
        let base = commit(&r, &[], &[("f", Some("0"))], "base").await;
        let o = commit(&r, &[base], &[("o", Some("1"))], "o").await;
        let mut at = o;
        let mut chain = vec![o];
        for i in 0..3 {
            let onto = commit(&r, &[base], &[(&format!("x{i}"), Some("1"))], "x").await;
            let RebaseResponse::Rebased { id } = r.rebase(at, onto).await.unwrap() else {
                panic!("rebase conflicted");
            };
            chain.push(id);
            at = id;
        }
        r.meta().cas_ref("main", None, Some(at)).await.unwrap();
        // The control: unreferenced and past grace, so the run must list it.
        let lone = commit(&r, &[base], &[("lone", Some("1"))], "lone").await;
        let o_ = later();
        let run = mark(&r, &o_).await.unwrap();
        // Each middle copy and `o` are reachable only through the rows.
        for id in &chain {
            assert!(
                !run.unreachable.contains(id),
                "{id} swept: {:?}",
                run.unreachable
            );
        }
        assert_eq!(run.unreachable, unreachable_oracle(&r, &o_).await);
        let report = crate::gc_unreachable::report(
            &r,
            &crate::gc_unreachable::UnreachableOptions {
                now: o_.now,
                grace: o_.grace,
                ref_log_retention: Duration::from_secs(u64::MAX / 4),
                exact_trees: false,
            },
        )
        .await
        .unwrap();
        assert_eq!(report.window_originals, 3);
        assert_eq!(report.log_kept.unreachable, 1);
        assert_eq!(run.unreachable, vec![lone]);
        assert_eq!(run.bad_origin_rows, 0);
    }

    /// `n` copies in a row of `o`, each onto its own commit off `base`:
    /// returns the repo, `base` and the chain, `o` first and the last copy
    /// last. Only the rows link them.
    async fn copy_chain(n: usize) -> (Repo, ChangesetId, Vec<ChangesetId>) {
        use leep_core::api::RebaseResponse;
        let r = Repo::new(
            Arc::new(MemoryBlobStore::new()),
            Arc::new(MemoryMetaStore::new()),
        );
        let base = commit(&r, &[], &[("f", Some("0"))], "base").await;
        let o = commit(&r, &[base], &[("o", Some("1"))], "o").await;
        let mut chain = vec![o];
        for i in 0..n {
            let onto = commit(&r, &[base], &[(&format!("x{i}"), Some("1"))], "x").await;
            let RebaseResponse::Rebased { id } = r.rebase(chain[i], onto).await.unwrap() else {
                panic!("rebase conflicted");
            };
            chain.push(id);
        }
        (r, base, chain)
    }

    /// A link that does not decode ends what its chain keeps, and the mark
    /// counts it. The damage is two links behind the window's original, so
    /// the links before it are kept only by following the chain.
    #[tokio::test]
    async fn a_damaged_link_ends_the_chain_and_is_counted() {
        let (r, _, chain) = copy_chain(5).await;
        r.meta()
            .cas_ref("main", None, Some(chain[5]))
            .await
            .unwrap();
        // Links: chain[5] -> 4 (the window's original) -> 3 -> 2 -> bad.
        r.meta()
            .put_derived(REBASED_ORIGIN_KIND, &chain[2].0, Bytes::from_static(b"bad"))
            .await
            .unwrap();
        let o = later();
        let run = mark(&r, &o).await.unwrap();
        assert_eq!(run.bad_origin_rows, 1);
        for kept in &chain[2..] {
            assert!(!run.unreachable.contains(kept), "{kept} swept");
        }
        // `o` and the first copy go, with that copy's own parent.
        assert!(run.unreachable.contains(&chain[0]) && run.unreachable.contains(&chain[1]));
        assert_eq!(run.unreachable.len(), 3, "{:?}", run.unreachable);
    }

    /// A bad row in the windows of two heads is one bad row, in the mark and
    /// in the report.
    #[tokio::test]
    async fn a_bad_row_in_two_windows_counts_once() {
        let (r, base, chain) = copy_chain(1).await;
        r.meta()
            .cas_ref("main", None, Some(chain[1]))
            .await
            .unwrap();
        let child = commit(&r, &[chain[1]], &[("c", Some("1"))], "child").await;
        r.meta().cas_ref("dev", None, Some(child)).await.unwrap();
        r.meta()
            .put_derived(REBASED_ORIGIN_KIND, &chain[1].0, Bytes::from_static(b"bad"))
            .await
            .unwrap();
        // An unmarked changeset, so the windows are read.
        let _lone = commit(&r, &[base], &[("lone", Some("1"))], "lone").await;
        let o = later();
        let run = mark(&r, &o).await.unwrap();
        assert_eq!(run.bad_origin_rows, 1);
        let report = crate::gc_unreachable::report(
            &r,
            &crate::gc_unreachable::UnreachableOptions {
                now: o.now,
                grace: o.grace,
                ref_log_retention: Duration::from_secs(u64::MAX / 4),
                exact_trees: false,
            },
        )
        .await
        .unwrap();
        assert_eq!(report.bad_origin_rows, 1);
    }

    /// The chain is kept for exactly `MAX_REBASE_CHAIN` links from the
    /// head's copy: link 64 is kept, link 65 is not.
    #[tokio::test]
    async fn the_chain_is_kept_for_exactly_its_bound() {
        let max = crate::signatures::MAX_REBASE_CHAIN;
        assert_eq!(max, 64);
        let (r, _, chain) = copy_chain(max + 1).await;
        let head = chain[max + 1];
        r.meta().cas_ref("main", None, Some(head)).await.unwrap();
        let o = later();
        let run = mark(&r, &o).await.unwrap();
        // Link k from the head is chain[max + 1 - k].
        assert!(!run.unreachable.contains(&chain[1]), "link 64 swept");
        assert_eq!(run.unreachable, vec![chain[0]], "link 65 kept");
        assert_eq!(run.unreachable, unreachable_oracle(&r, &o).await);
    }

    /// Rows that name each other in a cycle end the walk; both stay.
    #[tokio::test]
    async fn a_cycle_of_origin_rows_ends() {
        let meta = Arc::new(MemoryMetaStore::new());
        let r = Repo::new(Arc::new(MemoryBlobStore::new()), meta.clone());
        let base = commit(&r, &[], &[("f", Some("0"))], "base").await;
        let a = commit(&r, &[base], &[("a", Some("1"))], "a").await;
        let b = commit(&r, &[base], &[("b", Some("1"))], "b").await;
        let head = commit(&r, &[base], &[("h", Some("1"))], "h").await;
        r.meta().cas_ref("main", None, Some(head)).await.unwrap();
        for (copy, orig) in [(head, a), (a, b), (b, a)] {
            r.meta()
                .put_derived(
                    REBASED_ORIGIN_KIND,
                    &copy.0,
                    Bytes::copy_from_slice(&orig.0 .0),
                )
                .await
                .unwrap();
        }
        let lone = commit(&r, &[base], &[("lone", Some("1"))], "lone").await;
        let o = later();
        let run = mark(&r, &o).await.unwrap();
        assert_eq!(run.unreachable, vec![lone]);
        assert_eq!(run.unreachable, unreachable_oracle(&r, &o).await);
    }

    /// A history on `main` whose last land was rebased, so its original is
    /// kept only by the scan window (root 3); returns the repo, the
    /// base, the original and the head (its copy).
    async fn copied_history(
        meta: &Arc<MemoryMetaStore>,
    ) -> (Repo, ChangesetId, ChangesetId, ChangesetId) {
        let r = Repo::new(Arc::new(MemoryBlobStore::new()), meta.clone());
        let base = commit(&r, &[], &[("f", Some("0"))], "base").await;
        r.meta()
            .cas_ref_logged("main", None, Some(base), &RefUpdateContext::new("cas"))
            .await
            .unwrap();
        let mut head = base;
        for i in 0..5 {
            head = commit(&r, &[head], &[("g", Some(&format!("{i}")))], "on").await;
            r.land(head, "main").await.unwrap();
        }
        let o = commit(&r, &[base], &[("o", Some("1"))], "o").await;
        r.land(o, "main").await.unwrap();
        let head = r.meta().get_ref("main").await.unwrap().unwrap();
        assert_eq!(r.rebased_origin(head).await.unwrap(), Some(o));
        (r, base, o, head)
    }

    /// Every row of the history kinds, by kind: what a sweep must not
    /// change.
    async fn history_rows(meta: &MemoryMetaStore) -> Vec<(&'static str, Vec<Hash>)> {
        let mut out = Vec::new();
        for kind in [
            Generation::NAME,
            crate::derived::Skiplist::NAME,
            crate::derived::RootTree::NAME,
            crate::derived::LastMerge::NAME,
            crate::derived::LogFilterIndex::NAME,
            crate::derived::HistoryTree::NAME,
        ] {
            let mut keys = meta
                .list_derived_keys(kind, None, usize::MAX)
                .await
                .unwrap();
            keys.sort_unstable();
            out.push((kind, keys));
        }
        out
    }

    /// Generation rows gone (retired and lost, say): the mark reads none,
    /// writes no row of any history kind, and keeps the window's original.
    #[tokio::test]
    async fn the_mark_derives_no_generation_row() {
        let meta = Arc::new(MemoryMetaStore::new());
        let (r, _, o, _) = copied_history(&meta).await;
        let keys = meta
            .list_derived_keys(Generation::NAME, None, usize::MAX)
            .await
            .unwrap();
        meta.delete_derived_keys(&[Generation::NAME], &keys)
            .await
            .unwrap();
        let before = history_rows(&meta).await;
        // A fresh handle: nothing cached from the lands.
        let r2 = Repo::new(r.blobs().clone(), meta.clone());
        let run = mark(&r2, &later()).await.unwrap();
        assert_eq!(history_rows(&meta).await, before);
        assert!(!run.unreachable.contains(&o), "{:?}", run.unreachable);
    }

    /// Generation rows that read wrong (as through damaged reads, here
    /// stored so): a head too high and an interior changeset too low. The
    /// window goes by hops, so the original behind them is still kept.
    #[tokio::test]
    async fn wrong_generations_do_not_narrow_the_window() {
        let meta = Arc::new(MemoryMetaStore::new());
        let (r, _, o, copy) = copied_history(&meta).await;
        let mut on = vec![copy];
        for i in 0..2 {
            let next = commit(&r, &[on[i]], &[("h", Some(&format!("{i}")))], "on").await;
            r.land(next, "main").await.unwrap();
            on.push(next);
        }
        let (low, head) = (on[1], on[2]);
        for (id, g) in [(head, 5000u64), (low, 1)] {
            meta.put_derived(
                Generation::NAME,
                &id.0,
                Bytes::copy_from_slice(&g.to_be_bytes()),
            )
            .await
            .unwrap();
        }
        let before = history_rows(&meta).await;
        let r2 = Repo::new(r.blobs().clone(), meta.clone());
        let run = mark(&r2, &later()).await.unwrap();
        assert!(!run.unreachable.contains(&o), "{:?}", run.unreachable);
        assert_eq!(history_rows(&meta).await, before);
    }

    /// After a Retire pass (history rows sealed into segments and deleted),
    /// a fault-free sweep writes no row of any history kind.
    #[tokio::test]
    async fn a_sweep_after_a_retire_pass_writes_no_history_row() {
        use crate::derived_segments::{compact_pass, CompactOptions, CompactState, Features, Mode};
        let meta = Arc::new(MemoryMetaStore::new());
        let (r, base, o, _) = copied_history(&meta).await;
        // Abandoned work for the sweep to take.
        let wip = commit(&r, &[base], &[("w", Some("1"))], "wip").await;
        let recorded = Arc::new(std::sync::Mutex::new(HashSet::<&'static str>::new()));
        let (rec, probe) = (recorded.clone(), recorded.clone());
        let features = Features {
            record: Arc::new(move |name| {
                rec.lock().unwrap().insert(name);
                Box::pin(async { Ok(()) })
            }),
            recorded: Arc::new(move |name| {
                let has = probe.lock().unwrap().contains(name);
                Box::pin(async move { Ok(has) })
            }),
        };
        let opts = CompactOptions {
            idle_rows: 1,
            ..CompactOptions::small(Mode::Retire)
        };
        let gens_before = meta.count_derived(Generation::NAME).await.unwrap();
        let mut st = CompactState::default();
        for _ in 0..20 {
            compact_pass(&r, &opts, &mut st, Some(&features))
                .await
                .unwrap();
        }
        let gens_after = meta.count_derived(Generation::NAME).await.unwrap();
        assert!(
            gens_after < gens_before,
            "{gens_after} of {gens_before}: nothing retired"
        );
        let before = history_rows(&meta).await;
        let r2 = Repo::new(r.blobs().clone(), meta.clone());
        let o_ = crate::changeset_sweep::SweepOptions::default();
        let t = later().now;
        crate::changeset_sweep::condemn(&r2, &o_, &crate::fault_tests::TestClock::at(t))
            .await
            .unwrap();
        let fence = o_.fence.as_secs() as i64 + 1;
        crate::changeset_sweep::collect(&r2, &o_, &crate::fault_tests::TestClock::at(t + fence))
            .await
            .unwrap();
        assert!(
            r2.meta().get_changeset(&wip).await.unwrap().is_none(),
            "wip not swept"
        );
        assert!(
            r2.meta().get_changeset(&o).await.unwrap().is_some(),
            "the original was swept"
        );
        // Only the swept changeset's own rows may go.
        let after = history_rows(&meta).await;
        for ((kind, b), (_, a)) in before.iter().zip(&after) {
            let gone: Vec<&Hash> = b.iter().filter(|k| !a.contains(k)).collect();
            let new: Vec<&Hash> = a.iter().filter(|k| !b.contains(k)).collect();
            assert!(new.is_empty(), "the sweep wrote {kind} rows: {new:?}");
            assert!(
                gone.iter().all(|k| **k == wip.0),
                "{kind} rows went: {gone:?}"
            );
        }
    }

    #[tokio::test]
    async fn a_check_result_is_a_root() {
        let meta = Arc::new(MemoryMetaStore::new());
        let r = Repo::new(Arc::new(MemoryBlobStore::new()), meta.clone());
        let base = commit(&r, &[], &[("f", Some("0"))], "base").await;
        r.meta().cas_ref("main", None, Some(base)).await.unwrap();
        let checked = commit(&r, &[base], &[("c", Some("1"))], "checked").await;
        let child = commit(&r, &[checked], &[("d", Some("1"))], "child").await;
        let plain = commit(&r, &[base], &[("p", Some("1"))], "plain").await;
        r.put_check(
            checked,
            &leep_core::check::Check {
                check: "test".into(),
                outcome: leep_core::check::Outcome::Fail,
                by: "ci".into(),
                url: String::new(),
                summary: String::new(),
                timestamp: 1,
            },
        )
        .await
        .unwrap();
        let o = later();
        let run = mark(&r, &o).await.unwrap();
        // The attested changeset (ADR 0059 root 4) stays with its check;
        // its unattested child and an unattested sibling do not.
        let mut want = vec![child, plain];
        want.sort_unstable();
        assert_eq!(run.unreachable, want);
        assert_eq!(run.unreachable, unreachable_oracle(&r, &o).await);
        let report = crate::gc_unreachable::report(
            &r,
            &crate::gc_unreachable::UnreachableOptions {
                now: o.now,
                grace: o.grace,
                ref_log_retention: Duration::from_secs(u64::MAX / 4),
                exact_trees: false,
            },
        )
        .await
        .unwrap();
        assert_eq!(report.attested, 1);
    }

    #[tokio::test]
    async fn a_missing_ancestor_gets_no_rows_and_holds_the_progress() {
        let meta = Arc::new(MemoryMetaStore::new());
        let r = Repo::new(Arc::new(MemoryBlobStore::new()), meta.clone());
        let a = commit(&r, &[], &[("f", Some("0"))], "a").await;
        let b = commit(&r, &[a], &[("f", Some("1"))], "b").await;
        r.meta().cas_ref("main", None, Some(b)).await.unwrap();
        assert!(meta.remove_changeset(&a));
        let run = mark(&r, &later()).await.unwrap();
        assert_eq!(run.missing, 1);
        assert_eq!(run.rows_written, 0);
        assert!(run.unreachable.is_empty(), "`b` is walked, so kept");
        let again = mark(&r, &later()).await.unwrap();
        assert_eq!(again.log_entries, 1, "the progress did not move");
        check_reach_rows(&r).await.unwrap();
    }

    #[tokio::test]
    async fn rows_are_never_written_without_their_parents() {
        let r = repo();
        let a = commit(&r, &[], &[("f", Some("0"))], "a").await;
        let b = commit(&r, &[a], &[("f", Some("1"))], "b").await;
        r.meta()
            .put_derived(CS_REACH, &b.0, Bytes::from_static(REACHED))
            .await
            .unwrap();
        assert!(check_reach_rows(&r).await.is_err());
    }

    /// A ref move's rescue window ([`Repo::scan_window`]) and the mark's
    /// (`window_originals`) follow one rule, by parent hops: on random
    /// histories deeper than `LANDED_COPY_SCAN`, with side branches merged
    /// in, the chains the move rescues are those the mark keeps.
    #[tokio::test]
    async fn a_ref_moves_window_is_the_marks() {
        for seed in 1..=6u64 {
            let mut x = seed.wrapping_mul(0x9e37_79b9_7f4a_7c15) | 1;
            let mut below = |n: usize| {
                x ^= x << 13;
                x ^= x >> 7;
                x ^= x << 17;
                (x % n as u64) as usize
            };
            let r = repo();
            let mut made = 0u32;
            let mut add = |r: Repo, parents: Vec<ChangesetId>| {
                made += 1;
                let message = format!("{seed} {made}");
                async move {
                    r.create_changeset(leep_core::Changeset {
                        parents,
                        author: "t".into(),
                        timestamp: 1_700_000_000,
                        message,
                        changes: Default::default(),
                        extra: Default::default(),
                    })
                    .await
                    .unwrap()
                }
            };
            let mut ids = vec![add(r.clone(), vec![]).await];
            let mut tip = ids[0];
            let mut rows = Vec::new();
            for _ in 0..1_600 {
                let new = if below(15) == 0 {
                    let mut side = ids[ids.len() - 1 - below(ids.len().min(60))];
                    for _ in 0..5 + below(35) {
                        side = add(r.clone(), vec![side]).await;
                        ids.push(side);
                    }
                    add(r.clone(), vec![tip, side]).await
                } else {
                    add(r.clone(), vec![tip]).await
                };
                ids.push(new);
                tip = new;
                // A copy of a changeset outside the history, now and then
                // a copy of a copy, or of one in the history.
                if below(8) == 0 {
                    let from = ids[below(ids.len())];
                    let to = add(r.clone(), vec![]).await;
                    rows.push((from, to));
                    if below(3) == 0 {
                        let further = if below(2) == 0 {
                            add(r.clone(), vec![]).await
                        } else {
                            ids[below(ids.len())]
                        };
                        rows.push((to, further));
                    }
                }
            }
            for (from, to) in rows {
                r.meta()
                    .put_derived(
                        REBASED_ORIGIN_KIND,
                        &from.0,
                        Bytes::copy_from_slice(&to.0 .0),
                    )
                    .await
                    .unwrap();
            }
            r.meta().cas_ref("main", None, Some(tip)).await.unwrap();
            let (kept, bad) = window_originals(&r).await.unwrap();
            assert_eq!(bad, 0);
            let window = r.scan_window(tip).await.unwrap();
            let in_window: HashSet<ChangesetId> = window.iter().copied().collect();
            let rescued: HashSet<ChangesetId> = r
                .rebase_chains(&window)
                .await
                .unwrap()
                .into_iter()
                .collect();
            let kept: HashSet<ChangesetId> = kept
                .into_iter()
                .filter(|o| !in_window.contains(o))
                .collect();
            assert!(!kept.is_empty(), "seed {seed}");
            assert!(
                window.len() < ids.len(),
                "seed {seed}: the window is not all"
            );
            assert!(
                window.len() > crate::land::LANDED_COPY_SCAN,
                "seed {seed}: a window of {} does not go past the old count",
                window.len()
            );
            assert_eq!(rescued, kept, "seed {seed}");
        }
    }
}
