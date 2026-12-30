//! `repair`: bring derived rows back in line with history (ADR 0025).
//!
//! A derived row is a pure function of content, so overwriting a row with its
//! recomputation can only make it right, and a kind that derives again on
//! demand can be dropped outright. Nothing else is touched: changesets, blobs
//! and refs are never rewritten, and kinds that history cannot regenerate
//! (signatures, reviews, rebase links, garbage collection state) are refused.

use std::collections::BTreeMap;
use std::sync::Arc;
use std::time::{Duration, Instant};

use async_trait::async_trait;
use bytes::Bytes;
use futures_util::future::BoxFuture;
use leep_core::{Changeset, ChangesetId, DeleteStep, Error, Hash, Result};
use serde::Serialize;

use super::kinds::{self, DropPolicy, KindClass};
use super::problems::{damage_of, recoverable, Damage, Problem, ProblemLog, Progress, Ticker};
use super::rows::{
    derive_kind, expected_blob_row, prepare, recompute, remember_recomputed, RowScan, PAGE,
};
use super::shadow::{ShadowBlobs, ShadowMeta};
use super::tree_rows::{self, OrderedTreeRows};
use super::walk::{plan, Unreadable};
use crate::derived::history_pack::same_part;
use crate::derived::wavefront::{self, Dag, Preparer, Wave, Window, OUTSIDE};
use crate::derived::{DerivedKind, HistoryTree};
use crate::search::index::same_keyframe;
use crate::search::trigram::SATURATED_ROW;
use crate::search::{
    BLOB_KEYFRAME_KIND as BLOB_KEYFRAMES, BLOB_KIND as BLOB_TRIGRAMS,
    KEYFRAME_KIND as TREE_KEYFRAMES, RETIRED_BLOB_KIND, TREE_KIND as TREE_TRIGRAMS,
};
use crate::Repo;

/// Which changesets a per-changeset rederivation covers.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Scope {
    /// Every stored changeset.
    All,
    /// The history of these refs.
    Refs(Vec<String>),
}

#[derive(Clone, Debug)]
pub struct RederiveOptions {
    /// Kinds to recompute. Kinds they depend on are recomputed too.
    pub kinds: Vec<&'static str>,
    /// Applies to per-changeset kinds; rows keyed by content are always all
    /// of the stored rows.
    pub scope: Scope,
    /// Count what would change and write nothing.
    pub dry_run: bool,
    pub max_problems: usize,
    /// Changesets recomputed at once (ADR 0050). A dry run uses one.
    pub jobs: usize,
    /// Only derive rows that are absent, as queries and the warmer would,
    /// and leave stored rows unchecked: an initial build that can stop and
    /// resume where it was.
    pub missing_only: bool,
}

/// What a rederivation did to one kind. In a dry run `filled` and
/// `overwritten` are what would be written.
#[derive(Debug, Default, Clone, Serialize)]
pub struct RederiveKindReport {
    pub examined: u64,
    pub matched: u64,
    /// Rows that were absent and are now written.
    pub filled: u64,
    /// Rows that were wrong and are now rewritten.
    pub overwritten: u64,
    /// Rows that could not be recomputed because an input is damaged that
    /// this run does not repair.
    pub failed: u64,
    /// Rows whose subject is gone (a collected blob or tree node).
    pub skipped: u64,
    /// Directory filter rows that are patches on a keyframe no longer
    /// stored (ADR 0109): rewritten whole (`overwritten`) when the tree is
    /// in the search window, else left alone, as `verify` does.
    #[serde(default)]
    pub stale_patches: u64,
    /// Tree filter rows only: roots whose rows could not be recomputed in
    /// history order, left to the key-order scan.
    #[serde(default)]
    pub roots_left_to_key_order: u64,
}

#[derive(Debug, Serialize)]
pub struct RederiveReport {
    pub dry_run: bool,
    /// Kinds processed, dependencies included, in the order they ran.
    pub kinds: Vec<String>,
    pub kind_reports: BTreeMap<String, RederiveKindReport>,
    /// Changesets in scope that could not be read. Nothing downstream fails
    /// for a tip, so `failed()` has to count them itself.
    #[serde(default)]
    pub unreadable_changesets: u64,
    pub problems: Vec<Problem>,
    pub problems_total: u64,
    pub notes: Vec<String>,
    pub elapsed_secs: f64,
}

impl RederiveReport {
    /// Rows written (or that would be).
    pub fn changed(&self) -> u64 {
        self.kind_reports
            .values()
            .map(|r| r.filled + r.overwritten)
            .sum()
    }

    /// Rows that could not be recomputed, and changesets that could not be
    /// read at all.
    pub fn failed(&self) -> u64 {
        self.kind_reports.values().map(|r| r.failed).sum::<u64>() + self.unreadable_changesets
    }
}

