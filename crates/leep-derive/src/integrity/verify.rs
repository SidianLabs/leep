//! `verify`: read-only checks of a whole store (ADR 0025).
//!
//! One walk over history, oldest changeset first, checks everything a
//! changeset owns: that it reads back as stored, that its tree nodes and the
//! blobs they name exist and match their addresses, and that each derived row
//! it owns equals a recomputation from its inputs. Rows keyed by content are
//! scanned afterwards, then attestations, bookkeeping, blame and the ref log.
//! Nothing is written: recomputation runs against in-memory shadows of the
//! stores (see `shadow`).

use std::collections::{BTreeMap, HashMap, HashSet};
use std::sync::Arc;
use std::time::{Duration, Instant};

use async_trait::async_trait;
use bytes::Bytes;
use futures_util::{stream, StreamExt};
use leep_core::changeset::EXTRA_REBASED_FROM;
use leep_core::check::{Check, CHECK_KIND};
use leep_core::review::{
    check_comment, check_source, delegated_ancestors_key, delegated_reviewer_key, review_key,
    DelegatedAncestors, DelegatedReviewer, Review, ReviewSource, DELEGATED_ANCESTORS_KIND,
    DELEGATED_REVIEWER_KIND, REVIEW_KIND, REVIEW_SOURCE_KIND,
};
use leep_core::review_index::{
    complete_key, review_hash, Complete, ReviewRef, REVIEW_INDEX_COMPLETE_KIND, REVIEW_INDEX_KIND,
};
use leep_core::review_request::{CreatedBy, CREATED_BY_KIND};
use leep_core::signature::{key_id as signature_key_id, Signature, SIGNATURE_KIND};
use leep_core::squash_of::{
    changeset_look, squash_held_complete_key, SquashHeld, SquashLooks, SquashOf, MAX_SQUASH_HOLDS,
    SQUASH_HELD_COMPLETE_KIND, SQUASH_HELD_KIND, SQUASH_LOOKS_KIND, SQUASH_OF_KIND,
};
use leep_core::store::WriteGuard;
use leep_core::{
    BlobStore, Changeset, ChangesetId, Error, FileChange, Hash, MetaStore, RepoPath, Result,
    TreeEntry, TreeNode,
};
use serde::Serialize;

use super::kinds::{self, KindClass, BLAME_KIND};
use super::problems::{damage_of, recoverable, Damage, Problem, ProblemLog, Progress, Ticker};
use super::rows::{describe, expected_blob_row, recompute, RowScan, PAGE};
use super::shadow::{ShadowBlobs, ShadowMeta};
use super::tree_rows::OrderedTreeRows;
use super::walk::{HistoryWalk, Unreadable, Visitor};
use crate::blame::{cache_key, CachedBlame};
use crate::derived::history_pack::{
    checksum_holds, decode_part, decode_root, part_identity, part_key, same_part, Part, RawNode,
};
use crate::derived::{DerivedKind, HistoryTree, LogFilterIndex, NodeRef, StoredHistoryNode};
use crate::gc;
use crate::git_map::{self, GIT_BLOB_KIND, GIT_OID_KIND, GIT_STYLE_KIND, GIT_TREE_KIND};
use crate::path_history::{bad_chunk, chunk_fits, load_history_row, part_row, resolve_raw_row};
use crate::repo::SizedCache;
use crate::search::index::{same_keyframe, TreeRowMemo};
use crate::search::{
    BLOB_KEYFRAME_KIND as BLOB_KEYFRAMES, BLOB_KIND as BLOB_TRIGRAMS,
    KEYFRAME_KIND as TREE_KEYFRAMES, RETIRED_BLOB_KIND, TREE_KIND as TREE_TRIGRAMS,
};
use crate::signatures::{storage_key as signature_storage_key, REBASED_ORIGIN_KIND};
use crate::Repo;

/// Blobs read at once while checking them.
const BLOB_CONCURRENCY: usize = 8;
/// Blob references gathered before they are checked together.
const BLOB_BATCH: usize = 256;

/// Checks one signature: `Err` says why it is not valid. Supplied by the
/// caller because the cryptography lives outside this crate.
pub type SignatureCheck =
    Arc<dyn Fn(&Signature, &ChangesetId) -> std::result::Result<(), String> + Send + Sync>;

#[derive(Clone)]
pub struct VerifyOptions {
    /// Refs whose history is checked; empty means every ref.
    pub refs: Vec<String>,
    /// Check every stored changeset (not only those reachable from the refs)
    /// and recompute every derived row, instead of a sample.
    pub full: bool,
    /// Re-hash the bytes of every reachable blob, not just check it exists.
    pub rehash: bool,
    /// Derived kinds to check. Kinds they depend on are checked too.
    pub derived: Vec<&'static str>,
    /// Rows per kind recomputed when not `full`, and changesets for the
    /// per-changeset kinds: about this many, chosen by hash, plus the ref
    /// tips and root changesets.
    pub sample: usize,
    /// Problems kept in the report; the rest are only counted.
    pub max_problems: usize,
    /// Verifies stored signatures cryptographically (`full` only). Without
    /// it signature rows are checked for structure.
    pub signature_check: Option<SignatureCheck>,
    /// How many blame rows are recomputed. Every row's lines are checked
    /// against its file and its credits read; a recomputation that differs
    /// only adds a note (blame diffs are time-limited), and costs a walk of
    /// the file's history, about 3 s a row at 13 thousand changesets.
    pub blame_recompute: BlameRecompute,
    /// Where in the rows the recomputation starts; by default a value of
    /// the clock, reported, so runs cover different rows and one can be
    /// repeated.
    pub blame_offset: Option<u64>,
}

/// How many blame rows [`verify`] recomputes.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum BlameRecompute {
    /// As many as this time allows, at least one.
    Budget(Duration),
    /// Every row.
    All,
}

/// History parts as the store holds them, each kept for the nodes that need
/// it: a changeset's new nodes and the keyframes of their patches lie in the
/// parts of many others, and each part was read and decoded again for most
/// of them when only 64 were kept.
///
/// Only a part whose checksum holds and whose nodes all decode is kept: one
/// that is damaged or missing is read again by every node in it, and
/// reported for each.
#[derive(Default)]
pub(crate) struct HistoryParts(SizedCache<Part, HISTORY_PARTS_BYTES>);

impl HistoryParts {
    /// [`load_history_row`], through the parts kept.
    pub(crate) async fn row(&self, meta: &dyn MetaStore, r: NodeRef) -> Result<RawNode> {
        if r == NodeRef::EMPTY {
            return Ok(load_history_row(meta, r).await?.0);
        }
        let missing = || Error::Storage(format!("history node {r} missing"));
        let (kind, key) = part_row(r.cs, r.part);
        let part = match self.0.get(&key) {
            Some(part) => part,
            None => {
                let bytes = meta.get_derived(kind, &key).await?.ok_or_else(missing)?;
                let part = Arc::new(Self::read(&bytes, r.cs, r.part)?);
                self.0.insert_if_fits(key, part.clone());
                part
            }
        };
        part.node(r.idx).ok_or_else(missing)?
    }

    /// `stored` is the first part of `id`'s pack, read from the store after
    /// the parts kept: it takes the place of the one kept. If that was
    /// another, or `stored` is damaged, the pack was written again since
    /// (a server beside this process, or a repair), and its other parts may
    /// have been too, so nothing kept is used any more.
    ///
    /// That is noticed only here, once a changeset: a row written after its
    /// changeset's own check is not, and what was kept of it answers for it
    /// until it makes room. The next verify reads the row as it is then.
    pub(crate) fn read_again(&mut self, id: ChangesetId, stored: &[u8]) {
        let key = part_row(id, 0).1;
        let kept = self.0.get(&key);
        let part = Self::read(stored, id, 0).ok();
        if kept.is_some() && kept.as_deref() != part.as_ref() {
            self.0 = SizedCache::default();
        }
        if let Some(part) = part {
            self.0.insert_if_fits(key, Arc::new(part));
        }
    }

    /// Keep `part`, read by its `key`, if there is one, in place of the one
    /// kept under it.
    fn put(&self, key: Hash, part: Option<Part>) {
        self.0.remove(&key);
        if let Some(part) = part {
            self.0.insert_if_fits(key, Arc::new(part));
        }
    }

    /// The part, if all of it is sound.
    fn read(bytes: &[u8], cs: ChangesetId, part: u32) -> Result<Part> {
        let part = Part::read(bytes, cs, part)?;
        part.nodes()?;
        Ok(part)
    }

    #[cfg(test)]
    pub(crate) fn held_bytes(&self) -> usize {
        self.0.held_bytes()
    }
}

/// Changesets checked together, their stored rows read in one round trip
/// per kind.
pub(crate) const VISIT_WINDOW: usize = 64;

/// Bytes of history parts [`HistoryParts`] keeps, as they lie on the heap
/// ([`crate::cache_cost`]).
const HISTORY_PARTS_BYTES: usize = 64 << 20;

/// The default time for recomputing blame rows.
pub const BLAME_RECOMPUTE_BUDGET: Duration = Duration::from_secs(30);

impl Default for VerifyOptions {
    fn default() -> Self {
        VerifyOptions {
            refs: Vec::new(),
            full: false,
            rehash: false,
            derived: kinds::kinds().iter().map(|k| k.name).collect(),
            sample: 256,
            max_problems: 1000,
            signature_check: None,
            blame_recompute: BlameRecompute::Budget(BLAME_RECOMPUTE_BUDGET),
            blame_offset: None,
        }
    }
}

/// What was looked at.
#[derive(Debug, Default, Serialize)]
pub struct Stats {
    pub refs: u64,
    pub changesets_reachable: u64,
    /// Changesets no ref reaches, checked only by `--full`.
    pub changesets_other: u64,
    pub tree_nodes: u64,
    /// Of `tree_nodes`, those of trees created without their nodes (ADR
    /// 0069): not stored, derived from the first parent's tree and checked
    /// against the `root_tree` rows on the way.
    pub lazy_tree_nodes: u64,
    /// Tree derivations the check made for them, and cache entries scanned
    /// for a node whose origin the caches had lost: what a verify of a
    /// long lazy history costs.
    pub lazy_derivations: u64,
    pub lazy_climb_scanned: u64,
    /// Tree nodes read to recompute tree filter rows, and times the row
    /// memo was emptied: what `--full` costs on a long history.
    pub tree_row_frames: u64,
    pub tree_row_memo_clears: u64,
    /// Roots whose tree filter rows could not be recomputed in history
    /// order (a node below is gone or damaged), so their rows were left to
    /// the key-order scan: what explains fewer rows `in_history_order`.
    pub tree_roots_left_to_key_order: u64,
    pub blobs_checked: u64,
    pub blobs_rehashed: u64,
    pub bytes_rehashed: u64,
    pub reflog_entries: u64,
    pub reflog_refs_without_entries: u64,
    /// Wall time per phase, in the order the progress lines name them.
    pub phase_millis: BTreeMap<&'static str, u64>,
    /// Blame rows recomputed, of those whose lines and credits checked
    /// out, starting at `blame_offset` (modulo their number).
    pub blame_rows_recomputed: u64,
    pub blame_rows_to_recompute: u64,
    pub blame_offset: u64,
    /// Rows chosen for recomputation that were gone when their turn came
    /// (dropped by a repair or gc meanwhile): not counted as recomputed.
    pub blame_rows_vanished: u64,
    /// Under `--full`, blame rows whose key is no ref tip's key for the path
    /// they name, so they were not checked: rows of changesets no ref points
    /// at any more (blames of earlier tips), and tip rows whose path field
    /// is damaged. A blame row missing for a tip's file is not counted under
    /// `--full`: rows derive on demand, so a missing one costs a blame its
    /// recomputation, never a wrong answer.
    pub blame_rows_of_no_tip: u64,
}

/// What was found for one derived kind.
#[derive(Debug, Default, Clone, Serialize)]
pub struct KindStats {
    /// Rows compared with a recomputation.
    pub checked: u64,
    /// Changesets in the checked set that have no row. Not a problem: rows
    /// derive on demand.
    pub missing: u64,
    pub mismatched: u64,
    /// Rows that could not be recomputed because an input is damaged.
    pub unverifiable: u64,
    /// Rows whose subject is gone or could not be checked (a collected blob,
    /// a changeset with an unreadable parent), or that say nothing about it
    /// any more (a review index row about an earlier verdict).
    pub skipped: u64,
    /// Directory filter rows that are patches on a keyframe no longer
    /// stored (ADR 0109): counted in `mismatched` too when the tree is in
    /// the search window, else left alone (readers take them as no filter).
    pub stale_patches: u64,
    /// Tree filter rows compared in history order, root by root, before
    /// the key-order scan.
    pub in_history_order: u64,
    /// Wall time spent checking this kind's rows, to tell which kind a
    /// slow verify spends it on.
    pub millis: u64,
    /// Of `skipped`, rows keyed by a tree whose node could not be read with
    /// no changeset to derive it under (ADR 0069 section 5): a rise means
    /// verify checked fewer rows.
    pub unreachable: u64,
}

#[derive(Debug, Serialize)]
pub struct VerifyReport {
    pub mode: &'static str,
    pub refs: Vec<String>,
    pub stats: Stats,
    pub derived: BTreeMap<String, KindStats>,
    pub problems: Vec<Problem>,
    pub problems_total: u64,
    pub notes: Vec<String>,
    pub elapsed_secs: f64,
}

impl VerifyReport {
    pub fn ok(&self) -> bool {
        self.problems_total == 0
    }
}

struct BlobRef {
    hash: Hash,
    size: u64,
    changeset: ChangesetId,
    path: String,
}

enum BlobCheck {
    Fine {
        rehashed: Option<u64>,
    },
    Bad(Problem),
    /// The store could not decode the blob's bytes.
    Unreadable(Hash, Problem),
}