struct Rederive<'a> {
    real: &'a Repo,
    /// Where recomputation runs: `real`, or a shadow in a dry run.
    compute: Repo,
    shadow_meta: Option<Arc<ShadowMeta>>,
    shadow_blobs: Option<Arc<ShadowBlobs>>,
    progress: &'a dyn Progress,
    changeset_kinds: Vec<&'static str>,
    reports: BTreeMap<&'static str, RederiveKindReport>,
    log: ProblemLog,
    ticker: Ticker,
    visited: u64,
    unreadable: u64,
    /// The search window, for filter patches on a keyframe no longer stored.
    live: super::LazyLive,
    /// Every readable changeset's root, parents first: the order tree
    /// filter rows are checked in ([`OrderedTreeRows`]).
    tree_roots: Option<Arc<Vec<(ChangesetId, Hash)>>>,
}

/// Recompute derived rows and write the ones that are missing or wrong.
pub async fn rederive(
    repo: &Repo,
    opts: &RederiveOptions,
    progress: &dyn Progress,
) -> Result<RederiveReport> {
    for k in &opts.kinds {
        kinds::check_rederivable(k)?;
    }
    let all = kinds::with_dependencies(&opts.kinds);
    // A row written here wins over a segment value (ADR 0104); with the
    // derived-segments lease held no pass deletes it meanwhile as equal to
    // the value it was read as.
    let lease = if !opts.dry_run && all.iter().any(|k| segmented(k)) {
        crate::derived_segments::acquire_for(repo, "repair-rederive").await?
    } else {
        None
    };
    let result = rederive_leased(repo, opts, progress, all).await;
    crate::gc_lease::release(lease, result).await
}

/// Whether derived segments may hold values of `kind` (ADR 0104, 0105).
fn segmented(kind: &str) -> bool {
    crate::derived_segments::codec::kind_column(kind).is_some()
}

async fn rederive_leased(
    repo: &Repo,
    opts: &RederiveOptions,
    progress: &dyn Progress,
    all: Vec<&'static str>,
) -> Result<RederiveReport> {
    let started = Instant::now();
    #[cfg(test)]
    super::verify::SHADOW_ROWS.with(|r| *r.borrow_mut() = Default::default());
    let (compute, shadow_meta, shadow_blobs) = if opts.dry_run {
        let meta = if super::verify::no_sink() {
            ShadowMeta::new(repo.meta().clone())
        } else {
            ShadowMeta::sinking(repo.meta().clone())
        };
        let blobs = ShadowBlobs::new(repo.blobs().clone());
        (
            Repo::new(blobs.clone(), meta.clone()).without_root_cache(),
            Some(meta),
            Some(blobs),
        )
    } else {
        (repo.without_root_cache(), None, None)
    };
    let changeset_kinds: Vec<&'static str> = all
        .iter()
        .copied()
        .filter(|k| kinds::lookup(k).is_some_and(|i| i.class == KindClass::PerChangeset))
        .collect();
    let mut r = Rederive {
        real: repo,
        compute,
        shadow_meta,
        shadow_blobs,
        progress,
        changeset_kinds,
        reports: BTreeMap::new(),
        log: ProblemLog::new(opts.max_problems),
        ticker: Ticker::new(Duration::from_secs(5)),
        visited: 0,
        unreadable: 0,
        live: super::LazyLive::default(),
        tree_roots: None,
    };
    let mut notes = Vec::new();
    let verb = if opts.dry_run {
        "checking"
    } else {
        "rederiving"
    };
    progress.info(&format!("repair: {verb} {}", all.join(" ")));

    if !r.changeset_kinds.is_empty() {
        let meta = repo.meta().clone();
        let starts = match &opts.scope {
            Scope::Refs(names) => {
                let refs = meta.list_refs().await?;
                let mut starts = Vec::with_capacity(names.len());
                for name in names {
                    let id = refs
                        .get(name)
                        .ok_or_else(|| Error::NotFound(format!("ref {name:?}")))?;
                    starts.push(*id);
                }
                starts
            }
            Scope::All => {
                let mut starts = Vec::new();
                let mut after = None;
                loop {
                    let page = meta.list_changesets(after, PAGE).await?;
                    let Some(last) = page.last().copied() else {
                        break;
                    };
                    after = Some(last);
                    starts.extend(page);
                }
                starts
            }
        };
        if opts.missing_only && !opts.dry_run {
            r.fill_missing(&starts, opts.jobs).await?;
            notes.push(
                "only missing rows were derived and stored rows were not checked; `examined` \
                 counts the starting changesets and `filled` every row derived"
                    .into(),
            );
        } else {
            let jobs = if opts.dry_run { 1 } else { opts.jobs };
            let dag = plan(&*meta, &starts, &mut r).await?;
            progress.info(&format!(
                "repair: {} changesets, {jobs} at a time",
                dag.len()
            ));
            let mut wave = RederiveWave { r: &mut r };
            let compute = wave.r.compute.clone();
            wavefront::run(&compute, &dag, jobs, &mut wave).await?;
        }
    } else if matches!(opts.scope, Scope::Refs(_)) {
        notes
            .push("--ref has no effect: rows keyed by content are always rederived in full".into());
    }
    // Keyframes first, so the patches on a repaired keyframe are checked
    // against it and rewritten whole if they no longer fit.
    if all.contains(&BLOB_KEYFRAMES) {
        r.progress.info("repair: blob-trigrams-keyframe-v2 rows");
        r.blob_trigrams(BLOB_KEYFRAMES).await?;
    }
    if all.contains(&BLOB_TRIGRAMS) {
        r.progress.info("repair: blob-trigrams-v2 rows");
        r.blob_trigrams(BLOB_TRIGRAMS).await?;
    }
    // Keyframes first, so the patches on a repaired keyframe are checked
    // against it and rewritten whole if they no longer fit.
    if all.contains(&TREE_KEYFRAMES) {
        r.progress.info("repair: tree-trigrams-keyframe-v2 rows");
        r.tree_trigrams(TREE_KEYFRAMES).await?;
    }
    if all.contains(&TREE_TRIGRAMS) {
        r.progress.info("repair: tree-trigrams-v2 rows");
        r.tree_trigrams(TREE_TRIGRAMS).await?;
    }
    let (problems, problems_total) = r.log.into_parts();
    Ok(RederiveReport {
        dry_run: opts.dry_run,
        kinds: all.iter().map(|k| k.to_string()).collect(),
        kind_reports: r
            .reports
            .into_iter()
            .map(|(k, v)| (k.to_string(), v))
            .collect(),
        unreadable_changesets: r.unreadable,
        problems,
        problems_total,
        notes,
        elapsed_secs: started.elapsed().as_secs_f64(),
    })
}

impl Rederive<'_> {
    fn report(&mut self, kind: &'static str) -> &mut RederiveKindReport {
        self.reports.entry(kind).or_default()
    }

    async fn write(&mut self, kind: &'static str, key: &Hash, value: bytes::Bytes) -> Result<()> {
        match &self.shadow_meta {
            // A dry run still records the value, so later recomputations see
            // what a real run would have written.
            Some(shadow) => shadow.set(kind, key, value),
            None => self.real.meta().put_derived(kind, key, value).await?,
        }
        Ok(())
    }

    fn clear_shadow(&self) {
        if let Some(b) = &self.shadow_blobs {
            b.clear();
        }
    }

    /// Keep of a dry run's derived writes only the rows the store does not
    /// hold exactly ([`ShadowMeta::flush`]), so that what it holds grows
    /// with what a real run would change, not with the history.
    async fn flush_shadow(&self) -> Result<()> {
        if let Some(meta) = &self.shadow_meta {
            meta.flush().await?;
            #[cfg(test)]
            super::verify::SHADOW_ROWS.with(|r| {
                let mut r = r.borrow_mut();
                r.0 = r.0.max(meta.rows());
                r.1 = meta.kept_by_kind();
            });
        }
        Ok(())
    }

    fn tick(&mut self) {
        if self.ticker.due() {
            self.progress.info(&format!(
                "repair: {} changesets visited, {} problems",
                self.visited,
                self.log.total()
            ));
        }
    }

    /// Rows are compared by the set they stand for (ADR 0102); one that
    /// differs is rewritten whole. A keyframe must be the whole row.
    async fn blob_trigrams(&mut self, kind: &'static str) -> Result<()> {
        let meta = self.real.meta().clone();
        let mut scan = RowScan::of(self.real, kind, true, 0).await?;
        while let Some(page) = scan.next(&*meta).await? {
            let keyframes = if kind == BLOB_TRIGRAMS {
                self.real
                    .blob_keyframes_for(page.iter().map(|(_, v)| v.as_ref()))
                    .await?
            } else {
                Default::default()
            };
            for (key, value) in page {
                self.report(kind).examined += 1;
                let data = match self.real.blobs().get(&key).await {
                    Ok(Some(d)) if Hash::of_blob(&d) == key => d,
                    // Collected, or damaged (and then not ours to fix).
                    Ok(_) => {
                        self.report(kind).skipped += 1;
                        continue;
                    }
                    Err(e) if damage_of(&e).is_some() => {
                        self.report(kind).skipped += 1;
                        continue;
                    }
                    Err(e) => return Err(e),
                };
                let expected = expected_blob_row(&data);
                let same = if kind == BLOB_KEYFRAMES {
                    expected == value
                } else {
                    expected == value || Repo::same_blob_set_with(&value, &expected, &keyframes)
                };
                if same {
                    self.report(kind).matched += 1;
                } else if kind == BLOB_KEYFRAMES && expected.first() != Some(&1) {
                    // A keyframe is always a whole set, and this blob is
                    // not indexed: no keyframe is right. The patches on it
                    // no longer match their blobs and are rewritten whole by
                    // the blob-trigrams-v2 pass that follows.
                    self.report(kind).failed += 1;
                    self.log.push(
                        Problem::new(
                            "derived",
                            "rederive_failed",
                            format!(
                                "the {kind} row of {key} is wrong, and its blob is not indexed, \
                                 which a keyframe cannot hold; it was left as it is"
                            ),
                        )
                        .kind(kind)
                        .key(&key),
                    );
                } else {
                    self.report(kind).overwritten += 1;
                    self.write(kind, &key, expected).await?;
                }
            }
            self.flush_shadow().await?;
            self.tick();
        }
        Ok(())
    }

    /// Every readable changeset's root tree, parents first, read once for
    /// both kinds of tree rows. A changeset whose root cannot be read is
    /// left out: its nodes' rows are the key-order scan's.
    async fn roots_in_history_order(&mut self) -> Result<Arc<Vec<(ChangesetId, Hash)>>> {
        if let Some(roots) = &self.tree_roots {
            return Ok(roots.clone());
        }
        /// Unreadable changesets are the per-changeset pass's to report.
        struct Ignore;
        #[async_trait]
        impl Unreadable for Ignore {
            async fn broken(
                &mut self,
                _: ChangesetId,
                _: Option<ChangesetId>,
                _: Damage,
                _: String,
            ) -> Result<()> {
                Ok(())
            }
        }
        let meta = self.real.meta().clone();
        let mut starts = Vec::new();
        let mut after = None;
        loop {
            let page = meta.list_changesets(after, PAGE).await?;
            let Some(last) = page.last().copied() else {
                break;
            };
            after = Some(last);
            starts.extend(page);
        }
        let dag = plan(&*meta, &starts, &mut Ignore).await?;
        let mut roots = Vec::with_capacity(dag.len());
        for i in 0..dag.len() {
            let id = dag.id(i);
            match Repo::under(&[id], Box::pin(self.compute.root_tree(id))).await {
                Ok(root) => roots.push((id, root)),
                Err(e) if recoverable(&e) => {}
                Err(e) => return Err(e),
            }
            if (i + 1) % PAGE == 0 {
                self.flush_shadow().await?;
            }
            self.tick();
        }
        self.flush_shadow().await?;
        let roots = Arc::new(roots);
        self.tree_roots = Some(roots.clone());
        Ok(roots)
    }

    /// Rows are compared by the filter they stand for (ADR 0094); one that
    /// differs is rewritten whole. The rows of the trees changesets reach
    /// are compared root by root in history order first, each node once
    /// ([`OrderedTreeRows`]); the key-order scan does the rest.
    async fn tree_trigrams(&mut self, kind: &'static str) -> Result<()> {
        let meta = self.real.meta().clone();
        let mut ordered = OrderedTreeRows::new(&self.compute);
        if tree_rows::passes().0 {
            let roots = self.roots_in_history_order().await?;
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
                    let fresh = match ordered.below(&self.compute, id, root).await {
                        Ok(fresh) => fresh,
                        // Left to the key-order scan, which counts it.
                        Err(e) if recoverable(&e) => continue,
                        Err(e) => return Err(e),
                    };
                    self.clear_shadow();
                    let keys: Vec<Hash> = fresh.iter().map(|(key, _)| *key).collect();
                    let values = meta.get_derived_many(kind, &keys).await?;
                    for ((key, expected), value) in fresh.into_iter().zip(values) {
                        if let Some(value) = value {
                            ordered.compared(kind, key);
                            self.report(kind).examined += 1;
                            self.repair_tree_row(kind, key, value, expected).await?;
                        }
                    }
                    self.tick();
                }
                self.flush_shadow().await?;
            }
        }
        self.report(kind).roots_left_to_key_order += ordered.roots_left;
        if tree_rows::passes().1 {
            let mut scan = RowScan::of(self.real, kind, true, 0).await?;
            while let Some(page) = scan.next(&*meta).await? {
                for (key, value) in page {
                    if ordered.was_compared(kind, &key) {
                        continue;
                    }
                    self.report(kind).examined += 1;
                    // Keyed by a tree, not a changeset: a node the caches
                    // lost is derived only if the climb through the caches
                    // finds a holder; else the row is counted as skipped.
                    let recompute = self.compute.recompute_tree_row(key, &mut ordered.memo);
                    let expected = match Repo::under_no_changeset(recompute).await {
                        Ok(v) => v,
                        Err(e) if recoverable(&e) => {
                            self.report(kind).skipped += 1;
                            continue;
                        }
                        Err(e) => return Err(e),
                    };
                    self.clear_shadow();
                    self.repair_tree_row(kind, key, value, expected).await?;
                }
                self.flush_shadow().await?;
                self.tick();
            }
        }
        Ok(())
    }

    /// The tree filter row `value` of `key` against `expected`, the whole
    /// row recomputed: rewritten if it stands for another filter.
    async fn repair_tree_row(
        &mut self,
        kind: &'static str,
        key: Hash,
        value: Bytes,
        expected: Bytes,
    ) -> Result<()> {
        let same = if kind == TREE_KEYFRAMES {
            same_keyframe(&value, &expected)
        } else {
            match self.real.same_filter_unless_gone(&value, &expected).await? {
                Some(same) => same,
                // As `verify`: wrong only where a search may still want it.
                None => {
                    self.report(kind).stale_patches += 1;
                    if !self.live.live(self.real, &key).await? {
                        self.report(kind).skipped += 1;
                        return Ok(());
                    }
                    false
                }
            }
        };
        if same {
            self.report(kind).matched += 1;
        } else if kind == TREE_KEYFRAMES && expected[..] == [SATURATED_ROW] {
            // A keyframe is always whole, and this tree's filter is
            // saturated: no keyframe is right. The patches on it no longer
            // match their trees and are rewritten whole by the
            // tree-trigrams-v2 pass that follows.
            self.report(kind).failed += 1;
            self.log.push(
                Problem::new(
                    "derived",
                    "rederive_failed",
                    format!(
                        "the {kind} row of {key} is wrong, and its tree's filter is \
                         saturated, which a keyframe cannot hold; it was left as it is"
                    ),
                )
                .kind(kind)
                .key(&key),
            );
        } else {
            self.report(kind).overwritten += 1;
            self.write(kind, &key, expected).await?;
        }
        Ok(())
    }
}