async fn check_blob(
    blobs: &dyn leep_core::BlobStore,
    b: BlobRef,
    rehash: bool,
) -> Result<BlobCheck> {
    let missing = |b: &BlobRef| {
        BlobCheck::Bad(
            Problem::new(
                "blob",
                "missing_blob",
                format!(
                    "blob {} is missing; changeset {} has it at {}",
                    b.hash, b.changeset, b.path
                ),
            )
            .key(&b.hash)
            .changeset(b.changeset)
            .path(b.path.clone()),
        )
    };
    if !rehash {
        return Ok(if blobs.contains(&b.hash).await? {
            BlobCheck::Fine { rehashed: None }
        } else {
            missing(&b)
        });
    }
    let data = match blobs.get(&b.hash).await {
        Ok(Some(data)) => data,
        Ok(None) => return Ok(missing(&b)),
        Err(e) => {
            return match damage_of(&e) {
                Some(Damage::Missing) => Ok(missing(&b)),
                Some(Damage::Corrupt) => Ok(BlobCheck::Unreadable(
                    b.hash,
                    Problem::new(
                        "blob",
                        "corrupt_blob",
                        format!(
                            "blob {} cannot be read: {e}; changeset {} has it at {}",
                            b.hash, b.changeset, b.path
                        ),
                    )
                    .key(&b.hash)
                    .changeset(b.changeset)
                    .path(b.path),
                )),
                None => Err(e),
            };
        }
    };
    let len = data.len() as u64;
    let actual = Hash::of_blob(&data);
    if actual != b.hash {
        return Ok(BlobCheck::Bad(
            Problem::new(
                "blob",
                "corrupt_blob",
                format!(
                    "blob {} holds bytes that hash to {actual}; changeset {} has it at {}",
                    b.hash, b.changeset, b.path
                ),
            )
            .key(&b.hash)
            .changeset(b.changeset)
            .path(b.path),
        ));
    }
    if len != b.size {
        return Ok(BlobCheck::Bad(
            Problem::new(
                "blob",
                "blob_size_mismatch",
                format!(
                    "blob {} is {len} bytes but its tree entry says {}; changeset {} has it at {}",
                    b.hash, b.size, b.changeset, b.path
                ),
            )
            .key(&b.hash)
            .changeset(b.changeset)
            .path(b.path),
        ));
    }
    Ok(BlobCheck::Fine {
        rehashed: Some(len),
    })
}

fn join(dir: &str, name: &str) -> String {
    if dir.is_empty() {
        name.to_string()
    } else {
        format!("{dir}/{name}")
    }
}

fn id_prefix(h: &Hash) -> u64 {
    u64::from_be_bytes(h.0[..8].try_into().expect("8 bytes"))
}

/// `ids` read in one batch, or one by one when the batch fails: `Some(cs)`
/// for each readable or absent one, `None` for one whose row is damaged
/// (the history walk reports it), so one bad row does not end the run.
async fn readable_changesets(
    meta: &dyn MetaStore,
    ids: &[ChangesetId],
) -> Result<Vec<Option<Option<Changeset>>>> {
    if let Ok(found) = meta.get_changesets(ids).await {
        return Ok(found.into_iter().map(Some).collect());
    }
    let mut out = Vec::with_capacity(ids.len());
    for id in ids {
        out.push(match meta.get_changeset(id).await {
            Ok(cs) => Some(cs),
            Err(Error::Storage(_) | Error::Encoding(_)) => None,
            Err(e) => return Err(e),
        });
    }
    Ok(out)
}

#[cfg(test)]
thread_local! {
    /// Empty the shadow's tree caches before each node of an unstored tree
    /// is read, as other work on a busy server does in time.
    pub(crate) static FORGET_BEFORE_LAZY: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
    /// Keep every write of a full run, as before the shadow sank them, to
    /// compare the reports.
    pub(crate) static NO_SINK: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
    /// The most rows the shadow held after a changeset, and its rows kept
    /// by kind at the end of the last run.
    pub(crate) static SHADOW_ROWS: std::cell::RefCell<(usize, BTreeMap<String, u64>)> =
        std::cell::RefCell::default();
}

pub(crate) fn no_sink() -> bool {
    #[cfg(test)]
    {
        NO_SINK.with(|n| n.get())
    }
    #[cfg(not(test))]
    {
        false
    }
}

/// Check a store. `Err` means the run could not be completed (a store was
/// unreachable, a named ref does not exist); damage is in the report.
pub async fn verify(
    repo: &Repo,
    opts: &VerifyOptions,
    progress: &dyn Progress,
) -> Result<VerifyReport> {
    let started = Instant::now();
    let kinds = kinds::with_dependencies(&opts.derived);
    // A full run recomputes the whole history through the shadow: it keeps
    // of the writes only what the store does not hold, flushed after each
    // changeset, so it holds about as much as the damage it finds.
    let shadow_meta = if opts.full && !no_sink() {
        ShadowMeta::sinking(repo.meta().clone())
    } else {
        ShadowMeta::new(repo.meta().clone())
    };
    let shadow_blobs = ShadowBlobs::new(repo.blobs().clone());
    // The caller's cache budget: an operator who bounds a server's caches
    // bounds its verify too.
    let shadow = Repo::new(shadow_blobs.clone(), shadow_meta.clone())
        .with_cache_budget(repo.cache_budget)
        .without_root_cache();
    shadow.log_filter.copy_side_budget(&repo.log_filter);
    let mut v = Verifier {
        repo,
        opts,
        progress,
        kinds,
        shadow,
        shadow_meta,
        shadow_blobs,
        log: ProblemLog::new(opts.max_problems),
        stats: Stats::default(),
        kind_stats: BTreeMap::new(),
        notes: Vec::new(),
        unbudgeted: 0,
        tips: HashSet::new(),
        sample_cut: u64::MAX,
        in_ref_phase: true,
        live: super::LazyLive::default(),
        current_ref: None,
        visited_trees: HashSet::new(),
        walk_roots: Vec::new(),
        visits: Vec::new(),
        blame_credits: HashSet::new(),
        blame_todo: Vec::new(),
        visited_blobs: HashSet::new(),
        visited_hnodes: HashSet::new(),
        damaged_hnodes: HashSet::new(),
        history_parts: HistoryParts::default(),
        wrong_parts: HashSet::new(),
        damaged_blobs: HashSet::new(),
        pending: Vec::new(),
        ticker: Ticker::new(Duration::from_secs(5)),
        phase: "starting",
        phase_started: Instant::now(),
    };
    #[cfg(test)]
    SHADOW_ROWS.with(|r| *r.borrow_mut() = Default::default());
    let refs = v.run().await?;
    #[cfg(test)]
    SHADOW_ROWS.with(|r| r.borrow_mut().1 = v.shadow_meta.kept_by_kind());
    let relaxed = std::sync::atomic::Ordering::Relaxed;
    v.stats.lazy_derivations = v.shadow.lazy.derivations.load(relaxed);
    v.stats.lazy_climb_scanned = v.shadow.lazy.climb_scanned.load(relaxed);
    if v.unbudgeted > 0 {
        v.notes.push(format!(
            "{} log-filter-v1 merge row(s) hold exactly what the merge brings in, as rows \
             written before the side-walk budget did; this code writes a superset past the \
             budget, and both are valid (ADR 0051)",
            v.unbudgeted
        ));
    }
    let (problems, problems_total) = v.log.into_parts();
    Ok(VerifyReport {
        mode: if opts.full { "full" } else { "sample" },
        refs,
        stats: v.stats,
        derived: v
            .kind_stats
            .into_iter()
            .map(|(k, s)| (k.to_string(), s))
            .collect(),
        problems,
        problems_total,
        notes: v.notes,
        elapsed_secs: started.elapsed().as_secs_f64(),
    })
}

struct Verifier<'a> {
    repo: &'a Repo,
    opts: &'a VerifyOptions,
    progress: &'a dyn Progress,
    /// Kinds to check, dependencies included, in dependency order.
    kinds: Vec<&'static str>,
    /// Derivation runs here: reads see the stores plus substitutes for rows
    /// found damaged, writes stay in memory.
    shadow: Repo,
    shadow_meta: Arc<ShadowMeta>,
    shadow_blobs: Arc<ShadowBlobs>,
    log: ProblemLog,
    stats: Stats,
    kind_stats: BTreeMap<&'static str, KindStats>,
    notes: Vec<String>,
    /// `log-filter-v1` merge rows that differ from a recomputation only
    /// because the side walk gave up (ADR 0051).
    unbudgeted: u64,
    tips: HashSet<ChangesetId>,
    sample_cut: u64,
    in_ref_phase: bool,
    /// The search window, for filter patches on a keyframe no longer stored.
    live: super::LazyLive,
    current_ref: Option<String>,
    visited_trees: HashSet<Hash>,
    /// Each changeset whose root tree the walk reached first, in walk
    /// order, newest first along each line: tree rows are checked in this
    /// order, where the next root shares most of its rows with the last.
    walk_roots: Vec<(ChangesetId, Hash)>,
    /// Changesets the walk visited and [`Verifier::flush_visits`] has not
    /// checked yet.
    visits: Vec<(ChangesetId, Changeset, bool)>,
    /// Changesets a blame row credits that were read and found readable.
    blame_credits: HashSet<ChangesetId>,
    /// Blame rows whose lines and credits checked out, in the order they
    /// were checked: the recomputation picks from these.
    blame_todo: Vec<(ChangesetId, RepoPath, Hash)>,
    visited_blobs: HashSet<Hash>,
    visited_hnodes: HashSet<NodeRef>,
    damaged_hnodes: HashSet<NodeRef>,
    history_parts: HistoryParts,
    /// Keys of later parts of packs whose checksum holds but which are not
    /// what their changeset's recomputation wrote. Each is reported once,
    /// there: the walk goes on through the recomputed one, and the scan of
    /// the rows by key leaves it out.
    wrong_parts: HashSet<Hash>,
    /// Blobs already reported unreadable, so a trigram row naming one does
    /// not report it again.
    damaged_blobs: HashSet<Hash>,
    pending: Vec<BlobRef>,
    ticker: Ticker,
    phase: &'static str,
    phase_started: Instant,
}