/// What recomputing one kind's row of one changeset found.
enum Outcome {
    Matched,
    Filled,
    Overwritten,
    Failed(Problem),
}

/// Recompute every kind of `id` (kinds in dependency order) and write the
/// rows that differ. Runs as a task of its own, after the changeset's
/// parents' rows are written.
async fn recompute_all(
    real: Repo,
    compute: Repo,
    shadow: Option<Arc<ShadowMeta>>,
    kinds: Vec<&'static str>,
    id: ChangesetId,
    cs: Arc<Changeset>,
) -> Result<Vec<Outcome>> {
    let mut out = Vec::with_capacity(kinds.len());
    for kind in kinds {
        let expected = match recompute(kind, &compute, id, &cs).await {
            Ok(v) => {
                remember_recomputed(&compute, kind, id, &v);
                v
            }
            Err(e) if recoverable(&e) => {
                out.push(Outcome::Failed(
                    Problem::new(
                        "derived",
                        "rederive_failed",
                        format!("the {kind} row of {id} cannot be recomputed: {e}"),
                    )
                    .kind(kind)
                    .key(&id.0)
                    .changeset(id),
                ));
                continue;
            }
            Err(e) => return Err(e),
        };
        match real.meta().get_derived(kind, &id.0).await? {
            Some(stored)
                if stored == expected
                    || (kind == HistoryTree::NAME && same_part(&stored, &expected)) =>
            {
                out.push(Outcome::Matched)
            }
            stored => {
                out.push(if stored.is_some() {
                    Outcome::Overwritten
                } else {
                    Outcome::Filled
                });
                match &shadow {
                    // A dry run still records the value, so later
                    // recomputations see what a real run would have written.
                    Some(shadow) => shadow.set(kind, &id.0, expected),
                    None => real.meta().put_derived(kind, &id.0, expected).await?,
                }
            }
        }
    }
    Ok(out)
}

/// A rederivation of per-changeset kinds as a [`wavefront`] run: each
/// changeset's rows are recomputed, compared and written in a task, and the
/// counts and problems are recorded here, parents first.
struct RederiveWave<'r, 'a> {
    r: &'r mut Rederive<'a>,
}

#[async_trait]
impl Wave for RederiveWave<'_, '_> {
    type Out = Vec<Outcome>;

    fn preparer(&self) -> Preparer {
        let kinds = self.r.changeset_kinds.clone();
        Arc::new(move |repo: Repo, window: Window| {
            let kinds = kinds.clone();
            Box::pin(async move {
                let pairs: Vec<(ChangesetId, &Changeset)> =
                    window.iter().map(|(id, cs)| (*id, &**cs)).collect();
                prepare(&kinds, &repo, &pairs).await;
            })
        })
    }

    fn start(
        &mut self,
        dag: &Dag,
        i: usize,
        cs: Arc<Changeset>,
    ) -> Result<BoxFuture<'static, Result<Vec<Outcome>>>> {
        let id = dag.id(i);
        let kinds = self.r.changeset_kinds.clone();
        if dag.parents(i).contains(&OUTSIDE) {
            // Every readable ancestor is in the plan, so a parent outside it
            // could not be read.
            let out = kinds
                .into_iter()
                .map(|kind| {
                    Outcome::Failed(
                        Problem::new(
                            "derived",
                            "rederive_failed",
                            format!("the {kind} row of {id} depends on an unreadable parent"),
                        )
                        .kind(kind)
                        .key(&id.0)
                        .changeset(id),
                    )
                })
                .collect();
            return Ok(Box::pin(async move { Ok(out) }));
        }
        Ok(Box::pin(recompute_all(
            self.r.real.clone(),
            self.r.compute.clone(),
            self.r.shadow_meta.clone(),
            kinds,
            id,
            cs,
        )))
    }

    async fn finish(&mut self, _: &Dag, _: usize, out: Vec<Outcome>) -> Result<()> {
        let r = &mut *self.r;
        r.visited += 1;
        for (kind, outcome) in r.changeset_kinds.clone().into_iter().zip(out) {
            let report = r.report(kind);
            report.examined += 1;
            match outcome {
                Outcome::Matched => report.matched += 1,
                Outcome::Filled => report.filled += 1,
                Outcome::Overwritten => report.overwritten += 1,
                Outcome::Failed(p) => {
                    report.failed += 1;
                    r.log.push(p);
                }
            }
        }
        // Only a dry run writes to the shadow, and it runs one job, so no
        // recomputation is under way.
        r.clear_shadow();
        r.flush_shadow().await?;
        r.tick();
        Ok(())
    }
}