impl Verifier<'_> {
    fn has(&self, kind: &str) -> bool {
        self.kinds.contains(&kind)
    }

    fn kstats(&mut self, kind: &'static str) -> &mut KindStats {
        self.kind_stats.entry(kind).or_default()
    }

    fn per_changeset_kinds(&self) -> Vec<&'static str> {
        self.kinds
            .iter()
            .copied()
            .filter(|k| kinds::lookup(k).is_some_and(|i| i.class == KindClass::PerChangeset))
            .collect()
    }

    fn phase(&mut self, name: &'static str) {
        let took = self.phase_started.elapsed().as_millis() as u64;
        *self.stats.phase_millis.entry(self.phase).or_default() += took;
        self.phase_started = Instant::now();
        self.phase = name;
        self.progress.info(&format!("verify: {name}"));
    }

    fn tick(&mut self) {
        if self.ticker.due() {
            self.progress.info(&format!(
                "verify: {}: {} changesets, {} tree nodes, {} blobs, {} problems so far",
                self.phase,
                self.stats.changesets_reachable + self.stats.changesets_other,
                self.stats.tree_nodes,
                self.stats.blobs_checked,
                self.log.total(),
            ));
        }
    }

    async fn run(&mut self) -> Result<Vec<String>> {
        let meta = self.repo.meta().clone();
        let all_refs = meta.list_refs().await?;
        let mut selected = BTreeMap::new();
        if self.opts.refs.is_empty() {
            selected = all_refs.clone();
        } else {
            for name in &self.opts.refs {
                let id = all_refs
                    .get(name)
                    .ok_or_else(|| Error::NotFound(format!("ref {name:?}")))?;
                selected.insert(name.clone(), *id);
            }
        }
        self.stats.refs = selected.len() as u64;
        self.tips = selected.values().copied().collect();
        self.progress.info(&format!(
            "verify: {} mode, {} ref(s), derived kinds: {}",
            if self.opts.full { "full" } else { "sample" },
            selected.len(),
            self.kinds.join(" "),
        ));

        let sampling = !self.opts.full && !self.per_changeset_kinds().is_empty();
        if sampling {
            self.sample_cut = self.sample_cut_for(&meta).await?;
        }

        self.phase("history, trees and blobs");
        let mut walk = HistoryWalk::new();
        for (name, tip) in &selected {
            self.current_ref = Some(name.clone());
            walk.run_from(&*meta, *tip, self).await?;
            // Problems found checking them name this ref.
            self.flush_visits().await?;
        }
        self.current_ref = None;
        // Named refs scope the run; without any, --full also covers the
        // changesets no ref reaches.
        if self.opts.full && self.opts.refs.is_empty() {
            self.in_ref_phase = false;
            let mut after = None;
            loop {
                let page = meta.list_changesets(after, PAGE).await?;
                let Some(last) = page.last().copied() else {
                    break;
                };
                after = Some(last);
                for id in page {
                    walk.run_from(&*meta, id, self).await?;
                }
            }
            self.flush_visits().await?;
        }
        self.flush_blobs().await?;
        drop(walk);
        self.phase("stored parents");
        self.check_stored_parents().await?;
        self.visited_trees = HashSet::new();
        self.visited_blobs = HashSet::new();
        self.history_parts = HistoryParts::default();

        self.phase("derived rows keyed by content");
        // Keyframes first: a patch is checked against its keyframe.
        if self.has(BLOB_KEYFRAMES) {
            let t = Instant::now();
            self.scan_blob_trigrams(BLOB_KEYFRAMES).await?;
            self.kstats(BLOB_KEYFRAMES).millis += t.elapsed().as_millis() as u64;
        }
        if self.has(BLOB_TRIGRAMS) {
            let t = Instant::now();
            self.scan_blob_trigrams(BLOB_TRIGRAMS).await?;
            self.kstats(BLOB_TRIGRAMS).millis += t.elapsed().as_millis() as u64;
            // Searches still read the rows an older server wrote where a
            // blob has no v2 row: whole rows, checked byte for byte.
            let t = Instant::now();
            self.scan_blob_trigrams(RETIRED_BLOB_KIND).await?;
            self.kstats(RETIRED_BLOB_KIND).millis += t.elapsed().as_millis() as u64;
        }
        let tree_kinds: Vec<&'static str> = [TREE_KEYFRAMES, TREE_TRIGRAMS]
            .into_iter()
            .filter(|k| self.has(k))
            .collect();
        if !tree_kinds.is_empty() {
            self.scan_tree_trigrams(&tree_kinds).await?;
        }
        if self.has(kinds::HISTORY_NODE) {
            let t = Instant::now();
            self.scan_history_nodes().await?;
            self.kstats(kinds::HISTORY_NODE).millis += t.elapsed().as_millis() as u64;
        }
        if self.has(GIT_BLOB_KIND) {
            let t = Instant::now();
            self.scan_git_blobs().await?;
            self.kstats(GIT_BLOB_KIND).millis += t.elapsed().as_millis() as u64;
        }
        if self.has(GIT_TREE_KIND) {
            let t = Instant::now();
            self.scan_git_trees().await?;
            self.kstats(GIT_TREE_KIND).millis += t.elapsed().as_millis() as u64;
        }
        if self.has(GIT_OID_KIND) {
            let t = Instant::now();
            self.scan_git_oids().await?;
            self.kstats(GIT_OID_KIND).millis += t.elapsed().as_millis() as u64;
        }
        // The scans' own writes, flushed past the sink's limits as they go.
        self.shadow_meta.flush().await?;
        self.phase("attestations and bookkeeping rows");
        self.scan_attestations().await?;
        self.scan_rebased_origins().await?;
        if self.has(GIT_STYLE_KIND) {
            self.scan_git_style().await?;
        }
        self.scan_gc_rows().await?;
        if self.has(crate::derived_segments::MANIFEST_KIND)
            || self.has(crate::derived::Skiplist::NAME)
            || self.has(HistoryTree::NAME)
        {
            self.check_derived_segments().await?;
        }
        if self.has(BLAME_KIND) {
            self.phase("blame");
            let t = Instant::now();
            self.check_blame(&selected).await?;
            self.recompute_blame().await?;
            self.kstats(BLAME_KIND).millis += t.elapsed().as_millis() as u64;
        }
        self.phase("ref log");
        self.check_reflog(&all_refs).await?;
        self.phase("done");
        if sampling {
            self.notes.push(format!(
                "sample mode: about {} changesets and {} rows per kind were recomputed; \
                 use --full to recompute them all",
                self.opts.sample, self.opts.sample
            ));
        }
        Ok(selected.into_keys().collect())
    }

    /// The largest id prefix a changeset may have to be sampled, so about
    /// `sample` of the stored changesets are.
    async fn sample_cut_for(&mut self, meta: &Arc<dyn MetaStore>) -> Result<u64> {
        let mut total = 0u64;
        let mut after = None;
        loop {
            let page = meta.list_changesets(after, 5000).await?;
            let Some(last) = page.last().copied() else {
                break;
            };
            after = Some(last);
            total += page.len() as u64;
        }
        let sample = self.opts.sample as u64;
        Ok(if total <= sample {
            u64::MAX
        } else {
            ((sample as u128 * u64::MAX as u128) / total as u128) as u64
        })
    }

    fn sampled(&self, id: &ChangesetId, cs: &Changeset) -> bool {
        self.opts.full
            || self.tips.contains(id)
            || cs.parents.is_empty()
            || id_prefix(&id.0) <= self.sample_cut
    }

    // --- blobs and trees -------------------------------------------------

    fn blob_ref(&mut self, hash: Hash, size: u64, changeset: ChangesetId, path: &str) {
        if self.visited_blobs.insert(hash) {
            self.pending.push(BlobRef {
                hash,
                size,
                changeset,
                path: path.to_string(),
            });
        }
    }

    async fn flush_blobs(&mut self) -> Result<()> {
        let pending = std::mem::take(&mut self.pending);
        if pending.is_empty() {
            return Ok(());
        }
        let blobs = self.repo.blobs().clone();
        let rehash = self.opts.rehash;
        let results: Vec<Result<BlobCheck>> = stream::iter(pending)
            .map(|b| {
                let blobs = blobs.clone();
                async move { check_blob(&*blobs, b, rehash).await }
            })
            .buffer_unordered(BLOB_CONCURRENCY)
            .collect()
            .await;
        for r in results {
            self.stats.blobs_checked += 1;
            match r? {
                BlobCheck::Fine { rehashed } => {
                    if let Some(n) = rehashed {
                        self.stats.blobs_rehashed += 1;
                        self.stats.bytes_rehashed += n;
                    }
                }
                BlobCheck::Bad(p) => self.log.push(p),
                BlobCheck::Unreadable(hash, p) => {
                    self.damaged_blobs.insert(hash);
                    self.log.push(p);
                }
            }
        }
        Ok(())
    }

    /// Check the changesets the walk has visited since the last call, in
    /// the walk's order, with each per-changeset kind's stored rows for
    /// all of them read in one round trip: those rows are only compared,
    /// never read by a recomputation.
    async fn flush_visits(&mut self) -> Result<()> {
        let window = std::mem::take(&mut self.visits);
        if window.is_empty() {
            return Ok(());
        }
        let kinds = self.per_changeset_kinds();
        let checked: Vec<bool> = (window.iter())
            .map(|(id, cs, _)| !kinds.is_empty() && self.sampled(id, cs))
            .collect();
        let ids: Vec<Hash> = (window.iter().zip(&checked))
            .filter(|(_, c)| **c)
            .map(|((id, _, _), _)| id.0)
            .collect();
        let mut stored: HashMap<(&'static str, Hash), Bytes> = HashMap::new();
        if !ids.is_empty() {
            for &kind in &kinds {
                let rows = self.repo.meta().get_derived_many(kind, &ids).await?;
                for (key, row) in ids.iter().zip(rows) {
                    if let Some(row) = row {
                        stored.insert((kind, *key), row);
                    }
                }
            }
        }
        for ((id, cs, parent_broken), check) in window.into_iter().zip(checked) {
            if self.in_ref_phase {
                self.stats.changesets_reachable += 1;
            } else {
                self.stats.changesets_other += 1;
            }
            for (path, change) in &cs.changes {
                if let FileChange::Modify { content, size, .. } = change {
                    self.blob_ref(*content, *size, id, path.as_str());
                }
            }
            // A full walk of `id`'s tree: a node of an unstored tree it
            // misses is looked for in `id`'s, never reported missing for
            // the caches' sake.
            Repo::reading_under(&[id], Box::pin(self.check_tree(id))).await?;
            if check {
                for &kind in &kinds {
                    if parent_broken {
                        self.kstats(kind).skipped += 1;
                    } else {
                        let t = Instant::now();
                        let row = stored.remove(&(kind, id.0));
                        self.check_changeset_kind(kind, id, &cs, row).await?;
                        self.kstats(kind).millis += t.elapsed().as_millis() as u64;
                    }
                }
            }
            if self.pending.len() >= BLOB_BATCH {
                self.flush_blobs().await?;
            }
            self.shadow_blobs.clear();
            self.shadow_meta.flush().await?;
            #[cfg(test)]
            SHADOW_ROWS.with(|r| {
                let mut r = r.borrow_mut();
                r.0 = r.0.max(self.shadow_meta.rows());
            });
            self.tick();
        }
        Ok(())
    }

    async fn check_tree(&mut self, id: ChangesetId) -> Result<()> {
        let root = match self.shadow.root_tree(id).await {
            Ok(h) => h,
            Err(e) if recoverable(&e) => {
                self.log.push(
                    Problem::new(
                        "tree",
                        "unreadable_root_tree",
                        format!("the root tree of changeset {id} cannot be determined: {e}"),
                    )
                    .changeset(id),
                );
                return Ok(());
            }
            Err(e) => return Err(e),
        };
        if !self.visited_trees.contains(&root) {
            self.walk_roots.push((id, root));
        }
        let mut stack = vec![(root, String::new())];
        while let Some((tree, dir)) = stack.pop() {
            if !self.visited_trees.insert(tree) {
                continue;
            }
            self.stats.tree_nodes += 1;
            let shown = if dir.is_empty() { "/" } else { dir.as_str() };
            let read = match self.shadow_blobs.get(&tree).await {
                Ok(Some(b)) => Ok(b),
                Ok(None) if tree == TreeNode::empty_hash() => continue,
                Ok(None) => Err(("missing_tree", "is missing".to_string())),
                Err(e) => match damage_of(&e) {
                    Some(Damage::Missing) => Err(("missing_tree", format!("is missing: {e}"))),
                    Some(Damage::Corrupt) => Err(("corrupt_tree", format!("cannot be read: {e}"))),
                    None => return Err(e),
                },
            };
            // A node of a tree created without its nodes (ADR 0069) is
            // fine if the tree derives from its first parent's and matches
            // its `root_tree` row, which the derivation checks.
            #[cfg(test)]
            if matches!(read, Err(("missing_tree", _))) && FORGET_BEFORE_LAZY.with(|f| f.get()) {
                self.shadow.forget_lazy_trees();
            }
            let read = match read {
                // Under `id`: the node is in its tree, so a node whose
                // origin the caches lost derives from `id`'s chain rather
                // than by a climb through the caches (ADR 0069 section 5).
                Err(("missing_tree", why)) => {
                    match Repo::under(&[id], Box::pin(self.shadow.lazy_node(tree))).await {
                        Ok(Some(n)) => {
                            self.stats.lazy_tree_nodes += 1;
                            self.walk_node(id, Arc::unwrap_or_clone(n), &dir, &mut stack);
                            continue;
                        }
                        Ok(None) => Err(("missing_tree", why)),
                        Err(e) if recoverable(&e) => Err((
                            "missing_tree",
                            format!("is missing and its tree does not derive: {e}"),
                        )),
                        Err(e) => return Err(e),
                    }
                }
                r => r,
            };
            let bytes = match read {
                Ok(b) => b,
                Err((code, why)) => {
                    self.log.push(
                        Problem::new(
                            "tree",
                            code,
                            format!("tree node {tree} {why}; changeset {id} has it at {shown}"),
                        )
                        .key(&tree)
                        .changeset(id)
                        .path(dir),
                    );
                    continue;
                }
            };
            let actual = Hash::of_object(TreeNode::KIND, &bytes);
            let node = if actual != tree {
                Err(format!("holds bytes that hash to {actual}"))
            } else {
                TreeNode::decode(&bytes).map_err(|e| format!("does not decode: {e}"))
            };
            let node = match node {
                Ok(n) => n,
                Err(why) => {
                    self.log.push(
                        Problem::new(
                            "tree",
                            "corrupt_tree",
                            format!("tree node {tree} {why}; changeset {id} has it at {shown}"),
                        )
                        .key(&tree)
                        .changeset(id)
                        .path(dir),
                    );
                    continue;
                }
            };
            self.walk_node(id, node, &dir, &mut stack);
        }
        Ok(())
    }

    /// Queue the directories `node` (at `dir` in `id`'s tree) names and
    /// check the contents.
    fn walk_node(
        &mut self,
        id: ChangesetId,
        node: TreeNode,
        dir: &str,
        stack: &mut Vec<(Hash, String)>,
    ) {
        for (name, entry) in node.entries {
            let path = join(dir, &name);
            match entry {
                TreeEntry::Dir { tree } => {
                    if !self.visited_trees.contains(&tree) {
                        stack.push((tree, path));
                    }
                }
                TreeEntry::File { content, size, .. } => self.blob_ref(content, size, id, &path),
            }
        }
    }

    // --- derived rows owned by a changeset ---------------------------------

    async fn check_changeset_kind(
        &mut self,
        kind: &'static str,
        id: ChangesetId,
        cs: &Changeset,
        stored: Option<Bytes>,
    ) -> Result<()> {
        let Some(stored) = stored else {
            self.kstats(kind).missing += 1;
            return Ok(());
        };
        let expected = match recompute(kind, &self.shadow, id, cs).await {
            Ok(v) => v,
            Err(e) if recoverable(&e) => {
                self.kstats(kind).unverifiable += 1;
                self.log.push(
                    Problem::new(
                        "derived",
                        "derived_unverifiable",
                        format!("the {kind} row of {id} cannot be recomputed: {e}"),
                    )
                    .kind(kind)
                    .key(&id.0)
                    .changeset(id),
                );
                return Ok(());
            }
            Err(e) => return Err(e),
        };
        self.kstats(kind).checked += 1;
        if kind == HistoryTree::NAME {
            let deep = self.opts.full;
            self.check_history_nodes(id, &stored, deep).await?;
        }
        // Packs are compared by content: zstd versions may compress the same
        // pack differently (ADR 0045).
        let mut same = if kind == HistoryTree::NAME {
            same_part(&expected, &stored)
        } else {
            expected == stored
        };
        if !same && kind == LogFilterIndex::NAME && cs.parents.len() > 1 {
            // Past the side-walk budget this code stores a superset of what
            // the merge brings in; a row of exactly that, as code before the
            // budget wrote, is valid too (ADR 0051). Walk without the budget
            // to tell it from damage.
            let unbounded = self.shadow.with_unbounded_side_walks();
            if recompute(kind, &unbounded, id, cs)
                .await
                .is_ok_and(|exact| exact == stored)
            {
                self.unbudgeted += 1;
                same = true;
            }
        }
        if !same {
            self.kstats(kind).mismatched += 1;
            self.log.push(
                Problem::new(
                    "derived",
                    "derived_mismatch",
                    format!(
                        "the {kind} row of {id} is wrong: {}",
                        describe(kind, &stored, &expected)
                    ),
                )
                .kind(kind)
                .key(&id.0)
                .changeset(id),
            );
            self.shadow_meta.set(kind, &id.0, expected);
        }
        Ok(())
    }

    /// The history nodes a stored `history-tree-v4` row leads to, the chunks
    /// of split ones and the keyframes of patched ones, exist and pass their
    /// parts' checksums: the root only when sampling, all of them when
    /// `deep`, and then the content of the pack's later parts too.
    async fn check_history_nodes(
        &mut self,
        id: ChangesetId,
        stored: &[u8],
        deep: bool,
    ) -> Result<()> {
        self.history_parts.read_again(id, stored);
        if deep {
            self.check_later_parts(id).await?;
        }
        // A value that does not decode is reported as a mismatch.
        let Ok(root) = decode_root(id, stored) else {
            return Ok(());
        };
        let mut stack = vec![root];
        while let Some(node) = stack.pop() {
            if !self.visited_hnodes.insert(node) {
                continue;
            }
            let Some(row) = self.load_history_node(id, node).await? else {
                continue;
            };
            let mut children = Vec::new();
            match &row {
                StoredHistoryNode::Split(refs) => {
                    for (i, r) in refs.iter().enumerate() {
                        let Some(chunk) = self.load_history_node(id, r.node).await? else {
                            continue;
                        };
                        match chunk_fits(refs, i, &chunk) {
                            Some(n) => children.extend(n.entries.values().filter_map(|e| e.node())),
                            None => self.history_damage(id, node, bad_chunk(node, i))?,
                        }
                    }
                }
                StoredHistoryNode::Flat(n) => {
                    children.extend(n.entries.values().filter_map(|e| e.node()))
                }
                _ => unreachable!("resolved rows are Flat or Split"),
            }
            if deep {
                stack.extend(children);
            }
        }
        Ok(())
    }

    /// One history row with its patch applied, read from the real store
    /// without the repo's cache: a cached or shadow-recomputed row would hide
    /// damage on disk. Damage is reported under the address of the row that
    /// is damaged (the patch or its keyframe), and `None` returned.
    async fn load_history_node(
        &mut self,
        id: ChangesetId,
        node: NodeRef,
    ) -> Result<Option<StoredHistoryNode>> {
        let row = match self.history_row(node).await {
            Ok(row) => row,
            Err(e) => {
                self.history_damage(id, node, e)?;
                return Ok(None);
            }
        };
        let key = match row.base() {
            None => None,
            Some(base) => match self.history_row(base).await {
                Ok(RawNode::Ready(key)) => Some(key),
                Ok(_) => {
                    let e = Error::Storage(format!(
                        "corrupt history node {node}: its base is not a keyframe"
                    ));
                    self.history_damage(id, node, e)?;
                    return Ok(None);
                }
                Err(e) => {
                    self.history_damage(id, base, e)?;
                    return Ok(None);
                }
            },
        };
        match resolve_raw_row(node, row, key.as_ref()) {
            Ok(r) => Ok(Some(r.node)),
            Err(e) => {
                self.history_damage(id, node, e)?;
                Ok(None)
            }
        }
    }

    /// [`load_history_row`], through the parts kept.
    async fn history_row(&self, node: NodeRef) -> Result<RawNode> {
        let wrong = !self.wrong_parts.is_empty()
            && self.wrong_parts.contains(&part_row(node.cs, node.part).1);
        let meta: &dyn MetaStore = if wrong {
            &*self.shadow_meta
        } else {
            &**self.repo.meta()
        };
        self.history_parts.row(meta, node).await
    }

    /// The later parts of `id`'s pack against those its recomputation just
    /// wrote to the shadow. The first part is compared by the caller, and
    /// one that is missing or whose checksum fails is reported where the walk
    /// meets its nodes; this is for a part whose checksum holds and whose
    /// content, whether it decodes or not, is not that of its history.
    async fn check_later_parts(&mut self, id: ChangesetId) -> Result<()> {
        let kind = kinds::HISTORY_NODE;
        let expected: Vec<(Hash, Bytes)> = (1..)
            .map(|part| part_key(id, part))
            .map_while(|key| Some((key, self.shadow_meta.written(kind, &key)?)))
            .collect();
        if expected.is_empty() {
            return Ok(());
        }
        let keys: Vec<Hash> = expected.iter().map(|(key, _)| *key).collect();
        let stored = self.repo.meta().get_derived_many(kind, &keys).await?;
        for (part, ((key, expected), stored)) in (1..).zip(expected.into_iter().zip(stored)) {
            let read = (stored.as_ref()).and_then(|s| HistoryParts::read(s, id, part).ok());
            let sound = read.is_some();
            let same = sound && stored.as_ref().is_some_and(|s| same_part(s, &expected));
            if same {
                // Reads of it may go to the store's.
                self.shadow_meta.settle(kind, &key);
            }
            self.history_parts.put(key, read.filter(|_| same));
            let Some(stored) = stored.filter(|s| sound || checksum_holds(s, id, part)) else {
                continue;
            };
            if same {
                continue;
            }
            self.wrong_parts.insert(key);
            self.kstats(kind).mismatched += 1;
            self.log.push(
                Problem::new(
                    "derived",
                    "derived_mismatch",
                    format!(
                        "the {kind} row {key}, part {part} of the history pack of {id}, is \
                         wrong: {}; `rederive --kind {}` writes it again",
                        describe(kind, &stored, &expected),
                        HistoryTree::NAME
                    ),
                )
                .kind(kind)
                .key(&key)
                .changeset(id),
            );
        }
        Ok(())
    }

    /// Report a damaged history node or chunk, or pass on an error that is
    /// not damage.
    fn history_damage(&mut self, id: ChangesetId, node: NodeRef, e: Error) -> Result<()> {
        let Some(d) = damage_of(&e) else {
            return Err(e);
        };
        // A chunk or keyframe shared by many nodes is reported once.
        if !self.damaged_hnodes.insert(node) {
            return Ok(());
        }
        self.log.push(
            Problem::new(
                "derived",
                match d {
                    Damage::Corrupt => "corrupt_history_node",
                    Damage::Missing => "missing_history_node",
                },
                format!(
                    "history node {node} (reached from the {} row of {id}): {e}",
                    HistoryTree::NAME
                ),
            )
            .kind(kinds::HISTORY_NODE)
            .key(&part_row(node.cs, node.part).1)
            .changeset(id),
        );
        Ok(())
    }

    // --- rows keyed by content ----------------------------------------------

    /// A blob row is checked for the set it stands for, not its bytes: a
    /// patch depends on the predecessor it was derived after (ADR 0102). A
    /// keyframe must be the whole row, byte for byte.
    async fn scan_blob_trigrams(&mut self, kind: &'static str) -> Result<()> {
        let meta = self.repo.meta().clone();
        let mut scan = RowScan::of(self.repo, kind, self.opts.full, self.opts.sample).await?;
        while let Some(page) = scan.next(&*meta).await? {
            let keyframes = if kind == BLOB_TRIGRAMS {
                self.repo
                    .blob_keyframes_for(page.iter().map(|(_, v)| v.as_ref()))
                    .await?
            } else {
                Default::default()
            };
            for (key, value) in page {
                let data = match self.repo.blobs().get(&key).await {
                    Ok(Some(data)) => data,
                    Ok(None) => {
                        self.kstats(kind).skipped += 1;
                        continue;
                    }
                    Err(e) => match damage_of(&e) {
                        Some(Damage::Missing) => {
                            self.kstats(kind).skipped += 1;
                            continue;
                        }
                        Some(Damage::Corrupt) => {
                            self.kstats(kind).unverifiable += 1;
                            if self.damaged_blobs.insert(key) {
                                self.log.push(
                                    Problem::new(
                                        "blob",
                                        "corrupt_blob",
                                        format!("blob {key} cannot be read: {e}"),
                                    )
                                    .kind(kind)
                                    .key(&key),
                                );
                            }
                            continue;
                        }
                        None => return Err(e),
                    },
                };
                if Hash::of_blob(&data) != key {
                    self.kstats(kind).unverifiable += 1;
                    continue;
                }
                self.kstats(kind).checked += 1;
                let expected = expected_blob_row(&data);
                let same = if kind == BLOB_KEYFRAMES {
                    expected == value && expected.first() == Some(&1)
                } else if kind == RETIRED_BLOB_KIND {
                    expected == value
                } else {
                    expected == value || Repo::same_blob_set_with(&value, &expected, &keyframes)
                };
                if !same {
                    self.row_mismatch(kind, &key, &value, &expected);
                    self.shadow_meta.set(kind, &key, expected);
                }
            }
            self.tick();
        }
        Ok(())
    }

    /// A filter row is checked for the filter it stands for, not its
    /// bytes: a patch against the keyframe stored for it (ADR 0094), read
    /// from the store, so no check depends on another's outcome. A keyframe
    /// must be whole.
    ///
    /// Recomputing a row recomputes the rows below it that the memo lacks.
    /// In key order the next row is of an unrelated tree, so each row cost
    /// most of a tree. With `--full` the rows of the trees the walk
    /// reached are checked first, root by root in walk order, each node
    /// once for all `kinds` and under its changeset
    /// ([`OrderedTreeRows`]); the key-order scan of each kind after it
    /// checks only the rest (trees no changeset reaches, nodes whose tree
    /// could not be recomputed).
    async fn scan_tree_trigrams(&mut self, kinds: &[&'static str]) -> Result<()> {
        let meta = self.repo.meta().clone();
        let mut ordered = OrderedTreeRows::new(self.repo);
        let mut rows_ticker = Ticker::new(Duration::from_secs(30));
        if self.opts.full && super::tree_rows::passes().0 {
            self.phase("tree filter rows in history order");
            let roots = std::mem::take(&mut self.walk_roots);
            for chunk in roots.chunks(PAGE) {
                // Rows derive from a root down: a root with no row of
                // either kind has none below it worth a walk.
                let hashes: Vec<Hash> = chunk.iter().map(|(_, root)| *root).collect();
                let keyframes = meta.get_derived_many(TREE_KEYFRAMES, &hashes).await?;
                let patches = meta.get_derived_many(TREE_TRIGRAMS, &hashes).await?;
                for (i, &(id, root)) in chunk.iter().enumerate() {
                    if keyframes[i].is_none() && patches[i].is_none() {
                        continue;
                    }
                    let fresh = match ordered.below(&self.shadow, id, root).await {
                        Ok(fresh) => fresh,
                        // Left to the key-order scan, which says why.
                        Err(e) if recoverable(&e) => continue,
                        Err(e) => return Err(e),
                    };
                    self.shadow_blobs.clear();
                    let keys: Vec<Hash> = fresh.iter().map(|(key, _)| *key).collect();
                    for &kind in kinds {
                        let t = Instant::now();
                        let values = meta.get_derived_many(kind, &keys).await?;
                        for ((key, expected), value) in fresh.iter().zip(values) {
                            if let Some(value) = value {
                                ordered.compared(kind, *key);
                                self.check_tree_row(kind, *key, value, expected.clone())
                                    .await?;
                            }
                        }
                        self.kstats(kind).millis += t.elapsed().as_millis() as u64;
                    }
                    self.tick();
                    if rows_ticker.due() {
                        self.tree_row_progress(&ordered.memo);
                    }
                }
            }
            self.walk_roots = roots;
            self.phase("derived rows keyed by content");
        }
        for &kind in kinds {
            if !super::tree_rows::passes().1 {
                break;
            }
            let t = Instant::now();
            let mut scan = RowScan::of(self.repo, kind, self.opts.full, self.opts.sample).await?;
            while let Some(page) = scan.next(&*meta).await? {
                for (key, value) in page {
                    if ordered.was_compared(kind, &key) {
                        continue;
                    }
                    // Keyed by a tree, not a changeset: a node whose origin
                    // the caches lost is derived only if the climb through
                    // them finds a holder; else the row is counted as
                    // skipped.
                    let recompute = self.shadow.recompute_tree_row(key, &mut ordered.memo);
                    let expected = match Repo::under_no_changeset(recompute).await {
                        Ok(v) => v,
                        Err(e) if recoverable(&e) => {
                            // The node may have been collected, or is damaged
                            // and reported by the tree check if any changeset
                            // reaches it.
                            self.kstats(kind).skipped += 1;
                            self.kstats(kind).unreachable += 1;
                            continue;
                        }
                        Err(e) => return Err(e),
                    };
                    self.shadow_blobs.clear();
                    self.check_tree_row(kind, key, value, expected).await?;
                }
                self.tick();
                if rows_ticker.due() {
                    self.tree_row_progress(&ordered.memo);
                }
            }
            self.kstats(kind).millis += t.elapsed().as_millis() as u64;
        }
        for &kind in kinds {
            self.kstats(kind).in_history_order += ordered.compared_len(kind) as u64;
        }
        self.stats.tree_row_frames += ordered.memo.frames;
        self.stats.tree_row_memo_clears += ordered.memo.clears();
        self.stats.tree_roots_left_to_key_order += ordered.roots_left;
        Ok(())
    }

    fn tree_row_progress(&mut self, memo: &TreeRowMemo) {
        let checked: u64 = [TREE_KEYFRAMES, TREE_TRIGRAMS]
            .iter()
            .map(|k| self.kstats(k).checked)
            .sum();
        self.progress.info(&format!(
            "verify: tree filter rows: {checked} checked, {} tree nodes read, {} memo clears",
            memo.frames,
            memo.clears(),
        ));
    }

    /// The tree filter row `value` of `key` against `expected`, the whole
    /// row recomputed.
    async fn check_tree_row(
        &mut self,
        kind: &'static str,
        key: Hash,
        value: Bytes,
        expected: Bytes,
    ) -> Result<()> {
        let same = if kind == TREE_KEYFRAMES {
            same_keyframe(&value, &expected)
        } else {
            match self.repo.same_filter_unless_gone(&value, &expected).await? {
                Some(same) => same,
                // A patch on a keyframe no longer stored: readers
                // take it as no filter. Wrong where a search may
                // still want it; else what keyframe expiry left.
                None => {
                    self.kstats(kind).stale_patches += 1;
                    if !self.live.live(self.repo, &key).await? {
                        return Ok(());
                    }
                    false
                }
            }
        };
        self.kstats(kind).checked += 1;
        if !same {
            self.row_mismatch(kind, &key, &value, &expected);
            self.shadow_meta.set(kind, &key, expected);
        }
        Ok(())
    }

    async fn scan_git_blobs(&mut self) -> Result<()> {
        let kind = GIT_BLOB_KIND;
        let meta = self.repo.meta().clone();
        let mut scan = RowScan::new(kind, self.opts.full, self.opts.sample);
        while let Some(page) = scan.next(&*meta).await? {
            for (key, value) in page {
                let data = match self.repo.blobs().get(&key).await {
                    Ok(Some(data)) if Hash::of_blob(&data) == key => data,
                    Ok(_) => {
                        self.kstats(kind).skipped += 1;
                        continue;
                    }
                    Err(e) if damage_of(&e).is_some() => {
                        // A damaged blob is reported by the tree walk.
                        self.kstats(kind).unverifiable += 1;
                        continue;
                    }
                    Err(e) => return Err(e),
                };
                self.kstats(kind).checked += 1;
                let expected = Bytes::copy_from_slice(leep_gitobj::blob_id(&data)?.as_bytes());
                if expected != value {
                    self.row_mismatch(kind, &key, &value, &expected);
                    self.shadow_meta.set(kind, &key, expected);
                }
            }
            self.tick();
        }
        Ok(())
    }

    async fn scan_git_trees(&mut self) -> Result<()> {
        let kind = GIT_TREE_KIND;
        let meta = self.repo.meta().clone();
        let mut scan = RowScan::new(kind, self.opts.full, self.opts.sample);
        while let Some(page) = scan.next(&*meta).await? {
            for (key, value) in page {
                let id = self.shadow.expected_git_tree_id(key);
                let expected = match Repo::under_no_changeset(id).await {
                    Ok(Some(oid)) => Bytes::copy_from_slice(oid.as_bytes()),
                    Ok(None) => {
                        self.kstats(kind).skipped += 1;
                        continue;
                    }
                    Err(e) if recoverable(&e) => {
                        self.kstats(kind).skipped += 1;
                        self.kstats(kind).unreachable += 1;
                        continue;
                    }
                    Err(e) => return Err(e),
                };
                self.kstats(kind).checked += 1;
                if expected != value {
                    self.row_mismatch(kind, &key, &value, &expected);
                    self.shadow_meta.set(kind, &key, expected);
                }
            }
            self.tick();
        }
        Ok(())
    }

    async fn scan_git_oids(&mut self) -> Result<()> {
        let kind = GIT_OID_KIND;
        let meta = self.repo.meta().clone();
        let mut scan = RowScan::new(kind, self.opts.full, self.opts.sample);
        while let Some(page) = scan.next(&*meta).await? {
            for (key, value) in page {
                self.kstats(kind).checked += 1;
                if let Some(why) = git_map::check_oid_row(&self.shadow, &key, &value).await? {
                    self.kstats(kind).mismatched += 1;
                    self.log.push(
                        Problem::new(
                            "derived",
                            "derived_mismatch",
                            format!("the {kind} row {key} is wrong: it {why}"),
                        )
                        .kind(kind)
                        .key(&key),
                    );
                }
            }
            self.tick();
        }
        Ok(())
    }

    async fn scan_git_style(&mut self) -> Result<()> {
        let kind = GIT_STYLE_KIND;
        let key = git_map::style_key();
        let Some(value) = self.repo.meta().get_derived(kind, &key).await? else {
            return Ok(());
        };
        self.kstats(kind).checked += 1;
        if let Some(why) = git_map::check_style_row(&value) {
            self.kstats(kind).mismatched += 1;
            self.log.push(
                Problem::new(
                    "bookkeeping",
                    "bad_git_style",
                    format!("the store's {kind} row {why}"),
                )
                .kind(kind)
                .key(&key),
            );
        }
        Ok(())
    }

    fn row_mismatch(&mut self, kind: &'static str, key: &Hash, stored: &Bytes, expected: &Bytes) {
        self.kstats(kind).mismatched += 1;
        self.log.push(
            Problem::new(
                "derived",
                "derived_mismatch",
                format!(
                    "the {kind} row {key} is wrong: {}",
                    describe(kind, stored, expected)
                ),
            )
            .kind(kind)
            .key(key),
        );
    }

    async fn scan_history_nodes(&mut self) -> Result<()> {
        let kind = kinds::HISTORY_NODE;
        let meta = self.repo.meta().clone();
        let mut scan = RowScan::new(kind, self.opts.full, self.opts.sample);
        while let Some(page) = scan.next(&*meta).await? {
            for (key, value) in page {
                self.kstats(kind).checked += 1;
                if self.wrong_parts.contains(&key) {
                    continue;
                }
                // A part names its writer and number, which its key and
                // checksum are made from.
                let why = match part_identity(&value) {
                    Err(e) => Some(format!("does not decode: {e}")),
                    Ok((cs, part)) if part == 0 || part_key(cs, part) != key => Some(format!(
                        "holds part {part} of the pack of {cs}, which belongs under another key"
                    )),
                    Ok((cs, part)) => decode_part(&value, cs, part)
                        .err()
                        .map(|e| format!("does not decode: {e}")),
                };
                if let Some(why) = why {
                    self.kstats(kind).mismatched += 1;
                    self.log.push(
                        Problem::new(
                            "derived",
                            "corrupt_history_node",
                            format!("history node {key} {why}"),
                        )
                        .kind(kind)
                        .key(&key),
                    );
                }
            }
            self.tick();
        }
        Ok(())
    }

    // --- attestations and bookkeeping ----------------------------------------

    async fn scan_attestations(&mut self) -> Result<()> {
        let want_sigs = self.has(SIGNATURE_KIND);
        let want_reviews = self.has(REVIEW_KIND);
        let meta = self.repo.meta().clone();
        let full = self.opts.full;
        // Rows that decode, to be matched with their changesets in a full run.
        let mut sig_rows: HashSet<Hash> = HashSet::new();
        let mut key_ids: HashSet<String> = HashSet::new();
        let mut review_rows: HashSet<Hash> = HashSet::new();
        let mut reviewers: HashSet<String> = HashSet::new();
        let index = self.scan_review_index().await?;

        if want_sigs {
            let mut scan = RowScan::new(SIGNATURE_KIND, full, self.opts.sample);
            while let Some(page) = scan.next(&*meta).await? {
                for (key, value) in page {
                    self.kstats(SIGNATURE_KIND).checked += 1;
                    let bad = match Signature::decode(&value) {
                        Err(e) => Some(format!("does not decode: {e}")),
                        Ok(s) if s.key_id != signature_key_id(&s.public_key) => Some(format!(
                            "names key id {} but its public key has id {}",
                            s.key_id,
                            signature_key_id(&s.public_key)
                        )),
                        Ok(s) => {
                            if full {
                                key_ids.insert(s.key_id);
                                sig_rows.insert(key);
                            }
                            None
                        }
                    };
                    if let Some(why) = bad {
                        self.attestation_problem(
                            SIGNATURE_KIND,
                            &key,
                            format!("signature row {key} {why}"),
                        );
                    }
                }
                self.tick();
            }
        }
        if want_reviews {
            let mut scan = RowScan::new(REVIEW_KIND, full, self.opts.sample);
            while let Some(page) = scan.next(&*meta).await? {
                for (key, value) in page {
                    self.kstats(REVIEW_KIND).checked += 1;
                    let bad = match Review::decode(&value) {
                        Err(e) => Some(format!("does not decode: {e}")),
                        Ok(r) => match check_comment(&r.comment) {
                            Err(e) => Some(format!("is not a valid review: {e}")),
                            Ok(()) => {
                                if full {
                                    reviewers.insert(r.reviewer);
                                    review_rows.insert(key);
                                }
                                None
                            }
                        },
                    };
                    if let Some(why) = bad {
                        self.attestation_problem(
                            REVIEW_KIND,
                            &key,
                            format!("review row {key} {why}"),
                        );
                    }
                }
                self.tick();
            }
        }
        if self.has(REVIEW_SOURCE_KIND) {
            let mut scan = RowScan::new(REVIEW_SOURCE_KIND, full, self.opts.sample);
            while let Some(page) = scan.next(&*meta).await? {
                for (key, value) in page {
                    self.kstats(REVIEW_SOURCE_KIND).checked += 1;
                    let bad = match ReviewSource::decode(&value) {
                        Err(e) => Some(format!("does not decode: {e}")),
                        Ok(s) => check_source(&s.source)
                            .err()
                            .map(|e| format!("is not a valid review source: {e}")),
                    };
                    if let Some(why) = bad {
                        self.attestation_problem(
                            REVIEW_SOURCE_KIND,
                            &key,
                            format!("review source row {key} {why}"),
                        );
                    }
                }
                self.tick();
            }
        }
        for kind in [DELEGATED_REVIEWER_KIND, DELEGATED_ANCESTORS_KIND] {
            if !self.has(kind) {
                continue;
            }
            let mut scan = RowScan::new(kind, full, self.opts.sample);
            while let Some(page) = scan.next(&*meta).await? {
                for (key, value) in page {
                    self.kstats(kind).checked += 1;
                    let why = match delegated_row_key(kind, &value) {
                        Err(e) => format!("does not decode: {e}"),
                        Ok(k) if k != key => "is not under the key of what it names".into(),
                        Ok(_) => continue,
                    };
                    self.attestation_problem(kind, &key, format!("{kind} row {key} {why}"));
                }
                self.tick();
            }
        }
        let mut check_rows: HashSet<Hash> = HashSet::new();
        let mut check_names: HashSet<String> = HashSet::new();
        if self.has(CHECK_KIND) {
            let mut scan = RowScan::new(CHECK_KIND, full, self.opts.sample);
            while let Some(page) = scan.next(&*meta).await? {
                for (key, value) in page {
                    self.kstats(CHECK_KIND).checked += 1;
                    let bad = match Check::decode(&value) {
                        Err(e) => Some(format!("does not decode: {e}")),
                        Ok(c) => match c.validate() {
                            Err(e) => Some(format!("is not a valid check result: {e}")),
                            Ok(()) => {
                                if full {
                                    check_names.insert(c.check);
                                    check_rows.insert(key);
                                }
                                None
                            }
                        },
                    };
                    if let Some(why) = bad {
                        self.attestation_problem(
                            CHECK_KIND,
                            &key,
                            format!("check row {key} {why}"),
                        );
                    }
                }
                self.tick();
            }
        }
        if self.has(CREATED_BY_KIND) {
            let mut scan = RowScan::new(CREATED_BY_KIND, full, self.opts.sample);
            while let Some(page) = scan.next(&*meta).await? {
                for (key, value) in page {
                    self.kstats(CREATED_BY_KIND).checked += 1;
                    if let Err(e) = CreatedBy::decode(&value) {
                        self.attestation_problem(
                            CREATED_BY_KIND,
                            &key,
                            format!("created-by row {key} does not decode: {e}"),
                        );
                    }
                }
                self.tick();
            }
        }
        // In full mode, each page's squash rows that pass are checked
        // against the `squash-held-v1` rows of what they hold, then let go.
        let held_marker = if full && self.has(SQUASH_HELD_KIND) {
            Some(
                meta.get_derived(SQUASH_HELD_COMPLETE_KIND, &squash_held_complete_key())
                    .await?
                    .is_some(),
            )
        } else {
            None
        };
        if self.has(SQUASH_OF_KIND) {
            let mut scan = RowScan::new(SQUASH_OF_KIND, full, self.opts.sample);
            while let Some(page) = scan.next(&*meta).await? {
                let mut squashes: Vec<(ChangesetId, Vec<ChangesetId>)> = Vec::new();
                for (key, value) in page {
                    self.kstats(SQUASH_OF_KIND).checked += 1;
                    let bad = match SquashOf::decode(&value) {
                        Err(e) => Some(format!("does not decode: {e}")),
                        Ok(row) if row.holds.first() != Some(&row.tip) => {
                            Some("does not list its tip first".to_string())
                        }
                        Ok(row) if row.holds.len() > MAX_SQUASH_HOLDS => Some(format!(
                            "lists {} ids, more than {MAX_SQUASH_HOLDS}",
                            row.holds.len()
                        )),
                        Ok(row) => {
                            let mut seen = HashSet::new();
                            row.holds
                                .iter()
                                .find(|id| !seen.insert(**id))
                                .map(|id| format!("lists {id} twice"))
                        }
                    };
                    if let Some(why) = bad {
                        self.attestation_problem(
                            SQUASH_OF_KIND,
                            &key,
                            format!("squash-of row {key} {why}"),
                        );
                    } else if let Ok(row) = SquashOf::decode(&value) {
                        if held_marker.is_some() {
                            squashes.push((ChangesetId(key), row.holds));
                        }
                    }
                }
                if let Some(complete) = held_marker {
                    self.check_squash_held_entries(complete, squashes).await?;
                }
                self.tick();
            }
        }
        if self.has(SQUASH_LOOKS_KIND) {
            self.scan_squash_looks(full).await?;
        }
        self.scan_squash_held().await?;
        if !full || (sig_rows.is_empty() && review_rows.is_empty() && check_rows.is_empty()) {
            return Ok(());
        }

        // A row's key is a hash of (changeset, who), so the changeset is found
        // by hashing every stored changeset with every key id and reviewer
        // that appears in a row.
        self.progress
            .info("verify: matching attestations with their changesets");
        let mut after = None;
        loop {
            let page = meta.list_changesets(after, PAGE).await?;
            let Some(last) = page.last().copied() else {
                break;
            };
            after = Some(last);
            let mut reviewed = Vec::new();
            for id in page {
                for kid in &key_ids {
                    let key = signature_storage_key(id, kid);
                    if sig_rows.remove(&key) {
                        self.check_signature(id, &key).await?;
                    }
                }
                for who in &reviewers {
                    let key = leep_core::review::review_key(id, who);
                    if review_rows.remove(&key) {
                        reviewed.push((id, who.clone(), key));
                    }
                }
                for name in &check_names {
                    check_rows.remove(&crate::checks::storage_key(id, name));
                }
            }
            self.check_review_rows(&reviewed, index.as_ref()).await?;
            self.tick();
        }
        for key in sig_rows {
            self.attestation_problem(
                SIGNATURE_KIND,
                &key,
                format!("signature row {key} belongs to no stored changeset"),
            );
        }
        for key in review_rows {
            self.attestation_problem(
                REVIEW_KIND,
                &key,
                format!("review row {key} belongs to no stored changeset"),
            );
            // Were the changeset stored again, a land would not see it.
            if index
                .as_ref()
                .is_some_and(|c| c.orphans.iter().all(|o| o.review_key != key))
            {
                self.attestation_problem(
                    REVIEW_INDEX_COMPLETE_KIND,
                    &complete_key(),
                    format!(
                        "review row {key} belongs to no stored changeset, and the review \
                         index does not list it; run `leep-server index-reviews`"
                    ),
                );
            }
        }
        for key in check_rows {
            self.attestation_problem(
                CHECK_KIND,
                &key,
                format!("check row {key} belongs to no stored changeset"),
            );
        }
        Ok(())
    }

    /// The review index by itself (ADR 0128): its rows, its marker, and the
    /// guard the marker needs. The marker, if decisions trust the index.
    async fn scan_review_index(&mut self) -> Result<Option<Complete>> {
        let meta = self.repo.meta().clone();
        if self.has(REVIEW_INDEX_KIND) {
            let kind = REVIEW_INDEX_KIND;
            let mut scan = RowScan::new(kind, self.opts.full, self.opts.sample);
            while let Some(page) = scan.next(&*meta).await? {
                let mut named = Vec::new();
                for (key, value) in page {
                    self.kstats(kind).checked += 1;
                    let why = match ReviewRef::decode(&value) {
                        Err(e) => format!("does not decode: {e}"),
                        Ok(r) if r.key() != key => "is not under the key of what it names".into(),
                        Ok(r) => {
                            named.push((key, r));
                            continue;
                        }
                    };
                    let fix = format!(
                        "run `leep-server repair drop --kind {kind}` and then \
                         `leep-server index-reviews`"
                    );
                    self.attestation_problem(kind, &key, format!("{kind} row {key} {why}; {fix}"));
                }
                // Each row is written with its review, in one transaction,
                // and nothing removes a review.
                let keys: Vec<Hash> = named
                    .iter()
                    .map(|(_, r)| review_key(r.changeset, &r.reviewer))
                    .collect();
                let reviews = meta.get_derived_many(REVIEW_KIND, &keys).await?;
                for ((key, r), review) in named.iter().zip(reviews) {
                    if review.is_some() {
                        continue;
                    }
                    self.kstats(kind).mismatched += 1;
                    self.log.push(
                        Problem::new(
                            "attestation",
                            "stale_review_index",
                            format!(
                                "{kind} row {key} names a review of {} by {} that is not \
                                 stored; decisions read the review and find none, so it only \
                                 costs a read. To remove it, run `leep-server repair drop \
                                 --kind {kind}` and then `leep-server index-reviews`",
                                r.changeset, r.reviewer
                            ),
                        )
                        .kind(kind)
                        .key(key)
                        .changeset(r.changeset),
                    );
                }
                self.tick();
            }
        }
        if !self.has(REVIEW_INDEX_COMPLETE_KIND) {
            return Ok(None);
        }
        let kind = REVIEW_INDEX_COMPLETE_KIND;
        let key = complete_key();
        let guard = meta.write_guard(REVIEW_KIND).await?;
        let Some(value) = meta.get_derived(kind, &key).await? else {
            if guard == WriteGuard::Set {
                self.progress.info(
                    "verify: older servers cannot post reviews here, but the review index is not \
                     in use; run `leep-server index-reviews`, or with --undo to let them in",
                );
            }
            return Ok(None);
        };
        self.kstats(kind).checked += 1;
        match Complete::decode(&value) {
            Err(e) => {
                let why = format!("{kind} row {key} does not decode: {e}");
                self.attestation_problem(kind, &key, why);
                Ok(None)
            }
            Ok(complete) => {
                if guard == WriteGuard::Unset {
                    let why = "the review index is in use, but nothing keeps an older server from \
                               storing a review without its row; run `leep-server index-reviews`";
                    self.attestation_problem(kind, &key, why.into());
                }
                Ok(Some(complete))
            }
        }
    }

    /// The index rows of `reviewed`: (changeset, reviewer, review row key).
    async fn check_review_rows(
        &mut self,
        reviewed: &[(ChangesetId, String, Hash)],
        index: Option<&Complete>,
    ) -> Result<()> {
        let kind = REVIEW_INDEX_KIND;
        if !self.has(kind) {
            return Ok(());
        }
        let meta = self.repo.meta().clone();
        for chunk in reviewed.chunks(PAGE) {
            // The reviews first: each one's index row is written before it.
            let keys: Vec<Hash> = chunk.iter().map(|(_, _, k)| *k).collect();
            let reviews = meta.get_derived_many(REVIEW_KIND, &keys).await?;
            let keys: Vec<Hash> = chunk
                .iter()
                .map(|(id, _, k)| leep_core::review_index::index_key(*id, k))
                .collect();
            let rows = meta.get_derived_many(kind, &keys).await?;
            for ((((id, who, review_key), key), review), row) in
                chunk.iter().zip(&keys).zip(reviews).zip(rows)
            {
                let Some(review) = review else { continue };
                match row.map(|b| ReviewRef::decode(&b)) {
                    Some(Ok(r)) if r.review != review_hash(&review) => {
                        self.kstats(kind).skipped += 1;
                    }
                    // One that does not decode is reported by the scan.
                    Some(_) => {}
                    None => {
                        self.kstats(kind).missing += 1;
                        let listed =
                            |c: &Complete| c.orphans.iter().any(|o| o.review_key == *review_key);
                        if index.is_none_or(listed) {
                            continue;
                        }
                        self.kstats(kind).mismatched += 1;
                        self.log.push(
                            Problem::new(
                                "attestation",
                                "missing_review_index",
                                format!(
                                    "review of {id} by {who} has no {kind} row, so a land would \
                                     not see it; run `leep-server index-reviews`"
                                ),
                            )
                            .kind(kind)
                            .key(key)
                            .changeset(*id),
                        );
                    }
                }
            }
        }
        Ok(())
    }

    /// `squash-looks-v1` (ADR 0138): each row decodes, its squash has a
    /// `squash-of-v1` row with one held changeset per look, and in full
    /// mode each held changeset still stored has the look listed. A squash
    /// without a looks row is not reported: one made before ADR 0138 has
    /// none, and neither has one whose held changesets were already swept.
    /// A looks row whose squash is not stored is stale, counted as skipped:
    /// a sweep by a server older than ADR 0138 leaves it, and so can one
    /// racing `index-squash-holds`, which removes them.
    async fn scan_squash_looks(&mut self, full: bool) -> Result<()> {
        let meta = self.repo.meta().clone();
        let mut scan = RowScan::new(SQUASH_LOOKS_KIND, full, self.opts.sample);
        while let Some(page) = scan.next(&*meta).await? {
            let keys: Vec<Hash> = page.iter().map(|(k, _)| *k).collect();
            let rows = meta.get_derived_many(SQUASH_OF_KIND, &keys).await?;
            let ids: Vec<ChangesetId> = keys.iter().map(|k| ChangesetId(*k)).collect();
            let stored = meta.get_changesets(&ids).await?;
            for (((key, value), row), stored) in page.into_iter().zip(rows).zip(stored) {
                if stored.is_none() {
                    self.kstats(SQUASH_LOOKS_KIND).skipped += 1;
                    continue;
                }
                self.kstats(SQUASH_LOOKS_KIND).checked += 1;
                let looks = SquashLooks::decode(&value);
                let row = row.map(|b| SquashOf::decode(&b));
                let bad = match (looks, row) {
                    (Err(e), _) => Some(format!("does not decode: {e}")),
                    (_, None) => {
                        Some("has no squash-of-v1 row, though its squash is stored".to_string())
                    }
                    // Reported with that row.
                    (_, Some(Err(_))) => None,
                    (Ok(l), Some(Ok(of))) => match l.of(&of) {
                        None => Some(format!(
                            "has {} looks for {} held changesets",
                            l.looks.len(),
                            of.holds.len()
                        )),
                        Some(pairs) if full => {
                            let pairs: Vec<(ChangesetId, u64)> = pairs.collect();
                            self.wrong_look(&pairs).await?
                        }
                        Some(_) => None,
                    },
                };
                if let Some(why) = bad {
                    self.attestation_problem(
                        SQUASH_LOOKS_KIND,
                        &key,
                        format!("squash-looks row {key} {why}"),
                    );
                }
            }
            self.tick();
        }
        Ok(())
    }

    /// The first of `pairs` whose changeset is stored with another look.
    async fn wrong_look(&self, pairs: &[(ChangesetId, u64)]) -> Result<Option<String>> {
        for part in pairs.chunks(crate::prefetch::MAX_BATCH) {
            let ids: Vec<ChangesetId> = part.iter().map(|(id, _)| *id).collect();
            let found = self.repo.meta().get_changesets(&ids).await?;
            for (&(id, l), c) in part.iter().zip(found) {
                if let Some(c) = c {
                    if changeset_look(&c.author, c.timestamp, &c.message) != l {
                        return Ok(Some(format!(
                            "gives {id} another look than its changeset has"
                        )));
                    }
                }
            }
        }
        Ok(None)
    }

    /// `squash-held-v1` (ADR 0129): each row decodes and is in order. An
    /// entry naming a squash whose `squash-of-v1` row is gone or does not
    /// name the key is stale (a deleted squash, or a write that failed
    /// after its entries): readers skip it, so it is counted as skipped,
    /// not reported. Missing entries are [`Self::check_squash_held_entries`]'s.
    async fn scan_squash_held(&mut self) -> Result<()> {
        let kind = SQUASH_HELD_KIND;
        if !self.has(kind) {
            return Ok(());
        }
        let meta = self.repo.meta().clone();
        let fix = "run `leep-server index-squash-holds`, which rewrites it";
        let mut scan = RowScan::new(kind, self.opts.full, self.opts.sample);
        while let Some(page) = scan.next(&*meta).await? {
            let mut entries: Vec<(Hash, ChangesetId)> = Vec::new();
            for (key, value) in page {
                self.kstats(kind).checked += 1;
                match SquashHeld::decode(&value) {
                    Err(e) => self.attestation_problem(
                        kind,
                        &key,
                        format!("{kind} row {key} does not decode: {e}; {fix}"),
                    ),
                    Ok(h) if !h.is_ordered() => self.attestation_problem(
                        kind,
                        &key,
                        format!("{kind} row {key} is not sorted without repeats; {fix}"),
                    ),
                    Ok(h) => entries.extend(h.squashes.into_iter().map(|s| (key, s))),
                }
            }
            for part in entries.chunks(crate::prefetch::MAX_BATCH) {
                let keys: Vec<Hash> = part.iter().map(|(_, s)| s.0).collect();
                let rows = meta.get_derived_many(SQUASH_OF_KIND, &keys).await?;
                for ((key, _), row) in part.iter().zip(rows) {
                    let names = row
                        .and_then(|b| SquashOf::decode(&b).ok())
                        .is_some_and(|r| r.holds.contains(&ChangesetId(*key)));
                    if !names {
                        self.kstats(kind).skipped += 1;
                    }
                }
            }
            self.tick();
        }
        Ok(())
    }

    /// Full mode: every id the squash rows of one page name must have a
    /// `squash-held-v1` row naming the squash. Reported once `complete`
    /// (the marker) is set; before, only counted.
    async fn check_squash_held_entries(
        &mut self,
        complete: bool,
        squashes: Vec<(ChangesetId, Vec<ChangesetId>)>,
    ) -> Result<()> {
        let kind = SQUASH_HELD_KIND;
        let meta = self.repo.meta().clone();
        for (squash, holds) in squashes {
            for part in holds.chunks(crate::prefetch::MAX_BATCH) {
                let keys: Vec<Hash> = part.iter().map(|c| c.0).collect();
                let rows = meta.get_derived_many(kind, &keys).await?;
                for (id, row) in part.iter().zip(rows) {
                    let listed = row
                        .and_then(|b| SquashHeld::decode(&b).ok())
                        .is_some_and(|h| h.squashes.binary_search(&squash).is_ok());
                    if listed {
                        continue;
                    }
                    self.kstats(kind).missing += 1;
                    if complete {
                        self.kstats(kind).mismatched += 1;
                        self.log.push(
                            Problem::new(
                                "attestation",
                                "missing_squash_held",
                                format!(
                                    "squash {squash} holds {id}, but the {kind} row of {id} \
                                     does not name it: a merge of a branch on {id} with a \
                                     side holding {squash} misses the squash; run \
                                     `leep-server index-squash-holds`"
                                ),
                            )
                            .kind(kind)
                            .key(&id.0)
                            .changeset(*id),
                        );
                    }
                }
            }
        }
        Ok(())
    }

    fn attestation_problem(&mut self, kind: &'static str, key: &Hash, message: String) {
        self.kstats(kind).mismatched += 1;
        self.log.push(
            Problem::new("attestation", "bad_attestation", message)
                .kind(kind)
                .key(key),
        );
    }

    async fn check_signature(&mut self, id: ChangesetId, key: &Hash) -> Result<()> {
        let Some(check) = self.opts.signature_check.clone() else {
            return Ok(());
        };
        let Some(value) = self.repo.meta().get_derived(SIGNATURE_KIND, key).await? else {
            return Ok(());
        };
        let Ok(sig) = Signature::decode(&value) else {
            return Ok(());
        };
        if let Err(why) = check(&sig, &id) {
            self.kstats(SIGNATURE_KIND).mismatched += 1;
            self.log.push(
                Problem::new(
                    "attestation",
                    "invalid_signature",
                    format!(
                        "the signature by key {} on {id} does not verify: {why}",
                        sig.key_id
                    ),
                )
                .kind(SIGNATURE_KIND)
                .key(key)
                .changeset(id),
            );
        }
        Ok(())
    }

    async fn scan_rebased_origins(&mut self) -> Result<()> {
        if !self.has(REBASED_ORIGIN_KIND) {
            return Ok(());
        }
        let kind = REBASED_ORIGIN_KIND;
        let meta = self.repo.meta().clone();
        let mut scan = RowScan::new(kind, self.opts.full, self.opts.sample);
        while let Some(page) = scan.next(&*meta).await? {
            for (key, value) in page {
                self.kstats(kind).checked += 1;
                let copy = ChangesetId(key);
                let origin = <[u8; 32]>::try_from(value.as_ref())
                    .ok()
                    .map(|b| ChangesetId(Hash(b)));
                let mut why = None;
                match origin {
                    None => why = Some(format!("is {} bytes, not a changeset id", value.len())),
                    // The copy's id hashes its `leep.rebased_from`, so the
                    // row must agree with it. The original may be gone: the
                    // changeset sweep deletes it and keeps the reachable
                    // copy's row (ADR 0059, "Kept").
                    Some(o) => {
                        match meta.get_changeset(&copy).await {
                            Ok(Some(cs)) => {
                                let named = cs.extra.get(EXTRA_REBASED_FROM);
                                if named != Some(&o.to_string()) {
                                    why = Some(format!(
                                        "names the original {o}, but the copy's {EXTRA_REBASED_FROM} is {}",
                                        named.map_or("absent", String::as_str)
                                    ));
                                }
                            }
                            Ok(None) => {
                                why = Some(format!("names the copy {copy}, which does not exist"))
                            }
                            Err(e) if damage_of(&e).is_some() => {
                                why =
                                    Some(format!("names the copy {copy}, which is unreadable: {e}"))
                            }
                            Err(e) => return Err(e),
                        }
                        if why.is_none() {
                            match meta.get_changeset(&o).await {
                                Ok(_) => {}
                                Err(e) if damage_of(&e).is_some() => {
                                    why = Some(format!(
                                        "names the original {o}, which is unreadable: {e}"
                                    ))
                                }
                                Err(e) => return Err(e),
                            }
                        }
                    }
                }
                if let Some(why) = why {
                    self.kstats(kind).mismatched += 1;
                    self.log.push(
                        Problem::new(
                            "attestation",
                            "bad_rebased_origin",
                            format!("rebased-origin row {key} {why}"),
                        )
                        .kind(kind)
                        .key(&key),
                    );
                }
            }
            self.tick();
        }
        Ok(())
    }

    /// Every stored changeset's parents are stored: the changeset sweep
    /// (ADR 0059) deletes children before parents, so a stored changeset
    /// naming a deleted one is damage, whether or not a ref reaches it.
    /// Every changeset under `--full`, the sampled ones otherwise.
    async fn check_stored_parents(&mut self) -> Result<()> {
        let meta = self.repo.meta().clone();
        let mut after = None;
        loop {
            let page = meta.list_changesets(after, PAGE).await?;
            let Some(last) = page.last().copied() else {
                return Ok(());
            };
            after = Some(last);
            let found = readable_changesets(&*meta, &page).await?;
            let mut asks: Vec<(ChangesetId, ChangesetId)> = Vec::new();
            for (id, cs) in page.iter().zip(&found) {
                let Some(Some(cs)) = cs else { continue };
                if self.sampled(id, cs) {
                    asks.extend(cs.parents.iter().map(|p| (*id, *p)));
                }
            }
            for chunk in asks.chunks(PAGE) {
                let parents: Vec<ChangesetId> = chunk.iter().map(|(_, p)| *p).collect();
                let stored = readable_changesets(&*meta, &parents).await?;
                for ((child, parent), got) in chunk.iter().zip(stored) {
                    // Unreadable is stored but damaged: the history walk
                    // reports that.
                    if matches!(got, Some(None)) {
                        self.log.push(
                            Problem::new(
                                "history",
                                "stored_parent_missing",
                                format!(
                                    "stored changeset {child} names parent {parent}, which is \
                                     not stored"
                                ),
                            )
                            .key(&parent.0)
                            .changeset(*child),
                        );
                    }
                }
            }
            self.tick();
        }
    }

    async fn scan_gc_rows(&mut self) -> Result<()> {
        let meta = self.repo.meta().clone();
        for kind in [
            gc::BLOB_CLAIM,
            gc::BLOB_CONDEMNED,
            gc::BLOB_RESCUE,
            gc::BLOB_DOOM,
            gc::BLOB_DOOM_SEEN,
            gc::GC_MARK,
            crate::changeset_gc::CS_CONDEMNED,
            crate::changeset_gc::CS_RESCUE,
            crate::changeset_gc::CS_DOOM,
            crate::changeset_gc::GC_FENCE_ACTIVE,
            crate::changeset_reach::CS_REACH,
            crate::changeset_sweep::CS_TOMBSTONE,
        ] {
            if !self.has(kind) {
                continue;
            }
            let mut scan = RowScan::new(kind, self.opts.full, self.opts.sample);
            while let Some(page) = scan.next(&*meta).await? {
                for (key, value) in page {
                    self.kstats(kind).checked += 1;
                    let decoded = if kind == gc::GC_MARK {
                        gc::decode_mark(&value)
                    } else if kind == crate::changeset_reach::CS_REACH {
                        crate::changeset_reach::decode_reach_row(&key, &value)
                    } else if kind == crate::changeset_sweep::CS_TOMBSTONE {
                        crate::changeset_sweep::decode_tombstone(&value).map(|_| ())
                    } else {
                        gc::decode_row(kind, &value).map(|_| ())
                    };
                    if let Err(e) = decoded {
                        self.kstats(kind).mismatched += 1;
                        self.log.push(
                            Problem::new(
                                "attestation",
                                "bad_gc_row",
                                format!("{kind} row {key} does not decode: {e}"),
                            )
                            .kind(kind)
                            .key(&key),
                        );
                    }
                }
                self.tick();
            }
        }
        if self.has(crate::gc_segments::GC_MARK_SEGMENTS) {
            self.check_mark_segments().await?;
        }
        Ok(())
    }

    /// The mark manifest decodes and every live segment it names decodes
    /// (ADR 0103); a segment that is not stored is a note. A bad segment
    /// costs only walking; a bad manifest makes the next `gc` walk
    /// everything.
    async fn check_mark_segments(&mut self) -> Result<()> {
        use crate::gc_segments::{self, ManifestRead, GC_MARK_SEGMENTS, MANIFEST_KEY};
        let kind = GC_MARK_SEGMENTS;
        let m = match gc_segments::read_manifest(self.repo).await? {
            ManifestRead::Absent => return Ok(()),
            ManifestRead::Read(m) => m,
            ManifestRead::Damaged => {
                self.kstats(kind).checked += 1;
                self.kstats(kind).mismatched += 1;
                self.log.push(
                    Problem::new(
                        "attestation",
                        "bad_gc_row",
                        format!("{kind} row does not decode; the next gc walks everything"),
                    )
                    .kind(kind)
                    .key(&MANIFEST_KEY),
                );
                return Ok(());
            }
        };
        self.kstats(kind).checked += 1;
        for s in &m.live {
            let problem = match self.repo.blobs().get(&s.hash).await {
                // A read error (a corrupt packed copy) makes every
                // incremental gc fail until `gc --full` replaces the record.
                Err(e) => Some(("bad_gc_segment", format!("cannot be read: {e}"))),
                // Expected after restoring a backup whose blob copy finished
                // before a gc published it, or after an older gc collected
                // it: a note, since it costs only walking.
                Ok(None) => {
                    self.notes.push(format!(
                        "gc mark segment {} is not stored; the next gc trusts only the \
                         segments before it and walks the rest",
                        s.hash
                    ));
                    None
                }
                Ok(Some(data)) => match gc_segments::decode_segment(&s.hash, &data) {
                    Ok(h) if h.len() as u64 == s.marks => None,
                    Ok(h) => Some((
                        "bad_gc_segment",
                        format!("holds {} marks, the manifest says {}", h.len(), s.marks),
                    )),
                    Err(e) => Some(("bad_gc_segment", e.to_string())),
                },
            };
            if let Some((code, what)) = problem {
                self.kstats(kind).mismatched += 1;
                self.log.push(
                    Problem::new(
                        "attestation",
                        code,
                        format!(
                            "gc mark segment {} {what}; the next gc trusts only the \
                             segments before it and walks the rest",
                            s.hash
                        ),
                    )
                    .kind(kind)
                    .key(&s.hash),
                );
            }
            self.tick();
        }
        Ok(())
    }

    /// Every family's derived segment manifest decodes, and every live
    /// segment it names decodes whole (ADR 0104, 0105): both blobs at their
    /// addresses, every value of a column this binary knows. A segment that
    /// is not stored is a note: its keys read as rows or derive again. The
    /// values themselves are checked with the rows, since the per-changeset
    /// checks read through the segment view.
    async fn check_derived_segments(&mut self) -> Result<()> {
        use crate::derived_segments::FAMILIES;
        for fam in FAMILIES {
            self.check_segment_family(fam).await?;
        }
        Ok(())
    }

    async fn check_segment_family(
        &mut self,
        fam: &'static crate::derived_segments::Family,
    ) -> Result<()> {
        use crate::derived_segments::{self as ds, codec, view, ManifestRead, MANIFEST_KIND};
        let kind = MANIFEST_KIND;
        let name = fam.name;
        let m = match ds::read_manifest(self.repo, fam.id).await?.1 {
            ManifestRead::Absent => return Ok(()),
            ManifestRead::Newer => {
                self.notes.push(format!(
                    "the {kind} row of family {name} was written by a newer leep-server; its \
                     segments are not checked by this one"
                ));
                return Ok(());
            }
            ManifestRead::Read(m) => m,
            ManifestRead::Damaged => {
                self.kstats(kind).checked += 1;
                self.kstats(kind).mismatched += 1;
                self.log.push(
                    Problem::new(
                        "derived",
                        "bad_derived_manifest",
                        format!(
                            "{kind} row of family {name} does not decode: none of its derived \
                             segments is read, and garbage collection keeps every derived \
                             segment blob until it is replaced"
                        ),
                    )
                    .kind(kind)
                    .key(&fam.manifest_key()),
                );
                return Ok(());
            }
        };
        self.kstats(kind).checked += 1;
        for s in &m.live {
            let problem = match self.repo.blobs().contains(&s.index).await {
                Ok(false) => {
                    self.notes.push(format!(
                        "derived segment {} of family {name} is not stored; its keys read as \
                         rows or derive again, and the next derived-segments pass drops it",
                        s.index
                    ));
                    None
                }
                Err(e) => Some(format!("cannot be read: {e}")),
                Ok(true) => match view::load_index(&**self.repo.blobs(), fam.id, s).await {
                    Err(e) => Some(format!("cannot be read: {e}")),
                    Ok(None) => Some("index does not decode".to_string()),
                    Ok(Some(idx)) => match self.repo.blobs().get(&s.data).await {
                        Err(e) => Some(format!("data cannot be read: {e}")),
                        Ok(None) => {
                            self.notes.push(format!(
                                "the data of derived segment {} of family {name} is not \
                                 stored; its keys read as rows or derive again",
                                s.index
                            ));
                            None
                        }
                        Ok(Some(bytes)) => match codec::decode_data(&idx, &s.data, bytes)
                            .and_then(|d| codec::read_all(&idx, &d))
                        {
                            Ok(_) => {
                                if idx.has_unknown_columns() {
                                    self.notes.push(format!(
                                        "derived segment {} of family {name} holds columns a \
                                         newer leep-server wrote; this one checks the others",
                                        s.index
                                    ));
                                }
                                None
                            }
                            Err(e) => Some(e.to_string()),
                        },
                    },
                },
            };
            if let Some(what) = problem {
                self.kstats(kind).mismatched += 1;
                self.log.push(
                    Problem::new(
                        "derived",
                        "bad_derived_segment",
                        format!(
                            "derived segment {} of family {name} {what}; its keys read as rows \
                             or derive again, and the next derived-segments pass drops it",
                            s.index
                        ),
                    )
                    .kind(kind)
                    .key(&s.index),
                );
            }
            self.tick();
        }
        Ok(())
    }

    // --- blame --------------------------------------------------------------

    /// The blame rows of the refs' tips. A row names its path, not its
    /// changeset; its key is of both, so a row is matched to a tip by
    /// hashing each tip with its path. Scanning the rows, not every file of
    /// every tip, keeps the phase about the rows: listing 3,000 files of
    /// 173 tips for 62 rows took most of three minutes.
    async fn check_blame(&mut self, refs: &BTreeMap<String, ChangesetId>) -> Result<()> {
        let kind = BLAME_KIND;
        let tips: HashSet<ChangesetId> = refs.values().copied().collect();
        let mut tips: Vec<_> = tips.into_iter().collect();
        tips.sort();
        if !self.opts.full {
            return self.sample_blame(tips).await;
        }
        let meta = self.repo.meta().clone();
        let mut scan = RowScan::of(self.repo, kind, true, 0).await?;
        while let Some(page) = scan.next(&*meta).await? {
            for (key, stored) in page {
                let path = match postcard::from_bytes::<CachedBlame>(&stored) {
                    Ok((path, _)) => path,
                    Err(e) => {
                        self.kstats(kind).mismatched += 1;
                        self.log.push(
                            Problem::new(
                                "derived",
                                "derived_mismatch",
                                format!("the blame row {key} does not decode: {e}"),
                            )
                            .kind(kind)
                            .key(&key),
                        );
                        continue;
                    }
                };
                // A row of a changeset no ref points at is not checked.
                let Some(tip) = tips.iter().copied().find(|t| cache_key(*t, &path) == key) else {
                    self.stats.blame_rows_of_no_tip += 1;
                    continue;
                };
                self.check_blame_row(tip, &path, key, stored).await?;
                self.shadow_blobs.clear();
            }
            self.tick();
        }
        Ok(())
    }

    /// A sample of each tip's files, looked up a page per round trip:
    /// rows of tips are too few among all blame rows to sample those.
    async fn sample_blame(&mut self, tips: Vec<ChangesetId>) -> Result<()> {
        let budget = (self.opts.sample / 8).max(1);
        for tip in tips {
            let files = match self.shadow.list_files(tip, "").await {
                Ok(f) => f,
                Err(e) if recoverable(&e) => {
                    self.kstats(BLAME_KIND).skipped += 1;
                    continue;
                }
                Err(e) => return Err(e),
            };
            let cut = if files.len() <= budget {
                u64::MAX
            } else {
                ((budget as u128 * u64::MAX as u128) / files.len() as u128) as u64
            };
            let paths: Vec<RepoPath> = (files.into_iter())
                .filter(|f| id_prefix(&Hash::of_blob(f.path.as_str().as_bytes())) <= cut)
                .map(|f| f.path)
                .collect();
            for chunk in paths.chunks(PAGE) {
                let keys: Vec<Hash> = chunk.iter().map(|p| cache_key(tip, p)).collect();
                let rows = self.repo.meta().get_derived_many(BLAME_KIND, &keys).await?;
                for ((path, key), stored) in chunk.iter().zip(keys).zip(rows) {
                    match stored {
                        Some(stored) => self.check_blame_row(tip, path, key, stored).await?,
                        None => self.kstats(BLAME_KIND).missing += 1,
                    }
                }
                self.tick();
            }
            self.shadow_blobs.clear();
        }
        Ok(())
    }

    async fn check_blame_row(
        &mut self,
        tip: ChangesetId,
        path: &RepoPath,
        key: Hash,
        stored: Bytes,
    ) -> Result<()> {
        let kind = BLAME_KIND;
        self.kstats(kind).checked += 1;
        let problem = |why: String| {
            Problem::new(
                "derived",
                "derived_mismatch",
                format!("the blame row for {path} at {tip} is wrong: {why}"),
            )
            .kind(kind)
            .key(&key)
            .changeset(tip)
            .path(path.as_str())
        };
        let cached: CachedBlame = match postcard::from_bytes(&stored) {
            Ok(c) => c,
            Err(e) => {
                self.kstats(kind).mismatched += 1;
                self.log.push(problem(format!("it does not decode: {e}")));
                return Ok(());
            }
        };
        // What blame must be whatever the diff chose: one entry per line of
        // the file, carrying that line's text, credited to a stored changeset.
        let text = match self.shadow.read_file(tip, path).await {
            Ok(Some((_, data))) => String::from_utf8(data.to_vec()).ok(),
            Ok(None) => None,
            Err(e) if recoverable(&e) => None,
            Err(e) => return Err(e),
        };
        let mut why = None;
        if let Some(text) = &text {
            let lines: Vec<&str> = crate::blame::split_lines(text)
                .map(crate::blame::strip_eol)
                .collect();
            if lines.len() != cached.1.len() {
                why = Some(format!(
                    "it has {} lines, the file has {}",
                    cached.1.len(),
                    lines.len()
                ));
            } else if let Some(i) = (0..lines.len()).find(|&i| cached.1[i].text != lines[i]) {
                why = Some(format!("line {} holds different text than the file", i + 1));
            }
        }
        if why.is_none() {
            for l in &cached.1 {
                // Rows of many tips credit the same changesets: each found
                // readable is read once a run.
                if self.blame_credits.contains(&l.changeset) {
                    continue;
                }
                let readable = (self.repo.meta().get_changeset(&l.changeset).await)
                    .ok()
                    .flatten()
                    .is_some();
                if !readable {
                    why = Some(format!(
                        "it credits {}, which is not a readable changeset",
                        l.changeset
                    ));
                    break;
                }
                self.blame_credits.insert(l.changeset);
            }
        }
        if let Some(why) = why {
            self.kstats(kind).mismatched += 1;
            self.log.push(problem(why));
            return Ok(());
        }
        self.blame_todo.push((tip, path.clone(), key));
        Ok(())
    }

    /// Recompute the blame rows whose lines and credits checked out: all,
    /// or from the run's offset for the budget's time, at least one. Blame
    /// diffs under a time limit, so a recomputation of a huge file may
    /// legitimately credit lines differently: a difference is a note, not
    /// a problem. Each is recomputed to its end, as a server finishes a
    /// blame past its walk limit over several requests; one the budget
    /// stops first is not checked.
    async fn recompute_blame(&mut self) -> Result<()> {
        let todo = std::mem::take(&mut self.blame_todo);
        // Blames of its own only: it must not start from the rows it checks.
        let own = ShadowMeta::owning(self.shadow_meta.clone(), BLAME_KIND);
        let blamer = Repo::new(self.shadow_blobs.clone(), own.clone())
            .with_cache_budget(self.repo.cache_budget)
            .without_root_cache();
        let offset = self.opts.blame_offset.unwrap_or_else(|| {
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map_or(0, |d| d.as_nanos() as u64)
        });
        self.stats.blame_rows_to_recompute = todo.len() as u64;
        if todo.is_empty() {
            return Ok(());
        }
        // Reported as the row it starts at, which repeats the same choice
        // as long as the rows are the same.
        let start = (offset % todo.len() as u64) as usize;
        self.stats.blame_offset = start as u64;
        let t0 = Instant::now();
        for k in 0..todo.len() {
            if let BlameRecompute::Budget(budget) = self.opts.blame_recompute {
                if k > 0 && t0.elapsed() >= budget {
                    break;
                }
            }
            let (tip, path, key) = &todo[(start + k) % todo.len()];
            let Some(stored) = self.repo.meta().get_derived(BLAME_KIND, key).await? else {
                self.stats.blame_rows_vanished += 1;
                continue;
            };
            self.stats.blame_rows_recomputed += 1;
            let fresh = self.blame_to_its_end(&blamer, &own, *tip, path, t0).await;
            own.clear();
            match fresh {
                Ok(Ok(fresh)) => {
                    let fresh = postcard::to_stdvec(&fresh)?;
                    if fresh != stored.as_ref() {
                        self.notes.push(format!(
                            "blame row for {path} at {tip} differs from a recomputation but is \
                             consistent with the file; blame diffs are time-limited, and \
                             `repair drop --kind blame-v3` refreshes the cache"
                        ));
                    }
                }
                Ok(Err(why)) => {
                    self.kstats(BLAME_KIND).unverifiable += 1;
                    self.notes.push(format!(
                        "blame row for {path} at {tip} was not checked: its recomputation {why}"
                    ));
                }
                Err(e) if recoverable(&e) => self.kstats(BLAME_KIND).unverifiable += 1,
                Err(e) => return Err(e),
            }
            self.shadow_blobs.clear();
            self.tick();
        }
        let (done, of, vanished) = (
            self.stats.blame_rows_recomputed,
            self.stats.blame_rows_to_recompute,
            self.stats.blame_rows_vanished,
        );
        let gone = if vanished > 0 {
            format!(" ({vanished} were gone when their turn came)")
        } else {
            String::new()
        };
        // First: repair prints only the first notes, and the row notes
        // above can be many.
        if done + vanished < of {
            self.notes.insert(
                0,
                format!(
                    "blame rows recomputed: {done} of {of}{gone}, from offset {start}; \
                     `--blame-offset {start}` repeats this choice, `--blame-recompute all` \
                     recomputes every row"
                ),
            );
        } else if vanished > 0 {
            self.notes
                .insert(0, format!("blame rows recomputed: {done} of {of}{gone}"));
        }
        Ok(())
    }

    /// The blame of `path` at `tip` as a server ends up caching it: past
    /// [`crate::blame_follow::FOLLOW_WALKS`] walks one run leaves the oldest
    /// part of the graph in `own`, and the next goes on above it, as a
    /// second request does. Within the budget, from `t0`; why it stopped
    /// short otherwise.
    async fn blame_to_its_end(
        &self,
        blamer: &Repo,
        own: &ShadowMeta,
        tip: ChangesetId,
        path: &RepoPath,
        t0: Instant,
    ) -> Result<std::result::Result<crate::blame::CachedBlame, &'static str>> {
        loop {
            let before = own.rows();
            let run = blamer
                .blame_run(tip, path, None, true, crate::blame_follow::FOLLOW_WALKS)
                .await?;
            if run.complete {
                return Ok(Ok(run.blame));
            }
            if own.rows() == before {
                return Ok(Err("stopped where another run would not go further"));
            }
            if let BlameRecompute::Budget(budget) = self.opts.blame_recompute {
                if t0.elapsed() >= budget {
                    return Ok(Err("did not finish within the budget"));
                }
            }
        }
    }

    // --- ref log ------------------------------------------------------------

    async fn check_reflog(&mut self, refs_now: &BTreeMap<String, ChangesetId>) -> Result<()> {
        let meta = self.repo.meta().clone();
        let only: Option<HashSet<&String>> =
            (!self.opts.refs.is_empty()).then(|| self.opts.refs.iter().collect());
        let wanted = |name: &String| only.as_ref().is_none_or(|o| o.contains(name));
        // What the next older entry of a ref must have set it to.
        let mut expect: HashMap<String, Option<ChangesetId>> = HashMap::new();
        // The newest entry of each ref: where the ref should be now.
        let mut newest: HashMap<String, Option<ChangesetId>> = HashMap::new();
        let mut before: Option<u64> = None;
        loop {
            let page = meta.ref_log(None, before, PAGE).await?;
            let Some(last) = page.last() else {
                break;
            };
            before = Some(last.seq);
            for e in &page {
                self.stats.reflog_entries += 1;
                if !wanted(&e.name) {
                    continue;
                }
                match expect.get(&e.name) {
                    None => {
                        newest.insert(e.name.clone(), e.new);
                    }
                    Some(want) if *want != e.new => {
                        self.log.push(
                            Problem::new(
                                "reflog",
                                "reflog_chain_break",
                                format!(
                                    "ref log entry {} of {} set it to {}, but the next entry says it was {}",
                                    e.seq,
                                    e.name,
                                    show(e.new),
                                    show(*want)
                                ),
                            )
                            .name(&e.name),
                        );
                    }
                    Some(_) => {}
                }
                expect.insert(e.name.clone(), e.old);
            }
            self.tick();
        }
        for name in refs_now.keys() {
            if wanted(name) && !newest.contains_key(name) {
                self.stats.reflog_refs_without_entries += 1;
            }
        }
        // A ref that moved while this ran looks diverged; look again.
        let mut suspects: Vec<(String, Option<ChangesetId>)> = newest
            .into_iter()
            .filter(|(name, logged)| refs_now.get(name).copied() != *logged)
            .collect();
        suspects.sort();
        for (name, _) in suspects {
            let mut state = None;
            for attempt in 0..3 {
                let current = meta.get_ref(&name).await?;
                let logged = meta
                    .ref_log(Some(&name), None, 1)
                    .await?
                    .first()
                    .map(|e| e.new);
                state = Some((current, logged));
                if logged == Some(current) {
                    break;
                }
                if attempt < 2 {
                    tokio::time::sleep(Duration::from_millis(100)).await;
                }
            }
            let (current, logged) = state.expect("looked at least once");
            match logged {
                Some(l) if l == current => {}
                Some(l) => self.log.push(
                    Problem::new(
                        "reflog",
                        "reflog_divergence",
                        format!(
                            "ref {name} is {} but the ref log says its last move set it to {}",
                            show(current),
                            show(l)
                        ),
                    )
                    .name(&name),
                ),
                None => {}
            }
        }
        Ok(())
    }
}