impl Rederive<'_> {
    /// Derive each kind where it is missing for `starts` and their
    /// ancestors, as queries would, `jobs` changesets at a time; stored rows
    /// are not read again, so a stopped run resumes where it was.
    async fn fill_missing(&mut self, starts: &[ChangesetId], jobs: usize) -> Result<()> {
        let repo = self.real.clone().with_derive_jobs(jobs);
        let meta = repo.meta().clone();
        for kind in self.changeset_kinds.clone() {
            self.progress.info(&format!(
                "repair: deriving missing {kind} rows, {jobs} at a time"
            ));
            let before = repo.derived_count();
            let mut checked = 0u64;
            for chunk in starts.chunks(PAGE) {
                let keys: Vec<Hash> = chunk.iter().map(|id| id.0).collect();
                let have = meta.get_derived_many(kind, &keys).await?;
                for (id, v) in chunk.iter().zip(have) {
                    if v.is_some() {
                        continue;
                    }
                    let derivation = derive_kind(kind, &repo, *id);
                    tokio::pin!(derivation);
                    let mut ticks = tokio::time::interval(Duration::from_secs(5));
                    ticks.tick().await;
                    loop {
                        tokio::select! {
                            done = &mut derivation => {
                                done?;
                                break;
                            }
                            _ = ticks.tick() => self.progress.info(&format!(
                                "repair: {} {kind} rows derived",
                                repo.derived_count() - before
                            )),
                        }
                    }
                }
                checked += chunk.len() as u64;
                self.visited = checked;
                let filled = repo.derived_count() - before;
                let report = self.report(kind);
                report.examined = checked;
                report.filled = filled;
                self.tick();
            }
        }
        Ok(())
    }
}

#[async_trait]
impl Unreadable for Rederive<'_> {
    async fn broken(
        &mut self,
        id: ChangesetId,
        referenced_by: Option<ChangesetId>,
        damage: Damage,
        detail: String,
    ) -> Result<()> {
        let what = match damage {
            Damage::Corrupt => "corrupt",
            Damage::Missing => "missing",
        };
        let mut p = Problem::new(
            "history",
            "rederive_failed",
            format!("changeset {id} is {what} ({detail}), so nothing that depends on it can be rederived"),
        )
        .key(&id.0);
        if let Some(c) = referenced_by {
            p = p.changeset(c);
        }
        self.unreadable += 1;
        self.log.push(p);
        Ok(())
    }
}

/// What `drop` removed, or would.
#[derive(Debug, Serialize)]
pub struct DropReport {
    pub dry_run: bool,
    /// Rows per kind deleted (or, in a dry run, stored).
    pub rows: BTreeMap<String, u64>,
    /// Retired `blob-trigrams-v1` rows copied to `blob-trigrams-v2` before
    /// they were dropped, for blobs without a v2 row (ADR 0102); a dry run
    /// counts none.
    #[serde(skip_serializing_if = "is_zero")]
    pub copied: u64,
    pub elapsed_secs: f64,
}

/// The kinds a drop of `names` deletes, in two phases: the kinds vouching
/// for others ([`DropPolicy::Allowed`]'s `first`), then the named kinds and
/// those that go with them. Every name is checked first.
pub(crate) fn drop_phases(names: &[&str]) -> Result<(Vec<&'static str>, Vec<&'static str>)> {
    let mut first: Vec<&'static str> = Vec::new();
    let mut rest: Vec<&'static str> = Vec::new();
    for name in names {
        let info = kinds::check_droppable(name)?;
        let DropPolicy::Allowed {
            first: before,
            also,
        } = info.drop
        else {
            unreachable!("checked above")
        };
        for k in before.iter().copied() {
            if !first.contains(&k) {
                first.push(k);
            }
        }
        for k in std::iter::once(info.name).chain(also.iter().copied()) {
            if !rest.contains(&k) {
                rest.push(k);
            }
        }
    }
    rest.retain(|k| !first.contains(k));
    Ok((first, rest))
}

/// Delete every row of each named kind (and the kinds that only make sense
/// with it), so they derive again on demand. All names are checked before
/// anything is deleted; one refusal refuses the whole command. The kinds that
/// vouch for others go first, in a walk of their own; the rest go in one
/// [`MetaStore::delete_derived_step`] walk (ADR 0052), with a progress
/// line every ten seconds; a dry run counts them.
pub async fn drop_kinds(
    repo: &Repo,
    names: &[&str],
    dry_run: bool,
    progress: &dyn Progress,
) -> Result<DropReport> {
    drop_kinds_holding(repo, names, dry_run, progress, None).await
}

/// [`drop_kinds`] with the search retention's lease already taken (and its
/// fence waited) by the caller. Without one, a drop of search kinds takes
/// it itself, with no fence. Held to the end and checked before every
/// step: a retention pass deriving filters beside the drop could leave a
/// filter over rows the drop removed (ADR 0058). Released, awaited, however
/// the drop ends, so a refused or failed drop does not leave the retention
/// waiting out the lease's TTL.
pub async fn drop_kinds_holding(
    repo: &Repo,
    names: &[&str],
    dry_run: bool,
    progress: &dyn Progress,
    retention: Option<crate::search::retention::DropFence>,
) -> Result<DropReport> {
    // The guard releases it only if this future is dropped part way.
    let mut held = RetentionGuard(retention);
    let result = drop_kinds_inner(repo, names, dry_run, progress, &mut held).await;
    let released = match held.0.take() {
        Some(r) => r.release().await,
        None => Ok(()),
    };
    let report = result?;
    released?;
    Ok(report)
}

async fn drop_kinds_inner(
    repo: &Repo,
    names: &[&str],
    dry_run: bool,
    progress: &dyn Progress,
    retention: &mut RetentionGuard,
) -> Result<DropReport> {
    let (first, rest) = drop_phases(names)?;
    // Reported in the order they go.
    let order: Vec<&'static str> = first.iter().chain(&rest).copied().collect();
    let meta = repo.meta();
    let started = Instant::now();
    let mut deleted = vec![0u64; order.len()];
    // A blob not changed since the upgrade has only its v1 row, and the
    // directory filters above it stay, so nothing would derive it again:
    // its bytes are a whole v2 row, so copy it first (ADR 0102).
    let mut copied = 0;
    if !dry_run && order.contains(&RETIRED_BLOB_KIND) && !order.contains(&BLOB_TRIGRAMS) {
        progress.info("repair: copying blob-trigrams-v1 rows that have no blob-trigrams-v2 row");
        copied = copy_retired_blob_rows(meta.as_ref()).await?;
    }
    if dry_run {
        if let Some(r) = retention.0.take() {
            r.release().await?;
        }
        for (n, kind) in deleted.iter_mut().zip(&order) {
            *n = meta.count_derived(kind).await?;
        }
    } else {
        // No retention pass derives while the rows go.
        if retention.0.is_none() && crate::search::retention::drop_excludes_retention(&order) {
            retention.0 = Some(
                crate::search::retention::DropFence::take(repo, crate::search::retention::DROP_JOB)
                    .await?,
            );
        }
        // Derived segments stop answering for the dropped kinds first, and
        // the lease, held to the end, keeps any pass from sealing the rows
        // being dropped (ADR 0104).
        let cols: Vec<(u8, u8)> = order
            .iter()
            .filter_map(|k| crate::derived_segments::codec::kind_column(k))
            .collect();
        let lease = if cols.is_empty() {
            None
        } else {
            let lease = crate::derived_segments::acquire_for(repo, "repair-drop").await?;
            let mut n = 0;
            for fam in crate::derived_segments::FAMILIES {
                let mine: Vec<u8> = cols
                    .iter()
                    .filter(|(f, _)| *f == fam.id)
                    .map(|(_, c)| *c)
                    .collect();
                if !mine.is_empty() {
                    n += crate::derived_segments::drop_columns(repo, &lease, fam.id, &mine).await?;
                }
            }
            if n > 0 {
                progress.info(&format!(
                    "repair: {n} derived segment(s) no longer answer for {}",
                    order
                        .iter()
                        .filter(|k| segmented(k))
                        .copied()
                        .collect::<Vec<_>>()
                        .join(" ")
                ));
            }
            lease
        };
        let _lease = LeaseGuard(lease);
        progress.info(&format!("repair: dropping {}", order.join(" ")));
        let mut ticks = Ticker::new(Duration::from_secs(10));
        // The kinds vouching for others go first, to the last row: a land
        // that trusted a review index marker over rows that are gone would
        // miss the reviews they name (ADR 0128).
        for (at, phase) in [(0, &first), (first.len(), &rest)] {
            if phase.is_empty() {
                continue;
            }
            let mut cursor: Option<Vec<u8>> = None;
            loop {
                // A pass sealing the rows not reached yet while the lease is
                // lost would let a segment answer with what this drop purges.
                crate::gc_lease::check(&_lease.0).map_err(|e| {
                    Error::Conflict(format!(
                        "repair drop lost the derived-segments lease part way ({e}); run it again"
                    ))
                })?;
                if let Some(r) = &retention.0 {
                    r.check().map_err(|e| {
                        Error::Conflict(format!(
                            "repair drop lost the search retention lease part way ({e}); run it again"
                        ))
                    })?;
                }
                let mut step = meta.delete_derived_step(phase, cursor.as_deref()).await?;
                for (n, d) in deleted[at..].iter_mut().zip(&step.deleted) {
                    *n += d;
                }
                let Some(next) = step.next.take() else {
                    break;
                };
                cursor = Some(next);
                if ticks.due() {
                    progress.info(&drop_progress(
                        deleted.iter().sum(),
                        &step,
                        started.elapsed(),
                    ));
                }
            }
        }
    }
    let rows = order
        .iter()
        .zip(deleted)
        .map(|(k, n)| (k.to_string(), n))
        .collect();
    Ok(DropReport {
        dry_run,
        rows,
        copied,
        elapsed_secs: started.elapsed().as_secs_f64(),
    })
}