fn show(id: Option<ChangesetId>) -> String {
    id.map_or("absent".to_string(), |i| i.to_string())
}

#[async_trait]
impl Visitor for Verifier<'_> {
    async fn visit(&mut self, id: ChangesetId, cs: &Changeset, parent_broken: bool) -> Result<()> {
        self.visits.push((id, cs.clone(), parent_broken));
        if self.visits.len() >= VISIT_WINDOW {
            self.flush_visits().await?;
        }
        Ok(())
    }
}

#[async_trait]
impl Unreadable for Verifier<'_> {
    async fn broken(
        &mut self,
        id: ChangesetId,
        referenced_by: Option<ChangesetId>,
        damage: Damage,
        detail: String,
    ) -> Result<()> {
        let (code, what) = match damage {
            Damage::Corrupt => ("corrupt_changeset", "is corrupt"),
            Damage::Missing => ("missing_changeset", "is missing"),
        };
        let mut p = match referenced_by {
            Some(child) => Problem::new(
                "history",
                code,
                format!("changeset {id} {what} ({detail}); it is a parent of {child}"),
            )
            .changeset(child),
            None => Problem::new("history", code, format!("changeset {id} {what} ({detail})")),
        }
        .key(&id.0);
        if let Some(name) = &self.current_ref {
            p = p.name(name);
        }
        self.log.push(p);
        Ok(())
    }
}

/// The key a row of one of the two delegated-reviewer kinds belongs under:
/// a hash of what it names.
fn delegated_row_key(kind: &str, value: &[u8]) -> Result<Hash> {
    if kind == DELEGATED_REVIEWER_KIND {
        DelegatedReviewer::decode(value).map(|r| delegated_reviewer_key(&r.name))
    } else {
        DelegatedAncestors::decode(value).map(|a| delegated_ancestors_key(&a.jti))
    }
}