fn is_zero(n: &u64) -> bool {
    *n == 0
}

/// Releases a lease when the drop ends, however it ends (a dropped lease
/// lapses after its TTL; a released one at once).
struct LeaseGuard(Option<crate::gc_lease::GcLease>);

impl Drop for LeaseGuard {
    fn drop(&mut self) {
        if let Some(l) = self.0.take() {
            tokio::spawn(async move {
                let _ = l.release().await;
            });
        }
    }
}

/// Releases the search retention's lease if the drop's future is dropped
/// part way; every other end releases it awaited.
struct RetentionGuard(Option<crate::search::retention::DropFence>);

impl Drop for RetentionGuard {
    fn drop(&mut self) {
        if let Some(r) = self.0.take() {
            tokio::spawn(async move {
                let _ = r.release().await;
            });
        }
    }
}

/// Copy every `blob-trigrams-v1` row whose blob has no `blob-trigrams-v2`
/// row into `blob-trigrams-v2`: the same bytes are a whole v2 row. A v2 row
/// written meanwhile by a derivation (a patch) may be overwritten by the
/// whole row, which stands for the same set. Returns the rows copied.
pub async fn copy_retired_blob_rows(meta: &dyn leep_core::MetaStore) -> Result<u64> {
    let mut copied = 0;
    let mut after = None;
    loop {
        let page = meta.list_derived(RETIRED_BLOB_KIND, after, PAGE).await?;
        let Some((last, _)) = page.last() else {
            return Ok(copied);
        };
        after = Some(*last);
        let keys: Vec<Hash> = page.iter().map(|(k, _)| *k).collect();
        let present = meta.get_derived_many(BLOB_TRIGRAMS, &keys).await?;
        let rows: Vec<leep_core::DerivedRow> = page
            .into_iter()
            .zip(present)
            .filter(|(_, v2)| v2.is_none())
            .map(|((k, v), _)| leep_core::DerivedRow::new(BLOB_TRIGRAMS, k, v))
            .collect();
        if !rows.is_empty() {
            meta.put_derived_many(&rows).await?;
            copied += rows.len() as u64;
        }
    }
}

/// "repair: 1234567 rows deleted (41000/s), 120000 of 4000000 pages (3%), about 9m left"
fn drop_progress(deleted: u64, step: &DeleteStep, elapsed: Duration) -> String {
    let secs = elapsed.as_secs_f64().max(1e-3);
    let mut line = format!(
        "repair: {deleted} rows deleted ({:.0}/s)",
        deleted as f64 / secs
    );
    if step.total > 0 {
        let share = step.done as f64 / step.total as f64;
        line += &format!(
            ", {} of {} {} ({:.0}%)",
            step.done,
            step.total,
            step.unit,
            share * 100.0
        );
        if share > 0.0 {
            let left = secs * (1.0 - share) / share;
            line += &format!(", about {} left", human_secs(left));
        }
    }
    line
}

pub(crate) fn human_secs(s: f64) -> String {
    let s = s.round() as u64;
    match s {
        0..=99 => format!("{s}s"),
        100..=5999 => format!("{}m", (s + 30) / 60),
        _ => {
            let m = (s + 30) / 60;
            format!("{}h{:02}m", m / 60, m % 60)
        }
    }
}

#[cfg(test)]
mod drop_progress_tests {
    use super::*;

    #[test]
    fn progress_lines_give_rate_position_and_eta() {
        let step = DeleteStep {
            deleted: vec![10, 0],
            next: Some(vec![]),
            done: 1_000_000,
            total: 4_000_000,
            unit: "pages",
        };
        assert_eq!(
            drop_progress(6_000_000, &step, Duration::from_secs(150)),
            "repair: 6000000 rows deleted (40000/s), 1000000 of 4000000 pages (25%), \
             about 8m left"
        );
        let start = DeleteStep {
            total: 0,
            ..step.clone()
        };
        assert_eq!(
            drop_progress(0, &start, Duration::from_secs(10)),
            "repair: 0 rows deleted (0/s)"
        );
        assert_eq!(human_secs(42.4), "42s");
        assert_eq!(human_secs(5999.0), "100m");
        assert_eq!(human_secs(19_800.0), "5h30m");
        assert_eq!(human_secs(7_190.0), "2h00m");
    }
}
